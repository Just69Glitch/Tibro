//! Additive explicit category/all control on the existing fenced Client owner.
use super::*;
use player_cache::ClearScope;
use player_core::jobs::CancelDisposition;
impl Client {
    pub fn request_derived_cache_clear(
        &self,
        scope: ClearScope,
    ) -> Result<u64, MediaClearSubmitError> {
        match scope {
            ClearScope::Media(source) => self.request_media_clear(source),
            scope => media_clear_control::request_derived(self, scope),
        }
    }
    pub fn cancel_derived_cache_clear(&self, fence: u64) -> CancelDisposition {
        self.cancel_media_clear(fence)
    }
}
