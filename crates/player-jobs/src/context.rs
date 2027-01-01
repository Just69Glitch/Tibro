use crate::*;
use player_cache::{Cache, Ticket};
pub struct JobContext<'a> {
    pub(crate) shared: &'a Shared,
    pub(crate) id: JobId,
    pub(crate) cache: &'a mut Cache,
    pub(crate) ticket: &'a Ticket,
    pub(crate) maximum: u64,
    pub(crate) working_maximum: u64,
    pub(crate) written: &'a mut u64,
    pub(crate) step_bytes: usize,
    pub(crate) error: Option<JobFailure>,
}
impl JobContext<'_> {
    /// Declared working reservation; does not measure process/native allocation.
    pub fn working_budget_bytes(&self) -> u64 {
        self.working_maximum
    }
    /// Maximum encoded bytes allowed through this attempt's artifact writer.
    pub fn artifact_budget_bytes(&self) -> u64 {
        self.maximum
    }

    pub fn checkpoint(&self) -> Result<(), JobFailure> {
        let state = self.shared.lock();
        let slot = state
            .slots
            .iter()
            .find(|slot| slot.id == self.id)
            .ok_or_else(|| failure(FailureClass::Permanent, "unknown job"))?;
        let now = Instant::now();
        if now.duration_since(slot.admitted) >= state.limits.max_job_elapsed
            || slot
                .attempt_started
                .is_some_and(|start| now.duration_since(start) >= state.limits.max_attempt_elapsed)
        {
            return Err(failure(
                FailureClass::Deadline,
                "elapsed job or attempt budget",
            ));
        }
        if state.closing()
            || state.clear_pending()
            || matches!(
                state.scheduler.job_progress(self.id),
                Some((JobState::CancelRequested, _))
            )
        {
            return Err(failure(FailureClass::Permanent, "job stop requested"));
        }
        Ok(())
    }
    fn remember(&mut self, result: Result<(), JobFailure>) -> Result<(), JobFailure> {
        if let Err(error) = &result {
            self.error.get_or_insert_with(|| error.clone());
        }
        result
    }
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), JobFailure> {
        let result = self.checkpoint().and_then(|()| {
            if bytes.len() > MAX_STEP_WRITE_BYTES
                || self
                    .step_bytes
                    .checked_add(bytes.len())
                    .is_none_or(|sum| sum > MAX_STEP_WRITE_BYTES)
                || self
                    .written
                    .checked_add(bytes.len() as u64)
                    .is_none_or(|sum| sum > self.maximum)
            {
                return Err(failure(
                    FailureClass::ResourceLimit,
                    "declared artifact or step write bound exceeded",
                ));
            }
            self.cache
                .write(self.ticket, bytes)
                .map_err(|error| cache_failure(&error))?;
            self.step_bytes += bytes.len();
            *self.written += bytes.len() as u64;
            Ok(())
        });
        self.remember(result)
    }
    pub fn progress(&mut self, progress: Progress) -> Result<(), JobFailure> {
        let result = self.checkpoint().and_then(|()| {
            self.shared
                .lock()
                .scheduler
                .progress(self.id, progress)
                .map_err(|_| failure(FailureClass::Permanent, "invalid running progress"))
        });
        self.remember(result)
    }
}
