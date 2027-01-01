//! One optional native rate processor and one bounded operation on the existing graph.
use super::AudioGraph;
use crate::{
    contracts::DeliveryKey,
    session::{SessionError, TransitionBudget, native},
};
use gst::{glib::translate::IntoGlib, prelude::*};
use gstreamer as gst;
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
mod admission;
mod operation;
mod producer;
pub(crate) use operation::Permit;
use operation::{Decision, Operation};
type Segment = gst::FormattedSegment<gst::ClockTime>;
const GATE_NS: u64 = 250_000_000;
const UNAVAILABLE: &str = "smooth rate unavailable: ";
fn ct(v: u64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(v)
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum RateStepStatus {
    Pending,
    Applied {
        key: DeliveryKey,
        actual_rate: f64,
        flowing: bool,
    },
    NotAdmitted,
    Cancelled,
}
pub(crate) enum Poll {
    Pending,
    Ready(Box<Permit>),
    Done(RateStepStatus),
}
pub(crate) fn is_unavailable(e: &SessionError) -> bool {
    matches!(e,SessionError::InvalidControl(message)if message.starts_with(UNAVAILABLE))
}
fn unavailable(reason: &str) -> SessionError {
    SessionError::InvalidControl(format!("{UNAVAILABLE}{reason}"))
}
pub(crate) fn validate(ratio: f64) -> Result<(), SessionError> {
    if !ratio.is_finite() || !(0.1..=2.).contains(&ratio) {
        Err(SessionError::InvalidControl(
            "internal rate must be finite between0.1 and2.0".into(),
        ))
    } else {
        Ok(())
    }
}
struct Probes(Vec<(gst::Pad, gst::PadProbeId)>);
impl Drop for Probes {
    fn drop(&mut self) {
        for (p, id) in self.0.drain(..) {
            p.remove_probe(id);
        }
    }
}
pub(super) struct Kernel {
    processor: gst::Element,
    normalization: Probes,
    taps: producer::Taps,
    operation: Option<Box<Operation>>,
    /// Set once the session knows whom to wake.
    wake: LateWake,
}
type LateWake = Arc<std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>>;
fn pitch() -> Result<gst::Element, SessionError> {
    let pitch = gst::ElementFactory::make("pitch")
        .build()
        .map_err(|_| unavailable("pitch factory is missing"))?;
    for name in ["tempo", "rate", "pitch", "output-rate"] {
        let property = pitch
            .find_property(name)
            .ok_or_else(|| unavailable("pitch properties are unsupported"))?;
        let Some(property) = property.downcast_ref::<gst::glib::ParamSpecFloat>() else {
            return Err(unavailable("pitch properties are unsupported"));
        };
        if property.minimum() > 0.1
            || property.maximum() < 2.0
            || !property.flags().contains(gst::glib::ParamFlags::WRITABLE)
        {
            return Err(unavailable("pitch range is unsupported"));
        }
    }
    Ok(pitch)
}
fn normalize(pitch: &gst::Element, ratio: f64) -> Result<Probes, SessionError> {
    let input = pitch
        .static_pad("sink")
        .ok_or_else(|| native("pitch input unavailable"))?;
    let output = pitch
        .static_pad("src")
        .ok_or_else(|| native("pitch output unavailable"))?;
    let source = Arc::new(Mutex::new(None::<(gst::Seqnum, Segment)>));
    let incoming = source.clone();
    let mut probes = Probes(Vec::with_capacity(2));
    let id = input
        .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data
                && let gst::EventView::Segment(segment) = event.view()
            {
                *incoming.lock().unwrap() = segment
                    .segment()
                    .downcast_ref::<gst::ClockTime>()
                    .cloned()
                    .map(|s| (event.seqnum(), s));
            }
            gst::PadProbeReturn::Ok
        })
        .ok_or_else(|| native("pitch source-domain probe refused"))?;
    probes.0.push((input, id));
    let id = output
        .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &mut info.data
                && let gst::EventView::Segment(segment) = event.view()
            {
                let actual = source.lock().unwrap().clone();
                if let Some((seq, input)) = actual
                    && seq == event.seqnum()
                    && let Some(mut next) =
                        segment.segment().downcast_ref::<gst::ClockTime>().cloned()
                {
                    // Pitch has already stretched exactly once. Its raw
                    // output PTS scale stays native; retain source time.
                    next.set_rate(1.);
                    next.set_applied_rate(ratio);
                    next.set_time(input.time());
                    next.set_duration(input.duration());
                    *event = gst::event::Segment::builder(&next).seqnum(seq).build();
                }
            }
            gst::PadProbeReturn::Ok
        })
        .ok_or_else(|| native("pitch source-time normalization refused"))?;
    probes.0.push((output, id));
    Ok(probes)
}
fn replace_processor(
    graph: &AudioGraph,
    next: gst::Element,
    ratio: f64,
) -> Result<Probes, SessionError> {
    next.set_property("tempo", ratio as f32);
    next.set_property("output-rate", ratio as f32);
    let normal = normalize(&next, ratio)?;
    let master = graph
        .master
        .as_ref()
        .ok_or_else(|| native("rate master missing"))?;
    let after = graph
        .after_tempo
        .as_ref()
        .ok_or_else(|| native("rate converter missing"))?;
    let mut stored = graph.tempo.lock().map_err(native)?;
    if let Some(old) = stored.as_ref() {
        old.set_state(gst::State::Null).map_err(native)?;
        master.unlink(old);
        old.unlink(after);
        graph.pipeline.remove(old).map_err(native)?;
    }
    graph.pipeline.add(&next).map_err(native)?;
    gst::Element::link_many([master, &next, after]).map_err(native)?;
    *stored = Some(next);
    Ok(normal)
}
pub(crate) fn enable(
    graph: Option<&AudioGraph>,
    wake: Arc<dyn Fn() + Send + Sync>,
    budget: &TransitionBudget,
) -> Result<(), SessionError> {
    let graph = graph.ok_or_else(|| unavailable("no native output graph"))?;
    if !graph.has_audio
        || graph
            .video_output
            .as_ref()
            .and_then(|e| e.static_pad("sink"))
            .and_then(|p| p.peer())
            .is_none()
    {
        return Err(unavailable("paired audio and video outputs are required"));
    }
    if let Some(kernel) = graph.rate_transitions.lock().map_err(native)?.as_ref() {
        let _ = kernel.wake.set(wake);
        return Ok(());
    }
    let next = pitch()?; // All capability refusal occurs before graph mutation.
    budget.guard(graph.set_state(gst::State::Ready))?;
    budget.guard(graph.wait_for_state_controlled(gst::State::Ready, budget))?;
    attach(graph, next, Arc::new(wake.into()))
}
/// Puts the processor in before the first sound. Exchanging it afterwards closes the film and
/// opens it a second time, with a second video decoder. `enable` reports whatever is missing.
pub(crate) fn install_before_start(graph: &AudioGraph) -> Result<(), SessionError> {
    let paired = (graph.video_output.as_ref())
        .and_then(|e| e.static_pad("sink"))
        .is_some_and(|p| p.peer().is_some());
    match pitch() {
        Ok(next) if paired => attach(graph, next, LateWake::default()),
        _ => Ok(()),
    }
}
fn attach(graph: &AudioGraph, next: gst::Element, wake: LateWake) -> Result<(), SessionError> {
    let normal = replace_processor(graph, next.clone(), 1.)?;
    let late = wake.clone();
    let taps = producer::Taps::install(
        graph,
        Arc::new(move || {
            if let Some(wake) = late.get() {
                wake();
            }
        }),
    )?;
    *graph.rate_transitions.lock().map_err(native)? = Some(Box::new(Kernel {
        processor: next,
        normalization: normal,
        taps,
        operation: None,
        wake,
    }));
    Ok(())
}
/// Whether the processor can stay for a jump. Its flush empties it.
pub(crate) fn keep_processor(graph: &AudioGraph) -> Result<bool, SessionError> {
    let mut state = graph.rate_transitions.lock().map_err(native)?;
    let Some(kernel) = state.as_mut() else {
        return Ok(false);
    };
    if kernel.operation.is_some() {
        return Ok(false);
    }
    kernel.taps.facts.deactivate();
    kernel.taps.facts.reset();
    Ok(true)
}
/// The speed of a kept processor. Only while paused and right before the flush of a jump: what
/// it still holds was timed for the old speed.
pub(crate) fn retune_processor(graph: &AudioGraph, ratio: f64) -> Result<(), SessionError> {
    let mut state = graph.rate_transitions.lock().map_err(native)?;
    let kernel = (state.as_mut()).ok_or_else(|| native("kept rate processor missing"))?;
    if kernel.processor.property::<f32>("tempo") != ratio as f32 {
        let next = normalize(&kernel.processor, ratio)?;
        kernel.normalization = next;
        kernel.processor.set_property("tempo", ratio as f32);
        kernel.processor.set_property("output-rate", ratio as f32);
    }
    Ok(())
}
pub(crate) fn reset_processor(graph: &AudioGraph, ratio: f64) -> Result<bool, SessionError> {
    let mut state = graph.rate_transitions.lock().map_err(native)?;
    let Some(kernel) = state.as_mut() else {
        return Ok(false);
    };
    kernel.taps.facts.deactivate();
    drop(kernel.operation.take());
    kernel.taps.facts.reset();
    let next = pitch().map_err(|_| native("enabled native rate processor missing during reset"))?;
    let normal = replace_processor(graph, next.clone(), ratio)?;
    kernel.normalization = normal;
    kernel.processor = next;
    Ok(true)
}
pub(crate) fn prepare(
    graph: Option<&AudioGraph>,
    key: DeliveryKey,
    ratio: f64,
) -> Result<(), SessionError> {
    validate(ratio)?;
    let graph = graph.ok_or_else(|| unavailable("no native output graph"))?;
    if !graph.has_audio
        || graph
            .video_output
            .as_ref()
            .and_then(|e| e.static_pad("sink"))
            .and_then(|p| p.peer())
            .is_none()
    {
        return Err(unavailable("paired audio and video outputs are required"));
    }
    let mut state = graph.rate_transitions.lock().map_err(native)?;
    let kernel = state.as_mut().ok_or_else(|| {
        SessionError::InvalidControl("native rate transitions are not enabled".into())
    })?;
    if kernel.operation.is_some() {
        return Err(SessionError::InvalidControl(
            "native rate step is already pending".into(),
        ));
    }
    kernel.operation = Some(Box::new(Operation::new(
        key,
        ratio,
        kernel.taps.facts.clone(),
    )));
    Ok(())
}
pub(crate) fn poll(
    graph: Option<&AudioGraph>,
    key: DeliveryKey,
    cancelled: bool,
) -> Result<Poll, SessionError> {
    let Some(graph) = graph else {
        return Ok(Poll::Done(if cancelled {
            RateStepStatus::Cancelled
        } else {
            RateStepStatus::NotAdmitted
        }));
    };
    let mut state = graph.rate_transitions.lock().map_err(native)?;
    let Some(kernel) = state.as_mut() else {
        return Ok(Poll::Done(RateStepStatus::NotAdmitted));
    };
    let Some(operation) = kernel.operation.as_mut() else {
        return Ok(Poll::Done(if cancelled {
            RateStepStatus::Cancelled
        } else {
            RateStepStatus::NotAdmitted
        }));
    };
    match operation.poll(graph, &kernel.processor, key, cancelled) {
        Decision::Pending => Ok(Poll::Pending),
        Decision::Ready(permit) => {
            drop(kernel.operation.take());
            Ok(Poll::Ready(permit))
        }
        Decision::Done(status) => {
            kernel.taps.facts.deactivate();
            drop(kernel.operation.take());
            Ok(Poll::Done(status))
        }
    }
}
pub(crate) fn cancel(graph: Option<&AudioGraph>) -> Result<(), SessionError> {
    if let Some(graph) = graph {
        // Cleanup must release owned probes even if an earlier owner panic
        // poisoned the private slot. Never resume native operation from it.
        let mut state = graph
            .rate_transitions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(kernel) = state.as_mut() {
            kernel.taps.facts.deactivate();
            drop(kernel.operation.take());
        }
    }
    Ok(())
}
pub(crate) fn generation(graph: Option<&AudioGraph>) -> u64 {
    graph
        .and_then(|g| {
            g.rate_transitions
                .lock()
                .ok()
                .and_then(|s| s.as_ref().map(|k| k.taps.facts.generation()))
        })
        .unwrap_or(0)
}
pub(crate) fn begin_epoch(
    graph: &AudioGraph,
    key: DeliveryKey,
    seq: gst::Seqnum,
) -> Result<(), SessionError> {
    graph.epoch.begin(key, seq)
}
pub(crate) fn detach(graph: &AudioGraph) {
    let mut state = graph
        .rate_transitions
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(mut kernel) = state.take() {
        kernel.taps.facts.deactivate();
        drop(kernel.operation.take());
        drop(kernel);
    }
}

