//! Saved automatic cleanup on the maintained application and cache owners.
use super::State;
use crate::state_worker::{CacheAutoCleanupSettingsPersistenceStatus, PersistenceSubmitError};
use player_cache::{
    MAX_PRUNE_VICTIMS, MAX_PRUNE_WORK_TIME, PruneError, PruneReport, PruneRequest, PruneStop,
};
use player_core::{cache_auto_cleanup_settings::CacheAutoCleanupSettings, jobs::Priority};
use player_jobs::{CacheCleanupPressure, PruneId, PruneResult, PruneSubmitError, ServiceState};
use player_thumbnails::client::{ClientCacheCleanupObservation, ClientState};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum AutoCleanupPhase {
    #[default]
    Unavailable,
    Off,
    NoOwner,
    Armed,
    WaitingForIdle,
    CoolingDown,
    Running,
    Blocked,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum AutoCleanupTrigger {
    OwnerReady,
    PolicyChanged,
    ChargeGrowth,
    ReturnedIdle,
    Continuation,
    LeaseRetry,
}

#[derive(Debug)]
#[allow(
    dead_code,
    reason = "the maintained diagnostic retains the original typed result"
)]
pub(in crate::app) enum AutoCleanupResult {
    Finished(PruneReport),
    Failed(PruneError),
    OwnerExited,
    OwnerUnavailable,
}

#[derive(Debug)]
#[allow(
    dead_code,
    reason = "headless observations include exact request provenance"
)]
pub(in crate::app) struct AutoCleanupReceipt {
    pub id: PruneId,
    pub revision: u64,
    pub target_payload_charge_bytes: u64,
    pub trigger: AutoCleanupTrigger,
    pub result: AutoCleanupResult,
}

#[derive(Clone, Debug, Default)]
pub(in crate::app) struct CacheAutoCleanupStatus {
    pub committed: Option<(u64, CacheAutoCleanupSettings)>,
    pub save_ticket: Option<u64>,
    pub retry_ticket: Option<u64>,
    pub family_error: Option<String>,
    pub phase: AutoCleanupPhase,
    pub latest: Option<Arc<AutoCleanupReceipt>>,
}

#[derive(Clone, Copy)]
struct Flight {
    id: PruneId, // The service-scoped ID includes the owner's lifetime.
    revision: u64,
    request: PruneRequest,
    trigger: AutoCleanupTrigger,
    revoked: bool,
}

const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct Payload {
    charge: u64,
    /// Indexed Ready charge, including leased Ready bytes.
    ready: u64,
    entries: usize,
}

impl Payload {
    fn fits(&self, target: u64) -> bool {
        self.charge <= target && self.entries <= player_cache::FULL_ENTRIES
    }
}

impl From<CacheCleanupPressure> for Payload {
    fn from(pressure: CacheCleanupPressure) -> Self {
        Self {
            charge: pressure.payload_charged_bytes,
            ready: pressure.ready_charged_bytes,
            entries: pressure.entries,
        }
    }
}

#[derive(Default)]
struct Schedule {
    observed: Option<Payload>,
    due: Option<AutoCleanupTrigger>,
    earliest: Option<Instant>,
    idle: bool,
}

impl Schedule {
    fn observe(&mut self, payload: Payload, target: u64) -> bool {
        let previous = self.observed.replace(payload);
        if payload.fits(target) || payload.ready == 0 {
            self.due = None;
            return false;
        }
        if previous.is_none() {
            self.due.get_or_insert(AutoCleanupTrigger::OwnerReady);
        } else if previous.is_some_and(|old| {
            payload.charge > old.charge
                || payload.ready > old.ready
                || payload.entries > old.entries
        }) {
            self.due.get_or_insert(AutoCleanupTrigger::ChargeGrowth);
        }
        true
    }

