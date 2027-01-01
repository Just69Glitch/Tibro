//! Optional reuse of validated SFNT, bound to a protected WOFF2 attachment.
use super::caption_capsule::{CapsuleActivity, CapsuleCounters, CaptionCapsuleCache};
use super::{CaptionCancellation, CaptionFailure, font_failure, scanner::validate_font};
use player_state::SourceIdentity;
use player_subtitles::font_admission::{FontAdmissionError, admit_font, prepare_woff2};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const CACHE_WAIT: Duration = Duration::from_millis(400);
const MAX_FONT_BYTES: usize = 16 * 1024 * 1024;

pub struct FontCacheLink<'a> {
    pub source: &'a SourceIdentity,
    pub encoded_bytes: usize,
    pub encoded_sha256: [u8; 32],
    pub sfnt_signature: [u8; 4],
}

#[derive(Clone, Copy)]
pub struct FontCacheBudget<'a> {
    pub available_bytes: usize,
    cancel: &'a CaptionCancellation,
    deadline: Instant,
}
impl FontCacheBudget<'_> {
    pub fn stopped(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }
}

/// Render-ready data that passed the same SFNT admission as a source attachment.
pub struct CachedSfnt(Vec<u8>);
impl CachedSfnt {
    pub fn validate(link: &FontCacheLink<'_>, bytes: Vec<u8>) -> Result<Self, CaptionFailure> {
        if bytes.get(..4) != Some(&link.sfnt_signature)
            || !matches!(&link.sfnt_signature, b"\0\x01\0\0" | b"OTTO")
        {
            return Err(CaptionFailure::InvalidData("linked font SFNT flavor"));
        }
        validate_font(&bytes)?;
        admit_font(&bytes, bytes.len()).map_err(font_failure)?;
        Ok(Self(bytes))
    }
}

/// Called only on the existing caption preparation owner.
pub trait EmbeddedFontCache: Send + Sync {
    fn lookup(&self, link: &FontCacheLink<'_>, budget: FontCacheBudget<'_>) -> Option<CachedSfnt>;
    fn publish(&self, link: &FontCacheLink<'_>, sfnt: &[u8], budget: FontCacheBudget<'_>);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontCacheActivity {
    pub normalized: u64,
    pub reused: u64,
}

#[derive(Default)]
struct Slot {
    backend: Mutex<Option<Arc<dyn EmbeddedFontCache>>>,
    capsules: Mutex<Option<Arc<dyn CaptionCapsuleCache>>>,
    capsule_counters: CapsuleCounters,
    normalized: AtomicU64,
    reused: AtomicU64,
}

/// The maintained player can supply its existing cache when that owner becomes ready.
#[derive(Clone, Default)]
pub struct EmbeddedFontCacheSlot(Arc<Slot>);
impl EmbeddedFontCacheSlot {
    pub fn install(&self, backend: Arc<dyn EmbeddedFontCache>) {
        *self
            .0
            .backend
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(backend);
    }

    pub fn install_capsules(&self, cache: Arc<dyn CaptionCapsuleCache>) {
        *self
            .0
            .capsules
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(cache);
    }

    pub fn capsule_activity(&self) -> CapsuleActivity {
        self.0.capsule_counters.activity()
    }

