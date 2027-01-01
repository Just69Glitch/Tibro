//! What is in a file: its streams, before anything plays.
use super::*;

pub(crate) fn source_stamp(path: &Path) -> Result<u64, SessionError> {
    let metadata = path.metadata().map_err(native)?;
    let mut signature = std::hash::DefaultHasher::new();
    path.hash(&mut signature);
    metadata.len().hash(&mut signature);
    metadata
        .modified()
        .map_err(native)?
        .duration_since(UNIX_EPOCH)
        .map_err(native)?
        .as_nanos()
        .hash(&mut signature);
    Ok(signature.finish())
}

pub fn local_file_uri(path: &Path) -> Result<gst::glib::GString, SessionError> {
    #[cfg(windows)]
    {
        let text = path
            .to_str()
            .ok_or_else(|| native("Native source path must be Unicode"))?;
        if text.contains('\0') {
            return Err(native("Native source path contains NUL"));
        }
        // glib-rs Path translation strips the Windows extended-length prefix.
        // Escape the canonical spelling as text so filesrc receives the same
        // protected path, including verbatim drive/UNC semantics, at any length.
        if text.starts_with(r"\\?\") {
            let escaped = gst::glib::uri_escape_string(text.replace('\\', "/"), Some("/:"), false);
            return Ok(format!("file://{escaped}").into());
        }
    }
    gst::glib::filename_to_uri(path, None).map_err(native)
}

pub(crate) fn discover(path: &Path) -> Result<Discovery, SessionError> {
    discover_controlled(path, &TransitionBudget::new(None, None))
}

pub(crate) fn discover_controlled(
    path: &Path,
    budget: &TransitionBudget,
) -> Result<Discovery, SessionError> {
    discover_observing(path, budget, |_, _| {})
}

pub(crate) fn discover_observing(
    path: &Path,
    budget: &TransitionBudget,
    observe: impl FnOnce(&gst::Pipeline, &[gst::Stream]),
) -> Result<Discovery, SessionError> {
    budget.stage("discovery-init");
    budget.guard(budget.check())?;
    budget.guard(player_video::init().map_err(native))?;
    budget.guard(budget.check())?;
    let path = budget.guard(path.canonicalize().map_err(native))?;
    budget.guard(budget.check())?;
    let stamp = budget.guard(source_stamp(&path))?;
    let uri = budget.guard(local_file_uri(&path))?;
    budget.guard(budget.check())?;
    let pipeline = gst::Pipeline::new();
    budget.stage("discovery-source-build");
    let source = budget.guard(
        gst::ElementFactory::make("urisourcebin")
            .property("uri", uri.as_str())
            .property("parse-streams", true)
            .property("buffer-size", 2 * 1024 * 1024i32)
            .property("buffer-duration", 250_000_000i64)
            .build()
            .map_err(native),
    )?;
    let pads = connect_discovery_pads(&pipeline, &source);
    let typefind_hold = player_video::TypefindHold::new();
    let hold = typefind_hold.clone();
    pipeline.connect_deep_element_added(move |_, sub_bin, element| hold.observe(sub_bin, element));

    budget.stage("discovery-source-add");
    let added = budget.guard(pipeline.add(&source).map_err(native));

    added?;
    let mut native_origin = None;
    let mut native_video_origin = None;
    let result = (|| {
        pads.check(budget)?;
        budget.stage("discovery-set-paused");
        budget
            .native_call(
                crate::opening_diagnostics::NativeCall::DiscoveryPaused,
                || typefind_hold.state_change(|| pipeline.set_state(gst::State::Paused)),
            )
            .map_err(native)?;

        let collection = collect_discovery(&pipeline, &pads, budget)?;
        native_origin = crate::prepared_audio::origin::native_origin_for_streams(
            &pipeline,
            "urisourcebin",
            &collection.0,
            gst::StreamType::AUDIO,
        );
        native_video_origin = crate::prepared_audio::origin::native_origin_for_streams(
            &pipeline,
            "urisourcebin",
            &collection.0,
            gst::StreamType::VIDEO,
        );
        observe(&pipeline, &collection.0);
        Ok::<_, SessionError>(collection)
    })();
    if result.is_err() {
        budget.freeze_diagnostic();
    }
    // Always quiesce discovery on success, timeout, invalidation or overflow.
    // Native state entry points themselves cannot be forcibly interrupted.
    let stopped = budget
        .native_call(
            crate::opening_diagnostics::NativeCall::DiscoveryNull,
            || {
                typefind_hold.close(&pipeline);
                pipeline.set_state(gst::State::Null)
            },
        )
        .map_err(native);
    let (streams, duration) = result?;
    budget.guard(stopped)?;
    budget.guard(pads.check(budget))?;
    if budget.guard(source_stamp(&path))? != stamp {
        return budget.guard(Err(native("Source changed while probing")));
    }
    let mut discovery = budget.guard(describe_streams(stamp, streams, duration))?;

    discovery.native_origin = native_origin;
    discovery.native_video_origin = native_video_origin;
    budget.guard(budget.check())?;
    Ok(discovery)
}

