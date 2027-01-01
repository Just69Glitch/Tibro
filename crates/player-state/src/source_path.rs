//! Which paths may be a film: never one of our own files.
use super::*;

// These sidecar names are reserved for new source records. Existing family
// claims still inspect older records under their own established name scope.
pub(super) const ADDITIONAL_SOURCE_WRITER_OWNED_NAMES: [&str; 27] = [
    subtitle_processing::OWNED[0],
    subtitle_processing::OWNED[1],
    subtitle_processing::OWNED[2],
    audio_processing_settings::OWNED[0],
    audio_processing_settings::OWNED[1],
    audio_processing_settings::OWNED[2],
    thumbnail_policy::OWNED[0],
    thumbnail_policy::OWNED[1],
    thumbnail_policy::OWNED[2],
    cache_capacity_settings::OWNED[0],
    cache_capacity_settings::OWNED[1],
    cache_capacity_settings::OWNED[2],
    cache_auto_cleanup_settings::OWNED[0],
    cache_auto_cleanup_settings::OWNED[1],
    cache_auto_cleanup_settings::OWNED[2],
    cache_expiry_settings::OWNED[0],
    cache_expiry_settings::OWNED[1],
    cache_expiry_settings::OWNED[2],
    cache_location_settings::OWNED[0],
    cache_location_settings::OWNED[1],
    cache_location_settings::OWNED[2],
    cache_history::OWNED[0],
    cache_history::OWNED[1],
    cache_history::OWNED[2],
    films::OWNED[0],
    films::OWNED[1],
    films::OWNED[2],
];

pub(super) fn is_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(super) fn regular_or_missing(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && !is_reparse(&m) => Ok(true),
        Ok(_) => Err(std::io::Error::other("owned store path is not a regular file").into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut left = left.components();
        let mut right = right.components();
        loop {
            match (left.next(), right.next()) {
                (Some(a), Some(b))
                    if a.as_os_str()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()) => {}
                (None, None) => return true,
                _ => return false,
            }
        }
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Whether the drive or network folder of a file answers. It can take long: ask on a thread.
pub fn drive_is_there(path: &Path) -> bool {
    (path.ancestors().last()).is_some_and(|drive| fs::metadata(drive).is_ok())
}

/// Where the file is if its drive came back with another letter. Without `known` only one single
/// file at the same place counts. It can take long, like [`drive_is_there`].
pub fn on_another_letter(path: &Path, known: Option<&SourceIdentity>) -> Option<PathBuf> {
    let text = path.to_str()?;
    let rest = crate::below_letter(text)?;
    let mut found = ('A'..='Z')
        .map(|letter| format!("{letter}:{rest}"))
        .filter(|other| !text.ends_with(other.as_str()))
        .filter(|other| match known {
            Some(known) => SourceIdentity::capture(Path::new(other))
                .is_ok_and(|other| other.moved_with_its_drive(known)),
            None => Path::new(other).is_file(),
        });
    let first = found.next()?;
    (known.is_some() || found.next().is_none()).then(|| first.into())
}

fn drive_is_away(error: &std::io::Error) -> bool {
    // Not ready, and the ways in which Windows says that a network folder is gone.
    cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(21 | 53 | 55 | 59 | 64 | 67 | 1231 | 1232)
        )
}

fn without_dots(path: &Path) -> Result<PathBuf, Error> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => (),
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return Err(corrupt("invalid source path"));
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

// Resolve existing aliases even when the final source file is missing. The
// remaining nonexistent suffix is lexical only; no source file is created.
pub(super) fn prospective_source_path(path: &Path) -> Result<PathBuf, Error> {
    let mut cursor = path.to_owned();
    let mut suffix = Vec::new();
    loop {
        let existing = if cursor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &cursor
        };
        match fs::canonicalize(existing) {
            Ok(mut resolved) => {
                for part in suffix.iter().rev() {
                    resolved.push(part);
                }
                return without_dots(&resolved);
            }
            // Nothing of ours can lie on a drive that is not there, so the plain path will do.
            Err(error) if drive_is_away(&error) => return without_dots(path),
            // Not there, or it may not be read, such as a locked drive. A film like that must
            // not keep everything else from being saved.
            Err(error) if error.raw_os_error().is_some() => {
                let component = cursor
                    .components()
                    .next_back()
                    .ok_or_else(|| corrupt("invalid source path"))?;
                suffix.push(component.as_os_str().to_owned());
                if !cursor.pop() {
                    return without_dots(path);
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

// Resolve the parent but retain the final lexical filename. Resolving the leaf
// itself would lose the owned-name claim when that leaf redirects elsewhere.
pub(super) fn lexical_source_path(path: &Path) -> Result<PathBuf, Error> {
    let Some(name) = path.file_name() else {
        return prospective_source_path(path);
    };
    let mut lexical = prospective_source_path(path.parent().unwrap_or_else(|| Path::new(".")))?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let verbatim = matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)));
        if !verbatim {
            // Ordinary Win32 leaf spellings with trailing dots/spaces denote
            // the unsuffixed name. Canonicalizing only the parent must not
            // accidentally reinterpret that suffix under a verbatim prefix.
            let name = name
                .to_str()
                .ok_or_else(|| corrupt("source path is not Unicode"))?
                .trim_end_matches(['.', ' ']);
            if name.is_empty() {
                return Err(corrupt("ambiguous source filename"));
            }
            lexical.push(name);
            return Ok(lexical);
        }
    }
    lexical.push(name);
    Ok(lexical)
}
