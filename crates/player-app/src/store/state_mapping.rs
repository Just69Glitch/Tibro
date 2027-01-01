#![forbid(unsafe_code)]
//! Portable values from an authoritative applied snapshot; no runtime IDs are persisted.
use player_engine::{
    live_session::LiveSnapshot,
    session::{TrackDescriptor, TrackKind},
};
use player_state::{AudioState, FontPolicy, PlaybackState, SubtitleState, SubtitleStyle, TrackKey};
pub fn track_key(track: &TrackDescriptor) -> Option<TrackKey> {
    Some(TrackKey {
        source_index: track.source_index,
        kind: match track.kind {
            TrackKind::Audio => player_state::TrackKind::Audio,
            TrackKind::Subtitle => player_state::TrackKind::Subtitle,
            _ => return None,
        },
        codec: track.codec.clone(),
        language: track.language.clone(),
        title: track.title.clone(),
    })
}
pub fn playback_state(snapshot: &LiveSnapshot) -> Result<PlaybackState, &'static str> {
    let info = snapshot
        .media_info
        .as_ref()
        .ok_or("Media discovery is unavailable for saving")?;
    let timeline = snapshot
        .timeline
        .as_ref()
        .ok_or("Applied media timeline is unavailable for saving")?;
    let master = snapshot
        .audio
        .iter()
        .find(|a| a.track.is_none())
        .ok_or("Applied master controls are unavailable for saving")?;
    let position_ms = u64::try_from(timeline.position.as_millis())
        .map_err(|_| "Resume position exceeds storage limit")?;
    if position_ms > i64::MAX as u64 {
        return Err("Resume position exceeds storage limit");
    }
    if snapshot.enabled_audio.iter().any(|id| {
        !info
            .tracks
            .iter()
            .any(|t| t.kind == TrackKind::Audio && &t.id == id)
    }) {
        return Err("Applied audio selection does not match current discovery");
    }
    let audio = info
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .map(|track| {
            let control = snapshot
                .audio
                .iter()
                .find(|a| a.track.as_ref() == Some(&track.id))
                .ok_or("Applied track controls are unavailable for saving")?;
            Ok(AudioState {
                key: track_key(track).unwrap(),
                gain: control.gain,
                muted: control.muted,
                enabled: snapshot.enabled_audio.contains(&track.id),
            })
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    let mut ordered = Vec::new();
    for id in &snapshot.enabled_subtitles {
        let layer = snapshot
            .subtitle_layers
            .iter()
            .find(|l| &l.id == id)
            .ok_or("Applied subtitle selection does not match registered layers")?;
        if ordered
            .iter()
            .any(|l: &&player_engine::live_session::SubtitleLayer| l.id == layer.id)
        {
            return Err("Applied subtitle selection contains a duplicate");
        }
        ordered.push(layer);
    }
    ordered.extend(
        snapshot
            .subtitle_layers
            .iter()
            .filter(|l| !snapshot.enabled_subtitles.contains(&l.id)),
    );
    let subtitles = ordered
        .into_iter()
        .map(|l| SubtitleState {
            id: l.id.clone(),
            source: l.source.clone(),
            enabled: snapshot.enabled_subtitles.contains(&l.id),
            offset_ms: l.settings.offset_ms,
            style: SubtitleStyle {
                override_policy: match l.settings.style.override_policy {
                    player_subtitles::StyleOverridePolicy::StyleDefaults => {
                        player_state::StyleOverridePolicy::StyleDefaults
                    }
                    player_subtitles::StyleOverridePolicy::Authored => {
                        player_state::StyleOverridePolicy::Authored
                    }
                },
                font_family: l.settings.style.font_family.clone(),
                font_size: l.settings.style.font_size,
                color: l.settings.style.color,
                outline: l.settings.style.outline,
                outline_color: l.settings.style.outline_color,
                background: l.settings.style.background,
                background_size: l.settings.style.background_size,
                alignment: l.settings.style.alignment,
                margin_vertical: l.settings.style.margin_vertical,
                margin_left: l.settings.style.margin_left,
                margin_right: l.settings.style.margin_right,
            },
            font_policy: FontPolicy {
                fallback_family: l.settings.font_policy.fallback_family.clone(),
                system_fonts: l.settings.font_policy.system_fonts,
            },
        })
        .collect();
    Ok(PlaybackState {
        master_gain: master.gain,
        master_muted: master.muted,
        rate: timeline.rate,
        position_ms,
        audio,
        subtitles,
    })
}
/// Persist native-validated gain intent while retaining the paired applied timeline and selection.
pub fn playback_state_with_audio_gain_targets(
    snapshot: &player_engine::live_session::AudioGainSnapshot,
) -> Result<PlaybackState, &'static str> {
    let mut playback = snapshot.playback.clone();
    if snapshot.gains.len() != playback.audio.len() {
        return Err("Gain observations do not cover the applied audio controls");
    }
    for (index, observation) in snapshot.gains.iter().enumerate() {
        let applied = &observation.applied;
        let target = &observation.target;
        if applied.track != target.track
            || !applied.gain.is_finite()
            || !(0.0..=1.5).contains(&applied.gain)
            || !target.gain.is_finite()
            || !(0.0..=1.5).contains(&target.gain)
        {
            return Err("Gain observation contains an invalid control");
        }
        if snapshot.gains[..index]
            .iter()
            .any(|old| old.applied.track == applied.track)
            || playback
                .audio
                .iter()
                .filter(|control| control.track == applied.track)
                .count()
                != 1
        {
            return Err("Gain observations contain duplicate or unknown controls");
        }
        if let Some(track) = &applied.track
            && !playback.media_info.as_ref().is_some_and(|info| {
                info.tracks.iter().any(|descriptor| {
                    descriptor.kind == TrackKind::Audio && &descriptor.id == track
                })
            })
        {
            return Err("Gain observation does not match current discovery");
        }
        let control = playback
            .audio
            .iter_mut()
            .find(|control| control.track == applied.track)
            .unwrap();
        if control.gain != applied.gain || control.muted != applied.muted {
            return Err("Gain observation does not match its paired applied control");
        }
        *control = target.clone();
    }
    playback_state(&playback)
}
/// Persist accepted control intent from one coherent native publication.
pub fn playback_state_with_control_targets(
    snapshot: &player_engine::live_session::PlaybackControlSnapshot,
) -> Result<PlaybackState, &'static str> {
    let playback = &snapshot.audio.playback;
    let timeline = playback.timeline.as_ref().ok_or("Timeline is not ready")?;
    let rate = snapshot.rate;
    if rate.key != Some(timeline.key) || timeline.key.session != playback.session {
        return Err("Rate observation does not match its paired session and timeline");
    }
    if !rate.applied.is_finite()
        || !(0.1..=2.0).contains(&rate.applied)
        || rate.applied != timeline.rate
    {
        return Err("Rate observation does not match its finite applied timeline");
    }
    if !rate.target.is_finite()
        || ![0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0].contains(&rate.target)
    {
        return Err("Accepted rate target is not a supported preset");
    }
    // Keep the strict audio proof and all portable position/selection/subtitle values.
    // Requested retargets are not durable until native acceptance publishes them as target.
    // A later failure can retain accepted intent for explicit normal reopen recovery.
    let mut state = playback_state_with_audio_gain_targets(&snapshot.audio)?;
    state.rate = rate.target;
    Ok(state)
}
/// Below the user's local application data.
const STATE: &str = "Tibro/state";

/// Overrides are read once before opening media; this performs no metadata reads.
pub fn configuration(
    directory: Option<std::ffi::OsString>,
    local: Option<std::ffi::OsString>,
    item: Option<std::ffi::OsString>,
) -> Result<(std::path::PathBuf, Option<player_state::ItemId>), &'static str> {
    fn checked(v: std::ffi::OsString) -> Result<String, &'static str> {
        let v = v
            .into_string()
            .map_err(|_| "State override must be valid Unicode")?;
        if v.is_empty() || v.len() > 4096 {
            Err("State override must contain 1 to 4096 UTF-8 bytes")
        } else {
            Ok(v)
        }
    }
    let directory = match directory {
        Some(v) => std::path::PathBuf::from(checked(v)?),
        None => std::path::PathBuf::from(checked(
            local.ok_or("LOCALAPPDATA is unavailable; set TIBRO_STATE_DIR")?,
        )?)
        .join(STATE),
    };
    let item = item.map(checked).transpose()?.map(player_state::ItemId);
    Ok((directory, item))
}
