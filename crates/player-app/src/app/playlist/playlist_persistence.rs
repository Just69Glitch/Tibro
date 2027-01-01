//! Portable playlist snapshots through the existing bounded Store worker.
use super::*;
use crate::words::{cut, key, with};
use player_state::{ItemId, PlaylistManifest};

#[derive(Default)]
pub(in crate::app) struct Settings {
    enabled: bool,
    resolved: bool,
    load_ticket: Option<u64>,
    initial_revision: Option<u64>,
    pristine: bool,
    available: bool,
    selected_hint: Option<ItemId>,
    dirty: Option<Arc<PlaylistManifest>>,
    pending: Option<u64>,
    admitted_revision: Option<u64>,
    captured_revision: Option<u64>,
    notice: Option<String>,
}

impl State {
    pub(in crate::app) fn enable_playlist_persistence(&mut self) {
        if self.manifest_persistence.enabled {
            return;
        }
        self.manifest_persistence.enabled = true;
        self.manifest_persistence.initial_revision = self
            .playlist
            .as_ref()
            .map(|runtime| runtime.playlist().revision());
        self.manifest_persistence.pristine = self.manifest_runtime_pristine();
        if self.storage.is_none() || self.playlist.is_none() || self.shutdown {
            self.manifest_persistence.resolved = true;
            self.manifest_feedback(key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE);
        }
    }

    pub(in crate::app) fn playlist_mutations_loading(&self) -> bool {
        self.manifest_persistence.enabled && !self.manifest_persistence.resolved
    }

    pub(super) fn capture_playlist_manifest(&mut self) {
        if !self.manifest_persistence.enabled {
            return;
        }
        let Some(runtime) = &self.playlist else {
            self.manifest_local_failure(&with(
                key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_BECAUSE,
                &[&"no collection owner"],
            ));
            return;
        };
        let revision = runtime.playlist().revision();
        if self.manifest_persistence.captured_revision == Some(revision) {
            return;
        }
        self.manifest_persistence.captured_revision = Some(revision);
        if !self.manifest_persistence.resolved || !self.manifest_persistence.available {
            self.manifest_persistence.pristine = false;
            self.manifest_local_failure(
                key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_COLLECTION,
            );
            return;
        }
        let selected = if let Some(current) = runtime.playlist().current() {
            runtime
                .playlist()
                .current_is_attached()
                .then(|| current.id().clone())
        } else {
            self.manifest_persistence
                .selected_hint
                .as_ref()
                .filter(|id| runtime.playlist().details(id).is_some())
                .cloned()
        };
        // The navigation marker follows the in-memory edit, even if the
        // manifest is too large to save. A later reuse of a removed ID is new.
        self.manifest_persistence.selected_hint = selected.clone();
        match runtime.manifest(selected) {
            Ok(manifest) => {
                self.manifest_persistence.dirty = Some(Arc::new(manifest));
                self.manifest_feedback(key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_PENDING);
            }
            Err(error) => self.manifest_local_failure(&with(
                key::MESSAGES_PLAYLIST_PLAYLIST_SNAPSHOT_REJECTED,
                &[&error],
            )),
        }
    }

