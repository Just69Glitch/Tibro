use super::invalid;
use crate::session::{Discovery, SessionError, TrackId, TrackKind};
use player_state::SourceIdentity;
use serde_json::Value;
use std::collections::HashSet;

pub(crate) struct Track {
    pub(crate) id: TrackId,
    pub(crate) ordinal: usize,
    codec: String,
}
pub(crate) struct Manifest {
    pub(crate) media_len: u64,
    pub(crate) media_sha256: String,
    pub(crate) source_origin: u64,
    pub(crate) prepared_origin: u64,
    pub(crate) source_minus_prepared: i128,
    pub(crate) tracks: Vec<Track>,
}
fn fields(value: &Value, names: &[&str]) -> Result<(), SessionError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("Prepared manifest expected an object"))?;
    if object.len() != names.len() || names.iter().any(|name| !object.contains_key(*name)) {
        return Err(invalid(
            "Prepared manifest object fields do not match schema1",
        ));
    }
    Ok(())
}
fn number(value: &Value, name: &str) -> Result<u64, SessionError> {
    value
        .get(name)
        .and_then(Value::as_u64)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(|| invalid(format!("Invalid prepared manifest {name}")))
}
/// The first time of a track, below zero if the film starts inside its first packet.
fn first_time(value: &Value, name: &str) -> Result<i64, SessionError> {
    (value.get(name).and_then(Value::as_i64))
        .ok_or_else(|| invalid(format!("Invalid prepared manifest {name}")))
}
fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str, SessionError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| text.len() <= 4096 && !text.contains('\0'))
        .ok_or_else(|| invalid(format!("Invalid prepared manifest {name}")))
}
fn digest(value: &Value, name: &str) -> Result<String, SessionError> {
    let text = text(value, name)?;
    if text.len() != 64
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("Prepared digest must be lowercase SHA256"));
    }
    Ok(text.to_owned())
}
/// The copy sounds like the original. Opus from MP4 comes without the header that
/// Matroska adds; that one must not ask for a cut or another volume.
pub fn same_sound(source: &gstreamer::Caps, copy: &gstreamer::Caps) -> bool {
    if source == copy {
        return true;
    }
    let (Some(from), Some(to)) = (source.structure(0), copy.structure(0)) else {
        return false;
    };
    let plain = |headers: gstreamer::Array| {
        let head = headers.first()?.get::<gstreamer::Buffer>().ok()?;
        let head = head.map_readable().ok()?;
        // OpusHead: samples to skip at 10, gain at 16, two bytes each.
        Some(
            head.starts_with(b"OpusHead")
                && head.get(10..12)? == [0; 2]
                && head.get(16..18)? == [0; 2],
        )
    };
    let mut bare = to.to_owned();
    bare.remove_field("streamheader");
    from.name() == "audio/x-opus"
        && source.size() == 1
        && copy.size() == 1
        && !from.has_field("streamheader")
        && *from == *bare
        && to.get("streamheader").ok().and_then(plain) == Some(true)
}
fn segment(value: &Value, packet_first: u64) -> Result<(u64, i64, String), SessionError> {
    fields(
        value,
        &[
            "raw_first_ns",
            "stream_first_ns",
            "running_first_ns",
            "start_ns",
            "time_ns",
            "base_ns",
            "offset_ns",
            "caps",
        ],
    )?;
    let raw = number(value, "raw_first_ns")?;
    let stream = first_time(value, "stream_first_ns")?;
    let start = number(value, "start_ns")?;
    let time = number(value, "time_ns")?;
    let base = number(value, "base_ns")?;
    let offset = number(value, "offset_ns")?;
    let running = first_time(value, "running_first_ns")?;
    // `number` keeps each of them within i64.
    let relative = raw as i64 - start as i64;
    if raw != packet_first
        || relative.checked_add(time as i64) != Some(stream)
        || relative
            .checked_sub(offset as i64)
            .and_then(|n| n.checked_add(base as i64))
            != Some(running)
    {
        return Err(invalid("Prepared segment proof is inconsistent"));
    }
    let origin = (raw as i64)
        .checked_sub(stream)
        .and_then(|origin| u64::try_from(origin).ok())
        .ok_or_else(|| invalid("Prepared segment origin is unsupported"))?;
    Ok((origin, stream, text(value, "caps")?.to_owned()))
}
impl Manifest {
    pub(crate) fn parse(
        bytes: &[u8],
        source: &SourceIdentity,
        discovery: &Discovery,
    ) -> Result<Self, super::PreparedAudioVerificationError> {
        let value = player_state::parse_bounded_json(bytes).map_err(|error| {
            let definite_syntax = matches!(error, player_state::Error::Corrupt(_))
                && (std::str::from_utf8(bytes).is_err()
                    || serde_json::from_slice::<Value>(bytes).is_err_and(|error| error.is_eof()));
            if definite_syntax {
                super::PreparedAudioVerificationError::corrupt(
                    super::PreparedArtifactCorruption::ManifestSyntax,
                    "Prepared manifest is not strict bounded JSON",
                )
            } else {
                invalid("Prepared manifest is not strict bounded JSON").into()
            }
        })?;
        fields(
            &value,
            &[
                "schema_version",
                "source",
                "media_len",
                "media_sha256",
                "source_minus_prepared_ns",
                "tracks",
            ],
        )?;
        if number(&value, "schema_version")? != 1 {
            return Err((invalid("Unsupported prepared manifest schema")).into());
        }
        let original = &value["source"];
        fields(original, &["canonical_path", "byte_len", "modified_ns"])?;
        let modified = text(original, "modified_ns")?
            .parse::<u128>()
            .map_err(|_| invalid("Invalid prepared source timestamp"))?;
        if text(original, "canonical_path")? != source.canonical_path
            || number(original, "byte_len")? != source.byte_len
            || modified != source.modified_ns
        {
            return Err((invalid("Prepared manifest source does not match active source")).into());
        }
        let rows = value["tracks"]
            .as_array()
            .filter(|rows| !rows.is_empty() && rows.len() <= 128)
            .ok_or_else(|| invalid("Prepared track manifest exceeds its bound"))?;
        let originals: Vec<_> = discovery
            .info
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Audio)
            .collect();
        if rows.len() != originals.len() {
            return Err(
                (invalid("Prepared manifest does not cover every source audio track")).into(),
            );
        }
        let declared = text(&value, "source_minus_prepared_ns")?
            .parse::<i128>()
            .map_err(|_| invalid("Invalid prepared media-time transform"))?;
        let mut ids = HashSet::new();
        let mut ordinals = HashSet::new();
        let mut tracks = Vec::with_capacity(rows.len());
        let mut common = None;
        for row in rows {
            fields(
                row,
                &[
                    "track_id",
                    "source_index",
                    "artifact_ordinal",
                    "source_codec",
                    "source_packets",
                    "prepared_packets",
                    "source_segment",
                    "prepared_segment",
                ],
            )?;
            let id = TrackId(text(row, "track_id")?.to_owned());
            let original = originals
                .iter()
                .find(|track| {
                    track.id == id
                        && u64::from(track.source_index)
                            == number(row, "source_index").unwrap_or(u64::MAX)
                })
                .ok_or_else(|| invalid("Prepared source-track mapping differs from discovery"))?;
            let ordinal = usize::try_from(number(row, "artifact_ordinal")?)
                .map_err(|_| invalid("Prepared ordinal overflow"))?;
            if ordinal >= rows.len()
                || !ids.insert(id.clone())
                || !ordinals.insert(ordinal)
                || text(row, "source_codec")? != original.codec
            {
                return Err(
                    (invalid("Prepared audio track mapping is invalid or duplicated")).into(),
                );
            }
            let packets = &row["source_packets"];
            let prepared = &row["prepared_packets"];
            for object in [packets, prepared] {
                fields(
                    object,
                    &[
                        "packets",
                        "packet_sequence_sha256",
                        "raw_first_pts_ns",
                        "raw_last_pts_ns",
                    ],
                )?;
            }
            if number(packets, "packets")? == 0 || packets != prepared {
                return Err(
                    (invalid("Prepared stream-copy packet proof differs from source")).into(),
                );
            }
            digest(packets, "packet_sequence_sha256")?;
            let first = number(packets, "raw_first_pts_ns")?;
            if number(packets, "raw_last_pts_ns")? < first {
                return Err((invalid("Prepared packet time range is invalid")).into());
            }
            let (origin, stream, caps) = segment(&row["source_segment"], first)?;
            let (prepared_origin, prepared_stream, prepared_caps) =
                segment(&row["prepared_segment"], first)?;
            let source_caps: gstreamer::Caps = caps
                .parse()
                .map_err(|_| invalid("Invalid prepared source caps"))?;
            let target_caps: gstreamer::Caps = prepared_caps
                .parse()
                .map_err(|_| invalid("Invalid prepared artifact caps"))?;
            if !same_sound(&source_caps, &target_caps) || !source_caps.is_fixed() {
                return Err((invalid("Prepared codec caps differ from source")).into());
            }
            let delta = i128::from(stream) - i128::from(prepared_stream);
            if delta != declared
                || i128::from(prepared_origin) - i128::from(origin) != delta
                || common.is_some_and(|prior| prior != (origin, delta))
            {
                return Err((invalid(
                    "Prepared tracks do not share the proved common media origin",
                ))
                .into());
            }
            common = Some((origin, delta));
            tracks.push(Track {
                id,
                ordinal,
                codec: original.codec.clone(),
            });
        }
        let (source_origin, source_minus_prepared) =
            common.ok_or_else(|| invalid("Prepared source has no audio"))?;
        Ok(Self {
            media_len: number(&value, "media_len")?,
            media_sha256: digest(&value, "media_sha256")?,
            source_origin,
            prepared_origin: u64::try_from(i128::from(source_origin) + source_minus_prepared)
                .map_err(|_| invalid("Prepared origin overflow"))?,
            source_minus_prepared,
            tracks,
        })
    }
    pub(crate) fn validate_prepared(&self, discovery: &Discovery) -> Result<(), SessionError> {
        let tracks: Vec<_> = discovery
            .info
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Audio)
            .collect();
        if tracks.len() != self.tracks.len()
            || discovery
                .info
                .tracks
                .iter()
                .any(|track| track.kind != TrackKind::Audio)
        {
            return Err(invalid(
                "Prepared container must contain exactly the mapped audio tracks",
            ));
        }
        for mapped in &self.tracks {
            if tracks[mapped.ordinal].codec != mapped.codec {
                return Err(invalid(
                    "Prepared discovered codec differs from source mapping",
                ));
            }
        }
        Ok(())
    }
}
