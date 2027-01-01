use crate::words::{key, with};
use player_core::{
    audio_processing::{PreparationAction, ProcessingPreferences},
    jobs::Priority,
};
use player_engine::session::{SessionId, TrackDescriptor, TrackId};
use player_state::{
    SourceIdentity, audio_processing_settings::ProcessingSettings, playlist::EntryToken,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreparationTarget {
    Active(SessionId),
    Idle {
        occurrence: EntryToken,
        foreground: Option<SessionId>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparationDirective {
    pub target: PreparationTarget,
    pub source: SourceIdentity,
    pub generation: u64,
    pub tracks: Vec<TrackId>,
    pub action: PreparationAction,
    pub priority: Priority,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreparationFeedback {
    Progress { completed: u64, total: Option<u64> },
    Verified,
    CachedIdle,
    AvailableInactive,
    Applied,
    Failed(String),
    Cancelled,
}
use player_core::{
    audio_policy::{AudioTrackHint, MAX_AUDIO_TRACKS, classify_audio},
    audio_processing::{
        ProcessingOverride, ProcessingPlan, ProcessingPrompts, idle_preparation, processing_plan,
    },
};
use player_engine::session::TrackKind;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(PartialEq, Eq)]
struct Ready {
    session: SessionId,
    source: SourceIdentity,
    tracks: Vec<TrackId>,
    preferences: ProcessingPreferences,
    override_mode: ProcessingOverride,
    plan: ProcessingPlan,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AvailabilityRequest {
    pub session: SessionId,
    pub source: SourceIdentity,
    pub tracks: Vec<TrackId>,
    pub generation: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AvailabilityOutcome {
    AlreadyActive,
    Available,
    Missing,
    Failed(String),
    Cancelled,
}
struct Lookup {
    request: AvailabilityRequest,
    cancelled: Arc<AtomicBool>,
    queued: bool,
}
struct Flight {
    directive: PreparationDirective,
    cancelled: Arc<AtomicBool>,
    queued: bool,
}
#[derive(Default)]
pub(crate) struct ProcessingCoordinator {
    active: Option<Ready>,
    flight: Option<Flight>,
    lookup: Option<Lookup>,
    lookup_failed: bool,
    applied: bool,
    generation: u64,
    prompts: ProcessingPrompts,
    question: Option<u64>,
    failed: bool,
    notice: String,
}

fn inventory(
    tracks: &[TrackDescriptor],
) -> Option<(Vec<TrackId>, player_core::audio_policy::AudioProfile)> {
    let mut ids = Vec::new();
    let mut hints = Vec::new();
    for t in tracks.iter().filter(|t| t.kind == TrackKind::Audio) {
        if ids.len() >= MAX_AUDIO_TRACKS
            || t.id.0.is_empty()
            || t.id.0.len() > 4096
            || t.id.0.contains('\0')
            || ids.contains(&t.id)
        {
            return None;
        }
        ids.push(t.id.clone());
        hints.push(AudioTrackHint {
            language: t.language.as_deref(),
            title: t.title.as_deref(),
            is_default: t.is_default,
        });
    }
    Some((ids, classify_audio(&hints).ok()?))
}
pub(crate) struct IdleAvailability {
    pub user_idle: bool,
    pub verified: bool,
}

impl ProcessingCoordinator {
    fn revoke(&mut self) {
        if let Some(lookup) = self.lookup.take() {
            lookup.cancelled.store(true, Ordering::Release);
        }
        self.lookup_failed = false;
        if let Some(old) = self.flight.take() {
            old.cancelled.store(true, Ordering::Release)
        }
        self.prompts.invalidate();
        self.question = None;
    }
    pub fn invalidate(&mut self) {
        self.revoke();
        self.active = None;
        self.applied = false;
        self.failed = false;
        self.notice.clear();
    }
    pub fn clear_preparations(&mut self) {
        self.revoke();
        self.failed = false;
        self.notice = if self.applied {
            key::MESSAGES_PREPARING_PREPARED_AUDIO_ACTIVE
        } else {
            key::MESSAGES_PREPARING_PENDING_PREPARATION_CLEARED
        }
        .into();
    }
    pub fn clear_source(&mut self, source: &SourceIdentity) {
        if self
            .flight
            .as_ref()
            .is_some_and(|f| &f.directive.source == source)
            || self.active.as_ref().is_some_and(|r| &r.source == source) && self.flight.is_none()
        {
            self.clear_preparations()
        }
    }
    pub fn cancel_idle(&mut self) {
        if self
            .flight
            .as_ref()
            .is_some_and(|f| matches!(f.directive.target, PreparationTarget::Idle { .. }))
        {
            self.revoke();
            self.notice = key::MESSAGES_PREPARING_IDLE_PREPARATION_CANCELLED.into();
        }
    }
    fn next(&mut self) -> Option<u64> {
        let Some(value) = self.generation.checked_add(1) else {
            self.notice = key::MESSAGES_COUNTER_EXHAUSTED.into();
            return None;
        };
        self.generation = value;
        Some(value)
    }
    fn queue(&mut self, directive: PreparationDirective) {
        self.queue_using(directive, Arc::new(AtomicBool::new(false)));
    }
    fn queue_using(&mut self, directive: PreparationDirective, cancelled: Arc<AtomicBool>) {
        self.revoke();
        self.failed = false;
        self.notice = key::MESSAGES_PREPARING_AUDIO_PREPARATION_QUEUED.into();
        self.flight = Some(Flight {
            directive,
            cancelled,
            queued: true,
        });
    }
    fn queue_active(&mut self, generation: u64, action: PreparationAction, priority: Priority) {
        let Some(ready) = &self.active else { return };
        self.queue(PreparationDirective {
            target: PreparationTarget::Active(ready.session),
            source: ready.source.clone(),
            tracks: ready.tracks.clone(),
            generation,
            action,
            priority,
        });
    }
    pub fn observe_ready(
        &mut self,
        session: SessionId,
        source: &SourceIdentity,
        tracks: &[TrackDescriptor],
        settings: &ProcessingSettings,
    ) {
        let preferences = settings.preferences;
        let override_mode = settings.override_for(source);
        // Native discovery is immutable in a live session. A changed ID inventory
        // after recovery still fences preparation without cloning it each poll.
        if self.active.as_ref().is_some_and(|old| {
            old.session == session
                && &old.source == source
                && old.preferences == preferences
                && old.override_mode == override_mode
                && old.tracks.iter().eq(tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Audio)
                    .map(|t| &t.id))
        }) {
            return;
        }
        self.invalidate();
        let Some((ids, profile)) = inventory(tracks) else {
            self.notice = key::MESSAGES_PREPARING_AUDIO_PREPARATION_INVENTORY_EXCEEDS.into();
            return;
        };
        let plan = processing_plan(preferences.mode, override_mode, &profile);
        self.active = Some(Ready {
            session,
            source: source.clone(),
            tracks: ids,
            preferences,
            override_mode,
            plan,
        });
        if preferences.separation_enabled
            && plan.prepare_after_ready
            && let Some(generation) = self.next()
        {
            self.queue_active(
                generation,
                PreparationAction::RequestForeground,
                Priority::P1ActiveVideo,
            )
        }
    }
    pub fn has_active(&self) -> bool {
        self.active.is_some()
    }
    pub fn automatic(
        tracks: &[TrackDescriptor],
        settings: &ProcessingSettings,
        source: &SourceIdentity,
    ) -> bool {
        inventory(tracks).is_none_or(|(_, profile)| {
            processing_plan(
                settings.preferences.mode,
                settings.override_for(source),
                &profile,
            )
            .prepare_after_ready
        })
    }
    pub fn can_request(&self) -> bool {
        self.active.as_ref().is_some_and(|r| {
            r.preferences.separation_enabled && (r.plan.on_demand || r.plan.prepare_after_ready)
        })
    }

    pub fn request_lookup(&mut self) {
        if !self.can_request() {
            return;
        }
        let Some(generation) = self.next() else {
            return;
        };
        self.revoke();
        self.failed = false;
        let r = self.active.as_ref().unwrap();
        self.lookup = Some(Lookup {
            request: AvailabilityRequest {
                session: r.session,
                source: r.source.clone(),
                tracks: r.tracks.clone(),
                generation,
            },
            cancelled: Arc::new(AtomicBool::new(false)),
            queued: true,
        });
        self.notice = key::MESSAGES_PREPARING_CHECKING_PREPARED_AUDIO.into();
    }
    pub fn take_lookup(&mut self) -> Option<(AvailabilityRequest, Arc<AtomicBool>)> {
        let lookup = self.lookup.as_mut()?;
        std::mem::replace(&mut lookup.queued, false)
            .then(|| (lookup.request.clone(), lookup.cancelled.clone()))
    }
    pub fn lookup_current(&self, r: &AvailabilityRequest) -> bool {
        self.lookup.as_ref().is_some_and(|l| &l.request == r)
    }
    pub fn finish_lookup(&mut self, r: &AvailabilityRequest, outcome: AvailabilityOutcome) -> bool {
        if !self.lookup_current(r) {
            return false;
        }
        let lookup = self.lookup.take().unwrap();
        match outcome {
            AvailabilityOutcome::AlreadyActive => {
                self.applied = true;
                self.notice = key::MESSAGES_PREPARING_PREPARED_AUDIO_ACTIVE.into();
            }
            AvailabilityOutcome::Available => {
                self.queue_using(
                    PreparationDirective {
                        target: PreparationTarget::Active(r.session),
                        source: r.source.clone(),
                        tracks: r.tracks.clone(),
                        generation: r.generation,
                        action: PreparationAction::UsePrepared,
                        priority: Priority::P0ActiveUserRequest,
                    },
                    lookup.cancelled,
                );
            }
            AvailabilityOutcome::Missing => {
                let confirm = self.active.as_ref().unwrap().preferences.confirm_on_demand;
                let action = self.prompts.on_demand(r.generation, confirm, false);
                if action == PreparationAction::AskConfirmation {
                    self.question = Some(r.generation);
                    self.notice = key::MESSAGES_PREPARING_PREPARE_AUDIO_CURRENT_MEDIA.into();
                } else {
                    self.queue_active(r.generation, action, Priority::P0ActiveUserRequest);
                }
            }
            AvailabilityOutcome::Failed(why) => {
                self.failed = true;
                self.lookup_failed = true;
                self.notice = with(
                    key::MESSAGES_PREPARING_AUDIO_PREPARATION_LOOKUP_FAILED,
                    &[&why.chars().take(192).collect::<String>()],
                );
            }
            AvailabilityOutcome::Cancelled => {
                self.notice = key::MESSAGES_PREPARING_AUDIO_PREPARATION_LOOKUP_CANCELLED.into();
            }
        }
        true
    }
    pub fn prompt_generation(&self) -> Option<u64> {
        self.question
    }
    pub fn answer(&mut self, generation: u64, yes: bool, skip: bool) {
        if self.question != Some(generation) {
            return;
        }
        let action = self.prompts.answer(generation, yes, skip);
        self.question = None;
        if action == PreparationAction::RequestForeground && self.can_request() {
            self.queue_active(generation, action, Priority::P0ActiveUserRequest)
        } else {
            self.notice = key::MESSAGES_PREPARING_AUDIO_PREPARATION_DECLINED.into();
        }
    }
    pub fn can_retry(&self) -> bool {
        self.failed && self.can_request()
    }
    pub fn owns_generation(&self, generation: u64) -> bool {
        self.generation == generation
    }
    pub fn retry_corrupt_pair(&mut self, generation: u64) -> Option<u64> {
        if !self.can_retry() || !self.owns_generation(generation) {
            return None;
        }
        let next = self.next()?;
        self.queue_active(
            next,
            PreparationAction::RequestForeground,
            Priority::P0ActiveUserRequest,
        );
        Some(next)
    }
    pub fn retry(&mut self) {
        if self.lookup_failed && self.can_retry() {
            self.request_lookup();
            return;
        }
        if self.can_retry()
            && let Some(generation) = self.next()
        {
            self.queue_active(
                generation,
                PreparationAction::RequestForeground,
                Priority::P0ActiveUserRequest,
            )
        }
    }
    pub fn idle_available(&self) -> bool {
        self.flight.is_none() && self.lookup.is_none() && self.question.is_none() && !self.failed
    }
    pub fn offer_idle(
        &mut self,
        occurrence: EntryToken,
        foreground: Option<SessionId>,
        source: &SourceIdentity,
        tracks: &[TrackDescriptor],
        prefs: &ProcessingPreferences,
        availability: IdleAvailability,
    ) {
        if !self.idle_available()
            || self.active.as_ref().map(|r| r.session) != foreground
            || self.active.as_ref().is_some_and(|r| &r.source == source)
        {
            return;
        }
        let action = idle_preparation(
            prefs.separation_enabled && prefs.idle_preparation,
            availability.user_idle,
            tracks.iter().any(|t| t.kind == TrackKind::Audio),
            availability.verified,
        );
        if action != PreparationAction::RequestIdle {
            return;
        }
        let Some((tracks, _)) = inventory(tracks) else {
            return;
        };
        let Some(generation) = self.next() else {
            return;
        };
        self.queue(PreparationDirective {
            target: PreparationTarget::Idle {
                occurrence,
                foreground,
            },
            source: source.clone(),
            generation,
            tracks,
            action,
            priority: Priority::P3Background,
        });
    }
    pub fn take_directive(&mut self) -> Option<PreparationDirective> {
        let flight = self.flight.as_mut()?;
        std::mem::replace(&mut flight.queued, false).then(|| flight.directive.clone())
    }
    pub fn in_flight(&self) -> Option<&PreparationDirective> {
        self.flight.as_ref().map(|f| &f.directive)
    }
    pub fn current(&self, d: &PreparationDirective) -> bool {
        self.in_flight() == Some(d)
    }
    pub fn cancellation(&self, d: &PreparationDirective) -> Option<Arc<AtomicBool>> {
        self.flight
            .as_ref()
            .filter(|f| &f.directive == d)
            .map(|f| f.cancelled.clone())
    }
    pub fn report(&mut self, d: &PreparationDirective, feedback: PreparationFeedback) -> bool {
        if !self.current(d) {
            return false;
        }
        let active = matches!(d.target, PreparationTarget::Active(_));
        self.notice = match feedback {
            PreparationFeedback::Progress { completed, total } => {
                return if total.is_some_and(|t| t < completed) {
                    false
                } else {
                    self.notice = total.map_or_else(
                        || format!("{} · {completed}", key::MESSAGES_PREPARING_PREPARING_AUDIO),
                        |t| {
                            format!(
                                "{} · {completed}/{t}",
                                key::MESSAGES_PREPARING_PREPARING_AUDIO
                            )
                        },
                    );
                    true
                };
            }
            PreparationFeedback::Verified if active => {
                self.notice = key::MESSAGES_PREPARING_PREPARED_AUDIO_VERIFIED_ACTIVATION.into();
                return true;
            }
            PreparationFeedback::Verified => {
                key::MESSAGES_PREPARING_IDLE_AUDIO_PREPARATION_VERIFIED.into()
            }
            PreparationFeedback::CachedIdle if !active => {
                key::MESSAGES_PREPARING_IDLE_AUDIO_ALREADY_CACHED.into()
            }
            PreparationFeedback::AvailableInactive if active => {
                self.applied = false;
                key::MESSAGES_PREPARING_PREPARED_AUDIO_AVAILABLE_NO.into()
            }
            PreparationFeedback::CachedIdle | PreparationFeedback::AvailableInactive => {
                return false;
            }
            PreparationFeedback::Applied if active => {
                self.applied = true;
                key::MESSAGES_PREPARING_PREPARED_AUDIO_ACTIVE.into()
            }
            PreparationFeedback::Applied => return false,
            PreparationFeedback::Failed(message) => {
                self.failed = active;
                eprintln!("Audio preparation failed: {message}");
                with(
                    key::MESSAGES_PREPARING_AUDIO_PREPARATION_FAILED,
                    &[&message.chars().take(192).collect::<String>()],
                )
            }
            PreparationFeedback::Cancelled => {
                key::MESSAGES_PREPARING_AUDIO_PREPARATION_CANCELLED.into()
            }
        };
        // Applied owns its acquired leases. Clearing future jobs must never flip
        // the completed route's cancellation handle or release its files.
        self.flight = None;
        true
    }
    pub fn observe_route(&mut self, leased: bool, active: bool) {
        if self.active.is_none() || self.in_flight().is_some() || self.lookup.is_some() {
            return;
        }
        if self.applied == active {
            return;
        }
        self.applied = active;
        // Keep prompt, retry and idle notices independently of foreground route state.
        if !self.failed
            && self.question.is_none()
            && (self.notice.is_empty()
                || self.notice == key::MESSAGES_PREPARING_INTERNAL_PLAYBACK
                || [
                    key::MESSAGES_PREPARING_PREPARED_AUDIO_ACTIVE,
                    key::MESSAGES_PREPARING_PREPARED_AUDIO_AVAILABLE_NO,
                    key::MESSAGES_PREPARING_PREPARED_AUDIO_VERIFIED_ACTIVATION,
                ]
                .contains(&self.notice.as_str()))
        {
            self.notice = if active {
                key::MESSAGES_PREPARING_PREPARED_AUDIO_ACTIVE
            } else if leased {
                key::MESSAGES_PREPARING_PREPARED_AUDIO_AVAILABLE_NO
            } else {
                key::MESSAGES_PREPARING_INTERNAL_PLAYBACK
            }
            .into();
        }
    }
    pub fn active_status(&self) -> &str {
        if self
            .in_flight()
            .is_some_and(|d| matches!(d.target, PreparationTarget::Idle { .. }))
            || [
                key::MESSAGES_PREPARING_IDLE_PREPARATION_CANCELLED,
                key::MESSAGES_PREPARING_IDLE_AUDIO_PREPARATION_VERIFIED,
                key::MESSAGES_PREPARING_IDLE_AUDIO_ALREADY_CACHED,
            ]
            .contains(&self.notice.as_str())
        {
            if self.applied {
                key::MESSAGES_PREPARING_PREPARED_AUDIO_ACTIVE
            } else {
                key::MESSAGES_PREPARING_INTERNAL_PLAYBACK
            }
        } else {
            self.status()
        }
    }
    pub fn status(&self) -> &str {
        if self.notice.is_empty() {
            key::MESSAGES_PREPARING_INTERNAL_PLAYBACK
        } else {
            &self.notice
        }
    }
}
