//! Thread-confined native ASS renderer. The media session owns packet demux and seek preroll.
//! Frames contain straight-alpha sRGB RGBA layers in libass composition order.
pub mod font_admission;
#[allow(unsafe_code)]
mod native;

const MAX_DATA: usize = 8 * 1024 * 1024;
const MAX_PACKET: usize = 256 * 1024;
const MAX_EVENTS: usize = 4096;

#[derive(Clone, Debug)]
pub struct FontAsset {
    pub name: String,
    pub data: Vec<u8>,
}
#[derive(Clone, Debug)]
pub struct SubtitlePacket {
    pub data: Vec<u8>,
    pub pts_ms: i64,
    pub duration_ms: i64,
}
/// libass supports one default fallback family. Explicit-only mode avoids machine-dependent
/// system lookup; callers must choose a fallback covering the scripts their primary font lacks.
#[derive(Clone, Debug, PartialEq)]
pub struct FontPolicy {
    pub fallback_family: Option<String>,
    pub system_fonts: bool,
}
impl Default for FontPolicy {
    fn default() -> Self {
        Self {
            fallback_family: None,
            system_fonts: true,
        }
    }
}
/// Chooses whether app style defaults participate in native authored-style precedence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StyleOverridePolicy {
    /// Preserve app style defaults and the existing authored inline/event precedence.
    #[default]
    StyleDefaults,
    /// Suspend app style overrides while retaining and validating every stored field.
    /// Font assets, fallback policy, and subtitle timing remain separate.
    Authored,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubtitleStyle {
    pub override_policy: StyleOverridePolicy,
    pub font_family: Option<String>,
    pub font_size: Option<f64>,
    pub color: Option<[u8; 4]>,
    pub outline: Option<f64>,
    /// Style-default RGBA; explicit backgrounds mask it, while authored inline tags retain precedence.
    pub outline_color: Option<[u8; 4]>,
    pub background: Option<[u8; 4]>,
    /// Finite native ASS Outline size in 0..=32 for an explicit background; None uses the saved outline.
    /// Retained while background is absent. This follows native scaling and rasterization.
    pub background_size: Option<f64>,
    pub alignment: Option<u8>,
    /// Script-resolution dialogue layout margin; None retains the authored style value.
    pub margin_left: Option<u32>,
    /// Script-resolution dialogue layout margin; explicit zero overrides the authored value.
    pub margin_right: Option<u32>,
    pub margin_vertical: Option<u32>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleImage {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<Vec<u8>>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleFrame {
    pub width: u32,
    pub height: u32,
    pub images: Vec<SubtitleImage>,
    pub changed: bool,
}
#[derive(Debug)]
pub struct SubtitleError(pub String);
impl std::fmt::Display for SubtitleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SubtitleError {}
enum Source {
    Packets(Vec<u8>),
    File(Vec<u8>),
}
/// Owns one selected subtitle track. Not Send/Sync; construct and use on its rendering thread.
pub struct SubtitleRenderer {
    native: native::Context,
    source: Source,
    fonts: Vec<FontAsset>,
    font_policy: FontPolicy,
    packets: Vec<SubtitlePacket>,
    packet_bytes: usize,
    data_limit: usize,
    style: SubtitleStyle,
    invalidated: bool,
    /// The last answer had no picture.
    empty: bool,
}
impl SubtitleRenderer {
    /// Creates a packet renderer using the requested font policy from construction.
    pub fn from_codec_private_with_policy(
        data: &[u8],
        fonts: &[FontAsset],
        policy: FontPolicy,
    ) -> Result<Self, SubtitleError> {
        Self::new_with_policy(
            Source::Packets(validate_codec_private(data)?),
            fonts,
            policy,
        )
    }
    pub fn from_codec_private(data: &[u8], fonts: &[FontAsset]) -> Result<Self, SubtitleError> {
        Self::new(Source::Packets(validate_codec_private(data)?), fonts)
    }
    pub fn load_ass(data: &[u8], fonts: &[FontAsset]) -> Result<Self, SubtitleError> {
        Self::new(Source::File(validate_ass(data)?), fonts)
    }
    fn new(source: Source, fonts: &[FontAsset]) -> Result<Self, SubtitleError> {
        Self::new_with_policy(source, fonts, FontPolicy::default())
    }
    fn new_with_policy(
        source: Source,
        fonts: &[FontAsset],
        font_policy: FontPolicy,
    ) -> Result<Self, SubtitleError> {
        let normalized = normalized_fonts(fonts)?;
        let mut native =
            native::Context::new(normalized.as_deref().unwrap_or(fonts), &font_policy)?;
        let style = SubtitleStyle::default();
        reload(&mut native, &source, &[], &style)?;
        Ok(Self {
            native,
            source,
            fonts: normalized.unwrap_or_else(|| fonts.to_vec()),
            font_policy,
            packets: Vec::new(),
            packet_bytes: 0,
            data_limit: MAX_DATA,
            style,
            invalidated: true,
            empty: false,
        })
    }
    pub fn set_data_limit(&mut self, limit: usize) {
        self.data_limit = limit.min(MAX_DATA);
    }
    /// Matroska ASS packet: ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text.
    pub fn push_packet(&mut self, packet: SubtitlePacket) -> Result<(), SubtitleError> {
        if !matches!(self.source, Source::Packets(_)) {
            return Err(error(
                "timed packets cannot be mixed with complete-file ingestion",
            ));
        }
        let text =
            std::str::from_utf8(&packet.data).map_err(|_| error("ASS packet must be UTF-8"))?;
        if packet.data.is_empty()
            || packet.data.len() > MAX_PACKET
            || packet.data.contains(&0)
            || text.splitn(9, ',').count() != 9
            || text
                .split(',')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .is_none_or(|n| n > i32::MAX as u32)
            || text
                .split(',')
                .nth(1)
                .is_none_or(|s| s.parse::<i32>().is_err())
            || packet.duration_ms <= 0
            || packet.pts_ms.checked_add(packet.duration_ms).is_none()
        {
            return Err(error("invalid ASS timed packet or timestamp"));
        }
        if self.packets.len() >= MAX_EVENTS
            || self
                .packet_bytes
                .saturating_add(packet.data.len())
                .saturating_add(match &self.source {
                    Source::Packets(data) => data.len(),
                    Source::File(data) => data.len(),
                })
                > self.data_limit
        {
            return Err(error(
                "subtitle replay budget exhausted (4096 events/8 MiB); advance render or reset and replay preroll",
            ));
        }
        self.native.push(&packet);
        self.packet_bytes += packet.data.len();
        self.packets.push(packet);
        self.invalidated = true;
        Ok(())
    }
    /// Flushes every old event. The caller must replay events beginning before target that
    /// remain active there (including the configured offset), then resume timed delivery.
    /// File fixtures reload their complete event list because they have no demux preroll source.
    pub fn reset_for_seek(&mut self, _target_ms: i64) -> Result<(), SubtitleError> {
        reload(&mut self.native, &self.source, &[], &self.style)?;
        self.packets.clear();
        self.packet_bytes = 0;
        self.invalidated = true;
        Ok(())
    }
    /// Replaces explicit fonts transactionally and redraws at the next render, even paused.
    pub fn set_fonts(&mut self, fonts: &[FontAsset]) -> Result<(), SubtitleError> {
        let normalized = normalized_fonts(fonts)?;
        let mut replacement =
            native::Context::new(normalized.as_deref().unwrap_or(fonts), &self.font_policy)?;
        reload(&mut replacement, &self.source, &self.packets, &self.style)?;
        self.native = replacement;
        self.fonts = normalized.unwrap_or_else(|| fonts.to_vec());
        self.invalidated = true;
        Ok(())
    }
    /// Changes fallback/system font lookup transactionally and invalidates a paused frame.
    pub fn set_font_policy(&mut self, policy: FontPolicy) -> Result<(), SubtitleError> {
        let mut replacement = native::Context::new(&self.fonts, &policy)?;
        reload(&mut replacement, &self.source, &self.packets, &self.style)?;
        self.native = replacement;
        self.font_policy = policy;
        self.invalidated = true;
        Ok(())
    }
    /// Positive offset advances captions.
    /// Offsets retain the baseline +/-60-second limit. Expired replay events older than this
    /// window may be discarded; backward discontinuities require reset_for_seek + preroll.
    pub fn render(
        &mut self,
        media_time_ms: i64,
        offset_ms: i64,
        style: &SubtitleStyle,
        viewport: (u32, u32),
    ) -> Result<SubtitleFrame, SubtitleError> {
        self.render_bounded(
            media_time_ms,
            offset_ms,
            style,
            viewport,
            64 * 1024 * 1024,
            10_000,
        )
    }
    /// Admission limits are checked before copying native bitmap pixels.
    pub fn render_bounded(
        &mut self,
        media_time_ms: i64,
        offset_ms: i64,
        style: &SubtitleStyle,
        viewport: (u32, u32),
        max_bytes: usize,
        max_images: usize,
    ) -> Result<SubtitleFrame, SubtitleError> {
        if offset_ms.unsigned_abs() > 60_000 {
            return Err(error("subtitle offset exceeds +/-60000 ms"));
        }
        let time = media_time_ms
            .checked_add(offset_ms)
            .ok_or_else(|| error("subtitle timestamp overflow"))?;
        if viewport.0 == 0
            || viewport.1 == 0
            || viewport.0 > 8192
            || viewport.1 > 8192
            || u64::from(viewport.0) * u64::from(viewport.1) > 16_777_216
        {
            return Err(error(
                "subtitle viewport exceeds 16 megapixels or 8192 pixels per axis",
            ));
        }
        let overrides = style.overrides()?;
        let prune_before = media_time_ms.saturating_sub(60_000);
        let prune = self.packets.len() > 512
            && self
                .packets
                .iter()
                .filter(|p| p.pts_ms + p.duration_ms <= prune_before)
                .count()
                > 256;
        if prune {
            self.packets
                .retain(|p| p.pts_ms + p.duration_ms > prune_before);
            self.packet_bytes = self.packets.iter().map(|p| p.data.len()).sum();
        }
        if self.style != *style || prune {
            self.native.reload(&self.source, &overrides)?;
            for p in &self.packets {
                self.native.push(p);
            }
            self.style = style.clone();
            self.invalidated = true;
        }
        let mut result = self.native.render(time, viewport, max_bytes, max_images)?;
        // Without a line at this moment libass always says "changed".
        result.changed &= !(self.empty && result.images.is_empty());
        result.changed |= self.invalidated;
        self.empty = result.images.is_empty();
        self.invalidated = false;
        Ok(result)
    }
}

fn normalized_fonts(fonts: &[FontAsset]) -> Result<Option<Vec<FontAsset>>, SubtitleError> {
    if !fonts.iter().any(|font| font.data.starts_with(b"wOF2")) {
        return Ok(None);
    }
    if fonts.len() > 64 {
        return Err(error("explicit font budget exceeds 64 fonts/32 MiB"));
    }
    let mut remaining = 32 * 1024 * 1024usize;
    let mut normalized = Vec::with_capacity(fonts.len());
    for font in fonts {
        if font.name.len() > 1024 || font.name.contains('\0') {
            return Err(error("invalid explicit font name"));
        }
        let admission = |failure| error(&format!("font admission: {failure}"));
        if font.data.starts_with(b"wOF2") {
            let prepared = font_admission::prepare_woff2(&font.data, remaining, || Ok(()))
                .map_err(admission)?;
            remaining -= prepared.cost;
            normalized.push(FontAsset {
                name: font.name.clone(),
                data: prepared.sfnt,
            });
        } else {
            let cost = font_admission::font_cost(&font.data).map_err(admission)?;
            remaining = remaining
                .checked_sub(cost)
                .ok_or_else(|| error("explicit font budget exceeds 64 fonts/32 MiB"))?;
            normalized.push(font.clone());
        }
    }
    Ok(Some(normalized))
}

fn error(message: &str) -> SubtitleError {
    SubtitleError(message.into())
}
fn validate_codec_private(data: &[u8]) -> Result<Vec<u8>, SubtitleError> {
    if data
        .split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"Dialogue:"))
    {
        return Err(error(
            "codec-private data cannot contain events; use load_ass for complete files",
        ));
    }
    validate_ass(data)
}
fn validate_ass(data: &[u8]) -> Result<Vec<u8>, SubtitleError> {
    let text = std::str::from_utf8(data).map_err(|_| error("ASS data must be UTF-8"))?;
    if data.len() > MAX_DATA
        || data.contains(&0)
        || !text.contains("[Script Info]")
        || !text.contains("[Events]")
        || !(text.contains("[V4+ Styles]") || text.contains("[V4 Styles]"))
    {
        return Err(error(
            "expected ASS/SSA headers, at most 8 MiB, without NUL",
        ));
    }
    Ok(data.to_vec())
}

