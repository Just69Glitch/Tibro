//! What the user asked for, and the requests to the engine.
use super::*;
use crate::words::{key, with};

impl State {
    pub(in crate::app) fn gain_reservation_full(&self, action: &LiveAction) -> bool {
        // Ramps may retain their completion until the endpoint is applied. Bound
        // gain admission before enqueueing, including unsent work, so FIFO gain
        // traffic cannot consume the last transport slot. Close has its own slot.
        // A mute change remains an essential control; replacing an unsent target
        // consumes no additional reservation and preserves latest-value behavior.
        let gain_only = match action {
            LiveAction::Audio(target) => match &target.track {
                None => target.muted == self.master_muted,
                Some(track) => self
                    .audio
                    .iter()
                    .any(|row| &row.descriptor.id == track && row.muted == target.muted),
            },
            _ => false,
        };
        gain_only
            && !self.commands.coalesces(action)
            && self.in_flight.len() + self.commands.pending_len() >= COMPLETION_CAPACITY - 2
    }

    pub(in crate::app) fn queue(
        &mut self,
        action: LiveAction,
    ) -> Option<player_engine::contracts::RequestId> {
        if self.gain_reservation_full(&action) {
            self.error = Some(key::MESSAGES_PLAYBACK_CONTROLS_BUSY_TRY_AGAIN.into());
            return None;
        }
        let timed = self.profiler.request_timing().and_then(|timing| {
            let LiveAction::Seek(target) = &action else {
                return None;
            };
            Some((
                timing,
                SessionId(self.delivery.accepted_key().session),
                self.commands.pending_seek(),
                target.as_nanos().try_into().ok(),
            ))
        });
        match self.commands.push(action) {
            Ok(id) => {
                if let Some((timing, session, old, target)) = timed {
                    if let Some(old) = old {
                        timing.finish(
                            TimedOperation::seek(session, old),
                            TimedOutcome::UiCoalesced,
                        );
                    }
                    timing.accept(TimedOperation::seek(session, id), target);
                }
                Some(id)
            }
            Err(error) => {
                if let Some((timing, ..)) = timed {
                    timing.reject_ui();
                }
                self.error = Some(error.into());
                None
            }
        }
    }

    pub(in crate::app) fn tracked(
        &mut self,
        action: LiveAction,
        control: Control,
    ) -> Option<player_engine::contracts::RequestId> {
        let id = self.queue(action)?;
        self.error = None;
        self.pending_controls.retain(|(old, _)| old != &control);
        self.pending_controls.push((control, id));
        Some(id)
    }

    pub(in crate::app) fn pending_control(&self, control: &Control) -> bool {
        self.pending_controls.iter().any(|(key, _)| key == control)
    }

    pub(super) fn audio_selection(&mut self, ids: Vec<player_engine::session::TrackId>) {
        if ids.len() > 32 {
            self.error = Some(key::MESSAGES_SOUND_AT_MOST_32_AUDIO.into());
            return;
        }
        self.invalidate_audio_policy();
        if self
            .tracked(
                LiveAction::SelectAudio(InitialAudio::Selected(ids.clone())),
                Control::AudioSelection,
            )
            .is_some()
        {
            for t in &mut self.audio {
                t.enabled = ids.contains(&t.descriptor.id);
            }
            self.models_dirty = true;
        }
    }

