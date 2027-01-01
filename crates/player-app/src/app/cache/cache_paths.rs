//! Explicit cache-path inspection through the app's attached thumbnail bridge.
use super::State;

impl State {
    /// The folder that the user chose, or the usual one.
    pub(in crate::app) fn inspect_cache_paths_root(&self) -> Option<std::path::PathBuf> {
        let bridge = self.thumbnails.as_ref().filter(|_| !self.shutdown)?;
        let root = bridge.inspect_root_attestation().ok()?;
        Some(root.canonical_parent().to_owned())
    }
}
