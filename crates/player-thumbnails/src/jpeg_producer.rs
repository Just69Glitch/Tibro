use crate::{
    JpegSpec, Metrics, NativeStage, RgbImage, ThumbnailError, ThumbnailSpec,
    cost::{CostCounter, CostPhase},
    diagnostic::{PageStrategy, TraversalMetrics},
    native::{Graph, PagePoll},
    producer::{failure, native_failure},
};
use player_cache::{CacheKey, Category, OperationKey};
use player_core::jobs::{Correlation, FailureClass, Priority, Reservation};
use player_jobs::{JobContext, JobFailure, JobRequest, Producer, ProducerFactory, StepOutcome};
use player_state::SourceIdentity;
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

pub struct JpegFactory {
    source: SourceIdentity,
    spec: JpegSpec,
    metrics: Arc<Metrics>,
    experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
}
impl JpegFactory {
    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }
}
pub fn jpeg_request(
    source: SourceIdentity,
    spec: JpegSpec,
    priority: Priority,
    correlation: Correlation,
) -> Result<(JobRequest, JpegFactory), ThumbnailError> {
    request_inner(
        source,
        spec,
        priority,
        correlation,
        "thumbnail_jpeg_page_v1",
        None,
    )
}
pub(crate) fn request_inner(
    source: SourceIdentity,
    spec: JpegSpec,
    priority: Priority,
    correlation: Correlation,
    namespace: &str,
    experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
) -> Result<(JobRequest, JpegFactory), ThumbnailError> {
    let operation = OperationKey::new(
        namespace,
        crate::THUMBNAIL_OPERATION_VERSION,
        &spec.parameters(),
    )
    .map_err(|_| ThumbnailError("JPEG operation key invalid"))?;
    let key = CacheKey::new(source.clone(), Category::Thumbnail, operation)
        .map_err(|_| ThumbnailError("JPEG source identity invalid"))?;
    Ok((
        JobRequest {
            key,
            priority,
            correlation,
            reservation: Reservation {
                working_bytes: crate::producer::WORKING_BYTES,
                temporary_bytes: crate::jpeg::JPEG_BYTES,
                result_bytes: 1024,
            },
            attempts: 2,
        },
        JpegFactory {
            source,
            spec,
            metrics: Arc::new(Metrics::default()),
            experiment,
        },
    ))
}
impl ProducerFactory for JpegFactory {
    fn create(&mut self, _attempt: u8) -> Result<Box<dyn Producer>, JobFailure> {
        self.metrics
            .factory_creations
            .fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(JpegProducer {
            source: self.source.clone(),
            spec: self.spec.clone(),
            metrics: self.metrics.clone(),
            experiment: self.experiment.clone(),
            started: Instant::now(),
            graph: None,
            atlas: None,
            next: 0,
            output: None,
            written: 0,
        }))
    }
}
struct JpegProducer {
    source: SourceIdentity,
    spec: JpegSpec,
    metrics: Arc<Metrics>,
    experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
    started: Instant,
    graph: Option<Graph>,
    atlas: Option<RgbImage>,
    next: usize,
    output: Option<Vec<u8>>,
    written: usize,
}
impl JpegProducer {
    fn checkpoint(&self, context: &JobContext<'_>) -> Result<(), JobFailure> {
        if let Err(error) = context.checkpoint() {
            // JobContext uses this exact Permanent sentinel for cancel/clear/Close;
            // deadlines and all other Permanent failures remain real failures.
            // Freeze here, at the checkpoint origin, before the generic failure path.
            if error.class == FailureClass::Permanent
                && error.message == "job stop requested"
                && let Some((_, tracker)) = &self.experiment
            {
                tracker.end(crate::TimingEnd::Abandoned);
            }
            return Err(error);
        }
        if self.started.elapsed() >= Duration::from_secs(25) {
            // Test-only, one terminal checkpoint before teardown. This does not
            // run in the probe/product binary or change the admitted deadline.

            return Err(failure(
                FailureClass::Deadline,
                "JPEG page cooperative deadline exceeded",
            ));
        }
        Ok(())
    }
    fn run(&mut self, context: &mut JobContext<'_>) -> Result<StepOutcome, JobFailure> {
        self.checkpoint(context)?;
        if context.working_budget_bytes() < crate::producer::WORKING_BYTES
            || context.artifact_budget_bytes() < crate::jpeg::JPEG_BYTES
        {
            return Err(failure(
                FailureClass::ResourceLimit,
                "JPEG reservation below adapter minimum",
            ));
        }
        if let Some(output) = &self.output {
            self.metrics.observe(NativeStage::ArtifactWrite);
            let end = (self.written + player_core::jobs::MAX_STEP_WRITE_BYTES).min(output.len());
            let span = self.metrics.span(CostPhase::ArtifactWrite);
            let result = context.write(&output[self.written..end]);
            span.finish(result.is_ok());
            result?;
            self.metrics.add_cost(
                CostCounter::ArtifactBytesWritten,
                (end - self.written) as u64,
            );
            self.written = end;
            let complete = end == output.len();
            self.checkpoint(context)?;
            if complete {
                self.metrics.observe(NativeStage::Complete);
            }
            return Ok(if complete {
                StepOutcome::Complete
            } else {
                StepOutcome::Yield
            });
        }
        let geometry = self.spec.geometry();
        if self.atlas.is_none() {
            let width = geometry
                .cell_width
                .checked_mul(geometry.columns)
                .ok_or_else(|| native_failure("JPEG atlas width overflow"))?;
            let height = geometry
                .cell_height
                .checked_mul(geometry.rows)
                .ok_or_else(|| native_failure("JPEG atlas height overflow"))?;
            let length = (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(3))
                .filter(|n| *n <= crate::jpeg::RGB_BYTES)
                .ok_or_else(|| native_failure("JPEG atlas outside admitted bound"))?;
            self.atlas = Some(RgbImage {
                width,
                height,
                pixels: vec![0; length],
            });
            self.checkpoint(context)?;
        }
        if self.next == self.spec.targets().len() {
            // The actual graph's weak-owner witness has already drained. JPEG is
            // synchronous bounded CPU work, not an interruptible native operation.
            self.metrics.observe(NativeStage::JpegEncode);
            let atlas = self.atlas.take().expect("completed bounded atlas");
            let span = self.metrics.span(CostPhase::JpegEncode);
            let result = crate::jpeg::encode(&atlas, self.spec.jpeg_quality());
            span.finish(result.is_ok());
            let encoded = result
                .map_err(|_| native_failure("JPEG page encode failed or exceeded byte cap"))?;
            self.metrics
                .add_cost(CostCounter::JpegBytesEncoded, encoded.len() as u64);
            self.checkpoint(context)?;
            self.output = Some(encoded);
            return Ok(StepOutcome::Yield);
        }
        let cell_spec = ThumbnailSpec::new(
            self.spec.video_ordinal,
            self.spec.targets()[self.next],
            geometry.cell_width,
            geometry.cell_height,
        )
        .map_err(|_| native_failure("JPEG native cell parameters invalid"))?;
        if let Some((_, tracker)) = &self.experiment {
            tracker.start(self.next);
        }
        if self.graph.is_none() {
            self.graph = Graph::try_build_jpeg(
                &self.source,
                &cell_spec,
                self.metrics.clone(),
                &self.spec,
                self.experiment.clone(),
            )?;
            self.checkpoint(context)?;
        }
        if let Some(graph) = &mut self.graph {
            self.metrics.poll_steps.fetch_add(1, Ordering::Relaxed);
            let cell = graph.poll_jpeg(&cell_spec)?;
            self.checkpoint(context)?;
            if matches!(cell, PagePoll::Progress) {
                return Ok(StepOutcome::Yield);
            }
            if let PagePoll::Cell(cell) = cell {
                let row_bytes = geometry.cell_width as usize * 3;
                if cell.len() != row_bytes * geometry.cell_height as usize {
                    return Err(native_failure("JPEG native cell length mismatch"));
                }
                self.metrics.observe(NativeStage::CellCopy);
                let atlas = self.atlas.as_mut().expect("bounded atlas");
                let column = self.next % geometry.columns as usize;
                let row = self.next / geometry.columns as usize;
                let span = self.metrics.span(CostPhase::AtlasCopy);
                for y in 0..geometry.cell_height as usize {
                    let at = ((row * geometry.cell_height as usize + y) * atlas.width as usize
                        + column * geometry.cell_width as usize)
                        * 3;
                    atlas.pixels[at..at + row_bytes]
                        .copy_from_slice(&cell[y * row_bytes..(y + 1) * row_bytes]);
                }
                span.finish(true);
                self.metrics.add_cost(CostCounter::AtlasCellsCopied, 1);
                drop(cell);
                self.next += 1;
                self.checkpoint(context)?;
                if self.next == self.spec.targets().len() {
                    self.graph
                        .take()
                        .expect("completed source graph")
                        .finish()?;
                    self.checkpoint(context)?;
                }
                return Ok(StepOutcome::Yield);
            }
        }
        self.metrics.wait_steps.fetch_add(1, Ordering::Relaxed);
        Ok(StepOutcome::Wait(Duration::from_millis(10)))
    }
}
impl Producer for JpegProducer {
    fn step(&mut self, context: &mut JobContext<'_>) -> StepOutcome {
        match self.run(context) {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some((_, tracker)) = &self.experiment {
                    tracker.end(crate::TimingEnd::Failed);
                }
                self.metrics.observe_failure();
                StepOutcome::Fail(error)
            }
        }
    }
}
impl Drop for JpegProducer {
    fn drop(&mut self) {
        if let Some((_, tracker)) = &self.experiment {
            tracker.end(crate::TimingEnd::Abandoned);
        }
    }
}
