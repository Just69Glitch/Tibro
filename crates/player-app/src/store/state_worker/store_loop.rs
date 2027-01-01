//! The thread that owns the store: one request after another, and a last try when the player closes.
use super::*;
use player_state::Films;
use std::path::Path;

pub(super) fn settle_manifest_write(
    status: &mut WorkerStatus,
    pending: &mut Option<PendingManifest>,
    errors: &mut ManifestErrors,
    desired: PendingManifest,
    result: Result<(), Error>,
    final_retry: bool,
) {
    let ticket = desired.ticket;
    let label = if final_retry {
        "Close retry for Playlist Save"
    } else {
        "Playlist Save"
    };
    match result {
        Ok(()) => {
            status.manifest = Some(desired.document);
            status.manifest_revision = ticket;
            status.manifest_readable = true;
            *pending = None;
            errors.io = None;
        }
        Err(error @ Error::Io(_)) => {
            *pending = Some(desired);
            errors.io = Some(bounded(format!("{label} {ticket}: {error}")));
        }
        Err(error) => {
            // Preserve any earlier valid desired value; rejected candidates
            // must never replace it or erase an exact prior terminal outcome.
            if status
                .manifest_rejection
                .as_ref()
                .is_none_or(|(prior, _)| *prior <= ticket)
            {
                status.manifest_rejection = Some((ticket, bounded(&error)));
            }
            let rejected = bounded(format!("{label} {ticket} rejected: {error}"));
            if final_retry {
                // This terminal retry supersedes the earlier transient IO
                // cause, but is not a newer caller rejection ticket.
                errors.io = None;
            }
            if errors.rejected.is_none() {
                errors.rejected = Some(rejected);
            } else if final_retry {
                errors.close = Some(rejected);
            }
        }
    }
}

// Reuse the existing bounded independent-family error bookkeeping without
// merging this optional family's failures into any earlier playback status.
pub(super) fn settle_cache_prune_settings_write(
    status: &mut WorkerStatus,
    pending: &mut Option<PendingCachePruneSettings>,
    errors: &mut ManifestErrors,
    desired: PendingCachePruneSettings,
    result: Result<(), Error>,
    final_retry: bool,
) {
    let ticket = desired.ticket;
    let label = if final_retry {
        "Close retry for Cache cleanup Save"
    } else {
        "Cache cleanup Save"
    };
    match result {
        Ok(()) => {
            status.cache_prune_settings = Some(desired.value);
            status.cache_prune_settings_revision = ticket;
            *pending = None;
            errors.io = None;
        }
        Err(error @ Error::Io(_)) => {
            errors.io = Some(bounded(format!("{label} {ticket}: {error}")));
            if final_retry {
                // Close is the final attempt. Publish an exact terminal outcome
                // so the coordinator can drain its accepted pending ticket.
                if status
                    .cache_prune_settings_rejection
                    .as_ref()
                    .is_none_or(|(prior, _)| *prior <= ticket)
                {
                    status.cache_prune_settings_rejection = Some((ticket, bounded(&error)));
                }
            } else {
                *pending = Some(desired);
            }
        }
        Err(error) => {
            if status
                .cache_prune_settings_rejection
                .as_ref()
                .is_none_or(|(prior, _)| *prior <= ticket)
            {
                status.cache_prune_settings_rejection = Some((ticket, bounded(&error)));
            }
            let rejected = bounded(format!("{label} {ticket} rejected: {error}"));
            if final_retry {
                errors.io = None;
            }
            if errors.rejected.is_none() {
                errors.rejected = Some(rejected);
            } else if final_retry {
                errors.close = Some(rejected);
            }
            // An inadmissible later candidate cannot replace earlier valid
            // desired settings retained after a transient publication failure.
        }
    }
    // Retained activity and committed settings/rejection must be visible from
    // the same snapshot. A later rejected candidate leaves an earlier retry live.
    status.cache_prune_settings_retry_ticket = pending.as_ref().map(|desired| desired.ticket);
    status.cache_prune_settings_error = errors.combined();
}

pub(super) fn policy_snapshot(
    ticket: u64,
    identity: Option<SourceIdentity>,
    document: &Document,
    preferences_revision: u64,
    error: Option<String>,
) -> LoadedState {
    LoadedState {
        ticket,
        audio_override: document
            .audio_overrides
            .iter()
            .find(|row| Some(&row.identity) == identity.as_ref())
            .cloned(),
        identity,
        state: None,
        audio_preferences: document.effective_audio_preferences(),
        preferences_revision,
        marks: Default::default(),
        error,
    }
}