    pub(in crate::app) fn poll_playlist_persistence(&mut self) {
        use crate::state_worker::PersistenceSubmitError;
        if !self.manifest_persistence.enabled {
            return;
        }
        let Some(worker) = &self.storage else {
            self.manifest_persistence.resolved = true;
            self.manifest_persistence.available = false;
            if self.manifest_persistence.dirty.is_some() {
                self.manifest_local_failure(&with(
                    key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_BECAUSE,
                    &[&"no Store owner"],
                ));
            }
            return;
        };
        let status = worker.status_with_playlist();
        let playback = &status.playback.playback.playback.playback.playback.playback;
        if !self.manifest_persistence.resolved {
            if self.shutdown {
                // Close may drain an admitted load, but cannot restore rows or
                // manufacture a new save after the shutdown boundary.
                self.manifest_persistence.resolved = true;
                self.manifest_persistence.available = false;
                self.manifest_persistence.load_ticket = None;
                self.manifest_feedback(key::MESSAGES_PLAYLIST_LOAD_CANCELLED);
            } else if let Some(ticket) = self.manifest_persistence.load_ticket {
                if let Some(loaded) = status
                    .loaded_manifest
                    .as_ref()
                    .filter(|loaded| loaded.ticket == ticket)
                {
                    self.manifest_persistence.load_ticket = None;
                    self.manifest_persistence.resolved = true;
                    if let Some(error) = &loaded.error {
                        self.manifest_feedback(&with(
                            key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_BECAUSE,
                            &[&error],
                        ));
                    } else if let Some(manifest) = &loaded.document {
                        // Recheck actual owner state unconditionally. An earlier
                        // pristine flag cannot authorize overwriting later work.
                        let pristine = self.manifest_persistence.pristine
                            && self.manifest_runtime_pristine()
                            && self
                                .playlist
                                .as_ref()
                                .map(|runtime| runtime.playlist().revision())
                                == self.manifest_persistence.initial_revision;
                        if pristine {
                            match self.playlist.as_mut().unwrap().restore_manifest(manifest) {
                                Ok(()) => {
                                    self.manifest_persistence.available = true;
                                    self.manifest_persistence.selected_hint =
                                        manifest.selected.clone();
                                    self.manifest_persistence.captured_revision = self
                                        .playlist
                                        .as_ref()
                                        .map(|runtime| runtime.playlist().revision());
                                    let origin = match loaded.recovery {
                                        Some(player_state::Recovery::Empty) => {
                                            key::MESSAGES_PLAYLIST_READY_EMPTY
                                        }
                                        Some(player_state::Recovery::Primary) => {
                                            key::MESSAGES_PLAYLIST_RESTORED
                                        }
                                        Some(player_state::Recovery::Backup) => {
                                            key::MESSAGES_PLAYLIST_RECOVERED_FROM_BACKUP
                                        }
                                        None => key::MESSAGES_PLAYLIST_RESTORED_ORIGIN_UNAVAILABLE,
                                    };
                                    self.manifest_feedback(&with(
                                        key::MESSAGES_PLAYLIST_PLAYLIST_SELECTION_NAVIGATION_MARKER,
                                        &[&origin],
                                    ));
                                }
                                Err(error) => self.manifest_feedback(&with(
                                    key::MESSAGES_PLAYLIST_PLAYLIST_RESTORE_UNAVAILABLE,
                                    &[&error],
                                )),
                            }
                        } else {
                            self.manifest_local_failure(key::MESSAGES_PLAYLIST_RESTORE_CONFLICT);
                        }
                    } else {
                        self.manifest_feedback(&with(
                            key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_BECAUSE,
                            &[&"missing load document"],
                        ));
                    }
                }
            } else if playback.ready
                && !playback.closed
                && self.storage_close.is_none()
                && self.load_flight.is_none()
                && self.pending_save.is_none()
                && self.pending_import.is_none()
                && !(self.pending.is_some() && self.open_loaded.is_none())
            {
                let ticket = self.storage_next;
                if let Some(next) = ticket.checked_add(1) {
                    match self
                        .storage
                        .as_ref()
                        .unwrap()
                        .load_playlist_manifest(ticket)
                    {
                        Ok(()) => {
                            self.storage_next = next;
                            self.manifest_persistence.load_ticket = Some(ticket);
                            self.manifest_feedback(
                                key::MESSAGES_PLAYLIST_LOADING_PLAYLIST_COLLECTION,
                            );
                        }
                        Err(PersistenceSubmitError::Busy) => {}
                        Err(error) => {
                            self.manifest_persistence.resolved = true;
                            self.manifest_feedback(&with(
                                key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_BECAUSE,
                                &[&format_args!("{:?}", error)],
                            ));
                        }
                    }
                } else {
                    self.manifest_persistence.resolved = true;
                    self.manifest_feedback(key::MESSAGES_COUNTER_EXHAUSTED);
                }
            } else if playback.closed {
                self.manifest_persistence.resolved = true;
                self.manifest_feedback(&with(
                    key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_BECAUSE,
                    &[&"Store closed"],
                ));
            }
        }
        if let Some(ticket) = self.manifest_persistence.pending {
            // Drain this receipt, but only report it as the current collection's
            // status if no newer edit (including a rejected one) has occurred.
            let latest = self.manifest_persistence.admitted_revision
                == self.manifest_persistence.captured_revision;
            if let Some((_, message)) = status
                .manifest_rejection
                .as_ref()
                .filter(|(rejected, _)| *rejected == ticket)
            {
                self.manifest_persistence.pending = None;
                self.save_failed = true;
                if latest || self.storage_error.is_none() {
                    self.storage_error = Some(with(
                        key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_REJECTED,
                        &[&message.chars().take(400).collect::<String>()],
                    ));
                }
                if latest {
                    self.manifest_feedback(&with(
                        key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_REJECTED,
                        &[&message],
                    ));
                }
            } else if status.manifest_revision == ticket && status.manifest.is_some() {
                self.manifest_persistence.pending = None;
                if latest {
                    self.manifest_feedback(key::MESSAGES_PLAYLIST_PLAYLIST_SAVED);
                }
            } else if latest && let Some(error) = &playback.error {
                self.manifest_feedback(&with(
                    key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_PENDING_BECAUSE,
                    &[&error],
                ));
            }
        }
        // Collect already-accepted results above, but retain the existing latest
        // dirty snapshot while a cache handoff owns its exact Store authority.
        if self.cache_migration_run_active() {
            return;
        }
        let Some(manifest) = self.manifest_persistence.dirty.clone() else {
            return;
        };
        if !self.manifest_persistence.available || self.storage_close.is_some() || playback.closed {
            self.manifest_local_failure(
                key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE_COLLECTION,
            );
            return;
        }
        let ticket = self.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            self.manifest_local_failure(key::MESSAGES_COUNTER_EXHAUSTED);
            return;
        };
        match self
            .storage
            .as_ref()
            .unwrap()
            .save_playlist_manifest(ticket, manifest)
        {
            Ok(()) => {
                self.storage_next = next;
                self.manifest_persistence.pending = Some(ticket);
                self.manifest_persistence.admitted_revision =
                    self.manifest_persistence.captured_revision;
                self.manifest_persistence.dirty = None;
                self.manifest_feedback(key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_PENDING);
            }
            Err(PersistenceSubmitError::Busy) => {}
            Err(error) => self.manifest_local_failure(&with(
                key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_ADMISSION_REJECTED,
                &[&format_args!("{:?}", error)],
            )),
        }
    }

    pub(in crate::app) fn manifest_can_close(&self) -> bool {
        !self.manifest_persistence.enabled || self.manifest_persistence.dirty.is_none()
    }

    pub(super) fn playlist_persistence_summary(&self) -> String {
        if !self.manifest_persistence.enabled {
            return key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_DISABLED.into();
        }
        let state = if !self.manifest_persistence.resolved {
            key::MESSAGES_PLAYLIST_LOADING_PLAYLIST
        } else if !self.manifest_persistence.available {
            key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_UNAVAILABLE
        } else if self.manifest_persistence.dirty.is_some()
            || self.manifest_persistence.pending.is_some()
        {
            key::MESSAGES_PLAYLIST_PLAYLIST_SAVE_PENDING
        } else {
            key::MESSAGES_PLAYLIST_PLAYLIST_PERSISTENCE_READY
        };
        self.manifest_persistence
            .notice
            .as_ref()
            .map_or_else(|| state.to_owned(), |notice| format!("{state} · {notice}"))
    }

    fn manifest_runtime_pristine(&self) -> bool {
        self.playlist.as_ref().is_some_and(|runtime| {
            runtime.playlist().entries().is_empty()
                && runtime.playlist().current().is_none()
                && runtime.details().is_none()
                && !runtime.inspection_busy()
                && runtime.current_poster_token().is_none()
        }) && self.playlist_open.is_none()
            && self.playlist_play_after_open.is_none()
    }

    fn manifest_feedback(&mut self, message: &str) {
        self.manifest_persistence.notice = Some(cut(message, 180));
    }

    fn manifest_local_failure(&mut self, message: &str) {
        self.manifest_persistence.dirty = None;
        self.save_failed = true;
        self.storage_error = Some(cut(message, 450));
        self.manifest_feedback(message);
    }
}
