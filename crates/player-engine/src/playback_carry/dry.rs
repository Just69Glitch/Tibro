use super::{Frame, processor::Processor};
use crate::{contracts::DeliveryKey, native_epoch::sample_stamp};
use gstreamer::{self as gst, prelude::*};
use std::collections::VecDeque;

pub type Segment = gst::FormattedSegment<gst::ClockTime>;
type Result<T> = std::result::Result<T, String>;
const LIMIT: usize = 24_000;
const RATE: u128 = 48_000;
fn ns(frames: usize) -> u64 {
    (frames as u128 * 1_000_000_000 / RATE) as u64
}
// A fractional sink frame truncated to nanoseconds can map to the
// preceding media nanosecond under the segment's applied rate. Use the
// first integer instant on or after each boundary from the first grant.
// Subtract endpoints so packet durations never accumulate rounding.
fn sink_ns(frames: usize) -> u64 {
    (frames as u128 * 1_000_000_000).div_ceil(RATE) as u64
}
fn frames(time: u64) -> Result<usize> {
    ((u128::from(time) * RATE + 500_000_000) / 1_000_000_000)
        .try_into()
        .map_err(|_| "unrepresentable PCM position".into())
}
fn ct(n: u64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(n)
}
#[derive(Clone, Copy)]
struct SamplePoint {
    whole: usize,
    fraction: u32,
}
impl SamplePoint {
    fn new(origin: u64, media: u64) -> Result<Self> {
        let delta = media
            .checked_sub(origin)
            .ok_or("cut before original source")?;
        let nearest = frames(delta)?;
        // A PCM timestamp itself is an integer nanosecond truncation of a frame.
        if ns(nearest) == delta {
            return Ok(Self {
                whole: nearest,
                fraction: 0,
            });
        }
        let pos = u128::from(delta) * RATE;
        Ok(Self {
            whole: (pos / 1_000_000_000)
                .try_into()
                .map_err(|_| "source index overflow")?,
            fraction: (pos % 1_000_000_000) as u32,
        })
    }
}
#[derive(Clone, Copy)]
struct PartialInput {
    source: u64,
    output: usize,
}

pub struct WetPacket {
    pub dry: gst::Sample,
    pub wet: gst::Buffer,
    pub segment: Segment,
    pub source_key: DeliveryKey,
    pub source_sequence: u32,
    pub source_ns: u64,
    pub source_first_frame_ns: u64,
    pub source_end_ns: u64,
    pub running_ns: u64,
    pub clock: gst::Clock,
    pub base: gst::ClockTime,
}

pub struct Reservation {
    pub prefix: Option<(Segment, gst::Buffer)>,
    pub packet: WetPacket,
    state: Processor,
    parent: usize,
    parent_output: usize,
    parent_source: u64,
    anchor: (usize, u64),
}

struct Span {
    start: usize,
    end: usize,
    sample: gst::Sample,
}

pub struct DryAudio {
    origin: Option<(DeliveryKey, u32, u64, u64)>,
    original_segment: Option<(Segment, gst::ClockTime)>,
    before_tempo: bool,
    source_ended: bool,
    frames: VecDeque<Frame>,
    spans: VecDeque<Span>,
    start: usize,
    dsp: Processor,
    // The DSP checkpoint sits at the start of the one input sample crossing a
    // cut; a prefix of that sample may already belong to the real old terminal.
    partial: Option<PartialInput>,
    anchor: Option<(usize, u64)>,
    segment: Option<Segment>,
}

