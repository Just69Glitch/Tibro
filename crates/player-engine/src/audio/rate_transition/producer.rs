use super::*;
const TICKET_REFERENCE: &str = "timestamp/x-tibro-rate-production";
#[derive(Clone)]
pub(super) struct Produced {
    pub key: DeliveryKey,
    pub seq: u32,
    pub raw: u64,
    pub running: u64,
    pub serial: u64,
}
#[derive(Default)]
struct State {
    latest: [Option<Produced>; 2],
    failure: Option<&'static str>,
}
pub(super) struct Facts {
    state: Mutex<State>,
    serial: AtomicU64,
    generation: AtomicU64,
    active: AtomicBool,
    wake: Arc<dyn Fn() + Send + Sync>,
}
impl Facts {
    fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            serial: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            active: AtomicBool::new(false),
            wake,
        })
    }
    pub fn reserve(&self) -> Result<u64, SessionError> {
        self.serial
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                v.checked_add(1).filter(|n| *n < u64::MAX)
            })
            .map(|v| v + 1)
            .map_err(|_| native("native rate serial exhausted"))
    }
    pub fn notify(&self) {
        if self.active.load(Ordering::Acquire) {
            if self
                .generation
                .try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(1))
                .is_err()
            {
                self.state.lock().unwrap().failure = Some("native rate generation exhausted");
            }
            (self.wake)();
        }
    }
    pub fn activate(&self) {
        let mut state = self.state.lock().unwrap();
        state.failure = None;
        drop(state);
        self.active.store(true, Ordering::Release);
    }
    pub fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub fn snapshot(&self) -> Result<Option<[Produced; 2]>, SessionError> {
        let state = self.state.lock().map_err(native)?;
        if let Some(e) = state.failure {
            return Err(native(e));
        }
        Ok(state.latest[0]
            .clone()
            .zip(state.latest[1].clone())
            .map(|(a, v)| [a, v]))
    }

    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.latest = [None, None];
        state.failure = None;
    }
    fn failure(&self, e: &'static str) {
        if self.active.load(Ordering::Acquire) {
            self.state.lock().unwrap().failure = Some(e);
        }
        self.notify();
    }
}
fn reference(branch: u32) -> gst::Caps {
    gst::Caps::builder(TICKET_REFERENCE)
        .field("branch", branch)
        .build()
}
fn existing(b: &gst::BufferRef, r: &gst::Caps) -> Result<Option<u64>, SessionError> {
    let mut all = b
        .iter_meta::<gst::ReferenceTimestampMeta>()
        .filter(|m| m.reference() == r.as_ref());
    let value = all.next().map(|m| m.timestamp().nseconds());
    if all.next().is_some() || value.is_some_and(|v| v == 0 || v == u64::MAX) {
        return Err(native("native rate invalid production ticket"));
    }
    Ok(value)
}
fn ticket(b: &mut gst::Buffer, r: &gst::Caps, facts: &Facts) -> Result<u64, SessionError> {
    if let Some(v) = existing(b.as_ref(), r)? {
        return Ok(v);
    }
    let serial = facts.reserve()?;
    gst::ReferenceTimestampMeta::add(b.make_mut(), r, ct(serial), None);
    Ok(serial)
}
pub(super) struct Taps {
    pub facts: Arc<Facts>,
    probes: Vec<(gst::Pad, gst::PadProbeId)>,
}
impl Taps {
    pub fn install(
        graph: &AudioGraph,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, SessionError> {
        let facts = Facts::new(wake);
        let mut taps = Self {
            facts: facts.clone(),
            probes: Vec::with_capacity(4),
        };
        let video = graph
            .video_output
            .as_ref()
            .ok_or_else(|| native("native rate video output missing"))?;
        // A step tells only the outputs about the new speed. With their word on late pictures,
        // the converter and the decoder would then skip pictures that are in time.
        if video.find_property("qos").is_some() {
            video.set_property("qos", false);
        }
        for (index, element) in [&graph.output, video].into_iter().enumerate() {
            let sink = element
                .static_pad("sink")
                .ok_or_else(|| native("native rate output pad missing"))?;
            let upstream = sink
                .peer()
                .ok_or_else(|| native("native rate output peer missing"))?;
            let r = reference(index as u32);
            let entry_ref = r.clone();
            let entry_facts = facts.clone();
            let id = upstream
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    let result = info
                        .buffer_mut()
                        .ok_or_else(|| native("native rate entry buffer missing"))
                        .and_then(|b| ticket(b, &entry_ref, &entry_facts));
                    if result.is_err() {
                        entry_facts.failure("native rate entry ticket failed");
                    }
                    gst::PadProbeReturn::Ok
                })
                .ok_or_else(|| native("native rate entry probe refused"))?;
            taps.probes.push((upstream, id));
            let output_facts = facts.clone();
            let id = sink
                .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                    let observed = (|| -> Result<Produced, SessionError> {
                        let b = info
                            .buffer()
                            .ok_or_else(|| native("native rate output buffer missing"))?;
                        let sample = gst::Sample::builder().buffer(b).build();
                        let stamp = crate::native_epoch::sample_stamp(&sample)
                            .ok_or_else(|| native("native rate output unstamped"))?;
                        let event = pad
                            .sticky_event::<gst::event::Segment>(0)
                            .ok_or_else(|| native("native rate output segment missing"))?;
                        let segment = event
                            .segment()
                            .downcast_ref::<gst::ClockTime>()
                            .ok_or_else(|| native("native rate output not TIME"))?;
                        if stamp.segment_seqnum != event.seqnum().into_glib() {
                            return Err(native("native rate output stamp mismatch"));
                        }
                        let pts = b
                            .pts()
                            .ok_or_else(|| native("native rate output PTS missing"))?
                            .nseconds();
                        let raw = if index == 0 {
                            pts.checked_add(
                                b.duration()
                                    .ok_or_else(|| native("native rate output duration missing"))?
                                    .nseconds(),
                            )
                            .ok_or_else(|| native("native rate end overflow"))?
                        } else {
                            pts
                        };
                        Ok(Produced {
                            key: stamp.key,
                            seq: stamp.segment_seqnum,
                            raw,
                            running: segment
                                .to_running_time(ct(raw))
                                .ok_or_else(|| native("native rate running time missing"))?
                                .nseconds(),
                            serial: existing(b, &r)?
                                .ok_or_else(|| native("native rate production ticket missing"))?,
                        })
                    })();
                    {
                        let mut state = output_facts.state.lock().unwrap();
                        match observed {
                            Ok(p) => {
                                if state.latest[index]
                                    .as_ref()
                                    .is_some_and(|old| old.serial >= p.serial)
                                {
                                    if output_facts.active.load(Ordering::Acquire) {
                                        state.failure = Some("native rate production reordered");
                                    }
                                } else {
                                    state.latest[index] = Some(p);
                                }
                            }
                            Err(_) => {
                                state.latest[index] = None;
                                if output_facts.active.load(Ordering::Acquire) {
                                    state.failure = Some("native rate current output unavailable");
                                }
                            }
                        }
                    }
                    output_facts.notify();
                    gst::PadProbeReturn::Ok
                })
                .ok_or_else(|| native("native rate output probe refused"))?;
            taps.probes.push((sink, id));
        }
        Ok(taps)
    }
}
impl Drop for Taps {
    fn drop(&mut self) {
        self.facts.deactivate();
        for (p, id) in self.probes.drain(..) {
            p.remove_probe(id);
        }
    }
}
pub(super) struct Block {
    pub pad: gst::Pad,
    id: Option<gst::PadProbeId>,
    pub held: Arc<OnceLock<Result<u64, &'static str>>>,
    video_cut: Option<Arc<AtomicU64>>,
}
impl Block {
    pub fn input(
        sink: &gst::Pad,
        facts: Arc<Facts>,
        key: DeliveryKey,
        threshold: u64,
    ) -> Result<Self, SessionError> {
        let pad = sink
            .peer()
            .ok_or_else(|| native("native rate input peer missing"))?;
        let observed = facts.clone();
        Self::on(pad, None, facts, move |_| {
            facts_ready(&observed, key, threshold)
        })
    }
    pub fn video(sink: &gst::Pad, facts: Arc<Facts>, cut: u64) -> Result<Self, SessionError> {
        let pad = sink
            .peer()
            .ok_or_else(|| native("native rate video peer missing"))?;
        let target = Arc::new(AtomicU64::new(cut));
        let observed = target.clone();
        let mut block = Self::on(pad, Some(reference(1)), facts, move |pts| {
            pts >= observed.load(Ordering::Acquire)
        })?;
        block.video_cut = Some(target);
        Ok(block)
    }

