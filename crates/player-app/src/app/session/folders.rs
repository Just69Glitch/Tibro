//! What a drop stands for: a file is itself, a folder is the films and the sound in it.
use player_state::playlist::{MAX_PLAYLIST_ITEMS, natural_order};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What the player opens. The dialog offers these, and in a folder nothing else counts.
pub(in crate::app) const MEDIA: [&str; 55] = [
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "ts", "m2ts", "wmv", "flv", "mpg", "mpeg", "3gp",
    "mts", "m2t", "vob", "ogv", "ogm", "asf", "3g2", "f4v", "divx", "mk3d", "mpe", "m1v", "m2v",
    "mxf", "gxf", "nut", "rm", "rmvb", "dv", // sound
    "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "mka", "wma", "m4b", "oga", "spx", "weba",
    "mp2", "aif", "aiff", "ac3", "eac3", "dts", "amr", "ape", "wv", "tta",
];
/// A drop of a whole drive ends here.
const DEPTH: u32 = 8;
const ENTRIES: usize = 100_000;
const TIME: Duration = Duration::from_secs(10);

#[derive(Debug, Default, PartialEq)]
pub(in crate::app) struct Found {
    pub files: Vec<String>,
    pub folder: bool,
    /// Not everything was looked at.
    pub cut: bool,
}

/// Can take long, so never in the thread of the window. A file that was given by itself stays,
/// whatever its name is.
pub(in crate::app) fn expand(given: Vec<String>) -> Found {
    let mut found = Found::default();
    let mut left = (ENTRIES, Instant::now() + TIME);
    let mut given: Vec<PathBuf> = given.into_iter().map(PathBuf::from).collect();
    // Explorer begins with the file that the mouse held.
    sort(&mut given);
    for path in given {
        if path.is_dir() {
            found.folder = true;
            walk(&path, DEPTH, &mut left, &mut found);
        } else {
            take(&path, &mut found);
        }
    }
    found
}
/// The files of a folder come first, then its folders.
fn walk(folder: &Path, depth: u32, left: &mut (usize, Instant), found: &mut Found) {
    // One that cannot be read is left out.
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    for entry in entries.flatten() {
        if left.0 == 0 || Instant::now() > left.1 {
            found.cut = true;
            break;
        }
        left.0 -= 1;
        // A link could lead back to where we came from.
        let Some(kind) = entry.file_type().ok().filter(|kind| !kind.is_symlink()) else {
            continue;
        };
        if hidden(&entry) {
            continue;
        }
        if kind.is_dir() {
            folders.push(entry.path());
        } else if media(&entry.path()) {
            files.push(entry.path());
        }
    }
    sort(&mut files);
    sort(&mut folders);
    for file in &files {
        take(file, found);
    }
    for folder in &folders {
        if depth == 0 || found.cut {
            found.cut = true;
            return;
        }
        walk(folder, depth - 1, left, found);
    }
}
fn take(file: &Path, found: &mut Found) {
    if found.files.len() >= MAX_PLAYLIST_ITEMS {
        found.cut = true;
    } else if let Some(file) = file.to_str() {
        found.files.push(file.to_owned());
    }
}
fn sort(paths: &mut [PathBuf]) {
    let name = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default();
        name.to_string_lossy().to_lowercase()
    };
    paths.sort_by(|a, b| natural_order(&name(a), &name(b)));
}
fn hidden(entry: &std::fs::DirEntry) -> bool {
    if entry.file_name().to_string_lossy().starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        (entry.metadata()).is_ok_and(|data| data.file_attributes() & HIDDEN_OR_SYSTEM != 0)
    }
    #[cfg(not(windows))]
    false
}
fn media(file: &Path) -> bool {
    use std::io::Read;
    let kind = file.extension().unwrap_or_default().to_string_lossy();
    let kind = kind.to_ascii_lowercase();
    let first = || {
        let mut first = [0; 5];
        let read = std::fs::File::open(file).and_then(|mut file| file.read_exact(&mut first));
        read.is_ok().then_some(first)
    };
    MEDIA.contains(&kind.as_str())
        && match kind.as_str() {
            // Programs in TypeScript have the same endings as films from television. The mark of
            // those comes first, or after the time that some recorders put before it.
            "ts" | "mts" => first().is_some_and(|first| first[0] == 0x47 || first[4] == 0x47),
            // Descriptions of devices are text and have the ending of a kind of sound.
            "dts" => first().is_some_and(|first| !first.is_ascii() || first.contains(&0)),
            _ => true,
        }
}
