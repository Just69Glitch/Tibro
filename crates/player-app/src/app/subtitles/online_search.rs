//! The search for subtitles in the subtitle popup. The questions wait on a thread of their own;
//! their answers come back to the window's thread.
use super::*;
use crate::online_subtitles::{Database, Found, Problem, save};
use crate::words::{key, say, with};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

type Work = Box<dyn FnOnce() -> Answer + Send>;
#[derive(Debug)]
enum Answer {
    /// With the film that was meant.
    Rows(Result<(String, Vec<Found>), Problem>),
    File(Result<PathBuf, Problem>),
}

/// The list that the last search gave.
#[derive(Default)]
struct Listed {
    film: Option<PathBuf>,
    rows: Vec<Found>,
}

/// A film that is no longer open gets nothing: neither a list nor a file.
fn fits(asked: Option<&Path>, open: Option<&Path>) -> bool {
    asked.is_none() || asked == open
}

fn detail(row: &Found) -> String {
    let mut parts = vec![row.language.to_uppercase()];
    let marks = [
        (row.exact, key::SUBTITLES_SEARCH_MADE_FOR_THIS_FILE),
        (row.hearing_impaired, key::SUBTITLES_SEARCH_HARD_OF_HEARING),
        (row.by_machine, key::SUBTITLES_SEARCH_MADE_BY_A_MACHINE),
    ];
    for (_, text) in marks.into_iter().filter(|(set, _)| *set) {
        parts.push(say(text));
    }
    parts.join(" · ")
}

pub(in crate::app) fn install(window: &PlayerWindow, state: &Rc<RefCell<State>>, folder: PathBuf) {
    let answers = Arc::new(Mutex::new(None::<(Option<PathBuf>, Answer)>));
    let rows = Rc::new(RefCell::new(Listed::default()));
    let open = {
        let state = state.clone();
        move || state.borrow().target.as_ref().map(|t| t.path().to_owned())
    };

    // One question at a time: the window offers no second one while this one runs.
    let ask = {
        let (weak, answers) = (window.as_weak(), answers.clone());
        Rc::new(move |film: Option<PathBuf>, work: Work| {
            let Some(window) = weak.upgrade().filter(|w| !w.get_online_busy()) else {
                return;
            };
            window.set_online_busy(true);
            window.set_online_message("".into());
            let (weak, answers) = (weak.clone(), answers.clone());
            std::thread::spawn(move || {
                let answer = work();
                *answers.lock().unwrap_or_else(|e| e.into_inner()) = Some((film, answer));
                let _ = weak.upgrade_in_event_loop(|window| window.invoke_online_answered());
            });
        })
    };

    let (asking, film) = (ask.clone(), open.clone());
    window.on_online_search_requested(move |typed, code| {
        if let Some(film) = film() {
            let wanted = film.clone();
            let work = move || Answer::Rows(Database::new().search(&wanted, &typed, &code));
            asking(Some(film), Box::new(work));
        }
    });
    let (film, listed) = (open.clone(), rows.clone());
    window.on_online_chosen(move |index| {
        let listed = listed.borrow();
        let Some(row) = listed.rows.get(index.max(0) as usize).cloned() else {
            return;
        };
        if let Some(film) = film().filter(|film| listed.film.as_ref() == Some(film)) {
            let (beside, folder) = (film.clone(), folder.clone());
            let work = move || {
                let text = Database::new().download(&row.link);
                Answer::File(text.and_then(|text| save(&beside, &row.language, &text, &folder)))
            };
            ask(Some(film), Box::new(work));
        }
    });

    let weak = window.as_weak();
    window.on_online_answered(move || {
        let answer = answers.lock().unwrap_or_else(|e| e.into_inner()).take();
        let (Some(window), Some((film, answer))) = (weak.upgrade(), answer) else {
            return;
        };
        window.set_online_busy(false);
        if !fits(film.as_deref(), open().as_deref()) {
            return;
        }
        let told = match answer {
            Answer::Rows(Ok((name, found))) => {
                let shown = found.iter().map(|row| crate::OnlineSubtitleRow {
                    name: row.name.as_str().into(),
                    detail: detail(row).into(),
                });
                window.set_online_rows(slint::ModelRc::new(slint::VecModel::from_iter(shown)));
                let none = found.is_empty();
                *rows.borrow_mut() = Listed { film, rows: found };
                match none {
                    true => with(key::SUBTITLES_SEARCH_NONE_FOUND, &[&name]),
                    false => with(key::SUBTITLES_SEARCH_FOUND, &[&name]),
                }
            }
            Answer::File(Ok(path)) => {
                let file = path.to_string_lossy().into_owned();
                // They would lie on top of others that are on. Those stay in the list.
                window.invoke_subtitle_none_requested();
                window.invoke_files_given(interface::names(&[file]), false, false);
                key::SUBTITLES_SEARCH_ADDED.into()
            }
            Answer::Rows(Err(p)) | Answer::File(Err(p)) => p.sentence().into(),
        };
        window.set_online_message(told.as_str().into());
    });
}
