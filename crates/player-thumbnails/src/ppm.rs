use crate::spec::ThumbnailError;
#[derive(PartialEq, Eq)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}
impl std::fmt::Debug for RgbImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RgbImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pixel_bytes", &self.pixels.len())
            .finish()
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Result<RgbImage, ThumbnailError> {
    let bad = || ThumbnailError("invalid P6 thumbnail");
    if bytes.len() > 1024 * 1024 || !bytes.starts_with(b"P6\n") {
        return Err(bad());
    }
    let dimensions_end = bytes[3..]
        .iter()
        .position(|b| *b == b'\n')
        .map(|n| n + 3)
        .ok_or_else(bad)?;
    if dimensions_end > 11 || bytes.get(dimensions_end + 1..dimensions_end + 5) != Some(b"255\n") {
        return Err(bad());
    }
    let dimensions = std::str::from_utf8(&bytes[3..dimensions_end]).map_err(|_| bad())?;
    let (width, height) = dimensions.split_once(' ').ok_or_else(bad)?;
    let dimension = |text: &str| -> Result<u32, ThumbnailError> {
        if text.is_empty() || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let value: u32 = text.parse().map_err(|_| bad())?;
        if !(1..=512).contains(&value) {
            return Err(bad());
        }
        Ok(value)
    };
    let width = dimension(width)?;
    let height = dimension(height)?;
    let pixels = &bytes[dimensions_end + 5..];
    if pixels.len() != width as usize * height as usize * 3 {
        return Err(bad());
    }
    Ok(RgbImage {
        width,
        height,
        pixels: pixels.to_vec(),
    })
}
