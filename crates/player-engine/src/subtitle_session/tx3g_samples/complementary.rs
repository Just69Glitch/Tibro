//! Caption-only MP4 catalogue and exact timed samples. No native stream is minted.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Track {
    pub id: u32,
    pub ordinal: u32,
    pub language: Option<String>,
    pub title: Option<String>,
}

pub(super) fn reader(path: &Path) -> Result<Reader, CaptionFailure> {
    let file = protected_read(path)?;
    let len = file.metadata().map_err(io)?.len();
    Ok(Reader {
        file,
        len,
        boxes: 0,
        table_bytes: 0,
        bytes: 0,
        reads: 0,
    })
}

pub(super) fn movie(
    r: &mut Reader,
    check: Check<'_>,
) -> Result<Option<Range<u64>>, CaptionFailure> {
    if r.len < 8 {
        return Ok(None);
    }
    let mut first = [0; 8];
    r.read(0, &mut first, check)?;
    if !matches!(
        &first[4..],
        b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip"
    ) {
        return Ok(None);
    }
    let (mut cursor, mut found) = (0, None);
    while cursor < r.len {
        let atom = r.atom(cursor, r.len, check)?;
        cursor = atom.data.end;
        match &atom.kind {
            b"moof" => {
                return Err(CaptionFailure::Unsupported(
                    "fragmented complementary MP4 text",
                ));
            }
            b"moov" if found.is_some() => return Err(invalid()),
            b"moov" => found = Some(atom.data),
            _ => {}
        }
    }
    Ok(found)
}

pub(super) fn media_header(
    r: &mut Reader,
    range: Range<u64>,
    check: Check<'_>,
) -> Result<(u32, u64, Option<String>), CaptionFailure> {
    let mut data = [0; 36];
    r.prefix(range.clone(), &mut data[..24], check)?;
    let (scale, duration, language) = match data[0] {
        0 => (
            u32_at(&data, 12)?,
            u64::from(u32_at(&data, 16)?),
            u16_at(&data, 20)?,
        ),
        1 => {
            r.prefix(range, &mut data, check)?;
            (
                u32_at(&data, 20)?,
                read_uint(&data[24..32]),
                u16_at(&data, 32)?,
            )
        }
        _ => return Err(invalid()),
    };
    if data[1..4] != [0; 3] || scale == 0 {
        return Err(invalid());
    }
    let mut name = String::new();
    for shift in [10, 5, 0] {
        let value = ((language >> shift) & 31) as u8;
        if !(1..=26).contains(&value) {
            return Ok((scale, duration, None));
        }
        name.push(char::from(b'a' + value - 1));
    }
    let language = (name != "und").then_some(name);
    Ok((scale, duration, language))
}

