use crate::ownership::{self, RootGuard};
use crate::{ArtifactId, Cache, CacheError, CacheKey, Category, ErrorCode, Stage};
use serde_json::{Value, json};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
mod acquire_preserving;

static INCARNATION: AtomicU64 = AtomicU64::new(1);
pub(crate) fn incarnation() -> Result<u64, CacheError> {
    INCARNATION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map_err(|_| err(ErrorCode::Bounds, Stage::Open))
}
pub(crate) fn err(code: ErrorCode, stage: Stage) -> CacheError {
    let mut e = crate::invalid(code);
    e.stage = stage;
    e
}
pub(crate) fn ioerr(stage: Stage, e: io::Error) -> CacheError {
    ownership::error(stage, e)
}
fn freshness(key: &CacheKey, stage: Stage) -> Result<(), CacheError> {
    key.source.check_fresh().map_err(|e| match e {
        player_state::Error::MissingSource(_) => err(ErrorCode::MissingSource, stage),
        player_state::Error::StaleSource(_) => err(ErrorCode::StaleSource, stage),
        player_state::Error::Io(e) => ioerr(stage, e),
        _ => err(ErrorCode::Invalid, stage),
    })
}
fn category(category: Category) -> &'static str {
    match category {
        Category::Preparation => "preparation",
        Category::Thumbnail => "thumbnail",
        Category::Font => "font",
    }
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub(crate) fn row_key(row: &Value, key: &CacheKey) -> bool {
    row["source_path"] == key.source.canonical_path
        && row["source_length"] == key.source.byte_len
        && row["source_modified_ns"] == key.source.modified_ns.to_string()
        && row["category"] == category(key.category)
        && row["slug"] == key.operation.slug()
        && row["operation_version"] == key.operation.version()
        && row["parameters"] == hex(key.operation.parameters())
}
pub(crate) fn id(row: &Value) -> u64 {
    u64::from_str_radix(row["id"].as_str().expect("validated index"), 16).expect("validated index")
}
pub struct Ticket {
    pub(crate) incarnation: u64,
    epoch: u64,
    id: ArtifactId,
}
impl Ticket {
    pub fn id(&self) -> ArtifactId {
        self.id
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}
impl std::fmt::Display for ArtifactId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}
pub struct ReadLease {
    id: ArtifactId,
    len: u64,
    path: PathBuf,
    file: File,
    _guard: Arc<RootGuard>,
    total: Arc<AtomicUsize>,
    entry: Arc<AtomicUsize>,
}
impl ReadLease {
    pub fn id(&self) -> ArtifactId {
        self.id
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}
impl Read for ReadLease {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.file.read(b)
    }
}
impl Seek for ReadLease {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        self.file.seek(p)
    }
}
impl Drop for ReadLease {
    fn drop(&mut self) {
        self.total.fetch_sub(1, Ordering::Release);
        self.entry.fetch_sub(1, Ordering::Release);
    }
}
impl Cache {
    fn validate_source_path(&self, key: &CacheKey) -> Result<(), CacheError> {
        let path = Path::new(&key.source.canonical_path);
        ownership::checked(path, false)?;
        if let Some(parent) = path.parent() {
            ownership::checked_ancestors(parent)?;
        }
        if path.starts_with(&self.root) {
            return Err(err(ErrorCode::Invalid, Stage::Validate));
        }
        Ok(())
    }
    pub(crate) fn recheck(&self) -> Result<(), CacheError> {
        ownership::checked_ancestors(&self.parent)?;
        ownership::checked(&self.root, true)?;
        ownership::checked(&self.root.join("owner.lock"), false)?;
        ownership::checked(&self.root.join("index.json"), false)?;
        if ownership::read_bounded(&self.root.join("owner.json"), 4096, Stage::Open)?
            != ownership::MARKER
        {
            return Err(err(ErrorCode::Corrupt, Stage::Open));
        }
        Ok(())
    }
    pub(crate) fn persist(&mut self, next: Value) -> Result<(), CacheError> {
        if self.poisoned {
            return Err(err(ErrorCode::Corrupt, Stage::IndexWrite));
        }
        self.recheck()?;
        let bytes = crate::index::encode(&next)?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(err(ErrorCode::Bounds, Stage::IndexWrite));
        }
        crate::index::parse(&bytes, self.index_limits)?;
        let pending = self.root.join("index.pending.json");
        if let Err(e) = ownership::create(&pending, &bytes, Stage::IndexWrite) {
            self.poisoned = true;
            return Err(e);
        }
        if let Err(e) = fs::rename(&pending, self.root.join("index.json")) {
            self.poisoned = true;
            return Err(ioerr(Stage::IndexWrite, e));
        }
        self.index = next;
        self.metadata_actual = self
            .metadata_actual
            .saturating_sub(self.index_actual)
            .saturating_add(bytes.len() as u64);
        self.index_actual = bytes.len() as u64;
        Ok(())
    }
    pub fn epoch(&self) -> u64 {
        self.index["epoch"].as_u64().expect("validated")
    }
    fn ticket_row(&self, t: &Ticket) -> Result<usize, CacheError> {
        if t.incarnation != self.incarnation || t.epoch != self.epoch() {
            return Err(err(ErrorCode::StaleTicket, Stage::Validate));
        }
        self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .position(|r| {
                id(r) == t.id.0 && r["state"] == "staging" && self.productions.contains_key(&t.id.0)
            })
            .ok_or_else(|| err(ErrorCode::StaleTicket, Stage::Validate))
    }
    pub fn reserve(&mut self, key: CacheKey, maximum_bytes: u64) -> Result<Ticket, CacheError> {
        self.reserve_with_hook(key, maximum_bytes, |_| {})
    }
    fn reserve_with_hook<F: FnOnce(&Path)>(
        &mut self,
        key: CacheKey,
        maximum_bytes: u64,
        hook: F,
    ) -> Result<Ticket, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Reserve));
        }
        if self.poisoned {
            return Err(err(ErrorCode::Corrupt, Stage::Reserve));
        }
        freshness(&key, Stage::Reserve)?;
        let path = Path::new(&key.source.canonical_path);
        ownership::checked(path, false)?;
        if let Some(p) = path.parent() {
            ownership::checked_ancestors(p)?;
        }
        if path.starts_with(&self.root) {
            return Err(err(ErrorCode::Invalid, Stage::Reserve));
        }
        if maximum_bytes == 0 || maximum_bytes > self.limits.artifact_bytes {
            return Err(err(ErrorCode::Bounds, Stage::Reserve));
        }
        let rows = self.index["entries"].as_array().unwrap();
        if rows.len() >= 512 || self.productions.len() >= 32 {
            return Err(err(ErrorCode::Bounds, Stage::Reserve));
        }
        if rows
            .iter()
            .any(|r| r["state"] != "retired" && row_key(r, &key))
        {
            return Err(err(ErrorCode::Busy, Stage::Reserve));
        }
        let charged = rows
            .iter()
            .try_fold(crate::METADATA_RESERVATION, |sum, r| {
                sum.checked_add(r["charge"].as_u64().unwrap())
            })
            .and_then(|n| n.checked_add(maximum_bytes))
            .ok_or_else(|| err(ErrorCode::Bounds, Stage::Reserve))?;
        if charged > self.limits.owned_bytes {
            return Err(err(ErrorCode::Bounds, Stage::Reserve));
        }
        let n = self.index["next_id"].as_u64().unwrap();
        let next_id = n
            .checked_add(1)
            .ok_or_else(|| err(ErrorCode::Bounds, Stage::Reserve))?;
        self.recheck()?;
        for extension in ["part", "blob"] {
            match fs::symlink_metadata(self.root.join(format!("{n:016x}.{extension}"))) {
                Ok(_) => return Err(err(ErrorCode::Corrupt, Stage::Reserve)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(ioerr(Stage::Reserve, error)),
            }
        }
        let epoch = self.epoch();
        let row = json!({"id":format!("{n:016x}"),"epoch":epoch,"state":"staging","file":"unallocated","length":0,"charge":maximum_bytes,"source_path":key.source.canonical_path,"source_length":key.source.byte_len,"source_modified_ns":key.source.modified_ns.to_string(),"category":category(key.category),"slug":key.operation.slug(),"operation_version":key.operation.version(),"parameters":hex(key.operation.parameters())});
        let mut next = self.index.clone();
        next["next_id"] = next_id.into();
        next["entries"].as_array_mut().unwrap().push(row);
        self.persist(next)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(windows)]
        options.share_mode(0);
        let part = self.root.join(format!("{n:016x}.part"));
        hook(&part);
        let file = match options.open(&part) {
            Ok(file) => file,
            Err(error) => {
                let mut retired = self.index.clone();
                let index = retired["entries"].as_array().unwrap().len() - 1;
                retired["entries"][index]["state"] = "retired".into();
                if let Err(mut error) = self.persist(retired) {
                    self.poisoned = true;
                    error.artifact = Some(ArtifactId(n));
                    return Err(error);
                }
                let mut error = ioerr(Stage::Reserve, error);
                error.artifact = Some(ArtifactId(n));
                return Err(error);
            }
        };
        let mut allocated = self.index.clone();
        let index = allocated["entries"].as_array().unwrap().len() - 1;
        allocated["entries"][index]["file"] = "part".into();
        if let Err(mut error) = self.persist(allocated) {
            self.poisoned = true;
            error.artifact = Some(ArtifactId(n));
            return Err(error);
        }
        self.productions.insert(n, file);
        self.outstanding.insert(n);
        Ok(Ticket {
            incarnation: self.incarnation,
            epoch,
            id: ArtifactId(n),
        })
    }
    pub fn write(&mut self, ticket: &Ticket, bytes: &[u8]) -> Result<(), CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Write));
        }
        if self.poisoned {
            return Err(err(ErrorCode::Corrupt, Stage::Write));
        }
        let i = self.ticket_row(ticket)?;
        if bytes.len() > 64 * 1024 {
            return Err(err(ErrorCode::Bounds, Stage::Write));
        }
        let row = &self.index["entries"][i];
        let len = row["length"].as_u64().unwrap();
        let next = len
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| err(ErrorCode::Bounds, Stage::Write))?;
        if next > row["charge"].as_u64().unwrap() {
            return Err(err(ErrorCode::Bounds, Stage::Write));
        }
        self.recheck()?;
        if let Err(e) = self
            .productions
            .get_mut(&ticket.id.0)
            .unwrap()
            .write_all(bytes)
        {
            self.productions.remove(&ticket.id.0);
            return Err(ioerr(Stage::Write, e));
        }
        self.index["entries"][i]["length"] = next.into();
        Ok(())
    }
}
pub(crate) fn key_from_row(row: &Value) -> CacheKey {
    let encoded = row["parameters"].as_str().unwrap().as_bytes();
    let bytes = encoded
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect::<Vec<_>>();
    let source = player_state::SourceIdentity {
        canonical_path: row["source_path"].as_str().unwrap().to_owned(),
        byte_len: row["source_length"].as_u64().unwrap(),
        modified_ns: row["source_modified_ns"].as_str().unwrap().parse().unwrap(),
    };
    let category = match row["category"].as_str().unwrap() {
        "preparation" => Category::Preparation,
        "thumbnail" => Category::Thumbnail,
        _ => Category::Font,
    };
    let operation = crate::OperationKey::new(
        row["slug"].as_str().unwrap(),
        row["operation_version"].as_u64().unwrap() as u32,
        &bytes,
    )
    .unwrap();
    CacheKey {
        source,
        category,
        operation,
    }
}
impl Cache {
    fn reader(&mut self, i: usize, stage: Stage) -> Result<ReadLease, CacheError> {
        if self.lease_total.load(Ordering::Acquire) >= 64 {
            return Err(err(ErrorCode::Busy, stage));
        }
        let row = &self.index["entries"][i];
        let n = id(row);
        let len = row["length"].as_u64().unwrap();
        let path = self.root.join(format!("{n:016x}.blob"));
        ownership::checked(&path, false)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        options.share_mode(1);
        let file = options.open(&path).map_err(|e| ioerr(stage, e))?;
        if file.metadata().map_err(|e| ioerr(stage, e))?.len() != len {
            return Err(err(ErrorCode::Corrupt, stage));
        }
        let entry = self
            .leases
            .entry(n)
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
            .clone();
        entry.fetch_add(1, Ordering::AcqRel);
        self.lease_total.fetch_add(1, Ordering::AcqRel);
        Ok(ReadLease {
            id: ArtifactId(n),
            len,
            path,
            file,
            _guard: self.guard.clone(),
            total: self.lease_total.clone(),
            entry,
        })
    }
    pub fn commit(&mut self, ticket: &Ticket) -> Result<ReadLease, CacheError> {
        self.commit_with_hook(ticket, |_| {})
    }
    fn commit_with_hook<F: FnOnce(&Path)>(
        &mut self,
        ticket: &Ticket,
        hook: F,
    ) -> Result<ReadLease, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Publish));
        }
        if self.poisoned {
            return Err(err(ErrorCode::Corrupt, Stage::Publish));
        }
        let i = self.ticket_row(ticket)?;
        if self.lease_total.load(Ordering::Acquire) >= 64 {
            return Err(err(ErrorCode::Busy, Stage::Publish));
        }
        let key = key_from_row(&self.index["entries"][i]);
        freshness(&key, Stage::Publish)?;
        self.validate_source_path(&key)?;
        self.recheck()?;
        let n = ticket.id.0;
        let part = self.root.join(format!("{n:016x}.part"));
        let blob = self.root.join(format!("{n:016x}.blob"));
        self.productions
            .get(&n)
            .unwrap()
            .sync_all()
            .map_err(|e| ioerr(Stage::Publish, e))?;
        ownership::checked(&part, false)?;
        match fs::symlink_metadata(&blob) {
            Ok(_) => return Err(err(ErrorCode::Corrupt, Stage::Publish)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(ioerr(Stage::Publish, e)),
        };
        let mut publishing = self.index.clone();
        publishing["entries"][i]["file"] = "publishing".into();
        self.persist(publishing)?;
        drop(self.productions.remove(&n));
        if let Err(e) = fs::rename(&part, &blob) {
            let mut options = OpenOptions::new();
            options.write(true);
            #[cfg(windows)]
            options.share_mode(0);
            if let Ok(f) = options.open(&part) {
                self.productions.insert(n, f);
            }
            return Err(ioerr(Stage::Publish, e));
        }
        let len = self.index["entries"][i]["length"].as_u64().unwrap();
        if fs::metadata(&blob)
            .map_err(|e| ioerr(Stage::Publish, e))?
            .len()
            != len
        {
            return Err(err(ErrorCode::Corrupt, Stage::Publish));
        }
        let mut next = self.index.clone();
        next["entries"][i]["state"] = "ready".into();
        next["entries"][i]["file"] = "blob".into();
        next["entries"][i]["charge"] = len.into();
        self.persist(next)?;
        self.outstanding.remove(&n);
        hook(&blob);
        self.reader(i, Stage::Publish).map_err(|mut e| {
            e.published_artifact = Some(ticket.id);
            e
        })
    }
    pub fn lookup(&mut self, key: &CacheKey) -> Result<Option<ReadLease>, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Lookup));
        }
        if self.poisoned {
            return Err(err(ErrorCode::Corrupt, Stage::Lookup));
        }
        freshness(key, Stage::Lookup)?;
        self.validate_source_path(key)?;
        let Some(i) = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .position(|r| r["state"] == "ready" && row_key(r, key))
        else {
            return Ok(None);
        };
        if self.lease_total.load(Ordering::Acquire) >= 64 {
            return Err(err(ErrorCode::Busy, Stage::Lookup));
        }
        self.recheck()?;
        let row = &self.index["entries"][i];
        let path = self.root.join(format!("{:016x}.blob", id(row)));
        let expected = row["length"].as_u64().unwrap();
        let invalid = match fs::symlink_metadata(&path) {
            Ok(m) => {
                if m.file_type().is_symlink() || !m.is_file() {
                    return Err(err(ErrorCode::Corrupt, Stage::Lookup));
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if m.file_attributes() & 0x400 != 0 {
                        return Err(err(ErrorCode::Corrupt, Stage::Lookup));
                    }
                }
                m.len() != expected
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err(ioerr(Stage::Lookup, e)),
        };
        if invalid {
            let mut next = self.index.clone();
            next["entries"][i]["state"] = "retired".into();
            self.persist(next)?;
            return Ok(None);
        }
        self.reader(i, Stage::Lookup).map(Some)
    }
}
