//! Windows 11 shows its menu for placing a window over whatever the window calls its maximise
//! button. This says so for a button that the player draws itself. Windows then keeps the mouse
//! from the window there, so what the mouse does is told to the player instead.

use raw_window_handle::HasWindowHandle;
use std::{cell::Cell, rc::Rc};

/// Pixels of the window's inside; right and bottom lie just outside.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// What the mouse does with the button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mouse {
    Away,
    Over,
    Down,
    Clicked,
}

struct State {
    area: Cell<Option<Area>>,
    mouse: Cell<Mouse>,
    attached: Cell<bool>,
    told: Box<dyn Fn(Mouse)>,
}
impl State {
    fn tell(&self, mouse: Mouse) {
        // After a click the mouse is still over the button.
        let rests = if mouse == Mouse::Clicked {
            Mouse::Over
        } else {
            mouse
        };
        if self.mouse.replace(rests) != mouse {
            (self.told)(mouse);
        }
    }
    fn holds(&self, x: i32, y: i32) -> bool {
        self.area.get().is_some_and(|area| {
            (area.left..area.right).contains(&x) && (area.top..area.bottom).contains(&y)
        })
    }
}

/// The button. It is inert until it has a window and a place, and again once dropped.
pub struct SnapButton(Rc<State>);

impl SnapButton {
    /// `told` runs while Windows waits for an answer: it should only pass the news on.
    pub fn new(told: impl Fn(Mouse) + 'static) -> Self {
        Self(Rc::new(State {
            area: Cell::new(None),
            mouse: Cell::new(Mouse::Away),
            attached: Cell::new(false),
            told: Box::new(told),
        }))
    }
    /// Can be called again and again; a new window is noticed after the old one is gone.
    /// False without Windows, or if Windows refuses: the button is then an ordinary one.
    pub fn attach(&self, window: &impl HasWindowHandle) -> bool {
        self.0.attached.get() || native::attach(&self.0, window)
    }
    /// Where the button is, or None while it cannot be seen.
    pub fn place(&self, area: Option<Area>) {
        self.0.area.set(area);
        if area.is_none() {
            self.0.tell(Mouse::Away);
        }
    }
}
impl Drop for SnapButton {
    fn drop(&mut self) {
        self.0.area.set(None);
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod native {
    use super::{Mouse, State};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::rc::Rc;
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{ClientToScreen, ScreenToClient},
        UI::{
            Input::KeyboardAndMouse::{TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                HTMAXBUTTON, TITLEBARINFOEX, WM_GETTITLEBARINFOEX, WM_MOUSEMOVE, WM_NCDESTROY,
                WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
                WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
            },
        },
    };

    /// Which of the buttons in TITLEBARINFOEX is the one to maximise.
    const MAXIMIZE: usize = 3;

    pub fn attach(state: &Rc<State>, window: &impl HasWindowHandle) -> bool {
        let Ok(handle) = window.window_handle() else {
            return false;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return false;
        };
        let data = Rc::into_raw(state.clone());
        // SAFETY: the handle is borrowed from a living window. Windows refuses a window of
        // another thread, so `answer` runs on this one, where the Rc belongs. The count that
        // `data` stands for is given back when the window is destroyed, or here on a refusal.
        let attached = unsafe {
            SetWindowSubclass(
                handle.hwnd.get() as HWND,
                Some(answer),
                data as usize,
                data as usize,
            ) != 0
        };
        if !attached {
            // SAFETY: from `into_raw` above, and Windows did not keep it.
            drop(unsafe { Rc::from_raw(data) });
        }
        state.attached.set(attached);
        attached
    }

    unsafe extern "system" fn answer(
        window: HWND,
        message: u32,
        what: WPARAM,
        point: LPARAM,
        id: usize,
        data: usize,
    ) -> LRESULT {
        let data = data as *const State;
        // SAFETY: `data` is the Rc of `attach`, alive until WM_NCDESTROY, which comes last.
        // Counted once more here, as the window can be destroyed while a message is handled.
        let state = unsafe {
            Rc::increment_strong_count(data);
            Rc::from_raw(data)
        };
        let on_button = what == HTMAXBUTTON as WPARAM;
        match message {
            WM_NCHITTEST => {
                let mut at = POINT {
                    x: (point as i16).into(),
                    y: ((point >> 16) as i16).into(),
                };
                // SAFETY: the window of this message and a point of our own.
                if unsafe { ScreenToClient(window, &mut at) } != 0 && state.holds(at.x, at.y) {
                    return HTMAXBUTTON as LRESULT;
                }
            }
            // Asked once before the menu opens, which then appears below the button. Without an
            // answer it opens at the mouse and takes the click that was meant for the button.
            WM_GETTITLEBARINFOEX => {
                let mut corner = POINT { x: 0, y: 0 };
                // SAFETY: the window of this message and a point of our own.
                let known = unsafe { ClientToScreen(window, &mut corner) } != 0;
                // SAFETY: the message as it came; Windows fills in the rest of the answer.
                let result = unsafe { DefSubclassProc(window, message, what, point) };
                if let (Some(area), true) = (state.area.get(), known && point != 0) {
                    // SAFETY: Windows passes room for a TITLEBARINFOEX with this message, and
                    // has just written to all of it. Only this call uses it meanwhile.
                    unsafe {
                        (*(point as *mut TITLEBARINFOEX)).rgrect[MAXIMIZE] = RECT {
                            left: corner.x + area.left,
                            top: corner.y + area.top,
                            right: corner.x + area.right,
                            bottom: corner.y + area.bottom,
                        };
                    }
                }
                return result;
            }
            WM_NCMOUSEMOVE if on_button => {
                if state.mouse.get() == Mouse::Away {
                    let mut leave = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE | TME_NONCLIENT,
                        hwndTrack: window,
                        dwHoverTime: 0,
                    };
                    // SAFETY: a complete structure of our own. If refused, WM_MOUSEMOVE tells.
                    unsafe { TrackMouseEvent(&mut leave) };
                    state.tell(Mouse::Over);
                }
            }
            // Not passed on: Windows would wait for the release itself and draw its old button.
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if on_button => {
                state.tell(Mouse::Down);
                return 0;
            }
            WM_NCLBUTTONUP if on_button => {
                if state.mouse.get() == Mouse::Down {
                    state.tell(Mouse::Clicked);
                }
                return 0;
            }
            WM_NCMOUSEMOVE | WM_NCMOUSELEAVE | WM_MOUSEMOVE => state.tell(Mouse::Away),
            WM_NCDESTROY => {
                state.attached.set(false);
                // SAFETY: this window's own entry; its count is given back exactly once, because
                // no message comes after this one. `state` still holds another.
                unsafe {
                    RemoveWindowSubclass(window, Some(answer), id);
                    Rc::decrement_strong_count(data);
                }
            }
            _ => {}
        }
        // SAFETY: the message as it came, from inside the handler that got it.
        unsafe { DefSubclassProc(window, message, what, point) }
    }
}
#[cfg(not(windows))]
mod native {
    pub fn attach(_: &std::rc::Rc<super::State>, _: &impl super::HasWindowHandle) -> bool {
        false
    }
}
