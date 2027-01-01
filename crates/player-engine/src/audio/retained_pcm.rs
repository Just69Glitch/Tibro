//! Experimental retained PCM wiring. Both sources feed the original native sink.
use super::*;
use gst::glib::translate::IntoGlib;
use std::{collections::VecDeque, sync::Condvar, time::Instant};

mod pending {
    include!("retained_pcm/pending.rs");
}
mod quantum {
    include!("retained_pcm/ordinary_pcm_quantum.rs");
}

const WET_TAG: &str = "timestamp/x-tibro-retained-mix";
pub type PcmSegment = gst::FormattedSegment<gst::ClockTime>;
#[derive(Clone)]
pub struct PcmAuthority {
    generation: Arc<()>,
    source: crate::native_epoch::NativeSampleStamp,
    frames: usize,
    start: gst::ClockTime,
    end: gst::ClockTime,
}
pub struct DryPcm {
    pub sample: gst::Sample,
    pub authority: PcmAuthority,
}
struct Expected {
    buffer: gst::Buffer,
    key: DeliveryKey,
    seq: gst::Seqnum,
    segment: PcmSegment,
    before_render: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    pub original_key: DeliveryKey,
    pub original_seq: gst::Seqnum,
    pub prior_end: gst::ClockTime,
    pub source: gst::ClockTime,
    pub running: gst::ClockTime,
}
#[derive(Clone, Default)]
pub struct CutObservation {
    pub status: &'static str,
    pub earliest_ns: u64,
    pub seq: u32,
    pub observed: u32,
    pub before_earliest: u32,
    pub contiguous_or_overlap: u32,
    pub late: u32,
    pub held: u32,
    /// Latest actual native source start/end, running start/end, current clock,
    /// previous submitted source/running end and held source/running cut.
    pub last: Option<[u64; 7]>,
    pub last_held: Option<[u64; 3]>,
}
impl std::fmt::Debug for CutObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CutObservation")
            .field("status", &self.status)
            .field("earliest_ns", &self.earliest_ns)
            .field("seq", &self.seq)
            .field("observed", &self.observed)
            .field("before_earliest", &self.before_earliest)
            .field("contiguous_or_overlap", &self.contiguous_or_overlap)
            .field("late", &self.late)
            .field("held", &self.held)
            .field("last", &self.last)
            .field("last_held", &self.last_held)
            .finish()
    }
}
pub(crate) struct ProtectedMix {
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) stamp: crate::native_epoch::NativeSampleStamp,
    pub(crate) samples: Vec<gst::Sample>,
}
impl ProtectedMix {
    fn contains(&self, key: DeliveryKey, seq: gst::Seqnum, source: gst::ClockTime) -> bool {
        !self.samples.is_empty()
            && self.stamp.key == key
            && self.stamp.segment_seqnum == seq.into_glib()
            && (self.first..=self.last).contains(&source.nseconds())
    }
}
enum SourceFence {
    Monitored(Option<ProtectedMix>),
}
impl SourceFence {
    fn monitored_mut(&mut self) -> Option<&mut Option<ProtectedMix>> {
        match self {
            Self::Monitored(grant) => Some(grant),
        }
    }
    fn covers(&self, key: DeliveryKey, seq: gst::Seqnum, source: gst::ClockTime) -> bool {
        match self {
            Self::Monitored(v) => v.as_ref().is_some_and(|v| v.contains(key, seq, source)),
        }
    }
}
pub(crate) fn owner_can_consume(now: gst::ClockTime, due: gst::ClockTime) -> bool {
    now.checked_add(gst::ClockTime::from_mseconds(2))
        .is_some_and(|t| t < due)
}
struct Request {
    ticket: u64,
    // What the ordinary output would play right after the previous buffer.
    next_sound: Vec<[f32; 2]>,
    fence: SourceFence,
    key: DeliveryKey,
    seq: gst::Seqnum,
    earliest: gst::ClockTime,
    deadline: Instant,
    held: Option<Cut>,
}
type RenderedEnd = (DeliveryKey, gst::Seqnum, gst::ClockTime);
type Prior = (DeliveryKey, gst::Seqnum, gst::ClockTime, gst::ClockTime);
struct Status {
    pause_only: Option<(std::sync::Weak<()>, Prior)>,
    confirmed: Option<RenderedEnd>,
    next_ticket: u64,
    owner: Option<std::thread::Thread>,
    closed: bool,
    prior: Option<(DeliveryKey, gst::Seqnum, gst::ClockTime, gst::ClockTime)>,
    short_unity_prior: bool,
    request: Option<Request>,
    /// The last request got a place for the handover, whether it was used in time or not.
    offered: bool,
    observation: Option<CutObservation>,
    wet_end: Option<gst::ClockTime>,
    output_end: Option<(u64, gst::ClockTime, gst::Clock, gst::ClockTime)>,
    dry_end: Option<gst::ClockTime>,
    ended: bool,
    generation: Arc<()>,
    pending: VecDeque<Expected>,
    ready: VecDeque<gst::Sample>,
    wet: bool,
    sent: Option<(gst::Seqnum, PcmSegment)>,
}

pub struct RetainedPcmPort {
    pub(super) volume: gst::Element,
    pub(super) rate_input: gst::Element,
    wake: Arc<Condvar>,
    need_dry: Arc<std::sync::atomic::AtomicBool>,

    direct_probe: Option<gst::PadProbeId>,
    quantum_probe: Option<(gst::Pad, gst::PadProbeId)>,
    dry_allocation_probe: Option<(gst::Pad, gst::PadProbeId)>,
    journal: Option<pending::Tap>,
    dry: app::AppSink,
    selector: gst::Element,
    direct: gst::Pad,
    alternate: gst::Pad,
    inject: gst::Pad,
    queue: gst::Element,
    terminal: gst::Element,
    wet_tag: gst::Caps,
    expected_key: Authority,
    dispatch: Mutex<()>,
    wet_probe: Option<(gst::Pad, gst::PadProbeId)>,
    state: Arc<Mutex<Status>>,
    sink_probe: Option<(gst::Pad, gst::PadProbeId)>,
}
// The caps filter is a constraint, not the full negotiated format. In
// particular a Windows endpoint may require the current stereo channel mask.
fn negotiated_pcm(
    direct: Option<gst::Caps>,
    sink: Option<gst::Caps>,
) -> Result<gst::Caps, SessionError> {
    direct
        .filter(|current| {
            current.is_fixed()
                && current.is_subset(caps().as_ref())
                && Some(current) == sink.as_ref()
        })
        .ok_or_else(|| native("ordinary audio and terminal do not agree on normalized PCM"))
}

