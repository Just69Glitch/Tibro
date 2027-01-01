//! Where the window is, on which screen, and where it comes back.
use super::*;

/// Where the window was, in pixels of the screens. Maximised or in full screen it keeps the place
/// it goes back to. The size is without the scale of the screen: Windows makes the window at the
/// scale of the main screen first and enlarges it on another one, so pixels grew at every start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Place {
    pub x: i32,
    pub y: i32,
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
    pub fullscreen: bool,
}

impl Place {
    pub(super) fn read(value: &Value) -> Option<Self> {
        let at = |name: &str| i32::try_from(value[name].as_i64()?).ok();
        let long = |name: &str| {
            value[name]
                .as_f64()
                .filter(|length| (200.0..=32_000.0).contains(length))
        };
        Some(Self {
            x: at("x")?,
            y: at("y")?,
            width: long("width")?,
            height: long("height")?,
            maximized: value["maximized"] == true,
            fullscreen: value["fullscreen"] == true,
        })
    }
    pub(super) fn write(&self) -> Value {
        json!({
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
            "maximized": self.maximized,
            "fullscreen": self.fullscreen,
        })
    }
    /// A new place if the middle of the title bar is on no screen. A screen can be gone or have
    /// another size since then. The main screen comes first.
    pub fn brought_back(self, screens: &[Screen]) -> Option<Self> {
        let holds = |s: &Screen| {
            let x = f64::from(self.x) + self.width * s.scale / 2.0;
            let y = f64::from(self.y) + 15.0 * s.scale;
            (s.x..s.x + s.width).contains(&x) && (s.y..s.y + s.height).contains(&y)
        };
        let main = screens.first().filter(|_| !screens.iter().any(holds))?;
        // Some room for the title bar and the taskbar.
        let width = self.width.min(main.width / main.scale * 0.9);
        let height = self.height.min(main.height / main.scale * 0.8);
        Some(Self {
            x: (main.x + (main.width - width * main.scale) / 2.0) as i32,
            y: (main.y + (main.height - height * main.scale) / 2.0) as i32,
            width,
            height,
            ..self
        })
    }
    /// None while the window is as large as the screen, or not there.
    pub fn of(native: &slint::winit_030::winit::window::Window) -> Option<Self> {
        if native.is_maximized() || native.is_minimized() == Some(true) {
            return None;
        }
        let size = native.inner_size().to_logical::<f64>(native.scale_factor());
        native.outer_position().ok().map(|at| Self {
            x: at.x,
            y: at.y,
            width: size.width,
            height: size.height,
            maximized: false,
            fullscreen: false,
        })
    }
    /// Over the middle of another window, on the same screen.
    pub fn over(
        native: &slint::winit_030::winit::window::Window,
        size: (f64, f64),
    ) -> Option<Self> {
        let (at, whole) = (native.outer_position().ok()?, native.outer_size());
        let middle = (
            f64::from(at.x) + f64::from(whole.width) / 2.0,
            f64::from(at.y) + f64::from(whole.height) / 2.0,
        );
        Some(Self::within(
            &screen(&native.current_monitor()?),
            middle,
            size,
        ))
    }
    /// No larger than the screen, with some room for the taskbar.
    pub(super) fn within(screen: &Screen, middle: (f64, f64), size: (f64, f64)) -> Self {
        let width = size.0.min(screen.width / screen.scale * 0.9);
        let height = size.1.min(screen.height / screen.scale * 0.85);
        let along = |start: f64, room: f64, middle: f64, long: f64| {
            let last = start + room - long * screen.scale;
            (middle - long * screen.scale / 2.0).min(last).max(start) as i32
        };
        Self {
            x: along(screen.x, screen.width, middle.0, width),
            y: along(screen.y, screen.height * 0.92, middle.1, height),
            width,
            height,
            maximized: false,
            fullscreen: false,
        }
    }
    pub fn put(&self, window: &slint::Window) {
        window.set_size(slint::LogicalSize::new(
            self.width as f32,
            self.height as f32,
        ));
        window.set_position(slint::PhysicalPosition::new(self.x, self.y));
    }
}

/// The main one comes first.
pub(crate) fn screens(native: &slint::winit_030::winit::window::Window) -> Vec<Screen> {
    let main = native.primary_monitor();
    let others = native
        .available_monitors()
        .filter(|m| Some(m) != main.as_ref());
    (main.iter().cloned().chain(others))
        .map(|m| screen(&m))
        .collect()
}

pub(super) fn screen(m: &slint::winit_030::winit::monitor::MonitorHandle) -> Screen {
    Screen {
        x: m.position().x.into(),
        y: m.position().y.into(),
        width: m.size().width.into(),
        height: m.size().height.into(),
        scale: m.scale_factor(),
    }
}

/// In pixels.
pub(crate) struct Screen {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) width: f64,
    pub(super) height: f64,
    pub(super) scale: f64,
}
