//! Recover the selected, unfragmented tx3g track's sample modifiers after
//! qtdemux has reduced its output to UTF-8. GStreamer still owns cue timing,
//! segment normalization, track selection and EOS. No audio/video is read here
//! except for skipping container regions by their checked offsets.
use super::{CaptionFailure, MAX_PACKET, io, protected_read};
use std::{
    borrow::Cow,
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
};

pub(crate) mod chapters;
pub(crate) mod complementary;

type Check<'a> = &'a dyn Fn() -> Result<(), CaptionFailure>;
const MAX_BOXES: usize = 8192;
const MAX_TABLE_BYTES: usize = 512 * 1024;
const MAX_STYLE_RECORDS: usize = 512;

pub(super) struct Samples {
    reader: Reader,
    layout: Layout,
    run: usize,
    chunk: usize,
    remaining: u32,
    next_offset: u64,
    chunk_end: u64,
    sample: usize,
    data: Vec<u8>,
}
struct Reader {
    file: File,
    len: u64,
    boxes: usize,
    table_bytes: usize,
    bytes: u64,
    reads: u64,
}
struct Atom {
    kind: [u8; 4],
    data: Range<u64>,
}
struct Layout {
    iso_major_brand: bool,
    media: Vec<Range<u64>>,
    offsets: Table,
    sizes: Sizes,
    runs: Table,
    style: Description,
}
struct Table {
    rows: Vec<u8>,
    width: usize,
}
enum Sizes {
    Fixed { bytes: u32, count: usize },
    Entries(Table),
}
struct Description {
    style: Style,
    fonts: Vec<(u16, String)>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    font: u16,
    flags: u8,
    size: u8,
    rgba: [u8; 4],
}

pub(crate) struct Span<'a> {
    pub start: usize,
    pub end: usize,
    pub emphasis: [Option<bool>; 3],
    pub size: Option<u8>,
    pub rgb: Option<[u8; 3]>,
    pub alpha: Option<u8>,
    pub family: Option<&'a str>,
}

impl Samples {
    pub(super) fn open(
        path: &Path,
        native_id: &str,
        check: Check<'_>,
    ) -> Result<Option<Self>, CaptionFailure> {
        // Exact TrackID suffix published by our pinned qtdemux. The surrounding
        // source/container and exact acquired native ID are checked separately.
        let Some((_, suffix)) = native_id.rsplit_once('/') else {
            return Ok(None);
        };
        let Ok(track) = suffix.parse::<u32>() else {
            return Ok(None);
        };
        if track == 0 || suffix != format!("{track:03}") {
            return Ok(None);
        }
        check()?;
        let file = protected_read(path)?;
        let len = file.metadata().map_err(io)?.len();
        let mut reader = Reader {
            file,
            len,
            boxes: 0,
            table_bytes: 0,
            bytes: 0,
            reads: 0,
        };
        let Some(layout) = reader.layout(track, check)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            reader,
            layout,
            run: 0,
            chunk: 0,
            remaining: 0,
            next_offset: 0,
            chunk_end: 0,
            sample: 0,
            data: Vec::new(),
        }))
    }

    pub(super) fn has_iso_major_brand(&self) -> bool {
        self.layout.iso_major_brand
    }

    fn next_sample(&mut self, check: Check<'_>) -> Result<bool, CaptionFailure> {
        if self.sample == self.layout.sizes.count() {
            return Ok(false);
        }
        if self.remaining == 0 {
            let next_chunk = self.chunk + 1;
            if self.run + 1 < self.layout.runs.count()
                && u32_at(self.layout.runs.row(self.run + 1), 0)? as usize == next_chunk
            {
                self.run += 1;
            }
            let row = self.layout.offsets.row(self.chunk);
            self.next_offset = read_uint(row);
            self.chunk_end = self
                .layout
                .media
                .iter()
                .find(|range| range.contains(&self.next_offset))
                .ok_or_else(invalid)?
                .end;
            self.remaining = u32_at(self.layout.runs.row(self.run), 4)?;
            self.chunk = next_chunk;
        }
        let size = self.layout.sizes.at(self.sample)?;
        if !(2..=MAX_PACKET).contains(&size) {
            return Err(CaptionFailure::ResourceLimit("tx3g sample bytes"));
        }
        let end = self
            .next_offset
            .checked_add(size as u64)
            .filter(|end| *end <= self.chunk_end)
            .ok_or_else(invalid)?;
        self.data.resize(size, 0);
        self.reader.read(self.next_offset, &mut self.data, check)?;
        self.next_offset = end;
        self.sample += 1;
        self.remaining -= 1;
        Ok(true)
    }

    pub(super) fn styles<'a>(
        &'a mut self,
        decoded: &[u8],
        check: Check<'_>,
    ) -> Result<Vec<Span<'a>>, CaptionFailure> {
        while self.next_sample(check)? {
            if self.data == [0, 0] {
                continue;
            }
            let length = u16_at(&self.data, 0)? as usize;
            let text = self.data.get(2..2 + length).ok_or_else(invalid)?;
            let text = utf8(text)?;
            if text.as_bytes() != decoded {
                return Err(CaptionFailure::IdentityMismatch);
            }
            return self
                .layout
                .style
                .spans(&text, &self.data[2 + length..], check);
        }
        Err(CaptionFailure::IdentityMismatch)
    }

    pub(super) fn finish(&mut self, check: Check<'_>) -> Result<(u64, u64), CaptionFailure> {
        while self.next_sample(check)? {
            if self.data != [0, 0] {
                return Err(CaptionFailure::IdentityMismatch);
            }
        }
        Ok((self.reader.bytes, self.reader.reads))
    }
}

