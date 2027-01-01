//! Portable global window behavior preferences.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPreferences {
    pub pause_when_minimized: bool,
}

impl Default for WindowPreferences {
    fn default() -> Self {
        Self {
            pause_when_minimized: true,
        }
    }
}
