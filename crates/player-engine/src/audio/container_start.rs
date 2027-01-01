//! Finite-file late container identity boundary for the pinned Matroska and MP4 parsers.
//! A container start that arrives after the tracks were exposed overwrites their IDs in
//! matroskademux. qtdemux drops them all and reports "no known streams found".
use gst::prelude::*;
use gstreamer as gst;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

pub(crate) struct State {
    valid: AtomicBool,
    src_count: AtomicUsize,
}

impl State {}

struct Record {
    identity: usize,
    lifetime: Weak<()>,
}

// Construction only: no streaming or pad callback takes this lock. A token
// owned solely by an element signal closure tracks native lifetime even when
// qualification retains State after teardown. Scalar identities are never
// dereferenced, and expired records are pruned before address comparisons.
static INSTALLATIONS: Mutex<Vec<Record>> = Mutex::new(Vec::new());
const MAX_INSTALLATIONS: usize = 64;

pub(super) fn install(element: &gst::Element, expected: Arc<[String]>) -> Option<Arc<State>> {
    install_with_registry(element, expected, &INSTALLATIONS)
}

fn install_with_registry(
    element: &gst::Element,
    expected: Arc<[String]>,
    registry: &Mutex<Vec<Record>>,
) -> Option<Arc<State>> {
    // The caller is the single synchronous deep-added hook in AudioGraph.
    // Pinned parsebin adds its new, locked demux before READY, pad handlers or
    // activation. These checks qualify that quiescent construction contract;
    // they are not a race-free snapshot/registration fallback for active bins.
    if !element
        .factory()
        .is_some_and(|f| matches!(f.name().as_str(), "matroskademux" | "qtdemux"))
        || element.current_state() != gst::State::Null
        || element.pending_state() != gst::State::VoidPending
    {
        return None;
    }
    let sink = element.static_pad("sink")?;
    if sink.direction() != gst::PadDirection::Sink
        || sink.is_active()
        || !element.src_pads().is_empty()
    {
        return None;
    }

    let identity = element.as_ptr() as usize;
    let mut installations = registry.lock().ok()?;
    installations.retain(|record| record.lifetime.strong_count() != 0);
    if installations.len() >= MAX_INSTALLATIONS
        || installations
            .iter()
            .any(|record| record.identity == identity)
    {
        return None;
    }

    let state = Arc::new(State {
        valid: AtomicBool::new(false),
        src_count: AtomicUsize::new(0),
    });
    let probe_state = state.clone();
    sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(event) = info.event() else {
            return gst::PadProbeReturn::Ok;
        };
        if !probe_state.valid.load(Ordering::Acquire)
            || probe_state.src_count.load(Ordering::Acquire) == 0
            || !is_container_start(event, &expected)
        {
            return gst::PadProbeReturn::Ok;
        }

        // Do not take, rebuild or store the event. Native probe teardown owns
        // its release; Drop skips forwarding and successful sink sticky store.
        gst::PadProbeReturn::Drop
    })?;

    let lifetime = Arc::new(());
    let weak_lifetime = Arc::downgrade(&lifetime);
    let added_state = state.clone();
    element.connect_pad_added(move |_, pad| {
        let _native_lifetime = &lifetime;
        if pad.direction() == gst::PadDirection::Src
            && added_state
                .src_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    count.checked_add(1)
                })
                .is_err()
        {
            added_state.valid.store(false, Ordering::Release);
        }
    });
    let removed_state = state.clone();
    element.connect_pad_removed(move |_, pad| {
        if pad.direction() == gst::PadDirection::Src
            && removed_state
                .src_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    count.checked_sub(1)
                })
                .is_err()
        {
            removed_state.valid.store(false, Ordering::Release);
        }
    });
    // The safe signal APIs return installed IDs, not fallible results. Keep
    // duplicate exclusion until both handlers exist, then publish protection.
    installations.push(Record {
        identity,
        lifetime: weak_lifetime,
    });
    state.valid.store(true, Ordering::Release);
    Some(state)
}

pub(super) fn is_container_start(event: &gst::EventRef, expected: &[String]) -> bool {
    let gst::EventView::StreamStart(start) = event.view() else {
        return false;
    };
    let Some(flags) = event
        .structure()
        .and_then(|structure| structure.value("flags").ok())
    else {
        return false;
    };
    // stream_flags() truncates unknown bits in the pinned Rust binding. Read
    // the typed value through safe GLib APIs so *all* nonzero bits refuse.
    if flags.type_() != gst::StreamFlags::static_type()
        || gst::glib::FlagsClass::new::<gst::StreamFlags>().is_set(flags, u32::MAX)
    {
        return false;
    }
    let raw_id = start.stream_id();
    !raw_id.is_empty()
        && !expected.is_empty()
        && start.group_id().is_some()
        && start.stream().is_none()
        && expected.iter().all(|id| {
            id.strip_prefix(raw_id)
                .and_then(|suffix| suffix.strip_prefix('/'))
                .is_some_and(|suffix| !suffix.is_empty())
        })
}
