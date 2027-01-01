//! One media lookup at a time. The retained source owns the ordinary read lease.
mod native;
use crate::{session::TrackId, subtitle_session::CaptionSource};
use std::{
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub(crate) type Outcome = Result<Duration, &'static str>;
struct Job {
    source: CaptionSource,
    track: TrackId,
    cancelled: Arc<AtomicBool>,
    answer: mpsc::SyncSender<Outcome>,
}
#[derive(Default)]
struct State {
    pending: Option<Job>,
    latest: Option<Arc<AtomicBool>>,
    closed: bool,
}
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}
pub(crate) struct Ticket {
    result: mpsc::Receiver<Outcome>,
    cancelled: Arc<AtomicBool>,
}
impl Ticket {
    pub(crate) fn try_take(&self) -> Option<Outcome> {
        if self.cancelled.load(Ordering::Acquire) {
            return Some(Err("cancelled"));
        }
        match self.result.try_recv() {
            Ok(x) => Some(x),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("worker exited")),
        }
    }
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release)
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.cancel()
    }
}
pub(crate) struct Resolver {
    shared: Arc<Shared>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Resolver {
    pub(crate) fn new() -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let run = shared.clone();
        let worker = thread::Builder::new()
            .name("tibro-final-video-time".to_owned())
            .spawn(move || {
                loop {
                    let job = {
                        let g = run.state.lock().unwrap();
                        let mut g = run
                            .wake
                            .wait_while(g, |g| !g.closed && g.pending.is_none())
                            .unwrap();
                        if g.closed {
                            break;
                        }
                        g.pending.take().unwrap()
                    };
                    let result = native::locate(&job.source, &job.track, job.cancelled.clone());
                    let g = run.state.lock().unwrap();
                    if !g.closed && !job.cancelled.load(Ordering::Acquire) {
                        let _ = job.answer.try_send(result);
                    }
                }
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }
    pub(crate) fn request(
        &self,
        source: CaptionSource,
        track: TrackId,
    ) -> Result<Ticket, &'static str> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (answer, result) = mpsc::sync_channel(1);
        let mut g = self.shared.state.lock().unwrap();
        if g.closed {
            return Err("closed");
        }
        if let Some(old) = g.latest.replace(cancelled.clone()) {
            old.store(true, Ordering::Release)
        }
        if let Some(old) = g.pending.take() {
            old.cancelled.store(true, Ordering::Release)
        }
        g.pending = Some(Job {
            source,
            track,
            cancelled: cancelled.clone(),
            answer,
        });
        self.shared.wake.notify_one();
        Ok(Ticket { result, cancelled })
    }
    pub(crate) fn close(&self) {
        let mut g = self.shared.state.lock().unwrap();
        g.closed = true;
        if let Some(c) = g.latest.take() {
            c.store(true, Ordering::Release)
        }
        if let Some(p) = g.pending.take() {
            p.cancelled.store(true, Ordering::Release)
        }
        self.shared.wake.notify_one();
    }
    pub(crate) fn reap_if_finished(&mut self) -> bool {
        if self.worker.as_ref().is_some_and(|w| w.is_finished()) {
            let _ = self.worker.take().unwrap().join();
        }
        self.worker.is_none()
    }
}
impl Drop for Resolver {
    fn drop(&mut self) {
        self.close()
    }
}