impl DryAudio {
    pub fn new() -> Self {
        Self {
            origin: None,
            original_segment: None,
            before_tempo: false,
            source_ended: false,
            frames: VecDeque::new(),
            spans: VecDeque::new(),
            start: 0,
            dsp: Processor::new(1.).unwrap(),
            partial: None,
            anchor: None,
            segment: None,
        }
    }
    /// Only the graph-owned tap ahead of tempo conversion supplies these samples.
    /// A nonunity output from the ordinary tempo processor is already stretched.
    pub fn from_pretempo_port() -> Self {
        Self {
            before_tempo: true,
            ..Self::new()
        }
    }
    /// Last source position already covered by scheduled audio. A later change
    /// may preserve pending audio up to this position, never retime it again.
    pub fn scheduled_source(&self) -> Option<u64> {
        if let Some(p) = self.partial {
            return Some(p.source);
        }
        self.origin?.2.checked_add(ns(self.dsp.next))
    }
    fn accepted_output(&self) -> usize {
        self.partial.map_or(self.dsp.output, |p| p.output)
    }
    /// End of the PCM already accepted by the native sender, on its real output clock.
    pub fn scheduled_running_ns(&self) -> Option<u64> {
        let (first, running) = self.anchor?;
        let duration = sink_ns(self.accepted_output().checked_sub(first)?);
        running.checked_add(duration)
    }
    pub fn source_at_running(&self, running_ns: u64) -> Option<u64> {
        let segment = self.segment.as_ref()?;
        let position = segment.position_from_running_time(ct(running_ns))?;
        Some(segment.to_stream_time(position)?.nseconds())
    }
    /// A speed change inside an already displayed picture may choose an actual
    /// original PCM boundary. The picture's own presentation time stays intact.
    /// `reserve` later authenticates that exact source sample before admission.
    pub fn held_cut_source(&self, proposed_ns: u64) -> Result<u64> {
        let (_, _, origin, _) = self.origin.ok_or("no original mixed PCM grid")?;
        let elapsed = proposed_ns
            .checked_sub(origin)
            .ok_or("held cut precedes original PCM")?;
        origin
            .checked_add(ns(frames(elapsed)?))
            .ok_or_else(|| "held PCM cut overflow".into())
    }
    /// The last 45 ms contain genuine mixed audio needed for overlap analysis.
    /// They are available as context but cannot yet be scheduled as output.
    pub fn renderable_through(&self) -> Option<u64> {
        let end = self
            .start
            .checked_add(self.frames.len())?
            .checked_sub(if self.source_ended {
                0
            } else {
                super::processor::HISTORY
            })?;
        self.origin?.2.checked_add(ns(end))
    }
    pub fn mark_source_eos(&mut self) {
        self.source_ended = true;
    }
    pub fn completely_scheduled(&self) -> bool {
        if !self.source_ended {
            return false;
        }
        if self.renderable_through() == self.scheduled_source() {
            return true;
        }
        // EOS may have a final source frame with no further device sample.
        // A partial cut must still use its exact accepted device offset.
        let end = self.start + self.frames.len();
        self.origin.is_some()
            && self.anchor.is_some()
            && self.dsp.next.checked_add(1) == Some(end)
            && self.dsp.fractional_output(end, 0) == self.accepted_output()
    }
    /// Seed only the analysis history up to the real direct-output handoff.
    /// The ordinary sink owns all audio before this fence. Nothing generated
    /// here is sent to it a second time. The first wet packet starts at the cut.
    pub fn align_direct(
        &mut self,
        key: DeliveryKey,
        seq: u32,
        source: u64,
        running: u64,
        replaced: &[Frame],
    ) -> Result<()> {
        let (origin_key, original_seq, origin, _) = self.origin.ok_or("dry source unavailable")?;
        let (input, _) = self
            .original_segment
            .as_ref()
            .ok_or("no original segment")?;
        let pts = input
            .position_from_stream_time(ct(source))
            .ok_or("cut outside native source segment")?;
        let at = input
            .to_running_time(pts)
            .ok_or("cut outside native running time")?
            .nseconds();
        if !self.before_tempo
            || self.anchor.is_some()
            || (key, seq) != (origin_key, original_seq)
            || at.abs_diff(running) > 20_834
            || self.renderable_through().is_none_or(|end| source > end)
        {
            return Err("ordinary audio fence and retained original source disagree".into());
        }
        let cut = SamplePoint::new(origin, source)?;
        let mut staged = self.dsp.clone();
        staged.render_through(
            cut.whole,
            self.start,
            self.frames.make_contiguous(),
            &mut |_| {},
        )?;
        let boundary = staged.fractional_output(cut.whole, cut.fraction);
        staged.continue_from(boundary, replaced);
        // The first terminal grant authenticates the actual nearest original
        // sample. Its segment still starts at the ordinary FIFO's exact clock cut.
        let discrete = origin
            .checked_add(ns(frames(source - origin)?))
            .ok_or("first original sample overflows")?;
        self.partial = Some(PartialInput {
            source: discrete,
            output: boundary,
        });
        self.anchor = Some((boundary, running));
        self.dsp = staged;
        self.discard_consumed();
        Ok(())
    }
    pub fn append(&mut self, sample: gst::Sample) -> Result<()> {
        if self.source_ended {
            return Err("input after native end of stream".into());
        }
        let caps = sample
            .caps()
            .and_then(|v| v.structure(0))
            .ok_or("missing dry caps")?;
        let b = sample.buffer().ok_or("missing dry buffer")?;
        if caps.name() != "audio/x-raw"
            || caps.get::<&str>("format").ok() != Some("F32LE")
            || caps.get::<&str>("layout").ok() != Some("interleaved")
            || caps.get::<i32>("rate").ok() != Some(48_000)
            || caps.get::<i32>("channels").ok() != Some(2)
            || !b.size().is_multiple_of(8)
            || b.size() == 0
        {
            return Err("unsupported original PCM".into());
        }
        let seg = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("dry TIME segment")?;
        if seg.applied_rate() != 1.
            || !(0.1..=2.).contains(&seg.rate())
            || (seg.rate() != 1. && !self.before_tempo)
        {
            return Err("expected original unstretched PCM".into());
        }
        let pts = b.pts().ok_or("dry PTS")?;
        let media = seg
            .to_stream_time(pts)
            .ok_or("original stream time")?
            .nseconds();
        let run = seg
            .to_running_time(pts)
            .ok_or("original running time")?
            .nseconds();
        let stamp = sample_stamp(&sample).ok_or("original native delivery")?;
        if stamp.segment_seqnum == 0 {
            return Err("missing original segment sequence".into());
        }
        let (key, seq, origin, initial_run) =
            self.origin
                .unwrap_or((stamp.key, stamp.segment_seqnum, media, run));
        let start = self.start + self.frames.len();
        let count = b.size() / 8;
        let (source_segment, original_pts) = self
            .original_segment
            .as_ref()
            .map(|(s, p)| (s, *p))
            .unwrap_or((seg, pts));
        let raw = original_pts
            .checked_add(ct(ns(start)))
            .ok_or("input timestamp overflow")?;
        let expected_run = source_segment
            .to_running_time(raw)
            .ok_or("source running-time mapping changed")?;
        if stamp.key != key
            || stamp.segment_seqnum != seq
            || count > 4800
            || self.frames.len() + count > LIMIT
            || self.spans.len() >= 256
            || seg != source_segment
            || raw.nseconds().abs_diff(pts.nseconds()) > 1
            || (origin + ns(start)).abs_diff(media) > 1
            || expected_run.nseconds().abs_diff(run) > (1. / seg.rate()).ceil() as u64
            || b.duration()
                .is_none_or(|d| d.nseconds().abs_diff(ns(count)) > 1)
        {
            return Err("unavailable, stale or noncontiguous original PCM".into());
        }
        let block = b.map_readable().map_err(|e| e.to_string())?;
        let values: Vec<Frame> = block
            .as_slice()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|v| {
                [
                    f32::from_le_bytes(v[..4].try_into().unwrap()),
                    f32::from_le_bytes(v[4..].try_into().unwrap()),
                ]
            })
            .collect();
        if !values
            .iter()
            .flatten()
            .all(|v| v.is_finite() && v.abs() <= 1.)
        {
            return Err("invalid mixed PCM".into());
        }
        drop(block);
        if self.origin.is_none() {
            self.original_segment = Some((seg.clone(), pts));
            self.dsp = Processor::new(seg.rate())?;
            if seg.rate() == 1. {
                self.segment = Some(seg.clone());
            } else {
                let mut terminal_segment = Segment::new();
                terminal_segment.set_start(ct(media));
                terminal_segment.set_position(ct(media));
                terminal_segment.set_time(ct(media));
                terminal_segment.set_base(ct(run));
                terminal_segment.set_applied_rate(seg.rate());
                self.segment = Some(terminal_segment);
            }
        }
        self.origin = Some((key, seq, origin, initial_run));
        self.frames.extend(values);
        self.spans.push_back(Span {
            start,
            end: start + count,
            sample,
        });
        Ok(())
    }
    fn packet_end(source_ns: u64, origin: u64, picture_ns: u64, ratio: f64) -> Result<usize> {
        // Fill up to the next authenticated video boundary, with a 60 ms
        // ceiling in sink time. Slow or sparse pictures do not enlarge the queue.
        let count = frames(picture_ns)?.min((2880. * ratio).round() as usize);
        if count == 0 {
            return Err("empty original presentation interval".into());
        }
        let end = frames(source_ns - origin)?
            .checked_add(count)
            .ok_or("PCM source interval overflow")?;
        Ok(end)
    }
    pub fn projects_packet(&self, source_ns: u64, ratio: f64, span: u64) -> Result<bool> {
        if !ratio.is_finite() || !(0.1..=2.).contains(&ratio) {
            return Err("invalid requested ratio".into());
        }
        let (_, _, origin, _) = self.origin.ok_or("dry source not ready")?;
        let cut = SamplePoint::new(origin, source_ns)?;
        if cut.whole < self.dsp.next {
            return Err("source cut already covered by accepted PCM".into());
        }
        if frames(span)? == 0 {
            return Ok(false);
        }
        let end = Self::packet_end(source_ns, origin, span, ratio)?;
        self.dsp
            .projects_output(cut.whole, cut.fraction, ratio, end)
            .map_err(String::from)
    }
    pub fn reserve(
        &mut self,
        graph: &gst::Pipeline,
        source_ns: u64,
        running_ns: u64,
        ratio: f64,
        picture_ns: u64,
    ) -> Result<Reservation> {
        if !ratio.is_finite() || !(0.1..=2.).contains(&ratio) {
            return Err("invalid requested ratio".into());
        }
        let (key, seq, origin, initial_run) = self.origin.ok_or("dry source not ready")?;
        let cut = SamplePoint::new(origin, source_ns)?;
        let dry = self.sample_at(source_ns)?.clone();
        let end = Self::packet_end(source_ns, origin, picture_ns, ratio)?;
        if cut.whole < self.dsp.next {
            return Err("source cut already covered by accepted PCM".into());
        }
        let previous = self.accepted_output();
        let first_source = self.scheduled_source().ok_or("original PCM span missing")?;
        let data = self.frames.make_contiguous();
        let mut staged = self.dsp.clone();
        let mut prefix = Vec::new();
        let checkpoint = self.dsp.output;
        staged.render_source(cut.whole, self.start, data, self.source_ended, &mut |f| {
            prefix.push(f)
        })?;
        let floor_output = staged.output;
        let boundary = staged.fractional_output(cut.whole, cut.fraction);
        if previous > boundary {
            return Err("source cut predates accepted sink samples".into());
        }
        if boundary > floor_output && previous < boundary {
            let mut old = staged.clone();
            old.render_source(
                cut.whole + 1,
                self.start,
                data,
                self.source_ended,
                &mut |f| prefix.push(f),
            )?;
        }
        let prefix = if previous == boundary {
            &[][..]
        } else {
            prefix
                .get(previous - checkpoint..boundary - checkpoint)
                .ok_or("actual old PCM prefix unavailable")?
        };
        let (offset, base_run) = self.anchor.unwrap_or((0, initial_run));
        let expected_run = base_run
            .checked_add(sink_ns(
                boundary
                    .checked_sub(offset)
                    .ok_or("cut before sink origin")?,
            ))
            .ok_or("PCM time overflow")?;
        if expected_run.abs_diff(running_ns) > 20_834 {
            return Err(format!(
                "A/V cut disagrees by {} ns",
                expected_run.abs_diff(running_ns)
            ));
        }
        staged.set_fractional_rate(cut.whole, cut.fraction, ratio)?;
        let mut output = Vec::new();
        staged.render_source(end, self.start, data, self.source_ended, &mut |f| {
            output.push(f)
        })?;
        let output = output
            .get(boundary - floor_output..)
            .ok_or("actual fractional wet prefix unavailable")?;
        let mut segment = Segment::new();
        segment.set_start(ct(source_ns));
        segment.set_position(ct(source_ns));
        let delay = i128::from(expected_run) - i128::from(running_ns);
        let represented =
            u64::try_from(i128::from(source_ns) + (delay as f64 * ratio).round() as i128)
                .map_err(|_| "audio cut projection overflow")?;
        segment.set_time(ct(represented));
        // A picture can land between two device samples. Preserve the accepted
        // video cut and timestamp the first PCM sample at its actual position
        // on the continuous device grid. The guard above bounds the difference.
        segment.set_base(ct(expected_run));
        segment.set_rate(1.);
        segment.set_applied_rate(ratio);
        let wet = packet(output, boundary, offset, &segment, expected_run)?;
        let source_first = if previous == boundary {
            first_source
        } else {
            source_ns
        };
        let prefix = if let Some(prev) = &self.segment
            && !prefix.is_empty()
        {
            Some((
                prev.clone(),
                packet(
                    prefix,
                    previous,
                    offset,
                    prev,
                    base_run
                        .checked_add(sink_ns(
                            previous.checked_sub(offset).ok_or("prefix before origin")?,
                        ))
                        .ok_or("PCM time overflow")?,
                )?,
            ))
        } else {
            None
        };
        Ok(Reservation {
            prefix,
            packet: WetPacket {
                dry,
                wet,
                segment,
                source_key: key,
                source_sequence: seq,
                source_ns,
                source_first_frame_ns: source_first,
                source_end_ns: origin.checked_add(ns(end)).ok_or("source end overflow")?,
                running_ns,
                clock: graph.clock().ok_or("native clock")?,
                base: graph.base_time().ok_or("native clock base")?,
            },
            state: staged,
            parent: self.dsp.next,
            parent_output: previous,
            parent_source: first_source,
            // Keep the first physical grant. Re-basing at every retarget
            // would accumulate up to a nanosecond of rounding per change.
            anchor: (offset, base_run),
        })
    }
    pub fn sample_at(&self, media: u64) -> Result<&gst::Sample> {
        self.spans
            .iter()
            .find_map(|span| {
                let s = span.sample.segment()?.downcast_ref::<gst::ClockTime>()?;
                let b = span.sample.buffer()?;
                let start = s.to_stream_time(b.pts()?)?.nseconds();
                let end = start.checked_add(b.duration()?.nseconds())?;
                (start..end).contains(&media).then_some(&span.sample)
            })
            .ok_or_else(|| "original sample no longer covers the scheduled media time".into())
    }
    /// Old-rate PCM up to the real proposed media time. During a fractional
    /// input sample retain a checkpoint before it and the number of output
    /// samples already accepted. A cancelled proposal can resume the old slope.
    pub fn send_cut_prefix_limited(
        &mut self,
        source: u64,
        running: u64,
        max_packets: usize,
        mut send: impl FnMut(&gst::Sample, u64, u64, &Segment, &gst::Buffer) -> Result<()>,
    ) -> Result<bool> {
        let (_, _, origin, _) = self.origin.ok_or("original PCM unavailable")?;
        let cut = SamplePoint::new(origin, source)?;
        if cut.whole < self.dsp.next {
            return Err("cut already covered by accepted PCM".into());
        }
        let seg = self
            .segment
            .clone()
            .ok_or("accepted audio segment unavailable")?;
        let (anchor, base) = self.anchor.ok_or("accepted audio clock unavailable")?;
        let boundary = self.dsp.fractional_output(cut.whole, cut.fraction);
        let physical = base
            .checked_add(sink_ns(
                boundary
                    .checked_sub(anchor)
                    .ok_or("cut precedes audio anchor")?,
            ))
            .ok_or("PCM time overflow")?;
        if physical.abs_diff(running) > 20_834 {
            return Err(format!(
                "fractional A/V cut disagrees by {} ns",
                physical.abs_diff(running)
            ));
        }
        if boundary < self.accepted_output() {
            return Err("cut already covered by accepted PCM".into());
        }
        // Keep the final ordinary packet together with the partial input sample.
        // This lets its declared end be the real cut, even when the fraction
        // itself produces fewer than one sink sample.
        let packet_frames = ((960. * seg.applied_rate()).round() as usize).max(1);
        let intermediate = cut.whole.saturating_sub(packet_frames);
        let mut remaining = max_packets;
        if intermediate > self.dsp.next {
            let stop = origin
                .checked_add(ns(intermediate))
                .ok_or("PCM prefix overflow")?;
            if !self.send_current_limited(stop, remaining, |proof, a, b, seg, buf| {
                send(proof, a, b, seg, buf)?;
                remaining -= 1;
                Ok(())
            })? {
                return Ok(false);
            }
        }
        let offset = self.accepted_output();
        let start = self
            .scheduled_source()
            .ok_or("original prefix start unavailable")?;
        if start > source {
            return Err("fractional cut precedes the last accepted source span".into());
        }
        if boundary > offset && remaining == 0 {
            return Ok(false);
        }
        let time = self
            .scheduled_running_ns()
            .ok_or("original prefix running time unavailable")?;
        let checkpoint = self.dsp.output;
        let mut before = self.dsp.clone();
        let mut emitted = Vec::new();
        let data = self.frames.make_contiguous();
        before.render_source(cut.whole, self.start, data, self.source_ended, &mut |v| {
            emitted.push(v)
        })?;
        if boundary > before.output && boundary > offset {
            let mut through = before.clone();
            through.render_source(
                cut.whole + 1,
                self.start,
                data,
                self.source_ended,
                &mut |v| emitted.push(v),
            )?;
        }
        let mut accepted_source = start;
        if boundary > offset {
            let part = emitted
                .get(offset - checkpoint..boundary - checkpoint)
                .ok_or("old fractional prefix not rendered")?;
            let buffer = packet(part, offset, anchor, &seg, time)?;
            send(self.sample_at(start)?, start, source, &seg, &buffer)?;
            accepted_source = source;
        }
        self.dsp = before;
        self.partial = Some(PartialInput {
            source: accepted_source,
            output: boundary,
        });
        self.discard_consumed();
        Ok(true)
    }
    /// Submit at most the available terminal slots. Successfully sent packets
    /// stay committed when the caller resumes the same exact source endpoint.
    pub fn send_current_limited(
        &mut self,
        until: u64,
        max_packets: usize,
        mut send: impl FnMut(&gst::Sample, u64, u64, &Segment, &gst::Buffer) -> Result<()>,
    ) -> Result<bool> {
        let (_, _, origin, _) = self.origin.ok_or("missing original mixed input")?;
        let (anchor_frames, anchor_run) = self.anchor.ok_or("no accepted audio clock")?;
        let seg = self
            .segment
            .clone()
            .ok_or("missing accepted terminal segment")?;
        let end = frames(
            until
                .checked_sub(origin)
                .ok_or("requested source time precedes origin")?,
        )?;
        if end < self.dsp.next || end > self.start + self.frames.len() {
            return Err("source time outside available mixed input".into());
        }
        let per_packet = ((960. * seg.applied_rate()).round() as usize).max(1);
        let mut remaining = max_packets;
        while self.dsp.next < end && remaining > 0 {
            let mut staged = self.dsp.clone();
            let finish = end.min(staged.next + per_packet);
            let checkpoint = staged.output;
            let offset = self.accepted_output();
            let mut samples = Vec::new();
            staged.render_source(
                finish,
                self.start,
                self.frames.make_contiguous(),
                self.source_ended,
                &mut |f| samples.push(f),
            )?;
            let running = anchor_run
                .checked_add(sink_ns(
                    offset
                        .checked_sub(anchor_frames)
                        .ok_or("packet before sink origin")?,
                ))
                .ok_or("PCM time overflow")?;
            let remaining_samples = samples
                .get(offset - checkpoint..)
                .ok_or("old prefix exceeds actual resumed PCM")?;
            // At e.g. 2x, adjacent source samples may map to exactly the
            // same sink offset. Do not send a zero-length packet or consume
            // its source proof. The next nonempty interval uses that proof.
            if remaining_samples.is_empty() && staged.output == offset && finish == end {
                return Ok(true);
            }
            let b = packet(remaining_samples, offset, anchor_frames, &seg, running)?;
            // The input index determines which original sample was consumed.
            // Inverting an already rounded output PTS can point into the previous sample.
            let source_start = self
                .scheduled_source()
                .ok_or("scheduled source start overflow")?;
            let source_end = origin
                .checked_add(ns(finish))
                .ok_or("scheduled source end overflow")?;
            let original = if self.partial.is_some() {
                self.sample_at(source_start)?
            } else {
                &self
                    .spans
                    .iter()
                    .find(|s| s.start <= self.dsp.next && self.dsp.next < s.end)
                    .ok_or("first original sample for the output span is missing")?
                    .sample
            };
            send(original, source_start, source_end, &seg, &b)?;
            self.dsp = staged;
            self.partial = None;
            self.discard_consumed();
            remaining -= 1;
        }
        Ok(self.dsp.next == end)
    }

    pub fn accept(&mut self, r: Reservation) -> Result<()> {
        if self.dsp.next != r.parent
            || self.accepted_output() != r.parent_output
            || self.scheduled_source() != Some(r.parent_source)
            || self.origin.map(|o| (o.0, o.1))
                != Some((r.packet.source_key, r.packet.source_sequence))
        {
            return Err("superseded audio reservation".into());
        }
        self.segment = Some(r.packet.segment);
        self.partial = None;
        self.anchor = Some(r.anchor);
        self.dsp = r.state;
        self.discard_consumed();
        Ok(())
    }
    fn discard_consumed(&mut self) {
        // The processor retains its own analysis history. Keep the spanning
        // native buffer until later reservations have passed its final frame.
        let first_grant = self
            .partial
            .and_then(|p| SamplePoint::new(self.origin?.2, p.source).ok())
            .map_or(self.dsp.next, |p| self.dsp.next.min(p.whole));
        while self.spans.front().is_some_and(|s| s.end <= first_grant) {
            let span = self.spans.pop_front().unwrap();
            self.frames.drain(..span.end - self.start);
            self.start = span.end;
        }
    }
}

fn packet(
    data: &[Frame],
    offset: usize,
    first: usize,
    segment: &Segment,
    run: u64,
) -> Result<gst::Buffer> {
    if data.is_empty() || data.len() > 48_000 {
        return Err("empty or oversized sink interval".into());
    }
    let mut pcm = Vec::with_capacity(data.len() * 8);
    for frame in data {
        for value in frame {
            if !value.is_finite() {
                return Err("nonfinite retimed audio".into());
            }
            pcm.extend_from_slice(&value.clamp(-1., 1.).to_le_bytes());
        }
    }
    let mut b = gst::Buffer::from_mut_slice(pcm);
    let m = b.get_mut().unwrap();
    m.set_pts(
        segment
            .position_from_running_time(ct(run))
            .ok_or("unrepresentable audio running time")?,
    );
    let index = offset
        .checked_sub(first)
        .ok_or("packet before sink origin")?;
    m.set_duration(ct(sink_ns(index + data.len()) - sink_ns(index)));
    m.set_offset(offset as u64);
    m.set_offset_end((offset + data.len()) as u64);
    Ok(b)
}
