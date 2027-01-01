use crate::{Error, Recovery, Store, corrupt, field, preflight, regular_or_missing, uint};
use player_core::cache_prune_settings::CachePruneSettings;
use serde_json::{Value, json};
use std::{fs::File, io::Read, path::Path};

const MAX_SETTINGS_BYTES: usize = 1024;
pub(super) const OWNED: [&str; 3] = [
    "cache-prune-settings.json",
    "cache-prune-settings.previous.json",
    "cache-prune-settings.pending.json",
];

pub struct LoadedCachePruneSettings {
    pub settings: CachePruneSettings,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_cache_prune_settings(&self) -> Result<LoadedCachePruneSettings, Error> {
        self.ensure_open()?;
        // Pending has never committed and cannot become authoritative on load.
        let primary = read_settings(&self.directory.join(OWNED[0]));
        match primary {
            Ok(Some(settings)) => {
                return Ok(LoadedCachePruneSettings {
                    settings,
                    recovery: Recovery::Primary,
                });
            }
            Err(error @ Error::UnsupportedVersion(_)) | Err(error @ Error::Io(_)) => {
                return Err(error);
            }
            _ => (),
        }
        match read_settings(&self.directory.join(OWNED[1])) {
            Ok(Some(settings)) => Ok(LoadedCachePruneSettings {
                settings,
                recovery: Recovery::Backup,
            }),
            Ok(None) => match primary {
                Ok(None) => Ok(LoadedCachePruneSettings {
                    settings: CachePruneSettings::default(),
                    recovery: Recovery::Empty,
                }),
                Err(error) => Err(error),
                _ => unreachable!(),
            },
            Err(error) => Err(error),
        }
    }

    pub fn save_cache_prune_settings(
        &mut self,
        settings: &CachePruneSettings,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        // Saving or resetting must not replace an unavailable committed family.
        // Missing data and a readable recovery backup remain valid starting points.
        self.load_cache_prune_settings()?;
        settings
            .validate()
            .map_err(|error| corrupt(&error.to_string()))?;
        let bytes = serde_json::to_vec(&json!({
            "version": 1,
            "target_payload_charge_bytes": settings.target_payload_charge_bytes,
        }))
        .map_err(|error| corrupt(&error.to_string()))?;
        self.check_owned_paths(&OWNED)?;
        // These filenames are newly claimed. Every complete committed source
        // document must be understood before a new family can replace a file.
        // The converse does not apply: an unreadable settings sidecar must not
        // prevent ordinary playback or playlist publication.
        // Capacity names are outside the prune family's existing source guard.
        self.check_recorded_sources(&[])?;
        for name in OWNED {
            match read_settings(&self.directory.join(name)) {
                Ok(_) | Err(Error::Corrupt(_)) => (),
                // Preserve unknown versions, unreadable paths and all oversized
                // slots, including uncommitted pending data, before any mutation.
                Err(error) => return Err(error),
            }
        }
        self.save_family(&OWNED, &bytes, |bytes| decode(bytes).map(|_| ()), true)
    }
}

fn read_settings(path: &Path) -> Result<Option<CachePruneSettings>, Error> {
    if !regular_or_missing(path)? {
        return Ok(None);
    }
    let mut file = File::open(path)?;
    if file.metadata()?.len() > MAX_SETTINGS_BYTES as u64 {
        return Err(Error::Bounds("cache prune settings exceeds 1024 bytes"));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take((MAX_SETTINGS_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    decode(&bytes).map(Some)
}

fn decode(bytes: &[u8]) -> Result<CachePruneSettings, Error> {
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::Bounds("cache prune settings exceeds 1024 bytes"));
    }
    // Reuse duplicate-key and nesting rejection before Value can erase them.
    preflight(bytes)?;
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
    let version = uint(field(&value, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected cache prune settings object"))?;
    if object.len() != 2 || !object.contains_key("target_payload_charge_bytes") {
        return Err(corrupt("invalid cache prune settings object fields"));
    }
    let settings = CachePruneSettings {
        target_payload_charge_bytes: match field(&value, "target_payload_charge_bytes")? {
            Value::Null => None,
            value => Some(uint(value)?),
        },
    };
    settings
        .validate()
        .map_err(|error| corrupt(&error.to_string()))?;
    Ok(settings)
}
