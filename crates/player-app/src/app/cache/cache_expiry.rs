//! Saved expiry policy at the maintained playback-owner boundary.
use super::State;
use crate::state_worker::{CacheExpirySettingsPersistenceStatus, PersistenceSubmitError};
use player_cache::{ExpiryError, ExpiryReport, ExpiryRequest, ExpiryStop};
use player_core::cache_expiry_settings::CacheExpirySettings;
use player_jobs::{ExpiryId, ExpiryResult, ExpirySubmitError, ServiceState};
use player_thumbnails::client::ClientState;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const RETRY: Duration = Duration::from_secs(30);
const CADENCE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum ExpiryPhase {
    #[default]
    Unavailable,
    Off,
    NoOwner,
    Armed,
    WaitingForIdle,
    Running,
    CoolingDown,
    WaitingForCadence,
    Blocked,
    Closed,
}

#[derive(Debug)]
#[allow(
    dead_code,
    reason = "maintained diagnostics retain actual typed terminal outcomes"
)]
pub(in crate::app) enum ExpiryOutcome {
    Finished(ExpiryReport),
    Failed(ExpiryError),
    OwnerExited,
    OwnerUnavailable,
}

#[derive(Debug)]
#[allow(
    dead_code,
    reason = "maintained diagnostics retain the admitted operation and its provenance"
)]
pub(in crate::app) struct ExpiryReceipt {
    pub id: ExpiryId,
    pub revision: u64,
    pub owner_epoch: u64,
    pub request: ExpiryRequest,
    pub result: ExpiryOutcome,
}

#[derive(Clone, Debug, Default)]
pub(in crate::app) struct CacheExpiryStatus {
    pub committed: Option<(u64, CacheExpirySettings)>,
    pub save_ticket: Option<u64>,
    pub retry_ticket: Option<u64>,
    pub family_error: Option<String>,
    pub phase: ExpiryPhase,
    pub latest: Option<Arc<ExpiryReceipt>>,
}

#[derive(Clone, Copy, Default)]
enum Sweep {
    #[default]
    Start,
    Retry(ExpiryRequest, Instant),
    Daily(Instant),
}

impl Sweep {
    fn after(report: &ExpiryReport, now: Instant) -> Self {
        match report.stop {
            ExpiryStop::SweepComplete => Self::Daily(now + CADENCE),
            ExpiryStop::CandidateLimit
            | ExpiryStop::VictimLimit
            | ExpiryStop::TimeBudget
            | ExpiryStop::ClockUnavailable
            | ExpiryStop::Cancelled
            | ExpiryStop::ObsoleteCursor => Self::Retry(
                report
                    .next_cursor
                    .map_or(ExpiryRequest::Start, ExpiryRequest::Resume),
                now + RETRY,
            ),
            ExpiryStop::Failed => Self::Start,
        }
    }
    fn next(self, now: Instant) -> Result<ExpiryRequest, ExpiryPhase> {
        match self {
            Self::Daily(at) if now < at => Err(ExpiryPhase::WaitingForCadence),
            Self::Retry(_, at) if now < at => Err(ExpiryPhase::CoolingDown),
            Self::Retry(request, _) => Ok(request),
            Self::Start | Self::Daily(_) => Ok(ExpiryRequest::Start),
        }
    }
}

struct Flight {
    owner: Arc<()>,
    epoch: u64,
    revision: u64,
    id: ExpiryId,
    request: ExpiryRequest,
    cancelled: bool,
    continuous_consent: bool,
}

#[derive(Default)]
pub(in crate::app) struct Controller {
    status: CacheExpiryStatus,
    owner: Option<(Arc<()>, u64)>,
    sweep: Sweep,
    flight: Option<Flight>,
    halted: bool,
    prefer_expiry: bool,
    age: Option<Duration>,
}

