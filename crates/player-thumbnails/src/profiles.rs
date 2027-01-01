//! Resolved bounded JPEG profiles; durable parameters never contain consumer IDs.
use crate::ThumbnailError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Quick,
    Full,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelinePlan {
    duration_ns: u64,
    cell_width: u32,
    cell_height: u32,
    interval_ns: u64,
    cell_count: u16,
}
impl TimelinePlan {
    pub fn new(duration_ns: u64) -> Result<Self, ThumbnailError> {
        if duration_ns == 0 || duration_ns > i64::MAX as u64 {
            return Err(ThumbnailError("JPEG duration outside admitted bounds"));
        }
        let seconds = duration_ns as f64 / 1_000_000_000.0;
        let factor = (1.0 + seconds / 300.0).log2();
        let cell_width = (((160.0 - 10.0 * factor) / 8.0).round() * 8.0).clamp(112.0, 160.0) as u32;
        let cell_height = ((f64::from(cell_width) * 9.0 / 16.0 / 2.0).round() * 2.0) as u32;
        let maximum = ((seconds / 60.0) * (5.2 - 0.58 * factor).clamp(0.9, 5.2))
            .round()
            .clamp(48.0, 144.0) as u64;
        let minimum_seconds = (1.2 + 1.25 * factor).round().clamp(2.0, 16.0) as u64;
        let interval_ns = duration_ns
            .div_ceil(maximum)
            .max(minimum_seconds * 1_000_000_000);
        let cell_count = u16::try_from(duration_ns.div_ceil(interval_ns))
            .map_err(|_| ThumbnailError("JPEG timeline count overflow"))?;
        if !(1..=144).contains(&cell_count) {
            return Err(ThumbnailError(
                "JPEG timeline count outside admitted bounds",
            ));
        }
        Ok(Self {
            duration_ns,
            cell_width,
            cell_height,
            interval_ns,
            cell_count,
        })
    }
    pub fn duration_ns(&self) -> u64 {
        self.duration_ns
    }
    pub fn cell_width(&self) -> u32 {
        self.cell_width
    }
    pub fn cell_height(&self) -> u32 {
        self.cell_height
    }
    pub fn interval_ns(&self) -> u64 {
        self.interval_ns
    }
    pub fn cell_count(&self) -> u16 {
        self.cell_count
    }
    pub fn page_count(&self) -> u8 {
        self.cell_count.div_ceil(48) as u8
    }
    pub fn target(&self, index: u16) -> Option<u64> {
        (index < self.cell_count).then(|| u64::from(index) * self.interval_ns)
    }
    pub fn index_at(&self, target_ns: u64) -> u16 {
        (target_ns.min(self.duration_ns - 1) / self.interval_ns).min(u64::from(self.cell_count - 1))
            as u16
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasGeometry {
    pub cell_width: u32,
    pub cell_height: u32,
    pub columns: u32,
    pub rows: u32,
    pub cell_count: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JpegSpec {
    pub(crate) video_ordinal: u32,
    pub(crate) duration_ns: u64,
    pub(crate) geometry: AtlasGeometry,
    pub(crate) targets: Vec<u64>,
    pub(crate) quality: Quality,
    pub(crate) profile: u8,
    pub(crate) page_index: u8,
    pub(crate) interval_ns: u64,
    pub(crate) timeline_cells: u16,
}
impl JpegSpec {
    const PAGE_PROFILE: u8 = 3;

    pub(crate) fn is_page(&self) -> bool {
        self.profile == Self::PAGE_PROFILE
    }

    pub fn poster(video_ordinal: u32, duration_ns: u64) -> Result<Self, ThumbnailError> {
        let plan = TimelinePlan::new(duration_ns)?;
        Self::single(video_ordinal, &plan, duration_ns / 2, 160, 90, 1)
    }
    pub fn hover(
        video_ordinal: u32,
        plan: &TimelinePlan,
        target_ns: u64,
    ) -> Result<Self, ThumbnailError> {
        Self::single(
            video_ordinal,
            plan,
            plan.target(plan.index_at(target_ns)).expect("valid plan"),
            plan.cell_width,
            plan.cell_height,
            2,
        )
    }
    fn single(
        video_ordinal: u32,
        plan: &TimelinePlan,
        target: u64,
        width: u32,
        height: u32,
        profile: u8,
    ) -> Result<Self, ThumbnailError> {
        if video_ordinal >= 128 {
            return Err(ThumbnailError("JPEG video ordinal outside admitted bounds"));
        }
        Ok(Self {
            video_ordinal,
            duration_ns: plan.duration_ns,
            geometry: AtlasGeometry {
                cell_width: width,
                cell_height: height,
                columns: 1,
                rows: 1,
                cell_count: 1,
            },
            targets: vec![target],
            quality: Quality::Full,
            profile,
            page_index: 0,
            interval_ns: plan.interval_ns,
            timeline_cells: plan.cell_count,
        })
    }
    pub fn page(
        video_ordinal: u32,
        plan: &TimelinePlan,
        page_index: u8,
        quality: Quality,
    ) -> Result<Self, ThumbnailError> {
        if video_ordinal >= 128 || page_index >= plan.page_count() {
            return Err(ThumbnailError("JPEG page outside admitted bounds"));
        }
        let first = u16::from(page_index) * 48;
        let count = (plan.cell_count - first).min(48) as u8;
        let divisor = if quality == Quality::Quick { 2 } else { 1 };
        Ok(Self {
            video_ordinal,
            duration_ns: plan.duration_ns,
            geometry: AtlasGeometry {
                cell_width: plan.cell_width / divisor,
                cell_height: plan.cell_height / divisor,
                columns: 8,
                rows: u32::from(count).div_ceil(8),
                cell_count: count,
            },
            targets: (first..first + u16::from(count))
                .map(|index| plan.target(index).expect("bounded plan target"))
                .collect(),
            quality,
            profile: Self::PAGE_PROFILE,
            page_index,
            interval_ns: plan.interval_ns,
            timeline_cells: plan.cell_count,
        })
    }
    pub fn geometry(&self) -> AtlasGeometry {
        self.geometry
    }
    pub fn targets(&self) -> &[u64] {
        &self.targets
    }
    pub(crate) fn jpeg_quality(&self) -> u8 {
        if self.quality == Quality::Quick {
            45
        } else {
            82
        }
    }
    pub(crate) fn parameters(&self) -> Vec<u8> {
        // Selection1, contain1, autoorientation1, square-pixel1, native SDR1,
        // baseline RGB JPEG1, duration tolerance1 (inclusive 1ms), profile1.
        let mut bytes = vec![
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            self.profile,
            self.page_index,
            self.jpeg_quality(),
        ];
        bytes.extend_from_slice(&1_000_000u64.to_le_bytes());
        bytes.extend_from_slice(&self.video_ordinal.to_le_bytes());
        bytes.extend_from_slice(&self.duration_ns.to_le_bytes());
        bytes.extend_from_slice(&self.interval_ns.to_le_bytes());
        bytes.extend_from_slice(&self.timeline_cells.to_le_bytes());
        for value in [
            self.geometry.cell_width,
            self.geometry.cell_height,
            self.geometry.columns,
            self.geometry.rows,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(self.geometry.cell_count);
        for target in &self.targets {
            bytes.extend_from_slice(&target.to_le_bytes());
        }
        bytes
    }
}
