//! Explicit historical-root authentication, before any initialization/recovery.
use crate::{Cache, CacheError, CacheOptions, ErrorCode, Stage};
use player_state::FileIdentity;
pub use player_state::RootAttestation;
use std::fs::{self, File, OpenOptions};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

fn state_error(error: player_state::Error) -> CacheError {
    match error {
        player_state::Error::Io(error) => crate::ownership::error(Stage::Open, error),
        _ => crate::ownership::corrupt(Stage::Open),
    }
}

fn authenticate_lock(file: &File, attestation: &RootAttestation) -> Result<(), CacheError> {
    crate::ownership::checked_metadata(
        &file
            .metadata()
            .map_err(|e| crate::ownership::error(Stage::Lock, e))?,
        false,
    )?;
    FileIdentity::require_single_name(file).map_err(state_error)?;
    if file
        .metadata()
        .map_err(|e| crate::ownership::error(Stage::Lock, e))?
        .len()
        > 4096
        || FileIdentity::capture(file).map_err(state_error)? != attestation.owner_lock_identity()
    {
        return Err(crate::ownership::corrupt(Stage::Lock));
    }
    Ok(())
}

impl Cache {
    pub fn root_attestation(&self) -> Result<RootAttestation, CacheError> {
        if self.closed {
            return Err(crate::artifact::err(ErrorCode::Closed, Stage::Open));
        }
        if self.poisoned {
            return Err(crate::artifact::err(ErrorCode::Corrupt, Stage::Open));
        }
        RootAttestation::from_opened_owner_lock(&self.parent, &self.root, &self.guard._lock)
            .map_err(state_error)
    }

    pub fn open_authenticated(
        options: CacheOptions,
        attestation: &RootAttestation,
    ) -> Result<Self, CacheError> {
        let index_limits = options.limits;
        Self::open_authenticated_with_index_limits(options, attestation, index_limits)
    }

    fn open_authenticated_with_index_limits(
        options: CacheOptions,
        attestation: &RootAttestation,
        index_limits: crate::Limits,
    ) -> Result<Self, CacheError> {
        Self::open_authenticated_with_retirement_epoch(options, attestation, index_limits, None)
    }
    fn open_authenticated_with_retirement_epoch(
        options: CacheOptions,
        attestation: &RootAttestation,
        index_limits: crate::Limits,
        retirement_epoch: Option<u64>,
    ) -> Result<Self, CacheError> {
        use crate::ownership::{MARKER, checked, checked_ancestors, corrupt, error, read_bounded};
        Self::validate_limits(options.limits)?;
        if !options.parent.is_absolute() || options.protected_roots.len() > 32 {
            return Err(crate::invalid(ErrorCode::Invalid));
        }
        // Check the supplied spelling as well as its canonical anchor. A reparse
        // ancestor must not disappear behind canonicalization.
        checked_ancestors(&options.parent)?;
        let parent = fs::canonicalize(&options.parent).map_err(|e| error(Stage::Open, e))?;
        checked_ancestors(&parent)?;
        let root = parent.join("chime-rust-derived-v1");
        if parent != attestation.canonical_parent() || root != attestation.owned_root() {
            return Err(corrupt(Stage::Open));
        }
        checked(&root, true)?;
        for protected in &options.protected_roots {
            if !protected.is_absolute() {
                return Err(crate::invalid(ErrorCode::Invalid));
            }
            checked_ancestors(protected)?;
            let protected = fs::canonicalize(protected).map_err(|e| error(Stage::Open, e))?;
            checked_ancestors(&protected)?;
            if root.starts_with(&protected) || protected.starts_with(&root) {
                return Err(crate::invalid(ErrorCode::Invalid));
            }
        }
        if read_bounded(&root.join("owner.json"), 4096, Stage::Open)? != MARKER {
            return Err(corrupt(Stage::Open));
        }
        let lock_path = root.join("owner.lock");
        checked(&lock_path, false)?;
        let mut open = OpenOptions::new();
        open.read(true).write(true); // Never create a historical lock or namespace.
        #[cfg(windows)]
        open.share_mode(1 | 2); // Pin this exact directory entry against deletion.
        let lock = open.open(&lock_path).map_err(|e| error(Stage::Lock, e))?;
        authenticate_lock(&lock, attestation)?;
        checked(&lock_path, false)?;
        lock.try_lock().map_err(|e| {
            let mut error = error(Stage::Lock, e.into());
            if error
                .io_error
                .as_ref()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
            {
                error.code = ErrorCode::Busy;
            }
            error
        })?;
        // Recheck after exclusivity, retaining the verified File throughout.
        checked_ancestors(&parent)?;
        checked(&root, true)?;
        checked(&lock_path, false)?;
        authenticate_lock(&lock, attestation)?;
        if read_bounded(&root.join("owner.json"), 4096, Stage::Open)? != MARKER {
            return Err(corrupt(Stage::Open));
        }
        let limits = options.limits;
        match retirement_epoch {
            Some(epoch) => Self::from_locked_root_for_retirement(
                limits,
                index_limits,
                parent,
                root,
                lock,
                epoch,
            ),
            None => Self::from_locked_root(limits, index_limits, parent, root, lock),
        }
    }
}

mod admission;

mod retirement;
