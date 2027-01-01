//! The texts of `locales/`, for what the code says. The windows have theirs as `T` in Slint.
//!
//! What goes wrong is told as a message: the key of a text and its values. It becomes words of
//! the chosen language only where it is shown, so a new language counts for it at once.
//! Messages stand between other text, and in the values of other messages.
use std::{cell::Cell, fmt::Display};

include!(concat!(env!("OUT_DIR"), "/texts.rs"));

const START: char = '\u{2}';
const END: char = '\u{3}';
/// Before each value.
const VALUE: char = '\u{1f}';

thread_local! {
    /// The place in `LANGUAGES` of what the windows speak. Only their thread asks.
    static LANGUAGE: Cell<usize> = const { Cell::new(0) };
}
pub(crate) fn language() -> usize {
    LANGUAGE.get()
}
/// `None` is the language of Windows, or else the first one of the list.
pub(crate) fn choose(chosen: Option<usize>) {
    // A test shall not depend on the computer.
    let system = || (!cfg!(test)).then(sys_locale::get_locale).flatten();
    LANGUAGE.set(chosen.or_else(|| known(&system()?)).unwrap_or(0));
}
/// "ar-KW" is "ar".
pub(crate) fn known(code: &str) -> Option<usize> {
    let code = code.split(['-', '_']).next()?.to_lowercase();
    LANGUAGES.iter().position(|(known, _, _)| *known == code)
}
/// Tells a window its language. Slint shares nothing between windows.
pub(crate) fn tell<W: slint::ComponentHandle>(window: &W)
where
    for<'a> crate::T<'a>: slint::Global<'a, W>,
{
    let texts = window.global::<crate::T>();
    texts.on_plural(|language, number| {
        let (code, _, _) = LANGUAGES[(language.max(0) as usize).min(LANGUAGES.len() - 1)];
        plural(code, number.unsigned_abs().into()) as i32
    });
    texts.set_language(language() as i32);
}

const FORMS: [&str; 6] = ["ZERO", "ONE", "TWO", "FEW", "MANY", "OTHER"];
/// The place in `FORMS` for a number, by the rules of Unicode (CLDR).
// ponytail: a language that counts in another way than English needs its own line here.
fn plural(code: &str, number: u64) -> usize {
    match (code, number, number % 100) {
        ("ar", 0, _) => 0,
        (_, 1, _) => 1,
        ("ar", 2, _) => 2,
        ("ar", _, 3..=10) => 3,
        ("ar", _, 11..) => 4,
        _ => 5,
    }
}

/// A message with its values. A number that decides about the form of the words comes first.
pub(crate) fn with(key: &str, values: &[&dyn Display]) -> String {
    let mut message = key.trim_end_matches(END).to_owned();
    for value in values {
        message.push(VALUE);
        message += &value.to_string();
    }
    message.push(END);
    message
}
/// Whether the text begins with this message, whatever its values are.
pub(crate) fn is(text: &str, key: &str) -> bool {
    let rest = text.strip_prefix(key.trim_end_matches(END));
    rest.is_some_and(|rest| rest.starts_with([VALUE, END]))
}
/// In the language of the windows.
pub(crate) fn say(text: &str) -> String {
    say_in(language(), text)
}
/// A shorter message that is still whole, for what the engine may tell at any length.
pub(crate) fn cut(text: &str, most: usize) -> String {
    // Room for the ends of messages inside messages.
    let room = if text.chars().nth(most).is_some() {
        4
    } else {
        0
    };
    let mut short: String = text.chars().take(most.saturating_sub(room)).collect();
    let open = (short.matches(START).count()).saturating_sub(short.matches(END).count());
    short.extend(std::iter::repeat_n(END, open));
    short
}
pub(crate) fn on_or_off(on: bool) -> &'static str {
    if on { key::WORDS_ON } else { key::WORDS_OFF }
}
/// What an action is called, from the name it has in the settings file.
pub(crate) fn action(action: player_core::shortcuts::ActionId) -> String {
    let name = action.stable_id().to_uppercase().replace('-', "_");
    format!("{START}SHORTCUTS.{name}{END}")
}
/// Everything else in the text stays: names of files, and what the engine says about an error.
pub(crate) fn say_in(language: usize, text: &str) -> String {
    let (mut said, mut rest) = (String::new(), text);
    while let Some((before, message)) = rest.split_once(START) {
        said += before;
        let (words, after) = read(language, message);
        said += &words;
        rest = after;
    }
    said + rest
}
/// The words of a message, and what comes after it. One that was cut off ends with the text.
fn read(language: usize, message: &str) -> (String, &str) {
    let end = message.find([VALUE, END]).unwrap_or(message.len());
    let (key, mut rest) = message.split_at(end);
    let mut values = Vec::new();
    while let Some(next) = rest.strip_prefix(VALUE) {
        let mut value = String::new();
        rest = next;
        loop {
            let (part, after) = rest.split_at(rest.find([START, VALUE, END]).unwrap_or(rest.len()));
            value += part;
            rest = after;
            let Some(inner) = rest.strip_prefix(START) else {
                break;
            };
            let (words, after) = read(language, inner);
            value += &words;
            rest = after;
        }
        values.push(value);
    }
    (
        fill(language, key, &values),
        rest.strip_prefix(END).unwrap_or(rest),
    )
}
fn fill(language: usize, key: &str, values: &[String]) -> String {
    let find = |key: &str| {
        let place = TEXTS.binary_search_by_key(&key, |(known, _)| known).ok()?;
        Some(TEXTS[place].1[language.min(LANGUAGES.len() - 1)])
    };
    let counted = || {
        let number = values.first()?.parse().unwrap_or(u64::MAX);
        let form = FORMS[plural(LANGUAGES[language.min(LANGUAGES.len() - 1)].0, number)];
        find(&format!("{key}.{form}")).or_else(|| find(&format!("{key}.OTHER")))
    };
    let Some(text) = find(key).or_else(counted) else {
        return key.to_owned();
    };
    let mut pieces = text.split("!{");
    let mut words = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let (number, after) = piece.split_once('}').unwrap_or((piece, ""));
        let value = number.parse().ok().and_then(|n: usize| values.get(n));
        words += value.map_or("", |value| value);
        words += after;
    }
    words
}

