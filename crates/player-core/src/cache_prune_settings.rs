//! Portable explicit cleanup target; unset disables saved Apply admission.

pub const MAX_CACHE_PRUNE_TARGET_BYTES: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CachePruneSettings {
    pub target_payload_charge_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePruneSettingsError {
    TargetTooLarge,
}

impl CachePruneSettings {
    pub fn validate(&self) -> Result<(), CachePruneSettingsError> {
        if self
            .target_payload_charge_bytes
            .is_some_and(|target| target > MAX_CACHE_PRUNE_TARGET_BYTES)
        {
            return Err(CachePruneSettingsError::TargetTooLarge);
        }
        Ok(())
    }
}

impl std::fmt::Display for CachePruneSettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("cache cleanup target exceeds 64 GiB of payload charge")
    }
}

impl std::error::Error for CachePruneSettingsError {}
