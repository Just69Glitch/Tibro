//! Durable settings drive the source-owned processing gate, not layer intent.
use super::*;
use crate::words::{key, with};
use player_core::subtitle_processing::SubtitleProcessingPreferences;
#[derive(Default)]
pub(in crate::app) struct Settings {
    pub committed: Option<SubtitleProcessingPreferences>,
    pub revision: Option<u64>,
    pub pending: Option<(u64, SubtitleProcessingPreferences)>,
    pub notice: Option<String>,
}
impl State {
    pub(in crate::app) fn note_storage_owner_start_failure(&mut self) {
        self.capacity.store_unavailable();
        self.note_cache_location_no_owner("Preview cache storage is unavailable");
        self.save_failed = true;
        self.storage_error = Some(key::MESSAGES_PLAYBACK_STATE_WORKER_NOT_STARTED.into());
    }
    pub(in crate::app) fn poll_subtitle_processing(&mut self) {
        if let Some(worker) = &self.storage {
            let status = worker.status_with_subtitle_processing();
            let older = self
                .subtitle_processing
                .revision
                .is_some_and(|r| status.revision < r);
            if !older && let Some(value) = status.settings {
                self.subtitle_processing.committed = Some(value);
                self.subtitle_processing.revision = Some(status.revision);
            }
            if let Some((ticket, expected)) = self.subtitle_processing.pending {
                if let Some((_, message)) = status
                    .rejection
                    .as_ref()
                    .filter(|(rejected, _)| *rejected == ticket)
                {
                    self.subtitle_processing.pending = None;
                    self.subtitle_processing.notice = Some(with(
                        key::MESSAGES_PREPARING_SUBTITLE_SAVE_REJECTED,
                        &[&message.chars().take(160).collect::<String>()],
                    ));
                } else if !older && status.revision == ticket && status.settings == Some(expected) {
                    self.subtitle_processing.pending = None;
                    self.subtitle_processing.notice =
                        Some(key::MESSAGES_PREPARING_SUBTITLE_SETTING_SAVED.into());
                } else if let Some(error) = &status.error {
                    self.subtitle_processing.notice = Some(with(
                        key::MESSAGES_PREPARING_SUBTITLE_SAVE_PENDING_BECAUSE,
                        &[&error.chars().take(160).collect::<String>()],
                    ));
                }
            } else if self.subtitle_processing.committed.is_none()
                && let Some(error) = &status.error
            {
                self.subtitle_processing.notice = Some(with(
                    key::MESSAGES_PREPARING_SUBTITLE_SETTING_UNAVAILABLE_BECAUSE,
                    &[&error.chars().take(160).collect::<String>()],
                ));
            }
        }
        // Submission acknowledges neither durability nor native cleanup. Publish
        // only a real storage receipt, and let the owner report its exact apply.
        if !self.shutdown
            && let Some(configuration) = self.subtitle_processing_open()
            && let Some(active) = &self.active
            && !active.closing
            && active.live.subtitle_processing_snapshot().requested != Some(configuration)
            && let Err(error) = active.live.set_subtitle_processing(configuration)
        {
            self.subtitle_processing.notice = Some(with(
                key::MESSAGES_PREPARING_SUBTITLE_UPDATE_REJECTED,
                &[&format_args!("{:?}", error)],
            ));
        }
    }
    pub(in crate::app) fn subtitle_processing_open(
        &self,
    ) -> Option<player_engine::live_session::SubtitleProcessingOpen> {
        if self.storage.is_none() {
            // A deliberately storage-free diagnostic keeps the historical
            // default. A maintained startup failure has no durable authority.
            return self.storage_error.is_none().then_some(Default::default());
        }
        self.subtitle_processing.committed.map(|preferences| {
            player_engine::live_session::SubtitleProcessingOpen {
                revision: self.subtitle_processing.revision.unwrap_or(0),
                preferences,
            }
        })
    }
    pub(super) fn subtitle_processing_settings_enabled(&self) -> bool {
        !self.shutdown
            && self.subtitle_processing.committed.is_some()
            && self.storage.as_ref().is_some_and(|worker| {
                let status = worker.status_with_subtitle_processing();
                status.playback.ready && !status.playback.closed && status.settings.is_some()
            })
    }
    pub(in crate::app) fn set_subtitle_processing_preferences(
        &mut self,
        value: SubtitleProcessingPreferences,
    ) -> Result<u64, crate::state_worker::PersistenceSubmitError> {
        use crate::state_worker::PersistenceSubmitError;
        if self.shutdown
            || self
                .storage
                .as_ref()
                .is_some_and(|worker| worker.status().closed)
        {
            return Err(PersistenceSubmitError::Closed);
        }
        if !self.subtitle_processing_settings_enabled() {
            return Err(PersistenceSubmitError::Invalid);
        }
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        self.storage
            .as_ref()
            .expect("editable settings have a storage worker")
            .set_subtitle_processing_preferences(ticket, value)?;
        self.storage_next = next;
        self.subtitle_processing.pending = Some((ticket, value));
        self.subtitle_processing.notice =
            Some(key::MESSAGES_PREPARING_SUBTITLE_SAVE_PENDING.into());
        Ok(ticket)
    }
    pub(in crate::app) fn reset_subtitle_processing_preferences(
        &mut self,
    ) -> Result<u64, crate::state_worker::PersistenceSubmitError> {
        self.set_subtitle_processing_preferences(SubtitleProcessingPreferences::default())
    }
}
