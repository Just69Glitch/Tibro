//! What only the window needs: file dialogs, dropped files, full screen, language and the choice
//! of the sound output. Playback stays with `State`.
use super::folders::Found;
use super::*;
use crate::generated_ui::MarkShape;
use crate::words::{self, key, with};
use player_core::{
    cache_auto_cleanup_settings::CacheAutoCleanupSettings,
    cache_capacity_settings::CacheCapacitySettings, cache_expiry_settings::CacheExpirySettings,
    subtitle_policy::PreferredSubtitleLanguage,
};
use player_engine::external_subtitles::{ALPHABETS, choose_alphabet};
use player_state::playlist::{AppendItem, MAX_PLAYLIST_ITEMS};
use player_state::{ItemId, SubtitleSource};
use serde_json::{Value, json};
use slint::winit_030::WinitWindowAccessor as _;
use std::path::Path;

use player_engine::external_subtitles::EXTENSIONS as SUBTITLES;

/// The colours the window offers, in the order of its lists.
const COLORS: [&str; 6] = [
    "#ffffff", "#ffff00", "#00ffff", "#00ff00", "#ff8000", "#000000",
];
/// As the window offers them.
/// Days that prepared files are kept, 0 for ever.
const AGES: [u64; 8] = [0, 7, 14, 30, 45, 90, 180, 365];
const THEMES: [&str; 3] = ["dark", "light", "system"];
const PICTURES: [&str; 7] = [
    "whole", "fill", "original", "stretch", "16:9", "4:3", "21:9",
];

