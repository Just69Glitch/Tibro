#![forbid(unsafe_code)]
use crate::subtitles::SubtitleFrame;
mod frame_timing;
use crate::gpu_upload::{Nv12, Turn};
use crate::telemetry::{VideoRateSnapshot, VideoUpdateRate};
use player_engine::profiling::{Counter, Profiler, Span};
use player_engine::request_timing::{OutputFact, OutputStage};
use std::sync::{Arc, Mutex};
use std::{cell::RefCell, rc::Rc, time::Instant};

pub const MAX_VIDEO_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_SUBTITLE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PresentationKey {
    pub session: u64,
    pub transition: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssignedVideo {
    pub key: PresentationKey,
    pub pts_ns: u64,
    pub stream_ns: u64,
    pub sequence: u32,
    pub preroll: bool,
}
struct AssignmentObserver {
    pending: Box<dyn Fn() -> bool + Send + Sync>,
    replacing: Box<dyn Fn() + Send + Sync>,
    assigned: Box<dyn Fn(Option<AssignedVideo>) + Send + Sync>,
}
pub struct PresentationUpdate {
    pub key: PresentationKey,
    pub video: Option<OwnedVideoFrame>,
    pub captions: Option<SubtitleFrame>,
    pub reset: bool,
    pub clear_video: bool,
}

#[derive(Clone, Debug)]
pub struct OwnedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub row_stride: usize,
    /// RGBA pixels, or both planes of an NV12 picture without padding if `nv12` is set.
    pub rgba: Vec<u8>,
    pub pts_ns: Option<u64>,
    /// The colours of an NV12 picture. Only the graphics card upload accepts one.
    pub nv12: Option<crate::gpu_upload::Nv12>,
    /// Width of a pixel divided by its height. Films from discs and tapes have wide ones.
    pub pixel_ratio: f32,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameDeliveryStats {
    pub pending_frames: usize,
    pub dropped_frames: u64,
    pub ui_skipped_frames: u64,
    pub rejected_frames: u64,
    pub reset_discards: u64,
    pub source_fps: Option<f64>,
    pub readback_bytes: u64,
    pub upload_bytes: u64,
    pub pending_caption_frames: usize,
    pub rejected_caption_frames: u64,
    pub caption_upload_bytes: u64,
}
#[derive(Clone, Copy)]
pub(crate) struct ClipVideoStats {
    pub key: PresentationKey,
    pub source_fps: Option<f64>,
    pub ui_skipped_frames: u64,
}
#[derive(Debug)]
pub struct PresentationError(pub String);
#[derive(Debug, Default)]
pub struct NativeSinkStats {
    pub queue_drops: Option<u64>,
    pub base_sink_drops: Option<u64>,
    pub max_lateness_ns: Option<i64>,
}
pub fn native_sink_stats(sink: &gstreamer_app::AppSink) -> NativeSinkStats {
    use gstreamer::prelude::*;
    NativeSinkStats {
        queue_drops: sink
            .find_property("dropped")
            .and_then(|_| sink.property_value("dropped").get().ok()),
        base_sink_drops: sink.stats().get::<u64>("dropped").ok(),
        max_lateness_ns: sink
            .find_property("max-lateness")
            .and_then(|_| sink.property_value("max-lateness").get().ok()),
    }
}
impl std::fmt::Display for PresentationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for PresentationError {}
#[derive(Clone)]
pub struct LatestFrame(
    Arc<Mutex<Delivery>>,
    crate::wakeup::FrameWakeup,
    Profiler,
    crate::native_frame::NativeFramePool,
    Arc<std::sync::OnceLock<AssignmentObserver>>,
    Arc<std::sync::OnceLock<crate::gpu_upload::Uploader>>,
);
struct Delivery {
    pending_origin: Option<AssignedVideo>,
    timing: Option<Box<frame_timing::FrameTiming>>,
    key: PresentationKey,
    /// The transition of the last jump. The small steps of a speed change after it play on, so
    /// what came under any of their keys may still be shown.
    flow_from: u64,
    video_ready: bool,
    // Survives a UI drain. An empty pending slot does not mean the picture never arrived.
    received_video: bool,
    video: Option<OwnedVideoFrame>,
    captions: Option<SubtitleFrame>,
    caption_target: (u64, u64),
    caption_clear: bool,
    video_enqueued: Option<Instant>,
    caption_enqueued: Option<Instant>,
    reset: bool,
    clear_video: bool,
    session_skip_baseline: u64,
    stats: FrameDeliveryStats,
}
impl Delivery {
    fn shows(&self, key: PresentationKey) -> bool {
        key.session == self.key.session
            && (self.flow_from..=self.key.transition).contains(&key.transition)
    }
}
impl LatestFrame {
    pub fn new(session: u64) -> Self {
        Self::new_keyed(PresentationKey {
            session,
            transition: 0,
        })
    }
    pub fn new_keyed(key: PresentationKey) -> Self {
        Self::new_keyed_profiled(key, Profiler::default())
    }
    pub fn new_keyed_profiled(key: PresentationKey, profiler: Profiler) -> Self {
        Self::new_keyed_profiled_with_pool(
            key,
            profiler,
            crate::native_frame::NativeFramePool::new(crate::native_frame::NativeFrameMode::Copy),
        )
    }
    pub fn new_keyed_profiled_with_pool(
        key: PresentationKey,
        profiler: Profiler,
        pool: crate::native_frame::NativeFramePool,
    ) -> Self {
        Self(
            Arc::new(Mutex::new(Delivery {
                pending_origin: None,
                timing: profiler
                    .request_timing()
                    .map(|t| Box::new(frame_timing::FrameTiming::new(key, t))),
                key,
                flow_from: key.transition,
                video_ready: true,
                received_video: false,
                video: None,
                captions: None,
                caption_target: (0, 0),
                caption_clear: false,
                video_enqueued: None,
                caption_enqueued: None,
                reset: false,
                clear_video: false,
                session_skip_baseline: 0,
                stats: FrameDeliveryStats::default(),
            })),
            crate::wakeup::FrameWakeup::default(),
            profiler,
            pool,
            Arc::new(std::sync::OnceLock::new()),
            Arc::new(std::sync::OnceLock::new()),
        )
    }
    pub(crate) fn publish_request_timing(&self) {
        let Some(timing) = self.2.request_timing() else {
            return;
        };
        let facts = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .timing
            .as_ref()
            .map(|f| f.window);
        if let Some(facts) = facts {
            timing.ingest(&facts);
        }
    }
    fn assigned(&self, key: PresentationKey, stage: OutputStage, fact: OutputFact) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key != key
            || (stage == OutputStage::CaptionsAssigned
                && (fact.viewport_revision, fact.revision)
                    != (Some(state.caption_target.0), Some(state.caption_target.1)))
        {
            return;
        }
        if let Some(timing) = &mut state.timing {
            timing.assigned(key, stage, fact);
        }
    }
    pub(crate) fn observe_video_assignments(
        &self,
        pending: impl Fn() -> bool + Send + Sync + 'static,
        replacing: impl Fn() + Send + Sync + 'static,
        assigned: impl Fn(Option<AssignedVideo>) + Send + Sync + 'static,
    ) {
        assert!(
            self.4
                .set(AssignmentObserver {
                    pending: Box::new(pending),
                    replacing: Box::new(replacing),
                    assigned: Box::new(assigned),
                })
                .is_ok(),
            "one assignment observer per attached presenter"
        );
    }
    fn assign_window_video(
        &self,
        window: &crate::PlayerWindow,
        image: slint::Image,
        origin: Option<AssignedVideo>,
    ) {
        // Revoke the previous image before the setter can replace it. A native
        // reader may run concurrently with Slint and consume its acknowledgement.
        if let Some(observer) = self.4.get()
            && (observer.pending)()
        {
            (observer.replacing)();
        }
        window.set_video(image);
        // Assignment occurs on Slint's UI thread; report the immutable origin of
        // the image actually set, even when a replacement key is pending.
        if let Some(observer) = self.4.get()
            && (observer.pending)()
        {
            (observer.assigned)(origin);
        }
    }
    pub fn frame_pool(&self) -> crate::native_frame::NativeFramePool {
        self.3.clone()
    }
    pub fn recycle_video(&self, frame: OwnedVideoFrame) {
        self.3.recycle(frame.rgba);
    }
    pub fn prepare_video_pixels_owned(
        &self,
        frame: OwnedVideoFrame,
    ) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, PresentationError> {
        let result = prepare_video_pixels(&frame, &self.2);
        self.recycle_video(frame);
        result
    }
    pub fn accepted_key(&self) -> PresentationKey {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).key
    }
    /// Atomic activation, called before native work. An obsolete owner cannot revive its session.
    pub fn compare_and_advance(&self, expected: PresentationKey, new: PresentationKey) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key != expected {
            return false;
        }
        if expected == new {
            return true;
        }
        let discarded = if player_engine::session::is_flowing() {
            // What waits here is still right, and the step brings its own picture and captions.
            state.key = new;
            if let Some(t) = &mut state.timing {
                t.advance(new);
            }
            None
        } else {
            Self::advance(&mut state, new)
        };
        // Retarget while holding delivery's lock.
        self.1.advance(expected, new);
        drop(state);
        if let Some(frame) = discarded {
            self.recycle_video(frame);
        }
        self.1.notify(new);
        true
    }
    fn advance(state: &mut Delivery, new: PresentationKey) -> Option<OwnedVideoFrame> {
        state.pending_origin = None;
        let discarded = state.video.take();
        if discarded.is_some() {
            state.stats.dropped_frames += 1;
            state.stats.reset_discards += 1;
        }
        if state.key.session != new.session {
            state.session_skip_baseline = state.stats.ui_skipped_frames;
            state.caption_target = (0, 0);
        }
        state.clear_video |= state.key.session != new.session;
        state.key = new;
        state.flow_from = new.transition;
        state.received_video = false;
        if let Some(t) = &mut state.timing {
            t.advance(new);
        }
        state.video_enqueued = None;
        state.caption_enqueued = None;
        // Within a film the last line stays until the new place has one, as the picture does.
        // Cleared here, it would be gone for as long as an arrow key is held: the next jump
        // always comes before the line. The engine answers every jump, also without a line. A line
        // that is not on screen yet belongs to the old place and goes.
        state.caption_clear |= state.clear_video;
        state.captions = state.caption_clear.then(empty_captions);
        state.reset = true;
        state.stats.pending_frames = 0;
        state.stats.pending_caption_frames = usize::from(state.captions.is_some());
        state.stats.source_fps = None;
        discarded
    }
    /// UI-owned unconditional installation, e.g. Close/replacement before starting a new worker.
    pub fn replace_key(&self, new: PresentationKey) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let previous = state.key;
        let discarded = Self::advance(&mut state, new);
        self.1.advance(previous, new);
        drop(state);
        if let Some(frame) = discarded {
            self.recycle_video(frame);
        }
        self.1.notify(new);
    }
    /// Install the expected settings/physical viewport revisions before issuing worker commands.
    /// Animation ticks reuse these targets. Target changes clear obsolete queued/displayed captions.
    pub fn set_caption_target(
        &self,
        key: PresentationKey,
        viewport_revision: u64,
        render_revision: u64,
    ) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let target = (viewport_revision, render_revision);
        if state.key != key
            || viewport_revision < state.caption_target.0
            || render_revision < state.caption_target.1
        {
            return false;
        }
        if state.caption_target == target {
            return true;
        }
        state.caption_target = target;
        state.caption_enqueued = None;
        state.captions = Some(empty_captions());
        state.caption_clear = true;
        state.stats.pending_caption_frames = 1;
        drop(state);
        self.1.notify(key);
        true
    }
    /// Presentation admission is independent from playback pause.
    pub fn set_video_ready(&self, ready: bool) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let retry = ready && !state.video_ready;
        state.video_ready = ready;
        let key = state.key;
        drop(state);
        // Retry an already pending paused frame, including an unfinished GPU upload.
        if retry {
            self.1.notify(key);
        }
    }
    pub(crate) fn missing_picture(&self, key: PresentationKey) -> bool {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.key == key && !state.received_video
    }
    pub fn video_ready(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).video_ready
    }
    pub fn set_caption_target_preserving_display(
        &self,
        key: PresentationKey,
        viewport_revision: u64,
        render_revision: u64,
    ) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let target = (viewport_revision, render_revision);
        if state.key != key
            || viewport_revision < state.caption_target.0
            || render_revision < state.caption_target.1
        {
            return false;
        }
        if target == state.caption_target {
            return true;
        }
        if viewport_revision != state.caption_target.0 {
            drop(state);
            return self.set_caption_target(key, viewport_revision, render_revision);
        }
        state.caption_target = target;
        state.caption_enqueued = None;
        // A queued aggregate is now stale; keep the currently displayed aggregate.
        if state.caption_clear {
            state.captions = Some(empty_captions());
            state.stats.pending_caption_frames = 1;
        } else {
            state.captions = None;
            state.stats.pending_caption_frames = 0;
        }
        true
    }
    /// A matched rejection may roll back only its own expected target. A later
    /// editor intent, source or viewport change makes this comparison fail.
    pub fn reconcile_caption_target_preserving_display(
        &self,
        key: PresentationKey,
        viewport_revision: u64,
        expected_render: u64,
        applied_render: u64,
    ) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key != key || state.caption_target != (viewport_revision, expected_render) {
            return false;
        }
        state.caption_target = (viewport_revision, applied_render);
        state.caption_enqueued = None;
        if state.caption_clear {
            state.captions = Some(empty_captions());
            state.stats.pending_caption_frames = 1;
        } else {
            state.captions = None;
            state.stats.pending_caption_frames = 0;
        }
        true
    }
    pub fn submit_video(
        &self,
        key: PresentationKey,
        frame: OwnedVideoFrame,
    ) -> Result<(), PresentationError> {
        self.submit_video_from(key, frame, None, false)
    }
    fn submit_video_from(
        &self,
        key: PresentationKey,
        frame: OwnedVideoFrame,
        origin: Option<AssignedVideo>,
        observing: bool,
    ) -> Result<(), PresentationError> {
        let _span = self.2.guard(Span::VideoSubmit);
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.shows(key) || validate_frame(&frame).is_err() {
            state.stats.dropped_frames += 1;
            state.stats.rejected_frames += 1;
            self.2.add(Counter::VideoRejected, 1);
            drop(state);
            self.recycle_video(frame);
            return Err(PresentationError(
                "stale key or invalid/oversized RGBA frame".into(),
            ));
        }
        let discarded = Self::queue_video(&mut state, key, frame, &self.2, origin);
        if observing {
            state.pending_origin = origin;
        }
        drop(state);
        if let Some(frame) = discarded {
            self.recycle_video(frame);
        }
        // The wake follows the current key, also for a picture from before a small step.
        self.1.notify(self.accepted_key());
        Ok(())
    }
    pub(crate) fn shows(&self, key: PresentationKey) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).shows(key)
    }
    fn queue_video(
        state: &mut Delivery,
        key: PresentationKey,
        frame: OwnedVideoFrame,
        profiler: &Profiler,
        origin: Option<AssignedVideo>,
    ) -> Option<OwnedVideoFrame> {
        // A picture from before a small step is not the first one of the step.
        if key == state.key
            && let Some(t) = &mut state.timing
        {
            t.video(key, &frame, origin);
        }
        state.pending_origin = None;
        state.received_video = true;
        let discarded = state.video.replace(frame);
        if discarded.is_some() {
            state.stats.dropped_frames += 1;
            state.stats.ui_skipped_frames += 1;
            profiler.add(Counter::VideoReplaced, 1);
        }
        state.stats.pending_frames = 1;
        state.video_enqueued = profiler.start();
        profiler.add(Counter::VideoAccepted, 1);
        discarded
    }
    pub fn submit_captions(
        &self,
        key: PresentationKey,
        viewport_revision: u64,
        render_revision: u64,
        frame: SubtitleFrame,
    ) -> Result<(), PresentationError> {
        let _span = self.2.guard(Span::CaptionSubmit);
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key != key
            || state.caption_target != (viewport_revision, render_revision)
            || validate_subtitles(&frame, frame.width, frame.height).is_err()
        {
            state.stats.rejected_caption_frames += 1;
            self.2.add(Counter::CaptionRejected, 1);
            return Err(PresentationError(
                "stale caption key/revision or invalid subtitle layers".into(),
            ));
        }
        if let Some(t) = &mut state.timing {
            t.caption(key, viewport_revision, render_revision, frame.images.len());
        }
        if state.captions.replace(frame).is_some() {
            self.2.add(Counter::CaptionReplaced, 1);
        }
        state.caption_enqueued = self.2.start();
        self.2.add(Counter::CaptionAccepted, 1);
        state.stats.pending_caption_frames = 1;
        drop(state);
        self.1.notify(key);
        Ok(())
    }
    pub fn take_update(&self, key: PresentationKey) -> Option<PresentationUpdate> {
        self.take_update_with_video(key, true)
    }
    fn take_update_with_video(
        &self,
        key: PresentationKey,
        allow_video: bool,
    ) -> Option<PresentationUpdate> {
        self.take_with_receipts(key, allow_video, None)
    }
    fn take_with_receipts(
        &self,
        key: PresentationKey,
        allow_video: bool,
        taken: Option<&mut frame_timing::Taken>,
    ) -> Option<PresentationUpdate> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let allow_video = allow_video && state.video_ready;
        if state.key != key
            || ((!allow_video || state.video.is_none()) && state.captions.is_none() && !state.reset)
        {
            return None;
        }
        let real_caption = state.caption_enqueued.is_some();
        let mut receipts = state
            .timing
            .as_mut()
            .map(|t| t.take(allow_video, real_caption))
            .unwrap_or_default();
        if allow_video && state.video.is_some() {
            receipts.origin = state.pending_origin.take();
        }
        if let Some(out) = taken {
            *out = receipts;
        }
        if allow_video {
            self.2
                .observe_since(Span::VideoPendingAge, state.video_enqueued.take());
            state.stats.pending_frames = 0;
        }
        self.2
            .observe_since(Span::CaptionPendingAge, state.caption_enqueued.take());
        state.stats.pending_caption_frames = 0;
        state.caption_clear = false;
        let update = PresentationUpdate {
            key,
            video: if allow_video {
                state.video.take()
            } else {
                None
            },
            captions: state.captions.take(),
            reset: std::mem::take(&mut state.reset),
            clear_video: std::mem::take(&mut state.clear_video),
        };
        Some(update)
    }
    pub fn set_keyed_wakeup(
        &self,
        dispatcher: crate::wakeup::WakeDispatcher,
    ) -> crate::wakeup::WakeRegistration {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let key = state.key;
        let registration = self.1.register_keyed(key, dispatcher);
        let pending = state.video.is_some() || state.captions.is_some() || state.reset;
        drop(state);
        if pending {
            self.1.notify(key);
        }
        registration
    }
    /// Transition-zero diagnostic registration, intentionally invalidated on session replacement.
    pub fn set_wakeup(
        &self,
        session: u64,
        dispatcher: crate::wakeup::WakeDispatcher,
    ) -> crate::wakeup::WakeRegistration {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let registration = self.1.register(session, dispatcher);
        let key = PresentationKey {
            session,
            transition: 0,
        };
        let pending = state.key == key && state.video.is_some();
        drop(state);
        if pending {
            self.1.notify(key);
        }
        registration
    }
    /// Legacy paired diagnostic delivery; transition zero and video-sized caption artifact only.
    pub fn submit(
        &self,
        session: u64,
        frame: OwnedVideoFrame,
        subtitles: SubtitleFrame,
    ) -> Result<(), PresentationError> {
        let _video_span = self.2.guard(Span::VideoSubmit);
        let _caption_span = self.2.guard(Span::CaptionSubmit);
        let key = PresentationKey {
            session,
            transition: 0,
        };
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if key != state.key
            || validate_frame(&frame).is_err()
            || validate_subtitles(&subtitles, frame.width, frame.height).is_err()
        {
            state.stats.dropped_frames += 1;
            state.stats.rejected_frames += 1;
            self.2.add(Counter::VideoRejected, 1);
            drop(state);
            self.recycle_video(frame);
            return Err(PresentationError(
                "stale session or invalid/oversized RGBA frame".into(),
            ));
        }
        let discarded = Self::queue_video(&mut state, key, frame, &self.2, None);
        if state.captions.replace(subtitles).is_some() {
            self.2.add(Counter::CaptionReplaced, 1);
        }
        state.caption_enqueued = self.2.start();
        self.2.add(Counter::CaptionAccepted, 1);
        state.stats.pending_caption_frames = 1;
        drop(state);
        if let Some(frame) = discarded {
            self.recycle_video(frame);
        }
        self.1.notify(key);
        Ok(())
    }
    pub fn replace_session(&self, session: u64) {
        self.replace_key(PresentationKey {
            session,
            transition: 0,
        });
    }
    pub fn take(&self, session: u64) -> Option<(OwnedVideoFrame, SubtitleFrame)> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key
            != (PresentationKey {
                session,
                transition: 0,
            })
        {
            return None;
        }
        let frame = state.video.take()?;
        let captions = state.captions.take().unwrap_or_else(|| SubtitleFrame {
            width: frame.width,
            height: frame.height,
            images: vec![],
            changed: false,
        });
        self.2
            .observe_since(Span::VideoPendingAge, state.video_enqueued.take());
        self.2
            .observe_since(Span::CaptionPendingAge, state.caption_enqueued.take());
        state.stats.pending_frames = 0;
        state.stats.pending_caption_frames = 0;
        state.reset = false;
        state.clear_video = false;
        Some((frame, captions))
    }
    pub fn stats(&self) -> FrameDeliveryStats {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).stats
    }
    pub(crate) fn clip_video_stats(&self) -> ClipVideoStats {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        ClipVideoStats {
            key: state.key,
            source_fps: state.stats.source_fps,
            ui_skipped_frames: state.stats.ui_skipped_frames - state.session_skip_baseline,
        }
    }
    pub fn record_readback(&self, bytes: usize) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .readback_bytes += bytes as u64;
    }
    /// Video bytes copied into Slint SharedPixelBuffer, NOT measured driver/GPU transfer.
    pub fn record_upload(&self, bytes: usize) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .upload_bytes += bytes as u64;
    }
    fn record_caption_assignment(&self, empty: bool) {
        self.2.add(Counter::UiCaptionAssignments, 1);
        if empty {
            self.2.add(Counter::UiCaptionClears, 1);
        }
    }
    fn record_caption_upload(&self, bytes: usize) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .caption_upload_bytes += bytes as u64;
    }
}
fn empty_captions() -> SubtitleFrame {
    SubtitleFrame {
        width: 1,
        height: 1,
        images: vec![],
        changed: true,
    }
}
fn validate_frame(frame: &OwnedVideoFrame) -> Result<(), PresentationError> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let (row, bytes) = match &frame.nv12 {
        None => (width.checked_mul(4), frame.row_stride.checked_mul(height)),
        // Both planes are packed; the second has half the rows, of colour pairs.
        Some(nv12) => {
            let (row, bytes) = nv12.bytes(frame.width, frame.height);
            let bytes = match &nv12.uploaded {
                // The graphics card has it already.
                Some(_) => 0,
                None => bytes,
            };
            (Some(row), (frame.row_stride == row).then_some(bytes))
        }
    };
    if frame.width == 0
        || frame.height == 0
        || frame.width > 8192
        || frame.height > 8192
        || row.is_none_or(|row| frame.row_stride < row)
        || bytes.is_none_or(|b| b > MAX_VIDEO_BYTES || b != frame.rgba.len())
    {
        return Err(PresentationError(
            "invalid video dimensions, stride, or picture length".into(),
        ));
    }
    Ok(())
}
/// Validate and copy visible straight RGBA pixels into owned Slint storage.
/// Direct packed construction is limited to the measured 1440p pixel-count floor.
/// Smaller or padded frames retain the legacy allocation/copy subspans.
pub fn prepare_video_pixels(
    frame: &OwnedVideoFrame,
    profiler: &Profiler,
) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, PresentationError> {
    validate_frame(frame)?;
    if frame.nv12.is_some() {
        return Err(PresentationError(
            "only the graphics card shows NV12 pictures".into(),
        ));
    }
    let _preparation = profiler.guard(Span::UiVideoPrepare);
    let row = frame.width as usize * 4;
    let pixel_count = u64::from(frame.width) * u64::from(frame.height);
    if frame.row_stride == row && pixel_count >= 2560 * 1440 {
        return Ok(
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                &frame.rgba,
                frame.width,
                frame.height,
            ),
        );
    }
    let allocation = profiler.guard(Span::UiVideoAllocate);
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(frame.width, frame.height);
    drop(allocation);
    let copying = profiler.guard(Span::UiVideoCopy);
    for (target, source) in pixels
        .make_mut_bytes()
        .chunks_exact_mut(row)
        .zip(frame.rgba.chunks_exact(frame.row_stride))
    {
        target.copy_from_slice(&source[..row]);
    }
    drop(copying);
    Ok(pixels)
}
fn validate_subtitles(
    frame: &SubtitleFrame,
    width: u32,
    height: u32,
) -> Result<(), PresentationError> {
    if width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || frame.width != width
        || frame.height != height
        || frame.images.len() > 256
    {
        return Err(PresentationError(
            "subtitle viewport/layer budget mismatch".into(),
        ));
    }
    let mut bytes = 0usize;
    for image in &frame.images {
        let expected = u64::from(image.width)
            .checked_mul(u64::from(image.height))
            .and_then(|pixels| pixels.checked_mul(4));
        bytes = bytes.saturating_add(image.rgba.len());
        if image.width == 0
            || image.height == 0
            || image.x.checked_add(image.width).is_none_or(|x| x > width)
            || image.y.checked_add(image.height).is_none_or(|y| y > height)
            || expected.is_none_or(|expected| expected != image.rgba.len() as u64)
            || bytes > MAX_SUBTITLE_BYTES
        {
            return Err(PresentationError(
                "invalid or oversized subtitle layer".into(),
            ));
        }
    }
    Ok(())
}

pub type SampleKeyReader = Arc<dyn Fn(&gstreamer::Sample) -> Option<PresentationKey> + Send + Sync>;

mod presenter;
pub use presenter::*;

mod sink;
pub use sink::*;
