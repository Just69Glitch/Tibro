//! Saved places, settings of a film, and what the store answers.
use super::*;
use crate::words::{key, with};

impl State {
    /// Drops what is saved about the open film, or about every film. False if it could not start.
    pub(in crate::app) fn forget(&mut self, all: bool) -> bool {
        let open = self
            .snapshot
            .as_ref()
            .and_then(|s| s.source_identity.clone());
        if !all && open.is_none() {
            return false;
        }
        let ticket = self.storage_ticket();
        let done = (self.storage.as_ref())
            .is_some_and(|worker| worker.forget(ticket, open.filter(|_| !all)).is_ok());
        if done {
            self.pending_save = None;
            self.forgotten = true;
            self.marks.forget();
        }
        done
    }

    pub(in crate::app) fn storage_ticket(&mut self) -> u64 {
        let ticket = self.storage_next;
        self.storage_next = self.storage_next.saturating_add(1);
        ticket
    }

    pub(super) fn invalidate_audio_policy(&mut self) {
        self.audio_policy = None;
        self.policy_notice = None;
        self.rejected_reset = None;
    }

    pub(super) fn request_audio_policy(&mut self, reset: bool) {
        self.invalidate_audio_policy();
        let Some(snapshot) = self.snapshot.as_ref().filter(|s| {
            s.phase == LivePhase::Ready && s.session.0 == self.delivery.accepted_key().session
        }) else {
            return;
        };
        let Some(identity) = snapshot.source_identity.clone() else {
            self.error = Some(key::MESSAGES_SOUND_CURRENT_SOURCE_NO_AUTHORITATIVE.into());
            return;
        };
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.storage.is_none() {
            self.error = Some(key::MESSAGES_SOUND_SAVED_AUDIO_POLICY_STORAGE.into());
            return;
        }
        let session = snapshot.session;
        let ticket = self.storage_ticket();
        self.audio_policy = Some(PolicyOperation {
            session,
            target,
            identity,
            ticket,
            reset,
            native_request: None,
        });
        self.error = None;
        self.policy_notice = Some(
            if reset {
                key::MESSAGES_SOUND_RESETTING_EXACT_MEDIA_OVERRIDE
            } else {
                key::MESSAGES_SOUND_READING_COMMITTED_AUDIO_POLICY
            }
            .into(),
        );
    }

    pub(super) fn policy_is_current(&self, operation: &PolicyOperation) -> bool {
        !self.shutdown
            && self.pending.is_none()
            && operation.session.0 == self.delivery.accepted_key().session
            && self.target.as_ref() == Some(&operation.target)
            && self.snapshot.as_ref().is_some_and(|s| {
                s.session == operation.session
                    && s.phase == LivePhase::Ready
                    && s.source_identity.as_ref() == Some(&operation.identity)
            })
    }

    pub(super) fn accept_audio_policy(&mut self, loaded: &crate::state_worker::LoadedState) {
        let Some(operation) = self.audio_policy.as_ref() else {
            return;
        };
        if operation.ticket != loaded.ticket
            || operation.native_request.is_some()
            || !self.policy_is_current(operation)
        {
            return;
        }
        if let Some(error) = &loaded.error {
            self.policy_notice = Some(with(
                key::MESSAGES_SOUND_AUDIO_POLICY_FAILED,
                &[
                    &if operation.reset {
                        key::MESSAGES_SOUND_RESET
                    } else {
                        key::MESSAGES_SOUND_READ
                    },
                    &error.chars().take(400).collect::<String>(),
                ],
            ));
            self.audio_policy = None;
            return;
        }
        if loaded.identity.as_ref() != Some(&operation.identity) {
            self.policy_notice = Some(key::MESSAGES_SOUND_AUDIO_POLICY_SOURCE_CHANGED.into());
            self.audio_policy = None;
            return;
        }
        let identity = operation.identity.clone();
        let reset = operation.reset;
        let mut effective_preferences = loaded.audio_preferences.clone();
        if let Some(row) = loaded
            .audio_override
            .as_ref()
            .filter(|row| row.identity == identity)
        {
            effective_preferences.mode = row.mode;
        }
        let request = self.tracked(
            LiveAction::ApplyAudioPolicy(AudioPolicyApply {
                identity,
                effective_preferences,
            }),
            Control::AudioSelection,
        );
        self.policy_notice = Some(
            match (reset, request.is_some()) {
                (true, true) => key::MESSAGES_SOUND_MEDIA_OVERRIDE_CLEARED_DURABLY,
                (false, true) => key::MESSAGES_SOUND_APPLYING_COMMITTED_AUDIO_POLICY,
                (true, false) => key::MESSAGES_SOUND_MEDIA_OVERRIDE_CLEARED_DURABLY_AUDIO,
                (false, false) => key::MESSAGES_SOUND_AUDIO_POLICY_COMMAND_NOT,
            }
            .into(),
        );
        if let Some(request) = request {
            self.audio_policy.as_mut().unwrap().native_request = Some(request);
        } else {
            self.audio_policy = None;
        }
    }

