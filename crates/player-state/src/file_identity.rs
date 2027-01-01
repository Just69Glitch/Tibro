//! The identity of an opened file, tagged for persistence.
use crate::Error;
use std::fs::File;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    Windows,
    Unix,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub(crate) platform: Platform,
    pub(crate) values: [u64; 3],
}

impl FileIdentity {
    pub fn capture(file: &File) -> Result<Self, Error> {
        let values = identity(file)?;
        #[cfg(windows)]
        let platform = Platform::Windows;
        #[cfg(unix)]
        let platform = Platform::Unix;
        #[cfg(not(any(windows, unix)))]
        return Err(crate::corrupt("opened file identity is unavailable"));
        #[cfg(any(windows, unix))]
        Ok(Self { platform, values })
    }

    pub fn require_single_name(file: &File) -> Result<(), Error> {
        crate::owner_lock::require_private(file)
    }

    pub fn platform(&self) -> &'static str {
        match self.platform {
            Platform::Windows => "windows",
            Platform::Unix => "unix",
        }
    }

    pub fn values(&self) -> [u64; 3] {
        self.values
    }
}

fn identity(file: &File) -> Result<[u64; 3], Error> {
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file)?;
        Ok([
            info.volume_serial_number(),
            info.file_index(),
            info.creation_time().unwrap_or(0),
        ])
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        let birth = m
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        Ok([m.dev(), m.ino(), birth])
    }
    #[cfg(not(any(windows, unix)))]
    Err(crate::corrupt("a stable filesystem identity is needed"))
}
