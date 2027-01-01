//! Diagnostic keyboard wiring. No native owner or persistence I/O lives here.
use super::*;
use crate::shortcut_command::{DispatchResult, Eligibility, Notice, UiEffect};
use crate::shortcut_input::ShortcutInput;
use crate::words::{key, say, with};
use player_core::shortcuts::{
    ActionId, ActionSupport, BindingOverride, Chord, ShortcutPatch, TargetKind,
};
use slint::Model as _;
use std::collections::VecDeque;

pub(in crate::app) type Input = Rc<RefCell<ShortcutInput>>;
#[derive(Clone, Copy)]
pub(in crate::app) enum WindowEdit {
    Set(bool),
    Reset,
}
pub(in crate::app) enum Event {
    Intent(Intent),
    Window(WindowEdit),
    Patch(ShortcutPatch),
    Increments(Option<player_core::increment_settings::IncrementPreferences>),
    AudioSettings(player_core::audio_policy::AudioPreferences),
    ThumbnailPreferences(player_core::thumbnail_policy::ThumbnailPreferences),
    Processing(super::processing_settings::Edit),
}
#[derive(Default, Clone)]
pub(in crate::app) struct Pending {
    intents: Rc<RefCell<Intents>>,
    window: Rc<Cell<Option<WindowEdit>>>,
    increments: Rc<Cell<Option<Option<player_core::increment_settings::IncrementPreferences>>>>,
    audio_settings: Rc<RefCell<Option<player_core::audio_policy::AudioPreferences>>>,
    thumbnail_preferences: Rc<Cell<Option<player_core::thumbnail_policy::ThumbnailPreferences>>>,
    processing: Rc<RefCell<Option<super::processing_settings::Edit>>>,
    patches: Rc<RefCell<VecDeque<ShortcutPatch>>>,
    overflow: Rc<Cell<bool>>,
    barrier: Rc<Cell<bool>>,
    poll: Rc<RefCell<std::rc::Weak<slint::Timer>>>,
}
impl Pending {
    pub(in crate::app) fn hurry_with(&self, poll: &Rc<slint::Timer>) {
        *self.poll.borrow_mut() = Rc::downgrade(poll);
    }
    /// The next control poll comes at once and sets its usual interval again.
    pub(in crate::app) fn hurry(&self) {
        if let Some(poll) = self.poll.borrow().upgrade() {
            poll.set_interval(Duration::ZERO);
        }
    }
    fn submit_edits(&self, state: &mut State) {
        if let Some(edit) = self.window.take() {
            state.request_window_settings(match edit {
                WindowEdit::Set(pause_when_minimized) => {
                    Some(player_core::window_settings::WindowPreferences {
                        pause_when_minimized,
                    })
                }
                WindowEdit::Reset => None,
            });
        }
        for patch in self.patches.borrow_mut().drain(..) {
            state.request_shortcut_patch(patch);
        }
        if let Some(value) = self.increments.take() {
            state.request_increment_settings(value);
        }
        if let Some(value) = self.audio_settings.borrow_mut().take() {
            state.request_audio_settings(value);
        }
        if let Some(value) = self.thumbnail_preferences.take() {
            state.request_thumbnail_preferences(value);
        }
        if let Some(edit) = self.processing.borrow_mut().take() {
            state.request_processing_edit(edit);
        }
        if self.overflow.replace(false) {
            state.shortcut_feedback(key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_BUSY_SUBMIT);
        }
    }
    pub(in crate::app) fn admit(
        &self,
        state: &mut State,
        input: &Input,
        event: Event,
    ) -> Vec<DispatchResult> {
        let results = self.drain(state, input, true);
        if state.shutdown {
            return results;
        }
        self.hurry();
        match event {
            Event::Intent(intent) => {
                let barrier = matches!(
                    &intent,
                    Intent::Open
                        | Intent::OpenSource(_)
                        | Intent::Stop
                        | Intent::Close
                        | Intent::Playlist(_)
                );
                let intent = state.bind_intent(intent);
                if barrier {
                    self.barrier.set(true);
                    state.suspend_shortcuts();
                    input.borrow_mut().suspend();
                } else if !self.barrier.get() {
                    input.borrow_mut().publish(state.shortcut_snapshot());
                }
                self.intents.borrow_mut().push(intent);
            }
            Event::Window(edit) => self.window.set(Some(edit)),
            Event::Increments(value) => self.increments.set(Some(value)),
            Event::AudioSettings(value) => *self.audio_settings.borrow_mut() = Some(value),
            Event::ThumbnailPreferences(value) => self.thumbnail_preferences.set(Some(value)),
            Event::Processing(edit) => *self.processing.borrow_mut() = Some(edit),
            Event::Patch(patch) => {
                let mut patches = self.patches.borrow_mut();
                if patches.len() == 8 {
                    self.overflow.set(true);
                } else {
                    patches.push_back(patch);
                }
            }
        }
        results
    }
    pub(in crate::app) fn close_before_poll(
        &self,
        state: &mut State,
        input: &Input,
    ) -> Vec<DispatchResult> {
        if !input.borrow().has_close_barrier() {
            return Vec::new();
        }
        self.submit_edits(state);
        // Close supersedes ordinary queued UI commands, but accepted settings
        // edits above already belong to the persistence worker.
        self.intents.borrow_mut().drain().for_each(drop);
        let close = input.borrow_mut().pop();
        let results = close
            .into_iter()
            .map(|gesture| state.dispatch_shortcut(gesture))
            .collect();
        if state.shutdown {
            self.barrier.set(true);
            input.borrow_mut().suspend();
        }
        results
    }
    pub(in crate::app) fn drain(
        &self,
        state: &mut State,
        input: &Input,
        poll: bool,
    ) -> Vec<DispatchResult> {
        let mut results = self.close_before_poll(state, input);
        if poll {
            state.read_snapshot();
            state.poll_storage();
        }
        let commands = self.intents.borrow_mut().drain().collect::<Vec<_>>();
        if commands
            .iter()
            .any(|command| matches!(command, Intent::Close))
        {
            self.submit_edits(state);
        }
        for command in commands {
            state.intent(command);
        }
        self.submit_edits(state);
        let (gestures, notice) = {
            let mut input = input.borrow_mut();
            let mut gestures = Vec::new();
            while let Some(gesture) = input.pop() {
                gestures.push(gesture);
            }
            (gestures, input.take_notice())
        };
        if let Some(value) = notice {
            self::notice(state, value);
        }
        for gesture in gestures {
            results.push(state.dispatch_shortcut(gesture));
        }
        // Both finite mailboxes are drained. Stale/unavailable keyboard results
        // need this release too: they deliberately never call State::intent.
        // Actual native work retains its separate command/in-flight barriers.
        state.thumbnail_mailbox_pending = false;
        state.playlist_view.queued_current_hidden = false;
        results
    }
    pub(in crate::app) fn publish(&self, input: &Input, snapshot: Eligibility) {
        self.barrier.set(false);
        input.borrow_mut().publish(snapshot);
    }
}

