//! Shows HDR colours on an ordinary screen: bright parts are compressed gently (BT.2390), and
//! everything up to about half the brightness of white stays as it is.
use gstreamer_video::{VideoInfo, VideoTransferFunction};

/// White of an ordinary picture, in nits (BT.2408).
const WHITE: f32 = 203.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Curve {
    Pq,
    Hlg,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneMap {
    pub curve: Curve,
    /// The brightest value of the film, as a PQ value.
    pub peak: f32,
}

/// PQ value of a brightness in nits, and back (SMPTE ST 2084).
pub fn to_pq(nits: f32) -> f32 {
    let y = (nits.max(0.0) / 10_000.0).powf(0.159_301_76);
    ((0.835_937_5 + 18.851_563 * y) / (1.0 + 18.6875 * y)).powf(78.84375)
}
pub fn from_pq(value: f32) -> f32 {
    let p = value.clamp(0.0, 1.0).powf(1.0 / 78.84375);
    10_000.0 * ((p - 0.835_937_5).max(0.0) / (18.851_563 - 18.6875 * p)).powf(1.0 / 0.159_301_76)
}

impl ToneMap {
    /// None for ordinary films.
    pub fn of(info: &VideoInfo, caps: &gstreamer::CapsRef) -> Option<Self> {
        let curve = match info.colorimetry().transfer() {
            VideoTransferFunction::Smpte2084 => Curve::Pq,
            VideoTransferFunction::AribStdB67 => Curve::Hlg,
            _ => return None,
        };
        // "brightest pixel:brightest average", in nits; 0 is unknown.
        let told = caps
            .structure(0)
            .and_then(|s| s.get::<&str>("content-light-level").ok())
            .and_then(|text| text.split(':').next()?.parse::<f32>().ok())
            .filter(|nits| curve == Curve::Pq && *nits > 0.0);
        let peak = to_pq(told.unwrap_or(1000.0).clamp(WHITE, 10_000.0));
        Some(Self { curve, peak })
    }

    /// RGB from 0 to 1 as the film has it, to RGB from 0 to 1 as an ordinary film would.
    /// The graphics card does the same in the player's shader.
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let nits = self.nits(rgb.map(|v| self.light(v)));
        let gain = self.gain(nits.into_iter().fold(0.0, f32::max));
        to_bt709(nits.map(|v| v * gain)).map(|v| v.clamp(0.0, 1.0).powf(1.0 / 2.4))
    }

    /// The same for a whole RGBA picture on the processor. Tables make it fast enough for a film.
    pub fn apply_to_picture(&self, rgba: &mut [u8]) {
        let tables = Tables::new(self);
        let pixels = rgba.as_chunks_mut::<4>().0;
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        std::thread::scope(|scope| {
            for part in pixels.chunks_mut(pixels.len().div_ceil(workers).max(1)) {
                let tables = &tables;
                scope.spawn(move || part.iter_mut().for_each(|pixel| tables.convert(pixel)));
            }
        });
    }

    /// Light of one colour: in nits (PQ), or the part of the brightest light in the scene (HLG).
    fn light(&self, value: f32) -> f32 {
        let v = value.clamp(0.0, 1.0);
        match self.curve {
            Curve::Pq => from_pq(v),
            Curve::Hlg if v <= 0.5 => v * v / 3.0,
            Curve::Hlg => (((v - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.0,
        }
    }
    fn nits(&self, light: [f32; 3]) -> [f32; 3] {
        match self.curve {
            Curve::Pq => light,
            Curve::Hlg => {
                let sum = 0.2627 * light[0] + 0.6780 * light[1] + 0.0593 * light[2];
                light.map(|v| 1000.0 * sum.max(1e-6).powf(0.2) * v)
            }
        }
    }
    /// One factor for all three colours, so that none of them changes its tone.
    fn gain(&self, most: f32) -> f32 {
        let most = most.max(1e-4);
        let white = to_pq(WHITE) / self.peak;
        let knee = 1.5 * white - 0.5;
        let value = (to_pq(most) / self.peak).min(1.0);
        let value = if value < knee || knee >= 1.0 {
            value
        } else {
            let t = (value - knee) / (1.0 - knee);
            let (t2, t3) = (t * t, t * t * t);
            (2.0 * t3 - 3.0 * t2 + 1.0) * knee
                + (t3 - 2.0 * t2 + t) * (1.0 - knee)
                + (3.0 * t2 - 2.0 * t3) * white
        };
        from_pq(value * self.peak) / most / WHITE
    }
}
fn to_bt709([r, g, b]: [f32; 3]) -> [f32; 3] {
    [
        1.660_491 * r - 0.587_641 * g - 0.072_850 * b,
        -0.124_550 * r + 1.132_9 * g - 0.008_349 * b,
        -0.018_151 * r - 0.100_579 * g + 1.118_73 * b,
    ]
}

/// The curves of `ToneMap` for 8-bit colours. Two are read at the fourth root of the
/// brightness, because they change fastest near black.
struct Tables<'a> {
    map: &'a ToneMap,
    light: [f32; 256],
    gain: Vec<f32>,
    screen: Vec<u8>,
}
const STEPS: usize = 4096;
const MOST_NITS: f32 = 10_000.0;
impl<'a> Tables<'a> {
    fn new(map: &'a ToneMap) -> Self {
        let at = |n: usize| (n as f32 / (STEPS - 1) as f32).powi(4);
        Self {
            map,
            light: std::array::from_fn(|v| map.light(v as f32 / 255.0)),
            gain: (0..STEPS).map(|n| map.gain(at(n) * MOST_NITS)).collect(),
            screen: (0..STEPS)
                .map(|n| (at(n).powf(1.0 / 2.4) * 255.0).round() as u8)
                .collect(),
        }
    }
    fn convert(&self, rgba: &mut [u8; 4]) {
        let step = |v: f32| (v.clamp(0.0, 1.0).sqrt().sqrt() * (STEPS - 1) as f32 + 0.5) as usize;
        let light = [rgba[0], rgba[1], rgba[2]].map(|v| self.light[usize::from(v)]);
        let nits = self.map.nits(light);
        let gain = self.gain[step(nits.into_iter().fold(0.0, f32::max) / MOST_NITS)];
        for (target, value) in rgba.iter_mut().zip(to_bt709(nits.map(|v| v * gain))) {
            *target = self.screen[step(value)];
        }
    }
}
