//! Private owner shortcut coordinator.
use super::*;
use crate::shortcut_command::{Capture, DispatchResult, Eligibility, Gesture, UiEffect};
use crate::words::{cut, key, with};
use player_core::shortcuts::{
    ActionId, ActionSupport, ShortcutPatch, ShortcutPreferences, TargetKind,
};

// The accepted endpoint for the speed list, never an incidental applied sample.
pub(super) fn validated_rate_target_index(
    snapshot: &PlaybackControlSnapshot,
    owner: SessionId,
    current: PresentationKey,
) -> Option<usize> {
    let playback = &snapshot.audio.playback;
    let timeline = playback.timeline.as_ref()?;
    let rate = snapshot.rate;
    if playback.phase != LivePhase::Ready
        || playback.session != owner
        || playback.source_identity.is_none()
        || timeline.key.session != owner
        || rate.key != Some(timeline.key)
        || key(timeline.key) != current
        || !rate.applied.is_finite()
        || !(0.1..=2.0).contains(&rate.applied)
        || rate.applied != timeline.rate
        || !rate.target.is_finite()
        || !RATES.contains(&rate.target)
    {
        return None;
    }
    let target = match (rate.phase, rate.active_request, rate.requested_target) {
        (RateTransitionPhase::Stable, None, None) if rate.applied == rate.target => rate.target,
        (RateTransitionPhase::Configured | RateTransitionPhase::Failed, None, None) => rate.target,
        _ => return None,
    };
    RATES.iter().position(|rate| *rate == target)
}

