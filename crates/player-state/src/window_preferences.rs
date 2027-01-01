use super::*;
use player_core::window_settings::WindowPreferences;

/// Additive complete envelope retaining every earlier public literal shape.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowPreferencesDocument {
    pub document: SubtitleSelectionDocument,
    pub window_preferences: Option<WindowPreferences>,
}

impl From<Document> for WindowPreferencesDocument {
    fn from(document: Document) -> Self {
        Self::from(SubtitleSelectionDocument::from(document))
    }
}

impl From<SubtitleSelectionDocument> for WindowPreferencesDocument {
    fn from(document: SubtitleSelectionDocument) -> Self {
        Self {
            document,
            window_preferences: None,
        }
    }
}

impl WindowPreferencesDocument {
    pub fn validate(&self) -> Result<(), Error> {
        self.document.validate()
    }

    pub fn effective_window_preferences(&self) -> WindowPreferences {
        self.window_preferences.unwrap_or_default()
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let Some(preferences) = self.window_preferences else {
            return self.document.encode();
        };
        self.validate()?;
        let mut value = self.document.value();
        value["version"] = json!(5);
        value["window_preferences"] = json!({
            "pause_when_minimized": preferences.pause_when_minimized,
        });
        encode_value(&value)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        preflight(bytes)?;
        let value: Value = serde_json::from_slice(bytes).map_err(|e| corrupt(&e.to_string()))?;
        let version = uint(field(&value, "version")?)?;
        if !(1..=5).contains(&version) {
            return Err(Error::UnsupportedVersion(version));
        }
        if version < 5 {
            return SubtitleSelectionDocument::decode(bytes).map(Self::from);
        }
        let result = Self {
            document: SubtitleSelectionDocument {
                document: Document::decode_value(&value, version)?,
                subtitle_preferences: value
                    .get("subtitle_preferences")
                    .map(subtitle_selection::parse_preferences)
                    .transpose()?,
            },
            window_preferences: Some(parse_preferences(field(&value, "window_preferences")?)?),
        };
        result.validate()?;
        Ok(result)
    }

    pub fn set_window_preferences(&mut self, value: WindowPreferences) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.window_preferences = Some(value);
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }

    pub fn reset_window_preferences(&mut self) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.window_preferences = None;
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

pub(super) fn parse_preferences(value: &Value) -> Result<WindowPreferences, Error> {
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected window preferences object"))?;
    if object.len() != 1 || !object.contains_key("pause_when_minimized") {
        return Err(corrupt("invalid window preferences object fields"));
    }
    Ok(WindowPreferences {
        pause_when_minimized: boolean(field(value, "pause_when_minimized")?)?,
    })
}

pub struct LoadedWindowPreferences {
    pub document: WindowPreferencesDocument,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_window_preferences(&self) -> Result<LoadedWindowPreferences, Error> {
        let (document, recovery) = self.load_document(WindowPreferencesDocument::decode)?;
        Ok(LoadedWindowPreferences { document, recovery })
    }

    pub fn save_window_preferences(
        &mut self,
        document: &WindowPreferencesDocument,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        let bytes = document.encode()?;
        self.save_encoded(&document.document.document, &bytes, |bytes| {
            WindowPreferencesDocument::decode(bytes).map(|_| ())
        })
    }
}
