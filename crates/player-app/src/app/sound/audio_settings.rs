//! Diagnostic audio settings; durable selection defaults, never automatic apply.
use super::*;
use crate::words::{cut, key, with};
use player_core::audio_policy::AudioPreferences;

#[derive(Default)]
pub(in crate::app) struct Settings {
    pub(in crate::app) committed: Option<AudioPreferences>,
    pub(in crate::app) revision: Option<u64>,
    pub(in crate::app) pending: Option<u64>,
    pub(in crate::app) notice: Option<String>,
}

impl State {
    pub(in crate::app) fn sync_audio_settings(
        &mut self,
        status: &crate::state_worker::AudioSettingsPersistenceStatus,
    ) {
        let error = &status.playback.playback.playback.playback.playback.error;
        if let Some(preferences) = &status.audio_preferences {
            if self
                .audio_settings
                .revision
                .is_none_or(|revision| status.audio_revision >= revision)
            {
                self.audio_settings.committed = Some(preferences.clone());
                self.audio_settings.revision = Some(status.audio_revision);
            }
        } else if self.audio_settings.committed.is_none()
            && let Some(error) = error
        {
            self.audio_settings_feedback(&with(
                key::MESSAGES_SOUND_AUDIO_SETTINGS_UNAVAILABLE_BECAUSE,
                &[&error],
            ));
        }
        if let Some(ticket) = self.audio_settings.pending {
            if let Some((_, message)) = status
                .audio_rejection
                .as_ref()
                .filter(|(rejected, _)| *rejected == ticket)
            {
                self.audio_settings.pending = None;
                self.audio_settings_feedback(&with(
                    key::MESSAGES_SOUND_AUDIO_SETTINGS_REJECTED,
                    &[&message],
                ));
            } else if status.audio_preferences.is_some()
                && status.audio_revision == ticket
                && self.audio_settings.revision == Some(ticket)
            {
                self.audio_settings.pending = None;
                self.audio_settings_feedback(key::MESSAGES_SOUND_AUDIO_SETTINGS_SAVED_USE);
            } else if let Some(error) = error {
                self.audio_settings_feedback(&with(
                    key::MESSAGES_SOUND_AUDIO_SAVE_PENDING_BECAUSE,
                    &[&error],
                ));
            }
        }
    }

    pub(in crate::app) fn request_audio_settings(&mut self, value: AudioPreferences) {
        if !self.audio_settings_editable() {
            self.audio_settings_feedback(key::MESSAGES_SOUND_AUDIO_SETTINGS_STORAGE_UNAVAILABLE);
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.audio_settings_feedback(key::MESSAGES_COUNTER_EXHAUSTED);
            return;
        };
        match self
            .storage
            .as_ref()
            .unwrap()
            .set_audio_preferences(ticket, value)
        {
            Ok(()) => {
                self.storage_next = next;
                self.audio_settings.pending = Some(ticket);
                self.audio_settings_feedback(key::MESSAGES_SOUND_AUDIO_SAVE_PENDING);
            }
            Err(error) => {
                self.audio_settings_feedback(&with(
                    key::MESSAGES_SOUND_AUDIO_REQUEST_REJECTED,
                    &[&format_args!("{:?}", error)],
                ));
            }
        }
    }

    pub(in crate::app) fn audio_settings_editable(&self) -> bool {
        !self.shutdown
            && self.audio_settings.committed.is_some()
            && self.storage.as_ref().is_some_and(|worker| {
                let status = worker.status_with_audio_settings();
                let playback = &status.playback.playback.playback.playback.playback;
                playback.ready && !playback.closed && status.audio_preferences.is_some()
            })
    }

    pub(super) fn audio_settings_summary(&self) -> String {
        let effective = self.audio_settings.committed.as_ref().map_or_else(
            || key::MESSAGES_SOUND_AUDIO_SETTINGS_UNAVAILABLE.to_owned(),
            |preferences| {
                let language = (preferences.preferred_language.as_ref())
                    .map_or(key::WORDS_NONE, |language| language.as_str());
                let mode = match preferences.mode {
                    player_core::audio_policy::AudioSelectionMode::Single => key::WORDS_SINGLE,
                    player_core::audio_policy::AudioSelectionMode::Smart => key::WORDS_SMART,
                    player_core::audio_policy::AudioSelectionMode::All => key::WORDS_ALL,
                };
                [
                    with(key::MESSAGES_SOUND_AUDIO_SELECTION, &[&mode]),
                    with(key::MESSAGES_SOUND_PREFERRED_LANGUAGE, &[&language]),
                    key::MESSAGES_SOUND_DEFAULTS_SMART_EN.into(),
                ]
                .join(" · ")
            },
        );
        format!(
            "{}{}{}",
            effective,
            self.audio_settings
                .notice
                .as_ref()
                .map_or_else(String::new, |notice| format!(" · {notice}")),
            if self.audio_settings.pending.is_some() {
                format!(" · {}", key::WORDS_SAVING)
            } else {
                String::new()
            },
        )
    }

    fn audio_settings_feedback(&mut self, message: &str) {
        self.audio_settings.notice = Some(cut(message, 180));
    }
}