fn matches_buf(a: &gst::BufferRef, b: &gst::BufferRef) -> bool {
    a.n_memory() == 1
        && b.n_memory() == 1
        && std::ptr::eq(a.peek_memory(0), b.peek_memory(0))
        && a.size() == b.size()
        && a.pts() == b.pts()
        && a.duration() == b.duration()
        && a.offset() == b.offset()
        && a.offset_end() == b.offset_end()
}
fn has_wet_tag(buffer: &gst::BufferRef) -> bool {
    buffer.iter_meta::<gst::ReferenceTimestampMeta>().any(|m| {
        m.reference()
            .structure(0)
            .is_some_and(|s| s.name() == WET_TAG)
    })
}
fn rendered(e: &gst::Element) -> Option<u64> {
    e.property::<gst::Structure>("stats")
        .get::<u64>("rendered")
        .ok()
}
#[derive(Clone)]
pub struct PcmHandle {
    port: std::sync::Weak<RetainedPcmPort>,
}
impl PcmHandle {
    fn port(&self) -> Result<Arc<RetainedPcmPort>, SessionError> {
        let p = self
            .port
            .upgrade()
            .ok_or_else(|| native("audio graph retired"))?;
        if p.state.lock().map_err(native)?.closed {
            return Err(native("audio graph retired"));
        }
        Ok(p)
    }
    pub fn set_owner_thread(&self, thread: std::thread::Thread) -> Result<(), SessionError> {
        let p = self.port()?;
        p.state.lock().map_err(native)?.owner = Some(thread);
        Ok(())
    }
    /// One-shot request for dry source supply when the caller has insufficient material.
    pub fn request_dry_wake(&self) -> Result<(), SessionError> {
        let p = self.port()?;
        p.need_dry.store(true, std::sync::atomic::Ordering::Release);
        if (p.dry.current_level_buffers() > 0 || p.dry.is_eos())
            && p.need_dry.swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            signal(&*p.state.lock().map_err(native)?);
        }
        Ok(())
    }
    // One-shot like the foreground wait, but never re-arm a drained port.
    // An EOS racing this request can signal once, not on every passive turn.
    pub fn wake_passive_supply(&self) -> Result<(), SessionError> {
        let port = self.port()?;
        if !port.dry.is_eos() {
            self.request_dry_wake()?;
        }
        Ok(())
    }
    pub fn dry_sink(&self) -> Result<gst::Element, SessionError> {
        Ok(self.port()?.dry.clone().upcast())
    }
    pub fn pull_dry(&self) -> Result<Option<DryPcm>, SessionError> {
        self.port()?.pull_dry()
    }
    /// A real ordinary buffer established the predecessor for an admission.
    /// Actual reservation still checks the epoch, deadline and next native buffer.
    pub fn ordinary_reservation_lead(&self, key: DeliveryKey, seq: gst::Seqnum) -> Option<u64> {
        let port = self.port.upgrade()?;
        let state = port.state.lock().ok()?;
        (!state.closed
            && !state.ended
            && !state.wet
            && state.request.is_none()
            && state.prior.is_some_and(|(k, q, _, _)| k == key && q == seq)
            && (port.expected_key)(seq) == Some(key))
        .then_some(if state.short_unity_prior {
            // Request the next boundary outside the existing 14ms active refill.
            // Actual admission still requires the preceding ordinary sample, a
            // matching grant and a future, renderable cut at both ends.
            14_000_000
        } else {
            42_000_000
        })
    }
    pub(crate) fn reserve_covered(
        &self,
        key: DeliveryKey,
        seq: gst::Seqnum,
        earliest: gst::ClockTime,
        deadline: Instant,
        coverage: Option<ProtectedMix>,
    ) -> Result<(), SessionError> {
        self.port()?.reserve_inner(
            key,
            seq,
            earliest,
            deadline,
            SourceFence::Monitored(coverage),
        )
    }
    pub fn cut_missed(&self, cut: &Cut) -> bool {
        self.port.upgrade().is_some_and(|p| p.cut_missed(cut))
    }
    /// The output has started over since this source was granted.
    pub fn retired(&self, source: &PcmAuthority) -> bool {
        self.port().is_ok_and(|p| {
            p.state
                .lock()
                .is_ok_and(|s| !Arc::ptr_eq(&s.generation, &source.generation))
        })
    }

    pub fn replaced_sound(&self, cut: &Cut) -> Vec<[f32; 2]> {
        self.port
            .upgrade()
            .map(|p| p.replaced_sound(cut))
            .unwrap_or_default()
    }

    pub fn held_cut(&self) -> Option<Cut> {
        self.port().ok()?.held_cut()
    }
    /// The output had a place for the last requested handover, used in time or not.
    pub fn cut_offered(&self) -> bool {
        (self.port()).is_ok_and(|p| p.state.lock().is_ok_and(|s| s.offered))
    }
    pub fn cancel_cut(&self) {
        if let Ok(p) = self.port() {
            p.cancel_cut()
        }
    }
    pub fn finish_drain(&self) -> Result<(), SessionError> {
        self.port()?.finish_drain()
    }
    /// Combined native writes and rendered-but-unclaimed samples use one finite quota.
    /// A positive count is advisory; submit still authenticates the grant and full buffer.
    pub fn available_receipt_slots(&self) -> Result<usize, SessionError> {
        let port = self
            .port
            .upgrade()
            .ok_or_else(|| native("audio receipt owner retired"))?;
        let state = port.state.lock().map_err(native)?;
        if state.closed {
            return Err(native("audio receipt owner closed"));
        }
        if state.ended {
            return Err(native("audio receipt owner ended"));
        }
        let receipts = 8usize.saturating_sub(state.pending.len() + state.ready.len());
        // On a busy computer the queue may not have handed over even the first piece yet.
        Ok(receipts.min(port.queue_room()))
    }
    /// Position of the original clocked output, bounded by the current native sample.
    pub fn ordinary_position(&self, key: DeliveryKey) -> Option<Duration> {
        let port = self.port().ok()?;
        let generation = {
            let state = port.state.lock().ok()?;
            if state.wet || state.closed {
                return None;
            }
            state.generation.clone()
        };
        let position = port.original_cursor(key)?;
        let state = port.state.lock().ok()?;
        (!state.closed && !state.wet && Arc::ptr_eq(&generation, &state.generation))
            .then_some(Duration::from_nanos(position.nseconds()))
    }
    #[allow(clippy::too_many_arguments)]
    pub fn send_span(
        &self,
        source: &PcmAuthority,
        key: DeliveryKey,
        seq: gst::Seqnum,
        seg: &PcmSegment,
        b: &gst::Buffer,
        source_start: gst::ClockTime,
        source_end: gst::ClockTime,
    ) -> Result<(), SessionError> {
        self.port()?
            .submit(source, key, seq, seg, b, Some(source_start), source_end)
    }
    pub fn poll_rendered(&self) -> Result<Option<gst::Sample>, SessionError> {
        self.port()?.poll_rendered()
    }
}
impl RetainedPcmPort {
    fn queue_room(&self) -> usize {
        7usize.saturating_sub(self.queue.property::<u32>("current-level-buffers") as usize)
    }
    fn original_cursor(&self, key: DeliveryKey) -> Option<gst::ClockTime> {
        use app::gst_base::{BaseSink, prelude::BaseSinkExt};
        let sink = self.terminal.dynamic_cast_ref::<BaseSink>()?;
        let pipeline = sink.parent()?.downcast::<gst::Pipeline>().ok()?;
        let state = pipeline.current_state();
        if !sink.is_sync()
            || sink.max_bitrate() != 0
            || !matches!(state, gst::State::Paused | gst::State::Playing)
            || pipeline.pending_state() != gst::State::VoidPending
        {
            return None;
        }
        let pad = sink.static_pad("sink")?;
        let event = pad.sticky_event::<gst::event::Segment>(0)?;
        let seq = event.seqnum();
        if (self.expected_key)(seq) != Some(key) {
            return None;
        }
        let sample = sink.last_sample()?;
        let stamp = crate::native_epoch::sample_stamp(&sample)?;
        let buffer = sample.buffer()?;
        let native = event.segment().downcast_ref::<gst::ClockTime>()?;
        let received = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
        let mut mapping = received.clone();
        mapping.set_position(native.position());
        if stamp.key != key
            || stamp.segment_seqnum != seq.into_glib()
            || has_wet_tag(buffer)
            || &mapping != native
            || native.rate() <= 0.0
            || native.applied_rate() <= 0.0
        {
            return None;
        }
        let pts = buffer.pts()?;
        let end = pts.checked_add(buffer.duration()?)?;
        let (begin, finish) = native.clip(pts, end)?;
        let (begin, finish) = (begin?, finish?);
        let first = native.to_running_time(begin)?;
        let last = native.to_running_time(finish)?;
        if first >= last {
            return None;
        }
        // start_time is GStreamer's frozen running time for PAUSED. A freshly
        // sought segment may have its first genuine preroll at that origin.
        let base = pipeline.base_time();
        let clock = pipeline.clock();
        let running = if state == gst::State::Paused {
            pipeline.start_time()?
        } else {
            let clock = clock.as_ref()?;
            if sink.clock().as_ref() != Some(clock) || sink.base_time() != base {
                return None;
            }
            clock.time().checked_sub(base?)?
        };
        // Invert the existing BaseSink presentation adjustment: add latency,
        // apply signed ts-offset, then subtract render delay. A zero clamp in
        // the native scheduling equation cannot advance past real sample data.
        let corrected = (i128::from(running.nseconds())
            + i128::from(sink.render_delay().nseconds())
            - i128::from(sink.ts_offset())
            - i128::from(sink.latency().nseconds()))
        .clamp(i128::from(first.nseconds()), i128::from(last.nseconds()));
        let current = gst::ClockTime::from_nseconds(u64::try_from(corrected).ok()?);
        let media = native.to_stream_time(native.position_from_running_time(current)?)?;
        (pipeline.current_state() == state
            && pipeline.pending_state() == gst::State::VoidPending
            && pipeline.base_time() == base
            && pipeline.clock() == clock
            && pad.sticky_event::<gst::event::Segment>(0)?.seqnum() == seq
            && (self.expected_key)(seq) == Some(key))
        .then_some(media)
    }
    /// The retained input is a downstream-only, already mixed branch. Keep the
    /// original media reader as the sole recipient of the ordinary upstream seek.
    pub(super) fn seek_original(&self, event: &gst::Event) -> bool {
        self.direct.push_event(event.clone())
    }
    pub fn handle(self: &Arc<Self>) -> PcmHandle {
        PcmHandle {
            port: Arc::downgrade(self),
        }
    }
    pub(super) fn close(&self) {
        self.need_dry
            .store(false, std::sync::atomic::Ordering::Release);
        let _dispatch = self.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        self.dry.set_leaky_type(app::AppLeakyType::Downstream);
        if let Ok(mut state) = self.state.lock() {
            signal(&state);
            state.owner = None;
            state.confirmed = None;
            state.closed = true;
            if let Some(t) = &self.journal {
                t.reset(true);
            }
            state.request = None;
            state.pending.clear();
            state.ready.clear();
            state.generation = Arc::new(());
            self.wake.notify_all();
        }
    }

