use crate::{
    Document, Error, IncrementPreferencesDocument, PlaylistManifest, Recovery, Store,
    SubtitleSource, corrupt, field, preflight, read_bounded_document, read_document, uint,
};
use player_core::cache_location_settings::CacheLocationSettings;
use serde_json::{Value, json};
use std::path::Path;

mod destination_guard;

const MAX_SETTINGS_BYTES: usize = 32_768;
pub(super) const OWNED: [&str; 3] = [
    "cache-location-settings.json",
    "cache-location-settings.previous.json",
    "cache-location-settings.pending.json",
];

pub struct LoadedCacheLocationSettings {
    pub settings: CacheLocationSettings,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_cache_location_settings(&self) -> Result<LoadedCacheLocationSettings, Error> {
        self.ensure_open()?;
        let primary = match read_settings(&self.directory.join(OWNED[0])) {
            Ok(Some(settings)) => {
                self.check_recorded_sources(&OWNED)?;
                return Ok(LoadedCacheLocationSettings {
                    settings,
                    recovery: Recovery::Primary,
                });
            }
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        match read_settings(&self.directory.join(OWNED[1]))? {
            Some(settings) => {
                self.check_recorded_sources(&OWNED)?;
                Ok(LoadedCacheLocationSettings {
                    settings,
                    recovery: Recovery::Backup,
                })
            }
            None => {
                primary?;
                Ok(LoadedCacheLocationSettings {
                    settings: CacheLocationSettings::default(),
                    recovery: Recovery::Empty,
                })
            }
        }
    }

    pub fn save_cache_location_settings(
        &mut self,
        value: &CacheLocationSettings,
    ) -> Result<(), Error> {
        self.load_cache_location_settings()?;
        value
            .validate()
            .map_err(|_| corrupt("invalid cache location settings"))?;
        let bytes = serde_json::to_vec(&json!({
            "version": 1,
            "parent_override": value.parent_override,
        }))
        .map_err(|_| corrupt("invalid cache location settings"))?;
        self.check_owned_paths(&OWNED)?;
        self.check_recorded_sources(&OWNED)?;
        match read_settings(&self.directory.join(OWNED[2])) {
            Ok(_) | Err(Error::Corrupt(_)) => {}
            Err(error) => return Err(error),
        }
        self.save_family_with_reader(
            &OWNED,
            &bytes,
            |path| read_settings(path).map(|value| value.map(|_| ())),
            true,
        )
    }

    pub fn check_cache_destination(
        &self,
        parent: &Path,
        initial_source: Option<&Path>,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        let parent = destination_guard::GuardedPath::new(parent)?;
        parent.check_disjoint(&destination_guard::GuardedPath::new(&self.directory)?)?;
        if let Some(source) = initial_source {
            parent.check_disjoint_from_file(source)?;
        }
        for name in &super::STATE_FAMILY[..2] {
            if let Some(document) = read_document(
                &self.directory.join(name),
                IncrementPreferencesDocument::decode,
            )? {
                check_document_destination(&parent, &document.document.document.document.document)?;
            }
        }
        for name in &super::playlist_manifest::OWNED[..2] {
            if let Some(document) =
                read_document(&self.directory.join(name), PlaylistManifest::decode)?
            {
                for row in document.rows {
                    parent.check_disjoint_from_file(&row.path)?;
                }
            }
        }
        Ok(())
    }
}

fn check_document_destination(
    parent: &destination_guard::GuardedPath,
    document: &Document,
) -> Result<(), Error> {
    let states = document
        .media
        .iter()
        .map(|row| &row.defaults)
        .chain(document.items.iter().map(|row| &row.state));
    let sources =
        document
            .media
            .iter()
            .map(|row| &row.identity)
            .chain(document.items.iter().map(|row| &row.media))
            .chain(document.audio_overrides.iter().map(|row| &row.identity))
            .chain(states.flat_map(|state| &state.subtitles).filter_map(
                |layer| match &layer.source {
                    SubtitleSource::External(source) => Some(source),
                    SubtitleSource::Embedded(_) => None,
                },
            ));
    for source in sources {
        parent.check_disjoint_from_file(Path::new(&source.canonical_path))?;
    }
    Ok(())
}

fn read_settings(path: &Path) -> Result<Option<CacheLocationSettings>, Error> {
    read_bounded_document(
        path,
        MAX_SETTINGS_BYTES,
        "cache location settings exceeds 32768 bytes",
        decode,
    )
}

fn decode(bytes: &[u8]) -> Result<CacheLocationSettings, Error> {
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::Bounds("cache location settings exceeds 32768 bytes"));
    }
    preflight(bytes)?;
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| corrupt("invalid cache location settings JSON"))?;
    let version = uint(field(&value, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    if value.as_object().map(|object| object.len()) != Some(2) {
        return Err(corrupt("invalid cache location settings object fields"));
    }
    let parent_override = match field(&value, "parent_override")? {
        Value::Null => None,
        Value::String(path) => Some(path.clone()),
        _ => return Err(corrupt("invalid cache location parent override")),
    };
    let settings = CacheLocationSettings { parent_override };
    settings
        .validate()
        .map_err(|_| corrupt("invalid cache location settings"))?;
    Ok(settings)
}
