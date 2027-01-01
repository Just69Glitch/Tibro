use super::*;

pub(super) fn preferences_value(preferences: &TransportPreferences) -> Value {
    json!({
        "seek_step_seconds": preferences.seek_step_seconds,
        "seek_step_with_shift_seconds": preferences.seek_step_with_shift_seconds,
        "autoplay_next": preferences.autoplay_next,
    })
}

pub(super) fn parse_preferences(value: &Value) -> Result<TransportPreferences, Error> {
    const KEYS: [&str; 3] = [
        "seek_step_seconds",
        "seek_step_with_shift_seconds",
        "autoplay_next",
    ];
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected transport preferences object"))?;
    if object.len() != KEYS.len() || KEYS.iter().any(|key| !object.contains_key(*key)) {
        return Err(corrupt("invalid transport preferences object fields"));
    }
    let preferences = TransportPreferences {
        seek_step_seconds: float(field(value, "seek_step_seconds")?)?,
        seek_step_with_shift_seconds: float(field(value, "seek_step_with_shift_seconds")?)?,
        autoplay_next: boolean(field(value, "autoplay_next")?)?,
    };
    validate(preferences)?;
    Ok(preferences)
}

pub(super) fn validate(preferences: TransportPreferences) -> Result<(), Error> {
    preferences
        .validate()
        .map_err(|error| corrupt(&error.to_string()))
}
