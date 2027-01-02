use super::*;
use crate::words::{key, with};
use crate::{
    processing_coordinator::ProcessingCoordinator, state_worker::ProcessingSettingsStatus,
};
use player_core::audio_processing::{ProcessingOverride, ProcessingPreferences};
use player_state::{SourceIdentity, audio_processing_settings::ProcessingSettings};

#[derive(Clone)]
pub(in crate::app) enum Edit {
    Global(ProcessingPreferences),
    IdleInterval(f64),
    Reset,
    Override {
        session: SessionId,
        source: SourceIdentity,
        mode: ProcessingOverride,
    },
    Prepare(SessionId),
    Retry(SessionId),
    Answer {
        generation: u64,
        yes: bool,
        skip: bool,
    },
}
#[derive(Default)]
pub(in crate::app) struct Settings {
    pub committed: Option<Arc<ProcessingSettings>>,
    pub revision: Option<u64>,
    pub pending: Option<(u64, Arc<ProcessingSettings>)>,
    pub notice: Option<String>,
    pub coordinator: ProcessingCoordinator,
    pub runtime: super::processing_runtime::Runtime,
    pub inactivity: super::processing_inactivity::Inactivity,
    pub last_idle: Option<(player_state::playlist::EntryToken, SourceIdentity, String)>,
}
use crate::processing_coordinator::{PreparationDirective, PreparationFeedback, PreparationTarget};
use std::sync::atomic::AtomicBool;