fn reload(
    native: &mut native::Context,
    source: &Source,
    packets: &[SubtitlePacket],
    style: &SubtitleStyle,
) -> Result<(), SubtitleError> {
    native.reload(source, &style.overrides()?)?;
    for p in packets {
        native.push(p);
    }
    Ok(())
}
impl SubtitleStyle {
    pub fn validate(&self) -> Result<(), SubtitleError> {
        if let Some(family) = &self.font_family
            && (family.is_empty()
                || family.len() > 256
                || family.contains(['\0', '\n', '\r', ',', '=']))
        {
            return Err(error("invalid font family override"));
        }
        // Validate stored values independently before selecting a potentially masking value.
        for (value, min, max) in [
            (self.font_size, 1.0, 512.0),
            (self.outline, 0.0, 32.0),
            (self.background_size, 0.0, 32.0),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || !(min..=max).contains(&value))
            {
                return Err(error("invalid subtitle size/outline override"));
            }
        }
        if let Some(alignment) = self.alignment
            && !(1..=9).contains(&alignment)
        {
            return Err(error("ASS alignment must be 1..=9"));
        }
        for margin in [self.margin_left, self.margin_right, self.margin_vertical]
            .into_iter()
            .flatten()
        {
            if margin > 8192 {
                return Err(error("subtitle margin exceeds 8192"));
            }
        }
        Ok(())
    }
    fn overrides(&self) -> Result<Vec<String>, SubtitleError> {
        self.validate()?;
        if self.override_policy == StyleOverridePolicy::Authored {
            return Ok(Vec::new());
        }
        let mut values = Vec::new();
        if let Some(family) = &self.font_family {
            values.push(format!("FontName={family}"));
        }
        let outline = if self.background.is_some() {
            self.background_size.or(self.outline)
        } else {
            self.outline
        };
        for (key, value) in [("FontSize", self.font_size), ("Outline", outline)] {
            if let Some(value) = value {
                values.push(format!("{key}={value}"));
            }
        }
        let color = |[r, g, b, a]: [u8; 4]| format!("&H{:02X}{b:02X}{g:02X}{r:02X}", 255 - a);
        if let Some(c) = self.color {
            values.push(format!("PrimaryColour={}", color(c)));
        }
        if self.background.is_none()
            && let Some(c) = self.outline_color
        {
            values.push(format!("OutlineColour={}", color(c)));
        }
        if let Some(c) = self.background {
            values.push("BorderStyle=3".into());
            values.push(format!("OutlineColour={}", color(c)));
            values.push(format!("BackColour={}", color(c)));
        }
        if let Some(a) = self.alignment {
            // ass_process_force_style writes the internal SSA alignment directly, unlike
            // ASS style parsing, which converts numpad 1..9 via numpad2align in ass.c.
            let internal = match a {
                1..=3 => a,
                4..=6 => a + 5,
                _ => a - 2, // Admission above guarantees 7..=9 here.
            };
            values.push(format!("Alignment={internal}"));
        }
        for (key, margin) in [
            ("MarginL", self.margin_left),
            ("MarginR", self.margin_right),
            ("MarginV", self.margin_vertical),
        ] {
            if let Some(margin) = margin {
                values.push(format!("{key}={margin}"));
            }
        }
        Ok(values)
    }
}
