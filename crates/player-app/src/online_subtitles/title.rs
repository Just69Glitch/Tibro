//! What the name of a file says about its film.
#[derive(Debug, PartialEq)]
pub(super) struct Title {
    pub name: String,
    pub year: Option<u16>,
    /// Season and episode.
    pub episode: Option<(u16, u16)>,
}

impl Title {
    // ponytail: names of the usual kinds; for all others the user can write the name.
    pub fn read(text: &str) -> Self {
        let text = text.replace(['.', '_', '(', ')', '[', ']', '{', '}', ','], " ");
        let mut words: Vec<&str> = text.split_whitespace().filter(|w| *w != "-").collect();
        let mut episode = None;
        if let Some(at) = words.iter().position(|word| {
            episode = episode_number(word);
            episode.is_some()
        }) {
            words.truncate(at);
        }
        // Not the first word: "2001 A Space Odyssey" and "1917".
        let mut year = None;
        if let Some(at) = words.iter().rposition(|w| year_number(w).is_some())
            && at > 0
        {
            year = year_number(words[at]);
            words.truncate(at);
        }
        const TECHNICAL: [&str; 14] = [
            "2160p", "1080p", "1080i", "720p", "576p", "480p", "4k", "uhd", "bluray", "brrip",
            "webrip", "web-dl", "dvdrip", "hdtv",
        ];
        if let Some(at) = words
            .iter()
            .position(|w| TECHNICAL.contains(&w.to_lowercase().as_str()))
            && at > 0
        {
            words.truncate(at);
        }
        Self {
            name: words.join(" "),
            year,
            episode,
        }
    }
}

fn year_number(word: &str) -> Option<u16> {
    let year = (word.len() == 4).then(|| word.parse().ok()).flatten()?;
    (1900..=2099).contains(&year).then_some(year)
}

/// `S01E03`, `s1e3-e4` or `1x03`.
fn episode_number(word: &str) -> Option<(u16, u16)> {
    let word = word.to_ascii_lowercase();
    let (season, rest) = match word.strip_prefix('s') {
        Some(rest) => rest.split_once('e')?,
        None => word.split_once('x')?,
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let whole = digits == rest.len() || word.starts_with('s');
    let size = (1..=2).contains(&season.len()) && (1..=3).contains(&digits) && whole;
    size.then(|| Some((season.parse().ok()?, rest[..digits].parse().ok()?)))?
}
