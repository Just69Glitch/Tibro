#![forbid(unsafe_code)]
//! Bounded background persistence. UI callers enqueue owned values and poll status.
use family::{Desired, Family, FamilyStatus, Waiting};
use player_core::audio_policy::{AudioPreferences, AudioSelectionMode};
use player_core::cache_auto_cleanup_settings::CacheAutoCleanupSettings;
use player_core::cache_capacity_settings::CacheCapacitySettings;
use player_core::cache_expiry_settings::CacheExpirySettings;
use player_core::cache_location_settings::CacheLocationSettings;
use player_core::cache_prune_settings::CachePruneSettings;
use player_core::shortcuts::{ShortcutPatch, ShortcutPreferences};
use player_core::subtitle_policy::SubtitlePreferences;
use player_core::subtitle_processing::SubtitleProcessingPreferences;
use player_core::thumbnail_policy::ThumbnailPreferences;
use player_core::transport_settings::TransportPreferences;
use player_core::window_settings::WindowPreferences;
use player_state::audio_processing_settings::ProcessingSettings;
use player_state::{
    Document, Error, IncrementPreferencesDocument, ItemId, ItemRecord, MediaAudioOverrideRecord,
    MediaRecord, PlaybackState, SourceIdentity, Store, SubtitleSelectionDocument,
};

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[derive(Clone, Debug)]
pub struct LoadedState {
    pub ticket: u64,
    pub identity: Option<SourceIdentity>,
    pub state: Option<PlaybackState>,
    pub audio_preferences: AudioPreferences,
    pub audio_override: Option<MediaAudioOverrideRecord>,
    pub preferences_revision: u64,
    /// Those the user made in the film.
    pub marks: player_state::Marks,
    /// Ticket-specific capture/resolve/policy outcome; durable failures also appear in status.
    pub error: Option<String>,
}
/// A terminal transport request rejection, separate from retained I/O retries.
#[derive(Clone, Debug)]
pub struct TransportRejection {
    pub ticket: u64,
    pub message: String,
}
#[derive(Clone, Debug, Default)]
pub struct PersistenceStatus {
    pub ready: bool,
    pub closed: bool,
    pub saved_ticket: u64,
    pub audio_preferences: AudioPreferences,
    pub preferences_revision: u64,
    pub transport_preferences: Option<TransportPreferences>,
    pub transport_revision: u64,
    /// Latest terminal transport rejection. Older commits must not erase it
    /// before its exact requesting actor observes the outcome.
    pub transport_rejection: Option<TransportRejection>,
    pub flushed_ticket: u64,
    pub loaded: Option<Arc<LoadedState>>,
    pub error: Option<String>,
}
/// Playback and subtitle policy captured from the same committed document.
#[derive(Clone, Debug)]
pub struct LoadedSubtitleSelectionState {
    pub playback: LoadedState,
    pub subtitle_preferences: SubtitlePreferences,
    pub subtitle_revision: u64,
}
#[derive(Clone, Debug, Default)]
pub struct SubtitleSelectionPersistenceStatus {
    pub playback: PersistenceStatus,
    pub subtitle_preferences: SubtitlePreferences,
    pub subtitle_revision: u64,
    pub loaded_subtitle: Option<Arc<LoadedSubtitleSelectionState>>,
    pub subtitle_rejection: Option<(u64, String)>,
}
impl SubtitleSelectionPersistenceStatus {
    fn publish_loaded(&mut self, playback: LoadedState) {
        self.loaded_subtitle = Some(Arc::new(LoadedSubtitleSelectionState {
            playback: playback.clone(),
            subtitle_preferences: self.subtitle_preferences.clone(),
            subtitle_revision: self.subtitle_revision,
        }));
        self.playback.loaded = Some(Arc::new(playback));
    }
}
#[derive(Clone, Debug, Default)]
pub struct WindowPreferencesPersistenceStatus {
    pub playback: SubtitleSelectionPersistenceStatus,
    pub window_preferences: Option<WindowPreferences>,
    pub window_revision: u64,
    pub window_rejection: Option<(u64, String)>,
}
impl WindowPreferencesPersistenceStatus {
    fn publish_loaded(&mut self, playback: LoadedState) {
        self.playback.publish_loaded(playback);
    }
}
/// All preference families captured under the worker's single status lock.
#[derive(Clone, Debug, Default)]
pub struct ShortcutPreferencesPersistenceStatus {
    pub playback: WindowPreferencesPersistenceStatus,
    /// None means that no committed document was available at initial load.
    pub shortcut_preferences: Option<ShortcutPreferences>,
    /// The exact shortcut request ticket included in the committed document.
    pub shortcut_revision: u64,
    /// Sticky terminal rejection; unrelated successful saves do not erase it.
    pub shortcut_rejection: Option<(u64, String)>,
}
impl ShortcutPreferencesPersistenceStatus {
    fn publish_loaded(&mut self, playback: LoadedState) {
        self.playback.publish_loaded(playback);
    }
}
/// Complete settings captured under the existing worker status lock.
#[derive(Clone, Debug, Default)]
pub struct IncrementPreferencesPersistenceStatus {
    pub playback: ShortcutPreferencesPersistenceStatus,
    pub increment_preferences: Option<player_core::increment_settings::IncrementPreferences>,
    pub increment_revision: u64,
    pub increment_rejection: Option<(u64, String)>,
}
/// Audio settings and the complete earlier status captured under one store lock.
#[derive(Clone, Debug, Default)]
pub struct AudioSettingsPersistenceStatus {
    pub playback: IncrementPreferencesPersistenceStatus,
    pub audio_preferences: Option<AudioPreferences>,
    pub audio_revision: u64,
    pub audio_rejection: Option<(u64, String)>,
}
#[derive(Clone, Debug, Default)]
pub struct PlaylistLoadResult {
    pub ticket: u64,
    pub document: Option<Arc<player_state::PlaylistManifest>>,
    pub recovery: Option<player_state::Recovery>,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct PlaylistPersistenceStatus {
    pub playback: AudioSettingsPersistenceStatus,
    pub manifest: Option<Arc<player_state::PlaylistManifest>>,
    pub manifest_revision: u64,
    pub manifest_rejection: Option<(u64, String)>,
    pub loaded_manifest: Option<Arc<PlaylistLoadResult>>,
}
/// Additive family status preserves every earlier public literal shape.
#[derive(Clone, Debug, Default)]
pub struct CachePruneSettingsPersistenceStatus {
    pub playback: PlaylistPersistenceStatus,
    pub settings: Option<player_core::cache_prune_settings::CachePruneSettings>,
    pub revision: u64,
    pub rejection: Option<(u64, String)>,
    pub error: Option<String>,
}
pub type CacheLocationSettingsPersistenceStatus = FamilyStatus<Arc<CacheLocationSettings>>;
pub type CacheExpirySettingsPersistenceStatus = FamilyStatus<CacheExpirySettings>;
pub type CacheAutoCleanupSettingsPersistenceStatus = FamilyStatus<CacheAutoCleanupSettings>;
pub type ThumbnailPreferencesPersistenceStatus = FamilyStatus<ThumbnailPreferences>;
pub type ProcessingSettingsStatus = FamilyStatus<Arc<ProcessingSettings>>;
pub type SubtitleProcessingPersistenceStatus = FamilyStatus<SubtitleProcessingPreferences>;

/// Committed capacity settings plus the complete earlier persistence status.
#[derive(Clone, Debug, Default)]
pub struct CacheCapacitySettingsPersistenceStatus {
    pub playback: CachePruneSettingsPersistenceStatus,
    pub settings: Option<CacheCapacitySettings>,
    pub revision: u64,
    pub rejection: Option<(u64, String)>,
    pub error: Option<String>,
}

/// Private extension keeps every earlier public status literal compatible.
#[derive(Default)]
struct WorkerStatus {
    increments: IncrementPreferencesPersistenceStatus,
    audio_rejection: Option<(u64, String)>,
    manifest: Option<Arc<player_state::PlaylistManifest>>,
    manifest_readable: bool,
    manifest_revision: u64,
    manifest_rejection: Option<(u64, String)>,
    loaded_manifest: Option<Arc<PlaylistLoadResult>>,
    cache_prune_settings: Option<CachePruneSettings>,
    cache_prune_settings_revision: u64,
    cache_prune_settings_rejection: Option<(u64, String)>,
    cache_prune_settings_error: Option<String>,
    cache_prune_settings_retry_ticket: Option<u64>,
    cache_capacity_settings: Family<CacheCapacitySettings>,
    cache_auto_cleanup_settings: Family<CacheAutoCleanupSettings>,
    processing_settings: Family<Arc<ProcessingSettings>>,
    subtitle_processing: Family<SubtitleProcessingPreferences>,
    thumbnail_preferences: Family<ThumbnailPreferences>,
    thumbnails_unchosen: bool,
    cache_expiry_settings: Family<CacheExpirySettings>,
    cache_location_settings: Family<Arc<CacheLocationSettings>>,
    cache_history: cache_history::Family,
    marks_error: Option<String>,
}
impl WorkerStatus {
    fn audio_settings(&self) -> AudioSettingsPersistenceStatus {
        let playback = &self.increments.playback.playback.playback.playback;
        let available = self.increments.increment_preferences.is_some();
        AudioSettingsPersistenceStatus {
            playback: self.increments.clone(),
            audio_preferences: available.then(|| playback.audio_preferences.clone()),
            audio_revision: if available {
                playback.preferences_revision
            } else {
                0
            },
            audio_rejection: self.audio_rejection.clone(),
        }
    }
    fn playlist(&self) -> PlaylistPersistenceStatus {
        PlaylistPersistenceStatus {
            playback: self.audio_settings(),
            manifest: self.manifest.clone(),
            manifest_revision: self.manifest_revision,
            manifest_rejection: self.manifest_rejection.clone(),
            loaded_manifest: self.loaded_manifest.clone(),
        }
    }
    fn prune_settings(&self) -> CachePruneSettingsPersistenceStatus {
        CachePruneSettingsPersistenceStatus {
            playback: self.playlist(),
            settings: self.cache_prune_settings,
            revision: self.cache_prune_settings_revision,
            rejection: self.cache_prune_settings_rejection.clone(),
            error: self.cache_prune_settings_error.clone(),
        }
    }
    fn playback_mut(&mut self) -> &mut PersistenceStatus {
        &mut self.increments.playback.playback.playback.playback
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceSubmitError {
    Busy,
    Closed,
    Invalid,
}
pub struct SaveState {
    pub ticket: u64,
    pub identity: SourceIdentity,
    pub item: Option<ItemId>,
    pub state: PlaybackState,
}
enum Request {
    CacheHistory(cache_history::Command),
    CacheMigration(cache_migration::Command),
    ProcessingSettings(Desired<Arc<ProcessingSettings>>),
    SubtitleProcessing(Desired<SubtitleProcessingPreferences>),
    ThumbnailPreferences {
        ticket: u64,
        value: ThumbnailPreferences,
    },
    CacheStartup {
        key: CacheStartupKey,
        plan: crate::thumbnail_configuration::CacheStartupPlan,
    },
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    CacheLocationSettings {
        ticket: u64,
        value: CacheLocationSettings,
    },
    CacheAutoCleanupSettings {
        ticket: u64,
        value: CacheAutoCleanupSettings,
    },
    CacheExpirySettings {
        ticket: u64,
        value: CacheExpirySettings,
    },
    CacheCapacitySettings {
        ticket: u64,
        value: CacheCapacitySettings,
    },
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    CachePruneSettings {
        ticket: u64,
        value: CachePruneSettings,
    },
    LoadPlaylistManifest {
        ticket: u64,
    },
    SavePlaylistManifest {
        ticket: u64,
        document: Arc<player_state::PlaylistManifest>,
    },
    Load {
        ticket: u64,
        path: PathBuf,
        item: Option<ItemId>,
    },
    LoadAudioPolicy {
        ticket: u64,
        identity: SourceIdentity,
    },
    ResetAudioOverrideAndLoad {
        ticket: u64,
        identity: SourceIdentity,
    },
    Save {
        ticket: u64,
        update: Document,
    },
    #[allow(
        dead_code,
        reason = "typed policy mutation is available for a future settings surface"
    )]
    Preferences {
        ticket: u64,
        value: AudioPreferences,
    },
    SubtitlePreferences {
        ticket: u64,
        value: Option<SubtitlePreferences>,
    },
    TransportPreferences {
        ticket: u64,
        value: Option<TransportPreferences>,
    },
    WindowPreferences {
        ticket: u64,
        value: Option<WindowPreferences>,
    },
    ShortcutPatch {
        ticket: u64,
        patch: ShortcutPatch,
    },
    IncrementPreferences {
        ticket: u64,
        value: Option<player_core::increment_settings::IncrementPreferences>,
    },
    #[allow(
        dead_code,
        reason = "typed policy mutation is available for a future settings surface"
    )]
    Override {
        ticket: u64,
        identity: SourceIdentity,
        value: Option<AudioSelectionMode>,
    },
    /// All the marks of a film.
    Marks {
        identity: SourceIdentity,
        marks: player_state::Marks,
    },
    /// One film, or all of them.
    Forget {
        ticket: u64,
        film: Option<SourceIdentity>,
    },
}
/// The request that last changed each part of the saved document.
#[derive(Clone, Copy, Default)]
struct Revisions {
    audio: u64,
    transport: u64,
    subtitle: u64,
    window: u64,
    shortcut: u64,
    increment: u64,
}
struct PendingDocument {
    ticket: u64,
    revisions: Revisions,
    document: IncrementPreferencesDocument,
}
struct PendingManifest {
    ticket: u64,
    document: Arc<player_state::PlaylistManifest>,
}
struct PendingCachePruneSettings {
    ticket: u64,
    value: CachePruneSettings,
}
/// One latest desired document per independent durable family, never a list.
#[derive(Default)]
struct PendingBundle {
    state: Option<PendingDocument>,
    manifest: Option<PendingManifest>,
    cache_prune_settings: Option<PendingCachePruneSettings>,
    cache_capacity_settings: Waiting<CacheCapacitySettings>,
    cache_auto_cleanup_settings: Waiting<CacheAutoCleanupSettings>,
    processing_settings: Waiting<Arc<ProcessingSettings>>,
    subtitle_processing: Waiting<SubtitleProcessingPreferences>,
    thumbnail_preferences: Waiting<ThumbnailPreferences>,
    cache_expiry_settings: Waiting<CacheExpirySettings>,
    cache_location_settings: Waiting<Arc<CacheLocationSettings>>,
}
impl PendingBundle {
    fn has_retained(&self) -> bool {
        self.state.is_some()
            || self.manifest.is_some()
            || self.cache_prune_settings.is_some()
            || self.cache_capacity_settings.desired.is_some()
            || self.cache_auto_cleanup_settings.desired.is_some()
            || self.processing_settings.desired.is_some()
            || self.subtitle_processing.desired.is_some()
            || self.thumbnail_preferences.desired.is_some()
            || self.cache_expiry_settings.desired.is_some()
            || self.cache_location_settings.desired.is_some()
    }
}

