//! Ordered diagnostic editor for already-supported global audio selection.
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::key;
use player_core::audio_policy::{AudioPreferences, AudioSelectionMode, PreferredLanguage};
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
        window.on_audio_defaults_save_requested(move |mode, language, second| {
            if applying.get() {
                return;
            }
            let mode = match mode {
                0 => Some(AudioSelectionMode::Single),
                1 => Some(AudioSelectionMode::Smart),
                2 => Some(AudioSelectionMode::All),
                _ => None,
            };
            let known = |language: &str| {
                if language.trim().is_empty() {
                    Some(None)
                } else {
                    PreferredLanguage::parse(language).ok().map(Some)
                }
            };
            let value = mode.zip(known(&language).zip(known(&second))).map(
                |(mode, (preferred_language, second_language))| AudioPreferences {
                    mode,
                    preferred_language,
                    second_language,
                },
            );
            admit(
                &state,
                &input,
                &pending,
                &weak,
                value.ok_or(key::MESSAGES_SOUND_CHOOSE_MODE_AND_LANGUAGE),
            );
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_audio_defaults_reset_requested(move || {
            if !applying.get() {
                admit(
                    &state,
                    &input,
                    &pending,
                    &weak,
                    Ok(AudioPreferences::default()),
                );
            }
        });
    }
}
fn admit(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    window: &slint::Weak<PlayerWindow>,
    value: Result<AudioPreferences, &'static str>,
) {
    let mut state = state.borrow_mut();
    let results = match value {
        Ok(value) => pending.admit(
            &mut state,
            input,
            shortcut_frontend::Event::AudioSettings(value),
        ),
        Err(message) => {
            let results = pending.drain(&mut state, input, true);
            if !state.shutdown {
                state.audio_settings.notice = Some(message.into());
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
    window.set_audio_settings_enabled(state.audio_settings_editable());
    window.set_audio_settings_status(state.audio_settings_summary().into());
    if let Some(preferences) = state.audio_settings.committed.as_ref() {
        let language = preferences
            .preferred_language
            .as_ref()
            .map_or("", PreferredLanguage::as_str);
        let second = preferences
            .second_language
            .as_ref()
            .map_or("", PreferredLanguage::as_str);
        let token = format!(
            "{}:{}:{}:{second}",
            state.audio_settings.revision.unwrap_or(0),
            preferences.mode.as_str(),
            language
        );
        if window.get_audio_defaults_token().as_str() != token {
            window.set_audio_defaults_mode(match preferences.mode {
                AudioSelectionMode::Single => 0,
                AudioSelectionMode::Smart => 1,
                AudioSelectionMode::All => 2,
            });
            window.set_audio_defaults_language(language.into());
            window.set_audio_language_index(track_names::language_index(language));
            window.set_audio_defaults_second(second.into());
            window.set_audio_second_index(track_names::language_index(second));
            window.set_audio_defaults_token(token.into());
        }
    }
}