pub(in crate::app) struct Interface {
    file: PathBuf,
    /// The place was compared with the screens that are there.
    screens_seen: Cell<bool>,
    closed: Cell<bool>,
    /// The title bar has this theme.
    theme_shown: Cell<Option<usize>>,
    snap: player_snap::SnapButton,
    square: Cell<bool>,
    pub(in crate::app) look: RefCell<Look>,
    /// The ids behind the names in the list, after the default device.
    outputs: RefCell<Vec<(String, String)>>,
    /// The saved choice of the first subtitles that the window shows.
    subtitle_start_shown: Cell<Option<u64>>,
}
impl Interface {
    /// Which subtitles of a new film are on. Only a new saved choice is shown, or the old one
    /// would come back for a moment while a new one is saved.
    pub fn show_subtitle_start(&self, window: &PlayerWindow, state: &State) {
        if !settings_seen(window) {
            return;
        }
        let Some(status) = state.subtitle_settings() else {
            return;
        };
        let known = status.playback.ready && status.playback.transport_preferences.is_some();
        window.set_subtitle_start_enabled(known);
        let revision = Some(status.subtitle_revision);
        if known && self.subtitle_start_shown.replace(revision) != revision {
            let chosen = status.subtitle_preferences;
            window.set_subtitles_at_start(chosen.enabled_by_default);
            let index = |language: Option<PreferredSubtitleLanguage>| {
                track_names::language_index(language.as_ref().map_or("", |l| l.as_str()))
            };
            window.set_subtitle_language_index(index(chosen.preferred_language));
            window.set_subtitle_second_index(index(chosen.second_language));
        }
    }
    /// Called again and again while the window is there. True once, when it closes: then the
    /// place has to be saved, after the window is gone, so that nobody sees a slow drive.
    pub fn follow(&self, window: &slint::Window, closing: bool) -> bool {
        if self.closed.replace(closing) {
            return false;
        }
        let moved = window.with_winit_window(|native| {
            let mut look = self.look.borrow_mut();
            if !self.screens_seen.replace(true)
                && let Some(back) = look.place.and_then(|p| p.brought_back(&screens(native)))
            {
                look.place = Some(back);
                return Some(back);
            }
            if native.is_minimized() == Some(true) {
                return None;
            }
            let (maximized, fullscreen) = (native.is_maximized(), native.fullscreen().is_some());
            if !maximized && !fullscreen {
                look.place = Place::of(native);
            } else if let Some(place) = &mut look.place {
                (place.maximized, place.fullscreen) = (maximized, fullscreen);
            }
            None
        });
        if let Some(place) = moved.flatten() {
            place.put(window);
        }
        closing
    }
    /// Windows 11 shows its menu for placing the window over our own maximise button.
    pub fn follow_snap(&self, window: &PlayerWindow) {
        // The desktop would show through round corners in full screen.
        #[cfg(windows)]
        window.window().with_winit_window(|native| {
            use slint::winit_030::winit::platform::windows::{CornerPreference, WindowExtWindows};
            let full = native.fullscreen().is_some();
            if self.square.replace(full) != full {
                native.set_corner_preference(if full {
                    CornerPreference::DoNotRound
                } else {
                    CornerPreference::Round
                });
            }
        });
        let usable = window.get_maximize_usable()
            && window
                .window()
                .with_winit_window(|native| self.snap.attach(native))
                == Some(true);
        self.snap.place(usable.then(|| {
            let (left, top) = (window.get_maximize_left(), window.get_maximize_top());
            let (width, height) = (window.get_maximize_width(), window.get_maximize_height());
            player_snap::Area {
                left: left as i32,
                top: top as i32,
                right: (left + width) as i32,
                bottom: (top + height) as i32,
            }
        }));
    }
    /// The title bar belongs to Windows, and only Windows knows its own theme.
    pub fn follow_theme(&self, window: &PlayerWindow) {
        use slint::winit_030::winit::window::Theme;
        let theme = self.look.borrow().theme;
        let light = window.window().with_winit_window(|native| {
            if self.theme_shown.replace(Some(theme)) != Some(theme) {
                native.set_theme([Some(Theme::Dark), Some(Theme::Light), None][theme]);
            }
            // What Windows has, whatever was set above.
            native.theme() == Some(Theme::Light)
        });
        window.set_system_light(light == Some(true));
    }
    pub fn save_place(&self) {
        if let Err(error) = self.save() {
            eprintln!("The place of the window was not saved: {error}");
        }
    }
    fn save(&self) -> std::io::Result<()> {
        self.look.borrow().save(&self.file)
    }
    fn show_outputs(&self, window: &PlayerWindow) {
        let chosen = self.look.borrow().sound_output.clone();
        let mut found = connected_outputs();
        let here = (chosen.as_ref()).is_none_or(|(id, _)| found.iter().any(|(o, _)| o == id));
        let default = words::say(key::SETTINGS_SOUND_WINDOWS_DEFAULT);
        let name = player_engine::sound_device::default_output_id()
            .and_then(|id| found.iter().find(|(device, _)| *device == id))
            .map_or_else(
                || default.to_string(),
                |(_, name)| format!("{default} ({name})"),
            );
        found.extend(chosen.clone().filter(|_| !here));
        let mut names = vec![name.into()];
        names.extend(found.iter().map(|(_, name)| name.into()));
        let index = chosen.map_or(0, |(id, _)| {
            found.iter().position(|(o, _)| *o == id).unwrap_or(0) + 1
        });
        window.set_sound_outputs(Rc::new(slint::VecModel::from(names)).into());
        window.set_sound_output_index(index as i32);
        window.set_sound_output_status(match here {
            true => "".into(),
            false => words::say(key::SETTINGS_SOUND_OUTPUT_GONE).into(),
        });
        *self.outputs.borrow_mut() = found;
    }
}
fn connected_outputs() -> Vec<(String, String)> {
    let found = player_engine::sound_device::outputs();
    found.into_iter().map(|o| (o.id, o.name)).collect()
}
fn choose_output(id: Option<String>) {
    player_engine::sound_device::choose(id);
}

