use super::*;
use gst::glib::{Checksum, ChecksumType};
pub(super) fn sha() -> Checksum {
    Checksum::new(ChecksumType::Sha256).expect("GLib SHA-256")
}
fn clock(t: Option<gst::ClockTime>) -> Result<u64, JobFailure> {
    t.map(|v| v.nseconds())
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or_else(|| failure("missing or unsupported encoded packet time"))
}
#[derive(PartialEq)]
struct Mapping {
    caps: gst::Caps,
    start: u64,
    time: u64,
    base: u64,
    offset: u64,
}
pub(super) struct TrackProof {
    pub packets: Value,
    pub segment: Value,
    pub time_hash: String,
    pub caps: gst::Caps,
    pub origin: u64,
    /// Below zero if the film starts inside the first packet, as with AC-3 in MP4.
    pub stream_first: i64,
}
pub(super) struct Reader {
    packets: Checksum,
    times: Checksum,
    count: u64,
    last: u64,
    first: Option<(Mapping, u64, i64, i64)>,
}
impl Reader {
    pub(super) fn new() -> Self {
        Self {
            packets: sha(),
            times: sha(),
            count: 0,
            last: 0,
            first: None,
        }
    }
    pub(super) fn accept(&mut self, sample: &gst::Sample, limit: usize) -> Result<(), JobFailure> {
        let buf = sample
            .buffer()
            .ok_or_else(|| failure("empty encoded sample"))?;
        if buf.size() > limit {
            return Err(budget("encoded proof packet exceeds its reservation"));
        }
        let pts = buf.pts();
        let raw = clock(pts)?;
        let caps = sample
            .caps()
            .filter(|caps| caps.is_fixed())
            .ok_or_else(|| failure("missing fixed encoded audio caps"))?;
        let seg = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or_else(|| failure("missing encoded audio TIME segment"))?;
        if before_start(buf, seg.start().unwrap_or_default()) {
            return Ok(());
        }
        if seg.rate() != 1.0 || seg.applied_rate() != 1.0 {
            return Err(failure("unsupported encoded audio segment rate"));
        }
        let mapping = Mapping {
            caps: caps.to_owned(),
            start: clock(seg.start())?,
            time: clock(seg.time())?,
            base: clock(seg.base())?,
            offset: clock(seg.offset())?,
        };
        // Each is at most i64::MAX, so these cannot overflow.
        let relative = raw as i64 - mapping.start as i64;
        let stream = relative.checked_add(mapping.time as i64);
        let running = relative
            .checked_sub(mapping.offset as i64)
            .and_then(|p| p.checked_add(mapping.base as i64));
        let (Some(stream), Some(running)) = (stream, running) else {
            return Err(failure("encoded segment has unsupported timing transform"));
        };
        let inside = if relative < 0 {
            // `before_start` left out what ends earlier; playback cuts this one.
            self.first.is_none() && buf.duration().is_some()
        } else {
            seg.to_stream_time(pts).map(|t| t.nseconds() as i64) == Some(stream)
                && seg.to_running_time(pts).map(|t| t.nseconds() as i64) == Some(running)
        };
        if !inside || (raw as i64) < stream {
            return Err(failure("encoded segment has unsupported timing transform"));
        }
        if let Some((first, _, _, _)) = &self.first {
            if first != &mapping || raw < self.last {
                return Err(failure(
                    "encoded stream timing or codec changed during verification",
                ));
            }
        } else {
            if !bounded(&mapping.caps.to_string()) {
                return Err(budget("encoded caps exceed manifest text bound"));
            }
            self.first = Some((mapping, raw, stream, running));
        }
        let bytes = buf
            .map_readable()
            .map_err(|_| failure("could not read encoded packet"))?;
        let mut hash = sha();
        hash.update(bytes.as_slice());
        self.packets.update(&(bytes.len() as u64).to_be_bytes());
        self.packets.update(&hash.digest());
        self.times.update(&raw.to_be_bytes());
        self.last = raw;
        self.count = self
            .count
            .checked_add(1)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or_else(|| budget("encoded packet count overflow"))?;
        Ok(())
    }
    pub(super) fn finish(self) -> Result<TrackProof, JobFailure> {
        let (map, raw, stream, running) = self
            .first
            .ok_or_else(|| failure("encoded track has no verified packets"))?;
        let packets = json!({"packets":self.count,"packet_sequence_sha256":self.packets.string().unwrap(),"raw_first_pts_ns":raw,"raw_last_pts_ns":self.last});
        let segment = json!({"raw_first_ns":raw,"stream_first_ns":stream,"running_first_ns":running,
            "start_ns":map.start,"time_ns":map.time,"base_ns":map.base,"offset_ns":map.offset,"caps":map.caps.to_string()});
        Ok(TrackProof {
            packets,
            segment,
            time_hash: self.times.string().unwrap(),
            caps: map.caps,
            origin: (raw as i64 - stream) as u64,
            stream_first: stream,
        })
    }
}
