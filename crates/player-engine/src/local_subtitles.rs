//! Subtitle files that lie next to the film, like "Film.en.srt" or "Subs/Film.srt".
use crate::external_subtitles::EXTENSIONS;
use player_core::subtitle_policy::{SubtitleFileName, SubtitlePreferences};
use player_state::{LayerId, SourceIdentity, SubtitleSource, SubtitleState};
use std::{path::Path, sync::mpsc, thread, time::Duration};

/// Looked at in one folder.
const ENTRIES: usize = 10_000;
/// Offered for one film. Those in the wanted languages come first.
const FILES: usize = 8;
/// The film does not wait longer. A slower drive offers its files at the next opening.
const PATIENCE: Duration = Duration::from_millis(250);
/// Marks the ones that were found, in contrast to those that the user added.
const FOUND: &str = "beside-";

#[derive(Debug)]
pub struct LocalSubtitle {
    pub id: LayerId,
    pub identity: SourceIdentity,
    pub name: SubtitleFileName,
}
pub(crate) type Search = mpsc::Receiver<Vec<LocalSubtitle>>;

/// Looks while the film is opened.
pub(crate) fn start(film: &Path, wanted: &SubtitlePreferences) -> Search {
    let (tell, found) = mpsc::sync_channel(1);
    let (film, wanted) = (film.to_owned(), wanted.clone());
    // Without the thread nothing is found, and the film opens all the same.
    let _ = thread::Builder::new()
        .name("tibro-subtitle-files".into())
        .spawn(move || tell.send(search(&film, &wanted)));
    found
}

pub(crate) fn wait(found: Search) -> Vec<LocalSubtitle> {
    found.recv_timeout(PATIENCE).unwrap_or_default()
}

fn search(film: &Path, wanted: &SubtitlePreferences) -> Vec<LocalSubtitle> {
    let Ok(film) = std::path::absolute(film) else {
        return vec![];
    };
    let stem = film.file_stem().and_then(|stem| stem.to_str());
    let (Some(folder), Some(stem)) = (film.parent(), stem) else {
        return vec![];
    };
    let subs = folder.join("Subs");
    let of_this_film = subs.join(stem);
    let mut found = vec![];
    for place in [folder, &subs, &folder.join("Subtitles"), &of_this_film] {
        let Ok(entries) = std::fs::read_dir(place) else {
            continue;
        };
        for entry in entries.take(ENTRIES).flatten() {
            let path = entry.path();
            let kind = path.extension().and_then(|kind| kind.to_str());
            let kind = kind.unwrap_or_default().to_ascii_lowercase();
            let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            let name = if place == of_this_film {
                Some(SubtitleFileName::in_own_folder(stem, name))
            } else {
                SubtitleFileName::of(stem, name)
            };
            if EXTENSIONS.contains(&kind.as_str())
                && let Some(name) = name
            {
                found.push((path, name));
            }
        }
    }
    found.sort_by_cached_key(|(path, name)| (name.place(wanted), path.clone()));
    let found = found.into_iter().filter_map(|(path, name)| {
        let identity = SourceIdentity::capture(&path).ok()?;
        // The same at every opening, so the settings of the file are found again.
        let id = LayerId(format!(
            "{FOUND}{}",
            path.strip_prefix(folder).ok()?.to_str()?
        ));
        (identity.byte_len > 0).then_some(LocalSubtitle { id, identity, name })
    });
    found.take(FILES).collect()
}

/// A file that was found here once and is not there any more.
pub(crate) fn is_gone(layer: &SubtitleState) -> bool {
    matches!(&layer.source, SubtitleSource::External(file)
        if is_found(&layer.id)
            && matches!(Path::new(&file.canonical_path).try_exists(), Ok(false)))
}

/// Not added by the user.
pub fn is_found(layer: &LayerId) -> bool {
    layer.0.starts_with(FOUND)
}
