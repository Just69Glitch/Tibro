//! The ways to start a session.
use super::*;

impl LiveSession {
    pub fn spawn(open: LiveOpen) -> Result<Self, String> {
        Self::spawn_restored(open, None)
    }

    pub fn spawn_restored(
        open: LiveOpen,
        restored: Option<RestoredPlayback>,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored(open, Profiler::default(), restored)
    }

    pub fn spawn_profiled(open: LiveOpen, profiler: Profiler) -> Result<Self, String> {
        Self::spawn_profiled_restored(open, profiler, None)
    }

    pub fn spawn_profiled_restored(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored_inner(
            open,
            profiler,
            restored,
            None,
            None,
            None,
            Some(SubtitleProcessingOpen::default()),
        )
    }

    /// Opt in to subtitle-owned initial defaults while preserving saved selection.
    pub fn spawn_profiled_restored_with_subtitle_selection(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: SubtitleSelectionOpen,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored_inner(
            open,
            profiler,
            restored,
            Some(subtitles),
            None,
            None,
            Some(SubtitleProcessingOpen::default()),
        )
    }

    pub(super) fn spawn_profiled_restored_inner(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        gain_ramp: Option<GainRampOptions>,
        font_cache: Option<EmbeddedFontCacheSlot>,
        processing: Option<SubtitleProcessingOpen>,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored_with_processing_and_transitions(
            open,
            profiler,
            restored,
            subtitles,
            LiveTransitionOptions {
                gain_ramp,
                rate_ramp: None,
            },
            font_cache,
            processing,
        )
    }

    pub fn spawn_profiled_restored_with_processing_and_transitions(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        transitions: LiveTransitionOptions,
        font_cache: Option<EmbeddedFontCacheSlot>,
        processing: Option<SubtitleProcessingOpen>,
    ) -> Result<Self, String> {
        Self::spawn_with_transitions(
            open,
            profiler,
            restored,
            subtitles,
            SpawnTransitions { transitions },
            font_cache,
            processing,
        )
    }

    pub fn spawn_profiled_restored_with_endpoint(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        transitions: LiveTransitionOptions,
        font_cache: Option<EmbeddedFontCacheSlot>,
        output: (Option<SubtitleProcessingOpen>, Option<EndpointPresentation>),
    ) -> Result<Self, String> {
        let (processing, endpoint) = output;
        let live = Self::spawn_profiled_restored_with_processing_and_transitions(
            open,
            profiler,
            restored,
            subtitles,
            transitions,
            font_cache,
            processing,
        )?;
        live.shared.snapshot.lock().unwrap().endpoint = endpoint;
        Ok(live)
    }

    pub(super) fn spawn_with_transitions(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        options: SpawnTransitions,
        font_cache: Option<EmbeddedFontCacheSlot>,
        processing: Option<SubtitleProcessingOpen>,
    ) -> Result<Self, String> {
        let SpawnTransitions {
            transitions:
                LiveTransitionOptions {
                    gain_ramp,
                    rate_ramp,
                },
        } = options;
        if rate_ramp.is_some_and(|o| {
            !(Duration::from_millis(120)..=Duration::from_secs(1)).contains(&o.duration)
        }) {
            return Err("rate ramp duration must be between 120 ms and 1000 ms".into());
        }
        if gain_ramp.is_some_and(|ramp| {
            !(Duration::from_millis(120)..=Duration::from_millis(200)).contains(&ramp.duration)
        }) {
            return Err("gain ramp duration must be between120ms and200ms".into());
        }
        let session = open.session;
        let shared = Arc::new(Shared {
            rate_ramp,
            rate_unavailable: Default::default(),
            gain_ramp,
            font_cache,
            prepared_audio: Mutex::new(Default::default()),

            subtitle_processing: Mutex::new(subtitle_processing_gate::Gate::new(processing)),

            profiler,
            opening: crate::opening_diagnostics::OpeningDiagnostic::new(),
            inbox: Mutex::new(Inbox {
                commands: VecDeque::new(),
                in_flight: None,
                close: None,
                closed: false,
                frozen_controls: None,
                active_rate: None,
                active_gains: vec![],
            }),
            wake: OwnerWake::default(),
            cancelled: Arc::new(AtomicBool::new(false)),

            snapshot: Mutex::new(
                LiveSnapshot {
                    session,
                    revision: 0,
                    phase: LivePhase::Opening,
                    timeline: None,
                    native: None,
                    ended: false,
                    media_info: None,
                    source_identity: None,
                    thumbnail_metadata: None,
                    caption_preparation_busy: false,
                    native_playback_state: None,
                    audio: vec![],
                    enabled_audio: vec![],
                    startup_audio_policy: None,
                    subtitle_layers: vec![],
                    enabled_subtitles: vec![],
                    caption_status: CaptionStatus::Unavailable,
                    selected_subtitle: None,
                    caption_settings: Default::default(),
                    viewport: open.viewport,
                    viewport_revision: 0,
                    render_revision: 0,
                    completions: vec![],
                    last_error: None,
                    stopped: None,
                }
                .into(),
            ),
        });
        let owner = shared.clone();
        if let Some(timing) = shared.profiler.request_timing() {
            timing.mark(Operation::open(session), OwnerStage::SpawnStarted);
        }
        let worker = thread::Builder::new()
            .name(format!("tibro-playback-{}", session.0))
            .spawn(move || run(open, owner, restored, subtitles))
            .map_err(|e| e.to_string())?;

        drop(worker);
        if let Some(timing) = shared.profiler.request_timing() {
            timing.mark(Operation::open(session), OwnerStage::SpawnReturned);
        }
        Ok(Self { shared, session })
    }

    /// Opt in to gain scheduling on the existing native command owner.
    pub fn spawn_profiled_restored_with_gain_ramp(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        ramp: GainRampOptions,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored_inner(
            open,
            profiler,
            restored,
            subtitles,
            Some(ramp),
            None,
            Some(SubtitleProcessingOpen::default()),
        )
    }

    pub fn spawn_profiled_restored_with_transitions(
        open: LiveOpen,
        profiler: Profiler,
        restored: Option<RestoredPlayback>,
        subtitles: Option<SubtitleSelectionOpen>,
        gain_ramp: Option<GainRampOptions>,
        rate_ramp: Option<RateRampOptions>,
    ) -> Result<Self, String> {
        Self::spawn_profiled_restored_with_processing_and_transitions(
            open,
            profiler,
            restored,
            subtitles,
            LiveTransitionOptions {
                gain_ramp,
                rate_ramp,
            },
            None,
            Some(SubtitleProcessingOpen::default()),
        )
    }
}
