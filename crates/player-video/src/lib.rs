//! Recover an explicitly signalled AVC video range that can be omitted by h264parse
//! when the SPS leaves colour primaries or transfer unspecified.
use gstreamer as gst;
use gstreamer_video::{VideoColorMatrix, VideoColorRange, VideoColorimetry};

mod avc;
mod files_only;
pub mod hdr;
mod typefind_hold;
pub use files_only::init;
pub use typefind_hold::TypefindHold;

use avc::signalled_range;
use gst::prelude::*;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Install a serialized input-caps correction on a D3D12 H.264 decoder only.
/// Call from the owning pipeline's deep-element-added handler before negotiation.
pub fn observe_decoder(element: &gst::Element) {
    let Some(factory) = element.factory() else {
        return;
    };
    if factory.plugin_name().is_some_and(|name| name == "d3d12")
        && factory.name().starts_with("d3d12h264")
        && factory.name().ends_with("dec")
    {
        observe_input(element);
    }
}

/// A decoder can keep its last pictures, and any gap behind them, until the stream ends. After
/// a jump past the last picture the output waits for them. With full queues the end cannot be
/// read either, so nothing would ever come. This keeps the first gap the output has to play.
#[derive(Clone, Default)]
pub struct HeldGap(Arc<Mutex<Held>>);
#[derive(Default)]
struct Held {
    output: gst::glib::WeakRef<gst::Pad>,
    gap: Option<(gst::event::Segment<gst::Event>, gst::Event, Instant)>,
    /// The output got a picture, or the gap, since the last jump.
    served: bool,
}
impl HeldGap {
    /// Call from the owning pipeline's deep-element-added handler.
    pub fn watch(&self, element: &gst::Element) {
        let video = gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO;
        if !element.factory().is_some_and(|f| f.has_type(video)) {
            return;
        }
        let (Some(input), Some(output)) = (element.static_pad("sink"), element.static_pad("src"))
        else {
            return;
        };
        self.watch_pads(&input, &output);
    }
    fn watch_pads(&self, input: &gst::Pad, output: &gst::Pad) {
        self.0.lock().unwrap().output = output.downgrade();
        let held = self.0.clone();
        output.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            held.lock().unwrap().served = true;
            gst::PadProbeReturn::Ok
        });
        let this = self.clone();
        let events = gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH;
        input.add_probe(events, move |input, info| {
            let Some(event) = info.event() else {
                return gst::PadProbeReturn::Ok;
            };
            match event.view() {
                gst::EventView::FlushStop(_) | gst::EventView::StreamStart(_) => {
                    let mut held = this.0.lock().unwrap();
                    (held.gap, held.served) = (None, false);
                }
                gst::EventView::Gap(gap) => {
                    let (from, length) = gap.get();
                    if let Some(segment) = input.sticky_event::<gst::event::Segment>(0)
                        && let Some(time) = segment.segment().downcast_ref::<gst::ClockTime>()
                        && time
                            .clip(from, length.and_then(|l| from.checked_add(l)))
                            .is_some()
                    {
                        // Matroska can declare a gap from 4 to 16 s before sending
                        // reordered pictures at 8 and 12 s. At an 11 s seek the
                        // sink would finish preroll on the gap and wait for Play.
                        // Another gap starting AFTER the target can overtake it
                        // too. Retain the first for send()'s bounded fallback.
                        let mut held = this.0.lock().unwrap();
                        if !held.served {
                            held.gap
                                .get_or_insert_with(|| (segment, event.clone(), Instant::now()));
                            if length.is_some() {
                                return gst::PadProbeReturn::Drop;
                            }
                        }
                    }
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        });
    }
    /// Call while a jump waits for a picture. Sends the gap around the decoder, unless it only
    /// just came: the end may follow it, and the decoder then gives its pictures itself.
    pub fn send(&self) {
        let (output, segment, gap) = {
            let mut held = self.0.lock().unwrap();
            let output = held.output.upgrade().filter(|o| o.has_current_caps());
            if held.served {
                return;
            }
            let Some(output) = output else {
                return;
            };
            let old = |gap: &mut (_, _, Instant)| gap.2.elapsed() > Duration::from_millis(200);
            let Some((segment, gap, _)) = held.gap.take_if(old) else {
                return;
            };
            held.served = true;
            (output, segment, gap)
        };
        // The decoder sends its segment with the first picture, so perhaps not yet.
        let sent = output.sticky_event::<gst::event::Segment>(0);
        if sent.is_none_or(|sent| sent.seqnum() != segment.seqnum()) {
            output.push_event(segment);
        }
        output.push_event(gap);
    }
}

fn observe_input(element: &gst::Element) {
    let Some(input) = element.static_pad("sink") else {
        return;
    };
    input.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &mut info.data
            && let gst::EventView::Caps(caps) = event.view()
            && let Some(updated) = recover_caps(caps.caps())
        {
            *event = gst::event::Caps::builder(&updated)
                .seqnum(event.seqnum())
                .running_time_offset(event.running_time_offset())
                .build();
        }
        gst::PadProbeReturn::Ok
    });
}

fn recover_caps(caps: &gst::CapsRef) -> Option<gst::Caps> {
    if !caps.is_fixed() {
        return None;
    }
    let s = caps.structure(0)?;
    if s.name() != "video/x-h264"
        || s.get::<&str>("stream-format").ok()? != "avc"
        || s.get::<&str>("alignment").ok()? != "au"
    {
        return None;
    }
    let color: VideoColorimetry = s.get::<&str>("colorimetry").ok()?.parse().ok()?;
    if color.range() != VideoColorRange::Unknown || color.matrix() != VideoColorMatrix::Bt709 {
        return None;
    }
    let codec_data = s.get::<gst::Buffer>("codec_data").ok()?;
    if codec_data.size() > 4096 {
        return None;
    }
    let data = codec_data.map_readable().ok()?;
    let (width, height, full) = signalled_range(&data)?;
    if width != u32::try_from(s.get::<i32>("width").ok()?).ok()?
        || height != u32::try_from(s.get::<i32>("height").ok()?).ok()?
    {
        return None;
    }
    let range = if full {
        VideoColorRange::Range0_255
    } else {
        VideoColorRange::Range16_235
    };
    let mut updated = caps.to_owned();
    updated.make_mut().structure_mut(0)?.set(
        "colorimetry",
        VideoColorimetry::new(range, color.matrix(), color.transfer(), color.primaries())
            .to_string(),
    );
    Some(updated)
}
