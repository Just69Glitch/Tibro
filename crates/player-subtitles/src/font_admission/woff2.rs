//! WOFF2-to-SFNT admission before libass. The pinned FreeType accepts the
//! reconstructed SFNT. Its native WOFF2 gate remains in place for raw wrappers.
mod brotli;
mod glyf;

use super::{FontAdmissionError, MAX_FONT_COST, admit_font};
use std::{collections::HashSet, ops::Range};

type Check<'a> = dyn FnMut() -> Result<(), FontAdmissionError> + 'a;
const HEADER_BYTES: usize = 48;
const MAX_TRANSIENT: usize = 32 * 1024 * 1024;
// Bounded table directories/metadata for a single face with at most 4095 tables.
const STRUCTURAL_WORK: usize = 1024 * 1024;
const MAX_TABLES: usize = 4095;

// W3C WOFF2 §4.1. The sentinel index 63 carries a four-byte custom tag.
const KNOWN_TAGS: [[u8; 4]; 63] = [
    *b"cmap", *b"head", *b"hhea", *b"hmtx", *b"maxp", *b"name", *b"OS/2", *b"post", *b"cvt ",
    *b"fpgm", *b"glyf", *b"loca", *b"prep", *b"CFF ", *b"VORG", *b"EBDT", *b"EBLC", *b"gasp",
    *b"hdmx", *b"kern", *b"LTSH", *b"PCLT", *b"VDMX", *b"vhea", *b"vmtx", *b"BASE", *b"GDEF",
    *b"GPOS", *b"GSUB", *b"EBSC", *b"JSTF", *b"MATH", *b"CBDT", *b"CBLC", *b"COLR", *b"CPAL",
    *b"SVG ", *b"sbix", *b"acnt", *b"avar", *b"bdat", *b"bloc", *b"bsln", *b"cvar", *b"fdsc",
    *b"feat", *b"fmtx", *b"fvar", *b"gvar", *b"hsty", *b"just", *b"lcar", *b"mort", *b"morx",
    *b"opbd", *b"prop", *b"trak", *b"Zapf", *b"Silf", *b"Glat", *b"Gloc", *b"Feat", *b"Sill",
];

