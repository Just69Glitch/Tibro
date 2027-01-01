//! Independent audio preparation preferences and exact source-version overrides.
use crate::{
    Budget, Error, MAX_DOCUMENT, MAX_RECORDS, Recovery, SourceIdentity, Store, boolean, corrupt,
    encode_value, field, parse_source, preflight, read_bounded_document, same_path, source_value,
    uint,
};
use player_core::audio_processing::{ProcessingMode, ProcessingOverride, ProcessingPreferences};
use serde_json::{Value, json};
use std::path::Path;

pub(super) const OWNED: [&str; 3] = [
    "audio-processing.json",
    "audio-processing.previous.json",
    "audio-processing.pending.json",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessingSettings {
    pub preferences: ProcessingPreferences,
    overrides: Vec<(SourceIdentity, ProcessingOverride)>,
    idle_interval: std::time::Duration,
}
impl Default for ProcessingSettings {
    fn default() -> Self {
        Self {
            preferences: ProcessingPreferences::default(),
            overrides: Vec::new(),
            idle_interval: std::time::Duration::from_secs(3),
        }
    }
}
impl ProcessingSettings {
    /// Saved playback inactivity threshold, independent of worker idleness.
    pub fn idle_interval(&self) -> std::time::Duration {
        self.idle_interval
    }
    pub fn set_idle_interval_seconds(&mut self, seconds: f64) -> Result<(), Error> {
        if !seconds.is_finite() || !(1.0..=30.0).contains(&seconds) {
            return Err(corrupt("idle interval must be within 1 to 30 seconds"));
        }
        self.idle_interval = std::time::Duration::from_secs_f64(seconds);
        Ok(())
    }
    pub fn override_for(&self, source: &SourceIdentity) -> ProcessingOverride {
        self.overrides
            .iter()
            .find(|(key, _)| key == source)
            .map_or(ProcessingOverride::Inherit, |(_, mode)| *mode)
    }
    pub fn set_override(
        &mut self,
        source: SourceIdentity,
        mode: ProcessingOverride,
    ) -> Result<(), Error> {
        Budget::default().source(&source)?;
        if mode == ProcessingOverride::Inherit {
            self.overrides.retain(|(key, _)| key != &source);
        } else if let Some(row) = self.overrides.iter_mut().find(|(key, _)| {
            same_path(
                Path::new(&key.canonical_path),
                Path::new(&source.canonical_path),
            )
        }) {
            *row = (source, mode);
        } else {
            if self.overrides.len() >= MAX_RECORDS {
                return Err(Error::Bounds("processing overrides exceed 256 sources"));
            }
            self.overrides.push((source, mode));
        }
        Ok(())
    }
    fn decode_override(
        &mut self,
        source: SourceIdentity,
        mode: ProcessingOverride,
    ) -> Result<(), Error> {
        if self.overrides.iter().any(|(key, _)| {
            same_path(
                Path::new(&key.canonical_path),
                Path::new(&source.canonical_path),
            )
        }) {
            return Err(corrupt("duplicate processing source path"));
        }
        self.set_override(source, mode)
    }
    fn encoded(&self) -> Result<Vec<u8>, Error> {
        let p = self.preferences;
        let overrides = self
            .overrides
            .iter()
            .map(|(key, mode)| json!({"source":source_value(key),"mode":mode.as_str()}))
            .collect::<Vec<_>>();
        encode_value(
            &json!({"version":1,"mode":p.mode.as_str(),"confirm_on_demand":p.confirm_on_demand,
            "idle_preparation":p.idle_preparation,"separation_enabled":p.separation_enabled,"overrides":overrides,
            "idle_interval_seconds":self.idle_interval.as_secs_f64()}),
        )
    }
}

pub struct LoadedProcessingSettings {
    pub settings: ProcessingSettings,
    pub recovery: Recovery,
}

fn mode(v: &Value) -> Result<ProcessingMode, Error> {
    v.as_str()
        .and_then(ProcessingMode::parse)
        .ok_or_else(|| corrupt("unsupported audio processing mode"))
}
fn override_mode(v: &Value) -> Result<ProcessingOverride, Error> {
    v.as_str()
        .and_then(ProcessingOverride::parse)
        .ok_or_else(|| corrupt("unsupported audio processing override"))
}

fn read(path: &Path) -> Result<Option<ProcessingSettings>, Error> {
    read_bounded_document(
        path,
        MAX_DOCUMENT,
        "audio processing settings exceed 2 MiB",
        decode,
    )
}
fn decode(bytes: &[u8]) -> Result<ProcessingSettings, Error> {
    preflight(bytes)?;
    let v: Value = serde_json::from_slice(bytes).map_err(|e| corrupt(&e.to_string()))?;
    let version = uint(field(&v, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    if !matches!(v.as_object().map(|v| v.len()), Some(6 | 7))
        || (v.as_object().is_some_and(|v| v.len() == 7) && v.get("idle_interval_seconds").is_none())
    {
        return Err(corrupt("invalid audio processing settings fields"));
    }
    let mut out = ProcessingSettings {
        preferences: ProcessingPreferences {
            mode: mode(field(&v, "mode")?)?,
            confirm_on_demand: boolean(field(&v, "confirm_on_demand")?)?,
            idle_preparation: boolean(field(&v, "idle_preparation")?)?,
            separation_enabled: boolean(field(&v, "separation_enabled")?)?,
        },
        ..Default::default()
    };
    if let Some(value) = v.get("idle_interval_seconds") {
        let seconds = value
            .as_f64()
            .ok_or_else(|| corrupt("invalid idle interval"))?;
        out.set_idle_interval_seconds(seconds)?;
    }
    let rows = field(&v, "overrides")?
        .as_array()
        .ok_or_else(|| corrupt("invalid processing override list"))?;
    if rows.len() > MAX_RECORDS {
        return Err(Error::Bounds("processing overrides exceed 256 sources"));
    }
    for row in rows {
        let source = field(row, "source")?;
        if row.as_object().map(|v| v.len()) != Some(2)
            || source.as_object().map(|v| v.len()) != Some(3)
        {
            return Err(corrupt("invalid processing override entry"));
        }
        let selected = override_mode(field(row, "mode")?)?;
        if selected == ProcessingOverride::Inherit {
            return Err(corrupt("inherited processing override must be absent"));
        }
        out.decode_override(parse_source(source)?, selected)?;
    }
    Ok(out)
}
impl Store {
    pub fn load_processing_settings(&self) -> Result<LoadedProcessingSettings, Error> {
        self.ensure_open()?;
        let primary = read(&self.directory.join(OWNED[0]));
        let (settings, recovery) = match primary {
            Ok(Some(value)) => (value, Recovery::Primary),
            Ok(None) | Err(Error::Corrupt(_)) => match read(&self.directory.join(OWNED[1]))? {
                Some(value) => (value, Recovery::Backup),
                None => {
                    primary?;
                    (ProcessingSettings::default(), Recovery::Empty)
                }
            },
            Err(e) => return Err(e),
        };
        if recovery != Recovery::Empty {
            self.check_recorded_sources(&OWNED)?;
        }
        for (key, _) in &settings.overrides {
            self.check_source_path(Path::new(&key.canonical_path))?;
        }
        Ok(LoadedProcessingSettings { settings, recovery })
    }
    pub fn save_processing_settings(&mut self, settings: &ProcessingSettings) -> Result<(), Error> {
        let prior = self.load_processing_settings()?.settings;
        self.check_owned_paths(&OWNED)?;
        self.check_recorded_sources(&OWNED)?;
        for (source, mode) in &settings.overrides {
            self.check_source_path(Path::new(&source.canonical_path))?;
            // Global edits and unrelated removals need not reopen every old
            // file. A newly requested override must still identify this version.
            if prior.override_for(source) != *mode {
                source.check_fresh()?;
            }
        }
        let bytes = settings.encoded()?;
        match read(&self.directory.join(OWNED[2])) {
            Ok(_) | Err(Error::Corrupt(_)) => {}
            Err(e) => return Err(e),
        }
        self.save_family_with_reader(
            &OWNED,
            &bytes,
            |path| read(path).map(|v| v.map(|_| ())),
            true,
        )
    }
}
