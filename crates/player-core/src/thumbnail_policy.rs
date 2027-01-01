//! Independent portable preview and timeline generation preferences.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerationMode {
    Disabled,
    OnDemand,
    Hybrid,
}

impl GenerationMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::OnDemand => "ui-on-demand",
            Self::Hybrid => "hybrid",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "disabled" => Some(Self::Disabled),
            "ui-on-demand" => Some(Self::OnDemand),
            "hybrid" => Some(Self::Hybrid),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenerationPolicy {
    pub mode: GenerationMode,
    pub enabled: bool,
}

impl GenerationPolicy {
    pub const fn generates(self) -> bool {
        self.enabled && !matches!(self.mode, GenerationMode::Disabled)
    }
    pub const fn prewarms(self) -> bool {
        self.enabled && matches!(self.mode, GenerationMode::Hybrid)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbnailPreferences {
    pub preview: GenerationPolicy,
    pub timeline: GenerationPolicy,
}

/// The user missed the timeline pictures when they were off, so they are made here
/// when the pointer asks for one; nothing is made in advance.
impl Default for ThumbnailPreferences {
    fn default() -> Self {
        Self {
            preview: GenerationPolicy {
                mode: GenerationMode::Hybrid,
                enabled: true,
            },
            timeline: GenerationPolicy {
                mode: GenerationMode::OnDemand,
                enabled: true,
            },
        }
    }
}
impl ThumbnailPreferences {
    /// What the player uses until the user chooses. Made only for the pointer, the pictures of the
    /// timeline were too slow for the user.
    pub fn of_the_player() -> Self {
        let mut usual = Self::default();
        usual.timeline.mode = GenerationMode::Hybrid;
        usual
    }
}

impl ThumbnailPreferences {
    pub const fn disabled() -> Self {
        let off = GenerationPolicy {
            mode: GenerationMode::Disabled,
            enabled: false,
        };
        Self {
            preview: off,
            timeline: off,
        }
    }
}