#[derive(Default)]
pub(super) struct DiscoveryPadState {
    pub(super) reserved: AtomicUsize,
    pub(super) overflow: AtomicBool,
    pub(super) failed: AtomicBool,
}

pub(super) struct DiscoveryPads {
    pub(super) ready: std::sync::mpsc::Receiver<()>,
    pub(super) state: Arc<DiscoveryPadState>,
}

impl DiscoveryPads {
    pub(super) fn check(&self, budget: &TransitionBudget) -> Result<(), SessionError> {
        budget.check()?;
        if self.state.overflow.load(Ordering::Acquire) {
            return Err(native("Source exceeds 128-stream feasibility limit"));
        }
        if self.state.failed.load(Ordering::Acquire) {
            return Err(native("Discovery pad sink setup failed"));
        }
        Ok(())
    }
}

// Retain A/V and unknown-pad preroll; only identified sparse subtitle metadata
// may avoid waiting for a first cue. Classification never admits a renderer format.
pub(super) fn discovery_sink_async(
    stream_type: Option<gst::StreamType>,
    caps: Option<&gst::CapsRef>,
) -> bool {
    if stream_type
        .is_some_and(|kind| kind.intersects(gst::StreamType::AUDIO | gst::StreamType::VIDEO))
    {
        return true;
    }
    let Some(caps) = caps.filter(|caps| caps.size() == 1 && caps.is_fixed()) else {
        return true;
    };
    let structure = caps.structure(0).unwrap();
    let name = structure.name().as_str();
    // A contradictory audio/video CAPS event must never bypass its preroll.
    if name.starts_with("audio/") || name.starts_with("video/") {
        return true;
    }
    match stream_type {
        Some(kind) if kind == gst::StreamType::TEXT => false,
        kind if kind.is_none_or(|kind| kind == gst::StreamType::UNKNOWN) => {
            let known_text = matches!(name, "application/x-ass" | "application/x-ssa")
                || (name == "text/x-raw"
                    && matches!(
                        structure.get::<String>("format").ok().as_deref(),
                        Some("utf8" | "pango-markup")
                    ));
            !known_text
        }
        _ => true,
    }
}

// Some demuxers drop initial empty UTF8 samples while A/V is already paused.
// Certify only the actual sparse UTF8 protocol; queries and CAPS alone are not
// readiness, and every other sparse format retains the existing data route.
pub(super) fn discovery_sparse_utf8_segment(pad: &gst::Pad, segment: &gst::Segment) -> bool {
    let Some(segment) = segment.downcast_ref::<gst::ClockTime>() else {
        return false;
    };
    if segment.rate() != 1.0
        || segment.applied_rate() != 1.0
        || !segment.flags().is_empty()
        || segment.start().is_none()
        || segment.time().is_none()
        || segment.base() != Some(gst::ClockTime::ZERO)
        || segment.offset() != Some(gst::ClockTime::ZERO)
    {
        return false;
    }
    let (Some(start), Some(negotiated), Some(caps), Some(stream)) = (
        pad.sticky_event::<gst::event::StreamStart>(0),
        pad.sticky_event::<gst::event::Caps>(0),
        pad.current_caps(),
        pad.stream(),
    ) else {
        return false;
    };
    !start.stream_id().is_empty()
        && stream.stream_id().as_deref() == Some(start.stream_id())
        && start.stream_flags().contains(gst::StreamFlags::SPARSE)
        && stream.stream_flags().contains(gst::StreamFlags::SPARSE)
        && stream.stream_type() == gst::StreamType::TEXT
        && caps.size() == 1
        && caps.is_fixed()
        && caps.as_ref() == negotiated.caps()
        && stream.caps().as_deref() == Some(caps.as_ref())
        && caps.structure(0).is_some_and(|structure| {
            structure.name() == "text/x-raw"
                && structure.get::<String>("format").ok().as_deref() == Some("utf8")
        })
}

