//! Bounded initial subtitle selection, independent of native and storage state.

use crate::audio_policy::{PreferredLanguage, language_word, only_adds, track_in_language};

pub const MAX_SUBTITLE_TRACKS: usize = 16;

/// A subtitle-owned language value sharing the portable primary-language parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreferredSubtitleLanguage(PreferredLanguage);

impl PreferredSubtitleLanguage {
    pub fn parse(value: &str) -> Result<Self, SubtitlePolicyError> {
        PreferredLanguage::parse(value)
            .map(Self)
            .map_err(|_| SubtitlePolicyError::InvalidLanguage)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitlePreferences {
    pub enabled_by_default: bool,
    pub preferred_language: Option<PreferredSubtitleLanguage>,
    /// For films without subtitles in the first language.
    pub second_language: Option<PreferredSubtitleLanguage>,
}

impl Default for SubtitlePreferences {
    fn default() -> Self {
        Self {
            enabled_by_default: true,
            preferred_language: Some(
                PreferredSubtitleLanguage::parse("en").expect("valid subtitle default language"),
            ),
            second_language: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleTrackHint<'a> {
    pub language: Option<&'a str>,
    pub title: Option<&'a str>,
    pub is_default: bool,
    pub eligible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitleSelectionReason {
    Disabled,
    NoEligibleTrack,
    MarkedDefault,
    PreferredLanguage,
    FirstTrackFallback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleSelectionDecision {
    pub selected_index: Option<usize>,
    pub reason: SubtitleSelectionReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitlePolicyError {
    TooManyTracks,
    InvalidLanguage,
}

impl std::fmt::Display for SubtitlePolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TooManyTracks => "subtitle track limit exceeded",
            Self::InvalidLanguage => "invalid preferred subtitle language",
        })
    }
}

impl std::error::Error for SubtitlePolicyError {}

/// Resolve at most one initial index in the supplied subtitle-only hint order.
/// Restored collections and explicit runtime selection take precedence at callers.
/// Matching uses bounded canonical primary tokens, including exact unmapped
/// tokens; this parser does not claim a complete ISO language registry.
pub fn resolve_subtitle_selection(
    preferences: &SubtitlePreferences,
    tracks: &[SubtitleTrackHint<'_>],
) -> Result<SubtitleSelectionDecision, SubtitlePolicyError> {
    if tracks.len() > MAX_SUBTITLE_TRACKS {
        return Err(SubtitlePolicyError::TooManyTracks);
    }
    let (selected_index, reason) = if !preferences.enabled_by_default {
        (None, SubtitleSelectionReason::Disabled)
    } else if let Some(index) = track_in_language(
        [preferences.preferred_language, preferences.second_language]
            .map(|language| language.map(|language| language.0)),
        (tracks.iter().enumerate())
            .filter(|(_, track)| track.eligible)
            .map(|(index, track)| (index, track.language, track.title, track.is_default)),
    ) {
        (Some(index), SubtitleSelectionReason::PreferredLanguage)
    } else if let Some(index) = tracks
        .iter()
        .position(|track| track.eligible && track.is_default)
    {
        // Many files mark every track, so the mark says less than the user's languages.
        (Some(index), SubtitleSelectionReason::MarkedDefault)
    } else if let Some(index) = tracks.iter().position(|track| track.eligible) {
        (Some(index), SubtitleSelectionReason::FirstTrackFallback)
    } else {
        (None, SubtitleSelectionReason::NoEligibleTrack)
    };
    Ok(SubtitleSelectionDecision {
        selected_index,
        reason,
    })
}

/// What may follow the name of the film besides a language.
const FILE_WORDS: [&str; 7] = [
    "forced",
    "signs",
    "commentary",
    "sdh",
    "cc",
    "full",
    "default",
];

/// What the name of a subtitle file that belongs to a film says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleFileName {
    pub language: Option<PreferredSubtitleLanguage>,
    /// Without the name of the film, which may itself hold words like "forced".
    rest: String,
}

impl SubtitleFileName {
    /// Both names without their endings. None: the file belongs to another film.
    pub fn of(film: &str, file: &str) -> Option<Self> {
        let (film, file) = (film.to_lowercase(), file.to_lowercase());
        let rest = file.strip_prefix(&film)?;
        let known = |word: &str| language_word(word).is_some() || FILE_WORDS.contains(&word);
        let ours = rest.is_empty()
            || (rest.starts_with(|c: char| !c.is_alphanumeric())
                && words(rest).next().is_some_and(known));
        ours.then(|| Self::any(rest))
    }

    /// For a file in a folder that carries the name of the film. The name itself may hold words
    /// like "No" or "French".
    pub fn in_own_folder(film: &str, file: &str) -> Self {
        let (film, file) = (film.to_lowercase(), file.to_lowercase());
        Self::any(file.strip_prefix(&film).unwrap_or(&file))
    }

    pub fn is_wanted(&self, wanted: &SubtitlePreferences) -> bool {
        self.language.is_none()
            || self.language == wanted.preferred_language
            || self.language == wanted.second_language
    }

    pub fn any(rest: &str) -> Self {
        Self {
            language: words(rest)
                .find_map(language_word)
                .map(PreferredSubtitleLanguage),
            rest: rest.to_owned(),
        }
    }

    /// The smaller one comes first. A file without a language counts nearly like one in the
    /// first language: somebody put it there on purpose.
    pub fn place(&self, wanted: &SubtitlePreferences) -> impl Ord + use<> {
        let place = match self.language {
            None => 1,
            own if own == wanted.preferred_language => 0,
            own if own == wanted.second_language => 2,
            Some(_) => 3,
        };
        (only_adds(&self.rest), place, self.rest.len())
    }

    pub fn hint<'a>(&'a self, wanted: &'a SubtitlePreferences) -> SubtitleTrackHint<'a> {
        let language = self
            .language
            .as_ref()
            .or(wanted.preferred_language.as_ref());
        SubtitleTrackHint {
            language: language.map(PreferredSubtitleLanguage::as_str),
            title: Some(&self.rest),
            // So it comes before a track of the film in the same language.
            is_default: !only_adds(&self.rest),
            eligible: true,
        }
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}
