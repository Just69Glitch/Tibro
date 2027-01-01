//! Metadata-only protected-source inspection. No playback owner is retained.
pub mod details;
pub use details::{DetailedInspection, DetailsMetadata, inspect_details};

use crate::{
    session::{MediaInfo, SessionError, TransitionBudget},
    subtitle_session::{CaptionFailure, CaptionSource},
};
use player_state::SourceIdentity;
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

#[derive(Clone, Debug)]
pub struct Inspection {
    pub source: SourceIdentity,
    pub info: MediaInfo,
}
/// Coded stream dimensions and nominal caps rate, not display geometry or FPS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoTechnical {
    pub track_id: crate::session::TrackId,
    pub source_index: u32,
    pub dimensions: Option<(u32, u32)>,
    pub nominal_fps: Option<(u32, u32)>,
}
#[derive(Clone, Debug)]
pub struct TechnicalInspection {
    pub inspection: Inspection,
    pub video: Vec<VideoTechnical>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectionError {
    Cancelled,
    Timeout,
    Source,
    Native,
    InvalidMetadata,
}
impl std::fmt::Display for InspectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "playlist inspection cancelled",
            Self::Timeout => "playlist inspection timed out",
            Self::Source => "playlist source could not be acquired",
            Self::Native => "playlist metadata discovery failed",
            Self::InvalidMetadata => "playlist metadata exceeds bounded inventory",
        })
    }
}
impl std::error::Error for InspectionError {}
impl Inspection {
    pub fn validate(&self) -> Result<(), InspectionError> {
        validate_parts(&self.source, &self.info)
    }
}
impl TechnicalInspection {
    pub fn validate(&self) -> Result<(), InspectionError> {
        self.inspection.validate()?;
        if self.video.len() > 128 {
            return Err(InspectionError::InvalidMetadata);
        }
        let mut ids = HashSet::with_capacity(self.video.len());
        for video in &self.video {
            let pair_is_valid = |pair: Option<(u32, u32)>| {
                pair.is_none_or(|(first, second)| {
                    first > 0 && second > 0 && first <= i32::MAX as u32 && second <= i32::MAX as u32
                })
            };
            if !ids.insert(&video.track_id)
                || !pair_is_valid(video.dimensions)
                || !pair_is_valid(video.nominal_fps)
                || !self.inspection.info.tracks.iter().any(|track| {
                    track.id == video.track_id
                        && track.source_index == video.source_index
                        && track.kind == crate::session::TrackKind::Video
                })
            {
                return Err(InspectionError::InvalidMetadata);
            }
        }
        Ok(())
    }
}
pub fn inspect_technical(
    path: &Path,
    cancelled: Arc<AtomicBool>,
) -> Result<TechnicalInspection, InspectionError> {
    inspect_technical_with(path, cancelled, || {})
}
fn inspect_technical_with(
    path: &Path,
    cancelled: Arc<AtomicBool>,
    before_publish: impl FnOnce(),
) -> Result<TechnicalInspection, InspectionError> {
    inspect_acquired(path, cancelled, Depth::Technical, before_publish).map(|v| v.technical)
}
type VideoCaps = (Option<(u32, u32)>, Option<(u32, u32)>);
fn technical_video_caps(caps: &str) -> VideoCaps {
    // Match the existing protected-source raw-caps bound. These are metadata
    // scalars; no decoder-sized allocation is made from their values.
    if caps.len() > 16 * 1024 * 1024 || caps.contains('\0') {
        return (None, None);
    }
    let Ok(caps) = caps.parse::<gstreamer::Caps>() else {
        return (None, None);
    };
    if caps.size() != 1 || !caps.is_fixed() {
        return (None, None);
    }
    let Some(structure) = caps.structure(0) else {
        return (None, None);
    };
    if !structure.name().starts_with("video/") && !structure.name().starts_with("image/") {
        return (None, None);
    }
    let dimensions = match (
        structure.get::<i32>("width"),
        structure.get::<i32>("height"),
    ) {
        (Ok(width), Ok(height)) if width > 0 && height > 0 => Some((width as u32, height as u32)),
        _ => None,
    };
    let nominal_fps = structure
        .get::<gstreamer::Fraction>("framerate")
        .ok()
        .filter(|rate| rate.numer() > 0 && rate.denom() > 0)
        .map(|rate| (rate.numer() as u32, rate.denom() as u32));
    (dimensions, nominal_fps)
}
fn technical_video_inventory(
    info: &MediaInfo,
    ids: &[(crate::session::TrackId, String)],
    collection: &[(String, String)],
    budget: &TransitionBudget,
) -> Result<Vec<VideoTechnical>, InspectionError> {
    check(budget)?;
    if info.tracks.len() > 128 || ids.len() > 128 || collection.len() > 128 {
        return Err(InspectionError::InvalidMetadata);
    }
    let mut video = Vec::new();
    for track in info
        .tracks
        .iter()
        .filter(|track| track.kind == crate::session::TrackKind::Video)
    {
        check(budget)?;
        let native = {
            let mut matching = ids.iter().filter(|(id, _)| id == &track.id);
            match (matching.next(), matching.next()) {
                (Some((_, native)), None) => Some(native),
                _ => None,
            }
        };
        let caps = native.and_then(|native| {
            let mut matching = collection.iter().filter(|(id, _)| id == native);
            match (matching.next(), matching.next()) {
                (Some((_, caps)), None) => Some(caps.as_str()),
                _ => None,
            }
        });
        let (dimensions, nominal_fps) = caps.map_or((None, None), technical_video_caps);
        check(budget)?;
        video.push(VideoTechnical {
            track_id: track.id.clone(),
            source_index: track.source_index,
            dimensions,
            nominal_fps,
        });
    }
    check(budget)?;
    Ok(video)
}
pub fn inspect(path: &Path, cancelled: Arc<AtomicBool>) -> Result<Inspection, InspectionError> {
    inspect_with(path, cancelled, || {})
}
fn inspect_with(
    path: &Path,
    cancelled: Arc<AtomicBool>,
    before_publish: impl FnOnce(),
) -> Result<Inspection, InspectionError> {
    inspect_acquired(path, cancelled, Depth::Basic, before_publish).map(|v| v.technical.inspection)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    Basic,
    Technical,
    Details,
}
fn inspect_acquired(
    path: &Path,
    cancelled: Arc<AtomicBool>,
    depth: Depth,
    before_publish: impl FnOnce(),
) -> Result<DetailedInspection, InspectionError> {
    // A single deadline/cancellation owner spans acquisition, real discovery,
    // identity capture, copying and publication. No uncancellable probe thread.
    let budget = TransitionBudget::new(Some(cancelled), None);
    check(&budget)?;
    if !path.to_str().is_some_and(|value| valid_text(value, true)) {
        return Err(InspectionError::InvalidMetadata);
    }
    let started = (depth == Depth::Details).then(std::time::Instant::now);
    let mut capture = None;
    let acquired = if started.is_some() {
        CaptionSource::open_observing(path, &budget, |pipeline, streams| {
            capture = Some(details::Capture::observe(pipeline, streams, &budget));
        })
    } else {
        CaptionSource::open_controlled(path, &budget)
    };
    check(&budget)?;
    let source = acquired.map_err(caption_error)?;
    check(&budget)?;
    // CaptionSource retains its deny-write/delete lease throughout this copy.
    // Capture the acquired canonical path, never the original lexical spelling.
    let identity = SourceIdentity::capture(source.path());
    check(&budget)?;
    let identity = identity.map_err(|_| InspectionError::Source)?;
    let validated = validate_parts(&identity, source.media_info());
    check(&budget)?;
    validated?;
    let mut metadata = None;
    let video = if depth != Depth::Basic {
        // This returns the already acquired discovery under the same lease; it
        // does not create another probe, playback graph or source reader.
        let discovery = source
            .prepared_discovery(source.path(), &budget)
            .map_err(session_error)?;
        let values = technical_video_inventory(
            &discovery.info,
            &discovery.ids,
            &discovery.collection,
            &budget,
        );
        if let (Some(capture), Some(started)) = (capture, started) {
            metadata = Some(capture?.bind(&discovery, &identity, &budget, started)?);
        }
        drop(discovery);
        check(&budget)?;
        values?
    } else {
        vec![]
    };
    let technical = TechnicalInspection {
        inspection: Inspection {
            source: identity,
            info: source.media_info().clone(),
        },
        video,
    };
    let result = DetailedInspection {
        technical,
        details: metadata,
    };
    if depth != Depth::Basic {
        result.validate()?;
    }
    before_publish();
    check(&budget)?;
    // Drop discovery and the protected lease before publishing an owned value.
    drop(source);
    check(&budget)?;
    Ok(result)
}

