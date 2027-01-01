//! Fresh-root creation refuses existing namespaces at the atomic directory step.
use super::*;

impl Cache {
    /// Initialize a new managed root; never recover or adopt an existing root.
    /// AlreadyExists is refused before inspecting marker, lock or index files.
    pub fn create_new(options: CacheOptions) -> Result<Self, CacheError> {
        let index_limits = options.limits;
        Self::open_with_creation_mode(options, index_limits, true)
    }
}
