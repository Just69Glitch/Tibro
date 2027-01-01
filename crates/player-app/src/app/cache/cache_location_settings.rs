//! Future startup intent and one exact, revocable product cache preparation.
use super::State;
use crate::{
    state_worker::{
        CacheLocationSettingsPersistenceStatus, CacheStartupClaim, CacheStartupKey,
        CacheStartupReceipt, CacheStartupResult, CacheStartupUnavailable, PersistenceSubmitError,
    },
    thumbnail_configuration::{CacheLocationProvenance, CacheStartupPlan},
};
use player_core::cache_location_settings::CacheLocationSettings;
use player_core::jobs::CancelDisposition;

use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum CacheLocationPhase {
    #[default]
    Unavailable,
    NoOwner,
    Pending,
    Prepared,
    Deferred,
    Activated,
    RestartRequired,
    Closed,
}

#[derive(Default)]
pub(in crate::app) struct Settings {
    pub(in crate::app) startup_key: Option<CacheStartupKey>,
    pub(in crate::app) startup_receipt: Option<Arc<CacheStartupReceipt>>,
    committed: Option<(u64, Arc<CacheLocationSettings>)>,
    save_ticket: Option<u64>,
    retry_ticket: Option<u64>,
    family_error: Option<String>,
    phase: CacheLocationPhase,
    provenance: Option<CacheLocationProvenance>,
    notice: Option<&'static str>,
    registration_attempted: bool,
    result_observed: bool,
}

