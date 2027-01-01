//! What the window shows, and the names of tracks and subtitles.
use super::*;

pub(super) fn source_track_number(source_index: u32, codec: &str) -> String {
    if codec == "MP4 timed text (tx3g; container)" {
        return if source_index >= u32::MAX - 127 {
            (u32::MAX - source_index + 1).to_string()
        } else {
            "unknown".into()
        };
    }
    source_index
        .checked_add(1)
        .map_or_else(|| "unknown".into(), |n| n.to_string())
}

pub(in crate::app) fn layer_label(layer: &SubtitleLayer) -> String {
    let source = match &layer.source {
        player_state::SubtitleSource::Embedded(key) => {
            format!(
                "{} · {}",
                source_track_number(key.source_index, &key.codec),
                key.codec
            )
        }
        player_state::SubtitleSource::External(identity) => {
            std::path::Path::new(&identity.canonical_path)
                .file_name()
                .map_or_else(
                    || "external source".into(),
                    |name| name.to_string_lossy().into_owned(),
                )
        }
    };
    format!("{} · {source}", layer.id.0)
}

pub(in crate::app) fn track_label(track: &TrackDescriptor) -> String {
    format!(
        "{} · {}{}{}",
        source_track_number(track.source_index, &track.codec),
        track.codec,
        track
            .language
            .as_ref()
            .map_or(String::new(), |v| format!(" · {v}")),
        track
            .title
            .as_ref()
            .map_or(String::new(), |v| format!(" · {v}"))
    )
}

pub(in crate::app) fn apply(window: &PlayerWindow, state: &mut State) {
    audio_settings_frontend::display(window, state);
    thumbnail_preferences_frontend::display(window, state);
    derived_clear_frontend::display(window, state);
    cache_migration_frontend::display(window, state);
    subtitle_processing_frontend::display(window, state);
    current_media_usage::display(window, state);
    processing_frontend::display(window, state);
    playlist_frontend::display(window, state);
    increment_frontend::display(window, state);
    // Publish only on target selection; polling must not overwrite in-progress path edits.
    if state.source_dirty {
        let path = state.target.as_ref().map(|target| target.path());
        window.set_source_path(path.and_then(|p| p.to_str()).unwrap_or_default().into());
        window.set_filename(
            path.and_then(|p| p.file_name())
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
        );
        // "Continues at" belongs to the film before.
        window.set_continued_at(0.0);
        state.source_dirty = false;
    }
    window.set_ready(state.ready());
    if state.ready()
        && let Some(at) = state.continued.take()
    {
        let timeline = state.snapshot.as_ref().and_then(|s| s.timeline.as_ref());
        let duration = timeline.and_then(|t| t.duration);
        window.set_continued_at(interface::continued_at(duration, at));
    }
    window.set_shared_controls_enabled(state.ready());
    state.note_request_ready(OwnerStage::ControlsAssigned);
    window.set_paused(state.paused());
    window.set_can_recover(
        state
            .snapshot
            .as_ref()
            .and_then(|s| s.timeline.as_ref())
            .is_some_and(|t| t.state == PlaybackState::NeedsOutputRecovery),
    );
    window.set_status(state.status().into());
    window.set_transport_status(state.transport_summary().into());
    window.set_pause_when_minimized(state.window_requested_value());
    window.set_window_settings_enabled(state.window_settings_editable());
    window.set_window_settings_status(state.window_summary().into());
    window.set_subtitle_status(state.caption_status().into());
    window.set_master_gain((state.master_gain * 100.0) as f32);
    window.set_master_muted(state.master_muted);
    window.set_playback_rate_index(state.rate_index as i32);
    let (all, left) = state.video_loop.numbers();
    window.set_video_plays(all);
    window.set_video_plays_left(left);
    window.set_subtitles_enabled(state.captions.enabled);
    window.set_subtitle_track_index(state.subtitle_index as i32);
    window.set_subtitle_offset(state.captions.offset_ms as f32);
    window.set_subtitle_offset_label(
        format!("{:+.1} s", state.captions.offset_ms as f64 / 1000.0).into(),
    );
    let look = player_engine::subtitle_layers::with_general_look(&state.captions.style);
    caption_look::show(window, &look);
    let path = state.target.as_ref().map(|target| target.path().to_owned());
    state.models_dirty |= state.audio_names.follow(path.as_deref());
    if state.models_dirty {
        window.set_audio_tracks(interface::show_rows(
            window.get_audio_tracks(),
            state
                .audio
                .iter()
                .map(|t| AudioTrackRow {
                    label: {
                        let known = state.audio_names.of(&t.descriptor);
                        track_names::audio(&t.descriptor, known).into()
                    },
                    detail: t.descriptor.codec.as_str().into(),
                    gain: (t.gain * 100.0) as f32,
                    muted: t.muted,
                    enabled: t.enabled,
                })
                .collect(),
            |left| window.invoke_audio_rows_end(left),
        ));
        let mut tracks = vec![slint::SharedString::from(if state.layers.is_empty() {
            "None"
        } else {
            "Choose editing layer"
        })];
        if state.layers.is_empty() {
            tracks.extend(state.subtitle_tracks.iter().map(|t| track_label(t).into()));
        } else {
            tracks.extend(state.layers.iter().map(|l| layer_label(l).into()));
        }
        window.set_subtitle_layers(interface::show_rows(
            window.get_subtitle_layers(),
            state
                .layers
                .iter()
                .map(|layer| {
                    let (label, detail) =
                        track_names::subtitle(layer, state.target.as_ref().map(|t| t.path()));
                    SubtitleTrackRow {
                        label: label.into(),
                        detail: detail.into(),
                        enabled: layer.settings.enabled,
                        status: match layer.status {
                            CaptionStatus::Ready | CaptionStatus::Disabled => "".into(),
                            _ => session::observe::layer_status(&layer.status).into(),
                        },
                        // One that was found would be found again.
                        removable: !player_engine::local_subtitles::is_found(&layer.id),
                    }
                })
                .collect(),
            |left| window.invoke_subtitle_rows_end(left),
        ));
        window.set_subtitle_tracks(Rc::new(slint::VecModel::from(tracks)).into());
        state.models_dirty = false;
    }
    state.follow_marks();
    marks::show(window, state);
    let timeline = state.snapshot.as_ref().and_then(|s| s.timeline.as_ref());
    let position = state
        .optimistic_seek
        .map(|(_, t)| t)
        .or_else(|| timeline.map(|t| t.position))
        .unwrap_or_default();
    let duration = timeline.and_then(|t| t.duration).unwrap_or_default();
    window.set_progress(if duration.is_zero() {
        0.0
    } else {
        (position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0) as f32
    });
    window.set_position_seconds(position.as_secs_f32());
    window.set_position_text(
        format!(
            "{} / {}",
            shared_hud::clock(position.as_secs()),
            shared_hud::clock(duration.as_secs())
        )
        .into(),
    );
}
