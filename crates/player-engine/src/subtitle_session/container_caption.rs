//! Complementary captions retain their own container authority, never native IDs/EOS.
use super::tx3g_samples::complementary;
use super::*;
use std::{cell::Cell, time::Instant};

const CONTAINER_CODEC: &str = "MP4 timed text (tx3g; container)";

fn portable(track: &complementary::Track) -> player_state::TrackKey {
    player_state::TrackKey {
        source_index: u32::MAX - track.ordinal,
        kind: player_state::TrackKind::Subtitle,
        codec: CONTAINER_CODEC.into(),
        language: track.language.clone(),
        title: track.title.clone(),
    }
}

fn physical_id(native: &str) -> Option<u32> {
    let (_, suffix) = native.rsplit_once('/')?;
    let id = suffix.parse::<u32>().ok()?;
    (id != 0 && suffix == format!("{id:03}")).then_some(id)
}

impl CaptionSource {
    pub(super) fn augment_container(
        &mut self,
        budget: &crate::session::TransitionBudget,
    ) -> Result<(), CaptionFailure> {
        let check = || budget.guard(budget.check().map_err(open_failure));
        let parsed = complementary::catalogue(&self.path, &check);
        check()?;
        let tracks = match parsed {
            Ok(tracks) => tracks,
            Err(error @ (CaptionFailure::Cancelled | CaptionFailure::Timeout)) => {
                return Err(error);
            }
            Err(error) => {
                self.container_discovery_failure = Some(error);
                return Ok(());
            }
        };
        self.merge_container_tracks(tracks, budget)
    }

    fn merge_container_tracks(
        &mut self,
        tracks: Vec<complementary::Track>,
        budget: &crate::session::TransitionBudget,
    ) -> Result<(), CaptionFailure> {
        let check = || budget.guard(budget.check().map_err(open_failure));
        check()?;
        if tracks.is_empty() {
            return Ok(());
        }
        // Unrecognized native identity cannot prove absence: never create a duplicate fallback.
        if self
            .streams
            .iter()
            .any(|s| physical_id(&s.native_id).is_none())
        {
            self.container_discovery_failure = Some(CaptionFailure::Unsupported(
                "ambiguous native MP4 caption identity",
            ));
            return Ok(());
        }
        for track in tracks {
            check()?;
            let mut matches = self
                .streams
                .iter()
                .filter(|s| physical_id(&s.native_id) == Some(track.id));
            let native = matches.next().map(|s| s.track_id.clone());
            if matches.next().is_some() {
                return Err(CaptionFailure::IdentityMismatch);
            }
            if let Some(id) = native {
                self.container_aliases.push((portable(&track), id));
                continue;
            }
            if self.caption_info.tracks.len() >= 128 {
                self.container_discovery_failure =
                    Some(CaptionFailure::ResourceLimit("merged caption inventory"));
                break;
            }
            let track_id = crate::session::TrackId(format!(
                "container-tx3g:{:016x}:{}",
                self.discovery.source_stamp, track.id
            ));
            let key = portable(&track);
            let descriptor = crate::session::TrackDescriptor {
                id: track_id.clone(),
                source_index: key.source_index,
                kind: crate::session::TrackKind::Subtitle,
                codec: key.codec,
                language: key.language,
                title: key.title,
                // The container's enabled flag is not an authenticated default selection.
                is_default: false,
            };
            validate_embedded_descriptor(&descriptor)?;
            self.caption_info.tracks.push(descriptor);
            self.streams.push(CaptionStream {
                track_id,
                native_id: String::new(),
                caps: String::new(),
                codec: CONTAINER_CODEC.into(),
                source_lease: self.lease_id,
                webvtt: None,
                container: Some(track),
            });
        }
        check()
    }

    /// Resolve portable subtitle aliases only inside this exact acquired source.
    /// Audio/native discovery resolution and its collection proof are unchanged.
    pub fn resolve_caption_track(
        &self,
        key: &player_state::TrackKey,
    ) -> Option<crate::session::TrackId> {
        if key.kind != player_state::TrackKind::Subtitle {
            return None;
        }
        crate::subtitle_layers::resolve_track(self.media_info(), key).or_else(|| {
            self.container_aliases
                .iter()
                .find(|(old, _)| old == key)
                .map(|(_, id)| id.clone())
        })
    }

    pub fn container_discovery_failure(&self) -> Option<&CaptionFailure> {
        self.container_discovery_failure.as_ref()
    }
}

impl CaptionScan {
    pub(super) fn scan_container(
        &mut self,
        cancel: &CaptionCancellation,
    ) -> Result<ContainerCaptionEvidence, CaptionFailure> {
        let track = self
            .identity
            .selected
            .container
            .clone()
            .ok_or(CaptionFailure::IdentityMismatch)?;
        let deadline = Cell::new(Instant::now() + super::scanner::STANDSTILL);
        let check = || {
            if cancel.is_cancelled() {
                Err(CaptionFailure::Cancelled)
            } else if Instant::now() >= deadline.get() {
                Err(CaptionFailure::Timeout)
            } else {
                Ok(())
            }
        };
        check()?;
        if self.source.lease_id != self.identity.source_lease
            || self.identity.selected.source_lease != self.source.lease_id
        {
            return Err(CaptionFailure::IdentityMismatch);
        }
        let codec = crate::timed_text::DEFAULT_ASS_HEADER;
        if codec.len() > self.codec_limit {
            return Err(CaptionFailure::ResourceLimit("aggregate codec budget"));
        }
        let log = self.log.as_mut().ok_or(CaptionFailure::CorruptLog)?;
        log.metadata(codec)?;
        self.codec = codec.to_vec();
        let mut ordinal = 0u64;
        let extracted =
            complementary::extract(&self.source.path, &track, cancel, &check, |packet| {
                check()?;
                deadline.set(Instant::now() + super::scanner::STANDSTILL);
                log.packet(ordinal, &packet)?;
                ordinal = ordinal
                    .checked_add(1)
                    .ok_or(CaptionFailure::ResourceLimit("packet ordinal"))?;
                Ok(())
            })?;
        if ordinal != extracted.visible_packets {
            return Err(CaptionFailure::InvalidData(
                "container caption packet count",
            ));
        }
        check()?;
        log.finish(ordinal)?;
        let disk_bytes = log.bytes();
        let validation = self.with_font_assets(|codec, assets| {
            SubtitleRenderer::from_codec_private(codec, assets)
                .map(drop)
                .map_err(native)
        });
        check()?;
        validation?;
        Ok(ContainerCaptionEvidence {
            scan_id: self.identity.scan_id,
            track_id: self.identity.selected.track_id.clone(),
            container_track_id: track.id,
            physical_samples: extracted.physical_samples,
            visible_packets: extracted.visible_packets,
            source_bytes: extracted.source_bytes,
            source_reads: extracted.source_reads,
            disk_bytes,
            complete: true,
        })
    }
}
