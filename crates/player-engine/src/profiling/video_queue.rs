//! Optional cumulative observations at the selected-video queue boundaries.
//! Sink notifications precede acceptance; their difference is not queue occupancy.
use super::{Counter, Profiler};
use crate::session::{SessionError, native};
use gstreamer::{self as gst, prelude::*};

/// Owns exactly two registrations. Closures own no graph, pad, or guard.
pub struct VideoQueueProbes {
    registrations: [Option<(gst::Pad, gst::PadProbeId)>; 2],
}
#[derive(Clone, Copy)]
struct Counters {
    buffers: Counter,
    lists: Counter,
    missing_pts: Counter,
    discont: Counter,
    segments: Counter,
    flush_starts: Counter,
}
impl VideoQueueProbes {
    pub fn install(
        queue: &gst::Element,
        profiler: &Profiler,
    ) -> Result<Option<Self>, SessionError> {
        // In ordinary profiling too, do not even look up pads or allocate callbacks.
        if !profiler.native_video_trace_enabled() {
            return Ok(None);
        }
        let mut guard = Self {
            registrations: [None, None],
        };
        let boundaries = [
            (
                "sink",
                Counters {
                    buffers: Counter::VideoQueueInBuffers,
                    lists: Counter::VideoQueueInBufferLists,
                    missing_pts: Counter::VideoQueueInMissingPts,
                    discont: Counter::VideoQueueInDiscont,
                    segments: Counter::VideoQueueInSegments,
                    flush_starts: Counter::VideoQueueInFlushStarts,
                },
            ),
            (
                "src",
                Counters {
                    buffers: Counter::VideoQueueOutBuffers,
                    lists: Counter::VideoQueueOutBufferLists,
                    missing_pts: Counter::VideoQueueOutMissingPts,
                    discont: Counter::VideoQueueOutDiscont,
                    segments: Counter::VideoQueueOutSegments,
                    flush_starts: Counter::VideoQueueOutFlushStarts,
                },
            ),
        ];
        for (slot, (name, counters)) in guard.registrations.iter_mut().zip(boundaries) {
            let pad = queue
                .static_pad(name)
                .ok_or_else(|| native("Missing video queue observation pad"))?;
            let profiler = profiler.clone();
            let id = pad
                .add_probe(
                    gst::PadProbeType::BUFFER
                        | gst::PadProbeType::BUFFER_LIST
                        | gst::PadProbeType::EVENT_DOWNSTREAM
                        | gst::PadProbeType::EVENT_FLUSH,
                    move |_, info| {
                        if let Some(buffer) = info.buffer() {
                            profiler.add(counters.buffers, 1);
                            if buffer.pts().is_none() {
                                profiler.add(counters.missing_pts, 1);
                            }
                            if buffer.flags().contains(gst::BufferFlags::DISCONT) {
                                profiler.add(counters.discont, 1);
                            }
                        } else if info.buffer_list().is_some() {
                            // Count unsupported notifications without iterating or retaining buffers.
                            profiler.add(counters.lists, 1);
                        } else if let Some(event) = info.event() {
                            match event.view() {
                                gst::EventView::Segment(_) => profiler.add(counters.segments, 1),
                                gst::EventView::FlushStart(_) => {
                                    profiler.add(counters.flush_starts, 1)
                                }
                                _ => {}
                            }
                        }
                        gst::PadProbeReturn::Ok
                    },
                )
                .ok_or_else(|| native("Could not install video queue observation probe"))?;
            *slot = Some((pad, id));
        }
        Ok(Some(guard))
    }
    pub fn detach(&mut self) {
        for registration in &mut self.registrations {
            if let Some((pad, id)) = registration.take() {
                pad.remove_probe(id);
            }
        }
    }
}
impl Drop for VideoQueueProbes {
    fn drop(&mut self) {
        self.detach();
    }
}
