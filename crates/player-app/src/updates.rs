//! New versions of the player. One signed list names every version with its changes, and every file
//! of the newest one with its fingerprint. Only files that differ are fetched. They wait in a folder
//! of their own and take their places while no player runs from them.
//!
//! Nobody but the owner of the key can write a list, and a file counts only if it is the one in it.
#![forbid(unsafe_code)]

mod transfer;
pub(crate) use transfer::{Phase, Progress};

use crate::words::key;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
    time::Duration,
};

/// Where the list is, and the key it is signed with. Both are part of the program, so nothing on
/// the computer can point the player elsewhere. Without a key there are no updates.
const LIST: Option<&str> = option_env!("TIBRO_UPDATE_LIST");
const KEY: Option<&str> = option_env!("TIBRO_UPDATE_KEY");
const USUAL_LIST: &str =
    "https://github.com/Just69Glitch/Tibro/releases/latest/download/updates.json";

/// A release whose two files are exchanged with every beta. GitHub's "latest" never is one.
const BETA_LIST: &str = "https://github.com/Just69Glitch/Tibro/releases/download/beta/updates.json";

const LIST_BYTES: u64 = 4 * 1024 * 1024;
const FILE_BYTES: u64 = 256 * 1024 * 1024;
const FILES: usize = 2000;
/// About stores the duration in minutes, independently of the displayed order.
pub(crate) const INTERVALS: [u64; 6] = [30, 60, 120, 300, 720, 1440];
pub(crate) const DEFAULT_INTERVAL: usize = INTERVALS.len() - 1;
/// Written last, so a folder without it is half a download.
const READY: &str = "ready.json";
const OLD: &str = "old-version";
/// So long may a new version need until its window is there.
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version([u32; 4]);
impl Version {
    pub fn read(text: &str) -> Option<Self> {
        // The finished version comes after all its betas.
        let (text, beta) = match text.split_once("-beta.") {
            Some((text, beta)) => (text, beta.parse().ok().filter(|n| *n < u32::MAX)?),
            None => (text, u32::MAX),
        };
        let mut parts = text.split('.').map(|part| part.parse().ok());
        let version = [parts.next()??, parts.next()??, parts.next()??, beta];
        parts.next().is_none().then_some(Self(version))
    }
    pub fn is_beta(self) -> bool {
        self.0[3] != u32::MAX
    }
    pub fn own() -> Self {
        Self::read(env!("CARGO_PKG_VERSION")).expect("a version of three numbers")
    }
}
impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, beta] = self.0;
        write!(f, "{a}.{b}.{c}")?;
        match self.is_beta() {
            true => write!(f, "-beta.{beta}"),
            false => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    Offline,
    /// Not signed by the owner of the key, or not readable.
    Untrusted,
    /// The folder of the program takes no files.
    NotAllowed,
    Disk,
}
impl Problem {
    pub fn sentence(self) -> &'static str {
        match self {
            Self::Offline => key::UPDATE_OFFLINE,
            Self::Untrusted => key::UPDATE_UNTRUSTED,
            Self::NotAllowed => key::UPDATE_NOT_ALLOWED,
            Self::Disk => key::UPDATE_NOT_SAVED,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Change {
    pub version: Version,
    pub date: String,
    /// By the code of the language.
    pub lines: BTreeMap<String, Vec<String>>,
}
#[derive(Clone, Debug, PartialEq)]
struct Item {
    /// Below the folder of the program, with `/`.
    path: String,
    print: String,
    length: u64,
    link: String,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Update {
    pub version: Version,
    /// Every version that this player has not got, the newest first.
    pub changes: Vec<Change>,
    files: Vec<Item>,
    /// Parts of older versions that would only be in the way.
    gone: Vec<String>,
}

/// Only names below the folder, and none that means something else to Windows.
fn harmless(path: &str) -> bool {
    !path.is_empty()
        && path.len() < 200
        && !path.contains(['\\', ':'])
        && path != READY
        && !path
            .split('/')
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case(".transfer"))
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

impl Update {
    fn read(list: &str, own: Version) -> Option<Option<Self>> {
        let list: Value = serde_json::from_str(list).ok()?;
        let version = Version::read(list["version"].as_str()?)?;
        if list["format"] != 1 {
            return None;
        }
        if version <= own {
            return Some(None);
        }
        let lines = |value: &Value| -> Vec<String> {
            let lines = value.as_array().into_iter().flatten();
            lines.filter_map(|l| l.as_str().map(Into::into)).collect()
        };
        let changes = list["changes"].as_array()?.iter();
        let mut changes: Vec<_> = changes
            .filter_map(|change| {
                Some(Change {
                    version: Version::read(change["version"].as_str()?)?,
                    date: change["date"].as_str().unwrap_or_default().into(),
                    lines: (crate::words::LANGUAGES.iter())
                        .map(|(code, _, _)| ((*code).to_owned(), lines(&change[*code])))
                        .filter(|(_, lines)| !lines.is_empty())
                        .collect(),
                })
            })
            .filter(|change| change.version > own && change.version <= version)
            // A finished version tells everything itself.
            .filter(|change| version.is_beta() || !change.version.is_beta())
            .collect();
        changes.sort_by_key(|change| std::cmp::Reverse(change.version));
        let files = list["files"].as_array().filter(|f| f.len() <= FILES)?;
        let files = files.iter().map(|file| {
            let text = |name: &str| file[name].as_str().map(str::to_owned);
            let item = Item {
                path: text("path")?,
                print: text("sha256")?,
                length: file["length"].as_u64()?,
                link: text("link")?,
            };
            (harmless(&item.path) && item.length <= FILE_BYTES).then_some(item)
        });
        let files = files.collect::<Option<Vec<_>>>()?;
        let gone = lines(&list["gone"]);
        let gone_too = |path: &String| harmless(path) && !files.iter().any(|f| f.path == *path);
        if !gone.iter().all(gone_too) {
            return None;
        }
        let program = files.iter().any(|file| file.path == "tibro.exe");
        program.then_some(Some(Self {
            version,
            changes,
            files,
            gone,
        }))
    }
    /// Those that are not already there as they should be.
    fn missing(&self, program: &Path) -> Vec<&Item> {
        let same = |item: &Item| {
            let path = program.join(&item.path);
            fs::metadata(&path).is_ok_and(|data| data.len() == item.length)
                && print(&path).is_ok_and(|print| print == item.print)
        };
        self.files.iter().filter(|item| !same(item)).collect()
    }
}

fn print(path: &Path) -> std::io::Result<String> {
    let (mut file, mut hash) = (fs::File::open(path)?, Sha256::new());
    std::io::copy(&mut file, &mut hash)?;
    Ok(hex(hash))
}
fn hex(hash: Sha256) -> String {
    let bytes = hash.finalize();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The updates of an installed player.
#[derive(Clone, Debug)]
pub(crate) struct Updates {
    program: PathBuf,
    /// Fetched files wait here.
    waiting: PathBuf,
    list: String,
    beta_list: String,
    key: String,
}
impl Updates {
    /// None for a player that was built by hand or that has no key.
    pub fn of_this_player(state: &Path) -> Option<Self> {
        let key = KEY.filter(|key| !key.is_empty())?;
        let program = std::env::current_exe().ok()?.parent()?.to_owned();
        // Only the package has the parts of GStreamer beside the program.
        (program.join("lib/gstreamer-1.0").is_dir()).then(|| Self {
            program,
            waiting: state.join("update"),
            list: LIST.unwrap_or(USUAL_LIST).into(),
            beta_list: LIST.map_or(BETA_LIST.into(), |list| format!("{list}.beta")),
            key: key.into(),
        })
    }
    fn agent(&self) -> ureq::Agent {
        // The test server on this computer has no certificate.
        let only_https = !self.list.starts_with("http://127.0.0.1:");
        crate::online_subtitles::agent(only_https)
    }

    /// A newer version, if there is one. With `beta` also one that is still being tried.
    pub fn look(&self, beta: bool) -> Result<Option<Update>, Problem> {
        // A beta among the finished versions was put there by mistake.
        let finished = (self.read(&self.list)).map(|found| found.filter(|u| !u.version.is_beta()));
        if !beta {
            return finished;
        }
        match (finished, self.read(&self.beta_list)) {
            (Ok(one), Ok(other)) => {
                Ok([one, other].into_iter().flatten().max_by_key(|u| u.version))
            }
            // There need not be one of both kinds.
            (Ok(found), Err(Problem::Offline)) | (Err(Problem::Offline), Ok(found)) => Ok(found),
            (Err(problem), _) | (_, Err(problem)) => Err(problem),
        }
    }
    fn read(&self, place: &str) -> Result<Option<Update>, Problem> {
        let (mut list, mut signature) = (Vec::new(), Vec::new());
        self.fetch(place, LIST_BYTES, &mut list)?;
        self.fetch(&format!("{place}.minisig"), 4096, &mut signature)?;
        self.trusted(&list, &signature)
    }
    /// The user wants no betas any more: one that only waits for a start is not taken.
    pub fn leave_beta(&self) -> bool {
        let waits = self.waiting().is_some_and(Version::is_beta);
        waits && fs::remove_file(self.waiting.join(READY)).is_ok()
    }
    fn trusted(&self, list: &[u8], signature: &[u8]) -> Result<Option<Update>, Problem> {
        let genuine = || {
            let key = minisign_verify::PublicKey::from_base64(&self.key).ok()?;
            let signature = std::str::from_utf8(signature).ok()?;
            let signature = minisign_verify::Signature::decode(signature).ok()?;
            key.verify(list, &signature, false).ok()?;
            Update::read(std::str::from_utf8(list).ok()?, Version::own())
        };
        genuine().ok_or(Problem::Untrusted)
    }
    /// Keep pending downloads separate from the files that can be installed.
    pub fn download(&self, update: &Update, mut tell: impl FnMut(Progress)) -> Result<(), Problem> {
        let disk = |_| Problem::Disk;
        let work = self.waiting.join(".transfer");
        fs::create_dir_all(&work).map_err(disk)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(work.join("lock"))
            .map_err(disk)?;
        lock.try_lock().map_err(|_| Problem::Disk)?;
        let trial = self.program.join("update-trial");
        fs::write(&trial, b"").map_err(|_| Problem::NotAllowed)?;
        let _ = fs::remove_file(&trial);
        let missing = update.missing(&self.program);
        let all = missing.iter().map(|item| item.length).sum();
        let mut meter = transfer::Meter::new(all, &mut tell);
        if let Err(error) = fs::remove_file(self.waiting.join(READY))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Problem::Disk);
        }
        for item in &missing {
            let path = self.waiting.join(&item.path);
            fs::create_dir_all(path.parent().ok_or(Problem::Disk)?).map_err(disk)?;
            self.receive(item, &work, &mut meter)?;
        }
        let files: Vec<_> = (missing.iter())
            .map(|item| serde_json::json!({"path": item.path, "sha256": item.print}))
            .collect();
        let ready = serde_json::json!({"version": update.version.to_string(), "files": files,
            "gone": update.gone});
        let half = self.waiting.join("ready.part");
        fs::write(&half, ready.to_string()).map_err(disk)?;
        fs::rename(half, self.waiting.join(READY)).map_err(disk)
    }
    /// The version that only waits for a start.
    pub fn waiting(&self) -> Option<Version> {
        let ready = fs::read_to_string(self.waiting.join(READY)).ok()?;
        let ready: Value = serde_json::from_str(&ready).ok()?;
        Version::read(ready["version"].as_str()?).filter(|version| *version > Version::own())
    }
    /// Puts the waiting files in place. A program that runs can be renamed, not overwritten, so the
    /// old files move aside first. If one of them cannot, all go back.
    fn exchange(&self) -> Result<Vec<(String, bool)>, Problem> {
        let ready = fs::read_to_string(self.waiting.join(READY)).map_err(|_| Problem::Disk)?;
        let ready: Value = serde_json::from_str(&ready).map_err(|_| Problem::Untrusted)?;
        let mut paths = Vec::new();
        for file in ready["files"].as_array().into_iter().flatten() {
            let path = file["path"].as_str().filter(|path| harmless(path));
            let path = path.ok_or(Problem::Untrusted)?;
            // They lay on the disk for a while.
            let now = print(&self.waiting.join(path)).map_err(|_| Problem::Disk)?;
            if file["sha256"] != now {
                return Err(Problem::Untrusted);
            }
            paths.push((path.to_owned(), true));
        }
        for path in ready["gone"].as_array().into_iter().flatten() {
            let path = path.as_str().filter(|path| harmless(path));
            paths.push((path.ok_or(Problem::Untrusted)?.to_owned(), false));
        }
        let old = self.program.join(OLD);
        let _ = fs::remove_dir_all(&old);
        for (count, (path, comes)) in paths.iter().enumerate() {
            if self.put(path, *comes, &old).is_err() {
                self.back(&paths[..=count]);
                return Err(Problem::NotAllowed);
            }
        }
        Ok(paths)
    }
    fn put(&self, path: &str, comes: bool, old: &Path) -> std::io::Result<()> {
        let (place, aside) = (self.program.join(path), old.join(path));
        for folder in [place.parent(), aside.parent()].into_iter().flatten() {
            fs::create_dir_all(folder)?;
        }
        if place.exists() {
            fs::rename(&place, &aside)?;
        }
        if comes {
            // Copied, because the two folders can lie on different drives. The mark says that
            // the file is ours, should it have to go again.
            fs::write(old.join(format!("{path}.new")), b"")?;
            fs::copy(self.waiting.join(path), &place)?;
        }
        Ok(())
    }
    fn back(&self, paths: &[(String, bool)]) {
        let old = self.program.join(OLD);
        for (path, _) in paths {
            let (place, aside) = (self.program.join(path), old.join(path));
            // Renamed, because a program that just ended can hold its file a moment longer.
            if old.join(format!("{path}.new")).exists() {
                let _ = fs::rename(&place, old.join(format!("{path}.failed")));
            }
            if aside.exists() {
                let _ = fs::rename(aside, place);
            }
        }
    }
    /// Before anything else of the player starts: puts a waiting version in place and starts it.
    /// True if this player has to end now.
    pub fn apply(&self, arguments: &[std::ffi::OsString]) -> bool {
        #[cfg(windows)]
        if let (Ok(version), Some(local)) = (
            std::env::var("TIBRO_UPDATED"),
            std::env::var_os("LOCALAPPDATA"),
        ) {
            self.remember_refresh(Path::new(&local), &version);
        }
        let Some(version) = self.waiting() else {
            self.tidy();
            return false;
        };
        let changed = self.exchange();
        let ready = self.waiting.join(READY);
        // Whatever happens, never twice.
        let _ = fs::remove_file(&ready);
        let Ok(changed) = changed else {
            return false;
        };
        // They are in their places now.
        for (path, _) in &changed {
            let _ = fs::remove_file(self.waiting.join(path));
        }
        let sign = self.waiting.join("started");
        let _ = fs::remove_file(&sign);
        let program = self.program.join("tibro.exe");
        let started = std::process::Command::new(program)
            .args(arguments)
            .env("TIBRO_UPDATED", version.to_string())
            .spawn();
        if let Ok(mut new) = started {
            let begin = std::time::Instant::now();
            while begin.elapsed() < PATIENCE {
                if sign.exists() {
                    return true;
                }
                if let Ok(Some(end)) = new.try_wait() {
                    if end.success() {
                        // Somebody closed it at once.
                        return true;
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if sign.exists() || new.try_wait().is_ok_and(|end| end.is_none()) {
                // Slow, but it lives.
                return true;
            }
        }
        // It ended before it had a window. The old one goes on, and does not offer this one again.
        self.back(&changed);
        let _ = fs::write(self.waiting.join("refused"), version.to_string());
        false
    }
    /// The window of a new version is there.
    pub fn started(&self) {
        if std::env::var_os("TIBRO_UPDATED").is_some() {
            let _ = fs::create_dir_all(&self.waiting);
            if fs::write(self.waiting.join("started"), b"").is_err() {
                return;
            }
        }
        #[cfg(windows)]
        self.refresh_installation();
    }

    // Closing the window before the startup timer fires counts as a successful
    // update. Remember the work now, but only run Setup after a healthy start.
    #[cfg(windows)]
    fn remember_refresh(&self, local: &Path, version: &str) {
        if version == Version::own().to_string() && self.maintenance_tool(local).is_some() {
            let _ = fs::create_dir_all(&self.waiting);
            let _ = fs::write(self.waiting.join("refresh-installation"), version);
        }
    }

    /// Setup owns the uninstall registration. Its versioned maintenance tool
    /// checks the registered command again before touching either value.
    #[cfg(windows)]
    fn refresh_installation(&self) {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            return;
        };
        let pending = self.waiting.join("refresh-installation");
        let own = Version::own().to_string();
        let updated = std::env::var("TIBRO_UPDATED").is_ok_and(|version| version == own);
        if !updated && fs::read_to_string(&pending).ok().as_ref() != Some(&own) {
            return;
        }
        let Some(helper) = self.maintenance_tool(Path::new(&local)) else {
            return;
        };
        // Never block the window or the playback thread on Windows setup.
        let _ = std::thread::Builder::new()
            .name("tibro-installation".into())
            .spawn(move || {
                if std::process::Command::new(helper)
                    .arg("/S")
                    .status()
                    .is_ok_and(|status| status.success())
                {
                    let _ = fs::remove_file(pending);
                }
            });
    }

    #[cfg(windows)]
    fn maintenance_tool(&self, local: &Path) -> Option<PathBuf> {
        let installed = local.join("Programs").join("Tibro");
        let helper = installed.join("lib").join("TibroMaintenance.exe");
        if !local.is_absolute()
            || self.program != installed
            || !installed.join("Uninstall.exe").is_file()
        {
            return None;
        }
        for path in [&installed, &installed.join("lib"), &helper] {
            if fs::symlink_metadata(path).ok()?.file_type().is_symlink() {
                return None;
            }
        }
        helper.is_file().then_some(helper)
    }

    pub fn due(&self, interval: i32) -> bool {
        self.due_at(interval, std::time::SystemTime::now())
    }

    fn due_at(&self, interval: i32, now: std::time::SystemTime) -> bool {
        let recent = |name: &str, minutes: u64| {
            fs::metadata(self.waiting.join(name))
                .and_then(|data| data.modified())
                .is_ok_and(|at| {
                    now.duration_since(at)
                        .is_ok_and(|age| age < Duration::from_secs(minutes * 60))
                })
        };
        let minutes = INTERVALS
            .get(interval as usize)
            .copied()
            .unwrap_or(INTERVALS[DEFAULT_INTERVAL]);
        !recent("looked", minutes) && !recent("check-failed", 30)
    }

    pub fn checked(&self, success: bool) {
        let _ = fs::create_dir_all(&self.waiting);
        let failed = self.waiting.join("check-failed");
        if success {
            let _ = fs::write(self.waiting.join("looked"), b"");
            let _ = fs::remove_file(failed);
        } else {
            let _ = fs::write(failed, b"");
        }
    }
    pub fn refused(&self, version: Version) -> bool {
        fs::read_to_string(self.waiting.join("refused"))
            .is_ok_and(|text| Version::read(text.trim()) == Some(version))
    }
    /// What the last update left. Files of a player that still runs stay until the next start.
    fn tidy(&self) {
        if std::env::var_os("TIBRO_UPDATED").is_none() {
            let _ = fs::remove_dir_all(self.program.join(OLD));
        }
    }
}

static RESTART: std::sync::Mutex<Option<Vec<std::ffi::OsString>>> = std::sync::Mutex::new(None);
/// The player starts again as soon as it has closed.
pub(crate) fn restart_with(arguments: Vec<std::ffi::OsString>) {
    *RESTART.lock().unwrap_or_else(|e| e.into_inner()) = Some(arguments);
}
pub(crate) fn restart_asked() -> Option<Vec<std::ffi::OsString>> {
    RESTART.lock().unwrap_or_else(|e| e.into_inner()).take()
}