pub(super) fn checked_policy_snapshot(
    ticket: u64,
    expected: &SourceIdentity,
    document: &Document,
    preferences_revision: u64,
    committed_document_available: bool,
) -> LoadedState {
    let captured = SourceIdentity::capture(std::path::Path::new(&expected.canonical_path))
        .and_then(|identity| {
            if identity == *expected {
                Ok(identity)
            } else {
                Err(Error::StaleSource(expected.canonical_path.clone()))
            }
        });
    let (identity, error) = match captured {
        Ok(identity) => (
            Some(identity),
            (!committed_document_available).then(|| {
                "Committed audio policy unavailable: state document could not be read".into()
            }),
        ),
        Err(error) => (None, Some(bounded(error))),
    };
    policy_snapshot(ticket, identity, document, preferences_revision, error)
}

/// Publish the saved document and the requests it contains.
pub(super) fn publish_saved(
    status: &mut IncrementPreferencesPersistenceStatus,
    ticket: u64,
    saved: &IncrementPreferencesDocument,
    revisions: Revisions,
) {
    status.increment_preferences = Some(saved.effective_increment_preferences());
    status.increment_revision = revisions.increment;
    let shortcuts = &mut status.playback;
    shortcuts.shortcut_preferences = Some(saved.document.effective_shortcut_preferences());
    shortcuts.shortcut_revision = revisions.shortcut;
    let window = &mut shortcuts.playback;
    window.window_preferences = Some(saved.document.document.effective_window_preferences());
    window.window_revision = revisions.window;
    let subtitles = &mut window.playback;
    let saved = &saved.document.document.document;
    subtitles.subtitle_preferences = saved.effective_subtitle_preferences();
    subtitles.subtitle_revision = revisions.subtitle;
    let playback = &mut subtitles.playback;
    playback.saved_ticket = ticket;
    playback.audio_preferences = saved.document.effective_audio_preferences();
    playback.preferences_revision = revisions.audio;
    playback.transport_preferences = Some(saved.document.effective_transport_preferences());
    playback.transport_revision = revisions.transport;
}

/// Everything the store thread keeps between two requests.
// The order of the fields is the order in which they are dropped: after a
// panic the store must release its lock before the shared state goes away.
struct StoreOwner {
    films: Result<Films, String>,
    // Permanently invalid accepted requests have a sticky outcome through Close.
    // They never replace accepted or pending state, even when a later save works.
    failed_request: Option<String>,
    manifest_errors: ManifestErrors,
    cache_prune_settings_errors: ManifestErrors,
    revisions: Revisions,
    // At most one valid full desired document survives transient IO failure. A
    // later update merges into it, so an acknowledged save includes all pending
    // changes (unless a later request explicitly replaces that same record).
    // Shortcut edits patch this complete candidate, never a caller's older map.
    pending: PendingBundle,
    // A failed later save does not invalidate the last successfully read document.
    // Fallback defaults after initial open/load failure are never committed policy.
    committed_document_available: bool,
    storage_error: Option<String>,
    document: IncrementPreferencesDocument,
    store: Option<Store>,
    shared: Arc<Shared>,
    directory: PathBuf,
}

pub(super) fn run_store(directory: PathBuf, shared: Arc<Shared>) {
    let mut owner = StoreOwner::open(directory, shared);
    owner.publish_startup();
    while let Some(request) = owner.next_request() {
        owner.run_request(request);
    }
    let closing = owner.shared.inbox.lock().unwrap().closing.unwrap_or(0);

    owner.retry_at_close();
    owner.release_store();
    owner.publish_closed(closing);
}

impl StoreOwner {
    /// Open the store and read the saved document, or stand in defaults and keep the error.
    fn open(directory: PathBuf, shared: Arc<Shared>) -> Self {
        let (store, document, storage_error) = match Store::open(&directory) {
            Ok(mut store) => match store.load_increment_preferences() {
                Ok(loaded) => (Some(store), loaded.document, None),
                // Unsupported/corrupt/unreadable state must not be overwritten with defaults.
                Err(error) => {
                    let load_error = Some(bounded(error));
                    let release_error = store.close().err().map(bounded);
                    (
                        None,
                        IncrementPreferencesDocument::default(),
                        combined_errors(&load_error, &release_error),
                    )
                }
            },
            Err(error) => (
                None,
                IncrementPreferencesDocument::default(),
                Some(bounded(error)),
            ),
        };
        let films = match &store {
            Some(store) => store.load_films().map_err(bounded),
            None => Err("State storage unavailable".into()),
        };
        Self {
            films,
            failed_request: None,
            manifest_errors: ManifestErrors::default(),
            cache_prune_settings_errors: ManifestErrors::default(),
            revisions: Revisions::default(),
            pending: PendingBundle::default(),
            committed_document_available: store.is_some(),
            storage_error,
            document,
            store,
            shared,
            directory,
        }
    }