#[derive(Debug)]
pub struct PreparedWoff2 {
    /// Verified renderer-ready TrueType or OpenType; the raw input is never
    /// passed to the pinned FreeType's memory-font API.
    pub sfnt: Vec<u8>,
    /// Actual compressed wrapper bytes plus actual validated SFNT bytes.
    pub cost: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transform {
    None,
    Glyf,
    Loca,
    Hmtx,
}

struct Table {
    tag: [u8; 4],
    original: usize,
    stream: Range<usize>,
    transform: Transform,
}

struct Layout {
    compressed: Range<usize>,
    decoded_bytes: usize,
    nominal_sfnt: usize,
    unchanged_sfnt: usize,
    flavor: [u8; 4],
    tables: Vec<Table>,
}

/// Check the WOFF2 directory without inflating it. A font without transforms
/// reconstructs with a fixed directory and the aligned original table lengths.
/// Transformed fonts need full preparation to establish their output extent.
pub fn woff2_untransformed_extent(
    data: &[u8],
    mut checkpoint: impl FnMut() -> Result<(), FontAdmissionError>,
) -> Result<Option<usize>, FontAdmissionError> {
    let layout = Layout::parse(data, &mut checkpoint)?;
    Ok(layout
        .tables
        .iter()
        .all(|table| table.transform == Transform::None)
        .then_some(layout.unchanged_sfnt))
}

/// Convert one bounded WOFF2 font, checking the caller's cancellation or
/// deadline at parse, stream and publication boundaries. Retained admission
/// charges are based on the actual decoded result. Reconstruction has its own
/// checked transient bound and cannot hard-interrupt its final library call.
pub fn prepare_woff2(
    data: &[u8],
    allowance: usize,
    mut checkpoint: impl FnMut() -> Result<(), FontAdmissionError>,
) -> Result<PreparedWoff2, FontAdmissionError> {
    checkpoint()?;
    let allowance = allowance.min(MAX_FONT_COST);
    let possible_sfnt = allowance
        .checked_sub(data.len())
        .filter(|size| *size > 0)
        .ok_or_else(|| resource("WOFF2 retained font allowance"))?;
    let layout = Layout::parse(data, &mut checkpoint)?;
    if layout.nominal_sfnt > possible_sfnt {
        return Err(resource("WOFF2 nominal SFNT exceeds font allowance"));
    }
    let expected_compressed = &data[layout.compressed.clone()];
    let mut called = false;
    let mut callback_error = None;
    let normalized = wuff::decompress_woff2_with_custom_brotli(data, &mut |input, expected| {
        let decoded = (|| {
            if std::mem::replace(&mut called, true)
                || expected != layout.decoded_bytes
                || input.len() != expected_compressed.len()
                || !std::ptr::eq(input.as_ptr(), expected_compressed.as_ptr())
            {
                return Err(invalid("WOFF2 directory differs from decoder layout"));
            }
            let decoder_budget = (MAX_TRANSIENT - STRUCTURAL_WORK)
                .checked_sub(expected)
                .and_then(|n| n.checked_sub(32 * 1024))
                .ok_or_else(|| resource("WOFF2 transient Brotli bytes"))?;
            let decoded = brotli::decompress(input, expected, decoder_budget, &mut checkpoint)?;
            layout.check_reconstruction(&decoded, &mut checkpoint)?;
            checkpoint()?;
            Ok(decoded)
        })();
        decoded.map_err(|failure| {
            callback_error = Some(failure);
            Box::new(failure) as Box<dyn std::error::Error>
        })
    });
    checkpoint()?;
    let sfnt = normalized
        .map_err(|_| callback_error.unwrap_or_else(|| invalid("malformed WOFF2 reconstruction")))?;
    let cost = data
        .len()
        .checked_add(sfnt.len())
        .filter(|cost| *cost <= allowance)
        .ok_or_else(|| resource("WOFF2 reconstructed font exceeds allowance"))?;
    layout.validate_sfnt(&sfnt)?;
    admit_font(&sfnt, sfnt.len())?;
    checkpoint()?;
    Ok(PreparedWoff2 { sfnt, cost })
}

impl Layout {
    fn parse(data: &[u8], check: &mut Check<'_>) -> Result<Self, FontAdmissionError> {
        if data.get(..4) != Some(b"wOF2") {
            return Err(invalid("WOFF2 signature"));
        }
        let flavor = array_at(data, 4)?;
        if !matches!(&flavor, b"\0\x01\0\0" | b"OTTO") {
            return Err(FontAdmissionError::Unsupported(
                "WOFF2 single-face SFNT flavor",
            ));
        }
        if field(data, 8)? != data.len() || data.len() <= HEADER_BYTES {
            return Err(invalid("WOFF2 header length"));
        }
        let count = usize::from(u16_at(data, 12)?);
        if !(1..=MAX_TABLES).contains(&count) {
            return Err(invalid("WOFF2 table count"));
        }
        // W3C treats totalSfntSize as advisory. An encoded transform can
        // legitimately reconstruct to a different size. It cannot reserve data.
        if field(data, 16)? == 0 || field(data, 20)? == 0 {
            return Err(invalid("WOFF2 absent declared font extent"));
        }
        let mut dir = &data[HEADER_BYTES..];
        let mut tables = Vec::with_capacity(count);
        let mut tags = HashSet::with_capacity(count);
        let mut decoded_bytes = 0usize;
        let mut nominal_sfnt = 12 + count * 16;
        let mut unchanged_sfnt = nominal_sfnt;
        for index in 0..count {
            if index % 64 == 0 {
                check()?;
            }
            let flags = take_byte(&mut dir)?;
            let tag = match KNOWN_TAGS.get(usize::from(flags & 63)).copied() {
                Some(tag) => tag,
                None => {
                    let tag = array_at(dir, 0)?;
                    dir = &dir[4..];
                    tag
                }
            };
            if !tags.insert(tag) {
                return Err(invalid("duplicate WOFF2 table"));
            }
            let transform = match (&tag, flags >> 6) {
                (b"glyf", 0) => Transform::Glyf,
                (b"loca", 0) => Transform::Loca,
                (b"glyf" | b"loca", 3) => Transform::None,
                (b"glyf" | b"loca", _) => {
                    return Err(FontAdmissionError::Unsupported("WOFF2 glyf/loca transform"));
                }
                (b"hmtx", 1) => Transform::Hmtx,
                (_, 0) => Transform::None,
                _ => return Err(FontAdmissionError::Unsupported("WOFF2 table transform")),
            };
            let original = base128(&mut dir)?;
            let stored = if transform == Transform::None {
                unchanged_sfnt = add(unchanged_sfnt, aligned(original)?)?;
                original
            } else {
                base128(&mut dir)?
            };
            if transform != Transform::None && (transform == Transform::Loca) != (stored == 0) {
                return Err(invalid("WOFF2 invalid transformed table extent"));
            }
            let end = add(decoded_bytes, stored)?;
            nominal_sfnt = add(nominal_sfnt, aligned(original)?)?;
            if nominal_sfnt > MAX_FONT_COST || end > MAX_FONT_COST {
                return Err(resource("WOFF2 table extent exceeds font bound"));
            }
            tables.push(Table {
                tag,
                original,
                transform,
                stream: decoded_bytes..end,
            });
            decoded_bytes = end;
        }
        if ![*b"head", *b"cmap", *b"maxp", *b"name"]
            .iter()
            .all(|tag| tags.contains(tag))
        {
            return Err(invalid("WOFF2 mandatory SFNT tables missing"));
        }
        validate_transforms(&tables, flavor)?;
        tables.sort_unstable_by_key(|table| table.tag);
        let start = data.len() - dir.len();
        let compressed = start..add(start, field(data, 20)?)?;
        validate_blocks(data, compressed.end)?;
        Ok(Self {
            compressed,
            decoded_bytes,
            nominal_sfnt,
            unchanged_sfnt,
            flavor,
            tables,
        })
    }

