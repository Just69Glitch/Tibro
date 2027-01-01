//! The Subtitle Database: neither a key nor an account, and other apps are welcome. It asks for the
//! sentence about it in the credits (`NOTICE`): https://api.thesubtitledb.org/llms.txt
use super::{title::Title, *};

const DATABASE: &str = "https://api.thesubtitledb.org";
/// Of every kind that the player reads.
const FORMATS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];

pub(crate) struct Database {
    agent: Agent,
    base: String,
}

impl Database {
    pub fn new() -> Self {
        Self::at(DATABASE)
    }
    fn at(base: &str) -> Self {
        Self {
            agent: agent(base.starts_with("https:")),
            base: base.into(),
        }
    }

    /// Which film was meant, and its subtitles. The service learns the name, the year and the
    /// episode, but nothing else about the file.
    pub fn search(
        &self,
        film: &Path,
        typed: &str,
        language: &str,
    ) -> Result<(String, Vec<Found>), Problem> {
        let stem = film.file_stem().unwrap_or_default().to_string_lossy();
        let typed = typed.trim();
        let wanted = Title::read(if typed.is_empty() { &stem } else { typed });
        let mut place = format!("by-imdb/{}", self.number(&wanted)?);
        if let Some((season, episode)) = wanted.episode {
            place += &format!("/season/{season}/episode/{episode}");
        }
        let languages = match language {
            // Of all languages the first in the alphabet would fill the list.
            "" => "sort=newest".into(),
            "pt" => "lang=pt,pt-BR".into(),
            "zh" => "lang=zh,zt,ze".into(),
            _ => format!("lang={}", encoded(language)),
        };
        let answer = read(
            &self.agent,
            &format!("{}/v1/{place}?limit=100&{languages}", self.base),
        )?;
        let title = &answer["title"];
        let mut name = (title["name"].as_str().unwrap_or_default()).to_owned();
        if let Some(year) = title["year"].as_u64() {
            name += &format!(" ({year})");
        }
        if let Some((season, episode)) = wanted.episode {
            name += &format!(" S{season:02}E{episode:02}");
        }
        let rows = answer["subtitles"]["items"].as_array();
        let mut rows: Vec<Found> = (rows.ok_or(Problem::Service)?.iter())
            .filter_map(|row| self.row(row, &stem))
            .collect();
        // Those made for the same release fit in time, so they come first.
        rows.sort_by_cached_key(|row| std::cmp::Reverse((row.exact, alike(&row.name, &stem))));
        rows.truncate(ROWS);
        Ok((name, rows))
    }

    /// At IMDb.
    fn number(&self, wanted: &Title) -> Result<String, Problem> {
        if is_number(&wanted.name) {
            return Ok(wanted.name.clone());
        }
        let kind = if wanted.episode.is_some() {
            "tv"
        } else {
            "movie"
        };
        let ask = |name: &str| {
            let name = encoded(&name.to_lowercase());
            let url = format!("{}/v1/by-title?type={kind}&limit=1&q={name}", self.base);
            read(&self.agent, &url)
        };
        // The year tells films of the same name apart. That of a series can be the one of the season.
        let year = wanted.year.filter(|_| wanted.episode.is_none());
        let answer = match year.map(|year| ask(&format!("{} {year}", wanted.name))) {
            None | Some(Err(Problem::Unknown)) => ask(&wanted.name)?,
            Some(answer) => answer?,
        };
        let title = &answer["title"];
        // Subtitles of another film are worse than none.
        let sure = answer["match"]["score"].as_f64().unwrap_or(0.0) >= 0.8;
        let near = match (year, title["year"].as_u64()) {
            (Some(own), Some(other)) => u64::from(own).abs_diff(other) <= 1,
            _ => true,
        };
        (title["imdb"].as_str())
            .filter(|number| sure && near && is_number(number))
            .map(Into::into)
            .ok_or(Problem::Unknown)
    }

    fn row(&self, row: &Value, stem: &str) -> Option<Found> {
        let link = row["download_url"].as_str()?;
        if !link.starts_with("https://") && !self.base.starts_with("http://") {
            return None;
        }
        if !FORMATS.contains(&row["format"].as_str()?) {
            return None;
        }
        let name = row["release_name"].as_str().unwrap_or_default().trim();
        let name = if name.is_empty() { "–" } else { name };
        Some(Found {
            link: link.into(),
            name: name.chars().take(200).collect(),
            language: two_letters(row["language"].as_str().unwrap_or_default()),
            exact: name != "–" && letters(name) == letters(stem),
            hearing_impaired: row["hearing_impaired"] == true,
            by_machine: row["ai"].is_string(),
        })
    }

    /// The service gives every text in UTF-8.
    pub fn download(&self, link: &str) -> Result<Vec<u8>, Problem> {
        file(&self.agent, link)
    }
}

/// How many words of the file's name are in the other name.
fn alike(name: &str, stem: &str) -> usize {
    let words = |text: &str| -> std::collections::HashSet<String> {
        (text.to_lowercase().split(|c: char| !c.is_alphanumeric()))
            .filter(|word| !word.is_empty())
            .map(Into::into)
            .collect()
    };
    words(name).intersection(&words(stem)).count()
}
