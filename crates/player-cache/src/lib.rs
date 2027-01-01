use std::{fmt, io};
mod history;
pub use history::RootAttestation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    Invalid,
    Busy,
    Bounds,
    StaleTicket,
    MissingSource,
    StaleSource,
    Corrupt,
    UnsupportedVersion,
    Closed,
    Io,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Validate,
    Open,
    Lock,
    IndexRead,
    IndexWrite,
    Reserve,
    Write,
    Publish,
    Lookup,
    Abort,
    Clear,
    Maintenance,
    Close,
}
#[derive(Debug)]
pub struct CacheError {
    pub code: ErrorCode,
    pub stage: Stage,
    pub artifact: Option<ArtifactId>,
    pub io_error: Option<io::Error>,
    pub partial: Option<Box<PartialReport>>,
    pub published_artifact: Option<ArtifactId>,
}
impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cache {:?} at {:?}", self.code, self.stage)?;
        if let Some(id) = self.artifact {
            write!(f, " for {id}")?;
        }
        if let Some(error) = &self.io_error {
            write!(f, " ({:?}, OS {:?})", error.kind(), error.raw_os_error())?;
        }
        Ok(())
    }
}
impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.io_error.as_ref().map(|e| e as _)
    }
}
fn invalid(code: ErrorCode) -> CacheError {
    CacheError {
        code,
        stage: Stage::Validate,
        artifact: None,
        io_error: None,
        partial: None,
        published_artifact: None,
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactId(u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationKey {
    slug: String,
    version: u32,
    parameters: Vec<u8>,
}
impl OperationKey {
    pub fn new(slug: &str, version: u32, parameters: &[u8]) -> Result<Self, CacheError> {
        if slug.is_empty()
            || slug.len() > 64
            || !slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            || version == 0
        {
            return Err(invalid(ErrorCode::Invalid));
        }
        if parameters.len() > 4096 {
            return Err(invalid(ErrorCode::Bounds));
        }
        Ok(Self {
            slug: slug.to_owned(),
            version,
            parameters: parameters.to_vec(),
        })
    }
    pub fn slug(&self) -> &str {
        &self.slug
    }
    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn parameters(&self) -> &[u8] {
        &self.parameters
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub owned_bytes: u64,
    pub artifact_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            owned_bytes: 512 * 1024 * 1024,
            artifact_bytes: 64 * 1024 * 1024,
        }
    }
}
#[derive(Clone, Debug)]
pub struct CacheOptions {
    pub parent: std::path::PathBuf,
    pub protected_roots: Vec<std::path::PathBuf>,
    pub limits: Limits,
}

mod ownership;

pub use ownership::Cache;
mod index;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Preparation,
    Thumbnail,
    Font,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey {
    source: player_state::SourceIdentity,
    category: Category,
    operation: OperationKey,
}
impl CacheKey {
    pub fn new(
        source: player_state::SourceIdentity,
        category: Category,
        operation: OperationKey,
    ) -> Result<Self, CacheError> {
        if source.canonical_path.len() > 4096 {
            return Err(invalid(ErrorCode::Bounds));
        }
        if source.canonical_path.is_empty()
            || source.canonical_path.contains('\0')
            || !std::path::Path::new(&source.canonical_path).is_absolute()
        {
            return Err(invalid(ErrorCode::Invalid));
        }
        Ok(Self {
            source,
            category,
            operation,
        })
    }
    pub fn source(&self) -> &player_state::SourceIdentity {
        &self.source
    }
    pub fn category(&self) -> Category {
        self.category
    }
    pub fn operation(&self) -> &OperationKey {
        &self.operation
    }
}

mod artifact;
pub use artifact::{ReadLease, Ticket};

mod reports;
pub use reports::*;

mod cleanup;

mod expiry;
pub use expiry::{ExpiryCursor, ExpiryError, ExpiryReport, ExpiryRequest, ExpirySkips, ExpiryStop};

mod prune;
pub use prune::{
    FULL_ENTRIES, MAX_PRUNE_VICTIMS, MAX_PRUNE_WORK_TIME, PruneError, PruneReport, PruneRequest,
    PruneStop,
};

mod retire;
