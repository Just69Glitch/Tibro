//! Owned playback values shared with native output adapters.
use crate::session::{PlaybackState, SessionId, TrackId};
use std::time::Duration;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TransitionId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeliveryKey {
    pub session: SessionId,
    pub transition: TransitionId,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AvSelection {
    pub video: Option<TrackId>,
    pub subtitle: Option<TrackId>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockMode {
    AudioOutput,
    SystemFallback,
    ControlledCapture,
}
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineSnapshot {
    pub key: DeliveryKey,
    pub state: PlaybackState,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub rate: f64,
    pub clock_mode: ClockMode,
}
