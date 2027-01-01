//! Bounded independent thumbnail settings.
use crate::{
    Error, Recovery, Store, boolean, corrupt, field, preflight, read_bounded_document, uint,
};
use player_core::thumbnail_policy::{GenerationMode, GenerationPolicy, ThumbnailPreferences};
use serde_json::{Value, json};
use std::path::Path;

const MAX_SETTINGS_BYTES: usize = 1024;

pub(super) const OWNED: [&str; 3] = [
    "thumbnail-preferences.json",
    "thumbnail-preferences.previous.json",
    "thumbnail-preferences.pending.json",
];

pub struct LoadedThumbnailPreferences {
    pub preferences: ThumbnailPreferences,
    pub recovery: Recovery,
    /// Saved, not only the usual ones.
    pub chosen: bool,
}

impl Store {
    pub fn load_thumbnail_preferences(&self) -> Result<LoadedThumbnailPreferences, Error> {
        let loaded = self.read_thumbnail_preferences()?;
        if loaded.recovery != Recovery::Empty {
            self.check_recorded_sources(&OWNED)?;
        }
        Ok(loaded)
    }

    fn read_thumbnail_preferences(&self) -> Result<LoadedThumbnailPreferences, Error> {
        self.ensure_open()?;
        let primary = match read_settings(&self.directory.join(OWNED[0])) {
            Ok(Some(preferences)) => {
                return Ok(LoadedThumbnailPreferences {
                    preferences,
                    recovery: Recovery::Primary,
                    chosen: true,
                });
            }
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        match read_settings(&self.directory.join(OWNED[1]))? {
            Some(preferences) => Ok(LoadedThumbnailPreferences {
                preferences,
                recovery: Recovery::Backup,
                chosen: true,
            }),
            None => {
                primary?;
                Ok(LoadedThumbnailPreferences {
                    preferences: ThumbnailPreferences::default(),
                    recovery: Recovery::Empty,
                    chosen: false,
                })
            }
        }
    }

    pub fn save_thumbnail_preferences(
        &mut self,
        preferences: &ThumbnailPreferences,
    ) -> Result<(), Error> {
        self.load_thumbnail_preferences()?;
        let bytes = serde_json::to_vec(&json!({
            "version": 1,
            "preview_mode": preferences.preview.mode.as_str(),
            "preview_enabled": preferences.preview.enabled,
            "timeline_mode": preferences.timeline.mode.as_str(),
            "timeline_enabled": preferences.timeline.enabled,
        }))
        .map_err(|error| corrupt(&error.to_string()))?;
        self.check_owned_paths(&OWNED)?;
        self.check_recorded_sources(&OWNED)?;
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

fn read_settings(path: &Path) -> Result<Option<ThumbnailPreferences>, Error> {
    read_bounded_document(
        path,
        MAX_SETTINGS_BYTES,
        "thumbnail preferences exceeds 1024 bytes",
        decode,
    )
}

fn decode(bytes: &[u8]) -> Result<ThumbnailPreferences, Error> {
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::Bounds("thumbnail preferences exceeds 1024 bytes"));
    }
    preflight(bytes)?;
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
    let version = uint(field(&value, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    if value.as_object().map(|value| value.len()) != Some(5) {
        return Err(corrupt("invalid thumbnail preference fields"));
    }
    let mode = |name| -> Result<GenerationMode, Error> {
        field(&value, name)?
            .as_str()
            .and_then(GenerationMode::parse)
            .ok_or_else(|| corrupt("invalid thumbnail generation mode"))
    };
    Ok(ThumbnailPreferences {
        preview: GenerationPolicy {
            mode: mode("preview_mode")?,
            enabled: boolean(field(&value, "preview_enabled")?)?,
        },
        timeline: GenerationPolicy {
            mode: mode("timeline_mode")?,
            enabled: boolean(field(&value, "timeline_enabled")?)?,
        },
    })
}
