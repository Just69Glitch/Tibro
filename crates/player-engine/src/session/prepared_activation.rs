//! Session child module: native transition authority stays private to Session.
use super::*;
use crate::prepared_audio::{
    PreparedAudioBinding, PreparedAudioPair, PreparedAudioRouteState, PreparedAudioVerifier,
    VerifiedPreparedAudioPair,
};

impl FeasibilitySession {
    pub fn prepared_audio_active(&self) -> bool {
        self.prepared_audio.is_some()
            && self.graph.is_some()
            && !self.request.enabled_audio.is_empty()
            && matches!(self.state, PlaybackState::Paused | PlaybackState::Playing)
    }
    pub(crate) fn prepared_route_state(&self) -> Option<PreparedAudioRouteState> {
        self.prepared_audio
            .as_ref()
            .map(|route| PreparedAudioRouteState {
                source: route.pair.source.clone(),
                session: self.id,
                key: self.key,
                leased: true,
                active: self.prepared_audio_active(),
            })
    }
    fn verify_current_prepared_audio_origin(&self, origin: u64) -> Result<(), SessionError> {
        // Audio None/video-only intentionally has no current original audio pad.
        // The immutable full-discovery proof is still required by the caller.
        if self.request.enabled_audio.is_empty() {
            return self.graph.as_ref().map_or(Ok(()), |graph| {
                graph.verify_original_audio_origin(&self.request, &self.discovery, origin)
            });
        }
        self.graph()?
            .verify_original_audio_origin(&self.request, &self.discovery, origin)
    }
    pub(crate) fn mint_prepared_verifier(
        &self,
        binding: PreparedAudioBinding,
        source: player_state::SourceIdentity,
        cancelled: Arc<AtomicBool>,
        deadline: Instant,
    ) -> Result<PreparedAudioVerifier, SessionError> {
        self.check_owner()?;
        self.require_active()?;
        if binding.key != self.key || binding.key.session != self.id {
            return Err(SessionError::Obsolete);
        }
        let origin = self.discovery.native_origin.ok_or_else(|| {
            SessionError::Unsupported(
                "Original native media origin unavailable for optional preparation".into(),
            )
        })?;
        self.verify_current_prepared_audio_origin(origin)?;
        let mut budget = self.budget(Some(cancelled));
        budget.deadline = budget.deadline.min(deadline);
        budget.check()?;
        Ok(PreparedAudioVerifier {
            binding,
            source,
            path: self.request.path.clone(),
            discovery: self.discovery.clone(),
            origin,
            budget,
        })
    }
    pub(crate) fn activate_prepared_pair(
        &mut self,
        session: SessionId,
        input: PreparedAudioPair,
        cancelled: Arc<AtomicBool>,
    ) -> Result<(), SessionError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        self.check_owner()?;
        if session != self.id {
            return Err(SessionError::Obsolete);
        }
        self.validate_audio_selection_cancellable(&self.request.enabled_audio, cancelled.clone())?;
        if self.request.enabled_audio.is_empty() {
            return Err(SessionError::NoAudioSelected);
        }
        let source = input.source.clone();
        let binding = PreparedAudioBinding {
            request: RequestId(0),
            key: self.key,
            generation: 0,
        };
        let proof = self
            .mint_prepared_verifier(binding, source, cancelled, deadline)?
            .verify(input)?;
        self.activate_verified_pair(proof)
    }
    pub(crate) fn activate_verified_pair(
        &mut self,
        proof: VerifiedPreparedAudioPair,
    ) -> Result<(), SessionError> {
        self.activate_verified_with_replacement(proof, |_, _| Ok(()))
    }
    pub(crate) fn activate_verified_with_replacement(
        &mut self,
        proof: VerifiedPreparedAudioPair,
        before_teardown: impl FnOnce(&mut Self, DeliveryKey) -> Result<(), SessionError>,
    ) -> Result<(), SessionError> {
        self.check_owner()?;
        self.require_active()?;
        let VerifiedPreparedAudioPair { context, route } = proof;
        context.budget.check()?;
        if context.binding.key != self.key || context.binding.key.session != self.id {
            return Err(SessionError::Obsolete);
        }
        if self.discovery.source_stamp != context.discovery.source_stamp
            || self.discovery.ids != context.discovery.ids
            || self.discovery.collection != context.discovery.collection
            || self.discovery.native_origin != Some(context.origin)
            || route.manifest.source_origin != context.origin
        {
            return Err(SessionError::InvalidControl(
                "Verified original inventory/origin changed".into(),
            ));
        }
        self.verify_current_prepared_audio_origin(context.origin)?;
        validate_audio_selection(&self.discovery, &self.request.enabled_audio)?;
        let actual = player_state::SourceIdentity::capture(&self.request.path).map_err(|_| {
            SessionError::InvalidControl("Original source unavailable at activation".into())
        })?;
        if actual != context.source
            || source_stamp(Path::new(&actual.canonical_path))? != self.discovery.source_stamp
        {
            return Err(SessionError::InvalidControl(
                "Original source changed at activation".into(),
            ));
        }
        context.budget.check()?;
        if self.request.enabled_audio.is_empty() {
            return Err(SessionError::NoAudioSelected);
        }
        self.cancel_rate_step()?;
        let trace = crate::opening_diagnostics::OpeningDiagnostic::new();
        let mut budget = context
            .budget
            .with_diagnostic(trace.clone(), "prepared-activation");
        let position = self.snapshot()?.position;
        let resume = self.state == PlaybackState::Playing;
        let previous = self.timing_key();
        self.next_transition()?;
        // Keep the same total deadline and cancellation, while following the
        // newly accepted delivery generation rather than the retired old key.
        let key = self.key;
        budget.owner = self.observer.clone().map(|observe| {
            Arc::new(move || observe(key, key)) as Arc<dyn Fn() -> bool + Send + Sync>
        });
        self.position = position;
        self.idle_timeline = false;
        // Publication already accepted the successor. If its native output cannot
        // be retired, close the predecessor and expose the failed transition.
        // Building a fallback here would attach it to an unverified output.
        if let Err(error) = before_teardown(self, previous) {
            self.state = PlaybackState::TransitionFailed;
            self.prepared_audio = None;
            drop(self.graph.take());
            return Err(error);
        }
        let result = (|| {
            if let Some(graph) = self.graph.take() {
                budget.stage("old-graph-set-null");
                crate::audio::rate_transition::cancel(Some(&graph))?;
                graph.set_state(gst::State::Null)?;
                budget.stage("old-graph-wait-null");
                graph.wait_for_state_controlled(gst::State::Null, &budget)?;
                drop(graph);
            }
            budget.check()?;
            let graph = AudioGraph::build_av_prepared_with_pcm_port(
                &self.request,
                &self.discovery,
                self._source_guard.as_ref(),
                &self.av,
                &self.outputs,
                self.key,
                &self.profiler,
                &self.controls,
                &budget,
                Some(route.clone()),
                self.retained_pcm_graph,
            )?;
            self.inherit_rate_transitions(&graph, &budget)?;
            graph.seek_controlled(self.rate, position, self.key, false, &budget)?;
            route
                .pair
                .source
                .check_fresh()
                .map_err(|_| native("Original source changed during prepared activation"))?;
            budget.check()?;
            if resume {
                graph.set_state(gst::State::Playing)?;
            }
            budget.check()?;
            Ok(graph)
        })();
        match result {
            Ok(graph) => {
                self.clock_mode = graph.clock_mode();
                self.graph = Some(graph);
                self.prepared_audio = Some(route);
                self.timeline_anchor = Instant::now();
                self.timeline_ended = false;
                self.state = if resume {
                    PlaybackState::Playing
                } else {
                    PlaybackState::Paused
                };
                Ok(())
            }
            Err(error) => {
                trace.freeze();
                eprintln!(
                    "prepared activation failure key={:?} position_ns={} rate={} error={error:?}; {}",
                    self.key,
                    position.as_nanos(),
                    self.rate,
                    trace.describe()
                );
                self.state = PlaybackState::TransitionFailed;
                // Cancellation belongs to the existing source/Close boundary.
                // It must not be defeated by an automatic replacement graph.
                if !matches!(error, SessionError::Obsolete)
                    && budget.check().is_ok()
                    && actual.check_fresh().is_ok()
                {
                    let fallback = (|| {
                        let graph = AudioGraph::build_av_prepared_with_pcm_port(
                            &self.request,
                            &self.discovery,
                            self._source_guard.as_ref(),
                            &self.av,
                            &self.outputs,
                            self.key,
                            &self.profiler,
                            &self.controls,
                            &budget,
                            None,
                            self.retained_pcm_graph,
                        )?;
                        self.inherit_rate_transitions(&graph, &budget)?;
                        graph.seek_controlled(self.rate, position, self.key, false, &budget)?;
                        budget.check()?;
                        if resume {
                            graph.set_state(gst::State::Playing)?;
                        }
                        Ok::<_, SessionError>(graph)
                    })();
                    if let Ok(graph) = fallback {
                        self.clock_mode = graph.clock_mode();
                        self.graph = Some(graph);
                        self.prepared_audio = None;
                        self.timeline_anchor = Instant::now();
                        self.timeline_ended = false;
                        self.state = if resume {
                            PlaybackState::Playing
                        } else {
                            PlaybackState::Paused
                        };
                    }
                }
                Err(error)
            }
        }
    }
}