// The stock QuickTime typefinder assigns this major brand the ISO variant.
// Other brands and non-leading, extended or incomplete headers keep normal sniffing.
fn leading_iso_brand(header: &[u8; 12], source_len: u64) -> bool {
    let size = u64::from(u32::from_be_bytes(*header.first_chunk::<4>().unwrap()));
    &header[4..8] == b"ftyp"
        && (16..=source_len).contains(&size)
        && size.is_multiple_of(4)
        && &header[8..12] == b"isom"
}

impl Reader {
    fn read(
        &mut self,
        offset: u64,
        data: &mut [u8],
        check: Check<'_>,
    ) -> Result<(), CaptionFailure> {
        check()?;
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(invalid());
        }
        self.file.seek(SeekFrom::Start(offset)).map_err(io)?;
        self.file.read_exact(data).map_err(io)?;
        self.bytes += data.len() as u64;
        self.reads += 1;
        Ok(())
    }

    fn atom(
        &mut self,
        start: u64,
        parent_end: u64,
        check: Check<'_>,
    ) -> Result<Atom, CaptionFailure> {
        self.boxes += 1;
        if self.boxes > MAX_BOXES {
            return Err(CaptionFailure::ResourceLimit("MP4 subtitle metadata boxes"));
        }
        let mut header = [0; 16];
        let mut available = (parent_end - start).min(8) as usize;
        self.read(start, &mut header[..available], check)?;
        if available == 8 && header[..4] == [0, 0, 0, 1] {
            let extended = (parent_end - start - 8).min(8) as usize;
            self.read(start + 8, &mut header[8..8 + extended], check)?;
            available += extended;
        }
        let (kind, header, size) = atom_header(&header[..available], parent_end - start)?;
        Ok(Atom {
            kind,
            data: start + header..start + size,
        })
    }

    fn find<const N: usize>(
        &mut self,
        range: Range<u64>,
        kinds: [[u8; 4]; N],
        check: Check<'_>,
    ) -> Result<[Option<Atom>; N], CaptionFailure> {
        let mut values = std::array::from_fn(|_| None);
        let mut cursor = range.start;
        while cursor < range.end {
            let atom = self.atom(cursor, range.end, check)?;
            cursor = atom.data.end;
            if let Some(index) = kinds.iter().position(|kind| *kind == atom.kind)
                && values[index].replace(atom).is_some()
            {
                return Err(invalid());
            }
        }
        Ok(values)
    }

    fn layout(&mut self, track: u32, check: Check<'_>) -> Result<Option<Layout>, CaptionFailure> {
        if self.len < 8 {
            return Ok(None);
        }
        let mut first = [0; 12];
        let prefix_len = if self.len >= 12 { 12 } else { 8 };
        self.read(0, &mut first[..prefix_len], check)?;
        if !matches!(
            &first[4..8],
            b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip"
        ) {
            return Ok(None);
        }
        let iso_major_brand = leading_iso_brand(&first, self.len);
        let mut media = Vec::new();
        let mut movie = None;
        let mut cursor = 0;
        while cursor < self.len {
            let atom = self.atom(cursor, self.len, check)?;
            cursor = atom.data.end;
            match &atom.kind {
                b"moof" => return Ok(None), // retain existing basic-text route
                b"moov" if movie.is_some() => return Err(invalid()),
                b"moov" => movie = Some(atom.data),
                b"mdat" => {
                    if media.len() == 32 {
                        return Ok(None);
                    }
                    media.push(atom.data);
                }
                _ => {}
            }
        }
        let Some(movie) = movie else { return Ok(None) };
        cursor = movie.start;
        let mut selected = None;
        while cursor < movie.end {
            let atom = self.atom(cursor, movie.end, check)?;
            cursor = atom.data.end;
            if atom.kind != *b"trak" {
                continue;
            }
            let [header, media_box, edits] =
                self.find(atom.data, [*b"tkhd", *b"mdia", *b"edts"], check)?;
            if let Some(header) = header
                && self.track_id(header.data, check)? == track
            {
                if selected.is_some() {
                    return Err(CaptionFailure::IdentityMismatch);
                }
                selected = Some((media_box.ok_or_else(invalid)?.data, edits));
            }
        }
        let Some((track_media, edits)) = selected else {
            return Ok(None);
        };
        let [handler, info] = self.find(track_media, [*b"hdlr", *b"minf"], check)?;
        let handler = handler.ok_or_else(invalid)?;
        let mut handler_data = [0; 12];
        self.prefix(handler.data, &mut handler_data, check)?;
        if !matches!(&handler_data[8..], b"sbtl" | b"subt" | b"text") {
            return Ok(None);
        }
        let [table, data_info] =
            self.find(info.ok_or_else(invalid)?.data, [*b"stbl", *b"dinf"], check)?;
        let [description, sample_size, chunk_map, offsets32, offsets64] = self.find(
            table.ok_or_else(invalid)?.data,
            [*b"stsd", *b"stsz", *b"stsc", *b"stco", *b"co64"],
            check,
        )?;
        let Some(style) = self.description(description.ok_or_else(invalid)?.data, check)? else {
            return Ok(None);
        };
        if !self.local_data_reference(data_info, check)? || !self.simple_edits(edits, check)? {
            return Ok(None);
        }
        let (Some(sample_size), Some(chunk_map)) = (sample_size, chunk_map) else {
            // Other native layouts, including compact stz2, retain basic text.
            return Ok(None);
        };
        let (offsets, width) = match (offsets32, offsets64) {
            (Some(atom), None) => (atom.data, 4),
            (None, Some(atom)) => (atom.data, 8),
            _ => return Err(invalid()),
        };
        let sizes = self.sample_sizes(sample_size.data, check)?;
        let offsets = self.table(offsets, width, check)?;
        let runs = self.table(chunk_map.data, 12, check)?;
        validate_chunks(&runs, offsets.count(), sizes.count(), check)?;
        Ok(Some(Layout {
            iso_major_brand,
            media,
            offsets,
            sizes,
            runs,
            style,
        }))
    }

    fn prefix(
        &mut self,
        range: Range<u64>,
        data: &mut [u8],
        check: Check<'_>,
    ) -> Result<(), CaptionFailure> {
        if range.end - range.start < data.len() as u64 {
            return Err(invalid());
        }
        self.read(range.start, data, check)
    }

    fn track_id(&mut self, range: Range<u64>, check: Check<'_>) -> Result<u32, CaptionFailure> {
        let mut prefix = [0; 24];
        self.prefix(range.clone(), &mut prefix[..16], check)?;
        match prefix[0] {
            0 => u32_at(&prefix, 12),
            1 => {
                self.prefix(range, &mut prefix, check)?;
                u32_at(&prefix, 20)
            }
            _ => Err(invalid()),
        }
    }

    fn local_data_reference(
        &mut self,
        data_info: Option<Atom>,
        check: Check<'_>,
    ) -> Result<bool, CaptionFailure> {
        let Some(data_info) = data_info else {
            return Ok(false);
        };
        let [references] = self.find(data_info.data, [*b"dref"], check)?;
        let Some(references) = references else {
            return Ok(false);
        };
        let mut header = [0; 8];
        self.prefix(references.data.clone(), &mut header, check)?;
        if u32_at(&header, 4)? == 0 {
            return Ok(false);
        }
        let entry = self.atom(references.data.start + 8, references.data.end, check)?;
        if entry.kind != *b"url " || entry.data.end - entry.data.start != 4 {
            return Ok(false);
        }
        let mut flags = [0; 4];
        self.prefix(entry.data, &mut flags, check)?;
        Ok(u32_at(&flags, 0)? == 1)
    }

    fn simple_edits(
        &mut self,
        edits: Option<Atom>,
        check: Check<'_>,
    ) -> Result<bool, CaptionFailure> {
        let Some(edits) = edits else { return Ok(true) };
        let [entry] = self.find(edits.data, [*b"elst"], check)?;
        let Some(entry) = entry else { return Ok(true) };
        let mut data = [0; 28];
        self.prefix(entry.data.clone(), &mut data[..8], check)?;
        if u32_at(&data, 4)? != 1 {
            // A multi-edit can repeat, cut or reorder identical text samples.
            return Ok(false);
        }
        let width = match data[0] {
            0 => 4,
            1 => 8,
            _ => return Ok(false),
        };
        self.prefix(entry.data, &mut data[..8 + width * 2 + 4], check)?;
        Ok(read_uint(&data[8 + width..8 + width * 2]) == 0
            && u32_at(&data, 8 + width * 2)? == 0x0001_0000)
    }

    fn description(
        &mut self,
        range: Range<u64>,
        check: Check<'_>,
    ) -> Result<Option<Description>, CaptionFailure> {
        let mut header = [0; 8];
        self.prefix(range.clone(), &mut header, check)?;
        if u32_at(&header, 4)? != 1 {
            return Ok(None);
        }
        let entry = self.atom(range.start + 8, range.end, check)?;
        if entry.kind != *b"tx3g" {
            return Ok(None);
        }
        if entry.data.end != range.end {
            return Err(invalid());
        }
        let mut data = [0; 38];
        self.prefix(entry.data.clone(), &mut data, check)?;
        if u16_at(&data, 6)? != 1 {
            return Ok(None);
        }
        let style = Style::read(&data[30..])?;
        let [font_table, protection] = self.find(
            entry.data.start + 38..entry.data.end,
            [*b"ftab", *b"sinf"],
            check,
        )?;
        if protection.is_some() {
            return Ok(None);
        }
        let fonts = if let Some(table) = font_table {
            let size = table.data.end - table.data.start;
            if size > 4096 {
                return Err(CaptionFailure::ResourceLimit("tx3g font table"));
            }
            let mut data = vec![0; size as usize];
            self.read(table.data.start, &mut data, check)?;
            fonts(&data)?
        } else {
            Vec::new()
        };
        Ok(Some(Description { style, fonts }))
    }

    fn sample_sizes(
        &mut self,
        range: Range<u64>,
        check: Check<'_>,
    ) -> Result<Sizes, CaptionFailure> {
        let mut data = [0; 12];
        self.prefix(range.clone(), &mut data, check)?;
        let bytes = u32_at(&data, 4)?;
        let count = u32_at(&data, 8)? as usize;
        if bytes > 0 {
            if range.end - range.start != 12 {
                return Err(invalid());
            }
            Ok(Sizes::Fixed { bytes, count })
        } else {
            Ok(Sizes::Entries(self.rows(
                range.start + 12..range.end,
                count,
                4,
                check,
            )?))
        }
    }

    fn table(
        &mut self,
        range: Range<u64>,
        width: usize,
        check: Check<'_>,
    ) -> Result<Table, CaptionFailure> {
        let mut data = [0; 8];
        self.prefix(range.clone(), &mut data, check)?;
        self.rows(
            range.start + 8..range.end,
            u32_at(&data, 4)? as usize,
            width,
            check,
        )
    }

    fn rows(
        &mut self,
        range: Range<u64>,
        count: usize,
        width: usize,
        check: Check<'_>,
    ) -> Result<Table, CaptionFailure> {
        let bytes = count.checked_mul(width).ok_or_else(invalid)?;
        if bytes as u64 != range.end - range.start {
            return Err(invalid());
        }
        self.table_bytes = self
            .table_bytes
            .checked_add(bytes)
            .filter(|total| *total <= MAX_TABLE_BYTES)
            .ok_or(CaptionFailure::ResourceLimit("tx3g sample table bytes"))?;
        let mut rows = vec![0; bytes];
        self.read(range.start, &mut rows, check)?;
        Ok(Table { rows, width })
    }
}