    pub(super) fn install(
        pipeline: &gst::Pipeline,
        volume: &gst::Element,
        tempo: &gst::Element,
        normalized: &gst::Element,
        terminal: &gst::Element,
        epoch: &Epoch,
    ) -> Result<Self, SessionError> {
        let tee = element("tee")?;
        let rate_input = element("identity")?;
        let rate_queue = element("queue")?;
        let final_queue = element("queue")?;
        let dry_queue = element("queue")?;
        let dry_format = element("capsfilter")?;
        dry_format.set_property("caps", caps());
        install_final_clip(&dry_format)?;
        let selector = element("input-selector")?;
        selector.set_property("sync-streams", false);
        let entry = element("identity")?;
        entry.set_property("silent", true);
        let queue = element("queue")?;
        let dry = app::AppSink::builder()
            .sync(false)
            .async_(false)
            .max_buffers(32)
            .max_bytes(1024 * 1024)
            .leaky_type(app::AppLeakyType::Downstream)
            .wait_on_eos(false)
            .caps(&caps())
            .build();
        dry.set_property("enable-last-sample", false);
        pipeline
            .add_many([
                &tee,
                &rate_queue,
                &final_queue,
                &dry_queue,
                &rate_input,
                &dry_format,
                &selector,
                &entry,
                &queue,
                dry.upcast_ref(),
            ])
            .map_err(native)?;
        // The graph applies broad queue defaults on insertion. Bound this owned leg afterwards.
        queue.set_property("max-size-buffers", 8u32);
        queue.set_property("max-size-bytes", 1_048_576u32);
        queue.set_property("max-size-time", 250_000_000u64);
        // Each tee leg needs its own scheduling boundary for PAUSED preroll.
        // Even an async=false dry BaseSink may block its first chain until PLAYING.
        dry_queue.set_property("max-size-buffers", 16u32);
        dry_queue.set_property("max-size-time", 160_000_000u64);
        dry_queue.set_property("max-size-bytes", 65536u32);
        // Keep the original and retained paths independently bounded. The
        // serialized ordinary reservation is after its last queue, so submitted
        // original PCM cannot sit between the accepted cut and the real sink.
        final_queue.set_property("max-size-buffers", 2u32);
        final_queue.set_property("max-size-bytes", 131072u32);
        final_queue.set_property("max-size-time", 60_000_000u64);
        rate_queue.set_property("max-size-buffers", 16u32);
        rate_queue.set_property("max-size-bytes", 524288u32);
        rate_queue.set_property("max-size-time", 160_000_000u64);
        let direct = selector
            .request_pad_simple("sink_%u")
            .ok_or_else(|| native("retained ordinary audio input absent"))?;
        let alternate = selector
            .request_pad_simple("sink_%u")
            .ok_or_else(|| native("retained PCM input absent"))?;
        // This monitor reads fixed system-memory PCM and needs no allocator or pool.
        // A serialized allocation query queued behind its paused preroll would block
        // the mixer before the real sink gets enough PCM to preroll its tempo processor.
        let dry_input = dry_queue
            .static_pad("sink")
            .ok_or_else(|| native("retained dry queue has no input"))?;
        let monitor_format = caps();
        let allocation = dry_input
            .add_probe(
                gst::PadProbeType::QUERY_DOWNSTREAM | gst::PadProbeType::PUSH,
                move |_, info| {
                    if let Some(gst::QueryView::Allocation(query)) = info.query().map(|q| q.view())
                        && query.get().0.is_some_and(|caps| {
                            caps.is_fixed() && caps.is_subset(monitor_format.as_ref())
                        })
                    {
                        return gst::PadProbeReturn::Handled;
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| native("retained dry allocation negotiation unavailable"))?;
        volume.link(&tee).map_err(native)?;
        gst::Element::link_many([&tee, &dry_queue, &dry_format, dry.upcast_ref()])
            .map_err(native)?;
        gst::Element::link_many([&tee, &rate_queue, &rate_input, tempo]).map_err(native)?;
        normalized.link(&final_queue).map_err(native)?;
        final_queue
            .static_pad("src")
            .ok_or_else(|| native("missing ordinary output queue pad"))?
            .link(&direct)
            .map_err(native)?;
        entry.link(&queue).map_err(native)?;
        queue
            .static_pad("src")
            .ok_or_else(|| native("retained PCM queue has no source"))?
            .link(&alternate)
            .map_err(native)?;
        selector.link(terminal).map_err(native)?;
        selector.set_property("active-pad", &direct);
        epoch.attach(dry.upcast_ref())?;
        let journal = pending::Tap::install(&dry)?;
        let state = Arc::new(Mutex::new(Status {
            pause_only: None,
            confirmed: None,
            next_ticket: 0,
            owner: None,
            closed: false,
            generation: Arc::new(()),
            pending: VecDeque::new(),
            ready: VecDeque::new(),
            wet: false,
            sent: None,
            prior: None,
            short_unity_prior: false,
            request: None,
            offered: false,
            observation: None,
            wet_end: None,
            output_end: None,
            dry_end: None,
            ended: false,
        }));
        let need_dry = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let interested = need_dry.clone();
        let listener = state.clone();
        let notify_dry = move || {
            if interested.swap(false, std::sync::atomic::Ordering::AcqRel)
                && let Ok(s) = listener.lock()
            {
                signal(&s);
            }
        };
        let ended = notify_dry.clone();
        // This AppSink belongs to the dry input. The actual user's output
        // callbacks remain exclusively under the capture/device owner.
        dry.set_callbacks(
            app::AppSinkCallbacks::builder()
                .new_sample(move |_| {
                    notify_dry();
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos(move |_| ended())
                .build(),
        );
        let wake = Arc::new(Condvar::new());
        let ordinary_src = normalized
            .static_pad("src")
            .ok_or_else(|| native("ordinary PCM output pad gone"))?;
        let quantum_probe = quantum::install(&ordinary_src)?;
        let direct_probe = observe_ordinary(
            &direct,
            pipeline,
            state.clone(),
            wake.clone(),
            epoch.segment_authority(),
        )?;
        // A superseded packet that was already in the bounded queue must still
        // match a live admission at the last owned push boundary.
        let wet_pad = queue
            .static_pad("src")
            .ok_or_else(|| native("retained output pad absent"))?;
        let enabled = state.clone();
        let pass = wet_pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, i| {
                if let Some(b) = i.buffer()
                    && let Ok(s) = enabled.lock()
                    && !s.closed
                    && s.wet
                    && s.pending.iter().any(|w| matches_buf(&w.buffer, b))
                {
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            })
            .ok_or_else(|| native("retained write fence absent"))?;
        let expected = state.clone();
        let weak = terminal.downgrade();
        let pad = terminal
            .static_pad("sink")
            .ok_or_else(|| native("retained terminal input absent"))?;
        let probe = pad
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |pad, i| {
                    let mut observe_completion = false;
                    if let Some(e) = weak.upgrade()
                        && let Ok(mut locked) = expected.lock()
                    {
                        if let Some(b) = i.buffer()
                            && has_wet_tag(b)
                            && (locked.closed
                                || !locked.pending.iter().any(|w| matches_buf(&w.buffer, b)))
                        {
                            return gst::PadProbeReturn::Drop;
                        }
                        harvest(&e, &mut locked);
                        if let Some(buf) = i.buffer()
                            && let Some(wanted) = locked
                                .pending
                                .iter_mut()
                                .find(|w| matches_buf(&w.buffer, buf))
                            && pad
                                .sticky_event::<gst::event::Segment>(0)
                                .is_some_and(|ev| {
                                    ev.seqnum() == wanted.seq
                                        && ev.segment().downcast_ref::<gst::ClockTime>()
                                            == Some(&wanted.segment)
                                })
                        {
                            wanted.before_render = rendered(&e);
                            observe_completion =
                                wanted.before_render.is_some() && locked.owner.is_some();
                        }
                    }
                    if observe_completion && let Some(peer) = pad.peer() {
                        let terminal = weak.clone();
                        let status = expected.clone();
                        // The source pad is currently inside its push to the final sink.
                        // Upon its return record only a successful native render. An
                        // unusually early idle callback cannot manufacture a receipt.
                        peer.add_probe(gst::PadProbeType::IDLE, move |_, _| {
                            if let Some(e) = terminal.upgrade()
                                && let Ok(mut s) = status.lock()
                            {
                                harvest(&e, &mut s);
                            }
                            gst::PadProbeReturn::Remove
                        });
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| native("retained terminal observation unavailable"))?;
        terminal.set_property("enable-last-sample", true);
        let inject = entry
            .static_pad("src")
            .ok_or_else(|| native("missing retained source pad"))?;
        Ok(Self {
            volume: volume.clone(),
            rate_input,
            wake,

            direct_probe: Some(direct_probe),
            quantum_probe: Some((ordinary_src, quantum_probe)),
            dry_allocation_probe: Some((dry_input, allocation)),
            dry,
            journal,
            need_dry,
            selector,
            direct,
            alternate,
            inject,
            queue,
            terminal: terminal.clone(),
            wet_tag: gst::Caps::new_empty_simple(WET_TAG),
            dispatch: Mutex::new(()),
            wet_probe: Some((wet_pad, pass)),
            expected_key: epoch.segment_authority(),
            state,
            sink_probe: Some((pad, probe)),
        })
    }

    fn reserve_inner(
        &self,
        key: DeliveryKey,
        seq: gst::Seqnum,
        earliest: gst::ClockTime,
        deadline: Instant,
        fence: SourceFence,
    ) -> Result<(), SessionError> {
        let now = Instant::now();
        if deadline <= now
            || deadline.duration_since(now) > Duration::from_millis(250)
            || (self.expected_key)(seq) != Some(key)
        {
            return Err(native("invalid ordinary cut deadline or epoch"));
        }
        let mut s = self.state.lock().map_err(native)?;
        if s.wet || s.request.is_some() || !s.prior.is_some_and(|(k, q, _, _)| k == key && q == seq)
        {
            return Err(native(
                "no active original audio extent or cut already armed",
            ));
        }
        s.observation = Some(CutObservation {
            status: "armed",
            earliest_ns: earliest.nseconds(),
            seq: seq.into_glib(),
            ..Default::default()
        });
        let ticket = s
            .next_ticket
            .checked_add(1)
            .ok_or_else(|| native("native cut request counter exhausted"))?;
        s.next_ticket = ticket;
        s.offered = false;
        s.request = Some(Request {
            ticket,
            next_sound: Vec::new(),
            fence,
            key,
            seq,
            earliest,
            deadline,
            held: None,
        });
        Ok(())
    }
    pub fn held_cut(&self) -> Option<Cut> {
        let s = self.state.lock().ok()?;
        let r = s.request.as_ref()?;
        (Instant::now() < r.deadline)
            .then(|| r.held.clone())
            .flatten()
    }
    /// The ordinary sound that this held cut replaces, for a join without a break.
    pub fn replaced_sound(&self, cut: &Cut) -> Vec<[f32; 2]> {
        self.state
            .lock()
            .ok()
            .and_then(|mut s| {
                let r = s.request.as_mut()?;
                (r.held.as_ref() == Some(cut)).then(|| std::mem::take(&mut r.next_sound))
            })
            .unwrap_or_default()
    }
    /// The hold ran out before this cut could be used. Its request is still armed,
    /// so the next ordinary buffer will be offered.
    pub fn cut_missed(&self, cut: &Cut) -> bool {
        let late = self
            .terminal
            .current_running_time()
            .is_none_or(|now| now >= cut.running);
        self.state.lock().is_ok_and(|s| {
            s.request.as_ref().is_some_and(|r| {
                Instant::now() < r.deadline && (late || r.held.as_ref() != Some(cut))
            })
        })
    }
    pub fn cancel_cut(&self) {
        if let Ok(mut s) = self.state.lock() {
            if s.request.is_some()
                && let Some(d) = s.observation.as_mut()
            {
                d.status = "cancelled by owner";
            }
            s.request = None;
            if let Some(t) = &self.journal {
                t.cancel();
            }
            signal(&s);
            self.wake.notify_all();
        }
    }
    fn finish_drain(&self) -> Result<(), SessionError> {
        let _dispatch = self
            .dispatch
            .try_lock()
            .map_err(|_| native("wet submission is in progress"))?;
        let eos = self
            .dry
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Eos>(0))
            .ok_or_else(|| native("original dry stream has not ended"))?;
        {
            let state = self.state.lock().map_err(native)?;
            if state.closed
                || state.ended
                || !state.wet
                || !self.dry.is_eos()
                || state.dry_end.is_none()
                || state.dry_end != state.wet_end
            {
                return Err(native(
                    "original audio not completely dispatched to the final sink",
                ));
            }
        }
        if !self.inject.push_event(eos) {
            return Err(native("original audio end rejected by retained output"));
        }
        self.state.lock().map_err(native)?.ended = true;
        Ok(())
    }
    pub fn pull_dry(&self) -> Result<Option<DryPcm>, SessionError> {
        let mut state = self.state.lock().map_err(native)?;
        if state.closed {
            return Err(native("audio graph retired"));
        }
        // A deferred successor is still the original native sample. Recheck
        // its segment and generation in validate_dry before admitting it.
        let deferred = match &self.journal {
            Some(j) => j.take_deferred(
                state
                    .request
                    .as_ref()
                    .filter(|r| {
                        Instant::now() < r.deadline && matches!(r.fence, SourceFence::Monitored(_))
                    })
                    .map(|r| r.ticket),
            )?,
            None => None,
        };
        let Some(sample) = deferred.or_else(|| self.dry.try_pull_sample(gst::ClockTime::ZERO))
        else {
            return Ok(None);
        };
        let original = self.validate_dry(&state, sample)?;
        state.dry_end = Some(original.authority.end);
        Ok(Some(original))
    }
    fn validate_dry(&self, state: &Status, sample: gst::Sample) -> Result<DryPcm, SessionError> {
        let source = crate::native_epoch::sample_stamp(&sample)
            .ok_or_else(|| native("dry PCM source stamp absent"))?;
        let current = self
            .dry
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
            .ok_or_else(|| native("dry PCM segment absent"))?;
        if current.seqnum().into_glib() != source.segment_seqnum
            || current.segment()
                != sample
                    .segment()
                    .ok_or_else(|| native("dry PCM source time missing"))?
        {
            return Err(native(
                "dry PCM no longer belongs to current source segment",
            ));
        }
        let seg = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or_else(|| native("dry PCM has no TIME segment"))?;
        let b = sample.buffer().ok_or_else(|| native("dry PCM is empty"))?;
        let pts = b.pts().ok_or_else(|| native("dry PCM PTS absent"))?;
        let end = pts
            .checked_add(
                b.duration()
                    .ok_or_else(|| native("dry PCM duration absent"))?,
            )
            .ok_or_else(|| native("dry PCM extent overflow"))?;
        let start = seg
            .to_stream_time(pts)
            .ok_or_else(|| native("dry PCM start unmapped"))?;
        let end = seg
            .to_stream_time(end)
            .ok_or_else(|| native("dry PCM end unmapped"))?;
        let authority = PcmAuthority {
            frames: b.size() / 8,
            start,
            end,
            generation: state.generation.clone(),
            source,
        };
        Ok(DryPcm { sample, authority })
    }

    /// The session must have admitted the exact target key/sequence before issuing this call.
    /// A successful push is not a presentation receipt. Only poll_rendered can provide one.
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &self,
        source: &PcmAuthority,
        key: DeliveryKey,
        seq: gst::Seqnum,
        seg: &PcmSegment,
        b: &gst::Buffer,
        discrete_start: Option<gst::ClockTime>,
        source_end: gst::ClockTime,
    ) -> Result<(), SessionError> {
        let _dispatch = self
            .dispatch
            .try_lock()
            .map_err(|_| native("another native PCM submission or shutdown is in progress"))?;
        if source.source.key.session != key.session
            || (self.expected_key)(seq) != Some(key)
            || (source.source.key == key && source.source.segment_seqnum != seq.into_glib())
        {
            return Err(native("retained PCM key or terminal sequence is obsolete"));
        }
        let pts = b
            .pts()
            .ok_or_else(|| native("retained PCM has no timestamp"))?;
        let len = b.size();
        let samples = len / 8;
        let end_pts = b
            .duration()
            .and_then(|d| pts.checked_add(d))
            .ok_or_else(|| native("retained end timestamp unavailable"))?;
        let mapped_start = seg
            .to_stream_time(pts)
            .ok_or_else(|| native("retained media start unmapped"))?;
        let mapped_end = seg
            .to_stream_time(end_pts)
            .ok_or_else(|| native("retained media end unmapped"))?;
        let running = seg
            .to_running_time(pts)
            .ok_or_else(|| native("retained running start unmapped"))?;
        let run_end = seg
            .to_running_time(end_pts)
            .ok_or_else(|| native("retained running end unmapped"))?;
        if seg.rate() != 1.
            || !(0.1..=2.).contains(&seg.applied_rate())
            || run_end.checked_sub(running) != b.duration()
        {
            return Err(native(
                "retained packet does not follow the real device sample clock",
            ));
        }
        let source_start = discrete_start.unwrap_or(mapped_start);
        let sample = 1_000_000_000. / 48_000.;
        let (nearest, tolerance) = if discrete_start.is_some() {
            // It starts at the nearest sample of the file. Below half speed, one of the output
            // is shorter than the half sample that this can be away.
            let output = seg.applied_rate() * sample;
            let nearest = output.max(sample / 2.);
            (nearest.ceil() as u64 + 1, output.ceil() as u64 + 1)
        } else {
            (0, 0)
        };
        if mapped_start.nseconds().abs_diff(source_start.nseconds()) > nearest
            || mapped_end.nseconds().abs_diff(source_end.nseconds()) > tolerance
        {
            return Err(native(format!(
                "discrete source extent differs from output segment projection: mapped_start_ns={} source_start_ns={} mapped_end_ns={} source_end_ns={} allowed_ns={} rate={} output_offset={} output_offset_end={} pts_ns={} duration_ns={} segment_start_ns={:?} segment_time_ns={:?} segment_base_ns={:?} grant_start_ns={} grant_end_ns={}",
                mapped_start.nseconds(),
                source_start.nseconds(),
                mapped_end.nseconds(),
                source_end.nseconds(),
                nearest,
                seg.applied_rate(),
                b.offset(),
                b.offset_end(),
                pts.nseconds(),
                (end_pts - pts).nseconds(),
                seg.start().map(|v| v.nseconds()),
                seg.time().map(|v| v.nseconds()),
                seg.base().map(|v| v.nseconds()),
                source.start.nseconds(),
                source.end.nseconds()
            )));
        }
        let clock = self
            .terminal
            .clock()
            .ok_or_else(|| native("original audio output clock absent"))?;
        let base = self
            .terminal
            .base_time()
            .ok_or_else(|| native("original audio clock base absent"))?;
        if len == 0
            || len > 1_048_576
            || !len.is_multiple_of(8)
            || b.n_memory() != 1
            || b.offset_end().checked_sub(b.offset()) != Some(samples as u64)
            || b.duration().is_none_or(|d| {
                d.nseconds()
                    .abs_diff((samples as u64) * 1_000_000_000 / 48_000)
                    > 1
            })
            || seg.to_running_time(pts).is_none()
            || seg.to_stream_time(pts).is_none()
            || !b
                .map_readable()
                .map_err(native)?
                .as_slice()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|v| {
                    let s = f32::from_le_bytes(*v);
                    s.is_finite() && s.abs() <= 1.
                })
        {
            return Err(native("retained PCM layout or normalized extent differs"));
        }
        if self.queue_room() == 0
            || u64::from(self.queue.property::<u32>("current-level-bytes"))
                .saturating_add(len as u64)
                > 1_048_576
            || self.queue.property::<u64>("current-level-time") >= 240_000_000
        {
            return Err(native("retained PCM queue is full"));
        }
        let mut outgoing = b.copy();
        gst::ReferenceTimestampMeta::add(outgoing.make_mut(), &self.wet_tag, pts, None);
        if !matches_buf(b, &outgoing) {
            return Err(native("retained PCM memory cannot be shared safely"));
        }
        let (first, newseg) = {
            let mut state = self.state.lock().map_err(native)?;
            if state.closed {
                return Err(native("retained PCM owner closed"));
            }
            if state.ended {
                return Err(native("retained PCM owner already ended"));
            }
            if !Arc::ptr_eq(&state.generation, &source.generation) {
                return Err(native(
                    "retained PCM grant is from an expired graph generation",
                ));
            }
            let pending = state.pending.len();
            let ready = state.ready.len();
            let retained_bytes = state
                .pending
                .iter()
                .map(|p| p.buffer.size())
                .chain(
                    state
                        .ready
                        .iter()
                        .filter_map(|s| s.buffer().map(|b| b.size())),
                )
                .sum::<usize>();
            if pending + ready >= 8 {
                return Err(native(format!(
                    "retained PCM receipt count reached capacity: pending={pending} ready={ready} retained_bytes={retained_bytes} packet_bytes={len}"
                )));
            }
            if retained_bytes.saturating_add(len) > 1_048_576 {
                return Err(native(format!(
                    "retained PCM receipt byte limit: pending={pending} ready={ready} retained_bytes={retained_bytes} packet_bytes={len}"
                )));
            }
            if let Some((off, prev, c, b0)) = &state.output_end
                && (*off != b.offset() || *prev != running || *c != clock || *b0 != base)
            {
                return Err(native(format!(
                    "native output discontinuity offset expected={} actual={} running_ns expected={} actual={} clock_same={} base_ns expected={} actual={} actual_pts_ns={} mapped_source_ns={} discrete_source_ns={}",
                    off,
                    b.offset(),
                    prev.nseconds(),
                    running.nseconds(),
                    *c == clock,
                    b0.nseconds(),
                    base.nseconds(),
                    pts.nseconds(),
                    mapped_start.nseconds(),
                    source_start.nseconds()
                )));
            }
            if state
                .sent
                .as_ref()
                .is_some_and(|(q, old)| *q == seq && old != seg)
            {
                return Err(native(
                    "cannot replace source mapping without a real successor segment",
                ));
            }
            let first = state.sent.is_none();
            if source_start < source.start || source_start >= source.end {
                return Err(native("dry source does not contain this processed cut"));
            }
            if source_end <= source_start {
                return Err(native("empty source interval"));
            }
            if first {
                let request = state
                    .request
                    .as_ref()
                    .ok_or_else(|| native("ordinary audio has no cut reservation"))?;
                let cut = request.held.as_ref().ok_or_else(|| {
                    native("ordinary audio has not reached the reserved boundary")
                })?;
                if Instant::now() >= request.deadline
                    || cut.source != mapped_start
                    || (discrete_start.is_some()
                        && !nearest_source_sample(
                            source.start.nseconds(),
                            source.frames,
                            cut.source.nseconds(),
                            source_start.nseconds(),
                        ))
                    || cut.running != running
                    || cut.original_key != source.source.key
                    || cut.original_seq.into_glib() != source.source.segment_seqnum
                    || self
                        .terminal
                        .current_running_time()
                        .is_none_or(|now| now >= running)
                {
                    return Err(native(
                        "original-to-processed cut is late, stale, or discontinuous",
                    ));
                }
            } else if state.wet_end != Some(source_start) {
                return Err(native("processed source extent is discontinuous"));
            }
            let newseg = state.sent.as_ref() != Some(&(seq, seg.clone()));
            state.pending.push_back(Expected {
                buffer: b.clone(),
                key,
                seq,
                segment: seg.clone(),
                before_render: None,
            });

            (first, newseg)
        };
        let submit = (|| {
            if first {
                let current = negotiated_pcm(
                    self.direct.current_caps(),
                    self.terminal
                        .static_pad("sink")
                        .and_then(|p| p.current_caps()),
                )?;
                if !self
                    .inject
                    .push_event(gst::event::StreamStart::new("tibro-retained-mixed-pcm"))
                    || !self.inject.push_event(gst::event::Caps::new(&current))
                {
                    return Err(native("retained terminal format refused"));
                }
            }
            if newseg
                && !self
                    .inject
                    .push_event(gst::event::Segment::builder(seg).seqnum(seq).build())
            {
                return Err(native("retained terminal segment refused"));
            }

            {
                let mut state = self.state.lock().map_err(native)?;
                if first
                    && (!state.request.as_ref().is_some_and(|r| {
                        Instant::now() < r.deadline
                            && r.held
                                .as_ref()
                                .is_some_and(|c| Some(c.running) == seg.to_running_time(pts))
                    }) || self
                        .terminal
                        .current_running_time()
                        .is_none_or(|now| now >= seg.to_running_time(pts).unwrap()))
                {
                    return Err(native(
                        "serialized cut expired before selecting processed audio",
                    ));
                }
                self.selector.set_property("active-pad", &self.alternate);
                if let Some(t) = &self.journal {
                    t.reset(true);
                }
                self.dry.set_leaky_type(app::AppLeakyType::None);
                state.wet = true;
                state.request = None;
                state.wet_end = Some(source_end);
                state.output_end = Some((b.offset_end(), run_end, clock, base));
                self.wake.notify_all();
            }
            self.inject.push(outgoing).map_err(native)?;
            self.state.lock().map_err(native)?.sent = Some((seq, seg.clone()));
            Ok(())
        })();
        if submit.is_err() {
            let mut state = self.state.lock().map_err(native)?;
            if first && !state.wet {
                // Nothing was handed over. The ordinary sound goes on, and so may the request.
                state.pending.pop_back();
            } else {
                drop(state);
                self.invalidate_locked()?;
            }
        }
        submit
    }

    pub fn poll_rendered(&self) -> Result<Option<gst::Sample>, SessionError> {
        let mut state = self.state.lock().map_err(native)?;
        harvest(&self.terminal, &mut state);
        Ok(state.ready.pop_front())
    }

    /// Whether a jump can flush this output. While the branch of a speed change plays, stopping it
    /// brings the ordinary one back. After a pause it holds the output, and only READY frees that.
    pub(super) fn can_flush(&self) -> Result<bool, SessionError> {
        let state = self.state.lock().map_err(native)?;
        Ok(!state.closed
            && !state.ended
            && state.request.is_none()
            && (state.wet
                || self.selector.property::<Option<gst::Pad>>("active-pad")
                    == Some(self.direct.clone())))
    }
    pub(super) fn invalidate(&self, next: gst::State) -> Result<(), SessionError> {
        let _dispatch = self.dispatch.lock().map_err(native)?;
        // Below PAUSED the pipeline stops every element itself, the output first. Stopping the
        // queue here would wait for an output whose device is gone.
        self.retire_locked(next < gst::State::Paused, None)
            .map(|_| ())
    }
    fn invalidate_locked(&self) -> Result<(), SessionError> {
        self.retire_locked(false, None).map(|_| ())
    }

    // Only for a confirmed processed mix with a frozen cursor and a mandatory
    // source restore before Play. Revoke submissions and queued packets
    // as usual. Keep the selected leg connected until READY or shutdown.
    pub(crate) fn pause_processed(
        &self,
        pipeline: &gst::Pipeline,
        key: DeliveryKey,
    ) -> Result<bool, SessionError> {
        let _dispatch = self.dispatch.lock().map_err(native)?;
        let Some((seq, segment)) = ({
            let state = self.state.lock().map_err(native)?;
            if !state.wet || state.closed || state.request.is_some() || state.ended {
                return Ok(false);
            }
            state.sent.clone()
        }) else {
            return Ok(false);
        };
        if (self.expected_key)(seq) != Some(key) {
            return Ok(false);
        }
        let confirmed = self.retire_locked(true, None)?;
        pipeline.set_state(gst::State::Paused).map_err(native)?;
        let (status, current, pending) = self.terminal.state(gst::ClockTime::ZERO);
        status.map_err(native)?;
        if current == gst::State::Playing && pending == gst::State::Paused {
            // A serialized zero-duration boundary supplies no PCM, neither
            // a delivery receipt nor additional media time. Use the real
            // last rendered sample, never a speculative queued timestamp.
            let Some((prior, prior_seq, end)) = confirmed else {
                return Err(native("processed pause lacks confirmed output"));
            };
            let sticky = self
                .terminal
                .static_pad("sink")
                .and_then(|p| p.sticky_event::<gst::event::Segment>(0));
            if prior != key
                || prior_seq != seq
                || sticky.is_none_or(|e| {
                    e.seqnum() != seq
                        || e.segment().downcast_ref::<gst::ClockTime>() != Some(&segment)
                })
                || segment.to_running_time(end).is_none()
                || (self.expected_key)(seq) != Some(key)
            {
                return Err(native("processed pause lost terminal authority"));
            }
            let (status, current, pending) = self.terminal.state(gst::ClockTime::ZERO);
            status.map_err(native)?;
            if current != gst::State::Playing || pending != gst::State::Paused {
                return Ok(true);
            }
            if !self
                .inject
                .push_event(gst::event::Gap::new(end, gst::ClockTime::ZERO))
            {
                return Err(native("processed pause boundary refused"));
            }
        }
        Ok(true)
    }
    pub(crate) fn pause_ordinary(&self, key: DeliveryKey) -> Result<(), SessionError> {
        let _dispatch = self.dispatch.lock().map_err(native)?;
        self.retire_locked(false, Some(key)).map(|_| ())
    }
    fn retire_locked(
        &self,
        keep_selected: bool,
        pause_key: Option<DeliveryKey>,
    ) -> Result<Option<RenderedEnd>, SessionError> {
        let confirmed;
        let wet = {
            let mut state = self.state.lock().map_err(native)?;
            if keep_selected {
                harvest(&self.terminal, &mut state);
            }
            confirmed = state.confirmed.take();
            signal(&state);
            self.need_dry
                .store(false, std::sync::atomic::Ordering::Release);
            state.rotate(pause_key);
            if let Some(t) = &self.journal {
                t.reset(false);
            }
            state.prior = None;
            state.wet_end = None;
            state.output_end = None;
            state.dry_end = None;
            state.ended = false;
            self.wake.notify_all();
            state.pending.clear();
            state.ready.clear();
            state.sent = None;
            std::mem::take(&mut state.wet)
        };
        self.dry.set_leaky_type(app::AppLeakyType::Downstream);
        // READY resets selector-pad state independently of our control state.
        // Pin the ordinary branch again before every source preroll.
        if !keep_selected {
            self.selector.set_property("active-pad", &self.direct);
        }
        if wet && !keep_selected {
            self.queue.set_state(gst::State::Ready).map_err(native)?;
            self.queue.sync_state_with_parent().map_err(native)?;
        }
        for _ in 0..32 {
            if self.dry.try_pull_sample(gst::ClockTime::ZERO).is_none() {
                break;
            }
        }
        Ok(confirmed)
    }
}
impl Drop for RetainedPcmPort {
    fn drop(&mut self) {
        self.cancel_cut();
        if let Some((pad, id)) = self.wet_probe.take() {
            pad.remove_probe(id);
        }
        if let Some((pad, id)) = self.dry_allocation_probe.take() {
            pad.remove_probe(id);
        }
        if let Some((pad, id)) = self.quantum_probe.take() {
            pad.remove_probe(id);
        }
        if let Some(id) = self.direct_probe.take() {
            self.direct.remove_probe(id);
        }
        if let Some((pad, id)) = self.sink_probe.take() {
            pad.remove_probe(id);
        }
    }
}

// The next serialized sink call occurs after completion of the preceding chain.
// Retain its actual rendered sample while the normal device/capture callback keeps ownership.
fn signal(state: &Status) {
    if let Some(t) = &state.owner {
        t.unpark();
    }
}
// Map the observed continuous cut to one real input frame. Integer nanoseconds
// can spell a fractional frame boundary only as its floor or ceiling; the
// neighboring frame never qualifies. Exact half-sample ties use the later frame.
pub(crate) fn nearest_source_sample(
    grant_start: u64,
    frames: usize,
    native_cut: u64,
    discrete: u64,
) -> bool {
    let delta = i128::from(native_cut) - i128::from(grant_start);
    let index = (delta * 48_000 + 500_000_000).div_euclid(1_000_000_000);
    if index < 0 || index >= frames as i128 {
        return false;
    }
    let Some(stated) = discrete.checked_sub(grant_start) else {
        return false;
    };
    (i128::from(stated) * 48_000 - index * 1_000_000_000).abs() < 48_000
}
fn rendered_segment(sample: &gst::SampleRef, w: &Expected) -> bool {
    let Some(actual) = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gst::ClockTime>())
    else {
        return false;
    };
    if actual == &w.segment {
        return true;
    }
    let Some(end) = w
        .buffer
        .pts()
        .and_then(|t| w.buffer.duration().and_then(|d| t.checked_add(d)))
    else {
        return false;
    };
    if actual.position() != Some(end) {
        return false;
    }
    let mut compare = actual.clone();
    compare.set_position(w.segment.position());
    compare == w.segment
}
fn harvest(terminal: &gst::Element, state: &mut Status) {
    let Some(w) = state.pending.front() else {
        return;
    };
    let Some(before) = w.before_render else {
        return;
    };
    if rendered(terminal).is_none_or(|n| n <= before) {
        return;
    }
    let Some(s) = terminal.property::<Option<gst::Sample>>("last-sample") else {
        return;
    };
    if crate::native_epoch::sample_stamp(&s)
        .is_none_or(|v| v.key != w.key || v.segment_seqnum != w.seq.into_glib())
        || !rendered_segment(&s, w)
        || s.buffer().is_none_or(|b| !matches_buf(&w.buffer, b))
    {
        return;
    }
    // Only a matched presentation receipt may authorize a pause boundary.
    // Keep scalars only. An unrendered preroll is never a replacement proof.
    state.confirmed = s
        .buffer()
        .filter(|b| has_wet_tag(b))
        .and_then(|b| Some((w.key, w.seq, b.pts()?.checked_add(b.duration()?)?)));
    state.pending.pop_front();
    state.ready.push_back(s);
    signal(state);
}
// One 15 ms blend of 48 kHz stereo at most.
// Time stamps of stretched buffers can overlap. The sound itself is one stream, so it
// goes on with the first sample here.
fn sound_from(buffer: Option<&gst::Buffer>) -> Vec<[f32; 2]> {
    let Some(map) = buffer.and_then(|b| b.map_readable().ok()) else {
        return Vec::new();
    };
    map.as_chunks::<8>()
        .0
        .iter()
        .take(720)
        .map(|f| {
            [
                f32::from_le_bytes([f[0], f[1], f[2], f[3]]),
                f32::from_le_bytes([f[4], f[5], f[6], f[7]]),
            ]
        })
        .collect()
}
type Authority = Arc<dyn Fn(gst::Seqnum) -> Option<DeliveryKey> + Send + Sync>;
fn observe_ordinary(
    direct: &gst::Pad,
    pipe: &gst::Pipeline,
    state: Arc<Mutex<Status>>,
    wake: Arc<Condvar>,
    key_for: Authority,
) -> Result<gst::PadProbeId, SessionError> {
    let pipe = pipe.downgrade();
    direct
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |pad, info| {
                let span = (|| {
                    let buffer = info.buffer()?;
                    let ev = pad.sticky_event::<gst::event::Segment>(0)?;
                    let seq = ev.seqnum();
                    let key = key_for(seq)?;
                    let seg = ev.segment().downcast_ref::<gst::ClockTime>()?;
                    let pts = buffer.pts()?;
                    let end = pts.checked_add(buffer.duration()?)?;
                    if pts >= end || buffer.size() < 8 || buffer.size() % 8 != 0 {
                        return None;
                    }
                    Some((
                        key,
                        seq,
                        seg.to_stream_time(pts)?,
                        seg.to_stream_time(end)?,
                        seg.to_running_time(pts)?,
                        seg.to_running_time(end)?,
                        seg.clone(),
                    ))
                })();
                let Ok(mut s) = state.lock() else {
                    return gst::PadProbeReturn::Ok;
                };
                let Some((key, seq, start, end, running, run_end, segment)) = span else {
                    s.prior = None;
                    s.request = None;
                    wake.notify_all();
                    return gst::PadProbeReturn::Ok;
                };
                if s.wet {
                    return gst::PadProbeReturn::Drop;
                }
                // Pace only a contiguous ordinary packet. Preroll and discontinuities
                // must pass without waiting. The wait budget belongs to this packet.
                if !s.closed
                    && !s.ended
                    && s.prior == Some((key, seq, start, running))
                    && !info.buffer().unwrap().flags().intersects(
                        gst::BufferFlags::DISCONT
                            | gst::BufferFlags::RESYNC
                            | gst::BufferFlags::GAP,
                    )
                {
                    let generation_before_wait = s.generation.clone();
                    let expires = Instant::now() + Duration::from_millis(16);
                    loop {
                        drop(s);
                        let Some(graph) = pipe.upgrade() else {
                            return gst::PadProbeReturn::Drop;
                        };
                        let (status, current, pending) = graph.state(gst::ClockTime::ZERO);
                        let lead = graph
                            .current_running_time()
                            .map_or(0, |now| running.nseconds().saturating_sub(now.nseconds()));
                        let valid = key_for(seq) == Some(key)
                            && pad.sticky_event::<gst::event::Segment>(0).is_some_and(|e| {
                                e.seqnum() == seq
                                    && e.segment().downcast_ref::<gst::ClockTime>()
                                        == Some(&segment)
                            });
                        let Ok(back) = state.lock() else {
                            return gst::PadProbeReturn::Drop;
                        };
                        s = back;
                        let outcome = s.after_wait(
                            &generation_before_wait,
                            (key, seq, start, running),
                            valid,
                        );
                        if outcome != WaitOutcome::Current {
                            if outcome == WaitOutcome::PassOnce {
                                return gst::PadProbeReturn::Ok;
                            }
                            return gst::PadProbeReturn::Drop;
                        }
                        let left = expires.saturating_duration_since(Instant::now());
                        if status.is_err()
                            || current != gst::State::Playing
                            || pending != gst::State::VoidPending
                            || lead <= 24_000_000
                            || left.is_zero()
                        {
                            break;
                        }
                        let budget =
                            Duration::from_nanos((lead - 24_000_000).min(2_000_000)).min(left);
                        let Ok((next, _)) = wake.wait_timeout(s, budget) else {
                            return gst::PadProbeReturn::Drop;
                        };
                        s = next;
                    }
                }
                let prev = s.prior;
                let actual_now = if s.request.is_some() {
                    pipe.upgrade().and_then(|p| p.current_running_time())
                } else {
                    None
                };
                if let Some(earliest) = s.request.as_ref().map(|r| r.earliest)
                    && let Some(d) = s.observation.as_mut()
                {
                    d.observed = d.observed.saturating_add(1);
                    if let (Some((k, q, ps, pr)), Some(now)) = (prev, actual_now) {
                        d.last = Some([
                            start.nseconds(),
                            end.nseconds(),
                            running.nseconds(),
                            run_end.nseconds(),
                            now.nseconds(),
                            ps.nseconds(),
                            pr.nseconds(),
                        ]);
                        if ps < earliest {
                            d.before_earliest = d.before_earliest.saturating_add(1);
                        }
                        if k == key
                            && q == seq
                            && (start..end).contains(&ps)
                            && (running..run_end).contains(&pr)
                            && segment
                                .position_from_running_time(pr)
                                .and_then(|t| segment.to_stream_time(t))
                                == Some(ps)
                        {
                            d.contiguous_or_overlap = d.contiguous_or_overlap.saturating_add(1);
                            if now >= pr {
                                d.late = d.late.saturating_add(1);
                            }
                        }
                    }
                }

                if let Some(r) = s.request.as_mut() {
                    let time = Instant::now();
                    if r.key != key || r.seq != seq || time >= r.deadline {
                        let reason = if time >= r.deadline {
                            "absolute deadline"
                        } else {
                            "source identity changed"
                        };
                        if let Some(d) = s.observation.as_mut() {
                            d.status = reason;
                        }
                        s.request = None;
                        signal(&s);
                    } else if let Some((k, q, cut_source, cut_running)) = prev
                        && k == key
                        && q == seq
                        && cut_source >= r.earliest
                        && r.fence.covers(key, seq, cut_source)
                        && (start..end).contains(&cut_source)
                        && (running..run_end).contains(&cut_running)
                        && segment
                            .position_from_running_time(cut_running)
                            .and_then(|t| segment.to_stream_time(t))
                            == Some(cut_source)
                        && let Some(now) = actual_now
                        && now < cut_running
                        && owner_can_consume(now, cut_running)
                    {
                        // scaletempo may emit overlapping source windows. Keep the whole
                        // previous queued buffer. The replacement begins at its actual end
                        // only when that point is inside this next native buffer as well.
                        let wait = (r.deadline - time)
                            .min(Duration::from_nanos((cut_running - now).nseconds()));
                        let ticket = r.ticket;

                        r.next_sound = sound_from(info.buffer());
                        r.held = Some(Cut {
                            original_key: key,
                            original_seq: seq,
                            prior_end: cut_source,
                            source: cut_source,
                            running: cut_running,
                        });
                        s.offered = true;
                        if let Some(d) = s.observation.as_mut() {
                            d.status = "held";
                            d.held = d.held.saturating_add(1);
                            d.last_held = Some([
                                cut_source.nseconds(),
                                cut_running.nseconds(),
                                now.nseconds(),
                            ]);
                        }
                        signal(&s);
                        wake.notify_all();
                        let generation_before_wait = s.generation.clone();
                        let Ok((guard, _)) = wake.wait_timeout_while(s, wait, |s| {
                            s.request
                                .as_ref()
                                .is_some_and(|r| r.ticket == ticket && r.held.is_some())
                                && !s.wet
                        }) else {
                            return gst::PadProbeReturn::Drop;
                        };
                        drop(guard);
                        let valid = key_for(seq) == Some(key)
                            && pad.sticky_event::<gst::event::Segment>(0).is_some_and(|e| {
                                e.seqnum() == seq
                                    && e.segment().downcast_ref::<gst::ClockTime>()
                                        == Some(&segment)
                            });
                        let Ok(back) = state.lock() else {
                            return gst::PadProbeReturn::Drop;
                        };
                        s = back;
                        match s.after_wait(
                            &generation_before_wait,
                            (key, seq, cut_source, cut_running),
                            valid,
                        ) {
                            WaitOutcome::Current => {}
                            WaitOutcome::PassOnce => return gst::PadProbeReturn::Ok,
                            WaitOutcome::Discard => {
                                if s.wet
                                    && let Some(d) = s.observation.as_mut()
                                {
                                    d.status = "committed";
                                }
                                return gst::PadProbeReturn::Drop;
                            }
                        }
                        if let Some(r) = s.request.as_mut()
                            && r.ticket == ticket
                        {
                            // The output waits until then anyway, so a missed hold costs no sound.
                            let again = Instant::now() < r.deadline;
                            if again {
                                r.held = None;
                            } else {
                                s.request = None;
                            }
                            if let Some(d) = s.observation.as_mut() {
                                d.status = if again {
                                    "held expired; next buffer will be offered"
                                } else {
                                    "held expired before commit"
                                };
                            }
                        }
                        signal(&s);
                    }
                }
                s.short_unity_prior = segment.rate() == 1.
                    && segment.applied_rate() == 1.
                    && run_end > running
                    && (run_end - running).nseconds() <= 10_000_001;
                s.prior = Some((key, seq, end, run_end));
                gst::PadProbeReturn::Ok
            },
        )
        .ok_or_else(|| native("ordinary serialized audio observation unavailable"))
}

