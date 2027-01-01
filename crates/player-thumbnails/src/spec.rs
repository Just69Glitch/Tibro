//! Persistent parameters deliberately contain no native stream IDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailSpec {
    pub(crate) video_ordinal: u32,
    pub(crate) target_ns: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailError(pub(crate) &'static str);
impl std::fmt::Display for ThumbnailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ThumbnailError {}

impl ThumbnailSpec {
    pub fn new(
        video_ordinal: u32,
        target_ns: u64,
        width: u32,
        height: u32,
    ) -> Result<Self, ThumbnailError> {
        if video_ordinal >= 128
            || target_ns > i64::MAX as u64
            || !(1..=512).contains(&width)
            || !(1..=512).contains(&height)
        {
            return Err(ThumbnailError(
                "thumbnail parameters outside supported bounds",
            ));
        }
        Ok(Self {
            video_ordinal,
            target_ns,
            width,
            height,
        })
    }
    pub(crate) fn parameters(&self) -> Vec<u8> {
        // Selection policy1, contain1, autoorientation1, native default SDR1,
        // tightly packed RGB8 P6 encoding1. Bump operation version for changes.
        let mut parameters = vec![1, 1, 1, 1, 1];
        parameters.extend_from_slice(&self.video_ordinal.to_le_bytes());
        parameters.extend_from_slice(&self.target_ns.to_le_bytes());
        parameters.extend_from_slice(&self.width.to_le_bytes());
        parameters.extend_from_slice(&self.height.to_le_bytes());
        parameters
    }
}
