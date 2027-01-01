//! Files and folders from dialogs, from the mouse and from the start.
use super::*;
use crate::words::{key, say};

pub(crate) fn names(files: &[String]) -> slint::ModelRc<slint::SharedString> {
    let files: Vec<slint::SharedString> = files.iter().map(Into::into).collect();
    Rc::new(slint::VecModel::from(files)).into()
}

/// Windows' own dialog, shown by Windows' own PowerShell.
// ponytail: about half a second slower than a dialog of our own, which needs a crate (`rfd`).
pub(super) fn ask_for_files(kind: &str, many: bool) -> Vec<String> {
    const SCRIPT: &str = "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); \
        Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Application]::EnableVisualStyles(); \
        if($env:TIBRO_DIALOG_FILTER){ $d=New-Object Windows.Forms.OpenFileDialog; $d.Multiselect=$env:TIBRO_DIALOG_MANY -eq '1'; $d.Filter=$env:TIBRO_DIALOG_FILTER } \
        else { $d=New-Object Windows.Forms.FolderBrowserDialog }; \
        $o=New-Object Windows.Forms.Form -Property @{TopMost=$true;ShowInTaskbar=$false}; \
        $t=New-Object Windows.Forms.Timer; $t.Interval=250; $t.Start(); \
        $p=Get-Process -Id $env:TIBRO_DIALOG_PLAYER; $t.add_Tick({ if($p.HasExited){ Stop-Process -Id $PID -Force } }); \
        if($d.ShowDialog($o) -eq 'OK'){ if($d.FileNames){ $d.FileNames } else { $d.SelectedPath } }";
    let offer = |name, kinds: &[&str]| {
        let (name, all) = (say(name), say(key::FILM_ALL_FILES));
        format!("{name}|*.{}|{all}|*.*", kinds.join(";*."))
    };
    let filter = match kind {
        "folder" => String::new(),
        "subtitle" => offer(key::COMMON_SUBTITLES, &SUBTITLES),
        _ => offer(key::FILM_VIDEO_AND_SOUND, &crate::app::folders::MEDIA),
    };
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let program = Path::new(&root).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut command = std::process::Command::new(program);
    command
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", SCRIPT])
        .env("TIBRO_DIALOG_FILTER", filter)
        .env("TIBRO_DIALOG_MANY", if many { "1" } else { "0" })
        // The dialog goes when the player does.
        .env("TIBRO_DIALOG_PLAYER", std::process::id().to_string())
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // no console window
    }
    let Ok(output) = command.output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.map(str::to_owned).collect()
}

#[derive(Debug, PartialEq)]
pub(super) enum Given {
    Nothing,
    Open(String),
    Subtitles(Vec<String>),
    /// The first one plays if the list did not have to be asked for.
    Playlist(Vec<String>),
}

/// One film opens, several or those of a folder become the playlist, subtitles go to the film
/// that is open.
pub(super) fn sort_out(files: Vec<String>, to_playlist: bool) -> Given {
    let (subtitles, mut films): (Vec<_>, Vec<_>) = files.into_iter().partition(|file| {
        let kind = Path::new(file).extension().and_then(|e| e.to_str());
        kind.is_some_and(|k| SUBTITLES.contains(&k.to_ascii_lowercase().as_str()))
    });
    match films.len() {
        0 if subtitles.is_empty() => Given::Nothing,
        0 => Given::Subtitles(subtitles),
        1 if !to_playlist => Given::Open(films.remove(0)),
        _ => Given::Playlist(films),
    }
}

pub(super) fn items(files: Vec<String>) -> Vec<AppendItem> {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap_or_default().as_micros();
    let item = |file: String| {
        let n = LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = Path::new(&file).file_name();
        AppendItem {
            id: ItemId(format!("file-{now}-{n}")),
            name: name.map(|name| name.to_string_lossy().into_owned()),
            path: file.into(),
        }
    };
    files.into_iter().map(item).collect()
}

/// What to do with files from a dialog or dropped on the window.
pub(crate) fn intents(files: Vec<String>, to_playlist: bool) -> Vec<Intent> {
    match sort_out(files, to_playlist) {
        Given::Nothing => Vec::new(),
        Given::Open(file) => vec![source_intent(file)],
        Given::Subtitles(files) => files.into_iter().map(Intent::Import).collect(),
        Given::Playlist(files) => vec![Intent::Playlist(PlaylistCommand::Append(items(files)))],
    }
}

/// Dropped files arrive one by one, so they are kept until the next turn of the player. Then
/// another thread looks into the folders.
#[derive(Clone, Default)]
pub(crate) struct Dropped(pub(super) Rc<RefCell<Drops>>);

