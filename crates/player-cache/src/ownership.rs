use crate::{CacheError, CacheOptions, ErrorCode, Limits, METADATA_RESERVATION, Stage, invalid};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

pub(crate) const MARKER: &[u8] = br#"{"owner":"chime-rust-derived-v1","version":1}"#;
const INDEX: &[u8] = br#"{"entries":[],"epoch":1,"next_id":1,"version":1}"#;
pub(crate) const STRUCTURAL_LIMITS: Limits = Limits {
    owned_bytes: 500 * 1024 * 1024 * 1024,
    artifact_bytes: 1024 * 1024 * 1024,
};
pub(crate) fn error(stage: Stage, e: std::io::Error) -> CacheError {
    CacheError {
        code: ErrorCode::Io,
        stage,
        artifact: None,
        io_error: Some(e),
        partial: None,
        published_artifact: None,
    }
}
pub(crate) fn corrupt(stage: Stage) -> CacheError {
    let mut e = invalid(ErrorCode::Corrupt);
    e.stage = stage;
    e
}
pub(crate) fn checked(path: &Path, directory: bool) -> Result<(), CacheError> {
    let metadata = fs::symlink_metadata(path).map_err(|e| error(Stage::Open, e))?;
    checked_metadata(&metadata, directory)
}
pub(crate) fn checked_metadata(metadata: &fs::Metadata, directory: bool) -> Result<(), CacheError> {
    if metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(corrupt(Stage::Open));
    }
    #[cfg(windows)]
    if metadata.file_attributes() & 0x400 != 0 {
        return Err(corrupt(Stage::Open));
    }
    Ok(())
}
pub(crate) fn checked_ancestors(path: &Path) -> Result<(), CacheError> {
    for ancestor in path.ancestors() {
        checked(ancestor, true)?;
    }
    Ok(())
}
pub(crate) fn read_bounded(path: &Path, max: u64, stage: Stage) -> Result<Vec<u8>, CacheError> {
    checked(path, false)?;
    let mut f = File::open(path).map_err(|e| error(stage, e))?;
    if f.metadata().map_err(|e| error(stage, e))?.len() > max {
        return Err(corrupt(stage));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut f)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| error(stage, e))?;
    if bytes.len() as u64 > max {
        return Err(corrupt(stage));
    }
    Ok(bytes)
}
pub(crate) fn create(path: &Path, contents: &[u8], stage: Stage) -> Result<(), CacheError> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| error(stage, e))?;
    f.write_all(contents)
        .and_then(|()| f.sync_all())
        .map_err(|e| error(stage, e))
}
pub(crate) struct RootGuard {
    pub(crate) _lock: File,
}
pub struct Cache {
    pub(crate) guard: Arc<RootGuard>,
    pub(crate) root: PathBuf,
    pub(crate) parent: PathBuf,
    pub(crate) limits: Limits,
    pub(crate) index_limits: Limits,
    pub(crate) index: serde_json::Value,
    pub(crate) poisoned: bool,
    pub(crate) closed: bool,
    pub(crate) cached_close: Option<crate::CloseReport>,
    pub(crate) outstanding: std::collections::HashSet<u64>,
    pub(crate) metadata_actual: u64,
    pub(crate) index_actual: u64,
    pub(crate) unknown: u16,
    pub(crate) scan_incomplete: bool,
    pub(crate) incarnation: u64,
    pub(crate) expiry_latest_wall: Option<std::time::SystemTime>,
    pub(crate) productions: std::collections::HashMap<u64, std::fs::File>,
    pub(crate) leases: std::collections::HashMap<u64, Arc<std::sync::atomic::AtomicUsize>>,
    pub(crate) lease_total: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) _not_send: PhantomData<Rc<()>>,
}
impl Cache {
    pub fn validate_limits(limits: Limits) -> Result<(), CacheError> {
        if !(32 * 1024 * 1024..=STRUCTURAL_LIMITS.owned_bytes).contains(&limits.owned_bytes)
            || !(1..=STRUCTURAL_LIMITS.artifact_bytes).contains(&limits.artifact_bytes)
            || limits.artifact_bytes > limits.owned_bytes - METADATA_RESERVATION
        {
            return Err(invalid(ErrorCode::Invalid));
        }
        Ok(())
    }

    /// Reopen structurally valid indexed data even if its prior charges exceed today's limits.
    pub fn open_with_admission_limits(options: CacheOptions) -> Result<Self, CacheError> {
        Self::open_with_index_limits(options, STRUCTURAL_LIMITS)
    }

