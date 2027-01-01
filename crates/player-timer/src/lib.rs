//! Short waits that end on time. Windows ends them only about every 15 ms unless a program asks
//! for better, which costs power. So hold a [`FineTimer`] only while something is playing.

#[cfg(windows)]
#[allow(unsafe_code)]
mod native {
    // SAFETY: the signatures of timeapi.h (MMRESULT and UINT are u32). Both take a plain number,
    // may be called from any thread, and report a bad number instead of failing.
    #[link(name = "winmm")]
    unsafe extern "system" {
        pub safe fn timeBeginPeriod(milliseconds: u32) -> u32;
        pub safe fn timeEndPeriod(milliseconds: u32) -> u32;
    }
}
#[cfg(not(windows))]
#[allow(non_snake_case)]
mod native {
    pub fn timeBeginPeriod(_: u32) -> u32 {
        0
    }
    pub fn timeEndPeriod(_: u32) -> u32 {
        0
    }
}

const MILLISECONDS: u32 = 1;

/// Waits in this process end within about a millisecond while one of these is held.
#[derive(Debug)]
pub struct FineTimer(());

impl FineTimer {
    /// None if Windows refuses; waits then stay as they were.
    pub fn start() -> Option<Self> {
        (native::timeBeginPeriod(MILLISECONDS) == 0).then_some(Self(()))
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        native::timeEndPeriod(MILLISECONDS);
    }
}
