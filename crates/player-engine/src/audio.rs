use crate::profiling::{Profiler, video_queue::VideoQueueProbes};
use crate::session::{
    AudioControl, AudioOutputMode, Discovery, NativeOutputs, OpenRequest, SessionError, TrackId,
    TransitionBudget, native, source_stamp,
};
use crate::{contracts::*, native_bus::NativeBus, native_epoch::Epoch};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as app;
pub(crate) mod container_start;
mod decode_source;
pub(crate) mod rate_transition;

mod ready_route;
pub(crate) mod retained_pcm;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
#[derive(Debug)]
pub struct CapturedAudio {
    pub key: DeliveryKey,
    pub segment_seqnum: u32,
    pub pts: Duration,
    pub duration: Duration,
    pub running_time: Duration,
    pub segment_start: Duration,
    pub rate: f64,
    pub applied_rate: f64,
    pub stream_time: Duration,
    pub samples: Vec<f32>,
}
pub(crate) struct AudioGraph {
    opening: Option<crate::opening_diagnostics::OpeningDiagnostic>,
    pub pipeline: gst::Pipeline,
    pub output: gst::Element,
    capture_sink: Option<app::AppSink>,
    tracks: HashMap<TrackId, (gst::Element, gst::Pad)>,
    master: Option<gst::Element>,
    pub(crate) retained_pcm: Option<Arc<retained_pcm::RetainedPcmPort>>,
    /// Why the smooth route was asked for but not built.
    pub(crate) sound_misfit: Option<String>,
    tempo: Mutex<Option<gst::Element>>,
    rate_transitions: Mutex<Option<Box<rate_transition::Kernel>>>,
    after_tempo: Option<gst::Element>,
    epoch: Epoch,
    video_probes: Option<VideoQueueProbes>,
    video_output: Option<gst::Element>,
    clock_policy: ClockMode,
    has_audio: bool,
    pub(crate) bus: NativeBus,
    prepared: Option<Arc<crate::prepared_audio::PreparedRoute>>,
    prepared_origin: Option<Arc<crate::prepared_audio::origin::Origin>>,
    prepared_sinks: Vec<gst::Pad>,
    typefind_hold: player_video::TypefindHold,
    held_gap: player_video::HeldGap,