/// Messages that only repeat what the settings show, or that all is well.
const QUIET: &[&str] = &[
    key::WORDS_SAVING,
    key::MESSAGES_STEPS_VOLUME_STEP_PERCENTAGE_POINTS,
    key::MESSAGES_PREPARING_AUDIO_SETTINGS_SAVED,
    key::MESSAGES_PREPARING_SAVING_AUDIO_SETTINGS,
    key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_READY,
    key::MESSAGES_SHORTCUTS_SHORTCUT_SETTINGS_SAVED,
    key::MESSAGES_SHORTCUTS_SHORTCUT_SAVE_PENDING,
    key::MESSAGES_STEPS_INCREMENT_SETTINGS_SAVED,
    key::MESSAGES_STEPS_INCREMENT_SAVE_PENDING,
    key::MESSAGES_STEPS_SEEK_SECONDS,
    key::MESSAGES_STEPS_AUTOPLAY,
    key::MESSAGES_STEPS_TRANSPORT_SETTINGS_SAVED,
    key::MESSAGES_STEPS_TRANSPORT_SAVE_PENDING,
    key::MESSAGES_WINDOW_PAUSE_ON_MINIMIZE_EFFECTIVE,
    key::MESSAGES_WINDOW_WINDOW_SETTINGS_SAVED,
    key::MESSAGES_WINDOW_WINDOW_SAVE_PENDING,
    key::WORDS_REQUESTED_ON,
    key::WORDS_REQUESTED_OFF,
    key::MESSAGES_SOUND_AUDIO_SELECTION,
    key::MESSAGES_SOUND_PREFERRED_LANGUAGE,
    key::MESSAGES_SOUND_DEFAULTS_SMART_EN,
    key::MESSAGES_SOUND_AUDIO_SETTINGS_SAVED_USE,
    key::MESSAGES_SOUND_AUDIO_SAVE_PENDING,
    key::MESSAGES_PREPARING_INTERNAL_PLAYBACK,
    key::MESSAGES_PREPARING_SUBTITLE_PROCESSING_ENABLED,
    key::MESSAGES_PREPARING_SUBTITLE_PROCESSING_OFF,
    key::MESSAGES_PREPARING_APPLYING_SUBTITLE_SETTING,
    key::MESSAGES_PREVIEWS_PREVIEW,
    key::MESSAGES_PREVIEWS_TIMELINE,
    key::MESSAGES_PREVIEWS_THUMBNAIL_SETTINGS_SAVED,
    key::MESSAGES_PREVIEWS_THUMBNAIL_SAVE_PENDING,
    key::MESSAGES_STORAGE_SELECT_CACHE_CATEGORY,
    key::MESSAGES_STORAGE_CHOOSE_FOLDER_CACHED_FILES,
];
/// Without those, for the settings.
pub(crate) fn problem(text: &str) -> String {
    const DOT: &str = " · ";
    // The dot between two messages, not one in what an error says.
    let (mut parts, mut depth, mut from) = (Vec::new(), 0, 0);
    for (at, letter) in text.char_indices() {
        depth += i32::from(letter == START) - i32::from(letter == END);
        if depth == 0 && text[at..].starts_with(DOT) {
            parts.push(&text[from..at]);
            from = at + DOT.len();
        }
    }
    parts.push(&text[from..]);
    parts.retain(|part| !QUIET.iter().any(|key| is(part.trim(), key)));
    parts.join(DOT)
}
