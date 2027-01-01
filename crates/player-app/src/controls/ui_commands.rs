#![forbid(unsafe_code)]
//! Finite UI intents; a busy native mailbox must not lose the latest user setting.
use crate::words::key;
use player_engine::request_timing::{Operation, Outcome, RequestTiming};
use player_engine::{contracts::RequestId, live_session::*, session::SessionId};
use std::collections::VecDeque;
const UI_CAPACITY: usize = 64;
pub struct UiCommands {
    session: SessionId,
    next: u64,
    pending: VecDeque<LiveCommand>,
}
impl UiCommands {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            next: 1,
            pending: VecDeque::new(),
        }
    }
    pub fn set_session(&mut self, session: SessionId) {
        self.session = session;
        self.pending.clear();
    }
    pub(crate) fn pending_seek(&self) -> Option<RequestId> {
        self.pending
            .iter()
            .find(|entry| matches!(entry.action, LiveAction::Seek(_)))
            .map(|entry| entry.request)
    }
    pub fn next_id(&mut self) -> RequestId {
        let id = RequestId(self.next);
        self.next += 1;
        id
    }
    pub(crate) fn can_accept(&self, action: &LiveAction) -> bool {
        self.pending.len() < UI_CAPACITY
            || self.pending.iter().any(|c| same_control(&c.action, action))
    }
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }
    pub(crate) fn coalesces(&self, action: &LiveAction) -> bool {
        self.pending
            .iter()
            .any(|command| same_control(&command.action, action))
    }
    pub fn push(&mut self, action: LiveAction) -> Result<RequestId, &'static str> {
        let replacement = self
            .pending
            .iter()
            .position(|c| same_control(&c.action, &action));
        if replacement.is_none() && self.pending.len() >= UI_CAPACITY {
            return Err(key::MESSAGES_PLAYBACK_CONTROLS_BUSY_TRY_AGAIN);
        }
        if let Some(index) = replacement {
            self.pending.remove(index);
        }
        let request = self.next_id();
        self.pending.push_back(LiveCommand {
            session: self.session,
            request,
            action,
        });
        Ok(request)
    }
    pub fn flush_with(
        &mut self,
        send: impl FnMut(&LiveCommand) -> Result<(), SubmitError>,
    ) -> Result<(), SubmitError> {
        self.drain_with(None, send)
    }
    fn drain_with(
        &mut self,
        timing: Option<&RequestTiming>,
        mut send: impl FnMut(&LiveCommand) -> Result<(), SubmitError>,
    ) -> Result<(), SubmitError> {
        while let Some(command) = self.pending.front() {
            match send(command) {
                Ok(()) => {
                    self.pending.pop_front();
                }
                Err(SubmitError::Busy) => break,
                Err(error) => {
                    if let Some(timing) = timing
                        && let Some(id) = self.pending_seek()
                    {
                        // Already accepted commands have been popped. Only the head
                        // was refused; any later unsent seek is discarded with the queue.
                        let outcome = if id == command.request {
                            Outcome::Rejected
                        } else {
                            Outcome::Cancelled
                        };
                        timing.finish(Operation::seek(self.session, id), outcome);
                    }
                    self.pending.clear();
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    pub fn flush_with_budget(
        &mut self,
        budget: usize,
        send: impl FnMut(&LiveCommand) -> Result<(), SubmitError>,
    ) -> Result<Vec<RequestId>, SubmitError> {
        self.flush_timed_with(budget, None, send)
    }
    pub(crate) fn flush_timed_with(
        &mut self,
        budget: usize,
        timing: Option<&RequestTiming>,
        mut send: impl FnMut(&LiveCommand) -> Result<(), SubmitError>,
    ) -> Result<Vec<RequestId>, SubmitError> {
        let mut sent = vec![];
        let limited = |command: &LiveCommand| {
            if sent.len() >= budget {
                return Err(SubmitError::Busy);
            }
            send(command)?;
            sent.push(command.request);
            Ok(())
        };
        match timing {
            Some(lane) => self.drain_with(Some(lane), limited)?,
            None => self.flush_with(limited)?,
        }
        Ok(sent)
    }
    pub fn flush(
        &mut self,
        live: &LiveSession,
        budget: usize,
    ) -> Result<Vec<RequestId>, SubmitError> {
        self.flush_with_budget(budget, |command| live.send(clone_command(command)))
    }
    pub(crate) fn flush_native(
        &mut self,
        live: &LiveSession,
        budget: usize,
        timing: Option<&RequestTiming>,
    ) -> Result<Vec<RequestId>, SubmitError> {
        let Some(timing) = timing else {
            return self.flush(live, budget);
        };
        self.flush_timed_with(budget, Some(timing), |command| {
            live.send(clone_command(command))
        })
    }
    pub fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}
fn same_control(a: &LiveAction, b: &LiveAction) -> bool {
    match (a, b) {
        (LiveAction::Audio(a), LiveAction::Audio(b)) => a.track == b.track,
        (LiveAction::LayerSettings { id: a, .. }, LiveAction::LayerSettings { id: b, .. }) => {
            a == b
        }
        (
            LiveAction::SelectAudio(_) | LiveAction::ApplyAudioPolicy(_),
            LiveAction::SelectAudio(_) | LiveAction::ApplyAudioPolicy(_),
        )
        | (LiveAction::EnableSelection(_), LiveAction::EnableSelection(_)) => true,
        (LiveAction::Play | LiveAction::Pause, LiveAction::Play | LiveAction::Pause)
        | (LiveAction::Seek(_), LiveAction::Seek(_))
        | (LiveAction::Rate(_), LiveAction::Rate(_))
        | (LiveAction::CaptionSettings(_), LiveAction::CaptionSettings(_))
        | (LiveAction::SelectSubtitle(_), LiveAction::SelectSubtitle(_))
        | (LiveAction::Viewport { .. }, LiveAction::Viewport { .. })
        | (LiveAction::RecoverOutput, LiveAction::RecoverOutput) => true,
        _ => false,
    }
}
fn clone_command(command: &LiveCommand) -> LiveCommand {
    let action = match &command.action {
        LiveAction::Play => LiveAction::Play,
        LiveAction::Pause => LiveAction::Pause,
        LiveAction::Seek(v) => LiveAction::Seek(*v),
        LiveAction::Rate(v) => LiveAction::Rate(*v),
        LiveAction::Audio(v) => LiveAction::Audio(v.clone()),
        LiveAction::SelectSubtitle(v) => LiveAction::SelectSubtitle(v.clone()),
        LiveAction::CaptionSettings(v) => LiveAction::CaptionSettings(v.clone()),
        LiveAction::Viewport { revision, viewport } => LiveAction::Viewport {
            revision: *revision,
            viewport: *viewport,
        },
        LiveAction::SelectAudio(v) => LiveAction::SelectAudio(v.clone()),
        LiveAction::ApplyAudioPolicy(v) => LiveAction::ApplyAudioPolicy(v.clone()),
        LiveAction::RegisterLayer { id, source } => LiveAction::RegisterLayer {
            id: id.clone(),
            source: source.clone(),
        },
        LiveAction::LayerSettings { id, settings } => LiveAction::LayerSettings {
            id: id.clone(),
            settings: settings.clone(),
        },
        LiveAction::EnableSelection(v) => LiveAction::EnableSelection(v.clone()),
        LiveAction::ResetTiming(id) => LiveAction::ResetTiming(id.clone()),
        LiveAction::ResetStyle(id) => LiveAction::ResetStyle(id.clone()),
        LiveAction::RemoveLayer(id) => LiveAction::RemoveLayer(id.clone()),
        LiveAction::RetryLayer(id) => LiveAction::RetryLayer(id.clone()),
        LiveAction::RecoverOutput => LiveAction::RecoverOutput,
    };
    LiveCommand {
        session: command.session,
        request: command.request,
        action,
    }
}
