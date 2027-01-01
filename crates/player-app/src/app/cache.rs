//! The disk cache: size, age, place, clearing, moving.
use super::*;

pub(super) mod cache_auto_cleanup;

pub(super) mod cache_capacity_settings;

pub(super) mod cache_expiry;

pub(super) mod cache_history;

pub(super) mod cache_location_settings;
pub(super) mod cache_migration;
pub(super) mod cache_migration_frontend;
pub(super) mod cache_paths;

pub(super) mod cache_prune_settings;

pub(super) mod current_media_usage;
pub(super) mod derived_clear;
pub(super) mod derived_clear_frontend;
pub(super) mod media_clear;
