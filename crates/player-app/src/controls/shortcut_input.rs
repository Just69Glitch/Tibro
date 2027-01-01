//! Bounded physical-key admission. No owner, disk or media work occurs here.
use crate::shortcut_command::{Eligibility, Gesture, Notice};
use player_core::shortcuts::{Chord, Modifiers, RepeatPolicy, ShortcutContext, TargetKind};
use std::collections::VecDeque;

#[derive(Clone, Debug)]
pub(crate) enum RawKey {
    Modifiers(Modifiers),
    Focused(bool),
    Ime(bool),
    Key {
        code: Option<String>,
        pressed: bool,
        repeat: bool,
        synthetic: bool,
        dead: bool,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Consumed,
    Propagate,
}
#[derive(Default)]
pub(crate) struct ShortcutInput {
    eligibility: Eligibility,
    queue: VecDeque<Gesture>,
    close: Option<Gesture>,
    held: Option<(Chord, Gesture)>,
    notice: Option<Notice>,
    pub(crate) modifiers: Modifiers,
    focused: bool,
    ime: bool,
    dead_composition: bool,
    context: Option<ShortcutContext>,
}
impl ShortcutInput {
    pub(crate) fn publish(&mut self, value: Eligibility) {
        if self.eligibility != value {
            self.held = None;
        }
        self.eligibility = value;
    }
    pub(crate) fn suspend(&mut self) {
        self.eligibility = Eligibility::default();
        self.queue.clear();
        self.held = None;
    }
    pub(crate) fn has_close_barrier(&self) -> bool {
        self.close.is_some()
    }
    pub(crate) fn context_transition(&mut self) {
        self.held = None;
    }
    pub(crate) fn feed(&mut self, event: RawKey, context: ShortcutContext) -> Admission {
        if self.context != Some(context) {
            self.held = None;
            self.context = Some(context);
        }
        match event {
            RawKey::Modifiers(modifiers) => {
                if self.modifiers != modifiers {
                    self.held = None;
                }
                self.modifiers = modifiers;
            }
            RawKey::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    self.held = None;
                    self.dead_composition = false;
                }
            }
            RawKey::Ime(ime) => {
                self.ime = ime;
                if !ime {
                    self.dead_composition = false;
                }
                self.held = None;
            }
            RawKey::Key {
                code,
                pressed,
                repeat,
                synthetic,
                dead,
            } => {
                if pressed && dead && !synthetic {
                    self.dead_composition = true;
                    self.held = None;
                    return Admission::Propagate;
                }
                let Some(code) = code else {
                    self.held = None;
                    return Admission::Propagate;
                };
                if !pressed {
                    if self
                        .held
                        .as_ref()
                        .is_some_and(|(chord, _)| chord.key() == code)
                    {
                        self.held = None;
                    }
                    return Admission::Propagate;
                }
                if synthetic
                    || dead
                    || !self.focused
                    || self.ime
                    || self.dead_composition
                    || context != ShortcutContext::Player
                {
                    self.held = None;
                    return Admission::Propagate;
                }
                let Ok(chord) = Chord::new(code, self.modifiers) else {
                    self.held = None;
                    return Admission::Propagate;
                };
                if repeat {
                    let Some((held_chord, gesture)) = self.held.clone() else {
                        return Admission::Propagate;
                    };
                    if chord != held_chord {
                        self.held = None;
                        return Admission::Propagate;
                    }
                    if gesture.action.spec().repeat == RepeatPolicy::Once {
                        return Admission::Consumed;
                    }
                    return self.enqueue(gesture);
                }
                self.held = None;
                let Some(preferences) = &self.eligibility.preferences else {
                    return Admission::Propagate;
                };
                let Some(action) = preferences.resolve(&chord, context, false) else {
                    return Admission::Propagate;
                };
                if !self.eligibility.available.contains(&action) {
                    self.notice = Some(match action.spec().target {
                        TargetKind::AudioTrack if self.eligibility.capture.audio.is_none() => {
                            Notice::MissingTarget
                        }
                        TargetKind::SubtitleLayer if self.eligibility.capture.layer.is_none() => {
                            Notice::MissingTarget
                        }
                        TargetKind::PlaylistItem
                            if self.eligibility.capture.occurrence.is_none() =>
                        {
                            Notice::MissingTarget
                        }
                        _ => Notice::Unavailable,
                    });
                    return Admission::Propagate;
                }
                let gesture = Gesture {
                    action,
                    revision: self.eligibility.revision,
                    generation: self.eligibility.generation,
                    capture: self.eligibility.capture.clone(),
                };
                let admission = self.enqueue(gesture.clone());
                if admission == Admission::Consumed {
                    self.held = Some((chord, gesture));
                }
                return admission;
            }
        }
        Admission::Propagate
    }
    fn enqueue(&mut self, gesture: Gesture) -> Admission {
        if gesture.action == player_core::shortcuts::ActionId::ClosePlayer {
            if self.close.is_some() {
                return Admission::Propagate;
            }
            self.queue.clear();
            self.held = None;
            self.close = Some(gesture);
            return Admission::Consumed;
        }
        if self.close.is_some() || self.queue.len() >= 64 {
            self.notice = Some(Notice::Busy);
            return Admission::Propagate;
        }
        self.queue.push_back(gesture);
        Admission::Consumed
    }
    pub(crate) fn native_event(
        &mut self,
        event: &slint::winit_030::winit::event::WindowEvent,
        context: ShortcutContext,
    ) -> Admission {
        use slint::winit_030::winit::{
            event::{ElementState, Ime, WindowEvent},
            keyboard::{Key, PhysicalKey},
        };
        match event {
            WindowEvent::Focused(value) => self.feed(RawKey::Focused(*value), context),
            WindowEvent::ModifiersChanged(value) => {
                let state = value.state();
                let bits = u8::from(state.control_key())
                    | (u8::from(state.alt_key()) << 1)
                    | (u8::from(state.shift_key()) << 2)
                    | (u8::from(state.super_key()) << 3);
                self.feed(
                    RawKey::Modifiers(Modifiers::from_bits(bits).expect("known modifier bits")),
                    context,
                )
            }
            WindowEvent::Ime(Ime::Enabled | Ime::Preedit(_, _)) => {
                self.feed(RawKey::Ime(true), context)
            }
            WindowEvent::Ime(Ime::Disabled | Ime::Commit(_)) => {
                self.feed(RawKey::Ime(false), context)
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => self.feed(
                RawKey::Key {
                    code: match event.physical_key {
                        PhysicalKey::Code(code) => Some(format!("{code:?}")),
                        PhysicalKey::Unidentified(_) => None,
                    },
                    pressed: event.state == ElementState::Pressed,
                    repeat: event.repeat,
                    synthetic: *is_synthetic,
                    dead: matches!(event.logical_key, Key::Dead(_)),
                },
                context,
            ),
            _ => Admission::Propagate,
        }
    }
    /// Observe accepted queued preview-invalidating work without consuming its
    /// captured session/generation or changing keyboard admission.
    pub(crate) fn preview_invalidation(&self) -> Option<player_core::shortcuts::ActionId> {
        use player_core::shortcuts::ActionId;
        if self.close.is_some() {
            return Some(ActionId::ClosePlayer);
        }
        if self
            .queue
            .iter()
            .any(|gesture| gesture.action == ActionId::ThumbnailClear)
        {
            return Some(ActionId::ThumbnailClear);
        }
        self.queue
            .iter()
            .map(|gesture| gesture.action)
            .find(|action| {
                matches!(
                    action,
                    ActionId::PlaylistNext
                        | ActionId::PlaylistPrevious
                        | ActionId::PlaylistDetails
                        | ActionId::PlaylistRemove
                )
            })
    }
    pub(crate) fn pop(&mut self) -> Option<Gesture> {
        self.close.take().or_else(|| self.queue.pop_front())
    }
    pub(crate) fn take_notice(&mut self) -> Option<Notice> {
        self.notice.take()
    }
}
