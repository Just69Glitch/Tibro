//! Playlist controls, playback state and the visible page of posters.
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::PlaylistPlayback;
use crate::playback_playlist::{DetailsStatus, PlaylistDetails};
use crate::words::{key, with};
use player_state::{
    ItemId,
    playlist::{AppendItem, Direction, EntryToken, Readiness, SortKey},
};
use slint::Model;

#[derive(Default)]
pub(in crate::app) struct Settings {
    pub(in crate::app) open: bool,
    /// In its own window. `open` holds then too.
    pub(in crate::app) apart: bool,
    start: usize,
    tokens: Vec<(String, EntryToken)>,
    pub(in crate::app) invalidated: bool,
    pub(in crate::app) queued_current_hidden: bool,
    sync_key: Option<(u64, u64, usize, bool)>,
    pub(super) publish_key: Option<(u64, u64, u64, u64, usize)>,
    /// The key and the text of the entry whose details are open.
    more: (String, String),
}
/// What the file says about itself. Without words, so it needs no translation.
fn details_text(details: &PlaylistDetails) -> String {
    if let DetailsStatus::Failed(message) = &details.status {
        return message.clone();
    }
    let mut lines = Vec::new();
    let folder = details.target.path().parent();
    lines.extend(folder.map(|folder| folder.display().to_string()));
    let Some(technical) = &details.technical else {
        lines.push("…".into());
        return lines.join("\n");
    };
    for track in &technical.info.tracks {
        let picture = (track.kind == TrackKind::Video)
            .then(|| {
                technical
                    .video
                    .iter()
                    .find(|video| video.track_id == track.id)
            })
            .flatten();
        let mut parts = vec![track_names::audio(track, None)];
        if let Some(video) = picture {
            parts.extend(video.dimensions.map(|(w, h)| format!("{w} × {h}")));
            parts.extend(
                video
                    .nominal_fps
                    .and_then(fps)
                    .map(|fps| format!("{fps} fps")),
            );
        }
        parts.push(track.codec.clone());
        parts.retain(|part| !part.is_empty());
        lines.push(parts.join(" · "));
    }
    lines.join("\n")
}
/// Two places at most: 23.98, but 120.
pub(in crate::app) fn fps((pictures, seconds): (u32, u32)) -> Option<String> {
    let fps = f64::from(pictures) / f64::from(seconds);
    (seconds > 0).then(|| ((fps * 100.0).round() / 100.0).to_string())
}
pub(in crate::app) fn size_text(bytes: u64) -> String {
    let mb = bytes as f64 / 1_000_000.0;
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0)
    } else if bytes != 0 && mb < 1.0 {
        format!("{} KB", bytes.div_ceil(1000))
    } else {
        format!("{mb:.1} MB")
    }
}
fn token_key(token: &EntryToken) -> String {
    format!(
        "{}:{}:{}",
        token.id().0.len(),
        token.id().0,
        token.generation()
    )
}
fn token(state: &State, key: &str) -> Option<EntryToken> {
    state
        .playlist_view
        .tokens
        .iter()
        .find(|(stored, _)| stored == key)
        .map(|(_, token)| token.clone())
        .filter(|token| {
            state
                .playlist
                .as_ref()
                .and_then(|runtime| runtime.playlist().token(token.id()))
                .as_ref()
                == Some(token)
        })
}
fn command(
    state: &Rc<RefCell<State>>,
    input: &Input,
    pending: &Pending,
    applying: &Cell<bool>,
    window: &slint::Weak<PlayerWindow>,
    make: impl FnOnce(&mut State) -> Option<PlaylistCommand>,
) {
    if applying.get() {
        return;
    }
    let mut state = state.borrow_mut();
    let results = pending.drain(&mut state, input, true);
    if !state.shutdown
        && let Some(command) = make(&mut state)
    {
        state.intent(Intent::Playlist(command));
    }
    if let Some(window) = window.upgrade() {
        for result in results {
            shortcut_frontend::effect(&window, result, &mut state);
        }
        state.flush_thumbnail_invalidations(&window);
        display(&window, &mut state);
    }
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
        window.on_playlist_append_requested(move |id, path, name| {
            command(&state, &input, &pending, &applying, &weak, |_| {
                Some(PlaylistCommand::Append(vec![AppendItem {
                    id: ItemId(id.to_string()),
                    path: PathBuf::from(path.as_str()),
                    name: (!name.is_empty()).then(|| name.to_string()),
                }]))
            })
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_select_requested(move |key| {
            command(
                &state,
                &input,
                &pending,
                &applying,
                &weak,
                |state| match token(state, key.as_str()) {
                    Some(token) => Some(PlaylistCommand::Select(token)),
                    None => {
                        state.playlist_error =
                            Some(key::MESSAGES_PLAYLIST_DISPLAYED_ROW_OBSOLETE_CHOOSE.into());
                        None
                    }
                },
            )
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_remove_requested(move |key| {
            command(
                &state,
                &input,
                &pending,
                &applying,
                &weak,
                |state| match token(state, key.as_str()) {
                    Some(token) => Some(PlaylistCommand::Remove(token.id().clone())),
                    None => {
                        state.playlist_error =
                            Some(key::MESSAGES_PLAYLIST_DISPLAYED_ROW_OBSOLETE_CHOOSE.into());
                        None
                    }
                },
            )
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_details_requested(move |key| {
            command(
                &state,
                &input,
                &pending,
                &applying,
                &weak,
                |state| match token(state, key.as_str()) {
                    Some(token) => Some(PlaylistCommand::Details(token.id().clone())),
                    None => {
                        state.playlist_error =
                            Some(key::MESSAGES_PLAYLIST_DISPLAYED_ROW_OBSOLETE_CHOOSE.into());
                        None
                    }
                },
            )
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_move_requested(move |key, step| {
            command(&state, &input, &pending, &applying, &weak, |state| {
                let token = token(state, key.as_str())?;
                let list = state.playlist.as_ref()?.playlist().entries();
                let from = list.iter().position(|entry| entry.id() == token.id())?;
                let index = from.checked_add_signed(step as isize)?;
                (index < list.len()).then(|| PlaylistCommand::Move {
                    id: token.id().clone(),
                    index,
                })
            })
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_clear_requested(move || {
            command(&state, &input, &pending, &applying, &weak, |_| {
                Some(PlaylistCommand::Clear)
            })
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_sort_requested(move |direction| {
            command(
                &state,
                &input,
                &pending,
                &applying,
                &weak,
                |state| match direction {
                    0 => Some(PlaylistCommand::Sort(SortKey::Name, Direction::Ascending)),
                    1 => Some(PlaylistCommand::Sort(SortKey::Name, Direction::Descending)),
                    _ => {
                        state.playlist_error =
                            Some(key::MESSAGES_PLAYLIST_CHOOSE_SORT_DIRECTION.into());
                        None
                    }
                },
            )
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_window_requested(move |start| {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            if !state.shutdown {
                match start
                    .as_str()
                    .parse::<usize>()
                    .ok()
                    .filter(|start| *start < player_state::playlist::MAX_PLAYLIST_ITEMS)
                {
                    Some(start) => state.set_playlist_window(start),
                    None => {
                        state.playlist_error = Some(key::MESSAGES_PLAYLIST_FIRST_ROW_LIMITS.into())
                    }
                }
            }
            if let Some(window) = weak.upgrade() {
                for result in results {
                    shortcut_frontend::effect(&window, result, &mut state);
                }
                state.flush_thumbnail_invalidations(&window);
                display(&window, &mut state);
            }
        });
    }
    {
        let state = state.clone();
        let input = input.clone();
        let pending = pending.clone();
        let applying = applying.clone();
        let weak = window.as_weak();
        window.on_playlist_panel_requested(move |open| {
            if applying.get() {
                return;
            }
            let mut state = state.borrow_mut();
            let results = pending.drain(&mut state, &input, true);
            if !state.shutdown {
                state.playlist_view.open = open;
                state.invalidate_playlist_posters();
                state.sync_playlist_posters();
            }
            if let Some(window) = weak.upgrade() {
                for result in results {
                    shortcut_frontend::effect(&window, result, &mut state);
                }
                state.flush_thumbnail_invalidations(&window);
                display(&window, &mut state);
            }
        });
    }
}
impl State {
    // Test-support entry to the same maintained panel/window State actions.

    fn set_playlist_window(&mut self, start: usize) {
        let count = self
            .playlist
            .as_ref()
            .map_or(0, |runtime| runtime.playlist().entries().len());
        if start > count {
            self.playlist_error = Some(key::MESSAGES_PLAYLIST_FIRST_ROW_OUTSIDE.into());
            return;
        }
        self.playlist_view.start = start;
        self.invalidate_playlist_posters();
        self.sync_playlist_posters();
    }
    pub(in crate::app) fn invalidate_playlist_posters(&mut self) {
        self.playlist_view.invalidated = true;
        self.playlist_view.sync_key = None;
        self.playlist_view.publish_key = None;
        if let Some(bridge) = self.thumbnails.as_mut() {
            let _ = bridge.set_playlist_window(Vec::new());
        }
    }
    pub(in crate::app) fn sync_playlist_posters(&mut self) {
        let session = self.delivery.accepted_key().session;
        let wanted = self.playlist_view.open
            && self.thumbnails.is_some()
            && !self.shutdown
            && !self.thumbnail_mailbox_pending
            && self.pending.is_none()
            && self.active.as_ref().is_none_or(|active| !active.closing);
        let Some(runtime) = self.playlist.as_mut() else {
            return;
        };
        let revision = runtime.playlist().revision();
        let start = self
            .playlist_view
            .start
            .min(runtime.playlist().entries().len());
        let key = (revision, session, start, wanted);
        if self.playlist_view.sync_key == Some(key) {
            return;
        }
        if let Err(error) = runtime.request_poster_window(start, if wanted { 16 } else { 0 }) {
            self.playlist_error = Some(error.to_string().chars().take(192).collect());
            return;
        }
        let descriptors = if wanted {
            runtime.poster_window(start, 16)
        } else {
            Vec::new()
        };
        if let Some(bridge) = self.thumbnails.as_mut()
            && let Err(error) = bridge
                .set_current_playlist_token(runtime.current_poster_token())
                .and_then(|()| bridge.set_playlist_window(descriptors))
        {
            self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
            return;
        }
        self.playlist_view.sync_key = Some(key);
        self.playlist_view.publish_key = None;
    }
}
/// Back in the player it opens as the panel.
pub(super) fn set_apart(window: &PlayerWindow, state: &mut State, apart: bool) {
    state.playlist_view.open = true;
    state.playlist_view.apart = apart;
    state.sync_playlist_posters();
    display(window, state);
}
pub(in crate::app) fn clear_images(window: &PlayerWindow, state: &mut State) {
    if state.playlist_view.invalidated {
        let rows = window.get_playlist_rows();
        let rows = (0..rows.row_count())
            .filter_map(|index| rows.row_data(index))
            .map(|mut row| {
                row.poster = Default::default();
                row.state = "Pending".into();
                row
            })
            .collect::<Vec<_>>();
        window.set_playlist_rows(interface::show_rows(
            window.get_playlist_rows(),
            rows,
            |left| window.invoke_playlist_rows_end(left),
        ));
        state.playlist_view.invalidated = false;
    }
}
/// A missing poster alone says nothing about the file. A previously decoded
/// poster also cannot make a disconnected drive available again.
fn row_status(
    readiness: &Readiness,
    why: Option<Stopped>,
    poster: Option<&player_thumbnails::client::SlotState>,
    previews: bool,
) -> &'static str {
    use player_thumbnails::client::SlotState;
    match (readiness, poster) {
        (Readiness::Failed(_), _) => match why {
            Some(Stopped::FileGone) => "File gone",
            Some(Stopped::DriveGone) => "Drive gone",
            _ => "Metadata failed",
        },
        (_, Some(SlotState::Ready)) => "Ready",
        (_, Some(SlotState::Unavailable)) => "Unavailable",
        (Readiness::Pending, _) => "Metadata pending",
        (Readiness::Ready, _) if previews => "Poster pending",
        (Readiness::Ready, _) => "Previews disabled",
    }
}

/// A selected row can outlive its session. Never use a previous session's
/// pause flag or the availability of a poster as evidence of playback.
fn playback(state: &State) -> PlaylistPlayback {
    use PlaylistPlayback as Mark;
    if state.shutdown || state.target.is_none() {
        return Mark::Idle;
    }
    if state.pending.is_some() {
        return Mark::Opening;
    }
    let Some(snapshot) = state
        .snapshot
        .as_ref()
        .filter(|s| s.session.0 == state.delivery.accepted_key().session)
    else {
        return if state.active.as_ref().is_some_and(|a| !a.closing) {
            Mark::Opening
        } else if state.error.is_some() {
            Mark::Failed
        } else {
            Mark::Idle
        };
    };
    match snapshot.stopped {
        Some(Stopped::FileGone) => return Mark::Missing,
        Some(Stopped::DriveGone) => return Mark::Offline,
        Some(Stopped::Unreadable) => return Mark::Failed,
        None => {}
    }
    match snapshot.phase {
        LivePhase::Opening => Mark::Opening,
        LivePhase::Failed => Mark::Failed,
        LivePhase::Closed => Mark::Idle,
        LivePhase::Ready if snapshot.ended => Mark::Finished,
        LivePhase::Ready => match snapshot
            .timeline
            .as_ref()
            .map(|t| t.state)
            .or(snapshot.native_playback_state)
        {
            Some(PlaybackState::Playing) => Mark::Playing,
            Some(PlaybackState::Paused) => Mark::Paused,
            Some(PlaybackState::Closed) => Mark::Idle,
            Some(PlaybackState::NeedsOutputRecovery | PlaybackState::TransitionFailed) => {
                Mark::Failed
            }
            None => Mark::Opening,
        },
    }
}

/// Publish independently of the cached poster model. A transport change
/// must not replace the list, interrupt a drag or restart image decoding.
fn show_activity(window: &PlayerWindow, state: &State, current: Option<&EntryToken>) {
    let active = current.filter(|_| state.playlist_view.open && !state.shutdown);
    let mark = active.map_or(PlaylistPlayback::Idle, |_| playback(state));
    if window.get_playlist_playback() != mark {
        window.set_playlist_playback(mark);
    }
    let mut preparing = String::new();
    if state.playlist_view.open
        && !state.shutdown
        && let Some(target) = state.playlist_preparation()
    {
        use crate::processing_coordinator::PreparationTarget;
        match target {
            PreparationTarget::Idle { occurrence, .. } => preparing = token_key(occurrence),
            PreparationTarget::Active(_) => {
                if let Some(token) = active {
                    preparing = token_key(token);
                }
            }
        }
    }
    if window.get_playlist_preparing().as_str() != preparing {
        window.set_playlist_preparing(preparing.into());
    }
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &mut State) {
    window.set_playlist_panel_open(state.playlist_view.open && !state.playlist_view.apart);
    window.set_playlist_apart(state.playlist_view.open && state.playlist_view.apart);
    window.set_playlist_controls_enabled(
        !state.shutdown && state.playlist.is_some() && !state.playlist_mutations_loading(),
    );
    let count = state
        .playlist
        .as_ref()
        .map_or(0, |runtime| runtime.playlist().entries().len());
    let current = (state.playlist.as_ref()).and_then(|runtime| {
        let list = runtime.playlist();
        let current = list.current()?;
        if state.target.as_ref() != Some(current.target()) {
            return None;
        }
        let bound = runtime.current_poster_token()?;
        list.token(current.id()).filter(|t| t == &bound)
    });
    window.set_playlist_current_key(current.as_ref().map(token_key).unwrap_or_default().into());
    show_activity(window, state, current.as_ref());
    window.set_playlist_count(count as i32);
    window.set_playlist_start(state.playlist_view.start.min(count) as i32);
    window.set_playlist_status(
        format!(
            "{} · {}{}",
            with(key::MESSAGES_PLAYLIST_ENTRIES, &[&count]),
            state.playlist_persistence_summary(),
            state
                .playlist_error
                .as_ref()
                .map_or(String::new(), |error| format!(" · {error}"))
        )
        .into(),
    );
    if !state.playlist_view.open {
        return;
    }
    clear_images(window, state);
    let Some(runtime) = state.playlist.as_ref() else {
        return;
    };
    let more = runtime.details().map_or_else(Default::default, |details| {
        (token_key(&details.token), details_text(details))
    });
    if state.playlist_view.more != more {
        state.playlist_view.more = more;
        state.playlist_view.publish_key = None;
    }
    let revision = runtime.playlist().revision();
    let start = state.playlist_view.start.min(count);
    let snapshot = state
        .thumbnails
        .as_ref()
        .map(|bridge| bridge.client_snapshot());
    let publish_key = (
        revision,
        snapshot.as_ref().map_or(0, |s| s.revision),
        snapshot.as_ref().map_or(0, |s| s.list_generation),
        snapshot.as_ref().map_or(0, |s| s.cache_fence),
        start,
    );
    if state.playlist_view.publish_key == Some(publish_key) {
        return;
    }
    let mut images = Vec::new();
    if !state.thumbnail_mailbox_pending
        && !state.shutdown
        && let Some(bridge) = state.thumbnails.as_ref()
    {
        state.thumbnail_ui.apply_playlist(bridge, |rows| {
            images.extend(
                rows.iter()
                    .map(|row| (row.token.clone(), row.state, row.image.clone())),
            )
        });
    }
    // A picture stays until its next one is there. `clear_images` removes those not allowed any more.
    let shown = window.get_playlist_rows();
    let keep = (state.effective_thumbnail_preferences()).is_none_or(|p| p.preview.enabled);
    let mut tokens = Vec::new();
    let rows = runtime
        .playlist()
        .entries()
        .iter()
        .skip(start)
        .take(16)
        .map(|entry| {
            let token = runtime
                .playlist()
                .token(entry.id())
                .expect("existing diagnostic row token");
            let key = token_key(&token);
            tokens.push((key.clone(), token.clone()));
            let image = images.iter().find(|(candidate, _, _)| candidate == &token);
            let known = entry.metadata();
            let kind = entry.target().path().extension();
            let facts = [
                known.and_then(|m| m.known_size_bytes()).map(size_text),
                kind.map(|kind| kind.to_string_lossy().to_uppercase()),
            ];
            let (open, more) = &state.playlist_view.more;
            crate::PlaylistDiagnosticRow {
                length: known
                    .and_then(|m| m.duration_ns)
                    .map(|ns| shared_hud::clock(ns / 1_000_000_000))
                    .unwrap_or_default()
                    .into(),
                facts: facts
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ")
                    .into(),
                more: if *open == key { more.as_str() } else { "" }.into(),
                key: key.as_str().into(),
                label: entry
                    .name()
                    .unwrap_or(&entry.id().0)
                    .chars()
                    .take(256)
                    .collect::<String>()
                    .into(),
                state: row_status(
                    entry.readiness(),
                    state.absent.why(entry.id()),
                    image.map(|(_, state, _)| state),
                    state.thumbnails.is_some(),
                )
                .into(),
                poster: (image.map(|(_, _, image)| image.clone()))
                    .filter(|image| image.size().width > 0)
                    .or_else(|| Some(shown.iter().find(|old| keep && old.key == key)?.poster))
                    .unwrap_or_default(),
            }
        })
        .collect::<Vec<_>>();
    state.playlist_view.tokens = tokens;
    window.set_playlist_rows(interface::show_rows(
        window.get_playlist_rows(),
        rows,
        |left| window.invoke_playlist_rows_end(left),
    ));
    state.playlist_view.publish_key = Some(publish_key);
}
