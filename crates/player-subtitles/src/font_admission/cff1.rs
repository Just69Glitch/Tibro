//! Narrow raw OTTO/CFF1 header and Name INDEX admission, without allocation.
//!
//! Adobe Technical Note 5176 (4 Dec 2003), sections 3, 5, 6 and 7:
//! https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf
//! OpenType adds the single Name INDEX entry constraint:
//! https://learn.microsoft.com/en-us/typography/opentype/spec/cff
//! No DICT, charstring, charset, glyph, name-content or checksum interpretation.

use super::{FontAdmissionError, invalid};

pub(super) fn validate_raw_sfnt(data: &[u8]) -> Result<(), FontAdmissionError> {
    let header = range(data, 0, 12)?;
    let count = usize::from(u16::from_be_bytes([header[4], header[5]]));
    if !(1..=4096).contains(&count) {
        return Err(invalid("invalid OTTO table count"));
    }
    // The bounded table count makes the directory arithmetic and linear scan
    // independent of claimed CFF lengths. No font-derived allocation occurs.
    let directory_length = count * 16;
    let directory_end = 12 + directory_length;
    let directory = range(data, 12, directory_length)?;
    let mut cff = None;
    for entry in directory.as_chunks::<16>().0 {
        if &entry[..4] != b"CFF " {
            continue;
        }
        if cff.is_some() {
            return Err(invalid("duplicate CFF1 table"));
        }
        let offset = field(entry, 8)?;
        let length = field(entry, 12)?;
        if offset < directory_end {
            return Err(invalid("CFF1 table overlaps OTTO directory"));
        }
        cff = Some(range(data, offset, length)?);
    }
    // CFF2 and other previously opaque OTTO contents retain their current
    // behavior; this check makes no new support claim for them.
    if let Some(cff) = cff {
        validate_header_and_name(cff)?;
    }
    Ok(())
}

fn validate_header_and_name(cff: &[u8]) -> Result<(), FontAdmissionError> {
    let header = range(cff, 0, 4)?;
    if header[0] != 1 {
        return Err(invalid("invalid CFF1 major version"));
    }
    let header_size = usize::from(header[2]);
    if header_size < 4 || !(1..=4).contains(&header[3]) {
        return Err(invalid("invalid CFF1 header size or offset size"));
    }
    // Honor hdrSize and tolerate minor-version/header extensions as required
    // by the CFF1 format. The Name INDEX must have exactly one OpenType font.
    let index_header = range(cff, header_size, 3)?;
    if u16::from_be_bytes([index_header[0], index_header[1]]) != 1 {
        return Err(invalid("CFF1 Name INDEX must contain one font"));
    }
    let width = usize::from(index_header[2]);
    if !(1..=4).contains(&width) {
        return Err(invalid("invalid CFF1 Name INDEX offset size"));
    }
    let offsets = range(cff, header_size + 3, width * 2)?;
    let first = offset(&offsets[..width]);
    let last = offset(&offsets[width..]);
    if first != 1 || last < first {
        return Err(invalid("invalid CFF1 Name INDEX offsets"));
    }
    let length =
        usize::try_from(last - 1).map_err(|_| invalid("CFF1 Name INDEX length overflow"))?;
    range(cff, header_size + 3 + width * 2, length)?;
    Ok(())
}

fn offset(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0, |value, byte| (value << 8) | u32::from(*byte))
}

fn field(bytes: &[u8], at: usize) -> Result<usize, FontAdmissionError> {
    let value = offset(range(bytes, at, 4)?);
    usize::try_from(value).map_err(|_| invalid("CFF1 SFNT field overflow"))
}

fn range(data: &[u8], start: usize, length: usize) -> Result<&[u8], FontAdmissionError> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid("CFF1 range overflow"))?;
    data.get(start..end)
        .ok_or_else(|| invalid("CFF1 range outside input"))
}
