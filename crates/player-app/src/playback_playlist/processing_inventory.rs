use super::*;
use player_engine::session::{TrackDescriptor, TrackKind};
use player_state::SourceIdentity;
const MAX_BYTES: usize = 256 * 1024;
#[derive(Clone, Debug)]
pub(crate) struct ProcessingInventory {
    pub occurrence: EntryToken,
    pub source: SourceIdentity,
    pub tracks: Vec<TrackDescriptor>,
}
impl ProcessingInventory {
    fn charge(&self) -> usize {
        self.occurrence.id().0.len()
            + self.source.canonical_path.len()
            + self
                .tracks
                .iter()
                .map(|t| {
                    std::mem::size_of::<TrackDescriptor>()
                        + t.id.0.len()
                        + t.codec.len()
                        + t.title.as_ref().map_or(0, String::len)
                        + t.language.as_ref().map_or(0, String::len)
                })
                .sum::<usize>()
    }
}
#[derive(Default)]
pub(super) struct Window {
    enabled: bool,
    reserved_bytes: usize,
    attempted: Vec<EntryToken>,
    waiting: Vec<ProcessingInventory>,
    refresh_ticket: Option<u64>,
    exhausted: Option<(u64, Option<(usize, usize)>)>,
}
impl PlaylistRuntime {
    pub(crate) fn set_processing_inventory_enabled(&mut self, enabled: bool) {
        if self.processing.enabled == enabled {
            return;
        }
        if self.processing.refresh_ticket.is_some()
            && self
                .flight
                .as_ref()
                .is_some_and(|f| Some(f.ticket) == self.processing.refresh_ticket)
        {
            self.cancel_inspection();
        }
        self.processing = Window {
            enabled,
            reserved_bytes: self.processing.reserved_bytes,
            ..Default::default()
        };
    }
    pub(crate) fn reserve_processing_inventory_budget(&mut self, held: &ProcessingInventory) {
        self.processing.reserved_bytes = held.charge();
    }
    pub(crate) fn release_processing_inventory_budget(&mut self) {
        self.processing.reserved_bytes = 0;
    }
    fn window_tokens(&self) -> Vec<EntryToken> {
        let (start, count) = self.basic_window();
        self.playlist
            .entries()
            .iter()
            .skip(start)
            .take(count.min(16))
            .filter_map(|row| self.playlist.token(row.id()))
            .collect()
    }
    fn prune_processing_window(&mut self) {
        let tokens = self.window_tokens();
        self.processing.attempted.retain(|t| tokens.contains(t));
        self.processing
            .waiting
            .retain(|v| tokens.contains(&v.occurrence));
    }
    pub(crate) fn processing_subject_current(
        &self,
        token: &EntryToken,
        source: &SourceIdentity,
    ) -> bool {
        self.processing.enabled
            && !self.closed.load(Ordering::Acquire)
            && self.basic_window_contains(token)
            && self.binding.as_ref().is_none_or(|b| b.token != *token)
            && self.playlist.details(token.id()).is_some_and(|e| {
                e.readiness() == &Readiness::Ready
                    && e.metadata().and_then(|m| m.source.as_ref()) == Some(source)
            })
    }
    pub(crate) fn return_processing_inventory_after_input(
        &mut self,
        occurrence: EntryToken,
        source: SourceIdentity,
        tracks: Vec<TrackDescriptor>,
    ) {
        if !self.processing_subject_current(&occurrence, &source) {
            return;
        }
        self.prune_processing_window();
        if self
            .processing
            .waiting
            .iter()
            .any(|v| v.occurrence == occurrence)
        {
            return;
        }
        let candidate = ProcessingInventory {
            occurrence,
            source,
            tracks,
        };
        let available = MAX_BYTES
            .saturating_sub(self.processing.reserved_bytes)
            .saturating_sub(
                self.processing
                    .waiting
                    .iter()
                    .map(ProcessingInventory::charge)
                    .sum(),
            );
        if candidate.charge() > available {
            return;
        }
        // attempted remains set: reuse exactly this inventory, without reopening
        // discovery, expanding the window, or retrying any failed preparation.
        self.processing.waiting.insert(0, candidate);
    }
    pub(crate) fn take_processing_inventory(&mut self) -> Option<ProcessingInventory> {
        while !self.processing.waiting.is_empty() {
            let next = self.processing.waiting.remove(0);
            if self.processing_subject_current(&next.occurrence, &next.source) {
                return Some(next);
            }
        }
        None
    }
    pub(super) fn processing_refresh_candidate(
        &mut self,
    ) -> Option<(EntryToken, OpenTarget, bool)> {
        if !self.processing.enabled {
            return None;
        }
        let key = (self.playlist.revision(), self.poster_demand);
        if self.processing.exhausted == Some(key) {
            return None;
        }
        self.prune_processing_window();
        let (start, count) = self.basic_window();
        let found = self
            .playlist
            .entries()
            .iter()
            .skip(start)
            .take(count.min(16))
            .find_map(|row| {
                if row.readiness() != &Readiness::Ready
                    || row.metadata()?.audio_tracks.unwrap_or(0) == 0
                {
                    return None;
                }
                let token = self.playlist.token(row.id())?;
                let source = row.metadata()?.source.as_ref()?;
                (self.processing_subject_current(&token, source)
                    && !self.processing.attempted.contains(&token))
                .then(|| (token, row.target().clone(), false))
            });
        if found.is_none() {
            self.processing.exhausted = Some(key)
        }
        found
    }
    pub(super) fn mark_refresh(&mut self, job: &InspectionJob) {
        self.processing.refresh_ticket = Some(job.ticket);
        if !self.processing.attempted.contains(&job.token) {
            self.processing.attempted.push(job.token.clone());
        }
    }
    pub(super) fn accept_processing_info(
        &mut self,
        token: &EntryToken,
        source: &SourceIdentity,
        info: &MediaInfo,
    ) {
        if !self.processing_subject_current(token, source) {
            return;
        }
        self.prune_processing_window();
        if !self.processing.attempted.contains(token) {
            self.processing.attempted.push(token.clone());
        }
        self.processing.waiting.retain(|v| v.occurrence != *token);
        let mut next = ProcessingInventory {
            occurrence: token.clone(),
            source: source.clone(),
            tracks: vec![],
        };
        let budget = MAX_BYTES
            .saturating_sub(self.processing.reserved_bytes)
            .saturating_sub(
                self.processing
                    .waiting
                    .iter()
                    .map(ProcessingInventory::charge)
                    .sum(),
            );
        let mut size = next.charge();
        for track in info.tracks.iter().filter(|t| t.kind == TrackKind::Audio) {
            size += std::mem::size_of::<TrackDescriptor>()
                + track.id.0.len()
                + track.codec.len()
                + track.title.as_ref().map_or(0, String::len)
                + track.language.as_ref().map_or(0, String::len);
            if next.tracks.len() >= player_core::audio_policy::MAX_AUDIO_TRACKS || size > budget {
                return;
            }
            next.tracks.push(track.clone());
        }
        if !next.tracks.is_empty() {
            self.processing.waiting.push(next);
        }
    }
    pub(super) fn finish_processing_refresh(
        &mut self,
        completed: &InspectionResult,
        valid: bool,
    ) -> bool {
        if self.processing.refresh_ticket != Some(completed.job.ticket) {
            return false;
        }
        self.processing.refresh_ticket = None;
        if valid && let Ok(inspected) = &completed.result {
            let v = &inspected.technical.inspection;
            self.accept_processing_info(&completed.job.token, &v.source, &v.info);
        }
        true
    }
}
