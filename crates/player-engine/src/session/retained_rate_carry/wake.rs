use super::{AppSink, NativeSampleStamp, gst, sample_stamp};
use gst::prelude::*;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

type Notice = dyn Fn() + Send + Sync;
#[derive(Default)]
struct State {
    notice: Mutex<Option<Weak<Notice>>>,
    watching: AtomicBool,
    armed: AtomicBool,
    serial: AtomicU64,
    picture: Mutex<Option<(NativeSampleStamp, u64, Option<gst::ClockTime>)>>,
}

/// One owner watches readiness, while streaming threads only offer hints. The
/// operation consuming a sample must still authenticate its native origin.
#[derive(Clone, Default)]
pub struct NativeWake(Arc<State>);

impl NativeWake {
    pub fn connect(&self, notice: &Arc<Notice>) -> Result<(), String> {
        let mut slot = self
            .0
            .notice
            .lock()
            .map_err(|_| "native wake ownership failed")?;
        if slot
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|other| !Arc::ptr_eq(&other, notice))
        {
            return Err("a different native wake owner is still active".into());
        }
        *slot = Some(Arc::downgrade(notice));
        Ok(())
    }
    /// Observe before checking the actual sources/terminals. Arm only if that
    /// check did not finish. A false return requires a new service pass.
    pub fn observed(&self) -> u64 {
        self.0.watching.store(true, Ordering::SeqCst);
        self.0.serial.load(Ordering::SeqCst)
    }
    pub fn arm(&self, since: u64) -> bool {
        self.0.armed.store(true, Ordering::SeqCst);
        if !self.0.watching.load(Ordering::SeqCst) || self.0.serial.load(Ordering::SeqCst) != since
        {
            self.0.armed.store(false, Ordering::SeqCst);
            false
        } else {
            true
        }
    }
    pub fn disarm(&self) {
        self.0.watching.store(false, Ordering::SeqCst);
        self.0.armed.store(false, Ordering::SeqCst);
    }
    pub(super) fn ready(&self) {
        if !self.0.watching.load(Ordering::SeqCst) {
            return;
        }
        self.0.serial.fetch_add(1, Ordering::SeqCst);
        if self.0.armed.swap(false, Ordering::SeqCst) {
            let owner = self
                .0
                .notice
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade);
            if let Some(owner) = owner
                && self.0.watching.load(Ordering::SeqCst)
            {
                owner();
            }
        }
    }
    fn check_picture(&self, display: &gst::glib::WeakRef<AppSink>) {
        if !self.0.watching.load(Ordering::SeqCst) {
            return;
        }
        let Some(sample) = display
            .upgrade()
            .and_then(|sink| sink.property::<Option<gst::Sample>>("last-sample"))
        else {
            return;
        };
        let Some((stamp, buffer)) = sample_stamp(&sample).zip(sample.buffer()) else {
            return;
        };
        let Some(raw) = buffer.pts() else {
            return;
        };
        let observed = (stamp, raw.nseconds(), buffer.duration());
        let mut last = self.0.picture.lock().unwrap();
        if *last == Some(observed) {
            return;
        }
        *last = Some(observed);
        drop(last);
        self.ready();
    }
    pub(super) fn watch_sink(&self, queue: &gst::Element, terminal: &AppSink) -> CompletionWatch {
        let native = self.clone();
        let sink = terminal.downgrade();
        let id = queue.connect("underrun", false, move |_| {
            native.check_picture(&sink);
            None
        });
        CompletionWatch {
            queue: queue.clone(),
            id: Some(id),
            wake: self.clone(),
        }
    }
}
pub(super) struct CompletionWatch {
    queue: gst::Element,
    id: Option<gst::glib::SignalHandlerId>,
    wake: NativeWake,
}
impl CompletionWatch {
    // Called only while the owner excludes the other preroll sender.
    // The one-place queue can drain, but no new picture can get ahead.
    pub(super) fn pause_slot_available(&self) -> bool {
        self.queue.property::<u32>("current-level-buffers") == 0
            && self.queue.property::<u64>("current-level-time")
                < self.queue.property::<u64>("max-size-time")
    }
}
impl Drop for CompletionWatch {
    fn drop(&mut self) {
        self.wake.disarm();
        if let Some(id) = self.id.take() {
            self.queue.disconnect(id);
        }
    }
}
