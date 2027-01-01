//! Optional history I/O on the existing Store owner; one exact retained result.
use super::{PersistenceStatus, PersistenceSubmitError, PersistenceWorker, Request, Shared};
use player_state::{RootAttestation, Store};
use std::{fmt, sync::Arc};

#[derive(Clone)]
pub(crate) struct CacheHistoryKey {
    owner: Arc<()>,
    ticket: u64,
}
impl CacheHistoryKey {
    pub(crate) fn ticket(&self) -> u64 {
        self.ticket
    }
}
impl PartialEq for CacheHistoryKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner) && self.ticket == other.ticket
    }
}
impl Eq for CacheHistoryKey {}
impl fmt::Debug for CacheHistoryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CacheHistoryKey({})", self.ticket)
    }
}

pub(crate) enum CacheHistoryResult {
    Loaded { roots: Arc<Vec<RootAttestation>> },
    Remembered { roots: Arc<Vec<RootAttestation>> },
    Unavailable,
}
pub(crate) struct CacheHistoryReceipt {
    pub key: CacheHistoryKey,
    pub result: CacheHistoryResult,
}
#[derive(Clone, Default)]
pub(crate) struct CacheHistoryPersistenceStatus {
    pub playback: PersistenceStatus,
    pub roots: Option<Arc<Vec<RootAttestation>>>,
    pub remembered_ticket: u64,
    pub error: Option<String>,
}

#[derive(Default)]
pub(super) struct Family {
    roots: Option<Arc<Vec<RootAttestation>>>,
    remembered_ticket: u64,
    error: Option<String>,
}
impl Family {
    pub(super) fn load(store: Option<&Store>) -> Self {
        let result = store
            .ok_or_else(|| "Cache history Store unavailable".to_owned())
            .and_then(|store| store.load_cache_history().map_err(history_error));
        match result {
            Ok(history) => Self {
                roots: Some(Arc::new(history.roots)),
                ..Default::default()
            },
            Err(error) => Self {
                error: Some(error),
                ..Default::default()
            },
        }
    }
}

fn history_error(error: player_state::Error) -> String {
    use player_state::Error;
    match error {
        Error::UnsupportedVersion(version) => {
            format!("Cache history version {version} is unsupported")
        }
        Error::Bounds(_) => "Cache history exceeds supported bounds".into(),
        Error::Busy => "Cache history Store is busy".into(),
        Error::Io(error) => format!(
            "Cache history I/O {:?}, OS {:?}",
            error.kind(),
            error.raw_os_error()
        ),
        Error::Corrupt(_) => "Cache history is invalid or protected".into(),
        Error::MissingSource(_) | Error::StaleSource(_) => {
            "Cache history source protection is unavailable".into()
        }
    }
}

pub(super) struct Slot {
    key: CacheHistoryKey,
    receipt: Option<CacheHistoryReceipt>,
}
pub(super) struct Command {
    key: CacheHistoryKey,
    root: Option<Arc<RootAttestation>>,
}

impl PersistenceWorker {
    pub(crate) fn status_with_cache_history(&self) -> CacheHistoryPersistenceStatus {
        let status = self.shared.status.lock().unwrap();
        CacheHistoryPersistenceStatus {
            playback: status
                .increments
                .playback
                .playback
                .playback
                .playback
                .clone(),
            roots: status.cache_history.roots.clone(),
            remembered_ticket: status.cache_history.remembered_ticket,
            error: status.cache_history.error.clone(),
        }
    }
    pub(crate) fn remember_cache_root(
        &self,
        ticket: u64,
        root: Arc<RootAttestation>,
    ) -> Result<CacheHistoryKey, PersistenceSubmitError> {
        self.submit_cache_history(ticket, Some(root))
    }
    pub(crate) fn load_cache_history(
        &self,
        ticket: u64,
    ) -> Result<CacheHistoryKey, PersistenceSubmitError> {
        self.submit_cache_history(ticket, None)
    }
    fn submit_cache_history(
        &self,
        ticket: u64,
        root: Option<Arc<RootAttestation>>,
    ) -> Result<CacheHistoryKey, PersistenceSubmitError> {
        if ticket == 0 {
            return Err(PersistenceSubmitError::Invalid);
        }
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closing.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if inbox.queue.len() >= 8 || inbox.cache_history.is_some() {
            return Err(PersistenceSubmitError::Busy);
        }
        let key = CacheHistoryKey {
            owner: Arc::new(()),
            ticket,
        };
        inbox.cache_history = Some(Slot {
            key: key.clone(),
            receipt: None,
        });
        inbox.queue.push_back(Request::CacheHistory(Command {
            key: key.clone(),
            root,
        }));
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(key)
    }
    // Test-only observation; runtime collection uses the same atomic typed take.

    pub(crate) fn take_cache_history_result(
        &self,
        key: &CacheHistoryKey,
    ) -> Option<CacheHistoryReceipt> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        if !inbox.cache_history.as_ref().is_some_and(|slot| {
            slot.key == *key
                && slot
                    .receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.key == *key)
        }) {
            return None;
        }
        let result = inbox.cache_history.take()?.receipt;
        drop(inbox);
        self.shared.wake.notify_one();
        result
    }
}

/// Called with no Inbox or status gate held, even while Close drains its queue.
pub(super) fn run(shared: &Shared, store: Option<&mut Store>, command: Command) {
    let remembered = command.root.is_some();
    let result = store
        .ok_or_else(|| "Cache history Store unavailable".to_owned())
        .and_then(|store| {
            if let Some(root) = &command.root {
                store.remember_cache_root(root).map_err(history_error)?;
            }
            store
                .load_cache_history()
                .map(|loaded| Arc::new(loaded.roots))
                .map_err(history_error)
        });
    let (result, old) = {
        let mut status = shared.status.lock().unwrap();
        let family = &mut status.cache_history;
        match result {
            Ok(roots) => {
                let old = family.roots.replace(roots.clone());
                family.error = None;
                if remembered {
                    family.remembered_ticket = command.key.ticket;
                    (CacheHistoryResult::Remembered { roots }, old)
                } else {
                    (CacheHistoryResult::Loaded { roots }, old)
                }
            }
            Err(error) => {
                family.error = Some(error);
                (CacheHistoryResult::Unavailable, None)
            }
        }
    };
    // A replaced bounded catalog is destroyed off both shared gates.
    drop(old);
    let mut inbox = shared.inbox.lock().unwrap();
    if let Some(slot) = inbox
        .cache_history
        .as_mut()
        .filter(|slot| slot.key == command.key)
    {
        slot.receipt = Some(CacheHistoryReceipt {
            key: command.key,
            result,
        });
    }
    drop(inbox);
    shared.wake.notify_all();
}
