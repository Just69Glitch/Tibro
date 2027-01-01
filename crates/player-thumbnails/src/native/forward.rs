//! One serialized sample per producer turn; no fallback seek and no media-clock wait.
use super::*;
use crate::traversal_policy::{Selection, Selector};

pub(super) struct Forward {
    retained: Option<(gst::Sample, Interval)>,
    selector: Selector,
    // Identity only, never dereferenced. Matching interval is also required.
    handoff_buffer: usize,
    playing: bool,
}
impl Forward {
    pub(super) fn new(sample: gst::Sample, interval: Interval) -> Self {
        let handoff_buffer = sample.buffer().expect("validated buffer").as_ptr() as usize;
        Self {
            retained: Some((sample, interval)),
            selector: Selector::new(interval),
            handoff_buffer,
            playing: false,
        }
    }
}
fn check(signals: &Signals) -> Result<(), JobFailure> {
    if let Some(error) = &signals.error {
        return Err(error.clone());
    }
    if !signals.forward_epoch.as_ref().is_some_and(Epoch::valid) {
        return Err(native_failure("thumbnail forward segment epoch invalid"));
    }
    Ok(())
}
impl Graph {
    pub(super) fn poll_forward(&mut self, spec: &ThumbnailSpec) -> Result<PagePoll, JobFailure> {
        let mut forward = self
            .forward
            .take()
            .expect("forward state initialized by accurate seek");
        let result = self.advance_forward(&mut forward, spec);
        self.forward = Some(forward);
        result
    }
    fn advance_forward(
        &mut self,
        forward: &mut Forward,
        spec: &ThumbnailSpec,
    ) -> Result<PagePoll, JobFailure> {
        check(&lock(&self.signals))?;
        let tracker = &self
            .experiment
            .as_ref()
            .expect("explicit diagnostic strategy")
            .1;
        if self
            .duration_ns
            .is_none_or(|duration| spec.target_ns >= duration)
        {
            return Err(native_failure("thumbnail timestamp outside media duration"));
        }
        if self
            .active_target
            .is_some_and(|target| target != spec.target_ns)
        {
            return Err(native_failure(
                "thumbnail target changed during forward traversal",
            ));
        }
        self.active_target = Some(spec.target_ns);
        if let Some((sample, interval)) = &forward.retained {
            if interval.covers(spec.target_ns) {
                self._permit.metrics.observe(NativeStage::SampleValidation);
                let prepare = self._permit.metrics.span(CostPhase::NativeSamplePrepare);
                let result = copy_sample_rgb(sample, spec, true);
                prepare.finish(result.is_ok());
                let signals = lock(&self.signals);
                check(&signals)?;
                let output = result?;
                tracker.count(Counter::Reused);
                tracker.complete(spec.target_ns, *interval);
                self._permit
                    .metrics
                    .frames_copied
                    .fetch_add(1, Ordering::Relaxed);
                self._permit.metrics.observe(NativeStage::CellCopy);
                self.active_target = None;
                return Ok(PagePoll::Cell(output));
            }
            if interval.start > spec.target_ns {
                return Err(native_failure("thumbnail forward target regressed"));
            }
        }
        // Drop the sole retained sample before acquiring the next native sample.
        forward.retained = None;
        if !forward.playing {
            self.pipeline
                .set_state(gst::State::Playing)
                .map_err(|_| native_failure("thumbnail forward Playing state rejected"))?;
            forward.playing = true;
            tracker.count(Counter::Playing);
            check(&lock(&self.signals))?;
            return Ok(PagePoll::Progress);
        }
        let (result, _, _) = self.pipeline.state(gst::ClockTime::ZERO);
        if result.is_err() {
            return Err(native_failure("thumbnail native state failed"));
        }
        let eos_before_pull = {
            let signals = lock(&self.signals);
            check(&signals)?;
            signals
                .forward_epoch
                .as_ref()
                .is_some_and(|epoch| epoch.exhausted(false))
        };
        let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) else {
            let signals = lock(&self.signals);
            check(&signals)?;
            if signals
                .forward_epoch
                .as_ref()
                .is_some_and(|epoch| epoch.exhausted_after_empty_pull(eos_before_pull))
            {
                return Err(native_failure(
                    "thumbnail forward EOS before requested image",
                ));
            }
            // EOS arriving after this empty pull may follow a newly queued final
            // buffer. Pending grants that buffer a pull next turn (with the normal
            // 10ms wait); already-observed exhausted EOS still fails immediately.
            return Ok(PagePoll::Pending);
        };
        tracker.count(Counter::Pulled);
        check(&lock(&self.signals))?;
        self._permit.metrics.observe(NativeStage::SampleValidation);
        let prepare = self._permit.metrics.span(CostPhase::NativeSamplePrepare);
        let prepared = (|| {
            let interval = sample_interval(&sample)?;
            let buffer = sample.buffer().expect("validated buffer");
            let selection = forward
                .selector
                .select(
                    interval,
                    spec.target_ns,
                    buffer.flags().contains(gst::BufferFlags::DISCONT),
                    buffer.as_ptr() as usize == forward.handoff_buffer,
                )
                .map_err(native_failure)?;
            let output = copy_or_validate_rgb(&sample, spec, selection == Selection::Cell)?;
            Ok::<_, JobFailure>((interval, selection, output))
        })();
        prepare.finish(prepared.is_ok());
        // Serialized sink callbacks and native errors win over any queued result.
        // Never hold this mutex across a GStreamer call or sample mapping/copy.
        let signals = lock(&self.signals);
        check(&signals)?;
        let (interval, selection, output) = prepared?;
        match selection {
            Selection::Duplicate => {
                tracker.count(Counter::Duplicate);
                Ok(PagePoll::Progress)
            }
            Selection::Discard => {
                tracker.count(Counter::Discarded);
                Ok(PagePoll::Progress)
            }
            Selection::Cell => {
                tracker.complete(spec.target_ns, interval);
                self._permit
                    .metrics
                    .frames_copied
                    .fetch_add(1, Ordering::Relaxed);
                self._permit.metrics.observe(NativeStage::CellCopy);
                self.active_target = None;
                forward.retained = Some((sample, interval));
                Ok(PagePoll::Cell(output))
            }
        }
    }
}
