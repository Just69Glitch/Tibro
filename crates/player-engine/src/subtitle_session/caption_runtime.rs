//! Owner-thread caption rendering with a bounded sealed packet index.
use super::{CaptionCoverage, CaptionFailure, CaptionScan, CaptionWindow, native, query_time};
use crate::profiling::{Counter, Profiler, Span};
use player_subtitles::{FontAsset, FontPolicy, SubtitleFrame, SubtitleRenderer, SubtitleStyle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptionViewport {
    pub width: u32,
    pub height: u32,
}
#[derive(Clone, Debug, PartialEq)]
pub struct CaptionSettings {
    pub enabled: bool,
    pub offset_ms: i64,
    pub style: SubtitleStyle,
    pub font_policy: FontPolicy,
}
impl Default for CaptionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            offset_ms: 0,
            style: SubtitleStyle::default(),
            font_policy: FontPolicy {
                fallback_family: Some("Noto Sans Arabic".into()),
                system_fonts: true,
            },
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptionRuntimeStats {
    /// Complete validated index passes, including construction validation.
    pub index_queries: u64,
    /// Native font/context constructions, including initial policy selection.
    pub renderer_rebuilds: u64,
    /// Native media-clock render invocations; disabled clears do not call libass.
    pub render_calls: u64,
}
/// Owns a thread-confined libass renderer. The scan retains the protected source
/// and its uniquely owned sealed log; neither fonts nor active sets are copied
/// on ordinary ticks. The contained SubtitleRenderer makes this !Send/!Sync.
///
/// ```compile_fail
/// use player_engine::caption_runtime::CaptionRuntime;
/// fn require_send<T: Send>() {}
/// require_send::<CaptionRuntime>();
/// ```
pub struct CaptionRuntime {
    profiler: Profiler,
    scan: CaptionScan,
    renderer: SubtitleRenderer,
    stats: CaptionRuntimeStats,
    font_policy: FontPolicy,
    next_boundary: Option<i64>,
    last_query_time: i64,
    offset_ms: i64,
    query_dirty: bool,
    redraw: bool,
    last_settings: Option<CaptionSettings>,
    last_viewport: Option<CaptionViewport>,
    failure: Option<CaptionFailure>,
    output_limit: (usize, usize),
}
impl CaptionRuntime {
    pub(crate) fn plain_text(&self) -> bool {
        matches!(self.scan.input, super::CaptionInput::Raw(_))
    }

    pub fn new(scan: CaptionScan) -> Result<Self, CaptionFailure> {
        Self::new_profiled(scan, Profiler::default())
    }
    pub fn new_profiled(mut scan: CaptionScan, profiler: Profiler) -> Result<Self, CaptionFailure> {
        match scan.coverage() {
            CaptionCoverage::Ready => {}
            CaptionCoverage::Preparing => {
                return Err(CaptionFailure::InvalidData("scan not ready"));
            }
            CaptionCoverage::Failed(e) => return Err(e),
        }
        // A Ready scan is usable only after the complete sealed log and native
        // codec/font context have validated. This is caller-thread work.
        // Reserve both codec copies and one bounded packet-read scratch buffer
        // before any active packet payload is allocated. Four admitted runtime
        // sources fit the aggregate32MiB source-byte reservation.
        let codec_bytes = scan.codec_private().len();
        let replay_bytes = super::LIVE_SOURCE_BYTES
            .checked_sub(codec_bytes.saturating_mul(2) + super::PACKET_READ_SCRATCH)
            .ok_or(CaptionFailure::ResourceLimit(
                "codec and replay source reservation",
            ))?;
        scan.set_replay_limit(replay_bytes);
        let initial = scan
            .active_window(0, 0)?
            .ok_or(CaptionFailure::InvalidData("scan not ready"))?;
        let assets = std::mem::take(&mut scan.fonts)
            .into_iter()
            .map(|font| FontAsset {
                name: font.name,
                data: font.data,
            })
            .collect::<Vec<_>>();
        let font_policy = CaptionSettings::default().font_policy;
        let mut renderer = SubtitleRenderer::from_codec_private_with_policy(
            scan.codec_private(),
            &assets,
            font_policy.clone(),
        )
        .map_err(native)?;
        drop(assets);
        // Include scan codec plus the renderer-owned copy during replay.
        renderer.set_data_limit((8 * 1024 * 1024usize).saturating_sub(scan.codec_private().len()));
        let next_boundary = replay(&mut renderer, initial, 0)?;
        Ok(Self {
            profiler,
            scan,
            renderer,
            font_policy,
            next_boundary,
            stats: CaptionRuntimeStats {
                index_queries: 1,
                renderer_rebuilds: 1,
                render_calls: 0,
            },
            last_query_time: 0,
            offset_ms: 0,
            query_dirty: false,
            redraw: true,
            last_settings: None,
            last_viewport: None,
            failure: None,
            output_limit: (16 * 1024 * 1024, 256),
        })
    }
    pub fn render(
        &mut self,
        media_ms: i64,
        settings: &CaptionSettings,
        viewport: CaptionViewport,
        force: bool,
    ) -> Result<Option<SubtitleFrame>, CaptionFailure> {
        let started = self.profiler.start();
        self.profiler.add(Counter::CaptionTicks, 1);
        let result = self.render_attempt(media_ms, settings, viewport, force);
        self.profiler
            .observe_since(Span::CaptionRuntimeTick, started);
        result
    }
    fn render_attempt(
        &mut self,
        media_ms: i64,
        settings: &CaptionSettings,
        viewport: CaptionViewport,
        force: bool,
    ) -> Result<Option<SubtitleFrame>, CaptionFailure> {
        if let Some(error) = &self.failure {
            self.profiler.add(Counter::CaptionErrors, 1);
            // Keep the original failure allocation. Only the returned owned error is cloned.
            return Err(error.clone());
        }
        let result = self.render_inner(media_ms, settings, viewport, force);
        match &result {
            Ok(None) => self.profiler.add(Counter::CaptionUnchanged, 1),
            Err(error) => {
                self.profiler.add(Counter::CaptionErrors, 1);
                // Latch newly produced failures once; never replace a cached failure.
                self.failure = Some(error.clone());
            }
            _ => {}
        }
        result
    }
    fn render_inner(
        &mut self,
        media_ms: i64,
        settings: &CaptionSettings,
        viewport: CaptionViewport,
        force: bool,
    ) -> Result<Option<SubtitleFrame>, CaptionFailure> {
        let q = query_time(media_ms, settings.offset_ms)?;
        validate_viewport(viewport)?;
        let settings_changed = self.last_settings.as_ref() != Some(settings);
        let viewport_changed = self.last_viewport != Some(viewport);
        let redraw = force || self.redraw || settings_changed || viewport_changed;
        if !settings.enabled {
            // Disabling and every forced/physical viewport update carry a
            // real empty frame, so captions clear while playback is paused.
            self.remember(settings, viewport);
            self.redraw = false;
            return Ok(redraw.then(|| SubtitleFrame {
                width: viewport.width,
                height: viewport.height,
                images: Vec::new(),
                changed: true,
            }));
        }
        if self.font_policy != settings.font_policy {
            self.renderer
                .set_font_policy(settings.font_policy.clone())
                .map_err(native)?;
            self.font_policy = settings.font_policy.clone();
            self.stats.renderer_rebuilds += 1;
        }
        if self.query_dirty
            || self.offset_ms != settings.offset_ms
            || q < self.last_query_time
            || self.next_boundary.is_some_and(|boundary| q >= boundary)
        {
            self.stats.index_queries += 1;
            // Release prior replay packets before admitting their replacement.
            self.renderer.reset_for_seek(q).map_err(native)?;
            let window = self
                .scan
                .active_window(media_ms, settings.offset_ms)?
                .ok_or(CaptionFailure::InvalidData("scan not ready"))?;
            self.next_boundary = replay(&mut self.renderer, window, q)?;
            self.query_dirty = false;
        }
        self.offset_ms = settings.offset_ms;
        self.last_query_time = q;
        self.stats.render_calls += 1;
        // Always render against the media clock: authored fades/transforms can
        // change without an event boundary or a new decoded video frame.
        let adapter = self.profiler.guard(Span::CaptionNativeAdapterRender);
        let rendered = self.renderer.render_bounded(
            media_ms,
            settings.offset_ms,
            &settings.style,
            (viewport.width, viewport.height),
            self.output_limit.0,
            self.output_limit.1,
        );
        drop(adapter);
        let mut frame = rendered.map_err(native)?;
        self.profiler.add(Counter::CaptionOutputFrames, 1);
        self.profiler
            .add(Counter::CaptionOutputImages, frame.images.len() as u64);
        for image in &frame.images {
            self.profiler
                .add(Counter::CaptionOutputBytes, image.rgba.len() as u64);
        }
        frame.changed |= redraw;
        self.remember(settings, viewport);
        self.redraw = false;
        Ok(frame.changed.then_some(frame))
    }
    fn remember(&mut self, settings: &CaptionSettings, viewport: CaptionViewport) {
        if self.last_settings.as_ref() != Some(settings) {
            self.last_settings = Some(settings.clone());
        }
        self.last_viewport = Some(viewport);
    }
    /// Call for a seek/discontinuity even if it lands inside the same interval.
    pub fn invalidate(&mut self) {
        self.query_dirty = true;
        self.redraw = true;
    }
    pub fn set_output_limit(&mut self, bytes: usize, images: usize) {
        self.output_limit = (bytes, images);
    }
    pub fn stats(&self) -> CaptionRuntimeStats {
        self.stats
    }
}
fn replay(
    renderer: &mut SubtitleRenderer,
    window: CaptionWindow,
    q: i64,
) -> Result<Option<i64>, CaptionFailure> {
    let _ = q;
    // Preserve source ordinal, original PTS/duration, duplicate packets and
    // packet bytes. Native ASS dependency behavior outside the validated
    // fixtures remains a separate coverage gate.
    for packet in window.packets {
        renderer.push_packet(packet.packet).map_err(native)?;
    }
    Ok(window.next_boundary_ms)
}
fn validate_viewport(viewport: CaptionViewport) -> Result<(), CaptionFailure> {
    if viewport.width == 0
        || viewport.height == 0
        || viewport.width > 8192
        || viewport.height > 8192
        || u64::from(viewport.width) * u64::from(viewport.height) > 16_777_216
    {
        return Err(CaptionFailure::InvalidData(
            "subtitle viewport exceeds 16 megapixels/8192 per axis",
        ));
    }
    Ok(())
}
