//! The settings in their own window. Values and commands of the same name belong to the player's
//! window, where everything else reads and changes them; this keeps both windows equal.
use super::interface::{Interface, Place, screens};
use super::playlist_window::{Keys, owned_by, to_front};
use super::*;
use crate::SettingsWindow;
use crate::words::{key, with};
use player_core::shortcuts::ShortcutContext;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

/// In logical pixels.
const SIZE: (f64, f64) = (920.0, 700.0);

/// One value that both windows have.
type Link = Box<dyn Fn(&PlayerWindow, &SettingsWindow)>;
/// Whoever changed the value last is right. If both did, it is the user.
fn link<T: Clone + PartialEq + 'static>(
    player_has: fn(&PlayerWindow) -> T,
    tell_player: fn(&PlayerWindow, T),
    settings_have: fn(&SettingsWindow) -> T,
    tell_settings: fn(&SettingsWindow, T),
) -> Link {
    let last = RefCell::new(None::<T>);
    Box::new(move |player, window| {
        let (here, there) = (player_has(player), settings_have(window));
        let by_user = (last.borrow().as_ref()).is_some_and(|last| *last != there);
        let now = if by_user { there.clone() } else { here.clone() };
        if now != here {
            tell_player(player, now.clone());
        }
        if now != there {
            tell_settings(window, now.clone());
        }
        *last.borrow_mut() = Some(now);
    })
}
fn links() -> Vec<Link> {
    macro_rules! links {
        ($($get:ident $set:ident)*) => { vec![$(link(
            PlayerWindow::$get, PlayerWindow::$set, SettingsWindow::$get, SettingsWindow::$set,
        )),*] };
    }
    links! {
        get_all_subtitles set_all_subtitles
        get_all_subtitles_box set_all_subtitles_box
        get_all_subtitles_box_color set_all_subtitles_box_color
        get_all_subtitles_box_cover set_all_subtitles_box_cover
        get_all_subtitles_box_size set_all_subtitles_box_size
        get_all_subtitles_color set_all_subtitles_color
        get_all_subtitles_font set_all_subtitles_font
        get_all_subtitles_height set_all_subtitles_height
        get_all_subtitles_outline set_all_subtitles_outline
        get_all_subtitles_outline_color set_all_subtitles_outline_color
        get_all_subtitles_size set_all_subtitles_size
        get_audio_defaults_language set_audio_defaults_language
        get_audio_defaults_mode set_audio_defaults_mode
        get_audio_defaults_second set_audio_defaults_second
        get_audio_language_index set_audio_language_index
        get_audio_second_index set_audio_second_index
        get_autoplay_next set_autoplay_next
        get_cache_age set_cache_age
        get_cache_migration_destination set_cache_migration_destination
        get_cache_tidy set_cache_tidy
        get_controls_hide set_controls_hide
        get_controls_hide_after set_controls_hide_after
        get_diagnostics_open set_diagnostics_open
        get_escape_leaves set_escape_leaves
        get_increment_rate_input set_increment_rate_input
        get_increment_volume_input set_increment_volume_input
        get_language_index set_language_index
        get_beta_updates set_beta_updates
        get_look_for_updates set_look_for_updates
        get_update_interval set_update_interval
        get_one_bar set_one_bar
        get_pause_when_minimized set_pause_when_minimized
        get_picture_index set_picture_index
        get_processing_confirm set_processing_confirm
        get_processing_enabled set_processing_enabled
        get_processing_idle set_processing_idle
        get_processing_idle_interval_seconds set_processing_idle_interval_seconds
        get_processing_mode set_processing_mode
        get_processing_override set_processing_override
        get_reduced_motion set_reduced_motion
        get_seek_large_input set_seek_large_input
        get_seek_step_input set_seek_step_input
        get_shortcut_capture set_shortcut_capture
        get_shortcut_chord_input set_shortcut_chord_input
        get_shortcut_clash set_shortcut_clash
        get_shortcut_clash_keys set_shortcut_clash_keys
        get_shortcut_clash_name set_shortcut_clash_name
        get_shortcut_problem set_shortcut_problem
        get_sound_output_index set_sound_output_index
        get_subtitle_alphabet set_subtitle_alphabet
        get_subtitle_language_index set_subtitle_language_index
        get_subtitle_second_index set_subtitle_second_index
        get_subtitle_processing_enabled set_subtitle_processing_enabled
        get_subtitles_at_start set_subtitles_at_start
        get_theme_index set_theme_index
        get_thumbnail_preview_enabled set_thumbnail_preview_enabled
        get_thumbnail_preview_mode set_thumbnail_preview_mode
        get_thumbnail_timeline_enabled set_thumbnail_timeline_enabled
        get_thumbnail_timeline_mode set_thumbnail_timeline_mode
        get_transparency set_transparency
    }
}
/// What the settings only show.
fn mirror(player: &PlayerWindow, window: &SettingsWindow) {
    macro_rules! mirror {
        ($($get:ident $set:ident)*) => { $(window.$set(player.$get());)* };
    }
    mirror! {
        get_audio_settings_enabled set_audio_settings_enabled
        get_audio_settings_status set_audio_settings_status
        get_cache_folder set_cache_folder
        get_cache_folder_moved set_cache_folder_moved
        get_cache_folders set_cache_folders
        get_cache_history_refresh_enabled set_cache_history_refresh_enabled
        get_cache_history_retry_enabled set_cache_history_retry_enabled
        get_cache_history_status set_cache_history_status
        get_cache_migration_cancel_enabled set_cache_migration_cancel_enabled
        get_cache_migration_context set_cache_migration_context
        get_cache_migration_enabled set_cache_migration_enabled
        get_cache_migration_operation set_cache_migration_operation
        get_cache_migration_retry_destination set_cache_migration_retry_destination
        get_cache_migration_retry_enabled set_cache_migration_retry_enabled
        get_cache_migration_status set_cache_migration_status
        get_cache_size set_cache_size
        get_current_media_usage_status set_current_media_usage_status
        get_derived_cache_cancel_enabled set_derived_cache_cancel_enabled
        get_derived_cache_controls_enabled set_derived_cache_controls_enabled
        get_derived_cache_status set_derived_cache_status
        get_diagnostics set_diagnostics
        get_font_names set_font_names
        get_increment_settings_enabled set_increment_settings_enabled
        get_increment_status set_increment_status
        get_language_codes set_language_codes
        get_language_names set_language_names
        get_light set_light
        get_mark_colors set_mark_colors
        get_mark_shapes set_mark_shapes
        get_paused set_paused
        get_picture_names set_picture_names
        get_processing_active_enabled set_processing_active_enabled
        get_processing_settings_enabled set_processing_settings_enabled
        get_processing_status set_processing_status
        get_ready set_ready
        get_shared_controls_enabled set_shared_controls_enabled
        get_shortcut_rows set_shortcut_rows
        get_shortcut_settings_enabled set_shortcut_settings_enabled
        get_shortcut_status set_shortcut_status
        get_sound_output_status set_sound_output_status
        get_sound_outputs set_sound_outputs
        get_status set_status
        get_storage_films set_storage_films
        get_storage_full set_storage_full
        get_storage_rows set_storage_rows
        get_storage_total set_storage_total
        get_subtitle_processing_settings_enabled set_subtitle_processing_settings_enabled
        get_subtitle_processing_status set_subtitle_processing_status
        get_subtitle_start_enabled set_subtitle_start_enabled
        get_thumbnail_settings_enabled set_thumbnail_settings_enabled
        get_thumbnail_settings_status set_thumbnail_settings_status
        get_transport_enabled set_transport_enabled
        get_transport_status set_transport_status
        get_window_settings_enabled set_window_settings_enabled
        get_window_settings_status set_window_settings_status
        get_update_state set_update_state
        get_update_version set_update_version
        get_update_busy set_update_busy
        get_update_message set_update_message
        get_update_possible set_update_possible
        get_glass set_glass
    }
    window.set_update_current(player.get_update_message() == key::UPDATE_UP_TO_DATE);
}
/// Every command goes to the player, after the values it reads there.
fn connect(window: &SettingsWindow, player: &PlayerWindow, equal: Rc<dyn Fn()>) {
    macro_rules! pass {
        ($($on:ident => $invoke:ident($($value:ident),*);)*) => {$({
            let (own, equal) = (player.as_weak(), equal.clone());
            window.$on(move |$($value),*| {
                equal();
                if let Some(player) = own.upgrade() {
                    player.$invoke($($value),*);
                }
                equal();
            });
        })*};
    }
    pass! {
        on_audio_defaults_save_requested => invoke_audio_defaults_save_requested(a, b, c);
        on_audio_policy_reapply_requested => invoke_audio_policy_reapply_requested();
        on_cache_folder_dialog_requested => invoke_cache_folder_dialog_requested();
        on_cache_folder_open_requested => invoke_cache_folder_open_requested();
        on_cache_folder_usual_requested => invoke_cache_folder_usual_requested();
        on_cache_history_refresh_requested => invoke_cache_history_refresh_requested();
        on_cache_history_retry_requested => invoke_cache_history_retry_requested(a);
        on_cache_migration_cancel_requested => invoke_cache_migration_cancel_requested(a);
        on_cache_migration_move_requested => invoke_cache_migration_move_requested(a, b);
        on_cache_migration_retry_requested => invoke_cache_migration_retry_requested(a, b);
        on_cache_size_requested => invoke_cache_size_requested(a);
        on_current_media_usage_requested => invoke_current_media_usage_requested();
        on_derived_cache_cancel_requested => invoke_derived_cache_cancel_requested();
        on_derived_cache_clear_requested => invoke_derived_cache_clear_requested(a);
        on_forget_requested => invoke_forget_requested(a);
        on_increment_set_requested => invoke_increment_set_requested(a, b);
        on_interface_changed => invoke_interface_changed();
        on_pause_when_minimized_requested => invoke_pause_when_minimized_requested(a);
        on_processing_idle_save_requested => invoke_processing_idle_save_requested(a);
        on_processing_override_requested => invoke_processing_override_requested(a);
        on_processing_save_requested => invoke_processing_save_requested(a, b, c, d);
        on_settings_reset_requested => invoke_settings_reset_requested(a);
        on_shortcut_bind_requested => invoke_shortcut_bind_requested(a, b);
        on_shortcut_reset_requested => invoke_shortcut_reset_requested(a);
        on_shortcut_unbind_requested => invoke_shortcut_unbind_requested(a);
        on_sound_output_requested => invoke_sound_output_requested(a);
        on_sound_outputs_refresh_requested => invoke_sound_outputs_refresh_requested();
        on_storage_film_delete_requested => invoke_storage_film_delete_requested(a);
        on_subtitle_processing_save_requested => invoke_subtitle_processing_save_requested(a);
        on_subtitle_start_requested => invoke_subtitle_start_requested(a, b, c);
        on_thumbnail_preferences_save_requested => invoke_thumbnail_preferences_save_requested(a, b, c, d);
        on_mark_color_choice_requested => invoke_mark_color_choice_requested(a, b, c);
        on_mark_shape_choice_requested => invoke_mark_shape_choice_requested(a);
        on_mark_order_requested => invoke_mark_order_requested(a, b, c);
        on_update_beta_chosen => invoke_update_beta_chosen();
        on_update_look_requested => invoke_update_look_requested(a);
        on_transport_set_requested => invoke_transport_set_requested(a, b, c);
    }
}

