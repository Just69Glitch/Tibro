//! Read from the settled graph on the native control owner only.
use super::{AudioGraph, Discovery};
use crate::{contracts::AvSelection, route_context::*, session::TrackKind};
use gstreamer::{self as gst, prelude::*};

// Charge conservative groups of native accesses before each step. Iterator
// errors (including Resync) terminate a branch, never retry on a moving graph.
struct Budget(u16);
impl Budget {
    fn spend(&mut self, n: u16) -> Result<(), Boundary> {
        self.0 = self.0.checked_sub(n).ok_or(Boundary::Limit)?;
        Ok(())
    }
}
fn caps(pad: &gst::Pad, kind: Kind) -> Option<Caps> {
    let caps = pad.current_caps()?;
    if caps.size() != 1 {
        return None;
    }
    let s = caps.structure(0)?;
    let expected = match kind {
        Kind::Audio => "audio/x-raw",
        Kind::Video => "video/x-raw",
    };
    if s.name() != expected {
        return None;
    }
    let positive = |name| {
        s.get::<i32>(name)
            .ok()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
    };
    Some(Caps {
        format: s.get::<&str>("format").ok().and_then(format_name),
        width: positive("width"),
        height: positive("height"),
        hz: positive("rate"),
        channels: positive("channels"),
        fps: s
            .get::<gst::Fraction>("framerate")
            .ok()
            .filter(|f| f.numer() >= 0 && f.denom() > 0)
            .map(|f| (f.numer(), f.denom())),
        mask: s.get::<gst::Bitmask>("channel-mask").ok().map(|m| m.0),
        layout: s.get::<&str>("layout").ok().and_then(layout_name),
    })
}
fn sink_caps(e: &gst::Element, kind: Kind) -> Option<Caps> {
    caps(&e.static_pad("sink")?, kind)
}
fn factory(e: &gst::Element) -> Option<String> {
    let f = e.factory()?;
    let n = f.name();
    factory_name(n.as_str()).then(|| n.to_string())
}

struct Terminal {
    boundary: Boundary,
    decoder: Option<String>,
    egress: Caps,
}
// A prepared branch has four fixed single-input elements between the keyed
// volume and its registered queue. Follow their current links from this exact
// output; selected-track order never establishes which queue belongs to it.
fn prepared_prefix(
    mut pad: gst::Pad,
    registered: &[gst::Pad],
    budget: &mut Budget,
) -> Result<gst::Pad, Boundary> {
    use Boundary::Unavailable;
    for factory in ["capsfilter", "audioresample", "audioconvert", "queue"] {
        // Parent, factory/name, exact src, sink and its peer fit within eight.
        budget.spend(8)?;
        let element = pad.parent_element().ok_or(Unavailable)?;
        if !element.factory().is_some_and(|f| f.name() == factory)
            || element.static_pad("src").as_ref() != Some(&pad)
        {
            return Err(Unavailable);
        }
        let sink = element.static_pad("sink").ok_or(Unavailable)?;
        if factory == "queue" && !registered.contains(&sink) {
            return Err(Unavailable);
        }
        pad = sink.peer().ok_or(Unavailable)?;
    }
    Ok(pad)
}