/// What each window needs of its own, because Slint shares none of it between them.
pub(in crate::app) fn dress<W: slint::ComponentHandle>(window: &W)
where
    for<'a> crate::Look<'a>: slint::Global<'a, W>,
    for<'a> crate::Paint<'a>: slint::Global<'a, W>,
    for<'a> crate::Words<'a>: slint::Global<'a, W>,
    for<'a> crate::T<'a>: slint::Global<'a, W>,
{
    words::tell(window);
    // The newer signs came with Windows 11. Without that font every button would be an empty box.
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    if !Path::new(&root).join("Fonts/SegoeIcons.ttf").exists() {
        window
            .global::<crate::Look>()
            .set_icon_font("Segoe MDL2 Assets".into());
    }
    theme::put(&window.global::<crate::Look>());
    let paint = window.global::<crate::Paint>();
    paint.on_name(|color| mark_choices::color_name(color).into());
    paint.on_text(|shown| color_text(chosen_color(shown)).into());
    paint.on_read(|text, now| {
        let text = text.trim().trim_start_matches('#');
        color(&format!("#{text}")).map_or(now, shown_color)
    });
    window
        .global::<crate::Words>()
        .on_say(|text, language| words::say_in(language as usize, &text).into());
    window
        .global::<crate::Words>()
        .on_problem(|text, language| {
            words::say_in(language as usize, &words::problem(&text)).into()
        });
    window.global::<crate::Words>().on_find(|names, search| {
        use slint::Model as _;
        let found = names.iter().filter(|setting| {
            contains_words(&format!("{} {}", setting.part, setting.name), &search)
        });
        slint::ModelRc::new(slint::VecModel::from_iter(found))
    });
}
pub(in crate::app) fn install(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    directory: &Path,
) -> Rc<Interface> {
    let file = directory.join("interface.json");
    let look = Look::read(&std::fs::read_to_string(&file).unwrap_or_default());
    choose_output(look.sound_output.as_ref().map(|(id, _)| id.clone()));
    if let Some(place) = &look.place {
        place.put(window.window());
        window.window().set_maximized(place.maximized);
        window.window().set_fullscreen(place.fullscreen);
        window.set_fullscreen(place.fullscreen);
    }
    window.set_language_index(look.language.map_or(0, |place| place as i32 + 1));
    words::choose(look.language);
    window.set_controls_hide(look.controls_hide);
    window.set_controls_hide_after(look.controls_hide_after);
    window.set_escape_leaves(look.escape);
    window.set_reduced_motion(look.reduced_motion);
    window.set_transparency(look.transparency);
    window.set_theme_index(look.theme as i32);
    window.set_picture_index(look.picture as i32);
    window.set_playlist_loop(look.playlist_loop);
    window.set_one_bar(look.one_bar);
    window.set_look_for_updates(look.updates);
    window.set_update_interval(look.update_interval as i32);
    window.set_beta_updates(look.beta);
    theme::load(directory);
    dress(window);
    speak(window);
    show_subtitles(window, look.subtitles.as_ref());
    window.set_cache_tidy(look.tidy);
    window.set_cache_age(look.age as i32);
    window.set_subtitle_alphabet(look.alphabet as i32);
    choose_alphabet(look.alphabet);
    marks::install(window, state);
    let looping = state.clone();
    window.on_video_plays_requested(move |all| {
        looping.borrow_mut().video_loop.choose(all);
    });
    let told = state.clone();
    window.on_cache_size_requested(move |size| {
        let mut state = told.borrow_mut();
        if let Some((owned_bytes, now)) = cache_bytes(&size).zip(state.cache_capacity_settings()) {
            let wanted = CacheCapacitySettings { owned_bytes, ..now };
            if state.set_cache_capacity_settings(wanted).is_err() {
                state.error = Some(key::MESSAGES_WINDOW_SIZE_COULD_NOT_CHANGED.into());
            }
        }
    });
    let (told, weak) = (state.clone(), window.as_weak());
    window.on_subtitle_start_requested(move |on, language, second| {
        use slint::Model as _;
        let Some(window) = weak.upgrade() else { return };
        let codes = window.get_language_codes();
        let chosen = |index: i32| {
            let code = codes.row_data(index.max(0) as usize)?;
            PreferredSubtitleLanguage::parse(&code).ok()
        };
        let wanted = SubtitlePreferences {
            enabled_by_default: on,
            preferred_language: chosen(language),
            second_language: chosen(second),
        };
        let mut state = told.borrow_mut();
        if state.set_subtitle_settings(wanted).is_err() {
            state.error = Some(key::MESSAGES_SUBTITLES_CHOICE_NOT_SAVED.into());
        }
    });
    window.on_web_page_requested(|| {
        let _ = std::process::Command::new("explorer.exe")
            .arg("https://thesubtitledb.org")
            .spawn();
    });
    let weak = window.as_weak();
    window.on_cache_folder_open_requested(move || {
        if let Some(window) = weak.upgrade() {
            // One argument, so nothing in the name is read as a command.
            let folder = window.get_cache_folder();
            let _ = std::process::Command::new("explorer.exe")
                .arg(folder.as_str())
                .spawn();
        }
    });
    let weak = window.as_weak();
    window.on_cache_folder_usual_requested(move || {
        if let (Some(window), Some(folder)) = (weak.upgrade(), usual_folder()) {
            let folder = slint::SharedString::from(folder.to_string_lossy().as_ref());
            window.set_cache_migration_destination(folder.clone());
            let context = window.get_cache_migration_context();
            window.invoke_cache_migration_move_requested(folder, context);
        }
    });
    let interface = Rc::new(Interface {
        file,
        screens_seen: Cell::default(),
        closed: Cell::default(),
        theme_shown: Cell::default(),
        square: Cell::default(),
        snap: {
            let weak = window.as_weak();
            player_snap::SnapButton::new(move |mouse| {
                // Windows waits for the answer meanwhile, so the player acts a moment later.
                let _ = weak.upgrade_in_event_loop(move |window| {
                    use player_snap::Mouse;
                    window.set_maximize_mouse(match mouse {
                        Mouse::Away => 0,
                        Mouse::Over | Mouse::Clicked => 1,
                        Mouse::Down => 2,
                    });
                    if mouse == Mouse::Clicked {
                        window.invoke_toggle_maximized();
                    }
                });
            })
        },
        look: RefCell::new(look),
        outputs: RefCell::default(),
        subtitle_start_shown: Cell::default(),
    });
    let weak = window.as_weak();
    let own = interface.clone();
    let told = state.clone();
    let save = move |own: &Interface| {
        if let Err(error) = own.save() {
            told.borrow_mut().error = Some(with(key::MESSAGES_WINDOW_SETTINGS_WINDOW, &[&error]));
        }
    };
    mark_choices::install(window, state, &interface, save.clone());
    let save_look = save.clone();
    let read_again = state.clone();
    window.on_interface_changed(move || {
        let Some(window) = weak.upgrade() else { return };
        let alphabet = usize::try_from(window.get_subtitle_alphabet()).unwrap_or(0);
        let other_alphabet = own.look.borrow().alphabet != alphabet;
        {
            let mut look = own.look.borrow_mut();
            look.language = usize::try_from(window.get_language_index() - 1).ok();
            words::choose(look.language);
            look.controls_hide = window.get_controls_hide();
            look.controls_hide_after = window.get_controls_hide_after().clamp(1, 30);
            look.escape = window.get_escape_leaves();
            look.reduced_motion = window.get_reduced_motion();
            look.transparency = window.get_transparency();
            look.theme = usize::try_from(window.get_theme_index())
                .map_or(0, |place| place.min(THEMES.len() - 1));
            look.picture = usize::try_from(window.get_picture_index())
                .map_or(0, |place| place.min(PICTURES.len() - 1));
            look.playlist_loop = window.get_playlist_loop();
            look.one_bar = window.get_one_bar();
            look.updates = window.get_look_for_updates();
            let index = window.get_update_interval() as usize;
            if index < crate::updates::INTERVALS.len() {
                look.update_interval = index;
            }
            look.beta = window.get_beta_updates();
            look.subtitles = asked_subtitles(&window);
            look.tidy = window.get_cache_tidy();
            look.age = (window.get_cache_age().max(0) as usize).min(AGES.len() - 1);
            look.alphabet = alphabet;
            speak(&window);
            show_subtitles(&window, look.subtitles.as_ref());
        }
        save_look(&own);
        if other_alphabet {
            choose_alphabet(alphabet);
            // ponytail: one file is read again at once; for a second one there is the button.
            let file = read_again.borrow().layers.iter().position(|layer| {
                layer.settings.enabled && matches!(layer.source, SubtitleSource::External(_))
            });
            if let Some(index) = file {
                window.invoke_subtitle_layer_retry_requested(index as i32);
            }
        }
    });
    let (weak, own) = (window.as_weak(), interface.clone());
    window.on_sound_outputs_refresh_requested(move || {
        if let Some(window) = weak.upgrade() {
            own.show_outputs(&window);
        }
    });
    let (weak, own) = (window.as_weak(), interface.clone());
    window.on_sound_output_requested(move |index| {
        let choice = usize::try_from(index - 1)
            .ok()
            .and_then(|index| own.outputs.borrow().get(index).cloned());
        choose_output(choice.as_ref().map(|(id, _)| id.clone()));
        own.look.borrow_mut().sound_output = choice;
        save(&own);
        if let Some(window) = weak.upgrade() {
            own.show_outputs(&window);
        }
    });
    let weak = window.as_weak();
    window.on_settings_reset_requested(move |page| {
        if let Some(window) = weak.upgrade() {
            reset(&window, page);
        }
    });
    let weak = window.as_weak();
    window.on_fullscreen_requested(move |on| {
        if let Some(window) = weak.upgrade() {
            window.window().set_fullscreen(on);
            window.set_fullscreen(on);
            window.invoke_wake();
        }
    });
    // What the title bar of Windows does, for the bar of our own.
    macro_rules! native {
        ($on:ident, |$native:ident $(, $value:ident)*| $do:expr) => {
            let weak = window.as_weak();
            window.$on(move |$($value),*| {
                if let Some(window) = weak.upgrade() {
                    window.window().with_winit_window(|$native| $do);
                }
            });
        };
    }
    native!(on_minimize_requested, |native| native.set_minimized(true));
    native!(on_window_drag_requested, |native| native.drag_window());
    native!(on_window_menu_requested, |native, x, y| native
        .show_window_menu(
            slint::winit_030::winit::dpi::LogicalPosition::new(x, y)
        ));
    for (dialog, files) in [
        (Dialog::Open, "video"),
        (Dialog::Playlist, "video"),
        (Dialog::Folder, "folder"),
        (Dialog::Subtitle, "subtitle"),
        (Dialog::CacheFolder, "folder"),
    ] {
        let weak = window.as_weak();
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ask = move || {
            if busy.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
            let (weak, busy) = (weak.clone(), busy.clone());
            std::thread::spawn(move || {
                let chosen = ask_for_files(files, !matches!(dialog, Dialog::Subtitle));
                busy.store(false, std::sync::atomic::Ordering::Release);
                let _ = weak.upgrade_in_event_loop(move |window| match dialog {
                    Dialog::Playlist => window.invoke_files_given(names(&chosen), true, false),
                    Dialog::Folder => window.invoke_files_dropped(names(&chosen), true),
                    Dialog::CacheFolder if chosen.is_empty() => {}
                    Dialog::CacheFolder => {
                        window.set_cache_migration_destination(chosen[0].as_str().into());
                    }
                    _ => window.invoke_files_given(names(&chosen), false, false),
                });
            });
        };
        match dialog {
            Dialog::Open => window.on_open_dialog_requested(ask),
            Dialog::Playlist => window.on_playlist_dialog_requested(ask),
            Dialog::Folder => window.on_playlist_folder_requested(ask),
            Dialog::Subtitle => window.on_subtitle_dialog_requested(ask),
            Dialog::CacheFolder => window.on_cache_folder_dialog_requested(ask),
        }
    }
    interface
}
#[derive(Clone, Copy)]
enum Dialog {
    Open,
    Playlist,
    Folder,
    Subtitle,
    CacheFolder,
}
/// One page of the settings as it was at first.
fn reset(window: &PlayerWindow, page: i32) {
    let usual = Look::default();
    let jumps = TransportPreferences::default();
    match page {
        0 => {
            window.set_controls_hide(usual.controls_hide);
            window.set_controls_hide_after(usual.controls_hide_after);
            window.set_escape_leaves(usual.escape);
            window.set_reduced_motion(usual.reduced_motion);
            window.set_transparency(usual.transparency);
            window.set_theme_index(usual.theme as i32);
            window.set_picture_index(usual.picture as i32);
            window.set_one_bar(usual.one_bar);
            window.invoke_mark_choices_reset_requested();
            window.invoke_interface_changed();
            window.invoke_window_preferences_reset_requested();
            window.invoke_transport_set_requested(
                window.get_seek_step_input(),
                window.get_seek_large_input(),
                jumps.autoplay_next,
            );
        }
        1 => {
            window.invoke_sound_output_requested(0);
            window.invoke_audio_defaults_reset_requested();
            window.invoke_processing_reset_requested();
        }
        2 => {
            window.set_all_subtitles_box_color(shown_color([0, 0, 0, 255]));
            window.set_all_subtitles_box_cover(100.0);
            show_subtitles(window, None);
            window.set_subtitle_alphabet(usual.alphabet as i32);
            window.invoke_interface_changed();
            window.invoke_subtitle_processing_reset_requested();
            window.invoke_subtitle_start_requested(true, track_names::language_index("en"), 0);
        }
        3 => {
            window.invoke_transport_set_requested(
                jumps.seek_step_seconds.to_string().into(),
                jumps.seek_step_with_shift_seconds.to_string().into(),
                window.get_autoplay_next(),
            );
            window.invoke_increment_reset_requested();
            window.invoke_shortcut_reset_all_requested();
        }
        4 => window.invoke_thumbnail_preferences_reset_requested(),
        5 => {
            window.set_cache_tidy(usual.tidy);
            window.set_cache_age(usual.age as i32);
            window.invoke_interface_changed();
            let size = CacheCapacitySettings::default().owned_bytes;
            window.invoke_cache_size_requested(gigabytes(size));
        }
        _ => {}
    }
}
fn speak(window: &PlayerWindow) {
    words::tell(window);
    super::shortcut_frontend::name_actions(window);
    super::track_names::offer_languages(window);
}

