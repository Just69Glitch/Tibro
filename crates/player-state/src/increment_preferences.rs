use super::*;
use player_core::increment_settings::IncrementPreferences;
use player_core::shortcuts::BindingOverride;

/// Complete additive envelope retaining every earlier public literal shape.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IncrementPreferencesDocument {
    pub document: ShortcutPreferencesDocument,
    pub increment_preferences: Option<IncrementPreferences>,
}
impl From<Document> for IncrementPreferencesDocument {
    fn from(document: Document) -> Self {
        Self::from(ShortcutPreferencesDocument::from(document))
    }
}
impl From<SubtitleSelectionDocument> for IncrementPreferencesDocument {
    fn from(document: SubtitleSelectionDocument) -> Self {
        Self::from(ShortcutPreferencesDocument::from(document))
    }
}
impl From<WindowPreferencesDocument> for IncrementPreferencesDocument {
    fn from(document: WindowPreferencesDocument) -> Self {
        Self::from(ShortcutPreferencesDocument::from(document))
    }
}
impl From<ShortcutPreferencesDocument> for IncrementPreferencesDocument {
    fn from(document: ShortcutPreferencesDocument) -> Self {
        Self {
            document,
            increment_preferences: None,
        }
    }
}
impl IncrementPreferencesDocument {
    /// Validate and encode once before a worker checks for an available destination.
    pub fn prepare_save(&self) -> Result<PreparedPlaybackSave<'_>, Error> {
        Ok(PreparedPlaybackSave {
            document: &self.document.document.document.document,
            bytes: self.encode()?,
        })
    }

    pub fn validate(&self) -> Result<(), Error> {
        self.document.validate()?;
        if let Some(preferences) = self.increment_preferences {
            preferences
                .validate()
                .map_err(|error| corrupt(&error.to_string()))?;
        }
        Ok(())
    }
    pub fn effective_increment_preferences(&self) -> IncrementPreferences {
        self.increment_preferences.unwrap_or_default()
    }
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        // Builds that do not know a second language must see that the file is newer. They would
        // take an unknown field for damage and go back to the previous file.
        let selection = &self.document.document.document;
        let second_language = (selection.document.audio_preferences.as_ref())
            .is_some_and(|preferences| preferences.second_language.is_some())
            || (selection.subtitle_preferences.as_ref())
                .is_some_and(|preferences| preferences.second_language.is_some());
        if self.increment_preferences.is_none() && !second_language {
            return self.document.encode();
        }
        let mut value = selection.value();
        value["version"] = json!(if second_language { 8 } else { 7 });
        if let Some(preferences) = self.document.document.window_preferences {
            value["window_preferences"] =
                json!({"pause_when_minimized":preferences.pause_when_minimized});
        }
        if let Some(preferences) = self
            .document
            .shortcut_preferences
            .as_ref()
            .filter(|preferences| !preferences.overrides.is_empty())
        {
            let overrides = preferences
                .overrides
                .iter()
                .map(|(action, binding)| {
                    let binding = match binding {
                        BindingOverride::Unbound => Value::Null,
                        BindingOverride::Bound(chord) => {
                            json!({"key":chord.key(),"modifiers":chord.modifiers().bits()})
                        }
                    };
                    (action.stable_id().to_owned(), binding)
                })
                .collect::<serde_json::Map<String, Value>>();
            value["shortcut_preferences"] = json!({"overrides":overrides});
        }
        if let Some(preferences) = self.increment_preferences {
            value["increment_preferences"] = json!({"volume_step_percent":preferences.volume_step_percent,"rate_step_presets":preferences.rate_step_presets});
        }
        encode_value(&value)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        preflight(bytes)?;
        let value: Value =
            serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
        let version = uint(field(&value, "version")?)?;
        if !(1..=8).contains(&version) {
            return Err(Error::UnsupportedVersion(version));
        }
        let subtitle_preferences = match version {
            4 => Some(subtitle_selection::parse_preferences(field(
                &value,
                "subtitle_preferences",
            )?)?),
            5..=8 => value
                .get("subtitle_preferences")
                .map(subtitle_selection::parse_preferences)
                .transpose()?,
            _ => None,
        };
        let window_preferences = match version {
            5 => Some(window_preferences::parse_preferences(field(
                &value,
                "window_preferences",
            )?)?),
            6..=8 => value
                .get("window_preferences")
                .map(window_preferences::parse_preferences)
                .transpose()?,
            _ => None,
        };
        let shortcut_preferences = match version {
            6 => Some(shortcut_preferences::parse_preferences(field(
                &value,
                "shortcut_preferences",
            )?)?),
            7 | 8 => value
                .get("shortcut_preferences")
                .map(shortcut_preferences::parse_preferences)
                .transpose()?,
            _ => None,
        };
        let result = Self {
            document: ShortcutPreferencesDocument {
                document: WindowPreferencesDocument {
                    document: SubtitleSelectionDocument {
                        document: Document::decode_value(&value, version)?,
                        subtitle_preferences,
                    },
                    window_preferences,
                },
                shortcut_preferences,
            },
            increment_preferences: match version {
                7 => Some(parse_preferences(field(&value, "increment_preferences")?)?),
                8 => (value.get("increment_preferences"))
                    .map(parse_preferences)
                    .transpose()?,
                _ => None,
            },
        };
        result.validate()?;
        Ok(result)
    }
    pub fn set_increment_preferences(&mut self, value: IncrementPreferences) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.increment_preferences = Some(value);
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
    pub fn reset_increment_preferences(&mut self) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.increment_preferences = None;
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
    pub fn merge_playback_document(&mut self, update: Document) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.document.merge_playback_document(update)?;
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
}
fn parse_preferences(value: &Value) -> Result<IncrementPreferences, Error> {
    const KEYS: [&str; 2] = ["volume_step_percent", "rate_step_presets"];
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected increment preferences object"))?;
    if object.len() != KEYS.len() || KEYS.iter().any(|key| !object.contains_key(*key)) {
        return Err(corrupt("invalid increment preferences object fields"));
    }
    let preferences = IncrementPreferences {
        volume_step_percent: u8::try_from(uint(field(value, "volume_step_percent")?)?)
            .map_err(|_| corrupt("invalid volume step percentage points"))?,
        rate_step_presets: u8::try_from(uint(field(value, "rate_step_presets")?)?)
            .map_err(|_| corrupt("invalid rate step preset count"))?,
    };
    preferences
        .validate()
        .map_err(|error| corrupt(&error.to_string()))?;
    Ok(preferences)
}
/// Canonical bytes coupled to the document whose paths the destination must check.
pub struct PreparedPlaybackSave<'a> {
    document: &'a Document,
    bytes: Vec<u8>,
}

impl PreparedPlaybackSave<'_> {
    /// Validate the destination and rotate the same state files as an ordinary save.
    pub fn commit(self, store: &mut Store) -> Result<(), Error> {
        store.save_encoded(self.document, &self.bytes, |bytes| {
            IncrementPreferencesDocument::decode(bytes).map(|_| ())
        })
    }
}

pub struct LoadedIncrementPreferences {
    pub document: IncrementPreferencesDocument,
    pub recovery: Recovery,
}
impl Store {
    pub fn load_increment_preferences(&self) -> Result<LoadedIncrementPreferences, Error> {
        let (document, recovery) = self.load_document(IncrementPreferencesDocument::decode)?;
        Ok(LoadedIncrementPreferences { document, recovery })
    }
    pub fn save_increment_preferences(
        &mut self,
        document: &IncrementPreferencesDocument,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        document.prepare_save()?.commit(self)
    }
}
