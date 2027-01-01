//! Verified fontless subtitle preparation entries on the shared asset owner.
use super::{
    CaptionCancellation, CaptionFailure, CaptionInput, CaptionScan, log::PacketLog, protected_read,
};
use crate::timed_text::RawTextFormat;
use gstreamer::glib::{Checksum, ChecksumType};
use player_state::SourceIdentity;
use std::{
    io::{ErrorKind, Read, Seek, SeekFrom},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const MAGIC: &[u8; 8] = b"CHSCAP01";
const HEADER: usize = 116;
const MAX_SOURCE: u64 = 64 * 1024 * 1024;
const MAX_ARTIFACT: usize = 8 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const PROBE_WAIT: Duration = Duration::from_millis(200);

pub struct CapsuleKey<'a> {
    pub source: &'a SourceIdentity,
    pub source_digest: [u8; 32],
    pub track_digest: [u8; 32],
}

#[derive(Clone, Copy)]
pub struct CapsuleBudget<'a> {
    cancel: &'a CaptionCancellation,
    deadline: Instant,
}
impl CapsuleBudget<'_> {
    pub fn stopped(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }
}

pub trait CapsuleLease: Read + Seek + Send {
    fn byte_len(&self) -> u64;
    fn retire(self: Box<Self>, budget: CapsuleBudget<'_>);
}

pub trait CaptionCapsuleCache: Send + Sync {
    fn lookup(
        &self,
        key: &CapsuleKey<'_>,
        budget: CapsuleBudget<'_>,
    ) -> Option<Box<dyn CapsuleLease>>;
    fn publish(&self, key: &CapsuleKey<'_>, data: Vec<u8>, budget: CapsuleBudget<'_>);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionPreparationOrigin {
    Native,
    VerifiedCapsule,
    ContainerTx3g,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapsuleActivity {
    pub native_scans: u64,
    pub reused: u64,
    pub hashed_source_bytes: u64,
}
#[derive(Default)]
pub(super) struct CapsuleCounters {
    native: AtomicU64,
    reused: AtomicU64,
    hashed: AtomicU64,
}
impl CapsuleCounters {
    pub fn native_scan(&self) {
        self.native.fetch_add(1, Ordering::Relaxed);
    }
    pub fn hit(&self) {
        self.reused.fetch_add(1, Ordering::Relaxed);
    }
    pub fn activity(&self) -> CapsuleActivity {
        CapsuleActivity {
            native_scans: self.native.load(Ordering::Relaxed),
            reused: self.reused.load(Ordering::Relaxed),
            hashed_source_bytes: self.hashed.load(Ordering::Relaxed),
        }
    }
}

pub(super) fn identify<'a>(
    scan: &CaptionScan,
    source: &'a SourceIdentity,
    cancel: &CaptionCancellation,
    counters: &CapsuleCounters,
) -> Option<CapsuleKey<'a>> {
    if scan.identity.selected.container.is_some()
        || scan.input != CaptionInput::Raw(RawTextFormat::Utf8)
        || source.byte_len == 0
        || source.byte_len > MAX_SOURCE
        || scan.source.path.to_str()? != source.canonical_path
        || cancel.is_cancelled()
    {
        return None;
    }
    let budget = CapsuleBudget {
        cancel,
        deadline: Instant::now() + PROBE_WAIT,
    };
    let mut input = protected_read(&scan.source.path).ok()?;
    if input.metadata().ok()?.len() != source.byte_len || source.check_fresh().is_err() {
        return None;
    }
    let mut source_hash = Checksum::new(ChecksumType::Sha256)?;
    let mut block = [0u8; CHUNK];
    let mut remaining = source.byte_len;
    while remaining != 0 {
        if budget.stopped() {
            return None;
        }
        let count = remaining.min(CHUNK as u64) as usize;
        input.read_exact(&mut block[..count]).ok()?;
        source_hash.update(&block[..count]);
        counters.hashed.fetch_add(count as u64, Ordering::Relaxed);
        remaining -= count as u64;
    }
    if budget.stopped() || input.read(&mut block[..1]).ok()? != 0 || source.check_fresh().is_err() {
        return None;
    }
    let stream = &scan.identity.selected;
    let mut track_hash = Checksum::new(ChecksumType::Sha256)?;
    for value in [stream.native_id.as_bytes(), stream.caps.as_bytes()] {
        track_hash.update(&(value.len() as u64).to_le_bytes());
        track_hash.update(value);
    }
    Some(CapsuleKey {
        source,
        source_digest: source_hash.digest().try_into().ok()?,
        track_digest: track_hash.digest().try_into().ok()?,
    })
}

pub(super) fn reuse(
    scan: &mut CaptionScan,
    cache: &dyn CaptionCapsuleCache,
    key: &CapsuleKey<'_>,
    cancel: &CaptionCancellation,
    disk_cap: u64,
) -> bool {
    let budget = CapsuleBudget {
        cancel,
        deadline: Instant::now() + PROBE_WAIT,
    };
    let Some(mut input) = cache.lookup(key, budget) else {
        return false;
    };
    let loaded = load(&mut *input, key, budget, scan.codec_limit, disk_cap);
    match loaded {
        Ok((codec, seal)) => {
            let mut log = PacketLog::from_capsule(input, seal, disk_cap);
            let valid = log
                .query_window_checked(0, scan.replay_limit, || {
                    if budget.stopped() {
                        Err(CaptionFailure::Cancelled)
                    } else {
                        Ok(())
                    }
                })
                .is_ok()
                && !budget.stopped()
                && super::SubtitleRenderer::from_codec_private(&codec, &[]).is_ok();
            if !valid {
                if !budget.stopped()
                    && let Some(input) = log.into_capsule()
                {
                    input.retire(budget);
                }
                return false;
            }
            if budget.stopped() {
                return false;
            }
            scan.codec = codec;
            scan.log = Some(log);
            scan.origin = Some(CaptionPreparationOrigin::VerifiedCapsule);
            scan.coverage = super::CaptionCoverage::Ready;
            true
        }
        Err(LoadError::Corrupt) if !budget.stopped() => {
            input.retire(budget);
            false
        }
        Err(_) => false,
    }
}

pub(super) struct CapsuleSeal {
    pub start: u64,
    pub len: u64,
    pub hash: u64,
    pub count: u64,
}
enum LoadError {
    Unavailable,
    Corrupt,
}
fn read_failure(error: std::io::Error) -> LoadError {
    if error.kind() == ErrorKind::UnexpectedEof {
        LoadError::Corrupt
    } else {
        LoadError::Unavailable
    }
}
fn load(
    input: &mut dyn CapsuleLease,
    key: &CapsuleKey<'_>,
    budget: CapsuleBudget<'_>,
    codec_limit: usize,
    disk_cap: u64,
) -> Result<(Vec<u8>, CapsuleSeal), LoadError> {
    if budget.stopped() {
        return Err(LoadError::Unavailable);
    }
    let extent = input.byte_len();
    if !(HEADER as u64..=MAX_ARTIFACT as u64).contains(&extent) {
        return Err(LoadError::Corrupt);
    }
    let mut header = [0u8; HEADER];
    input.read_exact(&mut header).map_err(read_failure)?;
    if &header[..8] != MAGIC
        || header[8..40] != key.source_digest
        || header[40..72] != key.track_digest
    {
        return Err(LoadError::Corrupt);
    }
    let codec_len = u32::from_le_bytes(header[72..76].try_into().expect("constant field")) as usize;
    let log_len = u64::from_le_bytes(header[76..84].try_into().expect("constant field"));
    let log_start = HEADER as u64 + codec_len as u64;
    if codec_len == 0 || log_len < 33 || log_start.checked_add(log_len) != Some(extent) {
        return Err(LoadError::Corrupt);
    }
    if codec_len > codec_limit || log_len > disk_cap {
        return Err(LoadError::Unavailable);
    }
    let mut checksum = Checksum::new(ChecksumType::Sha256).ok_or(LoadError::Unavailable)?;
    let mut codec = vec![0u8; codec_len];
    for chunk in codec.chunks_mut(CHUNK) {
        if budget.stopped() {
            return Err(LoadError::Unavailable);
        }
        input.read_exact(chunk).map_err(read_failure)?;
        checksum.update(chunk);
    }
    let mut remaining = log_len;
    let mut block = [0u8; CHUNK];
    while remaining != 0 {
        if budget.stopped() {
            return Err(LoadError::Unavailable);
        }
        let count = remaining.min(CHUNK as u64) as usize;
        input
            .read_exact(&mut block[..count])
            .map_err(read_failure)?;
        checksum.update(&block[..count]);
        remaining -= count as u64;
    }
    if checksum.digest() != header[84..] {
        return Err(LoadError::Corrupt);
    }
    input
        .seek(SeekFrom::Start(extent - 25))
        .map_err(read_failure)?;
    let mut footer = [0u8; 25];
    input.read_exact(&mut footer).map_err(read_failure)?;
    let len = u64::from_le_bytes(footer[1..9].try_into().expect("constant field"));
    if footer[0] != 255 || len.checked_add(25) != Some(log_len) {
        return Err(LoadError::Corrupt);
    }
    Ok((
        codec,
        CapsuleSeal {
            start: log_start,
            len: log_len,
            hash: u64::from_le_bytes(footer[9..17].try_into().expect("constant field")),
            count: u64::from_le_bytes(footer[17..25].try_into().expect("constant field")),
        },
    ))
}

pub(super) fn publish(
    scan: &mut CaptionScan,
    provider: &dyn CaptionCapsuleCache,
    key: &CapsuleKey<'_>,
    cancel: &CaptionCancellation,
) {
    if !scan.fonts.is_empty()
        || !scan
            .evidence
            .as_ref()
            .is_some_and(|evidence| evidence.tx3g_style_source)
        || cancel.is_cancelled()
    {
        return;
    }
    let budget = CapsuleBudget {
        cancel,
        deadline: Instant::now() + PROBE_WAIT,
    };
    let Some(log) = scan.log.as_mut() else {
        return;
    };
    let log_len = log.bytes();
    let size = HEADER
        .checked_add(scan.codec.len())
        .and_then(|value| value.checked_add(log_len as usize));
    let Some(size) = size.filter(|&value| value <= MAX_ARTIFACT) else {
        return;
    };
    let mut blob = vec![0u8; size];
    blob[..8].copy_from_slice(MAGIC);
    blob[8..40].copy_from_slice(&key.source_digest);
    blob[40..72].copy_from_slice(&key.track_digest);
    blob[72..76].copy_from_slice(&(scan.codec.len() as u32).to_le_bytes());
    blob[76..84].copy_from_slice(&log_len.to_le_bytes());
    let log_start = HEADER + scan.codec.len();
    blob[HEADER..log_start].copy_from_slice(&scan.codec);
    if log
        .copy_sealed(&mut blob[log_start..], || budget.stopped())
        .is_err()
    {
        return;
    }
    let Some(mut checksum) = Checksum::new(ChecksumType::Sha256) else {
        return;
    };
    for chunk in blob[HEADER..].chunks(CHUNK) {
        if budget.stopped() {
            return;
        }
        checksum.update(chunk);
    }
    blob[84..HEADER].copy_from_slice(&checksum.digest());
    provider.publish(key, blob, budget);
}
