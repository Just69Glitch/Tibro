use super::*;

impl Run {
    fn owner<'a>(&self, state: &'a State) -> Result<&'a LiveSession, String> {
        state
            .active
            .as_ref()
            .filter(|a| !a.closing && Some(a.session) == self.subject.session())
            .map(|a| &a.live)
            .ok_or_else(|| "Prepared playback session changed".into())
    }
    fn proved(&mut self, state: &mut State) -> Result<(), String> {
        if let Subject::Lookup(r) = &self.subject {
            if !state.finish_processing_lookup(r, AvailabilityOutcome::Available) {
                return Err("Warm preparation request was superseded".into());
            }
            let (d, cancel) = state
                .take_processing_directive()
                .ok_or("Verified preparation claim is no longer current")?;
            if d.generation != r.generation
                || d.target != PreparationTarget::Active(r.session)
                || d.source != r.source
                || d.tracks != r.tracks
                || d.action != PreparationAction::UsePrepared
                || !Arc::ptr_eq(&cancel, &self.cancel)
            {
                return Err("Verified preparation claim no longer matches the request".into());
            }
            self.subject = Subject::Directive(d);
        }
        self.subject.finish(state, PreparationFeedback::Verified);
        Ok(())
    }
    pub(super) fn native(
        &mut self,
        state: &mut State,
        stage: Stage,
    ) -> Result<Option<Stage>, String> {
        let next = match stage {
            Stage::Admission {
                binding,
                pair,
                until,
            } => {
                if Instant::now() >= until {
                    return Err("Native audio verification admission timed out".into());
                }
                match self
                    .owner(state)?
                    .verify_prepared_audio(binding, pair, self.cancel.clone())
                {
                    Ok(()) => {
                        self.admitted = Some(binding);
                        Stage::Verification {
                            binding,
                            claimed: false,
                        }
                    }
                    Err(e) if e.kind == PreparedAudioSubmitError::Busy => Stage::Admission {
                        binding,
                        pair: e.pair,
                        until,
                    },
                    Err(e) => {
                        return Err(format!("Native audio verification admission: {:?}", e.kind));
                    }
                }
            }
            Stage::Verification { binding, claimed } => {
                let owner = self.owner(state)?;
                if let Some(result) = owner.take_prepared_audio_result(binding) {
                    self.admitted = None;
                    if result.binding != binding || result.source != *self.subject.source() {
                        return Err("Native verification result changed source or request".into());
                    }
                    match result.outcome {
                        PreparedAudioOutcome::Activated | PreparedAudioOutcome::AlreadyActive => {
                            // Route publication is a separate bounded owner observation.
                            // An ordinary control may already have changed its active/leased state.
                            return Ok(Some(Stage::Acknowledgement {
                                until: Instant::now() + Duration::from_secs(2),
                            }));
                        }
                        PreparedAudioOutcome::AvailableInactive => self
                            .subject
                            .finish(state, PreparationFeedback::AvailableInactive),
                        PreparedAudioOutcome::Cancelled => {
                            self.subject.finish(state, PreparationFeedback::Cancelled)
                        }
                        PreparedAudioOutcome::Stale => {
                            return Err("Prepared audio request became stale".into());
                        }
                        PreparedAudioOutcome::TimedOut => {
                            return Err("Prepared audio verification timed out".into());
                        }
                        PreparedAudioOutcome::Rejected { class, message, .. } => {
                            self.corrupt = class == player_engine::prepared_audio::PreparedAudioFailureClass::CorruptPair;
                            return Err(format!("{class:?}: {message}"));
                        }
                    }
                    return Ok(None);
                }
                let current = owner
                    .prepared_audio_snapshot()
                    .slot
                    .ok_or("Live preparation request no longer present")?;
                if current.binding != binding || &current.source != self.subject.source() {
                    return Err("Native verification slot changed".into());
                }
                let mut claimed = claimed;
                if !claimed && current.phase == PreparedAudioPhase::VerifiedAwaitClaim {
                    // Automatic preparation must not interrupt a player speed change.
                    // Keep the unclaimed binding with its original timeout. A changed
                    // key invalidates it normally. Explicit user claims still win.
                    if state.rate_ramp.is_some()
                        && state.pending_control(&Control::Rate)
                        && matches!(
                            &self.subject,
                            Subject::Directive(d)
                                if d.priority == player_core::jobs::Priority::P1ActiveVideo
                        )
                    {
                        return Ok(Some(Stage::Verification { binding, claimed }));
                    }
                    self.proved(state)?;
                    match self.owner(state)?.claim_prepared_audio(binding) {
                        Ok(()) => claimed = true,
                        Err(PreparedAudioClaimError::Busy) => {}
                        Err(e) => return Err(format!("Native prepared audio claim: {e:?}")),
                    }
                }
                Stage::Verification { binding, claimed }
            }
            Stage::Acknowledgement { until } => {
                if self.applied(state) {
                    self.subject.finish(state, PreparationFeedback::Applied);
                    return Ok(None);
                }
                if self.owner(state)?.prepared_audio_route().is_some_and(|r| {
                    r.leased
                        && !r.active
                        && Some(r.session) == self.subject.session()
                        && &r.source == self.subject.source()
                        && key(r.key) == state.delivery.accepted_key()
                }) {
                    self.subject
                        .finish(state, PreparationFeedback::AvailableInactive);
                    return Ok(None);
                }
                if Instant::now() >= until {
                    return Err("Prepared audio route acknowledgement is no longer current".into());
                }
                Stage::Acknowledgement { until }
            }
            _ => unreachable!("asset stage dispatched separately"),
        };
        Ok(Some(next))
    }
}
