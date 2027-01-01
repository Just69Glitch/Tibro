use super::{DeliveryKey, Segment};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::gst_base::{BaseSink, prelude::BaseSinkExt};
use std::{
    cell::Cell,
    sync::{Arc, Weak},
    time::Duration,
};

#[derive(Clone, Copy)]
enum Phase {
    Playing(gst::ClockTime),
    Paused(Duration),
    Resuming(Duration),
}

/// Timing authority of the most recently acknowledged pair of real terminal outputs.
pub(crate) struct TerminalCursor {
    key: DeliveryKey,
    owner: Weak<()>,
    sink: gst::glib::WeakRef<gst::Element>,
    clock: gst::Clock,
    segment: Segment,
    seq: gst::Seqnum,
    phase: Cell<Phase>,
}

impl TerminalCursor {
    pub(super) fn new(
        key: DeliveryKey,
        owner: &Arc<()>,
        terminal: &gst::Element,
        clock: &gst::Clock,
        base: gst::ClockTime,
        segment: &Segment,
        seq: gst::Seqnum,
    ) -> Self {
        Self {
            key,
            owner: Arc::downgrade(owner),
            sink: terminal.downgrade(),
            clock: clock.clone(),
            segment: segment.clone(),
            seq,
            phase: Cell::new(Phase::Playing(base)),
        }
    }

    pub(crate) fn position(
        &self,
        key: DeliveryKey,
        pipeline: &gst::Pipeline,
        duration: Option<Duration>,
    ) -> Option<Duration> {
        let _live = self.owner.upgrade()?;
        let terminal = self.sink.upgrade()?;
        if key != self.key
            || !terminal.has_as_ancestor(pipeline)
            || terminal
                .static_pad("sink")?
                .sticky_event::<gst::event::Segment>(0)?
                .seqnum()
                != self.seq
        {
            return None;
        }
        let phase = self.phase.get();
        if let Phase::Paused(position) = phase {
            return Some(position);
        }
        let base = pipeline.base_time()?;
        if let Phase::Resuming(position) = phase
            && super::super::native_pipeline_playback_state(pipeline)
                != Some(crate::session::PlaybackState::Playing)
        {
            return Some(position);
        }
        if pipeline.clock().as_ref() != Some(&self.clock)
            || terminal.clock().as_ref() != Some(&self.clock)
            || terminal.base_time() != Some(base)
            || matches!(phase, Phase::Playing(expected) if expected != base)
        {
            return None;
        }
        // A device output plays its sound later than the clock says. Until the first
        // sound of this segment is heard, the position is its start.
        let offset = terminal.downcast_ref::<BaseSink>()?.ts_offset().max(0);
        let run = self
            .clock
            .time()
            .checked_sub(base)?
            .saturating_sub(gst::ClockTime::from_nseconds(offset as u64))
            .max(self.segment.base()?);
        let pts = self.segment.position_from_running_time(run)?;
        let time = self.segment.to_stream_time(pts)?;
        let media = Duration::from_nanos(time.nseconds());
        // A normal PAUSED→PLAYING transition rebases this same native clock at its
        // stopped running time. A transition still pending never advances the cursor.
        if let Phase::Resuming(position) = phase {
            if media < position {
                return Some(position);
            }
            self.phase.set(Phase::Playing(base));
        }
        Some(duration.map_or(media, |end| media.min(end)))
    }
    pub(crate) fn pause(&self, position: Duration) {
        self.phase.set(Phase::Paused(position));
    }
    pub(crate) fn resume(&self) {
        if let Phase::Paused(position) = self.phase.get() {
            self.phase.set(Phase::Resuming(position));
        }
    }
}
