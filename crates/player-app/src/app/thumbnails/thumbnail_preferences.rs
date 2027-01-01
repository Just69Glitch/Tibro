use super::*;
use crate::words::{key, with};
use player_core::thumbnail_policy::ThumbnailPreferences;

#[derive(Default)]
pub(in crate::app) struct Settings {
    pub(in crate::app) committed: Option<ThumbnailPreferences>,
    pub(in crate::app) revision: Option<u64>,
    pub(in crate::app) pending: Option<(u64, ThumbnailPreferences)>,
    pub(in crate::app) notice: Option<String>,
}
impl State {
    pub(in crate::app) fn usual_thumbnail_preferences(&self) -> ThumbnailPreferences {
        if self.play_chosen {
            ThumbnailPreferences::of_the_player()
        } else {
            ThumbnailPreferences::default()
        }
    }
    pub(in crate::app) fn effective_thumbnail_preferences(&self) -> Option<ThumbnailPreferences> {
        self.thumbnail_preferences
            .pending
            .is_none()
            .then_some(self.thumbnail_preferences.committed)
            .flatten()
    }

    pub(in crate::app) fn sync_thumbnail_preferences(
        &mut self,
        status: &crate::state_worker::ThumbnailPreferencesPersistenceStatus,
    ) {
        let older = self
            .thumbnail_preferences
            .revision
            .is_some_and(|revision| status.revision < revision);
        if !older && let Some(value) = status.settings {
            self.thumbnail_preferences.committed = Some(value);
            self.thumbnail_preferences.revision = Some(status.revision);
        }
        if let Some((ticket, expected)) = self.thumbnail_preferences.pending {
            if let Some((_, message)) = status
                .rejection
                .as_ref()
                .filter(|(rejected, _)| *rejected == ticket)
            {
                self.thumbnail_preferences.pending = None;
                self.thumbnail_preferences.notice = Some(with(
                    key::MESSAGES_PREVIEWS_THUMBNAIL_SETTINGS_REJECTED,
                    &[&message.chars().take(160).collect::<String>()],
                ));
            } else if !older && status.revision == ticket && status.settings == Some(expected) {
                self.thumbnail_preferences.pending = None;
                self.thumbnail_preferences.notice =
                    Some(key::MESSAGES_PREVIEWS_THUMBNAIL_SETTINGS_SAVED.into());
            } else if let Some(error) = &status.error {
                self.thumbnail_preferences.notice = Some(with(
                    key::MESSAGES_PREVIEWS_THUMBNAIL_SAVE_PENDING_BECAUSE,
                    &[&error.chars().take(160).collect::<String>()],
                ));
            }
        } else if self.thumbnail_preferences.committed.is_none()
            && let Some(error) = &status.error
        {
            self.thumbnail_preferences.notice = Some(with(
                key::MESSAGES_PREVIEWS_THUMBNAIL_SETTINGS_UNAVAILABLE_BECAUSE,
                &[&error.chars().take(160).collect::<String>()],
            ));
        }
        if !self.shutdown {
            let effective = self.effective_thumbnail_preferences();
            if let Some(bridge) = self.thumbnails.as_mut()
                && let Err(error) = bridge.set_preferences(effective)
            {
                self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
            }
        }
    }

    pub(in crate::app) fn request_thumbnail_preferences(&mut self, value: ThumbnailPreferences) {
        if !self.thumbnail_preferences_editable() {
            self.thumbnail_preferences.notice =
                Some(key::MESSAGES_PREVIEWS_THUMBNAIL_SETTINGS_STORAGE_UNAVAILABLE.into());
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.thumbnail_preferences.notice = Some(key::MESSAGES_COUNTER_EXHAUSTED.into());
            return;
        };
        match self
            .storage
            .as_ref()
            .expect("editable settings have a Store worker")
            .set_thumbnail_preferences(ticket, value)
        {
            Ok(()) => {
                self.storage_next = next;
                self.thumbnail_preferences.pending = Some((ticket, value));
                self.thumbnail_preferences.notice =
                    Some(key::MESSAGES_PREVIEWS_THUMBNAIL_SAVE_PENDING.into());
                self.thumbnail_clear_all = true;
                if let Some(bridge) = self.thumbnails.as_mut()
                    && let Err(error) = bridge.set_preferences(None)
                {
                    self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
                }
            }
            Err(error) => {
                self.thumbnail_preferences.notice = Some(with(
                    key::MESSAGES_PREVIEWS_THUMBNAIL_REQUEST_REJECTED,
                    &[&format_args!("{:?}", error)],
                ))
            }
        }
    }

    pub(in crate::app) fn thumbnail_preferences_editable(&self) -> bool {
        !self.shutdown
            && self.thumbnail_preferences.committed.is_some()
            && self.storage.as_ref().is_some_and(|worker| {
                let status = worker.status_with_thumbnail_preferences();
                status.playback.ready && !status.playback.closed && status.settings.is_some()
            })
    }

    pub(super) fn thumbnail_preferences_summary(&self) -> String {
        let effective = self.thumbnail_preferences.committed.map_or_else(
            || key::MESSAGES_PREVIEWS_THUMBNAIL_SETTINGS_UNAVAILABLE.into(),
            |value| {
                let one = |message, surface: player_core::thumbnail_policy::GenerationPolicy| {
                    let mode = match surface.mode.as_str() {
                        "disabled" => key::WORDS_DISABLED,
                        "hybrid" => key::WORDS_HYBRID,
                        _ => key::WORDS_UI_ON_DEMAND,
                    };
                    let on = if surface.enabled {
                        key::WORDS_ENABLED
                    } else {
                        key::WORDS_OFF
                    };
                    with(message, &[&mode, &on])
                };
                [
                    one(key::MESSAGES_PREVIEWS_PREVIEW, value.preview),
                    one(key::MESSAGES_PREVIEWS_TIMELINE, value.timeline),
                ]
                .join(" · ")
            },
        );
        self.thumbnail_preferences
            .notice
            .as_ref()
            .map_or(effective.clone(), |notice| {
                format!("{effective} · {notice}")
            })
    }
}
