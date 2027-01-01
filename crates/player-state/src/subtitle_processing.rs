//! Independent bounded subtitle processing authority, separate from display policy.
use crate::{
    Error, Recovery, Store, boolean, corrupt, field, preflight, read_bounded_document, uint,
};
use player_core::subtitle_processing::SubtitleProcessingPreferences;
use serde_json::{Value, json};
use std::path::Path;
const MAX_SETTINGS_BYTES: usize = 512;
pub(super) const OWNED: [&str; 3] = [
    "subtitle-processing.json",
    "subtitle-processing.previous.json",
    "subtitle-processing.pending.json",
];
#[derive(Debug)]
pub struct LoadedSubtitleProcessingPreferences {
    pub preferences: SubtitleProcessingPreferences,
    pub recovery: Recovery,
}
impl Store {
    pub fn load_subtitle_processing_preferences(
        &self,
    ) -> Result<LoadedSubtitleProcessingPreferences, Error> {
        let loaded = self.read_subtitle_processing_preferences()?;
        if loaded.recovery != Recovery::Empty {
            self.check_recorded_sources(&OWNED)?;
        }
        Ok(loaded)
    }
    fn read_subtitle_processing_preferences(
        &self,
    ) -> Result<LoadedSubtitleProcessingPreferences, Error> {
        self.ensure_open()?;
        let primary = match read_settings(&self.directory.join(OWNED[0])) {
            Ok(Some(preferences)) => {
                return Ok(LoadedSubtitleProcessingPreferences {
                    preferences,
                    recovery: Recovery::Primary,
                });
            }
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        match read_settings(&self.directory.join(OWNED[1]))? {
            Some(preferences) => Ok(LoadedSubtitleProcessingPreferences {
                preferences,
                recovery: Recovery::Backup,
            }),
            None => {
                primary?;
                Ok(LoadedSubtitleProcessingPreferences {
                    preferences: SubtitleProcessingPreferences::default(),
                    recovery: Recovery::Empty,
                })
            }
        }
    }
    pub fn save_subtitle_processing_preferences(
        &mut self,
        preferences: &SubtitleProcessingPreferences,
    ) -> Result<(), Error> {
        self.load_subtitle_processing_preferences()?;
        let bytes = serde_json::to_vec(
            &json!({"version":1,"separation_enabled":preferences.separation_enabled}),
        )
        .map_err(|e| corrupt(&e.to_string()))?;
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
    /// Explicit durable true overrides a previously imported false after restart.
    pub fn reset_subtitle_processing_preferences(&mut self) -> Result<(), Error> {
        self.save_subtitle_processing_preferences(&SubtitleProcessingPreferences::default())
    }
}
fn read_settings(path: &Path) -> Result<Option<SubtitleProcessingPreferences>, Error> {
    read_bounded_document(
        path,
        MAX_SETTINGS_BYTES,
        "subtitle processing preferences exceed 512 bytes",
        decode,
    )
}
fn decode(bytes: &[u8]) -> Result<SubtitleProcessingPreferences, Error> {
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::Bounds(
            "subtitle processing preferences exceed 512 bytes",
        ));
    }
    preflight(bytes)?;
    let value: Value = serde_json::from_slice(bytes).map_err(|e| corrupt(&e.to_string()))?;
    let version = uint(field(&value, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    if value.as_object().map(|o| o.len()) != Some(2) {
        return Err(corrupt("invalid subtitle processing preference fields"));
    }
    Ok(SubtitleProcessingPreferences {
        separation_enabled: boolean(field(&value, "separation_enabled")?)?,
    })
}
