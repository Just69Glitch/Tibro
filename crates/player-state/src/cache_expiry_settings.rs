use crate::{Error, Recovery, Store, corrupt, field, preflight, read_bounded_document, uint};
use player_core::cache_expiry_settings::CacheExpirySettings;
use serde_json::{Value, json};
use std::path::Path;

const MAX_SETTINGS_BYTES: usize = 1024;
pub(super) const OWNED: [&str; 3] = [
    "cache-expiry-settings.json",
    "cache-expiry-settings.previous.json",
    "cache-expiry-settings.pending.json",
];

pub struct LoadedCacheExpirySettings {
    pub settings: CacheExpirySettings,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_cache_expiry_settings(&self) -> Result<LoadedCacheExpirySettings, Error> {
        let loaded = self.read_cache_expiry_settings()?;
        // A settings-shaped legacy original cannot authorize cache expiry.
        // An empty family can only supply the default Off policy.
        if loaded.recovery != Recovery::Empty {
            self.check_recorded_sources(&OWNED)?;
        }
        Ok(loaded)
    }

    fn read_cache_expiry_settings(&self) -> Result<LoadedCacheExpirySettings, Error> {
        self.ensure_open()?;
        let primary = match read_settings(&self.directory.join(OWNED[0])) {
            Ok(Some(settings)) => {
                return Ok(LoadedCacheExpirySettings {
                    settings,
                    recovery: Recovery::Primary,
                });
            }
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        // Pending is uncommitted. Only a preceding committed value can supply recovery.
        match read_settings(&self.directory.join(OWNED[1]))? {
            Some(settings) => Ok(LoadedCacheExpirySettings {
                settings,
                recovery: Recovery::Backup,
            }),
            None => {
                primary?;
                Ok(LoadedCacheExpirySettings {
                    settings: CacheExpirySettings::default(),
                    recovery: Recovery::Empty,
                })
            }
        }
    }

    pub fn save_cache_expiry_settings(
        &mut self,
        settings: &CacheExpirySettings,
    ) -> Result<(), Error> {
        // Saving and resetting require readable committed authority.
        self.read_cache_expiry_settings()?;
        let bytes = serde_json::to_vec(&json!({
            "version": 1,
            "enabled": settings.enabled,
        }))
        .map_err(|error| corrupt(&error.to_string()))?;
        self.check_owned_paths(&OWNED)?;
        // Earlier readers could have recorded originals at the new reserved names.
        self.check_recorded_sources(&OWNED)?;
        // Preserve a newer, oversized or unreadable pending file before publication.
        match read_settings(&self.directory.join(OWNED[2])) {
            Ok(_) | Err(Error::Corrupt(_)) => {}
            Err(error) => return Err(error),
        }
        self.save_family_with_reader(
            &OWNED,
            &bytes,
            |path| read_settings(path).map(|settings| settings.map(|_| ())),
            true,
        )
    }
}

fn read_settings(path: &Path) -> Result<Option<CacheExpirySettings>, Error> {
    read_bounded_document(
        path,
        MAX_SETTINGS_BYTES,
        "cache expiry settings exceeds 1024 bytes",
        decode,
    )
}

fn decode(bytes: &[u8]) -> Result<CacheExpirySettings, Error> {
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::Bounds("cache expiry settings exceeds 1024 bytes"));
    }
    preflight(bytes)?;
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
    let version = uint(field(&value, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    if value.as_object().map(|object| object.len()) != Some(2) {
        return Err(corrupt("invalid cache expiry settings object fields"));
    }
    let enabled = field(&value, "enabled")?
        .as_bool()
        .ok_or_else(|| corrupt("cache expiry enabled must be a boolean"))?;
    Ok(CacheExpirySettings { enabled })
}
