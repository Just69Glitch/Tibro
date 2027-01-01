//! One independent native graph. Polling is cooperative; opaque plugin calls are not interruptible.
use crate::{
    JpegSpec, Metrics, NativeStage, ThumbnailSpec,
    cost::{CostPhase, CostSpan},
    diagnostic::{Counter, PageStrategy, TraversalMetrics},
    producer::{failure, native_failure},
    traversal_policy::{Epoch, Interval},
};
use gst::prelude::*;
use gst_video::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use player_core::jobs::FailureClass;
use player_jobs::JobFailure;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

const INPUT_BYTES: usize = 40 * 1024 * 1024;
mod forward;
pub(crate) enum PagePoll {
    Pending,
    Progress,
    Cell(Vec<u8>),
}
static GRAPH_HELD: AtomicBool = AtomicBool::new(false);
/// The pictures above the time bar keep theirs open, so they do not share the one above.
static STRIP_HELD: AtomicBool = AtomicBool::new(false);

/// Where a jump lands.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Jump {
    Exact,
    /// On the key picture before it, so nothing else has to be decoded. Exact where the key
    /// picture is further away than this.
    Key {
        within: u64,
    },
}

struct Permit {
    held: &'static AtomicBool,
    metrics: Arc<Metrics>,
    counted: bool,
    release_allowed: Arc<AtomicBool>,
}
impl Permit {
    fn acquire(held: &'static AtomicBool, metrics: Arc<Metrics>) -> Option<Self> {
        held.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self {
            held,
            metrics,
            counted: false,
            release_allowed: Arc::new(AtomicBool::new(true)),
        })
    }
    fn count(&mut self) {
        self.counted = true;
        self.metrics.graph_creations.fetch_add(1, Ordering::Relaxed);
        let live = self.metrics.live_graphs.fetch_add(1, Ordering::AcqRel) + 1;
        self.metrics.peak_graphs.fetch_max(live, Ordering::Relaxed);
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if self.counted {
            self.metrics.live_graphs.fetch_sub(1, Ordering::AcqRel);
        }
        // Fail closed if a native owner survived disposal: do not admit another graph.
        if self.release_allowed.load(Ordering::Acquire) {
            self.held.store(false, Ordering::Release);
        }
    }
}

#[derive(Default, Debug)]
struct Signals {
    error: Option<JobFailure>,
    selected_id: Option<String>,
    linked: bool,
    expected_seek: Option<gst::Seqnum>,
    segment_seqnum: Option<gst::Seqnum>,
    eos: bool,
    forward_epoch: Option<Epoch>,
    raw_validated: bool,
    collection_ids: Vec<(u32, String)>,
}
fn lock(signals: &Mutex<Signals>) -> std::sync::MutexGuard<'_, Signals> {
    signals.lock().unwrap_or_else(|e| e.into_inner())
}
fn reject(signals: &Mutex<Signals>, error: JobFailure) {
    lock(signals).error.get_or_insert(error);
}
fn element(name: &str) -> Result<gst::Element, JobFailure> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|_| native_failure("required thumbnail plugin unavailable"))
}
fn observe_audio_pad(pad: &gst::Pad, metrics: Arc<Metrics>) {
    let seen = Arc::new(AtomicBool::new(false));
    if pad
        .current_caps()
        .is_some_and(|caps| caps.structure(0).is_some_and(|s| s.name() == "audio/x-raw"))
    {
        seen.store(true, Ordering::Relaxed);
        metrics.raw_audio_pads.fetch_add(1, Ordering::Relaxed);
    }
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &info.data
            && let gst::EventView::Caps(caps) = event.view()
            && caps
                .caps()
                .structure(0)
                .is_some_and(|s| s.name() == "audio/x-raw")
            && !seen.swap(true, Ordering::Relaxed)
        {
            metrics.raw_audio_pads.fetch_add(1, Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });
}

