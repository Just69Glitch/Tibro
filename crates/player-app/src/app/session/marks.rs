//! Chapters of the film, and the marks that the user makes in it. The file itself never changes.
use super::*;
use crate::words::{key, with};
use player_engine::chapters::Chapter;
use player_state::{MARK_ICONS, MAX_MARK_NAME, Mark, Marks, SourceIdentity, USUAL_MARK_COLORS};

/// So long after the start of a chapter "previous" still means the one before.
const JUST_BEGUN: u64 = 3000;
/// Two marks this close are one.
const SAME_PLACE: u64 = 500;

#[derive(Default)]
pub(in crate::app) struct FilmMarks {
    own: Marks,
    /// What the file has.
    chapters: Vec<Chapter>,
    /// Waits until the saving thread has room.
    unsaved: Option<(SourceIdentity, Marks)>,
    /// Those from the file have no place in `own`.
    shown: Vec<(Mark, Option<usize>)>,
    duration: Duration,
    /// The colour and the shape chosen last.
    color: Option<[u8; 3]>,
    icon: Option<u8>,
    /// What the settings offer.
    offered: (Vec<[u8; 3]>, Vec<u8>),
    failed: Option<String>,
    changed: bool,
}

fn together(chapters: &[Chapter], own: &Marks) -> Vec<(Mark, Option<usize>)> {
    let chapters = chapters.iter().filter(|_| !own.chapters_edited);
    let chapters = chapters.map(|chapter| {
        let (at_ms, name) = (chapter.at_ms, chapter.name.clone());
        let mark = Mark {
            at_ms,
            name,
            ..Mark::default()
        };
        (mark, None)
    });
    let own = own.list.iter().cloned().zip((0..).map(Some));
    let mut all: Vec<_> = chapters.chain(own).collect();
    all.sort_by_key(|(mark, _)| mark.at_ms);
    all
}
/// The chapter that comes next, or the one to go back to.
fn neighbour(shown: &[(Mark, Option<usize>)], at: u64, forward: bool) -> Option<u64> {
    let mut places = shown.iter().map(|(mark, _)| mark.at_ms);
    if forward {
        places.find(|place| *place > at)
    } else {
        let before = places.rfind(|place| place.saturating_add(JUST_BEGUN) <= at);
        before.or((!shown.is_empty()).then_some(0))
    }
}
fn clean(name: &str) -> String {
    let mut name = name.replace(char::is_control, " ").trim().to_owned();
    while name.len() > MAX_MARK_NAME {
        name.pop();
    }
    name
}

