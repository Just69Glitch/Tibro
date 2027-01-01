//! The chapters that a film has itself.
use gstreamer as gst;

/// More than that is no list anybody reads.
pub(crate) const MAX_CHAPTERS: usize = 500;
const MAX_NAME: usize = 400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chapter {
    pub at_ms: u64,
    /// Can be empty.
    pub name: String,
}
impl Chapter {
    pub(crate) fn new(at_ms: u64, name: &str) -> Self {
        let mut end = name.len().min(MAX_NAME);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let name = name[..end].replace(char::is_control, " ").trim().to_owned();
        Self { at_ms, name }
    }
}

/// The chapters of an MP4 or MOV file, which GStreamer does not tell. Reads the file, so not for
/// the thread of the window.
pub fn mp4_chapters(path: &std::path::Path) -> Vec<Chapter> {
    crate::subtitle_session::tx3g_samples::chapters::read(path).unwrap_or_default()
}

/// Of several editions the first. Chapters in chapters are left out.
pub(crate) fn from_toc(toc: &gst::Toc) -> Vec<Chapter> {
    let entries = toc.entries();
    let edition = (entries.iter()).find(|entry| entry.entry_type() == gst::TocEntryType::Edition);
    let chapters = edition.map_or(entries.clone(), |edition| edition.sub_entries());
    let mut chapters: Vec<_> = (chapters.iter())
        .filter(|entry| entry.entry_type() == gst::TocEntryType::Chapter)
        .take(MAX_CHAPTERS)
        .filter_map(|entry| {
            let (start, _) = entry.start_stop_times()?;
            let tags = entry.tags();
            let name = tags
                .as_ref()
                .and_then(|tags| tags.get::<gst::tags::Title>());
            let name = name.as_ref().map_or("", |name| name.get());
            Some(Chapter::new(u64::try_from(start).ok()? / 1_000_000, name))
        })
        .collect();
    chapters.sort_by_key(|chapter| chapter.at_ms);
    chapters
}
