#![forbid(unsafe_code)]

use crate::presentation::PresentationKey;
use std::sync::{Arc, Mutex, Weak};

/// A nonblocking dispatcher accepts only a small wake ticket, never frame pixels.
pub type WakeDispatcher = Arc<dyn Fn(WakeTicket) -> Result<(), ()> + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct FrameWakeup(Arc<Mutex<Option<Arc<Registration>>>>);
struct Registration {
    follow_key: bool,
    dispatcher: WakeDispatcher,
    state: Mutex<WakeState>,
}
struct WakeState {
    key: PresentationKey,
    active: bool,
    next_ticket: u64,
    queued: Option<u64>,
}
/// UI-owned lifetime. Dropping it invalidates already queued callbacks.
pub struct WakeRegistration(Arc<Registration>);
pub struct WakeTicket {
    registration: Weak<Registration>,
    id: u64,
}
impl FrameWakeup {
    pub(crate) fn register(&self, session: u64, dispatcher: WakeDispatcher) -> WakeRegistration {
        self.install(
            PresentationKey {
                session,
                transition: 0,
            },
            false,
            dispatcher,
        )
    }
    pub(crate) fn register_keyed(
        &self,
        key: PresentationKey,
        dispatcher: WakeDispatcher,
    ) -> WakeRegistration {
        self.install(key, true, dispatcher)
    }
    fn install(
        &self,
        key: PresentationKey,
        follow_key: bool,
        dispatcher: WakeDispatcher,
    ) -> WakeRegistration {
        let registration = Arc::new(Registration {
            follow_key,
            dispatcher,
            state: Mutex::new(WakeState {
                key,
                active: true,
                next_ticket: 0,
                queued: None,
            }),
        });
        if let Some(previous) = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(registration.clone())
        {
            previous
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active = false;
        }
        WakeRegistration(registration)
    }
    /// Called under delivery's lock, never dispatches. Persistent tickets carry no key
    /// or pixels: retarget the existing wake, preserving the strict physical queue bound.
    pub(crate) fn advance(&self, previous: PresentationKey, new: PresentationKey) {
        let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(registration) = current.as_ref() else {
            return;
        };
        let mut state = registration.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.key != previous {
            return;
        }
        if registration.follow_key {
            state.key = new;
        } else {
            state.queued = None;
            state.active = false;
            drop(state);
            current.take();
        }
    }
    pub(crate) fn notify(&self, key: PresentationKey) {
        let registration = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(registration) = registration else {
            return;
        };
        let id = {
            let mut state = registration.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.active || state.key != key || state.queued.is_some() {
                return;
            }
            state.next_ticket = state.next_ticket.wrapping_add(1);
            let id = state.next_ticket;
            state.queued = Some(id);
            id
        };
        // Never hold a delivery/gate lock while invoking a caller's dispatcher.
        if (registration.dispatcher)(WakeTicket {
            registration: Arc::downgrade(&registration),
            id,
        })
        .is_err()
        {
            let mut state = registration.state.lock().unwrap_or_else(|e| e.into_inner());
            // A racing key advance/new post must retain its own ticket ownership.
            let retry = if state.queued == Some(id) {
                state.queued = None;
                (state.active && state.key != key).then_some(state.key)
            } else {
                None
            };
            drop(state);
            // A key advance while dispatch was in flight could only coalesce into this
            // failed post. Retry that newer key once; unchanged idle failures never spin.
            if let Some(key) = retry {
                self.notify(key);
            }
        }
    }
}
impl Drop for WakeRegistration {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active = false;
    }
}
impl WakeTicket {
    /// Clear wake ownership BEFORE consuming the latest slots. One further callback may
    /// queue while this handler executes; idle handlers never rearm themselves.
    pub fn begin(self) -> bool {
        let Some(registration) = self.registration.upgrade() else {
            return false;
        };
        let mut state = registration.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.active || state.queued != Some(self.id) {
            return false;
        }
        state.queued = None;
        true
    }
}