/// Whether the next keys belong to a shortcut that waits for them.
type Capture = Box<dyn Fn(&PlayerWindow, &WindowEvent) -> bool>;

pub(in crate::app) struct Settings {
    keys: Keys,
    capture: Capture,
    player: slint::Weak<PlayerWindow>,
    interface: Rc<Interface>,
    window: RefCell<Option<SettingsWindow>>,
    links: Vec<Link>,
    shown: Cell<bool>,
}
impl Settings {
    pub fn install(
        player: &PlayerWindow,
        state: &Rc<RefCell<State>>,
        interface: Rc<Interface>,
        keys: Keys,
        capture: impl Fn(&PlayerWindow, &WindowEvent) -> bool + 'static,
    ) -> Rc<Self> {
        let settings = Rc::new(Self {
            keys,
            capture: Box::new(capture),
            player: player.as_weak(),
            interface,
            window: RefCell::default(),
            links: links(),
            shown: Cell::default(),
        });
        let (own, state) = (settings.clone(), state.clone());
        player.on_settings_requested(move |on| {
            // A window made while Slint tells what has changed ends the player.
            let (own, state) = (own.clone(), state.clone());
            slint::Timer::single_shot(Duration::ZERO, move || own.asked(on, &state));
        });
        settings
    }
    fn asked(self: &Rc<Self>, on: bool, state: &RefCell<State>) {
        let Some(player) = self.player.upgrade() else {
            return;
        };
        player.set_shortcut_panel_open(false);
        let small = (self.window.borrow().as_ref())
            .and_then(|window| window.window().with_winit_window(|n| n.is_minimized()))
            .flatten();
        if !on && !(self.shown.get() && small == Some(true)) {
            self.hide();
        } else if !state.borrow().shutdown
            && let Err(error) = self.show(&player)
        {
            state.borrow_mut().error =
                Some(with(key::MESSAGES_WINDOW_THE_SETTINGS_WINDOW, &[&error]));
        }
    }
    /// Called again and again, while nothing holds the player's state.
    pub fn follow(&self, closing: bool) {
        if closing {
            self.hide();
        }
        if !self.shown.get() {
            return;
        }
        self.equal();
        if let Some(window) = self.window.borrow().as_ref() {
            let place = window.window().with_winit_window(Place::of).flatten();
            if place.is_some() {
                self.interface.look.borrow_mut().settings = place;
            }
        }
    }
    fn equal(&self) {
        if let (Some(player), Some(window)) = (self.player.upgrade(), &*self.window.borrow()) {
            for link in &self.links {
                link(&player, window);
            }
            mirror(&player, window);
            crate::words::tell(window);
        }
    }
    fn hide(&self) {
        if !self.shown.replace(false) {
            return;
        }
        if let Some(player) = self.player.upgrade() {
            player.set_settings_apart(false);
            player.set_shortcut_capture(-1);
        }
        if let Some(window) = self.window.borrow().as_ref() {
            let _ = window.hide();
        }
    }
    fn show(self: &Rc<Self>, player: &PlayerWindow) -> Result<(), slint::PlatformError> {
        if self.window.borrow().is_none() {
            owned_by(player);
            let window = self.create(player)?;
            *self.window.borrow_mut() = Some(window);
        }
        // The rows of the shortcuts are only made while someone sees them.
        player.set_settings_apart(true);
        let window = self.window.borrow();
        let window = window.as_ref().expect("created above");
        if self.shown.replace(true) {
            to_front(window.window());
            return Ok(());
        }
        self.equal();
        window.invoke_open_again();
        let kept = self.interface.look.borrow().settings;
        let place = player.window().with_winit_window(|native| {
            let place = kept.or_else(|| Place::over(native, SIZE))?;
            Some(place.brought_back(&screens(native)).unwrap_or(place))
        });
        if let Some(place) = place.flatten() {
            place.put(window.window());
        }
        window.show().inspect_err(|_| {
            self.shown.set(false);
            player.set_settings_apart(false);
        })?;
        to_front(window.window());
        Ok(())
    }
    fn create(
        self: &Rc<Self>,
        player: &PlayerWindow,
    ) -> Result<SettingsWindow, slint::PlatformError> {
        let window = SettingsWindow::new()?;
        interface::dress(&window);
        window.set_version(env!("CARGO_PKG_VERSION").into());
        window.set_credit(include_str!("../../../../../NOTICE").into());
        let own = Rc::downgrade(self);
        let equal = move || {
            if let Some(own) = own.upgrade() {
                own.equal();
            }
        };
        connect(&window, player, Rc::new(equal));
        let own = Rc::downgrade(self);
        let close = move || {
            // Not from inside an event of the window that goes.
            let own = own.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(own) = own.upgrade() {
                    own.hide();
                }
            });
        };
        window.on_dismiss(close.clone());
        window.window().on_close_requested(move || {
            close();
            slint::CloseRequestResponse::KeepWindowShown
        });
        let weak = window.as_weak();
        window.on_drag(move || {
            if let Some(window) = weak.upgrade() {
                window
                    .window()
                    .with_winit_window(|native| native.drag_window());
            }
        });
        let own = Rc::downgrade(self);
        window.window().on_winit_window_event(move |_, event| {
            let Some((own, player)) =
                (own.upgrade()).and_then(|own| own.player.upgrade().map(|player| (own, player)))
            else {
                return EventResult::Propagate;
            };
            if matches!(event, WindowEvent::KeyboardInput { .. }) {
                own.equal();
                if (own.capture)(&player, event) {
                    own.equal();
                    return EventResult::PreventDefault;
                }
            }
            (own.keys)(event, ShortcutContext::Capture)
        });
        Ok(window)
    }
}
