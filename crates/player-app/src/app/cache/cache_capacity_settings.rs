//! Separate durable intent from the application on the existing Cache owner.
use super::State;
use crate::playback_thumbnails::{PlaybackThumbnailMode, PlaybackThumbnails};
use crate::state_worker::{
    CacheCapacitySettingsPersistenceStatus, CacheStartupClaim, CacheStartupReceipt,
    CacheStartupResult, PersistenceStatus, PersistenceSubmitError,
};
use player_cache::{CacheOptions, Limits};
use player_core::cache_capacity_settings::CacheCapacitySettings;
use player_jobs::{CapacityId, CapacityResult, CapacitySubmitError, ServiceState};
use player_thumbnails::client::ClientState;
use std::sync::Arc;

enum Prepared {
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    Explicit(CacheOptions, PlaybackThumbnailMode),
    // Keep the immutable payload shared until the actual owner handoff.
    Product(Arc<CacheStartupReceipt>),
    Migration(Box<PreparedMigration>),
}
// One bounded startup handoff payload; boxing this private variant avoids
// inflating every Explicit/Product slot and does not change public lease types.
struct PreparedMigration {
    options: CacheOptions,
    mode: PlaybackThumbnailMode,
    proof: player_jobs::VerifiedMigrationCopy,
    key: crate::state_worker::CacheMigrationKey,
    decision: Arc<crate::state_worker::CacheMigrationDecisionReceipt>,
}

#[derive(Default)]
pub(in crate::app) struct Settings {
    desired: Option<(u64, CacheCapacitySettings)>,
    save: Option<u64>,
    prepared: Option<Prepared>,
    managed: bool,
    product_owner: bool,
    opening: Option<(u64, Limits)>,
    flight: Option<(u64, CapacityId)>,
    acknowledged: Option<(u64, Limits)>,
    persistence_notice: Option<String>,
    failed: Option<u64>,
    notice: Option<String>,
}
impl Settings {
    pub(super) fn product_receipt(&self) -> Option<&Arc<CacheStartupReceipt>> {
        match self.prepared.as_ref() {
            Some(Prepared::Product(receipt)) => Some(receipt),
            _ => None,
        }
    }
    pub(in crate::app) fn owner_activation_pending(&self, has_owner: bool) -> bool {
        self.save.is_some() || self.activation_pending(self.desired.map(|v| v.0), has_owner)
    }
    pub(in crate::app) fn discard_prepared(&mut self) {
        self.prepared = None;
        self.opening = None;
    }
    pub(in crate::app) fn store_unavailable(&mut self) {
        if self.prepared.take().is_some() {
            self.notice = Some("Cache capacity settings unavailable; previews are disabled".into());
        }
    }
    fn activation_pending(&self, revision: Option<u64>, has_owner: bool) -> bool {
        self.prepared.is_some()
            || self.opening.is_some()
            || self.flight.is_some()
            || (self.managed
                && has_owner
                && revision.is_some()
                && self.failed != revision
                && self.acknowledged.map(|v| v.0) != revision)
    }
}
fn limits(value: CacheCapacitySettings) -> Limits {
    Limits {
        owned_bytes: value.owned_bytes,
        artifact_bytes: value.artifact_bytes,
    }
}
fn playback(status: &CacheCapacitySettingsPersistenceStatus) -> &PersistenceStatus {
    &status
        .playback
        .playback
        .playback
        .playback
        .playback
        .playback
        .playback
        .playback
}

impl State {
    pub(in crate::app) fn migration_thumbnail_startup_pending(&self) -> bool {
        self.capacity.prepared.is_some() || self.capacity.opening.is_some()
    }
    pub(super) fn prepare_migration_thumbnail_startup(
        &mut self,
        options: CacheOptions,
        mode: PlaybackThumbnailMode,
        proof: player_jobs::VerifiedMigrationCopy,
        key: crate::state_worker::CacheMigrationKey,
        decision: Arc<crate::state_worker::CacheMigrationDecisionReceipt>,
    ) {
        if !self.shutdown && self.thumbnails.is_none() && self.capacity.prepared.is_none() {
            self.install_thumbnail_startup(Prepared::Migration(Box::new(PreparedMigration {
                options,
                mode,
                proof,
                key,
                decision,
            })));
        }
    }
    pub(super) fn prepare_product_thumbnail_startup(&mut self, receipt: Arc<CacheStartupReceipt>) {
        if !self.shutdown && self.thumbnails.is_none() && self.capacity.prepared.is_none() {
            self.install_thumbnail_startup(Prepared::Product(receipt));
        }
    }
    fn install_thumbnail_startup(&mut self, prepared: Prepared) {
        self.capacity.managed = true;
        self.capacity.prepared = Some(prepared);
    }
    pub(in crate::app) fn cache_capacity_settings(&self) -> Option<CacheCapacitySettings> {
        self.capacity.desired.map(|v| v.1)
    }
    pub(in crate::app) fn cache_capacity_settings_revision(&self) -> Option<u64> {
        self.capacity.desired.map(|v| v.0)
    }
    pub(in crate::app) fn cache_capacity_effective_limits(&self) -> Option<Limits> {
        self.background_diagnostics_observation()?
            .cache
            .map(|owner| owner.limits)
    }