    original_origin: Option<u64>,
}
fn element(factory: &str) -> Result<gst::Element, SessionError> {
    gst::ElementFactory::make(factory).build().map_err(native)
}
fn device_output(retain_pcm: bool) -> Result<gst::Element, SessionError> {
    if !retain_pcm {
        let sink = element("wasapi2sink")?;
        crate::sound_device::set_device(&sink);
        return Ok(sink);
    }
    smooth_output()
}
pub(crate) fn smooth_output() -> Result<gst::Element, SessionError> {
    // The long WASAPI2 ring can commit ordinary PCM beyond the whole ramp.
    // Keep the retained path on a single shared, device-clocked output.
    let sink = element("wasapisink")?;
    crate::sound_device::set_device(&sink);
    for (name, kind) in [
        ("exclusive", bool::static_type()),
        ("low-latency", bool::static_type()),
        ("use-audioclient3", bool::static_type()),
        ("buffer-time", i64::static_type()),
    ] {
        if sink
            .find_property(name)
            .is_none_or(|p| p.value_type() != kind)
        {
            return Err(native(format!("Missing shared WASAPI setting: {name}")));
        }
    }
    sink.set_property("exclusive", false);
    sink.set_property("low-latency", true);
    // With it the device would run at its shortest period, not at the usual 10 ms.
    sink.set_property("use-audioclient3", false);
    sink.set_property("buffer-time", 40_000i64);
    // This ring needs sound 22 ms early (measured, 2 x 10 ms) and its clock moves in 10 ms
    // steps. Playing 28 ms later makes "due" the last moment that is still in time, as in a
    // clocked capture. Only the sound moves: each speed step waits for a shown picture.
    // ponytail: fixed for 10 ms device periods, read it from the device if others turn up.
    sink.set_property("ts-offset", 28_000_000i64);
    Ok(sink)
}
/// A device takes only its own rate and channels. 48 kHz stereo passes through unchanged.
// ponytail: more than two speakers get GStreamer's own upmix, which is quieter in front. Set a
// mix-matrix if someone with such a device misses the level.
fn to_any_format(
    pipeline: &gst::Pipeline,
    source: &gst::Element,
) -> Result<gst::Element, SessionError> {
    let channels = element("audioconvert")?;
    let rate = element("audioresample")?;
    pipeline.add_many([&channels, &rate]).map_err(native)?;
    gst::Element::link_many([source, &channels, &rate]).map_err(native)?;
    Ok(rate)
}
fn scaletempo() -> Result<gst::Element, SessionError> {
    let element = element("scaletempo")?;
    Ok(element)
}
pub(crate) fn caps() -> gst::Caps {
    gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", 48000i32)
        .field("channels", 2i32)
        .build()
}
// Hard-clip the final F32 mix once per output, including its actual dry observation.
fn install_final_clip(format: &gst::Element) -> Result<(), SessionError> {
    format
        .static_pad("src")
        .ok_or_else(|| native("Missing output pad"))?
        .add_probe(gst::PadProbeType::BUFFER, |_, info| {
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let Ok(mut map) = buffer.make_mut().map_writable() else {
                return gst::PadProbeReturn::Drop;
            };
            for bytes in map.as_mut_slice().as_chunks_mut::<4>().0 {
                let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let value = if value.is_finite() {
                    value.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                bytes.copy_from_slice(&value.to_le_bytes());
            }
            gst::PadProbeReturn::Ok
        });
    Ok(())
}
fn collection_matches(expected: &[(String, String)], actual: &gst::StreamCollection) -> bool {
    actual.len() == expected.len()
        && actual.iter().zip(expected).all(|(stream, (id, caps))| {
            stream.stream_id().as_deref() == Some(id.as_str())
                && describes_the_same(caps, stream.caps().as_deref())
        })
}
/// Some containers, like MPEG-TS, tell a track's details only while they are read, so there may
/// be more of them than when the film was examined. None of those known then may differ.
fn describes_the_same(expected: &str, actual: Option<&gst::CapsRef>) -> bool {
    let Some(actual) = actual else {
        return expected.is_empty();
    };
    if actual.to_string() == expected {
        return true;
    }
    let Ok(expected) = expected.parse::<gst::Caps>() else {
        return false;
    };
    let (Some(expected), Some(actual)) = (expected.structure(0), actual.structure(0)) else {
        return false;
    };
    // MPEG-TS can only guess which of the two Dolby formats it has.
    let kind = |name: &str| name.replace("x-eac3", "x-ac3");
    kind(expected.name()) == kind(actual.name())
        && expected.iter().all(|(field, value)| {
            // How the parser packs the data says nothing about the track.
            field == "stream-format"
                || (actual.value(field))
                    .is_ok_and(|now| now.compare(value) == Some(std::cmp::Ordering::Equal))
        })
}
// Shared by the actual owner and controlled Native/POD regression. Native calls
// and bus priority retain their original order; health is lazy and Rust-only.
fn wait_for_native_state(
    pipeline: &gst::Pipeline,
    bus: &NativeBus,
    target: gst::State,
    budget: &TransitionBudget,
    check_health: impl Fn() -> Result<(), SessionError>,
) -> Result<(), SessionError> {
    loop {
        budget.check()?;
        let slice = budget.remaining()?.min(Duration::from_millis(25));
        let (result, current, pending) =
            pipeline.state(gst::ClockTime::from_nseconds(slice.as_nanos() as u64));
        // NULL is teardown of the previous epoch, including its latched
        // failure. That failure must not veto an explicit replacement retry.
        if target != gst::State::Null {
            let snapshot = bus.snapshot();
            budget.observe_native(target, current, pending, Some(&snapshot));
            result.map_err(native)?;
            AudioGraph::check_snapshot(snapshot)?;
            // READY is old-epoch quiescence before the existing ledger reset.
            // Only active/preroll targets admit new output from this queue.
            if matches!(target, gst::State::Paused | gst::State::Playing) {
                check_health()?;
            }
        } else {
            budget.observe_native(target, current, pending, None);
            result.map_err(native)?;
        }
        budget.check()?;
        if result != Ok(gst::StateChangeSuccess::Async)
            && current == target
            && pending == gst::State::VoidPending
        {
            return Ok(());
        }
    }
}

impl AudioGraph {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_av_controlled(
        request: &OpenRequest,
        discovery: &Discovery,
        protected_source: Option<&crate::subtitle_session::CaptionSource>,
        av: &AvSelection,
        outputs: &NativeOutputs,
        key: DeliveryKey,
        profiler: &Profiler,
        controls: &[AudioControl],
        budget: &TransitionBudget,
    ) -> Result<Self, SessionError> {
        Self::build_av_prepared_controlled(
            request,
            discovery,
            protected_source,
            av,
            outputs,
            key,
            profiler,
            controls,
            budget,
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_av_prepared_controlled(
        request: &OpenRequest,
        discovery: &Discovery,
        protected_source: Option<&crate::subtitle_session::CaptionSource>,
        av: &AvSelection,
        outputs: &NativeOutputs,
        key: DeliveryKey,
        profiler: &Profiler,
        controls: &[AudioControl],
        budget: &TransitionBudget,
        prepared: Option<Arc<crate::prepared_audio::PreparedRoute>>,
    ) -> Result<Self, SessionError> {
        Self::build_av_prepared_with_pcm_port(
            request,
            discovery,
            protected_source,
            av,
            outputs,
            key,
            profiler,
            controls,
            budget,
            prepared,
            false,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_av_prepared_with_pcm_port(
        request: &OpenRequest,
        discovery: &Discovery,
        protected_source: Option<&crate::subtitle_session::CaptionSource>,
        av: &AvSelection,
        outputs: &NativeOutputs,
        key: DeliveryKey,
        profiler: &Profiler,
        controls: &[AudioControl],
        budget: &TransitionBudget,
        prepared: Option<Arc<crate::prepared_audio::PreparedRoute>>,
        retain_pcm: bool,
    ) -> Result<Self, SessionError> {
        budget.stage("graph-build");
        budget.guard(budget.check())?;
        let capture = outputs.audio_mode != AudioOutputMode::NativeDevice;
        let has_audio = !request.enabled_audio.is_empty();
        let sound_misfit = (retain_pcm && has_audio)
            .then(|| crate::sound_device::misfit(&request.path, capture))
            .flatten();
        let retain_pcm = retain_pcm && sound_misfit.is_none();
        // wasapi2sink starts its clock only after 500 ms of sound, at 2x that is a whole second of
        // the file. By default the decoder holds the video back after its own delay of a few
        // pictures. Then no more sound comes either, and playback never starts. So it may read
        // ahead, up to two average seconds of a very dense file.
        let read_ahead = (has_audio && !capture && !retain_pcm).then(|| {
            let size = request.path.metadata().map_or(0, |m| m.len()) as f64;
            let seconds = discovery
                .info
                .duration
                .map_or(1., |d| d.as_secs_f64().max(1.));
            ((2. * size / seconds) as u32).clamp(32 << 20, 256 << 20)
        });
        let epoch = Epoch::new(key);
        let pipeline = gst::Pipeline::new();
        let typefind_hold = player_video::TypefindHold::new();

        // Session retains this existing lease and has validated its source.
        // Capture only the eligible IDs, never the lease or native owner.
        // Unprepared sessions retain ordinary native StreamStart handling.
        let container_ids: Option<Arc<[String]>> =
            protected_source.filter(|_| prepared.is_none()).map(|_| {
                discovery
                    .collection
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect()
            });

        let hold = typefind_hold.clone();
        let held_gap = player_video::HeldGap::default();
        let gaps = held_gap.clone();
        pipeline.connect_deep_element_added(move |_, sub_bin, element| {
            player_video::observe_decoder(element);
            gaps.watch(element);
            hold.observe(sub_bin, element);
            if let Some(container_ids) = &container_ids
                && let Some(state) = container_start::install(element, container_ids.clone())
            {
                let _ = state;
            }
            if element
                .factory()
                .is_some_and(|f| f.name() == "urisourcebin")
            {
                // Give decodebin3 one container input: separate parsed inputs
                // can detach at EOS while decoded outputs remain exposed.
                // Pinned 1.28.9 creates this child before activation but does
                // not expose the mode on its wrapper. Requalify on SDK updates.
                element.set_property("parse-streams", false);
            }
            if element
                .factory()
                .is_some_and(|f| matches!(f.name().as_str(), "queue" | "queue2" | "multiqueue"))
            {
                element.set_property("max-size-buffers", 400u32);
                element.set_property("max-size-bytes", 10 * 1024 * 1024u32);
                element.set_property("max-size-time", 5_000_000_000u64);
                if element.factory().is_some_and(|f| f.name() == "multiqueue") {
                    if let Some(bytes) = read_ahead {
                        element.set_property("use-interleave", false);
                        element.set_property("max-size-bytes", bytes);
                    }
                    element.set_property("extra-size-buffers", 0u32);
                    element.set_property("extra-size-bytes", 0u32);
                    element.set_property("extra-size-time", 0u64);
                }
            }
        });

        let source = budget.guard(element("uridecodebin3"))?;
        let path = budget.guard(request.path.canonicalize().map_err(native))?;
        let uri = budget.guard(crate::session::local_file_uri(&path))?;
        source.set_property("uri", uri.as_str());
        source.set_property("buffer-size", 2 * 1024 * 1024i32);
        source.set_property("buffer-duration", 5_000_000_000i64);
        if prepared.is_none() || av.video.is_some() {
            if prepared.is_some() && protected_source.is_some() {
                // The recorder comes first: it must see the starts that the guard drops.

                decode_source::guard_container(&source, discovery)?;
            }
            budget.guard(pipeline.add(&source).map_err(native))?;
        }
        let mut artifact_source = None;
        let mut prepared_origin = None;
        if let Some(route) = prepared.as_ref().filter(|_| has_audio) {
            let decoder = budget.guard(element("uridecodebin3"))?;
            let artifact_uri =
                budget.guard(crate::session::local_file_uri(route.pair.media.path()))?;
            decoder.set_property("uri", artifact_uri.as_str());
            decoder.set_property("buffer-size", 2 * 1024 * 1024i32);
            decoder.set_property("buffer-duration", 5_000_000_000i64);
            decode_source::guard_container(&decoder, &route.discovery)?;
            let origin = crate::prepared_audio::origin::Origin::new(
                route.manifest.source_origin,
                route.manifest.source_minus_prepared,
            );
            budget.guard(pipeline.add(&decoder).map_err(native))?;
            artifact_source = Some(decoder);
            prepared_origin = Some(origin);
        }
        let mut retained_pcm = None;
        let (mixer, master, tempo, convert, capture_sink, output) = if has_audio {
            let mixer = budget.guard(element("audiomixer"))?;
            mixer.set_property("output-buffer-duration", 10_000_000u64);
            let master = budget.guard(element("volume"))?;
            let tempo = budget.guard(scaletempo())?;
            let convert = budget.guard(element("audioconvert"))?;
            let format = budget.guard(element("capsfilter"))?;
            format.set_property("caps", caps());
            let capture_sink = capture.then(|| {
                app::AppSink::builder()
                    .caps(&caps())
                    .sync(outputs.audio_mode == AudioOutputMode::ClockedCapture)
                    .max_buffers(8)
                    .wait_on_eos(false)
                    .build()
            });
            // 1.28.9 appsink's max-time accounting counts the absolute seek origin
            // even for an empty queue after a flush. Buffer/byte bounds remain active.
            if let Some(sink) = &capture_sink {
                sink.set_property("max-bytes", 1024 * 1024u64);
            }
            // This feasibility target is Windows. Automatic audio sinks may silently
            // install a fakesink; a missing WASAPI endpoint must instead be observable.
            let output = if let Some(sink) = &capture_sink {
                sink.clone().upcast()
            } else {
                budget.guard(device_output(retain_pcm))?
            };
            budget.guard(
                pipeline
                    .add_many([&mixer, &master, &tempo, &convert, &format, &output])
                    .map_err(native),
            )?;
            let rate_input = if retain_pcm {
                budget.guard(mixer.link(&master).map_err(native))?;
                budget
                    .guard(gst::Element::link_many([&tempo, &convert, &format]).map_err(native))?;
                let port = budget.guard(retained_pcm::RetainedPcmPort::install(
                    &pipeline, &master, &tempo, &format, &output, &epoch,
                ))?;
                let upstream = port.rate_input.clone();
                retained_pcm = Some(Arc::new(port));
                upstream
            } else {
                budget.guard(
                    gst::Element::link_many([&mixer, &master, &tempo, &convert, &format])
                        .map_err(native),
                )?;
                let last = if capture {
                    format.clone()
                } else {
                    budget.guard(to_any_format(&pipeline, &format))?
                };
                budget.guard(last.link(&output).map_err(native))?;
                master
            };
            budget.guard(install_final_clip(&format))?;
            (
                Some(mixer),
                Some(rate_input),
                Some(tempo),
                Some(convert),
                capture_sink,
                output,
            )
        } else {
            (
                None,
                None,
                None,
                None,
                None,
                budget.guard(
                    outputs
                        .video
                        .clone()
                        .ok_or_else(|| native("No selected output")),
                )?,
            )
        };
        let mut video_branch = None;
        let mut video_probes = None;
        if let Some(video) = &outputs.video {
            let queue = budget.guard(element("queue"))?;
            let convert = budget.guard(element("videoconvert"))?;
            // ponytail: fixed bound of 4 line threads. One thread converts 1440p90
            // NV12->RGBA at ~129 fps, so any concurrent CPU work drops video below
            // real time; 4 reach ~273 fps (decoder ceiling ~287). Revisit with GPU
            // conversion if CPU upload is replaced.
            if convert.find_property("n-threads").is_some() {
                let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
                convert.set_property("n-threads", threads as u32);
            }
            budget.guard(pipeline.add_many([&queue, &convert, video]).map_err(native))?;
            queue.set_property("max-size-buffers", 8u32);
            queue.set_property("max-size-bytes", 16 * 1024 * 1024u32);
            queue.set_property("max-size-time", 250_000_000u64);
            budget.guard(gst::Element::link_many([&queue, &convert, video]).map_err(native))?;
            video_probes = budget.guard(VideoQueueProbes::install(&queue, profiler))?;
            budget.guard(epoch.attach(video))?;
            video_branch = Some(queue);
        }
        if has_audio {
            budget.guard(epoch.attach(&output))?;
        }
        let mut bus_outputs = vec![output.clone()];
        if let Some(video) = &outputs.video {
            bus_outputs.push(video.clone());
        }
        let bus = NativeBus::install(&pipeline, bus_outputs);
        let mut tracks = HashMap::new();
        let mut branches = HashMap::new();
        let mut original_branches = HashMap::new();
        let mut prepared_sinks = Vec::with_capacity(request.enabled_audio.len().min(128));
        for id in &request.enabled_audio {
            let raw = if let Some(route) = &prepared {
                route.raw_id(id)?
            } else {
                budget
                    .guard(
                        discovery
                            .ids
                            .iter()
                            .find(|(public, _)| public == id)
                            .ok_or_else(|| SessionError::TrackMismatch(id.clone())),
                    )?
                    .1
                    .clone()
            };
            let queue = budget.guard(element("queue"))?;
            let convert = budget.guard(element("audioconvert"))?;
            let resample = budget.guard(element("audioresample"))?;
            let format = budget.guard(element("capsfilter"))?;
            format.set_property("caps", caps());
            let volume = budget.guard(element("volume"))?;
            budget.guard(
                pipeline
                    .add_many([&queue, &convert, &resample, &format, &volume])
                    .map_err(native),
            )?;
            // Insertion applies deep-element-added defaults first. Override them
            // afterward so decoded branches retain their smaller effective budget.
            queue.set_property("max-size-buffers", 32u32);
            queue.set_property("max-size-bytes", 1024 * 1024u32);
            queue.set_property("max-size-time", 250_000_000u64);
            budget.guard(
                gst::Element::link_many([
                    &queue,
                    &convert,
                    &resample,
                    &format,
                    &volume,
                    mixer.as_ref().expect("selected audio mixer"),
                ])
                .map_err(native),
            )?;
            if let Some(origin) = &prepared_origin {
                let sink = queue
                    .static_pad("sink")
                    .ok_or_else(|| native("Prepared branch has no sink pad"))?;
                origin.install(&sink)?;
                prepared_sinks.push(sink);
            }
            // A decoded buffer can span several mix intervals. Keep the branch
            // for diagnostics, but apply gain on its specific mixer input.
            let pad = volume
                .static_pad("src")
                .and_then(|source| source.peer())
                .ok_or_else(|| native("Missing audio mixer input"))?;
            for (name, kind) in [
                ("mute", bool::static_type()),
                ("volume", f64::static_type()),
            ] {
                if pad.find_property(name).is_none_or(|p| {
                    p.value_type() != kind || !p.flags().contains(gst::glib::ParamFlags::WRITABLE)
                }) {
                    return Err(native(format!("Missing mixer input control: {name}")));
                }
            }
            let range = pad.find_property("volume").and_then(|spec| {
                spec.downcast_ref::<gst::glib::ParamSpecDouble>()
                    .map(|v| (v.minimum(), v.maximum()))
            });
            if !matches!(range, Some((min, max)) if min <= 0.0 && max >= 1.5) {
                return Err(native(
                    "Mixer input cannot represent the full track gain range",
                ));
            }
            tracks.insert(id.clone(), (volume, pad));
            branches.insert(raw, queue);
        }
        if let (Some(id), Some(queue)) = (&av.video, video_branch) {
            let raw = budget
                .guard(
                    discovery
                        .ids
                        .iter()
                        .find(|(public, _)| public == id)
                        .ok_or_else(|| SessionError::TrackMismatch(id.clone())),
                )?
                .1
                .clone();
            if prepared.is_some() {
                original_branches.insert(raw, queue);
            } else {
                branches.insert(raw, queue);
            }
        }
        let mut sources = Vec::with_capacity(2);
        if let Some(route) = &prepared {
            if let Some(video) = &av.video {
                sources.push(decode_source::Wiring::install(
                    &source,
                    discovery,
                    original_branches,
                    video.clone(),
                ));
            }
            if let Some(decoder) = &artifact_source {
                sources.push(decode_source::Wiring::install(
                    decoder,
                    &route.discovery,
                    branches,
                    request
                        .enabled_audio
                        .first()
                        .expect("selected prepared audio")
                        .clone(),
                ));
            }
        } else {
            sources.push(decode_source::Wiring::install(
                &source,
                discovery,
                branches,
                request
                    .enabled_audio
                    .first()
                    .or(av.video.as_ref())
                    .expect("selected source stream")
                    .clone(),
            ));
        }
        // Native output provides the pipeline clock if available; capture explicitly
        // uses SystemClock. Device failure stops the graph before explicit retry.
        if capture || !has_audio {
            pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        }
        let mut graph = Self {
            opening: budget.diagnostic.clone(),
            pipeline,
            output,
            capture_sink,
            retained_pcm,
            sound_misfit,
            tracks,
            master,
            tempo: Mutex::new(tempo),
            rate_transitions: Mutex::new(None),
            after_tempo: convert,
            epoch,
            video_probes,
            video_output: outputs.video.clone(),
            clock_policy: if capture {
                ClockMode::ControlledCapture
            } else {
                ClockMode::SystemFallback
            },
            has_audio,
            bus,
            prepared,
            prepared_origin,
            prepared_sinks,
            typefind_hold,
            held_gap,

            original_origin: None,
        };
        // Install retained DSP before ANY preroll, including disabled controls
        // whose native branch is absent. No default-gain PCM can escape startup.
        for control in controls {
            if control
                .track
                .as_ref()
                .is_none_or(|id| graph.tracks.contains_key(id))
                && graph.has_audio
            {
                graph.set_audio(control)?;
            }
        }
        if graph.retained_pcm.is_some() {
            rate_transition::install_before_start(&graph)?;
        }
        budget.stage("graph-preroll-set-paused");
        graph.set_state(gst::State::Paused)?;
        budget.stage("graph-preroll-wait-paused");
        graph.wait_for_state_controlled(gst::State::Paused, budget)?;
        budget.stage("graph-collection");
        for source in sources {
            source.validate(&graph, budget)?;
        }
        graph.original_origin = crate::prepared_audio::origin::native_origin_for_uri(
            &graph.pipeline,
            "uridecodebin3",
            Some(uri.as_str()),
        );
        if let Some(route) = &graph.prepared
            && av.video.is_some()
        {
            let video_origin = crate::prepared_audio::origin::native_video_origin_for_uri(
                &graph.pipeline,
                "uridecodebin3",
                Some(uri.as_str()),
            );
            if discovery.native_video_origin.is_none()
                || video_origin != discovery.native_video_origin
            {
                let prepared_uri = crate::session::local_file_uri(route.pair.media.path())?;
                let evidence = crate::prepared_audio::origin::describe_segments(
                    &graph.pipeline,
                    uri.as_str(),
                    prepared_uri.as_str(),
                );
                return Err(crate::session::SessionError::InvalidControl(format!(
                    "Activated prepared graph did not retain the original native video origin: observed={video_origin:?} expected={:?} audio_origin={} artifact_origin={}; {evidence}",
                    discovery.native_video_origin,
                    route.manifest.source_origin,
                    route.manifest.prepared_origin,
                )));
            }
        }
        if source_stamp(&path)? != discovery.source_stamp {
            return Err(SessionError::TrackMismatch(
                request
                    .enabled_audio
                    .first()
                    .or(av.video.as_ref())
                    .expect("selected stream")
                    .clone(),
            ));
        }
        if let Some(route) = &graph.prepared {
            route
                .pair
                .source
                .check_fresh()
                .map_err(|_| native("Prepared original source changed"))?;
            if source_stamp(route.pair.media.path())? != route.discovery.source_stamp {
                return Err(native("Prepared immutable artifact changed"));
            }
        }
        if let Some(origin) = &graph.prepared_origin {
            origin.verify_forwarded(&graph.prepared_sinks)?;
        }
        graph.check_error()?;
        budget.check()?;
        if !capture && has_audio {
            if let Some(clock) = graph.output.provide_clock() {
                graph.pipeline.use_clock(Some(&clock));
                graph.clock_policy = ClockMode::AudioOutput;
            } else {
                graph.pipeline.use_clock(Some(&gst::SystemClock::obtain()));
            }
        }
        Ok(graph)
    }
    pub(crate) fn finish_opening_diagnostic(&mut self) {
        self.opening = None;
    }
    pub(crate) fn original_media_origin(&self) -> Option<u64> {
        self.original_origin
    }
    /// Re-read this graph after selection/seek; an initial cached scalar cannot
    /// conceal a missing or conflicting current selected source segment.
    pub(crate) fn verify_original_audio_origin(
        &self,
        request: &OpenRequest,
        discovery: &Discovery,
        expected: u64,
    ) -> Result<(), SessionError> {
        if request.enabled_audio.is_empty() {
            if self.has_audio || !self.tracks.is_empty() || !self.prepared_sinks.is_empty() {
                return Err(SessionError::InvalidControl(
                    "Audio None graph still has selected audio".into(),
                ));
            }
            return Ok(());
        }
        if !self.has_audio
            || self.tracks.len() != request.enabled_audio.len()
            || request
                .enabled_audio
                .iter()
                .any(|id| !self.tracks.contains_key(id))
        {
            return Err(SessionError::InvalidControl(
                "Current audio graph selection changed".into(),
            ));
        }
        if let Some(route) = &self.prepared {
            if route.manifest.source_origin != expected
                || self.prepared_sinks.len() != request.enabled_audio.len()
                || request
                    .enabled_audio
                    .iter()
                    .any(|id| !route.manifest.tracks.iter().any(|track| &track.id == id))
            {
                return Err(SessionError::InvalidControl(
                    "Current prepared audio origin or selected sink inventory changed".into(),
                ));
            }
            return self
                .prepared_origin
                .as_ref()
                .ok_or_else(|| {
                    SessionError::InvalidControl("Current prepared origin missing".into())
                })?
                .verify_forwarded(&self.prepared_sinks);
        }
        let ids: Vec<String> = request
            .enabled_audio
            .iter()
            .map(|id| {
                discovery.info.tracks.iter().find(|track| {
                    &track.id == id && track.kind == crate::session::TrackKind::Audio
                })?;
                discovery
                    .ids
                    .iter()
                    .find(|(track, _)| track == id)
                    .map(|(_, raw)| raw.clone())
            })
            .collect::<Option<_>>()
            .ok_or_else(|| {
                SessionError::InvalidControl("Current original audio IDs unavailable".into())
            })?;
        let path = request.path.canonicalize().map_err(native)?;
        let uri = crate::session::local_file_uri(&path)?;
        let observed = crate::prepared_audio::origin::native_origin_for_selected(
            &self.pipeline,
            "uridecodebin3",
            Some(uri.as_str()),
            &ids,
        );
        if observed != Some(expected) {
            return Err(SessionError::InvalidControl(format!(
                "Current original audio pads differ from protected discovery origin: observed={observed:?} expected={expected} initial_graph_origin={:?}",
                self.original_media_origin(),
            )));
        }
        Ok(())
    }

    pub fn set_audio(&self, control: &AudioControl) -> Result<(), SessionError> {
        let volume: &gst::Object = if let Some(id) = &control.track {
            self.tracks
                .get(id)
                .map(|(_, pad)| pad.upcast_ref())
                .ok_or_else(|| SessionError::TrackMismatch(id.clone()))?
        } else {
            let master = self.master.as_ref();
            let master = self.retained_pcm.as_ref().map(|p| &p.volume).or(master);
            master
                .ok_or_else(|| SessionError::InvalidControl("no audio selected".into()))?
                .upcast_ref()
        };
        // Streaming can observe each write. Mute before changing gain and
        // restore the requested gain before making the output audible.
        if control.muted {
            volume.set_property("mute", true);
            volume.set_property("volume", control.gain);
        } else {
            volume.set_property("volume", control.gain);
            volume.set_property("mute", false);
        }
        Ok(())
    }
    pub fn set_state(&self, state: gst::State) -> Result<(), SessionError> {
        if state != gst::State::Playing
            && let Some(port) = &self.retained_pcm
        {
            port.invalidate(state)?;
        }
        let changed = self
            .typefind_hold
            .state_change(|| self.pipeline.set_state(state));
        changed.map_err(native)?;
        Ok(())
    }
    /// A pause is over when every output has something to show. Past the last picture there is
    /// nothing, and Play alone would wait for that pause to end.
    pub(crate) fn pause_is_stuck(&self) -> bool {
        use gst::{State, StateChangeSuccess::Async};
        let state = self.pipeline.state(gst::ClockTime::from_mseconds(100));
        // While reading has only stalled, no output is ready.
        let one_ready = [Some(&self.output), self.video_output.as_ref()]
            .into_iter()
            .flatten()
            .any(|output| output.current_state() == State::Paused);
        matches!(state, (Ok(Async), State::Playing, State::Paused)) && one_ready
    }
    pub fn position(&self) -> Option<Duration> {
        // The pipeline answers with the latest output, and one whose track has ended can report
        // the end of the file. Follow the sound until it has ended itself.
        let sound = self.has_audio
            && (self.output.static_pad("sink"))
                .is_some_and(|p| p.sticky_event::<gst::event::Eos>(0).is_none());
        sound
            .then(|| self.output.query_position::<gst::ClockTime>())
            .flatten()
            .or_else(|| self.pipeline.query_position())
            .map(|v| Duration::from_nanos(v.nseconds()))
    }
    pub(crate) fn wait_for_state_controlled(
        &self,
        target: gst::State,
        budget: &TransitionBudget,
    ) -> Result<(), SessionError> {
        let result = wait_for_native_state(&self.pipeline, &self.bus, target, budget, || {
            self.held_gap.send();
            Ok(())
        });
        if result.is_err() && self.prepared.is_some() {
            budget.freeze_diagnostic();
            let trace = budget
                .diagnostic
                .as_ref()
                .map(|trace| trace.describe())
                .unwrap_or_else(|| "diagnostic=unavailable".into());
            let origin = self
                .prepared_origin
                .as_ref()
                .map(|origin| origin.describe_forwarded(&self.prepared_sinks))
                .unwrap_or_else(|| "prepared-origin=none".into());
            eprintln!(
                "prepared transition state failure target={target:?} current={:?} pending={:?}; {trace}; {origin}",
                self.pipeline.current_state(),
                self.pipeline.pending_state()
            );
        }
        result
    }
    /// Whether a jump can flush the open file instead of closing and reopening it.
    fn stays_open_for_seek(&self, rate: f64) -> Result<bool, SessionError> {
        if let Some(port) = &self.retained_pcm
            // Below 1x the source starts through a branch that has to be paused first.
            && rate >= 1.
            && port.can_flush()?
            && matches!(
                self.pipeline.state(gst::ClockTime::ZERO),
                (
                    Ok(gst::StateChangeSuccess::Success | gst::StateChangeSuccess::NoPreroll),
                    gst::State::Paused | gst::State::Playing,
                    gst::State::VoidPending
                )
            )
        {
            return rate_transition::keep_processor(self);
        }
        Ok(false)
    }
    /// A jump while playing does not wait for its first picture. Decoding from the last complete
    /// one can take most of a second, and the sound is there in 5 ms.
    ///
    /// Changing this takes a lock that a playing output can hold until its picture is fetched, by
    /// the thread that calls this. So call it for all outputs only while they are `paused`, before
    /// that it is for those that drop pictures instead of blocking. The first picture switches the
    /// waiting on again, on the output's own thread.
    fn start_without_picture(&self, paused: bool) {
        let Some(video) = &self.video_output else {
            return;
        };
        let mut outputs = vec![video.clone()];
        if let Some(bin) = video.downcast_ref::<gst::Bin>() {
            outputs.extend(bin.iterate_recurse().into_iter().flatten());
        }
        for output in outputs {
            let waits = output.find_property("async").is_some() && output.property("async");
            let drops = (output.downcast_ref::<app::AppSink>())
                .is_some_and(|sink| sink.leaky_type() != app::AppLeakyType::None);
            if !paused && !drops {
                continue;
            }
            if let (true, Some(pad)) = (waits, output.static_pad("sink")) {
                output.set_property("async", false);
                pad.add_probe(gst::PadProbeType::BUFFER, |pad, _| {
                    if let Some(output) = pad.parent_element() {
                        output.set_property("async", true);
                    }
                    gst::PadProbeReturn::Remove
                });
            }
        }
    }
    pub(crate) fn seek_controlled(
        &self,
        rate: f64,
        position: Duration,
        key: DeliveryKey,
        resume_playback: bool,
        budget: &TransitionBudget,
    ) -> Result<(), SessionError> {
        rate_transition::cancel(Some(self))?;
        let observed;
        let observe_retained = self.retained_pcm.is_some();
        let budget = if self.prepared.is_some() || observe_retained {
            observed = budget.observed("prepared-seek");
            &observed
        } else {
            budget
        };
        let mut attempted_seq = None;
        let result = (|| {
            budget.guard(budget.check())?;
            let nanos = budget.guard(u64::try_from(position.as_nanos()).map_err(native))?;
            let seqnum = gst::Seqnum::next();
            attempted_seq = Some(seqnum);
            budget.guard(self.epoch.begin(key, seqnum))?;
            // Native 1.28.9 scaletempo preserves overlap/queued PCM on FLUSH_STOP.
            // Quiesce all streaming before replacing it; changing only timestamps
            // would mislabel old audio as the new segment. Retain the same pipeline.
            // The retained output needs none of that at an unchanged speed. Its own flush
            // clears the sound, so the file stays open and is not read from its start again.
            let reopen = !budget.guard(self.stays_open_for_seek(rate))?;
            if reopen {
                // A reopened file starts at zero before it gets the jump.
                if let Some(origin) = &self.prepared_origin {
                    origin.preroll()?;
                }
                budget.stage("seek-set-ready");
                budget.guard(self.set_state(gst::State::Ready))?;
                budget.stage("seek-wait-ready");
                budget.guard(self.wait_for_state_controlled(gst::State::Ready, budget))?;
            }
            // Old streaming callbacks can post their EOS while READY teardown is
            // in progress. Clear it only after they are quiescent, before any new
            // preroll/target segment can legitimately post current-epoch EOS.
            self.bus.reset_eos();
            if reopen
                && self.has_audio
                && !budget.guard(rate_transition::reset_processor(self, rate))?
            {
                budget.stage("seek-tempo-lock");
                let mut stored = budget.guard(self.tempo.lock().map_err(native))?;
                let tempo = stored.as_ref().expect("audio tempo");
                let master = self.master.as_ref().expect("audio master");
                let after = self.after_tempo.as_ref().expect("audio converter");
                budget.stage("seek-tempo-set-null");
                budget.guard(tempo.set_state(gst::State::Null).map_err(native))?;
                budget.stage("seek-tempo-unlink");
                master.unlink(tempo);
                budget.stage("seek-tempo-unlink-output");
                tempo.unlink(after);
                budget.stage("seek-tempo-remove");
                budget.guard(self.pipeline.remove(tempo).map_err(native))?;
                budget.stage("seek-tempo-create");
                let fresh = budget.guard(scaletempo())?;
                budget.stage("seek-tempo-add");
                budget.guard(self.pipeline.add(&fresh).map_err(native))?;
                budget.stage("seek-tempo-link");
                budget.guard(gst::Element::link_many([master, &fresh, after]).map_err(native))?;
                *stored = Some(fresh);
            }
            budget.stage("seek-set-paused");
            let sound_first = resume_playback && self.has_audio;
            if sound_first && !reopen {
                // During a smooth speed its next picture comes from this thread, so none would come.
                self.start_without_picture(false);
            }
            budget.guard(self.set_state(gst::State::Paused))?;
            // Pausing ends with the next sound, which may never come. The jump's flush ends it.
            if reopen {
                budget.stage("seek-wait-paused");
                budget.guard(self.wait_for_state_controlled(gst::State::Paused, budget))?;
            }
            if sound_first {
                // An output between two pictures ends its pause with the next one. If the flush
                // comes first, that is the one after the jump, and the sound would wait for it.
                let _ = self.pipeline.state(gst::ClockTime::from_mseconds(60));
                self.start_without_picture(true);
            }
            if !reopen {
                rate_transition::retune_processor(self, rate)?;
            }
            let event = gst::event::Seek::builder(
                rate,
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::SeekType::Set,
                gst::ClockTime::from_nseconds(nanos),
                gst::SeekType::None,
                gst::ClockTime::NONE,
            )
            .seqnum(seqnum)
            .build();
            // The audio aggregator must see the seek before the shared source's
            // flush arrives through video. Pipeline sink-order broadcast can send
            // video first, making GstAggregator mistake its own later seek for a
            // duplicate and retain rate 1. Route upstream through the audio output;
            // the one demuxer still seeks every selected stream in this graph.
            let monitor = self
                .retained_pcm
                .as_ref()
                .map(|port| port.begin_slow_preroll(rate))
                .transpose()?
                .flatten();
            budget.stage("seek-send");
            if let Some(origin) = &self.prepared_origin {
                origin.seek(seqnum, nanos)?;
            }
            let accepted = match rate_transition::forward_source_seek(self, &event)? {
                Some(accepted) => accepted,
                None if self.retained_pcm.is_some() => self
                    .retained_pcm
                    .as_ref()
                    .expect("guarded retained graph")
                    .seek_original(&event),
                None => self.output.send_event(event.clone()),
            };
            if !accepted {
                return budget.guard(Err(native("Native seek rejected")));
            }
            if self.prepared_origin.is_some()
                && let Some(video) = &self.video_output
                && !video.send_event(event)
            {
                return budget.guard(Err(native("Original video seek rejected")));
            }
            budget.stage("seek-completion");
            budget.guard(self.wait_for_state_controlled(gst::State::Paused, budget))?;
            if !reopen {
                // The place before may have reached its end until the flush. Paused outputs do not.
                self.bus.reset_eos();
            }
            if let Some(monitor) = monitor {
                monitor.restore()?;
            }
            if let Some(origin) = &self.prepared_origin {
                origin.verify_forwarded(&self.prepared_sinks)?;
            }
            // Native current state can still be PLAYING while an accepted Pause is
            // pending. Only the serialized session owner supplies playback intent.
            if resume_playback {
                budget.guard(budget.check())?;
                budget.guard(self.set_state(gst::State::Playing))?;
            }
            budget.guard(budget.check())?;
            Ok(())
        })();
        if result.is_err() && (self.prepared.is_some() || observe_retained) {
            budget.freeze_diagnostic();
            let trace = budget
                .diagnostic
                .as_ref()
                .map(|trace| trace.describe())
                .unwrap_or_else(|| "diagnostic=unavailable".into());
            eprintln!(
                "prepared seek failure key={key:?} position_ns={} rate={rate} attempted_seq={attempted_seq:?} error={result:?}; {trace}",
                position.as_nanos()
            );
        }
        result
    }
    pub fn clock_mode(&self) -> ClockMode {
        self.clock_policy
    }
    pub fn service_bus(&self) -> Result<(), SessionError> {
        let (latency, clock_lost) = self.bus.take_service();
        if latency {
            self.pipeline.recalculate_latency().map_err(native)?;
        }
        if clock_lost {
            let previous = self.pipeline.current_state();
            self.set_state(gst::State::Paused)?;
            if previous == gst::State::Playing {
                self.set_state(gst::State::Playing)?;
            }
        }
        Ok(())
    }
    fn check_error(&self) -> Result<(), SessionError> {
        if let Some(origin) = &self.prepared_origin {
            origin.check(false)?;
        }
        Self::check_snapshot(self.bus.snapshot())
    }
    fn check_snapshot(snapshot: crate::native_bus::NativeBusSnapshot) -> Result<(), SessionError> {
        if let Some(error) = snapshot.error {
            return Err(native(error));
        }
        if let Some(error) = snapshot.overflow {
            return Err(SessionError::MetadataOverflow(error));
        }
        Ok(())
    }
    pub fn capture(&self, timeout: Duration) -> Result<Option<CapturedAudio>, SessionError> {
        let sink = self.capture_sink.as_ref().ok_or_else(|| {
            SessionError::InvalidControl("native output is not a capture sink".into())
        })?;
        let timeout =
            gst::ClockTime::from_nseconds(u64::try_from(timeout.as_nanos()).map_err(native)?);
        let Some(sample) = sink.try_pull_sample(timeout) else {
            self.check_error()?;
            return if sink.is_eos() {
                Ok(None)
            } else {
                Err(SessionError::Timeout)
            };
        };
        let buffer = sample
            .buffer()
            .ok_or_else(|| native("Sample has no buffer"))?;
        let pts = buffer.pts().ok_or_else(|| native("Audio has no PTS"))?;
        let segment = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .ok_or_else(|| native("Audio has no TIME segment"))?;
        let map = buffer.map_readable().map_err(native)?;
        let samples = map
            .as_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let stamp = crate::native_epoch::sample_stamp(&sample)
            .ok_or_else(|| native("Audio missing native epoch stamp"))?;
        Ok(Some(CapturedAudio {
            key: stamp.key,
            segment_seqnum: stamp.segment_seqnum,
            pts: Duration::from_nanos(pts.nseconds()),
            duration: Duration::from_nanos(
                buffer
                    .duration()
                    .ok_or_else(|| native("Audio has no duration"))?
                    .nseconds(),
            ),
            running_time: Duration::from_nanos(
                segment
                    .to_running_time(pts)
                    .ok_or_else(|| native("PTS outside segment"))?
                    .nseconds(),
            ),
            segment_start: Duration::from_nanos(
                segment
                    .start()
                    .ok_or_else(|| native("Segment has no start"))?
                    .nseconds(),
            ),
            rate: segment.rate(),
            applied_rate: segment.applied_rate(),
            stream_time: Duration::from_nanos(
                segment
                    .to_stream_time(pts)
                    .ok_or_else(|| native("PTS outside stream segment"))?
                    .nseconds(),
            ),
            samples,
        }))
    }
}
impl Drop for AudioGraph {
    fn drop(&mut self) {
        if let Some(port) = self.retained_pcm.take() {
            port.close();
        }

        rate_transition::detach(self);
        if let Some(opening) = &self.opening {
            opening.finish();
        }
        self.typefind_hold.close(&self.pipeline);
        let _ = self.pipeline.set_state(gst::State::Null);
        self.epoch.detach();
        if let Some(probes) = &mut self.video_probes {
            probes.detach();
        }
        // The owner retains this exact sink across selection/recovery. Detach it
        // after quiescence so a replacement cannot accidentally share a parent.
        if let Some(video) = &self.video_output {
            let _ = self.pipeline.remove(video);
        }
    }
}
