//! Narrow authenticated source retirement, refusing recovery of later work.
use super::*;
impl Cache {
    pub fn open_authenticated_for_retirement(
        options: CacheOptions,
        attestation: &RootAttestation,
        expected_epoch: u64,
    ) -> Result<Self, CacheError> {
        if expected_epoch == 0 {
            return Err(crate::invalid(ErrorCode::Invalid));
        }
        Self::open_authenticated_with_retirement_epoch(
            options,
            attestation,
            crate::ownership::STRUCTURAL_LIMITS,
            Some(expected_epoch),
        )
    }
}
