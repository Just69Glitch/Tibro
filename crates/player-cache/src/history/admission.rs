//! Reopen authenticated old data while retaining today's reservation limits.
use super::*;

impl Cache {
    pub fn open_authenticated_with_admission_limits(
        options: CacheOptions,
        attestation: &RootAttestation,
    ) -> Result<Self, CacheError> {
        Self::open_authenticated_with_index_limits(
            options,
            attestation,
            crate::ownership::STRUCTURAL_LIMITS,
        )
    }
}