    /// Only future reservations use the new budget. This operation performs no filesystem I/O.
    pub fn set_admission_limits(&mut self, limits: Limits) -> Result<(), CacheError> {
        Self::validate_limits(limits)?;
        if self.closed {
            return Err(invalid(ErrorCode::Closed));
        }
        if self.poisoned {
            return Err(invalid(ErrorCode::Corrupt));
        }
        self.index_limits = STRUCTURAL_LIMITS;
        self.limits = limits;
        Ok(())
    }

    pub fn open(options: CacheOptions) -> Result<Self, CacheError> {
        let index_limits = options.limits;
        Self::open_with_index_limits(options, index_limits)
    }

    fn open_with_index_limits(
        options: CacheOptions,
        index_limits: Limits,
    ) -> Result<Self, CacheError> {
        Self::open_with_creation_mode(options, index_limits, false)
    }

    fn open_with_creation_mode(
        options: CacheOptions,
        index_limits: Limits,
        create_only: bool,
    ) -> Result<Self, CacheError> {
        Self::validate_limits(options.limits)?;
        if !options.parent.is_absolute() || options.protected_roots.len() > 32 {
            return Err(invalid(ErrorCode::Invalid));
        }
        checked_ancestors(&options.parent)?;
        let parent = fs::canonicalize(&options.parent).map_err(|e| error(Stage::Open, e))?;
        checked_ancestors(&parent)?;
        let root = parent.join("chime-rust-derived-v1");
        for p in &options.protected_roots {
            if !p.is_absolute() {
                return Err(invalid(ErrorCode::Invalid));
            }
            checked_ancestors(p)?;
            let protected = fs::canonicalize(p).map_err(|e| error(Stage::Open, e))?;
            checked_ancestors(&protected)?;
            if root.starts_with(&protected) || protected.starts_with(&root) {
                return Err(invalid(ErrorCode::Invalid));
            }
        }
        let new = match fs::create_dir(&root) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && create_only => {
                return Err(invalid(ErrorCode::Busy));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(error(Stage::Open, e)),
        };
        checked(&root, true)?;
        if new {
            create(&root.join("owner.json"), MARKER, Stage::Open)?;
            create(&root.join("index.json"), INDEX, Stage::IndexWrite)?;
        } else {
            if read_bounded(&root.join("owner.json"), 4096, Stage::Open)
                .map_err(|_| corrupt(Stage::Open))?
                != MARKER
            {
                return Err(corrupt(Stage::Open));
            }
        }
        let lock_path = root.join("owner.lock");
        match fs::symlink_metadata(&lock_path) {
            Ok(metadata) => {
                checked(&lock_path, false)?;
                if metadata.len() > 4096 {
                    return Err(corrupt(Stage::Lock));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(error(Stage::Lock, e)),
        }
        let mut lock_options = OpenOptions::new();
        lock_options.read(true).write(true).create(true);
        #[cfg(windows)]
        lock_options.share_mode(1 | 2);
        let lock = lock_options
            .open(&lock_path)
            .map_err(|e| error(Stage::Lock, e))?;
        lock.try_lock().map_err(|e| {
            let mut c = error(Stage::Lock, e.into());
            if c.io_error
                .as_ref()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
            {
                c.code = ErrorCode::Busy;
            }
            c
        })?;
        Self::from_locked_root(options.limits, index_limits, parent, root, lock)
    }

    // Both open routes retain their actual exclusive File through recovery.
    // Authenticated callers validate an existing root before entering here.
    pub(crate) fn from_locked_root(
        limits: Limits,
        index_limits: Limits,
        parent: PathBuf,
        root: PathBuf,
        lock: File,
    ) -> Result<Self, CacheError> {
        Self::from_locked_root_with_retirement_epoch(limits, index_limits, parent, root, lock, None)
    }
    pub(crate) fn from_locked_root_for_retirement(
        limits: Limits,
        index_limits: Limits,
        parent: PathBuf,
        root: PathBuf,
        lock: File,
        epoch: u64,
    ) -> Result<Self, CacheError> {
        Self::from_locked_root_with_retirement_epoch(
            limits,
            index_limits,
            parent,
            root,
            lock,
            Some(epoch),
        )
    }
    fn from_locked_root_with_retirement_epoch(
        limits: Limits,
        index_limits: Limits,
        parent: PathBuf,
        root: PathBuf,
        lock: File,
        retirement_epoch: Option<u64>,
    ) -> Result<Self, CacheError> {
        let bytes = read_bounded(&root.join("index.json"), 8 * 1024 * 1024, Stage::IndexRead)?;
        let mut index = crate::index::parse(&bytes, index_limits)?;
        let pending = root.join("index.pending.json");
        if let Some(expected_epoch) = retirement_epoch {
            let later_staging = index["entries"]
                .as_array()
                .ok_or_else(|| corrupt(Stage::IndexRead))?
                .iter()
                .any(|row| row["state"] == "staging");
            if index["epoch"].as_u64() != Some(expected_epoch) || later_staging {
                return Err(crate::artifact::err(
                    ErrorCode::StaleTicket,
                    Stage::IndexRead,
                ));
            }
            // Presence alone refuses before any pending read/delete or recovery.
            // This exact authenticated lock stays owned through construction.
            match fs::symlink_metadata(&pending) {
                Ok(_) => {
                    return Err(crate::artifact::err(
                        ErrorCode::StaleTicket,
                        Stage::IndexRead,
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(error(Stage::IndexRead, e)),
            }
        } else {
            match fs::symlink_metadata(&pending) {
                Ok(_) => {
                    let _ = read_bounded(&pending, 8 * 1024 * 1024, Stage::IndexRead)?;
                    fs::remove_file(&pending).map_err(|e| error(Stage::IndexRead, e))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(error(Stage::IndexRead, e)),
            }
            let rows = index["entries"]
                .as_array_mut()
                .ok_or_else(|| corrupt(Stage::IndexRead))?;
            let mut recovered = false;
            for row in rows {
                if row["state"] == "staging" {
                    row["state"] = "retired".into();
                    recovered = true;
                }
            }
            if recovered {
                checked_ancestors(&parent)?;
                checked(&root, true)?;
                if read_bounded(&root.join("owner.json"), 4096, Stage::Open)? != MARKER {
                    return Err(corrupt(Stage::Open));
                }
                let encoded = crate::index::encode(&index)?;
                crate::index::parse(&encoded, index_limits)?;
                create(&pending, &encoded, Stage::IndexWrite)?;
                fs::rename(&pending, root.join("index.json"))
                    .map_err(|e| error(Stage::IndexWrite, e))?;
            }
        }
        let mut cache = Self {
            guard: Arc::new(RootGuard { _lock: lock }),
            root,
            parent,
            limits,
            index_limits,
            index,
            poisoned: false,
            closed: false,
            cached_close: None,
            outstanding: std::collections::HashSet::new(),
            metadata_actual: 0,
            index_actual: 0,
            unknown: 0,
            scan_incomplete: false,
            incarnation: crate::artifact::incarnation()?,
            expiry_latest_wall: None,
            productions: std::collections::HashMap::new(),
            leases: std::collections::HashMap::new(),
            lease_total: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            _not_send: PhantomData,
        };
        cache.scan_root();
        Ok(cache)
    }
}

impl Cache {
    pub(crate) fn scan_root(&mut self) {
        self.unknown = 0;
        self.scan_incomplete = false;
        self.metadata_actual = 0;
        self.index_actual = 0;
        for name in [
            "owner.json",
            "owner.lock",
            "index.json",
            "index.pending.json",
        ] {
            match fs::symlink_metadata(self.root.join(name)) {
                Ok(m) => {
                    self.metadata_actual = self.metadata_actual.saturating_add(m.len());
                    if name == "index.json" {
                        self.index_actual = m.len();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => self.scan_incomplete = true,
            }
        }
        let known: std::collections::HashSet<String> = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| {
                let id = row["id"].as_str().unwrap();
                match row["file"].as_str().unwrap() {
                    "unallocated" => vec![],
                    "blob" => vec![format!("{id}.blob")],
                    "part" => vec![format!("{id}.part")],
                    _ => vec![format!("{id}.part"), format!("{id}.blob")],
                }
            })
            .collect();
        match fs::read_dir(&self.root) {
            Ok(entries) => {
                for (i, entry) in entries.take(1024).enumerate() {
                    if i == 1023 {
                        // Conservatively report incomplete without fetching entry 1025.
                        self.scan_incomplete = true;
                    }
                    match entry {
                        Ok(entry) => {
                            let name = entry.file_name();
                            let text = name.to_string_lossy();
                            if !matches!(
                                text.as_ref(),
                                "owner.json" | "owner.lock" | "index.json" | "index.pending.json"
                            ) && !known.contains(text.as_ref())
                            {
                                self.unknown = self.unknown.saturating_add(1);
                            }
                        }
                        Err(_) => {
                            self.scan_incomplete = true;
                            break;
                        }
                    }
                }
            }
            Err(_) => self.scan_incomplete = true,
        }
    }
}

mod create_new;
