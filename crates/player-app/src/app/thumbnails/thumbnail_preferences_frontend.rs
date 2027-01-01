use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::key;
use player_core::thumbnail_policy::{GenerationMode, GenerationPolicy, ThumbnailPreferences};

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
        window.on_thumbnail_preferences_save_requested(
            move |preview, preview_enabled, timeline, timeline_enabled| {
                if applying.get() {
                    return;
                }
                let mode = |value| match value {
                    0 => Some(GenerationMode::Disabled),
                    1 => Some(GenerationMode::OnDemand),
                    2 => Some(GenerationMode::Hybrid),
                    _ => None,
                };
                let value = mode(preview)
                    .zip(mode(timeline))
                    .map(|(preview, timeline)| ThumbnailPreferences {
                        preview: GenerationPolicy {
                            mode: preview,
                            enabled: preview_enabled,
                        },
                        timeline: GenerationPolicy {
                            mode: timeline,
                            enabled: timeline_enabled,
                        },
                    });
                admit(
                    &state,
                    &input,
                    &pending,
                    &weak,
                    value.ok_or(key::MESSAGES_PREVIEWS_CHOOSE_MODES),
                );
            },
        );
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_thumbnail_preferences_reset_requested(move || {
            if !applying.get() {
                let usual = state.borrow().usual_thumbnail_preferences();
                admit(&state, &input, &pending, &weak, Ok(usual));
            }
        });
    }
}

fn admit(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    window: &slint::Weak<PlayerWindow>,
    value: Result<ThumbnailPreferences, &'static str>,
) {
    let mut state = state.borrow_mut();
    let results = match value {
        Ok(value) => pending.admit(
            &mut state,
            input,
            super::shortcut_frontend::Event::ThumbnailPreferences(value),
        ),
        Err(message) => {
            let results = pending.drain(&mut state, input, true);
            if !state.shutdown {
                state.thumbnail_preferences.notice = Some(message.into());
            }
            results
        }
    };
    if let Some(window) = window.upgrade() {
        for result in results {
            super::shortcut_frontend::effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}

pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    window.set_thumbnail_settings_enabled(state.thumbnail_preferences_editable());
    window.set_thumbnail_settings_status(state.thumbnail_preferences_summary().into());
    if let Some(value) = state.thumbnail_preferences.committed {
        let token = format!(
            "{}:{}:{}:{}:{}",
            state.thumbnail_preferences.revision.unwrap_or(0),
            value.preview.mode.as_str(),
            value.preview.enabled,
            value.timeline.mode.as_str(),
            value.timeline.enabled
        );
        if window.get_thumbnail_settings_token().as_str() != token {
            let index = |mode| match mode {
                GenerationMode::Disabled => 0,
                GenerationMode::OnDemand => 1,
                GenerationMode::Hybrid => 2,
            };
            window.set_thumbnail_preview_mode(index(value.preview.mode));
            window.set_thumbnail_preview_enabled(value.preview.enabled);
            window.set_thumbnail_timeline_mode(index(value.timeline.mode));
            window.set_thumbnail_timeline_enabled(value.timeline.enabled);
            window.set_thumbnail_settings_token(token.into());
        }
    }
}