// One bounded state per reserved sparse pad. Native data can arrive during
// pad.link, so metadata and successful link/state setup must both precede ready.
pub(super) struct DiscoverySparseReady {
    pub(super) state: AtomicUsize,
    pub(super) ready: std::sync::mpsc::SyncSender<()>,
}

impl DiscoverySparseReady {
    pub(super) fn new(ready: std::sync::mpsc::SyncSender<()>) -> Self {
        Self {
            state: AtomicUsize::new(0),
            ready,
        }
    }
    pub(super) fn metadata_seen(&self) {
        self.mark(1);
    }
    pub(super) fn link_complete(&self) {
        self.mark(2);
    }
    pub(super) fn mark(&self, bit: usize) {
        let observed = self.state.fetch_or(bit, Ordering::AcqRel) | bit;
        if observed & 3 == 3 && self.state.fetch_or(4, Ordering::AcqRel) & 4 == 0 {
            let _ = self.ready.try_send(());
        }
    }
}

// Reserve before any native sink allocation. Reservations remain consumed for
// this entire probe, bounding even concurrent/repeated pad-added callbacks.
pub(super) fn connect_discovery_pads(
    pipeline: &gst::Pipeline,
    source: &gst::Element,
) -> DiscoveryPads {
    let weak = pipeline.downgrade();
    let (ready, receiver) = std::sync::mpsc::sync_channel(128);
    let state = Arc::new(DiscoveryPadState::default());
    let shared = state.clone();
    source.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        if shared
            .reserved
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                if count < 128 { Some(count + 1) } else { None }
            })
            .is_err()
        {
            shared.overflow.store(true, Ordering::Release);
            return;
        }
        let result = (|| {
            // Queried caps classify routing only; sparse readiness below still
            // requires actual data or the narrowly qualified UTF8 protocol.
            let caps = pad.current_caps().or_else(|| {
                let caps = pad.query_caps(None);
                (caps.size() == 1 && caps.is_fixed()).then_some(caps)
            });
            let asynchronous = discovery_sink_async(
                pad.stream().map(|stream| stream.stream_type()),
                caps.as_deref(),
            );
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", asynchronous)
                .build()
                .map_err(native)?;
            pipeline.add(&sink).map_err(native)?;
            let input = sink
                .static_pad("sink")
                .ok_or_else(|| native("Missing discovery sink pad"))?;
            let sparse =
                (!asynchronous).then(|| Arc::new(DiscoverySparseReady::new(ready.clone())));
            if let Some(sparse) = sparse.clone() {
                input
                    .add_probe(gst::PadProbeType::DATA_DOWNSTREAM, move |pad, info| {
                        let data = match &info.data {
                            Some(gst::PadProbeData::Buffer(_)) => true,
                            Some(gst::PadProbeData::BufferList(list)) => !list.is_empty(),
                            Some(gst::PadProbeData::Event(event)) => matches!(
                                event.view(),
                                gst::EventView::Gap(_) | gst::EventView::Eos(_)
                            ),
                            _ => false,
                        };
                        let protocol = matches!(
                            &info.data,
                            Some(gst::PadProbeData::Event(event))
                                if matches!(event.view(), gst::EventView::Segment(segment)
                                    if discovery_sparse_utf8_segment(pad, segment.segment()))
                        );
                        let caps = pad.current_caps();
                        if protocol
                            || (data
                                && !discovery_sink_async(
                                    pad.stream().map(|stream| stream.stream_type()),
                                    caps.as_deref(),
                                ))
                        {
                            // Observe before basesink segment clipping. A sparse GAP
                            // can certify metadata even when it cannot preroll a sink.
                            sparse.metadata_seen();
                            gst::PadProbeReturn::Remove
                        } else {
                            gst::PadProbeReturn::Ok
                        }
                    })
                    .ok_or_else(|| {
                        native("Sparse discovery readiness probe installation failed")
                    })?;
            }
            pad.link(&input).map_err(native)?;
            sink.sync_state_with_parent().map_err(native)?;
            // At most128 successful reservations fit the128-slot channel.
            // A disconnected owner is already tearing down; never panic here.
            if let Some(sparse) = sparse {
                sparse.link_complete();
            } else {
                let _ = ready.try_send(());
            }
            Ok::<_, SessionError>(())
        })();
        if result.is_err() {
            shared.failed.store(true, Ordering::Release);
        }
    });
    DiscoveryPads {
        ready: receiver,
        state,
    }
}

