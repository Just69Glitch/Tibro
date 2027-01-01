//! Bounded, control-plane-only observation of the current opening operation.
use gstreamer as gst;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(crate) struct OpeningDiagnostic(Arc<Mutex<Observation>>);
#[derive(Clone, Copy)]
pub(crate) enum NativeCall {
    DiscoveryPaused,
    DiscoveryNull,
}
// One already-returned get_state call. These instants never surround native
// work while the diagnostic mutex is held; only bounded scalar facts survive.
pub(crate) struct DiscoveryPoll {
    pub(crate) wait: u8,
    pub(crate) iteration: u64,
    pub(crate) result: Result<gst::StateChangeSuccess, gst::StateChangeError>,
    pub(crate) slice: Duration,
    pub(crate) started: Instant,
    pub(crate) returned: Instant,
    pub(crate) deadline: Instant,
    pub(crate) reserved: usize,
    pub(crate) failed: bool,
    pub(crate) overflow: bool,
}
struct PollObservation {
    wait: u8,
    iteration: u64,
    result: Result<gst::StateChangeSuccess, gst::StateChangeError>,
    slice_ns: u64,
    started_us: u64,
    returned_us: u64,
    call_us: u64,
    deadline_before: (bool, u64),
    deadline_after: (bool, u64),
    reserved: usize,
    failed: bool,
    overflow: bool,
}
struct CallObservation {
    started: Instant,
    returned: Option<(
        Instant,
        Result<gst::StateChangeSuccess, gst::StateChangeError>,
    )>,
}
struct Observation {
    active: bool,
    started: Instant,
    finished: Option<Instant>,
    deadline: Option<Instant>,
    scope: &'static str,
    phase: &'static str,
    native: Option<(gst::State, gst::State, gst::State)>,
    bus: Option<(bool, bool, bool, u64, u64)>,
    pause: Option<CallObservation>,
    null: Option<CallObservation>,
    poll: Option<PollObservation>,
}
impl Observation {
    fn call(&mut self, operation: NativeCall) -> &mut Option<CallObservation> {
        match operation {
            NativeCall::DiscoveryPaused => &mut self.pause,
            NativeCall::DiscoveryNull => &mut self.null,
        }
    }
}
impl OpeningDiagnostic {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Observation {
            active: true,
            started: Instant::now(),
            finished: None,
            deadline: None,
            scope: "unknown",
            phase: "starting",
            native: None,
            bus: None,
            pause: None,
            null: None,
            poll: None,
        })))
    }
    pub(crate) fn stage(
        &self,
        scope: &'static str,
        phase: &'static str,
        deadline: Option<Instant>,
    ) {
        let mut o = self.0.lock().unwrap();
        if o.active && o.finished.is_none() {
            o.scope = scope;
            o.phase = phase;
            o.deadline = deadline;
        }
    }
    pub(crate) fn native(
        &self,
        target: gst::State,
        current: gst::State,
        pending: gst::State,
        bus: Option<&crate::native_bus::NativeBusSnapshot>,
    ) {
        let mut o = self.0.lock().unwrap();
        if o.active && o.finished.is_none() {
            o.native = Some((target, current, pending));
            if let Some(b) = bus {
                o.bus = Some((
                    b.error.is_some(),
                    b.overflow.is_some(),
                    b.eos,
                    b.state_messages,
                    b.async_done,
                ));
            }
        }
    }
    pub(crate) fn native_call(
        &self,
        operation: NativeCall,
        invoke: impl FnOnce() -> Result<gst::StateChangeSuccess, gst::StateChangeError>,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        // The initial discovery has exactly one PAUSED and one NULL call.
        // Retain the first observation of each; later calls must not overwrite
        // an outstanding call or its result. Never invoke native code locked.
        let observed = {
            let mut o = self.0.lock().unwrap();
            if o.active && o.call(operation).is_none() {
                *o.call(operation) = Some(CallObservation {
                    started: Instant::now(),
                    returned: None,
                });
                true
            } else {
                false
            }
        };
        let result = invoke();
        if observed {
            let mut o = self.0.lock().unwrap();
            if o.active {
                o.call(operation).as_mut().unwrap().returned = Some((Instant::now(), result));
            }
        }
        result
    }
    pub(crate) fn discovery_poll(&self, poll: DiscoveryPoll) {
        let mut o = self.0.lock().unwrap();
        if o.active && o.finished.is_none() {
            o.poll = Some(PollObservation {
                wait: poll.wait,
                iteration: poll.iteration,
                result: poll.result,
                slice_ns: bounded_u64(poll.slice.as_nanos()),
                started_us: bounded_u64(
                    poll.started
                        .saturating_duration_since(o.started)
                        .as_micros(),
                ),
                returned_us: bounded_u64(
                    poll.returned
                        .saturating_duration_since(o.started)
                        .as_micros(),
                ),
                call_us: bounded_u64(
                    poll.returned
                        .saturating_duration_since(poll.started)
                        .as_micros(),
                ),
                deadline_before: deadline_relation(poll.deadline, poll.started),
                deadline_after: deadline_relation(poll.deadline, poll.returned),
                reserved: poll.reserved,
                failed: poll.failed,
                overflow: poll.overflow,
            });
        }
    }
    pub(crate) fn freeze(&self) {
        let mut o = self.0.lock().unwrap();
        if o.active && o.finished.is_none() {
            o.finished = Some(Instant::now());
        }
    }
    pub(crate) fn finish(&self) {
        let mut o = self.0.lock().unwrap();
        if o.active {
            o.finished.get_or_insert_with(Instant::now);
            o.active = false;
        }
    }
    pub(crate) fn describe(&self) -> String {
        let o = self.0.lock().unwrap();
        let now = o.finished.unwrap_or_else(Instant::now);
        let elapsed = now.saturating_duration_since(o.started).as_millis();
        let remaining = o
            .deadline
            .map(|d| d.saturating_duration_since(now).as_millis().to_string())
            .unwrap_or_else(|| "unknown".into());
        let native = o
            .native
            .map(|(t, c, p)| format!("{t:?}/{c:?}/{p:?}"))
            .unwrap_or_else(|| "unknown".into());
        let bus = o
            .bus
            .map(|(e, overflow, eos, states, done)| {
                format!("error={e},overflow={overflow},eos={eos},states={states},async_done={done}")
            })
            .unwrap_or_else(|| "unknown".into());
        let mut result = format!(
            "scope={} phase={} elapsed_ms={elapsed} remaining_ms={remaining} last_native_target_current_pending={native} last_bus={bus}",
            bounded_label(o.scope),
            bounded_label(o.phase)
        );
        let calls = format!(
            " call_pause={} call_null={}",
            describe_call(o.pause.as_ref()),
            describe_call(o.null.as_ref())
        );
        let poll = describe_poll(o.poll.as_ref());
        // All fields are fixed ASCII labels, states, booleans and decimal numbers.
        // Reserve both call records and the last poll, truncating only the
        // original header. Their fixed-width scalar maxima fit within 512 B.
        result.truncate(512 - calls.len() - poll.len());
        result.push_str(&calls);
        result.push_str(&poll);
        result
    }
}

