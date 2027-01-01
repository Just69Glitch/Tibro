//! Workaround for the GStreamer urisourcebin lock-order deadlock (upstream issue 4472,
//! only partially fixed in 1.28). During READY->PAUSED, urisourcebin starts its source
//! typefind task. If that task finds the type before the control thread has finished the
//! state change, it adds a parsebin which the control thread then walks into and pauses the
//! typefind task, while the task waits on a state lock the control thread holds.
//! So a type is not announced while another thread changes the state, and a state change waits
//! for one that is just being announced. The thread inside `set_state` may announce: typefind
//! can run there, and holding it would only stall the state change.
//!
//! Every pipeline with a urisourcebin needs this, also those that only read in the background.
//!
//! decodebin3 has one of its own: it adds a track when the first data comes, holding its
//! selection lock, and needs the state lock of its multiqueue. Stopping holds that state lock
//! and waits for tasks which wait for the selection lock. So `close` first ends the flow of data.
use gst::prelude::*;
use gstreamer as gst;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

/// A bounded safety limit: never stall a thread forever.
const LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
pub struct TypefindHold(Arc<(Mutex<Hold>, Condvar)>);

#[derive(Default)]
struct Hold {
    /// The thread that changes the state now.
    changing: Option<ThreadId>,
    announcing: bool,
    closed: bool,
}

impl TypefindHold {
    pub fn new() -> Self {
        Self::default()
    }
    /// For a pipeline without a deep-element-added handler of its own.
    pub fn watch(pipeline: &gst::Pipeline) -> Self {
        let hold = Self::new();
        let observer = hold.clone();
        pipeline.connect_deep_element_added(move |_, bin, element| observer.observe(bin, element));
        hold
    }
    /// Call from the owning pipeline's deep-element-added handler, before the first
    /// state change.
    pub fn observe(&self, sub_bin: &gst::Bin, element: &gst::Element) {
        let is = |e: &gst::Element, name| e.factory().is_some_and(|f| f.name() == name);
        if !is(element, "typefind") || !is(sub_bin.upcast_ref(), "urisourcebin") {
            return;
        }
        // urisourcebin connects after adding, so this comes before its own handler.
        let hold = self.clone();
        element.connect("have-type", false, move |values| {
            if !hold.announce(LIMIT)
                && let Some(Ok(typefind)) = values.first().map(|v| v.get::<gst::Element>())
            {
                gst::glib::signal::signal_stop_emission_by_name(&typefind, "have-type");
            }
            None
        });
        let hold = self.clone();
        element.connect("have-type", true, move |_| {
            hold.lock().announcing = false;
            hold.0.1.notify_all();
            None
        });
    }
    /// Run a state change of the pipeline while no type is announced on another thread.
    pub fn state_change<T>(&self, change: impl FnOnce() -> T) -> T {
        self.announced().changing = Some(thread::current().id());
        let result = change();
        self.lock().changing = None;
        self.0.1.notify_all();
        result
    }
    /// Call right before the pipeline goes to NULL for good; idempotent.
    pub fn close(&self, pipeline: &gst::Pipeline) {
        self.lock().closed = true;
        self.0.1.notify_all();
        drop(self.announced());
        let mut decoders = pipeline.iterate_all_by_element_factory_name("decodebin3");
        while let Ok(Some(decoder)) = decoders.next() {
            for pad in decoder.sink_pads() {
                pad.send_event(gst::event::FlushStart::new());
                // Free once the data on its way is through; no more comes in.
                drop(pad.stream_lock());
            }
        }
    }
    /// Waits, at most `LIMIT`, until no type is being announced.
    fn announced(&self) -> std::sync::MutexGuard<'_, Hold> {
        let wait = self
            .0
            .1
            .wait_timeout_while(self.lock(), LIMIT, |h| h.announcing);
        wait.unwrap_or_else(|e| e.into_inner()).0
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Hold> {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Waits, at most `limit`, for the state change of another thread. False after `close`.
    fn announce(&self, limit: Duration) -> bool {
        let me = thread::current().id();
        let wait = self.0.1.wait_timeout_while(self.lock(), limit, |hold| {
            !hold.closed && hold.changing.is_some_and(|other| other != me)
        });
        let mut hold = wait.unwrap_or_else(|e| e.into_inner()).0;
        hold.announcing = !hold.closed;
        hold.announcing
    }
}
