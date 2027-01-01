//! Check transformed glyph work before Wuff can allocate point/glyph arrays.
//! The flag and triplet streams consume at least one byte per simple point.
//! The conservative native outline bound is independent of advisory origLength.
use super::{Check, FontAdmissionError, add, field, invalid, resource, take_byte, u16_at};

pub(super) struct Bounds {
    pub(super) glyphs: usize,
    pub(super) index_format: u16,
    pub(super) loca: usize,
    pub(super) output: usize,
    pub(super) work: usize,
}

pub(super) fn preflight(data: &[u8], check: &mut Check<'_>) -> Result<Bounds, FontAdmissionError> {
    let flags = u16_at(data, 2)?;
    let glyphs = usize::from(u16_at(data, 4)?);
    let index_format = u16_at(data, 6)?;
    if u16_at(data, 0)? != 0 || flags & !1 != 0 || glyphs == 0 || index_format > 1 {
        return Err(invalid("WOFF2 transformed glyf header"));
    }
    let mut start = 36;
    let mut length = [0; 7];
    for (index, bytes) in length.iter_mut().enumerate() {
        *bytes = field(data, 8 + index * 4)?;
        start = add(start, *bytes)?;
    }
    let [
        contours_len,
        points_len,
        flags_len,
        triplet_len,
        composite_len,
        bbox_len,
        instruction_len,
    ] = length;
    let bbox_bitmap = glyphs.div_ceil(32) * 4;
    let overlaps = if flags == 1 { glyphs.div_ceil(8) } else { 0 };
    if contours_len != glyphs * 2 || bbox_len < bbox_bitmap || add(start, overlaps)? != data.len() {
        return Err(invalid("WOFF2 transformed glyph stream extents"));
    }
    let contours = &data[36..36 + contours_len];
    let points_begin = 36 + contours_len;
    let mut points = &data[points_begin..points_begin + points_len];
    let mut total_contours = 0usize;
    let mut total_points = 0usize;
    let mut max_contours = 0;
    let mut max_points = 0;
    for (index, contour) in contours.as_chunks::<2>().0.iter().enumerate() {
        if index % 64 == 0 {
            check()?;
        }
        let contour = usize::from(u16_at(contour, 0)?);
        if matches!(contour, 0 | 0xffff) {
            continue;
        }
        if contour > i16::MAX as usize {
            return Err(invalid("WOFF2 transformed glyph contour count"));
        }
        let mut points_in_glyph = 0usize;
        for index in 0..contour {
            if index % 64 == 0 {
                check()?;
            }
            let points_in_contour = usize::from(uint255(&mut points)?);
            if points_in_contour == 0 {
                return Err(invalid("WOFF2 simple glyph contains an empty contour"));
            }
            points_in_glyph += points_in_contour;
            if points_in_glyph > usize::from(u16::MAX) + 1 {
                return Err(invalid("WOFF2 glyph point count exceeds SFNT endpoint"));
            }
        }
        total_points = add(total_points, points_in_glyph)?;
        total_contours = add(total_contours, contour)?;
        if total_points > flags_len || total_points > triplet_len {
            return Err(invalid("WOFF2 glyph point count exceeds supplied data"));
        }
        max_points = max_points.max(points_in_glyph);
        max_contours = max_contours.max(contour);
    }
    if !points.is_empty() || total_points != flags_len {
        return Err(invalid(
            "WOFF2 transformed glyph streams have trailing point data",
        ));
    }

    // Native coordinates use at most one flag and two two-byte deltas per
    // point. Empty/simple/composite records are covered by the maximum
    // header, explicit contour endpoints, instructions, and up to 3 pad bytes.
    let point_bytes = total_points
        .checked_mul(5)
        .ok_or_else(|| resource("WOFF2 reconstructed glyph point extent"))?;
    let contour_bytes = total_contours
        .checked_mul(2)
        .ok_or_else(|| resource("WOFF2 reconstructed contour extent"))?;
    let mut output = add(point_bytes, contour_bytes)?;
    for bytes in [15 * glyphs, composite_len, instruction_len] {
        output = add(output, bytes)?;
    }
    // The dependency writes the short loca variant by narrowing a half-word
    // offset. Check that this can never truncate an actual decoded offset.
    if index_format == 0 && output > usize::from(u16::MAX) * 2 {
        return Err(resource(
            "WOFF2 short loca reconstruction exceeds offset capacity",
        ));
    }
    let loca = (glyphs + 1) * if index_format == 0 { 2 } else { 4 };
    // Cover overlapping old/new geometric Vec allocations for outlines and
    // per-glyph scratch, decoded points/contours, and the loca/xMin work arrays.
    let simple = 2 * max_contours + 5 * max_points;
    let scratch = add(simple.max(composite_len), 12 + usize::from(u16::MAX))?;
    let outline = (12 * glyphs).max(output);
    let work = add(
        add(3 * outline, 3 * scratch)?,
        16 * max_points + 2 * max_contours,
    )?;
    let work = add(work, 10 * (glyphs + 1))?;
    Ok(Bounds {
        glyphs,
        index_format,
        loca,
        output,
        work,
    })
}

fn uint255(data: &mut &[u8]) -> Result<u16, FontAdmissionError> {
    match take_byte(data)? {
        253 => {
            let bytes = [take_byte(data)?, take_byte(data)?];
            Ok(u16::from_be_bytes(bytes))
        }
        254 => Ok(506 + u16::from(take_byte(data)?)),
        255 => Ok(253 + u16::from(take_byte(data)?)),
        small => Ok(u16::from(small)),
    }
}