pub(super) fn wait_discovery_paused(
    pipeline: &gst::Pipeline,
    pads: &DiscoveryPads,
    budget: &TransitionBudget,
    wait: u8,
) -> Result<(), SessionError> {
    budget.stage("discovery-wait-paused");
    let mut iteration = 0u64;
    loop {
        pads.check(budget)?;
        let slice = budget.remaining()?.min(Duration::from_millis(25));
        iteration = iteration.saturating_add(1);
        let started = Instant::now();
        let (result, current, pending) =
            pipeline.state(gst::ClockTime::from_nseconds(slice.as_nanos() as u64));
        let returned = Instant::now();
        budget.observe_native(gst::State::Paused, current, pending, None);
        if let Some(diagnostic) = &budget.diagnostic {
            diagnostic.discovery_poll(crate::opening_diagnostics::DiscoveryPoll {
                wait,
                iteration,
                result,
                slice,
                started,
                returned,
                deadline: budget.deadline,
                reserved: pads.state.reserved.load(Ordering::Acquire),
                failed: pads.state.failed.load(Ordering::Acquire),
                overflow: pads.state.overflow.load(Ordering::Acquire),
            });
        }
        pads.check(budget)?;
        if result.map_err(native)? != gst::StateChangeSuccess::Async
            && current == gst::State::Paused
            && pending == gst::State::VoidPending
        {
            return Ok(());
        }
    }
}

pub(super) fn collect_discovery(
    pipeline: &gst::Pipeline,
    pads: &DiscoveryPads,
    budget: &TransitionBudget,
) -> Result<(Vec<gst::Stream>, Option<Duration>), SessionError> {
    wait_discovery_paused(pipeline, pads, budget, 1)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| native("Missing discovery bus"))?;
    budget.stage("discovery-collection");
    let message = loop {
        pads.check(budget)?;
        let slice = budget.remaining()?.min(Duration::from_millis(25));
        let message = bus.timed_pop_filtered(
            gst::ClockTime::from_nseconds(slice.as_nanos() as u64),
            &[gst::MessageType::StreamCollection, gst::MessageType::Error],
        );
        pads.check(budget)?;
        if let Some(message) = message {
            break message;
        }
    };
    let collection = match message.view() {
        gst::MessageView::StreamCollection(message) => message.stream_collection(),
        gst::MessageView::Error(error) => return Err(native(error.error())),
        _ => return Err(native("Unexpected discovery message")),
    };
    // Check the native collection's size BEFORE allocating/cloning its entries.
    if collection.len() > 128 {
        return Err(native("Source exceeds 128-stream feasibility limit"));
    }
    let streams: Vec<_> = collection.iter().collect();
    budget.stage("discovery-pad-ready");
    for _ in &streams {
        loop {
            pads.check(budget)?;
            let slice = budget.remaining()?.min(Duration::from_millis(25));
            match pads.ready.recv_timeout(slice) {
                Ok(()) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => return Err(native(error)),
            }
        }
    }
    wait_discovery_paused(pipeline, pads, budget, 2)?;
    let duration = pipeline
        .query_duration::<gst::ClockTime>()
        .map(|v| Duration::from_nanos(v.nseconds()));
    pads.check(budget)?;
    Ok((streams, duration))
}