    pub(in crate::app) fn cache_capacity_settings_pending(&self) -> bool {
        let fresh = self
            .storage
            .as_ref()
            .map(|w| w.status_with_cache_capacity_settings_activity());
        let revision = fresh
            .as_ref()
            .and_then(|(s, _)| s.settings.map(|_| s.revision))
            .or(self.cache_capacity_settings_revision());
        self.capacity.save.is_some()
            || fresh.is_some_and(|(_, retry)| retry.is_some())
            || (!self.shutdown
                && self
                    .capacity
                    .activation_pending(revision, self.thumbnails.is_some()))
    }

    fn observe_capacity_store(&mut self, status: &CacheCapacitySettingsPersistenceStatus) {
        if let Some(value) = status.settings
            && self
                .cache_capacity_settings_revision()
                .is_none_or(|v| v <= status.revision)
        {
            self.capacity.desired = Some((status.revision, value));
        }
        // A Store failure can outlive the local submission ticket and an older
        // Cache receipt. Retain the worker's bounded failure independently of
        // activation feedback until the worker clears it.
        self.capacity.persistence_notice = status.settings.and_then(|_| status.error.clone());
        if let Some(ticket) = self.capacity.save {
            let committed = status.revision == ticket && status.settings.is_some();
            if committed && self.thumbnails.is_none() && self.capacity.prepared.is_none() {
                self.capacity.notice =
                    Some("Cache capacity settings saved for the next preview startup".into());
            }
            if committed
                || status.rejection.as_ref().is_some_and(|r| r.0 == ticket)
                || playback(status).closed
            {
                self.capacity.save = None;
            }
        }
    }
    pub(in crate::app) fn sync_cache_capacity(
        &mut self,
        status: &CacheCapacitySettingsPersistenceStatus,
        retry: Option<u64>,
    ) {
        self.observe_capacity_store(status);
        if self.shutdown {
            self.capacity.discard_prepared();
            self.collect_capacity_result();
            return;
        }
        if !self.capacity.managed {
            return;
        }
        if self.capacity.prepared.is_some() {
            if status.settings.is_none() {
                if playback(status).ready
                    || playback(status).closed
                    || status.error.is_some()
                    || playback(status).error.is_some()
                {
                    if self.capacity.product_receipt().is_some() {
                        self.note_cache_location_no_owner(
                            "Cache capacity settings are unavailable; preview startup is disabled",
                        );
                    }
                    self.capacity.store_unavailable();
                }
                return;
            }
            if !playback(status).ready || playback(status).closed {
                return;
            }
            let (revision, value) = self.capacity.desired.expect("readable capacity authority");
            let initial = limits(value);
            let product = self.capacity.product_receipt().is_some();
            if product {
                match self.claim_product_cache_startup_for_prepared() {
                    CacheStartupClaim::Ready => {}
                    CacheStartupClaim::Busy => return,
                    _ => {
                        self.capacity.discard_prepared();
                        return;
                    }
                }
            }
            if let Some(Prepared::Migration(prepared)) = self.capacity.prepared.as_ref() {
                let PreparedMigration { key, decision, .. } = prepared.as_ref();
                if self.defer_product_cache_startup_activation() {
                    return;
                }
                let claim = self
                    .storage
                    .as_ref()
                    .map(|w| w.try_claim_cache_migration_handoff(key, decision));
                if claim != Some(crate::state_worker::CacheMigrationClaim::AlreadyClaimed) {
                    self.capacity.discard_prepared();
                    return;
                }
            }
            let (mut options, mode, verification, migration_key) = match self
                .capacity
                .prepared
                .take()
                .expect("prepared Cache options")
            {
                Prepared::Explicit(options, mode) => (options, mode, None, None),
                Prepared::Migration(prepared) => {
                    let PreparedMigration {
                        options,
                        mode,
                        proof,
                        key,
                        ..
                    } = *prepared;
                    (options, mode, Some(proof), Some(key))
                }
                Prepared::Product(receipt) => {
                    let CacheStartupResult::Prepared(prepared) = &receipt.result else {
                        self.note_cache_location_no_owner(
                            "Preview cache preparation is unavailable",
                        );
                        return;
                    };
                    // The existing owner consumes CacheOptions. Clone its bounded path
                    // payload once, only after the final exact-key/Arc Ready claim.
                    (prepared.options.clone(), prepared.mode, None, None)
                }
            };
            options.limits = initial;

            let started = if let Some(proof) = verification {
                PlaybackThumbnails::start_verified_migration(options, mode, proof)
            } else {
                let started = PlaybackThumbnails::start_with_admission_limits(options, mode);
                started
            };
            match started {
                Ok(mut bridge) => {
                    if let Some(key) = &migration_key
                        && !self.note_cache_migration_owner_started(
                            key,
                            bridge.cache_owner_token().clone(),
                        )
                    {
                        bridge.close();
                        self.thumbnails = Some(bridge);
                        self.capacity.failed = Some(revision);
                        self.thumbnail_error =
                            Some("Cache migration owner attribution changed".into());
                        return;
                    }
                    let _ = bridge.set_capacity_admission_paused(true);
                    if let Err(error) =
                        bridge.set_preferences(self.effective_thumbnail_preferences())
                    {
                        bridge.close();
                        self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
                    }
                    self.install_font_cache(&bridge);
                    self.thumbnails = Some(bridge);
                    self.capacity.product_owner = product;
                    self.capacity.opening = Some((revision, initial));
                }
                Err(_) => {
                    if product {
                        self.note_cache_location_no_owner("Preview cache owner could not start");
                    }
                    self.thumbnail_error = Some("Preview worker could not start".into());
                    return;
                }
            }
        }

        if let (Some((revision, expected)), Some(bridge)) =
            (self.capacity.opening, self.thumbnails.as_ref())
        {
            let observed = bridge.background_diagnostics();
            if observed.client_state == ClientState::Ready
                && observed.service_state == ServiceState::Ready
                && observed.cache.is_some()
            {
                // Ready proves that the owner opened with its constructor arguments.
                // An independent control may already have changed the current limits.
                self.capacity.acknowledged = Some((revision, expected));
                self.capacity.opening = None;
            } else if matches!(
                observed.client_state,
                ClientState::Exited | ClientState::Failed
            ) || observed.service_state == ServiceState::Exited
            {
                self.capacity.opening = None;
                self.capacity.failed = Some(revision);
                self.capacity.notice =
                    Some("Preview cache could not open with saved capacity".into());
                if self.capacity.product_owner {
                    self.note_cache_location_no_owner("Preview cache owner could not open");
                }
            }
        }
        self.collect_capacity_result();
        let Some((revision, value)) = self.capacity.desired else {
            return;
        };
        let Some(bridge) = self.thumbnails.as_ref() else {
            return;
        };
        let busy_save = self.capacity.save.is_some() || retry.is_some();
        let applying = self.capacity.activation_pending(Some(revision), true);
        let pause = busy_save || applying || self.capacity.failed == Some(revision);
        let _ = bridge.set_capacity_admission_paused(pause);
        if !applying
            || busy_save
            || self.capacity.flight.is_some()
            || self.capacity.opening.is_some()
        {
            return;
        }

        let requested = limits(value);

        match bridge.request_capacity_limits(requested) {
            Ok(id) => self.capacity.flight = Some((revision, id)),
            Err(CapacitySubmitError::Busy | CapacitySubmitError::NotReady) => {}
            Err(reason) => {
                self.capacity.failed = Some(revision);
                self.capacity.notice = Some(format!("Could not apply cache capacity: {reason}"));
            }
        }
    }
    fn collect_capacity_result(&mut self) {
        let Some((revision, id)) = self.capacity.flight else {
            return;
        };
        let Some(bridge) = &self.thumbnails else {
            return;
        };

        let outcome = bridge.take_capacity_result(id);
        if outcome.is_none() && !bridge.is_exited() {
            return;
        }
        self.capacity.flight = None;
        match outcome {
            Some(CapacityResult::Applied(actual)) => {
                self.capacity.acknowledged = Some((revision, actual));
                self.capacity.failed = None;
                self.capacity.notice = Some(format!("Cache capacity revision {revision} applied"));
            }
            _ if self.shutdown => {}
            other => {
                self.capacity.failed = Some(revision);
                self.capacity.notice = Some(match other {
                    Some(CapacityResult::Failed(e)) => {
                        format!("Failed to apply cache capacity: {e}")
                            .chars()
                            .take(200)
                            .collect()
                    }
                    _ => "Cache capacity application cancelled or unavailable".into(),
                });
            }
        }
    }
    pub(in crate::app) fn set_cache_capacity_settings(
        &mut self,
        value: CacheCapacitySettings,
    ) -> Result<(), PersistenceSubmitError> {
        self.submit_capacity(Some(value))
    }

    fn submit_capacity(
        &mut self,
        value: Option<CacheCapacitySettings>,
    ) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        value
            .unwrap_or_default()
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        let (status, retry) = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?
            .status_with_cache_capacity_settings_activity();
        if playback(&status).closed {
            return Err(PersistenceSubmitError::Closed);
        }
        if !playback(&status).ready || status.settings.is_none() {
            return Err(PersistenceSubmitError::Invalid);
        }
        self.observe_capacity_store(&status);
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        if self.capacity.managed
            && let Some(b) = &self.thumbnails
        {
            let _ = b.set_capacity_admission_paused(true);
        }
        let worker = self.storage.as_ref().expect("captured persistence owner");
        let result = match value {
            Some(value) => worker.set_cache_capacity_settings(ticket, value),
            None => worker.reset_cache_capacity_settings(ticket),
        };
        if let Err(reason) = result {
            self.sync_cache_capacity(&status, retry);
            return Err(reason);
        }
        self.storage_next = next;
        self.capacity.save = Some(ticket);
        self.capacity.notice = Some("Cache capacity save pending".into());
        Ok(())
    }
}
