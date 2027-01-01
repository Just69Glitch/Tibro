//! Portable opt-in policy for expiration of old derived cache payloads.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheExpirySettings {
    pub enabled: bool,
}