fn action(index: i32) -> Option<ActionId> {
    usize::try_from(index)
        .ok()
        .and_then(|index| ActionId::all().get(index))
        .copied()
}
/// In the language of the window.
pub(in crate::app) fn name_actions(window: &PlayerWindow) {
    let names = (ActionId::all().iter())
        .map(|action| slint::SharedString::from(say(&crate::words::action(*action))));
    let names = names.collect::<Vec<_>>();
    window.set_shortcut_actions(Rc::new(slint::VecModel::from(names)).into());
}
pub(in crate::app) fn install_editor(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    applying: &Rc<Cell<bool>>,
    pending: &Pending,
) {
    name_actions(window);
    {
        let state = state.clone();
        let weak = window.as_weak();
        let applying = applying.clone();
        window.on_shortcut_selected(move |index| {
            if applying.get() {
                return;
            }
            let Some(action) = action(index) else {
                state
                    .borrow_mut()
                    .shortcut_feedback(key::MESSAGES_SHORTCUTS_CHOOSE_REGISTERED_ACTION);
                return;
            };
            let chord = state
                .borrow()
                .shortcut_committed()
                .and_then(|p| p.effective_binding(action))
                .map_or_else(String::new, |c| c.to_string());
            if let Some(window) = weak.upgrade() {
                window.set_shortcut_chord_input(chord.into());
            }
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_shortcut_bind_requested(move |index, text| {
            if applying.get() {
                return;
            }
            let Some(action) = action(index) else {
                state
                    .borrow_mut()
                    .shortcut_feedback(key::MESSAGES_SHORTCUTS_CHOOSE_REGISTERED_ACTION);
                return;
            };
            match Chord::parse(text.as_str()) {
                Ok(chord) => admit_editor(
                    &state,
                    &input,
                    &pending,
                    &weak,
                    ShortcutPatch::Bind { action, chord },
                ),
                Err(error) => state.borrow_mut().shortcut_feedback(&error.to_string()),
            }
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_shortcut_unbind_requested(move |index| {
            if applying.get() {
                return;
            }
            if let Some(action) = action(index) {
                admit_editor(
                    &state,
                    &input,
                    &pending,
                    &weak,
                    ShortcutPatch::Unbind(action),
                );
            } else {
                state
                    .borrow_mut()
                    .shortcut_feedback(key::MESSAGES_SHORTCUTS_CHOOSE_REGISTERED_ACTION);
            }
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_shortcut_reset_requested(move |index| {
            if applying.get() {
                return;
            }
            if let Some(action) = action(index) {
                admit_editor(
                    &state,
                    &input,
                    &pending,
                    &weak,
                    ShortcutPatch::Reset(action),
                );
            } else {
                state
                    .borrow_mut()
                    .shortcut_feedback(key::MESSAGES_SHORTCUTS_CHOOSE_REGISTERED_ACTION);
            }
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let applying = applying.clone();
        let pending = pending.clone();
        let weak = window.as_weak();
        window.on_shortcut_reset_all_requested(move || {
            if !applying.get() {
                admit_editor(&state, &input, &pending, &weak, ShortcutPatch::ResetAll);
            }
        });
    }
}
fn admit_editor(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    weak: &slint::Weak<PlayerWindow>,
    patch: ShortcutPatch,
) {
    let mut state = state.borrow_mut();
    let results = pending.admit(&mut state, input, Event::Patch(patch));
    if let Some(window) = weak.upgrade() {
        for result in results {
            effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}
pub(in crate::app) fn enqueue(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    ui: &slint::Weak<PlayerWindow>,
    intent: Intent,
) {
    let mut state = state.borrow_mut();
    let results = pending.admit(&mut state, input, Event::Intent(intent));
    if let Some(window) = ui.upgrade() {
        for result in results {
            effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}
/// What needs the state that is held while a shortcut has its effect.
fn later(window: &PlayerWindow, act: impl FnOnce(&PlayerWindow) + 'static) {
    let window = window.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(window) = window.upgrade() {
            act(&window);
        }
    });
}
pub(in crate::app) fn effect(window: &PlayerWindow, result: DispatchResult, state: &mut State) {
    match result {
        DispatchResult::Ui(UiEffect::ToggleAudioPanel) => {
            later(window, |window| window.invoke_show_panel(1));
        }
        DispatchResult::Ui(UiEffect::ToggleSubtitlePanel) => {
            later(window, |window| window.invoke_show_panel(2));
        }
        DispatchResult::Ui(UiEffect::TogglePlaylistApart) => {
            later(window, |window| {
                window.invoke_playlist_apart_requested(!window.get_playlist_apart());
            });
        }
        DispatchResult::Ui(UiEffect::ToggleVideoLoop) => {
            later(window, |window| window.invoke_toggle_video_loop());
        }
        DispatchResult::Ui(UiEffect::TogglePlaylistLoop) => {
            later(window, |window| window.invoke_toggle_playlist_loop());
        }
        DispatchResult::Ui(UiEffect::ToggleFullscreen) => {
            window.invoke_fullscreen_requested(!window.get_fullscreen());
        }
        DispatchResult::Ui(UiEffect::ExitFullscreen) => window.invoke_fullscreen_requested(false),
        DispatchResult::Ui(UiEffect::OpenFile) => window.invoke_open_dialog_requested(),
        DispatchResult::Ui(UiEffect::ImportSubtitle) => window.invoke_subtitle_dialog_requested(),
        // Not `open_shortcut_editor`: that one reports back to the shortcuts in use right now.
        DispatchResult::Ui(UiEffect::OpenSettings) => window.set_shortcut_panel_open(true),
        DispatchResult::Ui(UiEffect::ToggleDiagnostics) => {
            window.set_diagnostics_open(!window.get_diagnostics_open());
        }
        DispatchResult::Unavailable => {
            state.shortcut_feedback(key::MESSAGES_SHORTCUTS_ACTION_NOT_AVAILABLE_CURRENT)
        }
        DispatchResult::MissingTarget => {
            state.shortcut_feedback(key::MESSAGES_SHORTCUTS_CHOOSE_REQUIRED_AUDIO_TRACK)
        }
        DispatchResult::Busy => {
            state.shortcut_feedback(key::MESSAGES_SHORTCUTS_CONTROLS_BUSY_PRESS_SHORTCUT)
        }
        DispatchResult::Stale => {
            state.shortcut_feedback(key::MESSAGES_SHORTCUTS_SHORTCUT_TARGETS_CHANGED_SOURCE)
        }
        DispatchResult::Submitted => {}
    }
}
pub(in crate::app) fn notice(state: &mut State, notice: Notice) {
    state.shortcut_feedback(match notice {
        Notice::Busy => key::MESSAGES_SHORTCUTS_KEYBOARD_CONTROLS_BUSY_PRESS,
        Notice::MissingTarget => key::MESSAGES_SHORTCUTS_CHOOSE_REQUIRED_AUDIO_TRACK,
        _ => key::MESSAGES_SHORTCUTS_SHORTCUT_ACTION_NOT_AVAILABLE,
    });
}
/// As it is written on the keyboard.
fn key_name(chord: &Chord) -> String {
    let text = chord.to_string();
    let (modifiers, key) = text.rsplit_once('+').map_or(("", &*text), |(m, k)| (m, k));
    let key = match key {
        "ArrowLeft" => "←",
        "ArrowRight" => "→",
        "ArrowUp" => "↑",
        "ArrowDown" => "↓",
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Backslash" => "\\",
        "Semicolon" => ";",
        "Quote" => "'",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        "Backquote" => "`",
        _ => key
            .strip_prefix("Key")
            .or_else(|| key.strip_prefix("Digit"))
            .unwrap_or(key),
    };
    match modifiers {
        "" => key.to_owned(),
        _ => format!("{modifiers}+{key}"),
    }
}
/// The next keys belong to the action that waits for them on the page Shortcuts.
pub(in crate::app) fn capture(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    event: &slint::winit_030::winit::event::WindowEvent,
) -> bool {
    use slint::winit_030::winit::{
        event::{ElementState, WindowEvent},
        keyboard::PhysicalKey,
    };
    let place = window.get_shortcut_capture();
    let WindowEvent::KeyboardInput {
        event,
        is_synthetic: false,
        ..
    } = event
    else {
        return false;
    };
    if place < 0 || !interface::settings_seen(window) {
        return false;
    }
    let PhysicalKey::Code(code) = event.physical_key else {
        return true;
    };
    let code = format!("{code:?}");
    let modifier = ["Control", "Shift", "Alt", "Super", "Meta"]
        .iter()
        .any(|name| code.starts_with(name));
    if event.state != ElementState::Pressed || event.repeat || modifier {
        return true;
    }
    if code == "Escape" {
        window.set_shortcut_capture(-1);
        return true;
    }
    let chord = Chord::new(code, input.borrow().modifiers).ok();
    take_keys(window, state, place, chord);
    true
}
fn take_keys(window: &PlayerWindow, state: &Rc<RefCell<State>>, place: i32, chord: Option<Chord>) {
    window.set_shortcut_clash(-1);
    window.set_shortcut_problem("".into());
    let Some(chord) = chord else {
        window.set_shortcut_problem(key::MESSAGES_SHORTCUTS_KEY_CANNOT_USED_TRY.into());
        return;
    };
    let owner = state.borrow().shortcut_committed().and_then(|preferences| {
        ActionId::all().iter().position(|action| {
            Some(*action) != self::action(place)
                && preferences.effective_binding(*action).as_ref() == Some(&chord)
        })
    });
    window.set_shortcut_chord_input(chord.to_string().into());
    if let Some(owner) = owner {
        let name = window.get_shortcut_actions().row_data(owner);
        window.set_shortcut_clash_name(name.unwrap_or_default());
        window.set_shortcut_clash_keys(key_name(&chord).into());
        window.set_shortcut_clash(owner as i32);
    } else {
        window.set_shortcut_capture(-1);
        window.invoke_shortcut_bind_requested(place, window.get_shortcut_chord_input());
    }
}
fn show_rows(window: &PlayerWindow, state: &State) {
    let Some(preferences) = state.shortcut_committed() else {
        return;
    };
    if !interface::settings_seen(window) {
        return;
    }
    let names = window.get_shortcut_actions();
    let rows = (ActionId::all().iter().enumerate())
        .filter(|(_, action)| action.spec().support != ActionSupport::Deferred)
        .map(|(place, action)| crate::ShortcutRow {
            place: place as i32,
            name: names.row_data(place).unwrap_or_default(),
            keys: (preferences.effective_binding(*action))
                .map(|chord| key_name(&chord))
                .unwrap_or_default()
                .into(),
            changed: preferences.overrides.contains_key(action),
        });
    let rows = interface::show_rows(window.get_shortcut_rows(), rows.collect(), |_| {});
    window.set_shortcut_rows(rows);
}
fn show_key_names(window: &PlayerWindow, state: &State) {
    let preferences = state.shortcut_committed();
    let name = |action| {
        let chord = preferences.and_then(|p| p.effective_binding(action));
        slint::SharedString::from(chord.map(|c| key_name(&c)).unwrap_or_default())
    };
    window.set_key_names(crate::KeyNames {
        play: name(ActionId::TogglePlay),
        stop: name(ActionId::Stop),
        video_loop: name(ActionId::LoopVideo),
        playlist_loop: name(ActionId::LoopPlaylist),
        mark: name(ActionId::MarkAdd),
        mute: name(ActionId::MasterMute),
        audio: name(ActionId::AudioPanel),
        subtitles: name(ActionId::SubtitlePanel),
        previous: name(ActionId::PlaylistPrevious),
        next: name(ActionId::PlaylistNext),
        fullscreen: name(ActionId::FullscreenToggle),
        open: name(ActionId::OpenFile),
        settings: name(ActionId::SettingsOpen),
    });
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State, snapshot: &Eligibility) {
    show_key_names(window, state);
    show_rows(window, state);
    window.set_shortcut_settings_enabled(state.shortcut_settings_editable());
    window.set_shortcut_status(state.shortcut_summary().into());
    let Some(action) = action(window.get_shortcut_action_index()) else {
        window.set_shortcut_selected_binding(key::MESSAGES_SHORTCUTS_UNKNOWN_ACTION.into());
        window.set_shortcut_selected_availability(
            key::MESSAGES_SHORTCUTS_CHOOSE_REGISTERED_ACTION.into(),
        );
        return;
    };
    let binding = state.shortcut_committed().map_or_else(
        || key::MESSAGES_SHORTCUTS_UNAVAILABLE_LOADING.to_owned(),
        |preferences| match preferences.overrides.get(&action) {
            Some(BindingOverride::Unbound) => key::MESSAGES_SHORTCUTS_UNBOUND_SAVED.to_owned(),
            Some(BindingOverride::Bound(chord)) => with(key::MESSAGES_SHORTCUTS_CUSTOM, &[&chord]),
            None => preferences.effective_binding(action).map_or_else(
                || key::MESSAGES_SHORTCUTS_INHERITED_NO_DEFAULT_BINDING.to_owned(),
                |chord| with(key::MESSAGES_SHORTCUTS_DEFAULT, &[&chord]),
            ),
        },
    );
    window.set_shortcut_selected_binding(binding.into());
    let availability = if action.spec().support == ActionSupport::Deferred {
        key::MESSAGES_SHORTCUTS_NOT_IMPLEMENTED_DEVELOPMENT_PLAYER
    } else if snapshot.available.contains(&action) {
        key::MESSAGES_SHORTCUTS_AVAILABLE_PLAYER_KEYBOARD_SCOPE
    } else if action.spec().target == TargetKind::AudioTrack && snapshot.capture.audio.is_none() {
        key::MESSAGES_SHORTCUTS_REQUIRES_EXPLICIT_AUDIO_TRACK
    } else if action.spec().target == TargetKind::SubtitleLayer && snapshot.capture.layer.is_none()
    {
        key::MESSAGES_SHORTCUTS_CHOOSE_CURRENT_SUBTITLE_LAYER
    } else if action.spec().target == TargetKind::PlaylistItem
        && snapshot.capture.occurrence.is_none()
    {
        key::MESSAGES_SHORTCUTS_CHOOSE_CURRENT_PLAYLIST_OCCURRENCE
    } else {
        key::MESSAGES_SHORTCUTS_UNAVAILABLE_WHILE_SOURCE_STORAGE
    };
    window.set_shortcut_selected_availability(availability.into());
}

// Invalidate at accepted native admission, while the original gesture remains queued.
pub(in crate::app) fn after_key_admission(window: &PlayerWindow, state: &mut State, input: &Input) {
    let Some(action) = input.borrow().preview_invalidation() else {
        return;
    };
    if state.shutdown {
        return;
    }
    state.thumbnail_mailbox_pending = true;
    state.invalidate_playlist_posters();
    state.thumbnail_clear_hover = true;
    state.thumbnail_clear_all |= matches!(action, ActionId::ThumbnailClear | ActionId::ClosePlayer);
    state.playlist_view.queued_current_hidden |=
        matches!(action, ActionId::ThumbnailClear | ActionId::ClosePlayer);
    if let Some(runtime) = state.playlist.as_mut() {
        runtime.admit_inspection(false);
    }
    if let Some(bridge) = state.thumbnails.as_mut() {
        // The accepted worker binding remains valid while this rejectable key
        // is queued. The UI hides it temporarily; actual cache/Close mutation
        // belongs to accepted State::intent. No new native revision is needed
        // to recover current poster/foreground hover after a Stale dispatch.
        let result = bridge.revoke_before_command();
        if let Err(error) = result {
            state.thumbnail_error = Some(error.to_string().chars().take(192).collect());
        }
    }
    state.flush_thumbnail_invalidations(window);
}