    fn table(&self, tag: &[u8; 4]) -> Option<&Table> {
        self.tables
            .binary_search_by_key(tag, |table| table.tag)
            .ok()
            .map(|index| &self.tables[index])
    }

    fn check_reconstruction(
        &self,
        data: &[u8],
        check: &mut Check<'_>,
    ) -> Result<(), FontAdmissionError> {
        let mut output = self.unchanged_sfnt;
        let mut glyph_work = 0;
        if let Some(glyf) = self
            .table(b"glyf")
            .filter(|table| table.transform == Transform::Glyf)
        {
            let bounds = glyf::preflight(&data[glyf.stream.clone()], check)?;
            let loca = self
                .table(b"loca")
                .ok_or_else(|| invalid("WOFF2 transformed loca missing"))?;
            if loca.original != bounds.loca {
                return Err(invalid("WOFF2 transformed loca extent"));
            }
            let maxp = self
                .table(b"maxp")
                .ok_or_else(|| invalid("WOFF2 maxp missing"))?;
            if usize::from(u16_at(&data[maxp.stream.clone()], 4)?) != bounds.glyphs {
                return Err(invalid("WOFF2 transformed glyph count differs from maxp"));
            }
            let head = self
                .table(b"head")
                .ok_or_else(|| invalid("WOFF2 head missing"))?;
            if u16_at(&data[head.stream.clone()], 50)? != bounds.index_format {
                return Err(invalid("WOFF2 transformed glyph format differs from head"));
            }
            output = add(output, aligned(bounds.output)?)?;
            output = add(output, aligned(bounds.loca)?)?;
            glyph_work = bounds.work;
            if let Some(hmtx) = self
                .table(b"hmtx")
                .filter(|table| table.transform == Transform::Hmtx)
            {
                let hhea = self
                    .table(b"hhea")
                    .ok_or_else(|| invalid("WOFF2 hhea missing"))?;
                let metrics = usize::from(u16_at(&data[hhea.stream.clone()], 34)?);
                if metrics == 0 || metrics > bounds.glyphs {
                    return Err(invalid("WOFF2 transformed hmtx metrics"));
                }
                let length = 2 * (metrics + bounds.glyphs);
                if hmtx.original != length {
                    return Err(invalid("WOFF2 transformed hmtx extent"));
                }
                output = add(output, aligned(length)?)?;
                // Decoded arrays, generated table, and renderer copy coexist.
                glyph_work = add(glyph_work, 4 * length)?;
            }
        }
        // A geometric Vec growth can hold the old (< output) and new
        // (at most 2*output) allocations concurrently. A nominal initial
        // capacity above output stays as-is until possible shrink-to-fit.
        let sfnt_work = (3 * output).max(add(self.nominal_sfnt, output)?);
        let working = add(add(data.len(), sfnt_work)?, glyph_work)?;
        if output > MAX_FONT_COST || working > MAX_TRANSIENT - STRUCTURAL_WORK {
            return Err(resource("WOFF2 reconstruction exceeds working byte bound"));
        }
        Ok(())
    }

    fn validate_sfnt(&self, sfnt: &[u8]) -> Result<(), FontAdmissionError> {
        let count = usize::from(u16_at(sfnt, 4)?);
        if array_at::<4>(sfnt, 0)? != self.flavor || count != self.tables.len() {
            return Err(invalid("WOFF2 reconstructed SFNT flavor or count"));
        }
        let header = 12 + count * 16;
        let entries = sfnt
            .get(12..header)
            .ok_or_else(|| invalid("WOFF2 reconstructed directory truncated"))?;
        let mut previous = None;
        let mut ranges = Vec::with_capacity(count);
        for entry in entries.as_chunks::<16>().0 {
            let tag = array_at::<4>(entry, 0)?;
            if previous.is_some_and(|last| last >= tag) || self.table(&tag).is_none() {
                return Err(invalid("WOFF2 reconstructed SFNT tags"));
            }
            previous = Some(tag);
            let offset = field(entry, 8)?;
            let length = field(entry, 12)?;
            let end = add(offset, length)?;
            if offset < header || !offset.is_multiple_of(4) || end > sfnt.len() {
                return Err(invalid("WOFF2 reconstructed SFNT table extent"));
            }
            if length != 0 {
                ranges.push(offset..end);
            }
        }
        ranges.sort_unstable_by_key(|range| range.start);
        if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err(invalid("WOFF2 reconstructed SFNT tables overlap"));
        }
        Ok(())
    }
}