impl State {
    pub(in crate::app) fn processing_active(&self) -> Option<(SessionId, &SourceIdentity)> {
        if self.shutdown || self.pending.is_some() {
            return None;
        }
        let snapshot = self.snapshot.as_ref()?;
        let owner = self.active.as_ref()?;
        if owner.closing
            || owner.session != snapshot.session
            || owner.session.0 != self.delivery.accepted_key().session
            || snapshot.phase != LivePhase::Ready
        {
            return None;
        }
        Some((owner.session, snapshot.source_identity.as_ref()?))
    }
    pub(in crate::app) fn processing_editable(&self) -> bool {
        !self.shutdown
            && self.processing_settings.committed.is_some()
            && self.storage.as_ref().is_some_and(|worker| {
                let s = worker.status_with_processing_settings();
                s.playback.ready && !s.playback.closed && s.settings.is_some()
            })
    }
    pub(in crate::app) fn sync_processing_settings(&mut self, s: &ProcessingSettingsStatus) {
        let state = &mut self.processing_settings;
        if state.revision.is_some_and(|rev| s.revision < rev) {
            return;
        }
        if let Some(value) = &s.settings {
            state.committed = Some(value.clone());
            state.revision = Some(s.revision);
        }
        if let Some((ticket, expected)) = &state.pending {
            if let Some((_, why)) = s.rejection.as_ref().filter(|(t, _)| t == ticket) {
                state.notice = Some(with(
                    key::MESSAGES_PREPARING_AUDIO_SETTINGS_REJECTED,
                    &[&why.chars().take(192).collect::<String>()],
                ));
                state.pending = None;
            } else if s.revision == *ticket && s.settings.as_ref() == Some(expected) {
                state.pending = None;
                state.notice = Some(key::MESSAGES_PREPARING_AUDIO_SETTINGS_SAVED.into());
            } else if let Some(error) = &s.error {
                state.notice = Some(with(
                    key::MESSAGES_PREPARING_AUDIO_SAVE_PENDING,
                    &[&error.chars().take(192).collect::<String>()],
                ));
            }
        } else if state.committed.is_none()
            && let Some(error) = &s.error
        {
            state.notice = Some(with(
                key::MESSAGES_PREPARING_AUDIO_SETTINGS_UNAVAILABLE_BECAUSE,
                &[&error.chars().take(192).collect::<String>()],
            ));
        }
        self.refresh_processing();
        self.sync_processing_details();
    }
    pub(super) fn sync_processing_details(&mut self) {
        let active = self.processing_active().map(|(id, _)| id);
        let Some(playlist) = &mut self.playlist else {
            return;
        };
        let Some(view) = playlist.details() else {
            return;
        };
        let coord = &self.processing_settings.coordinator;
        let flight = coord.in_flight();
        let active_token = playlist.current_poster_token();
        let mut status = None;
        if let Some(d) = flight
            && let PreparationTarget::Idle { occurrence, .. } = &d.target
            && occurrence == &view.token
        {
            status = Some((occurrence, &d.source, coord.status()));
        } else if let (Some(key), Some(token), Some(snap)) =
            (active, active_token.as_ref(), self.snapshot.as_ref())
            && key == snap.session
            && token == &view.token
            && let Some(source) = &snap.source_identity
        {
            status = Some((token, source, coord.active_status()));
        } else if let Some((token, source, notice)) = &self.processing_settings.last_idle
            && token == &view.token
        {
            status = Some((token, source, notice.as_str()));
        }
        playlist.set_processing_details(status);
    }
    pub(in crate::app) fn refresh_processing(&mut self) {
        if self.shutdown {
            return;
        }
        self.refresh_processing_activity_scope();
        let Some(doc) = self.processing_settings.committed.clone() else {
            return;
        };
        let enable_idle = self.processing_settings.pending.is_none()
            && doc.preferences.separation_enabled
            && doc.preferences.idle_preparation;
        if let Some(playlist) = &mut self.playlist {
            playlist.set_processing_inventory_enabled(enable_idle)
        }
        if self.processing_settings.pending.is_some() {
            return;
        }
        if self.processing_active().is_some() {
            let snapshot = self.snapshot.as_ref().unwrap();
            if let (Some(source), Some(info)) = (&snapshot.source_identity, &snapshot.media_info) {
                self.processing_settings.coordinator.observe_ready(
                    snapshot.session,
                    source,
                    &info.tracks,
                    &doc,
                );
            }
        } else if self.processing_settings.coordinator.has_active() {
            self.processing_settings.coordinator.invalidate();
        }
        if !enable_idle {
            return;
        }
        let idle = !self.foreground_blocks_prune() && self.processing_user_idle();
        if !idle {
            self.processing_settings.coordinator.cancel_idle();
            self.release_cancelled_processing();
            return;
        }
        if let Some(d) = self.processing_settings.coordinator.in_flight()
            && matches!(&d.target, PreparationTarget::Idle { .. })
            && !self.processing_directive_current(d)
        {
            self.processing_settings.coordinator.cancel_idle();
            self.release_cancelled_processing();
        }
        if !self.processing_settings.coordinator.idle_available() {
            return;
        }
        let foreground = self.processing_active().map(|(k, _)| k);
        if let Some(candidate) = self
            .playlist
            .as_mut()
            .and_then(PlaylistRuntime::take_processing_inventory)
        {
            // A source set to prepare automatically is handled on Ready. Idle
            // preparation is for eligible internal tracks on a different row.
            let implicit =
                ProcessingCoordinator::automatic(&candidate.tracks, &doc, &candidate.source);
            if !implicit {
                self.processing_settings.coordinator.offer_idle(
                    candidate.occurrence.clone(),
                    foreground,
                    &candidate.source,
                    &candidate.tracks,
                    &doc.preferences,
                    crate::processing_coordinator::IdleAvailability {
                        user_idle: true,
                        verified: false,
                    },
                );
                if self.processing_settings.coordinator.in_flight().is_some_and(|d|
                    matches!(&d.target, PreparationTarget::Idle { occurrence, .. } if occurrence == &candidate.occurrence)
                    && d.source == candidate.source)
                {
                    if let Some(playlist) = &mut self.playlist {
                        playlist.reserve_processing_inventory_budget(&candidate);
                    }
                    self.retain_idle_processing_spec(candidate.occurrence, crate::audio_preparation::PreparationSpec {
                        source: candidate.source,
                        tracks: candidate.tracks,
                    });
                }
            }
        }
    }
    pub(in crate::app) fn request_processing_edit(&mut self, edit: Edit) {
        if self.shutdown {
            return;
        }
        self.note_processing_activity();
        match edit {
            Edit::Prepare(session) | Edit::Retry(session)
                if self.processing_active().map(|(s, _)| s) != Some(session) =>
            {
                return;
            }
            Edit::Prepare(_) => {
                if self.processing_settings.pending.is_none() {
                    self.processing_settings.coordinator.request_lookup();
                    self.release_cancelled_processing();
                }
                return;
            }
            Edit::Retry(_) => {
                if self.processing_settings.pending.is_none() {
                    if !self.authorize_processing_repair() {
                        self.processing_settings.coordinator.retry()
                    }
                    self.release_cancelled_processing();
                }
                return;
            }
            Edit::Answer {
                generation,
                yes,
                skip,
            } => {
                if self.processing_settings.pending.is_none() && self.processing_active().is_some()
                {
                    self.processing_settings
                        .coordinator
                        .answer(generation, yes, skip)
                }
                return;
            }
            _ => {}
        }
        if !self.processing_editable() {
            self.processing_settings.notice =
                Some(key::MESSAGES_PREPARING_AUDIO_SETTINGS_UNAVAILABLE.into());
            return;
        }
        let mut next = self
            .processing_settings
            .pending
            .as_ref()
            .map(|(_, v)| v.as_ref())
            .or(self.processing_settings.committed.as_deref())
            .unwrap()
            .clone();
        match edit {
            Edit::Global(p) => next.preferences = p,
            Edit::IdleInterval(seconds) => {
                if let Err(error) = next.set_idle_interval_seconds(seconds) {
                    self.processing_settings.notice = Some(with(
                        key::MESSAGES_PREPARING_IDLE_INTERVAL_REJECTED,
                        &[&error],
                    ));
                    return;
                }
            }
            Edit::Reset => next = ProcessingSettings::default(),
            Edit::Override {
                session,
                source,
                mode,
            } => {
                if self.processing_active() != Some((session, &source)) {
                    self.processing_settings.notice =
                        Some(key::MESSAGES_PREPARING_MEDIA_CHANGED_BEFORE_OVERRIDE.into());
                    return;
                }
                if let Err(e) = next.set_override(source, mode) {
                    self.processing_settings.notice =
                        Some(with(key::MESSAGES_PREPARING_OVERRIDE_REJECTED, &[&e]));
                    return;
                }
            }
            _ => return,
        }
        let ticket = self.storage_next;
        let Some(following) = ticket.checked_add(1) else {
            self.processing_settings.notice = Some(key::MESSAGES_COUNTER_EXHAUSTED.into());
            return;
        };
        let next = Arc::new(next);
        match self
            .storage
            .as_ref()
            .unwrap()
            .set_processing_settings(ticket, next.clone())
        {
            Ok(()) => {
                self.storage_next = following;
                self.processing_settings.coordinator.clear_preparations();
                self.release_cancelled_processing();
                self.processing_settings.pending = Some((ticket, next));
                self.processing_settings.notice =
                    Some(key::MESSAGES_PREPARING_SAVING_AUDIO_SETTINGS.into());
            }
            Err(error) => {
                self.processing_settings.notice = Some(with(
                    key::MESSAGES_PREPARING_AUDIO_SETTINGS_REQUEST_REJECTED,
                    &[&format_args!("{:?}", error)],
                ))
            }
        }
    }
    pub(super) fn take_processing_lookup(
        &mut self,
    ) -> Option<(
        crate::processing_coordinator::AvailabilityRequest,
        Arc<AtomicBool>,
    )> {
        let (request, cancelled) = self.processing_settings.coordinator.take_lookup()?;
        if !self.processing_lookup_current(&request) {
            self.processing_settings.coordinator.finish_lookup(
                &request,
                crate::processing_coordinator::AvailabilityOutcome::Cancelled,
            );
            return None;
        }
        Some((request, cancelled))
    }
    pub(super) fn processing_lookup_current(
        &self,
        r: &crate::processing_coordinator::AvailabilityRequest,
    ) -> bool {
        self.processing_settings.pending.is_none()
            && self.processing_active() == Some((r.session, &r.source))
            && self.processing_settings.coordinator.lookup_current(r)
    }
    pub(super) fn finish_processing_lookup(
        &mut self,
        r: &crate::processing_coordinator::AvailabilityRequest,
        outcome: crate::processing_coordinator::AvailabilityOutcome,
    ) -> bool {
        self.processing_lookup_current(r)
            && self
                .processing_settings
                .coordinator
                .finish_lookup(r, outcome)
    }
    pub(super) fn take_processing_directive(
        &mut self,
    ) -> Option<(PreparationDirective, Arc<AtomicBool>)> {
        let d = self.processing_settings.coordinator.take_directive()?;
        if !self.processing_directive_current(&d) {
            self.processing_settings
                .coordinator
                .report(&d, PreparationFeedback::Cancelled);
            return None;
        }
        let cancel = self.processing_settings.coordinator.cancellation(&d)?;
        Some((d, cancel))
    }
    /// A lookup or a prompt alone is not an active preparation.
    pub(in crate::app) fn playlist_preparation(&self) -> Option<&PreparationTarget> {
        let directive = self.processing_settings.coordinator.in_flight()?;
        self.processing_directive_current(directive)
            .then_some(&directive.target)
    }
    pub(super) fn processing_directive_current(&self, d: &PreparationDirective) -> bool {
        if self.shutdown
            || self.processing_settings.pending.is_some()
            || !self.processing_settings.coordinator.current(d)
        {
            return false;
        }
        match &d.target {
            PreparationTarget::Active(session) => {
                self.processing_active() == Some((*session, &d.source))
            }
            PreparationTarget::Idle {
                occurrence,
                foreground,
            } => {
                self.processing_active().map(|(s, _)| s) == *foreground
                    && !self.foreground_blocks_prune()
                    && self.processing_user_idle()
                    && self
                        .playlist
                        .as_ref()
                        .is_some_and(|r| r.processing_subject_current(occurrence, &d.source))
            }
        }
    }
    pub(super) fn report_processing(
        &mut self,
        d: &PreparationDirective,
        feedback: PreparationFeedback,
    ) -> bool {
        if !self.processing_directive_current(d)
            || !self.processing_settings.coordinator.report(d, feedback)
        {
            return false;
        }
        if let PreparationTarget::Idle { occurrence, .. } = &d.target
            && self.processing_settings.coordinator.in_flight().is_none()
        {
            self.processing_settings.last_idle = Some((
                occurrence.clone(),
                d.source.clone(),
                self.processing_settings.coordinator.status().into(),
            ));
        }
        self.sync_processing_details();
        true
    }
}