    fn eligible(&mut self, now: Instant) -> Option<AutoCleanupTrigger> {
        if !self.idle {
            self.due.get_or_insert(AutoCleanupTrigger::ReturnedIdle);
        }
        self.idle = true;
        self.due
            .filter(|_| self.earliest.is_none_or(|time| now >= time))
    }

    fn finished(&mut self, report: &PruneReport, now: Instant, revoked: bool) {
        if let Some(payload) = &mut self.observed {
            payload.charge = report.payload_charge_after;
            // Each recorded victim has already left Ready, even if it is still
            // charged after an unlink failure. The next publication supplies
            // the authoritative subtotal before another request can start.
            if report.cleanup.outcomes.len() == usize::from(report.logically_retired_ready_entries)
            {
                let retired_charge = report
                    .cleanup
                    .outcomes
                    .iter()
                    .map(|o| o.charged_bytes_before)
                    .sum();
                payload.ready = payload.ready.saturating_sub(retired_charge);
            }
        }
        self.earliest = Some(now + COOLDOWN);
        self.due = if revoked || report.target_met {
            None
        } else {
            match report.stop {
                PruneStop::TimeBudget | PruneStop::VictimLimit => {
                    Some(AutoCleanupTrigger::Continuation)
                }
                // The last lease can drop after its candidate was skipped but
                // before Cache samples the final aggregate lease count.
                PruneStop::NoEligibleVictims if self.observed.is_some_and(|p| p.ready > 0) => {
                    Some(AutoCleanupTrigger::LeaseRetry)
                }
                _ => None,
            }
        };
    }
}

#[derive(Default)]
pub(in crate::app) struct Controller {
    status: CacheAutoCleanupStatus,
    schedule: Schedule,
    flight: Option<Flight>,
    halted: bool,
}

