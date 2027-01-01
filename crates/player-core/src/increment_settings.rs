//! Portable master-volume and supported global rate-preset increments.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncrementPreferences {
    /// Linear unity-gain percentage points, from 1 through 100.
    pub volume_step_percent: u8,
    /// Number of entries in the existing nine-preset global rate ladder, 1–8.
    pub rate_step_presets: u8,
}
impl Default for IncrementPreferences {
    fn default() -> Self {
        Self {
            volume_step_percent: 5,
            rate_step_presets: 1,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncrementError {
    InvalidVolumeStep,
    InvalidRateStep,
    InvalidVolume,
    InvalidRateIndex,
}
impl std::fmt::Display for IncrementError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidVolumeStep => "volume step must be between 1 and 100 percentage points",
            Self::InvalidRateStep => "rate step must be between 1 and 8 presets",
            Self::InvalidVolume => "master gain must be finite and between 0 and 1.5",
            Self::InvalidRateIndex => "rate preset index must be between 0 and 8",
        })
    }
}
impl std::error::Error for IncrementError {}
impl IncrementPreferences {
    pub fn validate(&self) -> Result<(), IncrementError> {
        if !(1..=100).contains(&self.volume_step_percent) {
            return Err(IncrementError::InvalidVolumeStep);
        }
        if !(1..=8).contains(&self.rate_step_presets) {
            return Err(IncrementError::InvalidRateStep);
        }
        Ok(())
    }
    /// Apply linear percentage points to the master gain, preserving its range.
    pub fn volume_target(self, current: f64, increase: bool) -> Result<f64, IncrementError> {
        self.validate()?;
        if !current.is_finite() || !(0.0..=1.5).contains(&current) {
            return Err(IncrementError::InvalidVolume);
        }
        let step = f64::from(self.volume_step_percent) / 100.0;
        let target = if increase {
            current + step
        } else {
            current - step
        };
        Ok(target.clamp(0.0, 1.5))
    }
    /// Count existing global rate presets rather than inventing numeric rates.
    pub fn rate_target_index(
        self,
        current: usize,
        increase: bool,
    ) -> Result<usize, IncrementError> {
        self.validate()?;
        if current > 8 {
            return Err(IncrementError::InvalidRateIndex);
        }
        let step = usize::from(self.rate_step_presets);
        Ok(if increase {
            (current + step).min(8)
        } else {
            current.saturating_sub(step)
        })
    }
}
