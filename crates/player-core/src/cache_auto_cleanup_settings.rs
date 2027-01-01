//! Portable target for opted-in automatic cache cleanup.

pub const MAX_CACHE_AUTO_CLEANUP_TARGET_BYTES: u64 = 500 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheAutoCleanupSettings {
    /// None turns automatic cleanup off. Zero deliberately targets all eligible payload.
    pub target_payload_charge_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheAutoCleanupSettingsError {
    TargetTooLarge,
}

impl CacheAutoCleanupSettings {
    pub fn validate(&self) -> Result<(), CacheAutoCleanupSettingsError> {
        if self
            .target_payload_charge_bytes
            .is_some_and(|target| target > MAX_CACHE_AUTO_CLEANUP_TARGET_BYTES)
        {
            return Err(CacheAutoCleanupSettingsError::TargetTooLarge);
        }
        Ok(())
    }
}

impl std::fmt::Display for CacheAutoCleanupSettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetTooLarge => formatter.write_str("automatic cleanup target exceeds 500 GiB"),
        }
    }
}

impl std::error::Error for CacheAutoCleanupSettingsError {}
