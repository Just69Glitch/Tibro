#![forbid(unsafe_code)]
//! Native state is borrowed at the event boundary; Slint cache is not the oracle.
mod observation;
pub(crate) use observation::MinimizeMonitor;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};

pub(crate) fn install(
    window: &slint::Window,
    mut filter: impl FnMut(&slint::Window, &winit::event::WindowEvent) -> EventResult + 'static,
) -> MinimizeMonitor {
    let monitor = MinimizeMonitor::default();
    let observed = monitor.clone();
    window.on_winit_window_event(move |window, event| {
        if matches!(event, winit::event::WindowEvent::Resized(_)) {
            observed.observe_native(
                window
                    .with_winit_window(|native| native.is_minimized())
                    .flatten(),
            );
        }
        // Winit permits one filter. Keyboard admission must compose with the
        // native observation rather than replace its resize/minimize evidence.
        filter(window, event)
    });
    monitor
}

pub(crate) fn initialize_if_unknown(window: &slint::Window, monitor: &MinimizeMonitor) {
    // The backend may not create its native window until the event loop resumes.
    if monitor.known().is_none() {
        monitor.observe_native(
            window
                .with_winit_window(|native| native.is_minimized())
                .flatten(),
        );
    }
}