impl Controller {
    pub(super) fn save_pending(&self) -> bool {
        self.status.save_ticket.is_some() || self.status.retry_ticket.is_some()
    }
    fn enabled(&self) -> bool {
        self.status
            .committed
            .is_some_and(|(_, settings)| settings.enabled)
    }
    fn break_consent(&mut self) {
        self.sweep = Sweep::Start;
        if let Some(flight) = &mut self.flight {
            flight.continuous_consent = false;
        }
    }
    fn observe_owner(&mut self, token: &Arc<()>, epoch: u64, now: Instant) {
        match &mut self.owner {
            Some((current, old_epoch)) if Arc::ptr_eq(current, token) => {
                if *old_epoch != epoch {
                    *old_epoch = epoch;
                    if self.flight.is_some() || matches!(self.sweep, Sweep::Retry(_, _)) {
                        self.sweep = Sweep::Retry(ExpiryRequest::Start, now + RETRY);
                    }
                }
            }
            _ => {
                self.owner = Some((Arc::clone(token), epoch));
                self.halted = false;
                self.sweep = Sweep::Start;
            }
        }
    }
}

impl State {
    #[allow(dead_code, reason = "maintained headless settings observation")]
    pub(in crate::app) fn cache_expiry_settings(&self) -> Option<CacheExpirySettings> {
        self.cache_expiry
            .status
            .committed
            .map(|(_, setting)| setting)
    }
    #[allow(
        dead_code,
        reason = "maintained headless ownership and policy diagnostics"
    )]
    pub(super) fn cache_expiry_status(&self) -> CacheExpiryStatus {
        self.cache_expiry.status.clone()
    }
    /// Another age counts at once, not after the day that a finished sweep waits.
    pub(in crate::app) fn set_cache_expiry_age(&mut self, age: Duration) {
        if self.cache_expiry.age.replace(age) != Some(age) {
            self.cache_expiry.break_consent();
            self.cancel_expiry_flight();
        }
    }
    #[allow(
        dead_code,
        reason = "maintained headless settings action preceding the settings UI"
    )]
    pub(in crate::app) fn set_cache_expiry_settings(
        &mut self,
        value: CacheExpirySettings,
    ) -> Result<(), PersistenceSubmitError> {
        self.submit_expiry_settings(Some(value))
    }
    #[allow(
        dead_code,
        reason = "maintained headless settings action preceding the settings UI"
    )]
    pub(in crate::app) fn reset_cache_expiry_settings(
        &mut self,
    ) -> Result<(), PersistenceSubmitError> {
        self.submit_expiry_settings(None)
    }
    fn submit_expiry_settings(
        &mut self,
        value: Option<CacheExpirySettings>,
    ) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        let worker = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?;
        let (observed, retry) = worker.status_with_cache_expiry_settings_activity();
        if observed.playback.closed {
            return Err(PersistenceSubmitError::Closed);
        }
        if !observed.playback.ready || observed.settings.is_none() {
            return Err(PersistenceSubmitError::Invalid);
        }
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        match value {
            Some(settings) => worker.set_cache_expiry_settings(ticket, settings)?,
            None => worker.reset_cache_expiry_settings(ticket)?,
        }
        self.observe_expiry_store(&observed, retry);
        self.storage_next = next;
        self.cache_expiry.status.save_ticket = Some(ticket);
        if !value.unwrap_or_default().enabled {
            self.cache_expiry.break_consent();
        }
        self.revoke_auto_cleanup();
        self.refresh_expiry_phase();
        Ok(())
    }
    pub(in crate::app) fn observe_expiry_store(
        &mut self,
        observed: &CacheExpirySettingsPersistenceStatus,
        retry: Option<u64>,
    ) {
        let expiry = &mut self.cache_expiry;
        if expiry
            .status
            .committed
            .is_some_and(|(revision, _)| revision > observed.revision)
        {
            return;
        }
        let committed = observed
            .settings
            .filter(|_| observed.playback.ready)
            .map(|s| (observed.revision, s));
        let changed = expiry.status.committed != committed;
        let was_enabled = expiry.enabled();
        expiry.status.committed = committed;
        expiry.status.retry_ticket = retry;
        expiry.status.family_error.clone_from(&observed.error);
        if let Some(pending) = expiry.status.save_ticket
            && (committed.is_some_and(|(r, _)| r >= pending)
                || observed
                    .rejection
                    .as_ref()
                    .is_some_and(|(r, _)| *r == pending)
                || observed.playback.closed)
        {
            expiry.status.save_ticket = None;
        }
        if !expiry.enabled() {
            if was_enabled {
                expiry.break_consent();
            }
        } else if !was_enabled {
            expiry.sweep = Sweep::Start;
            expiry.status.phase = ExpiryPhase::Armed;
        }
        if changed || retry.is_some() || observed.playback.closed {
            self.cancel_expiry_flight();
        }
        self.refresh_expiry_phase();
    }
    fn refresh_expiry_phase(&mut self) {
        let expiry = &mut self.cache_expiry;
        expiry.status.phase = if self.shutdown {
            ExpiryPhase::Closed
        } else if expiry.flight.is_some() {
            ExpiryPhase::Running
        } else if expiry.status.committed.is_none() {
            ExpiryPhase::Unavailable
        } else if !expiry.enabled() {
            ExpiryPhase::Off
        } else if self.thumbnails.is_none() {
            ExpiryPhase::NoOwner
        } else if expiry.halted {
            ExpiryPhase::Blocked
        } else if expiry.save_pending() {
            ExpiryPhase::WaitingForIdle
        } else if matches!(
            expiry.status.phase,
            ExpiryPhase::Off | ExpiryPhase::NoOwner | ExpiryPhase::Unavailable
        ) {
            ExpiryPhase::Armed
        } else {
            return;
        };
    }
    pub(in crate::app) fn expiry_flight_id(&self) -> Option<ExpiryId> {
        self.cache_expiry.flight.as_ref().map(|flight| flight.id)
    }
    pub(super) fn cancel_expiry_flight(&mut self) {
        if let Some(flight) = &mut self.cache_expiry.flight
            && !flight.cancelled
        {
            flight.cancelled = true;
            if let Some(bridge) = &self.thumbnails
                && Arc::ptr_eq(&flight.owner, bridge.cache_owner_token())
            {
                let _ = bridge.cancel_expiry(flight.id);
            }
        }
    }

    // Taking a result and admitting a new slice always require separate ticks.
    fn collect_expiry(&mut self, now: Instant) {
        let mut owner_exited = false;
        let flight = self.cache_expiry.flight.as_ref().expect("expiry flight");
        let id = flight.id;
        let same_bridge = self
            .thumbnails
            .as_ref()
            .is_some_and(|b| Arc::ptr_eq(b.cache_owner_token(), &flight.owner));
        let mut observed_epoch = None;
        let result = if same_bridge {
            let bridge = self.thumbnails.as_ref().expect("matched bridge");
            let observation = bridge.cache_cleanup_observation();
            observed_epoch = observation.background.cache.map(|cache| cache.epoch);
            if !self.auto_cleanup_idle(observation) || observed_epoch != Some(flight.epoch) {
                self.cancel_expiry_flight();
            }
            let bridge = self.thumbnails.as_mut().expect("matched bridge");
            let mut result = bridge.take_expiry_result(id);
            if result.is_none() {
                owner_exited =
                    bridge.cache_cleanup_observation().client_state == ClientState::Exited;
                if !owner_exited && bridge.expiry_status(id).is_some() {
                    return;
                }
                result = bridge.take_expiry_result(id);
            }
            result
        } else {
            None
        };
        let expiry = &mut self.cache_expiry;
        let flight = expiry.flight.take().expect("collected expiry flight");
        let result = match result {
            Some(ExpiryResult::Finished(report)) => {
                if let Some(epoch) = observed_epoch {
                    if epoch != flight.epoch || report.epoch != flight.epoch {
                        expiry.observe_owner(&flight.owner, epoch, now);
                        if flight.continuous_consent && expiry.enabled() {
                            expiry.sweep = Sweep::Retry(ExpiryRequest::Start, now + RETRY);
                        }
                    } else if flight.continuous_consent && expiry.enabled() && !self.shutdown {
                        // Equivalent true commits can inherit traversal progress,
                        // while the immutable receipt keeps the admitted revision.
                        expiry.sweep = Sweep::after(&report, now);
                    }
                }
                ExpiryOutcome::Finished(report)
            }
            Some(ExpiryResult::Failed(error)) => {
                expiry.halted = true;
                expiry.sweep = Sweep::Start;
                ExpiryOutcome::Failed(error)
            }
            None if owner_exited => {
                expiry.halted = true;
                ExpiryOutcome::OwnerExited
            }
            None => {
                expiry.halted = same_bridge;
                expiry.sweep = Sweep::Start;
                ExpiryOutcome::OwnerUnavailable
            }
        };
        expiry.status.latest = Some(Arc::new(ExpiryReceipt {
            id,
            owner_epoch: flight.epoch,
            revision: flight.revision,
            request: flight.request,
            result,
        }));
        expiry.status.phase = expiry.sweep.next(now).err().unwrap_or(ExpiryPhase::Armed);
        self.refresh_expiry_phase();
    }

    fn try_expiry(&mut self, now: Instant) -> bool {
        let expiry = &self.cache_expiry;
        if self.shutdown || !expiry.enabled() || expiry.save_pending() {
            self.refresh_expiry_phase();
            return false;
        }
        let Some(bridge) = &self.thumbnails else {
            self.refresh_expiry_phase();
            return false;
        };
        let observation = bridge.cache_cleanup_observation();
        let Some(cache) = observation.background.cache.filter(|c| {
            !c.closed
                && !c.poisoned
                && observation.background.service_state == ServiceState::Ready
                && !observation.background.service_failed
        }) else {
            self.cache_expiry.status.phase = if observation.client_failed
                || observation.background.service_failed
                || matches!(
                    observation.background.service_state,
                    ServiceState::Closing | ServiceState::Exited
                ) {
                ExpiryPhase::Blocked
            } else {
                ExpiryPhase::WaitingForIdle
            };
            return false;
        };
        self.cache_expiry
            .observe_owner(bridge.cache_owner_token(), cache.epoch, now);
        if self.cache_expiry.halted {
            self.refresh_expiry_phase();
            return false;
        }
        let request = match self.cache_expiry.sweep.next(now) {
            Ok(ExpiryRequest::Start) => {
                (self.cache_expiry.age).map_or(ExpiryRequest::Start, ExpiryRequest::StartOlder)
            }
            Ok(request) => request,
            Err(wait) => {
                self.cache_expiry.status.phase = wait;
                return false;
            }
        };
        if !self.auto_cleanup_idle(observation) {
            self.cache_expiry.status.phase = ExpiryPhase::WaitingForIdle;
            return false;
        }
        if self.prune_idle_admission().is_err() {
            self.cache_expiry.status.phase = ExpiryPhase::WaitingForIdle;
            return true;
        }
        let Some(worker) = &self.storage else {
            return true;
        };
        let (fresh, retry) = worker.status_with_cache_expiry_settings_activity();
        let revision = self
            .cache_expiry
            .status
            .committed
            .expect("enabled expiry authority")
            .0;
        if !fresh.playback.ready
            || fresh.playback.closed
            || fresh.settings.is_none_or(|s| !s.enabled)
            || fresh.revision != revision
            || retry.is_some()
            || worker.cache_cleanup_blocked()
        {
            self.observe_expiry_store(&fresh, retry);
            return true;
        }
        let bridge = self.thumbnails.as_mut().expect("qualified expiry owner");
        let expiry = &mut self.cache_expiry;
        match bridge.request_expiry(request) {
            Ok(id) => {
                expiry.flight = Some(Flight {
                    owner: Arc::clone(bridge.cache_owner_token()),
                    epoch: cache.epoch,
                    revision,
                    id,
                    request,
                    cancelled: false,
                    continuous_consent: true,
                });
                expiry.status.phase = ExpiryPhase::Running;
                expiry.prefer_expiry = false;
            }
            Err(ExpirySubmitError::Busy | ExpirySubmitError::NotReady) => {
                expiry.sweep = Sweep::Retry(request, now + RETRY);
                expiry.status.phase = ExpiryPhase::CoolingDown;
            }
            Err(ExpirySubmitError::Closed | ExpirySubmitError::IdExhausted) => {
                expiry.halted = true;
                expiry.status.phase = ExpiryPhase::Blocked;
            }
        }
        true
    }

    pub(in crate::app) fn step_auto_cleanup(&mut self, now: Instant) {
        if self.expiry_flight_id().is_some() {
            self.collect_expiry(now);
            return;
        }
        if self.auto_cleanup_flight_id().is_some() {
            self.step_auto_size_cleanup(now);
            return;
        }
        let expiry_first = self.cache_expiry.prefer_expiry;
        if expiry_first && self.try_expiry(now) {
            return;
        }
        if self.step_auto_size_cleanup(now) {
            if self.auto_cleanup_flight_id().is_some() {
                self.cache_expiry.prefer_expiry = true;
            }
        } else if !expiry_first {
            self.try_expiry(now);
        }
    }
}
