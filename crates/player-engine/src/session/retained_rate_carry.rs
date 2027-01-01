//! Explicit opt-in video output for one ordinary FeasibilitySession. All media remains on its native pipeline.

use crate::{
    contracts::DeliveryKey,
    native_epoch::{NativeSampleStamp, sample_stamp},
    session::FeasibilitySession,
};
use gstreamer::{self as gst, glib::translate::IntoGlib, prelude::*};
use gstreamer_app::AppSink;
use std::{collections::VecDeque, time::Duration};
mod cadence;
pub(super) mod clock;
mod envelope;
pub mod joint;

mod user;
mod wake;
pub use joint::{JointId, JointOutcome, ReservedPcm};
pub use wake::NativeWake;

pub(super) fn claim_target(sink: &gst::Element) -> Result<Option<gst::Element>> {
    user::claim_target(sink)
}

pub type Segment = gst::FormattedSegment<gst::ClockTime>;
type Result<T> = std::result::Result<T, String>;
fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn ct(time: u64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(time)
}

#[derive(Clone)]
pub struct Held {
    pub sample: gst::Sample,
    pub stamp: NativeSampleStamp,
    pub sequence: gst::Seqnum,
    pub raw: u64,
    pub source: u64,
    pub running: u64,
    pub duration: u64,
}
impl Held {
    /// A picture can last past the start of the next one: by the rounding of the file's times, or
    /// far more with a changing picture rate. The decoder cuts both to the place of a jump in
    /// between, and both must reach the output in this order.
    pub(super) fn cut_to_the_same_start(&self, next: &Held) -> bool {
        self.stamp == next.stamp
            && self.sequence == next.sequence
            && self.raw == next.raw
            && (next.sample.segment())
                .and_then(|s| s.downcast_ref::<gst::ClockTime>())
                .is_some_and(|s| s.start() == Some(ct(next.raw)))
            && (self.sample.buffer().zip(next.sample.buffer()))
                .is_some_and(|(a, b)| !std::ptr::eq(a, b))
    }
}
pub struct CapturedAnchor {
    clock: gst::Clock,
    base: gst::ClockTime,
    key: DeliveryKey,
    seq: u32,
    rate: f64,
    source: u64,
    run: u64,
}
pub struct ProposedCut {
    request: u64,
    serial: u64,
    input: gst::Buffer,
    pub key: DeliveryKey,
    pub current_key: DeliveryKey,
    pub source_sequence: u32,
    pub audio_source_sequence: u32,
    input_rate: f64,
    pub raw: u64,
    pub source: u64,
    pub running: u64,
    pub ratio: f64,
    pub sampled_at: u64,
    pub(crate) held_interval: bool,
}
struct Request {
    id: u64,
    began: u64,
    from: f64,
    target: f64,
    had_interior: bool,
    duration_ns: u64,
}

