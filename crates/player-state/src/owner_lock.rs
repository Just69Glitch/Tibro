//! The directory entry excludes older create_new/PID writers. The OS lock
//! distinguishes a dead new writer from a live one without guessing PID reuse.
use crate::{Error, OWNED, Store, corrupt, regular_or_missing};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

/// The old name stays, so that an older and a newer player still see each other.
const MAGIC: &[u8] = b"Chime native Store owner/journal v1\r\n";

pub(crate) fn require_private(file: &File) -> Result<(), Error> {
    #[cfg(windows)]
    let links = winapi_util::file::information(file)?.number_of_links();
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        file.metadata()?.nlink()
    };
    #[cfg(any(windows, unix))]
    if links != 1 {
        return Err(corrupt("native Store lock has another filesystem name"));
    }
    #[cfg(not(any(windows, unix)))]
    return Err(corrupt("the Store needs a provably private lock"));
    Ok(())
}

fn exclusive(file: &File) -> Result<(), Error> {
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Error::Busy,
        TryLockError::Error(error) => Error::Io(error),
    })
}

fn has_magic(file: &mut File) -> Result<bool, Error> {
    file.rewind()?;
    let mut header = [0; MAGIC.len()];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(header == MAGIC),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        #[cfg(windows)]
        Err(e) if e.raw_os_error() == Some(33) => Err(Error::Busy),
        Err(e) => Err(e.into()),
    }
}

/// True if the file is that of an owner who is gone. It must be retired under its OS lock.
fn acquire(path: &Path) -> Result<(File, bool), Error> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            exclusive(&file)?;
            if let Err(error) = file.write_all(MAGIC).and_then(|_| file.sync_all()) {
                let _ = fs::remove_file(path);
                return Err(error.into());
            }
            return Ok((file, false));
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    if !regular_or_missing(path)? {
        return Err(Error::Busy);
    }
    // Check the signature before even attempting the OS lock: an older live
    // writer uses no OS lock, and a newly created owner may still be empty.
    let mut probe = File::open(path)?;
    if !has_magic(&mut probe)? {
        return Err(Error::Busy);
    }
    drop(probe);
    // Windows can unlink a file with other sharing-compatible handles open.
    // Pin the directory entry through acquisition to avoid locking an orphan.
    #[cfg(windows)]
    let _pin = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(3).open(path)?
    };
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    exclusive(&file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.nlink() != 1 {
            return Err(Error::Busy);
        }
    }
    if !has_magic(&mut file)? {
        return Err(Error::Busy);
    }
    Ok((file, true))
}

pub(super) fn open_store(directory: PathBuf) -> Result<Store, Error> {
    let lock_path = directory.join(OWNED[3]);
    let (mut file, dead) = acquire(&lock_path)?;
    if dead {
        // Retire the stale inode under its OS lock. Never truncate or rewrite
        // a stale lock file that might additionally be linked outside the store.
        if let Err(error) = fs::remove_file(&lock_path) {
            #[cfg(windows)]
            if matches!(error.raw_os_error(), Some(32 | 33)) {
                return Err(Error::Busy);
            }
            return Err(error.into());
        }
        drop(file);
        let (fresh, existing) = acquire(&lock_path)?;
        if existing {
            return Err(Error::Busy);
        }
        file = fresh;
    }
    Ok(Store {
        directory,
        lock: Some(file),
    })
}

impl Store {
    pub fn directory(&self) -> &Path {
        &self.directory
    }
}