impl FilmMarks {
    pub fn loaded(&mut self, own: Marks) {
        self.own = own;
        self.changed = true;
    }
    pub fn forget(&mut self) {
        self.unsaved = None;
        self.loaded(Marks::default());
    }
    pub fn choices(&mut self, colors: Vec<[u8; 3]>, icons: Vec<u8>) {
        self.offered = (colors, icons);
    }
    /// How a new mark looks.
    fn next_look(&self) -> ([u8; 3], u8) {
        let (colors, icons) = &self.offered;
        let color = self.color.filter(|color| colors.contains(color));
        let icon = self.icon.filter(|icon| icons.contains(icon));
        (
            (color.or(colors.first().copied())).unwrap_or(USUAL_MARK_COLORS[0]),
            icon.or(icons.first().copied()).unwrap_or(0),
        )
    }
    /// The name for a place under the mouse: a mark right there, or the chapter it is in.
    fn name_at(&self, part: f64) -> Option<&Mark> {
        let at = self.duration.mul_f64(part.clamp(0.0, 1.0)).as_millis() as u64;
        let near = (self.duration.as_millis() as u64) / 150;
        let marks = || self.shown.iter().map(|(mark, _)| mark);
        (marks().filter(|mark| mark.color.is_some() && mark.at_ms.abs_diff(at) <= near))
            .min_by_key(|mark| mark.at_ms.abs_diff(at))
            .or_else(|| marks().rfind(|mark| mark.color.is_none() && mark.at_ms <= at))
            .filter(|mark| !mark.name.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) enum MarkEdit {
    Name(String),
    Color([u8; 3]),
    Chapter(bool),
    Icon(u8),
    /// To where the film is now.
    Here,
    Delete,
}

impl State {
    fn place_now(&self) -> Option<(u64, Duration)> {
        let timeline = self.snapshot.as_ref()?.timeline.as_ref()?;
        let position = (self.optimistic_seek).map_or(timeline.position, |(_, target)| target);
        Some((position.as_millis() as u64, timeline.duration?))
    }
    fn marks_changed(&mut self) {
        self.marks.own.list.sort_by_key(|mark| mark.at_ms);
        self.marks.changed = true;
        let film = (self.snapshot.as_ref()).and_then(|s| s.source_identity.clone());
        self.marks.unsaved = film.map(|film| (film, self.marks.own.clone()));
        // Another try may say something again.
        self.marks.failed = None;
        self.save_marks();
    }
    /// Whether nothing waits any more.
    pub(in crate::app) fn save_marks(&mut self) -> bool {
        use crate::state_worker::PersistenceSubmitError::Busy;
        let (Some((film, marks)), Some(worker)) = (&self.marks.unsaved, &self.storage) else {
            return true;
        };
        if worker.save_marks(film.clone(), marks.clone()) == Err(Busy) {
            return false;
        }
        self.marks.unsaved = None;
        true
    }
    pub(in crate::app) fn add_mark(&mut self) -> bool {
        let Some((at_ms, _)) = self.place_now().filter(|_| self.ready()) else {
            return false;
        };
        let (color, icon) = self.marks.next_look();
        let marks = &mut self.marks.own;
        let there = |mark: &Mark| mark.color.is_some() && mark.at_ms.abs_diff(at_ms) < SAME_PLACE;
        if marks.list.len() < player_state::MAX_MARKS && !marks.list.iter().any(there) {
            marks.list.push(Mark {
                at_ms,
                color: Some(color),
                icon,
                ..Mark::default()
            });
            self.marks_changed();
        }
        true
    }
    /// By its row in the list that is shown.
    pub(in crate::app) fn edit_mark(&mut self, row: usize, edit: MarkEdit) {
        let Some((_, own)) = self.marks.shown.get(row).cloned() else {
            return;
        };
        let place = own.unwrap_or_else(|| {
            // From now on the player keeps the chapters of this film.
            let all = self.marks.shown.iter().map(|(mark, _)| mark.clone());
            self.marks.own = Marks {
                list: all.collect(),
                chapters_edited: true,
            };
            row
        });
        let (now, look) = (self.place_now(), self.marks.next_look());
        let Some(mark) = self.marks.own.list.get_mut(place) else {
            return;
        };
        match edit {
            MarkEdit::Name(name) => mark.name = clean(&name),
            MarkEdit::Color(color) => {
                mark.color = Some(color);
                self.marks.color = mark.color;
            }
            MarkEdit::Chapter(true) => mark.color = None,
            MarkEdit::Chapter(false) => (mark.color, mark.icon) = (Some(look.0), look.1),
            MarkEdit::Icon(icon) => {
                mark.icon = icon.min(MARK_ICONS - 1);
                self.marks.icon = Some(mark.icon);
            }
            MarkEdit::Here => mark.at_ms = now.map_or(mark.at_ms, |(at, _)| at),
            MarkEdit::Delete => {
                self.marks.own.list.remove(place);
            }
        }
        self.marks_changed();
    }
    /// The chapters are again what the file says. Marks stay.
    pub(in crate::app) fn restore_chapters(&mut self) {
        self.marks.own.list.retain(|mark| mark.color.is_some());
        self.marks.own.chapters_edited = false;
        self.marks_changed();
    }
    pub(in crate::app) fn seek_mark(&mut self, row: usize) {
        if let (Some((mark, _)), Some((_, duration))) =
            (self.marks.shown.get(row), self.place_now())
        {
            let target = Duration::from_millis(mark.at_ms).min(duration);
            self.request_seek(target, duration);
        }
    }
    pub(in crate::app) fn step_chapter(&mut self, forward: bool) -> bool {
        let Some((at, duration)) = self.place_now() else {
            return false;
        };
        match neighbour(&self.marks.shown, at, forward) {
            Some(at) => self.request_seek(Duration::from_millis(at).min(duration), duration),
            None => true,
        }
    }
    /// Takes in what the film and the disk told since the last turn.
    pub(in crate::app) fn follow_marks(&mut self) {
        self.save_marks();
        if let Some(error) = self
            .storage
            .as_ref()
            .and_then(|worker| worker.marks_error())
            && self.marks.failed.as_ref() != Some(&error)
        {
            self.error = Some(with(key::MESSAGES_PLAYBACK_MARKS_NOT_SAVED, &[&error]));
            self.marks.failed = Some(error);
        }
        let native = (self.snapshot.as_ref()).and_then(|s| s.native.as_ref());
        let told = native.map_or(&[][..], |native| &native.chapters);
        let told = match told {
            [] => &self.audio_names.chapters,
            told => told,
        };
        if self.marks.chapters != told {
            self.marks.chapters = told.to_vec();
            self.marks.changed = true;
        }
        let duration = self.place_now().map(|(_, duration)| duration);
        let duration = duration.unwrap_or_default();
        if self.marks.duration != duration {
            self.marks.duration = duration;
            self.marks.changed = true;
        }
    }
}

fn time(ms: u64) -> String {
    let (hours, minutes, seconds) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60);
    match hours {
        0 => format!("{minutes}:{seconds:02}"),
        _ => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}
pub(in crate::app) fn show(window: &PlayerWindow, state: &mut State) {
    let marks = &mut state.marks;
    if std::mem::take(&mut marks.changed) {
        marks.shown = together(&marks.chapters, &marks.own);
        let long = marks.duration.as_millis().max(1) as f64;
        let mut chapters = 0;
        let rows = marks.shown.iter().map(|(mark, _)| {
            chapters += i32::from(mark.color.is_none());
            crate::generated_ui::MarkRow {
                at: (mark.at_ms as f64 / long).min(1.0) as f32,
                time: time(mark.at_ms).into(),
                name: mark.name.as_str().into(),
                color: interface::paint(mark.color.unwrap_or_default()),
                icon: mark.icon.into(),
                chapter: if mark.color.is_none() { chapters } else { 0 },
            }
        });
        let rows = interface::show_rows(window.get_marks(), rows.collect(), |_| {
            window.set_mark_editing(-1);
        });
        window.set_marks(rows);
        window.set_chapters_edited(marks.own.chapters_edited);
    }
    let at = state.place_now().map_or(0, |(at, _)| at);
    let shown = &state.marks.shown;
    let now = shown.partition_point(|(mark, _)| mark.at_ms <= at) as i32 - 1;
    if window.get_mark_now() != now {
        window.set_mark_now(now);
    }
}
pub(in crate::app) fn install(window: &PlayerWindow, state: &Rc<RefCell<State>>) {
    let told = state.clone();
    window.on_mark_name(move |part| {
        // Slint can ask while the state is being changed; the mouse asks again.
        let Ok(state) = told.try_borrow() else {
            return Default::default();
        };
        let mark = state.marks.name_at(part.into());
        mark.map_or("", |mark| &mark.name).into()
    });
    let told = state.clone();
    window.on_mark_add_requested(move || {
        told.borrow_mut().add_mark();
    });
    let told = state.clone();
    window.on_chapters_restore_requested(move || told.borrow_mut().restore_chapters());
    let told = state.clone();
    window.on_mark_seek_requested(move |row| told.borrow_mut().seek_mark(row as usize));
    let edit = |edit: fn(slint::SharedString, i32) -> MarkEdit| {
        let told = state.clone();
        move |row: i32, name, color| told.borrow_mut().edit_mark(row as usize, edit(name, color))
    };
    let named = edit(|name, _| MarkEdit::Name(name.into()));
    window.on_mark_name_requested(move |row, name| named(row, name, 0));
    let colored = state.clone();
    window.on_mark_color_requested(move |row, color| {
        let color = MarkEdit::Color([color.red(), color.green(), color.blue()]);
        colored.borrow_mut().edit_mark(row as usize, color);
    });
    let kind = edit(|_, chapter| MarkEdit::Chapter(chapter != 0));
    window.on_mark_kind_requested(move |row, chapter| {
        kind(row, Default::default(), chapter.into());
    });
    let shaped = edit(|_, icon| MarkEdit::Icon(icon as u8));
    window.on_mark_icon_requested(move |row, icon| shaped(row, Default::default(), icon));
    let moved = edit(|_, _| MarkEdit::Here);
    window.on_mark_move_requested(move |row| moved(row, Default::default(), 0));
    let deleted = edit(|_, _| MarkEdit::Delete);
    window.on_mark_delete_requested(move |row| deleted(row, Default::default(), 0));
}
