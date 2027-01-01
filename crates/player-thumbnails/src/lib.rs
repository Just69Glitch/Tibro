//! Independent video-only thumbnail jobs. Native decoder allocations are not RSS-capped.
pub mod client;
mod cost;

pub mod diagnostic;
mod jpeg;
mod jpeg_producer;
mod metrics;
mod native;
mod ppm;
mod producer;
mod profiles;
mod spec;
mod strip;

mod traversal_policy;
pub use cost::{
    COST_PHASE_COUNT, CostPhase, CostSnapshot, MAX_SEEK_TIMINGS, PhaseTiming, SeekTiming, TimingEnd,
};
pub use jpeg::{crop_cell, read_jpeg};
pub use jpeg_producer::{JpegFactory, jpeg_request};
pub use metrics::{Metrics, MetricsSnapshot, NativeStage, StageSnapshot};
use player_cache::{CacheKey, Category, OperationKey, ReadLease};
use player_core::jobs::{Correlation, Priority, Reservation};
use player_jobs::JobRequest;
use player_state::SourceIdentity;
pub use ppm::RgbImage;
pub use profiles::{AtlasGeometry, JpegSpec, Quality, TimelinePlan};
pub use spec::{ThumbnailError, ThumbnailSpec};
pub use strip::Strip;

use std::{
    io::{Read, Seek, SeekFrom},
    sync::Arc,
};

// RGB and JPEG artifacts must agree on the conversion applied before caching.
const THUMBNAIL_OPERATION_VERSION: u32 = 2;

pub struct ThumbnailFactory {
    source: SourceIdentity,
    spec: ThumbnailSpec,
    metrics: Arc<Metrics>,
}
impl ThumbnailFactory {
    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }
}
pub fn request(
    source: SourceIdentity,
    spec: ThumbnailSpec,
    priority: Priority,
    correlation: Correlation,
) -> Result<(JobRequest, ThumbnailFactory), ThumbnailError> {
    let operation = OperationKey::new(
        "thumbnail_rgb_v1",
        THUMBNAIL_OPERATION_VERSION,
        &spec.parameters(),
    )
    .map_err(|_| ThumbnailError("thumbnail operation key invalid"))?;
    let key = CacheKey::new(source.clone(), Category::Thumbnail, operation)
        .map_err(|_| ThumbnailError("thumbnail source identity invalid"))?;
    Ok((
        JobRequest {
            key,
            priority,
            correlation,
            reservation: Reservation {
                working_bytes: producer::WORKING_BYTES,
                temporary_bytes: producer::ARTIFACT_BYTES,
                result_bytes: 1024,
            },
            attempts: 1,
        },
        ThumbnailFactory {
            source,
            spec,
            metrics: Arc::new(Metrics::default()),
        },
    ))
}

pub fn read_ppm(lease: &mut ReadLease) -> Result<RgbImage, ThumbnailError> {
    if lease.len() > producer::ARTIFACT_BYTES {
        return Err(ThumbnailError("thumbnail artifact outside admitted bounds"));
    }
    lease
        .seek(SeekFrom::Start(0))
        .map_err(|_| ThumbnailError("thumbnail lease seek failed"))?;
    let mut bytes = Vec::with_capacity(lease.len() as usize);
    lease
        .take(producer::ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ThumbnailError("thumbnail lease read failed"))?;
    ppm::parse(&bytes)
}
