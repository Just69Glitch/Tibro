//! Films of the list whose file or drive is not there, and what happens when they come back.
use super::*;
use player_state::{ItemId, SourceIdentity, playlist::Readiness};
use std::{collections::HashMap, sync::mpsc};

/// What is wrong with each film that was looked at; nothing if it is there again.
/// The path is where the film is now if its drive came back with another letter.
type Answers = Vec<(ItemId, Option<Stopped>, Option<PathBuf>)>;

#[derive(Default)]
pub(in crate::app) struct Absent {
    /// The disk is asked on a thread of its own: a drive in the network can take long.
    pub(in crate::app) looking: Option<mpsc::Receiver<Answers>>,
    pub(in crate::app) last: Option<Instant>,
    films: HashMap<ItemId, Stopped>,
}
const AGAIN: Duration = Duration::from_secs(2);

impl Absent {
    /// Why this film of the list cannot be read, if its file or drive is missing.
    pub(in crate::app) fn why(&self, film: &ItemId) -> Option<Stopped> {
        self.films.get(film).copied()
    }
}
/// Not while another program still writes it.
fn can_be_read(film: &std::path::Path) -> bool {
    let mut open = std::fs::OpenOptions::new();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut open, 1);
    film.is_file() && open.read(true).open(film).is_ok()
}

impl State {
    /// Why the open film does not play.
    pub(in crate::app) fn film_stopped(&self) -> Option<Stopped> {
        self.snapshot.as_ref()?.stopped
    }

    /// While closing, a drive that does not answer can hold the engine for ever. What the user
    /// did is saved all the same, and the program ends without it.
    pub(in crate::app) fn engine_hangs(&self) -> bool {
        (self.shutdown_started).is_some_and(|start| start.elapsed() >= Duration::from_secs(15))
    }

    pub(in crate::app) fn saved_without_engine(&self) -> bool {
        self.storage.as_ref().is_none_or(|s| s.status().closed)
            || (self.shutdown_started)
                .is_some_and(|start| start.elapsed() >= Duration::from_secs(20))
    }

    /// Looks now and then at the films that could not be read. One that is back can play again.
    pub(super) fn look_for_absent(&mut self) {
        let Some(playlist) = self.playlist.as_mut() else {
            return;
        };
        if let Some(looking) = self.absent.looking.take() {
            let found = match looking.try_recv() {
                Ok(found) => found,
                Err(mpsc::TryRecvError::Empty) => {
                    self.absent.looking = Some(looking);
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
            };
            let open = self.target.as_ref().and_then(|target| target.item());
            let mut films = HashMap::new();
            let mut reopen = None;
            for (film, why, moved) in found {
                if let Some(path) = moved {
                    let name = playlist
                        .playlist()
                        .details(&film)
                        .and_then(|row| row.name());
                    let name = name.map(str::to_owned);
                    let id = film.clone();
                    let replace = PlaylistCommand::ReplaceSource { id, path, name };
                    // The open one stays stopped until the user says "Try again".
                    if playlist.command(replace).is_ok()
                        && open == Some(&film)
                        && let Some(row) = playlist.playlist().token(&film)
                        && let Ok(PlaylistEffect::Open { token, target }) =
                            playlist.command(PlaylistCommand::Select(row))
                    {
                        reopen = Some((token, target));
                    }
                    continue;
                }
                let was = self.absent.films.get(&film).copied();
                match (why, was) {
                    (Some(why @ (Stopped::FileGone | Stopped::DriveGone)), _) => {
                        films.insert(film, why);
                    }
                    // The open one has a button of its own, and its turn comes when another film
                    // is open. One that is still being copied is looked at again.
                    (why, Some(was)) if why.is_some() || open == Some(&film) => {
                        films.insert(film, was);
                    }
                    (_, Some(_)) => {
                        let _ = playlist.command(PlaylistCommand::Retry(film));
                    }
                    _ => {}
                }
            }
            if self.absent.films != films {
                // The reason can change without changing the playlist or its posters.
                self.playlist_view.publish_key = None;
                self.absent.films = films;
            }
            if let Some((token, target)) = reopen {
                self.target = Some(target.clone());
                self.playlist_open = Some((token, target));
                self.source_dirty = true;
            }
        }
        if self.absent.last.is_some_and(|last| last.elapsed() < AGAIN) {
            return;
        }
        let failed: Vec<_> = (playlist.playlist().entries().iter())
            .filter(|row| matches!(row.readiness(), Readiness::Failed(_)))
            .map(|row| {
                let known = row.metadata().and_then(|metadata| metadata.source.clone());
                (row.id().clone(), row.target().path().to_owned(), known)
            })
            .collect();
        self.absent.last = Some(Instant::now());
        if failed.is_empty() {
            self.absent.films.clear();
            return;
        }
        let (tell, looking) = mpsc::sync_channel(1);
        let look = move || {
            let look = |(film, path, known): (ItemId, PathBuf, Option<SourceIdentity>)| {
                let why = (!can_be_read(&path)).then(|| Stopped::of(&path));
                let moved = (why == Some(Stopped::DriveGone))
                    .then(|| player_state::on_another_letter(&path, known.as_ref()))
                    .flatten();
                (film, why, moved)
            };
            let _ = tell.send(failed.into_iter().map(look).collect());
        };
        let thread = std::thread::Builder::new().name("tibro-absent-films".into());
        self.absent.looking = thread.spawn(look).ok().map(|_| looking);
    }
}
