//! Explicit operational commands on the existing diagnostic settings surface.
use super::cache_migration::{MigrationPhase, Retirement};
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::{key, with};
use std::{path::Path, sync::Weak};

struct Rendered {
    owner: Weak<()>,
    generation: u64,
}
#[derive(Clone)]
struct Last {
    operation: u64,
    parent: String,
    source: Weak<()>,
}
#[derive(Default)]
pub(in crate::app) struct Settings {
    rendered: RefCell<Option<Rendered>>,
    generation: Cell<u64>,
    last: Option<Last>,
    notice: Option<String>,
    history_notice: Option<String>,
}
struct Editor {
    window: slint::Weak<PlayerWindow>,
    state: Rc<RefCell<State>>,
    input: Input,
    pending: Pending,
    applying: Rc<Cell<bool>>,
}
impl Editor {
    fn act(&self, action: impl FnOnce(&mut State, &PlayerWindow)) {
        if self.applying.get() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        let effects = self.pending.drain(&mut state, &self.input, true);
        if !state.shutdown {
            action(&mut state, &window);
        }
        for effect in effects {
            super::shortcut_frontend::effect(&window, effect, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
        display(&window, &state);
    }
}
fn owner(state: &State) -> Option<&Arc<()>> {
    state
        .thumbnails
        .as_ref()
        .filter(|b| b.inspect_root_attestation().is_ok())
        .map(|b| b.cache_owner_token())
}
fn rendered_current(state: &State, token: &str) -> bool {
    state
        .migration_ui
        .rendered
        .borrow()
        .as_ref()
        .is_some_and(|rendered| {
            rendered.generation.to_string() == token
                && rendered.owner.upgrade().is_some_and(|expected| {
                    owner(state).is_some_and(|current| Arc::ptr_eq(&expected, current))
                })
        })
}
fn operation_current(state: &State, last: &Last, token: &str) -> bool {
    last.operation != 0
        && last.operation == state.cache_migration_operation_ticket()
        && last.operation.to_string() == token
}
fn source_current(state: &State, last: &Last) -> bool {
    last.source
        .upgrade()
        .is_some_and(|expected| owner(state).is_some_and(|current| Arc::ptr_eq(&expected, current)))
}
fn failure(state: &mut State, message: &str) {
    state.migration_ui.notice = Some(message.into());
}
fn request(state: &mut State, parent: String, existing: Option<player_cache::RootAttestation>) {
    let Some(source) = owner(state).map(Arc::downgrade) else {
        failure(state, key::MESSAGES_STORAGE_CACHE_CHANGED_CHOOSE_CURRENT);
        return;
    };
    let scratch = state.scratch.clone();
    let existing = existing.or_else(|| known(state, Path::new(&parent)));
    match state.request_cache_migration(PathBuf::from(&parent), scratch, existing) {
        Ok(()) => {
            state.migration_ui.last = Some(Last {
                operation: state.cache_migration_operation_ticket(),
                parent,
                source,
            });
            state.migration_ui.notice = None;
        }
        Err(crate::state_worker::PersistenceSubmitError::Busy) => {
            failure(state, key::MESSAGES_STORAGE_CACHE_BUSY_TRY_AGAIN)
        }
        Err(crate::state_worker::PersistenceSubmitError::Closed) => {
            failure(state, key::MESSAGES_STORAGE_CACHE_CLOSING)
        }
        Err(_) => failure(state, key::MESSAGES_STORAGE_CACHE_LOCATION_UNAVAILABLE),
    }
}
/// A folder that held the files before is only taken with what is known about it.
pub(in crate::app) fn known(state: &State, parent: &Path) -> Option<player_cache::RootAttestation> {
    let parent = std::fs::canonicalize(parent).ok()?;
    let roots = state.cache_history_status().roots?;
    (roots.iter())
        .find(|root| root.canonical_parent() == parent && root.owned_root().exists())
        .cloned()
}
fn draft(window: &PlayerWindow, received: &str, last: Option<&Last>) -> Result<(), &'static str> {
    if window.get_cache_migration_destination().as_str() != received
        || last.is_some_and(|last| last.parent != received)
    {
        return Err(key::MESSAGES_STORAGE_DESTINATION_CHANGED_SUBMIT_CURRENT);
    }
    if received.is_empty()
        || received.len() > 4096
        || received.contains('\0')
        || !PathBuf::from(received).is_absolute()
    {
        return Err(key::MESSAGES_STORAGE_CHOOSE_ABSOLUTE_DESTINATION_PARENT);
    }
    Ok(())
}
pub(in crate::app) fn install_editor(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    applying: &Rc<Cell<bool>>,
    pending: &Pending,
) {
    let editor = Rc::new(Editor {
        window: window.as_weak(),
        state: state.clone(),
        input: input.clone(),
        pending: pending.clone(),
        applying: applying.clone(),
    });
    let handler = editor.clone();
    window.on_cache_migration_move_requested(move |parent, context| {
        handler.act(|state, window| {
            if let Err(message) = draft(window, parent.as_str(), None) {
                failure(state, message);
                return;
            }
            if !rendered_current(state, context.as_str()) {
                failure(state, key::MESSAGES_STORAGE_CACHE_CHANGED_CHOOSE_CURRENT);
                return;
            }
            request(state, parent.to_string(), None);
        })
    });
    let handler = editor.clone();
    window.on_cache_migration_retry_requested(move |parent, operation| {
        handler.act(|state, window| {
            let Some(last) = state.migration_ui.last.clone() else {
                failure(state, key::MESSAGES_STORAGE_NO_CACHE_MOVE_AVAILABLE);
                return;
            };
            if let Err(message) = draft(window, parent.as_str(), Some(&last)) {
                failure(state, message);
                return;
            }
            if !operation_current(state, &last, operation.as_str()) {
                failure(state, key::MESSAGES_STORAGE_MOVE_REQUEST_CHANGED_USE);
                return;
            }
            let status = state.cache_migration_status_ref();
            if status.phase == MigrationPhase::Ready
                && matches!(status.retirement, Retirement::Deferred | Retirement::Failed)
            {
                if !state.cache_migration_ready_owner_is_current() {
                    failure(state, key::MESSAGES_STORAGE_CACHE_CHANGED_EARLIER_CLEANUP);
                    return;
                }
                match state.retry_retiring_cache_root() {
                    Ok(()) => state.migration_ui.notice = None,
                    Err(_) => failure(state, key::MESSAGES_STORAGE_SOURCE_CLEANUP_BUSY_UNAVAILABLE),
                }
            } else if matches!(
                status.phase,
                MigrationPhase::Cancelled | MigrationPhase::Failed
            ) {
                let existing = status.destination.clone();
                if !source_current(state, &last) {
                    failure(state, key::MESSAGES_STORAGE_CACHE_CHANGED_CHOOSE_CURRENT);
                    return;
                }
                if existing.is_none() {
                    failure(state, key::MESSAGES_STORAGE_CHOOSE_DESTINATION_NEW_MOVE);
                    return;
                }
                request(state, last.parent, existing);
            } else {
                failure(state, key::MESSAGES_STORAGE_CACHE_MOVE_BUSY_ALREADY);
            }
        })
    });
    let handler = editor.clone();
    window.on_cache_history_refresh_requested(move || {
        handler.act(|state, _| {
            let result = state.request_cache_history_refresh();
            history_feedback(
                state,
                result,
                key::MESSAGES_STORAGE_REFRESHING_CACHE_HISTORY,
            );
        })
    });
    let handler = editor.clone();
    window.on_cache_history_retry_requested(move |context| {
        handler.act(|state, _| {
            if !rendered_current(state, context.as_str()) {
                state.migration_ui.history_notice =
                    Some(key::MESSAGES_STORAGE_CACHE_CHANGED_CHOOSE_CURRENT.into());
                return;
            }
            if state.cache_history_status().error.is_none() {
                state.migration_ui.history_notice =
                    Some(key::MESSAGES_STORAGE_CURRENT_CACHE_ALREADY_RECORDED.into());
                return;
            }
            let result = state.retry_cache_history_enrollment();
            history_feedback(
                state,
                result,
                key::MESSAGES_STORAGE_RECORDING_CURRENT_CACHE_LOCATION,
            );
        })
    });
    window.on_cache_migration_cancel_requested(move |operation| {
        editor.act(|state, _| {
            let Some(last) = state.migration_ui.last.as_ref() else {
                failure(state, key::MESSAGES_STORAGE_NO_CACHE_MOVE_PENDING);
                return;
            };
            if !operation_current(state, last, operation.as_str()) {
                failure(state, key::MESSAGES_STORAGE_MOVE_REQUEST_CHANGED_USE);
                return;
            }
            if state.cache_migration_run_active() {
                state.cancel_cache_migration();
                failure(state, key::MESSAGES_STORAGE_CANCELLATION_REQUESTED);
            } else {
                failure(state, key::MESSAGES_STORAGE_CACHE_MOVE_ALREADY_SETTLED);
            }
        })
    });
}
fn history_feedback(
    state: &mut State,
    result: Result<(), crate::state_worker::PersistenceSubmitError>,
    accepted: &str,
) {
    use crate::state_worker::PersistenceSubmitError;
    state.migration_ui.history_notice = Some(
        match result {
            Ok(()) => accepted,
            Err(PersistenceSubmitError::Busy) => key::MESSAGES_STORAGE_CACHE_HISTORY_BUSY_TRY,
            Err(PersistenceSubmitError::Closed) => key::MESSAGES_STORAGE_CACHE_HISTORY_CLOSING,
            Err(_) => key::MESSAGES_STORAGE_CACHE_HISTORY_UNAVAILABLE,
        }
        .into(),
    );
}
fn history_summary(state: &State) -> String {
    let status = state.cache_history_status();
    let mut text = if let Some(error) = status.error {
        with(
            key::MESSAGES_STORAGE_CACHE_HISTORY_UNAVAILABLE_BECAUSE,
            &[&error],
        )
    } else if let Some(roots) = status.roots {
        with(key::MESSAGES_STORAGE_SAVED_FOLDERS, &[&roots.len()])
    } else {
        key::MESSAGES_STORAGE_CACHE_HISTORY_NOT_LOADED.into()
    };
    if let Some(ticket) = status.pending_ticket {
        text += " · ";
        text += &with(key::MESSAGES_STORAGE_REQUEST_PENDING, &[&ticket]);
    } else if status.remembered_ticket != 0 {
        text += " · ";
        text += &with(
            key::MESSAGES_STORAGE_LAST_CONFIRMED_ENROLLMENT,
            &[&status.remembered_ticket],
        );
    } else if status.attempted {
        text += " · ";
        text += key::MESSAGES_STORAGE_CURRENT_CACHE_ENROLLMENT_ATTEMPTED;
    } else {
        text += " · ";
        text += key::MESSAGES_STORAGE_NO_CURRENT_CACHE_ENROLLED;
    }
    if let Some(notice) = &state.migration_ui.history_notice {
        format!("{notice} · {text}")
    } else {
        text
    }
}
fn summary(state: &State) -> String {
    let status = state.cache_migration_status_ref();
    let same = state
        .migration_ui
        .last
        .as_ref()
        .is_some_and(|last| last.operation == state.cache_migration_operation_ticket());
    let text = if !same && status.phase != MigrationPhase::Idle {
        key::MESSAGES_STORAGE_ANOTHER_CACHE_MOVE_REPLACED
    } else {
        match status.phase {
            MigrationPhase::Idle => key::MESSAGES_STORAGE_CHOOSE_FOLDER_CACHED_FILES,
            MigrationPhase::Preparing => key::MESSAGES_STORAGE_CHECKING_DESTINATION_FOLDER,
            MigrationPhase::Copying => key::MESSAGES_STORAGE_COPYING_CACHED_FILES,
            MigrationPhase::Copied => key::MESSAGES_STORAGE_CACHED_FILES_COPIED_LOCATION,
            MigrationPhase::Committing => key::MESSAGES_STORAGE_SAVING_COPIED_CACHE_LOCATION,
            MigrationPhase::Committed
            | MigrationPhase::ClosingSource
            | MigrationPhase::SourceExited => {
                key::MESSAGES_STORAGE_SAVED_LOCATION_CONFIRMED_SWITCHING
            }
            MigrationPhase::StartingDestination => {
                key::MESSAGES_STORAGE_CHECKING_STARTING_COPIED_CACHE
            }
            MigrationPhase::Ready if !state.cache_migration_ready_owner_is_current() => {
                key::MESSAGES_STORAGE_CACHE_CHANGED_MOVE_DOES
            }
            MigrationPhase::Ready if state.cache_migration_control_busy() => {
                key::MESSAGES_STORAGE_CLEANING_COPIED_CACHE_FILES
            }
            MigrationPhase::Ready => match status.retirement {
                Retirement::Complete => key::MESSAGES_STORAGE_MOVED,
                Retirement::Deferred if status.cancellation_observed => {
                    key::MESSAGES_STORAGE_MOVED_OLD_COPIES_LEFT
                }
                Retirement::Deferred => key::MESSAGES_STORAGE_MOVED_OLD_COPIES_IN_USE,
                Retirement::Failed => key::MESSAGES_STORAGE_MOVED_OLD_COPIES_NOT_DELETED,
                Retirement::Stale => key::MESSAGES_STORAGE_MOVED_OLD_FOLDER_CHANGED,
                Retirement::None => key::MESSAGES_STORAGE_MOVED_CLEANING_NEXT,
            },
            MigrationPhase::Cancelled => key::MESSAGES_STORAGE_MOVE_STOPPED,
            MigrationPhase::Failed => key::MESSAGES_STORAGE_MOVE_FAILED,
            MigrationPhase::Closed => key::MESSAGES_STORAGE_CACHE_CLOSED,
        }
    };
    let mut text = text.to_owned();
    if matches!(
        status.phase,
        MigrationPhase::Cancelled | MigrationPhase::Failed | MigrationPhase::Closed
    ) && status.preparation_started
    {
        let and = if status.parent_ready_observed {
            key::MESSAGES_STORAGE_AND_NEW_FOLDER_MADE
        } else {
            key::MESSAGES_STORAGE_AND_NEW_FOLDER_BEGUN
        };
        text = with(and, &[&text]);
    }
    if status.history_error.is_some() {
        text = with(key::MESSAGES_STORAGE_AND_HISTORY_NOT_SAVED, &[&text]);
    }
    if let Some(notice) = &state.migration_ui.notice {
        format!("{notice} · {text}")
    } else {
        text
    }
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    let current = owner(state);
    let mut rendered = state.migration_ui.rendered.borrow_mut();
    let unchanged = match (rendered.as_ref(), current) {
        (None, None) => true,
        (Some(old), Some(current)) => old
            .owner
            .upgrade()
            .is_some_and(|old| Arc::ptr_eq(&old, current)),
        _ => false,
    };
    if !unchanged {
        if let Some(next) = state.migration_ui.generation.get().checked_add(1) {
            state.migration_ui.generation.set(next);
            *rendered = current.map(|owner| Rendered {
                owner: Arc::downgrade(owner),
                generation: next,
            });
        } else {
            *rendered = None;
        }
    }
    window.set_cache_migration_context(
        rendered
            .as_ref()
            .map_or_else(String::new, |v| v.generation.to_string())
            .into(),
    );
    let context_available = rendered.is_some();
    drop(rendered);
    let closed = state.shutdown || state.storage_close.is_some();
    let store_ready = state.storage.as_ref().is_some_and(|worker| {
        let status = worker.status();
        status.ready && !status.closed
    });
    let status = state.cache_migration_status_ref();
    let busy = state.cache_migration_control_busy();
    let same = state
        .migration_ui
        .last
        .as_ref()
        .is_some_and(|last| last.operation == state.cache_migration_operation_ticket());
    window.set_cache_migration_enabled(
        !closed
            && store_ready
            && context_available
            && !busy
            && !state.cache_capacity_settings_pending()
            && !matches!(status.retirement, Retirement::Deferred | Retirement::Failed),
    );
    let retry_copy = state
        .migration_ui
        .last
        .as_ref()
        .is_some_and(|last| source_current(state, last))
        && matches!(
            status.phase,
            MigrationPhase::Cancelled | MigrationPhase::Failed
        )
        && status.destination.is_some();
    let retry_cleanup = status.phase == MigrationPhase::Ready
        && matches!(status.retirement, Retirement::Deferred | Retirement::Failed)
        && state.cache_migration_ready_owner_is_current();
    window.set_cache_migration_retry_enabled(
        !closed && same && !busy && (retry_copy || retry_cleanup),
    );
    window
        .set_cache_migration_cancel_enabled(!closed && same && state.cache_migration_run_active());
    window.set_cache_migration_operation(
        state
            .migration_ui
            .last
            .as_ref()
            .filter(|_| same)
            .map_or_else(String::new, |v| v.operation.to_string())
            .into(),
    );
    window.set_cache_migration_retry_destination(
        state
            .migration_ui
            .last
            .as_ref()
            .map_or_else(String::new, |v| v.parent.clone())
            .into(),
    );
    window.set_cache_migration_status(summary(state).into());
    let history_available = state.cache_history_control_admission().is_ok();
    let history = state.cache_history_status();
    window.set_cache_history_refresh_enabled(history_available);
    window.set_cache_history_retry_enabled(
        history_available && context_available && history.attempted && history.error.is_some(),
    );
    window.set_cache_history_status(history_summary(state).into());
    // The destination is a user draft. Polling never rewrites it.
}
