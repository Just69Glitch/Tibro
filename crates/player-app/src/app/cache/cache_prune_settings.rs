//! Committed explicit cache cleanup setting; persistence and Apply are separate.
use super::State;
use crate::state_worker::CachePruneSettingsPersistenceStatus;

use player_core::cache_prune_settings::CachePruneSettings;

#[derive(Default)]
pub(in crate::app) struct Settings {
    pub(in crate::app) committed: Option<CachePruneSettings>,
    pub(in crate::app) revision: Option<u64>,
    pub(in crate::app) pending: Option<u64>,
    pub(in crate::app) notice: Option<String>,
}

impl State {
    pub(in crate::app) fn cache_prune_settings_pending(&self) -> bool {
        self.cache_prune_settings.pending.is_some()
            || self.storage.as_ref().is_some_and(|worker| {
                worker
                    .status_with_cache_prune_settings_activity()
                    .1
                    .is_some()
            })
    }
    pub(in crate::app) fn sync_cache_prune_settings(
        &mut self,
        status: &CachePruneSettingsPersistenceStatus,
    ) {
        let settings = status
            .settings
            .filter(|settings| settings.validate().is_ok());
        if let Some(settings) = settings {
            if self
                .cache_prune_settings
                .revision
                .is_none_or(|revision| status.revision >= revision)
            {
                self.cache_prune_settings.committed = Some(settings);
                self.cache_prune_settings.revision = Some(status.revision);
            }
        } else if self.cache_prune_settings.committed.is_none()
            && let Some(error) = &status.error
        {
            self.cache_prune_settings_feedback(&format!(
                "Cache cleanup settings unavailable: {error}"
            ));
        }
        if let Some(ticket) = self.cache_prune_settings.pending {
            if let Some((_, message)) = status
                .rejection
                .as_ref()
                .filter(|(rejected, _)| *rejected == ticket)
            {
                self.cache_prune_settings.pending = None;
                self.cache_prune_settings_feedback(&format!(
                    "Cache cleanup settings rejected: {message}"
                ));
            } else if settings.is_some()
                && status.revision == ticket
                && self.cache_prune_settings.revision == Some(ticket)
            {
                self.cache_prune_settings.pending = None;
                self.cache_prune_settings_feedback("Cache cleanup settings saved");
            } else if let Some(error) = &status.error {
                self.cache_prune_settings_feedback(&format!("Cache cleanup save pending: {error}"));
            }
        }
    }

    fn cache_prune_settings_feedback(&mut self, message: &str) {
        self.cache_prune_settings.notice = Some(message.chars().take(180).collect());
    }
}