include!("retained_pcm/quarter_preroll.rs");

#[derive(PartialEq, Eq, Debug)]
enum WaitOutcome {
    Current,
    PassOnce,
    Discard,
}
impl Status {
    fn rotate(&mut self, pause_key: Option<DeliveryKey>) {
        self.pause_only = self
            .prior
            .filter(|prev| {
                Some(prev.0) == pause_key
                    && !self.closed
                    && !self.ended
                    && !self.wet
                    && self.request.is_none()
            })
            .map(|prev| (Arc::downgrade(&self.generation), prev));
        self.generation = Arc::new(());
        self.request = None;

        self.prior = None;
    }
    fn after_wait(&mut self, generation: &Arc<()>, before: Prior, valid: bool) -> WaitOutcome {
        if !valid || self.closed || self.ended || self.wet {
            return WaitOutcome::Discard;
        }
        if Arc::ptr_eq(generation, &self.generation) {
            return if self.prior == Some(before) {
                WaitOutcome::Current
            } else {
                WaitOutcome::Discard
            };
        }
        if self.prior.is_none()
            && self.request.is_none()
            && let Some((token, predecessor)) = &self.pause_only
            && token.ptr_eq(&Arc::downgrade(generation))
            && *predecessor == before
        {
            self.pause_only = None;
            return WaitOutcome::PassOnce;
        }
        WaitOutcome::Discard
    }
}
