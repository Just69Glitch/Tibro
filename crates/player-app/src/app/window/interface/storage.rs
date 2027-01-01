//! The prepared files: how much room, how old, and of which films.
use super::*;

pub(super) fn gigabytes(bytes: u64) -> slint::SharedString {
    let rounded = (bytes as f64 / GIB as f64 * 10.0).round() / 10.0;
    slint::format!("{rounded}")
}

pub(super) fn cache_bytes(gigabytes: &str) -> Option<u64> {
    let size = gigabytes
        .parse::<f64>()
        .ok()
        .filter(|size| size.is_finite())?;
    Some((size.clamp(0.5, 500.0) * GIB as f64) as u64)
}

/// Passes the window's choice on to the two rules of the engine, once per choice. It clears up
/// before the room is used up, because a full cache takes no new files.
pub(crate) fn tidy(
    window: &PlayerWindow,
    state: &mut State,
    told: &Cell<Option<(bool, u64, u64)>>,
) {
    let known = (state.cache_expiry_settings())
        .zip(state.cache_auto_cleanup_settings())
        .zip(state.cache_capacity_settings());
    let Some(((expiry, cleanup), capacity)) = known else {
        return;
    };
    window.set_cache_size(gigabytes(capacity.owned_bytes));
    let age = AGES.get(window.get_cache_age().max(0) as usize);
    let days = age.copied().unwrap_or_default();
    if days != 0 {
        state.set_cache_expiry_age(Duration::from_secs(days * 24 * 60 * 60));
    }
    let wanted = (window.get_cache_tidy(), capacity.owned_bytes, days);
    if told.get() == Some(wanted) {
        return;
    }
    let target_payload_charge_bytes = wanted.0.then_some(wanted.1 / 4 * 3);
    let expiry_wanted = CacheExpirySettings { enabled: days != 0 };
    let cleanup_wanted = CacheAutoCleanupSettings {
        target_payload_charge_bytes,
    };
    let done = (expiry == expiry_wanted || state.set_cache_expiry_settings(expiry_wanted).is_ok())
        && (cleanup == cleanup_wanted
            || state
                .set_cache_auto_cleanup_settings(cleanup_wanted)
                .is_ok());
    if done {
        told.set(Some(wanted));
    }
}

/// Where the prepared files are unless the user chose another folder.
pub(super) fn usual_folder() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA");
    let usual = crate::thumbnail_configuration::configuration(None, local, None);
    Some(usual.ok()??.0)
}

/// Without the mark that Windows puts before a long path.
pub(super) fn shown(path: &Path) -> slint::SharedString {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(plain) if !plain.starts_with("UNC") => plain.into(),
        _ => text.as_ref().into(),
    }
}

/// Films with prepared files, the biggest first. A film that was changed has old files as well.
pub(super) fn storage_films(
    prepared: Vec<(player_state::SourceIdentity, u64)>,
) -> Vec<crate::StorageFilm> {
    let mut films = std::collections::BTreeMap::<String, u64>::new();
    for (source, bytes) in prepared {
        *films.entry(source.canonical_path).or_default() += bytes;
    }
    let mut films = films.into_iter().collect::<Vec<_>>();
    films.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    let row = |(path, bytes): (String, u64)| {
        let film = Path::new(&path);
        crate::StorageFilm {
            name: film
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
            folder: film.parent().map(shown).unwrap_or_default(),
            size: playlist_frontend::size_text(bytes).into(),
            path: path.into(),
        }
    };
    films.into_iter().map(row).collect()
}

/// What the prepared files take, for the page Storage.
pub(crate) fn show_storage(window: &PlayerWindow, state: &State) {
    if !settings_seen(window) {
        return;
    }
    let here = state.inspect_cache_paths_root();
    let folder = here.as_deref().map(shown).unwrap_or_default();
    if window.get_cache_folder() != folder {
        let usual = usual_folder().and_then(|usual| std::fs::canonicalize(usual).ok());
        window.set_cache_folder_moved(here.is_some() && here != usual);
        window.set_cache_folder(folder);
    }
    let earlier = state.cache_history_status().roots;
    let earlier = earlier.iter().flat_map(|roots| roots.iter());
    let earlier = earlier.map(|root| root.canonical_parent());
    let earlier = earlier.filter(|parent| here.as_deref() != Some(*parent));
    window.set_cache_folders(show_rows(
        window.get_cache_folders(),
        earlier.map(shown).collect(),
        |_| {},
    ));
    let seen = state.cache_control_diagnostics_observation();
    let Some(cache) = seen.and_then(|seen| seen.background.cache) else {
        return;
    };
    let whole = cache
        .categories
        .iter()
        .map(|c| c.charged_bytes)
        .sum::<u64>();
    let rows = cache.categories.iter().map(|used| {
        let (scope, name) = match used.category {
            player_cache::Category::Preparation => {
                (0, crate::words::key::FILM_PREPARED_SOUND_AND_SUBTITLES)
            }
            player_cache::Category::Thumbnail => {
                (1, crate::words::key::SETTINGS_PREVIEWS_PREVIEW_PICTURES)
            }
            player_cache::Category::Font => (2, crate::words::key::MESSAGES_STORAGE_FONTS),
        };
        crate::StorageRow {
            scope,
            name: crate::words::say(name).into(),
            size: playlist_frontend::size_text(used.actual_bytes).into(),
            part: used.charged_bytes as f32 / whole.max(1) as f32,
        }
    });
    let mut rows = rows.collect::<Vec<_>>();
    rows.sort_by_key(|row| row.scope);
    window.set_storage_rows(show_rows(window.get_storage_rows(), rows, |_| {}));
    let used = cache.categories.iter().map(|c| c.actual_bytes).sum();
    let (used, most) = (playlist_frontend::size_text(used), window.get_cache_size());
    window.set_storage_total(slint::format!("{used} / {most} GB"));
    if let Some(bridge) = &state.thumbnails {
        let (films, files) = bridge.prepared_media();
        window.set_storage_full(files >= player_cache::MAX_ENTRIES);
        let films = storage_films(films);
        window.set_storage_films(show_rows(window.get_storage_films(), films, |_| {}));
    }
}
