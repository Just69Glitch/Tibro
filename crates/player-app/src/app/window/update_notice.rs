//! Tells about a new version, fetches it when the user wants it, and asks when to start again.
//! The network waits on a thread of its own.
use super::*;
use crate::updates::{Phase, Problem, Progress, Update, Updates, Version, restart_with};
use crate::words::key;
use std::sync::{Arc, Mutex};

/// What the window shows, `update-state` in `player.slint`.
const NOTHING: i32 = 0;
const FOUND: i32 = 1;
const FETCHING: i32 = 2;
const READY: i32 = 3;

enum Told {
    Looked(Result<Option<Update>, Problem>),
    Part(Progress),
    Fetched(Result<Version, Problem>),
}
type Sender = Rc<dyn Fn(Box<dyn FnOnce(&dyn Fn(Told)) + Send>)>;

// Use decimal units like the file details panel. Keep a pair of bytes and units
// together when the surrounding text is right-to-left.
fn amount(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} B"),
        1000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1_000.0),
        1_000_000..1_000_000_000 => format!("{:.2} MB", bytes as f64 / 1_000_000.0),
        _ => format!("{:.2} GB", bytes as f64 / 1_000_000_000.0),
    }
}

fn remaining(seconds: u64) -> String {
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    if minutes >= 60 {
        format!("{}:{:02}:{seconds:02}", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub(super) fn display_progress(window: &PlayerWindow, progress: Progress) {
    window.set_update_phase(match progress.phase {
        Phase::Downloading => 1,
        Phase::Resuming => 2,
        Phase::Verifying => 3,
    });
    window.set_update_part(progress.fraction());
    window.set_update_amount(
        format!(
            "\u{2066}{} / {}\u{2069}",
            amount(progress.bytes),
            amount(progress.total)
        )
        .into(),
    );
    let rate = progress.bytes_per_second;
    window.set_update_speed(if rate > 0 {
        amount(rate).into()
    } else {
        Default::default()
    });
    window.set_update_eta(
        progress
            .seconds_left()
            .map(remaining)
            .unwrap_or_default()
            .into(),
    );
    window.invoke_update_received();
}

fn changes(update: &Update) -> Vec<crate::generated_ui::UpdateChange> {
    let rows = update.changes.iter().map(|change| {
        let (code, _, _) = crate::words::LANGUAGES[crate::words::language()];
        let own = (change.lines.get(code)).or_else(|| change.lines.get("en"));
        let lines: Vec<_> = own
            .into_iter()
            .flatten()
            .map(|line| format!("•  {line}"))
            .collect();
        crate::generated_ui::UpdateChange {
            version: change.version.to_string().into(),
            date: change.date.as_str().into(),
            text: lines.join("\n").into(),
        }
    });
    rows.collect()
}

pub(in crate::app) fn install(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    updates: Option<Updates>,
) {
    let Some(updates) = updates else {
        return;
    };
    window.set_update_possible(true);
    // Checking and fetching are mutually exclusive. Keep the latest snapshot and
    // queue at most one wake-up, even if the window is busy rendering video.
    let told = Arc::new(Mutex::new(None));
    let send: Sender = {
        let (weak, told) = (window.as_weak(), told.clone());
        Rc::new(move |work| {
            let (weak, told) = (weak.clone(), told.clone());
            std::thread::spawn(move || {
                work(&|news| {
                    let previous = told.lock().unwrap_or_else(|e| e.into_inner()).replace(news);
                    if previous.is_none() {
                        let _ = weak.upgrade_in_event_loop(|window| window.invoke_update_told());
                    }
                });
            });
        })
    };
    let found = Rc::new(RefCell::new(None::<Update>));
    // Whether somebody pressed the button and waits for an answer.
    let asked = Rc::new(Cell::new(false));

    let (weak, own, sending, by_hand) = (
        window.as_weak(),
        updates.clone(),
        send.clone(),
        asked.clone(),
    );
    window.on_update_look_requested(move |button| {
        let Some(window) = weak.upgrade() else { return };
        if window.get_update_busy() {
            if button && window.get_update_state() == FETCHING {
                show(&window, true);
            }
            return;
        }
        if !button
            && (!window.get_look_for_updates()
                || window.get_update_state() != NOTHING
                || !own.due(window.get_update_interval()))
        {
            return;
        }
        by_hand.set(button);
        if window.get_update_state() != NOTHING {
            // It is known already.
            show(&window, true);
            return;
        }
        window.set_update_busy(true);
        window.set_update_message("".into());
        let (own, beta) = (own.clone(), window.get_beta_updates());
        sending(Box::new(move |tell| {
            let result = own.look(beta);
            own.checked(result.is_ok());
            tell(Told::Looked(result));
        }));
    });
    let (weak, own, wanted, sending) = (
        window.as_weak(),
        updates.clone(),
        found.clone(),
        send.clone(),
    );
    window.on_update_fetch_requested(move || {
        let (Some(window), Some(update)) = (weak.upgrade(), wanted.borrow().clone()) else {
            return;
        };
        if window.get_update_busy() {
            return;
        }
        window.set_update_busy(true);
        window.set_update_part(0.0);
        window.set_update_phase(0);
        window.set_update_amount(Default::default());
        window.set_update_speed(Default::default());
        window.set_update_eta(Default::default());
        window.invoke_update_received();
        window.set_update_message("".into());
        window.set_update_state(FETCHING);
        let own = own.clone();
        sending(Box::new(move |tell| {
            let done = own.download(&update, |part| tell(Told::Part(part)));
            tell(Told::Fetched(done.map(|()| update.version)));
        }));
    });
    let (weak, own) = (window.as_weak(), updates.clone());
    window.on_update_beta_chosen(move || {
        let Some(window) = weak.upgrade().filter(|w| !w.get_update_busy()) else {
            return;
        };
        let beta = window.get_beta_updates();
        // What was found before may not be what is wanted now.
        if window.get_update_state() == FOUND || (!beta && own.leave_beta()) {
            window.set_update_state(NOTHING);
            window.set_update_strip(false);
            window.set_update_panel_open(false);
        }
        window.set_update_message("".into());
        if beta {
            window.invoke_update_look_requested(true);
        }
    });
    let (weak, film) = (window.as_weak(), state.clone());
    window.on_update_restart_requested(move || {
        let film = film.borrow().target.as_ref().map(|t| t.path().into());
        restart_with(film.into_iter().collect());
        if let Some(window) = weak.upgrade() {
            window.invoke_close_requested();
        }
    });

    let (weak, own) = (window.as_weak(), updates.clone());
    window.on_update_told(move || {
        let Some(window) = weak.upgrade() else { return };
        let news = std::mem::take(&mut *told.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(news) = news {
            match news {
                Told::Part(part) => display_progress(&window, part),
                Told::Looked(Ok(Some(update))) => {
                    window.set_update_busy(false);
                    // One that did not start here is not offered again, only on request.
                    if !asked.get() && own.refused(update.version) {
                        return;
                    }
                    let rows = changes(&update);
                    window.set_update_changes(slint::ModelRc::new(slint::VecModel::from(rows)));
                    window.set_update_version(update.version.to_string().into());
                    window.set_update_state(FOUND);
                    *found.borrow_mut() = Some(update);
                    show(&window, asked.get());
                }
                Told::Looked(Ok(None)) => {
                    window.set_update_busy(false);
                    window.set_update_message(key::UPDATE_UP_TO_DATE.into());
                }
                Told::Looked(Err(problem)) => {
                    window.set_update_busy(false);
                    // Nobody asked, so nobody needs to hear that there is no internet.
                    if asked.get() {
                        window.set_update_message(problem.sentence().into());
                    }
                }
                Told::Fetched(Ok(_)) => {
                    window.set_update_busy(false);
                    window.set_update_state(READY);
                    show(&window, window.get_update_panel_open());
                }
                Told::Fetched(Err(problem)) => {
                    window.set_update_busy(false);
                    window.set_update_state(FOUND);
                    window.set_update_message(problem.sentence().into());
                    window.set_update_strip(!window.get_update_panel_open());
                }
            }
        }
    });

    // The first pictures of a film come first.
    let weak = window.as_weak();
    slint::Timer::single_shot(Duration::from_secs(2), move || {
        updates.started();
        slint::Timer::single_shot(Duration::from_secs(6), move || {
            if let Some(window) = weak.upgrade() {
                window.invoke_update_look_requested(false);
            }
        });
    });
}

pub(super) fn deciding(window: &PlayerWindow) -> bool {
    window.get_update_panel_open() && window.get_update_state() == FOUND
}

/// Opens the panel, or only a small notice while a film runs.
fn show(window: &PlayerWindow, asked: bool) {
    let runs = window.get_has_media() && !window.get_paused();
    window.set_update_strip(runs && !asked);
    if asked {
        window.invoke_settings_requested(false);
    }
    if asked || !runs {
        window.set_update_panel_open(true);
    }
}
