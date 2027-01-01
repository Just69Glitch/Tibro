//! Advances one exact-source preparation through the existing cache and native owners.
use super::*;
use crate::{
    audio_preparation::{self as producer, PreparationSpec},
    processing_coordinator::{
        AvailabilityOutcome, AvailabilityRequest, PreparationDirective, PreparationFeedback,
        PreparationTarget,
    },
};
use player_cache::{ArtifactId, ReadLease};
use player_core::{
    audio_processing::PreparationAction,
    jobs::{Correlation, Progress},
};
use player_engine::prepared_audio::{
    PreparedAudioBinding, PreparedAudioClaimError, PreparedAudioOutcome, PreparedAudioPair,
    PreparedAudioPhase, PreparedAudioSubmitError,
};
use player_state::{SourceIdentity, playlist::EntryToken};
use player_thumbnails::client::{AssetClient, AssetCompletion, AssetReceipt, AssetTicket};
use std::sync::atomic::{AtomicBool, Ordering};

mod native;
mod product_repair;
mod products;
use product_repair::{Diagnosis, PairReceipts, Repair};

#[derive(Default)]
pub(in crate::app) struct Runtime {
    run: Option<Run>,
    draining: Option<PreparedAudioBinding>,
    diagnosis: Option<Diagnosis>,
    idle: Option<(EntryToken, Arc<PreparationSpec>)>,
}

enum Subject {
    Lookup(AvailabilityRequest),
    Directive(PreparationDirective),
}
impl Subject {
    fn source(&self) -> &SourceIdentity {
        match self {
            Self::Lookup(r) => &r.source,
            Self::Directive(d) => &d.source,
        }
    }
    fn session(&self) -> Option<SessionId> {
        match self {
            Self::Lookup(r) => Some(r.session),
            Self::Directive(d) => match &d.target {
                PreparationTarget::Active(s) => Some(*s),
                PreparationTarget::Idle { .. } => None,
            },
        }
    }
    fn generation(&self) -> u64 {
        match self {
            Self::Lookup(r) => r.generation,
            Self::Directive(d) => d.generation,
        }
    }
    fn current(&self, state: &State) -> bool {
        let tracks = match self {
            Self::Lookup(r) if state.processing_lookup_current(r) => &r.tracks,
            Self::Directive(d) if state.processing_directive_current(d) => &d.tracks,
            _ => return false,
        };
        self.session().is_none()
            || state
                .snapshot
                .as_ref()
                .and_then(|s| s.media_info.as_ref())
                .is_some_and(|info| {
                    info.tracks
                        .iter()
                        .filter(|t| t.kind == TrackKind::Audio)
                        .map(|t| &t.id)
                        .eq(tracks)
                })
    }
    fn finish(&self, state: &mut State, feedback: PreparationFeedback) {
        match self {
            Self::Directive(d) => {
                state.report_processing(d, feedback);
            }
            Self::Lookup(r) => {
                let outcome = match feedback {
                    PreparationFeedback::Applied => AvailabilityOutcome::AlreadyActive,
                    PreparationFeedback::Cancelled => AvailabilityOutcome::Cancelled,
                    PreparationFeedback::Failed(why) => AvailabilityOutcome::Failed(why),
                    _ => return,
                };
                state.finish_processing_lookup(r, outcome);
            }
        }
    }
}