    pub(super) fn capsules(&self) -> Option<Arc<dyn CaptionCapsuleCache>> {
        self.0
            .capsules
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(super) fn capsule_counters(&self) -> &CapsuleCounters {
        &self.0.capsule_counters
    }

    pub fn activity(&self) -> FontCacheActivity {
        FontCacheActivity {
            normalized: self.0.normalized.load(Ordering::Relaxed),
            reused: self.0.reused.load(Ordering::Relaxed),
        }
    }

    fn backend(&self) -> Option<Arc<dyn EmbeddedFontCache>> {
        self.0
            .backend
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[derive(Clone, Copy)]
pub(super) struct EncodedFont {
    bytes: usize,
    digest: [u8; 32],
    signature: [u8; 4],
}
impl EncodedFont {
    pub fn from_wrapper(encoded: &[u8], digest: [u8; 32]) -> Option<Self> {
        Some(Self {
            bytes: encoded.len(),
            digest,
            signature: encoded.get(4..8)?.try_into().ok()?,
        })
    }

    fn link<'a>(&self, source: &'a SourceIdentity) -> FontCacheLink<'a> {
        FontCacheLink {
            source,
            encoded_bytes: self.bytes,
            encoded_sha256: self.digest,
            sfnt_signature: self.signature,
        }
    }
}

pub(super) struct FontCacheScan<'a> {
    source: &'a SourceIdentity,
    slot: &'a EmbeddedFontCacheSlot,
    cancel: &'a CaptionCancellation,
    initial_backend: Option<Arc<dyn EmbeddedFontCache>>,
    deadline: Option<Instant>,
}
impl<'a> FontCacheScan<'a> {
    pub fn new(
        source: &'a SourceIdentity,
        slot: &'a EmbeddedFontCacheSlot,
        cancel: &'a CaptionCancellation,
    ) -> Self {
        Self {
            source,
            slot,
            cancel,
            initial_backend: slot.backend(),
            deadline: None,
        }
    }

    pub fn can_defer(&self) -> bool {
        self.initial_backend.is_some()
    }

    fn deadline(&mut self, scan_deadline: Instant) -> Instant {
        *self
            .deadline
            .get_or_insert_with(|| (Instant::now() + CACHE_WAIT).min(scan_deadline))
    }

    pub fn normalize_direct(
        &self,
        encoded: &[u8],
        allowance: usize,
        checkpoint: impl FnMut() -> Result<(), FontAdmissionError>,
    ) -> Result<Vec<u8>, FontAdmissionError> {
        let prepared = prepare_woff2(encoded, allowance, checkpoint)?.sfnt;
        self.slot.0.normalized.fetch_add(1, Ordering::Relaxed);
        Ok(prepared)
    }

    pub fn prepare(
        &mut self,
        encoded: &[u8],
        encoded_font: EncodedFont,
        allowance: usize,
        scan_deadline: Instant,
        mut checkpoint: impl FnMut() -> Result<(), FontAdmissionError>,
    ) -> Result<(Vec<u8>, bool), FontAdmissionError> {
        let deadline = self.deadline(scan_deadline);
        let link = encoded_font.link(self.source);
        let budget = FontCacheBudget {
            available_bytes: allowance.min(MAX_FONT_BYTES),
            cancel: self.cancel,
            deadline,
        };
        if let Some(backend) = &self.initial_backend
            && !budget.stopped()
            && let Some(CachedSfnt(bytes)) = backend.lookup(&link, budget)
        {
            checkpoint()?;
            if bytes.len() <= budget.available_bytes.saturating_sub(encoded.len()) {
                self.slot.0.reused.fetch_add(1, Ordering::Relaxed);
                return Ok((bytes, false));
            }
        }
        self.normalize_direct(encoded, allowance, checkpoint)
            .map(|prepared| (prepared, true))
    }

    pub fn publish_retained(
        &mut self,
        encoded: EncodedFont,
        sfnt: &[u8],
        free_bytes: usize,
        scan_deadline: Instant,
    ) {
        let Some(backend) = self.slot.backend() else {
            return;
        };
        let deadline = self.deadline(scan_deadline);
        // The original wrapper has been released and the prepared SFNT is
        // already charged. Only the extra artifact copy uses the remaining
        // allowance. Publish applies the same per-font peak ceiling.
        let budget = FontCacheBudget {
            available_bytes: free_bytes
                .saturating_add(encoded.bytes)
                .saturating_add(sfnt.len())
                .min(MAX_FONT_BYTES),
            cancel: self.cancel,
            deadline,
        };
        if !budget.stopped() {
            backend.publish(&encoded.link(self.source), sfnt, budget);
        }
    }
}
