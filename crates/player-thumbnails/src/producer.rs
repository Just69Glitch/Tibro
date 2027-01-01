use crate::{Metrics, ThumbnailFactory, ThumbnailSpec, native::Graph};
use player_core::jobs::FailureClass;
use player_jobs::{JobContext, JobFailure, Producer, ProducerFactory, StepOutcome};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

pub(crate) const WORKING_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const ARTIFACT_BYTES: u64 = 1024 * 1024;
const POLL: Duration = Duration::from_millis(10);
pub(crate) fn failure(class: FailureClass, message: &'static str) -> JobFailure {
    JobFailure {
        class,
        message: message.into(),
    }
}
pub(crate) fn native_failure(message: &'static str) -> JobFailure {
    failure(FailureClass::Permanent, message)
}

impl ProducerFactory for ThumbnailFactory {
    fn create(&mut self, _attempt: u8) -> Result<Box<dyn Producer>, JobFailure> {
        self.metrics
            .factory_creations
            .fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(FrameProducer {
            source: self.source.clone(),
            spec: self.spec.clone(),
            metrics: self.metrics.clone(),
            started: Instant::now(),
            graph: None,
            output: None,
            written: 0,
        }))
    }
}
struct FrameProducer {
    source: player_state::SourceIdentity,
    spec: ThumbnailSpec,
    metrics: Arc<Metrics>,
    started: Instant,
    graph: Option<Graph>,
    output: Option<Vec<u8>>,
    written: usize,
}
impl FrameProducer {
    fn run(&mut self, context: &mut JobContext<'_>) -> Result<StepOutcome, JobFailure> {
        context.checkpoint()?;
        if context.working_budget_bytes() < WORKING_BYTES
            || context.artifact_budget_bytes() < ARTIFACT_BYTES
        {
            return Err(failure(
                FailureClass::ResourceLimit,
                "thumbnail reservation below adapter minimum",
            ));
        }
        if self.started.elapsed() >= Duration::from_secs(10) {
            return Err(failure(
                FailureClass::Deadline,
                "thumbnail cooperative stage deadline exceeded",
            ));
        }
        if let Some(output) = &self.output {
            let end = (self.written + player_core::jobs::MAX_STEP_WRITE_BYTES).min(output.len());
            context.write(&output[self.written..end])?;
            self.written = end;
            return Ok(if end == output.len() {
                StepOutcome::Complete
            } else {
                StepOutcome::Yield
            });
        }
        if self.graph.is_none() {
            self.graph = Graph::try_build(&self.source, &self.spec, self.metrics.clone())?;
            context.checkpoint()?;
        }
        if let Some(graph) = &mut self.graph {
            self.metrics.poll_steps.fetch_add(1, Ordering::Relaxed);
            if let Some(output) = graph.poll(&self.spec)? {
                context.checkpoint()?;
                // Disposal precedes disk-write steps and the global permit's release.
                self.graph.take().expect("owned completed graph").finish()?;
                context.checkpoint()?;
                self.output = Some(output);
                return Ok(StepOutcome::Yield);
            }
        }
        self.metrics.wait_steps.fetch_add(1, Ordering::Relaxed);
        Ok(StepOutcome::Wait(POLL))
    }
}
impl Producer for FrameProducer {
    fn step(&mut self, context: &mut JobContext<'_>) -> StepOutcome {
        self.run(context).unwrap_or_else(StepOutcome::Fail)
    }
}
