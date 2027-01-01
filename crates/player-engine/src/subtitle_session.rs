//! Isolated synchronous Windows embedded-caption retention leaf.
//! Playback startup never waits for this optional preparation.
//! The caller owns scheduling and attaches playback delivery/query keys to results.
use gstreamer as gst;
use player_subtitles::{
    FontAsset, FontPolicy, SubtitleFrame, SubtitlePacket, SubtitleRenderer, SubtitleStyle,
    font_admission::{FontAdmissionError, font_cost},
};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
pub mod caption_capsule;
pub mod caption_runtime;
mod container_caption;
mod embedded_webvtt;
pub mod font_cache;
mod log;
mod scanner;
mod ssa_packet;
pub(crate) mod tx3g_samples;
const MAX_PACKET: usize = 256 * 1024;
pub(crate) const LIVE_SOURCE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const PACKET_READ_SCRATCH: usize = MAX_PACKET;
pub(crate) const LIVE_CODEC_BYTES: usize = (LIVE_SOURCE_BYTES - PACKET_READ_SCRATCH) / 2;
const MAX_CODEC: usize = 8 * 1024 * 1024;
const MAX_FONTS: usize = 64;
const MAX_FONT: usize = 16 * 1024 * 1024;
const MAX_FONT_BYTES: usize = 32 * 1024 * 1024;
static NEXT_LEASE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptionInput {
    Ass,
    Ssa,
    Raw(crate::timed_text::RawTextFormat),
}
fn caption_input(caps: &gst::CapsRef) -> Result<CaptionInput, CaptionFailure> {
    if caps
        .structure(0)
        .is_some_and(|structure| structure.name() == "application/x-ass")
    {
        Ok(CaptionInput::Ass)
    } else if caps.size() == 1 && caps.is_fixed() {
        if caps
            .structure(0)
            .is_some_and(|structure| structure.name() == "application/x-ssa")
        {
            return Ok(CaptionInput::Ssa);
        }
        let structure = caps
            .structure(0)
            .filter(|structure| structure.name() == "text/x-raw")
            .ok_or(CaptionFailure::Unsupported("embedded timed-text format"))?;
        match structure.get::<String>("format").ok().as_deref() {
            Some("utf8") => Ok(CaptionInput::Raw(crate::timed_text::RawTextFormat::Utf8)),
            Some("pango-markup") => Ok(CaptionInput::Raw(
                crate::timed_text::RawTextFormat::PangoMarkup,
            )),
            _ => Err(CaptionFailure::Unsupported("embedded raw-text format")),
        }
    } else {
        Err(CaptionFailure::Unsupported(
            "fixed embedded timed-text caps required",
        ))
    }
}

