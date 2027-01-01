use super::*;
#[derive(Debug)]
pub(super) struct Track {
    number: u64,
    uid: u64,
    private: Vec<u8>,
    rate: f64,
    channels: u64,
    delay: Option<u64>,
    preroll: Option<u64>,
}
fn frequency(bytes: &[u8]) -> Result<f64, JobFailure> {
    let rate = match bytes.len() {
        4 => f64::from(f32::from_be_bytes(bytes.try_into().unwrap())),
        8 => f64::from_be_bytes(bytes.try_into().unwrap()),
        _ => return Err(invalid()),
    };
    if !rate.is_finite() || rate <= 0.0 {
        return Err(invalid());
    }
    Ok(rate)
}
impl Track {
    fn parse(data: &[u8], row: &[Element], out: bool) -> Result<Self, JobFailure> {
        if row.iter().any(|r| {
            !matches!(
                r.id,
                0xd7 | 0x73c5
                    | 0x83
                    | 0x86
                    | 0x63a2
                    | 0x56aa
                    | 0x56bb
                    | 0xe1
                    | 0x9c
                    | 0x88
                    | 0xb9
                    | 0x55aa
                    | 0x22b59c
                    | 0x22b59d
                    | 0x536e
                    | 0x55ee
                    | 0xec
                    | 0x23e383
                    | 0x55ab..=0x55af
            ) && (out || r.id != 0xbf)
        }) {
            return Err(failure(
                "unsupported timing, encoding or metadata in delayed AAC track",
            ));
        }
        let id = value(data, row, 0x86)?.ok_or_else(invalid)?;
        if !matches!(id, b"A_AAC" | b"A_AAC\0") {
            return Err(failure(
                "unsupported mixed audio codecs in delayed AAC preparation",
            ));
        }
        let private = value(data, row, 0x63a2)?
            .filter(|v| (2..=4096).contains(&v.len()))
            .ok_or_else(invalid)?
            .to_vec();
        let audio = fields(data, field(row, 0xe1)?.ok_or_else(invalid)?)?;
        if audio
            .iter()
            .any(|v| !matches!(v.id, 0xb5 | 0x9f | 0x6264 | 0xec) && (out || v.id != 0xbf))
        {
            return Err(invalid());
        }
        let rate = frequency(value(data, &audio, 0xb5)?.ok_or_else(invalid)?)?;
        let channels = integer(data, &audio, 0x9f)?.unwrap_or(1);
        let number = integer(data, row, 0xd7)?
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        let uid = integer(data, row, 0x73c5)?
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        let delay = integer(data, row, 0x56aa)?;
        let preroll = integer(data, row, 0x56bb)?;
        if channels == 0
            || channels > i32::MAX as u64
            || delay
                .into_iter()
                .chain(preroll)
                .any(|n| n > i64::MAX as u64)
        {
            return Err(invalid());
        }
        Ok(Self {
            number,
            uid,
            private,
            rate,
            channels,
            delay,
            preroll,
        })
    }
    pub(super) fn check_caps(&self, caps: &gst::CapsRef) -> bool {
        if !caps.is_fixed() {
            return false;
        }
        let Some(s) = caps.structure(0) else {
            return false;
        };
        s.name() == "audio/mpeg"
            && matches!(s.get::<i32>("mpegversion"), Ok(2 | 4))
            && s.get::<&str>("stream-format").ok() == Some("raw")
            && s.get::<i32>("channels")
                .ok()
                .is_some_and(|n| n > 0 && n as u64 == self.channels)
            && s.get::<i32>("rate")
                .ok()
                .is_some_and(|n| f64::from(n) == self.rate)
            && s.get::<gst::Buffer>("codec_data").ok().is_some_and(|b| {
                b.size() == self.private.len()
                    && b.map_readable()
                        .is_ok_and(|m| m.as_slice() == self.private.as_slice())
            })
    }
}
pub(super) fn source(
    data: &[u8],
    table: &Element,
    expected: &[TrackDescriptor],
) -> Result<Option<Vec<Track>>, JobFailure> {
    let mut audio = Vec::new();
    let mut relevant = false;
    for entry in fields(data, table)?.iter().filter(|e| e.id == TRACK) {
        let row = fields(data, entry)?;
        if integer(data, &row, 0x83)? != Some(2) {
            continue;
        }
        let codec = value(data, &row, 0x86)?;
        let delayed =
            integer(data, &row, 0x56aa)?.is_some() || integer(data, &row, 0x56bb)?.is_some();
        relevant |= matches!(codec, Some(b"A_AAC" | b"A_AAC\0")) && delayed;
        audio.push(row);
    }
    if !relevant {
        return Ok(None);
    }
    if audio.len() != expected.len() || audio.is_empty() || audio.len() > 32 {
        return Err(invalid());
    }
    let mut parsed = Vec::new();
    for row in audio {
        let track = Track::parse(data, &row, false)?;
        if parsed
            .iter()
            .any(|t: &Track| t.number == track.number || t.uid == track.uid)
        {
            return Err(invalid());
        }
        parsed.push(track);
    }
    let mut ordered = Vec::with_capacity(expected.len());
    for desc in expected {
        let raw = raw_id(desc).ok_or_else(invalid)?;
        // Pinned matroskademux constructs the suffix from the actual TrackNumber
        // and TrackUID. Discovery has already bound this complete native ID.
        let suffix = raw.rsplit_once('/').ok_or_else(invalid)?.1;
        let n = parsed
            .iter()
            .position(|t| format!("{:03}:{:03}", t.number, t.uid) == suffix)
            .ok_or_else(|| failure("AAC source TrackNumber/UID differs from native discovery"))?;
        ordered.push(parsed.remove(n));
    }
    Ok(Some(ordered))
}
fn encoded_uint(id: [u8; 2], v: u64) -> Vec<u8> {
    let bytes = v.to_be_bytes();
    let width = ((64 - v.leading_zeros()).div_ceil(8) as usize).max(1);
    let mut out = id.to_vec();
    out.push(0x80 | width as u8);
    out.extend_from_slice(&bytes[8 - width..]);
    out
}
fn resized(el: &Element, extra: usize) -> Result<Vec<u8>, JobFailure> {
    let width = el.size_field.len();
    let marker = 1u64 << (7 * width);
    let sz = el
        .size
        .ok_or_else(invalid)?
        .checked_add(extra)
        .ok_or_else(invalid)? as u64;
    if sz >= marker - 1 {
        return Err(invalid());
    }
    Ok((marker | sz).to_be_bytes()[8 - width..].to_vec())
}
fn inspect_tracks(
    data: &[u8],
    table: &Element,
    expected: &[Track],
    mut visit: impl FnMut(Element, &Track, &Track) -> Result<(), JobFailure>,
) -> Result<(), JobFailure> {
    let rows = fields(data, table)?;
    if rows.len() != expected.len() || rows.iter().any(|e| e.id != TRACK) {
        return Err(invalid());
    }
    let mut seen_uids = Vec::new();
    for (i, (entry, src)) in rows.into_iter().zip(expected).enumerate() {
        let row = fields(data, &entry)?;
        if integer(data, &row, 0x83)? != Some(2) {
            return Err(invalid());
        }
        let out = Track::parse(data, &row, true)?;
        if out.number != i as u64 + 1
            || seen_uids.contains(&out.uid)
            || out.private != src.private
            || out.rate != src.rate
            || out.channels != src.channels
        {
            return Err(invalid());
        }
        seen_uids.push(out.uid);
        visit(entry, src, &out)?;
    }
    Ok(())
}
pub(super) fn verify(data: &[u8], table: &Element, expected: &[Track]) -> Result<(), JobFailure> {
    inspect_tracks(data, table, expected, |_, src, out| {
        if src.delay != out.delay || src.preroll != out.preroll {
            return Err(failure(
                "prepared AAC TrackEntry timing differs from protected original",
            ));
        }
        Ok(())
    })
}
pub(super) fn relay(
    data: &mut Vec<u8>,
    table: &Element,
    expected: &[Track],
) -> Result<(), JobFailure> {
    let mut edits = Vec::new();
    let mut extra = 0;
    inspect_tracks(data, table, expected, |entry, src, out| {
        let mut addition = Vec::new();
        for (before, after, id) in [
            (src.delay, out.delay, [0x56, 0xaa]),
            (src.preroll, out.preroll, [0x56, 0xbb]),
        ] {
            if before == after {
                continue;
            }
            if after.is_some() {
                return Err(invalid());
            }
            if let Some(v) = before {
                addition.extend(encoded_uint(id, v))
            }
        }
        extra += addition.len();
        if !addition.is_empty() {
            edits.push((entry.size_field.clone(), resized(&entry, addition.len())?));
            let end = entry.end()?;
            edits.push((end..end, addition));
        }
        Ok(())
    })?;
    if data.len().checked_add(extra).is_none_or(|n| n > LIMIT) {
        return Err(budget("relayed Matroska header exceeds one MiB"));
    }
    data.try_reserve_exact(extra)
        .map_err(|_| budget("Matroska header reservation failed"))?;
    let size = resized(table, extra)?;
    data[table.size_field.clone()].copy_from_slice(&size);
    for (range, replacement) in edits.into_iter().rev() {
        data.splice(range, replacement);
    }
    Ok(())
}