    pub(in crate::app) fn bind_intent(&mut self, intent: Intent) -> Intent {
        // A fresh native poll precedes mailbox dispatch in the timer. Keep its
        // settled Paused state from regranting work during this accepted gap.
        self.thumbnail_mailbox_pending = true;
        self.note_processing_activity();
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.admit_inspection(false);
            if matches!(intent, Intent::Close) {
                playlist.close();
            }
        }
        self.thumbnail_before_intent(&intent);
        if matches!(
            intent,
            Intent::Open
                | Intent::OpenSource(_)
                | Intent::Stop
                | Intent::Close
                | Intent::QueueBusy
                | Intent::InputError(_)
                | Intent::ThumbnailClear
                | Intent::TransportPreferences(_)
                | Intent::TransportReset
        ) {
            return intent;
        }
        // Collection edits and explicit stable-token selection are global.
        // Relative navigation belongs to the occurrence visible at the gesture.
        if matches!(&intent, Intent::Playlist(command) if !matches!(command, PlaylistCommand::Next | PlaylistCommand::Previous))
        {
            return intent;
        }
        if let Intent::Import(path) = &intent
            && (path.is_empty() || path.len() > 4096)
        {
            return Intent::InputError(key::MESSAGES_PLAYBACK_IMPORT_PATH_MUST_CONTAIN);
        }
        let audio_index = match &intent {
            Intent::TrackGain(i, _)
            | Intent::TrackMute(i)
            | Intent::TrackEnable(i)
            | Intent::AudioSolo(i) => Some(*i),
            _ => None,
        };
        let layer_index = match &intent {
            Intent::LayerEnable(i)
            | Intent::LayerSolo(i)
            | Intent::LayerRetry(i)
            | Intent::LayerRemove(i) => Some(*i),
            _ => None,
        };
        let target = if let Some(index) = audio_index {
            let Some(track) = usize::try_from(index).ok().and_then(|i| self.audio.get(i)) else {
                return Intent::InputError(key::MESSAGES_SOUND_AUDIO_ROW_NO_LONGER);
            };
            Target::Audio(track.descriptor.id.clone())
        } else if let Some(index) = layer_index {
            let Some(layer) = usize::try_from(index).ok().and_then(|i| self.layers.get(i)) else {
                return Intent::InputError(key::MESSAGES_SUBTITLES_SUBTITLE_ROW_NO_LONGER);
            };
            Target::Layer(layer.id.clone())
        } else if let Intent::CaptionTrack(index) = &intent {
            if *index == 0 {
                Target::Global
            } else if !self.layers.is_empty() {
                let Some(layer) = usize::try_from(*index - 1)
                    .ok()
                    .and_then(|i| self.layers.get(i))
                else {
                    return Intent::InputError(key::MESSAGES_SUBTITLES_SUBTITLE_ROW_NO_LONGER);
                };
                Target::Layer(layer.id.clone())
            } else {
                let Some(track) = usize::try_from(*index - 1)
                    .ok()
                    .and_then(|i| self.subtitle_tracks.get(i))
                else {
                    return Intent::InputError(key::MESSAGES_SUBTITLES_SUBTITLE_ROW_NO_LONGER);
                };
                Target::LegacySubtitle(track.id.clone())
            }
        } else if matches!(
            intent,
            Intent::CaptionEnabled
                | Intent::CaptionOffset(_)
                | Intent::CaptionOffsetStep(_)
                | Intent::CaptionSize(_)
                | Intent::CaptionOutline(_)
                | Intent::CaptionColor(_)
                | Intent::CaptionPart(_, _)
                | Intent::CaptionReset
                | Intent::CaptionResetTiming
        ) {
            self.focused_id().map_or(Target::Global, Target::Layer)
        } else {
            Target::Global
        };
        // Local editor focus moves at the UI event, so a following slider is bound
        // to the newly chosen layer even before the next coordinator poll.
        if let Intent::CaptionTrack(index) = &intent
            && !self.layers.is_empty()
            && *index > 0
            && let Some(layer) = self.layers.get((*index - 1) as usize)
        {
            self.subtitle_index = *index as usize;
            self.captions = layer.settings.clone();
        }
        Intent::Bound {
            session: SessionId(self.delivery.accepted_key().session),
            target,
            action: Box::new(intent),
        }
    }

    pub(super) fn resolve_bound(&mut self, target: Target, action: Intent) -> Option<Intent> {
        Some(match target {
            Target::Global => action,
            Target::Audio(id) => {
                let index =
                    i32::try_from(self.audio.iter().position(|t| t.descriptor.id == id)?).ok()?;
                match action {
                    Intent::TrackGain(_, v) => Intent::TrackGain(index, v),
                    Intent::TrackMute(_) => Intent::TrackMute(index),
                    Intent::TrackEnable(_) => Intent::TrackEnable(index),
                    Intent::AudioSolo(_) => Intent::AudioSolo(index),
                    _ => return None,
                }
            }
            Target::LegacySubtitle(id) => {
                let index =
                    i32::try_from(self.subtitle_tracks.iter().position(|t| t.id == id)?).ok()?;
                Intent::CaptionTrack(index + 1)
            }
            Target::Layer(id) => {
                let index = i32::try_from(self.layers.iter().position(|l| l.id == id)?).ok()?;
                match action {
                    Intent::CaptionTrack(_) => Intent::CaptionTrack(index + 1),
                    Intent::LayerEnable(_) => Intent::LayerEnable(index),
                    Intent::LayerSolo(_) => Intent::LayerSolo(index),
                    Intent::LayerRetry(_) => Intent::LayerRetry(index),
                    Intent::LayerRemove(_) => Intent::LayerRemove(index),
                    action => {
                        self.subtitle_index = index as usize + 1;
                        self.select_caption();
                        action
                    }
                }
            }
        })
    }

    pub(in crate::app) fn intent(&mut self, intent: Intent) {
        // All drained intents run contiguously, without observing the worker
        // between them. This also releases rejected/coalesced/stale barriers.
        self.thumbnail_mailbox_pending = false;
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.admit_inspection(false);
        }
        if let Intent::Bound {
            session,
            target,
            action,
        } = intent
        {
            if session.0 != self.delivery.accepted_key().session {
                self.error = Some(key::MESSAGES_PLAYBACK_CONTROL_TARGETS_REPLACED_SOURCE.into());
                return;
            }
            match self.resolve_bound(target, *action) {
                Some(action) => self.intent(action),
                None => {
                    self.error = Some(key::MESSAGES_PLAYBACK_CONTROL_TARGET_REMOVED_CHOOSE.into())
                }
            };
            return;
        }
        if matches!(intent, Intent::QueueBusy) {
            self.error = Some(key::MESSAGES_PLAYBACK_CONTROLS_BUSY_ONE_GESTURE.into());
            return;
        }
        if let Intent::InputError(error) = intent {
            self.error = Some(error.into());
            return;
        }
        self.thumbnail_before_intent(&intent);
        match &intent {
            Intent::ThumbnailHover(value) => {
                if !self.shutdown
                    && value.is_finite()
                    && let Some(bridge) = &mut self.thumbnails
                    && bridge.binding().is_some()
                {
                    let _ = bridge.hover(f64::from(*value));
                }
                return;
            }
            Intent::ThumbnailLeave => return,
            Intent::ThumbnailClear => {
                if !self.shutdown
                    && let Some(bridge) = &mut self.thumbnails
                {
                    match bridge.clear() {
                        Ok(()) => {}
                        Err(error) => {
                            self.thumbnail_error =
                                Some(error.to_string().chars().take(192).collect())
                        }
                    }
                }
                return;
            }
            _ => {}
        }
        if matches!(intent, Intent::Close) {
            self.replace(true);
            return;
        }
        if self.shutdown {
            return;
        }
        if let Intent::TransportPreferences(value) = intent {
            self.request_transport_settings(Some(value));
            return;
        }
        if matches!(intent, Intent::TransportReset) {
            self.request_transport_settings(None);
            return;
        }
        if let Intent::TransportAction(action) = intent {
            self.relative_transport_action(action);
            return;
        }
        if let Intent::Playlist(command) = intent {
            self.playlist_command(command);
            return;
        }
        if let Intent::OpenSource(target) = intent {
            self.playlist_open = None;
            if let Some(playlist) = self.playlist.as_mut() {
                playlist.detach_open();
            }
            self.replace_target(false, Some(target));
            let session = SessionId(self.delivery.accepted_key().session);
            self.playlist_play_after_open = self.play_chosen.then_some(session);
            return;
        }
        if matches!(intent, Intent::Stop) {
            self.stop();
            return;
        }
        if matches!(intent, Intent::Open) {
            if self.target.is_none() {
                self.error = Some(key::MESSAGES_PLAYBACK_OPEN_LOCAL_SOURCE_BEFORE.into());
                return;
            }
            let stopped = self.film_stopped().is_some();
            self.replace(false);
            if stopped {
                let session = SessionId(self.delivery.accepted_key().session);
                self.playlist_play_after_open = self.play_chosen.then_some(session);
            }
            return;
        }
        // A film that broke off starts again only when its file is opened again.
        if matches!(intent, Intent::TogglePlay) && self.film_stopped().is_some() {
            self.intent(Intent::Open);
            return;
        }
        if !self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.phase == LivePhase::Ready)
        {
            return;
        }
        if matches!(&intent,Intent::Seek(v)|Intent::MasterGain(v)|Intent::TrackGain(_,v)|Intent::CaptionOffset(v)|Intent::CaptionSize(v)|Intent::CaptionOutline(v)|Intent::CaptionPart(_,v) if !v.is_finite())
        {
            self.error = Some(key::MESSAGES_PLAYBACK_CONTROL_VALUE_MUST_FINITE.into());
            return;
        }
        match intent {
            Intent::TogglePlay => {
                let desired_paused = !self.desired_paused;
                if let Some(request) = self.queue(if desired_paused {
                    LiveAction::Pause
                } else {
                    LiveAction::Play
                }) {
                    self.desired_paused = desired_paused;
                    self.play_request = Some(request);
                    self.note_window_transport_admitted(desired_paused);
                    self.consume_manual_eos();
                }
            }
            Intent::Recover => {
                self.queue(LiveAction::RecoverOutput);
            }
            Intent::Seek(value) if value.is_finite() => {
                if let Some(duration) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.timeline.as_ref())
                    .and_then(|t| t.duration)
                {
                    let target = duration.mul_f64(f64::from(value.clamp(0.0, 1.0)));
                    self.request_seek(target, duration);
                }
            }
            Intent::MasterGain(value) => {
                if let Some(gain) = percent(value) {
                    self.set_master_control(gain, self.master_muted);
                }
            }
            Intent::MasterMute => {
                self.set_master_control(self.master_gain, !self.master_muted);
            }
            Intent::TrackGain(index, value) => {
                if let (Ok(index), Some(gain)) = (usize::try_from(index), percent(value))
                    && let Some(track) = self.audio.get(index)
                {
                    self.set_track_control(index, gain, track.muted);
                }
            }
            Intent::TrackMute(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(track) = self.audio.get(index)
                {
                    self.set_track_control(index, track.gain, !track.muted);
                }
            }
            Intent::Rate(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(rate) = RATES.get(index)
                    // A key held at the end of the list must not start the change over.
                    && (index != self.rate_index || !self.pending_control(&Control::Rate))
                    && self
                        .tracked(LiveAction::Rate(*rate), Control::Rate)
                        .is_some()
                {
                    self.rate_index = index;
                    self.rate_reconcile = false;
                }
            }
            Intent::TrackEnable(index) => {
                if let Ok(index) = usize::try_from(index)
                    && index < self.audio.len()
                {
                    let id = self.audio[index].descriptor.id.clone();
                    let mut ids = self
                        .audio
                        .iter()
                        .filter(|t| t.enabled)
                        .map(|t| t.descriptor.id.clone())
                        .collect::<Vec<_>>();
                    if ids.contains(&id) {
                        ids.retain(|old| old != &id);
                    } else {
                        ids.push(id);
                    }
                    self.audio_selection(ids);
                }
            }
            Intent::AudioAll => {
                self.audio_selection(self.audio.iter().map(|t| t.descriptor.id.clone()).collect())
            }
            Intent::AudioNone => self.audio_selection(vec![]),
            Intent::AudioSolo(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(t) = self.audio.get(index)
                {
                    self.audio_selection(vec![t.descriptor.id.clone()]);
                }
            }
            Intent::AudioPolicyReapply => self.request_audio_policy(false),
            Intent::AudioPolicyResetOverride => self.request_audio_policy(true),
            Intent::CaptionEnabled => {
                if let Some(id) = self.focused_id() {
                    self.toggle_layer(id);
                } else {
                    self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                        settings.enabled = !settings.enabled;
                    });
                }
            }
            Intent::CaptionTrack(index) => {
                if let Ok(index) = usize::try_from(index)
                    && index <= self.subtitle_tracks.len().max(self.layers.len())
                {
                    self.subtitle_index = index;
                    self.select_caption();
                }
            }
            Intent::LayerEnable(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(layer) = self.layers.get(index)
                {
                    self.toggle_layer(layer.id.clone());
                }
            }
            Intent::LayerAll => self.layer_selection(self.selectable_layers().cloned().collect()),
            Intent::LayerNone => self.layer_selection(vec![]),
            Intent::LayerSolo(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(layer) = self.layers.get(index)
                    && !self.removing_layer(&layer.id)
                {
                    self.layer_selection(vec![layer.id.clone()]);
                }
            }
            Intent::LayerRemove(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(layer) = self.layers.get(index)
                {
                    let id = layer.id.clone();
                    if self.layer_action(
                        LiveAction::RemoveLayer(id.clone()),
                        Control::LayerRemoval(id.clone()),
                    ) {
                        self.cancel_external_retry(&id);
                    }
                }
            }
            Intent::LayerRetry(index) => {
                if let Ok(index) = usize::try_from(index)
                    && let Some(layer) = self.layers.get(index)
                {
                    let id = layer.id.clone();
                    if self.removing_layer(&id) {
                        return;
                    }
                    if let player_state::SubtitleSource::External(identity) = &layer.source {
                        self.pending_import = Some(ImportRequest {
                            session: self.snapshot.as_ref().unwrap().session,
                            path: identity.canonical_path.clone().into(),
                            reuse: Some(id),
                        });
                    } else {
                        self.layer_action(LiveAction::RetryLayer(id.clone()), Control::Layer(id));
                    }
                }
            }
            Intent::Import(path) => {
                if path.is_empty() || path.len() > 4096 {
                    self.error = Some(key::MESSAGES_PLAYBACK_IMPORT_PATH_MUST_CONTAIN.into());
                } else {
                    self.pending_import = Some(ImportRequest {
                        session: self.snapshot.as_ref().unwrap().session,
                        path: path.into(),
                        reuse: None,
                    });
                }
            }
            Intent::CaptionOffset(value) if value.is_finite() => {
                self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                    settings.offset_ms = value.round().clamp(-60_000.0, 60_000.0) as i64;
                });
            }
            Intent::CaptionOffsetStep(delta) => {
                self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                    settings.offset_ms = settings
                        .offset_ms
                        .saturating_add(i64::from(delta))
                        .clamp(-60_000, 60_000);
                });
            }
            Intent::CaptionSize(value) if value.is_finite() => {
                self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                    settings.style.font_size = Some(f64::from(value.clamp(12.0, 72.0)));
                });
            }
            Intent::CaptionOutline(value) if value.is_finite() => {
                self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                    settings.style.outline = Some(f64::from(value.clamp(0.0, 6.0)));
                });
            }
            Intent::CaptionColor(index) => {
                if let Some(color) = caption_look::COLORS.get(index as usize) {
                    self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                        settings.style.color = Some(*color);
                    });
                }
            }
            Intent::CaptionPart(part, value) => {
                self.edit_caption_settings(CaptionEdit::Settings, |settings| {
                    caption_look::change(&mut settings.style, part, value);
                });
            }
            Intent::CaptionReset => {
                let font_policy = if self.focused_id().is_some() {
                    CaptionSettings::default().font_policy
                } else {
                    Default::default()
                };
                self.edit_caption_settings(CaptionEdit::ResetStyle, |settings| {
                    settings.style = Default::default();
                    settings.font_policy = font_policy;
                });
            }
            Intent::CaptionResetTiming => {
                self.edit_caption_settings(CaptionEdit::ResetTiming, |settings| {
                    settings.offset_ms = 0;
                });
            }
            _ => {}
        }
    }

    pub(super) fn set_master_control(&mut self, gain: f64, muted: bool) {
        let action = LiveAction::Audio(AudioControl {
            track: None,
            gain,
            muted,
        });
        if self.tracked(action, Control::Audio(None)).is_some() {
            self.master_gain = gain;
            self.master_muted = muted;
        }
    }

    pub(super) fn set_track_control(&mut self, index: usize, gain: f64, muted: bool) {
        let track = self.audio[index].descriptor.id.clone();
        let action = LiveAction::Audio(AudioControl {
            track: Some(track.clone()),
            gain,
            muted,
        });
        if self.tracked(action, Control::Audio(Some(track))).is_some() {
            self.audio[index].gain = gain;
            self.audio[index].muted = muted;
        }
        // The row is two-way bound; repaint its accepted values even on refusal.
        self.models_dirty = true;
    }

    pub(in crate::app) fn flush(&mut self) {
        if !self.commands.is_pending() || !self.install_target() {
            return;
        }
        if let Some(active) = &self.active
            && !active.closing
        {
            // Never let completions that have not been observed overflow the native ring.
            // Its remaining slot is reserved for the out-of-band Close acknowledgement.
            let budget = COMPLETION_CAPACITY.saturating_sub(1 + self.in_flight.len());
            match self
                .commands
                .flush_native(&active.live, budget, self.profiler.request_timing())
            {
                Ok(sent) => self.in_flight.extend(sent),
                Err(error) => {
                    self.error = Some(with(
                        key::MESSAGES_PLAYBACK_CONTROL_MAILBOX,
                        &[&format_args!("{:?}", error)],
                    ))
                }
            }
        }
    }
}
