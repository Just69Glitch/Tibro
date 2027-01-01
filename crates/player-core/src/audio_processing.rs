//! Audio preparation decisions. Track selection stays with audio_policy.
use crate::audio_policy::{AudioProfile, AudioProfileKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingMode {
    VideoTracks,
    SmartAuto,
    AlwaysExtract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingOverride {
    Inherit,
    ForceInternal,
    ForceSeparated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessingPlan {
    pub prepare_after_ready: bool,
    pub simultaneous_default: bool,
    pub on_demand: bool,
}

pub fn processing_plan(
    mode: ProcessingMode,
    override_mode: ProcessingOverride,
    profile: &AudioProfile,
) -> ProcessingPlan {
    let multiple_tracks = profile.total_tracks > 1;
    let prepare_after_ready = profile.total_tracks != 0
        && match override_mode {
            ProcessingOverride::ForceInternal => false,
            ProcessingOverride::ForceSeparated => true,
            ProcessingOverride::Inherit => match mode {
                ProcessingMode::VideoTracks => false,
                ProcessingMode::SmartAuto => multiple_tracks,
                ProcessingMode::AlwaysExtract => true,
            },
        };
    ProcessingPlan {
        prepare_after_ready,
        simultaneous_default: prepare_after_ready
            && profile.kind == AudioProfileKind::StemLikeOrUnknown,
        on_demand: multiple_tracks && !prepare_after_ready,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparationAction {
    RemainInternal,
    AskConfirmation,
    RequestForeground,
    RequestIdle,
    UsePrepared,
}

/// One coordinator owns this value for the application session. A source change
/// invalidates its outstanding question while preserving an affirmative session choice.
#[derive(Default)]
pub struct ProcessingPrompts {
    pending_generation: Option<u64>,
    skip_for_session: bool,
}

impl ProcessingPrompts {
    pub fn invalidate(&mut self) {
        self.pending_generation = None;
    }

    pub fn on_demand(
        &mut self,
        generation: u64,
        confirm: bool,
        already_prepared: bool,
    ) -> PreparationAction {
        self.invalidate();
        if already_prepared {
            PreparationAction::UsePrepared
        } else if confirm && !self.skip_for_session {
            self.pending_generation = Some(generation);
            PreparationAction::AskConfirmation
        } else {
            PreparationAction::RequestForeground
        }
    }

    pub fn answer(
        &mut self,
        generation: u64,
        confirm: bool,
        skip_for_session: bool,
    ) -> PreparationAction {
        if self.pending_generation != Some(generation) {
            return PreparationAction::RemainInternal;
        }
        self.invalidate();
        if confirm {
            self.skip_for_session |= skip_for_session;
            PreparationAction::RequestForeground
        } else {
            PreparationAction::RemainInternal
        }
    }
}

pub fn idle_preparation(
    enabled: bool,
    idle: bool,
    has_audio: bool,
    already_prepared: bool,
) -> PreparationAction {
    if enabled && idle && has_audio && !already_prepared {
        PreparationAction::RequestIdle
    } else {
        PreparationAction::RemainInternal
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessingPreferences {
    pub mode: ProcessingMode,
    pub confirm_on_demand: bool,
    pub idle_preparation: bool,
    pub separation_enabled: bool,
}
impl Default for ProcessingPreferences {
    fn default() -> Self {
        Self {
            mode: ProcessingMode::SmartAuto,
            confirm_on_demand: true,
            idle_preparation: false,
            separation_enabled: true,
        }
    }
}
impl ProcessingMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VideoTracks => "video-tracks",
            Self::SmartAuto => "smart-auto",
            Self::AlwaysExtract => "always-extract",
        }
    }
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "video-tracks" => Some(Self::VideoTracks),
            "smart-auto" => Some(Self::SmartAuto),
            "always-extract" => Some(Self::AlwaysExtract),
            _ => None,
        }
    }
}
impl ProcessingOverride {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "auto",
            Self::ForceInternal => "force-internal",
            Self::ForceSeparated => "force-separated",
        }
    }
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "auto" => Some(Self::Inherit),
            "force-internal" => Some(Self::ForceInternal),
            "force-separated" => Some(Self::ForceSeparated),
            _ => None,
        }
    }
}
