//! Bounded, explicit CPU-owned RGBA upload experiment.
#![forbid(unsafe_code)]
use std::ffi::OsStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuUploadMode {
    Cpu,
    Texture,
}
impl GpuUploadMode {
    pub fn parse(value: Option<&OsStr>) -> Result<Self, &'static str> {
        match value.map(OsStr::to_str) {
            None | Some(Some("cpu")) => Ok(Self::Cpu),
            Some(Some("texture")) => Ok(Self::Texture),
            _ => Err("TIBRO_GPU_UPLOAD must be exactly 'cpu' or 'texture'; unset defaults to cpu"),
        }
    }
    pub fn validate_renderer(self, gpu: bool) -> Result<(), &'static str> {
        if self == Self::Texture && !gpu {
            Err("texture upload requires TIBRO_RENDERER=gpu")
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    pub bytes_per_row: u32,
    pub visible_bytes: usize,
}
impl Layout {
    pub fn checked(
        width: u32,
        height: u32,
        stride: usize,
        len: usize,
        limit: u32,
    ) -> Result<Self, &'static str> {
        let row = (width as usize).checked_mul(4).ok_or("RGBA row overflow")?;
        let extent = stride
            .checked_mul(height as usize)
            .ok_or("RGBA extent overflow")?;
        let visible_bytes = row
            .checked_mul(height as usize)
            .ok_or("RGBA size overflow")?;
        if width == 0
            || height == 0
            || width > 8192.min(limit)
            || height > 8192.min(limit)
            || stride < row
            || extent != len
            || extent > 64 * 1024 * 1024
        {
            return Err("invalid GPU video dimensions, stride, RGBA length or device limit");
        }
        Ok(Self {
            bytes_per_row: u32::try_from(stride).map_err(|_| "RGBA stride overflow")?,
            visible_bytes,
        })
    }
}

/// Where a pixel of the upright picture lies in the picture of the film: both places from the
/// middle, the first one times this matrix (across, down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn([[i8; 2]; 2]);
impl Default for Turn {
    fn default() -> Self {
        Self([[1, 0], [0, 1]])
    }
}
impl Turn {
    /// GStreamer's names; the angle is the one that sets the picture upright, clockwise.
    pub fn named(name: &str) -> Self {
        let (mirrored, angle) = match name.strip_prefix("flip-") {
            Some(angle) => (true, angle),
            None => (false, name),
        };
        let [across, down] = match angle {
            "rotate-90" => [[0, 1], [-1, 0]],
            "rotate-180" => [[-1, 0], [0, -1]],
            "rotate-270" => [[0, -1], [1, 0]],
            _ => [[1, 0], [0, 1]],
        };
        // The mirror comes before the turn, so it is undone last.
        Self([if mirrored { across.map(|v| -v) } else { across }, down])
    }
    pub fn sideways(self) -> bool {
        self.0[0][0] == 0
    }
    /// The size after the turn from the one before, and the other way round.
    pub fn size<T>(self, width: T, height: T) -> (T, T) {
        if self.sideways() {
            (height, width)
        } else {
            (width, height)
        }
    }
    /// Turns RGBA pixels without padding. The graphics card does it for the other formats.
    pub fn pixels(self, rgba: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        if self == Self::default() {
            return rgba;
        }
        let (w, h) = (width as usize, height as usize);
        let (shown_w, shown_h) = self.size(w, h);
        // The line and column of the film where a column or line starts, and its direction.
        let from = |step: [i8; 2], length: usize| {
            let start = if step.contains(&-1) { length - 1 } else { 0 };
            move |x: usize, y: usize| {
                start.wrapping_add_signed(
                    isize::from(step[0]) * x as isize + isize::from(step[1]) * y as isize,
                )
            }
        };
        let (across, down) = (from(self.0[0], w), from(self.0[1], h));
        let pixels = rgba.as_chunks::<4>().0;
        let mut turned = Vec::with_capacity(rgba.len());
        for y in 0..shown_h {
            for x in 0..shown_w {
                turned.extend_from_slice(&pixels[down(x, y) * w + across(x, y)]);
            }
        }
        turned
    }
}

