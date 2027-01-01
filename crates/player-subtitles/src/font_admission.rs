//! Shared safe font admission and encoded/decoded extent accounting.
//!
//! WOFF1 costs its encoded bytes plus the independently reconstructed SFNT extent.
//! Informational metadata and private bytes are range-checked, then ignored; their
//! declared decoded sizes never request an allocation. Other formats keep raw cost
//! so existing callers retain their own format-specific checks.
//! Raw OTTO/CFF1 admission also checks the bounded header and Name INDEX before
//! native registration. It does not validate DICTs, charstrings or glyph semantics.
//! Present optional blocks require nonzero stored lengths (and metadata requires
//! nonzero original length), a conservative subset of permissive native headers.

use flate2::{Decompress, FlushDecompress, Status};

mod cff1;
mod woff2;
pub use woff2::{PreparedWoff2, prepare_woff2, woff2_untransformed_extent};

const MAX_FONT_COST: usize = 16 * 1024 * 1024;
const SCRATCH_SIZE: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontAdmissionError {
    Unsupported(&'static str),
    InvalidData(&'static str),
    ResourceLimit(&'static str),
}

impl std::fmt::Display for FontAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(message)
            | Self::InvalidData(message)
            | Self::ResourceLimit(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for FontAdmissionError {}

/// Computes a font's admission charge without decoding compressed WOFF1 tables.
/// WOFF1 structure is checked independently of its claimed `totalSfntSize`.
pub fn font_cost(data: &[u8]) -> Result<usize, FontAdmissionError> {
    Ok(plan(data)?.cost)
}

/// Checks the complete cost before validating compressed WOFF1 table streams.
/// Decoded bytes are discarded through bounded scratch storage.
pub fn admit_font(data: &[u8], allowance: usize) -> Result<usize, FontAdmissionError> {
    let plan = plan(data)?;
    if plan.cost > allowance {
        return Err(FontAdmissionError::ResourceLimit(
            "font allowance exhausted",
        ));
    }
    if data.starts_with(b"OTTO") {
        cff1::validate_raw_sfnt(data)?;
    }
    let mut scratch = [0; SCRATCH_SIZE];
    for table in plan.tables {
        if table.compressed < table.original {
            validate_stream(
                bytes(data, table.offset, table.compressed)?,
                table.original,
                &mut scratch,
            )?;
        }
    }
    Ok(plan.cost)
}

struct AdmissionPlan {
    cost: usize,
    tables: Vec<Table>,
}

struct Table {
    offset: usize,
    compressed: usize,
    original: usize,
}

fn invalid(message: &'static str) -> FontAdmissionError {
    FontAdmissionError::InvalidData(message)
}

fn plan(data: &[u8]) -> Result<AdmissionPlan, FontAdmissionError> {
    if data.is_empty() {
        return Err(FontAdmissionError::InvalidData("empty font"));
    }
    if data.starts_with(b"wOF2") {
        return Err(FontAdmissionError::Unsupported("WOFF2 font"));
    }
    if data.len() > MAX_FONT_COST {
        return Err(FontAdmissionError::ResourceLimit("font exceeds 16 MiB"));
    }
    if !data.starts_with(b"wOFF") {
        return Ok(AdmissionPlan {
            cost: data.len(),
            tables: Vec::new(),
        });
    }
    bytes(data, 0, 44)?;
    match u32_at(data, 4)? {
        0x0001_0000 | 0x4f54_544f => {}
        _ => return Err(FontAdmissionError::Unsupported("unsupported WOFF1 flavor")),
    }
    if field(data, 8)? != data.len() || u16_at(data, 14)? != 0 {
        return Err(invalid("invalid WOFF1 length or reserved field"));
    }
    let count = usize::from(u16_at(data, 12)?);
    if !(1..=4095).contains(&count) {
        return Err(invalid("invalid WOFF1 table count"));
    }
    let directory_end = count
        .checked_mul(20)
        .and_then(|n| n.checked_add(44))
        .ok_or_else(|| invalid("WOFF1 directory overflow"))?;
    if directory_end >= data.len() {
        return Err(invalid("truncated WOFF1 directory or missing table data"));
    }
    let sfnt_directory_end = count
        .checked_mul(16)
        .and_then(|n| n.checked_add(12))
        .ok_or_else(|| invalid("SFNT directory overflow"))?;
    let total_sfnt = field(data, 16)?;
    if sfnt_directory_end >= total_sfnt {
        return Err(invalid("WOFF1 has no decoded table extent"));
    }
    let mut decoded = sfnt_directory_end;
    let mut tables = Vec::with_capacity(count);
    let mut previous_tag = 0;
    let mut required = 0u8;
    for index in 0..count {
        // count is bounded and directory_end was checked above.
        let at = 44 + 20 * index;
        let tag = u32_at(data, at)?;
        if tag <= previous_tag {
            return Err(invalid(
                "WOFF1 table tags must be nonzero and strictly sorted",
            ));
        }
        previous_tag = tag;
        required |= match tag {
            0x636d_6170 => 1, // cmap
            0x6865_6164 => 2, // head
            0x6d61_7870 => 4, // maxp
            0x6e61_6d65 => 8, // name
            _ => 0,
        };
        let table = Table {
            offset: field(data, at + 4)?,
            compressed: field(data, at + 8)?,
            original: field(data, at + 12)?,
        };
        if table.compressed > table.original || !table.offset.is_multiple_of(4) {
            return Err(invalid("invalid WOFF1 table length or alignment"));
        }
        bytes(data, table.offset, table.compressed)?;
        decoded = decoded
            .checked_add(round4(table.original)?)
            .ok_or_else(|| invalid("decoded SFNT extent overflow"))?;
        tables.push(table);
    }
    if required != 15 || decoded != total_sfnt {
        return Err(invalid(
            "missing required WOFF1 table or incorrect SFNT extent",
        ));
    }

    // Physical order need not follow tag order. Empty entries at a shared offset
    // precede the nonempty entry so they consume no invented payload extent.
    tables.sort_unstable_by_key(|table| (table.offset, table.compressed));
    let mut cursor = directory_end;
    for table in &tables {
        if table.offset != cursor {
            return Err(invalid("WOFF1 table overlap or noncontiguous placement"));
        }
        let end = table
            .offset
            .checked_add(table.compressed)
            .ok_or_else(|| invalid("WOFF1 table extent overflow"))?;
        cursor = round4(end)?;
        zero_padding(data, end, cursor)?;
    }
    validate_optional_blocks(data, cursor)?;
    let cost = data
        .len()
        .checked_add(decoded)
        .ok_or_else(|| invalid("font cost overflow"))?;
    if cost > MAX_FONT_COST {
        return Err(FontAdmissionError::ResourceLimit(
            "font cost exceeds 16 MiB",
        ));
    }
    Ok(AdmissionPlan { cost, tables })
}

fn validate_optional_blocks(data: &[u8], mut cursor: usize) -> Result<(), FontAdmissionError> {
    let meta_offset = field(data, 24)?;
    let meta_length = field(data, 28)?;
    let meta_original = field(data, 32)?;
    if meta_offset == 0 {
        if meta_length != 0 || meta_original != 0 {
            return Err(invalid("inconsistent WOFF1 metadata fields"));
        }
    } else {
        if meta_length == 0 || meta_original == 0 || meta_offset != cursor {
            return Err(invalid("invalid WOFF1 metadata placement or fields"));
        }
        bytes(data, meta_offset, meta_length)?;
        cursor = meta_offset
            .checked_add(meta_length)
            .ok_or_else(|| invalid("WOFF1 metadata extent overflow"))?;
    }
    let private_offset = field(data, 36)?;
    let private_length = field(data, 40)?;
    if private_offset == 0 {
        if private_length != 0 {
            return Err(invalid("inconsistent WOFF1 private fields"));
        }
    } else {
        let aligned = round4(cursor)?;
        if private_length == 0 || private_offset != aligned {
            return Err(invalid("invalid WOFF1 private block placement or fields"));
        }
        zero_padding(data, cursor, aligned)?;
        bytes(data, private_offset, private_length)?;
        cursor = private_offset
            .checked_add(private_length)
            .ok_or_else(|| invalid("WOFF1 private extent overflow"))?;
    }
    if cursor != data.len() {
        return Err(invalid("incorrect WOFF1 final file extent"));
    }
    Ok(())
}

fn bytes(data: &[u8], start: usize, length: usize) -> Result<&[u8], FontAdmissionError> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid("WOFF1 range overflow"))?;
    data.get(start..end)
        .ok_or_else(|| invalid("WOFF1 range outside input"))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, FontAdmissionError> {
    let value = bytes(data, at, 4)?
        .try_into()
        .map_err(|_| invalid("truncated WOFF1 field"))?;
    Ok(u32::from_be_bytes(value))
}

fn u16_at(data: &[u8], at: usize) -> Result<u16, FontAdmissionError> {
    let value = bytes(data, at, 2)?
        .try_into()
        .map_err(|_| invalid("truncated WOFF1 field"))?;
    Ok(u16::from_be_bytes(value))
}

fn field(data: &[u8], at: usize) -> Result<usize, FontAdmissionError> {
    usize::try_from(u32_at(data, at)?).map_err(|_| invalid("WOFF1 field overflow"))
}

fn round4(value: usize) -> Result<usize, FontAdmissionError> {
    value
        .checked_add(3)
        .map(|value| value & !3)
        .ok_or_else(|| invalid("WOFF1 alignment overflow"))
}

fn zero_padding(data: &[u8], start: usize, end: usize) -> Result<(), FontAdmissionError> {
    let length = end
        .checked_sub(start)
        .ok_or_else(|| invalid("WOFF1 padding overflow"))?;
    if bytes(data, start, length)?.iter().any(|byte| *byte != 0) {
        return Err(invalid("nonzero WOFF1 padding"));
    }
    Ok(())
}

fn validate_stream(
    input: &[u8],
    original: usize,
    scratch: &mut [u8; SCRATCH_SIZE],
) -> Result<(), FontAdmissionError> {
    let mut decoder = Decompress::new(true);
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let consumed =
            usize::try_from(before_in).map_err(|_| invalid("WOFF1 decoder input overflow"))?;
        let produced =
            usize::try_from(before_out).map_err(|_| invalid("WOFF1 decoder output overflow"))?;
        let remaining = original
            .checked_sub(produced)
            .ok_or_else(|| invalid("WOFF1 table expands beyond original length"))?;
        // The extra one-byte probe lets an exact-length output consume its zlib
        // trailer, while detecting expansion past the declaration immediately.
        let output_length = if remaining == 0 {
            1
        } else {
            remaining.min(SCRATCH_SIZE)
        };
        let tail = input
            .get(consumed..)
            .ok_or_else(|| invalid("WOFF1 decoder consumed beyond input"))?;
        let status = decoder
            .decompress(tail, &mut scratch[..output_length], FlushDecompress::None)
            .map_err(|_| invalid("invalid compressed WOFF1 table"))?;
        if decoder.total_out() > original as u64 || decoder.total_in() > input.len() as u64 {
            return Err(invalid("WOFF1 compressed table length mismatch"));
        }
        if status == Status::StreamEnd {
            if decoder.total_in() != input.len() as u64 || decoder.total_out() != original as u64 {
                return Err(invalid("WOFF1 compressed table length mismatch"));
            }
            return Ok(());
        }
        if decoder.total_in() == before_in && decoder.total_out() == before_out {
            return Err(invalid("truncated or stalled compressed WOFF1 table"));
        }
    }
}
