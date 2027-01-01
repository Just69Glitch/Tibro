use crate::{Error, Recovery, Store, corrupt, field, preflight, read_bounded_document, uint};
use player_core::cache_capacity_settings::CacheCapacitySettings;
use serde_json::{Value, json};
use std::path::Path;

const MAX_SETTINGS_BYTES: usize = 1024;
const MAX_V1_OWNED_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub(super) const OWNED: [&str; 3] = [
    "cache-capacity-settings.json",
    "cache-capacity-settings.previous.json",
    "cache-capacity-settings.pending.json",
];

pub struct LoadedCacheCapacitySettings {
    pub settings: CacheCapacitySettings,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_cache_capacity_settings(&self) -> Result<LoadedCacheCapacitySettings, Error> {
        self.ensure_open()?;
        let primary = match read_settings(&self.directory.join(OWNED[0])) {
            Ok(Some(settings)) => {
                return Ok(LoadedCacheCapacitySettings {
                    settings,
                    recovery: Recovery::Primary,
                });
            }
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        // Pending is uncommitted. Only the two committed slots can supply authority.
        match read_settings(&self.directory.join(OWNED[1]))? {
            Some(settings) => Ok(LoadedCacheCapacitySettings {
                settings,
                recovery: Recovery::Backup,
            }),
            None => {
                primary?;
                Ok(LoadedCacheCapacitySettings {
                    settings: CacheCapacitySettings::default(),
                    recovery: Recovery::Empty,
                })
            }
        }
    }

    pub fn save_cache_capacity_settings(
        &mut self,
        settings: &CacheCapacitySettings,
    ) -> Result<(), Error> {
        // An unreadable committed family cannot be replaced by saving or resetting.
        self.load_cache_capacity_settings()?;
        let bytes = encode(settings)?;
        self.check_owned_paths(&OWNED)?;
        self.check_recorded_sources(&OWNED)?;
        // The committed-slot checks in save_family_with_reader protect primary
        // and backup. Preserve future, oversized or unreadable pending files too.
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

pub(super) fn encode(settings: &CacheCapacitySettings) -> Result<Vec<u8>, Error> {
    settings
        .validate()
        .map_err(|error| corrupt(&error.to_string()))?;
    // Old readers must reject extended values as unsupported before trying a backup.
    let version = if settings.owned_bytes > MAX_V1_OWNED_BYTES {
        2
    } else {
        1
    };
    serde_json::to_vec(&json!({
        "version": version,
        "owned_bytes": settings.owned_bytes,
        "artifact_bytes": settings.artifact_bytes,
    }))
    .map_err(|error| corrupt(&error.to_string()))
}

fn read_settings(path: &Path) -> Result<Option<CacheCapacitySettings>, Error> {
    read_bounded_document(
        path,
        MAX_SETTINGS_BYTES,
        "cache capacity settings exceeds 1024 bytes",
        decode,
    )
}

pub(super) fn decode(bytes: &[u8]) -> Result<CacheCapacitySettings, Error> {
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::Bounds("cache capacity settings exceeds 1024 bytes"));
    }
    // Validate duplicate keys and depth before parsing into a JSON Value.
    preflight(bytes)?;
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
    let version = uint(field(&value, "version")?)?;
    if !matches!(version, 1 | 2) {
        return Err(Error::UnsupportedVersion(version));
    }
    if value.as_object().map(|object| object.len()) != Some(3) {
        return Err(corrupt("invalid cache capacity settings object fields"));
    }
    let settings = CacheCapacitySettings {
        owned_bytes: uint(field(&value, "owned_bytes")?)?,
        artifact_bytes: uint(field(&value, "artifact_bytes")?)?,
    };
    if version == 1 && settings.owned_bytes > MAX_V1_OWNED_BYTES {
        return Err(corrupt("cache capacity must be between 32 MiB and 64 GiB"));
    }
    settings
        .validate()
        .map_err(|error| corrupt(&error.to_string()))?;
    Ok(settings)
}