fn check(budget: &TransitionBudget) -> Result<(), InspectionError> {
    budget.check().map_err(session_error)
}
fn session_error(error: SessionError) -> InspectionError {
    match error {
        SessionError::Obsolete => InspectionError::Cancelled,
        SessionError::Timeout => InspectionError::Timeout,
        _ => InspectionError::Native,
    }
}
fn caption_error(error: CaptionFailure) -> InspectionError {
    match error {
        CaptionFailure::Cancelled => InspectionError::Cancelled,
        CaptionFailure::Timeout => InspectionError::Timeout,
        CaptionFailure::ResourceLimit(_) => InspectionError::InvalidMetadata,
        CaptionFailure::Source(_)
        | CaptionFailure::Io(_)
        | CaptionFailure::IdentityMismatch
        | CaptionFailure::Unsupported(_) => InspectionError::Source,
        _ => InspectionError::Native,
    }
}
fn valid_text(value: &str, nonempty: bool) -> bool {
    (!nonempty || !value.is_empty()) && value.len() <= 4096 && !value.contains('\0')
}
fn validate_parts(source: &SourceIdentity, info: &MediaInfo) -> Result<(), InspectionError> {
    if !valid_text(&source.canonical_path, true)
        || info.tracks.len() > 128
        || info
            .duration
            .is_some_and(|duration| duration.as_nanos() > u64::MAX as u128)
        || info.tracks.iter().any(|track| {
            !valid_text(&track.id.0, true)
                || !valid_text(&track.codec, false)
                || track
                    .language
                    .as_deref()
                    .is_some_and(|value| !valid_text(value, false))
                || track
                    .title
                    .as_deref()
                    .is_some_and(|value| !valid_text(value, false))
        })
    {
        Err(InspectionError::InvalidMetadata)
    } else {
        Ok(())
    }
}
