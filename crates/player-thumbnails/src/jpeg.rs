//! Exact JPEG admission. The compressed cap is checked before the decoder copies input.
use crate::{AtlasGeometry, JpegSpec, RgbImage, ThumbnailError};
use crate::{
    Metrics,
    cost::{CostCounter, CostPhase},
};
use image::{
    ImageDecoder,
    codecs::jpeg::{JpegDecoder, JpegEncoder},
};
use player_cache::ReadLease;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

pub(crate) const JPEG_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const RGB_BYTES: usize = 1280 * 540 * 3;

pub fn read_jpeg(lease: &mut ReadLease, spec: &JpegSpec) -> Result<RgbImage, ThumbnailError> {
    read_impl(lease, spec, None)
}
pub(crate) fn read_jpeg_measured(
    lease: &mut ReadLease,
    spec: &JpegSpec,
    metrics: &Arc<Metrics>,
) -> Result<RgbImage, ThumbnailError> {
    read_impl(lease, spec, Some(metrics))
}
fn read_impl(
    lease: &mut ReadLease,
    spec: &JpegSpec,
    metrics: Option<&Arc<Metrics>>,
) -> Result<RgbImage, ThumbnailError> {
    let span = metrics.map(|m| m.span(CostPhase::LeaseRead));
    let result = (|| {
        if lease.len() > JPEG_BYTES {
            return Err(ThumbnailError("JPEG artifact outside admitted bounds"));
        }
        lease
            .seek(SeekFrom::Start(0))
            .map_err(|_| ThumbnailError("JPEG lease seek failed"))?;
        let mut bytes = Vec::with_capacity(lease.len() as usize);
        let read = lease.take(JPEG_BYTES + 1).read_to_end(&mut bytes);
        if let Some(m) = metrics {
            m.add_cost(CostCounter::LeaseBytesRead, bytes.len() as u64);
        }
        read.map_err(|_| ThumbnailError("JPEG lease read failed"))?;
        Ok(bytes)
    })();
    if let Some(span) = span {
        span.finish(result.is_ok());
    }
    let bytes: Vec<u8> = result?;
    let span = metrics.map(|m| m.span(CostPhase::JpegDecode));
    let result = decode_owned(bytes, spec);
    if let Some(span) = span {
        span.finish(result.is_ok());
    }
    if let (Some(m), Ok(image)) = (metrics, &result) {
        m.add_cost(CostCounter::DecodedRgbBytes, image.pixels.len() as u64);
    }
    result
}

fn dimensions(geometry: AtlasGeometry) -> Result<(u32, u32, usize), ThumbnailError> {
    let bad = || ThumbnailError("JPEG geometry outside admitted bounds");
    if geometry.cell_width == 0
        || geometry.cell_height == 0
        || geometry.columns == 0
        || geometry.columns > 8
        || geometry.rows == 0
        || geometry.rows > 6
        || geometry.cell_count == 0
        || geometry.cell_count > 48
        || u32::from(geometry.cell_count)
            > geometry
                .columns
                .checked_mul(geometry.rows)
                .ok_or_else(bad)?
    {
        return Err(bad());
    }
    let width = geometry
        .cell_width
        .checked_mul(geometry.columns)
        .ok_or_else(bad)?;
    let height = geometry
        .cell_height
        .checked_mul(geometry.rows)
        .ok_or_else(bad)?;
    let bytes = rgb_length(width, height)?;
    Ok((width, height, bytes))
}
fn rgb_length(width: u32, height: u32) -> Result<usize, ThumbnailError> {
    let bad = || ThumbnailError("JPEG RGB dimensions outside admitted bounds");
    if width == 0 || height == 0 || width > 1280 || height > 540 {
        return Err(bad());
    }
    let count = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(3))
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(bad)?;
    if count > RGB_BYTES {
        return Err(bad());
    }
    Ok(count)
}
fn decode_owned(bytes: Vec<u8>, spec: &JpegSpec) -> Result<RgbImage, ThumbnailError> {
    // Constructor makes its own compressed copy before limits can be applied.
    if bytes.len() as u64 > JPEG_BYTES {
        return Err(ThumbnailError("JPEG artifact outside admitted bounds"));
    }
    let (width, height, length) = dimensions(spec.geometry())?;
    // Consuming the cursor lets the constructor drop this first compressed Vec
    // immediately after copying it, before output allocation or pixel decode.
    let mut decoder =
        JpegDecoder::new(Cursor::new(bytes)).map_err(|_| ThumbnailError("JPEG header invalid"))?;
    if decoder.dimensions() != (width, height)
        || decoder.color_type() != image::ColorType::Rgb8
        || decoder.total_bytes() != length as u64
    {
        return Err(ThumbnailError("JPEG format differs from operation key"));
    }
    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(RGB_BYTES as u64);
    decoder
        .set_limits(limits)
        .map_err(|_| ThumbnailError("JPEG decoder limits rejected"))?;
    let mut pixels = vec![0; length];
    decoder
        .read_image(&mut pixels)
        .map_err(|_| ThumbnailError("JPEG pixels invalid"))?;
    Ok(RgbImage {
        width,
        height,
        pixels,
    })
}
#[derive(Default)]
struct CappedWriter {
    bytes: Vec<u8>,
}
impl Write for CappedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|n| n as u64 > JPEG_BYTES)
        {
            return Err(std::io::Error::other("JPEG encoded byte cap exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub(crate) fn encode(image: &RgbImage, quality: u8) -> Result<Vec<u8>, ThumbnailError> {
    if !(1..=100).contains(&quality) || rgb_length(image.width, image.height)? != image.pixels.len()
    {
        return Err(ThumbnailError("JPEG encoder input outside admitted bounds"));
    }
    let mut writer = CappedWriter::default();
    JpegEncoder::new_with_quality(&mut writer, quality)
        .encode(
            &image.pixels,
            image.width,
            image.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|_| ThumbnailError("JPEG encode failed or exceeded byte cap"))?;
    Ok(writer.bytes)
}
pub fn crop_cell(
    image: &RgbImage,
    geometry: AtlasGeometry,
    cell: u8,
) -> Result<RgbImage, ThumbnailError> {
    let (width, height, length) = dimensions(geometry)?;
    if cell >= geometry.cell_count
        || (image.width, image.height) != (width, height)
        || image.pixels.len() != length
    {
        return Err(ThumbnailError("JPEG crop outside admitted bounds"));
    }
    let column = u32::from(cell) % geometry.columns;
    let row = u32::from(cell) / geometry.columns;
    let row_bytes = geometry.cell_width as usize * 3;
    let mut pixels = Vec::with_capacity(row_bytes * geometry.cell_height as usize);
    for y in row * geometry.cell_height..(row + 1) * geometry.cell_height {
        let start =
            (y as usize * width as usize + column as usize * geometry.cell_width as usize) * 3;
        pixels.extend_from_slice(&image.pixels[start..start + row_bytes]);
    }
    Ok(RgbImage {
        width: geometry.cell_width,
        height: geometry.cell_height,
        pixels,
    })
}
