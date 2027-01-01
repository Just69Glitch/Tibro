//! Diagnostic increment editor; ordered settings callbacks, not media ownership.
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::key;
use player_core::increment_settings::IncrementPreferences;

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
        window.on_increment_set_requested(move |volume, rate| {
            if applying.get() {
                return;
            }
            let parsed = volume
                .trim()
                .parse::<u8>()
                .ok()
                .zip(rate.trim().parse::<u8>().ok())
                .map(
                    |(volume_step_percent, rate_step_presets)| IncrementPreferences {
                        volume_step_percent,
                        rate_step_presets,
                    },
                )
                .filter(|p| p.validate().is_ok());
            admit(
                &state,
                &input,
                &pending,
                &weak,
                parsed.map(Some).ok_or(key::MESSAGES_STEPS_WHOLE_NUMBERS),
            );
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_increment_reset_requested(move || {
            if !applying.get() {
                admit(&state, &input, &pending, &weak, Ok(None));
            }
        });
    }
}
fn admit(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    window: &slint::Weak<PlayerWindow>,
    value: Result<Option<IncrementPreferences>, &'static str>,
) {
    let mut state = state.borrow_mut();
    let results = match value {
        Ok(value) => pending.admit(
            &mut state,
            input,
            shortcut_frontend::Event::Increments(value),
        ),
        Err(message) => {
            let results = pending.drain(&mut state, input, true);
            if !state.shutdown {
                state.increment_settings.notice = Some(message.into());
            }
            results
        }
    };
    if let Some(window) = window.upgrade() {
        for result in results {
            shortcut_frontend::effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    window.set_increment_settings_enabled(state.increment_settings_editable());
    window.set_increment_status(state.increment_summary().into());
    if let Some(preferences) = state.increment_settings.committed {
        let token = format!(
            "{}:{}:{}",
            state.increment_settings.revision.unwrap_or(0),
            preferences.volume_step_percent,
            preferences.rate_step_presets
        );
        if window.get_increment_committed_token().as_str() != token {
            window.set_increment_volume_input(preferences.volume_step_percent.to_string().into());
            window.set_increment_rate_input(preferences.rate_step_presets.to_string().into());
            window.set_increment_committed_token(token.into());
        }
    }
}