    pub(in crate::app) fn capture_save(&mut self) {
        if self.storage.is_none() {
            return;
        }
        if (self.gain_ramp.is_some() || self.rate_ramp.is_some())
            && let Some(active) = &self.active
        {
            if active.closing || active.session.0 != self.delivery.accepted_key().session {
                return;
            }
            let controls = active.live.playback_control_snapshot();
            if controls.audio.playback.session == active.session {
                self.capture_save_snapshot(Some(&controls));
            }
            return;
        }
        self.capture_save_snapshot(None);
    }

    pub(in crate::app) fn capture_save_snapshot(
        &mut self,
        controls: Option<&PlaybackControlSnapshot>,
    ) {
        if self.storage.is_none() {
            return;
        }
        let Some(target) = &self.target else {
            return;
        };
        let Some(snapshot) = controls
            .map(|controls| &controls.audio.playback)
            .or(self.snapshot.as_ref())
        else {
            return;
        };
        if snapshot.phase != LivePhase::Ready
            || snapshot.session.0 != self.delivery.accepted_key().session
        {
            return;
        }
        // Only the native owner can identify the source it actually acquired. Background
        // Load metadata is a restore candidate, never authority for subsequent saves.
        let Some(identity) = &snapshot.source_identity else {
            return;
        };
        if self.pending_save.as_ref().is_some_and(|pending| {
            &pending.identity != identity || pending.item.as_ref() != target.item()
        }) {
            return;
        }
        if self.forgotten {
            return;
        }
        let mapped = match controls {
            Some(controls) => crate::state_mapping::playback_state_with_control_targets(controls),
            None => crate::state_mapping::playback_state(snapshot),
        };
        match mapped {
            Ok(state) => {
                if self.last_captured.as_ref() == Some(&state) {
                    return;
                }
                self.last_captured = Some(state.clone());
                let identity = identity.clone();
                let item = target.item().cloned();
                let ticket = self.storage_ticket();
                self.pending_save = Some(crate::state_worker::SaveState {
                    ticket,
                    identity,
                    item,
                    state,
                });
                if self.auto_cleanup_flight_id().is_some() || self.expiry_flight_id().is_some() {
                    self.revoke_auto_cleanup();
                }
                self.last_save = Instant::now();
            }
            Err(error) => {
                self.save_failed = true;
                self.storage_error = Some(error.into());
            }
        }
    }

    /// Read committed policy without modifying any current or captured media.
    pub(in crate::app) fn subtitle_settings(
        &self,
    ) -> Option<crate::state_worker::SubtitleSelectionPersistenceStatus> {
        self.storage
            .as_ref()
            .map(|worker| worker.status_with_subtitle_selection())
    }

    pub(in crate::app) fn set_subtitle_settings(
        &mut self,
        value: SubtitlePreferences,
    ) -> Result<u64, crate::state_worker::PersistenceSubmitError> {
        self.request_subtitle_settings(Some(value))
    }

