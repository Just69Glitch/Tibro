//! Bounded admission policy used by the graph-owned native operation.
//! The adapter owns actual native handles, produced frontiers and final guards.
use super::*;

const MAX_ATTEMPTS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Frontier {
    pub(super) audio_key: DeliveryKey,
    pub(super) video_key: DeliveryKey,
    pub(super) audio_running_end: u64,
    pub(super) video_running: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Miss {
    pub(super) attempt: u8,
    pub(super) elapsed_ns: u64,
    pub(super) lead_ns: i128,
    pub(super) frontier: Frontier,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Cancelled,
    Expired,
    NotAdmitted,
    CommitGranted,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Wait,
    Arm(u8),
    Release(u8),
    Commit(u8),
    Done(End),
}
#[derive(Clone, Copy)]
enum AfterRelease {
    Rearm,
    Finish(End),
}
#[derive(Clone, Copy)]
enum Phase {
    New,
    Holding,
    Releasing(AfterRelease),
    AwaitProgress(Frontier),
    Done(End),
}
pub(super) struct Admission {
    key: DeliveryKey,
    attempts: u8,
    phase: Phase,
    first_miss: Option<Miss>,
}
impl Admission {
    pub(super) fn new(key: DeliveryKey) -> Self {
        Self {
            key,
            attempts: 0,
            phase: Phase::New,
            first_miss: None,
        }
    }
    fn terminal(&mut self, end: End) -> Action {
        match self.phase {
            Phase::Done(old) => Action::Done(old),
            Phase::Holding => {
                self.phase = Phase::Releasing(AfterRelease::Finish(end));
                Action::Release(self.attempts)
            }
            Phase::Releasing(after) => {
                let end = match after {
                    AfterRelease::Finish(End::Cancelled) => End::Cancelled,
                    _ => end,
                };
                self.phase = Phase::Releasing(AfterRelease::Finish(end));
                Action::Wait
            }
            Phase::New | Phase::AwaitProgress(_) => {
                self.phase = Phase::Done(end);
                Action::Done(end)
            }
        }
    }
    fn precheck(
        &mut self,
        elapsed: Duration,
        key: DeliveryKey,
        cancelled: bool,
        f: Frontier,
    ) -> Option<Action> {
        if let Phase::Done(end) = self.phase {
            return Some(Action::Done(end));
        }
        if cancelled || key != self.key || f.audio_key != self.key || f.video_key != self.key {
            return Some(self.terminal(End::Cancelled));
        }
        // The caller always supplies elapsed time from the original operation.
        // Release and rearm never create another deadline or reset that origin.
        if elapsed >= Duration::from_nanos(GATE_NS) {
            return Some(self.terminal(End::Expired));
        }
        None
    }
    pub(super) fn poll(
        &mut self,
        elapsed: Duration,
        key: DeliveryKey,
        cancelled: bool,
        f: Frontier,
    ) -> Action {
        if let Some(action) = self.precheck(elapsed, key, cancelled, f) {
            return action;
        }
        match self.phase {
            Phase::New => {
                self.attempts = 1;
                self.phase = Phase::Holding;
                Action::Arm(1)
            }
            Phase::AwaitProgress(released) => {
                if f.audio_running_end <= released.audio_running_end
                    || f.video_running <= released.video_running
                {
                    return Action::Wait;
                }
                if self.attempts >= MAX_ATTEMPTS {
                    return self.terminal(End::NotAdmitted);
                }
                self.attempts += 1;
                self.phase = Phase::Holding;
                Action::Arm(self.attempts)
            }
            Phase::Holding | Phase::Releasing(_) => Action::Wait,
            Phase::Done(end) => Action::Done(end),
        }
    }
    pub(super) fn offer(
        &mut self,
        attempt: u8,
        elapsed: Duration,
        key: DeliveryKey,
        cancelled: bool,
        f: Frontier,
        lead: i128,
    ) -> Action {
        // An old slot cannot grant or cancel the currently held attempt.
        if self.attempts == 0 || attempt != self.attempts {
            return Action::Wait;
        }
        if let Some(action) = self.precheck(elapsed, key, cancelled, f) {
            return action;
        }
        if !matches!(self.phase, Phase::Holding) {
            return Action::Wait;
        }
        if lead < 0 {
            self.first_miss.get_or_insert(Miss {
                attempt: self.attempts,
                elapsed_ns: elapsed.as_nanos().try_into().unwrap_or(u64::MAX),
                lead_ns: lead,
                frontier: f,
            });
            // Only this miss is rearmable, after exact native release ACK and
            // independently produced progress beyond both release watermarks.
            if self.attempts < MAX_ATTEMPTS {
                self.phase = Phase::Releasing(AfterRelease::Rearm);
                return Action::Release(self.attempts);
            }
            return self.terminal(End::NotAdmitted);
        }
        if lead > i128::from(GATE_NS) {
            return self.terminal(End::NotAdmitted);
        }
        // This consumes policy permission once. The adapter must recheck real
        // clock/key/cancellation/peer authority before any native mutation.
        self.phase = Phase::Done(End::CommitGranted);
        Action::Commit(self.attempts)
    }
    pub(super) fn released(&mut self, attempt: u8, release_watermark: Option<Frontier>) -> bool {
        if self.attempts == 0 || attempt != self.attempts {
            return false;
        }
        let Phase::Releasing(after) = self.phase else {
            return false;
        };
        self.phase = match after {
            AfterRelease::Finish(end) => Phase::Done(end),
            AfterRelease::Rearm => match release_watermark {
                Some(f) if f.audio_key == self.key && f.video_key == self.key => {
                    Phase::AwaitProgress(f)
                }
                Some(_) => Phase::Done(End::Cancelled),
                // Cleanup may be acknowledged without data; it grants no rearm.
                None => Phase::Done(End::NotAdmitted),
            },
        };
        true
    }
}
