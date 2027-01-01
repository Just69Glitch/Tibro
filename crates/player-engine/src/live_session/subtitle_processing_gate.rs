//! Latest source-owned processing configuration, independent of saved selection.
use super::*;
use player_core::subtitle_processing::SubtitleProcessingPreferences;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubtitleProcessingOpen {
    pub revision: u64,
    pub preferences: SubtitleProcessingPreferences,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleProcessingSnapshot {
    pub session: SessionId,
    pub key: Option<DeliveryKey>,
    pub requested: Option<SubtitleProcessingOpen>,
    pub applied: Option<SubtitleProcessingOpen>,
    pub draining: bool,
    pub closed: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitleProcessingSubmitError {
    Closed,
    StaleRevision,
}
pub(super) struct Gate {
    requested: Option<SubtitleProcessingOpen>,
    applied: Option<SubtitleProcessingOpen>,
    pause_required: bool,
    initialized: bool,
    caption: Option<CaptionCancellation>,
    draining: bool,
    closed: bool,
}
impl Gate {
    pub(super) fn new(requested: Option<SubtitleProcessingOpen>) -> Self {
        Self {
            requested,
            applied: None,
            pause_required: false,
            initialized: false,
            caption: None,
            draining: false,
            closed: false,
        }
    }
}
impl Default for Gate {
    fn default() -> Self {
        Self::new(Some(SubtitleProcessingOpen::default()))
    }
}
impl LiveSession {
    pub fn spawn_profiled_restored_with_subtitle_processing(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        gain_ramp: Option<GainRampOptions>,
        font_cache: Option<EmbeddedFontCacheSlot>,
        processing: Option<SubtitleProcessingOpen>,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored_inner(
            open, profiler, restored, subtitles, gain_ramp, font_cache, processing,
        )
    }
    pub fn set_subtitle_processing(
        &self,
        configuration: SubtitleProcessingOpen,
    ) -> Result<(), SubtitleProcessingSubmitError> {
        let inbox = self.shared.inbox.lock().unwrap();
        if inbox.closed || self.shared.cancelled.load(Ordering::Acquire) {
            return Err(SubtitleProcessingSubmitError::Closed);
        }
        let mut gate = self.shared.subtitle_processing.lock().unwrap();
        if gate.closed {
            return Err(SubtitleProcessingSubmitError::Closed);
        }
        if let Some(previous) = gate.requested {
            if previous == configuration {
                return Ok(());
            }
            if configuration.revision <= previous.revision {
                return Err(SubtitleProcessingSubmitError::StaleRevision);
            }
        }
        gate.requested = Some(configuration);
        if !configuration.preferences.separation_enabled {
            // Keep the off transition until its admitted worker has really joined,
            // even when a newer on request arrives before the owner next polls.
            gate.pause_required = true;
            if let Some(cancel) = &gate.caption {
                cancel.cancel();
            }
            gate.draining = gate.caption.is_some();
        }
        drop(gate);
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(())
    }
    pub fn subtitle_processing_snapshot(&self) -> SubtitleProcessingSnapshot {
        let (requested, applied, draining, closed) = {
            let gate = self.shared.subtitle_processing.lock().unwrap();
            (gate.requested, gate.applied, gate.draining, gate.closed)
        };
        let key = self
            .shared
            .snapshot
            .lock()
            .unwrap()
            .timeline
            .as_ref()
            .map(|t| t.key);
        SubtitleProcessingSnapshot {
            session: self.session,
            key,
            requested,
            applied,
            draining,
            closed,
        }
    }
}
pub(super) fn initially_enabled(shared: &Shared) -> bool {
    let gate = shared.subtitle_processing.lock().unwrap();
    gate.requested
        .is_some_and(|c| c.preferences.separation_enabled)
        && !gate.pause_required
}
// Register the token before consuming work or spawning. An off request racing
// spawn cancels this very token before any extraction/font-cache operation.
pub(super) fn begin_caption(shared: &Shared, cancel: CaptionCancellation) -> bool {
    let mut gate = shared.subtitle_processing.lock().unwrap();
    if gate.closed
        || gate.pause_required
        || shared.cancelled.load(Ordering::Acquire)
        || !gate
            .requested
            .is_some_and(|c| c.preferences.separation_enabled)
    {
        return false;
    }
    debug_assert!(gate.caption.is_none());
    gate.caption = Some(cancel);
    true
}
// Called only after join and receipt drain. Never accepts an old off/on result.
pub(super) fn finish_caption(shared: &Shared) -> bool {
    let mut gate = shared.subtitle_processing.lock().unwrap();
    gate.caption = None;
    gate.draining = false;
    !gate.closed
        && !gate.pause_required
        && gate
            .requested
            .is_some_and(|c| c.preferences.separation_enabled)
        && !shared.cancelled.load(Ordering::Acquire)
}
pub(super) fn service(owner: &mut Owner, open: &LiveOpen, shared: &Shared) {
    let (requested, stop, waiting, needs_ack) = {
        let mut gate = shared.subtitle_processing.lock().unwrap();
        let stop = gate.pause_required
            || !gate
                .requested
                .is_some_and(|c| c.preferences.separation_enabled);
        let waiting = stop && gate.caption.is_some();
        if stop && let Some(cancel) = &gate.caption {
            cancel.cancel();
        }
        gate.draining = waiting;
        (
            gate.requested,
            stop,
            waiting,
            !gate.initialized || gate.applied != gate.requested || gate.pause_required,
        )
    };
    let changed = owner.layers.set_processing_enabled(!stop);
    if changed {
        sync_layers(owner, shared);
        owner.force = true;
    }
    if waiting || !needs_ack {
        return;
    }
    // Runtime/font resources have dropped and the actual caption thread/result
    // are gone. Clear delivery before acknowledging the exact latest revision.
    if stop {
        // During a step of a speed change the delivery already has the step's key.
        clear(open, shared, owner.av.timing_key());
    }
    let enabled = {
        let mut gate = shared.subtitle_processing.lock().unwrap();
        if gate.requested != requested || gate.caption.is_some() || gate.closed {
            return;
        }
        gate.pause_required = false;
        gate.initialized = true;
        gate.applied = requested;
        gate.draining = false;
        requested.is_some_and(|c| c.preferences.separation_enabled)
    };
    if owner.layers.set_processing_enabled(enabled) {
        sync_layers(owner, shared);
        owner.force = true;
    }
}
pub(super) fn after_owner_drop(shared: &Shared) {
    let mut gate = shared.subtitle_processing.lock().unwrap();
    gate.caption = None;
    gate.draining = false;
    gate.closed = true;
}
