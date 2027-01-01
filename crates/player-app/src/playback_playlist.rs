#![forbid(unsafe_code)]
//! Bounded in-memory playlist adapter; native ownership stays in app.
use player_engine::{
    live_contracts::{LivePhase, LiveSnapshot},
    playlist_inspection::{
        DetailedInspection, DetailsMetadata, Inspection, InspectionError, TechnicalInspection,
        VideoTechnical, details::estimated_file_bitrate,
    },
    session::{MediaInfo, SessionId, TrackKind},
};
use player_state::{
    ItemId, OpenTarget,
    playlist::{
        AppendItem, Direction, Entry, EntryToken, Metadata, Playlist, PlaylistError, Readiness,
        SortKey,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::JoinHandle,
};

#[derive(Clone, Debug)]
pub(crate) enum PlaylistCommand {
    Append(Vec<AppendItem>),
    Remove(ItemId),
    Clear,
    Move {
        id: ItemId,
        index: usize,
    },
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    Reorder(Vec<ItemId>),
    Sort(SortKey, Direction),
    Select(EntryToken),
    Next,
    Previous,
    Retry(ItemId),
    ReplaceSource {
        id: ItemId,
        path: PathBuf,
        name: Option<String>,
    },
    Details(ItemId),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlaylistEffect {
    None,
    Open {
        token: EntryToken,
        target: OpenTarget,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlaylistRuntimeError {
    Playlist(PlaylistError),
    Inspection(InspectionError),
    WorkerClosed,
    WorkerBusy,
    CounterExhausted,
}
impl std::fmt::Display for PlaylistRuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Playlist(e) => e.fmt(f),
            Self::Inspection(e) => e.fmt(f),
            Self::WorkerClosed => f.write_str("playlist worker is closed"),
            Self::WorkerBusy => f.write_str("playlist worker is busy"),
            Self::CounterExhausted => f.write_str("playlist request counter exhausted"),
        }
    }
}
impl std::error::Error for PlaylistRuntimeError {}
impl From<PlaylistError> for PlaylistRuntimeError {
    fn from(value: PlaylistError) -> Self {
        Self::Playlist(value)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DetailsStatus {
    Pending,
    Inspecting,
    Ready,
    Failed(String),
    Unavailable,
}
#[derive(Clone, Debug)]
pub(crate) struct TechnicalDetails {
    pub(crate) info: MediaInfo,
    pub(crate) video: Vec<VideoTechnical>,
    pub(crate) metadata: Option<DetailsMetadata>,
    pub(crate) inspected: bool,
    pub(crate) container: Option<String>,
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    pub(crate) dimensions: Option<(u32, u32)>,
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    pub(crate) bitrate: Option<u64>,
    pub(crate) processing: Option<String>,
}
impl TechnicalDetails {
    fn set_metadata(&mut self, metadata: Option<DetailsMetadata>) {
        self.container = metadata
            .as_ref()
            .and_then(|m| m.container.as_ref())
            .map(|c| c.media_type.clone());
        self.metadata = metadata;
    }
}
#[derive(Clone, Debug)]
pub(crate) struct PlaylistDetails {
    pub(crate) token: EntryToken,
    pub(crate) target: OpenTarget,
    pub(crate) status: DetailsStatus,
    pub(crate) metadata: Option<Metadata>,
    pub(crate) technical: Option<TechnicalDetails>,
}

/// Accepted metadata for one exact playlist occurrence generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlaylistPosterDescriptor {
    pub(crate) token: EntryToken,
    pub(crate) source: player_state::SourceIdentity,
    pub(crate) duration_ns: u64,
    pub(crate) video_ordinal: u32,
}
type BasicInspector =
    dyn Fn(&Path, Arc<AtomicBool>) -> Result<Inspection, InspectionError> + Send + Sync + 'static;

type DetailedInspector = dyn Fn(&Path, Arc<AtomicBool>) -> Result<DetailedInspection, InspectionError>
    + Send
    + Sync
    + 'static;
const INSPECTION_WINDOW: usize = 16;

#[derive(Clone)]
struct InspectionJob {
    ticket: u64,
    token: EntryToken,
    target: OpenTarget,
    technical: bool,
    cancelled: Arc<AtomicBool>,
}
struct InspectionResult {
    job: InspectionJob,
    result: Result<DetailedInspection, InspectionError>,
}
#[derive(Clone)]
struct NativeBinding {
    session: SessionId,
    token: EntryToken,
    target: OpenTarget,
    revision: Option<u64>,
    // Bounded portable data only. Cloning the binding never recopies track text.
    accepted_info: Option<Arc<Inspection>>,
    ended: bool,
}
#[derive(Clone)]
struct EosCandidate {
    session: SessionId,
    token: EntryToken,
    target: OpenTarget,
}
pub(crate) struct PlaylistRuntime {
    playlist: Playlist,
    details: Option<PlaylistDetails>,
    binding: Option<NativeBinding>,
    eos: Option<EosCandidate>,
    ticket: u64,
    flight: Option<InspectionJob>,
    sender: Option<SyncSender<InspectionJob>>,
    result: Arc<Mutex<Option<InspectionResult>>>,
    closed: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    failure: Option<String>,
    processing: processing_inventory::Window,
    poster_metadata: Vec<PlaylistPosterDescriptor>,
    poster_demand: Option<(usize, usize)>,
}
impl PlaylistRuntime {
    pub(crate) fn new() -> std::io::Result<Self> {
        Self::with_detailed_inspectors(
            Arc::new(player_engine::playlist_inspection::inspect),
            Arc::new(player_engine::playlist_inspection::inspect_details),
        )
    }

    fn with_detailed_inspectors(
        basic: Arc<BasicInspector>,
        technical: Arc<DetailedInspector>,
    ) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<InspectionJob>(1);
        let result: Arc<Mutex<Option<InspectionResult>>> = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let worker_result = result.clone();
        let worker_closed = closed.clone();
        let worker = std::thread::Builder::new()
            .name("tibro-playlist-inspection".into())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    if worker_closed.load(Ordering::Acquire) {
                        break;
                    }
                    let inspected = if job.cancelled.load(Ordering::Acquire) {
                        Err(InspectionError::Cancelled)
                    } else {
                        let inspected = if job.technical {
                            technical(job.target.path(), job.cancelled.clone())
                        } else {
                            basic(job.target.path(), job.cancelled.clone()).map(|inspection| {
                                DetailedInspection {
                                    technical: TechnicalInspection {
                                        inspection,
                                        video: vec![],
                                    },
                                    details: None,
                                }
                            })
                        };
                        inspected.and_then(|value| {
                            value.validate()?;
                            Ok(value)
                        })
                    };
                    // Cancellation wins even when the inspector finished just
                    // before it was requested. An unchanged row stays Pending.
                    let inspected = if job.cancelled.load(Ordering::Acquire) {
                        Err(InspectionError::Cancelled)
                    } else {
                        inspected
                    };
                    if worker_closed.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut slot) = worker_result.lock() else {
                        break;
                    };
                    if worker_closed.load(Ordering::Acquire) || slot.is_some() {
                        break;
                    }
                    *slot = Some(InspectionResult {
                        job,
                        result: inspected,
                    });
                }
            })?;
        Ok(Self {
            playlist: Playlist::default(),
            details: None,
            binding: None,
            eos: None,
            ticket: 0,
            flight: None,
            sender: Some(sender),
            result,
            closed,
            worker,
            failure: None,
            processing: Default::default(),
            poster_metadata: Vec::new(),
            poster_demand: None,
        })
    }
    pub(crate) fn playlist(&self) -> &Playlist {
        &self.playlist
    }
    pub(crate) fn details(&self) -> Option<&PlaylistDetails> {
        self.details.as_ref()
    }
    pub(crate) fn poster_window(
        &self,
        start: usize,
        count: usize,
    ) -> Vec<PlaylistPosterDescriptor> {
        if self.closed.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.playlist
            .entries()
            .iter()
            .skip(start)
            .take(count.min(16))
            .filter_map(|entry| {
                if entry.readiness() != &Readiness::Ready {
                    return None;
                }
                let token = self.playlist.token(entry.id())?;
                let metadata = entry.metadata()?;
                self.poster_metadata
                    .iter()
                    .find(|poster| {
                        poster.token == token
                            && metadata.source.as_ref() == Some(&poster.source)
                            && metadata.duration_ns == Some(poster.duration_ns)
                    })
                    .cloned()
            })
            .collect()
    }
    pub(crate) fn current_poster_token(&self) -> Option<EntryToken> {
        self.binding.as_ref().map(|binding| binding.token.clone())
    }
    pub(crate) fn request_poster_window(
        &mut self,
        start: usize,
        count: usize,
    ) -> Result<(), PlaylistRuntimeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(PlaylistRuntimeError::WorkerClosed);
        }
        if count > INSPECTION_WINDOW
            || start > self.playlist.entries().len()
            || start.checked_add(count).is_none()
        {
            return Err(PlaylistError::InvalidIndex.into());
        }
        self.poster_demand = (count > 0).then_some((start, count));
        if self
            .flight
            .as_ref()
            .is_some_and(|flight| !flight.technical && !self.basic_window_contains(&flight.token))
        {
            self.cancel_inspection();
        }
        Ok(())
    }
    pub(crate) fn manifest(
        &self,
        selected: Option<ItemId>,
    ) -> Result<player_state::PlaylistManifest, PlaylistRuntimeError> {
        self.playlist.manifest(selected).map_err(Into::into)
    }
    pub(crate) fn restore_manifest(
        &mut self,
        manifest: &player_state::PlaylistManifest,
    ) -> Result<(), PlaylistRuntimeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(PlaylistRuntimeError::WorkerClosed);
        }
        self.playlist.replace_manifest(manifest)?;
        self.cancel_inspection();
        self.details = None;
        self.binding = None;
        self.eos = None;
        self.poster_metadata.clear();
        self.poster_demand = None;
        Ok(())
    }
    pub(crate) fn command(
        &mut self,
        command: PlaylistCommand,
    ) -> Result<PlaylistEffect, PlaylistRuntimeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(PlaylistRuntimeError::WorkerClosed);
        }
        match command {
            PlaylistCommand::Append(items) => self.playlist.append(&items)?,
            PlaylistCommand::Remove(id) => {
                self.playlist.remove(&id)?;
            }
            PlaylistCommand::Clear => self.playlist.clear()?,
            PlaylistCommand::Move { id, index } => self.playlist.move_to(&id, index)?,
            PlaylistCommand::Reorder(order) => self.playlist.reorder(&order)?,
            PlaylistCommand::Sort(key, direction) => self.playlist.sort(key, direction)?,
            PlaylistCommand::Select(token) => return self.select(token),
            PlaylistCommand::Next => {
                let token = self
                    .playlist
                    .next()
                    .and_then(|entry| self.playlist.token(entry.id()));
                return token.map_or(Ok(PlaylistEffect::None), |token| self.select(token));
            }
            PlaylistCommand::Previous => {
                let token = self
                    .playlist
                    .previous()
                    .and_then(|entry| self.playlist.token(entry.id()));
                return token.map_or(Ok(PlaylistEffect::None), |token| self.select(token));
            }
            PlaylistCommand::Retry(id) => self.playlist.retry(&id)?,
            PlaylistCommand::ReplaceSource { id, path, name } => {
                self.playlist.replace_source(&id, path, name)?
            }
            PlaylistCommand::Details(id) => {
                let details = self.make_details(&id)?;
                if self
                    .details
                    .as_ref()
                    .is_none_or(|old| old.token != details.token || old.target != details.target)
                {
                    self.details = Some(details);
                    if self
                        .flight
                        .as_ref()
                        .is_some_and(|flight| flight.token.id() != &id)
                    {
                        self.cancel_inspection();
                    }
                }
            }
        }
        self.reconcile_details();
        self.prune_poster_metadata();
        if self
            .flight
            .as_ref()
            .is_some_and(|flight| !self.row_matches(&flight.token, &flight.target))
        {
            self.cancel_inspection();
        }
        Ok(PlaylistEffect::None)
    }
    pub(crate) fn bind_open(&mut self, session: SessionId, token: EntryToken, target: OpenTarget) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        self.cancel_inspection();
        self.eos = None;
        let current_matches = self
            .playlist
            .current()
            .is_some_and(|current| current.target() == &target);
        let same_detached_binding = self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.token == token && binding.target == target);
        if !current_matches || (!self.row_matches(&token, &target) && !same_detached_binding) {
            self.binding = None;
            self.record_failure(PlaylistRuntimeError::Playlist(
                PlaylistError::StaleGeneration,
            ));
            return;
        }
        // A removed current can be rebound for Reload, but never reattached.
        self.binding = Some(NativeBinding {
            session,
            token,
            target,
            revision: None,
            accepted_info: None,
            ended: false,
        });
    }
    pub(crate) fn detach_open(&mut self) {
        self.binding = None;
        self.eos = None;
        self.cancel_inspection();
        if let Err(error) = self.playlist.clear_current() {
            self.record_failure(error.into());
        }
    }
    pub(crate) fn observe(&mut self, snapshot: &LiveSnapshot) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let Some(binding) = self.binding.as_mut() else {
            return;
        };
        if binding.session != snapshot.session
            || binding
                .revision
                .is_some_and(|revision| snapshot.revision <= revision)
        {
            return;
        }
        binding.revision = Some(snapshot.revision);
        if snapshot.phase != LivePhase::Ready {
            binding.accepted_info = None;
        }
        let binding = binding.clone();
        if !self.bound_current_matches(&binding) {
            self.eos = None;
            return;
        }
        if snapshot.phase == LivePhase::Failed {
            self.eos = None;
            // Native failure is authoritative for the selected occurrence.
            // Cancel its older optional inspection, including a completed
            // unread result, before publishing Failed. Both copies share this
            // cancellation flag, so poll cannot revive the same generation.
            if self.flight.as_ref().is_some_and(|flight| {
                flight.token == binding.token && flight.target == binding.target
            }) {
                self.cancel_inspection();
            }
            let message = bounded_failure(
                snapshot
                    .last_error
                    .as_deref()
                    .unwrap_or("native source opening failed"),
            );
            if let Err(error) = self.playlist.mark_failed(&binding.token, &message) {
                self.record_failure(error.into());
            }
            if let Some(details) = self
                .details
                .as_mut()
                .filter(|details| details.token == binding.token)
            {
                details.status = DetailsStatus::Failed(message);
                details.technical = None;
            }
            return;
        }
        if snapshot.phase != LivePhase::Ready {
            self.eos = None;
            return;
        }
        if let (Some(source), Some(info)) = (&snapshot.source_identity, &snapshot.media_info) {
            // Validate before cloning any native-provided strings/inventory.
            let valid = bounded_native_info(source, info);
            if let Err(error) = valid {
                self.cancel_inspection();
                if let Some(current) = self.binding.as_mut() {
                    current.accepted_info = None;
                }
                self.eos = None;
                self.fail_requested_details(&binding.token, &binding.target, &error.to_string());
                self.record_failure(PlaylistRuntimeError::Inspection(error));
                return;
            }
            let metadata = metadata(source, info);
            let needs_refresh = self
                .playlist
                .details(binding.token.id())
                .is_some_and(|entry| {
                    entry.readiness() != &Readiness::Ready || entry.metadata() != Some(&metadata)
                })
                || self
                    .playlist
                    .current()
                    .is_some_and(|current| current.source() != Some(source));
            if needs_refresh {
                // Atomic current refresh. Source mismatch never silently retries
                // the generation or changes a detached/obsolete current.
                let mut candidate = self.playlist.clone();
                let accepted = candidate
                    .mark_ready(&binding.token, metadata.clone())
                    .and_then(|()| candidate.activate(binding.token.id()));
                if let Err(error) = accepted {
                    self.cancel_inspection();
                    if let Some(current) = self.binding.as_mut() {
                        current.accepted_info = None;
                    }
                    self.eos = None;
                    self.fail_requested_details(
                        &binding.token,
                        &binding.target,
                        &error.to_string(),
                    );
                    self.record_failure(error.into());
                    return;
                }
                self.playlist = candidate;
            }
            if binding.accepted_info.as_ref().is_none_or(|previous| {
                previous.source != *source || !same_media_info(&previous.info, info)
            }) {
                self.retain_poster_metadata(&binding.token, source, info);
                if binding.accepted_info.is_some()
                    && self.flight.as_ref().is_some_and(|flight| {
                        flight.token == binding.token && flight.target == binding.target
                    })
                {
                    self.cancel_inspection();
                }
                if let Some(current) = self.binding.as_mut() {
                    current.accepted_info = Some(Arc::new(Inspection {
                        source: source.clone(),
                        info: info.clone(),
                    }));
                }
            }
            if let Some(details) = self.details.as_mut().filter(|details| {
                details.token == binding.token && details.target == binding.target
            }) {
                if details
                    .technical
                    .as_ref()
                    .is_none_or(|technical| !same_media_info(&technical.info, info))
                    || needs_refresh
                {
                    let same_source = details
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.source.as_ref())
                        == Some(source);
                    details.technical = Some(refresh_technical(
                        details.technical.take(),
                        same_source,
                        source,
                        info,
                    ));
                }
                details.metadata = Some(metadata);
                // A completed optional mismatch is terminal for this inventory.
                // Ordinary Ready ticks must not rearm another full discovery.
                if details.status != DetailsStatus::Unavailable
                    || details
                        .technical
                        .as_ref()
                        .is_none_or(|technical| !technical.inspected)
                {
                    details.status = DetailsStatus::Ready;
                }
            }
        }
        let Some(active) = self.binding.as_mut() else {
            return;
        };
        if !snapshot.ended {
            active.ended = false;
            self.eos = None;
        } else if !active.ended {
            active.ended = true;
            self.eos = Some(EosCandidate {
                session: binding.session,
                token: binding.token,
                target: binding.target,
            });
        }
    }
    pub(crate) fn poll(&mut self) {
        // Never wait on a worker mutex from the UI/event owner.
        let completed = match self.result.try_lock() {
            Ok(mut slot) => slot.take(),
            Err(std::sync::TryLockError::WouldBlock) => return,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                self.failure = Some(PlaylistRuntimeError::WorkerClosed.to_string());
                None
            }
        };
        if self.closed.load(Ordering::Acquire) {
            if self.worker.is_finished() {
                self.flight = None;
            }
            return;
        }
        if let Some(completed) = completed {
            let matches = self.flight.as_ref().is_some_and(|flight| {
                flight.ticket == completed.job.ticket
                    && flight.token == completed.job.token
                    && flight.target == completed.job.target
            });
            if matches {
                self.flight = None;
                let valid = !completed.job.cancelled.load(Ordering::Acquire)
                    && self.row_matches(&completed.job.token, &completed.job.target);
                if self.finish_processing_refresh(&completed, valid) {
                    return;
                }
                if valid {
                    let mut incompatible_native = false;
                    let outcome = completed.result.and_then(|mut detailed| {
                        let value = &mut detailed.technical;
                        if let Some(native) = self
                            .binding
                            .as_ref()
                            .filter(|binding| {
                                binding.token == completed.job.token
                                    && binding.target == completed.job.target
                                    && self.bound_current_matches(binding)
                            })
                            .and_then(|binding| binding.accepted_info.as_deref())
                        {
                            if value.inspection.source != native.source
                                || !same_video_inventory(&value.inspection.info, &native.info)
                            {
                                incompatible_native = true;
                                return Err(InspectionError::Cancelled);
                            }
                            // The native owner remains basic-metadata authority;
                            // enrichment supplies only its still-matching video values.
                            let duration_changed =
                                value.inspection.info.duration != native.info.duration;
                            value.inspection = native.clone();
                            if detailed.validate().is_err() {
                                // The video inventory still matches, but another stream
                                // changed before the requested metadata could publish.
                                detailed.details = None;
                            } else if duration_changed && let Some(fields) = &mut detailed.details {
                                fields.estimated_file_bitrate_bps = estimated_file_bitrate(
                                    native.source.byte_len,
                                    native.info.duration,
                                );
                            }
                        }
                        Ok(detailed)
                    });
                    match outcome {
                        Ok(detailed) => {
                            let value = detailed.technical;
                            let metadata =
                                metadata(&value.inspection.source, &value.inspection.info);
                            match self
                                .playlist
                                .mark_ready(&completed.job.token, metadata.clone())
                            {
                                Ok(()) => {
                                    self.accept_processing_info(
                                        &completed.job.token,
                                        &value.inspection.source,
                                        &value.inspection.info,
                                    );
                                    self.retain_poster_metadata(
                                        &completed.job.token,
                                        &value.inspection.source,
                                        &value.inspection.info,
                                    );
                                    if let Some(details) = self.details.as_mut().filter(|details| {
                                        details.token == completed.job.token
                                            && details.target == completed.job.target
                                    }) {
                                        details.metadata = Some(metadata);
                                        let mut technical = technical(value.inspection.info);
                                        // A basic job may have been admitted before
                                        // Details was requested. It cannot satisfy
                                        // that later optional enrichment request.
                                        technical.video = if completed.job.technical {
                                            value.video
                                        } else {
                                            vec![]
                                        };
                                        if completed.job.technical {
                                            technical.set_metadata(detailed.details);
                                        }
                                        technical.inspected = completed.job.technical;
                                        details.technical = Some(technical);
                                        details.status = DetailsStatus::Ready;
                                    }
                                }
                                Err(error) => {
                                    self.fail_requested_details(
                                        &completed.job.token,
                                        &completed.job.target,
                                        &error.to_string(),
                                    );
                                    self.record_failure(error.into());
                                }
                            }
                        }
                        Err(InspectionError::Cancelled)
                            if incompatible_native && completed.job.technical =>
                        {
                            if let Some(native) = self
                                .binding
                                .as_ref()
                                .and_then(|binding| binding.accepted_info.clone())
                                && let Some(details) = self.details.as_mut().filter(|details| {
                                    details.token == completed.job.token
                                        && details.target == completed.job.target
                                })
                            {
                                let mut basic = technical(native.info.clone());
                                basic.inspected = true;
                                details.metadata = Some(metadata(&native.source, &native.info));
                                details.technical = Some(basic);
                                details.status = DetailsStatus::Unavailable;
                            }
                            self.failure = Some("A technical-details inspection disagreed with native tracks; basic playback information was retained".into());
                        }
                        Err(InspectionError::Cancelled) => self.reset_inspecting_details(),
                        Err(error) => {
                            let message = error.to_string();
                            let native = self
                                .binding
                                .as_ref()
                                .filter(|binding| {
                                    completed.job.technical
                                        && binding.token == completed.job.token
                                        && binding.target == completed.job.target
                                        && self.bound_current_matches(binding)
                                })
                                .and_then(|binding| binding.accepted_info.clone());
                            if let Some(native) = native {
                                // Optional enrichment failed, not the accepted
                                // native owner. Settle this latest request for
                                // the unchanged source/video inventory rather
                                // than rearming it on every ordinary Ready tick.
                                if let Some(details) = self.details.as_mut().filter(|details| {
                                    details.token == completed.job.token
                                        && details.target == completed.job.target
                                }) {
                                    let mut basic = technical(native.info.clone());
                                    basic.inspected = true;
                                    details.metadata = Some(metadata(&native.source, &native.info));
                                    details.technical = Some(basic);
                                    details.status = DetailsStatus::Unavailable;
                                }
                                self.failure = Some(format!(
                                    "A technical-details inspection failed: {error}; basic playback information was retained"
                                ));
                            } else {
                                if let Err(portable) =
                                    self.playlist.mark_failed(&completed.job.token, &message)
                                {
                                    self.record_failure(portable.into());
                                }
                                if let Some(details) = self.details.as_mut().filter(|details| {
                                    details.token == completed.job.token
                                        && details.target == completed.job.target
                                }) {
                                    details.status = DetailsStatus::Failed(message);
                                    details.technical = None;
                                }
                                self.record_failure(PlaylistRuntimeError::Inspection(error));
                            }
                        }
                    }
                } else {
                    self.reset_inspecting_details();
                }
            }
        }
        if self.worker.is_finished() {
            self.cancel_inspection();
            self.flight = None;
            self.sender = None;
            self.record_failure(PlaylistRuntimeError::WorkerClosed);
        }
    }
    pub(crate) fn admit_inspection(&mut self, allowed: bool) {
        if !allowed {
            self.cancel_inspection();
            return;
        }
        if self.closed.load(Ordering::Acquire) || self.flight.is_some() || self.worker.is_finished()
        {
            return;
        }
        let requested = self
            .details
            .as_ref()
            .filter(|details| {
                details
                    .technical
                    .as_ref()
                    .is_none_or(|technical| !technical.inspected)
                    && matches!(
                        details.status,
                        DetailsStatus::Pending | DetailsStatus::Ready
                    )
                    && self.row_matches(&details.token, &details.target)
            })
            .map(|details| (details.token.clone(), details.target.clone(), true));
        let eligible = requested
            .or_else(|| {
                let entries = self.playlist.entries();
                let (start, count) = self.basic_window();
                entries
                    .iter()
                    .skip(start)
                    .take(count)
                    .find(|entry| entry.readiness() == &Readiness::Pending)
                    .and_then(|entry| {
                        self.playlist
                            .token(entry.id())
                            .map(|token| (token, entry.target().clone(), false))
                    })
            })
            .or_else(|| {
                // Normal browsing remains inside its current 16-row window. A
                // deferred EOF may need one later Pending row after that window
                // has only known failures. Keep the same one-flight owner and
                // caller admission barrier; explicit Details still wins above.
                let candidate = self.eos.as_ref()?;
                let index = self.pending_eos_index(candidate)?;
                let entry = &self.playlist.entries()[index];
                self.playlist
                    .token(entry.id())
                    .map(|token| (token, entry.target().clone(), false))
            });
        let processing_refresh = eligible.is_none();
        let eligible = eligible.or_else(|| self.processing_refresh_candidate());
        let Some((token, target, technical)) = eligible else {
            return;
        };
        let Some(ticket) = self.ticket.checked_add(1) else {
            self.record_failure(PlaylistRuntimeError::CounterExhausted);
            return;
        };
        let job = InspectionJob {
            ticket,
            token,
            target,
            technical,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let Some(sender) = self.sender.as_ref() else {
            self.record_failure(PlaylistRuntimeError::WorkerClosed);
            return;
        };
        match sender.try_send(job.clone()) {
            Ok(()) => {
                self.ticket = ticket;
                if processing_refresh {
                    self.mark_refresh(&job);
                } else if let Some(details) = self
                    .details
                    .as_mut()
                    .filter(|details| details.token == job.token && details.target == job.target)
                {
                    details.status = DetailsStatus::Inspecting;
                }
                self.flight = Some(job);
            }
            Err(TrySendError::Full(_)) => self.record_failure(PlaylistRuntimeError::WorkerBusy),
            Err(TrySendError::Disconnected(_)) => {
                self.record_failure(PlaylistRuntimeError::WorkerClosed)
            }
        }
    }
    pub(crate) fn take_eos_next(
        &mut self,
        autoplay_next: bool,
        around: bool,
    ) -> Result<PlaylistEffect, PlaylistRuntimeError> {
        let Some(candidate) = self.eos.take() else {
            return Ok(PlaylistEffect::None);
        };
        if !autoplay_next || self.closed.load(Ordering::Acquire) {
            return Ok(PlaylistEffect::None);
        }
        if !self.eos_matches_current(&candidate) {
            return Ok(PlaylistEffect::None);
        }
        let next = self
            .playlist
            .next()
            .and_then(|entry| self.playlist.token(entry.id()));
        if let Some(token) = next {
            return self.select(token);
        }
        // Inspection is deliberately stopped while Playing. Do not lose its
        // sole EOF edge before the now-ended owner permits that work to finish.
        // No future Pending row (or no usable inspector) is a terminal result.
        if self.pending_eos_index(&candidate).is_some() {
            self.eos = Some(candidate);
        } else if around
            && let Some(first) = (self.playlist.entries().iter())
                .take_while(|entry| entry.id() != candidate.token.id())
                .find(|entry| !matches!(entry.readiness(), Readiness::Failed(_)))
                .and_then(|entry| self.playlist.token(entry.id()))
        {
            return self.select(first);
        }
        Ok(PlaylistEffect::None)
    }
    /// Where a repeated list goes on after a film without an end of its own in the list: it was
    /// taken off, it cannot be opened, or it was opened by itself.
    pub(crate) fn goes_on_with(&self, open: Option<&Path>, around: bool) -> Option<EntryToken> {
        let list = &self.playlist;
        let failed = |entry: &Entry| matches!(entry.readiness(), Readiness::Failed(_));
        let mut entries = list.entries().iter();
        let row = match list.current() {
            Some(_) if !list.current_is_attached() => None,
            Some(current) => Some(
                list.details(current.target().item()?)
                    .filter(|row| failed(row))?,
            ),
            None => Some(entries.find(|entry| Some(entry.target().path()) == open)?),
        };
        let first = || {
            let mut readable = list.entries().iter().filter(|entry| !failed(entry));
            list.token(readable.next()?.id())
        };
        let next = row
            .and_then(|_| list.step(true, open))
            .or_else(|| around.then(first).flatten())?;
        (row.map(Entry::id) != Some(next.id())).then_some(next)
    }
    /// The film has ended, and whether one follows is not known yet.
    pub(crate) fn waits_for_next(&self) -> bool {
        self.eos.is_some()
    }
    pub(crate) fn close(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.cancel_inspection();
        self.sender = None;
        self.eos = None;
        self.binding = None;
        if let Some(details) = self.details.as_mut().filter(|details| {
            matches!(
                details.status,
                DetailsStatus::Pending | DetailsStatus::Inspecting
            )
        }) {
            details.status = DetailsStatus::Unavailable;
        }
        // No joins, and no dropped-handle substitute for actual exit.
    }
    pub(crate) fn is_exited(&self) -> bool {
        self.worker.is_finished()
    }
    pub(crate) fn inspection_busy(&self) -> bool {
        self.flight.is_some() && !(self.closed.load(Ordering::Acquire) && self.worker.is_finished())
    }

    pub(crate) fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }

    fn select(&mut self, token: EntryToken) -> Result<PlaylistEffect, PlaylistRuntimeError> {
        if self.playlist.token(token.id()).as_ref() != Some(&token) {
            return Err(PlaylistError::StaleGeneration.into());
        }
        let target = self
            .playlist
            .details(token.id())
            .ok_or(PlaylistError::MissingItem)?
            .target()
            .clone();
        // A file that came back may be another one: what is known of the old one goes.
        let failed = (self.playlist.details(token.id()))
            .is_some_and(|row| matches!(row.readiness(), Readiness::Failed(_)));
        let token = if failed {
            self.playlist.retry(token.id())?;
            (self.playlist.token(token.id())).ok_or(PlaylistError::MissingItem)?
        } else {
            token
        };
        self.playlist.activate(token.id())?;
        self.cancel_inspection();
        self.eos = None;
        self.binding = None;
        Ok(PlaylistEffect::Open { token, target })
    }
    fn row_matches(&self, token: &EntryToken, target: &OpenTarget) -> bool {
        self.playlist.token(token.id()).as_ref() == Some(token)
            && self
                .playlist
                .details(token.id())
                .is_some_and(|entry| entry.target() == target)
    }
    fn bound_current_matches(&self, binding: &NativeBinding) -> bool {
        self.row_matches(&binding.token, &binding.target)
            && self.playlist.current_is_attached()
            && self
                .playlist
                .current()
                .is_some_and(|current| current.target() == &binding.target)
    }
    fn eos_matches_current(&self, candidate: &EosCandidate) -> bool {
        self.binding.as_ref().is_some_and(|binding| {
            binding.session == candidate.session
                && binding.token == candidate.token
                && binding.target == candidate.target
                && binding.ended
                && self.bound_current_matches(binding)
        })
    }
    fn pending_eos_index(&self, candidate: &EosCandidate) -> Option<usize> {
        if self.closed.load(Ordering::Acquire)
            || self.worker.is_finished()
            || self.sender.is_none()
            || (self.ticket == u64::MAX && self.flight.is_none())
            || !self.eos_matches_current(candidate)
        {
            return None;
        }
        let entries = self.playlist.entries();
        let current = entries
            .iter()
            .position(|entry| entry.id() == candidate.token.id())?;
        entries
            .iter()
            .enumerate()
            .skip(current + 1)
            .find(|(_, entry)| entry.readiness() == &Readiness::Pending)
            .map(|(index, _)| index)
    }
    fn make_details(&self, id: &ItemId) -> Result<PlaylistDetails, PlaylistRuntimeError> {
        let entry = self
            .playlist
            .details(id)
            .ok_or(PlaylistError::MissingItem)?;
        Ok(PlaylistDetails {
            token: self.playlist.token(id).ok_or(PlaylistError::MissingItem)?,
            target: entry.target().clone(),
            status: match entry.readiness() {
                Readiness::Failed(message) => DetailsStatus::Failed(message.clone()),
                _ => DetailsStatus::Pending,
            },
            metadata: entry.metadata().cloned(),
            technical: None,
        })
    }
    fn reconcile_details(&mut self) {
        let Some(old) = self.details.as_ref() else {
            return;
        };
        if !self.row_matches(&old.token, &old.target) {
            let id = old.token.id().clone();
            self.details = self.make_details(&id).ok();
        }
    }
    fn cancel_inspection(&mut self) {
        if let Some(flight) = &self.flight {
            flight.cancelled.store(true, Ordering::Release);
        }
        self.reset_inspecting_details();
    }
    fn reset_inspecting_details(&mut self) {
        if let Some(details) = self
            .details
            .as_mut()
            .filter(|details| details.status == DetailsStatus::Inspecting)
        {
            details.status = DetailsStatus::Pending;
        }
    }
    fn record_failure(&mut self, error: PlaylistRuntimeError) {
        self.failure = Some(error.to_string());
    }
    fn prune_poster_metadata(&mut self) {
        let playlist = &self.playlist;
        self.poster_metadata.retain(|poster| {
            playlist.token(poster.token.id()).as_ref() == Some(&poster.token)
                && playlist.details(poster.token.id()).is_some_and(|entry| {
                    entry.readiness() == &Readiness::Ready
                        && entry.metadata().is_some_and(|metadata| {
                            metadata.source.as_ref() == Some(&poster.source)
                                && metadata.duration_ns == Some(poster.duration_ns)
                        })
                })
        });
    }
    fn basic_window(&self) -> (usize, usize) {
        self.poster_demand.unwrap_or_else(|| {
            let start = self
                .playlist
                .current()
                .filter(|_| self.playlist.current_is_attached())
                .and_then(|current| {
                    self.playlist
                        .entries()
                        .iter()
                        .position(|entry| entry.id() == current.id())
                })
                .unwrap_or(0);
            (start, INSPECTION_WINDOW)
        })
    }
    fn basic_window_contains(&self, token: &EntryToken) -> bool {
        let (start, count) = self.basic_window();
        self.playlist
            .entries()
            .iter()
            .skip(start)
            .take(count)
            .any(|entry| self.playlist.token(entry.id()).as_ref() == Some(token))
    }
    fn retain_poster_metadata(
        &mut self,
        token: &EntryToken,
        source: &player_state::SourceIdentity,
        info: &MediaInfo,
    ) {
        self.prune_poster_metadata();
        self.poster_metadata.retain(|poster| poster.token != *token);
        let Some(duration_ns) = info
            .duration
            .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
            .filter(|duration| *duration > 0 && *duration <= i64::MAX as u64)
        else {
            return;
        };
        // The acquired basic inventory contains all streams. Ordinals count
        // VIDEO streams only, independently of native/source stream indices.
        let Some(video_ordinal) = info
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Video)
            .position(|_| true)
        else {
            return;
        };
        // Ready rows are not rediscovered by ordinary BASIC admission. Retain
        // their portable descriptor authority for revisits, independently of
        // the much smaller Client/window image budgets. Exact stale row/source
        // pruning above and one descriptor per token bound this by live rows.
        if self.poster_metadata.len() >= player_state::playlist::MAX_PLAYLIST_ITEMS {
            return;
        }
        self.poster_metadata.push(PlaylistPosterDescriptor {
            token: token.clone(),
            source: source.clone(),
            duration_ns,
            video_ordinal: video_ordinal as u32,
        });
    }
    fn fail_requested_details(&mut self, token: &EntryToken, target: &OpenTarget, message: &str) {
        if let Some(details) = self
            .details
            .as_mut()
            .filter(|details| &details.token == token && &details.target == target)
        {
            details.status = DetailsStatus::Failed(bounded_failure(message));
            details.technical = None;
        }
    }
}
impl Drop for PlaylistRuntime {
    fn drop(&mut self) {
        self.close();
    }
}