impl Table {
    fn count(&self) -> usize {
        self.rows.len() / self.width
    }
    fn row(&self, index: usize) -> &[u8] {
        &self.rows[index * self.width..(index + 1) * self.width]
    }
}
impl Sizes {
    fn count(&self) -> usize {
        match self {
            Self::Fixed { count, .. } => *count,
            Self::Entries(table) => table.count(),
        }
    }
    fn at(&self, index: usize) -> Result<usize, CaptionFailure> {
        let bytes = match self {
            Self::Fixed { bytes, .. } => *bytes,
            Self::Entries(table) => u32_at(table.row(index), 0)?,
        };
        Ok(bytes as usize)
    }
}

fn validate_chunks(
    runs: &Table,
    chunks: usize,
    samples: usize,
    check: Check<'_>,
) -> Result<(), CaptionFailure> {
    if runs.count() == 0 || chunks == 0 || u32_at(runs.row(0), 0)? != 1 {
        return Err(invalid());
    }
    let mut total = 0usize;
    for index in 0..runs.count() {
        if index % 64 == 0 {
            check()?;
        }
        let row = runs.row(index);
        let first = u32_at(row, 0)? as usize;
        let count = u32_at(row, 4)? as usize;
        let next = if index + 1 < runs.count() {
            u32_at(runs.row(index + 1), 0)? as usize
        } else {
            chunks + 1
        };
        if first >= next || next > chunks + 1 || count == 0 || u32_at(row, 8)? != 1 {
            return Err(invalid());
        }
        total = (next - first)
            .checked_mul(count)
            .and_then(|part| total.checked_add(part))
            .ok_or_else(invalid)?;
    }
    if total != samples {
        return Err(invalid());
    }
    Ok(())
}

