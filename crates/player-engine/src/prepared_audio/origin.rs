//! Selected raw-audio segment normalization at the existing queue sink.
use super::invalid;
use crate::session::SessionError;
use gstreamer::{self as gst, prelude::*};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Audio origin from already-prerolled source pads. Video edit lists have their
/// own origin and must not be conflated with the audio manifest's media domain.
pub(crate) fn native_origin(pipeline: &gst::Pipeline, factory: &str) -> Option<u64> {
    native_origin_for_uri(pipeline, factory, None)
}

pub(crate) fn native_origin_for_uri(
    pipeline: &gst::Pipeline,
    factory: &str,
    uri: Option<&str>,
) -> Option<u64> {
    observe_origin(pipeline, factory, uri, "audio/", None, true)
}

pub(crate) fn native_video_origin_for_uri(
    pipeline: &gst::Pipeline,
    factory: &str,
    uri: Option<&str>,
) -> Option<u64> {
    observe_origin(pipeline, factory, uri, "video/", None, true)
}

/// Discovery proves every original audio ID, including tracks disabled during
/// foreground playback. A partial selected graph is never this authority.
pub(crate) fn native_origin_for_streams(
    pipeline: &gst::Pipeline,
    factory: &str,
    streams: &[gst::Stream],
    kind: gst::StreamType,
) -> Option<u64> {
    let prefix = if kind == gst::StreamType::AUDIO {
        "audio/"
    } else if kind == gst::StreamType::VIDEO {
        "video/"
    } else {
        return None;
    };
    let expected: Vec<String> = streams
        .iter()
        .filter(|stream| stream.stream_type().contains(kind))
        .map(|stream| stream.stream_id().map(|id| id.to_string()))
        .collect::<Option<_>>()?;
    if expected.is_empty() || expected.len() > 128 {
        return None;
    }
    for (index, id) in expected.iter().enumerate() {
        if id.is_empty() || expected[..index].contains(id) {
            return None;
        }
    }
    observe_origin(pipeline, factory, None, prefix, Some(&expected), true)
}

/// A current selected graph supplies live evidence, never a replacement for the
/// complete discovery proof. Segment rate does not change start-minus-time;
/// ordinary positive playback rates are valid while applied-rate remains one.
pub(crate) fn native_origin_for_selected(
    pipeline: &gst::Pipeline,
    factory: &str,
    uri: Option<&str>,
    expected: &[String],
) -> Option<u64> {
    if expected.is_empty() || expected.len() > 128 {
        return None;
    }
    for (index, id) in expected.iter().enumerate() {
        if id.is_empty() || expected[..index].contains(id) {
            return None;
        }
    }
    observe_origin(pipeline, factory, uri, "audio/", Some(expected), false)
}

fn observe_origin(
    pipeline: &gst::Pipeline,
    factory: &str,
    uri: Option<&str>,
    prefix: &str,
    expected: Option<&[String]>,
    unit_rate: bool,
) -> Option<u64> {
    let mut observed = None;
    let mut count = 0usize;
    let mut ids = Vec::new();
    for (index, entry) in pipeline.iterate_recurse().into_iter().enumerate() {
        if index >= 512 {
            return None;
        }
        let element = entry.ok()?;
        if !element
            .factory()
            .is_some_and(|actual| actual.name() == factory)
        {
            continue;
        }
        if uri.is_some_and(|expected| {
            element
                .property_value("uri")
                .get::<Option<String>>()
                .ok()
                .flatten()
                .as_deref()
                != Some(expected)
        }) {
            continue;
        }
        for (pad_index, pad) in element.src_pads().into_iter().enumerate() {
            if pad_index >= 128 {
                return None;
            }
            let caps = pad.current_caps()?;
            if !caps.structure(0)?.name().as_str().starts_with(prefix) {
                continue;
            }
            if let Some(expected) = expected {
                let start = pad.sticky_event::<gst::event::StreamStart>(0)?;
                let id = start.stream_id().to_owned();
                if !expected.contains(&id) || ids.contains(&id) {
                    return None;
                }
                ids.push(id);
            }
            let event = pad.sticky_event::<gst::event::Segment>(0)?;
            let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
            if !segment.rate().is_finite()
                || segment.rate() <= 0.0
                || unit_rate && segment.rate() != 1.0
                || segment.applied_rate() != 1.0
            {
                return None;
            }
            let origin = segment
                .start()?
                .nseconds()
                .checked_sub(segment.time()?.nseconds())?;
            if origin > i64::MAX as u64 || observed.is_some_and(|prior| prior != origin) {
                return None;
            }
            observed = Some(origin);
            count += 1;
        }
    }
    if expected.is_some_and(|expected| ids.len() != expected.len()) {
        return None;
    }
    (count != 0).then_some(observed).flatten()
}

