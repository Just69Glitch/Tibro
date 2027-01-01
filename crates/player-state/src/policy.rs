use super::*;
use player_core::audio_policy::PreferredLanguage;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaAudioOverrideRecord {
    pub identity: SourceIdentity,
    pub mode: AudioSelectionMode,
}

pub(super) fn validate(doc: &Document, budget: &mut Budget) -> Result<(), Error> {
    if let Some(preferences) = &doc.audio_preferences {
        budget.text(preferences.mode.as_str(), true)?;
        for language in [preferences.preferred_language, preferences.second_language]
            .iter()
            .flatten()
        {
            budget.text(language.as_str(), true)?;
        }
    }
    for (i, row) in doc.audio_overrides.iter().enumerate() {
        budget.source(&row.identity)?;
        budget.text(row.mode.as_str(), true)?;
        if doc.audio_overrides[..i]
            .iter()
            .any(|old| old.identity == row.identity)
        {
            return Err(corrupt("duplicate audio override identity"));
        }
    }
    Ok(())
}

pub(super) fn preferences_value(value: &Option<AudioPreferences>) -> Value {
    match value {
        None => Value::Null,
        Some(p) => {
            let mut value = json!({"mode":p.mode.as_str(),"preferred_language":p.preferred_language.as_ref().map(PreferredLanguage::as_str)});
            if let Some(second) = &p.second_language {
                value[SECOND_LANGUAGE] = json!(second.as_str());
            }
            value
        }
    }
}
pub(super) fn overrides_value(rows: &[MediaAudioOverrideRecord]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| json!({"identity":source_value(&r.identity),"mode":r.mode.as_str()}))
            .collect(),
    )
}
/// Only there when it is set, and only in version 8.
pub(super) const SECOND_LANGUAGE: &str = "second_language";
fn exact_keys(value: &Value, keys: &[&str]) -> Result<(), Error> {
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected policy object"))?;
    if object.len() != keys.len() || keys.iter().any(|key| !object.contains_key(*key)) {
        return Err(corrupt("invalid policy object fields"));
    }
    Ok(())
}
fn mode(v: &Value) -> Result<AudioSelectionMode, Error> {
    let value = v.as_str().ok_or_else(|| corrupt("expected policy mode"))?;
    AudioSelectionMode::parse(value).map_err(|_| corrupt("invalid policy mode"))
}
pub(super) fn parse_preferences(v: &Value) -> Result<Option<AudioPreferences>, Error> {
    if v.is_null() {
        return Ok(None);
    }
    let second = v.get(SECOND_LANGUAGE);
    let keys = ["mode", "preferred_language", SECOND_LANGUAGE];
    exact_keys(v, &keys[..2 + usize::from(second.is_some())])?;
    let language = |value: &Value| {
        if value.is_null() {
            return Ok(None);
        }
        let raw = value
            .as_str()
            .ok_or_else(|| corrupt("expected preferred language"))?;
        PreferredLanguage::parse(raw)
            .map(Some)
            .map_err(|_| corrupt("invalid preferred language"))
    };
    Ok(Some(AudioPreferences {
        mode: mode(field(v, "mode")?)?,
        preferred_language: language(field(v, "preferred_language")?)?,
        second_language: second.map(language).transpose()?.flatten(),
    }))
}
pub(super) fn parse_overrides(v: &Value) -> Result<Vec<MediaAudioOverrideRecord>, Error> {
    array(v, MAX_RECORDS)?
        .iter()
        .map(|row| {
            exact_keys(row, &["identity", "mode"])?;
            Ok(MediaAudioOverrideRecord {
                identity: parse_source(field(row, "identity")?)?,
                mode: mode(field(row, "mode")?)?,
            })
        })
        .collect()
}
