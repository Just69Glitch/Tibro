//! Startup-only thumbnail cache configuration and protected-root preparation.
#![forbid(unsafe_code)]

use crate::playback_thumbnails::PlaybackThumbnailMode;
use player_cache::{CacheOptions, Limits as CacheLimits};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

mod cache_location;
pub(crate) use cache_location::{
    CacheLocationProvenance, CacheSelectionUnavailable, CacheStartupPlan, resolve_startup_parent,
    startup_plan,
};

const MAX_PATH_BYTES: usize = 4096;

pub(crate) fn configuration(
    cache_override: Option<OsString>,
    local_app_data: Option<OsString>,
    mode: Option<OsString>,
) -> Result<Option<(PathBuf, PlaybackThumbnailMode)>, &'static str> {
    let mode = match mode.as_deref() {
        None => PlaybackThumbnailMode::PlaybackAware,
        Some(value) => match value.to_str() {
            Some("aware") => PlaybackThumbnailMode::PlaybackAware,
            Some("unlimited") => PlaybackThumbnailMode::DiagnosticUnlimited,
            Some("off") => return Ok(None),
            _ => return Err("invalid thumbnail mode"),
        },
    };
    let parent = match cache_override {
        Some(value) => PathBuf::from(value),
        None => {
            let local =
                PathBuf::from(local_app_data.ok_or("thumbnail cache location unavailable")?);
            validate_path(&local)?;
            local.join("Tibro").join("prepared-files")
        }
    };
    validate_path(&parent)?;
    Ok(Some((parent, mode)))
}

/// Prepare directories before starting the background owner, never in a callback.
/// Cache itself retains ownership of its marker, index, lock and derived namespace.
pub(crate) fn prepare_cache(
    parent: &Path,
    state_directory: &Path,
    scratch: &Path,
) -> Result<CacheOptions, &'static str> {
    validate_path(parent)?;
    validate_path(state_directory)?;
    validate_path(scratch)?;
    fs::create_dir_all(state_directory).map_err(|_| "thumbnail state directory unavailable")?;
    let state_directory = canonical_directory(state_directory)?;
    let scratch = canonical_directory(scratch)?;
    let protected_roots = vec![state_directory, scratch];

    // Resolve existing aliases before creating anything at the proposed cache location.
    let proposed = prospective_parent(parent)?;
    reject_overlap(&proposed, &protected_roots)?;
    fs::create_dir_all(&proposed).map_err(|_| "thumbnail cache directory unavailable")?;
    let parent = canonical_directory(&proposed)?;
    // Recheck actual resolution after creation; a failure never opens the Cache owner.
    reject_overlap(&parent, &protected_roots)?;
    Ok(CacheOptions {
        parent,
        protected_roots,
        limits: CacheLimits::default(),
    })
}

pub(crate) fn validate_path(path: &Path) -> Result<(), &'static str> {
    let text = path.to_str().ok_or("thumbnail path must be Unicode")?;
    if text.is_empty()
        || text.len() > MAX_PATH_BYTES
        || text.contains('\0')
        || !path.is_absolute()
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err("invalid thumbnail directory path");
    }
    Ok(())
}

fn canonical_directory(path: &Path) -> Result<PathBuf, &'static str> {
    let canonical = fs::canonicalize(path).map_err(|_| "thumbnail directory unavailable")?;
    validate_path(&canonical)?;
    if !fs::metadata(&canonical)
        .map_err(|_| "thumbnail directory unavailable")?
        .is_dir()
    {
        return Err("thumbnail location is not a directory");
    }
    Ok(canonical)
}

fn prospective_parent(parent: &Path) -> Result<PathBuf, &'static str> {
    let mut ancestor = parent.to_path_buf();
    let mut missing = Vec::new();
    // Input bytes are bounded, hence this also bounds the walk and retained suffix.
    for _ in 0..=MAX_PATH_BYTES {
        match fs::symlink_metadata(&ancestor) {
            Ok(_) => {
                let mut resolved = canonical_directory(&ancestor)?;
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                validate_path(&resolved)?;
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let component = ancestor
                    .file_name()
                    .ok_or("thumbnail cache ancestor unavailable")?
                    .to_os_string();
                missing.push(component);
                if !ancestor.pop() {
                    return Err("thumbnail cache ancestor unavailable");
                }
            }
            Err(_) => return Err("thumbnail cache ancestor unavailable"),
        }
    }
    Err("thumbnail cache ancestor limit exceeded")
}

fn reject_overlap(parent: &Path, protected_roots: &[PathBuf]) -> Result<(), &'static str> {
    if protected_roots
        .iter()
        .any(|root| component_prefix(parent, root) || component_prefix(root, parent))
    {
        return Err("thumbnail cache overlaps protected directory");
    }
    Ok(())
}

fn component_prefix(path: &Path, prefix: &Path) -> bool {
    let mut parts = path.components();
    prefix.components().all(|expected| {
        parts.next().is_some_and(|actual| {
            #[cfg(windows)]
            {
                actual.as_os_str().to_string_lossy().to_lowercase()
                    == expected.as_os_str().to_string_lossy().to_lowercase()
            }
            #[cfg(not(windows))]
            {
                actual == expected
            }
        })
    })
}
