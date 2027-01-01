//! Subtitles from the internet: The Subtitle Database, which needs neither a key nor an account.
//! Nothing here runs before the user asks for a search.
#![forbid(unsafe_code)]

use crate::words::key;
use serde_json::Value;
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use ureq::{
    Agent,
    tls::{RootCerts, TlsConfig, TlsProvider},
};

mod database;
mod title;
pub(crate) use database::Database;

const ROWS: usize = 40;
const ANSWER_BYTES: u64 = 4 * 1024 * 1024;
const FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Found {
    pub link: String,
    pub name: String,
    pub language: String,
    /// Made for exactly this file.
    pub exact: bool,
    pub hearing_impaired: bool,
    pub by_machine: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    Offline,
    TooFast,
    Service,
    NotSaved,
    /// No film has this name.
    Unknown,
}
impl Problem {
    pub fn sentence(self) -> &'static str {
        match self {
            Self::Offline => key::SUBTITLES_SEARCH_OFFLINE,
            Self::TooFast => key::SUBTITLES_SEARCH_TOO_FAST,
            Self::Service => key::SUBTITLES_SEARCH_NO_ANSWER,
            Self::NotSaved => key::SUBTITLES_SEARCH_NOT_SAVED,
            Self::Unknown => key::SUBTITLES_SEARCH_NOT_RECOGNIZED,
        }
    }
}

pub(crate) fn agent(only_https: bool) -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier);
    let agent = Agent::config_builder()
        .tls_config(tls.build())
        .https_only(only_https)
        .http_status_as_error(false)
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent(concat!("Tibro v", env!("CARGO_PKG_VERSION")))
        .build();
    agent.into()
}

/// The address needs neither a key nor an account.
fn file(agent: &Agent, link: &str) -> Result<Vec<u8>, Problem> {
    let mut file = agent.get(link).call().map_err(|_| Problem::Offline)?;
    match file.status().as_u16() {
        200..=299 => {}
        429 => return Err(Problem::TooFast),
        _ => return Err(Problem::Service),
    }
    let bytes = (file.body_mut().with_config().limit(FILE_BYTES)).read_to_vec();
    (bytes.ok())
        .filter(|bytes| ending(bytes).is_some())
        .ok_or(Problem::Service)
}

fn read(agent: &Agent, url: &str) -> Result<Value, Problem> {
    let mut answer = agent.get(url).call().map_err(|_| Problem::Offline)?;
    match answer.status().as_u16() {
        200..=299 => {}
        404 => return Err(Problem::Unknown),
        429 => return Err(Problem::TooFast),
        _ => return Err(Problem::Service),
    }
    let text = (answer.body_mut().with_config().limit(ANSWER_BYTES)).read_to_string();
    serde_json::from_str(&text.unwrap_or_default()).map_err(|_| Problem::Service)
}

/// The code that the player uses for a language.
fn two_letters(code: &str) -> String {
    match code {
        "pob" | "pb" => "pt".into(),
        "zht" | "zhe" | "zt" | "ze" => "zh".into(),
        other => player_core::audio_policy::PreferredLanguage::parse(other)
            .map_or_else(|_| other.chars().take(12).collect(), |l| l.as_str().into()),
    }
}

/// The number of a film at IMDb.
fn is_number(word: &str) -> bool {
    (word.strip_prefix("tt"))
        .is_some_and(|n| (5..=12).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

fn letters(name: &str) -> String {
    let name = name.to_lowercase().replace('&', "and");
    name.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// By what is in it: the player goes by the ending later.
// ponytail: no packed files and no UTF-16; unpack them here when a service sends some.
fn ending(bytes: &[u8]) -> Option<&'static str> {
    let has = |mark: &[u8]| bytes.windows(mark.len()).any(|part| part == mark);
    let start = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if start.starts_with(b"WEBVTT") {
        Some("vtt")
    } else if has(b"[Script Info]") {
        Some("ass")
    } else {
        has(b"-->").then_some("srt")
    }
}

fn encoded(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Next to the film, where every player finds it, else in `instead`. Never over another file.
pub(crate) fn save(
    film: &Path,
    language: &str,
    text: &[u8],
    instead: &Path,
) -> Result<PathBuf, Problem> {
    let stem = film.file_stem().unwrap_or_default().to_string_lossy();
    let language: String = (language.chars())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(12)
        .collect();
    let ending = ending(text).unwrap_or("srt");
    let _ = std::fs::create_dir_all(instead);
    for folder in film.parent().into_iter().chain([instead]) {
        for number in 1..100 {
            let number = if number == 1 {
                String::new()
            } else {
                format!(".{number}")
            };
            let path = folder.join(format!("{stem}{number}.{language}.{ending}"));
            match File::create_new(&path) {
                Ok(mut file) => {
                    if file.write_all(text).is_ok() {
                        return Ok(path);
                    }
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    break;
                }
                // The same subtitles again.
                Err(_) if std::fs::read(&path).is_ok_and(|old| old == text) => {
                    return Ok(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => break,
            }
        }
    }
    Err(Problem::NotSaved)
}
