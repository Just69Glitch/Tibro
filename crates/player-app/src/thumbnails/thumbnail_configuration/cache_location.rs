//! Pure next-startup path selection. Filesystem preparation stays on the Store worker.
use crate::playback_thumbnails::PlaybackThumbnailMode;
use player_core::cache_location_settings::CacheLocationSettings;
use std::{ffi::OsString, path::PathBuf};

pub(crate) struct CacheStartupPlan {
    pub(crate) explicit_parent: Option<PathBuf>,
    pub(crate) default_parent: Option<PathBuf>,
    pub(crate) scratch: PathBuf,
    pub(crate) mode: PlaybackThumbnailMode,
    pub(crate) initial_source: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheLocationProvenance {
    Explicit,
    Saved,
    Default,
}

pub(crate) struct SelectedCacheParent {
    pub(crate) parent: PathBuf,
    pub(crate) provenance: CacheLocationProvenance,
    pub(crate) settings_revision: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheSelectionUnavailable {
    SavedUnavailable,
    InvalidExplicit,
    InvalidSaved,
    DefaultUnavailable,
    InvalidDefault,
}

pub(crate) fn startup_plan(
    cache_override: Option<OsString>,
    local_app_data: Option<OsString>,
    mode: Option<OsString>,
    scratch: PathBuf,
    initial_source: Option<PathBuf>,
) -> Result<Option<CacheStartupPlan>, &'static str> {
    let mode = match mode.as_deref() {
        None => PlaybackThumbnailMode::PlaybackAware,
        Some(value) => match value.to_str() {
            Some("off") => return Ok(None),
            Some("aware") => PlaybackThumbnailMode::PlaybackAware,
            Some("unlimited") => PlaybackThumbnailMode::DiagnosticUnlimited,
            _ => return Err("invalid thumbnail mode"),
        },
    };
    let explicit_parent = cache_override.map(PathBuf::from);
    if let Some(parent) = &explicit_parent {
        super::validate_path(parent)?;
    }
    // An unusable fallback must not defeat a readable saved override.
    let default_parent = local_app_data
        .map(PathBuf::from)
        .map(|parent| parent.join("Tibro").join("prepared-files"));
    Ok(Some(CacheStartupPlan {
        explicit_parent,
        default_parent,
        scratch,
        mode,
        initial_source,
    }))
}

pub(crate) fn resolve_startup_parent(
    plan: &CacheStartupPlan,
    saved: Option<(u64, &CacheLocationSettings)>,
) -> Result<SelectedCacheParent, CacheSelectionUnavailable> {
    if let Some(parent) = &plan.explicit_parent {
        super::validate_path(parent).map_err(|_| CacheSelectionUnavailable::InvalidExplicit)?;
        return Ok(SelectedCacheParent {
            parent: parent.clone(),
            provenance: CacheLocationProvenance::Explicit,
            settings_revision: None,
        });
    }
    let (revision, settings) = saved.ok_or(CacheSelectionUnavailable::SavedUnavailable)?;
    settings
        .validate()
        .map_err(|_| CacheSelectionUnavailable::InvalidSaved)?;
    if let Some(raw) = &settings.parent_override {
        let parent = PathBuf::from(raw);
        super::validate_path(&parent).map_err(|_| CacheSelectionUnavailable::InvalidSaved)?;
        return Ok(SelectedCacheParent {
            parent,
            provenance: CacheLocationProvenance::Saved,
            settings_revision: Some(revision),
        });
    }
    let parent = plan
        .default_parent
        .as_ref()
        .ok_or(CacheSelectionUnavailable::DefaultUnavailable)?;
    super::validate_path(parent).map_err(|_| CacheSelectionUnavailable::InvalidDefault)?;
    Ok(SelectedCacheParent {
        parent: parent.clone(),
        provenance: CacheLocationProvenance::Default,
        settings_revision: Some(revision),
    })
}
