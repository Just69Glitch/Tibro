//! Explicit cached observation; polling only checks current source/service fences.
use super::shortcut_frontend::{Input, Pending};
use super::*;
use crate::words::{key, with};
use player_thumbnails::client::{CurrentMediaUsage, IndexedMediaUsage, MediaUsageUnavailable};
#[derive(Default)]
pub(in crate::app) struct Usage {
    requested: bool,
    observation: Option<Observation>,
    unavailable: Option<MediaUsageUnavailable>,
}
struct Observation {
    session: SessionId,
    source: player_state::SourceIdentity,
    usage: IndexedMediaUsage,
}
impl State {
    pub(in crate::app) fn invalidate_current_media_usage(&mut self) {
        self.current_media_usage = Usage::default();
    }
    pub(super) fn refresh_current_media_usage(&mut self) {
        self.current_media_usage = Usage {
            requested: true,
            ..Default::default()
        };
        let Some((session, source)) = self
            .processing_active()
            .map(|(session, source)| (session, source.clone()))
        else {
            self.current_media_usage.unavailable = Some(MediaUsageUnavailable::NoCurrentSource);
            return;
        };
        let Some(bridge) = &self.thumbnails else {
            self.current_media_usage.unavailable = Some(MediaUsageUnavailable::NoCacheOwner);
            return;
        };
        match bridge.current_media_usage(&source) {
            CurrentMediaUsage::Indexed(usage) => {
                self.current_media_usage.observation = Some(Observation {
                    session,
                    source,
                    usage,
                });
            }
            CurrentMediaUsage::Unavailable(reason) => {
                self.current_media_usage.unavailable = Some(reason)
            }
        }
    }
    pub(super) fn current_media_usage_observation(&self) -> CurrentMediaUsage {
        let Some((session, source)) = self.processing_active() else {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::NoCurrentSource);
        };
        let Some(bridge) = &self.thumbnails else {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::NoCacheOwner);
        };
        let Some(observed) = &self.current_media_usage.observation else {
            return CurrentMediaUsage::Unavailable(
                self.current_media_usage
                    .unavailable
                    .unwrap_or(MediaUsageUnavailable::NotPublished),
            );
        };
        if observed.session != session
            || &observed.source != source
            || !bridge.current_media_usage_is_current(&observed.usage)
        {
            return CurrentMediaUsage::Unavailable(MediaUsageUnavailable::StaleObservation);
        }
        CurrentMediaUsage::Indexed(observed.usage.clone())
    }
    pub(super) fn current_media_usage_summary(&self) -> String {
        if !self.current_media_usage.requested {
            return key::MESSAGES_STORAGE_CURRENT_MEDIA_INDEXED_PAYLOAD.into();
        }
        match self.current_media_usage_observation() {
            CurrentMediaUsage::Unavailable(reason) => {
                let reason = match reason {
                    MediaUsageUnavailable::NoCurrentSource => {
                        key::MESSAGES_STORAGE_NO_CURRENT_SOURCE
                    }
                    MediaUsageUnavailable::NoCacheOwner => {
                        key::MESSAGES_STORAGE_CACHE_SERVICE_DISABLED_UNAVAILABLE
                    }
                    MediaUsageUnavailable::NotPublished => {
                        key::MESSAGES_STORAGE_NOT_OBSERVED_SOURCE
                    }
                    MediaUsageUnavailable::OwnerUnavailable => {
                        key::MESSAGES_STORAGE_CACHE_SERVICE_UNAVAILABLE_CLOSED
                    }
                    MediaUsageUnavailable::StaleObservation => {
                        key::MESSAGES_STORAGE_SOURCE_CACHE_CHANGED_INSPECT
                    }
                };
                with(
                    key::MESSAGES_STORAGE_CURRENT_MEDIA_INDEXED_PAYLOAD_UNAVAILABLE,
                    &[&reason],
                )
            }
            CurrentMediaUsage::Indexed(value) => {
                let total = value.totals;
                let mut text = format!("{} · ", key::MESSAGES_STORAGE_CURRENT_MEDIA);
                text += &with(
                    key::MESSAGES_STORAGE_USAGE_OF_VIDEO,
                    &[
                        &total.entries,
                        &total.ready,
                        &total.staging,
                        &total.retired,
                        &total.actual_bytes,
                        &total.charged_bytes,
                    ],
                );
                for category in &value.categories {
                    let label = match category.category {
                        player_cache::Category::Preparation => key::MESSAGES_STORAGE_PREPARATION,
                        player_cache::Category::Thumbnail => key::MESSAGES_STORAGE_THUMBNAILS,
                        player_cache::Category::Font => key::MESSAGES_STORAGE_FONTS,
                    };
                    text += " · ";
                    text += &with(
                        key::MESSAGES_STORAGE_USAGE_OF_KIND,
                        &[
                            &category.entries,
                            &label,
                            &category.actual_bytes,
                            &category.charged_bytes,
                        ],
                    );
                }
                if value.incomplete {
                    let why = format!(
                        "{} unknown entries, scan incomplete: {}, root incomplete: {}, poisoned: {}",
                        value.unknown_entries_seen,
                        value.scan_incomplete,
                        value.root_usage_incomplete,
                        value.poisoned
                    );
                    text += " · ";
                    text += &with(key::MESSAGES_STORAGE_INCOMPLETE_OWNER_ACCOUNTING, &[&why]);
                }
                text
            }
        }
    }
}
pub(in crate::app) fn install_editor(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &Input,
    applying: &Rc<Cell<bool>>,
    pending: &Pending,
) {
    let state = state.clone();
    let input = input.clone();
    let applying = applying.clone();
    let pending = pending.clone();
    let weak = window.as_weak();
    window.on_current_media_usage_requested(move || {
        if applying.get() {
            return;
        }
        let mut state = state.borrow_mut();
        let results = pending.drain(&mut state, &input, true);
        state.refresh_current_media_usage();
        if let Some(window) = weak.upgrade() {
            for result in results {
                super::shortcut_frontend::effect(&window, result, &mut state);
            }
            state.flush_thumbnail_invalidations(&window);
            display(&window, &state);
        }
    });
}
pub(in crate::app) fn display(window: &PlayerWindow, state: &State) {
    window.set_current_media_usage_status(state.current_media_usage_summary().into());
}
