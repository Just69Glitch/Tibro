//! Let qtdemux stop reading a proven, unselected AVC video track while only the sound is needed.
use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Demux {
    count: usize,
    first: Option<gst::glib::WeakRef<gst::Element>>,
    armed: bool,
}

pub(crate) struct VideoDiscard {
    demux: Arc<Mutex<Demux>>,
    changed: Arc<AtomicBool>,
}

// Screen recorders write mp42, most other tools isom.
fn eligible(header: &[u8; 16]) -> bool {
    matches!(&header[4..12], b"ftypisom" | b"ftypmp42")
}

fn avc(caps: &gst::CapsRef) -> bool {
    caps.is_fixed()
        && caps.size() == 1
        && caps.features(0).is_some_and(|f| {
            !f.is_any() && f.iter().all(|name| name.as_str() == "memory:SystemMemory")
        })
        && caps.structure(0).is_some_and(|s| {
            s.name() == "video/x-h264"
                && s.get::<&str>("stream-format") == Ok("avc")
                && [
                    "protection-system",
                    "original-media-type",
                    "encryption-algorithm",
                    "cipher-mode",
                ]
                .iter()
                .all(|field| !s.has_field(*field))
        })
}

#[derive(Default)]
struct Negotiation {
    started: bool,
    caps: Option<gst::Caps>,
}
impl Negotiation {
    fn accepts(&mut self, event: Option<&gst::Event>, id: &str) -> bool {
        match event.map(|e| e.view()) {
            Some(gst::EventView::StreamStart(start)) => {
                let first = !self.started;
                self.started = true;
                first
                    && start.stream_id() == id
                    && !start
                        .stream_flags()
                        .intersects(gst::StreamFlags::SPARSE | gst::StreamFlags::UNSELECT)
            }
            Some(gst::EventView::Caps(event)) => {
                let caps = event.caps();
                if !self.started || !avc(caps) {
                    return false;
                }
                if let Some(first) = &self.caps {
                    first.as_ref() == caps
                } else {
                    self.caps = Some(caps.to_owned());
                    true
                }
            }
            Some(_) => true,
            None => self.caps.is_some(), // Actual buffer or buffer list.
        }
    }
}

impl VideoDiscard {
    pub(crate) fn watch(
        pipeline: &gst::Pipeline,
        spec: &PreparationSpec,
        changed: &Arc<AtomicBool>,
    ) -> Option<Self> {
        let mut header = [0; 16];
        let mut file = source_guard(&spec.source).ok()?;
        file.read_exact(&mut header).ok()?;
        let extent = u32::from_be_bytes(header[..4].try_into().ok()?);
        if !eligible(&header)
            || !(16..=4096).contains(&extent)
            || !extent.is_multiple_of(4)
            || u64::from(extent) > spec.source.byte_len
        {
            return None;
        }
        let demux: Arc<Mutex<Demux>> = Default::default();
        let known = demux.clone();
        let change = changed.clone();
        pipeline.connect_deep_element_added(move |_, _, el| {
            if !el.factory().is_some_and(|f| {
                f.name() == "qtdemux" && f.plugin_name().as_deref() == Some("isomp4")
            }) {
                return;
            }
            let Ok(mut state) = known.lock() else {
                change.store(true, Ordering::Release);
                return;
            };
            state.count = state.count.saturating_add(1);
            if state.count == 1 {
                state.first = Some(el.downgrade());
            } else if state.armed {
                change.store(true, Ordering::Release);
            }
        });
        Some(Self {
            demux,
            changed: changed.clone(),
        })
    }

    fn candidate(&self, id: &str) -> Option<(gst::Pad, gst::Caps)> {
        let state = self.demux.lock().ok()?;
        if state.count != 1 {
            return None;
        }
        let el = state.first.as_ref()?.upgrade()?;
        drop(state);
        let pads = el.src_pads();
        if pads.len() > 128 {
            return None;
        }
        let mut matching = pads.iter().filter(|p| p.stream_id().as_deref() == Some(id));
        let pad = matching.next()?;
        if matching.next().is_some() || pad.pad_template()?.name_template() != "video_%u" {
            return None;
        }
        let start = pad.sticky_event::<gst::event::StreamStart>(0)?;
        if start.stream_id() != id
            || start
                .stream_flags()
                .intersects(gst::StreamFlags::SPARSE | gst::StreamFlags::UNSELECT)
        {
            return None;
        }
        let caps = pad.current_caps()?;
        avc(&caps).then(|| (pad.clone(), caps))
    }

    pub(crate) fn discard(&self, pipeline: &gst::Pipeline, out: &gst::Pad, id: &str) -> bool {
        let Some((video, caps)) = self.candidate(id) else {
            return route::discard(pipeline, out);
        };
        {
            let Ok(mut state) = self.demux.lock() else {
                return route::discard(pipeline, out);
            };
            if state.count != 1 {
                return route::discard(pipeline, out);
            }
            state.armed = true;
        }
        // qtdemux updates sample-description caps before skipping video payload after EOS.
        // Its source pad continues to expose this change even after the leaf has finished.
        let changed = self.changed.clone();
        let initial = caps.clone();
        if video
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                match info.event().map(|e| e.view()) {
                    Some(gst::EventView::Caps(c)) if c.caps() != initial.as_ref() => {
                        changed.store(true, Ordering::Release)
                    }
                    Some(gst::EventView::StreamStart(_)) => changed.store(true, Ordering::Release),
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            })
            .is_none()
        {
            return route::discard(pipeline, out);
        }
        if video.current_caps().as_ref() != Some(&caps) {
            self.changed.store(true, Ordering::Release);
        }
        let Ok(sink) = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .property("enable-last-sample", false)
            .property("num-buffers", 1i32)
            .build()
        else {
            return route::discard(pipeline, out);
        };
        let Some(input) = sink.static_pad("sink") else {
            return route::discard(pipeline, out);
        };
        let state = Mutex::new(Negotiation::default());
        let changed = self.changed.clone();
        let id = id.to_owned();
        if input
            .add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM
                    | gst::PadProbeType::BUFFER
                    | gst::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    if !state.lock().is_ok_and(|mut s| s.accepts(info.event(), &id)) {
                        changed.store(true, Ordering::Release);
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .is_none()
        {
            return route::discard(pipeline, out);
        }
        pipeline.add(&sink).is_ok()
            && out.link(&input).is_ok()
            && sink.sync_state_with_parent().is_ok()
    }
}