pub struct RetainedOutput {
    bin: gst::Bin,
    input: AppSink,
    pub displayed: AppSink,
    injection: gst::Pad,
    frames: VecDeque<Held>,
    // At most one already-decoded native sample can exceed the speculative queue.
    // It stays ordered for original presentation; no second pull can overwrite it.
    deferred: Option<Held>,
    submitted_origin: Option<Held>,
    last_picture: Option<Held>,
    last_displayed_buffer: Option<gst::Buffer>,
    shown: std::time::Instant,
    bytes: usize,
    serial: u64,
    last_id: u64,
    active: Option<Request>,
    submitted: Option<(gst::Buffer, NativeSampleStamp, u64, u64)>,
    sent: Option<(Segment, gst::Seqnum)>,
    failed: bool,
    joint: joint::State,
    user: Option<user::UserDisplay>,
    rebind_serial: Option<u64>,
    // Once per protected original source, including across selection rebuilds.
    frame_grid: std::cell::OnceCell<Option<(u64, u64)>>,
    wake: NativeWake,
    _completion: wake::CompletionWatch,
}
/// Records identity only. No old graph, terminal, samples or callbacks are kept
/// alive by the token while the native owner replaces its graph.
pub struct Rebind {
    old: gst::glib::WeakRef<gst::Pipeline>,
    key: DeliveryKey,
    serial: u64,
    // Native select_audio snapshots its position after the outer service has
    // prepared for replacement, and retires the old cursor at next_transition.
    // This value deliberately has no GStreamer members.
    _cursor_owner: std::sync::Arc<()>,
    accepted: Option<DeliveryKey>,
}
impl Rebind {
    /// The graph of the accepted successor never came. Any later one may take its place.
    pub(crate) fn for_a_later_graph(mut self) -> Self {
        self.accepted = None;
        self
    }
}
impl RetainedOutput {
    fn rgba_caps() -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .build()
    }
    // Unsupported sink properties allow discrete controls before any graph
    // is touched. A failed wrapper or registration must fail the open.
    pub fn for_user_sink(sink: &gst::Element) -> Result<Option<Self>> {
        let Ok(sink) = sink.clone().downcast::<AppSink>() else {
            return Ok(None);
        };
        if sink.parent().is_some()
            || sink.current_state() != gst::State::Null
            || !sink.property::<bool>("enable-last-sample")
            || !sink.property::<bool>("sync")
        {
            return Ok(None);
        }
        // The sink's own order says what it would rather have.
        let known = gst::Caps::builder("video/x-raw")
            .field("format", gst::List::new(["RGBA", "NV12"]))
            .build();
        let accepted = sink.caps().map_or_else(Self::rgba_caps, |caps| {
            caps.intersect_with_mode(&known, gst::CapsIntersectMode::First)
        });
        if accepted.is_empty() {
            return Ok(None);
        }
        let output = Self::build(Some(sink), accepted)?;
        user::register_output(output.bin.upcast_ref(), output.displayed.upcast_ref())?;
        Ok(Some(output))
    }
    pub fn input_element(&self) -> gst::Element {
        self.bin.clone().upcast()
    }
    pub fn native_wake(&self) -> NativeWake {
        self.wake.clone()
    }
    fn build(sink: Option<AppSink>, caps: gst::Caps) -> Result<Self> {
        let bin = if sink.is_some() {
            gst::glib::Object::new::<user::PublicVideoBin>().upcast()
        } else {
            gst::Bin::new()
        };
        let input = AppSink::builder()
            .caps(&caps)
            .sync(false)
            .max_buffers(1)
            .enable_last_sample(false)
            .wait_on_eos(false)
            .build();
        let entry = gst::ElementFactory::make("identity")
            .property("silent", true)
            .build()
            .map_err(error)?;
        let queue = gst::ElementFactory::make("queue")
            .property("max-size-buffers", 1u32)
            .property("max-size-time", 250_000_000u64)
            .property("max-size-bytes", 16u32 * 1024 * 1024)
            .build()
            .map_err(error)?;
        let external = sink.is_some();
        let displayed = sink.unwrap_or_else(|| {
            AppSink::builder()
                .sync(true)
                .async_(false)
                .max_buffers(1)
                .wait_on_eos(false)
                .build()
        });
        if !external {
            displayed.set_property("processing-deadline", 0u64);
        }
        bin.add_many([input.upcast_ref(), &entry, &queue, displayed.upcast_ref()])
            .map_err(error)?;
        gst::Element::link_many([&entry, &queue, displayed.upcast_ref()]).map_err(error)?;
        let ghost = gst::GhostPad::builder_with_target(
            &input.static_pad("sink").ok_or("missing intake pad")?,
        )
        .map_err(error)?
        .name("sink")
        .build();
        bin.add_pad(&ghost).map_err(error)?;
        let injection = entry.static_pad("src").ok_or("missing dispatch pad")?;
        let wake = NativeWake::default();
        let user = if external {
            Some(user::UserDisplay::install(&input, &injection, &wake)?)
        } else {
            let (data, eos) = (wake.clone(), wake.clone());
            input.set_callbacks(
                gstreamer_app::AppSinkCallbacks::builder()
                    .new_sample(move |_| {
                        data.ready();
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .eos(move |_| eos.ready())
                    .build(),
            );
            None
        };
        let completion = wake.watch_sink(&queue, &displayed);
        Ok(Self {
            bin,
            input,
            displayed,
            injection,
            frames: VecDeque::with_capacity(8),
            deferred: None,
            submitted_origin: None,
            last_picture: None,
            last_displayed_buffer: None,
            shown: std::time::Instant::now(),
            bytes: 0,
            serial: 0,
            last_id: 0,
            active: None,
            submitted: None,
            sent: None,
            failed: false,
            joint: joint::State::default(),
            user,
            rebind_serial: None,
            frame_grid: std::cell::OnceCell::new(),
            wake,
            _completion: completion,
        })
    }
    pub fn graph(&self) -> Result<gst::Pipeline> {
        self.bin
            .parent()
            .ok_or("native video output unparented")?
            .downcast()
            .map_err(|_| "native graph missing".into())
    }

    pub fn try_receive(&mut self, native: &FeasibilitySession) -> Result<bool> {
        if !self.failed && (self.joint.busy() || self.frames.len() >= 8 || self.deferred.is_some())
        {
            return Ok(false);
        }
        self.receive_for(native, ct(0), true)
    }
    fn receive_for(
        &mut self,
        native: &FeasibilitySession,
        timeout: gst::ClockTime,
        ordered: bool,
    ) -> Result<bool> {
        if self.failed || self.joint.busy() || self.frames.len() >= 8 || self.deferred.is_some() {
            return Err("retained video owner unavailable or full".into());
        }
        let Some(sample) = self.input.try_pull_sample(timeout) else {
            return Ok(false);
        };
        let stamp = sample_stamp(&sample).ok_or("native epoch missing")?;
        let current = native.snapshot().map_err(error)?.key;
        let e = self
            .input
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
            .ok_or("no current native input segment")?;
        let sequence = e.seqnum();
        let s = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("native source time domain")?;
        if !self.joint.raw_is_current(stamp, current)
            || stamp.segment_seqnum != sequence.into_glib()
            || e.segment().downcast_ref::<gst::ClockTime>() != Some(s)
        {
            return Err("source changed across native pull".into());
        }
        let b = sample.buffer().ok_or("missing video buffer")?;
        let raw = b.pts().ok_or("missing source raw PTS")?;
        let source = s
            .to_stream_time(raw)
            .ok_or("missing source time")?
            .nseconds();
        let running = s
            .to_running_time(raw)
            .ok_or("missing running time")?
            .nseconds();
        // A decoder may provide a genuine timed picture without an explicit
        // duration. It can still be presented; no interior hold is inferred.
        let duration = b.duration().map_or(0, |t| t.nseconds());
        let bytes = self.bytes.checked_add(b.size()).ok_or("byte overflow")?;
        let end = source.checked_add(duration).ok_or("time overflow")?;
        let exceeds = !self.frames.is_empty() && bytes > 16 * 1024 * 1024
            || self
                .frames
                .front()
                .is_some_and(|p| end.saturating_sub(p.source) > 250_000_000);
        let held = Held {
            sample,
            stamp,
            sequence,
            raw: raw.nseconds(),
            source,
            running,
            duration,
        };
        // Only the steps of a speed change need this. Otherwise each picture is simply shown.
        if let Some(previous) = self.frames.back()
            && ordered
        {
            let increasing =
                previous.stamp == stamp && previous.source < source && previous.raw < held.raw;
            if !increasing && !previous.cut_to_the_same_start(&held) {
                return Err("bounded receipt or time order failed".into());
            }
        }
        if exceeds {
            self.deferred = Some(held);
        } else {
            self.bytes = bytes;
            self.frames.push_back(held);
        }
        Ok(true)
    }
    // After an accurate seek, Matroska's rounded previous PTS plus its nominal
    // duration may extend a fraction of one container tick past the new start.
    // The decoder can publish that genuine clipped picture and its successor
    // at the same timestamp. The seek may land behind the successor's own start,
    // which is then cut as well. No speed change can start at such a remainder.
    fn clipped_start(&self, frame: &Held) -> bool {
        let Some((tick, nominal)) = self.frame_grid.get().copied().flatten() else {
            return false;
        };
        if frame.duration == 0 || frame.duration >= tick || frame.duration >= nominal {
            return false;
        }
        let Some(buffer) = frame.sample.buffer() else {
            return false;
        };
        let flags = buffer.flags();
        let invalid =
            gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY;
        if !flags.contains(gst::BufferFlags::DISCONT) || flags.intersects(invalid) {
            return false;
        }
        let Some(segment) = frame
            .sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
        else {
            return false;
        };
        let rate = frame
            .sample
            .caps()
            .and_then(|c| c.structure(0))
            .and_then(|s| s.get::<gst::Fraction>("framerate").ok());
        let Some(original_start) = frame.raw.checked_sub(nominal - frame.duration) else {
            return false;
        };
        segment.rate() > 0.0
            && segment.applied_rate() == 1.0
            && segment.start() == Some(ct(frame.raw))
            && segment.time() == Some(ct(frame.source))
            && segment.base() == Some(ct(frame.running))
            && rate.is_some_and(|r| {
                cadence::consecutive(
                    (tick, nominal),
                    (r.numer(), r.denom()),
                    original_start,
                    nominal,
                    frame.raw - frame.raw % tick,
                    nominal,
                )
            })
    }
    pub fn held(&self) -> usize {
        self.frames.len() + usize::from(self.deferred.is_some())
    }
    pub fn front(&self) -> Result<&Held> {
        self.frames
            .front()
            .or(self.deferred.as_ref())
            .ok_or_else(|| "no queued native video".into())
    }
    pub(crate) fn front_rate_span(&self) -> Result<u64> {
        let head = self.front()?;
        let Some(next) = self.frames.iter().chain(self.deferred.iter()).nth(1) else {
            return Ok(head.duration);
        };
        let span = next.source.checked_sub(head.source);
        let invalid =
            gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY;
        if next.stamp == head.stamp
            && next.sequence == head.sequence
            && head.sample.segment() == next.sample.segment()
            && head.sample.caps() == next.sample.caps()
            && [head, next].iter().all(|f| {
                f.sample
                    .buffer()
                    .is_some_and(|b| !b.flags().intersects(invalid))
            })
            && let Some(span) = span
            && next.raw.checked_sub(head.raw) == Some(span)
            && span >= 20_834
            && span < head.duration
        {
            return Ok(span);
        }
        Ok(head.duration)
    }
    pub fn deferred(&self) -> bool {
        self.deferred.is_some()
    }
    fn retire_head(&mut self) -> Result<Held> {
        if let Some(held) = self.frames.pop_front() {
            self.bytes -= held.sample.buffer().unwrap().size();
            // A large picture has room as soon as it is the only one.
            if self.frames.is_empty()
                && let Some(next) = self.deferred.take()
            {
                self.bytes += next.sample.buffer().unwrap().size();
                self.frames.push_back(next);
            }
            Ok(held)
        } else {
            self.deferred
                .take()
                .ok_or_else(|| "lost retained sample".into())
        }
    }

    /// Anchor the original unprocessed mix from the real pre-tempo tap on this
    /// source's graph. No PCM is copied for this timing check.
    pub fn dry_anchor(
        &self,
        native: &FeasibilitySession,
        pad: &gst::Pad,
        sample: &gst::Sample,
    ) -> Result<CapturedAnchor> {
        let graph = self.graph()?;
        let stamp = sample_stamp(sample).ok_or("unmarked original dry sample")?;
        let sticky = pad
            .sticky_event::<gst::event::Segment>(0)
            .ok_or("no dry-source segment")?;
        let segment = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("dry source time segment")?;
        let b = sample.buffer().ok_or("no dry source buffer")?;
        let pts = b.pts().ok_or("no dry source timestamp")?;
        if native.timing_key() != stamp.key
            || !pad.has_as_ancestor(&graph)
            || !sample.caps().is_some_and(joint::pcm)
            || sticky.seqnum().into_glib() != stamp.segment_seqnum
            || sticky.segment().downcast_ref::<gst::ClockTime>() != Some(segment)
            || segment.applied_rate() != 1.
            || !(0.1..=2.).contains(&segment.rate())
        {
            return Err("dry source identity differs from actual native graph".into());
        }
        joint::size(b)?;
        Ok(CapturedAnchor {
            clock: graph.clock().ok_or("no original clock")?,
            base: graph.base_time().ok_or("no original base")?,
            key: stamp.key,
            seq: stamp.segment_seqnum,
            rate: segment.rate(),
            source: segment
                .to_stream_time(pts)
                .ok_or("no original source time")?
                .nseconds(),
            run: segment
                .to_running_time(pts)
                .ok_or("no original running time")?
                .nseconds(),
        })
    }
    fn current(&self, native: &FeasibilitySession, anchor: &CapturedAnchor) -> Result<u64> {
        let graph = self.graph()?;
        if native.snapshot().map_err(error)?.key != anchor.key
            || graph.clock().as_ref() != Some(&anchor.clock)
            || graph.base_time() != Some(anchor.base)
        {
            return Err("native source/clock changed".into());
        }
        graph
            .current_running_time()
            .map(|v| v.nseconds())
            .ok_or_else(|| "clock stopped".into())
    }

    pub fn request_with_duration(
        &mut self,
        native: &FeasibilitySession,
        anchor: &CapturedAnchor,
        id: u64,
        target: f64,
        duration: Duration,
    ) -> Result<()> {
        if !(Duration::from_millis(120)..=Duration::from_secs(1)).contains(&duration) {
            return Err("rate ramp duration must be between 120 ms and 1000 ms".into());
        }
        if self.joint.busy() || id <= self.last_id || !(0.1..=2.).contains(&target) {
            return Err("old/unsupported rate request".into());
        }
        let began = self.current(native, anchor)?;
        self.active = Some(Request {
            id,
            began,
            from: anchor.rate,
            target,
            had_interior: false,
            duration_ns: duration.as_nanos() as u64,
        });
        self.last_id = id;
        Ok(())
    }
    pub fn prepare(
        &self,
        native: &FeasibilitySession,
        anchor: &CapturedAnchor,
    ) -> Result<ProposedCut> {
        self.prepare_at(native, anchor, None)
    }
    /// A known held picture is separate from the next new terminal presentation.
    /// The caller supplies a real upcoming dry media time. begin_joint verifies
    /// its coverage and corresponding wet sample independently, before mutation.
    pub fn prepare_held_at(
        &self,
        native: &FeasibilitySession,
        anchor: &CapturedAnchor,
        source_ns: u64,
    ) -> Result<ProposedCut> {
        self.prepare_at(native, anchor, Some(source_ns))
    }
    fn prepare_at(
        &self,
        native: &FeasibilitySession,
        anchor: &CapturedAnchor,
        held_at: Option<u64>,
    ) -> Result<ProposedCut> {
        if self.joint.busy() {
            return Err("previous native admission is pending".into());
        }
        let now = self.current(native, anchor)?;
        let r = self.active.as_ref().ok_or("no rate request")?;
        let (f, raw, source, running) = if let Some(source) = held_at {
            let (f, raw) = self.held_source(native, source)?;
            (f, raw, source, self.match_time(f, anchor, raw, source)?)
        } else {
            let f = self.front()?;
            if f.duration == 0 || self.clipped_start(f) {
                return Err("new speed cut requires a known native picture interval".into());
            }
            (f, f.raw, f.source, self.match_origin(f, anchor)?)
        };
        let ratio = envelope::at_cut(
            r.from,
            r.target,
            r.began,
            now,
            running,
            r.had_interior,
            r.duration_ns,
        ).map_err(|error| if error=="no earlier accepted interior on this request" {
            format!("{error} (from={}, target={}, proposal held={}, graph tick={}us, future cut={}us, envelope={}us)",
                r.from,r.target,held_at.is_some(),now.saturating_sub(r.began)/1000,running.saturating_sub(r.began)/1000,r.duration_ns/1000)
        }else{error.to_string()})?;
        Ok(ProposedCut {
            request: r.id,
            serial: self.serial,
            input: f.sample.buffer_owned().unwrap(),
            key: f.stamp.key,
            input_rate: f
                .sample
                .segment()
                .and_then(|s| s.downcast_ref::<gst::ClockTime>())
                .map(|s| s.rate() * s.applied_rate())
                .ok_or("no original native picture segment")?,
            current_key: anchor.key,
            source_sequence: f.stamp.segment_seqnum,
            audio_source_sequence: self
                .joint
                .active
                .as_ref()
                .map_or(anchor.seq, |a| a.audio_origin_sequence),
            raw,
            source,
            running,
            ratio,
            sampled_at: now,
            held_interval: held_at.is_some(),
        })
    }
    fn held_source(&self, native: &FeasibilitySession, at: u64) -> Result<(&Held, u64)> {
        let last = self
            .last_picture
            .as_ref()
            .ok_or("no previously acknowledged picture")?;
        let next = self.front()?;
        if self.clipped_start(last) {
            return Err("a seek-clipped preroll cannot authorize a held-picture cut".into());
        }
        let raw_end = last
            .raw
            .checked_add(last.duration)
            .ok_or("held picture end overflow")?;
        let segment = last
            .sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("held source segment missing")?;
        let end = segment
            .to_stream_time(ct(raw_end))
            .ok_or("no mapped held-picture end")?
            .nseconds();
        let raw = segment
            .position_from_stream_time(ct(at))
            .ok_or("no held source position")?
            .nseconds();
        let bad =
            gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY;
        // MP4 rounds the start and the length of a picture on their own, to 1 ns each.
        let adjacent = (next.raw.abs_diff(raw_end) <= 1 && next.source.abs_diff(end) <= 1)
            || self
                .frame_grid
                .get()
                .copied()
                .flatten()
                .is_some_and(|grid| {
                    let rate = last
                        .sample
                        .caps()
                        .and_then(|c| c.structure(0))
                        .and_then(|s| s.get::<gst::Fraction>("framerate").ok());
                    rate.is_some_and(|r| {
                        cadence::consecutive(
                            grid,
                            (r.numer(), r.denom()),
                            last.raw,
                            last.duration,
                            next.raw,
                            next.duration,
                        )
                    }) && segment.to_stream_time(ct(next.raw)) == Some(ct(next.source))
                });
        // Only a native display interval actually bounded by its next distinct
        // picture is transferable. A timestamp gap, flush or missing decode is not.
        if self.submitted.is_some()
            || !self.terminal_still_holds_last()
            || !self.joint.raw_is_current(last.stamp, native.timing_key())
            || last.stamp != next.stamp
            || next.sample.segment() != last.sample.segment()
            || last.sample.caps() != next.sample.caps()
            || !adjacent
            || last.sample.buffer().unwrap().flags().intersects(bad)
            || next
                .sample
                .buffer()
                .unwrap()
                .flags()
                .intersects(bad | gst::BufferFlags::DISCONT)
            || !cadence::inside_both(at, last.source, end, next.source)
            || !cadence::inside_both(raw, last.raw, raw_end, next.raw)
        {
            return Err("source timing does not prove a current held picture at this cut".into());
        }
        Ok((last, raw))
    }
    fn terminal_still_holds_last(&self) -> bool {
        self.displayed
            .property::<Option<gst::Sample>>("last-sample")
            .and_then(|s| s.buffer_owned())
            .zip(self.last_displayed_buffer.as_ref())
            .is_some_and(|(seen, prior)| std::ptr::eq(seen.as_ref(), prior.as_ref()))
    }
    /// Skips pictures that are too late, as long as the one after them is due as well. So a
    /// picture that lasts longer and the last one are always shown. The first one after a jump
    /// is, too, because a speed change starts from a picture that was shown. A picture that
    /// stays for half a second is worse than a late one, so then a late one is shown.
    ///
    /// `sent` is where the sound sent so far ends, given when a step of a speed change is overdue.
    /// No step can start before that place or at a late picture. So both are skipped as soon as the
    /// next one is at most 20 ms away, but none once a picture has stayed for 100 ms.
    pub(crate) fn skip_late(
        &mut self,
        native: &FeasibilitySession,
        anchor: Option<&CapturedAnchor>,
        sent: Option<u64>,
    ) -> Result<()> {
        let due =
            |output: &Self, f: &Held| anchor.map_or(Ok(f.running), |a| output.match_origin(f, a));
        // A step has to start at a picture that is still to come, so there late ones only delay it.
        let late = match self.active {
            Some(_) => 0,
            None => crate::session::MAX_LATE.as_nanos() as u64,
        };
        let (room, still) = match sent {
            Some(_) => (20_000_000, 100),
            None => (0, 500),
        };
        while self.last_picture.is_some() && self.shown.elapsed() < Duration::from_millis(still) {
            let now = self
                .graph()?
                .current_running_time()
                .map_or(0, |n| n.nseconds());
            let front = self.front()?;
            let overdue = now.saturating_sub(due(self, front)?);
            if self.active.is_none() && overdue > late {
                self.tell_decoder(front, overdue, anchor);
            }
            if overdue <= late && sent.is_none_or(|sent| front.source >= sent) {
                break;
            }
            if self.held() < 2 && !self.joint.busy() {
                self.receive_for(native, ct(0), self.active.is_some())?;
            }
            let next = self.frames.iter().chain(self.deferred.iter()).nth(1);
            if !next.is_some_and(|f| due(self, f).is_ok_and(|next| next <= now + room)) {
                break;
            }
            self.retire_head()?;
        }
        Ok(())
    }
    /// Skipping here comes after decoding. When decoding is the slow part, only the decoder can
    /// catch up, by leaving pictures out. An ordinary output tells it by itself.
    fn tell_decoder(&self, picture: &Held, late_ns: u64, anchor: Option<&CapturedAnchor>) {
        let segment = picture.sample.segment().map_or(1., |s| s.rate());
        // After a smooth speed change the decoder still counts at the speed it was started with.
        let scale = anchor.map_or(1., |a| a.rate / segment);
        if let Some(pad) = self.input.static_pad("sink") {
            pad.push_event(gst::event::Qos::new(
                gst::QOSType::Underflow,
                1.,
                (late_ns as f64 * scale) as i64,
                ct(picture.running),
            ));
        }
    }
    pub(crate) fn next_picture_running(&self, anchor: &CapturedAnchor) -> Result<u64> {
        self.match_origin(self.front()?, anchor)
    }
    pub(crate) fn first_tick_ready(&self, running_ns: u64, elapsed: Duration) -> Result<bool> {
        let request = self.active.as_ref().ok_or("no rate request")?;
        Ok(envelope::first_tick_ready(
            request.began,
            running_ns,
            elapsed,
        ))
    }
    pub(crate) fn first_interior_deadline(&self) -> Option<u64> {
        let request = self.active.as_ref()?;
        if request.had_interior || request.from == request.target {
            return None;
        }
        request.began.checked_add(request.duration_ns)
    }
    pub(crate) fn ramp_deadline(&self) -> Option<u64> {
        let request = self.active.as_ref()?;
        request.began.checked_add(request.duration_ns)
    }
    fn match_origin(&self, f: &Held, a: &CapturedAnchor) -> Result<u64> {
        self.match_time(f, a, f.raw, f.source)
    }
    fn match_time(&self, f: &Held, a: &CapturedAnchor, raw_ns: u64, source: u64) -> Result<u64> {
        let raw = f
            .sample
            .segment()
            .and_then(|v| v.downcast_ref::<gst::ClockTime>())
            .ok_or("missing frame segment")?;
        let (expected, seq, s) = self
            .joint
            .active
            .as_ref()
            .map_or((f.stamp.key, f.stamp.segment_seqnum, raw), |v| {
                (v.key, v.seq.into_glib(), &v.video_segment)
            });
        // Initial play has independent demuxer-authored audio and video segments.
        // After a seek or any terminal successor, the coordinated sequence is mandatory.
        let initial = self.joint.active.is_none() && a.key.transition.0 == 0;
        if expected != a.key || (!initial && seq != a.seq) || s.rate() * s.applied_rate() != a.rate
        {
            return Err("audio/video native origin mismatch".into());
        }
        let delta = i128::from(source) - i128::from(a.source);
        let predicted = i128::from(a.run) + (delta as f64 / a.rate).round() as i128;
        let running = s
            .to_running_time(ct(raw_ns))
            .ok_or("no authoritative output placement")?
            .nseconds();
        let tolerance = if self.joint.active.is_some() {
            20_834
        } else {
            1
        };
        if predicted.abs_diff(i128::from(running)) > tolerance {
            return Err("audio/video running cut differs".into());
        }
        Ok(running)
    }

    pub fn cancel(&mut self, id: u64) -> bool {
        if !self.joint.busy() && self.active.as_ref().is_some_and(|r| r.id == id) {
            self.active = None;
            true
        } else {
            false
        }
    }
    // This first integrated route can safely forward authentic source-segment pictures.
    // A changed audio segment must be jointly reserved before a new rate can be published.
    pub fn submit_original(
        &mut self,
        native: &FeasibilitySession,
        anchor: &CapturedAnchor,
    ) -> Result<()> {
        self.current(native, anchor)?;
        self.match_origin(self.front()?, anchor)?;
        self.dispatch_original(native)
    }
    /// A real video-only session needs no PCM witness. Source and terminal
    /// ownership still bind to the ordinary native video graph and its segment.
    pub fn submit_video_only(&mut self, native: &FeasibilitySession) -> Result<()> {
        self.require_video_only(native)?;
        self.dispatch_original(native)
    }
    /// The pictures just pass through: no audio is enabled, or its device does not fit and
    /// the graph has no port for smooth changes.
    pub(crate) fn require_video_only(&self, native: &FeasibilitySession) -> Result<()> {
        let graph = native.graph().map_err(error)?;
        if graph.retained_pcm.is_some() || graph.pipeline != self.graph()? {
            return Err("native source is not video-only on this output".into());
        }
        self.read_frame_grid(native);
        native.check_owner().map_err(error)
    }
    pub(super) fn read_frame_grid(&self, native: &FeasibilitySession) {
        self.frame_grid.get_or_init(|| {
            native
                ._source_guard
                .as_ref()
                .and_then(|source| source.retained_video_cadence())
        });
    }
    pub(crate) fn dispatch_original(&mut self, native: &FeasibilitySession) -> Result<()> {
        if self.joint.active.is_some() {
            return Err("use current authorized successor segment".into());
        }
        if self.failed || self.joint.busy() || self.submitted.is_some() {
            return Err("native placement unavailable".into());
        }
        let f = self.front()?;
        let inlet = self.input.static_pad("sink");
        let inlet = inlet.ok_or("missing original picture inlet")?;
        let sticky = (inlet.sticky_event::<gst::event::Segment>(0))
            .ok_or("missing actual current video source segment")?;
        if f.stamp.key != native.timing_key()
            || sticky.seqnum() != f.sequence
            || f.sample.segment() != Some(sticky.segment())
        {
            return Err("source picture or segment retired before forward".into());
        }
        let b = f.sample.buffer_owned().unwrap();
        let caps = f.sample.caps().ok_or("no video caps")?.to_owned();
        let seg = f
            .sample
            .segment()
            .unwrap()
            .downcast_ref::<gst::ClockTime>()
            .unwrap()
            .clone();
        let seq = f.sequence;
        let identity = (b.clone(), f.stamp, f.source, f.running);
        let serial = self
            .serial
            .checked_add(1)
            .ok_or("dispatch serial exhausted")?;
        let replay = self.user.as_ref().is_some_and(|u| u.take_replay(&b, seq));
        if replay {
            self.sent = Some((seg.clone(), seq));
        }
        if self.sent.is_none() {
            let start = format!("tibro-private-retained-{}", identity.1.key.session.0);
            if !self
                .injection
                .push_event(gst::event::StreamStart::new(&start))
            {
                self.failed = true;
                return Err("output sticky setup refused".into());
            }
        }
        // The size of the pictures can change in the middle of a film.
        if self.injection.current_caps().as_ref() != Some(&caps)
            && !self.injection.push_event(gst::event::Caps::new(&caps))
        {
            self.failed = true;
            return Err("output format refused".into());
        }
        if self.sent.as_ref() != Some(&(seg.clone(), seq)) {
            if !self
                .injection
                .push_event(gst::event::Segment::builder(&seg).seqnum(seq).build())
            {
                self.failed = true;
                return Err("native output refused source segment".into());
            }
            user::pass_tags(&inlet, &self.injection);
            self.sent = Some((seg, seq));
        }
        if !replay && let Err(e) = self.injection.push(b) {
            self.failed = true;
            return Err(error(e));
        }
        self.submitted_origin = Some(self.retire_head()?);
        self.submitted = Some(identity);
        self.serial = serial;
        Ok(())
    }

    // The user's application remains the only consumer of its sink callbacks.
    // Private capture sinks, which have no consumer installed, use their own queue.
    fn observe_sink(
        &self,
        stamp: NativeSampleStamp,
        pts: Option<gst::ClockTime>,
    ) -> Option<gst::Sample> {
        if self.user.is_some() {
            self.displayed
                .property::<Option<gst::Sample>>("last-sample")
                .filter(|s| {
                    sample_stamp(s) == Some(stamp) && s.buffer().and_then(|b| b.pts()) == pts
                })
        } else {
            self.displayed.try_pull_sample(ct(0))
        }
    }
    pub fn try_readback(&mut self) -> Result<Option<gst::Sample>> {
        let (original, stamp, source, running) =
            self.submitted.as_ref().ok_or("unexpected native picture")?;
        let Some(sample) = self.observe_sink(*stamp, original.pts()) else {
            return Ok(None);
        };
        let b = sample.buffer().ok_or("no output buffer")?;
        // Two pictures can start at the same time after a jump. The sink still shows the first,
        // which is confirmed already, while the second is on its way.
        if self.user.is_some()
            && self
                .last_displayed_buffer
                .as_ref()
                .is_some_and(|last| std::ptr::eq(last.as_ref(), b))
        {
            return Ok(None);
        }
        let e = self
            .displayed
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
            .ok_or("native output segment absent")?;
        let seg = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("actual output TIME segment")?;
        if sample_stamp(&sample) != Some(*stamp)
            || e.seqnum().into_glib() != stamp.segment_seqnum
            || b.pts() != original.pts()
            || b.duration() != original.duration()
            || seg.to_stream_time(b.pts().unwrap()) != Some(ct(*source))
            || seg.to_running_time(b.pts().unwrap()) != Some(ct(*running))
            || !same_payload(
                b,
                original,
                self.submitted_origin
                    .as_ref()
                    .is_some_and(|f| f.sample.caps() == sample.caps()),
            )?
        {
            return Err(format!(
                "actual native input/output origin, timing, or bytes differ: sent {:?}+{:?}, shown {:?}+{:?}, expected at {source} running {running}",
                original.pts(),
                original.duration(),
                b.pts(),
                b.duration()
            ));
        }
        self.submitted = None;
        self.last_picture = self.submitted_origin.take();
        self.last_displayed_buffer = sample.buffer_owned();
        self.shown = std::time::Instant::now();
        Ok(Some(sample))
    }
    pub fn has_submitted_frame(&self) -> bool {
        self.submitted.is_some()
    }
    pub fn try_readback_video_only(
        &mut self,
        native: &mut FeasibilitySession,
    ) -> Result<Option<gst::Sample>> {
        self.require_video_only(native)?;
        self.readback_by_clock(native)
    }
    /// Without sound, the position follows the picture output.
    pub(crate) fn readback_by_clock(
        &mut self,
        native: &mut FeasibilitySession,
    ) -> Result<Option<gst::Sample>> {
        let Some(sample) = self.try_readback()? else {
            return Ok(None);
        };
        let stamp = sample_stamp(&sample).ok_or("missing genuine video-only output stamp")?;
        let event = self
            .displayed
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
            .ok_or("missing video-only terminal segment")?;
        let seg = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or("missing video-only timing")?;
        if stamp.key != native.timing_key()
            || stamp.segment_seqnum != event.seqnum().into_glib()
            || event
                .segment()
                .downcast_ref::<gst::ClockTime>()
                .is_none_or(|expected| {
                    !presented_segment(
                        expected,
                        Some(seg),
                        sample.buffer().unwrap(),
                        self.user.is_some(),
                    )
                })
        {
            return Err("video-only output changed during observation".into());
        }
        // A paused seek can display the last picture before the requested media
        // position. Its preroll may also precede selection of a running clock.
        if native.state() != crate::session::PlaybackState::Playing {
            return Ok(Some(sample));
        }
        let graph = self.graph()?;
        let clock = graph
            .clock()
            .ok_or("playing video graph has no native clock")?;
        let base = graph.base_time().ok_or("missing video base")?;
        if self.displayed.clock().as_ref() != Some(&clock)
            || self.displayed.base_time() != Some(base)
        {
            return Err("video-only clock changed during observation".into());
        }
        let cursor = clock::TerminalCursor::new(
            stamp.key,
            &self.joint.owner,
            self.displayed.upcast_ref(),
            &clock,
            base,
            seg,
            event.seqnum(),
        );
        native.retained_cursor = Some(cursor);
        Ok(Some(sample))
    }
    pub(crate) fn has_picture(&self) -> bool {
        self.held() != 0 || self.submitted.is_some()
    }
    pub(crate) fn input_ended(&self) -> bool {
        self.input.is_eos()
    }
    pub fn forward_eos_if_drained(&self) -> Result<bool> {
        if self.held() != 0 || self.submitted.is_some() || self.joint.busy() || !self.input.is_eos()
        {
            return Ok(false);
        }
        let Some(event) = self.user.as_ref().and_then(|u| u.take_eos()) else {
            return Ok(false);
        };
        self.injection
            .push_event(event)
            .then_some(true)
            .ok_or_else(|| "video EOS refused".into())
    }
    /// The caller supplies the old actual key, then a successfully superseding
    /// transport command's owner. No older receipt can later publish to the user.
    pub fn reset_after_transport(
        &mut self,
        native: &mut FeasibilitySession,
        old: DeliveryKey,
    ) -> Result<()> {
        if native.timing_key().session != old.session
            || native.timing_key() == old
            || native.graph().map_err(error)?.pipeline != self.graph()?
            || self.rebind_serial.is_some()
        {
            return Err("reset requires a real newer generation on this source graph".into());
        }
        if let Some(id) = self.joint.pending_id() {
            self.retire_joint(native, id);
        }
        self.joint.reset_origin();
        self.clear_retained_source()?;
        self.failed = false;
        Ok(())
    }
    fn clear_retained_source(&mut self) -> Result<()> {
        self.frames.clear();
        self.bytes = 0;
        self.deferred = None;
        self.submitted = None;
        self.submitted_origin = None;
        self.last_picture = None;
        self.last_displayed_buffer = None;
        self.active = None;
        self.sent = None;
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or("dispatch serial exhausted")?;
        Ok(())
    }
    /// Call after validating that selection/prepared-source/recovery really
    /// requires replacement, before native teardown. A no-op uses the old graph.
    pub fn begin_graph_replacement(&mut self, native: &mut FeasibilitySession) -> Result<Rebind> {
        native.check_owner().map_err(error)?;
        let key = native.timing_key();
        self.release_for_replacement(native, key, None)
    }
    /// The prepared-source command has captured the playhead and its real
    /// next_transition has been accepted. Its previous graph must still own
    /// at least one genuine branch segment with the exact predecessor key.
    pub fn begin_graph_replacement_after_accept(
        &mut self,
        native: &mut FeasibilitySession,
        previous: DeliveryKey,
    ) -> Result<Rebind> {
        native.check_owner().map_err(error)?;
        let accepted = native.timing_key();
        if previous.session != accepted.session
            || previous.transition.0.checked_add(1) != Some(accepted.transition.0)
        {
            return Err("replacement requires the exact accepted native successor".into());
        }
        let graph = native
            .graph
            .as_ref()
            .ok_or("previous graph has already been released")?;
        if graph.pipeline != self.graph()?
            || !crate::audio::rate_transition::retained_graph_epoch_matches(
                graph,
                &[
                    self.displayed.upcast_ref(),
                    self.input.upcast_ref(),
                    &graph.output,
                ],
                previous,
            )
        {
            return Err("previous native graph no longer owns its genuine segment".into());
        }
        self.release_for_replacement(native, previous, Some(accepted))
    }
    fn release_for_replacement(
        &mut self,
        native: &mut FeasibilitySession,
        key: DeliveryKey,
        accepted: Option<DeliveryKey>,
    ) -> Result<Rebind> {
        let old = self.graph()?;
        if self.rebind_serial.is_some() || native.graph.as_ref().is_none_or(|g| g.pipeline != old) {
            return Err("graph replacement already underway or owner differs".into());
        }
        if let Some(id) = self.joint.pending_id() {
            self.retire_joint(native, id);
        }
        let cursor_owner = self.joint.owner.clone();
        self.joint = joint::State::default(); // releases the old sink observer and source lease
        self.clear_retained_source()?;
        if let Some(display) = &self.user {
            display.forget_old_ingress();
        }
        self.failed = true;
        self.rebind_serial = Some(self.serial);
        Ok(Rebind {
            old: old.downgrade(),
            key,
            serial: self.serial,
            _cursor_owner: cursor_owner,
            accepted,
        })
    }
    /// A premature check leaves the token reusable, e.g. while an external
    /// observer is still holding the old native graph.
    pub fn finish_graph_replacement(
        &mut self,
        native: &FeasibilitySession,
        token: &Rebind,
        audio: &gst::Element,
    ) -> Result<()> {
        self.verify_replacement(native, token)?;
        if native.request.enabled_audio.is_empty()
            || native.native_output().map_err(error)? != *audio
        {
            return Err("replacement has no matching genuine audio terminal".into());
        }
        self.attach_actual_terminals(native, audio, true)?;
        self.rebind_serial = None;
        Ok(())
    }
    pub fn finish_video_only_replacement(
        &mut self,
        native: &FeasibilitySession,
        token: &Rebind,
    ) -> Result<()> {
        self.verify_replacement(native, token)?;
        self.require_video_only(native)?;
        self.failed = false;
        self.rebind_serial = None;
        Ok(())
    }
    fn verify_replacement(&self, native: &FeasibilitySession, token: &Rebind) -> Result<()> {
        if self.rebind_serial != Some(token.serial)
            || token.old.upgrade().is_some()
            || native.timing_key().session != token.key.session
            || native.timing_key() == token.key
            || token
                .accepted
                .is_some_and(|accepted| accepted != native.timing_key())
            || native.graph().map_err(error)?.pipeline != self.graph()?
        {
            return Err(
                "previous graph is still held or replacement is not the native owner".into(),
            );
        }
        Ok(())
    }
}
fn same_payload(a: &gst::BufferRef, b: &gst::BufferRef, same_caps: bool) -> Result<bool> {
    if same_caps && std::ptr::eq(a, b) {
        return Ok(true);
    }
    if same_caps
        && a.n_memory() > 0
        && a.n_memory() == b.n_memory()
        && (0..a.n_memory()).all(|i| std::ptr::eq(a.peek_memory(i), b.peek_memory(i)))
    {
        let mut original = a
            .iter_meta::<gst::Meta>()
            .filter(|m| m.api().name() == "GstVideoMetaAPI");
        let mut terminal = b
            .iter_meta::<gst::Meta>()
            .filter(|m| m.api().name() == "GstVideoMetaAPI");
        loop {
            match (original.next(), terminal.next()) {
                (None, None) => return Ok(true),
                (Some(left), Some(right)) if joint::same_meta(&left, &right) => (),
                _ => break,
            }
        }
    }
    // Independent storage or nonidentical layout information retains the
    // original complete byte comparison. The primary user callback is unchanged.
    Ok(a.map_readable().map_err(error)?.as_slice() == b.map_readable().map_err(error)?.as_slice())
}

fn presented_segment(
    expected: &Segment,
    actual: Option<&Segment>,
    buffer: &gst::BufferRef,
    public_sink: bool,
) -> bool {
    let Some(actual) = actual else { return false };
    if actual == expected {
        return true;
    }
    let Some(pts) = buffer.pts().filter(|_| public_sink) else {
        return false;
    };
    let end = buffer
        .duration()
        .and_then(|duration| pts.checked_add(duration))
        .map(|end| expected.stop().map_or(end, |stop| stop.min(end)));
    if actual.position() != Some(pts) && !end.is_some_and(|end| actual.position() == Some(end)) {
        return false;
    }
    // GstBaseSink records the completed frame on its own last-sample segment.
    // Preserve every field of the genuine event used to map source/running time.
    let mut comparable = actual.clone();
    comparable.set_position(expected.position());
    comparable == *expected
}