    /// Read the settings kept in files of their own and publish the first complete status.
    fn publish_startup(&mut self) {
        // Read everything first: the window may ask for the status at any time.
        let mut loaded = WorkerStatus::default();
        // Read the optional family only through the already-established owner.
        // Main startup failure retains the old release/lifetime behavior above.
        match &self.store {
            Some(store) => match store.load_cache_prune_settings() {
                Ok(settings) => loaded.cache_prune_settings = Some(settings.settings),
                Err(error) => self.cache_prune_settings_errors.load = Some(bounded(error)),
            },
            None => {
                self.cache_prune_settings_errors.load = Some(
                    self.storage_error
                        .clone()
                        .unwrap_or_else(|| "State storage unavailable".into()),
                );
            }
        }
        loaded.cache_prune_settings_error = self.cache_prune_settings_errors.combined();
        let (from, failed) = (self.store.as_ref(), self.storage_error.as_deref());
        let pending = &mut self.pending;
        family::load::<CacheCapacitySettings>(from, failed, &mut loaded, pending);
        family::load::<CacheAutoCleanupSettings>(from, failed, &mut loaded, pending);
        family::load::<Arc<ProcessingSettings>>(from, failed, &mut loaded, pending);
        family::load::<SubtitleProcessingPreferences>(from, failed, &mut loaded, pending);
        family::load::<ThumbnailPreferences>(from, failed, &mut loaded, pending);
        family::load::<CacheExpirySettings>(from, failed, &mut loaded, pending);
        family::load::<Arc<CacheLocationSettings>>(from, failed, &mut loaded, pending);
        loaded.cache_history = cache_history::Family::load(from);
        publish_saved(&mut loaded.increments, 0, &self.document, self.revisions);
        if !self.committed_document_available {
            // Defaults that stand in for an unreadable document are not saved choices.
            loaded.increments.increment_preferences = None;
            loaded.increments.playback.shortcut_preferences = None;
            loaded.increments.playback.playback.window_preferences = None;
            loaded.playback_mut().transport_preferences = None;
        }
        let playback = loaded.playback_mut();
        playback.ready = true;
        playback.error = self.storage_error.clone();
        *self.shared.status.lock().unwrap() = loaded;
    }

