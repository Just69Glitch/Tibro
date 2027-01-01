use crate::{
    contracts::{ClockMode, DeliveryKey},
    session::SessionId,
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Video,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Original,
    Prepared,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Decoder,
    RawPassThrough,
    Unavailable,
    Limit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSink {
    Device,
    Capture,
    NoAudio,
    Unavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Graph {
    Active,
    Idle,
    Unavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockClass {
    System,
    Audio,
    Other,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub format: Option<&'static str>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<(i32, i32)>,
    pub hz: Option<u32>,
    pub channels: Option<u32>,
    pub mask: Option<u64>,
    pub layout: Option<&'static str>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub kind: Kind,
    pub index: u32,
    pub source: Source,
    pub boundary: Boundary,
    pub decoder: Option<String>,
    pub egress: Option<Caps>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteContext {
    pub key: DeliveryKey,
    pub at_ns: u64,
    pub graph: Graph,
    pub selected_audio: u32,
    pub selected_video: bool,
    pub omitted: u32,
    pub audio_sink: AudioSink,
    pub sink_factory: Option<String>,
    pub audio_ingress: Option<Caps>,
    pub video_ingress: Option<Caps>,
    pub clock_policy: Option<ClockMode>,
    pub clock_class: Option<ClockClass>,
    pub branches: Vec<Branch>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Pending,
    Current,
    Replaced,
    Closed,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteView {
    pub state: Option<State>,
    pub key: Option<DeliveryKey>,
    pub observed: Option<Arc<RouteContext>>,
    pub overwritten: u64,
}
#[derive(Default)]
pub struct Book {
    view: RouteView,
}
impl Book {
    pub fn open(&mut self, session: SessionId) {
        if self.view.key.is_some_and(|k| session.0 <= k.session.0) {
            return;
        }
        if self.view.observed.take().is_some() {
            self.view.overwritten = self.view.overwritten.saturating_add(1);
        }
        self.view.key = Some(DeliveryKey {
            session,
            transition: crate::contracts::TransitionId(0),
        });
        self.view.state = Some(State::Pending);
    }
    pub fn advance(&mut self, old: DeliveryKey, new: DeliveryKey) {
        if self.view.key == Some(old)
            && matches!(self.view.state, Some(State::Pending | State::Current))
            && old.session == new.session
            && old.transition.0 < new.transition.0
        {
            self.view.key = Some(new);
            self.view.state = Some(State::Pending);
        }
    }
    pub fn fence(&mut self, session: SessionId, state: State) {
        if matches!(state, State::Closed | State::Replaced)
            && matches!(self.view.state, Some(State::Pending | State::Current))
            && self.view.key.is_some_and(|key| key.session == session)
        {
            self.view.state = Some(state);
        }
    }
    pub(crate) fn pending(&self, key: DeliveryKey) -> bool {
        self.view.state == Some(State::Pending) && self.view.key == Some(key)
    }
    pub fn publish(&mut self, record: RouteContext) {
        if self.pending(record.key) {
            if self.view.observed.is_some() {
                self.view.overwritten = self.view.overwritten.saturating_add(1);
            }
            self.view.observed = Some(Arc::new(record));
            self.view.state = Some(State::Current);
        }
    }
    pub fn snapshot(&self) -> RouteView {
        self.view.clone()
    }
}
mod record;
pub(crate) use record::{factory_name, format_name, layout_name};
pub use record::{record_value, valid_value};
