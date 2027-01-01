#![forbid(unsafe_code)]
//! Bounded UI intents. These never invoke native work.
use player_engine::caption_runtime::CaptionViewport;
use std::collections::VecDeque;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Global,
    Audio(player_engine::session::TrackId),
    Layer(player_state::LayerId),
    LegacySubtitle(player_engine::session::TrackId),
}
pub const RATES: [f64; 9] = [0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// What a list or a slider of the subtitle panel changes. The value is a place in a list or a length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptionPart {
    Font,
    OutlineColor,
    Box,
    Place,
    Height,
    Sides,
}
#[derive(Clone, Debug)]
pub enum Intent {
    Bound {
        session: player_engine::session::SessionId,
        target: Target,
        action: Box<Intent>,
    },
    InputError(&'static str),
    Open,
    OpenSource(player_state::OpenTarget),
    /// Close the film and stay on the start page.
    Stop,
    Playlist(crate::playback_playlist::PlaylistCommand),
    TransportPreferences(player_core::transport_settings::TransportPreferences),
    TransportReset,
    TransportAction(player_core::transport_settings::TransportAction),
    Close,
    TogglePlay,
    Recover,
    Seek(f32),
    ThumbnailHover(f32),
    ThumbnailLeave,
    ThumbnailClear,
    MasterGain(f32),
    MasterMute,
    TrackGain(i32, f32),
    TrackMute(i32),
    TrackEnable(i32),
    AudioAll,
    AudioNone,
    AudioSolo(i32),
    AudioPolicyReapply,
    AudioPolicyResetOverride,
    Rate(i32),
    CaptionEnabled,
    CaptionTrack(i32),
    CaptionOffset(f32),
    CaptionOffsetStep(i32),
    CaptionSize(f32),
    CaptionOutline(f32),
    CaptionColor(i32),
    CaptionPart(CaptionPart, f32),
    CaptionReset,
    CaptionResetTiming,
    LayerEnable(i32),
    LayerAll,
    LayerNone,
    LayerSolo(i32),
    LayerRetry(i32),
    LayerRemove(i32),
    Import(String),
    QueueBusy,
}
#[derive(Default)]
pub struct Intents(VecDeque<Intent>, bool);
fn playlist_command(intent: &Intent) -> Option<&crate::playback_playlist::PlaylistCommand> {
    match intent {
        Intent::Playlist(command) => Some(command),
        Intent::Bound { action, .. } => playlist_command(action),
        _ => None,
    }
}
fn playlist_bulk(command: &crate::playback_playlist::PlaylistCommand) -> bool {
    use crate::playback_playlist::PlaylistCommand;
    matches!(command, PlaylistCommand::Append(items) if !items.is_empty())
        || matches!(command, PlaylistCommand::Reorder(ids) if !ids.is_empty())
}
fn playlist_input_bounded(command: &crate::playback_playlist::PlaylistCommand) -> bool {
    use crate::playback_playlist::PlaylistCommand;
    fn text(value: &str, nonempty: bool) -> bool {
        (!nonempty || !value.is_empty()) && value.len() <= 4096 && !value.contains('\0')
    }
    fn path(value: &std::path::Path) -> bool {
        value.to_str().is_some_and(|value| text(value, true))
    }
    match command {
        PlaylistCommand::Append(items) => {
            items.len() <= player_state::playlist::MAX_PLAYLIST_ITEMS
                && items.iter().all(|item| {
                    text(&item.id.0, true)
                        && path(&item.path)
                        && item.name.as_deref().is_none_or(|name| text(name, false))
                })
        }
        PlaylistCommand::Reorder(ids) => {
            ids.len() <= player_state::playlist::MAX_PLAYLIST_ITEMS
                && ids.iter().all(|id| text(&id.0, true))
        }
        PlaylistCommand::Remove(id)
        | PlaylistCommand::Retry(id)
        | PlaylistCommand::Details(id)
        | PlaylistCommand::Move { id, .. } => text(&id.0, true),
        PlaylistCommand::ReplaceSource {
            id,
            path: source,
            name,
        } => {
            text(&id.0, true)
                && path(source)
                && name.as_deref().is_none_or(|name| text(name, false))
        }
        PlaylistCommand::Select(token) => text(&token.id().0, true),
        PlaylistCommand::Clear
        | PlaylistCommand::Sort(_, _)
        | PlaylistCommand::Next
        | PlaylistCommand::Previous => true,
    }
}
impl Intents {
    pub fn push(&mut self, intent: Intent) {
        if let Some(command) = playlist_command(&intent)
            && (!playlist_input_bounded(command)
                || (playlist_bulk(command)
                    && self
                        .0
                        .iter()
                        .any(|queued| playlist_command(queued).is_some_and(playlist_bulk))))
        {
            self.1 = true;
            return;
        }
        if self.0.iter().any(|v| matches!(v, Intent::Close)) {
            return;
        }
        if matches!(intent, Intent::Close) {
            self.0.clear();
            self.1 = false;
        }
        fn scope(
            v: &Intent,
        ) -> (
            &Intent,
            Option<(player_engine::session::SessionId, &Target)>,
        ) {
            match v {
                Intent::Bound {
                    session,
                    target,
                    action,
                } => (action.as_ref(), Some((*session, target))),
                _ => (v, None),
            }
        }
        let boundary = self
            .0
            .iter()
            .rposition(|old| matches!(scope(old).0, Intent::CaptionTrack(_)))
            .unwrap_or(0);
        let replace = self.0.iter().enumerate().find_map(|(index, old)| {
            let (a, sa) = scope(old);
            let (b, sb) = scope(&intent);
            if sa != sb {
                return None;
            }
            let editor = matches!(
                b,
                Intent::CaptionOffset(_)
                    | Intent::CaptionSize(_)
                    | Intent::CaptionOutline(_)
                    | Intent::CaptionColor(_)
                    | Intent::CaptionPart(_, _)
            );
            if editor && index < boundary {
                return None;
            }
            let same = match (a, b) {
                (Intent::ThumbnailHover(_), Intent::ThumbnailHover(_))
                | (Intent::ThumbnailHover(_), Intent::ThumbnailLeave)
                | (Intent::ThumbnailLeave, Intent::ThumbnailHover(_))
                | (Intent::ThumbnailLeave, Intent::ThumbnailLeave)
                | (Intent::ThumbnailClear, Intent::ThumbnailClear)
                | (Intent::Seek(_), Intent::Seek(_))
                | (Intent::MasterGain(_), Intent::MasterGain(_))
                | (Intent::Rate(_), Intent::Rate(_))
                | (Intent::CaptionOffset(_), Intent::CaptionOffset(_))
                | (Intent::CaptionSize(_), Intent::CaptionSize(_))
                | (Intent::CaptionOutline(_), Intent::CaptionOutline(_))
                | (Intent::CaptionColor(_), Intent::CaptionColor(_)) => true,
                (Intent::CaptionPart(a, _), Intent::CaptionPart(b, _)) => a == b,
                (Intent::OpenSource(_), Intent::OpenSource(_))
                | (Intent::Open, Intent::Open)
                | (Intent::Stop, Intent::Stop)
                | (Intent::Recover, Intent::Recover)
                | (Intent::Import(_), Intent::Import(_)) => true,
                (
                    Intent::AudioPolicyReapply | Intent::AudioPolicyResetOverride,
                    Intent::AudioPolicyReapply | Intent::AudioPolicyResetOverride,
                ) => true,
                (Intent::TrackGain(a, _), Intent::TrackGain(b, _)) => a == b,
                _ => false,
            };
            same.then_some(index)
        });
        if let Some(index) = replace {
            self.0.remove(index);
        }
        if self.0.len() < 64 {
            self.0.push_back(intent);
        } else {
            self.1 = true;
        }
    }
    pub fn drain(&mut self) -> impl Iterator<Item = Intent> + '_ {
        let overflow = std::mem::take(&mut self.1);
        self.0
            .drain(..)
            .chain(overflow.then_some(Intent::QueueBusy))
    }
}
pub fn physical_viewport(width: f32, height: f32, scale: f32) -> Option<CaptionViewport> {
    if !width.is_finite()
        || !height.is_finite()
        || !scale.is_finite()
        || width <= 0.0
        || height <= 0.0
        || scale <= 0.0
    {
        return None;
    }
    let width = (width * scale).round().clamp(1.0, 8192.0) as u32;
    let height = (height * scale).round().clamp(1.0, 8192.0) as u32;
    (u64::from(width) * u64::from(height) <= 16_777_216)
        .then_some(CaptionViewport { width, height })
}
pub fn percent(value: f32) -> Option<f64> {
    value
        .is_finite()
        .then(|| f64::from(value.clamp(0.0, 150.0)) / 100.0)
}