impl State {
    #[allow(
        dead_code,
        reason = "maintained getter for the headless diagnostic interface"
    )]
    pub(in crate::app) fn cache_auto_cleanup_settings(&self) -> Option<CacheAutoCleanupSettings> {
        self.cache_auto_cleanup
            .status
            .committed
            .map(|(_, settings)| settings)
    }

    #[allow(
        dead_code,
        reason = "maintained typed observation for headless diagnostics"
    )]
    pub(super) fn cache_auto_cleanup_status(&self) -> CacheAutoCleanupStatus {
        self.cache_auto_cleanup.status.clone()
    }

    #[allow(
        dead_code,
        reason = "maintained headless settings action preceding the settings UI"
    )]
    pub(in crate::app) fn set_cache_auto_cleanup_settings(
        &mut self,
        value: CacheAutoCleanupSettings,
    ) -> Result<(), PersistenceSubmitError> {
        self.submit_auto_cleanup(Some(value))
    }

    #[allow(
        dead_code,
        reason = "maintained headless settings action preceding the settings UI"
    )]
    pub(in crate::app) fn reset_cache_auto_cleanup_settings(
        &mut self,
    ) -> Result<(), PersistenceSubmitError> {
        self.submit_auto_cleanup(None)
    }

    fn submit_auto_cleanup(
        &mut self,
        value: Option<CacheAutoCleanupSettings>,
    ) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        let worker = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?;
        let (status, retry) = worker.status_with_cache_auto_cleanup_settings_activity();
        if status.playback.closed {
            return Err(PersistenceSubmitError::Closed);
        }
        if !status.playback.ready || status.settings.is_none() {
            return Err(PersistenceSubmitError::Invalid);
        }
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        match value {
            Some(settings) => worker.set_cache_auto_cleanup_settings(ticket, settings)?,
            None => worker.reset_cache_auto_cleanup_settings(ticket)?,
        }
        self.observe_auto_cleanup_store(&status, retry);
        self.storage_next = next;
        self.cache_auto_cleanup.status.save_ticket = Some(ticket);
        self.revoke_auto_cleanup();
        Ok(())
    }

    pub(in crate::app) fn observe_auto_cleanup_store(
        &mut self,
        status: &CacheAutoCleanupSettingsPersistenceStatus,
        retry: Option<u64>,
    ) {
        let auto = &mut self.cache_auto_cleanup;
        if auto
            .status
            .committed
            .is_some_and(|(r, _)| r > status.revision)
        {
            return;
        }
        let committed = status
            .settings
            .filter(|s| status.playback.ready && s.validate().is_ok())
            .map(|s| (status.revision, s));
        let changed = committed != auto.status.committed;
        if changed {
            let first = auto.status.committed.is_none();
            auto.status.committed = committed;
            auto.schedule = Schedule::default();
            if committed.is_some_and(|(_, s)| s.target_payload_charge_bytes.is_some()) {
                // Publishing authority arms the policy before the separate
                // control step has permission to admit any work.
                auto.status.phase = AutoCleanupPhase::Armed;
                auto.schedule.due = Some(if first {
                    AutoCleanupTrigger::OwnerReady
                } else {
                    AutoCleanupTrigger::PolicyChanged
                });
            }
        }
        auto.status.retry_ticket = retry;
        auto.status.family_error.clone_from(&status.error);
        if let Some(ticket) = auto.status.save_ticket
            && (committed.is_some_and(|(r, _)| r >= ticket)
                || status.rejection.as_ref().is_some_and(|(r, _)| *r == ticket)
                || status.playback.closed)
        {
            auto.status.save_ticket = None;
        }
        if changed || retry.is_some() || status.playback.closed {
            self.cancel_auto_flight();
        }
        self.refresh_auto_phase();
    }

    fn refresh_auto_phase(&mut self) {
        let auto = &mut self.cache_auto_cleanup;
        auto.status.phase = if self.shutdown {
            AutoCleanupPhase::Closed
        } else if auto.flight.is_some() {
            AutoCleanupPhase::Running
        } else if let Some((_, settings)) = auto.status.committed {
            if settings.target_payload_charge_bytes.is_none() {
                AutoCleanupPhase::Off
            } else if self.thumbnails.is_none() {
                AutoCleanupPhase::NoOwner
            } else if auto.halted {
                AutoCleanupPhase::Blocked
            } else if auto.status.save_ticket.is_some() || auto.status.retry_ticket.is_some() {
                AutoCleanupPhase::WaitingForIdle
            } else if auto.status.phase == AutoCleanupPhase::NoOwner {
                AutoCleanupPhase::Armed
            } else {
                return;
            }
        } else {
            AutoCleanupPhase::Unavailable
        };
    }

    fn cancel_auto_flight(&mut self) {
        if let Some(flight) = &mut self.cache_auto_cleanup.flight
            && !flight.revoked
        {
            flight.revoked = true;
            if let Some(bridge) = &self.thumbnails {
                let _ = bridge.cancel_prune(flight.id);
            }
        }
    }

    pub(in crate::app) fn revoke_auto_cleanup(&mut self) {
        self.cancel_auto_flight();
        self.cancel_expiry_flight();
        self.cache_auto_cleanup.schedule.idle = false;
        self.cache_auto_cleanup.schedule.due = None;
        self.refresh_auto_phase();
    }

    pub(in crate::app) fn auto_cleanup_flight_id(&self) -> Option<PruneId> {
        self.cache_auto_cleanup.flight.map(|f| f.id)
    }

    fn collect_auto_cleanup(&mut self, now: Instant) {
        let Some(flight) = self.cache_auto_cleanup.flight else {
            return;
        };
        let mut owner_exited = false;
        let result = if let Some(bridge) = &mut self.thumbnails {
            let mut result = bridge.take_prune_result(flight.id);
            if result.is_none() {
                owner_exited =
                    bridge.cache_cleanup_observation().client_state == ClientState::Exited;
                if !owner_exited && bridge.prune_status(flight.id).is_some() {
                    return;
                }
                result = bridge.take_prune_result(flight.id);
            }
            result
        } else {
            None
        };
        let auto = &mut self.cache_auto_cleanup;
        auto.flight = None;
        let result = match result {
            Some(PruneResult::Finished(report)) => {
                if auto
                    .status
                    .committed
                    .is_some_and(|(r, _)| r == flight.revision)
                {
                    auto.schedule.finished(&report, now, flight.revoked);
                }
                AutoCleanupResult::Finished(report)
            }
            Some(PruneResult::Failed(error)) => {
                auto.halted = true;
                AutoCleanupResult::Failed(error)
            }
            None if owner_exited => {
                auto.halted = true;
                AutoCleanupResult::OwnerExited
            }
            None => {
                // The newly installed bridge cannot acknowledge a prior
                // service-scoped ID. Keep its missing result explicit.
                auto.schedule = Schedule::default();
                AutoCleanupResult::OwnerUnavailable
            }
        };
        auto.status.latest = Some(Arc::new(AutoCleanupReceipt {
            id: flight.id,
            revision: flight.revision,
            target_payload_charge_bytes: flight.request.target_payload_charge_bytes,
            trigger: flight.trigger,
            result,
        }));
        auto.status.phase = if auto.schedule.due.is_some()
            && auto
                .schedule
                .earliest
                .is_some_and(|deadline| now < deadline)
        {
            AutoCleanupPhase::CoolingDown
        } else {
            AutoCleanupPhase::Armed
        };
        self.refresh_auto_phase();
    }

    pub(in crate::app) fn auto_cleanup_close_ok(&self) -> bool {
        self.cache_auto_cleanup.flight.is_none()
            && self.expiry_flight_id().is_none()
            && self.storage.as_ref().is_none_or(|worker| {
                let (status, retry) = worker.status_with_cache_auto_cleanup_settings_activity();
                let (expiry, expiry_retry) = worker.status_with_cache_expiry_settings_activity();
                retry.is_none()
                    && (status.settings.is_none() || status.error.is_none())
                    && expiry_retry.is_none()
                    && (expiry.settings.is_none() || expiry.error.is_none())
            })
    }

    pub(super) fn auto_cleanup_idle(&self, observation: ClientCacheCleanupObservation) -> bool {
        !self.shutdown
            && !self.foreground_blocks_prune()
            // A real foreground directive can precede Background admission.
            && self.processing_settings.coordinator.in_flight().is_none_or(|directive| {
                !matches!(directive.priority, Priority::P0ActiveUserRequest | Priority::P1ActiveVideo)
            })
            && !self.cache_expiry.save_pending()
            && self.cache_auto_cleanup.status.save_ticket.is_none()
            && self.cache_auto_cleanup.status.retry_ticket.is_none()
            && self.cache_prune_settings.pending.is_none()
            && !self
                .capacity
                .owner_activation_pending(self.thumbnails.is_some())
            && self
                .thumbnails
                .as_ref()
                .is_some_and(|bridge| bridge.failure().is_none() && !bridge.foreground_jobs_pending())
            && observation.client_state == ClientState::Ready
            && !observation.client_failed
            && observation.live_graphs == 0
            && !observation.active_work
            && observation.background.service_state == ServiceState::Ready
            && !observation.background.service_failed
            && observation
                .background
                .cache
                .is_some_and(|cache| !cache.closed && !cache.poisoned)
            && self
                .storage
                .as_ref()
                .is_some_and(|worker| !worker.cache_cleanup_blocked())
    }

    pub(super) fn step_auto_size_cleanup(&mut self, now: Instant) -> bool {
        if self.cache_auto_cleanup.flight.is_some() {
            if self
                .thumbnails
                .as_ref()
                .is_none_or(|bridge| !self.auto_cleanup_idle(bridge.cache_cleanup_observation()))
            {
                self.revoke_auto_cleanup();
            }
            self.collect_auto_cleanup(now);
            return false;
        }
        let auto = &self.cache_auto_cleanup;
        if self.shutdown
            || auto.halted
            || auto.status.save_ticket.is_some()
            || auto.status.retry_ticket.is_some()
        {
            self.refresh_auto_phase();
            return false;
        }
        let Some((revision, target)) = auto
            .status
            .committed
            .and_then(|(r, s)| s.target_payload_charge_bytes.map(|t| (r, t)))
        else {
            return false;
        };
        let Some(bridge) = &self.thumbnails else {
            self.refresh_auto_phase();
            return false;
        };
        let observation = bridge.cache_cleanup_observation();
        let Some(cache) = observation.background.cache.filter(|c| {
            !c.closed
                && !c.poisoned
                && observation.background.service_state == ServiceState::Ready
                && !observation.background.service_failed
        }) else {
            self.cache_auto_cleanup.status.phase = if matches!(
                observation.background.service_state,
                ServiceState::Closing | ServiceState::Exited
            ) {
                AutoCleanupPhase::Blocked
            } else {
                AutoCleanupPhase::WaitingForIdle
            };
            return false;
        };
        let payload = Payload::from(cache);
        if !self.cache_auto_cleanup.schedule.observe(payload, target) {
            self.cache_auto_cleanup.status.phase = if payload.fits(target) {
                AutoCleanupPhase::Armed
            } else {
                AutoCleanupPhase::Blocked
            };
            return false;
        }
        let request = PruneRequest {
            target_payload_charge_bytes: target,
            max_victims: MAX_PRUNE_VICTIMS,
            work_time: MAX_PRUNE_WORK_TIME,
        };
        if !self.auto_cleanup_idle(observation) {
            self.cache_auto_cleanup.schedule.idle = false;
            self.cache_auto_cleanup.status.phase = AutoCleanupPhase::WaitingForIdle;
            return false;
        }
        let auto = &mut self.cache_auto_cleanup;
        let Some(trigger) = auto.schedule.eligible(now) else {
            auto.status.phase = if auto.schedule.due.is_some() {
                AutoCleanupPhase::CoolingDown
            } else {
                AutoCleanupPhase::Blocked
            };
            return false;
        };
        // Full presentation and diagnostic snapshots are required only at an
        // actual submission boundary, after checking scalar pressure/cooldown.
        if self.prune_admission(request).is_err() {
            self.cache_auto_cleanup.schedule.idle = false;
            self.cache_auto_cleanup.status.phase = AutoCleanupPhase::WaitingForIdle;
            return true;
        }
        // Worker writes can settle between the normal Store poll and this
        // admission. Recheck the committed family and its retained retry.
        let Some(worker) = &self.storage else {
            return true;
        };
        let (fresh, retry) = worker.status_with_cache_auto_cleanup_settings_activity();
        if !fresh.playback.ready
            || fresh.playback.closed
            || retry.is_some()
            || worker.cache_cleanup_blocked()
            || fresh.settings.and_then(|s| s.target_payload_charge_bytes) != Some(target)
            || fresh.revision != revision
        {
            self.observe_auto_cleanup_store(&fresh, retry);
            return true;
        }
        let auto = &mut self.cache_auto_cleanup;
        match self
            .thumbnails
            .as_mut()
            .expect("observed thumbnail owner")
            .request_prune(request)
        {
            Ok(id) => {
                auto.schedule.due = None;
                auto.flight = Some(Flight {
                    id,
                    revision,
                    request,
                    trigger,
                    revoked: false,
                });
                auto.status.phase = AutoCleanupPhase::Running;
            }
            Err(PruneSubmitError::Busy | PruneSubmitError::NotReady) => {
                auto.schedule.earliest = Some(now + COOLDOWN);
                auto.status.phase = AutoCleanupPhase::CoolingDown;
            }
            Err(_) => {
                auto.halted = true;
                auto.status.phase = AutoCleanupPhase::Blocked;
            }
        }
        true
    }
}