/// Existing controlled seek is already in original-source coordinates. Bypass
/// pitch's upstream seek rescaling, while retaining audio-aggregator-first order.
pub(crate) fn forward_source_seek(
    graph: &AudioGraph,
    event: &gst::Event,
) -> Result<Option<bool>, SessionError> {
    let input = {
        let state = graph.rate_transitions.lock().map_err(native)?;
        state
            .as_ref()
            .map(|kernel| {
                kernel
                    .processor
                    .static_pad("sink")
                    .ok_or_else(|| native("rate seek input unavailable"))
            })
            .transpose()?
    };
    Ok(input.map(|pad| pad.push_event(event.clone())))
}

pub(crate) fn attach_retained_epoch(
    graph: &AudioGraph,
    terminal: &gst::Element,
) -> Result<(), SessionError> {
    graph.epoch.attach_retained(terminal)
}
pub(crate) fn retained_graph_epoch_matches(
    graph: &AudioGraph,
    terminals: &[&gst::Element],
    previous: DeliveryKey,
) -> bool {
    let authority = graph.epoch.segment_authority();
    terminals.iter().any(|sink| {
        sink.has_as_ancestor(&graph.pipeline)
            && sink
                .static_pad("sink")
                .and_then(|pad| pad.sticky_event::<gst::event::Segment>(0))
                .is_some_and(|segment| authority(segment.seqnum()) == Some(previous))
    })
}