fn title(
    r: &mut Reader,
    range: Option<Atom>,
    check: Check<'_>,
) -> Result<Option<String>, CaptionFailure> {
    let Some(range) = range else {
        return Ok(None);
    };
    let [name] = r.find(range.data, [*b"name"], check)?;
    let Some(name) = name else {
        return Ok(None);
    };
    let len = usize::try_from(name.data.end - name.data.start).map_err(|_| invalid())?;
    if len > 4096 {
        return Err(CaptionFailure::ResourceLimit("MP4 subtitle title"));
    }
    let mut data = vec![0; len];
    r.read(name.data.start, &mut data, check)?;
    let data = data.strip_suffix(&[0]).unwrap_or(&data);
    let text = std::str::from_utf8(data).map_err(|_| invalid())?;
    if text.contains('\0') {
        return Err(invalid());
    }
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

pub(crate) fn catalogue(path: &Path, check: Check<'_>) -> Result<Vec<Track>, CaptionFailure> {
    check()?;
    let mut r = reader(path)?;
    let Some(movie) = movie(&mut r, check)? else {
        return Ok(Vec::new());
    };
    let mut cursor = movie.start;
    let mut ids = HashSet::new();
    let mut ordinal = 0u32;
    let mut tracks = Vec::new();
    while cursor < movie.end {
        let atom = r.atom(cursor, movie.end, check)?;
        cursor = atom.data.end;
        if atom.kind != *b"trak" {
            continue;
        }
        if ordinal >= 128 {
            return Err(CaptionFailure::ResourceLimit("MP4 track catalogue"));
        }
        let index = ordinal;
        ordinal += 1;
        let [header, media, user] = r.find(atom.data, [*b"tkhd", *b"mdia", *b"udta"], check)?;
        let id = r.track_id(header.ok_or_else(invalid)?.data, check)?;
        if id == 0 || !ids.insert(id) {
            return Err(CaptionFailure::IdentityMismatch);
        }
        let [handler, mdhd, minf] = r.find(
            media.ok_or_else(invalid)?.data,
            [*b"hdlr", *b"mdhd", *b"minf"],
            check,
        )?;
        let mut kind = [0; 12];
        r.prefix(handler.ok_or_else(invalid)?.data, &mut kind, check)?;
        if !matches!(&kind[8..], b"sbtl" | b"subt" | b"text") {
            continue;
        }
        let [table] = r.find(minf.ok_or_else(invalid)?.data, [*b"stbl"], check)?;
        let [stsd] = r.find(table.ok_or_else(invalid)?.data, [*b"stsd"], check)?;
        if r.description(stsd.ok_or_else(invalid)?.data, check)?
            .is_none()
        {
            continue;
        }
        let (_, _, language) = media_header(&mut r, mdhd.ok_or_else(invalid)?.data, check)?;
        tracks.push(Track {
            id,
            ordinal: index,
            language,
            title: title(&mut r, user, check)?,
        });
    }
    check()?;
    Ok(tracks)
}

/// The names of the sound tracks, each with the number of its track. GStreamer does not tell them:
/// recorders write them where only QuickTime looks, and some only as the name of the handler.
pub(crate) fn audio_names(path: &Path) -> Result<Vec<(u32, String)>, CaptionFailure> {
    let check: Check<'_> = &|| Ok(());
    let mut r = reader(path)?;
    let Some(movie) = movie(&mut r, check)? else {
        return Ok(Vec::new());
    };
    let (mut cursor, mut tracks, mut names) = (movie.start, 0, Vec::new());
    while cursor < movie.end && tracks < 128 {
        let atom = r.atom(cursor, movie.end, check)?;
        cursor = atom.data.end;
        if atom.kind != *b"trak" {
            continue;
        }
        tracks += 1;
        let [header, media, user] = r.find(atom.data, [*b"tkhd", *b"mdia", *b"udta"], check)?;
        let id = r.track_id(header.ok_or_else(invalid)?.data, check)?;
        let [handler] = r.find(media.ok_or_else(invalid)?.data, [*b"hdlr"], check)?;
        let handler = handler.ok_or_else(invalid)?.data;
        let mut kind = [0; 12];
        r.prefix(handler.clone(), &mut kind, check)?;
        if &kind[8..] != b"soun" {
            continue;
        }
        let given = title(&mut r, user, check).ok().flatten();
        let mut text = vec![0; (handler.end - handler.start).saturating_sub(24).min(256) as usize];
        if given.is_none() {
            r.read(handler.end - text.len() as u64, &mut text, check)?;
        }
        names.extend(given.or_else(|| handler_name(&text)).map(|name| (id, name)));
    }
    Ok(names)
}
/// Most programs write there what they are, not what the track is.
fn handler_name(text: &[u8]) -> Option<String> {
    // QuickTime writes the length first, everybody else a zero at the end.
    let text = match text {
        [length, rest @ ..] if usize::from(*length) == rest.len() => rest,
        text => text.split(|byte| *byte == 0).next()?,
    };
    let text = std::str::from_utf8(text).ok()?.trim();
    let known = text.to_ascii_lowercase();
    // "SoundHandle" is what Android writes.
    let program = [
        "handle",
        "iso media",
        "gpac",
        "mainconcept",
        "core media",
        "apple",
    ];
    let nothing = text.is_empty() || text.contains(char::is_control);
    (!nothing && !program.iter().any(|word| known.contains(word))).then(|| text.to_owned())
}

pub(crate) struct Timing {
    scale: u32,
    rows: Table,
    row: usize,
    left: u32,
    ticks: u64,
    emitted: usize,
    count: usize,
}
fn nanoseconds(ticks: u64, scale: u32) -> Result<u128, CaptionFailure> {
    let ns = (u128::from(ticks) * 1_000_000_000)
        .checked_div(scale.into())
        .ok_or_else(invalid)?;
    if ns >= u128::from(u64::MAX) {
        return Err(invalid());
    }
    Ok(ns)
}
impl Timing {
    fn new(
        scale: u32,
        duration: u64,
        count: usize,
        rows: Table,
        check: Check<'_>,
    ) -> Result<Self, CaptionFailure> {
        check()?;
        if scale == 0 || count == 0 || rows.width != 8 || rows.count() == 0 {
            return Err(invalid());
        }
        let (mut samples, mut ticks) = (0usize, 0u64);
        for n in 0..rows.count() {
            if n % 64 == 0 {
                check()?;
            }
            let row = rows.row(n);
            let copies = u32_at(row, 0)?;
            let delta = u32_at(row, 4)?;
            if copies == 0 || (delta == 0 && (copies != 1 || n + 1 != rows.count())) {
                return Err(invalid());
            }
            samples = samples.checked_add(copies as usize).ok_or_else(invalid)?;
            ticks = u64::from(copies)
                .checked_mul(u64::from(delta))
                .and_then(|d| ticks.checked_add(d))
                .ok_or_else(invalid)?;
            nanoseconds(ticks, scale)?;
        }
        if samples != count || ticks != duration {
            return Err(invalid());
        }
        Ok(Self {
            scale,
            rows,
            row: 0,
            left: 0,
            ticks: 0,
            emitted: 0,
            count,
        })
    }
    fn next_span(&mut self) -> Result<Option<(i64, i64)>, CaptionFailure> {
        if self.emitted == self.count {
            return Ok(None);
        }
        if self.left == 0 {
            if self.emitted != 0 {
                self.row += 1;
            }
            self.left = u32_at(self.rows.row(self.row), 0)?;
        }
        let delta = u64::from(u32_at(self.rows.row(self.row), 4)?);
        let start = nanoseconds(self.ticks, self.scale)?;
        self.ticks = self.ticks.checked_add(delta).ok_or_else(invalid)?;
        let end = nanoseconds(self.ticks, self.scale)?;
        let result = super::super::scanner::cue_ms(start, end).ok_or_else(invalid)?;
        self.left -= 1;
        self.emitted += 1;
        Ok(Some(result))
    }
}

fn timeline(
    r: &mut Reader,
    track: u32,
    count: usize,
    check: Check<'_>,
) -> Result<Timing, CaptionFailure> {
    let movie = movie(r, check)?.ok_or_else(invalid)?;
    let [mvhd] = r.find(movie.clone(), [*b"mvhd"], check)?;
    let mut header = [0; 24];
    r.prefix(mvhd.ok_or_else(invalid)?.data, &mut header, check)?;
    let movie_scale = match header[0] {
        0 => u32_at(&header, 12)?,
        1 => u32_at(&header, 20)?,
        _ => return Err(invalid()),
    };
    if movie_scale == 0 || header[1..4] != [0; 3] {
        return Err(invalid());
    }
    let mut cursor = movie.start;
    let mut selected = None;
    while cursor < movie.end {
        let atom = r.atom(cursor, movie.end, check)?;
        cursor = atom.data.end;
        if atom.kind != *b"trak" {
            continue;
        }
        let [tkhd, mdia, edts] = r.find(atom.data, [*b"tkhd", *b"mdia", *b"edts"], check)?;
        if r.track_id(tkhd.ok_or_else(invalid)?.data, check)? != track {
            continue;
        }
        if selected.is_some() {
            return Err(CaptionFailure::IdentityMismatch);
        }
        selected = Some((mdia.ok_or_else(invalid)?.data, edts));
    }
    let (media, edits) = selected.ok_or_else(invalid)?;
    let [mdhd, minf] = r.find(media, [*b"mdhd", *b"minf"], check)?;
    let (scale, duration, _) = media_header(r, mdhd.ok_or_else(invalid)?.data, check)?;
    // The old style reader's simple edit check is necessary but does not validate duration.
    if !r.simple_edits(
        edits.as_ref().map(|a| Atom {
            kind: a.kind,
            data: a.data.clone(),
        }),
        check,
    )? {
        return Err(CaptionFailure::Unsupported("complementary MP4 edit list"));
    }
    if let Some(edits) = edits {
        let [elst] = r.find(edits.data, [*b"elst"], check)?;
        if let Some(elst) = elst {
            let mut data = [0; 16];
            r.prefix(elst.data, &mut data, check)?;
            if data[1..4] != [0; 3] {
                return Err(invalid());
            }
            let edit_duration = match data[0] {
                0 => u64::from(u32_at(&data, 8)?),
                1 => read_uint(&data[8..16]),
                _ => return Err(invalid()),
            };
            if u128::from(edit_duration) * u128::from(scale)
                != u128::from(duration) * u128::from(movie_scale)
            {
                return Err(CaptionFailure::Unsupported(
                    "clipped complementary MP4 edit",
                ));
            }
        }
    }
    let [table] = r.find(minf.ok_or_else(invalid)?.data, [*b"stbl"], check)?;
    let [stts, ctts, encryption] = r.find(
        table.ok_or_else(invalid)?.data,
        [*b"stts", *b"ctts", *b"senc"],
        check,
    )?;
    if ctts.is_some() || encryption.is_some() {
        return Err(CaptionFailure::Unsupported(
            "reordered or encrypted complementary text",
        ));
    }
    let stts = stts.ok_or_else(invalid)?;
    let mut version = [0; 4];
    r.prefix(stts.data.clone(), &mut version, check)?;
    if version != [0; 4] {
        return Err(invalid());
    }
    let rows = r.table(stts.data, 8, check)?;
    Timing::new(scale, duration, count, rows, check)
}

pub(crate) struct Extracted {
    pub physical_samples: u64,
    pub visible_packets: u64,
    pub source_bytes: u64,
    pub source_reads: u64,
}

fn validate_extents(
    r: &mut Reader,
    layout: &Layout,
    check: Check<'_>,
) -> Result<(), CaptionFailure> {
    let bytes = layout.offsets.count().checked_mul(16).ok_or_else(invalid)?;
    r.table_bytes = r
        .table_bytes
        .checked_add(bytes)
        .filter(|n| *n <= MAX_TABLE_BYTES)
        .ok_or(CaptionFailure::ResourceLimit(
            "MP4 caption table and extent bytes",
        ))?;
    let mut ranges = Vec::with_capacity(layout.offsets.count());
    let (mut run, mut sample) = (0, 0usize);
    for chunk in 0..layout.offsets.count() {
        check()?;
        if run + 1 < layout.runs.count()
            && u32_at(layout.runs.row(run + 1), 0)? as usize == chunk + 1
        {
            run += 1;
        }
        let start = read_uint(layout.offsets.row(chunk));
        let mut end = start;
        for n in 0..u32_at(layout.runs.row(run), 4)? {
            if n % 64 == 0 {
                check()?;
            }
            let size = layout.sizes.at(sample)?;
            if !(2..=MAX_PACKET).contains(&size) {
                return Err(CaptionFailure::ResourceLimit("tx3g sample bytes"));
            }
            end = end.checked_add(size as u64).ok_or_else(invalid)?;
            sample = sample.checked_add(1).ok_or_else(invalid)?;
        }
        if !layout
            .media
            .iter()
            .any(|m| m.contains(&start) && end <= m.end)
        {
            return Err(invalid());
        }
        ranges.push((start, end));
    }
    if sample != layout.sizes.count() {
        return Err(invalid());
    }
    ranges.sort_unstable_by_key(|range| range.0);
    if ranges.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err(invalid());
    }
    check()
}