fn bounded_u64(value: u128) -> u64 {
    value.min(u64::MAX as u128) as u64
}

fn deadline_relation(deadline: Instant, observed: Instant) -> (bool, u64) {
    match deadline.checked_duration_since(observed) {
        Some(remaining) => (true, bounded_u64(remaining.as_micros())),
        None => (
            false,
            bounded_u64(observed.duration_since(deadline).as_micros()),
        ),
    }
}

fn describe_poll(poll: Option<&PollObservation>) -> String {
    let Some(poll) = poll else {
        return " discovery_poll=none".into();
    };
    let result = match poll.result {
        Ok(gst::StateChangeSuccess::Success) => "success",
        Ok(gst::StateChangeSuccess::Async) => "async",
        Ok(gst::StateChangeSuccess::NoPreroll) => "no-preroll",
        Err(_) => "failure",
    };
    let sign = |before| if before { '+' } else { '-' };
    // wait 1 is the initial pause; wait 2 follows collection/pad readiness.
    // deadline_us is signed remaining time at entry/return (+ not expired).
    format!(
        " discovery_poll={}:{}:{result},slice_ns={},start_us={},end_us={},call_us={},deadline_us={}{}/{}{},pads={}/{}/{}",
        poll.wait,
        poll.iteration,
        poll.slice_ns,
        poll.started_us,
        poll.returned_us,
        poll.call_us,
        sign(poll.deadline_before.0),
        poll.deadline_before.1,
        sign(poll.deadline_after.0),
        poll.deadline_after.1,
        poll.reserved,
        u8::from(poll.failed),
        u8::from(poll.overflow),
    )
}

fn bounded_label(label: &str) -> String {
    label
        .chars()
        .take(64)
        .map(|c| if c.is_ascii() { c } else { '?' })
        .collect()
}

fn describe_call(call: Option<&CallObservation>) -> String {
    let Some(call) = call else {
        return "not-entered".into();
    };
    let Some((returned, result)) = call.returned else {
        // Entry is a control-plane witness, not an identified blocked native
        // instruction. Do not let wall time mutate a finished observation.
        return "entered".into();
    };
    describe_returned_call(result, returned.saturating_duration_since(call.started))
}

fn describe_returned_call(
    result: Result<gst::StateChangeSuccess, gst::StateChangeError>,
    elapsed: Duration,
) -> String {
    let outcome = match result {
        Ok(gst::StateChangeSuccess::Success) => "returned-success",
        Ok(gst::StateChangeSuccess::Async) => "returned-async",
        Ok(gst::StateChangeSuccess::NoPreroll) => "returned-no-preroll",
        Err(_) => "returned-failure",
    };
    format!("{outcome},elapsed_ms={}", elapsed.as_millis())
}
