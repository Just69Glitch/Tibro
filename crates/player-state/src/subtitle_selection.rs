use super::*;
use player_core::subtitle_policy::{PreferredSubtitleLanguage, SubtitlePreferences};

/// Additive persistence envelope; the original playback document retains its
/// source-compatible literal shape and schema1-3 reader contract.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubtitleSelectionDocument {
    pub document: Document,
    pub subtitle_preferences: Option<SubtitlePreferences>,
}

impl From<Document> for SubtitleSelectionDocument {
    fn from(document: Document) -> Self {
        Self {
            document,
            subtitle_preferences: None,
        }
    }
}

impl SubtitleSelectionDocument {
    pub fn validate(&self) -> Result<(), Error> {
        // PreferredSubtitleLanguage is opaque and already validates raw input.
        self.document.validate()
    }

    pub fn effective_subtitle_preferences(&self) -> SubtitlePreferences {
        self.subtitle_preferences.clone().unwrap_or_default()
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        if self.subtitle_preferences.is_none() {
            return self.document.encode();
        }
        self.validate()?;
        encode_value(&self.value())
    }

    pub(super) fn value(&self) -> Value {
        let mut value = self.document.value();
        if let Some(preferences) = &self.subtitle_preferences {
            value["version"] = json!(4);
            value["subtitle_preferences"] = json!({
                "enabled_by_default": preferences.enabled_by_default,
                "preferred_language": preferences.preferred_language.as_ref().map(PreferredSubtitleLanguage::as_str),
            });
            if let Some(second) = &preferences.second_language {
                value["subtitle_preferences"][policy::SECOND_LANGUAGE] = json!(second.as_str());
            }
        }
        value
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        preflight(bytes)?;
        let value: Value = serde_json::from_slice(bytes).map_err(|e| corrupt(&e.to_string()))?;
        let version = uint(field(&value, "version")?)?;
        if !(1..=4).contains(&version) {
            return Err(Error::UnsupportedVersion(version));
        }
        let subtitle_preferences = if version == 4 {
            Some(parse_preferences(field(&value, "subtitle_preferences")?)?)
        } else {
            None
        };
        let result = Self {
            document: Document::decode_value(&value, version)?,
            subtitle_preferences,
        };
        result.validate()?;
        Ok(result)
    }

    /// Commit an explicit global preference without editing saved collections.
    pub fn set_subtitle_preferences(&mut self, value: SubtitlePreferences) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.subtitle_preferences = Some(value);
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }

    /// Remove the explicit preference, inheriting the subtitle-owned defaults.
    pub fn reset_subtitle_preferences(&mut self) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.subtitle_preferences = None;
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }

    pub fn merge_playback_document(&mut self, update: Document) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.document.merge_from(update)?;
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
}

pub(super) fn parse_preferences(value: &Value) -> Result<SubtitlePreferences, Error> {
    const KEYS: [&str; 3] = [
        "enabled_by_default",
        "preferred_language",
        policy::SECOND_LANGUAGE,
    ];
    let second = value.get(policy::SECOND_LANGUAGE);
    let keys = &KEYS[..2 + usize::from(second.is_some())];
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected subtitle preferences object"))?;
    if object.len() != keys.len() || keys.iter().any(|key| !object.contains_key(*key)) {
        return Err(corrupt("invalid subtitle preferences object fields"));
    }
    let language = |value: &Value| {
        if value.is_null() {
            return Ok(None);
        }
        let raw = value
            .as_str()
            .ok_or_else(|| corrupt("expected preferred subtitle language"))?;
        PreferredSubtitleLanguage::parse(raw)
            .map(Some)
            .map_err(|_| corrupt("invalid preferred subtitle language"))
    };
    Ok(SubtitlePreferences {
        enabled_by_default: boolean(field(value, "enabled_by_default")?)?,
        preferred_language: language(field(value, "preferred_language")?)?,
        second_language: second.map(language).transpose()?.flatten(),
    })
}

pub struct LoadedSubtitleSelection {
    pub document: SubtitleSelectionDocument,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_subtitle_selection(&self) -> Result<LoadedSubtitleSelection, Error> {
        let (document, recovery) = self.load_document(SubtitleSelectionDocument::decode)?;
        Ok(LoadedSubtitleSelection { document, recovery })
    }

    pub fn save_subtitle_selection(
        &mut self,
        document: &SubtitleSelectionDocument,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        let bytes = document.encode()?;
        self.save_encoded(&document.document, &bytes, |bytes| {
            SubtitleSelectionDocument::decode(bytes).map(|_| ())
        })
    }
}
