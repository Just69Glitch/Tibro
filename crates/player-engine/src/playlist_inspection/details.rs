//! Extra metadata from an explicitly requested protected stream inspection.
use super::{InspectionError, TechnicalInspection};
use crate::session::{TrackId, TrackKind};
use std::{
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct DetailedInspection {
    pub technical: TechnicalInspection,
    pub details: Option<DetailsMetadata>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetailsMetadata {
    pub container: Option<ContainerDetails>,
    pub estimated_file_bitrate_bps: Option<u64>,
    pub inspection_elapsed: Duration,
    pub streams: Vec<StreamDetails>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerDetails {
    pub media_type: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamDetails {
    pub track_id: TrackId,
    pub source_index: u32,
    pub kind: TrackKind,
    pub caps_media_type: Option<String>,
    pub profile: Option<String>,
    pub level: Option<String>,
    pub tagged_bitrate_bps: Option<u32>,
    pub tagged_nominal_bitrate_bps: Option<u32>,
    pub select: bool,
    pub unselect: bool,
    pub sparse: bool,
    pub video: Option<VideoFields>,
    pub audio: Option<AudioFields>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoFields {
    pub chroma_format: Option<String>,
    pub luma_depth_bits: Option<u32>,
    pub chroma_depth_bits: Option<u32>,
    pub colorimetry: Option<String>,
    pub raw_pixel_format: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioFields {
    pub channels: Option<u32>,
    pub channel_mask: Option<u64>,
    pub sample_rate_hz: Option<u32>,
    pub raw_sample_format: Option<String>,
    pub depth_bits: Option<u32>,
}

pub fn inspect_details(
    path: &Path,
    cancelled: Arc<AtomicBool>,
) -> Result<DetailedInspection, InspectionError> {
    super::inspect_acquired(path, cancelled, super::Depth::Details, || {})
}

fn text(value: &str) -> Result<String, InspectionError> {
    if super::valid_text(value, true) {
        Ok(value.to_owned())
    } else {
        Err(InspectionError::InvalidMetadata)
    }
}

fn string_field(
    caps: Option<&gstreamer::StructureRef>,
    field: &str,
) -> Result<Option<String>, InspectionError> {
    caps.and_then(|s| s.get::<&str>(field).ok())
        .map(text)
        .transpose()
}

fn positive(caps: Option<&gstreamer::StructureRef>, field: &str) -> Option<u32> {
    let s = caps?;
    s.get::<u32>(field)
        .ok()
        .or_else(|| s.get::<i32>(field).ok().and_then(|n| u32::try_from(n).ok()))
        .filter(|&n| n != 0)
}

// The GStreamer raw-format names specify the significant bits, including PCM
// stored in a wider word (for example S24_32LE). Other strings are unavailable.
fn raw_audio_depth(format: &str) -> Option<u32> {
    if matches!(format, "S8" | "U8") {
        return Some(8);
    }
    let sample = format
        .strip_suffix("LE")
        .or_else(|| format.strip_suffix("BE"))?;
    match sample {
        "S16" | "U16" => Some(16),
        "S18" | "U18" => Some(18),
        "S20" | "U20" | "S20_32" | "U20_32" => Some(20),
        "S24" | "U24" | "S24_32" | "U24_32" => Some(24),
        "S32" | "U32" | "F32" => Some(32),
        "F64" => Some(64),
        _ => None,
    }
}

pub(super) fn stream_details(
    stream: &gstreamer::Stream,
    track: &crate::session::TrackDescriptor,
) -> Result<StreamDetails, InspectionError> {
    use gstreamer as gst;
    let caps = stream.caps();
    let fixed = caps
        .as_ref()
        .filter(|caps| caps.size() == 1 && caps.is_fixed())
        .and_then(|caps| caps.structure(0));
    let media_type = fixed.map(|s| text(s.name().as_str())).transpose()?;
    let video = if track.kind == TrackKind::Video {
        Some(VideoFields {
            chroma_format: string_field(fixed, "chroma-format")?,
            luma_depth_bits: positive(fixed, "bit-depth-luma"),
            chroma_depth_bits: positive(fixed, "bit-depth-chroma"),
            colorimetry: string_field(fixed, "colorimetry")?,
            raw_pixel_format: if media_type.as_deref() == Some("video/x-raw") {
                string_field(fixed, "format")?
            } else {
                None
            },
        })
    } else {
        None
    };
    let audio = if track.kind == TrackKind::Audio {
        let raw_sample_format = if media_type.as_deref() == Some("audio/x-raw") {
            string_field(fixed, "format")?
        } else {
            None
        };
        Some(AudioFields {
            channels: positive(fixed, "channels"),
            sample_rate_hz: positive(fixed, "rate"),
            channel_mask: fixed
                .and_then(|s| s.get::<gst::Bitmask>("channel-mask").ok())
                .map(|mask| mask.0),
            depth_bits: positive(fixed, "depth")
                .or_else(|| raw_sample_format.as_deref().and_then(raw_audio_depth)),
            raw_sample_format,
        })
    } else {
        None
    };
    let tags = stream.tags();
    let flags = stream.stream_flags();
    Ok(StreamDetails {
        track_id: track.id.clone(),
        source_index: track.source_index,
        kind: track.kind,
        caps_media_type: media_type,
        profile: string_field(fixed, "profile")?,
        level: string_field(fixed, "level")?,
        tagged_bitrate_bps: tags
            .as_ref()
            .and_then(|t| t.get::<gst::tags::Bitrate>())
            .map(|v| v.get()),
        tagged_nominal_bitrate_bps: tags
            .as_ref()
            .and_then(|t| t.get::<gst::tags::NominalBitrate>())
            .map(|v| v.get()),
        select: flags.contains(gst::StreamFlags::SELECT),
        unselect: flags.contains(gst::StreamFlags::UNSELECT),
        sparse: flags.contains(gst::StreamFlags::SPARSE),
        video,
        audio,
    })
}

impl DetailedInspection {
    pub fn validate(&self) -> Result<(), InspectionError> {
        self.technical.validate()?;
        let Some(details) = &self.details else {
            return Ok(());
        };
        let tracks = &self.technical.inspection.info.tracks;
        if details.streams.len() != tracks.len()
            || details.container.as_ref().is_some_and(|c| {
                !super::valid_text(&c.media_type, true) || !super::valid_text(&c.description, true)
            })
        {
            return Err(InspectionError::InvalidMetadata);
        }
        let mut ids = std::collections::HashSet::with_capacity(tracks.len());
        let mut indices = std::collections::HashSet::with_capacity(tracks.len());
        for (s, track) in details.streams.iter().zip(tracks) {
            let v = s.video.as_ref();
            let a = s.audio.as_ref();
            if s.track_id != track.id
                || s.kind != track.kind
                || s.source_index != track.source_index
                || s.select != track.is_default
                || !ids.insert(&s.track_id)
                || !indices.insert(s.source_index)
                || v.is_some() != (s.kind == TrackKind::Video)
                || a.is_some() != (s.kind == TrackKind::Audio)
                || [
                    s.caps_media_type.as_deref(),
                    s.profile.as_deref(),
                    s.level.as_deref(),
                    v.and_then(|v| v.chroma_format.as_deref()),
                    v.and_then(|v| v.colorimetry.as_deref()),
                    v.and_then(|v| v.raw_pixel_format.as_deref()),
                    a.and_then(|a| a.raw_sample_format.as_deref()),
                ]
                .into_iter()
                .flatten()
                .any(|value| !super::valid_text(value, true))
            {
                return Err(InspectionError::InvalidMetadata);
            }
        }
        Ok(())
    }
}

pub fn estimated_file_bitrate(bytes: u64, duration: Option<Duration>) -> Option<u64> {
    let ns = duration?.as_nanos();
    u64::try_from((u128::from(bytes) * 8_000_000_000).checked_div(ns)?).ok()
}

pub(super) struct Capture {
    container: Option<ContainerDetails>,
    streams: Vec<gstreamer::Stream>,
}
impl Capture {
    pub(super) fn observe(
        pipeline: &gstreamer::Pipeline,
        streams: &[gstreamer::Stream],
        budget: &crate::session::TransitionBudget,
    ) -> Result<Self, InspectionError> {
        use gstreamer::prelude::*;
        super::check(budget)?;
        if streams.len() > 128 {
            return Err(InspectionError::InvalidMetadata);
        }
        // Pull-mode demuxers can operate without a negotiated CAPS event on
        // their sink. The same parse pipeline still retains the caps actually
        // detected from source bytes on its typefind element.
        let mut negotiated = None;
        let mut detected = None;
        let mut conflicting_detections = false;
        let mut demux_template = None;
        let mut demux_count = 0;
        let mut ambiguous = false;
        for (i, element) in pipeline.iterate_recurse().into_iter().enumerate() {
            super::check(budget)?;
            if i >= 512 {
                return Err(InspectionError::InvalidMetadata);
            }
            let Ok(element) = element else {
                ambiguous = true;
                break;
            };
            let Some(factory) = element.factory() else {
                continue;
            };
            if factory.name() == "typefind" {
                if let Some(caps) = element.property::<Option<gstreamer::Caps>>("caps")
                    && caps.size() == 1
                    && caps.is_fixed()
                {
                    if detected.as_ref().is_some_and(|old| old != &caps) {
                        conflicting_detections = true;
                    } else {
                        detected = Some(caps);
                    }
                }
            } else if factory.klass().split('/').any(|k| k == "Demuxer") {
                demux_count += 1;
                if let Some(pad) = element.static_pad("sink") {
                    demux_template = Some(pad.pad_template_caps());
                    if let Some(caps) = pad.current_caps()
                        && caps.size() == 1
                        && caps.is_fixed()
                    {
                        if negotiated.as_ref().is_some_and(|old| old != &caps) {
                            ambiguous = true;
                            break;
                        }
                        negotiated = Some(caps);
                    }
                }
            }
        }
        let caps = negotiated.or_else(|| {
            if demux_count != 1 || conflicting_detections {
                return None;
            }
            detected.filter(|caps| {
                demux_template
                    .as_ref()
                    .is_some_and(|t| t.can_intersect(caps))
            })
        });
        let container = if ambiguous {
            None
        } else {
            caps.as_ref()
                .and_then(|caps| caps.structure(0).map(|s| (s, caps)))
                .map(|(s, caps)| {
                    Ok::<_, InspectionError>(ContainerDetails {
                        media_type: text(s.name().as_str())?,
                        description: text(
                            gstreamer_pbutils::pb_utils_get_codec_description(caps).as_str(),
                        )?,
                    })
                })
                .transpose()?
        };
        Ok(Self {
            container,
            streams: streams.to_vec(),
        })
    }

    pub(super) fn bind(
        self,
        discovery: &crate::session::Discovery,
        identity: &player_state::SourceIdentity,
        budget: &crate::session::TransitionBudget,
        started: std::time::Instant,
    ) -> Result<DetailsMetadata, InspectionError> {
        let info = &discovery.info;
        if self.streams.len() != info.tracks.len() || discovery.ids.len() != info.tracks.len() {
            return Err(InspectionError::InvalidMetadata);
        }
        let mut streams = Vec::with_capacity(info.tracks.len());
        for ((track, (key, native)), observed) in
            info.tracks.iter().zip(&discovery.ids).zip(self.streams)
        {
            super::check(budget)?;
            if key != &track.id
                || observed.stream_id().as_ref().map(|s| s.as_str()) != Some(native.as_str())
            {
                return Err(InspectionError::InvalidMetadata);
            }
            streams.push(stream_details(&observed, track)?);
        }
        Ok(DetailsMetadata {
            container: self.container,
            streams,
            inspection_elapsed: started.elapsed(),
            estimated_file_bitrate_bps: estimated_file_bitrate(identity.byte_len, info.duration),
        })
    }
}