#[derive(Default)]
struct ManifestErrors {
    load: Option<String>,
    io: Option<String>,
    rejected: Option<String>,
    close: Option<String>,
}
impl ManifestErrors {
    fn combined(&self) -> Option<String> {
        combined_errors(
            &self.rejected,
            &combined_errors(&self.close, &combined_errors(&self.load, &self.io)),
        )
    }
}
#[derive(Default)]
struct Inbox {
    queue: VecDeque<Request>,
    closing: Option<u64>,
    // Startup, a dequeued request, or a retained write waiting to retry.
    owner_busy: bool,
    cache_startup: Option<cache_startup::StartupSlot>,
    cache_history: Option<cache_history::Slot>,
    cache_migration: Option<cache_migration::Slot>,
}
struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    status: Mutex<WorkerStatus>,
    cannot_save: std::sync::atomic::AtomicBool,
}
pub struct PersistenceWorker {
    shared: Arc<Shared>,
}
impl PersistenceWorker {
    /// Whether the Store has startup, outstanding work or Close to settle.
    pub(crate) fn cache_cleanup_blocked(&self) -> bool {
        let inbox = self.shared.inbox.lock().unwrap();
        inbox.owner_busy || !inbox.queue.is_empty() || inbox.closing.is_some()
    }

    pub fn status_with_cache_capacity_settings(&self) -> CacheCapacitySettingsPersistenceStatus {
        self.status_with_cache_capacity_settings_activity().0
    }
    pub(crate) fn status_with_cache_capacity_settings_activity(
        &self,
    ) -> (CacheCapacitySettingsPersistenceStatus, Option<u64>) {
        let status = self.shared.status.lock().unwrap();
        let capacity = &status.cache_capacity_settings;
        (
            CacheCapacitySettingsPersistenceStatus {
                playback: status.prune_settings(),
                settings: capacity.settings,
                revision: capacity.revision,
                rejection: capacity.rejection.clone(),
                error: capacity.error.clone(),
            },
            capacity.retry_ticket,
        )
    }