/// Failure-only, bounded native evidence. Roles avoid logging source paths.
pub(crate) fn describe_segments(
    pipeline: &gst::Pipeline,
    original_uri: &str,
    prepared_uri: &str,
) -> String {
    fn role(element: &gst::Element, original: &str, prepared: &str) -> &'static str {
        let mut current = Some(element.clone());
        for _ in 0..16 {
            let Some(element) = current else { break };
            if element.factory().is_some_and(|factory| {
                matches!(factory.name().as_str(), "uridecodebin3" | "urisourcebin")
            }) && element.find_property("uri").is_some()
            {
                let uri = element.property::<String>("uri");
                if uri == original {
                    return "original";
                }
                if uri == prepared {
                    return "prepared";
                }
            }
            current = element
                .parent()
                .and_then(|parent| parent.downcast::<gst::Element>().ok());
        }
        "unidentified"
    }
    let mut rows = Vec::with_capacity(34);
    let mut sources = 0usize;
    let mut pads = 0usize;
    for (index, entry) in pipeline.iterate_recurse().into_iter().enumerate() {
        if index >= 512 {
            rows.push("element-bound=512".to_owned());
            break;
        }
        let Ok(element) = entry else {
            rows.push("native-iterator-error".to_owned());
            break;
        };
        let Some(factory) = element.factory() else {
            continue;
        };
        if !matches!(
            factory.name().as_str(),
            "uridecodebin3" | "urisourcebin" | "matroskademux"
        ) {
            continue;
        }
        if sources >= 12 {
            rows.push("source-bound=12".to_owned());
            break;
        }
        sources += 1;
        let role = role(&element, original_uri, prepared_uri);
        let mut source_pads = element.iterate_src_pads();
        loop {
            if pads >= 32 {
                rows.push("pad-bound=32".to_owned());
                return rows.join("; ");
            }
            let pad = match source_pads.next() {
                Ok(Some(pad)) => pad,
                Ok(None) => break,
                Err(_) => {
                    rows.push(format!("{}:{role}:pad-iterator-error", factory.name()));
                    break;
                }
            };
            pads += 1;
            let caps = pad
                .current_caps()
                .and_then(|caps| {
                    caps.structure(0)
                        .map(|structure| structure.name().chars().take(80).collect::<String>())
                })
                .unwrap_or_else(|| "none".into());
            let segment = pad.sticky_event::<gst::event::Segment>(0).map(|event| {
                let Some(segment) = event.segment().downcast_ref::<gst::ClockTime>() else {
                    return format!("format={:?}", event.segment().format());
                };
                format!("seq={:?} rate={} applied={} start={:?} time={:?} base={:?} offset={:?} stop={:?} position={:?} duration={:?}",
                    event.seqnum(), segment.rate(), segment.applied_rate(), segment.start(), segment.time(),
                    segment.base(), segment.offset(), segment.stop(), segment.position(), segment.duration())
            }).unwrap_or_else(|| "none".into());
            let pad_name: String = pad.name().chars().take(80).collect();
            rows.push(format!(
                "{}:{role}:{pad_name} state={:?} caps={caps} segment=[{segment}]",
                factory.name(),
                element.current_state()
            ));
        }
    }
    rows.join("; ")
}

