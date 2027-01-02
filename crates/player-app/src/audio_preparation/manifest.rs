//! Generate a proof from the leased artifact and the protected original on the cache owner.
use super::*;
use player_cache::ReadLease;
use serde_json::{Value, json};
use std::io::{Read, Seek};
pub(super) mod avc_discard;
mod packets;
mod scan;

pub(crate) fn manifest_key(source: &SourceIdentity) -> Result<CacheKey, JobFailure> {
    CacheKey::new(
        source.clone(),
        Category::Preparation,
        OperationKey::new("audio-copy-manifest", 4, &[]).expect("fixed key"),
    )
    .map_err(|_| failure("invalid preparation manifest key"))
}
pub(crate) fn manifest_job(
    spec: PreparationSpec,
    media: ReadLease,
    priority: Priority,
    correlation: Correlation,
) -> Result<(JobRequest, Box<dyn ProducerFactory>), JobFailure> {
    let (request, factory) = make_job(spec, media, priority, correlation)?;
    Ok((request, Box::new(factory)))
}

// One job owns this observation. No registry, shared reader lifetime or
// blocking on a GStreamer thread is needed for the cancellation test.

fn make_job(
    spec: PreparationSpec,
    media: ReadLease,
    priority: Priority,
    correlation: Correlation,
) -> Result<(JobRequest, Factory), JobFailure> {
    valid_spec(&spec)?;
    if media.is_empty() || media.len() > i64::MAX as u64 || spec.source.byte_len > i64::MAX as u64 {
        return Err(failure("invalid length for prepared audio manifest"));
    }

    let request = JobRequest {
        key: manifest_key(&spec.source)?,
        priority,
        correlation,
        reservation: Reservation {
            working_bytes: WORKING,
            temporary_bytes: MIB,
            result_bytes: 1024,
        },
        attempts: 1,
    };
    Ok((
        request,
        Factory {
            spec,
            media: Some(media),
        },
    ))
}
struct Factory {
    spec: PreparationSpec,
    media: Option<ReadLease>,
}
impl ProducerFactory for Factory {
    fn create(&mut self, _: u8) -> Result<Box<dyn Producer>, JobFailure> {
        Ok(Box::new(Build {
            spec: self.spec.clone(),
            media: self
                .media
                .take()
                .ok_or_else(|| failure("prepared media lease already used"))?,
            guard: None,
            header: None,
            phase: Phase::Start,
            media_sha: None,
        }))
    }
}
enum Phase {
    Start,
    Hash(gst::glib::Checksum, u64),
    Source(scan::Scan),
    Prepared(scan::Scan, Vec<packets::TrackProof>),
    Write(Vec<u8>, usize),
    End,
}
struct Build {
    // Cancellation can drop the whole producer between steps. Rust drops
    // fields in declaration order, so stop and release the native reader
    // before releasing either the prepared lease or the original file guard.
    phase: Phase,
    spec: PreparationSpec,
    media: ReadLease,
    guard: Option<File>,
    header: Option<(matroska_header::Timing, Vec<u8>)>,
    media_sha: Option<String>,
}
impl Build {
    fn step_inner(&mut self, ctx: &mut JobContext<'_>) -> Result<StepOutcome, JobFailure> {
        ctx.checkpoint()?;
        let mut next = StepOutcome::Yield;
        self.phase = match std::mem::replace(&mut self.phase, Phase::End) {
            Phase::Start => {
                let mut guard = source_guard(&self.spec.source)?;
                self.header = matroska_header::Timing::read(&mut guard, &self.spec.tracks, || {
                    ctx.checkpoint()
                })?
                .map(|timing| (timing, Vec::new()));
                self.guard = Some(guard);
                self.media
                    .rewind()
                    .map_err(|_| failure("could not rewind prepared audio lease"))?;
                Phase::Hash(packets::sha(), 0)
            }
            Phase::Hash(mut hash, n) => {
                let mut b = [0u8; MAX_STEP_WRITE_BYTES];
                let got = self
                    .media
                    .read(&mut b)
                    .map_err(|_| failure("could not hash prepared audio lease"))?;
                if got == 0 {
                    if n != self.media.len() {
                        return Err(failure("prepared audio length changed"));
                    }
                    if self.header.is_some() {
                        return Err(failure("incomplete delayed AAC header in prepared lease"));
                    }
                    self.media_sha = hash.string();
                    Phase::Source(scan::Scan::start(
                        &self.spec,
                        Path::new(&self.spec.source.canonical_path),
                        true,
                        ctx,
                    )?)
                } else {
                    if let Some((timing, prefix)) = self.header.as_mut() {
                        let room = (MIB as usize).saturating_sub(prefix.len());
                        if room == 0 {
                            return Err(budget("prepared AAC verification prefix exceeds one MiB"));
                        }
                        let count = got.min(room);
                        prefix
                            .try_reserve_exact(count)
                            .map_err(|_| budget("AAC proof header reservation failed"))?;
                        prefix.extend_from_slice(&b[..count]);
                        if timing.verify(prefix)? {
                            self.header = None;
                        }
                    }
                    hash.update(&b[..got]);
                    let total = n
                        .checked_add(got as u64)
                        .filter(|v| *v <= self.media.len())
                        .ok_or_else(|| failure("prepared audio grew during hash"))?;
                    Phase::Hash(hash, total)
                }
            }
            Phase::Source(mut scan) => match scan.step(&self.spec, ctx)? {
                scan::Progress::Changed => Phase::Source(scan.replay_ordinary(&self.spec, ctx)?),
                scan::Progress::Read => Phase::Source(scan),
                scan::Progress::Wait => {
                    next = StepOutcome::Wait(Duration::from_millis(2));
                    Phase::Source(scan)
                }
                scan::Progress::Done(original) => {
                    drop(scan);
                    ctx.checkpoint()?;
                    Phase::Prepared(
                        scan::Scan::start(&self.spec, self.media.path(), false, ctx)?,
                        original,
                    )
                }
            },
            Phase::Prepared(mut scan, original) => match scan.step(&self.spec, ctx)? {
                scan::Progress::Changed => {
                    return Err(failure("unexpected prepared audio route change"));
                }
                scan::Progress::Read => Phase::Prepared(scan, original),
                scan::Progress::Wait => {
                    next = StepOutcome::Wait(Duration::from_millis(2));
                    Phase::Prepared(scan, original)
                }
                scan::Progress::Done(artifact) => {
                    drop(scan);
                    let bytes = self.encode(original, artifact, ctx)?;
                    Phase::Write(bytes, 0)
                }
            },
            Phase::Write(bytes, offset) => {
                let end = (offset + MAX_STEP_WRITE_BYTES).min(bytes.len());
                ctx.write(&bytes[offset..end])?;
                if end == bytes.len() {
                    fresh(&self.spec.source)?;
                    ctx.checkpoint()?;
                    next = StepOutcome::Complete;
                    Phase::End
                } else {
                    Phase::Write(bytes, end)
                }
            }
            Phase::End => return Err(failure("prepared audio proof already completed")),
        };

        Ok(next)
    }
    fn encode(
        &self,
        src: Vec<packets::TrackProof>,
        artifact: Vec<packets::TrackProof>,
        ctx: &JobContext<'_>,
    ) -> Result<Vec<u8>, JobFailure> {
        if src.len() != self.spec.tracks.len() || artifact.len() != src.len() {
            return Err(failure("missing stream proof"));
        }
        let mut rows = Vec::with_capacity(src.len());
        let mut common = None;
        for (ordinal, ((a, b), track)) in src
            .into_iter()
            .zip(artifact)
            .zip(&self.spec.tracks)
            .enumerate()
        {
            ctx.checkpoint()?;
            if a.packets != b.packets
                || a.time_hash != b.time_hash
                || !player_engine::prepared_audio::same_sound(&a.caps, &b.caps)
            {
                return Err(failure(
                    "prepared codec, packet sequence or raw timestamps differ from original",
                ));
            }
            let delta = i128::from(a.stream_first) - i128::from(b.stream_first);
            if delta != i128::from(b.origin) - i128::from(a.origin)
                || common.is_some_and(|c| c != (a.origin, delta))
            {
                return Err(failure(
                    "prepared tracks do not share one verified original media time",
                ));
            }
            common = Some((a.origin, delta));
            rows.push(json!({"track_id":track.id.0,"source_index":track.source_index,"artifact_ordinal":ordinal,"source_codec":track.codec,
                "source_packets":a.packets,"prepared_packets":b.packets,"source_segment":a.segment,"prepared_segment":b.segment}));
        }
        let (_, delta) = common.ok_or_else(|| failure("empty prepared audio proof"))?;
        let source = &self.spec.source;
        let bytes=serde_json::to_vec(&json!({"schema_version":1,"source":{"canonical_path":source.canonical_path,"byte_len":source.byte_len,
            "modified_ns":source.modified_ns.to_string()},"media_len":self.media.len(),"media_sha256":self.media_sha.as_ref().ok_or_else(||failure("missing prepared media digest"))?,
            "source_minus_prepared_ns":delta.to_string(),"tracks":rows})).map_err(|_|failure("could not encode prepared audio proof"))?;
        if bytes.len() > MIB as usize {
            return Err(budget("prepared audio manifest exceeds one MiB"));
        }
        Ok(bytes)
    }
}
impl Producer for Build {
    fn step(&mut self, ctx: &mut JobContext<'_>) -> StepOutcome {
        match self.step_inner(ctx) {
            Ok(out) => out,
            Err(e) => StepOutcome::Fail(e),
        }
    }
}
