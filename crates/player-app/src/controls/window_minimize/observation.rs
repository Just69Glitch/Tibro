//! Bounded window observation only; no native handle or media control lives here.
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NativeWindowObservation {
    pub minimized: Option<bool>,
    pub minimize_cycle: bool,
}

#[derive(Default)]
struct Shared {
    minimized: Cell<Option<bool>>,
    last_known: Cell<Option<bool>>,
    minimize_cycle: Cell<bool>,
}

#[derive(Clone, Default)]
pub(crate) struct MinimizeMonitor(Rc<Shared>);

impl MinimizeMonitor {
    pub(crate) fn observe_native(&self, value: Option<bool>) {
        if let Some(known) = value {
            if known && self.0.last_known.get() != Some(true) {
                self.0.minimize_cycle.set(true);
            }
            self.0.last_known.set(Some(known));
        }
        self.0.minimized.set(value);
    }

    pub(crate) fn known(&self) -> Option<bool> {
        self.0.minimized.get()
    }

    pub(crate) fn take(&self) -> NativeWindowObservation {
        NativeWindowObservation {
            minimized: self.0.minimized.get(),
            minimize_cycle: self.0.minimize_cycle.replace(false),
        }
    }
}