    pub(super) fn request_subtitle_settings(
        &mut self,
        value: Option<SubtitlePreferences>,
    ) -> Result<u64, crate::state_worker::PersistenceSubmitError> {
        use crate::state_worker::PersistenceSubmitError;
        let worker = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Closed)?;
        let status = worker.status();
        if self.shutdown || status.closed {
            return Err(PersistenceSubmitError::Closed);
        }
        // A missing committed document is unavailable, not a writable default.
        if !status.ready || status.transport_preferences.is_none() {
            return Err(PersistenceSubmitError::Busy);
        }
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        match value {
            Some(value) => worker.set_subtitle_preferences(ticket, value)?,
            None => worker.reset_subtitle_preferences(ticket)?,
        }
        self.storage_next = next;
        if self.auto_cleanup_flight_id().is_some() || self.expiry_flight_id().is_some() {
            self.revoke_auto_cleanup();
        }
        Ok(ticket)
    }

    pub(in crate::app) fn accept_loaded_with_subtitle_selection(
        &mut self,
        captured: &crate::state_worker::LoadedSubtitleSelectionState,
    ) {
        let loaded = &captured.playback;

        let Some(flight) = self.load_flight.as_ref() else {
            return;
        };
        if loaded.ticket != flight.ticket {
            return;
        }
        let flight = self.load_flight.take().unwrap();
        if self.discarded_import_ticket.take() == Some(flight.ticket) {
            return;
        }
        if flight.session.0 != self.delivery.accepted_key().session || self.shutdown {
            return;
        }
        if matches!(flight.purpose, LoadPurpose::AudioPolicy) {
            self.accept_audio_policy(loaded);
            return;
        }
        if let LoadPurpose::Import(reuse) = &flight.purpose {
            if self.pending_import.is_some() {
                return;
            }
            if let Some(id) = reuse
                && !self.layers.iter().any(|layer| &layer.id == id && matches!(
                    &layer.source,
                    player_state::SubtitleSource::External(old)
                        if loaded.identity.as_ref().is_none_or(|new| new.canonical_path == old.canonical_path)
                ))
            {
                return;
            }
        }
        // This outcome belongs only to the accepted load, not the storage lifetime.
        self.load_error = loaded.error.as_ref().map(|error| {
            with(
                key::MESSAGES_PLAYBACK_SAVED_STATE_SOURCE,
                &[&error.chars().take(450).collect::<String>()],
            )
        });
        match flight.purpose {
            LoadPurpose::Open => {
                self.marks.loaded(loaded.marks.clone());
                let media_override = loaded
                    .audio_override
                    .as_ref()
                    .filter(|row| loaded.identity.as_ref() == Some(&row.identity))
                    .map(|row| BoundAudioPolicyOverride {
                        identity: row.identity.clone(),
                        mode: row.mode,
                    });
                self.open_loaded = Some(LoadedOpen {
                    session: flight.session,
                    subtitles: SubtitleSelectionOpen {
                        preferences: captured.subtitle_preferences.clone(),
                    },
                    subtitle_revision: captured.subtitle_revision,
                    restored: loaded
                        .identity
                        .clone()
                        .zip(loaded.state.clone())
                        .map(|(identity, state)| RestoredPlayback { identity, state }),
                    policy: AudioPolicyOpen {
                        preferences: loaded.audio_preferences.clone(),
                        media_override,
                        preferences_revision: loaded.preferences_revision,
                    },
                });
            }
            LoadPurpose::Import(reuse) => {
                let Some(identity) = &loaded.identity else {
                    self.error = Some(key::MESSAGES_SUBTITLES_SUBTITLE_SOURCE_COULD_NOT.into());
                    return;
                };
                // Reimporting a canonical path refreshes the same layer, preserving its settings.
                let existing = reuse.or_else(|| {
                    self.layers.iter().find_map(|l| match &l.source {
                        player_state::SubtitleSource::External(old)
                            if old.canonical_path == identity.canonical_path =>
                        {
                            Some(l.id.clone())
                        }
                        _ => None,
                    })
                });
                let is_new = existing.is_none();
                if is_new && self.selectable_layers().count() >= 16 {
                    self.error = Some(key::MESSAGES_SUBTITLES_AT_MOST_16_SUBTITLE.into());
                    return;
                }
                let id=existing.unwrap_or_else(|| (0..=80).map(|suffix|player_state::LayerId(format!("external-{}-{suffix}",flight.ticket))).find(|id|!self.layers.iter().any(|l|&l.id==id) && !self.pending_controls.iter().any(|(control,_)|matches!(control,Control::Layer(other) if other==id))).expect("bounded registered and pending IDs leave a free application layer ID"));
                let source = player_state::SubtitleSource::External(identity.clone());
                if !self.layer_action(
                    LiveAction::RegisterLayer {
                        id: id.clone(),
                        source,
                    },
                    Control::Layer(id.clone()),
                ) {
                    return;
                }
                if is_new {
                    let mut ids = self.enabled_layers();
                    if ids.len() < 4 {
                        ids.push(id);
                        self.layer_selection(ids);
                    } else {
                        self.error =
                            Some(key::MESSAGES_SUBTITLES_IMPORTED_DISABLED_FOUR_SUBTITLE.into());
                    }
                } else if let Some(index) = self.layers.iter().position(|l| l.id == id) {
                    self.subtitle_index = index + 1;
                    self.select_caption();
                }
            }
            LoadPurpose::AudioPolicy => unreachable!("policy result handled before restore/import"),
        }
    }

    pub(in crate::app) fn poll_storage(&mut self) {
        self.poll_subtitle_processing();
        self.poll_processing_runtime();
        if let Some(worker) = &self.storage {
            let status = worker.status_with_processing_settings();
            self.sync_processing_settings(&status);
        }
        if let Some(worker) = &self.storage {
            let mut status = worker.status_with_thumbnail_preferences();
            if status.settings.is_some() && worker.thumbnail_preferences_unchosen() {
                status.settings = Some(self.usual_thumbnail_preferences());
            }
            self.sync_thumbnail_preferences(&status);
        }
        if let Some(worker) = &self.storage {
            let (status, retry) = worker.status_with_cache_location_settings_activity();
            self.observe_cache_location_store(&status, retry);
        }
        self.poll_product_cache_startup();
        self.poll_cache_history();
        self.poll_cache_migration();
        self.poll_playback_storage();
        self.poll_playlist_persistence();
        if let Some(worker) = &self.storage {
            let (status, retry) = worker.status_with_cache_auto_cleanup_settings_activity();
            let (expiry, expiry_retry) = worker.status_with_cache_expiry_settings_activity();
            self.observe_auto_cleanup_store(&status, retry);
            self.observe_expiry_store(&expiry, expiry_retry);
        }
    }

    pub(in crate::app) fn poll_playback_storage(&mut self) {
        let Some(worker) = &self.storage else {
            return;
        };
        let (capacity, retry) = worker.status_with_cache_capacity_settings_activity();
        self.sync_cache_capacity(&capacity, retry);
        let cache_prune_status = capacity.playback;
        self.sync_cache_prune_settings(&cache_prune_status);
        let audio_status = cache_prune_status.playback.playback;
        self.sync_audio_settings(&audio_status);
        let increment_status = audio_status.playback;
        self.sync_increment_settings(&increment_status);
        let shortcut_status = increment_status.playback;
        self.sync_shortcut_settings(&shortcut_status);
        let captured = shortcut_status.playback;
        self.sync_window_settings(&captured);
        let captured = captured.playback;
        let status = captured.playback;
        self.sync_transport_settings(&status);
        if let Some(error) = status.error {
            self.storage_error = Some(with(
                key::MESSAGES_PLAYBACK_SAVED_STATE,
                &[&error.chars().take(450).collect::<String>()],
            ));
        }
        if let Some(loaded) = captured.loaded_subtitle {
            self.accept_loaded_with_subtitle_selection(&loaded);
        }
        if self.last_save.elapsed() >= Duration::from_secs(1)
            && !self.shutdown
            && self
                .snapshot
                .as_ref()
                .and_then(|s| s.timeline.as_ref())
                .is_some_and(|t| t.state == PlaybackState::Playing)
        {
            self.capture_save();
        }
        // Keep the existing captured snapshot coalesced until handoff settles.
        // Accepted source writes still revoke through the unchanged Store API.
        if !self.cache_migration_run_active()
            && let Some(save) = &self.pending_save
        {
            let request = crate::state_worker::SaveState {
                ticket: save.ticket,
                identity: save.identity.clone(),
                item: save.item.clone(),
                state: save.state.clone(),
            };
            match self.storage.as_ref().unwrap().save(request) {
                Ok(()) => self.pending_save = None,
                Err(crate::state_worker::PersistenceSubmitError::Busy) => {}
                Err(error) => {
                    self.save_failed = true;
                    self.storage_error = Some(with(
                        key::MESSAGES_PLAYBACK_STATE_SAVE_REJECTED,
                        &[&format_args!("{:?}", error)],
                    ));
                    self.pending_save = None;
                }
            }
        }
        if self.shutdown {
            if (self.active.is_none() || self.engine_hangs())
                && self.pending_save.is_none()
                && self.save_marks()
                && self.storage_close.is_none()
                && self.manifest_can_close()
                && self.cache_migration_results_drained()
            {
                let ticket = self.storage_ticket();
                self.storage_close = Some(ticket);
                self.storage.as_ref().unwrap().close(ticket);
            }
            return;
        }
        if self.load_flight.is_some() || self.pending_save.is_some() {
            return;
        }
        // Open and import retain their priority. Every producer shares load_flight;
        // no policy read can overwrite an unobserved open/import/reset result.
        let request = if let Some(open) = &self.pending {
            let Some(target) = &self.target else {
                return;
            };
            if self
                .open_loaded
                .as_ref()
                .is_some_and(|loaded| loaded.session == open.session)
            {
                None
            } else {
                Some((
                    open.session,
                    target.path().to_owned(),
                    LoadPurpose::Open,
                    target.item().cloned(),
                ))
            }
        } else {
            self.pending_import.take().map(|request| {
                (
                    request.session,
                    request.path,
                    LoadPurpose::Import(request.reuse),
                    None,
                )
            })
        };
        if let Some((session, path, purpose, item)) = request {
            let ticket = self.storage_ticket();
            match self
                .storage
                .as_ref()
                .unwrap()
                .load(ticket, path.clone(), item)
            {
                Ok(()) => {
                    if matches!(&purpose, LoadPurpose::Import(_)) {
                        // Admission is authoritative here. Revoke before this State
                        // call returns, independently of a later source Save.
                        self.fence_cache_startup_for_accepted_source();
                    }
                    self.load_flight = Some(LoadFlight {
                        ticket,
                        session,
                        purpose,
                    })
                }
                Err(crate::state_worker::PersistenceSubmitError::Busy) => {
                    if let LoadPurpose::Import(reuse) = purpose {
                        self.pending_import = Some(ImportRequest {
                            session,
                            path,
                            reuse,
                        });
                    }
                }
                Err(error) => {
                    self.storage_error = Some(with(
                        key::MESSAGES_PLAYBACK_STATE_LOAD_REJECTED,
                        &[&format_args!("{:?}", error)],
                    ));
                    if matches!(purpose, LoadPurpose::Open) {
                        self.open_loaded = Some(LoadedOpen::defaults(session));
                    }
                }
            }
        } else if self.pending.is_none() && self.pending_import.is_none() {
            let Some(operation) = self
                .audio_policy
                .as_ref()
                .filter(|o| o.native_request.is_none())
            else {
                return;
            };
            if !self.policy_is_current(operation) {
                self.invalidate_audio_policy();
                return;
            }
            let (ticket, session, identity, reset) = (
                operation.ticket,
                operation.session,
                operation.identity.clone(),
                operation.reset,
            );
            let worker = self.storage.as_ref().unwrap();
            let submitted = if reset {
                worker.reset_audio_override_and_load(ticket, identity)
            } else {
                worker.load_audio_policy(ticket, identity)
            };
            match submitted {
                Ok(()) => {
                    self.load_flight = Some(LoadFlight {
                        ticket,
                        session,
                        purpose: LoadPurpose::AudioPolicy,
                    })
                }
                Err(crate::state_worker::PersistenceSubmitError::Busy) => {}
                Err(error) => {
                    self.audio_policy = None;
                    self.policy_notice = Some(with(
                        key::MESSAGES_SOUND_AUDIO_POLICY_REQUEST_REJECTED,
                        &[&format_args!("{:?}", error)],
                    ));
                }
            }
        }
    }

    pub(in crate::app) fn storage_settled(&self) -> bool {
        (self.cache_history_results_drained()
            && self.cache_migration_results_drained()
            && self.storage.as_ref().is_none_or(|s| s.status().closed))
            || self
                .shutdown_started
                .is_some_and(|start| start.elapsed() >= Duration::from_secs(10))
    }
}
