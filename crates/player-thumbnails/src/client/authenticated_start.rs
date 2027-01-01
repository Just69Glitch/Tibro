//! Authenticated successor startup reuses the existing Client/Background owners.
use super::{Client, ClientError, Entry, SpeculativePageBudget};
use player_cache::{CacheOptions, RootAttestation};

impl Client {
    pub fn start_authenticated(
        options: CacheOptions,
        entries: Vec<Entry>,
        expected: RootAttestation,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_opening(
            options,
            entries,
            SpeculativePageBudget::Unlimited,
            false,
            Some(expected),
        )
    }
}