// This identifies metadata, never a renderer input. Keep the fallback narrower
// than native TEXT and do not infer captions from arbitrary data MIME names.
pub(super) fn identified_subtitle_caps(caps: &gst::CapsRef) -> bool {
    caps.size() == 1
        && caps.is_fixed()
        && caps.structure(0).is_some_and(|structure| {
            matches!(
                structure.name().as_str(),
                "application/x-subtitle-unknown" | "subpicture/x-pgs"
            )
        })
}

pub(super) fn describe_streams(
    stamp: u64,
    streams: Vec<gst::Stream>,
    duration: Option<Duration>,
) -> Result<Discovery, SessionError> {
    // Freshness plus collection prevents URI-only GstStream IDs surviving replacement.
    // This observed-source signature is deliberately not a persistent media hash.
    let mut signature = std::hash::DefaultHasher::new();
    stamp.hash(&mut signature);
    for stream in &streams {
        stream.stream_id().hash(&mut signature);
        stream.caps().map(|c| c.to_string()).hash(&mut signature);
    }
    let signature = signature.finish();
    let mut tracks = Vec::new();
    let mut ids = Vec::new();
    let mut collection = Vec::new();
    for (index, stream) in streams.into_iter().enumerate() {
        let kind = if stream.stream_type().contains(gst::StreamType::AUDIO) {
            TrackKind::Audio
        } else if stream.stream_type().contains(gst::StreamType::VIDEO) {
            TrackKind::Video
        } else if stream.stream_type().contains(gst::StreamType::TEXT)
            || (stream.stream_type() == gst::StreamType::UNKNOWN
                && stream
                    .caps()
                    .is_some_and(|caps| identified_subtitle_caps(&caps)))
        {
            TrackKind::Subtitle
        } else {
            TrackKind::Other
        };
        let raw = stream
            .stream_id()
            .ok_or_else(|| native("Discovered stream has no ID"))?
            .to_string();
        let id = TrackId(format!("{signature:016x}:{raw}"));
        collection.push((
            raw.clone(),
            stream.caps().map(|c| c.to_string()).unwrap_or_default(),
        ));
        let tags = stream.tags();
        let language = tags
            .as_ref()
            .and_then(|t| t.get::<gst::tags::LanguageCode>())
            .map(|v| v.get().to_string());
        let title = tags
            .as_ref()
            .and_then(|t| t.get::<gst::tags::Title>())
            .map(|v| v.get().to_string());
        let codec = stream
            .caps()
            .map(|c| pb::pb_utils_get_codec_description(&c).to_string())
            .unwrap_or_default();
        tracks.push(TrackDescriptor {
            id: id.clone(),
            source_index: index as u32,
            kind,
            codec,
            language,
            title,
            is_default: stream.stream_flags().contains(gst::StreamFlags::SELECT),
        });
        ids.push((id, raw));
    }
    Ok(Discovery {
        info: MediaInfo { duration, tracks },
        ids,
        collection,
        source_stamp: stamp,
        native_origin: None,
        native_video_origin: None,
    })
}

/// Bind an existing parse-only preparation pipeline's collection to the
/// public track IDs using the same identity calculation as playback discovery.
pub fn preparation_collection(
    canonical_path: &Path,
    collection: &gst::StreamCollection,
) -> Result<Vec<(TrackDescriptor, String)>, SessionError> {
    if collection.len() > 128 {
        return Err(native("Preparation source exceeds 128 streams"));
    }
    let discovery = describe_streams(
        source_stamp(canonical_path)?,
        collection.iter().collect(),
        None,
    )?;

    let bounded = |s: &str| s.len() <= 4096 && !s.contains('\0');
    if discovery
        .collection
        .iter()
        .any(|(raw, caps)| raw.is_empty() || !bounded(raw) || !bounded(caps))
        || discovery.info.tracks.iter().any(|track| {
            !bounded(&track.id.0)
                || !bounded(&track.codec)
                || track
                    .language
                    .iter()
                    .chain(track.title.iter())
                    .any(|tag| !bounded(tag))
        })
    {
        return Err(native("Preparation stream metadata exceeds its text bound"));
    }
    Ok(discovery
        .info
        .tracks
        .into_iter()
        .zip(discovery.ids)
        .map(|(track, (_, raw))| (track, raw))
        .collect())
}

pub fn probe(path: &Path) -> Result<MediaInfo, SessionError> {
    Ok(discover(path)?.info)
}