fn validate_transforms(tables: &[Table], flavor: [u8; 4]) -> Result<(), FontAdmissionError> {
    let transformed_glyf = tables
        .iter()
        .position(|table| table.transform == Transform::Glyf);
    let transformed_loca = tables
        .iter()
        .position(|table| table.transform == Transform::Loca);
    if transformed_glyf.map(|index| index + 1) != transformed_loca {
        return Err(invalid("WOFF2 transformed loca must follow glyf"));
    }
    if flavor == *b"OTTO" && transformed_glyf.is_some() {
        return Err(invalid("WOFF2 CFF cannot use TrueType glyph transforms"));
    }
    if tables
        .iter()
        .any(|table| table.transform == Transform::Hmtx)
        && transformed_glyf.is_none()
    {
        return Err(FontAdmissionError::Unsupported(
            "WOFF2 hmtx transform without transformed glyf",
        ));
    }
    Ok(())
}

fn validate_blocks(data: &[u8], compressed_end: usize) -> Result<(), FontAdmissionError> {
    let metadata_offset = field(data, 28)?;
    let metadata_length = field(data, 32)?;
    let metadata_original = field(data, 36)?;
    let private_offset = field(data, 40)?;
    let private_length = field(data, 44)?;
    if (metadata_offset == 0) != (metadata_length == 0)
        || (metadata_offset == 0) != (metadata_original == 0)
        || (private_offset == 0) != (private_length == 0)
    {
        return Err(invalid("WOFF2 optional block extents"));
    }
    let mut end = compressed_end;
    for (offset, length) in [
        (metadata_offset, metadata_length),
        (private_offset, private_length),
    ] {
        if offset != 0 {
            if offset != aligned(end)? {
                return Err(invalid("overlapping or misplaced WOFF2 optional block"));
            }
            zero_padding(data, end..offset)?;
            end = add(offset, length)?;
        }
    }
    if data.len() > aligned(end)? {
        return Err(invalid("unexpected trailing WOFF2 data"));
    }
    zero_padding(data, end..data.len())
}

fn zero_padding(data: &[u8], range: Range<usize>) -> Result<(), FontAdmissionError> {
    if !data
        .get(range)
        .is_some_and(|bytes| bytes.iter().all(|byte| *byte == 0))
    {
        return Err(invalid(
            "WOFF2 block lies outside input or has nonzero padding",
        ));
    }
    Ok(())
}

fn take_byte(data: &mut &[u8]) -> Result<u8, FontAdmissionError> {
    let (&byte, rest) = data
        .split_first()
        .ok_or_else(|| invalid("truncated WOFF2 directory"))?;
    *data = rest;
    Ok(byte)
}

fn base128(bytes: &mut &[u8]) -> Result<usize, FontAdmissionError> {
    let mut value = 0u32;
    for digit in 0..5 {
        let byte = take_byte(bytes)?;
        if digit == 0 && byte == 0x80 {
            return Err(invalid("leading zero in WOFF2 UIntBase128"));
        }
        value = value
            .checked_mul(128)
            .and_then(|value| value.checked_add(u32::from(byte & 127)))
            .ok_or_else(|| invalid("WOFF2 UIntBase128 overflow"))?;
        if byte & 128 == 0 {
            return Ok(value as usize);
        }
    }
    Err(invalid("unterminated WOFF2 UIntBase128"))
}

fn add(left: usize, right: usize) -> Result<usize, FontAdmissionError> {
    left.checked_add(right)
        .ok_or_else(|| resource("WOFF2 extent overflow"))
}

fn aligned(size: usize) -> Result<usize, FontAdmissionError> {
    size.checked_next_multiple_of(4)
        .ok_or_else(|| resource("WOFF2 alignment overflow"))
}

fn array_at<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N], FontAdmissionError> {
    data.get(offset..offset + N)
        .and_then(|bytes| bytes.first_chunk::<N>().copied())
        .ok_or_else(|| invalid("truncated WOFF2 or font table field"))
}

fn u16_at(data: &[u8], offset: usize) -> Result<u16, FontAdmissionError> {
    Ok(u16::from_be_bytes(array_at(data, offset)?))
}

fn field(data: &[u8], offset: usize) -> Result<usize, FontAdmissionError> {
    Ok(u32::from_be_bytes(array_at(data, offset)?) as usize)
}

fn invalid(reason: &'static str) -> FontAdmissionError {
    FontAdmissionError::InvalidData(reason)
}

fn resource(reason: &'static str) -> FontAdmissionError {
    FontAdmissionError::ResourceLimit(reason)
}