struct Product {
    lease: ReadLease,
    receipt: AssetReceipt,
    reused: bool,
}
struct MediaStamp {
    id: ArtifactId,
    receipt: AssetReceipt,
}
enum Stage {
    Start,
    Repair(Repair),
    LookupMedia(AssetTicket),
    LookupManifest {
        media: Option<Product>,
        ticket: AssetTicket,
    },
    Media {
        spec: Arc<PreparationSpec>,
        ticket: AssetTicket,
    },
    Manifest {
        media: MediaStamp,
        ticket: AssetTicket,
    },
    Reacquire {
        media: MediaStamp,
        manifest: Product,
        ticket: AssetTicket,
    },
    Admission {
        binding: PreparedAudioBinding,
        pair: PreparedAudioPair,
        until: Instant,
    },
    Verification {
        binding: PreparedAudioBinding,
        claimed: bool,
    },
    Acknowledgement {
        until: Instant,
    },
}
struct Run {
    subject: Subject,
    cancel: Arc<AtomicBool>,
    client: Option<AssetClient>,
    idle_spec: Option<Arc<PreparationSpec>>,
    initial_key: Option<DeliveryKey>,
    admitted: Option<PreparedAudioBinding>,
    receipts: Option<PairReceipts>,
    corrupt: bool,
    progress: Option<(u64, Option<u64>)>,
    stage: Option<Stage>,
}
impl State {
    pub(super) fn retain_idle_processing_spec(
        &mut self,
        occurrence: EntryToken,
        spec: PreparationSpec,
    ) {
        self.processing_settings.runtime.idle = Some((occurrence, Arc::new(spec)));
    }
    pub(super) fn cancel_idle_processing_for_input(&mut self) {
        // Only an actual input path returns the interrupted inspected inventory.
        // Errors, stale work, Clear, normal completion and Close do not retry it.
        let resume = self
            .processing_settings
            .coordinator
            .in_flight()
            .and_then(|d| {
                let PreparationTarget::Idle {
                    occurrence,
                    foreground,
                } = &d.target
                else {
                    return None;
                };
                if self.processing_active().map(|(s, _)| s) != *foreground
                    || !self
                        .playlist
                        .as_ref()
                        .is_some_and(|p| p.processing_subject_current(occurrence, &d.source))
                {
                    return None;
                }
                self.processing_settings
                    .runtime
                    .idle
                    .as_ref()
                    .filter(|(t, spec)| t == occurrence && spec.source == d.source)
                    .map(|_| ())
            })
            .and_then(|()| self.processing_settings.runtime.idle.take());
        self.processing_settings.coordinator.cancel_idle();
        self.release_cancelled_processing();
        if let (Some((occurrence, spec)), Some(playlist)) = (resume, self.playlist.as_mut()) {
            // This also releases a queued directive not yet taken by Runtime.
            playlist.release_processing_inventory_budget();
            // Run/stage retain only shared pointers. Releasing that cancelled
            // run restores the single original inventory within its budget.
            if let Ok(spec) = Arc::try_unwrap(spec) {
                playlist.return_processing_inventory_after_input(
                    occurrence,
                    spec.source,
                    spec.tracks,
                );
            }
        }
    }
    pub(super) fn authorize_processing_repair(&mut self) -> bool {
        let Some(damage) = self.processing_settings.runtime.diagnosis.as_ref() else {
            return false;
        };
        if damage.authorized || self.processing_active() != Some((damage.session, &damage.source)) {
            return false;
        }
        let generation = damage.generation;
        let Some(next) = self
            .processing_settings
            .coordinator
            .retry_corrupt_pair(generation)
        else {
            return false;
        };
        let damage = self.processing_settings.runtime.diagnosis.as_mut().unwrap();
        damage.generation = next;
        damage.authorized = true;
        true
    }
    pub(in crate::app) fn release_cancelled_processing(&mut self) {
        if let Some(run) = self
            .processing_settings
            .runtime
            .run
            .take_if(|r| r.cancel.load(Ordering::Acquire))
        {
            let mut runtime = std::mem::take(&mut self.processing_settings.runtime);
            runtime.release(self, run);
            self.processing_settings.runtime = runtime;
        }
    }
    pub(in crate::app) fn poll_processing_runtime(&mut self) {
        let mut runtime = std::mem::take(&mut self.processing_settings.runtime);
        runtime.poll(self);
        self.processing_settings.runtime = runtime;
    }
}
impl Runtime {
    fn poll(&mut self, state: &mut State) {
        if self.diagnosis.as_ref().is_some_and(|d| {
            state.processing_active() != Some((d.session, &d.source))
                || !state
                    .processing_settings
                    .coordinator
                    .owns_generation(d.generation)
                || !d.authorized && !state.processing_settings.coordinator.can_retry()
        }) {
            self.diagnosis = None;
        }
        let route = state
            .active
            .as_ref()
            .and_then(|a| a.live.prepared_audio_route());
        let current = route.as_ref().filter(|r| {
            state.processing_active() == Some((r.session, &r.source))
                && state.delivery.shows(key(r.key))
        });
        state.processing_settings.coordinator.observe_route(
            current.is_some_and(|r| r.leased),
            current.is_some_and(|r| r.leased && r.active),
        );
        if let Some(binding) = self.draining {
            if let Some(owner) = state
                .active
                .as_ref()
                .filter(|a| a.session == binding.key.session)
            {
                let _ = owner.live.take_prepared_audio_result(binding);
                if owner
                    .live
                    .prepared_audio_snapshot()
                    .slot
                    .is_some_and(|s| s.binding == binding)
                {
                    return;
                }
            }
            self.draining = None;
        }
        if self.run.is_none() {
            // The cache accepts nothing yet. A film that opens faster keeps its place;
            // once it lost its preparation here.
            if state.cache_opening() {
                return;
            }
            let next = state
                .take_processing_lookup()
                .map(|(r, c)| (Subject::Lookup(r), c))
                .or_else(|| {
                    state
                        .take_processing_directive()
                        .map(|(d, c)| (Subject::Directive(d), c))
                });
            let Some((subject, cancel)) = next else {
                self.release_idle(state);
                return;
            };
            let initial_key = subject.session().and_then(|s| {
                state
                    .snapshot
                    .as_ref()
                    .filter(|v| v.session == s)?
                    .timeline
                    .as_ref()
                    .map(|t| t.key)
            });
            let idle_spec = match &subject {
                Subject::Directive(PreparationDirective {
                    target: PreparationTarget::Idle { occurrence, .. },
                    source,
                    ..
                }) => self
                    .idle
                    .as_ref()
                    .filter(|(t, spec)| t == occurrence && &spec.source == source)
                    .map(|(_, spec)| spec.clone()),
                _ => {
                    self.release_idle(state);
                    None
                }
            };
            let stage = match self.diagnosis.take() {
                Some(d)
                    if d.authorized
                        && d.generation == subject.generation()
                        && Some(d.session) == subject.session()
                        && &d.source == subject.source()
                        && matches!(&subject,Subject::Directive(v) if v.action==PreparationAction::RequestForeground) =>
                {
                    Stage::Repair(Repair::Start(d.pair))
                }
                _ => Stage::Start,
            };
            self.run = Some(Run {
                subject,
                cancel,
                client: state
                    .thumbnails
                    .as_ref()
                    .map(PlaybackThumbnails::font_asset_client),
                idle_spec,
                initial_key,
                admitted: None,
                receipts: None,
                corrupt: false,
                progress: None,
                stage: Some(stage),
            });
        }
        let mut run = self.run.take().unwrap();
        if run.cancel.load(Ordering::Acquire) || !run.subject.current(state) {
            match &run.subject {
                Subject::Directive(d) => {
                    state
                        .processing_settings
                        .coordinator
                        .report(d, PreparationFeedback::Cancelled);
                }
                Subject::Lookup(r) => {
                    state
                        .processing_settings
                        .coordinator
                        .finish_lookup(r, AvailabilityOutcome::Cancelled);
                }
            }
        } else {
            let stage = run.stage.take().expect("one active preparation stage");
            match run.step(state, stage) {
                Ok(Some(next)) => {
                    run.stage = Some(next);
                    self.run = Some(run);
                    return;
                }
                Ok(None) => {}
                Err(why) => {
                    if run.corrupt
                        && let Some(session) = run.subject.session()
                        && let Some(pair) = run.receipts.take()
                    {
                        self.diagnosis = Some(Diagnosis {
                            session,
                            source: run.subject.source().clone(),
                            generation: run.subject.generation(),
                            authorized: false,
                            pair,
                        });
                    }
                    run.subject.finish(state, PreparationFeedback::Failed(why));
                }
            }
        }
        self.release(state, run);
    }
    fn release(&mut self, state: &mut State, run: Run) {
        if let Some(binding) = run.admitted
            && let Some(owner) = state
                .active
                .as_ref()
                .filter(|a| a.session == binding.key.session)
        {
            owner.live.cancel_prepared_audio(binding);
            self.draining = Some(binding);
        }
        if run.subject.session().is_none() {
            self.release_idle(state);
        }
    }
    fn release_idle(&mut self, state: &mut State) {
        self.idle = None;
        if let Some(p) = state.playlist.as_mut() {
            p.release_processing_inventory_budget();
        }
    }
}
impl Run {
    fn client(&self) -> Result<&AssetClient, String> {
        self.client
            .as_ref()
            .ok_or_else(|| "Media asset service unavailable".into())
    }
    fn directive(&self) -> Result<&PreparationDirective, String> {
        match &self.subject {
            Subject::Directive(d) => Ok(d),
            _ => Err("Audio preparation directive is no longer available".into()),
        }
    }
    fn applied(&self, state: &State) -> bool {
        self.subject.session().is_some_and(|s| {
            state
                .active
                .as_ref()
                .filter(|a| a.session == s)
                .and_then(|a| a.live.prepared_audio_route())
                .is_some_and(|r| {
                    r.session == s
                        && &r.source == self.subject.source()
                        && r.active
                        && r.leased
                        && state.delivery.shows(key(r.key))
                })
        })
    }
    fn step(&mut self, state: &mut State, stage: Stage) -> Result<Option<Stage>, String> {
        if matches!(stage, Stage::Start) && self.applied(state) {
            self.subject.finish(state, PreparationFeedback::Applied);
            return Ok(None);
        }
        match stage {
            Stage::Admission { .. }
            | Stage::Verification { .. }
            | Stage::Acknowledgement { .. } => self.native(state, stage),
            Stage::Repair(repair) => self.repair(state, repair),
            stage => self.products(state, stage),
        }
    }
}
fn failure(e: player_jobs::JobFailure) -> String {
    format!(
        "{:?}: {}",
        e.class,
        e.message.chars().take(180).collect::<String>()
    )
}

// Every BASE/PRESS order uses the same minimum delivery and maximum gap.
// Keep this independent of the chronology checks specific to each order.