    /// Wait for the next request; none means that the queue is empty and the player closes.
    fn next_request(&self) -> Option<Request> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        // Startup or the prior request has settled. Retained writes keep
        // automatic cleanup blocked even while the worker waits for input.
        inbox.owner_busy = self.pending.has_retained();
        loop {
            if let Some(request) = inbox.queue.pop_front() {
                inbox.owner_busy = true;

                break Some(request);
            }
            if inbox.closing.is_some() {
                break None;
            }
            inbox = self.shared.wake.wait(inbox).unwrap();
        }
    }

    fn run_request(&mut self, request: Request) {
        // Source checking is not a save attempt: rejection must leave any prior
        // pending desired document and its preference revision untouched.
        let reset_identity =
            if let Request::ResetAudioOverrideAndLoad { ticket, identity } = &request {
                if !self.reset_source_is_current(*ticket, identity) {
                    return;
                }
                Some(identity.clone())
            } else {
                None
            };
        match request {
            Request::CacheHistory(command) => {
                cache_history::run(&self.shared, self.store.as_mut(), command);
            }
            Request::CacheMigration(command) => match command {
                cache_migration::Command::Prepare { key, plan } => {
                    cache_migration::prepare_command(
                        &self.shared,
                        self.store.as_ref(),
                        &self.directory,
                        self.pending.has_retained(),
                        key,
                        plan,
                    )
                }
                cache_migration::Command::Commit { key, ticket } => {
                    cache_migration::commit_command(
                        &self.shared,
                        self.store.as_mut(),
                        &mut self.pending.cache_location_settings,
                        key,
                        ticket,
                    )
                }
            },
            Request::CacheStartup { key, plan } => {
                cache_startup::run_command(
                    &self.shared,
                    self.store.as_ref(),
                    &self.directory,
                    self.pending.has_retained(),
                    key,
                    plan,
                );
            }
            Request::CacheLocationSettings { ticket, value } => {
                let value = Arc::new(value);
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.cache_location_settings,
                    Desired { ticket, value },
                    false,
                );
            }
            Request::CacheAutoCleanupSettings { ticket, value } => {
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.cache_auto_cleanup_settings,
                    Desired { ticket, value },
                    false,
                );
            }
            Request::ProcessingSettings(desired) => {
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.processing_settings,
                    desired,
                    false,
                );
            }
            Request::SubtitleProcessing(desired) => {
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.subtitle_processing,
                    desired,
                    false,
                );
            }
            Request::ThumbnailPreferences { ticket, value } => {
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.thumbnail_preferences,
                    Desired { ticket, value },
                    false,
                );
            }
            Request::CacheExpirySettings { ticket, value } => {
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.cache_expiry_settings,
                    Desired { ticket, value },
                    false,
                );
            }
            Request::CacheCapacitySettings { ticket, value } => {
                let _ = family::save(
                    &self.shared,
                    self.store.as_mut(),
                    &mut self.pending.cache_capacity_settings,
                    Desired { ticket, value },
                    false,
                );
            }
            Request::CachePruneSettings { ticket, value } => {
                self.save_cache_prune_settings(ticket, value);
            }
            Request::LoadPlaylistManifest { ticket } => self.load_playlist_manifest(ticket),
            Request::SavePlaylistManifest {
                ticket,
                document: manifest,
            } => self.save_playlist_manifest(ticket, manifest),
            Request::Load { ticket, path, item } => self.load_playback_state(ticket, path, item),
            Request::LoadAudioPolicy { ticket, identity } => {
                let loaded = checked_policy_snapshot(
                    ticket,
                    &identity,
                    &self.document.document.document.document.document,
                    self.revisions.audio,
                    self.committed_document_available,
                );
                self.shared
                    .status
                    .lock()
                    .unwrap()
                    .increments
                    .playback
                    .publish_loaded(loaded);
            }
            Request::Marks { identity, marks } => {
                let result = self.save_marks(&identity, marks);
                self.shared.status.lock().unwrap().marks_error = result.err();
            }
            request => self.change_document(request, reset_identity),
        }
    }

    /// Whether the file is still the one the reset names; if not, the refusal is published.
    fn reset_source_is_current(&self, ticket: u64, identity: &SourceIdentity) -> bool {
        let checked = checked_policy_snapshot(
            ticket,
            identity,
            &self.document.document.document.document.document,
            self.revisions.audio,
            self.committed_document_available,
        );
        if checked.error.is_some() {
            self.shared
                .status
                .lock()
                .unwrap()
                .increments
                .playback
                .publish_loaded(checked);
            return false;
        }
        true
    }

    fn save_cache_prune_settings(&mut self, ticket: u64, value: CachePruneSettings) {
        let readable = self
            .shared
            .status
            .lock()
            .unwrap()
            .cache_prune_settings
            .is_some();
        let result = if readable {
            match &mut self.store {
                Some(store) => store.save_cache_prune_settings(&value),
                None => Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "State storage unavailable",
                ))),
            }
        } else {
            Err(Error::Corrupt(
                "cache cleanup settings are not readable".into(),
            ))
        };
        let mut status = self.shared.status.lock().unwrap();
        settle_cache_prune_settings_write(
            &mut status,
            &mut self.pending.cache_prune_settings,
            &mut self.cache_prune_settings_errors,
            PendingCachePruneSettings { ticket, value },
            result,
            false,
        );
    }

    fn load_playlist_manifest(&mut self, ticket: u64) {
        let result = match &self.store {
            Some(store) => store.load_playlist_manifest(),
            None => Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                self.storage_error
                    .clone()
                    .unwrap_or_else(|| "State storage unavailable".into()),
            ))),
        };
        let mut status = self.shared.status.lock().unwrap();
        let loaded = match result {
            Ok(loaded) => {
                let document = Arc::new(loaded.document);
                status.manifest = Some(document.clone());
                // A disk read has no caller save-ticket provenance.
                // Its exact load ticket remains in loaded_manifest.
                status.manifest_revision = 0;
                status.manifest_readable = true;
                self.manifest_errors.load = None;
                PlaylistLoadResult {
                    ticket,
                    document: Some(document),
                    recovery: Some(loaded.recovery),
                    error: None,
                }
            }
            Err(error) => {
                let error = bounded(format!("Playlist Load {ticket}: {error}"));
                self.manifest_errors.load = Some(error.clone());
                status.manifest_readable = false;
                PlaylistLoadResult {
                    ticket,
                    document: None,
                    recovery: None,
                    error: Some(error),
                }
            }
        };
        status.loaded_manifest = Some(Arc::new(loaded));
        status.playback_mut().error = family_errors(
            &self.failed_request,
            &self.storage_error,
            &self.manifest_errors,
        );
    }

    fn save_playlist_manifest(
        &mut self,
        ticket: u64,
        manifest: Arc<player_state::PlaylistManifest>,
    ) {
        // A queued earlier Load can have invalidated availability after
        // caller admission. Do not overwrite unknown data in that gap.
        let known = self.shared.status.lock().unwrap().manifest_readable;
        let result = if !known {
            Err(Error::Corrupt("playlist manifest is not readable".into()))
        } else {
            match &mut self.store {
                Some(store) => store.save_playlist_manifest(&manifest),
                None => Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "State storage unavailable",
                ))),
            }
        };
        let mut status = self.shared.status.lock().unwrap();
        settle_manifest_write(
            &mut status,
            &mut self.pending.manifest,
            &mut self.manifest_errors,
            PendingManifest {
                ticket,
                document: manifest,
            },
            result,
            false,
        );
        status.playback_mut().error = family_errors(
            &self.failed_request,
            &self.storage_error,
            &self.manifest_errors,
        );
    }

    /// Publish what is saved for one file: its playback state and its sound choice.
    fn load_playback_state(&mut self, ticket: u64, path: PathBuf, item: Option<ItemId>) {
        let captured = SourceIdentity::capture(&path);
        if let Ok(identity) = &captured {
            self.recognise(identity);
        }
        let saved = &self.document.document.document.document.document;
        let loaded = match captured {
            Ok(identity) => {
                let (state, error) = match saved.resolve(&identity, item.as_ref()) {
                    Ok(state) => (state.cloned(), None),
                    Err(error) => (None, Some(bounded(error))),
                };
                let marks = self.films.as_ref().map(|films| films.marks(&identity));
                LoadedState {
                    state,
                    marks: marks.unwrap_or_default(),
                    ..policy_snapshot(ticket, Some(identity), saved, self.revisions.audio, error)
                }
            }
            Err(error) => policy_snapshot(
                ticket,
                None,
                saved,
                self.revisions.audio,
                Some(bounded(error)),
            ),
        };

        self.shared
            .status
            .lock()
            .unwrap()
            .increments
            .playback
            .publish_loaded(loaded);
    }

    /// A film under another name or in another folder gets what is saved about it. Only a file
    /// as long as a known one is looked into, so opening stays fast.
    fn recognise(&mut self, film: &SourceIdentity) {
        let Ok(films) = &mut self.films else {
            return;
        };
        let path = Path::new(&film.canonical_path);
        if !films.maybe_moved(film) {
            return;
        }
        let Ok(print) = player_state::film_print(path) else {
            return;
        };
        let Some(old) = films.find(&print).cloned() else {
            return;
        };
        let there = SourceIdentity::capture(Path::new(&old.canonical_path));
        let gone = there.is_ok_and(|now| now != old) || !Path::new(&old.canonical_path).exists();
        films.add(film.clone(), print);
        if gone {
            films.drop_place(&old);
        }
        let rebound = |document: &mut IncrementPreferencesDocument| {
            (document.document.document.document.document).rebind(&old, film, gone)
        };
        if let Some(waiting) = &mut self.pending.state {
            // It is written with the next save.
            let _ = rebound(&mut waiting.document);
            let _ = rebound(&mut self.document);
            return;
        }
        let mut candidate = self.document.clone();
        let moved = rebound(&mut candidate);
        if self.write_candidate(&candidate, moved).is_ok() {
            self.document = candidate;
            // Only now, or the place would be lost if this failed.
            let _ = self.write_films();
        }
    }
    fn write_films(&mut self) -> Result<(), String> {
        let films = self.films.as_mut().map_err(|error| error.clone())?;
        let store = (self.store.as_mut()).ok_or("State storage unavailable")?;
        store.save_films(films).map_err(bounded)
    }
    /// So that the film is found again when its name or folder has changed.
    fn register(&mut self, film: &SourceIdentity) -> Result<bool, String> {
        let films = self.films.as_mut().map_err(|error| error.clone())?;
        if films.knows(film) {
            return Ok(false);
        }
        film.check_fresh().map_err(bounded)?;
        let print = player_state::film_print(Path::new(&film.canonical_path)).map_err(bounded)?;
        films.add(film.clone(), print);
        Ok(true)
    }
    fn save_marks(
        &mut self,
        film: &SourceIdentity,
        marks: player_state::Marks,
    ) -> Result<(), String> {
        self.register(film)?;
        let films = self.films.as_mut().map_err(|error| error.clone())?;
        let before = films.clone();
        let written =
            (films.set_marks(film, marks).map_err(bounded)).and_then(|()| self.write_films());
        if written.is_err() {
            self.films = Ok(before);
        }
        written
    }

    /// Save one change together with those that still wait, and publish the outcome.
    fn change_document(&mut self, request: Request, reset_identity: Option<SourceIdentity>) {
        let transport_request = matches!(&request, Request::TransportPreferences { .. });
        let subtitle_request = matches!(&request, Request::SubtitlePreferences { .. });
        let window_request = matches!(&request, Request::WindowPreferences { .. });
        let shortcut_request = matches!(&request, Request::ShortcutPatch { .. });
        let increment_request = matches!(&request, Request::IncrementPreferences { .. });
        let audio_request = matches!(&request, Request::Preferences { .. });
        let (mut candidate, mut next) = self.pending.state.as_ref().map_or_else(
            || (self.document.clone(), self.revisions),
            |desired| (desired.document.clone(), desired.revisions),
        );
        let forget = match &request {
            Request::Forget { film, .. } => Some(film.clone()),
            _ => None,
        };
        let film = match &request {
            Request::Save { update, .. } => (update.media.first().map(|record| &record.identity))
                .or_else(|| update.items.first().map(|record| &record.media))
                .cloned(),
            _ => None,
        };
        let (ticket, applied) = apply_change(request, &mut candidate, &mut next);
        // A copy of the film would bring everything back.
        let copies = match (&forget, &self.films) {
            (Some(Some(film)), Ok(films)) => films.copies(film),
            _ => Vec::new(),
        };
        for copy in &copies {
            (candidate.document.document.document.document).forget(Some(copy));
        }
        let mut result = self.write_candidate(&candidate, applied);
        if forget.is_some() && result.is_ok() {
            // The copy of the time before is a file of its own and must not know the film either.
            result = self.write_candidate(&candidate, Ok(()));
        }
        if let (Some(film), Ok(films)) = (&forget, &mut self.films) {
            match film {
                Some(_) => copies.iter().for_each(|copy| films.drop_place(copy)),
                None => *films = Films::default(),
            }
            // Twice for the same reason.
            let written = self.write_films().and_then(|()| self.write_films());
            if let Err(error) = written
                && result.is_ok()
            {
                result = Err(Error::Io(std::io::Error::other(error)));
            }
        }
        // Nobody waits for this one: without it a moved film is only not recognised.
        if result.is_ok()
            && let Some(film) = film
            && self.register(&film) == Ok(true)
        {
            let _ = self.write_films();
        }
        let reset_error = result
            .as_ref()
            .err()
            .map(|error| bounded(format!("Reset {ticket}: {error}")));
        let mut companion = self.shared.status.lock().unwrap();
        if audio_request
            && let Err(error) = &result
            && !matches!(error, Error::Io(_))
        {
            companion.audio_rejection = Some((ticket, bounded(error)));
        }
        let increment_status = &mut companion.increments;
        match result {
            Ok(()) => {
                self.document = candidate;
                self.revisions = next;
                self.pending.state = None;
                publish_saved(increment_status, ticket, &self.document, self.revisions);
                self.storage_error = None;
            }
            Err(error @ Error::Io(_)) => {
                self.pending.state = Some(PendingDocument {
                    ticket,
                    revisions: next,
                    document: candidate,
                });
                self.storage_error = Some(bounded(format!("Save {ticket}: {error}")));
            }
            Err(error) => {
                if increment_request {
                    increment_status.increment_rejection = Some((ticket, bounded(&error)));
                }
                let companion = &mut increment_status.playback;
                if shortcut_request {
                    companion.shortcut_rejection = Some((ticket, bounded(&error)));
                }
                let outer = &mut companion.playback;
                if window_request {
                    outer.window_rejection = Some((ticket, bounded(&error)));
                }
                let status = &mut outer.playback;
                if subtitle_request {
                    status.subtitle_rejection = Some((ticket, bounded(&error)));
                }
                if transport_request {
                    status.playback.transport_rejection = Some(TransportRejection {
                        ticket,
                        message: bounded(&error),
                    });
                }
                if self.failed_request.is_none() {
                    self.failed_request = Some(bounded(format!("Save {ticket} rejected: {error}")));
                }
            }
        }
        self.shared.cannot_save.store(
            self.pending.state.is_some(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let status = &mut increment_status.playback.playback.playback;
        status.playback.error = family_errors(
            &self.failed_request,
            &self.storage_error,
            &self.manifest_errors,
        );
        if let Some(identity) = reset_identity {
            // This immutable outcome belongs to this exact save attempt.
            // Later pending retries must never turn a failed reset into apply.
            status.publish_loaded(policy_snapshot(
                ticket,
                Some(identity),
                &self.document.document.document.document.document,
                self.revisions.audio,
                reset_error,
            ));
        }
    }

    fn write_candidate(
        &mut self,
        candidate: &IncrementPreferencesDocument,
        applied: Result<(), Error>,
    ) -> Result<(), Error> {
        // Encode first even if storage is unavailable, ensuring retained
        // desired state is bounded and invalid updates cannot poison it.

        applied
            .and_then(|_| candidate.prepare_save())
            .and_then(|prepared| match &mut self.store {
                Some(store) => prepared.commit(store),
                None => Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    self.storage_error
                        .clone()
                        .unwrap_or_else(|| "State storage unavailable".into()),
                ))),
            })
    }

    /// Try every write that still waits one last time.
    fn retry_at_close(&mut self) {
        // One bounded final retry handles a transient final save failure. Never
        // claim a flush merely because a later distinct request happened to work.
        if let Some(desired) = self.pending.state.take()
            && let Some(store) = &mut self.store
        {
            let ticket = desired.ticket;
            match store.save_increment_preferences(&desired.document) {
                Ok(()) => {
                    publish_saved(
                        &mut self.shared.status.lock().unwrap().increments,
                        ticket,
                        &desired.document,
                        desired.revisions,
                    );
                    self.storage_error = None;
                }
                Err(error) => {
                    self.storage_error =
                        Some(bounded(format!("Close retry for Save {ticket}: {error}")))
                }
            }
        }
        if let Some(desired) = self.pending.manifest.take()
            && let Some(store) = &mut self.store
        {
            let result = store.save_playlist_manifest(&desired.document);
            let mut status = self.shared.status.lock().unwrap();
            settle_manifest_write(
                &mut status,
                &mut self.pending.manifest,
                &mut self.manifest_errors,
                desired,
                result,
                true,
            );
            status.playback_mut().error = family_errors(
                &self.failed_request,
                &self.storage_error,
                &self.manifest_errors,
            );
        }
        if let Some(desired) = self.pending.cache_prune_settings.take()
            && let Some(store) = &mut self.store
        {
            let result = store.save_cache_prune_settings(&desired.value);
            let mut status = self.shared.status.lock().unwrap();
            settle_cache_prune_settings_write(
                &mut status,
                &mut self.pending.cache_prune_settings,
                &mut self.cache_prune_settings_errors,
                desired,
                result,
                true,
            );
        }
        let (shared, pending) = (&self.shared, &mut self.pending);
        family::retry_at_close::<CacheCapacitySettings>(shared, self.store.as_mut(), pending);
        family::retry_at_close::<CacheAutoCleanupSettings>(shared, self.store.as_mut(), pending);
        family::retry_at_close::<Arc<ProcessingSettings>>(shared, self.store.as_mut(), pending);
        family::retry_at_close::<SubtitleProcessingPreferences>(
            shared,
            self.store.as_mut(),
            pending,
        );
        family::retry_at_close::<ThumbnailPreferences>(shared, self.store.as_mut(), pending);
        family::retry_at_close::<CacheExpirySettings>(shared, self.store.as_mut(), pending);
        family::retry_at_close::<Arc<CacheLocationSettings>>(shared, self.store.as_mut(), pending);
    }

    fn release_store(&mut self) {
        if let Some(mut store) = self.store.take()
            && let Err(error) = store.close()
        {
            let release_error = Some(bounded(format!("Close lock release failed: {error}")));
            self.storage_error = combined_errors(&release_error, &self.storage_error);
        }
    }

    /// Tell the window that the store is closed, and whether everything was saved.
    fn publish_closed(&self, closing: u64) {
        let mut companion = self.shared.status.lock().unwrap();
        let playback = companion.playback_mut();
        // Startup and ordinary rejection remain scoped to the optional family.
        let families = [
            &self.pending.cache_location_settings.errors.close,
            &self.pending.thumbnail_preferences.errors.close,
            &self.pending.processing_settings.errors.close,
            &self.pending.subtitle_processing.errors.close,
            &self.pending.cache_auto_cleanup_settings.errors.close,
            &self.pending.cache_expiry_settings.errors.close,
        ];
        let families = families
            .into_iter()
            .fold(None, |all, next| combined_errors(&all, next));
        playback.error = combined_errors(
            &families,
            &family_errors(
                &self.failed_request,
                &self.storage_error,
                &self.manifest_errors,
            ),
        );
        playback.closed = true;
        if playback.error.is_none() {
            playback.flushed_ticket = closing;
        }
    }
}

