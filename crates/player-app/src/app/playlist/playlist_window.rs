//! The playlist in its own window. It shows what the player's window has and gives every
//! command to it, so there is one list and one way to change it.
use super::interface::{Interface, Place, names, screens};
use super::*;
use crate::PlaylistWindow;
use crate::words::{key, with};
use player_core::shortcuts::ShortcutContext;
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::{
        event::{ElementState, MouseButton, WindowEvent},
        window::{Window as Native, WindowAttributes},
    },
};

/// In logical pixels.
const SIZE: (f64, f64) = (420.0, 640.0);
const DOCK_WIDTH: f64 = 384.0;
const DOCK_PART: f64 = 0.92;

thread_local! {
    static OWNER: Cell<Option<isize>> = const { Cell::new(None) };
}
/// Every window after the player's own belongs to it: it stays above it and is minimized with it.
pub(crate) fn attributes(attributes: WindowAttributes) -> WindowAttributes {
    #[cfg(windows)]
    let attributes = {
        use slint::winit_030::winit::platform::windows::{
            CornerPreference, WindowAttributesExtWindows,
        };
        match OWNER.get() {
            Some(owner) => attributes
                .with_undecorated_shadow(true)
                .with_owner_window(owner),
            // For the player with a bar of its own. Round corners bring a shadow too. The other
            // way to get one leaves a line of Windows' own frame at the top, and then Windows
            // does not show its menu over our maximise button.
            None => attributes.with_corner_preference(CornerPreference::Round),
        }
    };
    attributes
}
/// Called before such a window is made.
pub(in crate::app) fn owned_by(player: &PlayerWindow) {
    OWNER.set(player.window().with_winit_window(handle).flatten());
}
#[cfg(windows)]
fn handle(native: &Native) -> Option<isize> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match native.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}
#[cfg(not(windows))]
fn handle(_: &Native) -> Option<isize> {
    None
}

/// Left, top, width and height in pixels.
type Area = (f64, f64, f64, f64);
/// Whether the list docks when it is let go: the pointer is over that part of the player, or half
/// of the list is, wherever the hand holds it.
fn docks(pointer: (f64, f64), list: Area, player: Area, scale: f64) -> bool {
    let width = (DOCK_WIDTH * scale).min(player.2 * DOCK_PART);
    let zone = (player.0 + player.2 - width, player.1, width, player.3);
    let pointed = (zone.0..=zone.0 + zone.2).contains(&pointer.0)
        && (zone.1..=zone.1 + zone.3).contains(&pointer.1);
    let shared = |a: f64, a_long: f64, b: f64, b_long: f64| {
        ((a + a_long).min(b + b_long) - a.max(b)).max(0.0)
    };
    let covered = shared(zone.0, zone.2, list.0, list.2) * shared(zone.1, zone.3, list.1, list.3);
    pointed || covered > 0.5 * (zone.2 * zone.3).min(list.2 * list.3)
}

/// Also when it was minimized.
pub(in crate::app) fn to_front(window: &slint::Window) {
    window.with_winit_window(|native| {
        native.set_minimized(false);
        native.focus_window();
    });
}
/// The shortcuts of the player.
pub(in crate::app) type Keys = Rc<dyn Fn(&WindowEvent, ShortcutContext) -> EventResult>;

