//! The existing application event/tick clock gates P3 work on user inactivity.
use super::State;
use slint::winit_030::winit::event::{
    DeviceId, ElementState, Ime, MouseButton, TouchPhase, WindowEvent,
};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pointer {
    Mouse(DeviceId, MouseButton),
    Touch(DeviceId, u64),
}

pub(in crate::app) struct Inactivity {
    since: Instant,
    session: u64,
    held: Vec<Pointer>,
    overflowed: bool,
}
impl Default for Inactivity {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            session: 0,
            held: Vec::new(),
            overflowed: false,
        }
    }
}
impl Inactivity {
    pub(in crate::app) fn rebind(&mut self, session: u64) {
        self.session = session;
        self.since = Instant::now();
        // A source replacement cannot release a physical pointer still held.
    }
    fn hold(&mut self, pointer: Pointer, pressed: bool) {
        if !pressed {
            self.held.retain(|p| p != &pointer);
        } else if !self.held.contains(&pointer) {
            if self.held.len() < 32 {
                self.held.push(pointer);
            } else {
                // Conservatively suppress P3 until focus reset if native input
                // exceeds this fixed bookkeeping budget. Never grow a queue.
                self.overflowed = true;
            }
        }
    }
}

impl State {
    pub(super) fn refresh_processing_activity_scope(&mut self) {
        let session = self.delivery.accepted_key().session;
        if self.processing_settings.inactivity.session != session {
            self.processing_settings.inactivity.rebind(session);
        }
    }
    pub(in crate::app) fn note_processing_activity(&mut self) {
        if self.shutdown {
            return;
        }
        self.processing_settings
            .inactivity
            .rebind(self.delivery.accepted_key().session);
        self.cancel_idle_processing_for_input();
    }
    pub(in crate::app) fn observe_processing_native_event(&mut self, event: &WindowEvent) {
        if self.shutdown {
            return;
        }
        let activity = match event {
            WindowEvent::CursorMoved { .. } | WindowEvent::MouseWheel { .. } => true,
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => event.state == ElementState::Pressed,
            WindowEvent::Ime(Ime::Commit(_) | Ime::Preedit(_, _)) => true,
            WindowEvent::MouseInput {
                device_id,
                button,
                state,
                ..
            } => {
                self.processing_settings.inactivity.hold(
                    Pointer::Mouse(*device_id, *button),
                    *state == ElementState::Pressed,
                );
                true
            }
            WindowEvent::Touch(touch) => {
                let pointer = Pointer::Touch(touch.device_id, touch.id);
                match touch.phase {
                    TouchPhase::Started => self.processing_settings.inactivity.hold(pointer, true),
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        self.processing_settings.inactivity.hold(pointer, false);
                    }
                    TouchPhase::Moved => {}
                }
                true
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.processing_settings.inactivity.held.clear();
                    self.processing_settings.inactivity.overflowed = false;
                }
                true
            }
            _ => false,
        };
        if activity {
            // This occurs before shortcut admission and before the next native
            // poll, including inputs consumed by text/settings widgets.
            self.note_processing_activity();
        }
    }
    pub(super) fn processing_user_idle(&self) -> bool {
        let activity = &self.processing_settings.inactivity;
        !self.shutdown
            && activity.session == self.delivery.accepted_key().session
            && activity.held.is_empty()
            && !activity.overflowed
            && self
                .processing_settings
                .committed
                .as_ref()
                .is_some_and(|settings| activity.since.elapsed() >= settings.idle_interval())
    }
}
