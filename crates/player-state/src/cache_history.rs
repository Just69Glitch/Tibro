//! Bounded committed records of explicitly attested native Cache owners.
use crate::file_identity::Platform;
use crate::{Error, FileIdentity, Recovery, Store, corrupt, field, read_bounded_document, uint};
use serde_json::{Value, json};
use std::{
    fmt,
    fs::File,
    path::{Path, PathBuf},
};

pub(super) const OWNED: [&str; 3] = [
    "cache-history.json",
    "cache-history.previous.json",
    "cache-history.pending.json",
];
const MAX_ROOTS: usize = 16;
const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct RootAttestation {
    pub(crate) canonical_parent: PathBuf,
    pub(crate) owned_root: PathBuf,
    pub(crate) owner_lock_identity: FileIdentity,
}

impl fmt::Debug for RootAttestation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RootAttestation(..)")
    }
}

impl RootAttestation {
    /// Internal cross-crate owner seam. The caller supplies the actual held
    /// initialized Cache lock, never a separately reopened historical path.
    pub fn from_opened_owner_lock(
        canonical_parent: &Path,
        owned_root: &Path,
        owner_lock: &File,
    ) -> Result<Self, Error> {
        FileIdentity::require_single_name(owner_lock)?;
        let root = Self {
            canonical_parent: canonical_parent.to_owned(),
            owned_root: owned_root.to_owned(),
            owner_lock_identity: FileIdentity::capture(owner_lock)?,
        };
        root.validate()?;
        Ok(root)
    }

    fn validate(&self) -> Result<(), Error> {
        for path in [&self.canonical_parent, &self.owned_root] {
            let text = path
                .to_str()
                .ok_or_else(|| corrupt("cache root is not UTF-8"))?;
            if text.is_empty() || text.contains('\0') {
                return Err(corrupt("invalid cache history path"));
            }
            if text.len() > 4096 {
                return Err(Error::Bounds("cache root exceeds portable history bounds"));
            }
        }
        // History is portable recorded data. A foreign platform's paths are
        // preserved as data and cannot match this host's opened FileIdentity.
        let native = if cfg!(windows) { "windows" } else { "unix" };
        if self.owner_lock_identity.platform() == native
            && (!self.canonical_parent.is_absolute()
                || self.owned_root != self.canonical_parent.join("chime-rust-derived-v1"))
        {
            return Err(corrupt("invalid initialized cache root"));
        }
        Ok(())
    }

    pub fn canonical_parent(&self) -> &Path {
        &self.canonical_parent
    }
    pub fn owned_root(&self) -> &Path {
        &self.owned_root
    }
    pub fn owner_lock_identity(&self) -> FileIdentity {
        self.owner_lock_identity
    }
}

pub struct LoadedCacheHistory {
    pub roots: Vec<RootAttestation>,
    pub recovery: Recovery,
}

