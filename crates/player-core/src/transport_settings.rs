//! Portable global transport preferences and semantic relative-seek actions.
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportPreferences {
    pub seek_step_seconds: f64,
    pub seek_step_with_shift_seconds: f64,
    pub autoplay_next: bool,
}
impl Default for TransportPreferences {
    fn default() -> Self {
        Self {
            seek_step_seconds: 5.0,
            seek_step_with_shift_seconds: 10.0,
            autoplay_next: false,
        }
    }
}
impl TransportPreferences {
    /// Reject invalid input atomically; do not clamp.
    /// Finite fractions are valid and the large step need not exceed the normal one.
    pub fn validate(&self) -> Result<(), TransportError> {
        if !self.seek_step_seconds.is_finite() || !(1.0..=60.0).contains(&self.seek_step_seconds) {
            return Err(TransportError::InvalidSeekStep);
        }
        if !self.seek_step_with_shift_seconds.is_finite()
            || !(1.0..=120.0).contains(&self.seek_step_with_shift_seconds)
        {
            return Err(TransportError::InvalidShiftSeekStep);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    InvalidSeekStep,
    InvalidShiftSeekStep,
    UnknownAction,
}
impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidSeekStep => "seek step must be finite and between 1 and 60 seconds",
            Self::InvalidShiftSeekStep => {
                "large seek step must be finite and between 1 and 120 seconds"
            }
            Self::UnknownAction => "unknown transport action",
        })
    }
}
impl std::error::Error for TransportError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportAction {
    SeekBackward,
    SeekForward,
    SeekLargeBackward,
    SeekLargeForward,
}
impl TransportAction {
    pub fn stable_id(self) -> &'static str {
        match self {
            Self::SeekBackward => "transport.seek-backward",
            Self::SeekForward => "transport.seek-forward",
            Self::SeekLargeBackward => "transport.seek-large-backward",
            Self::SeekLargeForward => "transport.seek-large-forward",
        }
    }
    pub fn parse(value: &str) -> Result<Self, TransportError> {
        match value {
            "transport.seek-backward" => Ok(Self::SeekBackward),
            "transport.seek-forward" => Ok(Self::SeekForward),
            "transport.seek-large-backward" => Ok(Self::SeekLargeBackward),
            "transport.seek-large-forward" => Ok(Self::SeekLargeForward),
            _ => Err(TransportError::UnknownAction),
        }
    }
}
/// Resolve a relative action on a bounded media timeline, without native state.
/// Clamp an out-of-range position first, then apply the selected finite step.
pub fn seek_target(
    preferences: TransportPreferences,
    action: TransportAction,
    current: Duration,
    duration: Duration,
) -> Result<Duration, TransportError> {
    preferences.validate()?;
    let step = Duration::from_secs_f64(match action {
        TransportAction::SeekBackward | TransportAction::SeekForward => {
            preferences.seek_step_seconds
        }
        TransportAction::SeekLargeBackward | TransportAction::SeekLargeForward => {
            preferences.seek_step_with_shift_seconds
        }
    });
    let current = current.min(duration);
    Ok(match action {
        TransportAction::SeekBackward | TransportAction::SeekLargeBackward => {
            current.saturating_sub(step)
        }
        TransportAction::SeekForward | TransportAction::SeekLargeForward => {
            current.checked_add(step).unwrap_or(duration).min(duration)
        }
    })
}