pub(crate) struct Origin {
    source_origin: u64,
    source_minus_prepared: i128,
    target: Mutex<Option<(gst::Seqnum, u64)>>,
    valid: AtomicBool,
    installed: AtomicUsize,
    mapped_segments: AtomicUsize,
}
impl Origin {
    pub(crate) fn new(source_origin: u64, source_minus_prepared: i128) -> Arc<Self> {
        Arc::new(Self {
            source_origin,
            source_minus_prepared,
            target: Mutex::new(None),
            valid: AtomicBool::new(true),
            installed: AtomicUsize::new(0),
            mapped_segments: AtomicUsize::new(0),
        })
    }
    pub(crate) fn preroll(&self) -> Result<(), SessionError> {
        *self
            .target
            .lock()
            .map_err(|_| invalid("Prepared origin lock poisoned"))? = None;
        self.check(false)
    }
    pub(crate) fn seek(&self, seqnum: gst::Seqnum, target: u64) -> Result<(), SessionError> {
        if self
            .source_origin
            .checked_add(target)
            .is_none_or(|value| value > i64::MAX as u64)
        {
            return Err(invalid(
                "Prepared seek exceeds the original timestamp domain",
            ));
        }
        *self
            .target
            .lock()
            .map_err(|_| invalid("Prepared origin lock poisoned"))? = Some((seqnum, target));
        self.check(true)
    }
    pub(crate) fn check(&self, require_installation: bool) -> Result<(), SessionError> {
        if !self.valid.load(Ordering::Acquire)
            || (require_installation && self.installed.load(Ordering::Acquire) == 0)
        {
            return Err(invalid("Prepared audio segment mapping unavailable"));
        }
        Ok(())
    }
    /// Sink stickies describe events actually accepted downstream, unlike the
    /// source sticky which GStreamer records before running its source probes.
    pub(crate) fn verify_forwarded(&self, sinks: &[gst::Pad]) -> Result<(), SessionError> {
        self.check(true)?;
        let expected = *self
            .target
            .lock()
            .map_err(|_| invalid("Prepared origin lock poisoned"))?;
        let target = expected.map_or(0, |(_, target)| target);
        let start = self
            .source_origin
            .checked_add(target)
            .ok_or_else(|| invalid("Prepared target overflow"))?;
        if sinks.is_empty() || sinks.len() > 128 {
            return Err(invalid(
                "Prepared timing witness exceeds its selected-stream bound",
            ));
        }
        for (index, sink) in sinks.iter().enumerate() {
            let event = sink.sticky_event::<gst::event::Segment>(0).ok_or_else(|| {
                invalid(format!(
                    "Prepared audio sink {index} has no accepted segment; installed={} mapped={}",
                    self.installed.load(Ordering::Acquire),
                    self.mapped_segments.load(Ordering::Acquire)
                ))
            })?;
            let segment = event
                .segment()
                .downcast_ref::<gst::ClockTime>()
                .ok_or_else(|| invalid("Prepared audio sink segment is not TIME"))?;
            if segment.start() != Some(gst::ClockTime::from_nseconds(start))
                || segment.time() != Some(gst::ClockTime::from_nseconds(target))
                || segment.base() != Some(gst::ClockTime::ZERO)
                || segment.offset() != Some(gst::ClockTime::ZERO)
                || !segment.rate().is_finite()
                || segment.rate() <= 0.0
                || !segment.applied_rate().is_finite()
                || segment.applied_rate() <= 0.0
                || expected.is_some_and(|(seqnum, _)| event.seqnum() != seqnum)
            {
                return Err(invalid(format!(
                    "Prepared audio sink {index} did not accept the common segment: target={target} start={:?} time={:?} base={:?} offset={:?} seq={:?} installed={} mapped={}",
                    segment.start(),
                    segment.time(),
                    segment.base(),
                    segment.offset(),
                    event.seqnum(),
                    self.installed.load(Ordering::Acquire),
                    self.mapped_segments.load(Ordering::Acquire)
                )));
            }
        }
        Ok(())
    }
    /// Read only on an owner-side failure, never from a realtime callback.
    pub(crate) fn describe_forwarded(&self, sinks: &[gst::Pad]) -> String {
        let target = self
            .target
            .try_lock()
            .map(|target| format!("{target:?}"))
            .unwrap_or_else(|_| "busy-or-poisoned".into());
        let mut rows = Vec::with_capacity(9);
        rows.push(format!(
            "valid={} installed={} mapped={} target_seq_target_ns={target} selected_sinks={}",
            self.valid.load(Ordering::Acquire),
            self.installed.load(Ordering::Acquire),
            self.mapped_segments.load(Ordering::Acquire),
            sinks.len()
        ));
        for (index, sink) in sinks.iter().take(8).enumerate() {
            let state = sink.sticky_event::<gst::event::Segment>(0).map(|event| {
                event.segment().downcast_ref::<gst::ClockTime>().map(|segment| format!(
                    "seq={:?} rate={} applied={} start={:?} time={:?} base={:?} offset={:?}",
                    event.seqnum(), segment.rate(), segment.applied_rate(), segment.start(), segment.time(),
                    segment.base(), segment.offset())).unwrap_or_else(|| "non-TIME".into())
            }).unwrap_or_else(|| "none".into());
            rows.push(format!("sink{index}=[{state}]"));
        }
        if sinks.len() > 8 {
            rows.push("sink-observation-bound=8".into());
        }
        rows.join("; ")
    }
    /// Install once on a selected branch before the graph is activated.
    /// Native demux/decoder segments stay in their artifact domain; normalize
    /// the accepted raw-audio event before queues, conversion and the mixer.
    pub(crate) fn install(self: &Arc<Self>, sink: &gst::Pad) -> Result<(), SessionError> {
        if sink.direction() != gst::PadDirection::Sink
            || sink.is_active()
            || self.installed.load(Ordering::Acquire) >= 128
        {
            return Err(invalid(
                "Prepared audio mapping requires a fresh bounded queue sink",
            ));
        }
        let mapped = self.clone();
        let installed = sink.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_UPSTREAM,
            move |_, info| {
                let replacement = if let Some(gst::PadProbeData::Event(event)) = &info.data {
                    match event.view() {
                        gst::EventView::Segment(segment) => {
                            let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>()
                            else {
                                mapped.valid.store(false, Ordering::Release);
                                return gst::PadProbeReturn::Drop;
                            };
                            let target = match mapped.target.lock() {
                                Ok(target) => target
                                    .filter(|(seqnum, _)| *seqnum == event.seqnum())
                                    .map_or(0, |(_, target)| target),
                                Err(_) => {
                                    mapped.valid.store(false, Ordering::Release);
                                    return gst::PadProbeReturn::Drop;
                                }
                            };
                            let Some(start) = mapped
                                .source_origin
                                .checked_add(target)
                                .filter(|start| *start <= i64::MAX as u64)
                            else {
                                mapped.valid.store(false, Ordering::Release);
                                return gst::PadProbeReturn::Drop;
                            };
                            // Preserve an already common-domain event unchanged.
                            if segment.start() == Some(gst::ClockTime::from_nseconds(start))
                                && segment.time() == Some(gst::ClockTime::from_nseconds(target))
                                && segment.base() == Some(gst::ClockTime::ZERO)
                                && segment.offset() == Some(gst::ClockTime::ZERO)
                            {
                                return gst::PadProbeReturn::Ok;
                            }
                            let mut segment = segment.clone();
                            segment.set_start(gst::ClockTime::from_nseconds(start));
                            segment.set_time(gst::ClockTime::from_nseconds(target));
                            segment.set_base(gst::ClockTime::ZERO);
                            segment.set_offset(gst::ClockTime::ZERO);
                            Some(
                                gst::event::Segment::builder(&segment)
                                    .seqnum(event.seqnum())
                                    .build(),
                            )
                        }
                        gst::EventView::Seek(seek) => {
                            let current = match mapped.target.lock() {
                                Ok(target) => *target,
                                Err(_) => {
                                    mapped.valid.store(false, Ordering::Release);
                                    return gst::PadProbeReturn::Drop;
                                }
                            };
                            if let Some((seqnum, target)) =
                                current.filter(|(seqnum, _)| *seqnum == event.seqnum())
                            {
                                let (rate, flags, start_type, start, stop_type, stop) = seek.get();
                                if start_type != gst::SeekType::Set
                                    || start
                                        != gst::GenericFormattedValue::Time(Some(
                                            gst::ClockTime::from_nseconds(target),
                                        ))
                                    || stop_type != gst::SeekType::None
                                    || stop != gst::GenericFormattedValue::Time(None)
                                {
                                    mapped.valid.store(false, Ordering::Release);
                                    return gst::PadProbeReturn::Drop;
                                }
                                let local =
                                    (i128::from(target) - mapped.source_minus_prepared).max(0);
                                let Ok(local) = u64::try_from(local) else {
                                    mapped.valid.store(false, Ordering::Release);
                                    return gst::PadProbeReturn::Drop;
                                };
                                Some(
                                    gst::event::Seek::builder(
                                        rate,
                                        flags,
                                        start_type,
                                        gst::ClockTime::from_nseconds(local),
                                        stop_type,
                                        gst::ClockTime::NONE,
                                    )
                                    .seqnum(seqnum)
                                    .build(),
                                )
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(event) = replacement {
                    if matches!(event.view(), gst::EventView::Segment(_)) {
                        mapped.mapped_segments.fetch_add(1, Ordering::Relaxed);
                    }
                    info.data = Some(gst::PadProbeData::Event(event));
                }
                gst::PadProbeReturn::Ok
            },
        );
        if installed.is_none() {
            self.valid.store(false, Ordering::Release);
            return Err(invalid("Prepared queue timing probe unavailable"));
        }
        self.installed.fetch_add(1, Ordering::Release);
        Ok(())
    }
}
