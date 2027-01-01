use crate::{ArtifactId, CacheKey, Category, Limits};
use player_state::SourceIdentity;
use std::{io, path::PathBuf};
pub const MAX_ENTRIES: usize = 512;
pub const MAX_PRODUCTIONS: usize = 32;
pub const MAX_READ_LEASES: usize = 64;
pub const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_WRITE_BYTES: usize = 64 * 1024;
pub const MAX_UNKNOWN_SCAN: usize = 1024;
pub const METADATA_RESERVATION: u64 = 2 * MAX_INDEX_BYTES as u64 + 8192;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClearScope {
    Media(SourceIdentity),
    /// Any number of films at once.
    Sources(std::sync::Arc<[SourceIdentity]>),
    Category(Category),
    All,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryState {
    Staging,
    Ready,
    Retired,
}
#[derive(Clone, Debug)]
pub struct EntrySnapshot {
    pub id: ArtifactId,
    pub key: CacheKey,
    pub state: EntryState,
    pub length: u64,
    pub charged_bytes: u64,
    pub active_leases: u16,
}
#[derive(Clone, Copy, Debug)]
pub struct CategoryUsage {
    pub category: Category,
    pub entries: u16,
    pub ready: u16,
    pub staging: u16,
    pub retired: u16,
    pub actual_bytes: u64,
    pub charged_bytes: u64,
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub selected_parent: PathBuf,
    pub owned_root: PathBuf,
    pub epoch: u64,
    pub limits: Limits,
    pub entries: Vec<EntrySnapshot>,
    pub categories: [CategoryUsage; 3],
    pub active_productions: u16,
    pub active_read_leases: u16,
    pub payload_actual_bytes: u64,
    pub payload_charged_bytes: u64,
    pub metadata_actual_bytes: u64,
    pub metadata_reserved_bytes: u64,
    pub total_charged_bytes: u64,
    pub unknown_entries_seen: u16,
    pub scan_incomplete: bool,
    pub root_usage_incomplete: bool,
    pub poisoned: bool,
    pub closed: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileFailure {
    pub stage: crate::Stage,
    pub kind: io::ErrorKind,
    pub raw_os_error: Option<i32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredReason {
    ActiveLease,
    Cancelled,
    WorkLimit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalStatus {
    Removed,
    Missing,
    Deferred(DeferredReason),
    Failed(FileFailure),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovalOutcome {
    pub id: ArtifactId,
    pub status: RemovalStatus,
    pub charged_bytes_before: u64,
    pub physically_removed_bytes: u64,
    pub released_charge_bytes: u64,
}
#[derive(Clone, Debug)]
pub struct CleanupReport {
    pub outcomes: Vec<RemovalOutcome>,
    pub cancelled: bool,
    pub remaining_retired_entries: u16,
    pub remaining_payload_charge_bytes: u64,
    pub active_read_leases: u16,
}
#[derive(Clone, Debug)]
pub struct ClearReport {
    pub epoch: u64,
    pub logically_invalidated: bool,
    pub invalidated_ready_entries: u16,
    pub invalidated_productions: u16,
    pub cancelled: bool,
    pub cleanup: CleanupReport,
}
#[derive(Clone, Debug)]
pub struct CloseReport {
    pub cleanup: CleanupReport,
    pub root_lock_retained_by_leases: bool,
}
#[derive(Clone, Debug)]
pub enum PartialReport {
    Cleanup(CleanupReport),
    Clear(ClearReport),
    Close(CloseReport),
}