    pub fn raise_video_cut(&self, cut: u64) -> Result<(), SessionError> {
        let target = self
            .video_cut
            .as_ref()
            .ok_or_else(|| native("native rate video target missing"))?;
        target
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                (cut >= old).then_some(cut)
            })
            .map(|_| ())
            .map_err(|_| native("native rate video cut moved backwards"))
    }
    fn on(
        pad: gst::Pad,
        r: Option<gst::Caps>,
        facts: Arc<Facts>,
        condition: impl Fn(u64) -> bool + Send + Sync + 'static,
    ) -> Result<Self, SessionError> {
        let held = Arc::new(OnceLock::new());
        let slot = held.clone();

        let id = pad
            .add_probe(
                gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
                move |_, info| {
                    let result = info
                        .buffer_mut()
                        .ok_or("native rate gated buffer missing")
                        .and_then(|b| {
                            if let Some(r) = r.as_ref() {
                                ticket(b, r, &facts)
                                    .map_err(|_| "native rate gate ticket failed")?;
                            }
                            b.pts()
                                .map(|p| p.nseconds())
                                .ok_or("native rate gated PTS missing")
                        });
                    let pts = match result {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = slot.set(Err(e));
                            facts.notify();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    if !condition(pts) {
                        return gst::PadProbeReturn::Pass;
                    }

                    let _ = slot.set(Ok(pts));
                    facts.notify();
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| native("native rate block probe refused"))?;
        Ok(Self {
            pad,
            id: Some(id),
            held,
            video_cut: None,
        })
    }
}
fn facts_ready(facts: &Facts, key: DeliveryKey, threshold: u64) -> bool {
    facts
        .snapshot()
        .is_ok_and(|p| p.is_some_and(|p| p[0].key == key && p[0].running >= threshold))
}
impl Drop for Block {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.pad.remove_probe(id);
        }
    }
}
