use super::*;
use player_core::shortcuts::{
    ActionId, BindingOverride, Chord, Modifiers, ShortcutPatch, ShortcutPreferences,
};

/// Complete additive envelope preserving the older public document shapes.
/// Absent and empty overrides encode exactly as the contained older envelope.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShortcutPreferencesDocument {
    pub document: WindowPreferencesDocument,
    pub shortcut_preferences: Option<ShortcutPreferences>,
}
impl From<Document> for ShortcutPreferencesDocument {
    fn from(document: Document) -> Self {
        Self::from(WindowPreferencesDocument::from(document))
    }
}
impl From<SubtitleSelectionDocument> for ShortcutPreferencesDocument {
    fn from(document: SubtitleSelectionDocument) -> Self {
        Self::from(WindowPreferencesDocument::from(document))
    }
}
impl From<WindowPreferencesDocument> for ShortcutPreferencesDocument {
    fn from(document: WindowPreferencesDocument) -> Self {
        Self {
            document,
            shortcut_preferences: None,
        }
    }
}
impl ShortcutPreferencesDocument {
    pub fn validate(&self) -> Result<(), Error> {
        self.document.validate()?;
        if let Some(preferences) = &self.shortcut_preferences {
            preferences.validate().map_err(shortcut_error)?;
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let Some(preferences) = self
            .shortcut_preferences
            .as_ref()
            .filter(|preferences| !preferences.overrides.is_empty())
        else {
            return self.document.encode();
        };
        let mut value = self.document.document.value();
        value["version"] = json!(6);
        if let Some(preferences) = self.document.window_preferences {
            value["window_preferences"] =
                json!({"pause_when_minimized":preferences.pause_when_minimized});
        }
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
        encode_value(&value)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        // Preflight protects allocation/duplicate budgets before a single full
        // Value parse. Preserve each older version's exact family gates.
        preflight(bytes)?;
        let value: Value =
            serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
        let version = uint(field(&value, "version")?)?;
        if !(1..=6).contains(&version) {
            return Err(Error::UnsupportedVersion(version));
        }
        let subtitle_preferences = match version {
            4 => Some(subtitle_selection::parse_preferences(field(
                &value,
                "subtitle_preferences",
            )?)?),
            5 | 6 => value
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
            6 => value
                .get("window_preferences")
                .map(window_preferences::parse_preferences)
                .transpose()?,
            _ => None,
        };
        let result = Self {
            document: WindowPreferencesDocument {
                document: SubtitleSelectionDocument {
                    document: Document::decode_value(&value, version)?,
                    subtitle_preferences,
                },
                window_preferences,
            },
            shortcut_preferences: if version == 6 {
                Some(parse_preferences(field(&value, "shortcut_preferences")?)?)
            } else {
                None
            },
        };
        result.validate()?;
        Ok(result)
    }
    pub fn effective_shortcut_preferences(&self) -> ShortcutPreferences {
        self.shortcut_preferences.clone().unwrap_or_default()
    }
    pub fn apply_shortcut_patch(&mut self, patch: &ShortcutPatch) -> Result<(), Error> {
        let mut candidate = self.clone();
        let mut preferences = candidate.effective_shortcut_preferences();
        preferences.apply_patch(patch).map_err(shortcut_error)?;
        candidate.shortcut_preferences = if preferences.overrides.is_empty() {
            None
        } else {
            Some(preferences)
        };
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
fn shortcut_error(error: player_core::shortcuts::ShortcutError) -> Error {
    corrupt(&error.to_string())
}
pub(super) fn parse_preferences(value: &Value) -> Result<ShortcutPreferences, Error> {
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected shortcut preferences object"))?;
    if object.len() != 1 || !object.contains_key("overrides") {
        return Err(corrupt("invalid shortcut preferences object fields"));
    }
    let overrides = field(value, "overrides")?
        .as_object()
        .ok_or_else(|| corrupt("expected shortcut overrides object"))?;
    if overrides.is_empty() {
        return Err(corrupt("schema 6 requires nonempty shortcut overrides"));
    }
    if overrides.len() > ActionId::all().len() {
        return Err(shortcut_error(
            player_core::shortcuts::ShortcutError::TooManyOverrides,
        ));
    }
    let mut preferences = ShortcutPreferences::default();
    for (action, binding) in overrides {
        let action = ActionId::parse(action).map_err(shortcut_error)?;
        let binding = if binding.is_null() {
            BindingOverride::Unbound
        } else {
            let object = binding
                .as_object()
                .ok_or_else(|| corrupt("expected shortcut binding object"))?;
            if object.len() != 2 || !object.contains_key("key") || !object.contains_key("modifiers")
            {
                return Err(corrupt("invalid shortcut binding object fields"));
            }
            let key = field(binding, "key")?
                .as_str()
                .ok_or_else(|| corrupt("expected physical shortcut key"))?;
            let bits = u8::try_from(uint(field(binding, "modifiers")?)?)
                .map_err(|_| corrupt("invalid shortcut modifier bits"))?;
            let modifiers = Modifiers::from_bits(bits).map_err(shortcut_error)?;
            BindingOverride::Bound(Chord::new(key, modifiers).map_err(shortcut_error)?)
        };
        preferences.overrides.insert(action, binding);
    }
    preferences.validate().map_err(shortcut_error)?;
    Ok(preferences)
}
pub struct LoadedShortcutPreferences {
    pub document: ShortcutPreferencesDocument,
    pub recovery: Recovery,
}
impl Store {
    pub fn load_shortcut_preferences(&self) -> Result<LoadedShortcutPreferences, Error> {
        let (document, recovery) = self.load_document(ShortcutPreferencesDocument::decode)?;
        Ok(LoadedShortcutPreferences { document, recovery })
    }
    pub fn save_shortcut_preferences(
        &mut self,
        document: &ShortcutPreferencesDocument,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        let bytes = document.encode()?;
        // Reuse the one writer's path protection, version preflight, rotation,
        // source guard and durable pending-file protocol for the whole envelope.
        self.save_encoded(&document.document.document.document, &bytes, |bytes| {
            ShortcutPreferencesDocument::decode(bytes).map(|_| ())
        })
    }
}
