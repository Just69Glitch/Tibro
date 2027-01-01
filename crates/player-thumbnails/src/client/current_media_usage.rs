//! Demand-only accounting from the existing owner's last immutable index view.
use super::*;
use player_cache::{CategoryUsage, Snapshot as CacheSnapshot};
use std::sync::Weak;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaUsageUnavailable {
    NoCurrentSource,
    NoCacheOwner,
    NotPublished,
    OwnerUnavailable,
    StaleObservation,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaUsageTotals {
    pub entries: u16,
    pub ready: u16,
    pub staging: u16,
    pub retired: u16,
    pub actual_bytes: u64,
    pub charged_bytes: u64,
}
#[derive(Clone, Debug)]
pub struct IndexedMediaUsage {
    pub cache_fence: u64,
    pub epoch: u64,
    pub categories: [CategoryUsage; 3],
    pub totals: MediaUsageTotals,
    pub unknown_entries_seen: u16,
    pub scan_incomplete: bool,
    pub root_usage_incomplete: bool,
    pub poisoned: bool,
    pub closed: bool,
    pub incomplete: bool,
    // A weak authority receipt prevents equal fence/epoch aliasing across services.
    authority: Weak<Shared>,
    observed_cache_fence: u64,
    observed_epoch: u64,
}
#[derive(Clone, Debug)]
pub enum CurrentMediaUsage {
    Unavailable(MediaUsageUnavailable),
    Indexed(IndexedMediaUsage),
}
impl Client {
    /// Reduce only the existing owner's last immutable indexed snapshot. This
    /// admits no refresh, filesystem read or job, and excludes root metadata.
    pub fn current_media_usage(&self, source: &SourceIdentity) -> CurrentMediaUsage {
        let Some(cache_fence) = self.media_usage_fence() else {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::OwnerUnavailable);
        };
        let status = self.background.status();
        if status.state != player_jobs::ServiceState::Ready || status.failure.is_some() {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::OwnerUnavailable);
        }
        let Some(snapshot) = status.cache.as_deref() else {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::NotPublished);
        };
        if snapshot.closed || snapshot.entries.len() > player_cache::MAX_ENTRIES {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::OwnerUnavailable);
        }
        let usage = project(snapshot, source, cache_fence, Arc::downgrade(&self.shared));
        if !self.current_media_usage_is_current(&usage) {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::StaleObservation);
        }
        CurrentMediaUsage::Indexed(usage)
    }
    /// Every film that has files here, with their bytes, and the number of all files.
    pub fn prepared_media(&self) -> (Vec<(SourceIdentity, u64)>, usize) {
        let status = self.background.status();
        let mut films: Vec<(SourceIdentity, u64)> = Vec::new();
        let entries = status.cache.as_deref().map_or(&[][..], |c| &c.entries);
        for entry in entries {
            if entry.state != player_cache::EntryState::Ready {
                continue;
            }
            let source = entry.key.source();
            match films.iter_mut().find(|(known, _)| known == source) {
                Some((_, bytes)) => *bytes += entry.length,
                None => films.push((source.clone(), entry.length)),
            }
        }
        (films, entries.len())
    }
    /// Receipt validity, not snapshot freshness. Later same-epoch production can
    /// change accounting; callers must label retained numbers as last observed.
    pub fn current_media_usage_is_current(&self, usage: &IndexedMediaUsage) -> bool {
        if usage.cache_fence != usage.observed_cache_fence
            || usage.epoch != usage.observed_epoch
            || !Weak::ptr_eq(&usage.authority, &Arc::downgrade(&self.shared))
            || self.media_usage_fence() != Some(usage.cache_fence)
        {
            return false;
        }
        let owner = self.background.cache_cleanup_observation();
        owner.service_state == player_jobs::ServiceState::Ready
            && !owner.service_failed
            && owner
                .cache
                .is_some_and(|cache| !cache.closed && cache.epoch == usage.epoch)
            && self.media_usage_fence() == Some(usage.cache_fence)
    }
    fn media_usage_fence(&self) -> Option<u64> {
        let gate = self.shared.lock();
        (gate.view.state == ClientState::Ready
            && !gate.close_requested
            && !gate.clear_pending
            && !gate.resources_done
            && gate.view.failure.is_none())
        .then_some(gate.fences.cache)
    }
}
pub(super) fn project(
    snapshot: &CacheSnapshot,
    source: &SourceIdentity,
    cache_fence: u64,
    authority: Weak<Shared>,
) -> IndexedMediaUsage {
    let category = |category| CategoryUsage {
        category,
        entries: 0,
        ready: 0,
        staging: 0,
        retired: 0,
        actual_bytes: 0,
        charged_bytes: 0,
    };
    let mut categories = [
        category(Category::Preparation),
        category(Category::Thumbnail),
        category(Category::Font),
    ];
    // Cache validates and publishes at most MAX_ENTRIES. Compare the complete
    // immutable source identity, never only a path or a UI occurrence label.
    for entry in &snapshot.entries {
        if entry.key.source() != source {
            continue;
        }
        let index = match entry.key.category() {
            Category::Preparation => 0,
            Category::Thumbnail => 1,
            Category::Font => 2,
        };
        let usage = &mut categories[index];
        usage.entries += 1;
        match entry.state {
            player_cache::EntryState::Ready => usage.ready += 1,
            player_cache::EntryState::Staging => usage.staging += 1,
            player_cache::EntryState::Retired => usage.retired += 1,
        }
        usage.actual_bytes += entry.length;
        usage.charged_bytes += entry.charged_bytes;
    }
    let mut totals = MediaUsageTotals::default();
    for category in &categories {
        totals.entries += category.entries;
        totals.ready += category.ready;
        totals.staging += category.staging;
        totals.retired += category.retired;
        totals.actual_bytes += category.actual_bytes;
        totals.charged_bytes += category.charged_bytes;
    }
    IndexedMediaUsage {
        cache_fence,
        epoch: snapshot.epoch,
        categories,
        totals,
        unknown_entries_seen: snapshot.unknown_entries_seen,
        scan_incomplete: snapshot.scan_incomplete,
        root_usage_incomplete: snapshot.root_usage_incomplete,
        poisoned: snapshot.poisoned,
        closed: snapshot.closed,
        incomplete: snapshot.unknown_entries_seen > 0
            || snapshot.scan_incomplete
            || snapshot.root_usage_incomplete
            || snapshot.poisoned,
        authority,
        observed_cache_fence: cache_fence,
        observed_epoch: snapshot.epoch,
    }
}
