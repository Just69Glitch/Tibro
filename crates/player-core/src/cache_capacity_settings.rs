//! Portable allocation limits for the indexed cache.

const MIB: u64 = 1024 * 1024;
const MIN_OWNED_BYTES: u64 = 32 * MIB;
const MAX_OWNED_BYTES: u64 = 500 * 1024 * MIB;
const MAX_ARTIFACT_BYTES: u64 = 1024 * MIB;
// Match the cache owner's reservation for two bounded indexes and bookkeeping.
const METADATA_RESERVED_BYTES: u64 = 16 * MIB + 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheCapacitySettings {
    pub owned_bytes: u64,
    pub artifact_bytes: u64,
}

impl Default for CacheCapacitySettings {
    fn default() -> Self {
        Self {
            owned_bytes: 512 * MIB,
            artifact_bytes: 64 * MIB,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheCapacitySettingsError {
    OwnedBytesOutOfBounds,
    ArtifactBytesOutOfBounds,
    ArtifactExceedsPayloadCapacity,
}

impl CacheCapacitySettings {
    pub fn validate(&self) -> Result<(), CacheCapacitySettingsError> {
        if !(MIN_OWNED_BYTES..=MAX_OWNED_BYTES).contains(&self.owned_bytes) {
            return Err(CacheCapacitySettingsError::OwnedBytesOutOfBounds);
        }
        if !(1..=MAX_ARTIFACT_BYTES).contains(&self.artifact_bytes) {
            return Err(CacheCapacitySettingsError::ArtifactBytesOutOfBounds);
        }
        if self.artifact_bytes > self.owned_bytes - METADATA_RESERVED_BYTES {
            return Err(CacheCapacitySettingsError::ArtifactExceedsPayloadCapacity);
        }
        Ok(())
    }
}

impl std::fmt::Display for CacheCapacitySettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::OwnedBytesOutOfBounds => "cache capacity must be between 32 MiB and 500 GiB",
            Self::ArtifactBytesOutOfBounds => {
                "cache artifact capacity must be between 1 byte and 1 GiB"
            }
            Self::ArtifactExceedsPayloadCapacity => {
                "cache artifact capacity exceeds space left after the metadata reservation"
            }
        })
    }
}

impl std::error::Error for CacheCapacitySettingsError {}