/// Put the change of one request into the document and note its ticket.
fn apply_change(
    request: Request,
    candidate: &mut IncrementPreferencesDocument,
    next: &mut Revisions,
) -> (u64, Result<(), Error>) {
    match request {
        Request::Save { ticket, update } => {
            (ticket, candidate.document.merge_playback_document(update))
        }
        Request::Preferences { ticket, value } => {
            next.audio = ticket;
            let saved = &mut candidate.document.document.document.document;
            (ticket, saved.set_audio_preferences(value))
        }
        Request::SubtitlePreferences { ticket, value } => {
            next.subtitle = ticket;
            let saved = &mut candidate.document.document.document;
            let applied = match value {
                Some(value) => saved.set_subtitle_preferences(value),
                None => saved.reset_subtitle_preferences(),
            };
            (ticket, applied)
        }
        Request::TransportPreferences { ticket, value } => {
            next.transport = ticket;
            let saved = &mut candidate.document.document.document.document;
            let applied = match value {
                Some(value) => saved.set_transport_preferences(value),
                None => saved.reset_transport_preferences(),
            };
            (ticket, applied)
        }
        Request::WindowPreferences { ticket, value } => {
            next.window = ticket;
            let saved = &mut candidate.document.document;
            let applied = match value {
                Some(value) => saved.set_window_preferences(value),
                None => saved.reset_window_preferences(),
            };
            (ticket, applied)
        }
        Request::IncrementPreferences { ticket, value } => {
            next.increment = ticket;
            let applied = value.map_or(Ok(()), |value| {
                value
                    .validate()
                    .map_err(|error| Error::Corrupt(error.to_string()))
            });
            if applied.is_ok() {
                candidate.increment_preferences = value;
            }
            (ticket, applied)
        }
        Request::ShortcutPatch { ticket, patch } => {
            next.shortcut = ticket;
            (ticket, candidate.document.apply_shortcut_patch(&patch))
        }
        Request::Override {
            ticket,
            identity,
            value,
        } => {
            let saved = &mut candidate.document.document.document.document;
            (ticket, saved.set_audio_override(identity, value))
        }
        Request::ResetAudioOverrideAndLoad { ticket, identity } => {
            let saved = &mut candidate.document.document.document.document;
            (ticket, saved.set_audio_override(identity, None))
        }
        Request::Forget { ticket, film } => {
            candidate
                .document
                .document
                .document
                .document
                .forget(film.as_ref());
            (ticket, Ok(()))
        }
        Request::Load { .. }
        | Request::Marks { .. }
        | Request::CacheStartup { .. }
        | Request::CacheHistory(_)
        | Request::CacheMigration(_)
        | Request::CacheLocationSettings { .. }
        | Request::CachePruneSettings { .. }
        | Request::CacheCapacitySettings { .. }
        | Request::CacheAutoCleanupSettings { .. }
        | Request::ProcessingSettings(_)
        | Request::SubtitleProcessing(_)
        | Request::ThumbnailPreferences { .. }
        | Request::CacheExpirySettings { .. }
        | Request::LoadAudioPolicy { .. }
        | Request::LoadPlaylistManifest { .. }
        | Request::SavePlaylistManifest { .. } => unreachable!(),
    }
}
