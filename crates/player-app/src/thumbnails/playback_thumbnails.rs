//! Application-lifetime, nonjoining playback thumbnail coordinator.
#![forbid(unsafe_code)]

mod cache_history;
mod derived_clear;
mod expiry;
mod media_clear;
mod prune;

use crate::playback_playlist::PlaylistPosterDescriptor;
use player_cache::CacheOptions;
use player_core::thumbnail_policy::{GenerationMode, GenerationPolicy, ThumbnailPreferences};
use player_engine::live_contracts::ThumbnailMetadata;
use player_state::{ItemId, SourceIdentity};
use player_thumbnails::{
    RgbImage, Strip,
    client::{
        Client, ClientError, ClientState, DiagnosticsSnapshot, Entry, Snapshot,
        SpeculativePageBudget,
    },
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackThumbnailMode {
    PlaybackAware,
    DiagnosticUnlimited,
}

#[derive(Clone, Debug)]
pub struct PlaybackThumbnailContext {
    pub session_id: u64,
    pub revision: u64,
    pub item_id: Option<ItemId>,
    pub metadata: Option<ThumbnailMetadata>,
    pub phase_ready: bool,
    pub native_paused_settled: bool,
    pub native_playing_confirmed: bool,
    pub ended: bool,
    pub command_pending: bool,
    pub caption_preparation_busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailBinding {
    pub session_id: u64,
    pub item_id: Option<ItemId>,
    pub source: SourceIdentity,
    pub duration_ns: u64,
    pub video_ordinal: u32,
    pub entry_id: u64,
}

#[derive(Clone, Debug)]
pub struct PlaybackThumbnailView {
    pub binding: ThumbnailBinding,
    pub snapshot: Snapshot,
    authority: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct PlaylistPosterRow {
    pub(crate) token: player_state::playlist::EntryToken,
    pub(crate) entry_id: Option<u64>,
    pub(crate) state: player_thumbnails::client::SlotState,
    pub(crate) image: Option<Arc<player_thumbnails::RgbImage>>,
}

#[derive(Clone, Debug)]
pub(crate) struct PlaylistPosterView {
    pub(crate) rows: Vec<PlaylistPosterRow>,
    authority: u64,
    snapshot: Snapshot,
}

pub struct PlaybackThumbnails {
    client: Client,
    cache_parent: PathBuf,
    cache_owner: Arc<()>,
    binding: Option<Arc<ThumbnailBinding>>,
    episode: EpisodeIdentity,
    entry_counter: u64,
    authority: u64,
    display_enabled: bool,
    gate: ContextGate,
    policy: PagePolicy,
    preferences: Option<ThumbnailPreferences>,
    current_preview_demand: bool,
    input: PolicyInput,
    closing: bool,
    failure: Option<String>,
    window: Vec<PlaylistPosterDescriptor>,
    window_ids: Vec<Option<u64>>,
    admitted: Vec<Entry>,
    occurrences: Vec<(PlaylistPosterDescriptor, u64)>,
    current_playlist_token: Option<player_state::playlist::EntryToken>,
    current_token_authoritative: bool,
    prune: Option<player_jobs::PruneId>,
    expiry: Option<player_jobs::ExpiryId>,
    media_clear: Option<u64>,
    /// The player shows what the strip has made. The timeline pages of `client` stay unused then.
    pub(crate) swift: bool,
    strip: Option<Strip>,
    /// Their decoders are still closing.
    old_strips: Vec<Strip>,
    pointer_ns: Option<u64>,
}

impl PlaybackThumbnails {
    pub fn start_with_admission_limits(
        options: CacheOptions,
        mode: PlaybackThumbnailMode,
    ) -> Result<Self, ClientError> {
        Self::start_owner(options, mode, true)
    }

    pub fn request_capacity_limits(
        &self,
        limits: player_cache::Limits,
    ) -> Result<player_jobs::CapacityId, player_jobs::CapacitySubmitError> {
        self.client.request_capacity_limits(limits)
    }
    pub fn cancel_capacity_limits(
        &self,
        id: player_jobs::CapacityId,
    ) -> player_core::jobs::CancelDisposition {
        self.client.cancel_capacity_limits(id)
    }
    pub fn capacity_status(
        &self,
        id: player_jobs::CapacityId,
    ) -> Option<player_jobs::CacheControlStatus> {
        self.client.capacity_status(id)
    }
    pub fn take_capacity_result(
        &self,
        id: player_jobs::CapacityId,
    ) -> Option<player_jobs::CapacityResult> {
        self.client.take_capacity_result(id)
    }
    pub(crate) fn set_capacity_admission_paused(&self, paused: bool) -> Result<(), ClientError> {
        self.client.set_capacity_admission_paused(paused)?;

        Ok(())
    }

    pub(crate) fn current_media_usage(
        &self,
        source: &player_state::SourceIdentity,
    ) -> player_thumbnails::client::CurrentMediaUsage {
        if self.closing || self.failure.is_some() {
            return player_thumbnails::client::CurrentMediaUsage::Unavailable(
                player_thumbnails::client::MediaUsageUnavailable::OwnerUnavailable,
            );
        }
        self.client.current_media_usage(source)
    }
    pub(crate) fn prepared_media(&self) -> (Vec<(player_state::SourceIdentity, u64)>, usize) {
        self.client.prepared_media()
    }
    pub(crate) fn current_media_usage_is_current(
        &self,
        usage: &player_thumbnails::client::IndexedMediaUsage,
    ) -> bool {
        !self.closing && self.failure.is_none() && self.client.current_media_usage_is_current(usage)
    }
    /// Explicit sampled latest-clear facts from the existing Client.
    pub fn cache_control_diagnostics(&self) -> player_thumbnails::client::CacheControlDiagnostics {
        self.client.cache_control_diagnostics()
    }

    /// Approximate pathless observations from this existing Client/Background.
    pub fn background_diagnostics(&self) -> player_thumbnails::client::BackgroundDiagnostics {
        self.client.background_diagnostics()
    }

    pub(crate) fn is_starting(&self) -> bool {
        self.client.is_starting()
    }

    pub(crate) fn foreground_jobs_pending(&self) -> bool {
        self.client.foreground_jobs_pending()
    }

    pub(crate) fn cache_cleanup_observation(
        &self,
    ) -> player_thumbnails::client::ClientCacheCleanupObservation {
        self.client.cache_cleanup_observation()
    }

    pub(crate) fn set_playlist_window(
        &mut self,
        rows: Vec<PlaylistPosterDescriptor>,
    ) -> Result<(), ClientError> {
        if self.closing {
            return Err(ClientError::Closed);
        }
        if rows.len() > 16
            || rows.iter().enumerate().any(|(index, row)| {
                !valid_descriptor(row, &self.cache_parent)
                    || rows[..index]
                        .iter()
                        .any(|previous| previous.token == row.token)
            })
        {
            return Err(ClientError::Invalid("invalid playlist poster window"));
        }
        if self.window == rows {
            return Ok(());
        }
        self.bump_authority()?;
        self.window = rows;
        self.rebuild_window(true)
    }
    pub(crate) fn playlist_view(&self) -> Option<PlaylistPosterView> {
        if self.closing || self.failure.is_some() {
            return None;
        }
        let snapshot = self.client.snapshot();
        if snapshot.state != ClientState::Ready || snapshot.failure.is_some() {
            return None;
        }
        let rows = self
            .window
            .iter()
            .zip(&self.window_ids)
            .map(|(descriptor, entry_id)| {
                let poster =
                    entry_id.and_then(|id| snapshot.posters.iter().find(|poster| poster.id == id));
                PlaylistPosterRow {
                    token: descriptor.token.clone(),
                    entry_id: *entry_id,
                    state: poster.map_or(
                        player_thumbnails::client::SlotState::Unavailable,
                        |poster| poster.state,
                    ),
                    image: poster.and_then(|poster| poster.image.clone()),
                }
            })
            .collect();
        Some(PlaylistPosterView {
            rows,
            authority: self.authority,
            snapshot,
        })
    }
    pub(crate) fn is_playlist_current(&self, view: &PlaylistPosterView) -> bool {
        if self.closing
            || self.failure.is_some()
            || view.authority != self.authority
            || view.rows.len() != self.window.len()
            || !view
                .rows
                .iter()
                .zip(&self.window)
                .zip(&self.window_ids)
                .all(|((row, descriptor), id)| row.token == descriptor.token && row.entry_id == *id)
        {
            return false;
        }
        let current = self.client.snapshot();
        current.state == ClientState::Ready
            && current.failure.is_none()
            && current.revision == view.snapshot.revision
            && self.client.is_current(&view.snapshot)
            && view.rows.iter().all(|row| match row.entry_id {
                None => row.image.is_none(),
                Some(id) => current
                    .posters
                    .iter()
                    .find(|poster| poster.id == id)
                    .is_some_and(|poster| {
                        poster.state == row.state
                            && same_image(poster.image.as_ref(), row.image.as_ref())
                    }),
            })
    }
    pub(crate) fn set_current_playlist_token(
        &mut self,
        token: Option<player_state::playlist::EntryToken>,
    ) -> Result<(), ClientError> {
        if self.closing {
            return Err(ClientError::Closed);
        }
        if self.current_token_authoritative && self.current_playlist_token == token {
            return Ok(());
        }
        self.bump_authority()?;
        self.current_token_authoritative = true;
        self.current_playlist_token = token;
        self.rebuild_window(true)
    }
    pub fn start(options: CacheOptions, mode: PlaybackThumbnailMode) -> Result<Self, ClientError> {
        Self::start_owner(options, mode, false)
    }
    fn start_owner(
        options: CacheOptions,
        mode: PlaybackThumbnailMode,
        admission_limits: bool,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_verification(options, mode, admission_limits, None)
    }
    fn start_owner_with_verification(
        options: CacheOptions,
        mode: PlaybackThumbnailMode,
        admission_limits: bool,
        verification: Option<player_jobs::VerifiedMigrationCopy>,
    ) -> Result<Self, ClientError> {
        if !valid_absolute_path(&options.parent) {
            return Err(ClientError::Invalid(
                "cache parent must be canonical and bounded",
            ));
        }
        let cache_parent = options.parent.clone();

        let start = if admission_limits {
            Client::start_with_admission_limits
        } else {
            Client::start_with_page_budget
        };
        let entries = Vec::new();
        let budget = SpeculativePageBudget::Admissions(0);
        let client = if let Some(proof) = verification {
            Client::start_verified_migration(options, entries, proof)
        } else {
            let client = start(options, entries, budget)?;
            Ok::<Client, ClientError>(client)
        }?;
        Ok(Self {
            client,
            cache_parent,
            cache_owner: Arc::new(()),
            binding: None,
            episode: EpisodeIdentity::default(),
            entry_counter: 0,
            authority: 1,
            display_enabled: false,
            gate: ContextGate::default(),
            policy: PagePolicy::new(mode),
            // Earlier public start APIs retain their explicit all-surface behavior.
            // The maintained owner sets committed preferences before adding entries.
            preferences: Some(ThumbnailPreferences {
                preview: GenerationPolicy {
                    mode: GenerationMode::Hybrid,
                    enabled: true,
                },
                timeline: GenerationPolicy {
                    mode: GenerationMode::Hybrid,
                    enabled: true,
                },
            }),
            current_preview_demand: true,
            input: PolicyInput::default(),
            closing: false,
            failure: None,
            window: Vec::new(),
            window_ids: Vec::new(),
            admitted: Vec::new(),
            occurrences: Vec::new(),
            current_playlist_token: None,
            current_token_authoritative: false,
            prune: None,
            expiry: None,
            media_clear: None,
            swift: false,
            strip: None,
            old_strips: Vec::new(),
            pointer_ns: None,
        })
    }

    /// Accept worker-owned metadata and settled-state evidence. Equal revisions
    /// service Client progress using the already accepted context, never new fields.
    pub fn observe(&mut self, context: PlaybackThumbnailContext) -> Result<(), ClientError> {
        if self.closing {
            return Ok(());
        }
        let snapshot = self.client.snapshot();
        if let Some(failure) = snapshot.failure {
            self.disable(&failure);
            return Err(ClientError::Start("thumbnail owner failed".into()));
        }
        if matches!(
            snapshot.state,
            ClientState::Failed | ClientState::Closing | ClientState::Exited
        ) {
            self.disable("thumbnail owner unavailable");
            return Err(ClientError::Closed);
        }
        if self.gate.accept(context.session_id, context.revision) {
            let candidate = if context.phase_ready {
                context.metadata.map(|metadata| ThumbnailBinding {
                    session_id: context.session_id,
                    item_id: context.item_id,
                    source: metadata.source,
                    duration_ns: metadata.duration_ns,
                    video_ordinal: metadata.video_ordinal,
                    entry_id: 0,
                })
            } else {
                None
            };
            if let Some(binding) = candidate.as_ref() {
                let source = Path::new(&binding.source.canonical_path);
                if !valid_absolute_path(source)
                    || binding.source.canonical_path.contains('\0')
                    || binding.duration_ns == 0
                    || binding.duration_ns > i64::MAX as u64
                    || binding.video_ordinal >= 128
                    || binding
                        .item_id
                        .as_ref()
                        .is_some_and(|id| id.0.len() > 4096 || id.0.contains('\0'))
                    || source_under_parent(source, &self.cache_parent)
                {
                    self.disable("thumbnail metadata outside safe source bounds");
                    return Err(ClientError::Invalid(
                        "thumbnail metadata outside safe source bounds",
                    ));
                }
            }
            if !same_binding(self.binding.as_deref(), candidate.as_ref()) {
                self.replace_binding(candidate)?;
            }
            self.input = PolicyInput {
                bound: self.binding.is_some(),
                ready: context.phase_ready,
                paused: context.native_paused_settled,
                playing: context.native_playing_confirmed,
                ended: context.ended,
                pending: context.command_pending,
                preparation: context.caption_preparation_busy,
                client_ready: false,
            };
            self.display_enabled = self.binding.is_some();
        }
        self.old_strips.retain(|strip| !strip.ended());
        if self.swift
            && self.input.playing
            && self.preferences.is_some_and(|p| p.timeline.prewarms())
        {
            self.open_strip();
        }
        let mut input = self.input;
        input.client_ready = !self.swift
            && self.client.snapshot().state == ClientState::Ready
            && self
                .preferences
                .is_some_and(|value| value.timeline.prewarms());
        input.pending |= self.gate.revoked;
        if let Some(budget) = self.policy.observe(input) {
            let result = self.client.set_page_budget(budget);
            self.checked(result)?;
        }
        Ok(())
    }

    /// Call before enqueuing an AV/caption command. This retains the poster,
    /// clears hover, and prevents a replayed paused observation from regranting.
    pub fn revoke_before_command(&mut self) -> Result<(), ClientError> {
        self.cancel_optional_prune();
        self.cancel_optional_expiry();
        if self.closing {
            return Err(ClientError::Closed);
        }
        self.gate.revoke();
        self.policy.revoke();
        self.bump_authority()?;
        let result = self
            .client
            .set_page_budget(SpeculativePageBudget::Admissions(0));
        self.checked(result)?;
        let result = self.client.hover(None);
        self.checked(result)
    }

    /// Retire the old worker session, including delayed higher revisions.
    pub fn invalidate_source(&mut self) -> Result<(), ClientError> {
        self.cancel_optional_media_clear();
        self.cancel_optional_prune();
        self.gate.retire_session();
        self.revoke_before_command()?;
        self.binding = None;
        self.input = PolicyInput::default();
        self.display_enabled = false;
        self.window.clear();
        self.window_ids.clear();
        self.admitted.clear();
        self.occurrences.clear();
        self.current_playlist_token = None;
        self.drop_strip();
        let result = self.client.replace(Vec::new());
        self.checked(result)
    }

    pub fn invalidate_display(&mut self) -> Result<(), ClientError> {
        self.revoke_before_command()?;
        self.display_enabled = false;
        Ok(())
    }

    /// Explicit hover remains available under zero speculative credits.
    pub fn hover(&mut self, normalized: f64) -> Result<(), ClientError> {
        if self.closing {
            return Err(ClientError::Closed);
        }
        if !self
            .preferences
            .is_some_and(|value| value.timeline.generates())
        {
            self.bump_authority()?;
            let result = self.client.hover(None);
            self.checked(result)?;
            return Err(ClientError::Invalid(
                "timeline thumbnail generation is disabled",
            ));
        }
        let target = self
            .binding
            .as_ref()
            .filter(|_| self.display_enabled)
            .and_then(|binding| normalized_target(normalized, binding.duration_ns));
        self.pointer_ns = target;
        if self.swift && target.is_some() {
            self.open_strip();
            if let Some(strip) = self.strip.as_ref().filter(|strip| !strip.failed()) {
                strip.aim(target);
                return Ok(());
            }
        }
        self.bump_authority()?;
        let result = self.client.hover(target);
        self.checked(result)?;
        if target.is_none() {
            return Err(ClientError::Invalid(
                "hover requires a finite pointer and current source",
            ));
        }
        Ok(())
    }
    pub fn leave(&mut self) -> Result<(), ClientError> {
        if self.closing {
            return Err(ClientError::Closed);
        }
        self.pointer_ns = None;
        if let Some(strip) = &self.strip {
            strip.aim(None);
        }
        self.bump_authority()?;
        let result = self.client.hover(None);
        self.checked(result)
    }
    /// At once, not with the next poll as the other commands: that is too late for a fast hand.
    pub(crate) fn point(&mut self, normalized: f64) {
        if self.swift && self.strip.is_some() {
            let _ = self.hover(normalized);
        }
    }
    /// The picture for the pointer, or the nearest one that is made already.
    pub(crate) fn swift_picture(&self) -> Option<Arc<RgbImage>> {
        let strip = self.strip.as_ref().filter(|_| self.display_enabled)?;
        Some(strip.nearest(self.pointer_ns?)?.1)
    }
    fn open_strip(&mut self) {
        // The one of the film before has to close its decoder first.
        if self.strip.is_some() || !self.old_strips.is_empty() || self.closing {
            return;
        }
        if let Some(binding) = &self.binding {
            self.strip = Strip::open(
                binding.source.clone(),
                binding.video_ordinal,
                binding.duration_ns,
                (self.preferences).is_some_and(|value| value.timeline.prewarms()),
            )
            .ok();
        }
    }
    fn drop_strip(&mut self) {
        self.pointer_ns = None;
        if let Some(strip) = self.strip.take() {
            strip.close();
            self.old_strips.push(strip);
        }
    }

    /// Clear retains the source and consumes this episode even if no page had
    /// yet been admitted. Owner completion cannot refill the allowance.
    pub fn clear(&mut self) -> Result<(), ClientError> {
        self.cancel_optional_prune();
        self.cancel_optional_expiry();
        if self.closing {
            return Err(ClientError::Closed);
        }
        self.bump_authority()?;
        self.policy.clear();
        let result = self
            .client
            .set_page_budget(SpeculativePageBudget::Admissions(0));
        self.checked(result)?;
        let result = self.client.clear();
        self.checked(result)
    }

    pub fn close(&mut self) {
        self.cancel_optional_media_clear();
        self.cancel_optional_prune();
        self.cancel_optional_expiry();
        if self.closing {
            return;
        }
        self.closing = true;
        self.drop_strip();
        self.display_enabled = false;
        self.binding = None;
        self.window.clear();
        self.window_ids.clear();
        self.admitted.clear();
        self.occurrences.clear();
        self.input = PolicyInput::default();
        self.gate.retire_session();
        self.policy.revoke();
        let _ = self
            .client
            .set_page_budget(SpeculativePageBudget::Admissions(0));
        self.client.close();
    }

    pub fn view(&self) -> Option<PlaybackThumbnailView> {
        if self.closing || self.failure.is_some() || !self.display_enabled {
            return None;
        }
        let binding = self.binding.as_ref()?;
        let snapshot = self.client.snapshot();
        if !usable_snapshot(&snapshot, binding.entry_id) {
            return None;
        }
        Some(PlaybackThumbnailView {
            binding: binding.as_ref().clone(),
            snapshot,
            authority: self.authority,
        })
    }

    /// Check twice around UI pixel conversion. Fences reject intent changes;
    /// exact Arc identity and revision reject superseded image publications.
    pub fn is_current(&self, view: &PlaybackThumbnailView) -> bool {
        if self.closing
            || self.failure.is_some()
            || !self.display_enabled
            || view.authority != self.authority
            || self.binding.as_deref() != Some(&view.binding)
            || !usable_snapshot(&view.snapshot, view.binding.entry_id)
        {
            return false;
        }
        let current = self.client.snapshot();
        usable_snapshot(&current, view.binding.entry_id)
            && current.revision == view.snapshot.revision
            && self.client.is_current(&view.snapshot)
            && same_image(
                current
                    .posters
                    .iter()
                    .find(|poster| poster.id == view.binding.entry_id)
                    .and_then(|poster| poster.image.as_ref()),
                view.snapshot
                    .posters
                    .iter()
                    .find(|poster| poster.id == view.binding.entry_id)
                    .and_then(|poster| poster.image.as_ref()),
            )
            && same_image(
                current.hover.image.as_ref(),
                view.snapshot.hover.image.as_ref(),
            )
    }
    pub fn binding(&self) -> Option<&ThumbnailBinding> {
        self.binding.as_deref()
    }
    pub fn diagnostics(&self) -> DiagnosticsSnapshot {
        self.client.diagnostics()
    }
    pub fn client_snapshot(&self) -> Snapshot {
        self.client.snapshot()
    }
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
    pub fn is_exited(&self) -> bool {
        self.client.snapshot().state == ClientState::Exited
            && self.old_strips.iter().all(Strip::ended)
    }

    fn replace_binding(
        &mut self,
        mut binding: Option<ThumbnailBinding>,
    ) -> Result<(), ClientError> {
        self.cancel_optional_media_clear();
        self.bump_authority()?;
        self.display_enabled = false;
        self.binding = None;
        self.drop_strip();
        if !self.current_token_authoritative {
            self.current_playlist_token = None;
        }
        self.policy.revoke();
        let result = self
            .client
            .set_page_budget(SpeculativePageBudget::Admissions(0));
        self.checked(result)?;
        if let Some(next) = binding.as_mut() {
            self.entry_counter = match next_entry(self.entry_counter) {
                Ok(value) => value,
                Err(error) => {
                    self.disable("thumbnail entry IDs exhausted");
                    return Err(error);
                }
            };
            next.entry_id = self.entry_counter;
        }
        self.binding = binding.map(Arc::new);
        self.rebuild_window(false)?;
        if self.episode.observe(self.binding.clone()) {
            self.policy.new_binding();
        }
        Ok(())
    }

    fn rebuild_window(&mut self, preserve_hover: bool) -> Result<(), ClientError> {
        let old_hover = if preserve_hover && self.binding.is_some() {
            self.client.snapshot().hover.requested_ns
        } else {
            None
        };
        if !self.current_token_authoritative
            && self.current_playlist_token.is_none()
            && let Some(binding) = self.binding.as_ref()
        {
            self.current_playlist_token = self
                .window
                .iter()
                .find(|row| {
                    Some(row.token.id()) == binding.item_id.as_ref()
                        && row.source == binding.source
                        && row.duration_ns == binding.duration_ns
                })
                .map(|row| row.token.clone());
        }
        let mut entries = Vec::with_capacity(16);
        if let Some(binding) = self.binding.as_ref() {
            entries.push(Entry {
                id: binding.entry_id,
                source: binding.source.clone(),
                duration_ns: binding.duration_ns,
                video_ordinal: binding.video_ordinal,
                label: "Current item".into(),
            });
        }
        let mut ids = Vec::with_capacity(self.window.len());
        for descriptor in &self.window {
            let current = self.binding.as_ref().filter(|binding| {
                self.current_playlist_token.as_ref() == Some(&descriptor.token)
                    && Some(descriptor.token.id()) == binding.item_id.as_ref()
                    && descriptor.source == binding.source
                    && descriptor.duration_ns == binding.duration_ns
            });
            if let Some(binding) = current {
                ids.push(Some(binding.entry_id));
                continue;
            }
            let unique_count = entries
                .iter()
                .enumerate()
                .filter(|(index, entry)| {
                    !entries[..*index]
                        .iter()
                        .any(|prior| same_entry_binding(prior, entry))
                })
                .count();
            let existing_binding = entries.iter().any(|entry| {
                entry.source == descriptor.source
                    && entry.duration_ns == descriptor.duration_ns
                    && entry.video_ordinal == descriptor.video_ordinal
            });
            if entries.len() == 16 || (!existing_binding && unique_count == 8) {
                ids.push(None);
                continue;
            }
            let existing = self
                .occurrences
                .iter()
                .find(|(old, _)| old == descriptor)
                .map(|(_, id)| *id);
            let id = if let Some(id) = existing {
                id
            } else {
                self.entry_counter = match next_entry(self.entry_counter) {
                    Ok(id) => id,
                    Err(error) => {
                        self.disable("thumbnail entry IDs exhausted");
                        return Err(error);
                    }
                };
                self.entry_counter
            };
            entries.push(Entry {
                id,
                source: descriptor.source.clone(),
                duration_ns: descriptor.duration_ns,
                video_ordinal: descriptor.video_ordinal,
                label: "Playlist item".into(),
            });
            ids.push(Some(id));
        }
        let unchanged = entries.len() == self.admitted.len()
            && entries
                .iter()
                .zip(&self.admitted)
                .all(|(a, b)| a.id == b.id && same_entry_binding(a, b));
        if !unchanged {
            let result = self.client.replace(entries.clone());
            self.checked(result)?;
        }
        self.admitted = entries;
        self.occurrences = self
            .window
            .iter()
            .zip(&ids)
            .filter_map(|(descriptor, id)| id.map(|id| (descriptor.clone(), id)))
            .collect();
        self.window_ids = ids;
        self.refresh_preview_demand()?;
        if let Some(binding) = self.binding.as_ref() {
            let result = self.client.activate(binding.entry_id);
            self.checked(result)?;
            if !unchanged
                && old_hover.is_some()
                && self
                    .preferences
                    .is_some_and(|value| value.timeline.generates())
            {
                let result = self.client.hover(old_hover);
                self.checked(result)?;
            }
        }
        Ok(())
    }

    fn refresh_preview_demand(&mut self) -> Result<(), ClientError> {
        let preferences = self.preferences.unwrap_or(ThumbnailPreferences::disabled());
        let ids = self
            .admitted
            .iter()
            .filter(|entry| {
                preferences.preview.generates()
                    && (preferences.preview.prewarms()
                        || self.window_ids.contains(&Some(entry.id))
                        || (self.current_preview_demand
                            && self
                                .binding
                                .as_ref()
                                .is_some_and(|binding| binding.entry_id == entry.id)))
            })
            .map(|entry| entry.id)
            .collect();
        let result = self.client.set_preview_demand(ids);
        self.checked(result)
    }

    fn bump_authority(&mut self) -> Result<(), ClientError> {
        match self.authority.checked_add(1) {
            Some(next) => {
                self.authority = next;
                Ok(())
            }
            None => {
                self.disable("thumbnail display IDs exhausted");
                Err(ClientError::IdExhausted)
            }
        }
    }
    fn checked(&mut self, result: Result<(), ClientError>) -> Result<(), ClientError> {
        if let Err(error) = result.as_ref() {
            self.disable(&error.to_string());
        }
        result
    }
    fn disable(&mut self, reason: &str) {
        if self.failure.is_none() {
            self.failure = Some(reason.chars().take(192).collect());
        }
        self.close();
    }
}

#[derive(Clone, Copy, Default)]
struct PolicyInput {
    bound: bool,
    ready: bool,
    paused: bool,
    playing: bool,
    ended: bool,
    pending: bool,
    preparation: bool,
    client_ready: bool,
}

struct PagePolicy {
    mode: PlaybackThumbnailMode,
    consumed: bool,
    last: SpeculativePageBudget,
}
impl PagePolicy {
    fn new(mode: PlaybackThumbnailMode) -> Self {
        Self {
            mode,
            consumed: false,
            last: SpeculativePageBudget::Admissions(0),
        }
    }
    fn observe(&mut self, input: PolicyInput) -> Option<SpeculativePageBudget> {
        let settled_playing = input.playing && !input.paused;
        let settled_paused = input.paused && !input.playing;
        let valid = input.bound && input.ready && !input.ended && !input.pending;
        if valid && settled_playing {
            self.consumed = false;
        }
        let allowed = valid && !input.preparation && input.client_ready;
        if self.mode == PlaybackThumbnailMode::DiagnosticUnlimited {
            return self.set(if allowed && (settled_paused || settled_playing) {
                SpeculativePageBudget::Unlimited
            } else {
                SpeculativePageBudget::Admissions(0)
            });
        }
        if !allowed || !settled_paused {
            return self.revoke();
        }
        if self.consumed {
            return None;
        }
        self.consumed = true;
        self.set(SpeculativePageBudget::Admissions(1))
    }
    fn new_binding(&mut self) {
        self.consumed = false;
        self.last = SpeculativePageBudget::Admissions(0);
    }
    fn revoke(&mut self) -> Option<SpeculativePageBudget> {
        self.set(SpeculativePageBudget::Admissions(0))
    }
    fn clear(&mut self) -> Option<SpeculativePageBudget> {
        self.consumed = true;
        self.revoke()
    }
    fn set(&mut self, budget: SpeculativePageBudget) -> Option<SpeculativePageBudget> {
        if self.last == budget {
            None
        } else {
            self.last = budget;
            Some(budget)
        }
    }
}

#[derive(Default)]
struct ContextGate {
    latest: Option<(u64, u64)>,
    retired_through: Option<u64>,
    revoked: bool,
}
impl ContextGate {
    fn accept(&mut self, session: u64, revision: u64) -> bool {
        if self
            .retired_through
            .is_some_and(|retired| session <= retired)
            || self
                .latest
                .is_some_and(|latest| (session, revision) <= latest)
        {
            return false;
        }
        self.latest = Some((session, revision));
        self.revoked = false;
        true
    }
    fn revoke(&mut self) {
        self.revoked = true;
    }
    fn retire_session(&mut self) {
        if let Some((session, _)) = self.latest {
            self.retired_through = Some(session);
        }
        self.revoked = true;
    }
}

fn next_entry(current: u64) -> Result<u64, ClientError> {
    current.checked_add(1).ok_or(ClientError::IdExhausted)
}
fn normalized_target(value: f64, duration: u64) -> Option<u64> {
    if !value.is_finite() || duration == 0 || duration > i64::MAX as u64 {
        return None;
    }
    Some(((value.clamp(0., 1.) * duration as f64) as u64).min(duration - 1))
}
fn valid_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().len() <= 4096
        && !path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
}
fn source_under_parent(source: &Path, parent: &Path) -> bool {
    #[cfg(not(windows))]
    {
        source.starts_with(parent)
    }
    #[cfg(windows)]
    {
        let mut source = source.components();
        parent.components().all(|part| {
            source.next().is_some_and(|candidate| {
                candidate.as_os_str().to_string_lossy().to_lowercase()
                    == part.as_os_str().to_string_lossy().to_lowercase()
            })
        })
    }
}
fn same_image(
    a: Option<&Arc<player_thumbnails::RgbImage>>,
    b: Option<&Arc<player_thumbnails::RgbImage>>,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}
fn same_binding(a: Option<&ThumbnailBinding>, b: Option<&ThumbnailBinding>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.session_id == b.session_id
                && a.item_id == b.item_id
                && a.source == b.source
                && a.duration_ns == b.duration_ns
                && a.video_ordinal == b.video_ordinal
        }
        (None, None) => true,
        _ => false,
    }
}
fn usable_snapshot(snapshot: &Snapshot, entry_id: u64) -> bool {
    snapshot.state == ClientState::Ready
        && snapshot.failure.is_none()
        && snapshot.active_id == Some(entry_id)
        && snapshot.posters.len() <= 16
        && snapshot.posters.iter().any(|poster| poster.id == entry_id)
}

