//! Leased, verified stream-copy audio on the existing playback session.
mod manifest;
pub(crate) mod origin;
use crate::session::{
    Discovery, FeasibilitySession, SessionError, SessionId, TransitionBudget, discover_observing,
};
pub use manifest::same_sound;
use player_cache::ReadLease;
use player_state::SourceIdentity;
use std::{
    io::{Read, Seek, SeekFrom},
    sync::{Arc, atomic::AtomicBool},
};

pub struct PreparedAudioPair {
    pub source: SourceIdentity,
    pub media: ReadLease,
    pub manifest: ReadLease,
}
pub const MAX_PREPARED_MANIFEST_BYTES: usize = 1024 * 1024;

pub(crate) struct PreparedRoute {
    pub(crate) pair: PreparedAudioPair,
    pub(crate) manifest: manifest::Manifest,
    pub(crate) discovery: Arc<Discovery>,
}

fn invalid(message: impl Into<String>) -> SessionError {
    SessionError::InvalidControl(message.into())
}

impl PreparedRoute {
    pub(crate) fn verify_detailed(
        mut pair: PreparedAudioPair,
        source: &Discovery,
        source_origin: u64,
        budget: &TransitionBudget,
    ) -> Result<Arc<Self>, PreparedAudioVerificationError> {
        budget.check()?;
        pair.source
            .check_fresh()
            .map_err(|_| invalid("Prepared audio source changed"))?;
        if pair.manifest.is_empty() || pair.manifest.len() > MAX_PREPARED_MANIFEST_BYTES as u64 {
            return Err((invalid("Prepared audio manifest exceeds its byte bound")).into());
        }
        pair.manifest
            .seek(SeekFrom::Start(0))
            .map_err(|_| invalid("Prepared manifest is unreadable"))?;
        let mut bytes = Vec::with_capacity(pair.manifest.len() as usize);
        let mut chunk = [0; 64 * 1024];
        loop {
            budget.check()?;
            let count = pair
                .manifest
                .read(&mut chunk)
                .map_err(|_| invalid("Prepared manifest read failed"))?;
            if count == 0 {
                break;
            }
            if bytes.len() + count > MAX_PREPARED_MANIFEST_BYTES {
                return Err((invalid("Prepared manifest exceeds its byte bound")).into());
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        let parsed = manifest::Manifest::parse(&bytes, &pair.source, source);

        budget.check()?;
        let manifest = parsed?;
        if manifest.source_origin != source_origin {
            return Err((invalid(
                "Prepared manifest differs from the actual original native media origin",
            ))
            .into());
        }
        if pair.media.len() != manifest.media_len || pair.media.is_empty() {
            return Err(PreparedAudioVerificationError::corrupt(
                PreparedArtifactCorruption::MediaIntegrity,
                "Prepared media length does not match its manifest",
            ));
        }
        pair.media
            .seek(SeekFrom::Start(0))
            .map_err(|_| invalid("Prepared media is unreadable"))?;
        let mut checksum = gstreamer::glib::Checksum::new(gstreamer::glib::ChecksumType::Sha256)
            .ok_or_else(|| invalid("SHA256 unavailable"))?;
        let mut read = 0u64;

        loop {
            budget.check()?;
            let count = pair
                .media
                .read(&mut chunk)
                .map_err(|_| invalid("Prepared media read failed"))?;
            budget.check()?;
            if count == 0 {
                budget.check()?;
                break;
            }
            read = read
                .checked_add(count as u64)
                .ok_or_else(|| invalid("Prepared media length overflow"))?;
            if read > manifest.media_len {
                return Err(PreparedAudioVerificationError::corrupt(
                    PreparedArtifactCorruption::MediaIntegrity,
                    "Prepared media exceeded its declared length",
                ));
            }

            checksum.update(&chunk[..count]);
        }
        if read != manifest.media_len
            || checksum.string().as_deref() != Some(manifest.media_sha256.as_str())
        {
            return Err(PreparedAudioVerificationError::corrupt(
                PreparedArtifactCorruption::MediaIntegrity,
                "Prepared media checksum mismatch",
            ));
        }
        budget.check()?;
        let mut actual_origin = None;
        let discovery = Arc::new(discover_observing(
            pair.media.path(),
            budget,
            |pipeline, _| {
                actual_origin = origin::native_origin(pipeline, "urisourcebin");
            },
        )?);
        if actual_origin != Some(manifest.prepared_origin)
            || discovery.native_origin != Some(manifest.prepared_origin)
        {
            return Err((invalid(
                "Prepared manifest differs from the actual artifact native media origin",
            ))
            .into());
        }
        manifest.validate_prepared(&discovery)?;
        pair.source
            .check_fresh()
            .map_err(|_| invalid("Prepared source changed during validation"))?;
        budget.check()?;
        Ok(Arc::new(Self {
            pair,
            manifest,
            discovery,
        }))
    }

    pub(crate) fn raw_id(&self, id: &crate::session::TrackId) -> Result<String, SessionError> {
        let ordinal = self
            .manifest
            .tracks
            .iter()
            .find(|track| &track.id == id)
            .ok_or_else(|| invalid("Prepared source track missing"))?
            .ordinal;
        let track = self
            .discovery
            .info
            .tracks
            .iter()
            .filter(|track| track.kind == crate::session::TrackKind::Audio)
            .nth(ordinal)
            .ok_or_else(|| invalid("Prepared audio ordinal missing"))?;
        self.discovery
            .ids
            .iter()
            .find(|(public, _)| public == &track.id)
            .map(|(_, raw)| raw.clone())
            .ok_or_else(|| invalid("Prepared native track missing"))
    }
}
impl FeasibilitySession {
    pub fn activate_prepared_audio(
        &mut self,
        session: SessionId,
        input: PreparedAudioPair,
        cancelled: Arc<AtomicBool>,
    ) -> Result<(), SessionError> {
        self.activate_prepared_pair(session, input, cancelled)
    }
}

mod verification;
pub use verification::*;
