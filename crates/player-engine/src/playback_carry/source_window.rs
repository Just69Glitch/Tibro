use super::dry::DryAudio;
use crate::native_epoch::sample_stamp;
use gstreamer as gst;
use std::collections::VecDeque;

type Result<T> = std::result::Result<T, String>;

struct SourceBlock<A> {
    proof: A,
    sample: gst::Sample,
    start: u64,
    end: u64,
    bytes: usize,
}

/// Keep native source references, with no PCM copies during normal playback.
/// Each proof is minted by this graph's pre-tempo tap.
pub struct SourceWindow<A> {
    blocks: VecDeque<SourceBlock<A>>,
    bytes: usize,
}

impl<A> Default for SourceWindow<A> {
    fn default() -> Self {
        Self {
            blocks: VecDeque::new(),
            bytes: 0,
        }
    }
}

impl<A> SourceWindow<A> {
    pub fn push(&mut self, sample: gst::Sample, proof: A, observing_only: bool) -> Result<bool> {
        self.push_inner(sample, proof, observing_only, false)
    }
    pub fn push_observed(
        &mut self,
        sample: gst::Sample,
        proof: A,
        observing_only: bool,
        bounded: bool,
    ) -> Result<bool> {
        self.push_inner(sample, proof, observing_only, bounded)
    }
    fn push_inner(
        &mut self,
        sample: gst::Sample,
        proof: A,
        observing_only: bool,
        bounded: bool,
    ) -> Result<bool> {
        let b = sample.buffer().ok_or("missing original PCM")?;
        let seg = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("missing original media-time segment")?;
        let pts = b.pts().ok_or("missing original timestamp")?;
        let start = seg
            .to_stream_time(pts)
            .ok_or("original source start outside segment")?
            .nseconds();
        let duration = b.duration().ok_or("missing original duration")?.nseconds();
        let end = start.checked_add(duration).ok_or("source time overflow")?;
        let bytes = b.size();
        let stamp =
            sample_stamp(&sample).ok_or("original sample is missing its native identity")?;
        if duration == 0
            || duration > 100_000_000
            || bytes == 0
            || bytes > 38_400
            || seg.applied_rate() != 1.
        {
            return Err("invalid original PCM dimensions or segment".into());
        }
        let discontinuity = self.blocks.back().is_some_and(|v| {
            v.end.abs_diff(start) > 1
                || v.sample.segment() != sample.segment()
                || sample_stamp(&v.sample) != Some(stamp)
        });
        if discontinuity {
            if !observing_only {
                return Err("original PCM discontinuity during retained playback".into());
            }
            // An idle, leaky observer can miss a complete interval. Retain
            // only the new contiguous run as evidence for any future handoff.
            self.blocks.clear();
            self.bytes = 0;
        }
        // Leave headroom for incoming monitor input and DSP handoff pins.
        // Prune before storing the next sample, after withdrawing the old grant.
        if bounded {
            while self.blocks.len() >= 49
                || self.bytes + bytes > 188_160
                || self
                    .blocks
                    .front()
                    .is_some_and(|v| end.saturating_sub(v.start) > 490_000_000)
            {
                self.bytes -= self
                    .blocks
                    .pop_front()
                    .ok_or("invalid source dimensions")?
                    .bytes;
            }
        }
        self.bytes += bytes;
        self.blocks.push_back(SourceBlock {
            proof,
            sample,
            start,
            end,
            bytes,
        });
        while self.blocks.len() > 128
            || self.bytes > 192_000
            || self
                .blocks
                .front()
                .is_some_and(|v| end - v.start > 500_000_000)
        {
            self.bytes -= self.blocks.pop_front().unwrap().bytes;
        }
        Ok(discontinuity)
    }
    /// The joint cut can be in a different block than the first discrete
    /// sample. Require both originals to remain live. Only the latter grants
    /// authority for the terminal's contiguous source span.
    pub fn submission_proof(&self, dry: &DryAudio, cut: &gst::Sample, first: u64) -> Option<&A> {
        self.proof(cut)?;
        self.proof(dry.sample_at(first).ok()?)
    }
    pub fn proof(&self, sample: &gst::Sample) -> Option<&A> {
        let buffer = sample.buffer()?;
        self.blocks
            .iter()
            .find(|v| v.sample.buffer().is_some_and(|b| std::ptr::eq(b, buffer)))
            .map(|v| &v.proof)
    }
    pub fn charge(&self) -> (Option<u64>, usize, usize) {
        (
            self.blocks
                .front()
                .and_then(|v| v.sample.buffer()?.pts().map(|t| t.nseconds())),
            self.bytes,
            self.blocks.len(),
        )
    }
    pub fn latest(&self) -> Option<&gst::Sample> {
        self.blocks.back().map(|v| &v.sample)
    }
    pub fn protection(&self, span: u64) -> Option<crate::audio::retained_pcm::ProtectedMix> {
        let first = self.blocks.front()?.start;
        let last = self
            .blocks
            .back()?
            .end
            .checked_sub(span.checked_add(45_000_000)?)?;
        if first > last {
            return None;
        }
        let stamp = sample_stamp(&self.blocks.back()?.sample)?;
        Some(crate::audio::retained_pcm::ProtectedMix {
            first,
            last,
            stamp,
            // Native references pin this exact contiguous run until the grant is
            // atomically replaced, cancelled, consumed, or the graph is closed.
            samples: self.blocks.iter().map(|b| b.sample.clone()).collect(),
        })
    }
    pub fn ready_for_cut(&self, source: u64, needed: u64) -> Result<bool> {
        if self.blocks.front().is_some_and(|b| b.start > source) {
            return Err("reserved mixed audio is older than the retained source".into());
        }
        let end = source
            .checked_add(needed)
            .and_then(|t| t.checked_add(45_000_000))
            .ok_or("mixed source interval overflow")?;
        Ok(self.blocks.back().is_some_and(|b| b.end >= end))
    }
    pub fn mapped_source(&self, running: gst::ClockTime) -> Option<gst::ClockTime> {
        let segment = self.latest()?.segment()?.downcast_ref::<gst::ClockTime>()?;
        segment.to_stream_time(segment.position_from_running_time(running)?)
    }
    pub fn start_dsp(&self, source: u64) -> Result<DryAudio> {
        // Authenticate the cut in an actual sample, including its trailing DSP
        // context. Keep 100 ms of real history when that much has played.
        if !self
            .blocks
            .iter()
            .any(|v| (v.start..v.end).contains(&source))
        {
            return Err("no protected original sample contains the reserved cut".into());
        }
        let mut dry = DryAudio::from_pretempo_port();
        for v in self
            .blocks
            .iter()
            .filter(|v| v.end > source.saturating_sub(100_000_000))
        {
            dry.append(v.sample.clone())?;
        }
        Ok(dry)
    }
}
