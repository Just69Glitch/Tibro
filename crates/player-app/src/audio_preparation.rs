//! Encoded audio preparation on the existing bounded background/cache owner.
mod collection;
mod manifest;

mod matroska_header;
mod output;
mod route;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;

pub(crate) use manifest::{manifest_job, manifest_key};
use player_cache::{CacheKey, Category, OperationKey};
use player_core::jobs::{Correlation, FailureClass, MAX_STEP_WRITE_BYTES, Priority, Reservation};
use player_engine::session::{TrackDescriptor, TrackKind};
use player_jobs::{JobContext, JobFailure, JobRequest, Producer, ProducerFactory, StepOutcome};
use player_state::SourceIdentity;
use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

const MIB: u64 = 1024 * 1024;
const WORKING: u64 = 64 * MIB;
#[derive(Clone)]
pub(crate) struct PreparationSpec {
    pub source: SourceIdentity,
    pub tracks: Vec<TrackDescriptor>,
}
fn problem(class: FailureClass, message: &str) -> JobFailure {
    JobFailure {
        class,
        message: message.into(),
    }
}
fn failure(message: &str) -> JobFailure {
    problem(FailureClass::Permanent, message)
}
fn budget(message: &str) -> JobFailure {
    problem(FailureClass::ResourceLimit, message)
}
fn fresh(s: &SourceIdentity) -> Result<(), JobFailure> {
    s.check_fresh()
        .map_err(|_| problem(FailureClass::SourceChanged, "preparation source changed"))
}
fn bounded(s: &str) -> bool {
    !s.is_empty() && s.len() <= 4096 && !s.contains('\0')
}
fn raw_id(t: &TrackDescriptor) -> Option<&str> {
    let (signature, raw) = t.id.0.split_once(':')?;
    (signature.len() == 16 && signature.bytes().all(|b| b.is_ascii_hexdigit()) && bounded(raw))
        .then_some(raw)
}
fn valid_spec(s: &PreparationSpec) -> Result<(), JobFailure> {
    if !bounded(&s.source.canonical_path) || s.tracks.is_empty() || s.tracks.len() > 32 {
        return Err(budget(
            "preparation source or audio inventory out of bounds",
        ));
    }
    for (i, t) in s.tracks.iter().enumerate() {
        if t.kind != TrackKind::Audio
            || !bounded(&t.id.0)
            || raw_id(t).is_none()
            || !bounded(&t.codec)
            || t.source_index >= 128
            || i > 0 && s.tracks[i - 1].source_index >= t.source_index
            || t.language
                .iter()
                .chain(t.title.iter())
                .any(|v| v.len() > 4096 || v.contains('\0'))
            || s.tracks[..i].iter().any(|prev| raw_id(prev) == raw_id(t))
        {
            return Err(failure("invalid ordered preparation audio tracks"));
        }
    }
    Ok(())
}
pub(crate) fn media_key(source: &SourceIdentity) -> Result<CacheKey, JobFailure> {
    CacheKey::new(
        source.clone(),
        Category::Preparation,
        OperationKey::new("audio-copy-mka", 4, &[]).expect("fixed key"),
    )
    .map_err(|_| failure("invalid preparation cache identity"))
}
pub(crate) fn media_job(
    spec: PreparationSpec,
    priority: Priority,
    correlation: Correlation,
    maximum: u64,
) -> Result<(JobRequest, Box<dyn ProducerFactory>), JobFailure> {
    valid_spec(&spec)?;
    if maximum == 0 {
        return Err(budget("empty audio preparation artifact budget"));
    }
    let request = JobRequest {
        key: media_key(&spec.source)?,
        priority,
        correlation,
        reservation: Reservation {
            working_bytes: WORKING,
            temporary_bytes: maximum,
            result_bytes: 1024,
        },
        // The second one reads the video too, see `MediaProducer::selective`.
        attempts: 2,
    };
    Ok((request, Box::new(MediaFactory(spec))))
}
struct MediaFactory(PreparationSpec);
impl ProducerFactory for MediaFactory {
    fn create(&mut self, attempt: u8) -> Result<Box<dyn Producer>, JobFailure> {
        Ok(Box::new(MediaProducer {
            selective: attempt == 1,
            spec: self.0.clone(),
            graph: None,
            pending: None,
            relayed: None,
            output: output::SerializedOutput::default(),
        }))
    }
}
fn source_guard(s: &SourceIdentity) -> Result<File, JobFailure> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
    }
    let file = options.open(&s.canonical_path).map_err(|_| {
        problem(
            FailureClass::SourceChanged,
            "could not acquire the original audio source",
        )
    })?;
    fresh(s)?;
    Ok(file)
}
fn element(factory: &str) -> Result<gst::Element, JobFailure> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|_| failure("required native preparation element unavailable"))
}
/// A packet that ends before the film starts, such as the lead-in of AAC in MP4.
/// Playback never sounds it, so neither the copy nor its proof contains it.
fn before_start(packet: &gst::BufferRef, start: gst::ClockTime) -> bool {
    // Durations are rounded to nanoseconds.
    let rounding = gst::ClockTime::from_useconds(1);
    (packet.pts().zip(packet.duration()))
        .is_some_and(|(pts, duration)| pts < start && pts + duration <= start + rounding)
}
struct Graph {
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    sink: AppSink,
    fault: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    linked: Arc<AtomicUsize>,
    collection: collection::Readiness,
    eos: bool,
    _guard: File,
    timing: Option<Arc<matroska_header::Timing>>,
    prefix: Vec<u8>,
    typefind_hold: player_video::TypefindHold,
}
impl Drop for Graph {
    fn drop(&mut self) {
        self.typefind_hold.close(&self.pipeline);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
impl Graph {
    fn start(
        spec: &PreparationSpec,
        selective: bool,
        ctx: &JobContext<'_>,
    ) -> Result<Self, JobFailure> {
        ctx.checkpoint()?;
        let mut guard = source_guard(&spec.source)?;
        let timing = matroska_header::Timing::read(&mut guard, &spec.tracks, || ctx.checkpoint())?
            .map(Arc::new);
        player_video::init().map_err(|_| failure("GStreamer initialization failed"))?;
        let path = Path::new(&spec.source.canonical_path);
        let uri = player_engine::session::local_file_uri(path)
            .map_err(|_| failure("invalid local media URI"))?;
        let pipeline = gst::Pipeline::new();
        let typefind_hold = player_video::TypefindHold::watch(&pipeline);
        let source = gst::ElementFactory::make("urisourcebin")
            .property("uri", uri.as_str())
            .property("parse-streams", true)
            .property("buffer-size", 2 * 1024 * 1024i32)
            .build()
            .map_err(|_| failure("could not create parsed audio source"))?;
        let mux = element("matroskamux")?;
        mux.set_property("streamable", true);
        mux.set_property("offset-to-zero", false);
        // Delayed AAC must preserve the original tick size as well as its
        // delay. Native block timestamps alone do not define demuxed packet time.
        mux.set_property(
            "timecodescale",
            timing.as_ref().map_or(1, |t| t.scale as i64),
        );
        let sink = AppSink::builder()
            .sync(false)
            .max_buffers(4)
            .max_bytes(4 * MIB)
            .wait_on_eos(false)
            .build();
        sink.set_property("async", false);
        sink.set_property("enable-last-sample", false);
        pipeline
            .add_many([&source, &mux, sink.upcast_ref()])
            .map_err(|_| failure("could not assemble audio copy pipeline"))?;
        mux.link(&sink)
            .map_err(|_| failure("could not link audio copy writer"))?;
        let fault = Arc::new(AtomicBool::new(false));
        let linked = Arc::new(AtomicUsize::new(0));
        let mut branches = Vec::with_capacity(spec.tracks.len());
        let per_track = (8 * MIB / spec.tracks.len() as u64) as u32;
        for (ordinal, t) in spec.tracks.iter().enumerate() {
            ctx.checkpoint()?;
            let q = element("queue")?;
            q.set_property("max-size-bytes", per_track);
            q.set_property("max-size-buffers", 4u32);
            q.set_property("max-size-time", 0u64);
            pipeline
                .add(&q)
                .map_err(|_| failure("could not reserve encoded audio branch"))?;
            let target = mux
                .request_pad_simple("audio_%u")
                .ok_or_else(|| failure("Matroska audio mux pad unavailable"))?;
            q.static_pad("src")
                .unwrap()
                .link(&target)
                .map_err(|_| failure("could not link Matroska audio track"))?;
            let sink = q.static_pad("sink").unwrap();
            let bad = fault.clone();
            let declared = timing.clone();
            let start = AtomicU64::new(0);
            sink.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_, info| {
                    // The demuxer can signal a gap ahead of real audio when
                    // video frames are far apart. Matroskamux would turn that
                    // notification into an empty block. Copy encoded packets
                    // only. Their original timestamps still carry real gaps.
                    if matches!(
                        info.event().map(|event| event.view()),
                        Some(gst::EventView::Gap(_))
                    ) {
                        return gst::PadProbeReturn::Drop;
                    }
                    if let Some(timing) = &declared
                        && let Some(event) = info.event()
                        && let gst::EventView::Caps(caps) = event.view()
                        && !timing.check_caps(ordinal, caps.caps())
                    {
                        bad.store(true, Ordering::Release);
                        return gst::PadProbeReturn::Drop;
                    }
                    if info.buffer().is_some_and(|b| b.size() > per_track as usize) {
                        bad.store(true, Ordering::Release);
                        return gst::PadProbeReturn::Drop;
                    }
                    let begins = gst::ClockTime::from_nseconds(start.load(Ordering::Acquire));
                    if info.buffer().is_some_and(|b| before_start(b, begins)) {
                        return gst::PadProbeReturn::Drop;
                    }
                    if let Some(event) = info.event_mut()
                        && let gst::EventView::Segment(data) = event.view()
                    {
                        let Some(seg) = data.segment().downcast_ref::<gst::ClockTime>() else {
                            bad.store(true, Ordering::Release);
                            return gst::PadProbeReturn::Drop;
                        };
                        if seg.rate() != 1.0 || seg.applied_rate() != 1.0 {
                            bad.store(true, Ordering::Release);
                            return gst::PadProbeReturn::Drop;
                        }
                        let begins = seg.start().unwrap_or_default();
                        start.store(begins.nseconds(), Ordering::Release);
                        // The original container may start at a nonzero stream-time
                        // origin. Feed its unchanged packet PTS to a zero-origin mux.
                        *event = gst::event::Segment::builder(&gst::FormattedSegment::<
                            gst::ClockTime,
                        >::new())
                        .seqnum(event.seqnum())
                        .build();
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| failure("could not install audio segment observer"))?;
            branches.push((raw_id(t).unwrap().to_owned(), sink.downgrade()));
        }
        let changed = Arc::new(AtomicBool::new(false));
        let video = selective
            .then(|| manifest::avc_discard::VideoDiscard::watch(&pipeline, spec, &changed))
            .flatten();
        let accepted = linked.clone();
        route::attach(&source, &pipeline, fault.clone(), move |p, out, id| {
            if let Some((_, sink)) = branches.iter().find(|(raw, _)| raw.as_str() == id) {
                if !sink.upgrade().is_some_and(|input| out.link(&input).is_ok()) {
                    return false;
                }
                accepted.fetch_add(1, Ordering::AcqRel);
                true
            } else {
                match &video {
                    Some(video) => video.discard(p, out, id),
                    None => route::discard(p, out),
                }
            }
        });
        let bus = pipeline
            .bus()
            .ok_or_else(|| failure("audio copy bus unavailable"))?;
        let graph = Self {
            pipeline,
            bus,
            sink,
            fault,
            changed,
            linked,
            collection: collection::Readiness::default(),
            eos: false,
            _guard: guard,
            timing,
            prefix: Vec::new(),
            typefind_hold,
        };
        ctx.checkpoint()?;
        graph
            .typefind_hold
            .state_change(|| graph.pipeline.set_state(gst::State::Playing))
            .map_err(|_| failure("audio copy graph failed to start"))?;
        Ok(graph)
    }
    fn messages(&mut self, spec: &PreparationSpec, ctx: &JobContext<'_>) -> Result<(), JobFailure> {
        for _ in 0..64 {
            let Some(m) = self.bus.pop() else { break };
            match m.view() {
                gst::MessageView::Error(error) => {
                    return Err(problem(
                        FailureClass::Permanent,
                        &format!(
                            "audio stream copy: {}",
                            error
                                .error()
                                .message()
                                .chars()
                                .take(180)
                                .collect::<String>()
                        ),
                    ));
                }
                gst::MessageView::Eos(_) => self.eos = true,
                gst::MessageView::StreamCollection(msg) => {
                    ctx.checkpoint()?;
                    self.collection.observe(
                        msg.stream_collection(),
                        spec,
                        std::time::Instant::now(),
                    )?;
                }
                _ => {}
            }
        }
        if self.fault.load(Ordering::Acquire) {
            return Err(failure(
                "encoded audio pad, segment or packet limit rejected",
            ));
        }
        if matches!(self.collection, collection::Readiness::Settling { .. }) {
            ctx.checkpoint()?;
            self.collection
                .poll(spec, std::time::Instant::now(), self.eos)?;
        }
        Ok(())
    }
}
fn mux_buffer(sample: gst::Sample) -> Result<gst::Buffer, JobFailure> {
    let buffer = sample
        .buffer_owned()
        .ok_or_else(|| failure("empty Matroska sample"))?;
    if buffer.size() > 8 * MIB as usize {
        return Err(budget("Matroska output chunk exceeds working reservation"));
    }
    Ok(buffer)
}

struct MediaProducer {
    /// Leaves out the video, which can be nearly all of the file.
    selective: bool,
    spec: PreparationSpec,
    graph: Option<Graph>,
    pending: Option<(gst::Buffer, usize)>,
    relayed: Option<(Vec<u8>, usize)>,
    output: output::SerializedOutput,
}
impl MediaProducer {
    fn run(&mut self, ctx: &mut JobContext<'_>) -> Result<StepOutcome, JobFailure> {
        ctx.checkpoint()?;
        if self.graph.is_none() {
            self.graph = Some(Graph::start(&self.spec, self.selective, ctx)?);
        }
        let g = self.graph.as_mut().unwrap();
        g.messages(&self.spec, ctx)?;
        if g.changed.load(Ordering::Acquire) {
            return Err(problem(
                FailureClass::Transient,
                "the skipped video changed, reading all of the file",
            ));
        }
        if let Some((header, offset)) = self.relayed.as_mut() {
            let end = (*offset + MAX_STEP_WRITE_BYTES).min(header.len());
            self.output
                .append(&header[*offset..end], ctx.artifact_budget_bytes(), |part| {
                    ctx.write(part)
                })?;
            *offset = end;
            if end == header.len() {
                self.relayed = None;
            }
            return Ok(StepOutcome::Yield);
        }
        if self.pending.is_none() {
            // The muxer can produce the next buffer before the worker timer wakes.
            if let Some(sample) = g.sink.try_pull_sample(gst::ClockTime::from_mseconds(1)) {
                self.pending = Some((mux_buffer(sample)?, 0));
            } else if g.eos {
                if g.timing.is_some()
                    || !g.collection.accepted()
                    || g.linked.load(Ordering::Acquire) != self.spec.tracks.len()
                    || self.output.is_empty()
                {
                    return Err(failure("incomplete stream-copy inventory at end of source"));
                }
                g.pipeline.set_state(gst::State::Null).map_err(|_| {
                    problem(FailureClass::Cleanup, "could not stop audio copy pipeline")
                })?;
                fresh(&self.spec.source)?;
                ctx.checkpoint()?;
                self.output.finish(|part| ctx.write(part))?;
                self.graph = None;
                return Ok(StepOutcome::Complete);
            } else {
                return Ok(StepOutcome::Wait(Duration::from_millis(2)));
            }
        }
        let (buffer, offset) = self.pending.as_mut().unwrap();
        let map = buffer
            .map_readable()
            .map_err(|_| failure("unreadable Matroska output sample"))?;
        let end = (*offset + MAX_STEP_WRITE_BYTES).min(map.len());
        if let Some(timing) = &g.timing {
            let room = (MIB as usize).saturating_sub(g.prefix.len());
            if room == 0 {
                return Err(budget("generated Matroska header exceeds one MiB"));
            }
            let end = end.min(*offset + room);
            let bytes = &map.as_slice()[*offset..end];
            g.prefix
                .try_reserve_exact(bytes.len())
                .map_err(|_| budget("Matroska header reservation failed"))?;
            g.prefix.extend_from_slice(bytes);
            if timing.relay(&mut g.prefix)? {
                self.relayed = Some((std::mem::take(&mut g.prefix), 0));
                g.timing = None;
            }
            *offset = end;
            let done = end == map.len();
            drop(map);
            if done {
                self.pending = None;
            }
            return Ok(StepOutcome::Yield);
        }
        let bytes = &map.as_slice()[*offset..end];
        let mut remaining = MAX_STEP_WRITE_BYTES - bytes.len();
        self.output
            .append(bytes, ctx.artifact_budget_bytes(), |part| ctx.write(part))?;
        *offset = end;
        let done = end == map.len();
        drop(map);
        if done {
            self.pending = None;
        }

        // Matroska often emits tiny, separate framing and payload buffers.
        // Drain only immediately ready fragments. One turn still consumes
        // at most one block, so even a nearly full tail can flush only once.
        for _ in 1..8 {
            if remaining == 0 {
                break;
            }
            ctx.checkpoint()?;
            let Some(sample) = g.sink.try_pull_sample(gst::ClockTime::ZERO) else {
                break;
            };
            let buffer = mux_buffer(sample)?;
            let map = buffer
                .map_readable()
                .map_err(|_| failure("unreadable Matroska output sample"))?;
            let take = remaining.min(map.len());
            self.output.append(
                &map.as_slice()[..take],
                ctx.artifact_budget_bytes(),
                |part| ctx.write(part),
            )?;
            remaining -= take;
            if take < map.len() {
                drop(map);
                self.pending = Some((buffer, take));
                break;
            }
        }
        Ok(StepOutcome::Yield)
    }
}
impl Producer for MediaProducer {
    fn step(&mut self, ctx: &mut JobContext<'_>) -> StepOutcome {
        self.run(ctx).unwrap_or_else(StepOutcome::Fail)
    }
}
