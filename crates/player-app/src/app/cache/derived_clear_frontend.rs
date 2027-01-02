//! Minimal operational controls on the existing diagnostic settings surface.
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::{key, with};
use player_cache::{Category, ClearScope};
use player_core::jobs::CancelDisposition;
use player_state::SourceIdentity;
use player_thumbnails::client::ClearOutcomeResult;

#[derive(Default)]
pub(in crate::app) struct Settings {
    pub(in crate::app) latest: Option<(u64, i32)>,
    pub(in crate::app) owner: Option<std::sync::Weak<()>>,
    pub(in crate::app) notice: Option<String>,
    /// The disk is asked on a thread of its own: a drive in the network can take long.
    looking: Option<std::sync::mpsc::Receiver<Vec<SourceIdentity>>>,
}

/// Of the player's own choices, after those of the buttons for one kind.
const ONE_FILM: i32 = 5;
const GONE: i32 = 6;

/// The film was deleted, moved or changed, so nothing finds these files again. A drive that is
/// not there says nothing about its films.
fn is_gone(source: &SourceIdentity) -> bool {
    match source.check_fresh() {
        Err(player_state::Error::StaleSource(_)) => true,
        Err(player_state::Error::MissingSource(_)) => {
            player_state::drive_is_there(std::path::Path::new(&source.canonical_path))
        }
        _ => false,
    }
}
fn start(state: &mut State, scope: ClearScope, choice: i32) {
    let owner = state
        .thumbnails
        .as_ref()
        .map(|bridge| Arc::downgrade(bridge.cache_owner_token()));
    let settings = match state.request_derived_cache_clear(scope) {
        Ok(fence) => Settings {
            latest: Some((fence, choice)),
            owner,
            ..Default::default()
        },
        Err(error) => Settings {
            notice: Some(with(
                key::MESSAGES_STORAGE_CACHE_CLEAR_COULD_NOT,
                &[&format_args!("{:?}", error)],
            )),
            ..std::mem::take(&mut state.derived_clear_ui)
        },
    };
    state.derived_clear_ui = settings;
}
/// The files of one film, or of every film that is gone.
fn delete_films(state: &mut State, path: &str) {
    let Some(bridge) = &state.thumbnails else {
        return;
    };
    let sources = bridge.prepared_media().0.into_iter().map(|(film, _)| film);
    if !path.is_empty() {
        let film = sources.filter(|film| film.canonical_path == path);
        let film = film.collect::<Vec<_>>();
        if !film.is_empty() {
            start(state, ClearScope::Sources(film.into()), ONE_FILM);
        }
    } else if state.derived_clear_ui.looking.is_none() {
        let sources = sources.collect::<Vec<_>>();
        let (send, looking) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(sources.into_iter().filter(is_gone).collect());
        });
        state.derived_clear_ui.looking = Some(looking);
        state.derived_clear_ui.notice = Some(key::MESSAGES_STORAGE_LOOKING_FILMS.into());
    }
}
/// The prepared files of the open film, or of all. Its previews stop until it is opened again;
/// otherwise the first one would be made and kept again at once. False if it could not start.
pub(in crate::app) fn forget_files(state: &mut State, all: bool) -> bool {
    let film = (state.snapshot.as_ref()).and_then(|s| s.source_identity.clone());
    let (scope, choice) = match film {
        _ if all => (ClearScope::All, 4),
        Some(film) => (ClearScope::Sources(vec![film].into()), 3),
        None => return false,
    };
    if state.prune_idle_admission().is_err() {
        return false;
    }
    if let Some(bridge) = &mut state.thumbnails {
        let _ = bridge.invalidate_source();
        state.thumbnail_clear_all = true;
    }
    start(state, scope, choice);
    state.derived_clear_ui.notice.is_none()
}
/// Goes on when the disk has answered.
pub(in crate::app) fn step(state: &mut State) {
    let Some(looking) = &state.derived_clear_ui.looking else {
        return;
    };
    let gone = match looking.try_recv() {
        Ok(gone) => gone,
        Err(std::sync::mpsc::TryRecvError::Empty) => return,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => Vec::new(),
    };
    state.derived_clear_ui.looking = None;
    state.derived_clear_ui.notice = None;
    if gone.is_empty() {
        state.derived_clear_ui.latest = None;
        state.derived_clear_ui.notice = Some(key::MESSAGES_STORAGE_ALL_FILMS_STILL_THERE.into());
    } else {
        start(state, ClearScope::Sources(gone.into()), GONE);
    }
}

