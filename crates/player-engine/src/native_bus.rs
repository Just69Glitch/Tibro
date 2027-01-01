//! One bounded dispatcher. The sync callback only records owned bounded data.
use gst::prelude::*;
use gstreamer as gst;
use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
#[derive(Clone, Debug)]
pub struct NativeAttachment {
    pub data: Vec<u8>,
    pub caps: Option<String>,
    pub name: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct NativeMetadata {
    pub attachments: Vec<NativeAttachment>,
    pub text: Vec<(String, String)>,
}
#[derive(Clone, Debug, Default)]
pub struct NativeBusSnapshot {
    pub error: Option<String>,
    pub overflow: Option<String>,
    pub eos: bool,
    /// Pending distinct TAG updates; draining metadata reclaims these slots.
    pub tag_messages: usize,
    pub attachment_bytes: usize,
    pub text_bytes: usize,
    pub collection: Vec<(String, String)>,
    /// Last pipeline StateChanged (old, current, pending), excluding child states.
    pub native_state: Option<(gst::State, gst::State, gst::State)>,
    pub clock_name: Option<String>,
    pub state_messages: u64,
    pub async_done: u64,
    pub clock_messages: u64,
    pub latency_messages: u64,
    pub chapters: Arc<[crate::chapters::Chapter]>,
}
#[derive(Clone, Debug)]
pub(crate) enum BusEvent {
    Ended,
    Error { detail: String, output: bool },
}
#[derive(Default)]
struct State {
    snapshot: NativeBusSnapshot,
    metadata: NativeMetadata,
    event: Option<BusEvent>,
    latency: bool,
    clock_lost: bool,
}
#[derive(Clone, Default)]
pub(crate) struct NativeBus {
    inner: Arc<(Mutex<State>, Condvar)>,
}
/// wasapi2sink fills the device in two steps. If a pause comes between them, it asks for the
/// first step's size again, which no longer fits (AUDCLNT_E_BUFFER_TOO_LARGE). It reports a
/// failed device, but nothing is lost: the pause empties the device anyway. The first step always
/// fits, so this cannot hide a device that is gone. GStreamer 1.28.9 and its main branch have it.
fn false_alarm(detail: &str) -> bool {
    detail.contains("gstwasapi2rbuf.cpp") && detail.contains("0x88890006")
}
fn bounded(s: &str, max: usize) -> String {
    s.chars()
        .scan(0, |n, c| {
            *n += c.len_utf8();
            (*n <= max).then_some(c)
        })
        .collect()
}
impl NativeBus {
    pub fn install(pipeline: &gst::Pipeline, outputs: Vec<gst::Element>) -> Self {
        let this = Self::default();
        let dispatcher = this.clone();
        let weak = pipeline.downgrade();
        pipeline
            .bus()
            .expect("pipeline bus")
            .set_sync_handler(move |_, message| {
                let mut state = dispatcher.inner.0.lock().expect("bus latch");
                match message.view() {
                    gst::MessageView::Error(e) => {
                        let output = e.src().is_some_and(|src| {
                            outputs.iter().any(|o| {
                                src == o.upcast_ref::<gst::Object>() || src.has_as_ancestor(o)
                            })
                        });
                        let detail = bounded(&format!("{} ({:?})", e.error(), e.debug()), 8192);
                        if output && false_alarm(&detail) {
                            return gst::BusSyncReply::Drop;
                        }
                        if state.snapshot.error.is_none() {
                            state.snapshot.error = Some(detail.clone());
                            state.event = Some(BusEvent::Error { detail, output });
                        }
                    }
                    gst::MessageView::Eos(_) => {
                        state.snapshot.eos = true;
                        if state.event.is_none() {
                            state.event = Some(BusEvent::Ended);
                        }
                    }
                    gst::MessageView::Tag(tag) => {
                        let tags = tag.tags();
                        let before = state.metadata.attachments.len() + state.metadata.text.len();
                        if tags.size::<gst::tags::Attachment>() > 64 {
                            state.snapshot.overflow.get_or_insert_with(|| {
                                "native attachment value count limit exceeded".into()
                            });
                        }
                        for value in tags.iter_tag::<gst::tags::Attachment>().take(65) {
                            let sample = value.get();
                            if let Some(buffer) = sample.buffer() {
                                let size = buffer.size();
                                if size > 16 * 1024 * 1024 {
                                    state.snapshot.overflow.get_or_insert_with(|| {
                                        "native attachment byte limit exceeded".into()
                                    });
                                    continue;
                                }
                                if let Ok(map) = buffer.map_readable() {
                                    if state
                                        .metadata
                                        .attachments
                                        .iter()
                                        .any(|a| a.data == map.as_slice())
                                    {
                                        continue;
                                    }
                                    if state.snapshot.tag_messages >= 64
                                        || state.metadata.attachments.len() >= 64
                                        || size > 32 * 1024 * 1024 - state.snapshot.attachment_bytes
                                    {
                                        state.snapshot.overflow.get_or_insert_with(|| {
                                            "native TAG slot or attachment limit exceeded".into()
                                        });
                                        continue;
                                    }
                                    state.snapshot.attachment_bytes += size;
                                    state.metadata.attachments.push(NativeAttachment {
                                        data: map.as_slice().to_vec(),
                                        caps: sample
                                            .caps()
                                            .and_then(|c| c.structure(0))
                                            .map(|s| bounded(s.name(), 256)),
                                        name: sample
                                            .info()
                                            .and_then(|i| i.get::<&str>("filename").ok())
                                            .map(|v| bounded(v, 1024)),
                                    });
                                }
                            }
                        }
                        for (name, values) in tags.iter_generic() {
                            for value in values {
                                if let Ok(value) = value.get::<&str>() {
                                    if state
                                        .metadata
                                        .text
                                        .iter()
                                        .any(|(n, v)| n == name && v == value)
                                    {
                                        continue;
                                    }
                                    let size = name.len().saturating_add(value.len());
                                    if state.snapshot.tag_messages >= 64
                                        || state.metadata.text.len() >= 256
                                        || name.len() > 256
                                        || size > 65536 - state.snapshot.text_bytes
                                    {
                                        state.snapshot.overflow.get_or_insert_with(|| {
                                            "native TAG slot or text metadata limit exceeded".into()
                                        });
                                        continue;
                                    }
                                    state.snapshot.text_bytes += size;
                                    state
                                        .metadata
                                        .text
                                        .push((name.to_string(), value.to_string()));
                                }
                            }
                        }
                        // Repeated native TAG delivery during READY/seek does not fill the mailbox
                        // with duplicate strings/fonts. A slot represents one retained update.
                        if state.metadata.attachments.len() + state.metadata.text.len() > before {
                            state.snapshot.tag_messages += 1;
                        }
                    }
                    gst::MessageView::StreamCollection(c) => {
                        let collection = c.stream_collection();
                        if collection.len() > 128 {
                            state
                                .snapshot
                                .overflow
                                .get_or_insert_with(|| "native collection limit exceeded".into());
                        } else {
                            state.snapshot.collection = collection
                                .iter()
                                .map(|s| {
                                    (
                                        bounded(s.stream_id().as_deref().unwrap_or_default(), 4096),
                                        s.caps()
                                            .map(|c| bounded(&c.to_string(), 4096))
                                            .unwrap_or_default(),
                                    )
                                })
                                .collect();
                        }
                    }
                    gst::MessageView::Toc(toc) => {
                        let (toc, _) = toc.toc();
                        state.snapshot.chapters = crate::chapters::from_toc(&toc).into();
                    }
                    gst::MessageView::StateChanged(change) => {
                        state.snapshot.state_messages =
                            state.snapshot.state_messages.saturating_add(1);
                        if weak
                            .upgrade()
                            .is_some_and(|p| change.src() == Some(p.upcast_ref::<gst::Object>()))
                        {
                            state.snapshot.native_state =
                                Some((change.old(), change.current(), change.pending()));
                        }
                    }
                    gst::MessageView::AsyncDone(_) => {
                        state.snapshot.async_done = state.snapshot.async_done.saturating_add(1)
                    }
                    gst::MessageView::ClockLost(_) => {
                        state.snapshot.clock_messages =
                            state.snapshot.clock_messages.saturating_add(1);
                        state.clock_lost = true;
                    }
                    gst::MessageView::NewClock(clock) => {
                        state.snapshot.clock_messages =
                            state.snapshot.clock_messages.saturating_add(1);
                        state.snapshot.clock_name = clock.clock().map(|c| bounded(&c.name(), 256));
                    }
                    gst::MessageView::Latency(_) => {
                        state.snapshot.latency_messages =
                            state.snapshot.latency_messages.saturating_add(1);
                        state.latency = true;
                    }
                    _ => {}
                }
                dispatcher.inner.1.notify_all();
                gst::BusSyncReply::Drop
            });
        this
    }
    pub fn snapshot(&self) -> NativeBusSnapshot {
        self.inner.0.lock().expect("bus latch").snapshot.clone()
    }
    pub fn drain_metadata(&self) -> NativeMetadata {
        let mut state = self.inner.0.lock().expect("bus latch");
        state.snapshot.tag_messages = 0;
        state.snapshot.attachment_bytes = 0;
        state.snapshot.text_bytes = 0;
        std::mem::take(&mut state.metadata)
    }
    pub fn reset_eos(&self) {
        let mut s = self.inner.0.lock().expect("bus latch");
        s.snapshot.eos = false;
        if matches!(s.event, Some(BusEvent::Ended)) {
            s.event = None;
        }
    }
    pub(crate) fn output_failed(&self) -> bool {
        let state = self.inner.0.lock().expect("bus latch");
        matches!(state.event, Some(BusEvent::Error { output: true, .. }))
    }
    /// A control may have failed on the latched error before the next owner poll.
    /// Never consume EOS or a non-output failure in that state.
    pub(crate) fn take_output_error(&self) -> Option<String> {
        let mut state = self.inner.0.lock().expect("bus latch");
        state
            .event
            .take_if(|event| matches!(event, BusEvent::Error { output: true, .. }))
            .and_then(|event| match event {
                BusEvent::Error { detail, .. } => Some(detail),
                BusEvent::Ended => None,
            })
    }
    pub fn wait_event(&self, timeout: Duration) -> Option<BusEvent> {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.0.lock().expect("bus latch");
        while state.event.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            state = self
                .inner
                .1
                .wait_timeout(state, remaining)
                .expect("bus wait")
                .0;
        }
        state.event.take()
    }
    pub fn take_service(&self) -> (bool, bool) {
        let mut s = self.inner.0.lock().expect("bus latch");
        (
            std::mem::take(&mut s.latency),
            std::mem::take(&mut s.clock_lost),
        )
    }
}
