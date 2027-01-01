//! Actual initialized destination identity, retained even for partial outcomes.
use super::*;

impl MigrationCopyReport {
    pub fn initialized_destination(&self) -> Option<&RootAttestation> {
        self.initialized_root.as_ref()
    }
}