/// What a thread will tell, whether it is for the list only, and the film that was open.
type Walk = (std::sync::mpsc::Receiver<Found>, bool, slint::SharedString);
type Walked = (Found, bool, slint::SharedString);
// ponytail: the saved list may have 2 MiB, and a path is in it twice. Rows that are there already
// are not counted; the list says so itself when it cannot be saved.
const LIST_BYTES: usize = 640 * 1024;

/// Changes the rows where they are. New ones would take the keyboard away from
/// the button that was just pressed. `ends` hears how many are left before any go.
pub(in crate::app) fn show_rows<T: Clone + PartialEq + 'static>(
    shown: slint::ModelRc<T>,
    rows: Vec<T>,
    ends: impl FnOnce(i32),
) -> slint::ModelRc<T> {
    use slint::Model as _;
    let Some(model) = shown.as_any().downcast_ref::<slint::VecModel<T>>() else {
        return Rc::new(slint::VecModel::from(rows)).into();
    };
    if model.row_count() > rows.len() {
        ends(rows.len() as i32);
    }
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, row) in rows.into_iter().enumerate() {
        match model.row_data(index) {
            None => model.push(row),
            Some(old) if old != row => model.set_row_data(index, row),
            Some(_) => {}
        }
    }
    shown
}

/// What the window sent, or nothing if it is no number.
pub(in crate::app) fn transport(small: &str, large: &str, autoplay_next: bool) -> Intent {
    let seconds = |text: &str| text.trim().parse::<f64>().ok();
    match seconds(small).zip(seconds(large)) {
        Some((small, large)) => Intent::TransportPreferences(TransportPreferences {
            seek_step_seconds: small,
            seek_step_with_shift_seconds: large,
            autoplay_next,
        }),
        None => Intent::InputError(key::MESSAGES_STEPS_JUMPS_MUST_BE_NUMBERS),
    }
}
const GIB: u64 = 1024 * 1024 * 1024;