impl Description {
    fn spans<'a>(
        &'a self,
        text: &str,
        mut atoms: &[u8],
        check: Check<'_>,
    ) -> Result<Vec<Span<'a>>, CaptionFailure> {
        let mut spans = Vec::new();
        let mut seen = false;
        let mut boxes = 0;
        while !atoms.is_empty() {
            check()?;
            boxes += 1;
            if boxes > 256 {
                return Err(CaptionFailure::ResourceLimit("tx3g modifier boxes"));
            }
            let (kind, header, size) = atom_header(atoms, atoms.len() as u64)?;
            if kind == *b"styl" {
                if std::mem::replace(&mut seen, true) {
                    return Err(invalid());
                }
                let data = &atoms[header as usize..size as usize];
                let count = u16_at(data, 0)? as usize;
                if count > MAX_STYLE_RECORDS {
                    return Err(CaptionFailure::ResourceLimit("tx3g style records"));
                }
                if data.len() != 2 + count * 12 {
                    return Err(invalid());
                }
                // The legacy decoder counts Unicode characters in the converted
                // text, not source bytes. A span cannot split UTF-8.
                let mut boundaries = text
                    .char_indices()
                    .map(|(at, _)| at)
                    .chain(std::iter::once(text.len()));
                let (mut position, mut byte) = (0, boundaries.next().ok_or_else(invalid)?);
                for row in data[2..].as_chunks::<12>().0 {
                    check()?;
                    let start = u16_at(row, 0)? as usize;
                    let end = u16_at(row, 2)? as usize;
                    if start < position || end < start {
                        return Err(invalid());
                    }
                    let style = Style::read(&row[4..])?;
                    if position != start {
                        byte = boundaries.nth(start - position - 1).ok_or_else(invalid)?;
                    }
                    position = end;
                    if end == start {
                        continue;
                    }
                    let begin = byte;
                    byte = boundaries.nth(end - start - 1).ok_or_else(invalid)?;
                    if style != self.style {
                        spans.push(self.span(begin, byte, style)?);
                    }
                }
            }
            atoms = &atoms[size as usize..];
        }
        if self.style.flags != 0 {
            // Preserve an authored whole-cue face and the span's explicit
            // disabled bits within it. The ordinary plain-text defaults stay.
            let mut with_default = Vec::with_capacity(spans.len() * 2 + 1);
            let mut cursor = 0;
            for mut span in spans {
                if cursor < span.start {
                    with_default.push(self.default_face(cursor, span.start));
                }
                for (index, value) in span.emphasis.iter_mut().enumerate() {
                    if value.is_none() && self.style.flags & (1 << index) != 0 {
                        *value = Some(true);
                    }
                }
                cursor = span.end;
                with_default.push(span);
            }
            if cursor < text.len() {
                with_default.push(self.default_face(cursor, text.len()));
            }
            return Ok(with_default);
        }
        Ok(spans)
    }

    fn default_face(&self, start: usize, end: usize) -> Span<'_> {
        Span {
            start,
            end,
            emphasis: [1, 2, 4].map(|mask| (self.style.flags & mask != 0).then_some(true)),
            size: None,
            alpha: None,
            rgb: None,
            family: None,
        }
    }

    fn span(&self, start: usize, end: usize, style: Style) -> Result<Span<'_>, CaptionFailure> {
        let emphasis = [1, 2, 4].map(|bit| {
            ((style.flags ^ self.style.flags) & bit != 0).then_some(style.flags & bit != 0)
        });
        let family = if style.font != self.style.font {
            Some(
                self.fonts
                    .iter()
                    .find(|(id, _)| *id == style.font)
                    .ok_or_else(invalid)?
                    .1
                    .as_str(),
            )
        } else {
            None
        };
        let rgb: [u8; 3] = style.rgba[..3].try_into().expect("RGB has three channels");
        Ok(Span {
            start,
            end,
            emphasis,
            size: (style.size != self.style.size).then_some(style.size),
            rgb: (style.rgba[..3] != self.style.rgba[..3]).then_some(rgb),
            alpha: (style.rgba[3] != self.style.rgba[3]).then_some(255 - style.rgba[3]),
            family,
        })
    }
}
impl Style {
    fn read(data: &[u8]) -> Result<Self, CaptionFailure> {
        let [high, low, flags, size, red, green, blue, alpha] =
            *data.first_chunk::<8>().ok_or_else(invalid)?;
        if size == 0 || flags & !7 != 0 {
            return Err(invalid());
        }
        Ok(Self {
            font: u16::from_be_bytes([high, low]),
            flags,
            size,
            rgba: [red, green, blue, alpha],
        })
    }
}

