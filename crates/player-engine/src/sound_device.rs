//! The sound device under the smooth speed route: whether it fits, and when Windows picks another.
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as app;
use std::sync::{
    Mutex, Once, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

static CHANGES: AtomicU64 = AtomicU64::new(0);
/// Until then come the devices that were there already.
static LISTED: AtomicBool = AtomicBool::new(false);
/// It has to outlive every player in the process.
static LIST: OnceLock<gst::DeviceProvider> = OnceLock::new();
/// The output the user has chosen, by the id Windows gives it. Without one the default plays.
static CHOSEN: Mutex<Option<String>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundOutput {
    pub id: String,
    pub name: String,
}
/// The sound outputs that are connected now. Empty until Windows has listed them.
pub fn outputs() -> Vec<SoundOutput> {
    changes();
    let Some(list) = LIST.get() else {
        return Vec::new();
    };
    let mut found: Vec<_> = (list.devices().iter())
        .filter(|d| d.has_classes("Audio/Sink") && !is_default(d))
        .filter_map(|d| {
            let id = endpoint(d)?;
            let name = d.display_name().to_string();
            Some(SoundOutput { id, name })
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found.dedup_by(|a, b| a.id == b.id);
    found
}
/// Resolve the default alias without changing the chosen sink.
pub fn default_output_id() -> Option<String> {
    let devices = LIST.get()?.devices();
    endpoint(devices.iter().find(|d| is_default(d))?)
}
/// Plays on this output from now on, also in a film that is open. If it is not connected, the
/// default plays until it is.
pub fn choose(id: Option<String>) {
    let mut chosen = CHOSEN.lock().unwrap_or_else(|e| e.into_inner());
    if *chosen != id {
        *chosen = id;
        CHANGES.fetch_add(1, Ordering::AcqRel);
    }
}
pub(crate) fn set_device(sink: &gst::Element) {
    let chosen = CHOSEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(id) = chosen else { return };
    // A film that opens with the player comes before the list, which takes a moment. Without
    // the list the chosen output would look disconnected.
    changes();
    let start = Instant::now();
    while !LISTED.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(2));
    }
    if outputs().iter().any(|o| o.id == id) {
        sink.set_property("device", id);
    }
}
/// `{0.0.0.00000000}.{...}`, which both outputs understand. The list wraps it in a longer path.
fn endpoint(device: &gst::Device) -> Option<String> {
    let properties = device.properties()?;
    ["device.actual-id", "device.id"].iter().find_map(|name| {
        let id = properties.get::<String>(*name).ok()?.to_ascii_lowercase();
        let start = id.find("{0.0.")?;
        let end = start + id[start..].find("}.{")? + 3;
        Some(id[start..end + id[end..].find('}')? + 1].to_owned())
    })
}

/// How often Windows has picked another sound device since the first call.
pub(crate) fn changes() -> u64 {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("tibro-sound-devices".into())
            .spawn(watch);
    });
    CHANGES.load(Ordering::Acquire)
}

/// Windows' own list of devices. A `DeviceMonitor` would ask every list that GStreamer has. The one
/// for ASIO loads the drivers of the sound hardware, and that can reset the output of all programs.
fn windows_list() -> Option<gst::DeviceProvider> {
    gst::DeviceProviderFactory::by_name("wasapi2deviceprovider")
}

fn watch() {
    if let Some(list) = windows_list() {
        follow(list);
    }
    // Also without a list, so that nobody waits for it.
    LISTED.store(true, Ordering::Release);
}

fn follow(list: gst::DeviceProvider) {
    list.bus().set_sync_handler(|_, message| {
        let device = match message.view() {
            gst::MessageView::DeviceAdded(m) => Some(m.device()),
            gst::MessageView::DeviceChanged(m) => Some(m.device_changed().0),
            gst::MessageView::DeviceRemoved(m) => Some(m.device()),
            _ => None,
        };
        if LISTED.load(Ordering::Acquire) && device.is_some_and(|d| matters(&d)) {
            CHANGES.fetch_add(1, Ordering::AcqRel);
        }
        gst::BusSyncReply::Drop
    });
    if list.start().is_ok() {
        let _ = LIST.set(list);
    }
}

/// The default counts even with a choice, as it plays while the chosen one is not connected.
fn matters(device: &gst::Device) -> bool {
    let chosen = CHOSEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    is_default(device) || (chosen.is_some() && chosen == endpoint(device))
}

/// Windows lists its default output once more, as an entry that follows its choice. The list also
/// has a default microphone.
fn is_default(device: &gst::Device) -> bool {
    device.has_classes("Audio/Sink")
        && (device.properties()).is_some_and(|p| p.get("device.default") == Ok(true))
}

/// Why the smooth route cannot use the default device.
pub(crate) fn misfit(path: &std::path::Path, capture: bool) -> Option<String> {
    let _ = path;
    if capture {
        return None;
    }
    let sink = match crate::audio::smooth_output() {
        Ok(sink) => sink,
        Err(e) => return Some(e.to_string()),
    };
    check(sink, &crate::audio::caps()).err()
}

/// Tries the default device with one silent block. `sink` must be a new element.
/// Every time on the smooth route is measured for a queue of two 10 ms periods, to which the
/// output adds one period of latency. Another queue or format does not fit.
fn check(sink: gst::Element, caps: &gst::Caps) -> Result<(), String> {
    let pipeline = gst::Pipeline::new();
    let mut caps = caps.clone();
    // The converter in the real graph adds the speaker positions.
    caps.make_mut().set("channel-mask", gst::Bitmask::new(3));
    let latency = (|| {
        let source = app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .build();
        pipeline.add_many([source.upcast_ref::<gst::Element>(), &sink])?;
        source.link(&sink)?;
        // The output tells its own latency only behind a live source.
        sink.static_pad("sink").ok_or("no pad")?.add_probe(
            gst::PadProbeType::QUERY_UPSTREAM,
            |_, info| match info.query_mut().map(|q| q.view_mut()) {
                Some(gst::QueryViewMut::Latency(q)) => {
                    q.set(true, gst::ClockTime::ZERO, None);
                    gst::PadProbeReturn::Handled
                }
                _ => gst::PadProbeReturn::Ok,
            },
        );
        pipeline.set_state(gst::State::Paused)?;
        let mut silence = gst::Buffer::from_slice([0u8; 480 * 8]);
        {
            let block = silence.get_mut().ok_or("no block")?;
            block.set_pts(gst::ClockTime::ZERO);
            block.set_duration(gst::ClockTime::from_mseconds(10));
        }
        source.push_buffer(silence)?;
        pipeline.state(gst::ClockTime::from_seconds(2)).0?;
        let mut query = gst::query::Latency::new();
        if !sink.query(&mut query) {
            return Err("no latency".into());
        }
        let deadline = sink.property::<gst::ClockTime>("processing-deadline");
        Ok::<_, Box<dyn std::error::Error>>(query.result().1.saturating_sub(deadline))
    })();
    let _ = pipeline.set_state(gst::State::Null);
    match latency {
        Ok(latency) if latency == gst::ClockTime::from_mseconds(30) => Ok(()),
        Ok(latency) => Err(format!("the sound device has a queue of {latency}")),
        Err(e) => Err(format!(
            "the sound device does not take 48 kHz stereo ({e})"
        )),
    }
}
