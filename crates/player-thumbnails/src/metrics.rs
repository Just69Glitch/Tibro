use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NativeStage {
    #[default]
    Idle,
    PermitAcquire,
    NativeInit,
    GraphAssembly,
    PausedCall,
    StreamSelection,
    InputCaps,
    InitialPreroll,
    DurationQuery,
    SeekSend,
    MatchingSegment,
    SampleValidation,
    CellCopy,
    Dispose,
    OwnerWitness,
    JpegEncode,
    ArtifactWrite,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageSnapshot {
    pub stage: NativeStage,
    pub elapsed_ms: u64,
    pub first_failure_stage: Option<NativeStage>,
}
struct StageState {
    stage: NativeStage,
    since: Instant,
    first_failure_stage: Option<NativeStage>,
}
impl Default for StageState {
    fn default() -> Self {
        Self {
            stage: NativeStage::Idle,
            since: Instant::now(),
            first_failure_stage: None,
        }
    }
}

#[derive(Default)]
pub struct Metrics {
    pub(crate) factory_creations: AtomicU64,
    pub(crate) graph_creations: AtomicU64,
    pub(crate) live_graphs: AtomicU64,
    pub(crate) peak_graphs: AtomicU64,
    pub(crate) audio_decoders: AtomicU64,
    pub(crate) video_decoders: AtomicU64,
    pub(crate) raw_audio_pads: AtomicU64,
    pub(crate) poll_steps: AtomicU64,
    pub(crate) wait_steps: AtomicU64,
    pub(crate) released_graphs: AtomicU64,
    pub(crate) retained_native_owners: AtomicU64,
    pub(crate) seeks_started: AtomicU64,
    pub(crate) frames_copied: AtomicU64,
    stage: Mutex<StageState>,
    pub(crate) cost: Mutex<crate::cost::CostState>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub factory_creations: u64,
    pub graph_creations: u64,
    pub live_graphs: u64,
    pub peak_graphs: u64,
    pub audio_decoders: u64,
    pub video_decoders: u64,
    pub raw_audio_pads: u64,
    pub poll_steps: u64,
    pub wait_steps: u64,
    pub released_graphs: u64,
    pub retained_native_owners: u64,
    pub seeks_started: u64,
    pub frames_copied: u64,
}
impl Metrics {
    pub(crate) fn observe(&self, stage: NativeStage) {
        let mut state = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        // Decoder callbacks can finish after the owner starts taking the
        // graph down. Preserve the owner's stage and its elapsed time.
        if matches!(
            state.stage,
            NativeStage::Dispose | NativeStage::OwnerWitness
        ) && matches!(stage, NativeStage::InputCaps | NativeStage::StreamSelection)
        {
            return;
        }
        if state.stage != stage {
            state.stage = stage;
            state.since = Instant::now();
        }
    }
    pub(crate) fn observe_failure(&self) {
        let mut state = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        let stage = state.stage;
        state.first_failure_stage.get_or_insert(stage);
    }
    pub fn stage_snapshot(&self) -> StageSnapshot {
        let state = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        StageSnapshot {
            stage: state.stage,
            elapsed_ms: state.since.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            first_failure_stage: state.first_failure_stage,
        }
    }
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            factory_creations: self.factory_creations.load(Ordering::Relaxed),
            graph_creations: self.graph_creations.load(Ordering::Relaxed),
            live_graphs: self.live_graphs.load(Ordering::Acquire),
            peak_graphs: self.peak_graphs.load(Ordering::Relaxed),
            audio_decoders: self.audio_decoders.load(Ordering::Relaxed),
            video_decoders: self.video_decoders.load(Ordering::Relaxed),
            raw_audio_pads: self.raw_audio_pads.load(Ordering::Relaxed),
            poll_steps: self.poll_steps.load(Ordering::Relaxed),
            wait_steps: self.wait_steps.load(Ordering::Relaxed),
            released_graphs: self.released_graphs.load(Ordering::Relaxed),
            retained_native_owners: self.retained_native_owners.load(Ordering::Acquire),
            seeks_started: self.seeks_started.load(Ordering::Relaxed),
            frames_copied: self.frames_copied.load(Ordering::Relaxed),
        }
    }
}
