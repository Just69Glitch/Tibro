//! One enrollment attempt per exact owner publication; optional errors stay local.
use super::State;
use crate::state_worker::{CacheHistoryKey, CacheHistoryResult, PersistenceSubmitError};
use crate::words::key;
use player_state::RootAttestation;
use std::sync::Arc;

#[derive(Clone, Default)]
pub(in crate::app) struct CacheHistoryStatus {
    pub roots: Option<Arc<Vec<RootAttestation>>>,
    pub pending_ticket: Option<u64>,
    pub attempted: bool,
    pub remembered_ticket: u64,
    pub error: Option<String>,
}
#[derive(Default)]
pub(in crate::app) struct Settings {
    roots: Option<Arc<Vec<RootAttestation>>>,
    remembered_ticket: u64,
    attempted: Option<Arc<RootAttestation>>,
    pending: Option<CacheHistoryKey>,
    family_error: Option<String>,
    admission_error: Option<String>,
}

impl State {
    pub(super) fn cache_history_control_admission(&self) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if self.cache_history.pending.is_some()
            || self.cache_migration_control_busy()
            || self.cache_capacity_settings_pending()
        {
            return Err(PersistenceSubmitError::Busy);
        }
        let worker = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?;
        let status = worker.status_with_cache_history();
        if status.playback.closed {
            return Err(PersistenceSubmitError::Closed);
        }
        if !status.playback.ready {
            return Err(PersistenceSubmitError::Busy);
        }
        if self.thumbnails.as_ref().is_some_and(|bridge| {
            bridge.client_snapshot().state != player_thumbnails::client::ClientState::Ready
                || bridge.inspect_root_attestation().is_err()
        }) {
            return Err(PersistenceSubmitError::Busy);
        }
        Ok(())
    }
    pub(super) fn request_cache_history_refresh(&mut self) -> Result<(), PersistenceSubmitError> {
        self.cache_history_control_admission()?;
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        // This existing optional-family command performs bounded catalog reads
        // on the Store owner; it is never a source-bearing startup mutation.
        let key = self.storage.as_ref().unwrap().load_cache_history(ticket)?;
        self.storage_next = next;
        self.cache_history.pending = Some(key);
        self.cache_history.admission_error = None;
        Ok(())
    }
    pub(in crate::app) fn cache_history_status(&self) -> CacheHistoryStatus {
        CacheHistoryStatus {
            roots: self.cache_history.roots.clone(),
            pending_ticket: self
                .cache_history
                .pending
                .as_ref()
                .map(CacheHistoryKey::ticket),
            attempted: self.cache_history.attempted.is_some(),
            remembered_ticket: self.cache_history.remembered_ticket,
            error: self
                .cache_history
                .admission_error
                .clone()
                .or_else(|| self.cache_history.family_error.clone()),
        }
    }
    pub(in crate::app) fn cache_history_results_drained(&self) -> bool {
        self.cache_history.pending.is_none()
    }

    pub(in crate::app) fn poll_cache_history(&mut self) {
        let Some(worker) = self.storage.as_ref() else {
            return;
        };
        let status = worker.status_with_cache_history();
        self.cache_history.roots = status.roots;
        self.cache_history.remembered_ticket = status.remembered_ticket;
        self.cache_history.family_error = status.error;
        // Exact accepted results remain collectable after shutdown/Store Close.
        if let Some(key) = &self.cache_history.pending
            && let Some(receipt) = worker.take_cache_history_result(key)
        {
            self.cache_history.pending = None;
            match receipt.result {
                CacheHistoryResult::Remembered { roots } | CacheHistoryResult::Loaded { roots } => {
                    self.cache_history.roots = Some(roots);
                    self.cache_history.family_error = None;
                    self.cache_history.admission_error = None;
                }
                CacheHistoryResult::Unavailable => {
                    self.cache_history.family_error.get_or_insert_with(|| {
                        key::MESSAGES_STORAGE_HISTORY_UNAVAILABLE_RETRY.into()
                    });
                }
            }
        }
        if self.shutdown
            || self.storage_close.is_some()
            || self.cache_history.pending.is_some()
            || !status.playback.ready
            || status.playback.closed
        {
            return;
        }
        let Some(root) = self
            .thumbnails
            .as_ref()
            .and_then(|bridge| bridge.inspect_root_attestation().ok())
        else {
            return;
        };
        if self
            .cache_history
            .attempted
            .as_ref()
            .is_some_and(|prior| Arc::ptr_eq(prior, &root))
        {
            return;
        }
        let _ = self.submit_cache_history_root(root);
    }

    fn submit_cache_history_root(
        &mut self,
        root: Arc<RootAttestation>,
    ) -> Result<(), PersistenceSubmitError> {
        // One actual attempt, including a rejected admission; only an explicit
        // retry or a genuinely new owner publication can attempt again.
        self.cache_history.attempted = Some(root.clone());
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        let result = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?
            .remember_cache_root(ticket, root);
        match result {
            Ok(key) => {
                self.storage_next = next;
                self.cache_history.pending = Some(key);
                self.cache_history.admission_error = None;
                Ok(())
            }
            Err(error) => {
                self.cache_history.admission_error =
                    Some(key::MESSAGES_STORAGE_HISTORY_NOT_ACCEPTED.into());
                Err(error)
            }
        }
    }

    pub(super) fn retry_cache_history_enrollment(&mut self) -> Result<(), PersistenceSubmitError> {
        self.cache_history_control_admission()?;
        let root = self
            .thumbnails
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?
            .inspect_root_attestation()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.submit_cache_history_root(root)
    }
}