impl State {
    pub(in crate::app) fn observe_cache_location_store(
        &mut self,
        status: &CacheLocationSettingsPersistenceStatus,
        retry: Option<u64>,
    ) {
        if self
            .cache_location
            .committed
            .as_ref()
            .is_some_and(|(revision, _)| *revision > status.revision)
        {
            return;
        }
        if let Some(value) = &status.settings
            && self
                .cache_location
                .committed
                .as_ref()
                .is_none_or(|(revision, _)| *revision < status.revision)
        {
            self.cache_location.committed = Some((status.revision, Arc::clone(value)));
        }
        self.cache_location.retry_ticket = retry;
        if self.cache_location.family_error.as_ref() != status.error.as_ref() {
            self.cache_location.family_error.clone_from(&status.error);
        }
        if let Some(ticket) = self.cache_location.save_ticket {
            if status.revision == ticket && status.settings.is_some() {
                self.cache_location.save_ticket = None;
                self.cache_location.notice = Some("Cache location saved for the next startup");
            } else if status
                .rejection
                .as_ref()
                .is_some_and(|(rejected, _)| *rejected == ticket)
            {
                self.cache_location.save_ticket = None;
                self.cache_location.notice = Some("Cache location save was rejected");
            } else if status.playback.closed {
                self.cache_location.save_ticket = None;
            }
        }
        if status.playback.closed {
            self.cache_location.phase = CacheLocationPhase::Closed;
        } else if self.cache_location.startup_key.is_none() && status.playback.ready {
            self.cache_location.phase = CacheLocationPhase::NoOwner;
        }
    }
    pub(in crate::app) fn request_product_cache_startup(
        &mut self,
        plan: CacheStartupPlan,
    ) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if self.cache_location.registration_attempted || self.cache_location.startup_key.is_some() {
            return Err(PersistenceSubmitError::Invalid);
        }
        self.cache_location.registration_attempted = true;
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        let result = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)
            .and_then(|worker| worker.request_cache_startup(ticket, plan));
        match result {
            Ok(key) => {
                self.storage_next = next;
                self.cache_location.startup_key = Some(key);
                self.cache_location.phase = CacheLocationPhase::Pending;
                self.cache_location.notice = Some("Preview cache startup pending");
                Ok(())
            }
            Err(error) => {
                self.note_cache_location_no_owner("Preview cache startup could not be admitted");
                Err(error)
            }
        }
    }
    pub(in crate::app) fn poll_product_cache_startup(&mut self) {
        if self.cache_location.startup_receipt.is_none()
            && let (Some(worker), Some(key)) = (&self.storage, &self.cache_location.startup_key)
        {
            self.cache_location.startup_receipt = worker.take_cache_startup_result(key);
        }
        if self.cache_location.result_observed {
            return;
        }
        let Some(receipt) = self.cache_location.startup_receipt.as_ref() else {
            return;
        };
        self.cache_location.result_observed = true;
        if self.cache_location.startup_key.as_ref() != Some(&receipt.key) {
            self.note_cache_location_no_owner("Preview cache startup identity is unavailable");
            return;
        }
        match &receipt.result {
            CacheStartupResult::Prepared(prepared) => {
                self.cache_location.provenance = Some(prepared.provenance);
                if self.shutdown {
                    self.cache_location.phase = CacheLocationPhase::Closed;
                } else if receipt.cancellation_observed
                    || self.cache_location.phase == CacheLocationPhase::RestartRequired
                {
                    self.cache_location.phase = CacheLocationPhase::RestartRequired;
                    self.cache_location.notice = Some(if receipt.effects.parent_ready_observed {
                        "Preview parent was prepared; changed startup requires a restart"
                    } else {
                        "Preview startup changed; restart to enable the cache"
                    });
                } else {
                    self.cache_location.phase = CacheLocationPhase::Prepared;
                    self.cache_location.notice =
                        Some("Preview parent prepared; waiting for admission");
                    self.prepare_product_thumbnail_startup(Arc::clone(receipt));
                }
            }
            CacheStartupResult::Unavailable(reason) => {
                let notice = match reason {
                    CacheStartupUnavailable::StoreUnavailable => {
                        "Preview cache settings are unavailable"
                    }
                    CacheStartupUnavailable::StorePending => {
                        "Pending saved changes require another preview startup"
                    }
                    CacheStartupUnavailable::Selection(_) => {
                        "Preview cache location is unavailable"
                    }
                    CacheStartupUnavailable::UnsafeDestination => {
                        "Preview cache destination could not be authenticated"
                    }
                    CacheStartupUnavailable::ParentPreparationFailed => {
                        "Preview cache parent could not be prepared"
                    }
                    CacheStartupUnavailable::ObsoleteAuthority => {
                        "Preview cache settings changed during startup"
                    }
                };
                self.note_cache_location_no_owner(notice);
            }
            CacheStartupResult::Cancelled => {
                self.cache_location.phase = if self.shutdown {
                    CacheLocationPhase::Closed
                } else {
                    CacheLocationPhase::RestartRequired
                };
                self.cache_location.notice =
                    Some("Preview cache startup cancelled; restart to enable it");
            }
        }
    }
    /// The cache starts or changes its size and takes no requests meanwhile.
    pub(in crate::app) fn cache_opening(&self) -> bool {
        self.cache_capacity_settings_pending()
            || match &self.thumbnails {
                Some(cache) => cache.is_starting(),
                None => matches!(
                    self.cache_location.phase,
                    CacheLocationPhase::Pending
                        | CacheLocationPhase::Prepared
                        | CacheLocationPhase::Deferred
                ),
            }
    }
    pub(super) fn defer_product_cache_startup_activation(&self) -> bool {
        self.shutdown || self.thumbnail_mailbox_pending || self.pending_import.is_some()
    }
    pub(in crate::app) fn fence_cache_startup_for_accepted_source(&mut self) {
        self.cancel_cache_migration();
        let (Some(worker), Some(key)) = (&self.storage, &self.cache_location.startup_key) else {
            return;
        };
        if matches!(
            worker.cancel_cache_startup(key),
            CancelDisposition::Accepted | CancelDisposition::AlreadyRequested
        ) {
            self.cache_location.phase = CacheLocationPhase::RestartRequired;
            self.cache_location.notice =
                Some("Preview startup changed; restart to enable the cache");
        }
    }
    pub(super) fn claim_product_cache_startup_for_prepared(&mut self) -> CacheStartupClaim {
        if self.defer_product_cache_startup_activation() {
            self.cache_location.phase = CacheLocationPhase::Deferred;
            return CacheStartupClaim::Busy;
        }
        let claim = match (
            &self.storage,
            &self.cache_location.startup_key,
            &self.cache_location.startup_receipt,
            self.capacity.product_receipt(),
        ) {
            (Some(worker), Some(key), Some(receipt), Some(prepared))
                if *key == prepared.key && Arc::ptr_eq(receipt, prepared) =>
            {
                worker.try_claim_cache_startup_activation(key, prepared)
            }
            _ => CacheStartupClaim::Obsolete,
        };
        match claim {
            CacheStartupClaim::Ready => {
                self.cache_location.phase = CacheLocationPhase::Activated;
                self.cache_location.notice = Some("Preview cache owner admitted");
            }
            CacheStartupClaim::Busy => self.cache_location.phase = CacheLocationPhase::Deferred,
            _ => {
                self.cache_location.phase = if self.shutdown {
                    CacheLocationPhase::Closed
                } else {
                    CacheLocationPhase::RestartRequired
                };
                self.cache_location.notice =
                    Some("Preview cache startup is obsolete; restart to enable it");
            }
        }
        claim
    }
    pub(in crate::app) fn note_cache_location_no_owner(&mut self, notice: &'static str) {
        self.cache_location.phase = if self.shutdown {
            CacheLocationPhase::Closed
        } else {
            CacheLocationPhase::NoOwner
        };
        self.cache_location.notice = Some(notice);
    }
    pub(in crate::app) fn cache_location_close_ok(&self) -> bool {
        if self.cache_location.startup_key.is_some()
            && self.cache_location.startup_receipt.is_none()
        {
            return false;
        }
        self.storage.as_ref().is_none_or(|worker| {
            let (status, retry) = worker.status_with_cache_location_settings_activity();
            self.cache_location.save_ticket.is_none()
                && retry.is_none()
                && (status.settings.is_none() || status.error.is_none())
        })
    }
}
