use super::processing_settings::Edit;
use super::shortcut_frontend::{Event, Input, Pending};
use super::*;
use crate::words::key;
use player_core::audio_processing::{ProcessingMode, ProcessingOverride, ProcessingPreferences};
struct Editor {
    window: slint::Weak<PlayerWindow>,
    state: Rc<RefCell<State>>,
    input: Input,
    pending: Pending,
    applying: Rc<Cell<bool>>,
}
impl Editor {
    fn submit(&self, action: impl FnOnce(&State, &PlayerWindow) -> Result<Edit, &'static str>) {
        if self.applying.get() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        let results = match action(&state, &window) {
            Ok(edit) => self
                .pending
                .admit(&mut state, &self.input, Event::Processing(edit)),
            Err(message) => {
                let results = self.pending.drain(&mut state, &self.input, true);
                if !state.shutdown {
                    state.processing_settings.notice = Some(message.into())
                }
                results
            }
        };
        for result in results {
            super::shortcut_frontend::effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}
fn active<'a>(
    state: &'a State,
    window: &PlayerWindow,
) -> Result<(SessionId, &'a player_state::SourceIdentity), &'static str> {
    state
        .processing_active()
        .filter(|(session, source)| {
            subject(*session, source) == window.get_processing_active_token().as_str()
        })
        .ok_or(key::MESSAGES_PREPARING_CURRENT_MEDIA_CHANGED_CHOOSE)
}
fn subject(session: SessionId, source: &player_state::SourceIdentity) -> String {
    format!("{}:{}:{}", session.0, source.byte_len, source.modified_ns)
}
pub(in crate::app) fn install_editor(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    applying: &Rc<Cell<bool>>,
    pending: &Pending,
) {
    let editor = Rc::new(Editor {
        window: window.as_weak(),
        state: state.clone(),
        input: input.clone(),
        pending: pending.clone(),
        applying: applying.clone(),
    });
    let handler = editor.clone();
    window.on_processing_save_requested(move |mode, confirm, idle, enabled| {
        handler.submit(|_, _| {
            let mode = match mode {
                0 => ProcessingMode::VideoTracks,
                1 => ProcessingMode::SmartAuto,
                2 => ProcessingMode::AlwaysExtract,
                _ => return Err(key::MESSAGES_PREPARING_CHOOSE_PREPARATION_MODE),
            };
            Ok(Edit::Global(ProcessingPreferences {
                mode,
                confirm_on_demand: confirm,
                idle_preparation: idle,
                separation_enabled: enabled,
            }))
        })
    });
    let handler = editor.clone();
    window.on_processing_idle_save_requested(move |text| {
        handler.submit(|_, _| {
            if text.len() > 32 {
                return Err(key::MESSAGES_PREPARING_IDLE_INTERVAL_MUST_WITHIN);
            }
            let seconds = text
                .trim()
                .parse::<f64>()
                .map_err(|_| key::MESSAGES_PREPARING_IDLE_INTERVAL_MUST_WITHIN)?;
            if !seconds.is_finite() || !(1.0..=30.0).contains(&seconds) {
                return Err(key::MESSAGES_PREPARING_IDLE_INTERVAL_MUST_WITHIN);
            }
            Ok(Edit::IdleInterval(seconds))
        })
    });
    let handler = editor.clone();
    window.on_processing_reset_requested(move || handler.submit(|_, _| Ok(Edit::Reset)));
    let handler = editor.clone();
    window.on_processing_override_requested(move |mode| {
        handler.submit(|state, w| {
            let (session, source) = active(state, w)?;
            let mode = match mode {
                0 => ProcessingOverride::Inherit,
                1 => ProcessingOverride::ForceInternal,
                2 => ProcessingOverride::ForceSeparated,
                _ => return Err(key::MESSAGES_PREPARING_CHOOSE_PREPARATION_OVERRIDE),
            };
            Ok(Edit::Override {
                session,
                source: source.clone(),
                mode,
            })
        })
    });
    let handler = editor.clone();
    window.on_processing_prepare_requested(move || {
        handler.submit(|state, w| Ok(Edit::Prepare(active(state, w)?.0)))
    });
    let handler = editor.clone();
    window.on_processing_retry_requested(move || {
        handler.submit(|state, w| Ok(Edit::Retry(active(state, w)?.0)))
    });
    window.on_processing_answer_requested(move |yes, skip| {
        editor.submit(|state, w| {
            active(state, w)?;
            let generation = w
                .get_processing_prompt_token()
                .as_str()
                .parse()
                .map_err(|_| key::MESSAGES_PREPARING_PREPARATION_QUESTION_EXPIRED)?;
            Ok(Edit::Answer {
                generation,
                yes,
                skip,
            })
        })
    });
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    let family = &state.processing_settings;
    let subject = state.processing_active();
    let active_key = subject.map_or_else(String::new, |(s, k)| self::subject(s, k));
    let prompt = family.coordinator.prompt_generation();
    let editable = state.processing_editable();
    window.set_processing_settings_enabled(editable);
    window.set_processing_active_enabled(editable && subject.is_some());
    window.set_processing_can_prepare(
        editable && family.pending.is_none() && family.coordinator.can_request(),
    );
    window.set_processing_retry_enabled(
        editable && family.pending.is_none() && family.coordinator.can_retry(),
    );
    window.set_processing_prompt_open(prompt.is_some());
    window.set_processing_prompt_token(prompt.map(|p| p.to_string()).unwrap_or_default().into());
    window.set_processing_active_token(active_key.clone().into());
    window.set_processing_status(
        family
            .notice
            .as_ref()
            .map_or_else(
                || family.coordinator.status().to_owned(),
                |notice| format!("{notice} · {}", family.coordinator.status()),
            )
            .into(),
    );
    let Some(doc) = family.committed.as_ref() else {
        return;
    };
    let token = format!("{}:{active_key}", family.revision.unwrap_or(0));
    if window.get_processing_settings_token().as_str() == token {
        return;
    }
    window.set_processing_settings_token(token.into());
    let p = doc.preferences;
    window.set_processing_mode(match p.mode {
        ProcessingMode::VideoTracks => 0,
        ProcessingMode::SmartAuto => 1,
        ProcessingMode::AlwaysExtract => 2,
    });
    window.set_processing_confirm(p.confirm_on_demand);
    window.set_processing_idle(p.idle_preparation);
    window
        .set_processing_idle_interval_seconds(doc.idle_interval().as_secs_f64().to_string().into());
    window.set_processing_enabled(p.separation_enabled);
    window.set_processing_override(
        match subject.map_or(ProcessingOverride::Inherit, |(_, s)| doc.override_for(s)) {
            ProcessingOverride::Inherit => 0,
            ProcessingOverride::ForceInternal => 1,
            ProcessingOverride::ForceSeparated => 2,
        },
    );
}