fn same_entry_binding(a: &Entry, b: &Entry) -> bool {
    a.source == b.source && a.duration_ns == b.duration_ns && a.video_ordinal == b.video_ordinal
}

fn valid_descriptor(row: &PlaylistPosterDescriptor, parent: &Path) -> bool {
    let source = Path::new(&row.source.canonical_path);
    valid_absolute_path(source)
        && !row.source.canonical_path.contains('\0')
        && row.source.canonical_path.len() <= 4096
        && !source_under_parent(source, parent)
        && row.duration_ns > 0
        && row.duration_ns <= i64::MAX as u64
        && row.video_ordinal < 128
        && !row.token.id().0.is_empty()
        && row.token.id().0.len() <= 4096
        && !row.token.id().0.contains('\0')
}

#[derive(Default)]
struct EpisodeIdentity {
    last: Option<Arc<ThumbnailBinding>>,
}
impl EpisodeIdentity {
    fn observe(&mut self, binding: Option<Arc<ThumbnailBinding>>) -> bool {
        // A metadata/phase gap removes display authority, not the consumed
        // episode. The retained record shares the current binding allocation;
        // it contains no image and is replaced, never appended to a history.
        let Some(binding) = binding else {
            return false;
        };
        let changed = !same_binding(self.last.as_deref(), Some(binding.as_ref()));
        self.last = Some(binding);
        changed
    }
}

