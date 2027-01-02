//! Private committed window settings and level-driven automatic Pause policy.
use super::*;
use crate::words::{key, on_or_off, with};
use player_core::window_settings::WindowPreferences;

#[derive(Default)]
pub(in crate::app) struct WindowSettings {
    pub(in crate::app) committed: Option<WindowPreferences>,
    pub(in crate::app) revision: Option<u64>,
    pub(in crate::app) pending: Option<WindowPending>,
    pub(in crate::app) notice: Option<String>,
    pub(in crate::app) minimized: Option<bool>,
    pub(super) attempted_session: Option<SessionId>,
    update_pause: Option<SessionId>,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::app) struct WindowPending {
    pub(in crate::app) ticket: u64,
    pub(in crate::app) value: Option<WindowPreferences>,
}

impl State {
    pub(super) fn observe_window_minimized(&mut self, minimized: Option<bool>, new_cycle: bool) {
        self.window_settings.minimized = minimized;
        if new_cycle || minimized == Some(false) {
            self.window_settings.attempted_session = None;
        }
    }

    // Pause only for the decision. A banner or a download never holds playback.
    pub(super) fn update_dialog_pause(&mut self, deciding: bool) {
        let session = SessionId(self.delivery.accepted_key().session);
        if !self.ready()
            || self
                .snapshot
                .as_ref()
                .is_none_or(|s| s.session != session || s.ended)
            || self
                .active
                .as_ref()
                .is_some_and(|a| a.closing || a.session != session)
            || (self.window_settings.minimized == Some(true)
                && self
                    .window_settings
                    .committed
                    .unwrap_or_default()
                    .pause_when_minimized)
        {
            self.window_settings.update_pause = None;
            return;
        }
        if deciding {
            if !self.paused()
                && let Some(request) = self.queue(LiveAction::Pause)
            {
                self.desired_paused = true;
                self.play_request = Some(request);
                self.window_settings.update_pause = Some(session);
                self.consume_manual_eos();
            }
        } else if let Some(held) = self.window_settings.update_pause.take()
            && held == session
            && self.paused()
        {
            if let Some(request) = self.queue(LiveAction::Play) {
                self.desired_paused = false;
                self.play_request = Some(request);
                self.note_window_transport_admitted(false);
            } else {
                self.window_settings.update_pause = Some(held);
            }
        }
    }