#[derive(Default)]
pub(super) struct ShortcutSettings {
    pub(super) committed: Option<ShortcutPreferences>,
    pub(super) revision: Option<u64>,
    pub(super) pending: Option<u64>,
    pub(super) generation: u64,
    pub(super) notice: Option<String>,
    cached: Option<Eligibility>,
    exhausted: bool,
}
impl State {
    fn bump_shortcut_generation(&mut self) {
        if let Some(next) = self.shortcut_settings.generation.checked_add(1) {
            self.shortcut_settings.generation = next;
        } else {
            self.shortcut_settings.exhausted = true;
            self.shortcut_feedback(key::MESSAGES_COUNTER_EXHAUSTED);
        }
    }
    pub(super) fn suspend_shortcuts(&mut self) {
        self.bump_shortcut_generation();
        self.shortcut_settings.cached = None;
    }
    fn can_toggle_layer(&self, id: &player_state::LayerId) -> bool {
        use player_engine::subtitle_layers::MAX_ENABLED;
        // Match enabled_layers without cloning IDs during the shortcut poll.
        // An imported layer may already own a slot before its native row arrives.
        if self.pending_control(&Control::LayerSelection) {
            return self
                .desired_layers
                .iter()
                .filter(|other| *other != id && !self.removing_layer(other))
                .count()
                < MAX_ENABLED;
        }
        self.layers
            .iter()
            .filter(|layer| {
                layer.settings.enabled && &layer.id != id && !self.removing_layer(&layer.id)
            })
            .count()
            < MAX_ENABLED
    }
    pub(super) fn shortcut_snapshot(&mut self) -> Eligibility {
        let ready = self.ready()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.session.0 == self.delivery.accepted_key().session)
            && self
                .active
                .as_ref()
                .is_none_or(|a| !a.closing && a.session.0 == self.delivery.accepted_key().session);
        let occurrence = self.playlist.as_ref().and_then(|runtime| {
            runtime
                .playlist()
                .current()
                .and_then(|current| runtime.playlist().token(current.id()))
        });
        let capture = Capture {
            session: ready.then_some(SessionId(self.delivery.accepted_key().session)),
            audio: None,
            layer: if ready { self.focused_id() } else { None },
            occurrence,
        };
        let layer_available = capture
            .layer
            .as_ref()
            .is_some_and(|id| !self.removing_layer(id));
        let mut available = std::collections::BTreeSet::new();
        if !self.shutdown
            && !self.shortcut_settings.exhausted
            && self.shortcut_settings.committed.is_some()
        {
            for &action in ActionId::all() {
                let spec = action.spec();
                if spec.support == ActionSupport::Deferred {
                    continue;
                }
                let enabled = match action {
                    ActionId::ClosePlayer
                    | ActionId::AudioPanel
                    | ActionId::SubtitlePanel
                    | ActionId::PlaylistDetachDock
                    | ActionId::LoopVideo
                    | ActionId::LoopPlaylist
                    | ActionId::FullscreenToggle
                    | ActionId::ExitFullscreen
                    | ActionId::OpenFile
                    | ActionId::ImportSubtitle
                    | ActionId::SettingsOpen
                    | ActionId::DiagnosticsOpen => true,
                    ActionId::ThumbnailClear => self.thumbnails.is_some(),
                    ActionId::Stop => self.target.is_some(),
                    ActionId::RateDecrease
                    | ActionId::RateIncrease
                    | ActionId::VolumeDecrease
                    | ActionId::VolumeIncrease => {
                        ready
                            && self
                                .increment_settings
                                .committed
                                .is_some_and(|preferences| preferences.validate().is_ok())
                    }
                    ActionId::PlaylistNext | ActionId::PlaylistPrevious => {
                        ready
                            && (self.playlist.as_ref())
                                .is_some_and(|runtime| !runtime.playlist().entries().is_empty())
                    }
                    ActionId::PlaylistDetails | ActionId::PlaylistRemove => {
                        ready && capture.occurrence.is_some()
                    }
                    ActionId::SeekBackward
                    | ActionId::SeekForward
                    | ActionId::SeekLargeBackward
                    | ActionId::SeekLargeForward => {
                        ready
                            && self.transport_preferences.is_some()
                            && self
                                .snapshot
                                .as_ref()
                                .and_then(|s| s.timeline.as_ref())
                                .and_then(|t| t.duration)
                                .is_some_and(|d| !d.is_zero())
                    }
                    ActionId::SubtitleAll => {
                        ready
                            && self.selectable_layers().count()
                                <= player_engine::subtitle_layers::MAX_ENABLED
                    }
                    ActionId::SubtitleLayerToggle => {
                        layer_available
                            && capture
                                .layer
                                .as_ref()
                                .is_some_and(|id| self.can_toggle_layer(id))
                    }
                    ActionId::AudioPolicyReapply | ActionId::AudioPolicyResetOverride => {
                        ready
                            && self.storage.is_some()
                            && self
                                .snapshot
                                .as_ref()
                                .is_some_and(|s| s.source_identity.is_some())
                    }
                    _ => match spec.target {
                        TargetKind::AudioTrack => false,
                        TargetKind::SubtitleLayer => layer_available,
                        TargetKind::PlaylistItem => ready && capture.occurrence.is_some(),
                        _ => ready,
                    },
                };
                if enabled {
                    available.insert(action);
                }
            }
        }
        let mut next = Eligibility {
            preferences: if self.shortcut_settings.exhausted || self.shutdown {
                None
            } else {
                self.shortcut_settings.committed.clone()
            },
            revision: self.shortcut_settings.revision.unwrap_or(0),
            generation: self.shortcut_settings.generation,
            available,
            capture,
        };
        let changed = self.shortcut_settings.cached.as_ref().is_none_or(|old| {
            old.preferences != next.preferences
                || old.revision != next.revision
                || old.available != next.available
                || old.capture != next.capture
        });
        if changed {
            self.bump_shortcut_generation();
            next.generation = self.shortcut_settings.generation;
        }
        if self.shortcut_settings.exhausted {
            next.preferences = None;
            next.available.clear();
        }
        self.shortcut_settings.cached = Some(next.clone());
        next
    }
    pub(super) fn dispatch_shortcut(&mut self, gesture: Gesture) -> DispatchResult {
        use ActionId::*;
        let live = self.shortcut_snapshot();
        if gesture.generation != live.generation
            || gesture.revision != live.revision
            || gesture.capture.session != live.capture.session
            || gesture.capture.layer != live.capture.layer
            || gesture.capture.occurrence != live.capture.occurrence
        {
            return DispatchResult::Stale;
        }
        let action = gesture.action;
        if action.spec().support == ActionSupport::Deferred {
            return DispatchResult::Unavailable;
        }
        let explicit_audio = live.preferences.is_some()
            && !self.shortcut_settings.exhausted
            && gesture.capture.session.is_some()
            && matches!(action, AudioTrackToggle | AudioTrackMute | AudioTrackSolo)
            && gesture
                .capture
                .audio
                .as_ref()
                .is_some_and(|id| self.audio.iter().any(|t| &t.descriptor.id == id))
            && self.ready();
        if !live.available.contains(&action) && !explicit_audio {
            return if matches!(
                action.spec().target,
                TargetKind::AudioTrack | TargetKind::SubtitleLayer | TargetKind::PlaylistItem
            ) && match action.spec().target {
                TargetKind::AudioTrack => gesture.capture.audio.is_none(),
                TargetKind::SubtitleLayer => gesture.capture.layer.is_none(),
                TargetKind::PlaylistItem => gesture.capture.occurrence.is_none(),
                _ => false,
            } {
                DispatchResult::MissingTarget
            } else {
                DispatchResult::Unavailable
            };
        }
        match action {
            AudioPanel => return DispatchResult::Ui(UiEffect::ToggleAudioPanel),
            SubtitlePanel => return DispatchResult::Ui(UiEffect::ToggleSubtitlePanel),
            PlaylistDetachDock => return DispatchResult::Ui(UiEffect::TogglePlaylistApart),
            LoopVideo => return DispatchResult::Ui(UiEffect::ToggleVideoLoop),
            LoopPlaylist => return DispatchResult::Ui(UiEffect::TogglePlaylistLoop),
            MarkAdd | ChapterPrevious | ChapterNext => {
                let done = match action {
                    MarkAdd => self.add_mark(),
                    _ => self.step_chapter(action == ChapterNext),
                };
                return match done {
                    true => DispatchResult::Submitted,
                    false => DispatchResult::Busy,
                };
            }
            Stop => {
                self.intent(Intent::Stop);
                return DispatchResult::Submitted;
            }
            FullscreenToggle => return DispatchResult::Ui(UiEffect::ToggleFullscreen),
            ExitFullscreen => return DispatchResult::Ui(UiEffect::ExitFullscreen),
            OpenFile => return DispatchResult::Ui(UiEffect::OpenFile),
            ImportSubtitle => return DispatchResult::Ui(UiEffect::ImportSubtitle),
            SettingsOpen => return DispatchResult::Ui(UiEffect::OpenSettings),
            DiagnosticsOpen => return DispatchResult::Ui(UiEffect::ToggleDiagnostics),
            ClosePlayer => {
                self.intent(Intent::Close);
                return DispatchResult::Submitted;
            }
            _ => {}
        }
        let layer = gesture.capture.layer.clone();
        let audio = gesture.capture.audio.clone();
        let relative_rate = if matches!(action, RateDecrease | RateIncrease) {
            // Count from the speed shown, the last one chosen. The player takes a press only at
            // the next flush and reports it only once it is heard.
            let Some(index) = self.increment_settings.committed.and_then(|preferences| {
                preferences
                    .rate_target_index(self.rate_index, action == RateIncrease)
                    .ok()
            }) else {
                return DispatchResult::Unavailable;
            };
            Some(index)
        } else {
            None
        };
        let relative_gain = if matches!(action, VolumeDecrease | VolumeIncrease) {
            let Some(gain) = self.increment_settings.committed.and_then(|preferences| {
                preferences
                    .volume_target(self.master_gain, action == VolumeIncrease)
                    .ok()
            }) else {
                return DispatchResult::Unavailable;
            };
            Some((gain * 100.0) as f32)
        } else {
            None
        };
        let intent = match action {
            TogglePlay => Intent::TogglePlay,
            SeekBackward => Intent::TransportAction(TransportAction::SeekBackward),
            SeekForward => Intent::TransportAction(TransportAction::SeekForward),
            SeekLargeBackward => Intent::TransportAction(TransportAction::SeekLargeBackward),
            SeekLargeForward => Intent::TransportAction(TransportAction::SeekLargeForward),
            RateDecrease | RateIncrease => Intent::Rate(relative_rate.unwrap() as i32),
            RateReset => Intent::Rate(4),
            VolumeDecrease | VolumeIncrease => Intent::MasterGain(relative_gain.unwrap()),
            MasterMute => Intent::MasterMute,
            AudioAll => Intent::AudioAll,
            AudioNone => Intent::AudioNone,
            AudioPolicyReapply => Intent::AudioPolicyReapply,
            AudioPolicyResetOverride => Intent::AudioPolicyResetOverride,
            AudioTrackToggle => Intent::TrackEnable(0),
            AudioTrackMute => Intent::TrackMute(0),
            AudioTrackSolo => Intent::AudioSolo(0),
            SubtitleAll => Intent::LayerAll,
            SubtitleNone => Intent::LayerNone,
            SubtitleLayerToggle => Intent::LayerEnable(0),
            SubtitleLayerSolo => Intent::LayerSolo(0),
            SubtitleLayerRetry => Intent::LayerRetry(0),
            SubtitleLayerRemove => Intent::LayerRemove(0),
            SubtitleOffsetBackward => Intent::CaptionOffsetStep(-100),
            SubtitleOffsetForward => Intent::CaptionOffsetStep(100),
            SubtitleTimingReset => Intent::CaptionResetTiming,
            SubtitleStyleReset => Intent::CaptionReset,
            PlaylistNext => Intent::Playlist(PlaylistCommand::Next),
            PlaylistPrevious => Intent::Playlist(PlaylistCommand::Previous),
            PlaylistDetails => Intent::Playlist(PlaylistCommand::Details(
                gesture.capture.occurrence.as_ref().unwrap().id().clone(),
            )),
            PlaylistRemove => Intent::Playlist(PlaylistCommand::Remove(
                gesture.capture.occurrence.as_ref().unwrap().id().clone(),
            )),
            ThumbnailClear => Intent::ThumbnailClear,
            _ => return DispatchResult::Unavailable,
        };
        let target = match action.spec().target {
            TargetKind::AudioTrack => Target::Audio(audio.unwrap()),
            TargetKind::SubtitleLayer => Target::Layer(layer.clone().unwrap()),
            _ => Target::Global,
        };
        let preview = match action {
            TogglePlay => Some(if self.desired_paused {
                LiveAction::Play
            } else {
                LiveAction::Pause
            }),
            SeekBackward | SeekForward | SeekLargeBackward | SeekLargeForward => {
                Some(LiveAction::Seek(Duration::ZERO))
            }
            RateDecrease | RateIncrease => Some(LiveAction::Rate(RATES[relative_rate.unwrap()])),
            RateReset => Some(LiveAction::Rate(1.0)),
            VolumeDecrease | VolumeIncrease => Some(LiveAction::Audio(AudioControl {
                track: None,
                gain: percent(relative_gain.unwrap()).unwrap(),
                muted: self.master_muted,
            })),
            MasterMute => Some(LiveAction::Audio(AudioControl {
                track: None,
                gain: self.master_gain,
                muted: !self.master_muted,
            })),
            AudioTrackMute => Some(LiveAction::Audio(AudioControl {
                track: gesture.capture.audio.clone(),
                gain: 1.0,
                muted: true,
            })),
            AudioAll | AudioNone | AudioTrackToggle | AudioTrackSolo => {
                Some(LiveAction::SelectAudio(InitialAudio::Selected(vec![])))
            }
            SubtitleAll | SubtitleNone | SubtitleLayerToggle | SubtitleLayerSolo => {
                Some(LiveAction::EnableSelection(vec![]))
            }
            SubtitleLayerRemove => layer.clone().map(LiveAction::RemoveLayer),
            SubtitleLayerRetry => layer.clone().map(LiveAction::RetryLayer),
            SubtitleTimingReset => layer.clone().map(LiveAction::ResetTiming),
            SubtitleStyleReset => layer.clone().map(LiveAction::ResetStyle),
            SubtitleOffsetBackward | SubtitleOffsetForward => {
                layer.clone().map(|id| LiveAction::LayerSettings {
                    id,
                    settings: self.captions.clone(),
                })
            }
            _ => None,
        };
        if preview.as_ref().is_some_and(|action| {
            !self.commands.can_accept(action)
                || (relative_gain.is_some() && self.gain_reservation_full(action))
        }) {
            return DispatchResult::Busy;
        }
        let intent = if let Some(session) = gesture.capture.session {
            Intent::Bound {
                session,
                target,
                action: Box::new(intent),
            }
        } else {
            intent
        };
        self.intent(intent);
        DispatchResult::Submitted
    }
    pub(super) fn sync_shortcut_settings(
        &mut self,
        status: &crate::state_worker::ShortcutPreferencesPersistenceStatus,
    ) {
        if let Some(preferences) = &status.shortcut_preferences {
            if self
                .shortcut_settings
                .revision
                .is_none_or(|revision| status.shortcut_revision >= revision)
            {
                self.shortcut_settings.committed = Some(preferences.clone());
                self.shortcut_settings.revision = Some(status.shortcut_revision);
            }
        } else if self.shortcut_settings.committed.is_none()
            && let Some(error) = &status.playback.playback.playback.error
        {
            self.shortcut_feedback(&with(
                key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_UNAVAILABLE_BECAUSE,
                &[&error],
            ));
        }
        if let Some(ticket) = self.shortcut_settings.pending {
            if status
                .shortcut_rejection
                .as_ref()
                .is_some_and(|(rejected, _)| *rejected == ticket)
            {
                let message = &status.shortcut_rejection.as_ref().unwrap().1;
                self.shortcut_settings.pending = None;
                self.shortcut_feedback(&with(
                    key::MESSAGES_SHORTCUTS_SHORTCUT_REJECTED,
                    &[&message],
                ));
            } else if status.shortcut_revision == ticket && status.shortcut_preferences.is_some() {
                self.shortcut_settings.pending = None;
                self.shortcut_feedback(key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_SAVED);
            } else if let Some(error) = &status.playback.playback.playback.error {
                self.shortcut_feedback(&with(
                    key::MESSAGES_SHORTCUTS_SHORTCUT_SAVE_PENDING_BECAUSE,
                    &[&error],
                ));
            }
        }
    }
    pub(super) fn request_shortcut_patch(&mut self, patch: ShortcutPatch) {
        if !self.shortcut_settings_editable() {
            self.shortcut_feedback(key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_STORAGE_UNAVAILABLE);
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.shortcut_feedback(key::MESSAGES_COUNTER_EXHAUSTED);
            return;
        };
        match self
            .storage
            .as_ref()
            .unwrap()
            .patch_shortcuts(ticket, patch)
        {
            Ok(()) => {
                self.storage_next = next;
                self.shortcut_settings.pending = Some(ticket);
                self.shortcut_feedback(key::MESSAGES_SHORTCUTS_SHORTCUT_SAVE_PENDING);
            }
            Err(error) => self.shortcut_feedback(&with(
                key::MESSAGES_SHORTCUTS_SHORTCUT_REQUEST_REJECTED,
                &[&format_args!("{:?}", error)],
            )),
        }
    }
    pub(super) fn shortcut_summary(&self) -> String {
        format!(
            "{}{}",
            self.shortcut_settings.notice.as_deref().unwrap_or(
                if self.shortcut_settings.committed.is_some() {
                    key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_READY
                } else {
                    key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_UNAVAILABLE
                }
            ),
            if self.shortcut_settings.pending.is_some() {
                format!(" · {}", key::WORDS_SAVING)
            } else {
                String::new()
            }
        )
    }
    pub(super) fn shortcut_settings_editable(&self) -> bool {
        !self.shutdown
            && self.shortcut_settings.committed.is_some()
            && self.storage.as_ref().is_some_and(|worker| {
                let status = worker.status_with_shortcuts();
                status.playback.playback.playback.ready
                    && !status.playback.playback.playback.closed
                    && status.shortcut_preferences.is_some()
            })
    }
    pub(super) fn shortcut_feedback(&mut self, message: &str) {
        self.shortcut_settings.notice = Some(cut(message, 180));
    }
    pub(super) fn shortcut_committed(&self) -> Option<&ShortcutPreferences> {
        self.shortcut_settings.committed.as_ref()
    }
}

pub(super) mod increment_frontend;

pub(super) mod increments;
pub(super) mod shortcut_frontend;