fn metadata(source: &player_state::SourceIdentity, info: &MediaInfo) -> Metadata {
    Metadata {
        source: Some(source.clone()),
        size_bytes: Some(source.byte_len),
        modified_ns: Some(source.modified_ns),
        duration_ns: info.duration.map(|duration| duration.as_nanos() as u64),
        video_tracks: Some(
            info.tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Video)
                .count() as u32,
        ),
        audio_tracks: Some(
            info.tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Audio)
                .count() as u32,
        ),
        subtitle_tracks: Some(
            info.tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Subtitle)
                .count() as u32,
        ),
    }
}
fn technical(info: MediaInfo) -> TechnicalDetails {
    TechnicalDetails {
        info,
        video: vec![],
        metadata: None,
        inspected: false,
        container: None,
        dimensions: None,
        bitrate: None,
        processing: None,
    }
}
fn same_media_info(previous: &MediaInfo, current: &MediaInfo) -> bool {
    previous.duration == current.duration
        && previous.tracks.len() == current.tracks.len()
        && previous
            .tracks
            .iter()
            .zip(&current.tracks)
            .all(|(previous, current)| {
                previous.id == current.id
                    && previous.source_index == current.source_index
                    && previous.kind == current.kind
                    && previous.codec == current.codec
                    && previous.language == current.language
                    && previous.title == current.title
                    && previous.is_default == current.is_default
            })
}
fn refresh_technical(
    previous: Option<TechnicalDetails>,
    same_source: bool,
    source: &player_state::SourceIdentity,
    info: &MediaInfo,
) -> TechnicalDetails {
    if same_source
        && let Some(previous) = previous
        && same_video_inventory(&previous.info, info)
    {
        let candidate = TechnicalInspection {
            inspection: Inspection {
                source: source.clone(),
                info: info.clone(),
            },
            video: previous.video,
        };
        if candidate.validate().is_ok() {
            let mut checked = DetailedInspection {
                technical: candidate,
                details: previous.metadata,
            };
            if checked.validate().is_err() {
                checked.details = None;
            } else if previous.info.duration != info.duration
                && let Some(metadata) = &mut checked.details
            {
                metadata.estimated_file_bitrate_bps =
                    estimated_file_bitrate(source.byte_len, info.duration);
            }
            let mut current = technical(checked.technical.inspection.info);
            current.video = checked.technical.video;
            current.inspected = previous.inspected;
            current.set_metadata(checked.details);
            return current;
        }
    }
    technical(info.clone())
}
fn same_video_inventory(previous: &MediaInfo, current: &MediaInfo) -> bool {
    previous
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video)
        .map(|track| (&track.id, track.source_index))
        .eq(current
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Video)
            .map(|track| (&track.id, track.source_index)))
}
fn bounded_failure(message: &str) -> String {
    let mut end = message.len().min(4096);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let message = message[..end].replace('\0', "");
    if message.is_empty() {
        "native source opening failed".into()
    } else {
        message
    }
}
fn bounded_native_info(
    source: &player_state::SourceIdentity,
    info: &MediaInfo,
) -> Result<(), InspectionError> {
    // The inspection validator owns the shared bound. Reject counts/text before
    // making its bounded temporary owned copy on this accepted native snapshot.
    let text = |value: &str| value.len() <= 4096 && !value.contains('\0');
    if source.canonical_path.is_empty()
        || !text(&source.canonical_path)
        || info.tracks.len() > 128
        || info
            .duration
            .is_some_and(|duration| duration.as_nanos() > u64::MAX as u128)
        || info.tracks.iter().any(|track| {
            track.id.0.is_empty()
                || !text(&track.id.0)
                || !text(&track.codec)
                || track.language.as_deref().is_some_and(|value| !text(value))
                || track.title.as_deref().is_some_and(|value| !text(value))
        })
    {
        return Err(InspectionError::InvalidMetadata);
    }
    Ok(())
}

mod processing_inventory;

impl PlaylistRuntime {
    pub(crate) fn set_processing_details(
        &mut self,
        value: Option<(&EntryToken, &player_state::SourceIdentity, &str)>,
    ) {
        let Some(details) = self.details.as_mut() else {
            return;
        };
        let Some(technical) = details.technical.as_mut() else {
            return;
        };
        let reported = value
            .filter(|(token, source, _)| {
                details.status == DetailsStatus::Ready
                    && *token == &details.token
                    && details
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.source.as_ref())
                        == Some(*source)
            })
            .map(|(_, _, text)| text);
        if technical.processing.as_deref() != reported {
            technical.processing = reported.map(|text| text.chars().take(256).collect());
        }
    }
}
