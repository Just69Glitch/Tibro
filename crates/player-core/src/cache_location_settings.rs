//! Portable saved text for the cache parent override.

pub const CACHE_LOCATION_PATH_MAX_BYTES: usize = 4096;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct CacheLocationSettings {
    pub parent_override: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheLocationSettingsError {
    Empty,
    Nul,
    PathBytes,
}

impl CacheLocationSettings {
    pub fn validate(&self) -> Result<(), CacheLocationSettingsError> {
        if let Some(path) = &self.parent_override {
            if path.is_empty() {
                return Err(CacheLocationSettingsError::Empty);
            }
            if path.contains('\0') {
                return Err(CacheLocationSettingsError::Nul);
            }
            if path.len() > CACHE_LOCATION_PATH_MAX_BYTES {
                return Err(CacheLocationSettingsError::PathBytes);
            }
        }
        Ok(())
    }
}