fn label(choice: i32) -> &'static str {
    match choice {
        0 => key::MESSAGES_STORAGE_PREPARED_MEDIA,
        1 => key::MESSAGES_STORAGE_THUMBNAILS,
        2 => key::MESSAGES_STORAGE_FONTS,
        3 => key::MESSAGES_STORAGE_REQUESTED_MEDIA,
        4 => key::MESSAGES_STORAGE_ALL_DERIVED_CACHE_AT,
        ONE_FILM => key::MESSAGES_STORAGE_THIS_FILM,
        GONE => key::MESSAGES_STORAGE_FILMS_GONE,
        _ => key::MESSAGES_STORAGE_CACHE,
    }
}
fn scope(state: &State, choice: i32) -> Result<ClearScope, &'static str> {
    match choice {
        0 => Ok(ClearScope::Category(Category::Preparation)),
        1 => Ok(ClearScope::Category(Category::Thumbnail)),
        2 => Ok(ClearScope::Category(Category::Font)),
        3 => state
            .thumbnails
            .as_ref()
            .and_then(|bridge| bridge.binding())
            .map(|binding| ClearScope::Media(binding.source.clone()))
            .ok_or(key::MESSAGES_STORAGE_OPEN_MEDIA_BEFORE_CHOOSING),
        4 => Ok(ClearScope::All),
        _ => Err(key::MESSAGES_STORAGE_CHOOSE_VALID_CACHE_CATEGORY),
    }
}
fn same_owner(state: &State) -> bool {
    state
        .derived_clear_ui
        .owner
        .as_ref()
        .and_then(std::sync::Weak::upgrade)
        .is_some_and(|expected| {
            state
                .thumbnails
                .as_ref()
                .is_some_and(|bridge| Arc::ptr_eq(&expected, bridge.cache_owner_token()))
        })
}
/// Revalidate after pending shortcuts have run, even if the window still shows the old film.
fn film_action(state: &mut State, expected: &str, forget: bool) {
    let Some((session, source)) = state.processing_active() else {
        return;
    };
    if session.0.to_string() != expected || state.prune_idle_admission().is_err() {
        return;
    }
    if forget {
        forget_saved(state, false);
    } else {
        let scope = ClearScope::Media(source.clone());
        start(state, scope, 3);
    }
}
fn forget_saved(state: &mut State, all: bool) {
    let done = state.forget(all);
    let notice = if done && forget_files(state, all) {
        key::MESSAGES_STORAGE_FORGOTTEN
    } else {
        key::MESSAGES_STORAGE_DID_NOT_WORK_TRY
    };
    state.derived_clear_ui.notice = Some(notice.into());
}
pub(in crate::app) fn install_editor(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    applying: &Rc<Cell<bool>>,
    pending: &Pending,
) {
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_film_action_requested(move |session, forget| {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            film_action(&mut state, &session, forget);
            finish(&weak, &mut state, results);
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_derived_cache_clear_requested(move |choice| {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            if !state.shutdown {
                match scope(&state, choice) {
                    Ok(scope) => start(&mut state, scope, choice),
                    Err(message) => state.derived_clear_ui.notice = Some(message.into()),
                }
            }
            finish(&weak, &mut state, results);
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_storage_film_delete_requested(move |path| {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            if !state.shutdown {
                delete_films(&mut state, &path);
            }
            finish(&weak, &mut state, results);
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_forget_requested(move |all| {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            if !state.shutdown {
                forget_saved(&mut state, all);
            }
            finish(&weak, &mut state, results);
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_derived_cache_cancel_requested(move || {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            if !state.shutdown {
                state.derived_clear_ui.notice = Some(
                    if !same_owner(&state) && state.derived_clear_ui.latest.is_some() {
                        key::MESSAGES_STORAGE_CACHE_LOCATION_CHANGED_EARLIER.into()
                    } else if let Some((fence, _)) = state.derived_clear_ui.latest {
                        match state.cancel_derived_cache_clear(fence) {
                            CancelDisposition::Accepted | CancelDisposition::AlreadyRequested => {
                                key::MESSAGES_STORAGE_CANCELLATION_REQUESTED_REMOVAL_ALREADY.into()
                            }
                            CancelDisposition::TooLate => {
                                key::MESSAGES_STORAGE_CLEAR_PASSED_CANCELLABLE_STEP.into()
                            }
                            CancelDisposition::Terminal | CancelDisposition::Unknown => {
                                key::MESSAGES_STORAGE_CLEAR_ALREADY_SETTLED.into()
                            }
                        }
                    } else {
                        key::MESSAGES_STORAGE_NO_CLEAR_REQUEST_PENDING.into()
                    },
                );
            }
            finish(&weak, &mut state, results);
        });
    }
}
fn finish(
    window: &slint::Weak<PlayerWindow>,
    state: &mut State,
    results: Vec<crate::shortcut_command::DispatchResult>,
) {
    if let Some(window) = window.upgrade() {
        for result in results {
            super::shortcut_frontend::effect(&window, result, state);
        }
        state.flush_thumbnail_invalidations(&window);
    }
}
fn summary(state: &State) -> String {
    let Some((fence, choice)) = state.derived_clear_ui.latest else {
        return state
            .derived_clear_ui
            .notice
            .clone()
            .unwrap_or_else(|| key::MESSAGES_STORAGE_SELECT_CACHE_CATEGORY.into());
    };
    if !same_owner(state) {
        return key::MESSAGES_STORAGE_CACHE_LOCATION_CHANGED_EARLIER_CLEAR.into();
    }
    let outcome = state.cache_control_diagnostics_observation().map_or_else(
        || key::MESSAGES_STORAGE_CACHE_OUTCOME_UNAVAILABLE.into(),
        |observation| {
            if observation.clear_pending && observation.cache_fence == fence {
                return with(key::MESSAGES_STORAGE_CLEARING, &[&label(choice)]);
            }
            match observation
                .latest_clear
                .filter(|report| report.cache_fence == fence)
                .map(|report| report.result)
            {
                Some(ClearOutcomeResult::Finished(report)) => with(
                    if report.cancelled {
                        key::MESSAGES_STORAGE_CLEARED_UNTIL_STOPPED
                    } else {
                        key::MESSAGES_STORAGE_CLEARED
                    },
                    &[
                        &label(choice),
                        &report.invalidated_ready_entries,
                        &report.cleanup.removals.deferred_active_lease,
                        &report.cleanup.removals.failed,
                    ],
                ),
                Some(ClearOutcomeResult::Failed { .. }) => with(
                    key::MESSAGES_STORAGE_CLEAR_COULD_NOT_FINISH,
                    &[&label(choice)],
                ),
                None => with(
                    key::MESSAGES_STORAGE_REQUESTS_RESULT_NOT_AVAILABLE,
                    &[&label(choice)],
                ),
            }
        },
    );
    state
        .derived_clear_ui
        .notice
        .as_ref()
        .map_or_else(|| outcome.clone(), |notice| format!("{notice} · {outcome}"))
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    window.set_derived_cache_controls_enabled(state.prune_idle_admission().is_ok());
    let cancellable = !state.shutdown
        && same_owner(state)
        && state.derived_clear_ui.latest.is_some_and(|(fence, _)| {
            state
                .cache_control_diagnostics_observation()
                .is_some_and(|o| o.clear_pending && o.cache_fence == fence)
        });
    window.set_derived_cache_cancel_enabled(cancellable);
    window.set_derived_cache_status(summary(state).into());
    // The selected scope is a draft. Polling never rewrites it.
}