impl Store {
    pub fn load_cache_history(&self) -> Result<LoadedCacheHistory, Error> {
        self.ensure_open()?;
        let primary = match read_history(&self.directory.join(OWNED[0])) {
            Ok(Some(roots)) => {
                self.check_recorded_sources(&OWNED)?;
                return Ok(LoadedCacheHistory {
                    roots,
                    recovery: Recovery::Primary,
                });
            }
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        match read_history(&self.directory.join(OWNED[1]))? {
            Some(roots) => {
                self.check_recorded_sources(&OWNED)?;
                Ok(LoadedCacheHistory {
                    roots,
                    recovery: Recovery::Backup,
                })
            }
            None => {
                primary?;
                Ok(LoadedCacheHistory {
                    roots: Vec::new(),
                    recovery: Recovery::Empty,
                })
            }
        }
    }

    pub fn remember_cache_root(&mut self, root: &RootAttestation) -> Result<(), Error> {
        root.validate()?;
        let mut roots = self.load_cache_history()?.roots;
        let matching: Vec<usize> = roots
            .iter()
            .enumerate()
            .filter(|(_, known)| {
                known.owned_root == root.owned_root
                    || known.owner_lock_identity == root.owner_lock_identity
            })
            .map(|(index, _)| index)
            .collect();
        match matching.as_slice() {
            [index] if roots[*index] == *root => return Ok(()),
            [index] => roots[*index] = root.clone(),
            [] if roots.len() < MAX_ROOTS => roots.push(root.clone()),
            [] => return Err(Error::Bounds("cache history exceeds sixteen roots")),
            _ => return Err(corrupt("ambiguous cache history identity")),
        }
        let bytes = encode(&roots)?;
        self.check_owned_paths(&OWNED)?;
        self.check_recorded_sources(&OWNED)?;
        // Pending never selects history. Unknown/future/bounded/unreadable
        // pending data must still be preserved rather than overwritten.
        match read_history(&self.directory.join(OWNED[2])) {
            Ok(_) | Err(Error::Corrupt(_)) => (),
            Err(error) => return Err(error),
        }
        self.save_family_with_reader(
            &OWNED,
            &bytes,
            |path| read_history(path).map(|value| value.map(|_| ())),
            true,
        )
    }
}

fn read_history(path: &Path) -> Result<Option<Vec<RootAttestation>>, Error> {
    read_bounded_document(
        path,
        MAX_HISTORY_BYTES,
        "cache history exceeds 2 MiB",
        decode,
    )
}

fn strict_object(value: &Value, keys: &[&str]) -> Result<(), Error> {
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected cache history object"))?;
    if object.len() != keys.len() || keys.iter().any(|key| !object.contains_key(*key)) {
        return Err(corrupt("unexpected cache history fields"));
    }
    Ok(())
}

fn decode(bytes: &[u8]) -> Result<Vec<RootAttestation>, Error> {
    crate::preflight(bytes)?;
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| corrupt("invalid cache history JSON"))?;
    let version = uint(field(&value, "version")?)?;
    if version != 1 {
        return Err(Error::UnsupportedVersion(version));
    }
    strict_object(&value, &["version", "roots"])?;
    let entries = field(&value, "roots")?
        .as_array()
        .ok_or_else(|| corrupt("invalid cache history roots"))?;
    if entries.len() > MAX_ROOTS {
        return Err(Error::Bounds("cache history exceeds sixteen roots"));
    }
    let mut roots: Vec<RootAttestation> = Vec::with_capacity(entries.len());
    for value in entries {
        strict_object(value, &["parent", "root", "lock_identity"])?;
        let identity = field(value, "lock_identity")?;
        strict_object(identity, &["platform", "values"])?;
        let platform = match field(identity, "platform")?.as_str() {
            Some("windows") => Platform::Windows,
            Some("unix") => Platform::Unix,
            _ => return Err(corrupt("unknown cache history identity platform")),
        };
        let values = field(identity, "values")?
            .as_array()
            .ok_or_else(|| corrupt("invalid cache history identity"))?;
        if values.len() != 3 {
            return Err(corrupt("invalid cache history identity size"));
        }
        let root = RootAttestation {
            canonical_parent: PathBuf::from(crate::string(field(value, "parent")?)?),
            owned_root: PathBuf::from(crate::string(field(value, "root")?)?),
            owner_lock_identity: FileIdentity {
                platform,
                values: [uint(&values[0])?, uint(&values[1])?, uint(&values[2])?],
            },
        };
        root.validate()?;
        if roots.iter().any(|old| {
            old.owned_root == root.owned_root || old.owner_lock_identity == root.owner_lock_identity
        }) {
            return Err(corrupt("duplicate cache history root"));
        }
        roots.push(root);
    }
    Ok(roots)
}

fn encode(roots: &[RootAttestation]) -> Result<Vec<u8>, Error> {
    let rows: Vec<Value> = roots
        .iter()
        .map(|root| {
            json!({
                "parent": root.canonical_parent.to_str(),
                "root": root.owned_root.to_str(),
                "lock_identity": {
                    "platform": root.owner_lock_identity.platform(),
                    "values": root.owner_lock_identity.values(),
                },
            })
        })
        .collect();
    let bytes = serde_json::to_vec(&json!({"version": 1, "roots": rows}))
        .map_err(|_| corrupt("invalid cache history encoding"))?;
    if bytes.len() > MAX_HISTORY_BYTES {
        return Err(Error::Bounds("cache history exceeds 2 MiB"));
    }
    decode(&bytes)?;
    Ok(bytes)
}