// Every admitted embedded stream becomes a portable TrackKey during automatic
// layer construction. Validate that constructor's input contract while source
// acquisition can still return a controlled error, before any A/V owner starts.
fn validate_embedded_descriptor(
    track: &crate::session::TrackDescriptor,
) -> Result<(), CaptionFailure> {
    if track.kind != crate::session::TrackKind::Subtitle {
        return Err(CaptionFailure::InvalidData(
            "embedded subtitle descriptor kind",
        ));
    }
    if track.codec.len() > 4096
        || track
            .language
            .as_ref()
            .is_some_and(|value| value.len() > 4096)
        || track.title.as_ref().is_some_and(|value| value.len() > 4096)
    {
        return Err(CaptionFailure::ResourceLimit(
            "embedded subtitle descriptor text 4096 bytes",
        ));
    }
    if track.codec.is_empty()
        || track.codec.contains('\0')
        || track
            .language
            .as_ref()
            .is_some_and(|value| value.contains('\0'))
        || track
            .title
            .as_ref()
            .is_some_and(|value| value.contains('\0'))
    {
        return Err(CaptionFailure::InvalidData(
            "embedded subtitle descriptor text",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptionScanId(pub u64);
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptionFailure {
    Unsupported(&'static str),
    Source(String),
    Native(String),
    Io(String),
    IdentityMismatch,
    Cancelled,
    Timeout,
    ResourceLimit(&'static str),
    InvalidData(&'static str),
    CorruptLog,
}
impl std::fmt::Display for CaptionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for CaptionFailure {}
fn io(e: std::io::Error) -> CaptionFailure {
    CaptionFailure::Io(e.to_string())
}
fn native(e: impl std::fmt::Display) -> CaptionFailure {
    CaptionFailure::Native(e.to_string())
}
fn font_failure(error: FontAdmissionError) -> CaptionFailure {
    match error {
        FontAdmissionError::Unsupported(message) => CaptionFailure::Unsupported(message),
        FontAdmissionError::InvalidData(message) => CaptionFailure::InvalidData(message),
        FontAdmissionError::ResourceLimit(message) => CaptionFailure::ResourceLimit(message),
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptionCoverage {
    Preparing,
    Ready,
    Failed(CaptionFailure),
}
#[derive(Clone, Default)]
pub struct CaptionCancellation(Arc<AtomicBool>);
impl CaptionCancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
/// Opaque live lease identity, not a reusable persistent-cache fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptionIdentity {
    pub source_lease: u64,
    pub canonical_path: PathBuf,
    pub selected: CaptionStream,
    pub scan_id: CaptionScanId,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionStreamOrigin {
    Native,
    ContainerTx3g,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptionStream {
    track_id: crate::session::TrackId,
    native_id: String,
    caps: String,
    codec: String,
    source_lease: u64,
    webvtt: Option<crate::timed_text::RawTextFormat>,
    container: Option<tx3g_samples::complementary::Track>,
}
impl CaptionStream {
    pub fn track_id(&self) -> &crate::session::TrackId {
        &self.track_id
    }
    pub fn codec(&self) -> &str {
        &self.codec
    }
    pub fn native_id(&self) -> Option<&str> {
        self.container.is_none().then_some(self.native_id.as_str())
    }
    pub fn caps(&self) -> Option<&str> {
        self.container.is_none().then_some(self.caps.as_str())
    }
    pub fn origin(&self) -> CaptionStreamOrigin {
        if self.container.is_some() {
            CaptionStreamOrigin::ContainerTx3g
        } else {
            CaptionStreamOrigin::Native
        }
    }
    /// Whether this acquired stream has a native supported text input route.
    pub fn is_supported_text(&self) -> bool {
        self.preexisting_candidate()
    }
    pub(crate) fn preexisting_candidate(&self) -> bool {
        if self.container.is_some() {
            return true;
        }
        if self.webvtt.is_some() {
            return self
                .caps
                .parse::<gst::Caps>()
                .is_ok_and(|caps| self.input(&caps).is_ok());
        }
        preexisting_candidate(&self.codec, &self.caps)
    }
    fn input(&self, caps: &gst::CapsRef) -> Result<CaptionInput, CaptionFailure> {
        if let Some(format) = self.webvtt
            && caps.size() == 1
            && caps.is_fixed()
            && caps
                .structure(0)
                .is_some_and(|s| s.name() == "application/x-subtitle-unknown")
        {
            return Ok(CaptionInput::Raw(format));
        }
        caption_input(caps)
    }
    pub(crate) fn unsupported_failure(&self) -> Option<CaptionFailure> {
        if self.preexisting_candidate() {
            None
        } else {
            Some(CaptionFailure::Unsupported(match self.codec.as_str() {
                "application/x-subtitle-unknown" => "unknown embedded subtitle format",
                "subpicture/x-pgs" => "embedded bitmap subtitles are not supported",
                _ => "embedded timed-text format",
            }))
        }
    }
}

fn preexisting_candidate(codec: &str, caps: &str) -> bool {
    codec == "application/x-ass"
        || codec == "application/x-ssa"
        || (codec == "text/x-raw"
            && caps
                .parse::<gst::Caps>()
                .is_ok_and(|caps| caption_input(&caps).is_ok()))
}

fn caption_streams(
    discovered: &crate::session::Discovery,
    lease_id: u64,
    budget: &crate::session::TransitionBudget,
) -> Result<Vec<CaptionStream>, CaptionFailure> {
    let check = || budget.guard(budget.check().map_err(open_failure));
    let mut streams = Vec::new();
    for (id, caps) in &discovered.collection {
        if id.len() > 4096 || caps.len() > MAX_CODEC * 2 {
            return budget.guard(Err(CaptionFailure::ResourceLimit("stream identity")));
        }
        let parsed = budget.guard(caps.parse::<gst::Caps>().map_err(native))?;
        let codec = parsed
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let track_id = discovered
            .ids
            .iter()
            .find(|(_, native)| native == id)
            .map(|(track, _)| track.clone());
        let identified =
            track_id.as_ref().is_some_and(|id| {
                discovered.info.tracks.iter().any(|track| {
                    &track.id == id && track.kind == crate::session::TrackKind::Subtitle
                })
            });
        if codec == "application/x-ass"
            || codec == "application/x-ssa"
            || (codec == "text/x-raw" && caption_input(&parsed).is_ok())
            || identified
        {
            let track_id = budget.guard(track_id.ok_or(CaptionFailure::IdentityMismatch))?;
            let mut descriptors = discovered
                .info
                .tracks
                .iter()
                .filter(|track| track.id == track_id);
            let validation = match (descriptors.next(), descriptors.next()) {
                (Some(track), None) => validate_embedded_descriptor(track),
                _ => Err(CaptionFailure::InvalidData(
                    "missing/ambiguous embedded subtitle descriptor",
                )),
            };
            // Cancellation/deadline retains precedence over bounded-input refusal.
            check()?;
            budget.guard(validation)?;
            streams.push(CaptionStream {
                track_id,
                native_id: id.clone(),
                caps: caps.clone(),
                codec,
                source_lease: lease_id,
                webvtt: None,
                container: None,
            });
        }
    }
    check()?;
    Ok(streams)
}

#[derive(Clone)]
pub struct CaptionSource {
    // Retained throughout scan/query ownership; denies writers and deletion.
    _lease: Arc<File>,
    path: PathBuf,
    lease_id: u64,
    collection: Vec<(String, String)>,
    streams: Vec<CaptionStream>,
    discovery: Arc<crate::session::Discovery>,
    caption_info: crate::session::MediaInfo,
    container_aliases: Vec<(player_state::TrackKey, crate::session::TrackId)>,
    container_discovery_failure: Option<CaptionFailure>,
}
impl CaptionSource {
    pub fn open(path: &Path) -> Result<Self, CaptionFailure> {
        Self::open_controlled(path, &crate::session::TransitionBudget::new(None, None))
    }
    pub fn open_cancellable(
        path: &Path,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, CaptionFailure> {
        Self::open_controlled(
            path,
            &crate::session::TransitionBudget::new(Some(cancelled), None),
        )
    }
    pub(crate) fn open_controlled(
        path: &Path,
        budget: &crate::session::TransitionBudget,
    ) -> Result<Self, CaptionFailure> {
        Self::open_observing(path, budget, |_, _| {})
    }
    pub(crate) fn open_observing(
        path: &Path,
        budget: &crate::session::TransitionBudget,
        observe: impl FnOnce(&gst::Pipeline, &[gst::Stream]),
    ) -> Result<Self, CaptionFailure> {
        let check = || budget.guard(budget.check().map_err(open_failure));
        check()?;
        budget.stage("source-canonicalize");
        let path = budget.guard(path.canonicalize().map_err(io))?;
        check()?;
        budget.stage("source-acquire");
        let lease = budget.guard(protected_read(&path))?;
        check()?;
        if !budget.guard(lease.metadata().map_err(io))?.is_file() {
            return budget.guard(Err(CaptionFailure::Unsupported(
                "finite local regular file required",
            )));
        }
        check()?;
        let lease_id = NEXT_LEASE.fetch_add(1, Ordering::Relaxed);
        budget.stage("source-discovery");
        let discovered = budget.guard(
            crate::session::discover_observing(&path, budget, observe).map_err(open_failure),
        )?;
        let mut streams = caption_streams(&discovered, lease_id, budget)?;
        embedded_webvtt::authenticate(&path, &mut streams, check)?;
        check()?;
        let caption_info = discovered.info.clone();
        let mut source = Self {
            _lease: Arc::new(lease),
            path,
            lease_id,
            collection: discovered.collection.clone(),
            streams,
            discovery: Arc::new(discovered),
            caption_info,
            container_aliases: Vec::new(),
            container_discovery_failure: None,
        };
        source.augment_container(budget)?;
        Ok(source)
    }
    pub fn streams(&self) -> &[CaptionStream] {
        &self.streams
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn media_info(&self) -> &crate::session::MediaInfo {
        &self.caption_info
    }
    /// Original acquired caps, matched by native identity rather than display codec name.
    pub fn caps_for(&self, track: &crate::session::TrackId) -> Option<&str> {
        let (_, native) = self.discovery.ids.iter().find(|(id, _)| id == track)?;
        self.collection
            .iter()
            .find(|(id, _)| id == native)
            .map(|(_, caps)| caps.as_str())
    }
    pub(crate) fn prepared_discovery(
        &self,
        path: &Path,
        budget: &crate::session::TransitionBudget,
    ) -> Result<Arc<crate::session::Discovery>, crate::session::SessionError> {
        budget.check()?;
        let canonical = path.canonicalize().map_err(crate::session::native)?;
        budget.check()?;
        if canonical != self.path
            || crate::session::source_stamp(&canonical)? != self.discovery.source_stamp
        {
            return Err(crate::session::native(
                "Prepared discovery source mismatch or source changed",
            ));
        }
        budget.check()?;
        Ok(self.discovery.clone())
    }
    pub fn prepare_bounded(
        self,
        selected: &CaptionStream,
        scratch: &Path,
        scan_id: CaptionScanId,
        source_bytes: usize,
        font_bytes: usize,
        disk_bytes: u64,
    ) -> Result<CaptionScan, CaptionFailure> {
        if source_bytes < 8 * 1024 * 1024 || disk_bytes < 33 {
            return Err(CaptionFailure::ResourceLimit(
                "aggregate subtitle preparation reservation",
            ));
        }
        let mut scan = self.prepare(selected, scratch, scan_id)?;
        scan.codec_limit = source_bytes.min(LIVE_CODEC_BYTES);
        scan.font_limit = font_bytes.min(MAX_FONT_BYTES);
        scan.disk_limit = disk_bytes;
        scan.log.as_mut().unwrap().set_cap(disk_bytes)?;
        Ok(scan)
    }
    pub fn prepare(
        self,
        selected: &CaptionStream,
        scratch: &Path,
        scan_id: CaptionScanId,
    ) -> Result<CaptionScan, CaptionFailure> {
        let mut scan = self.prepare_selected(selected, scan_id)?;
        scan.log = Some(log::PacketLog::create(scratch)?);
        Ok(scan)
    }

    pub(crate) fn prepare_for_runtime(
        self,
        selected: &CaptionStream,
        scratch: &Path,
        scan_id: CaptionScanId,
        resources: (usize, usize, u64),
        slot: &font_cache::EmbeddedFontCacheSlot,
    ) -> Result<CaptionScan, CaptionFailure> {
        let (source_bytes, font_bytes, disk_bytes) = resources;
        if slot.capsules().is_none() {
            return self.prepare_bounded(
                selected,
                scratch,
                scan_id,
                source_bytes,
                font_bytes,
                disk_bytes,
            );
        }
        if source_bytes < LIVE_SOURCE_BYTES || disk_bytes < 33 {
            return Err(CaptionFailure::ResourceLimit(
                "aggregate subtitle preparation reservation",
            ));
        }
        let mut scan = self.prepare_selected(selected, scan_id)?;
        scan.pending_scratch = Some(scratch.to_owned());
        scan.disk_limit = disk_bytes;
        scan.codec_limit = source_bytes.min(LIVE_CODEC_BYTES);
        scan.font_limit = font_bytes.min(MAX_FONT_BYTES);
        Ok(scan)
    }

    fn prepare_selected(
        self,
        selected: &CaptionStream,
        scan_id: CaptionScanId,
    ) -> Result<CaptionScan, CaptionFailure> {
        if selected.source_lease != self.lease_id || !self.streams.contains(selected) {
            return Err(CaptionFailure::IdentityMismatch);
        }
        if let Some(error) = selected.unsupported_failure() {
            return Err(error);
        }
        let input = if selected.container.is_some() {
            CaptionInput::Raw(crate::timed_text::RawTextFormat::Utf8)
        } else if selected.codec == "application/x-ass" {
            // Preserve the established ASS preparation path without an extra
            // parse/copy of its potentially large codec_data caps string.
            CaptionInput::Ass
        } else {
            let caps = selected.caps.parse::<gst::Caps>().map_err(native)?;
            selected.input(caps.as_ref())?
        };
        let identity = CaptionIdentity {
            source_lease: self.lease_id,
            canonical_path: self.path.clone(),
            selected: selected.clone(),
            scan_id,
        };
        Ok(CaptionScan {
            source: self,
            input,
            identity,
            coverage: CaptionCoverage::Preparing,
            log: None,
            pending_scratch: None,
            codec: Vec::new(),
            fonts: Vec::new(),
            evidence: None,
            container_evidence: None,
            origin: None,
            disk_limit: 128 * 1024 * 1024,
            codec_limit: MAX_CODEC,
            replay_limit: 8 * 1024 * 1024,
            font_limit: MAX_FONT_BYTES,
        })
    }
}
fn open_failure(error: crate::session::SessionError) -> CaptionFailure {
    match error {
        crate::session::SessionError::Obsolete => CaptionFailure::Cancelled,
        crate::session::SessionError::Timeout => CaptionFailure::Timeout,
        error => native(error),
    }
}
#[cfg(windows)]
fn protected_read(path: &Path) -> Result<File, CaptionFailure> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .share_mode(1 /* FILE_SHARE_READ */)
        .open(path)
        .map_err(|e| CaptionFailure::Source(e.to_string()))
}
#[cfg(not(windows))]
fn protected_read(_: &Path) -> Result<File, CaptionFailure> {
    Err(CaptionFailure::Unsupported(
        "source immutability lease only proven on Windows",
    ))
}
#[derive(Clone, Debug)]
pub struct IndexedPacket {
    pub ordinal: u64,
    pub packet: SubtitlePacket,
}
#[derive(Debug)]
pub struct CaptionWindow {
    pub packets: Vec<IndexedPacket>,
    pub next_boundary_ms: Option<i64>,
}
#[derive(Clone, Debug)]
pub struct CaptionFont {
    pub name: String,
    pub mime: String,
    pub sample_caps: String,
    pub data: Vec<u8>,
}
#[derive(Debug)]
pub struct CaptionEvidence {
    pub packets: u64,
    pub selected_eos: bool,
    pub pipeline_eos: bool,
    pub callbacks_drained: bool,
    pub scan_id: CaptionScanId,
    pub selected_eos_seq: u32,
    pub pipeline_eos_seq: u32,
    pub last_packet_ordinal_before_eos: Option<u64>,
    pub source_bytes: u64,
    pub source_reads: u64,
    pub pads_drained: usize,
    pub av_decoders: usize,
    pub playback_clock_present: bool,
    pub packet_queue_high_bytes: usize,
    pub packet_queue_high_slots: usize,
    pub disk_bytes: u64,
    pub tx3g_style_source: bool,
}
#[derive(Debug)]
pub struct ContainerCaptionEvidence {
    pub scan_id: CaptionScanId,
    pub track_id: crate::session::TrackId,
    pub container_track_id: u32,
    pub physical_samples: u64,
    pub visible_packets: u64,
    pub source_bytes: u64,
    pub source_reads: u64,
    pub disk_bytes: u64,
    pub complete: bool,
}

pub struct CaptionScan {
    source: CaptionSource,
    input: CaptionInput,
    identity: CaptionIdentity,
    coverage: CaptionCoverage,
    log: Option<log::PacketLog>,
    pending_scratch: Option<PathBuf>,
    codec: Vec<u8>,
    fonts: Vec<CaptionFont>,
    evidence: Option<CaptionEvidence>,
    container_evidence: Option<ContainerCaptionEvidence>,
    origin: Option<caption_capsule::CaptionPreparationOrigin>,
    disk_limit: u64,
    codec_limit: usize,
    replay_limit: usize,
    font_limit: usize,
}
impl CaptionScan {
    /// Validates the complete sealed log and returns the exact active set and
    /// nearest strictly future event boundary in one budgeted/checksummed pass.
    pub fn active_window(
        &mut self,
        media_ms: i64,
        offset_ms: i64,
    ) -> Result<Option<CaptionWindow>, CaptionFailure> {
        let q = query_time(media_ms, offset_ms)?;
        match &self.coverage {
            CaptionCoverage::Preparing => return Ok(None),
            CaptionCoverage::Failed(e) => return Err(e.clone()),
            CaptionCoverage::Ready => {}
        }
        let result = self
            .log
            .as_mut()
            .ok_or(CaptionFailure::CorruptLog)?
            .query_window_bounded(q, self.replay_limit);
        match result {
            Ok(window) => Ok(Some(window)),
            Err(e) => {
                self.invalidate(e.clone());
                Err(e)
            }
        }
    }
    pub(crate) fn set_replay_limit(&mut self, bytes: usize) {
        self.replay_limit = bytes.min(8 * 1024 * 1024);
    }
    pub fn identity(&self) -> &CaptionIdentity {
        &self.identity
    }
    pub fn coverage(&self) -> CaptionCoverage {
        self.coverage.clone()
    }
    pub fn codec_private(&self) -> &[u8] {
        &self.codec
    }
    pub fn fonts(&self) -> &[CaptionFont] {
        &self.fonts
    }
    /// Conservative in-memory admission charge. WOFF1 includes both its raw
    /// attachment and checked decoded SFNT extent; disk evidence reports the physical packet-log extent.
    pub fn font_resource_cost(&self) -> Result<usize, CaptionFailure> {
        if self.fonts.len() > MAX_FONTS {
            return Err(CaptionFailure::ResourceLimit("attachment count"));
        }
        self.fonts.iter().try_fold(0usize, |total, font| {
            let cost = font_cost(&font.data).map_err(font_failure)?;
            total
                .checked_add(cost)
                .filter(|cost| *cost <= MAX_FONT_BYTES)
                .ok_or(CaptionFailure::ResourceLimit("attachment aggregate"))
        })
    }
    // Move only payloads into temporary assets, leaving raw native metadata in
    // place. The closure must finish/drop its renderer before returning. Every
    // Result path restores the original payloads without a retained extra copy.
    fn with_font_assets<T>(
        &mut self,
        operation: impl FnOnce(&[u8], &[FontAsset]) -> Result<T, CaptionFailure>,
    ) -> Result<T, CaptionFailure> {
        let assets = self
            .fonts
            .iter_mut()
            .map(|font| FontAsset {
                name: font.name.clone(),
                data: std::mem::take(&mut font.data),
            })
            .collect::<Vec<_>>();
        let result = operation(&self.codec, &assets);
        for (font, asset) in self.fonts.iter_mut().zip(assets) {
            font.data = asset.data;
        }
        result
    }
    pub fn evidence(&self) -> Option<&CaptionEvidence> {
        self.evidence.as_ref()
    }
    pub fn container_evidence(&self) -> Option<&ContainerCaptionEvidence> {
        self.container_evidence.as_ref()
    }
    pub fn preparation_origin(&self) -> Option<caption_capsule::CaptionPreparationOrigin> {
        self.origin
    }
    pub fn log_path(&self) -> Option<&Path> {
        self.log.as_ref().and_then(|log| log.path())
    }
    /// One finite attempt. An embedding helper must also provide an absolute
    /// watchdog: native state/teardown calls cannot be interrupted by this token.
    pub fn run(&mut self, cancel: &CaptionCancellation) -> Result<(), CaptionFailure> {
        self.run_scoped(cancel, None)
    }
    pub(crate) fn run_with_font_cache(
        &mut self,
        cancel: &CaptionCancellation,
        identity: &player_state::SourceIdentity,
        slot: &font_cache::EmbeddedFontCacheSlot,
    ) -> Result<(), CaptionFailure> {
        if self.coverage != CaptionCoverage::Preparing {
            return Err(CaptionFailure::InvalidData("scan already settled"));
        }
        let source_matches = Path::new(&identity.canonical_path) == self.source.path;
        let provider = source_matches.then(|| slot.capsules()).flatten();
        let key = provider.as_ref().and_then(|_| {
            caption_capsule::identify(self, identity, cancel, slot.capsule_counters())
        });
        let disk_limit = self.disk_limit;
        if let (Some(provider), Some(key)) = (&provider, &key) {
            if caption_capsule::reuse(self, provider.as_ref(), key, cancel, disk_limit) {
                if cancel.is_cancelled() {
                    self.invalidate(CaptionFailure::Cancelled);
                    return Err(CaptionFailure::Cancelled);
                }
                self.pending_scratch = None;
                slot.capsule_counters().hit();
                return Ok(());
            }
            slot.capsule_counters().native_scan();
        }
        let scope = source_matches.then(|| font_cache::FontCacheScan::new(identity, slot, cancel));
        self.run_scoped(cancel, scope)?;
        if let (Some(provider), Some(key)) = (&provider, &key) {
            caption_capsule::publish(self, provider.as_ref(), key, cancel);
        }
        if cancel.is_cancelled() {
            self.invalidate(CaptionFailure::Cancelled);
            return Err(CaptionFailure::Cancelled);
        }
        Ok(())
    }
    fn run_scoped(
        &mut self,
        cancel: &CaptionCancellation,
        cache: Option<font_cache::FontCacheScan<'_>>,
    ) -> Result<(), CaptionFailure> {
        if self.coverage != CaptionCoverage::Preparing {
            return Err(CaptionFailure::InvalidData("scan already settled"));
        }
        if cancel.is_cancelled() {
            self.invalidate(CaptionFailure::Cancelled);
            return Err(CaptionFailure::Cancelled);
        }
        if let Some(path) = self.pending_scratch.take() {
            let scratch = log::PacketLog::create(&path).and_then(|mut log| {
                log.set_cap(self.disk_limit)?;
                Ok(log)
            });
            match scratch {
                Ok(log) => self.log = Some(log),
                Err(error) => {
                    self.invalidate(error.clone());
                    return Err(error);
                }
            }
        }
        if self.identity.selected.container.is_some() {
            return match self.scan_container(cancel) {
                Ok(_) if cancel.is_cancelled() => {
                    self.invalidate(CaptionFailure::Cancelled);
                    Err(CaptionFailure::Cancelled)
                }
                Ok(evidence) => {
                    self.container_evidence = Some(evidence);
                    self.origin = Some(caption_capsule::CaptionPreparationOrigin::ContainerTx3g);
                    self.coverage = CaptionCoverage::Ready;
                    Ok(())
                }
                Err(error) => {
                    self.invalidate(error.clone());
                    Err(error)
                }
            };
        }
        match self.scan_native(cancel, cache) {
            Ok(_) if cancel.is_cancelled() => {
                self.invalidate(CaptionFailure::Cancelled);
                Err(CaptionFailure::Cancelled)
            }
            Ok(evidence) => {
                self.evidence = Some(evidence);
                self.origin = Some(caption_capsule::CaptionPreparationOrigin::Native);
                self.coverage = CaptionCoverage::Ready;
                Ok(())
            }
            Err(e) => {
                self.invalidate(e.clone());
                Err(e)
            }
        }
    }
    fn invalidate(&mut self, e: CaptionFailure) {
        self.coverage = CaptionCoverage::Failed(e);
        self.log = None; // close/delete only the uniquely created owned file
        self.codec.clear();
        self.fonts.clear();
        self.evidence = None;
        self.container_evidence = None;
        self.origin = None;
    }
    pub fn active_packets(
        &mut self,
        media_ms: i64,
        offset_ms: i64,
    ) -> Result<Option<Vec<IndexedPacket>>, CaptionFailure> {
        let q = query_time(media_ms, offset_ms)?;
        match &self.coverage {
            CaptionCoverage::Preparing => return Ok(None),
            CaptionCoverage::Failed(e) => return Err(e.clone()),
            CaptionCoverage::Ready => {}
        }
        let result = self
            .log
            .as_mut()
            .ok_or(CaptionFailure::CorruptLog)?
            .query(q);
        match result {
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                self.invalidate(e.clone());
                Err(e)
            }
        }
    }
    /// Construct/use/drop libass on the calling owner thread, fresh for each
    /// query. No renderer ever crosses a native callback boundary.
    pub fn render(
        &mut self,
        media_ms: i64,
        offset_ms: i64,
        style: &SubtitleStyle,
        viewport: (u32, u32),
        font_policy: FontPolicy,
    ) -> Result<Option<SubtitleFrame>, CaptionFailure> {
        let Some(packets) = self.active_packets(media_ms, offset_ms)? else {
            return Ok(None);
        };
        self.font_resource_cost()?;
        self.with_font_assets(|codec, assets| {
            let mut renderer =
                SubtitleRenderer::from_codec_private_with_policy(codec, assets, font_policy)
                    .map_err(native)?;
            for p in packets {
                renderer.push_packet(p.packet).map_err(native)?;
            }
            renderer
                .render(media_ms, offset_ms, style, viewport)
                .map(Some)
                .map_err(native)
        })
    }
}
fn query_time(media_ms: i64, offset_ms: i64) -> Result<i64, CaptionFailure> {
    if !(-60_000..=60_000).contains(&offset_ms) {
        return Err(CaptionFailure::InvalidData("offset outside +/-60000ms"));
    }
    media_ms
        .checked_add(offset_ms)
        .ok_or(CaptionFailure::InvalidData("query timestamp overflow"))
}
fn validate_packet(packet: &SubtitlePacket) -> Result<(), CaptionFailure> {
    let text = std::str::from_utf8(&packet.data)
        .map_err(|_| CaptionFailure::InvalidData("packet UTF-8"))?;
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
        return Err(CaptionFailure::InvalidData("ASS timed packet or interval"));
    }
    Ok(())
}