#[derive(Debug)]
enum Stage {
    Preroll,
    Seek,
    Idle,
}
struct Witness {
    elements: Arc<Mutex<Vec<gst::glib::WeakRef<gst::Element>>>>,
    signals: std::sync::Weak<Mutex<Signals>>,
    metrics: Arc<Metrics>,
    release_allowed: Arc<AtomicBool>,
    dispose: Option<CostSpan>,
}
impl Drop for Witness {
    fn drop(&mut self) {
        self.metrics.observe(NativeStage::OwnerWitness);
        let witness = self.metrics.span(CostPhase::OwnerWitness);
        let retained = self
            .elements
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|weak| weak.upgrade().is_some())
            .count()
            + usize::from(self.signals.upgrade().is_some());
        if retained == 0 {
            self.metrics.released_graphs.fetch_add(1, Ordering::Release);
        } else {
            self.metrics.observe_failure();
            self.metrics
                .retained_native_owners
                .fetch_add(retained as u64, Ordering::Release);
            self.release_allowed.store(false, Ordering::Release);
        }
        witness.finish(retained == 0);
        if let Some(dispose) = self.dispose.take() {
            dispose.finish(retained == 0);
        }
    }
}
pub(crate) struct Graph {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    signals: Arc<Mutex<Signals>>,
    stage: Stage,
    jump: Jump,
    /// The key picture of this place is too far away.
    far: bool,
    /// That key picture, in case the exact jump finds nothing: behind the last picture, say.
    rough: Option<Vec<u8>>,
    admitted_duration: Option<u64>,
    prerolled: bool,
    duration_ns: Option<u64>,
    active_target: Option<u64>,
    build_complete: bool,
    open: Option<CostSpan>,
    seek: Option<CostSpan>,
    seek_ordinal: u8,
    experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
    // Native sample owners must drop before the weak-owner witness and permit.
    forward: Option<forward::Forward>,
    typefind_hold: player_video::TypefindHold,
    _witness: Witness,
    // Last field: permit is released after all owned native handles have dropped.
    _permit: Permit,
}
impl Graph {
    pub(crate) fn try_build(
        source: &player_state::SourceIdentity,
        spec: &ThumbnailSpec,
        metrics: Arc<Metrics>,
    ) -> Result<Option<Self>, JobFailure> {
        Self::try_build_inner(source, spec, metrics, None, None, Jump::Exact)
    }
    pub(crate) fn try_build_jpeg(
        source: &player_state::SourceIdentity,
        spec: &ThumbnailSpec,
        metrics: Arc<Metrics>,
        jpeg: &JpegSpec,
        experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
    ) -> Result<Option<Self>, JobFailure> {
        Self::try_build_inner(source, spec, metrics, Some(jpeg), experiment, Jump::Exact)
    }
    /// Stays open for many places.
    pub(crate) fn try_build_strip(
        source: &player_state::SourceIdentity,
        spec: &ThumbnailSpec,
        within: u64,
    ) -> Result<Option<Self>, JobFailure> {
        let jump = Jump::Key { within };
        Self::try_build_inner(source, spec, Arc::default(), None, None, jump)
    }
    fn try_build_inner(
        source: &player_state::SourceIdentity,
        spec: &ThumbnailSpec,
        metrics: Arc<Metrics>,
        jpeg: Option<&JpegSpec>,
        experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
        jump: Jump,
    ) -> Result<Option<Self>, JobFailure> {
        let span = metrics.span(CostPhase::NativeBuildCall);
        let result = Self::build(source, spec, metrics.clone(), jpeg, experiment, jump);
        span.finish(result.is_ok());
        if result.is_err() {
            metrics.observe_failure();
        }
        result
    }
    fn build(
        source: &player_state::SourceIdentity,
        spec: &ThumbnailSpec,
        metrics: Arc<Metrics>,
        jpeg: Option<&JpegSpec>,
        experiment: Option<(PageStrategy, Arc<TraversalMetrics>)>,
        jump: Jump,
    ) -> Result<Option<Self>, JobFailure> {
        let accurate_page = jpeg.is_some_and(JpegSpec::is_page)
            && !matches!(experiment, Some((PageStrategy::ForwardDecode, _)));

        metrics.observe(NativeStage::PermitAcquire);
        let held = match jump {
            Jump::Exact => &GRAPH_HELD,
            Jump::Key { .. } => &STRIP_HELD,
        };
        let Some(mut permit) = Permit::acquire(held, metrics.clone()) else {
            return Ok(None);
        };
        let open = metrics.span(CostPhase::NativeOpen);
        metrics.observe(NativeStage::NativeInit);
        if player_video::init().is_err() {
            open.finish(false);
            return Err(native_failure("thumbnail native initialization failed"));
        }
        metrics.observe(NativeStage::GraphAssembly);
        let pipeline = gst::Pipeline::new();
        permit.count();
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .leaky_type(gst_app::AppLeakyType::None)
            .max_buffers(1)
            .max_bytes(1024 * 1024)
            .wait_on_eos(false)
            .enable_last_sample(false)
            .caps(
                &gst::Caps::builder("video/x-raw")
                    .field("format", "RGB")
                    .field("width", spec.width as i32)
                    .field("height", spec.height as i32)
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                    .build(),
            )
            .build();
        let signals = Arc::new(Mutex::new(Signals::default()));
        let elements = Arc::new(Mutex::new(vec![
            pipeline.upcast_ref::<gst::Element>().downgrade(),
            sink.upcast_ref::<gst::Element>().downgrade(),
        ]));
        let witness = Witness {
            elements: elements.clone(),
            signals: Arc::downgrade(&signals),
            metrics: metrics.clone(),
            release_allowed: permit.release_allowed.clone(),
            dispose: None,
        };
        let mut graph = Self {
            pipeline,
            sink,
            signals,
            stage: Stage::Preroll,
            jump,
            far: false,
            rough: None,
            admitted_duration: jpeg.map(|spec| spec.duration_ns),
            prerolled: false,
            duration_ns: None,
            active_target: None,
            build_complete: false,
            open: Some(open),
            seek: None,
            seek_ordinal: 0,
            experiment,
            forward: None,
            typefind_hold: player_video::TypefindHold::new(),
            _witness: witness,
            _permit: permit,
        };

        let signals = &graph.signals;
        let bus = graph
            .pipeline
            .bus()
            .ok_or_else(|| native_failure("thumbnail pipeline has no bus"))?;
        let observed = signals.clone();
        bus.set_sync_handler(move |_, message| {
            match message.view() {
                gst::MessageView::Error(_) => {
                    reject(&observed, native_failure("native thumbnail decoder error"))
                }
                gst::MessageView::Eos(_) => lock(&observed).eos = true,
                _ => (),
            }
            // Never retain an unbounded bus queue or paths/debug strings.
            gst::BusSyncReply::Drop
        });
        let observed_metrics = metrics.clone();
        let owner_signals = signals.clone();
        let typefind_hold = graph.typefind_hold.clone();
        graph
            .pipeline
            .connect_deep_element_added(move |_, sub_bin, element| {
                {
                    let mut elements = elements.lock().unwrap_or_else(|e| e.into_inner());
                    if elements.len() < 256 {
                        elements.push(element.downgrade());
                    } else {
                        reject(
                            &owner_signals,
                            failure(
                                FailureClass::ResourceLimit,
                                "thumbnail element count outside bounds",
                            ),
                        );
                    }
                }
                player_video::observe_decoder(element);
                typefind_hold.observe(sub_bin, element);
                if let Some(factory) = element.factory() {
                    let source_queue = factory.name() == "multiqueue"
                        && sub_bin
                            .factory()
                            .is_some_and(|parent| parent.name() == "urisourcebin");
                    if source_queue {
                        // Accurate pages retain urisourcebin's running-time synchronization
                        // between seeks. Single images and forward traversal avoid blocking
                        // shared demux input on the unselected streams' running time.
                        if !accurate_page {
                            element.set_property("sync-by-running-time", false);
                        }
                    }
                    let klass = factory.metadata("klass").unwrap_or_default();
                    if klass.contains("Decoder") && klass.contains("Audio") {
                        observed_metrics
                            .audio_decoders
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if klass.contains("Decoder") && klass.contains("Video") {
                        observed_metrics
                            .video_decoders
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if matches!(factory.name().as_str(), "queue" | "queue2" | "multiqueue") {
                        element.set_property("max-size-buffers", 2u32);
                        element.set_property("max-size-bytes", 128 * 1024u32);
                        element.set_property("max-size-time", 1_000_000_000u64);
                        for name in ["extra-size-buffers", "extra-size-bytes"] {
                            if element.find_property(name).is_some() {
                                element.set_property(name, 0u32);
                            }
                        }
                        if element.find_property("extra-size-time").is_some() {
                            element.set_property("extra-size-time", 0u64);
                        }
                    }
                }
                let pad_metrics = observed_metrics.clone();
                element.connect_pad_added(move |_, pad| {
                    observe_audio_pad(pad, pad_metrics.clone());
                });
                for pad in element.pads() {
                    observe_audio_pad(&pad, observed_metrics.clone());
                }
            });
        let source_element = element("uridecodebin3")?;
        let uri = gst::glib::filename_to_uri(&source.canonical_path, None)
            .map_err(|_| native_failure("invalid native thumbnail source URI"))?;
        source_element.set_property("uri", uri.as_str());
        source_element.set_property("buffer-size", 128 * 1024i32);
        source_element.set_property("buffer-duration", 1_000_000_000i64);
        source_element.set_property("caps", gst::Caps::builder("video/x-raw").build());
        let ordinal = spec.video_ordinal as usize;
        let observed = signals.clone();
        let selection_metrics = metrics.clone();
        source_element.connect("select-stream", false, move |values| {
            selection_metrics.observe(NativeStage::StreamSelection);
            let collection = values[1]
                .get::<gst::StreamCollection>()
                .expect("native stream collection");
            let stream = values[2].get::<gst::Stream>().expect("native stream");
            if collection.len() > 128
                || collection.iter().any(|s| {
                    s.stream_id()
                        .is_none_or(|id| id.is_empty() || id.len() > 512)
                })
            {
                reject(
                    &observed,
                    failure(
                        FailureClass::ResourceLimit,
                        "thumbnail stream collection outside bounds",
                    ),
                );
                return Some(0i32.to_value());
            }
            {
                let mut state = lock(&observed);
                if !state.collection_ids.is_empty() {
                    if state.collection_ids.len() != collection.len()
                        || collection.iter().enumerate().any(|(index, stream)| {
                            let (kind, id) = &state.collection_ids[index];
                            *kind != stream.stream_type().bits()
                                || stream
                                    .stream_id()
                                    .is_none_or(|observed| observed.as_str() != id)
                        })
                    {
                        state.error.get_or_insert_with(|| {
                            native_failure("thumbnail collection changed during selection")
                        });
                        return Some(0i32.to_value());
                    }
                } else {
                    for stream in collection.iter() {
                        let id = stream.stream_id().expect("bounded collection ID");
                        if state
                            .collection_ids
                            .iter()
                            .any(|(_, old)| old.as_str() == id.as_str())
                        {
                            state.error.get_or_insert_with(|| {
                                native_failure("duplicate thumbnail stream identity")
                            });
                            return Some(0i32.to_value());
                        }
                        state
                            .collection_ids
                            .push((stream.stream_type().bits(), id.to_string()));
                    }
                }
            }
            let selected_stream = collection
                .iter()
                .filter(|s| s.stream_type().contains(gst::StreamType::VIDEO))
                .nth(ordinal);
            let selected = selected_stream.and_then(|s| s.stream_id());
            let Some(selected) = selected else {
                reject(
                    &observed,
                    native_failure("requested thumbnail video ordinal unavailable"),
                );
                return Some(0i32.to_value());
            };
            let mut state = lock(&observed);
            if state
                .selected_id
                .as_ref()
                .is_some_and(|old| old.as_str() != selected.as_str())
            {
                state.error.get_or_insert_with(|| {
                    native_failure("thumbnail collection changed during selection")
                });
                return Some(0i32.to_value());
            }
            state
                .selected_id
                .get_or_insert_with(|| selected.to_string());
            let yes = stream.stream_type().contains(gst::StreamType::VIDEO)
                && stream.stream_id().is_some_and(|id| id == selected);
            Some(i32::from(yes).to_value())
        });
        let queue = element("queue")?;
        let flip = element("videoflip")?;
        flip.set_property("video-direction", gst_video::VideoOrientationMethod::Auto);
        let convert = element("videoconvert")?;
        let scale = element("videoscale")?;
        scale.set_property("add-borders", true);
        graph
            .pipeline
            .add_many([
                &source_element,
                &queue,
                &convert,
                &flip,
                &scale,
                graph.sink.upcast_ref(),
            ])
            .map_err(|_| native_failure("thumbnail graph assembly failed"))?;
        queue.set_property("max-size-buffers", 1u32);
        queue.set_property("max-size-bytes", INPUT_BYTES as u32);
        queue.set_property("max-size-time", 1_000_000_000u64);
        // The flip knows no ten-bit pictures as graphics cards decode them, so it comes second.
        gst::Element::link_many([&queue, &convert, &flip, &scale, graph.sink.upcast_ref()])
            .map_err(|_| native_failure("thumbnail graph link failed"))?;
        let input = queue
            .static_pad("sink")
            .ok_or_else(|| native_failure("thumbnail input pad absent"))?;
        let raw_signals = signals.clone();
        let raw_metrics = metrics.clone();
        input.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER,
            move |_, info| {
                let error = match &info.data {
                    Some(gst::PadProbeData::Event(event)) => match event.view() {
                        gst::EventView::Caps(caps) => {
                            raw_metrics.observe(NativeStage::InputCaps);
                            let result = validate_input(caps.caps());
                            lock(&raw_signals).raw_validated = result.is_ok();
                            result.err()
                        }
                        _ => None,
                    },
                    Some(gst::PadProbeData::Buffer(buffer)) if buffer.size() > INPUT_BYTES => {
                        Some(failure(
                            FailureClass::ResourceLimit,
                            "thumbnail raw buffer outside admitted bound",
                        ))
                    }
                    Some(gst::PadProbeData::Buffer(_)) if !lock(&raw_signals).raw_validated => {
                        Some(native_failure("thumbnail raw buffer before validated caps"))
                    }
                    _ => None,
                };
                if let Some(error) = error {
                    reject(&raw_signals, error);
                    return gst::PadProbeReturn::Drop;
                }
                gst::PadProbeReturn::Ok
            },
        );
        let observed = signals.clone();
        source_element.connect_pad_added(move |_, pad| {
            let actual_id = pad.stream().and_then(|s| s.stream_id());
            let accepted = {
                let state = lock(&observed);
                !state.linked
                    && actual_id
                        .as_ref()
                        .is_some_and(|id| state.selected_id.as_deref() == Some(id.as_str()))
            };
            if !accepted {
                reject(
                    &observed,
                    native_failure("unexpected thumbnail decoded pad"),
                );
                return;
            }
            // Dynamic pad publication may precede the first CAPS event. The
            // input probe validates CAPS before accepting any raw buffer.
            if pad.link(&input).is_err() {
                reject(
                    &observed,
                    native_failure("thumbnail selected video link failed"),
                );
            } else {
                lock(&observed).linked = true;
            }
        });
        let observed = signals.clone();
        let sink_pad = graph
            .sink
            .static_pad("sink")
            .ok_or_else(|| native_failure("thumbnail output pad absent"))?;
        sink_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data {
                let mut state = lock(&observed);
                match event.view() {
                    gst::EventView::Segment(_) => {
                        let expected = state.expected_seek == Some(event.seqnum());
                        state.segment_seqnum = Some(event.seqnum());
                        if let Some(epoch) = &mut state.forward_epoch {
                            epoch.segment(expected);
                        }
                        // Every post-arm Segment poisons, including an unexpected seqnum.
                        if state.forward_epoch.as_ref().is_some_and(Epoch::poisoned) {
                            state.error.get_or_insert_with(|| {
                                native_failure("thumbnail forward segment epoch changed")
                            });
                        }
                    }
                    gst::EventView::Eos(_) => {
                        if let Some(epoch) = &mut state.forward_epoch {
                            epoch.eos();
                        }
                    }
                    _ => (),
                }
            }
            gst::PadProbeReturn::Ok
        });
        metrics.observe(NativeStage::PausedCall);
        let paused = graph
            .typefind_hold
            .state_change(|| graph.pipeline.set_state(gst::State::Paused));
        paused.map_err(|_| native_failure("thumbnail preroll state rejected"))?;
        graph.build_complete = true;
        Ok(Some(graph))
    }

    pub(crate) fn poll(&mut self, spec: &ThumbnailSpec) -> Result<Option<Vec<u8>>, JobFailure> {
        self.poll_rgb(spec).map(|output| {
            output.map(|pixels| {
                let mut bytes = format!("P6\n{} {}\n255\n", spec.width, spec.height).into_bytes();
                bytes.extend_from_slice(&pixels);
                bytes
            })
        })
    }
    pub(crate) fn poll_jpeg(&mut self, spec: &ThumbnailSpec) -> Result<PagePoll, JobFailure> {
        if self.forward.is_some() {
            self.poll_forward(spec)
        } else {
            self.poll_rgb(spec)
                .map(|value| value.map_or(PagePoll::Pending, PagePoll::Cell))
        }
    }
    pub(crate) fn poll_rgb(&mut self, spec: &ThumbnailSpec) -> Result<Option<Vec<u8>>, JobFailure> {
        let result = self.poll_inner(spec);
        if result.is_err() {
            if let Some(open) = self.open.take() {
                open.finish(false);
            }
            if let Some(seek) = self.seek.take() {
                seek.finish(false);
            }
            self._permit.metrics.observe_failure();
        }
        result
    }
    /// decodebin3 lets go of an input that has ended. A short film can be read to its end before
    /// this is asked, and then only the source still knows.
    fn duration(&self) -> Option<gst::ClockTime> {
        self.pipeline.query_duration().or_else(|| {
            let mut sources = (self.pipeline).iterate_all_by_element_factory_name("urisourcebin");
            let pads = sources.next().ok()??.src_pads();
            pads.iter().find_map(|pad| pad.query_duration())
        })
    }
    fn poll_inner(&mut self, spec: &ThumbnailSpec) -> Result<Option<Vec<u8>>, JobFailure> {
        if let Some(error) = lock(&self.signals).error.clone() {
            return Err(error);
        }
        let (result, state, _) = self.pipeline.state(gst::ClockTime::ZERO);
        if result.is_err() {
            return Err(native_failure("thumbnail native state failed"));
        }
        if state != gst::State::Paused {
            return Ok(None);
        }
        match self.stage {
            Stage::Preroll => {
                if !self.prerolled {
                    self._permit.metrics.observe(NativeStage::InitialPreroll);
                    if self.sink.try_pull_preroll(gst::ClockTime::ZERO).is_none() {
                        if lock(&self.signals).eos {
                            return Err(native_failure("thumbnail EOS before initial frame"));
                        }
                        return Ok(None);
                    }
                    if let Some((_, tracker)) = &self.experiment {
                        tracker.count(Counter::Pulled);
                        tracker.count(Counter::Discarded);
                    }
                    self.prerolled = true;
                }
                self._permit.metrics.observe(NativeStage::DurationQuery);
                // On a busy computer the first picture can come before the length is known.
                // The job's own deadline ends the wait.
                let Some(duration) = self.duration() else {
                    return Ok(None);
                };
                self.duration_ns = Some(duration.nseconds());
                if self
                    .admitted_duration
                    .is_some_and(|admitted| admitted.abs_diff(duration.nseconds()) > 1_000_000)
                {
                    return Err(native_failure("JPEG admitted duration metadata mismatch"));
                }
                if spec.target_ns >= duration.nseconds() {
                    return Err(native_failure("thumbnail timestamp outside media duration"));
                }
                if let Some(open) = self.open.take() {
                    open.finish(true);
                }
                self.begin_target(spec.target_ns)?;
                Ok(None)
            }
            Stage::Idle => {
                self.begin_target(spec.target_ns)?;
                Ok(None)
            }
            Stage::Seek => {
                if self.active_target != Some(spec.target_ns) {
                    return Err(native_failure(
                        "thumbnail target changed during outstanding seek",
                    ));
                }
                self._permit.metrics.observe(NativeStage::MatchingSegment);
                let (ready, eos_before_pull) = {
                    let state = lock(&self.signals);
                    if self.experiment.is_some()
                        && let Some(error) = &state.error
                    {
                        return Err(error.clone());
                    }
                    (
                        state.expected_seek.is_some()
                            && state.expected_seek == state.segment_seqnum,
                        state
                            .forward_epoch
                            .as_ref()
                            .is_some_and(|epoch| epoch.exhausted(false)),
                    )
                };
                if !ready {
                    if self.seek_eos(eos_before_pull) {
                        return Err(native_failure("thumbnail EOS before requested segment"));
                    }
                    return Ok(None);
                }
                let Some(sample) = self.sink.try_pull_preroll(gst::ClockTime::ZERO) else {
                    if self.seek_eos(eos_before_pull) {
                        return Err(native_failure("thumbnail EOS before requested image"));
                    }
                    return Ok(None);
                };
                if let Some((_, tracker)) = &self.experiment {
                    tracker.count(Counter::Pulled);
                }
                if let Some(seek) = self.seek.take() {
                    seek.finish(true);
                }
                if let Jump::Key { within } = self.jump
                    && !self.far
                    && shown_at(&sample)
                        .is_some_and(|at| at.saturating_add(within) < spec.target_ns)
                {
                    self.far = true;
                    self.rough = copy_sample_rgb(&sample, spec, false).ok();
                    self.begin_target(spec.target_ns)?;
                    return Ok(None);
                }
                self._permit.metrics.observe(NativeStage::SampleValidation);
                let prepare = self._permit.metrics.span(CostPhase::NativeSamplePrepare);
                let exact = self.jump == Jump::Exact || self.far;
                self.far = false;
                let result = copy_sample_rgb(&sample, spec, exact);
                prepare.finish(result.is_ok());
                if self.experiment.is_some()
                    && let Some(error) = lock(&self.signals).error.clone()
                {
                    return Err(error);
                }
                let output = result?;
                self.rough = None;
                if let Some((strategy, tracker)) = &self.experiment {
                    let interval = sample_interval(&sample)?;
                    let candidate = (*strategy == PageStrategy::ForwardDecode)
                        .then(|| forward::Forward::new(sample, interval));
                    let signals = lock(&self.signals);
                    if let Some(error) = &signals.error {
                        return Err(error.clone());
                    }
                    if *strategy == PageStrategy::ForwardDecode {
                        if !signals.forward_epoch.as_ref().is_some_and(Epoch::valid) {
                            return Err(native_failure("thumbnail forward segment epoch invalid"));
                        }
                        self.forward = candidate;
                    }
                    tracker.complete(spec.target_ns, interval);
                }
                self._permit
                    .metrics
                    .frames_copied
                    .fetch_add(1, Ordering::Relaxed);
                self._permit.metrics.observe(NativeStage::CellCopy);
                self.stage = Stage::Idle;
                self.active_target = None;
                Ok(Some(output))
            }
        }
    }
    fn seek_eos(&self, eos_before_pull: bool) -> bool {
        // While paused, no message tells the end.
        if self.far && self.sink.is_eos() {
            return true;
        }
        let signals = lock(&self.signals);
        signals.forward_epoch.as_ref().map_or(signals.eos, |epoch| {
            epoch.exhausted_after_empty_pull(eos_before_pull)
        })
    }
    pub(crate) fn take_rough(&mut self) -> Option<Vec<u8>> {
        self.rough.take()
    }
    fn begin_target(&mut self, target_ns: u64) -> Result<(), JobFailure> {
        if self
            .duration_ns
            .is_none_or(|duration| target_ns >= duration)
        {
            return Err(native_failure("thumbnail timestamp outside media duration"));
        }
        self._permit.metrics.observe(NativeStage::SeekSend);
        let seqnum = gst::Seqnum::next();
        {
            let mut signals = lock(&self.signals);
            signals.expected_seek = Some(seqnum);
            signals.segment_seqnum = None;
            signals.eos = false;
            if self
                .experiment
                .as_ref()
                .is_some_and(|(strategy, _)| *strategy == PageStrategy::ForwardDecode)
            {
                // Installed before send_event: the first exact matching sink Segment arms
                // the epoch. No later event can rehabilitate a poisoned source epoch.
                signals.forward_epoch = Some(Epoch::default());
            }
        }
        self.active_target = Some(target_ns);
        self._permit
            .metrics
            .seeks_started
            .fetch_add(1, Ordering::Relaxed);
        let event = gst::event::Seek::builder(
            1.0,
            gst::SeekFlags::FLUSH
                | match self.jump {
                    Jump::Key { .. } if !self.far => {
                        gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE
                    }
                    _ => gst::SeekFlags::ACCURATE,
                },
            gst::SeekType::Set,
            gst::ClockTime::from_nseconds(target_ns),
            gst::SeekType::None,
            gst::ClockTime::NONE,
        )
        .seqnum(seqnum)
        .build();
        self.seek = Some(self._permit.metrics.seek_span(self.seek_ordinal));
        self.seek_ordinal = self.seek_ordinal.saturating_add(1);
        let send = self._permit.metrics.span(CostPhase::SeekSendCall);
        let sent = self.pipeline.send_event(event);
        send.finish(sent);
        if !sent {
            // Mostly a short film that was read to its end already, see `duration`. Opened again
            // it nearly always works.
            return Err(failure(
                FailureClass::Transient,
                "thumbnail accurate seek unsupported",
            ));
        }
        self.stage = Stage::Seek;
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<(), JobFailure> {
        let metrics = self._permit.metrics.clone();
        drop(self);
        if metrics.retained_native_owners.load(Ordering::Acquire) != 0
            || metrics.released_graphs.load(Ordering::Acquire)
                != metrics.graph_creations.load(Ordering::Acquire)
        {
            return Err(failure(
                FailureClass::Cleanup,
                "thumbnail native ownership did not drain",
            ));
        }
        Ok(())
    }
}
impl Drop for Graph {
    fn drop(&mut self) {
        self._witness.dispose = Some(self._permit.metrics.span(CostPhase::NativeDispose));
        if !self.build_complete {
            if let Some(open) = self.open.take() {
                open.finish(false);
            }
            self._permit.metrics.observe_failure();
        }
        self._permit.metrics.observe(NativeStage::Dispose);
        // A held typefind task owns its stream lock; release before stopping it.
        self.typefind_hold.close(&self.pipeline);
        // The plugin call may block: never claim a hard wall-clock Close guarantee.
        let null = self._permit.metrics.span(CostPhase::NativeNullCall);
        let result = self.pipeline.set_state(gst::State::Null);
        null.finish(result.is_ok());
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
    }
}

