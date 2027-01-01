//! Source-linked normalized font artifacts on the existing Client cache.
use gstreamer::glib::{Checksum, ChecksumType};
use player_cache::{CacheKey, Category, OperationKey, ReadLease};
use player_core::jobs::{Correlation, FailureClass, MAX_STEP_WRITE_BYTES, Priority, Reservation};
use player_engine::subtitle_session::font_cache::{
    CachedSfnt, EmbeddedFontCache, FontCacheBudget, FontCacheLink,
};
use player_jobs::{JobContext, JobFailure, JobRequest, Producer, ProducerFactory, StepOutcome};
use player_thumbnails::client::{AssetClient, AssetCompletion, AssetTicket};
use std::{
    io::{ErrorKind, Read},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

const MAGIC: &[u8; 8] = b"CHFW2S01";
const HEADER_BYTES: usize = 88;
const FONT_LIMIT: usize = 16 * 1024 * 1024;
static NEXT_PUBLICATION: AtomicU64 = AtomicU64::new(1);

pub(in crate::app) struct SharedFontCache(pub AssetClient);

impl EmbeddedFontCache for SharedFontCache {
    fn lookup(&self, link: &FontCacheLink<'_>, budget: FontCacheBudget<'_>) -> Option<CachedSfnt> {
        let key = key(link)?;
        let ticket = self.0.lookup(key).ok()?;
        let AssetCompletion::Read {
            mut lease, receipt, ..
        } = take_asset(ticket, || budget.stopped())?
        else {
            return None;
        };
        let candidate = read_font(&mut lease, link, budget);
        drop(lease);
        match candidate {
            Ok(font) => Some(font),
            Err(ReadFailure::Corrupt) => {
                if !budget.stopped()
                    && let Ok(ticket) = self.0.retire(receipt)
                {
                    let _ = take_asset(ticket, || budget.stopped());
                }
                None
            }
            Err(ReadFailure::Unavailable) => None,
        }
    }

    fn publish(&self, link: &FontCacheLink<'_>, sfnt: &[u8], budget: FontCacheBudget<'_>) {
        let Some(key) = key(link) else {
            return;
        };
        let Some(bytes) = encode_font(link, sfnt, budget) else {
            return;
        };
        let Ok(request_generation) =
            NEXT_PUBLICATION.try_update(Ordering::Relaxed, Ordering::Relaxed, |sequence| {
                sequence.checked_add(1)
            })
        else {
            return;
        };
        if budget.stopped() {
            return;
        }
        let size = bytes.len() as u64;
        let request = JobRequest {
            key,
            priority: Priority::P1ActiveVideo,
            correlation: Correlation {
                consumer: 2,
                request_generation,
            },
            reservation: Reservation {
                working_bytes: size,
                temporary_bytes: size,
                result_bytes: 1024,
            },
            attempts: 1,
        };
        if let Ok(ticket) = self.0.publish(request, artifact_writer(bytes)) {
            let _ = take_asset(ticket, || budget.stopped());
        }
    }
}

pub(super) fn take_asset(
    mut ticket: AssetTicket,
    stopped: impl Fn() -> bool,
) -> Option<AssetCompletion> {
    while !stopped() {
        if let Some(result) = ticket.try_take() {
            return Some(result);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn key(link: &FontCacheLink<'_>) -> Option<CacheKey> {
    let operation = OperationKey::new("font-woff2-sfnt", 1, &original_binding(link)).ok()?;
    CacheKey::new(link.source.clone(), Category::Font, operation).ok()
}

fn original_binding(link: &FontCacheLink<'_>) -> [u8; 40] {
    let mut binding = [0; 40];
    binding[..8].copy_from_slice(&(link.encoded_bytes as u64).to_le_bytes());
    binding[8..].copy_from_slice(&link.encoded_sha256);
    binding
}

enum ReadFailure {
    Corrupt,
    Unavailable,
}

fn read_font(
    lease: &mut ReadLease,
    link: &FontCacheLink<'_>,
    budget: FontCacheBudget<'_>,
) -> Result<CachedSfnt, ReadFailure> {
    if budget.stopped() {
        return Err(ReadFailure::Unavailable);
    }
    if !(HEADER_BYTES as u64..=(HEADER_BYTES + FONT_LIMIT) as u64).contains(&lease.len()) {
        return Err(ReadFailure::Corrupt);
    }
    let mut head = [0; HEADER_BYTES];
    lease.read_exact(&mut head).map_err(read_error)?;
    if &head[..8] != MAGIC || head[8..48] != original_binding(link) {
        return Err(ReadFailure::Corrupt);
    }
    let size = u64::from_le_bytes(head[48..56].try_into().expect("fixed header"));
    if size == 0 || size.checked_add(HEADER_BYTES as u64) != Some(lease.len()) {
        return Err(ReadFailure::Corrupt);
    }
    let size = size as usize; // Checked against the bounded artifact extent above.
    if size > budget.available_bytes.saturating_sub(link.encoded_bytes) || budget.stopped() {
        return Err(ReadFailure::Unavailable);
    }
    let mut sfnt = vec![0; size];
    let mut checksum = Checksum::new(ChecksumType::Sha256).ok_or(ReadFailure::Unavailable)?;
    for chunk in sfnt.chunks_mut(MAX_STEP_WRITE_BYTES) {
        if budget.stopped() {
            return Err(ReadFailure::Unavailable);
        }
        lease.read_exact(chunk).map_err(read_error)?;
        checksum.update(chunk);
    }
    if checksum.digest() != head[56..88] {
        return Err(ReadFailure::Corrupt);
    }
    if budget.stopped() {
        return Err(ReadFailure::Unavailable);
    }
    CachedSfnt::validate(link, sfnt).map_err(|_| ReadFailure::Corrupt)
}

fn read_error(error: std::io::Error) -> ReadFailure {
    if error.kind() == ErrorKind::UnexpectedEof {
        ReadFailure::Corrupt
    } else {
        ReadFailure::Unavailable
    }
}

fn encode_font(
    link: &FontCacheLink<'_>,
    sfnt: &[u8],
    budget: FontCacheBudget<'_>,
) -> Option<Vec<u8>> {
    let bytes = HEADER_BYTES.checked_add(sfnt.len())?;
    let peak = link
        .encoded_bytes
        .checked_add(sfnt.len())?
        .checked_add(bytes)?;
    if peak > budget.available_bytes || budget.stopped() {
        return None;
    }
    let mut checksum = Checksum::new(ChecksumType::Sha256)?;
    for chunk in sfnt.chunks(MAX_STEP_WRITE_BYTES) {
        if budget.stopped() {
            return None;
        }
        checksum.update(chunk);
    }
    let mut body = Vec::with_capacity(bytes);
    body.extend_from_slice(MAGIC);
    body.extend_from_slice(&original_binding(link));
    body.extend_from_slice(&(sfnt.len() as u64).to_le_bytes());
    body.extend_from_slice(&checksum.digest());
    body.extend_from_slice(sfnt);
    Some(body)
}

pub(super) fn artifact_writer(bytes: Vec<u8>) -> Box<dyn ProducerFactory> {
    Box::new(ArtifactFactory(Some(bytes)))
}

struct ArtifactFactory(Option<Vec<u8>>);
impl ProducerFactory for ArtifactFactory {
    fn create(&mut self, _attempt: u8) -> Result<Box<dyn Producer>, JobFailure> {
        let body = self.0.take().ok_or(JobFailure {
            class: FailureClass::Permanent,
            message: "artifact already produced".into(),
        })?;
        Ok(Box::new(ArtifactWriter { body, offset: 0 }))
    }
}

struct ArtifactWriter {
    body: Vec<u8>,
    offset: usize,
}
impl Producer for ArtifactWriter {
    fn step(&mut self, context: &mut JobContext<'_>) -> StepOutcome {
        let end = self.body.len().min(self.offset + MAX_STEP_WRITE_BYTES);
        if let Err(error) = context.write(&self.body[self.offset..end]) {
            return StepOutcome::Fail(error);
        }
        self.offset = end;
        if self.offset == self.body.len() {
            StepOutcome::Complete
        } else {
            StepOutcome::Yield
        }
    }
}