    pub(super) fn apply_minimize_pause(&mut self) {
        let session = SessionId(self.delivery.accepted_key().session);
        if self.window_settings.minimized != Some(true)
            || !self
                .window_settings
                .committed
                .unwrap_or_default()
                .pause_when_minimized
            || self.window_settings.attempted_session == Some(session)
            || !self.ready()
            || self
                .snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.session != session)
            || self
                .active
                .as_ref()
                .is_some_and(|active| active.closing || active.session != session)
            || self.paused()
        {
            return;
        }
        // Queue refusal preserves the previously admitted transport/EOS intent.
        // Only an unadmitted opportunity can be retried on another control tick.
        if let Some(request) = self.queue(LiveAction::Pause) {
            self.desired_paused = true;
            self.play_request = Some(request);
            self.note_window_transport_admitted(true);
            self.consume_manual_eos();
        }
    }

    pub(in crate::app) fn note_window_transport_admitted(&mut self, paused: bool) {
        self.window_settings.update_pause = None;
        if !paused {
            self.window_settings.attempted_session = None;
        } else if self.window_settings.minimized == Some(true) {
            self.window_settings.attempted_session =
                Some(SessionId(self.delivery.accepted_key().session));
        }
    }

    pub(in crate::app) fn sync_window_settings(
        &mut self,
        status: &crate::state_worker::WindowPreferencesPersistenceStatus,
    ) {
        let Some(preferences) = status.window_preferences else {
            if self.window_settings.committed.is_none()
                && let Some(error) = &status.playback.playback.error
            {
                self.window_settings.notice = Some(with(
                    key::MESSAGES_WINDOW_WINDOW_SETTINGS_UNAVAILABLE_BECAUSE,
                    &[&error.chars().take(180).collect::<String>()],
                ));
            }
            return;
        };
        let older = self
            .window_settings
            .revision
            .is_some_and(|revision| status.window_revision < revision);
        if !older {
            let was_enabled = self
                .window_settings
                .committed
                .unwrap_or_default()
                .pause_when_minimized;
            let changed = self.window_settings.revision != Some(status.window_revision)
                || self.window_settings.committed != Some(preferences);
            self.window_settings.committed = Some(preferences);
            self.window_settings.revision = Some(status.window_revision);
            if !was_enabled && preferences.pause_when_minimized {
                self.window_settings.attempted_session = None;
            }
            if changed
                && self.window_settings.pending.is_none()
                && status.playback.playback.error.is_none()
            {
                self.window_settings.notice = None;
            }
        }
        if let Some(pending) = self.window_settings.pending {
            if !older
                && status.window_revision == pending.ticket
                && preferences == pending.value.unwrap_or_default()
            {
                self.window_settings.pending = None;
                self.window_settings.notice = Some(if status.playback.playback.error.is_some() {
                    key::MESSAGES_WINDOW_WINDOW_SETTINGS_SAVED_ANOTHER.into()
                } else {
                    key::MESSAGES_WINDOW_WINDOW_SETTINGS_SAVED.into()
                });
            } else if let Some((ticket, message)) = &status.window_rejection
                && *ticket == pending.ticket
            {
                // Terminal outcome belongs to its exact ticket even when a
                // different, older pending document was committed meanwhile.
                self.window_settings.pending = None;
                self.window_settings.notice = Some(with(
                    key::MESSAGES_WINDOW_WINDOW_SETTINGS_REJECTED,
                    &[&message.chars().take(180).collect::<String>()],
                ));
            } else if let Some(error) = &status.playback.playback.error {
                self.window_settings.notice = Some(with(
                    key::MESSAGES_WINDOW_WINDOW_SAVE_PENDING_BECAUSE,
                    &[&error.chars().take(180).collect::<String>()],
                ));
            }
        }
    }

    pub(in crate::app) fn request_window_settings(&mut self, value: Option<WindowPreferences>) {
        let Some(worker) = &self.storage else {
            self.window_settings.notice =
                Some(key::MESSAGES_WINDOW_WINDOW_SETTINGS_STORAGE_UNAVAILABLE.into());
            return;
        };
        let status = worker.status_with_window_preferences();
        if self.shutdown
            || status.playback.playback.closed
            || !status.playback.playback.ready
            || status.window_preferences.is_none()
            || self.window_settings.committed.is_none()
        {
            self.window_settings.notice =
                Some(key::MESSAGES_WINDOW_WINDOW_SETTINGS_STORAGE_UNAVAILABLE_CLOSED.into());
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.window_settings.notice = Some(key::MESSAGES_COUNTER_EXHAUSTED.into());
            return;
        };
        let result = match value {
            Some(preferences) => worker.set_window_preferences(ticket, preferences),
            None => worker.reset_window_preferences(ticket),
        };
        match result {
            Ok(()) => {
                self.storage_next = next;
                self.window_settings.pending = Some(WindowPending { ticket, value });
                self.window_settings.notice = Some(key::MESSAGES_WINDOW_WINDOW_SAVE_PENDING.into());
            }
            Err(error) => {
                self.window_settings.notice = Some(with(
                    key::MESSAGES_WINDOW_WINDOW_REQUEST_REJECTED,
                    &[&format_args!("{:?}", error)],
                ));
            }
        }
    }

    pub(super) fn window_summary(&self) -> String {
        let effective = self
            .window_settings
            .committed
            .unwrap_or_default()
            .pause_when_minimized;
        let mut parts: Vec<String> = Vec::new();
        parts.extend(self.window_settings.notice.clone());
        let known = self.window_settings.committed.is_some();
        parts.extend((!known).then(|| key::MESSAGES_WINDOW_WINDOW_SETTINGS_UNAVAILABLE.into()));
        let told = match known {
            true => key::MESSAGES_WINDOW_PAUSE_ON_MINIMIZE_EFFECTIVE,
            false => key::MESSAGES_WINDOW_PAUSE_ON_MINIMIZE_EFFECTIVE_DEFAULT,
        };
        parts.push(with(told, &[&on_or_off(effective)]));
        if self.window_settings.pending.is_some() {
            let asked = match self.window_requested_value() {
                true => key::WORDS_REQUESTED_ON,
                false => key::WORDS_REQUESTED_OFF,
            };
            parts.extend([asked.into(), key::WORDS_SAVING.into()]);
        }
        parts.join(" · ")
    }

    pub(super) fn window_requested_value(&self) -> bool {
        self.window_settings
            .pending
            .map(|pending| pending.value.unwrap_or_default())
            .or(self.window_settings.committed)
            .unwrap_or_default()
            .pause_when_minimized
    }

    pub(super) fn window_settings_editable(&self) -> bool {
        !self.shutdown
            && self.window_settings.committed.is_some()
            && self.storage.as_ref().is_some_and(|worker| {
                let status = worker.status_with_window_preferences();
                status.playback.playback.ready
                    && !status.playback.playback.closed
                    && status.window_preferences.is_some()
            })
    }
}
