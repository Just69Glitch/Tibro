//! Bounded initial audio selection, independent of native and storage state.

pub const MAX_AUDIO_TRACKS: usize = 32;
pub const MAX_LANGUAGE_INPUT_BYTES: usize = 16;
pub const MAX_TITLE_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioSelectionMode {
    Single,
    #[default]
    Smart,
    All,
}
impl AudioSelectionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Smart => "smart",
            Self::All => "all",
        }
    }
    pub fn parse(value: &str) -> Result<Self, PolicyError> {
        match value {
            "single" => Ok(Self::Single),
            "smart" => Ok(Self::Smart),
            "all" => Ok(Self::All),
            _ => Err(PolicyError::InvalidMode),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreferredLanguage(LanguageToken);
impl PreferredLanguage {
    pub fn parse(value: &str) -> Result<Self, PolicyError> {
        normalized_language(value)
            .map(Self)
            .ok_or(PolicyError::InvalidLanguage)
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPreferences {
    pub mode: AudioSelectionMode,
    pub preferred_language: Option<PreferredLanguage>,
    /// For films without a track in the first language.
    pub second_language: Option<PreferredLanguage>,
}
impl Default for AudioPreferences {
    fn default() -> Self {
        Self {
            mode: AudioSelectionMode::Smart,
            preferred_language: Some(PreferredLanguage(LanguageToken {
                bytes: *b"en\0",
                len: 2,
            })),
            second_language: None,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioTrackHint<'a> {
    pub language: Option<&'a str>,
    pub title: Option<&'a str>,
    /// The film marks it as its main one.
    pub is_default: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioProfileKind {
    LanguageRelated,
    StemLikeOrUnknown,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioProfile {
    pub kind: AudioProfileKind,
    pub total_tracks: usize,
    pub tagged_tracks: usize,
    pub titled_tracks: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionOrigin {
    Global,
    MediaOverride,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionReason {
    NoAudio,
    AllRequested,
    SmartStemLike,
    PreferredLanguage,
    FirstTrackFallback,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionDecision {
    pub mode: AudioSelectionMode,
    pub origin: SelectionOrigin,
    pub profile: AudioProfile,
    pub selected_indices: Vec<usize>,
    pub reason: SelectionReason,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyError {
    TooManyTracks,
    InvalidMode,
    InvalidLanguage,
}
impl std::fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TooManyTracks => "audio track limit exceeded",
            Self::InvalidMode => "invalid audio selection mode",
            Self::InvalidLanguage => "invalid preferred language",
        })
    }
}
impl std::error::Error for PolicyError {}
/// Classify bounded audio hints by tags and titles, with fixed thresholds.
pub fn classify_audio(tracks: &[AudioTrackHint<'_>]) -> Result<AudioProfile, PolicyError> {
    if tracks.len() > MAX_AUDIO_TRACKS {
        return Err(PolicyError::TooManyTracks);
    }
    let tagged_tracks = tracks
        .iter()
        .filter(|track| {
            track
                .language
                .and_then(normalized_language)
                .is_some_and(|language| is_known_language(language.as_str()))
        })
        .count();
    let titled_tracks = tracks
        .iter()
        .filter(|track| track.title.is_some_and(has_language_title))
        .count();
    let total_tracks = tracks.len();
    let language_related = total_tracks > 0
        && ((total_tracks == 1 && (tagged_tracks > 0 || titled_tracks > 0))
            || (tagged_tracks >= 2 && 2 * tagged_tracks >= total_tracks)
            || 10 * (tagged_tracks + titled_tracks) >= 11 * total_tracks);
    Ok(AudioProfile {
        kind: if language_related {
            AudioProfileKind::LanguageRelated
        } else {
            AudioProfileKind::StemLikeOrUnknown
        },
        total_tracks,
        tagged_tracks,
        titled_tracks,
    })
}

/// Return indices in the supplied audio-only hint order, never native IDs.
pub fn resolve_audio_selection(
    preferences: &AudioPreferences,
    media_override: Option<AudioSelectionMode>,
    tracks: &[AudioTrackHint<'_>],
) -> Result<SelectionDecision, PolicyError> {
    let profile = classify_audio(tracks)?;
    let mode = media_override.unwrap_or(preferences.mode);
    let origin = if media_override.is_some() {
        SelectionOrigin::MediaOverride
    } else {
        SelectionOrigin::Global
    };
    let (selected_indices, reason) = if tracks.is_empty() {
        (Vec::new(), SelectionReason::NoAudio)
    } else if mode == AudioSelectionMode::All {
        ((0..tracks.len()).collect(), SelectionReason::AllRequested)
    } else if mode == AudioSelectionMode::Smart
        && profile.kind == AudioProfileKind::StemLikeOrUnknown
    {
        ((0..tracks.len()).collect(), SelectionReason::SmartStemLike)
    } else {
        let preferred_index = track_in_language(
            [preferences.preferred_language, preferences.second_language],
            (tracks.iter().enumerate())
                .map(|(index, track)| (index, track.language, track.title, track.is_default)),
        );
        match preferred_index {
            Some(index) => (vec![index], SelectionReason::PreferredLanguage),
            None => (vec![0], SelectionReason::FirstTrackFallback),
        }
    };
    Ok(SelectionDecision {
        mode,
        origin,
        profile,
        selected_indices,
        reason,
    })
}

/// The best track in one of the languages: whole ones before those that only add to others, like
/// forced subtitles or a commentary, then the order of the languages, then the mark of the film.
pub(crate) fn track_in_language<'a>(
    languages: [Option<PreferredLanguage>; 2],
    tracks: impl Iterator<Item = (usize, Option<&'a str>, Option<&'a str>, bool)>,
) -> Option<usize> {
    let rated = tracks.filter_map(|(index, language, title, marked)| {
        let language = normalized_language(language?)?;
        let rank = (languages.iter()).position(|wanted| wanted.is_some_and(|w| w.0 == language))?;
        Some(((title.is_some_and(only_adds), rank, !marked), index))
    });
    rated
        .min_by_key(|(rating, _)| *rating)
        .map(|(_, index)| index)
}

/// A language as the names of files have it: "en", "eng" or "English".
pub(crate) fn language_word(word: &str) -> Option<PreferredLanguage> {
    let mut names = KNOWN_LANGUAGE_NAMES.iter();
    if let Some((_, code)) = names.find(|(name, _)| word.eq_ignore_ascii_case(name)) {
        return PreferredLanguage::parse(code).ok();
    }
    let word = match word.to_ascii_lowercase().as_str() {
        "nb" | "nn" | "nob" | "nno" => "no",
        "pob" | "pb" => "pt",
        "chs" | "cht" => "zh",
        // Not offered in the settings, but such files exist.
        code @ ("ca" | "cat" | "bs" | "bos" | "mk" | "mac" | "mkd" | "sq" | "alb" | "sqi"
        | "isl" | "ice" | "eu" | "baq" | "eus" | "gl" | "glg") => {
            return PreferredLanguage::parse(code).ok();
        }
        _ => word,
    };
    let language = PreferredLanguage::parse(word).ok()?;
    is_known_language(language.as_str()).then_some(language)
}

pub(crate) fn only_adds(title: &str) -> bool {
    let title = &title.as_bytes()[..title.len().min(MAX_TITLE_BYTES)];
    ["forced", "signs", "commentary"].iter().any(|word| {
        (title.windows(word.len())).any(|part| part.eq_ignore_ascii_case(word.as_bytes()))
    })
}

// Fixed-size validated values keep metadata and preference snapshots free of
// language-string allocations, including callers' frequent snapshot clones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LanguageToken {
    bytes: [u8; 3],
    len: u8,
}
impl LanguageToken {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("validated ASCII primary")
    }
}

fn normalized_language(value: &str) -> Option<LanguageToken> {
    // Bound the raw input before trimming, scanning or allocating.
    if value.len() > MAX_LANGUAGE_INPUT_BYTES {
        return None;
    }
    let mut parts = value.trim_ascii().split('-');
    let primary = parts.next()?;
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return None;
    }
    if !parts.all(|part| {
        (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }) {
        return None;
    }
    let mut token = LanguageToken {
        bytes: [0; 3],
        len: if primary.len() == 2 { 2 } else { 3 },
    };
    for (destination, source) in token.bytes.iter_mut().zip(primary.bytes()) {
        *destination = source.to_ascii_lowercase();
    }
    if matches!(token.as_str(), "und" | "zxx" | "mul") {
        return None;
    }
    if let Some(canonical) = canonical_language(token.as_str()) {
        token.len = 2;
        token.bytes[..canonical.len()].copy_from_slice(canonical.as_bytes());
        token.bytes[2] = 0;
    }
    Some(token)
}

// Explicit pairs of language codes. Bibliographic synonyms verified against the Library of Congress ISO 639-2
// code list: https://www.loc.gov/standards/iso639-2/php/code_list.php . This is
// deliberately a finite alias set, not a claim of complete ISO membership.
fn canonical_language(primary: &str) -> Option<&'static str> {
    Some(match primary {
        "ara" => "ar",
        "aze" => "az",
        "bul" => "bg",
        "ben" => "bn",
        "ces" | "cze" => "cs",
        "dan" => "da",
        "deu" | "ger" => "de",
        "ell" | "gre" => "el",
        "eng" => "en",
        "spa" => "es",
        "est" => "et",
        "fas" | "per" => "fa",
        "fin" => "fi",
        "fra" | "fre" => "fr",
        "heb" => "he",
        "hin" => "hi",
        "hrv" => "hr",
        "hun" => "hu",
        "hye" | "arm" => "hy",
        "ind" => "id",
        "ita" => "it",
        "jpn" => "ja",
        "kat" | "geo" => "ka",
        "kaz" => "kk",
        "kor" => "ko",
        "lit" => "lt",
        "lav" => "lv",
        "msa" | "may" => "ms",
        "nld" | "dut" => "nl",
        "nor" => "no",
        "pol" => "pl",
        "por" => "pt",
        "ron" | "rum" => "ro",
        "rus" => "ru",
        "slk" | "slo" => "sk",
        "slv" => "sl",
        "srp" => "sr",
        "swe" => "sv",
        "swa" => "sw",
        "tam" => "ta",
        "tel" => "te",
        "tha" => "th",
        "tgl" => "tl",
        "tur" => "tr",
        "ukr" => "uk",
        "urd" => "ur",
        "uzb" => "uz",
        "vie" => "vi",
        "zho" | "chi" => "zh",
        _ => return None,
    })
}

fn is_known_language(primary: &str) -> bool {
    matches!(
        primary,
        "ar" | "az"
            | "bg"
            | "bn"
            | "cs"
            | "da"
            | "de"
            | "el"
            | "en"
            | "es"
            | "et"
            | "fa"
            | "fi"
            | "fr"
            | "he"
            | "hi"
            | "hr"
            | "hu"
            | "hy"
            | "id"
            | "it"
            | "ja"
            | "ka"
            | "kk"
            | "ko"
            | "lt"
            | "lv"
            | "ms"
            | "nl"
            | "no"
            | "pl"
            | "pt"
            | "ro"
            | "ru"
            | "sk"
            | "sl"
            | "sr"
            | "sv"
            | "sw"
            | "ta"
            | "te"
            | "th"
            | "tl"
            | "tr"
            | "uk"
            | "ur"
            | "uz"
            | "vi"
            | "zh"
    )
}

const KNOWN_LANGUAGE_NAMES: &[(&str, &str)] = &[
    ("arabic", "ar"),
    ("armenian", "hy"),
    ("azerbaijani", "az"),
    ("bengali", "bn"),
    ("bulgarian", "bg"),
    ("chinese", "zh"),
    ("croatian", "hr"),
    ("czech", "cs"),
    ("danish", "da"),
    ("dutch", "nl"),
    ("english", "en"),
    ("estonian", "et"),
    ("farsi", "fa"),
    ("finnish", "fi"),
    ("french", "fr"),
    ("german", "de"),
    ("greek", "el"),
    ("hebrew", "he"),
    ("hindi", "hi"),
    ("hungarian", "hu"),
    ("indonesian", "id"),
    ("italian", "it"),
    ("japanese", "ja"),
    ("kannada", "kn"),
    ("kazakh", "kk"),
    ("korean", "ko"),
    ("latvian", "lv"),
    ("lithuanian", "lt"),
    ("malay", "ms"),
    ("norwegian", "no"),
    ("persian", "fa"),
    ("polish", "pl"),
    ("portuguese", "pt"),
    ("romanian", "ro"),
    ("russian", "ru"),
    ("serbian", "sr"),
    ("slovak", "sk"),
    ("slovenian", "sl"),
    ("spanish", "es"),
    ("swahili", "sw"),
    ("swedish", "sv"),
    ("tagalog", "tl"),
    ("tamil", "ta"),
    ("telugu", "te"),
    ("thai", "th"),
    ("turkish", "tr"),
    ("ukrainian", "uk"),
    ("urdu", "ur"),
    ("vietnamese", "vi"),
];

fn has_language_title(title: &str) -> bool {
    let bytes = title.as_bytes();
    let mut bounded = &bytes[..bytes.len().min(MAX_TITLE_BYTES)];
    // Do not turn a partial token at the scan limit into a recognized word.
    // Byte slicing also permits the bound to split a UTF-8 codepoint safely.
    if bytes.len() > MAX_TITLE_BYTES && bounded.last().is_some_and(u8::is_ascii_alphanumeric) {
        bounded = match bounded
            .iter()
            .rposition(|byte| !byte.is_ascii_alphanumeric())
        {
            Some(index) => &bounded[..=index],
            None => &[],
        };
    }
    bounded
        .split(|byte| !byte.is_ascii_alphanumeric())
        .any(|token| {
            if KNOWN_LANGUAGE_NAMES
                .iter()
                .any(|(name, _)| token.eq_ignore_ascii_case(name.as_bytes()))
            {
                return true;
            }
            if !(2..=3).contains(&token.len()) || !token.iter().all(u8::is_ascii_alphabetic) {
                return false;
            }
            let mut lower = [0; 3];
            for (destination, source) in lower.iter_mut().zip(token) {
                *destination = source.to_ascii_lowercase();
            }
            let primary = std::str::from_utf8(&lower[..token.len()]).expect("ASCII title token");
            is_known_language(canonical_language(primary).unwrap_or(primary))
        })
}