fn validate_input(caps: &gst::CapsRef) -> Result<(), JobFailure> {
    let info = gst_video::VideoInfo::from_caps(caps)
        .map_err(|_| native_failure("unsupported thumbnail raw caps"))?;
    if info.width() == 0
        || info.height() == 0
        // Upright films of a phone are as large, the other way round.
        || info.width().max(info.height()) > 4096
        || info.width().min(info.height()) > 2304
        || info.size() > INPUT_BYTES
    {
        return Err(failure(
            FailureClass::ResourceLimit,
            "thumbnail raw video outside admitted bounds",
        ));
    }
    // Unknown color tags use version1's documented native SDR assumption.
    Ok(())
}

fn sample_interval(sample: &gst::Sample) -> Result<Interval, JobFailure> {
    let buffer = sample
        .buffer()
        .ok_or_else(|| native_failure("thumbnail sample has no buffer"))?;
    if buffer.size() > 1024 * 1024 {
        return Err(failure(
            FailureClass::ResourceLimit,
            "thumbnail output buffer outside bounds",
        ));
    }
    let segment = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gst::ClockTime>())
        .ok_or_else(|| native_failure("thumbnail sample has no TIME segment"))?;
    let pts = buffer
        .pts()
        .ok_or_else(|| native_failure("thumbnail frame has no timestamp"))?;
    let stream_time = segment
        .to_stream_time(pts)
        .ok_or_else(|| native_failure("thumbnail PTS outside requested segment"))?
        .nseconds();
    let duration = buffer
        .duration()
        .ok_or_else(|| native_failure("thumbnail frame duration unavailable"))?
        .nseconds();
    if segment.rate() != 1.0
        || segment.applied_rate() != 1.0
        || Interval::checked(stream_time, duration).is_none()
    {
        return Err(native_failure(
            "thumbnail frame does not cover requested media time",
        ));
    }
    Ok(Interval::checked(stream_time, duration).expect("checked nonzero interval"))
}
/// Where in the film this picture is.
fn shown_at(sample: &gst::Sample) -> Option<u64> {
    let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
    let at = segment.to_stream_time(sample.buffer()?.pts()?)?;
    Some(at.nseconds())
}
fn copy_sample_rgb(
    sample: &gst::Sample,
    spec: &ThumbnailSpec,
    exact: bool,
) -> Result<Vec<u8>, JobFailure> {
    if exact && !sample_interval(sample)?.covers(spec.target_ns) {
        return Err(native_failure(
            "thumbnail frame does not cover requested media time",
        ));
    }
    copy_or_validate_rgb(sample, spec, true)
}
// Discarded/duplicate samples pass the same caps, mapping and row validation;
// only a target-covering sample allocates/copies output pixels.
fn copy_or_validate_rgb(
    sample: &gst::Sample,
    spec: &ThumbnailSpec,
    copy: bool,
) -> Result<Vec<u8>, JobFailure> {
    let buffer = sample
        .buffer()
        .ok_or_else(|| native_failure("thumbnail sample has no buffer"))?;
    let caps = sample
        .caps()
        .ok_or_else(|| native_failure("thumbnail sample has no caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps)
        .map_err(|_| native_failure("thumbnail output caps invalid"))?;
    if info.format() != gst_video::VideoFormat::Rgb
        || info.width() != spec.width
        || info.height() != spec.height
        || info.par() != gst::Fraction::new(1, 1)
    {
        return Err(native_failure(
            "thumbnail output format differs from operation key",
        ));
    }
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|_| native_failure("thumbnail output mapping failed"))?;
    let stride = usize::try_from(frame.plane_stride()[0])
        .map_err(|_| native_failure("thumbnail negative stride unsupported"))?;
    let row = spec.width as usize * 3;
    let plane = frame
        .plane_data(0)
        .map_err(|_| native_failure("thumbnail RGB plane absent"))?;
    if stride < row
        || stride
            .checked_mul(spec.height as usize - 1)
            .and_then(|n| n.checked_add(row))
            .is_none_or(|n| n > plane.len())
    {
        return Err(native_failure("thumbnail output rows outside mapped plane"));
    }
    if !copy {
        return Ok(Vec::new());
    }
    let mut output = Vec::with_capacity(row * spec.height as usize);
    for y in 0..spec.height as usize {
        output.extend_from_slice(&plane[y * stride..y * stride + row]);
    }
    if let Some(map) = player_video::hdr::ToneMap::of(&info, caps) {
        for pixel in output.as_chunks_mut::<3>().0 {
            *pixel = map
                .apply(pixel.map(|v| f32::from(v) / 255.0))
                .map(|v| (v * 255.0).round() as u8);
        }
    }
    Ok(output)
}