/// While Windows moves a window, nothing turns the event loop unless a film plays: no timer runs
/// and nothing is drawn. This turns it until it is dropped.
struct Awake(#[expect(dead_code, reason = "only its end counts")] Arc<()>);
impl Awake {
    fn new() -> Self {
        let held = Arc::new(());
        let still = Arc::downgrade(&held);
        std::thread::spawn(move || {
            while still.strong_count() > 0 && slint::invoke_from_event_loop(|| {}).is_ok() {
                std::thread::sleep(Duration::from_millis(12));
            }
        });
        Self(held)
    }
}

pub(in crate::app) struct Apart {
    keys: Keys,
    player: slint::Weak<PlayerWindow>,
    interface: Rc<Interface>,
    window: RefCell<Option<PlaylistWindow>>,
    shown: Cell<bool>,
    /// Where the title was taken, in logical pixels, and whether the window moved since then.
    grip: Cell<Option<((f64, f64), bool)>>,
    awake: Cell<Option<Awake>>,
    /// Where it was before it was dragged.
    before: Cell<Option<Place>>,
    files: RefCell<Vec<String>>,
    /// The mouse went from the player to this window with its button down.
    taken_mouse: Rc<Cell<bool>>,
}
impl Apart {
    pub fn install(
        player: &PlayerWindow,
        state: &Rc<RefCell<State>>,
        interface: Rc<Interface>,
        keys: Keys,
        taken_mouse: Rc<Cell<bool>>,
    ) -> Rc<Self> {
        let apart = Rc::new(Self {
            keys,
            player: player.as_weak(),
            interface,
            window: RefCell::default(),
            shown: Cell::default(),
            grip: Cell::default(),
            awake: Cell::default(),
            before: Cell::default(),
            files: RefCell::default(),
            taken_mouse,
        });
        let state_of_start = state.clone();
        let (own, state) = (apart.clone(), state.clone());
        player.on_playlist_apart_requested(move |on| {
            let Some(player) = own.player.upgrade() else {
                return;
            };
            if state.borrow().shutdown {
                return;
            }
            if on && let Err(error) = own.show(&player) {
                state.borrow_mut().error =
                    Some(with(key::MESSAGES_WINDOW_PLAYLIST_WINDOW, &[&error]));
                return;
            }
            if !on {
                own.hide();
            }
            own.interface.look.borrow_mut().playlist_apart = on;
            playlist_frontend::set_apart(&player, &mut state.borrow_mut(), on);
        });
        state_of_start.borrow_mut().playlist_view.apart =
            apart.interface.look.borrow().playlist_apart;
        let own = apart.clone();
        player.on_playlist_pulled(move |x, y, grip_x, grip_y| {
            // Not from inside an event of the window that loses the mouse.
            let own = own.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                own.tear_off((x, y), (grip_x.into(), grip_y.into()));
            });
        });
        let own = Rc::downgrade(&apart);
        player.on_playlist_rows_ending(move |left| {
            if let Some(own) = own.upgrade()
                && let Some(window) = own.window.borrow().as_ref()
            {
                window.invoke_rows_end(left);
            }
        });
        apart
    }
    /// Called again and again, while nothing holds the player's state.
    pub fn follow(self: &Rc<Self>, player: &PlayerWindow, closing: bool) {
        // Open and apart are two things: closed, it opens again as the window that it was.
        let wanted = !closing && player.get_playlist_apart();
        if wanted != self.shown.get() {
            if !wanted {
                self.hide();
            } else if self.show(player).is_err() {
                dock(&self.player);
            }
        }
        let files = std::mem::take(&mut *self.files.borrow_mut());
        if !files.is_empty() {
            player.invoke_files_dropped(names(&files), true);
        }
        let window = self.window.borrow();
        if let Some(window) = window.as_ref().filter(|_| self.shown.get()) {
            mirror(player, window);
            let place = window.window().with_winit_window(Place::of).flatten();
            if place.is_some() {
                self.interface.look.borrow_mut().playlist = place;
            }
        }
    }
    /// The title of the panel was pulled away: the window is there at once, under the mouse, and
    /// Windows goes on moving it.
    fn tear_off(self: &Rc<Self>, at: (f32, f32), grip: (f64, f64)) {
        let Some(player) = self.player.upgrade() else {
            return;
        };
        let kept = self.interface.look.borrow().playlist;
        let place = player.window().with_winit_window(|native| {
            let place = kept.or_else(|| beside(native))?;
            let (corner, scale) = (native.inner_position().ok()?, native.scale_factor());
            Some(Place {
                x: corner.x + (f64::from(at.0) * scale) as i32,
                y: corner.y + (f64::from(at.1) * scale) as i32,
                ..place
            })
        });
        let Some(place) = place.flatten() else {
            return;
        };
        // Its title may be shorter than the one of the panel.
        let grip = (grip.0.min(place.width - 100.0), grip.1.min(36.0));
        self.interface.look.borrow_mut().playlist = Some(place);
        player.invoke_playlist_apart_requested(true);
        self.hand_over(at, grip, kept, 40);
    }
    /// The first time, Windows makes the window only a moment after it was asked for.
    fn hand_over(
        self: &Rc<Self>,
        at: (f32, f32),
        grip: (f64, f64),
        kept: Option<Place>,
        tries: u32,
    ) {
        let Some(player) = self.player.upgrade() else {
            return;
        };
        // Let go already: the window stays where it is.
        if !player.get_playlist_pulling() || !self.shown.get() || tries == 0 {
            return;
        }
        let there = (self.window.borrow().as_ref()).is_some_and(|window| {
            let moving = window.window().with_winit_window(|native| {
                self.take_hold(grip, kept);
                native.drag_window()
            });
            moving.is_some()
        });
        if !there {
            let own = self.clone();
            slint::Timer::single_shot(Duration::from_millis(5), move || {
                own.hand_over(at, grip, kept, tries - 1);
            });
            return;
        }
        // The button is let go over the other window, so this one never hears of it.
        self.taken_mouse.set(true);
        let position = slint::LogicalPosition::new(at.0, at.1);
        let button = slint::platform::PointerEventButton::Left;
        for event in [
            slint::platform::WindowEvent::PointerReleased { position, button },
            slint::platform::WindowEvent::PointerExited,
        ] {
            let _ = player.window().dispatch_event_with_result(event);
        }
    }
    fn hide(&self) {
        self.shown.set(false);
        self.finish_drag();
        if let Some(window) = self.window.borrow().as_ref() {
            // The detached component is reused. Do not tick its badges while docked.
            window.set_playback(crate::PlaylistPlayback::Idle);
            window.set_preparing(Default::default());
            let _ = window.hide();
        }
    }
    fn show(self: &Rc<Self>, player: &PlayerWindow) -> Result<(), slint::PlatformError> {
        if self.window.borrow().is_none() {
            owned_by(player);
            *self.window.borrow_mut() = Some(self.create(player)?);
        }
        let window = self.window.borrow();
        let window = window.as_ref().expect("created above");
        if self.shown.replace(true) {
            to_front(window.window());
            return Ok(());
        }
        mirror(player, window);
        let kept = self.interface.look.borrow().playlist;
        let place = player.window().with_winit_window(|native| {
            let place = kept.or_else(|| beside(native))?;
            Some(place.brought_back(&screens(native)).unwrap_or(place))
        });
        if let Some(place) = place.flatten() {
            place.put(window.window());
        }
        window.show().inspect_err(|_| self.shown.set(false))?;
        window
            .window()
            .with_winit_window(|native| native.set_minimized(false));
        Ok(())
    }
    fn create(
        self: &Rc<Self>,
        player: &PlayerWindow,
    ) -> Result<PlaylistWindow, slint::PlatformError> {
        let window = PlaylistWindow::new()?;
        interface::dress(&window);
        connect(&window, player);
        let own = player.as_weak();
        window.on_dock(move || {
            dock(&own);
            // Return focus after Windows finishes hiding the detached window.
            let own = own.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(player) = own.upgrade()
                    && player.get_playlist_panel_open()
                    && player.window().is_visible()
                {
                    to_front(player.window());
                    // Once the panel has entered the viewport, its controls have
                    // accessible nodes. Never take focus back from a different app.
                    let delay = player.get_dock_slide().saturating_add(16);
                    let own = player.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(delay as u64), move || {
                        if let Some(player) = own.upgrade()
                            && player.get_playlist_panel_open()
                            && player.window().with_winit_window(|w| w.has_focus()) == Some(true)
                        {
                            player.invoke_focus_docked_playlist();
                        }
                    });
                }
            });
        });
        let own = player.as_weak();
        let close = move || {
            if let Some(player) = own.upgrade() {
                player.invoke_playlist_panel_requested(false);
            }
        };
        window.on_dismiss(close.clone());
        window.window().on_close_requested(move || {
            close();
            slint::CloseRequestResponse::KeepWindowShown
        });
        let own = Rc::downgrade(self);
        window.on_drag(move |x, y| {
            if let Some(own) = own.upgrade()
                && let Some(window) = own.window.borrow().as_ref()
            {
                let place = own.interface.look.borrow().playlist;
                own.take_hold((x.into(), y.into()), place);
                window
                    .window()
                    .with_winit_window(|native| native.drag_window());
            }
        });
        let own = Rc::downgrade(self);
        window.window().on_winit_window_event(move |_, event| {
            let Some(own) = own.upgrade() else {
                return EventResult::Propagate;
            };
            own.observe(event);
            let film = (own.window.borrow().as_ref()).is_some_and(|w| w.get_player_keys());
            let context = if film {
                ShortcutContext::Player
            } else {
                ShortcutContext::Widget
            };
            (own.keys)(event, context)
        });
        Ok(window)
    }
    fn observe(&self, event: &WindowEvent) {
        let over = |over| {
            if let Some(window) = self.window.borrow().as_ref() {
                window.set_file_over(over);
            }
        };
        match event {
            WindowEvent::HoveredFile(_) => over(true),
            WindowEvent::HoveredFileCancelled => over(false),
            WindowEvent::DroppedFile(path) => {
                over(false);
                if let Some(path) = path.to_str() {
                    self.files.borrow_mut().push(path.to_owned());
                }
            }
            WindowEvent::Moved(at) => {
                if let Some((grip, _)) = self.grip.get() {
                    self.grip.set(Some((grip, true)));
                    let over = self.over_dock(grip, (at.x.into(), at.y.into()));
                    if let Some(player) = self.player.upgrade() {
                        player.set_playlist_dock_hint(true);
                        player.set_playlist_dock_preview(over);
                    }
                    if let Some(window) = self.window.borrow().as_ref() {
                        window.set_docks(over);
                    }
                }
            }
            // Winit sends this when Windows has finished moving the window.
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if self.finish_drag() {
                    let (player, interface) = (self.player.clone(), self.interface.clone());
                    let before = self.before.get();
                    // Not from inside an event of the window that goes.
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        dock(&player);
                        // Not over the player the next time.
                        interface.look.borrow_mut().playlist = before;
                    });
                }
            }
            // A click that never became a move. While it moves only letting go counts.
            WindowEvent::Focused(false) if matches!(self.grip.get(), Some((_, false))) => {
                self.finish_drag();
            }
            _ => {}
        }
    }
    fn take_hold(&self, grip: (f64, f64), before: Option<Place>) {
        self.grip.set(Some((grip, false)));
        self.before.set(before);
        self.awake.set(Some(Awake::new()));
    }
    /// Whether the window was left where it docks.
    fn finish_drag(&self) -> bool {
        self.awake.set(None);
        let moved = matches!(self.grip.take(), Some((_, true)));
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_docks(false);
        }
        self.player.upgrade().is_some_and(|player| {
            let docks = moved && player.get_playlist_dock_preview();
            player.set_playlist_dock_preview(false);
            player.set_playlist_dock_hint(false);
            docks
        })
    }
    fn over_dock(&self, grip: (f64, f64), at: (f64, f64)) -> bool {
        let (scale, size) = (self.window.borrow().as_ref())
            .map(|window| (window.window().scale_factor(), window.window().size()))
            .unwrap_or_default();
        let scale = f64::from(scale);
        let pointer = (at.0 + grip.0 * scale, at.1 + grip.1 * scale);
        let list = (at.0, at.1, size.width.into(), size.height.into());
        let over = self.player.upgrade().and_then(|player| {
            player.window().with_winit_window(|native| {
                let (at, size) = (native.outer_position().ok()?, native.outer_size());
                let player = (
                    at.x.into(),
                    at.y.into(),
                    size.width.into(),
                    size.height.into(),
                );
                Some(docks(pointer, list, player, native.scale_factor()))
            })
        });
        over.flatten() == Some(true)
    }
}
fn dock(player: &slint::Weak<PlayerWindow>) {
    if let Some(player) = player.upgrade() {
        player.invoke_playlist_apart_requested(false);
    }
}
/// The first time it opens where the panel was.
fn beside(player: &Native) -> Option<Place> {
    let (at, size, scale) = (
        player.outer_position().ok()?,
        player.outer_size(),
        player.scale_factor(),
    );
    Some(Place {
        x: at.x + size.width as i32 - ((SIZE.0 + 16.0) * scale) as i32,
        y: at.y + (72.0 * scale) as i32,
        width: SIZE.0,
        height: SIZE.1.min(f64::from(size.height) / scale),
        maximized: false,
        fullscreen: false,
    })
}
/// Every command goes to the player.
fn connect(window: &PlaylistWindow, player: &PlayerWindow) {
    macro_rules! pass {
            ($($on:ident => $invoke:ident($($value:ident),*);)*) => {$(
                let own = player.as_weak();
                window.$on(move |$($value),*| {
                    if let Some(player) = own.upgrade() {
                        player.$invoke($($value),*);
                    }
                });
            )*};
        }
    pass! {
        on_add => invoke_playlist_dialog_requested();
        on_add_folder => invoke_playlist_folder_requested();
        on_sort => invoke_playlist_sort_requested(direction);
        on_clear => invoke_playlist_clear_requested();
        on_loop_toggled => invoke_playlist_loop_requested();
        on_select => invoke_playlist_select_requested(key);
        on_move => invoke_playlist_move_requested(key, step);
        on_remove => invoke_playlist_remove_requested(key);
        on_details => invoke_playlist_details_requested(key);
        on_page => invoke_playlist_window_requested(start);
    }
}
fn mirror(player: &PlayerWindow, window: &PlaylistWindow) {
    window.set_rows(player.get_playlist_rows());
    window.set_controls_enabled(player.get_playlist_controls_enabled());
    window.set_current(player.get_playlist_current_key());
    window.set_playback(player.get_playlist_playback());
    window.set_preparing(player.get_playlist_preparing());
    window.set_count(player.get_playlist_count());
    window.set_loops(player.get_playlist_loop());
    window.set_loop_keys(player.get_key_names().playlist_loop);
    window.set_first(player.get_playlist_start());
    window.set_reduced_motion(player.get_reduced_motion());
    window.set_light(player.get_light());
    crate::words::tell(window);
}
