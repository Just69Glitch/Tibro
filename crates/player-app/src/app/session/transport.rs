//! Seek steps, playing on at the end, and jumps.
use super::*;
use crate::words::{key, on_or_off, with};

impl State {
    pub(super) fn sync_transport_settings(
        &mut self,
        status: &crate::state_worker::PersistenceStatus,
    ) {
        let Some(preferences) = status
            .transport_preferences
            .filter(|value| value.validate().is_ok())
        else {
            if self.transport_preferences.is_none()
                && let Some(error) = &status.error
            {
                self.transport_notice = Some(with(
                    key::MESSAGES_STEPS_TRANSPORT_SETTINGS_UNAVAILABLE_BECAUSE,
                    &[&error.chars().take(180).collect::<String>()],
                ));
            }
            return;
        };
        if self
            .transport_revision
            .is_some_and(|revision| status.transport_revision < revision)
        {
            return;
        }
        if self.transport_revision != Some(status.transport_revision) {
            self.transport_preferences = Some(preferences);
            self.transport_revision = Some(status.transport_revision);
            self.playlist_autoplay_next = preferences.autoplay_next;
            if self.transport_pending.is_none() && status.error.is_none() {
                self.transport_notice = None;
            }
        }
        if let Some(pending) = &self.transport_pending {
            let expected = pending.value.unwrap_or_default();
            if status.transport_revision == pending.ticket && preferences == expected {
                self.transport_pending = None;
                self.transport_notice = Some(if status.error.is_some() {
                    key::MESSAGES_STEPS_TRANSPORT_SETTINGS_SAVED_ANOTHER.into()
                } else {
                    key::MESSAGES_STEPS_TRANSPORT_SETTINGS_SAVED.into()
                });
            } else if let Some(rejection) = &status.transport_rejection
                && rejection.ticket == pending.ticket
            {
                self.transport_pending = None;
                self.transport_notice = Some(with(
                    key::MESSAGES_STEPS_TRANSPORT_SETTINGS_REJECTED,
                    &[&rejection.message.chars().take(180).collect::<String>()],
                ));
            } else if let Some(error) = &status.error {
                self.transport_notice = Some(with(
                    key::MESSAGES_STEPS_TRANSPORT_SAVE_PENDING_BECAUSE,
                    &[&error.chars().take(180).collect::<String>()],
                ));
            }
        }
    }

    pub(super) fn request_transport_settings(&mut self, value: Option<TransportPreferences>) {
        if value.is_some_and(|preferences| preferences.validate().is_err()) {
            self.transport_notice =
                Some(key::MESSAGES_STEPS_TRANSPORT_SETTING_OUTSIDE_ALLOWED.into());
            return;
        }
        let Some(worker) = &self.storage else {
            self.transport_notice =
                Some(key::MESSAGES_STEPS_TRANSPORT_SETTINGS_STORAGE_UNAVAILABLE.into());
            return;
        };
        let status = worker.status();
        if self.shutdown || status.closed || !status.ready || status.transport_preferences.is_none()
        {
            self.transport_notice =
                Some(key::MESSAGES_STEPS_TRANSPORT_SETTINGS_STORAGE_UNAVAILABLE_CLOSED.into());
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.transport_notice = Some(key::MESSAGES_COUNTER_EXHAUSTED.into());
            return;
        };
        let result = match value {
            Some(preferences) => worker.set_transport_preferences(ticket, preferences),
            None => worker.reset_transport_preferences(ticket),
        };
        match result {
            Ok(()) => {
                self.storage_next = next;
                self.transport_pending = Some(TransportPending { ticket, value });
                self.transport_notice = Some(key::MESSAGES_STEPS_TRANSPORT_SAVE_PENDING.into());
            }
            Err(error) => {
                self.transport_notice = Some(with(
                    key::MESSAGES_STEPS_TRANSPORT_REQUEST_REJECTED,
                    &[&format_args!("{:?}", error)],
                ))
            }
        }
    }

    pub(super) fn relative_transport_action(&mut self, action: TransportAction) {
        let Some(preferences) = self.transport_preferences else {
            self.transport_notice = Some(key::MESSAGES_STEPS_TRANSPORT_SETTINGS_UNAVAILABLE.into());
            return;
        };
        let Some(timeline) = self
            .snapshot
            .as_ref()
            .filter(|snapshot| {
                snapshot.phase == LivePhase::Ready
                    && snapshot.session.0 == self.delivery.accepted_key().session
            })
            .and_then(|snapshot| snapshot.timeline.as_ref())
        else {
            self.transport_notice = Some(key::MESSAGES_PLAYBACK_OPEN_READY_MEDIA_BEFORE.into());
            return;
        };
        let Some(duration) = timeline.duration.filter(|duration| !duration.is_zero()) else {
            self.transport_notice = Some(key::MESSAGES_PLAYBACK_MEDIA_DURATION_UNAVAILABLE.into());
            return;
        };
        let current = self
            .optimistic_seek
            .map_or(timeline.position, |(_, target)| target);
        match player_core::transport_settings::seek_target(preferences, action, current, duration) {
            Ok(target) => {
                if !self.request_seek(target, duration) {
                    self.transport_notice =
                        Some(key::MESSAGES_PLAYBACK_SEEK_CONTROLS_BUSY_TRY.into());
                }
            }
            Err(error) => self.transport_notice = Some(error.to_string()),
        }
    }

    pub(in crate::app) fn transport_summary(&self) -> String {
        let effective = match self.transport_preferences {
            Some(preferences) => {
                let (small, large) = (
                    preferences.seek_step_seconds,
                    preferences.seek_step_with_shift_seconds,
                );
                let next = on_or_off(preferences.autoplay_next);
                let mut parts = vec![
                    with(key::MESSAGES_STEPS_SEEK_SECONDS, &[&small, &large]),
                    with(key::MESSAGES_STEPS_AUTOPLAY, &[&next]),
                ];
                parts.extend(
                    self.transport_pending
                        .is_some()
                        .then(|| key::WORDS_SAVING.into()),
                );
                parts.join(" · ")
            }
            None => key::MESSAGES_STEPS_TRANSPORT_SETTINGS_UNAVAILABLE.into(),
        };
        if let Some(notice) = &self.transport_notice {
            format!("{notice} · {effective}")
        } else {
            effective
        }
    }

    pub(in crate::app) fn consume_manual_eos(&mut self) {
        self.playlist_play_after_open = None;
        if let Some(playlist) = self.playlist.as_mut()
            && let Err(error) = playlist.take_eos_next(false, false)
        {
            self.playlist_error = Some(error.to_string().chars().take(256).collect());
        }
    }

    pub(in crate::app) fn request_seek(&mut self, target: Duration, duration: Duration) -> bool {
        let Some(id) = self.queue(LiveAction::Seek(target)) else {
            return false;
        };
        self.consume_manual_eos();
        self.optimistic_seek = Some((id, target));
        if let Some(bridge) = self.thumbnails.as_mut()
            && bridge.binding().is_some()
            // Its pictures are for the pointer, and a key is none.
            && !bridge.swift
        {
            let fraction = if duration.is_zero() {
                0.0
            } else {
                target.as_secs_f64() / duration.as_secs_f64()
            };
            let _ = bridge.hover(fraction.clamp(0.0, 1.0));
        }
        true
    }
}