impl PlaybackThumbnails {
    /// None is unknown persisted authority and keeps every generation surface closed.
    /// Disabled preferences keep the existing Cache/Background owner available.
    pub fn set_preferences(
        &mut self,
        value: Option<ThumbnailPreferences>,
    ) -> Result<(), ClientError> {
        if self.closing {
            return Err(ClientError::Closed);
        }
        if self.preferences == value {
            return Ok(());
        }
        self.bump_authority()?;
        self.policy.revoke();
        let result = self
            .client
            .set_page_budget(SpeculativePageBudget::Admissions(0));
        self.checked(result)?;
        // Close both surfaces before changing per-occurrence demand. No old
        // enabled demand can slip through the scheduler during policy changes.
        let result = self.client.set_generation_policy(false, false);
        self.checked(result)?;
        self.preferences = value;
        if value.is_none_or(|value| !value.timeline.generates()) {
            self.drop_strip();
        }
        self.refresh_preview_demand()?;
        let value = value.unwrap_or(ThumbnailPreferences::disabled());
        let result = self
            .client
            .set_generation_policy(value.preview.generates(), value.timeline.generates());
        self.checked(result)
    }

    /// Register current diagnostic visibility; the existing playlist window is
    /// independently demanded and remains bounded to sixteen occurrences.
    pub fn set_preview_demand(&mut self, visible: bool) -> Result<(), ClientError> {
        if self.closing {
            return Err(ClientError::Closed);
        }
        if self.current_preview_demand == visible {
            return Ok(());
        }
        let hover = self
            .preferences
            .is_some_and(|value| value.timeline.generates())
            .then(|| self.client.snapshot().hover.requested_ns)
            .flatten();
        self.current_preview_demand = visible;
        self.bump_authority()?;
        self.refresh_preview_demand()?;
        if hover.is_some() {
            let result = self.client.hover(hover);
            self.checked(result)?;
        }
        Ok(())
    }

    pub fn preferences(&self) -> Option<ThumbnailPreferences> {
        self.preferences
    }
}

impl PlaybackThumbnails {
    pub(crate) fn font_asset_client(&self) -> player_thumbnails::client::AssetClient {
        self.client.asset_client()
    }
}

mod migration;
