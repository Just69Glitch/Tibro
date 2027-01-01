//! One bounded migration, existing Store and cache owners, no UI I/O or joins.
use super::State;
use crate::{
    playback_thumbnails::{PlaybackThumbnailMode, PlaybackThumbnails},
    state_worker::{
        CacheHistoryKey, CacheMigrationClaim, CacheMigrationDecision,
        CacheMigrationDecisionReceipt, CacheMigrationKey, CacheMigrationPlan,
        CacheMigrationPreparationReceipt, CacheMigrationPreparationResult, PersistenceSubmitError,
    },
};
use player_cache::RootAttestation;
use player_jobs::{
    MigrationCopyId, MigrationCopyResult, MigrationCopySubmitError, MigrationRetirementId,
    MigrationRetirementOutcome, VerifiedMigrationCopy,
};
use player_thumbnails::client::ClientState;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum MigrationPhase {
    #[default]
    Idle,
    Preparing,
    Copying,
    Copied,
    Committing,
    Committed,
    ClosingSource,
    SourceExited,
    StartingDestination,
    Ready,
    Cancelled,
    Failed,
    Closed,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum Retirement {
    #[default]
    None,
    Deferred,
    Complete,
    Stale,
    Failed,
}
#[derive(Clone, Default)]
pub(in crate::app) struct MigrationStatus {
    pub phase: MigrationPhase,
    pub destination: Option<RootAttestation>,
    pub decision_ticket: Option<u64>,
    pub source_exited: bool,
    pub preparation_started: bool,
    pub parent_ready_observed: bool,
    pub cancellation_observed: bool,
    pub retirement: Retirement,
    pub retirement_report: Option<Arc<player_jobs::MigrationRetirementReport>>,
    pub error: Option<&'static str>,
    pub history_error: Option<&'static str>,
}
struct Run {
    key: CacheMigrationKey,
    prepared: Option<Arc<CacheMigrationPreparationReceipt>>,
    existing: Option<RootAttestation>,
    token: Arc<()>,
    publication: Arc<RootAttestation>,
    mode: PlaybackThumbnailMode,
    copy: Option<MigrationCopyId>,
    proof: Option<VerifiedMigrationCopy>,
    decision: Option<Arc<CacheMigrationDecisionReceipt>>,
    closing: Option<PlaybackThumbnails>,
    cancelled: bool,
    commit_ticket: Option<u64>,
    destination_token: Option<Arc<()>>,
    late_cancelled: bool,
}
#[derive(Default)]
pub(in crate::app) struct Settings {
    status: MigrationStatus,
    operation_ticket: u64,
    ready_owner: Option<std::sync::Weak<()>>,
    run: Option<Run>,
    history: Option<CacheHistoryKey>,
    history_attempted: bool,
    retiring: Option<MigrationRetirementId>,
    need_retire: bool,
}
impl State {
    pub(in crate::app) fn request_cache_migration(
        &mut self,
        parent: PathBuf,
        scratch: PathBuf,
        existing: Option<RootAttestation>,
    ) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if self.cache_migration.run.is_some()
            || self.cache_migration.retiring.is_some()
            || self.cache_migration.need_retire
            || matches!(
                self.cache_migration.status.retirement,
                Retirement::Deferred | Retirement::Failed
            )
        {
            return Err(PersistenceSubmitError::Busy);
        }
        if self.cache_capacity_settings_pending() {
            return Err(PersistenceSubmitError::Busy);
        }
        let bridge = self
            .thumbnails
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?;
        let publication = bridge
            .inspect_root_attestation()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        let token = bridge.cache_owner_token().clone();
        let mode = bridge.migration_mode();
        let ticket = self.storage_next;
        let next = ticket
            .checked_add(1)
            .ok_or(PersistenceSubmitError::Invalid)?;
        let key = self
            .storage
            .as_ref()
            .ok_or(PersistenceSubmitError::Invalid)?
            .prepare_cache_migration(
                ticket,
                CacheMigrationPlan {
                    parent,
                    scratch,
                    initial_source: self.target.as_ref().map(|t| t.path().to_owned()),
                    source: publication.clone(),
                },
            )?;
        self.storage_next = next;
        self.cache_migration.operation_ticket = ticket;
        self.cache_migration.ready_owner = None;
        self.cache_migration.status = MigrationStatus {
            phase: MigrationPhase::Preparing,
            ..Default::default()
        };
        self.cache_migration.history_attempted = false;
        self.cache_migration.run = Some(Run {
            key,
            prepared: None,
            existing,
            token,
            publication,
            mode,
            copy: None,
            proof: None,
            decision: None,
            closing: None,
            cancelled: false,
            commit_ticket: None,
            destination_token: None,
            late_cancelled: false,
        });
        Ok(())
    }
    pub(super) fn note_cache_migration_owner_started(
        &mut self,
        key: &CacheMigrationKey,
        token: Arc<()>,
    ) -> bool {
        let Some(run) = self
            .cache_migration
            .run
            .as_mut()
            .filter(|run| run.key == *key)
        else {
            return false;
        };
        if self.cache_migration.status.phase != MigrationPhase::StartingDestination {
            return false;
        }
        if let Some(existing) = &run.destination_token {
            return Arc::ptr_eq(existing, &token);
        }
        run.destination_token = Some(token);
        true
    }
    pub(super) fn cache_migration_operation_ticket(&self) -> u64 {
        self.cache_migration.operation_ticket
    }
    pub(in crate::app) fn cache_migration_status_ref(&self) -> &MigrationStatus {
        &self.cache_migration.status
    }
    pub(in crate::app) fn cache_migration_run_active(&self) -> bool {
        self.cache_migration.run.is_some()
    }
    pub(super) fn cache_migration_control_busy(&self) -> bool {
        self.cache_migration.run.is_some()
            || self.cache_migration.retiring.is_some()
            || self.cache_migration.need_retire
    }
    pub(super) fn cache_migration_ready_owner_is_current(&self) -> bool {
        !self.shutdown
            && self
                .cache_migration
                .ready_owner
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|expected| {
                    self.thumbnails.as_ref().is_some_and(|bridge| {
                        Arc::ptr_eq(&expected, bridge.cache_owner_token())
                            && bridge.inspect_root_attestation().is_ok()
                    })
                })
    }
    pub(in crate::app) fn cancel_cache_migration(&mut self) {
        if let Some(run) = &mut self.cache_migration.run {
            run.cancelled = true;
            if let Some(worker) = &self.storage {
                worker.cancel_cache_migration(&run.key);
            }
            if let (Some(id), Some(bridge)) = (run.copy, self.thumbnails.as_ref())
                && Arc::ptr_eq(bridge.cache_owner_token(), &run.token)
            {
                bridge.cancel_migration_copy(id);
            }
        }
    }
    pub(in crate::app) fn retry_retiring_cache_root(
        &mut self,
    ) -> Result<(), PersistenceSubmitError> {
        if self.shutdown || self.storage_close.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if self.cache_migration.retiring.is_some() || self.cache_migration.need_retire {
            return Err(PersistenceSubmitError::Busy);
        }
        if !matches!(
            self.cache_migration.status.retirement,
            Retirement::Deferred | Retirement::Failed
        ) {
            return Err(PersistenceSubmitError::Invalid);
        }
        self.cache_migration.need_retire = true;
        Ok(())
    }
    pub(in crate::app) fn cache_migration_results_drained(&self) -> bool {
        self.cache_migration.run.is_none()
            && self.cache_migration.history.is_none()
            && self.cache_migration.retiring.is_none()
    }
    pub(in crate::app) fn poll_cache_migration(&mut self) {
        let mut settings = std::mem::take(&mut self.cache_migration);
        settings.poll(self);
        self.cache_migration = settings;
    }
}
impl Settings {
    fn held(&self) -> bool {
        false
    }
    fn poll(&mut self, state: &mut State) {
        // Accepted optional-family and retirement terminals stay collectible on Close.
        if let (Some(worker), Some(key)) = (&state.storage, &self.history)
            && let Some(receipt) = worker.take_cache_history_result(key)
        {
            self.status.history_error = if matches!(
                receipt.result,
                crate::state_worker::CacheHistoryResult::Unavailable
            ) {
                Some("Initialized cache history could not be saved")
            } else {
                None
            };
            self.history = None;
        }
        if let (Some(id), Some(bridge)) = (self.retiring, state.thumbnails.as_ref())
            && let Some(report) = bridge.take_migration_source_retirement(id)
        {
            self.retiring = None;
            self.status.retirement_report = Some(Arc::new(report.clone()));
            self.status.retirement = match report.outcome {
                MigrationRetirementOutcome::Complete => Retirement::Complete,
                MigrationRetirementOutcome::Stale => Retirement::Stale,
                MigrationRetirementOutcome::Deferred => Retirement::Deferred,
                MigrationRetirementOutcome::Failed | MigrationRetirementOutcome::Cancelled => {
                    Retirement::Failed
                }
            };
        }
        if state.shutdown {
            self.need_retire = false;
            if let Some(run) = &mut self.run {
                run.cancelled = true;
            }
            if self.run.is_none() {
                self.status.phase = MigrationPhase::Closed;
                return;
            }
        }
        if let Some(mut run) = self.run.take() {
            if state.shutdown {
                run.cancelled = true;
            }
            if run.cancelled {
                if !state.shutdown
                    && self.status.phase == MigrationPhase::StartingDestination
                    && Self::constructed_owner(state, &run)
                {
                    // The exact B already exists. Finish its validation without
                    // rolling back the committed location or deleting A now.
                    run.cancelled = false;
                    run.late_cancelled = true;
                    self.status.cancellation_observed = true;
                } else {
                    if !state.shutdown && run.destination_token.is_some() {
                        self.status.error =
                            Some("Verified cache owner was replaced; old cache was preserved");
                    }
                    self.cancel(state, run);
                    return;
                }
            }
            // A new physical-equivalent bridge is still a different service.
            if !self.status.source_exited && run.closing.is_none() && !Self::same_owner(state, &run)
            {
                run.cancelled = true;
                self.cancel(state, run);
                return;
            }
            if self.held() && !run.late_cancelled {
                self.run = Some(run);
                return;
            }
            match self.status.phase {
                MigrationPhase::Preparing => {
                    let Some(receipt) = state
                        .storage
                        .as_ref()
                        .and_then(|w| w.take_cache_migration_preparation(&run.key))
                    else {
                        self.run = Some(run);
                        return;
                    };
                    self.observe_preparation(&receipt);
                    if receipt.cancellation_observed
                        || !matches!(
                            receipt.result,
                            CacheMigrationPreparationResult::Prepared { .. }
                        )
                    {
                        run.prepared = Some(receipt);
                        run.cancelled = true;
                        self.status.error = Some("Cache destination preparation was unavailable");
                        self.cancel(state, run);
                        return;
                    }
                    run.prepared = Some(receipt);
                    self.status.phase = MigrationPhase::Copying;
                }
                MigrationPhase::Copying => {
                    if run.copy.is_none() {
                        let CacheMigrationPreparationResult::Prepared { options, .. } =
                            &run.prepared.as_ref().unwrap().result
                        else {
                            unreachable!()
                        };
                        let mut options = options.clone();
                        if let Some(limits) = state.cache_capacity_effective_limits() {
                            options.limits = limits;
                        }
                        match state
                            .thumbnails
                            .as_ref()
                            .unwrap()
                            .request_migration_copy(options, run.existing.clone())
                        {
                            Ok(id) => run.copy = Some(id),
                            Err(
                                MigrationCopySubmitError::Busy | MigrationCopySubmitError::NotReady,
                            ) => {
                                self.run = Some(run);
                                return;
                            }
                            Err(_) => {
                                self.fail(state, run, "Cache copy admission failed");
                                return;
                            }
                        }
                    }
                    let id = run.copy.unwrap();
                    let Some(result) = state
                        .thumbnails
                        .as_ref()
                        .and_then(|b| b.take_migration_copy_result(id))
                    else {
                        self.run = Some(run);
                        return;
                    };
                    match result {
                        MigrationCopyResult::Verified(proof) => {
                            self.status.destination = Some(proof.destination().clone());
                            run.proof = Some(proof);
                            self.status.phase = MigrationPhase::Copied;
                        }
                        MigrationCopyResult::Failed(report) => {
                            run.copy = None;
                            self.status.destination = report.initialized_destination().cloned();
                            self.remember(state);
                            self.fail(state, run, "Cache copy failed; source was preserved");
                            return;
                        }
                        MigrationCopyResult::Cancelled(report) => {
                            run.copy = None;
                            self.status.destination = report.initialized_destination().cloned();
                            self.remember(state);
                            run.cancelled = true;
                            self.cancel(state, run);
                            return;
                        }
                    }
                }
                MigrationPhase::Copied => {
                    self.remember(state);
                    if self.history.is_some() {
                        self.run = Some(run);
                        return;
                    }
                    if !Self::proof_current(state, &run) {
                        run.cancelled = true;
                        self.cancel(state, run);
                        return;
                    }
                    let ticket = state.storage_next;
                    let Some(next) = ticket.checked_add(1) else {
                        self.fail(state, run, "Cache decision ticket exhausted");
                        return;
                    };
                    match state.storage.as_ref().unwrap().commit_cache_migration(
                        &run.key,
                        run.prepared.as_ref().unwrap(),
                        ticket,
                        run.proof.as_ref().unwrap(),
                    ) {
                        Ok(()) => {
                            state.storage_next = next;
                            run.commit_ticket = Some(ticket);
                            self.status.phase = MigrationPhase::Committing;
                        }
                        Err(PersistenceSubmitError::Busy) => {
                            self.run = Some(run);
                            return;
                        }
                        Err(_) => {
                            run.cancelled = true;
                            self.cancel(state, run);
                            return;
                        }
                    }
                }
                MigrationPhase::Committing => {
                    let Some(receipt) = state
                        .storage
                        .as_ref()
                        .and_then(|w| w.take_cache_migration_decision(&run.key))
                    else {
                        self.run = Some(run);
                        return;
                    };
                    if !Self::decision_matches(&run, &receipt) {
                        run.decision = Some(receipt);
                        self.fail(
                            state,
                            run,
                            "Cache decision did not match its accepted request",
                        );
                        return;
                    }
                    self.status.cancellation_observed |= receipt.cancellation_observed;
                    match &receipt.result {
                        CacheMigrationDecision::Committed { ticket, .. } => {
                            self.status.decision_ticket = Some(*ticket);
                            run.decision = Some(receipt);
                            self.status.phase = MigrationPhase::Committed;
                        }
                        _ => {
                            run.decision = Some(receipt);
                            self.fail(
                                state,
                                run,
                                "Cache location write remains pending or was rejected",
                            );
                            return;
                        }
                    }
                }
                MigrationPhase::Committed => {
                    if !Self::proof_current(state, &run) {
                        run.cancelled = true;
                        self.cancel(state, run);
                        return;
                    }
                    let claim = state
                        .storage
                        .as_ref()
                        .unwrap()
                        .try_claim_cache_migration_handoff(
                            &run.key,
                            run.decision.as_ref().unwrap(),
                        );
                    if claim != CacheMigrationClaim::Ready {
                        run.cancelled = true;
                        self.cancel(state, run);
                        return;
                    }
                    state.invalidate_current_media_usage();
                    state.thumbnail_clear_all = true;
                    state.thumbnail_clear_hover = true;
                    let mut bridge = state.thumbnails.take().unwrap();
                    bridge.close();
                    run.closing = Some(bridge);
                    self.status.phase = MigrationPhase::ClosingSource;
                }
                MigrationPhase::ClosingSource => {
                    if !run.closing.as_ref().unwrap().is_exited() {
                        self.run = Some(run);
                        return;
                    }
                    run.closing.take();
                    self.status.source_exited = true;
                    self.status.phase = MigrationPhase::SourceExited;
                }
                MigrationPhase::SourceExited => {
                    let claim = state
                        .storage
                        .as_ref()
                        .unwrap()
                        .try_claim_cache_migration_handoff(
                            &run.key,
                            run.decision.as_ref().unwrap(),
                        );
                    if claim != CacheMigrationClaim::AlreadyClaimed {
                        run.cancelled = true;
                        self.cancel(state, run);
                        return;
                    }
                    let CacheMigrationPreparationResult::Prepared { options, .. } =
                        &run.prepared.as_ref().unwrap().result
                    else {
                        unreachable!()
                    };
                    state.prepare_migration_thumbnail_startup(
                        options.clone(),
                        run.mode,
                        run.proof.take().unwrap(),
                        run.key.clone(),
                        run.decision.as_ref().unwrap().clone(),
                    );
                    self.status.phase = MigrationPhase::StartingDestination;
                }
                MigrationPhase::StartingDestination => {
                    if state.thumbnails.is_some() && !Self::constructed_owner(state, &run) {
                        self.fail(
                            state,
                            run,
                            "Verified cache owner was replaced; old cache was preserved",
                        );
                        return;
                    }
                    if let Some(bridge) = state.thumbnails.as_ref() {
                        let snapshot = bridge.client_snapshot();
                        if snapshot.state == ClientState::Ready
                            && !state.cache_capacity_settings_pending()
                        {
                            let actual = bridge.inspect_root_attestation().ok();
                            if actual.as_deref() != self.status.destination.as_ref() {
                                self.fail(
                                    state,
                                    run,
                                    "Verified cache destination publication changed",
                                );
                                return;
                            }
                            // Rebind the same slot retained by an active native route
                            // after the new owner has actually passed verification.
                            state.install_font_cache(bridge);
                            state.invalidate_current_media_usage();
                            state
                                .storage
                                .as_ref()
                                .unwrap()
                                .release_cache_migration(&run.key);
                            self.ready_owner = run.destination_token.as_ref().map(Arc::downgrade);
                            self.status.phase = MigrationPhase::Ready;
                            self.status.retirement = if run.late_cancelled {
                                Retirement::Deferred
                            } else {
                                Retirement::None
                            };
                            self.need_retire = !run.late_cancelled;
                            return;
                        }
                        if matches!(snapshot.state, ClientState::Failed | ClientState::Exited) {
                            if !bridge.is_exited() {
                                self.run = Some(run);
                                return;
                            }
                            state.thumbnails.take();
                            self.fail(state, run, "Verified cache destination could not open");
                            return;
                        }
                    } else if !state.migration_thumbnail_startup_pending() {
                        self.fail(state, run, "Verified cache startup authority changed");
                        return;
                    }
                }
                _ => {}
            }
            self.run = Some(run);
        }
        if self.status.phase == MigrationPhase::Ready
            && self.need_retire
            && self.retiring.is_none()
            && let Some(bridge) = state.thumbnails.as_ref()
        {
            match bridge.request_migration_source_retirement() {
                Ok(id) => {
                    self.retiring = Some(id);
                    self.need_retire = false
                }
                Err(MigrationCopySubmitError::Busy | MigrationCopySubmitError::NotReady) => {}
                Err(_) => {
                    self.need_retire = false;
                    self.status.retirement = Retirement::Failed
                }
            }
        }
    }
    fn observe_preparation(&mut self, receipt: &CacheMigrationPreparationReceipt) {
        // Report observed partial effects even if cancellation prevents handoff.
        // These facts never authorize opening or deleting a Cache owner.
        self.status.preparation_started |= receipt.effects.preparation_started;
        self.status.parent_ready_observed |= receipt.effects.parent_ready_observed;
        self.status.cancellation_observed |= receipt.cancellation_observed;
    }
    fn decision_matches(run: &Run, receipt: &CacheMigrationDecisionReceipt) -> bool {
        if receipt.key != run.key || run.commit_ticket != Some(receipt.result.ticket()) {
            return false;
        }
        match &receipt.result {
            CacheMigrationDecision::Committed { settings, .. } => run.prepared.as_ref()
                .is_some_and(|prepared| matches!(&prepared.result,
                    CacheMigrationPreparationResult::Prepared { desired, .. } if settings.as_ref() == desired)),
            CacheMigrationDecision::Pending { .. } | CacheMigrationDecision::Rejected { .. } => true,
        }
    }
    fn constructed_owner(state: &State, run: &Run) -> bool {
        run.destination_token.as_ref().is_some_and(|token| {
            state
                .thumbnails
                .as_ref()
                .is_some_and(|bridge| Arc::ptr_eq(token, bridge.cache_owner_token()))
        })
    }
    fn same_owner(state: &State, run: &Run) -> bool {
        state.thumbnails.as_ref().is_some_and(|b| {
            Arc::ptr_eq(b.cache_owner_token(), &run.token)
                && b.inspect_root_attestation()
                    .ok()
                    .is_some_and(|p| Arc::ptr_eq(&p, &run.publication))
        })
    }
    fn proof_current(state: &State, run: &Run) -> bool {
        Self::same_owner(state, run)
            && run.copy.zip(run.proof.as_ref()).is_some_and(|(id, proof)| {
                state
                    .thumbnails
                    .as_ref()
                    .unwrap()
                    .migration_copy_is_current(id, proof)
            })
    }
    fn remember(&mut self, state: &mut State) {
        if self.history_attempted {
            return;
        }
        self.history_attempted = true;
        let Some(root) = self.status.destination.clone() else {
            return;
        };
        let ticket = state.storage_next;
        let Some(next) = ticket.checked_add(1) else {
            return;
        };
        if let Some(worker) = &state.storage {
            match worker.remember_cache_root(ticket, Arc::new(root)) {
                Ok(key) => {
                    state.storage_next = next;
                    self.history = Some(key);
                }
                Err(_) => {
                    self.status.history_error = Some(
                        "Initialized destination enrollment was not accepted; retry explicitly",
                    )
                }
            }
        }
    }
    fn fail(&mut self, state: &mut State, mut run: Run, message: &'static str) {
        self.status.error = Some(message);
        run.cancelled = true;
        self.cancel(state, run);
        if self.run.is_none() && !state.shutdown {
            self.status.phase = MigrationPhase::Failed;
        }
    }
    fn cancel(&mut self, state: &mut State, mut run: Run) {
        if let Some(worker) = &state.storage {
            worker.cancel_cache_migration(&run.key);
        }
        // Only this exact actually-created B is ours to drain during shutdown.
        // A displaced same-root service is never adopted or closed here.
        if state.shutdown && Self::constructed_owner(state, &run) {
            let bridge = state.thumbnails.as_mut().unwrap();
            bridge.close();
            if !bridge.is_exited() {
                self.run = Some(run);
                return;
            }
            state.thumbnails.take();
        }
        // Preparation and accepted writes always settle exactly, including Close.
        if run.prepared.is_none() {
            run.prepared = state
                .storage
                .as_ref()
                .and_then(|w| w.take_cache_migration_preparation(&run.key));
            if run.prepared.is_none() {
                self.run = Some(run);
                return;
            }
        }
        if let Some(receipt) = run.prepared.as_deref() {
            self.observe_preparation(receipt);
        }
        if run.commit_ticket.is_some() && run.decision.is_none() {
            run.decision = state
                .storage
                .as_ref()
                .and_then(|w| w.take_cache_migration_decision(&run.key));
            if run.decision.is_none() {
                self.run = Some(run);
                return;
            }
        }
        if let Some(receipt) = run.decision.as_deref() {
            self.status.cancellation_observed |= receipt.cancellation_observed;
            if !Self::decision_matches(&run, receipt) {
                self.status.error = Some("Cache decision did not match its accepted request");
            }
        }
        if let Some(id) = run.copy {
            if run.proof.is_none()
                && !self.status.source_exited
                && state
                    .thumbnails
                    .as_ref()
                    .is_some_and(|b| Arc::ptr_eq(b.cache_owner_token(), &run.token))
            {
                let bridge = state.thumbnails.as_ref().unwrap();
                bridge.cancel_migration_copy(id);
                match bridge.take_migration_copy_result(id) {
                    Some(MigrationCopyResult::Verified(proof)) => {
                        self.status.destination = Some(proof.destination().clone());
                        run.proof = Some(proof)
                    }
                    Some(
                        MigrationCopyResult::Failed(report)
                        | MigrationCopyResult::Cancelled(report),
                    ) => {
                        self.status.destination = report.initialized_destination().cloned();
                        run.copy = None
                    }
                    None => {
                        self.run = Some(run);
                        return;
                    }
                }
            }
            if run.proof.is_some()
                && state
                    .thumbnails
                    .as_ref()
                    .is_some_and(|b| Arc::ptr_eq(b.cache_owner_token(), &run.token))
            {
                let _ = state
                    .thumbnails
                    .as_ref()
                    .unwrap()
                    .resume_after_migration_copy(id);
            }
        }
        if let Some(bridge) = run.closing.as_mut() {
            bridge.close();
            if !bridge.is_exited() {
                self.run = Some(run);
                return;
            }
            run.closing.take();
            self.status.source_exited = true;
        }
        self.remember(state);
        if let Some(worker) = &state.storage {
            worker.release_cache_migration(&run.key);
        }
        self.status.phase = if state.shutdown {
            MigrationPhase::Closed
        } else if self.status.error.is_some() {
            MigrationPhase::Failed
        } else {
            MigrationPhase::Cancelled
        };
    }
}
