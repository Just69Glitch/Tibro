#![forbid(unsafe_code)]
//! Keeps Windows from switching the screen off in the middle of a film.

/// Asks for it while told so, and takes it back at the end. Without an answer from Windows the
/// film plays on, and the screen follows the user's settings.
#[derive(Default)]
pub(crate) struct Awake {
    #[cfg(windows)]
    request: Option<windows::System::Display::DisplayRequest>,
    wanted: bool,
}

impl Awake {
    pub(crate) fn set(&mut self, wanted: bool) {
        if wanted == self.wanted {
            return;
        }
        self.wanted = wanted;
        #[cfg(windows)]
        if wanted {
            self.request = windows::System::Display::DisplayRequest::new()
                .ok()
                .filter(|request| request.RequestActive().is_ok());
        } else if let Some(request) = self.request.take() {
            let _ = request.RequestRelease();
        }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.set(false);
    }
}