/// Turns the brightness and colour values of an NV12 or P010 picture into RGB.
#[derive(Clone, Debug)]
pub struct Nv12 {
    /// Red, green and blue from (Y, U, V, 1), where the colours lie between the pixels, the
    /// kind of HDR and its brightest value, and how the picture has to be turned.
    uniform: [[f32; 4]; 5],
    turn: Turn,
    /// Ten bits a colour in two bytes (P010).
    deep: bool,
    /// The finished picture, if it went to the graphics card straight from the decoder.
    pub uploaded: Option<Uploaded>,
}
impl Nv12 {
    pub fn of(info: &gstreamer_video::VideoInfo, caps: &gstreamer::CapsRef, turn: Turn) -> Self {
        use gstreamer_video::{VideoChromaSite, VideoColorRange};
        use player_video::hdr::{Curve, ToneMap};
        let colours = info.colorimetry();
        // The caps parser fills in unknown values; BT.709 is only for a value that is no YUV.
        let (kr, kb) = colours.matrix().kr_kb().unwrap_or((0.2126, 0.0722));
        let kg = 1.0 - kr - kb;
        let deep = info.format() == gstreamer_video::VideoFormat::P01010le;
        // The largest value, in steps of eight bits.
        let most = if deep { 1023.0 / 4.0 } else { 255.0 };
        let (y, y0, c, c0) = if colours.range() == VideoColorRange::Range0_255 {
            (1.0, 0.0, 1.0, 128.0 / most)
        } else {
            (most / 219.0, 16.0 / 219.0, most / 224.0, 128.0 / 224.0)
        };
        let (kind, peak) = match ToneMap::of(info, caps) {
            None => (0.0, 0.0),
            Some(map) => (if map.curve == Curve::Pq { 1.0 } else { 2.0 }, map.peak),
        };
        let [[a, b], [c2, d]] = turn.0.map(|row| row.map(f32::from));
        let row = |u: f64, v: f64| [y, u * c, v * c, -y0 - (u + v) * c0].map(|value| value as f32);
        // Video that does not say where its colours lie has them on the left.
        let site = match info.chroma_site() {
            site if site.is_empty() => VideoChromaSite::H_COSITED,
            site => site,
        };
        let shift = |cosited| if site.contains(cosited) { 0.25 } else { 0.0 };
        Self {
            uniform: [
                row(0.0, 2.0 * (1.0 - kr)),
                row(-2.0 * kb * (1.0 - kb) / kg, -2.0 * kr * (1.0 - kr) / kg),
                row(2.0 * (1.0 - kb), 0.0),
                [
                    shift(VideoChromaSite::H_COSITED),
                    shift(VideoChromaSite::V_COSITED),
                    kind,
                    peak,
                ],
                [a, b, c2, d],
            ],
            turn,
            deep,
            uploaded: None,
        }
    }
    /// Bytes of a row and of both planes, for a picture that is shown in this size. The planes
    /// lie the way they were decoded; the picture is turned later.
    pub fn bytes(&self, width: u32, height: u32) -> (usize, usize) {
        let (w, h) = self.turn.size(width, height);
        let (w, h) = (w as usize, h as usize);
        let each = if self.deep { 2 } else { 1 };
        let colours = w.div_ceil(2) * 2 * h.div_ceil(2);
        (w * each, (w * h + colours) * each)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    session: u64,
    transition: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Uploading,
    Current,
    Retired,
}
struct Slot<R> {
    key: Key,
    resource: R,
    phase: Phase,
}
struct Ownership<R> {
    key: Key,
    slots: Vec<Slot<R>>,
    closed: bool,
}
impl<R> Ownership<R> {
    fn new(key: Key) -> Self {
        Self {
            key,
            slots: vec![],
            closed: false,
        }
    }
    fn admit(&mut self, resource: R) -> bool {
        if self.closed || self.slots.len() >= 3 {
            return false;
        }
        self.slots.push(Slot {
            key: self.key,
            resource,
            phase: Phase::Uploading,
        });
        true
    }
    fn promote(&mut self, index: usize) -> bool {
        if self.closed
            || self.slots[index].key != self.key
            || self.slots[index].phase != Phase::Uploading
        {
            return false;
        }
        for (prior, slot) in self.slots.iter_mut().enumerate() {
            if slot.phase == Phase::Current || (prior < index && slot.phase == Phase::Uploading) {
                slot.phase = Phase::Retired;
            }
        }
        self.slots[index].phase = Phase::Current;
        true
    }
    fn retarget(&mut self, key: Key, clear: bool) {
        self.key = key;
        if clear {
            for slot in &mut self.slots {
                slot.phase = Phase::Retired;
            }
        }
    }
    fn reap(&mut self, completed: impl Fn(&R) -> bool) {
        self.slots.retain(|slot| {
            slot.phase == Phase::Current
                || (slot.key == self.key && slot.phase == Phase::Uploading && !self.closed)
                || !completed(&slot.resource)
        });
    }
    fn close(&mut self) {
        self.closed = true;
        for slot in &mut self.slots {
            slot.phase = Phase::Retired;
        }
    }
}

fn record_device_loss(
    lost: &std::sync::atomic::AtomicBool,
    closed: &std::sync::atomic::AtomicBool,
) {
    if !closed.load(std::sync::atomic::Ordering::Acquire) {
        lost.store(true, std::sync::atomic::Ordering::Release);
    }
}

mod runtime;
pub use runtime::{GpuUpload, Uploaded, Uploader};