fn encode_sample(
    data: &[u8],
    style: &Description,
    pts_ms: i64,
    duration_ms: i64,
    ordinal: u64,
    cancel: &crate::subtitle_session::CaptionCancellation,
    check: Check<'_>,
) -> Result<Option<player_subtitles::SubtitlePacket>, CaptionFailure> {
    check()?;
    if cancel.is_cancelled() {
        return Err(CaptionFailure::Cancelled);
    }
    let length = u16_at(data, 0)? as usize;
    let text = utf8(data.get(2..2 + length).ok_or_else(invalid)?)?;
    // Empty spans still validate every modifier box; no synthetic visible cue is emitted.
    let spans = style.spans(&text, &data[2 + length..], check)?;
    if text.is_empty() || duration_ms == 0 {
        return Ok(None);
    }
    if duration_ms < 0 {
        return Err(invalid());
    }
    let raw = player_subtitles::SubtitlePacket {
        data: text.as_bytes().to_vec(),
        pts_ms,
        duration_ms,
    };
    crate::timed_text::encode_tx3g(&raw, ordinal, &spans, cancel).map(Some)
}

pub(crate) fn extract(
    path: &Path,
    track: &Track,
    cancel: &crate::subtitle_session::CaptionCancellation,
    check: Check<'_>,
    mut packet: impl FnMut(player_subtitles::SubtitlePacket) -> Result<(), CaptionFailure>,
) -> Result<Extracted, CaptionFailure> {
    check()?;
    let mut r = reader(path)?;
    let layout = r
        .layout(track.id, check)?
        .ok_or(CaptionFailure::Unsupported(
            "complementary MP4 sample layout",
        ))?;
    let count = layout.sizes.count();
    let mut timing = timeline(&mut r, track.id, count, check)?;
    validate_extents(&mut r, &layout, check)?;
    let mut samples = Samples {
        reader: r,
        layout,
        run: 0,
        chunk: 0,
        remaining: 0,
        next_offset: 0,
        chunk_end: 0,
        sample: 0,
        data: Vec::new(),
    };
    let mut visible = 0u64;
    while samples.next_sample(check)? {
        check()?;
        let (pts_ms, duration_ms) = timing.next_span()?.ok_or_else(invalid)?;
        let Some(encoded) = encode_sample(
            &samples.data,
            &samples.layout.style,
            pts_ms,
            duration_ms,
            visible,
            cancel,
            check,
        )?
        else {
            continue;
        };
        packet(encoded)?;
        visible = visible.checked_add(1).ok_or_else(invalid)?;
    }
    if timing.next_span()?.is_some() {
        return Err(invalid());
    }
    check()?;
    Ok(Extracted {
        physical_samples: samples.sample as u64,
        visible_packets: visible,
        source_bytes: samples.reader.bytes,
        source_reads: samples.reader.reads,
    })
}
