//! Minimal diagnostic settings adapter; persistence and native cleanup stay owned.
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::{key, with};
use player_core::subtitle_processing::SubtitleProcessingPreferences;
pub(in crate::app) fn install_editor(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    applying: &Rc<Cell<bool>>,
    pending: &Pending,
) {
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_subtitle_processing_save_requested(move |enabled| {
            if !applying.get() {
                admit(&state, &input, &pending, &weak, Some(enabled));
            }
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_subtitle_processing_reset_requested(move || {
            if !applying.get() {
                admit(&state, &input, &pending, &weak, None);
            }
        });
    }
}
fn admit(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    window: &slint::Weak<PlayerWindow>,
    enabled: Option<bool>,
) {
    let mut state = state.borrow_mut();
    // Drain the existing finite input mailboxes first. A preceding Close wins;
    // accepted earlier settings already belong to the storage worker.
    let results = pending.drain(&mut state, input, true);
    let submitted = match enabled {
        Some(separation_enabled) => {
            state.set_subtitle_processing_preferences(SubtitleProcessingPreferences {
                separation_enabled,
            })
        }
        None => state.reset_subtitle_processing_preferences(),
    };
    if let Err(error) = submitted
        && !state.shutdown
    {
        state.subtitle_processing.notice = Some(with(
            key::MESSAGES_PREPARING_SUBTITLE_PROCESSING_REQUEST_REJECTED,
            &[&format_args!("{:?}", error)],
        ));
    }
    if let Some(window) = window.upgrade() {
        for result in results {
            super::shortcut_frontend::effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    window.set_subtitle_processing_settings_enabled(state.subtitle_processing_settings_enabled());
    let family = &state.subtitle_processing;
    let mut status = family.committed.map_or_else(
        || key::MESSAGES_PREPARING_SUBTITLE_PROCESSING_SETTING_UNAVAILABLE.to_owned(),
        |p| {
            if p.separation_enabled {
                key::MESSAGES_PREPARING_SUBTITLE_PROCESSING_ENABLED.into()
            } else {
                key::MESSAGES_PREPARING_SUBTITLE_PROCESSING_OFF.into()
            }
        },
    );
    if let Some(notice) = &family.notice {
        status.push_str(" · ");
        status.push_str(notice);
    }
    if let Some(active) = &state.active {
        let native = active.live.subtitle_processing_snapshot();
        if native.draining {
            status.push_str(" · ");
            status.push_str(key::MESSAGES_PREPARING_STOPPING_SUBTITLE_PREPARATION);
        } else if native.requested != native.applied {
            status.push_str(" · ");
            status.push_str(key::MESSAGES_PREPARING_APPLYING_SUBTITLE_SETTING);
        }
    }
    window.set_subtitle_processing_status(status.into());
    if let Some(value) = family.committed {
        let token = format!(
            "{}:{}",
            family.revision.unwrap_or(0),
            value.separation_enabled
        );
        if window.get_subtitle_processing_token().as_str() != token {
            window.set_subtitle_processing_enabled(value.separation_enabled);
            window.set_subtitle_processing_token(token.into());
        }
    }
}