/// The settings are open. Some of what they show is only made for them.
pub(in crate::app) fn settings_seen(window: &PlayerWindow) -> bool {
    window.get_settings_apart() || window.get_shortcut_panel_open()
}
/// Where a film goes on, for the strip that offers to start it again. The
/// first five seconds do not count. The engine itself starts again after the end.
pub(super) fn continued_at(duration: Option<Duration>, at: Duration) -> f32 {
    match duration {
        Some(duration) if at >= Duration::from_secs(5) && at < duration => at.as_secs_f32(),
        _ => 0.0,
    }
}
/// `shown` is the setting that the fields show, so that typing is not overwritten.
pub(in crate::app) fn display(
    window: &PlayerWindow,
    state: &State,
    blur: bool,
    shown: &Cell<Option<TransportPreferences>>,
) {
    window.set_glass(blur);
    let timeline = state.snapshot.as_ref().and_then(|s| s.timeline.as_ref());
    let duration = timeline.and_then(|t| t.duration).unwrap_or_default();
    let transport = state.transport_preferences;
    window.set_transport_enabled(transport.is_some());
    if let Some(now) = transport.filter(|_| shown.replace(transport) != transport) {
        window.set_seek_step_input(now.seek_step_seconds.to_string().into());
        window.set_seek_large_input(now.seek_step_with_shift_seconds.to_string().into());
        window.set_autoplay_next(now.autoplay_next);
    }
    window.set_duration_seconds(duration.as_secs_f32());
    let failed = (state.snapshot.as_ref()).is_some_and(|s| s.phase == LivePhase::Failed);
    let stopped = state.film_stopped();
    let notice = if state.shutdown {
        String::new()
    } else if failed || stopped.is_some() || state.error.is_some() || state.load_error.is_some() {
        state.status()
    } else {
        let rows = state.playlist.as_ref().map(|p| p.playlist().entries());
        // A file that cannot be read says so in its own row of the list.
        let in_its_row = |error: &String| {
            rows.unwrap_or_default().iter().any(|row| {
                matches!(row.readiness(), player_state::playlist::Readiness::Failed(why) if why == error)
            })
        };
        let error = state.playlist_error.clone();
        error.filter(|e| !in_its_row(e)).unwrap_or_default()
    };
    // The words of the engine stay on the Details page.
    window.set_trouble(match stopped.filter(|_| !state.shutdown) {
        None => 0,
        Some(Stopped::FileGone) => 1,
        Some(Stopped::DriveGone) => 2,
        Some(Stopped::Unreadable) if timeline.is_none() => 3,
        Some(Stopped::Unreadable) => 4,
    });
    let storage = state.storage.as_ref().filter(|_| !state.shutdown);
    window.set_cannot_save(storage.is_some_and(|worker| worker.cannot_save()));
    window.set_notice(words::cut(&notice, 300).into());
}

mod look;
pub(in crate::app) use look::*;

mod mark_choices;
pub(crate) use mark_choices::MarkChoices;
pub(in crate::app) use mark_choices::paint;

mod place;
pub(in crate::app) use place::*;

mod files;
pub(in crate::app) use files::*;

mod storage;
pub(in crate::app) use storage::*;