    pub(crate) fn status_with_cache_prune_settings_activity(
        &self,
    ) -> (CachePruneSettingsPersistenceStatus, Option<u64>) {
        let status = self.shared.status.lock().unwrap();
        (
            status.prune_settings(),
            status.cache_prune_settings_retry_ticket,
        )
    }

    pub fn status_with_playlist(&self) -> PlaylistPersistenceStatus {
        self.shared.status.lock().unwrap().playlist()
    }
    pub fn load_playlist_manifest(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.send(Request::LoadPlaylistManifest { ticket })
    }
    pub fn save_playlist_manifest(
        &self,
        ticket: u64,
        manifest: Arc<player_state::PlaylistManifest>,
    ) -> Result<(), PersistenceSubmitError> {
        self.check_manifest_admission()?;
        // No inbox/status lock is held while counting up to the bounded2MiB.
        manifest
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.check_manifest_admission()?;
        self.send(Request::SavePlaylistManifest {
            ticket,
            document: manifest,
        })
    }
    fn check_manifest_admission(&self) -> Result<(), PersistenceSubmitError> {
        self.admit()?;
        if !self.shared.status.lock().unwrap().manifest_readable {
            return Err(PersistenceSubmitError::Invalid);
        }
        Ok(())
    }
    pub fn status_with_audio_settings(&self) -> AudioSettingsPersistenceStatus {
        let status = self.shared.status.lock().unwrap();
        // The increment Option already witnesses readable committed storage.
        // Default-valued legacy audio status alone does not establish this.
        status.audio_settings()
    }
    pub fn status_with_increments(&self) -> IncrementPreferencesPersistenceStatus {
        self.shared.status.lock().unwrap().increments.clone()
    }
    pub fn set_increment_preferences(
        &self,
        ticket: u64,
        value: player_core::increment_settings::IncrementPreferences,
    ) -> Result<(), PersistenceSubmitError> {
        value
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::IncrementPreferences {
            ticket,
            value: Some(value),
        })
    }
    pub fn reset_increment_preferences(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.send(Request::IncrementPreferences {
            ticket,
            value: None,
        })
    }
    pub fn status_with_shortcuts(&self) -> ShortcutPreferencesPersistenceStatus {
        self.shared
            .status
            .lock()
            .unwrap()
            .increments
            .playback
            .clone()
    }
    pub fn patch_shortcuts(
        &self,
        ticket: u64,
        patch: ShortcutPatch,
    ) -> Result<(), PersistenceSubmitError> {
        patch
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::ShortcutPatch { ticket, patch })
    }
    pub fn spawn(directory: PathBuf) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox {
                owner_busy: true,
                ..Inbox::default()
            }),
            wake: Condvar::new(),
            status: Mutex::new(WorkerStatus::default()),
            cannot_save: false.into(),
        });
        let owner = shared.clone();
        thread::Builder::new()
            .name("tibro-state-store".into())
            .spawn(move || run_store(directory, owner))?;
        Ok(Self { shared })
    }
    pub fn status(&self) -> PersistenceStatus {
        self.shared
            .status
            .lock()
            .unwrap()
            .increments
            .playback
            .playback
            .playback
            .playback
            .clone()
    }
    pub fn status_with_subtitle_selection(&self) -> SubtitleSelectionPersistenceStatus {
        self.shared
            .status
            .lock()
            .unwrap()
            .increments
            .playback
            .playback
            .playback
            .clone()
    }
    pub fn status_with_window_preferences(&self) -> WindowPreferencesPersistenceStatus {
        self.shared
            .status
            .lock()
            .unwrap()
            .increments
            .playback
            .playback
            .clone()
    }
    pub fn set_window_preferences(
        &self,
        ticket: u64,
        value: WindowPreferences,
    ) -> Result<(), PersistenceSubmitError> {
        self.send(Request::WindowPreferences {
            ticket,
            value: Some(value),
        })
    }
    pub fn reset_window_preferences(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.send(Request::WindowPreferences {
            ticket,
            value: None,
        })
    }

    fn send(&self, request: Request) -> Result<(), PersistenceSubmitError> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closing.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if inbox.queue.len() >= 8 {
            return Err(PersistenceSubmitError::Busy);
        }
        if matches!(
            &request,
            Request::Save { .. }
                | Request::SavePlaylistManifest { .. }
                | Request::Override { .. }
                | Request::Forget { .. }
                | Request::Marks { .. }
                | Request::ResetAudioOverrideAndLoad { .. }
                | Request::CacheLocationSettings { .. }
        ) {
            cache_startup::cancel_unactivated(&mut inbox);
            cache_migration::revoke_handoff(&mut inbox);
        }
        inbox.queue.push_back(request);
        self.shared.wake.notify_one();
        Ok(())
    }
    pub fn load(
        &self,
        ticket: u64,
        path: PathBuf,
        item: Option<ItemId>,
    ) -> Result<(), PersistenceSubmitError> {
        player_state::OpenTarget::new(path.clone(), item.clone())
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::Load { ticket, path, item })
    }
    /// Read only known committed policy, independently of saved occurrence state.
    pub fn load_audio_policy(
        &self,
        ticket: u64,
        identity: SourceIdentity,
    ) -> Result<(), PersistenceSubmitError> {
        Document::default()
            .set_audio_override(identity.clone(), None)
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::LoadAudioPolicy { ticket, identity })
    }
    /// Clear one exact override durably before publishing this ticket's policy.
    pub fn reset_audio_override_and_load(
        &self,
        ticket: u64,
        identity: SourceIdentity,
    ) -> Result<(), PersistenceSubmitError> {
        Document::default()
            .set_audio_override(identity.clone(), None)
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::ResetAudioOverrideAndLoad { ticket, identity })
    }
    pub fn save(&self, save: SaveState) -> Result<(), PersistenceSubmitError> {
        let update = match save.item {
            Some(id) => Document {
                media: vec![],
                items: vec![ItemRecord {
                    id,
                    media: save.identity,
                    state: save.state,
                }],
                ..Default::default()
            },
            None => Document {
                media: vec![MediaRecord {
                    identity: save.identity,
                    defaults: save.state,
                }],
                items: vec![],
                ..Default::default()
            },
        };
        update
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::Save {
            ticket: save.ticket,
            update,
        })
    }
    #[allow(
        dead_code,
        reason = "typed policy mutation is available for a future settings surface"
    )]
    pub fn set_audio_preferences(
        &self,
        ticket: u64,
        value: AudioPreferences,
    ) -> Result<(), PersistenceSubmitError> {
        Document::default()
            .set_audio_preferences(value.clone())
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::Preferences { ticket, value })
    }
    /// Queue a global policy edit; only a successful durable save publishes it.
    pub fn set_subtitle_preferences(
        &self,
        ticket: u64,
        value: SubtitlePreferences,
    ) -> Result<(), PersistenceSubmitError> {
        SubtitleSelectionDocument::default()
            .set_subtitle_preferences(value.clone())
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::SubtitlePreferences {
            ticket,
            value: Some(value),
        })
    }
    pub fn reset_subtitle_preferences(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.send(Request::SubtitlePreferences {
            ticket,
            value: None,
        })
    }
    /// Queue validated global preferences; status changes only after a durable save.
    pub fn set_transport_preferences(
        &self,
        ticket: u64,
        value: TransportPreferences,
    ) -> Result<(), PersistenceSubmitError> {
        value
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::TransportPreferences {
            ticket,
            value: Some(value),
        })
    }
    /// Remove explicit transport settings and durably restore inherited defaults.
    pub fn reset_transport_preferences(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.send(Request::TransportPreferences {
            ticket,
            value: None,
        })
    }
    #[allow(
        dead_code,
        reason = "typed policy mutation is available for a future settings surface"
    )]
    pub fn set_audio_override(
        &self,
        ticket: u64,
        identity: SourceIdentity,
        value: Option<AudioSelectionMode>,
    ) -> Result<(), PersistenceSubmitError> {
        Document::default()
            .set_audio_override(identity.clone(), value)
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.send(Request::Override {
            ticket,
            identity,
            value,
        })
    }
    pub fn save_marks(
        &self,
        identity: SourceIdentity,
        marks: player_state::Marks,
    ) -> Result<(), PersistenceSubmitError> {
        self.send(Request::Marks { identity, marks })
    }
    /// Why marks could not be saved the last time.
    pub fn marks_error(&self) -> Option<String> {
        self.shared.status.lock().unwrap().marks_error.clone()
    }
    /// What is saved about this film, or about every film.
    pub fn forget(
        &self,
        ticket: u64,
        film: Option<SourceIdentity>,
    ) -> Result<(), PersistenceSubmitError> {
        self.send(Request::Forget { ticket, film })
    }
    /// Whether the last change could not be written and waits for the next try.
    pub fn cannot_save(&self) -> bool {
        self.shared
            .cannot_save
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Out-of-band Close drains the finite queue; it never waits for file I/O.
    pub fn close(&self, ticket: u64) {
        let mut inbox = self.shared.inbox.lock().unwrap();
        cache_startup::cancel_unactivated(&mut inbox);
        cache_migration::revoke_handoff(&mut inbox);
        if inbox.closing.is_none() {
            inbox.closing = Some(ticket);
        }
        self.shared.wake.notify_one();
    }
}
impl Drop for PersistenceWorker {
    fn drop(&mut self) {
        self.close(0);
    }
}
fn bounded(error: impl std::fmt::Display) -> String {
    error.to_string().chars().take(512).collect()
}
fn combined_errors(first: &Option<String>, second: &Option<String>) -> Option<String> {
    match (first, second) {
        (Some(first), Some(second)) => Some(bounded(format!("{first}; {second}"))),
        (Some(error), None) | (None, Some(error)) => Some(error.clone()),
        (None, None) => None,
    }
}
fn family_errors(
    failed_state: &Option<String>,
    state_io: &Option<String>,
    manifest: &ManifestErrors,
) -> Option<String> {
    combined_errors(
        &combined_errors(failed_state, state_io),
        &manifest.combined(),
    )
}

mod cache_startup;
pub(crate) use cache_startup::{
    CacheStartupClaim, CacheStartupKey, CacheStartupReceipt, CacheStartupResult,
    CacheStartupUnavailable,
};

mod cache_history;
mod family;
mod store_loop;
pub(crate) use cache_history::{CacheHistoryKey, CacheHistoryResult};
use store_loop::run_store;

mod cache_migration;

pub(crate) use cache_migration::{
    CacheMigrationClaim, CacheMigrationDecision, CacheMigrationDecisionReceipt, CacheMigrationKey,
    CacheMigrationPlan, CacheMigrationPreparationReceipt, CacheMigrationPreparationResult,
};