fn trace(
    output: &gst::Element,
    kind: Kind,
    raw: &str,
    prepared_sinks: Option<&[gst::Pad]>,
    budget: &mut Budget,
) -> Result<Terminal, Boundary> {
    use Boundary::Unavailable;
    budget.spend(8)?;
    if kind == Kind::Audio {
        let mixer = output
            .static_pad("src")
            .and_then(|p| p.peer())
            .and_then(|p| p.parent_element())
            .and_then(|e| e.factory())
            .ok_or(Unavailable)?;
        if mixer.name() != "audiomixer" {
            return Err(Unavailable);
        }
    }
    let mut pad = output
        .static_pad("sink")
        .and_then(|p| p.peer())
        .ok_or(Unavailable)?;
    if let Some(registered) = prepared_sinks {
        pad = prepared_prefix(pad, registered, budget)?;
    }
    let mut verified = false;
    loop {
        budget.spend(8)?;
        // An internal proxy associated with a sink ghost crosses back to the
        // external feeding element. The outer source ghost goes inward.
        let parent = pad.parent().ok_or(Unavailable)?;
        if let Some(outer) = parent.downcast_ref::<gst::GhostPad>() {
            if outer.direction() != gst::PadDirection::Sink {
                return Err(Unavailable);
            }
            pad = outer.peer().ok_or(Unavailable)?;
            continue;
        }
        let element = parent.downcast::<gst::Element>().map_err(|_| Unavailable)?;
        let f = element.factory();
        if let Some(ghost) = pad.downcast_ref::<gst::GhostPad>() {
            if f.as_ref().is_some_and(|f| f.name() == "uridecodebin3") {
                if pad.stream_id().as_deref() != Some(raw) {
                    return Err(Unavailable);
                }
                verified = true;
            }
            pad = ghost.target().ok_or(Unavailable)?;
            continue;
        }
        let f = f.ok_or(Unavailable)?;
        let class = f.klass();
        if verified && !element.is::<gst::Bin>() {
            let media_class = match kind {
                Kind::Audio => "Audio",
                Kind::Video => "Video",
            };
            let decoder = class.split('/').any(|s| s == "Decoder")
                && class.split('/').any(|s| s == media_class);
            let demux = class.split('/').any(|s| s == "Demuxer");
            if decoder || demux {
                budget.spend(16)?;
                let egress = caps(&pad, kind).ok_or(Unavailable)?;
                let name = f.name();
                if decoder && !factory_name(name.as_str()) {
                    return Err(Unavailable);
                }
                return Ok(Terminal {
                    boundary: if decoder {
                        Boundary::Decoder
                    } else {
                        Boundary::RawPassThrough
                    },
                    decoder: decoder.then(|| name.to_string()),
                    egress,
                });
            }
        }
        // multiqueue implements an internal-links iterator for each queue
        // pair. Everywhere else follow only a single unambiguous sink.
        budget.spend(6)?;
        let mut inputs = if f.name() == "multiqueue" {
            pad.iterate_internal_links()
        } else {
            element.iterate_sink_pads()
        };
        let input = inputs.next().map_err(|_| Unavailable)?.ok_or(Unavailable)?;
        if inputs.next().map_err(|_| Unavailable)?.is_some()
            || input.direction() != gst::PadDirection::Sink
        {
            return Err(Unavailable);
        }
        pad = input.peer().ok_or(Unavailable)?;
    }
}
impl AudioGraph {
    pub(crate) fn observe_route(
        &self,
        discovery: &Discovery,
        av: &AvSelection,
        record: &mut RouteContext,
    ) {
        let mut budget = Budget(512);
        // Includes both sink cap reads, factory lookup and clock type checks.
        if budget.spend(48).is_err() {
            return;
        }
        record.graph = Graph::Active;
        record.selected_audio = self.tracks.len().try_into().unwrap_or(u32::MAX);
        record.selected_video = self.video_output.is_some();
        record.clock_policy = Some(self.clock_policy);
        record.clock_class = self.pipeline.clock().map(|clock| {
            let ty = clock.type_();
            if gst::glib::Type::from_name("GstAudioClock").is_some_and(|t| ty.is_a(t)) {
                ClockClass::Audio
            } else if clock.is::<gst::SystemClock>() {
                ClockClass::System
            } else {
                ClockClass::Other
            }
        });
        record.audio_sink = if !self.has_audio {
            AudioSink::NoAudio
        } else if self.capture_sink.is_some() {
            AudioSink::Capture
        } else {
            AudioSink::Device
        };
        if self.has_audio {
            record.sink_factory = factory(&self.output);
            record.audio_ingress = sink_caps(&self.output, Kind::Audio);
        }
        record.video_ingress = self
            .video_output
            .as_ref()
            .and_then(|v| sink_caps(v, Kind::Video));
        for track in &discovery.info.tracks {
            let (kind, element) = match track.kind {
                TrackKind::Audio => {
                    let Some((e, _)) = self.tracks.get(&track.id) else {
                        continue;
                    };
                    (Kind::Audio, e)
                }
                TrackKind::Video if av.video.as_ref() == Some(&track.id) => {
                    let Some(e) = self.video_output.as_ref() else {
                        continue;
                    };
                    (Kind::Video, e)
                }
                _ => continue,
            };
            if record.branches.len() == 16 {
                record.omitted = record.omitted.saturating_add(1);
                continue;
            }
            let prepared = self.prepared.as_ref().filter(|_| kind == Kind::Audio);
            let artifact_id = prepared.and_then(|p| p.raw_id(&track.id).ok());
            let raw = if prepared.is_some() {
                artifact_id.as_deref()
            } else {
                discovery
                    .ids
                    .iter()
                    .find(|(id, _)| id == &track.id)
                    .map(|(_, raw)| raw.as_str())
            };
            let result = raw.ok_or(Boundary::Unavailable).and_then(|id| {
                trace(
                    element,
                    kind,
                    id,
                    prepared.map(|_| self.prepared_sinks.as_slice()),
                    &mut budget,
                )
            });
            let (boundary, decoder, egress) = match result {
                Ok(t) => (t.boundary, t.decoder, Some(t.egress)),
                Err(e) => (e, None, None),
            };
            record.branches.push(Branch {
                kind,
                index: track.source_index,
                source: if prepared.is_some() {
                    Source::Prepared
                } else {
                    Source::Original
                },
                boundary,
                decoder,
                egress,
            });
        }
    }
}
