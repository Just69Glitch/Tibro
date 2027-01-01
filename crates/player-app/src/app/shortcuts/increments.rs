//! Committed global increment preferences through the existing persistence owner.
use super::*;
use crate::words::{cut, key, with};
use player_core::increment_settings::IncrementPreferences;

#[derive(Default)]
pub(in crate::app) struct IncrementSettings {
    pub(in crate::app) committed: Option<IncrementPreferences>,
    pub(in crate::app) revision: Option<u64>,
    pub(in crate::app) pending: Option<u64>,
    pub(in crate::app) notice: Option<String>,
}

impl State {
    pub(in crate::app) fn sync_increment_settings(
        &mut self,
        status: &crate::state_worker::IncrementPreferencesPersistenceStatus,
    ) {
        let valid = status
            .increment_preferences
            .filter(|preferences| preferences.validate().is_ok());
        let error = &status.playback.playback.playback.playback.error;
        if let Some(preferences) = valid {
            if self
                .increment_settings
                .revision
                .is_none_or(|revision| status.increment_revision >= revision)
            {
                if self.increment_settings.committed != Some(preferences) {
                    // Keymap revision alone cannot fence a held gesture whose
                    // numeric meaning changed after the gesture was captured.
                    self.suspend_shortcuts();
                }
                self.increment_settings.committed = Some(preferences);
                self.increment_settings.revision = Some(status.increment_revision);
            }
        } else if self.increment_settings.committed.is_none()
            && let Some(error) = error
        {
            self.increment_feedback(&with(
                key::MESSAGES_STEPS_INCREMENT_SETTINGS_UNAVAILABLE_BECAUSE,
                &[&error],
            ));
        }
        if let Some(ticket) = self.increment_settings.pending {
            if let Some((_, message)) = status
                .increment_rejection
                .as_ref()
                .filter(|(rejected, _)| *rejected == ticket)
            {
                self.increment_settings.pending = None;
                self.increment_feedback(&with(
                    key::MESSAGES_STEPS_INCREMENT_SETTINGS_REJECTED,
                    &[&message],
                ));
            } else if valid.is_some()
                && status.increment_revision == ticket
                && self.increment_settings.revision == Some(ticket)
            {
                self.increment_settings.pending = None;
                self.increment_feedback(key::MESSAGES_STEPS_INCREMENT_SETTINGS_SAVED);
            } else if let Some(error) = error {
                self.increment_feedback(&with(
                    key::MESSAGES_STEPS_INCREMENT_SAVE_PENDING_BECAUSE,
                    &[&error],
                ));
            }
        }
    }

    pub(in crate::app) fn request_increment_settings(
        &mut self,
        value: Option<IncrementPreferences>,
    ) {
        if let Some(error) = value.and_then(|preferences| preferences.validate().err()) {
            self.increment_feedback(&with(
                key::MESSAGES_STEPS_INCREMENT_SETTINGS_REJECTED,
                &[&error],
            ));
            return;
        }
        if !self.increment_settings_editable() {
            self.increment_feedback(key::MESSAGES_STEPS_INCREMENT_SETTINGS_STORAGE_UNAVAILABLE);
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.increment_feedback(key::MESSAGES_COUNTER_EXHAUSTED);
            return;
        };
        let worker = self.storage.as_ref().unwrap();
        let result = match value {
            Some(preferences) => worker.set_increment_preferences(ticket, preferences),
            None => worker.reset_increment_preferences(ticket),
        };
        match result {
            Ok(()) => {
                self.storage_next = next;
                self.increment_settings.pending = Some(ticket);
                self.increment_feedback(key::MESSAGES_STEPS_INCREMENT_SAVE_PENDING);
            }
            Err(error) => self.increment_feedback(&with(
                key::MESSAGES_STEPS_INCREMENT_REQUEST_REJECTED,
                &[&format_args!("{:?}", error)],
            )),
        }
    }

    pub(in crate::app) fn increment_settings_editable(&self) -> bool {
        !self.shutdown
            && self
                .increment_settings
                .committed
                .is_some_and(|preferences| preferences.validate().is_ok())
            && self.storage.as_ref().is_some_and(|worker| {
                let status = worker.status_with_increments();
                let playback = &status.playback.playback.playback.playback;
                playback.ready
                    && !playback.closed
                    && status
                        .increment_preferences
                        .is_some_and(|preferences| preferences.validate().is_ok())
            })
    }

    pub(super) fn increment_summary(&self) -> String {
        let effective = self.increment_settings.committed.map_or_else(
            || key::MESSAGES_STEPS_INCREMENT_SETTINGS_UNAVAILABLE.to_owned(),
            |preferences| {
                with(
                    key::MESSAGES_STEPS_VOLUME_STEP_PERCENTAGE_POINTS,
                    &[
                        &preferences.volume_step_percent,
                        &preferences.rate_step_presets,
                    ],
                )
            },
        );
        format!(
            "{}{}{}",
            effective,
            self.increment_settings
                .notice
                .as_ref()
                .map_or_else(String::new, |notice| format!(" · {notice}")),
            if self.increment_settings.pending.is_some() {
                format!(" · {}", key::WORDS_SAVING)
            } else {
                String::new()
            }
        )
    }

    fn increment_feedback(&mut self, message: &str) {
        self.increment_settings.notice = Some(cut(message, 180));
    }
}
