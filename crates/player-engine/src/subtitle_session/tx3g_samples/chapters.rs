//! Chapters of MP4 and MOV: a track of text that other tracks name as theirs, or Nero's list.
use super::complementary::{media_header, movie, reader};
use super::*;
use crate::chapters::{Chapter, MAX_CHAPTERS};

pub(crate) fn read(path: &Path) -> Result<Vec<Chapter>, CaptionFailure> {
    let check: Check<'_> = &|| Ok(());
    let mut r = reader(path)?;
    let Some(movie) = movie(&mut r, check)? else {
        return Ok(Vec::new());
    };
    // Nero's list ends after 255 chapters and cuts long names.
    match track(&mut r, movie.clone(), check) {
        Ok(chapters) if !chapters.is_empty() => Ok(chapters),
        _ => list(&mut r, movie, check),
    }
}

fn track(
    r: &mut Reader,
    movie: Range<u64>,
    check: Check<'_>,
) -> Result<Vec<Chapter>, CaptionFailure> {
    let (mut cursor, mut named, mut tracks) = (movie.start, None, Vec::new());
    while cursor < movie.end && tracks.len() < 128 {
        let atom = r.atom(cursor, movie.end, check)?;
        cursor = atom.data.end;
        if atom.kind != *b"trak" {
            continue;
        }
        let [header, media, uses] = r.find(atom.data, [*b"tkhd", *b"mdia", *b"tref"], check)?;
        let id = r.track_id(header.ok_or_else(invalid)?.data, check)?;
        tracks.push((id, media.ok_or_else(invalid)?.data));
        if named.is_none()
            && let Some(uses) = uses
            && let [Some(chapters)] = r.find(uses.data, [*b"chap"], check)?
        {
            let mut id = [0; 4];
            r.prefix(chapters.data, &mut id, check)?;
            named = Some(u32::from_be_bytes(id));
        }
    }
    let Some((_, media)) = tracks.into_iter().find(|(id, _)| Some(*id) == named) else {
        return Ok(Vec::new());
    };
    let [header, handler, info] = r.find(media, [*b"mdhd", *b"hdlr", *b"minf"], check)?;
    let mut kind = [0; 12];
    r.prefix(handler.ok_or_else(invalid)?.data, &mut kind, check)?;
    // Pictures of the chapters are another such track.
    if !matches!(&kind[8..], b"text" | b"sbtl" | b"subt") {
        return Ok(Vec::new());
    }
    let (scale, ..) = media_header(r, header.ok_or_else(invalid)?.data, check)?;
    let [table] = r.find(info.ok_or_else(invalid)?.data, [*b"stbl"], check)?;
    let [times, sizes, chunks, offsets32, offsets64] = r.find(
        table.ok_or_else(invalid)?.data,
        [*b"stts", *b"stsz", *b"stsc", *b"stco", *b"co64"],
        check,
    )?;
    let (offsets, width) = match (offsets32, offsets64) {
        (Some(atom), None) => (atom.data, 4),
        (None, Some(atom)) => (atom.data, 8),
        _ => return Err(invalid()),
    };
    let times = r.table(times.ok_or_else(invalid)?.data, 8, check)?;
    let sizes = r.sample_sizes(sizes.ok_or_else(invalid)?.data, check)?;
    let runs = r.table(chunks.ok_or_else(invalid)?.data, 12, check)?;
    let offsets = r.table(offsets, width, check)?;
    validate_chunks(&runs, offsets.count(), sizes.count(), check)?;

    let mut starts = (0..times.count()).flat_map(|row| {
        let row = times.row(row);
        let copies = u32_at(row, 0).unwrap_or(0) as usize;
        std::iter::repeat_n(u64::from(u32_at(row, 4).unwrap_or(0)), copies)
    });
    let (mut chapters, mut sample, mut ticks, mut run) = (Vec::new(), 0, 0u64, 0);
    for chunk in 0..offsets.count() {
        if run + 1 < runs.count() && u32_at(runs.row(run + 1), 0)? as usize == chunk + 1 {
            run += 1;
        }
        let mut at = read_uint(offsets.row(chunk));
        for _ in 0..u32_at(runs.row(run), 4)? {
            if chapters.len() == MAX_CHAPTERS {
                return Ok(chapters);
            }
            let size = sizes.at(sample)?;
            let mut text = vec![0; size.min(1024)];
            r.read(at, &mut text, check)?;
            let name = match text.get(2..) {
                Some(rest) => {
                    let length = u16_at(&text, 0)? as usize;
                    utf8(&rest[..length.min(rest.len())]).unwrap_or_default()
                }
                None => Cow::Borrowed(""),
            };
            let ms = u128::from(ticks) * 1000 / u128::from(scale);
            chapters.push(Chapter::new(
                u64::try_from(ms).map_err(|_| invalid())?,
                &name,
            ));
            at = at.checked_add(size as u64).ok_or_else(invalid)?;
            sample += 1;
            let length = starts.next().ok_or_else(invalid)?;
            ticks = ticks.checked_add(length).ok_or_else(invalid)?;
        }
    }
    Ok(chapters)
}

fn list(
    r: &mut Reader,
    movie: Range<u64>,
    check: Check<'_>,
) -> Result<Vec<Chapter>, CaptionFailure> {
    let [Some(user)] = r.find(movie, [*b"udta"], check)? else {
        return Ok(Vec::new());
    };
    let [Some(list)] = r.find(user.data, [*b"chpl"], check)? else {
        return Ok(Vec::new());
    };
    // 255 names of 255 bytes at most, each with its time and its length.
    let length = (list.data.end - list.data.start).min(9 + 255 * (9 + 255));
    let mut data = vec![0; length as usize];
    r.read(list.data.start, &mut data, check)?;
    let head = if data.first() == Some(&0) { 4 } else { 8 };
    let count = *data.get(head).ok_or_else(invalid)?;
    let mut rest = &data[head + 1..];
    let mut chapters = Vec::new();
    for _ in 0..count {
        let (start, after) = rest.split_first_chunk::<8>().ok_or_else(invalid)?;
        let (length, after) = after.split_first().ok_or_else(invalid)?;
        let (name, after) = after
            .split_at_checked(usize::from(*length))
            .ok_or_else(invalid)?;
        // In steps of 100 ns.
        let name = String::from_utf8_lossy(name);
        chapters.push(Chapter::new(u64::from_be_bytes(*start) / 10_000, &name));
        rest = after;
    }
    Ok(chapters)
}