fn fonts(mut data: &[u8]) -> Result<Vec<(u16, String)>, CaptionFailure> {
    let count = u16_at(data, 0)? as usize;
    data = &data[2..];
    let mut fonts = Vec::new();
    for _ in 0..count {
        let id = u16_at(data, 0)?;
        let length = usize::from(*data.get(2).ok_or_else(invalid)?);
        let bytes = data.get(3..3 + length).ok_or_else(invalid)?;
        let name = utf8(bytes)?;
        if name.is_empty()
            || name
                .chars()
                .any(|value| value.is_control() || matches!(value, '\\' | '{' | '}'))
            || fonts.iter().any(|(previous, _)| *previous == id)
        {
            return Err(invalid());
        }
        fonts.push((id, name.into_owned()));
        data = &data[3 + length..];
    }
    if !data.is_empty() {
        return Err(invalid());
    }
    Ok(fonts)
}

fn utf8(data: &[u8]) -> Result<Cow<'_, str>, CaptionFailure> {
    if matches!(data.get(..2), Some([0xfe, 0xff] | [0xff, 0xfe])) {
        let be = data[0] == 0xfe;
        let (pairs, tail) = data[2..].as_chunks::<2>();
        if !tail.is_empty() {
            return Err(invalid());
        }
        let chars = pairs.iter().map(|pair| {
            if be {
                u16::from_be_bytes(*pair)
            } else {
                u16::from_le_bytes(*pair)
            }
        });
        return char::decode_utf16(chars)
            .collect::<Result<String, _>>()
            .map(Cow::Owned)
            .map_err(|_| invalid());
    }
    let bytes = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    std::str::from_utf8(bytes)
        .map(Cow::Borrowed)
        .map_err(|_| invalid())
}

fn atom_header(data: &[u8], parent_remaining: u64) -> Result<([u8; 4], u64, u64), CaptionFailure> {
    let kind = *data
        .get(4..8)
        .ok_or_else(invalid)?
        .first_chunk::<4>()
        .ok_or_else(invalid)?;
    let (header, size) = match u32_at(data, 0)? {
        0 => (8, parent_remaining),
        1 => (16, read_uint(data.get(8..16).ok_or_else(invalid)?)),
        size => (8, u64::from(size)),
    };
    if !(header..=parent_remaining).contains(&size) {
        return Err(invalid());
    }
    Ok((kind, header, size))
}
fn read_uint(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |value, byte| value << 8 | u64::from(*byte))
}
fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, CaptionFailure> {
    let data = bytes.get(offset..offset + 4).ok_or_else(invalid)?;
    Ok(read_uint(data) as u32)
}
fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, CaptionFailure> {
    let data = bytes.get(offset..offset + 2).ok_or_else(invalid)?;
    Ok(read_uint(data) as u16)
}
fn invalid() -> CaptionFailure {
    CaptionFailure::InvalidData("tx3g container or style data")
}
