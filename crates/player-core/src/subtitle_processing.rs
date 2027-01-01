//! Independent subtitle preparation authority; display/default selection is separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubtitleProcessingPreferences {
    pub separation_enabled: bool,
}
impl Default for SubtitleProcessingPreferences {
    fn default() -> Self {
        Self {
            separation_enabled: true,
        }
    }
}
