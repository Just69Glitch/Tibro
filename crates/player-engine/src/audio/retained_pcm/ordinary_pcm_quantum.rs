// Preserve the ordinary rendered PCM samples while bounding each admission to the common FIFO.
use super::*;

const QUANTUM: usize = 480;
const BYTES: usize = 8;
const HZ: u64 = 48_000;
const NS: u64 = 1_000_000_000;
const MAX_FRAMES: usize = 12_000;

fn divide(b: &gst::BufferRef) -> Option<Vec<gst::Buffer>> {
    let frames = b.size() / BYTES;
    if !b.size().is_multiple_of(BYTES) || !(QUANTUM + 1..=MAX_FRAMES).contains(&frames) {
        return None;
    }
    let pts = b.pts()?;
    let duration = b.duration()?;
    let nominal = frames as u64 * NS / HZ;
    let offset = b.offset();
    let offset_end = b.offset_end();
    if b.dts().is_some_and(|dts| dts != pts)
        || b.iter_meta::<gst::Meta>().next().is_some()
        || duration.nseconds().abs_diff(nominal) > 1
        || !(b.flags() & !(gst::BufferFlags::DISCONT | gst::BufferFlags::TAG_MEMORY)).is_empty()
        || !((offset == u64::MAX && offset_end == u64::MAX)
            || offset.checked_add(frames as u64) == Some(offset_end) && offset_end != u64::MAX)
    {
        return None;
    }
    pts.checked_add(duration)?;
    let mut chunks = Vec::with_capacity(frames.div_ceil(QUANTUM));
    for first in (0..frames).step_by(QUANTUM) {
        let end = (first + QUANTUM).min(frames);
        // Only the interior boundary is calculated. The last part ends precisely
        // at the original timestamp even for a one-nanosecond rounded duration.
        let begin_ns = first as u64 * NS / HZ;
        let end_ns = if end == frames {
            duration.nseconds()
        } else {
            end as u64 * NS / HZ
        };
        let next = pts + gst::ClockTime::from_nseconds(begin_ns);
        let mut part = b
            .copy_region(gst::BufferCopyFlags::MEMORY, first * BYTES..end * BYTES)
            .ok()?;
        let p = part.get_mut()?;
        p.set_pts(next);
        p.set_dts(b.dts().map(|_| next));
        p.set_duration(gst::ClockTime::from_nseconds(end_ns - begin_ns));
        if first == 0 && b.flags().contains(gst::BufferFlags::DISCONT) {
            p.set_flags(gst::BufferFlags::DISCONT);
        }
        if offset != u64::MAX {
            p.set_offset(offset + first as u64);
            p.set_offset_end(offset + end as u64);
        }
        chunks.push(part);
    }
    Some(chunks)
}

pub(super) fn install(src: &gst::Pad) -> Result<gst::PadProbeId, SessionError> {
    src.add_probe(gst::PadProbeType::BUFFER,|pad,info|{
        let Some(b)=info.buffer() else{return gst::PadProbeReturn::Ok};
        let Some(peer)=pad.peer() else{return gst::PadProbeReturn::Ok};
        let Some(event)=pad.sticky_event::<gst::event::Segment>(0) else{return gst::PadProbeReturn::Ok};
        let Some(segment)=event.segment().downcast_ref::<gst::ClockTime>() else{return gst::PadProbeReturn::Ok};
        let peer_current=peer.sticky_event::<gst::event::Segment>(0).is_some_and(|e|
            e.seqnum()==event.seqnum() && e.segment()==event.segment());
        if !peer_current || segment.rate()!=1.0 || segment.applied_rate()!=1.0
            || !pad.current_caps().is_some_and(|c| c.is_fixed() && c.is_subset(caps().as_ref())) {
            return gst::PadProbeReturn::Ok;
        }
        let Some(parts)=divide(b) else {

            return gst::PadProbeReturn::Ok;
        };

        // All children are prepared before submission. The direct selector sink
        // receives each in order under this one upstream streaming invocation.
        // A downstream flush/error propagates once without re-sending a prefix.
        let mut result=Ok(gst::FlowSuccess::Ok);
        for part in parts {
            result=peer.chain(part);
            if result.is_err(){break}
        }
        info.flow_res=result;
        gst::PadProbeReturn::Handled
    }).ok_or_else(||native("unable to observe ordinary mixed PCM"))
}