#[derive(Default)]
pub(super) struct Drops {
    /// Whether they are for the list and nothing else.
    pub(super) waiting: Vec<(Vec<String>, bool)>,
    /// One for each drop, so that a slow drive holds up nothing else.
    pub(super) walks: Vec<Walk>,
    pub(super) found: Vec<Walked>,
    /// Plays as soon as the list has it.
    pub(super) first: Option<ItemId>,
    pub(super) note: Option<&'static str>,
}

impl Dropped {
    pub fn observe(
        &self,
        window: &PlayerWindow,
        event: &slint::winit_030::winit::event::WindowEvent,
    ) {
        use slint::winit_030::winit::event::WindowEvent;
        match event {
            WindowEvent::HoveredFile(_) => window.set_file_over(true),
            WindowEvent::HoveredFileCancelled => window.set_file_over(false),
            WindowEvent::DroppedFile(path) => {
                window.set_file_over(false);
                if let Some(path) = path.to_str() {
                    self.give(vec![path.to_owned()], window.get_playlist_panel_open());
                }
            }
            WindowEvent::KeyboardInput { .. } => window.invoke_wake(),
            _ => {}
        }
    }
    /// Several films opened at once: the first one plays as soon as the list has it.
    pub fn start_with(&self, intent: &Intent) {
        if let Intent::Playlist(PlaylistCommand::Append(items)) = intent {
            self.0.borrow_mut().first = items.first().map(|item| item.id.clone());
        }
    }
    pub fn start(&self, state: &mut State) {
        let mut own = self.0.borrow_mut();
        let token = (own.first.as_ref().zip(state.playlist.as_ref()))
            .and_then(|(id, runtime)| runtime.playlist().token(id));
        if let Some(token) = token.filter(|_| !state.shutdown) {
            own.first = None;
            state.intent(Intent::Playlist(PlaylistCommand::Select(token)));
        }
        // A film that starts takes away what the list had to say.
        if own.first.is_none()
            && let Some(note) = own.note.take()
        {
            state.playlist_error = Some(note.into());
        }
    }
    pub fn give(&self, files: Vec<String>, to_playlist: bool) {
        let waiting = &mut self.0.borrow_mut().waiting;
        match waiting.last_mut() {
            Some((last, to)) if *to == to_playlist => last.extend(files),
            _ if files.is_empty() => {}
            _ => waiting.push((files, to_playlist)),
        }
    }
    pub fn deliver(&self, window: &PlayerWindow) {
        let film = window.get_filename();
        let next = (self.0.borrow_mut()).next(window.get_playlist_controls_enabled(), &film);
        let Some((mut found, mut to_playlist, film_then)) = next else {
            return;
        };
        // Another film was opened while the folder was read: that one goes on.
        to_playlist |= found.folder && film != film_then;
        if found.folder || to_playlist || found.files.len() > 1 {
            // The list takes all of them or none.
            let rows = window.get_playlist_count().max(0) as usize;
            let mut bytes = 0;
            let fits = (found.files.iter())
                .take(MAX_PLAYLIST_ITEMS.saturating_sub(rows))
                .take_while(|file| {
                    bytes += file.len();
                    bytes <= LIST_BYTES
                });
            let fits = fits.count();
            found.cut |= fits < found.files.len();
            found.files.truncate(fits);
        }
        if found.cut {
            self.0.borrow_mut().note = Some(key::MESSAGES_PLAYLIST_SOME_FILES_WERE_NOT);
        } else if found.files.is_empty() {
            self.0.borrow_mut().note = Some(key::MESSAGES_PLAYLIST_THERE_NO_VIDEO_SOUND);
        }
        if !found.files.is_empty() {
            window.invoke_files_given(names(&found.files), to_playlist, found.folder);
        }
    }
}

impl Drops {
    /// `list` tells whether the list can take something: not before its saved entries are there.
    pub(super) fn next(&mut self, list: bool, film: &slint::SharedString) -> Option<Walked> {
        use std::sync::mpsc::{RecvTimeoutError, sync_channel};
        // Whatever is on a drive that answers is there at once.
        let mut patience = Duration::from_millis(if self.waiting.is_empty() { 0 } else { 10 });
        for (given, to_playlist) in self.waiting.drain(..) {
            let (tell, hear) = sync_channel(1);
            std::thread::spawn(move || tell.send(crate::app::folders::expand(given)));
            self.walks.push((hear, to_playlist, film.clone()));
        }
        let found = &mut self.found;
        self.walks.retain(|(hear, to_playlist, film)| {
            match hear.recv_timeout(std::mem::take(&mut patience)) {
                Ok(walked) => found.push((walked, *to_playlist, film.clone())),
                Err(RecvTimeoutError::Timeout) => return true,
                Err(RecvTimeoutError::Disconnected) => {}
            }
            false
        });
        let ready = found.iter().position(|(found, to_playlist, _)| {
            list || !(*to_playlist || found.folder || found.files.len() > 1)
        });
        ready.map(|index| self.found.remove(index))
    }
}
