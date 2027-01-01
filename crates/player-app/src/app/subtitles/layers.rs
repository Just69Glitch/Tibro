//! Subtitle layers: which ones, how they look, and in which size.
use super::*;
use crate::words::{is, key};

impl State {
    pub(in crate::app) fn focused_id(&self) -> Option<player_state::LayerId> {
        self.subtitle_index
            .checked_sub(1)
            .and_then(|i| self.layers.get(i))
            .map(|l| l.id.clone())
    }

    pub(in crate::app) fn layer_action(&mut self, action: LiveAction, control: Control) -> bool {
        if let Control::Layer(id) | Control::LayerRemoval(id) = &control
            && self.removing_layer(id)
        {
            return false;
        }
        if let Some(id) = self.tracked(action, control) {
            if self.error.as_ref().is_some_and(|e| {
                is(
                    e,
                    key::MESSAGES_SUBTITLES_SUBTITLE_SELECTION_SETTINGS_REJECTED,
                )
            }) {
                self.error = None;
            }
            self.render_revision = id.0;
            self.install_layer_target();
            self.models_dirty = true;
            true
        } else {
            false
        }
    }

    pub(super) fn install_layer_target(&self) -> bool {
        (0..8).any(|_| {
            self.delivery.set_caption_target_preserving_display(
                self.delivery.accepted_key(),
                self.viewport_revision,
                self.render_revision,
            )
        })
    }

    pub(in crate::app) fn edit_caption_settings(
        &mut self,
        edit: CaptionEdit,
        update: impl FnOnce(&mut CaptionSettings),
    ) {
        let mut candidate = self.captions.clone();
        update(&mut candidate);
        if let Some(index) = self.subtitle_index.checked_sub(1)
            && let Some(layer) = self.layers.get(index)
        {
            let id = layer.id.clone();
            let action = match edit {
                CaptionEdit::Settings => LiveAction::LayerSettings {
                    id: id.clone(),
                    settings: candidate.clone(),
                },
                CaptionEdit::ResetStyle => LiveAction::ResetStyle(id.clone()),
                CaptionEdit::ResetTiming => LiveAction::ResetTiming(id.clone()),
            };
            if !self.layer_action(action, Control::Layer(id)) {
                return;
            }
            self.layers[index].settings = candidate.clone();
        } else if self.layers.is_empty() {
            let Some(id) = self.tracked(
                LiveAction::CaptionSettings(candidate.clone()),
                Control::LegacyCaption,
            ) else {
                return;
            };
            self.render_revision = id.0;
            self.install_target();
        }
        // With registered layers but no editing focus, only the local editor changes.
        self.captions = candidate;
    }

    pub(in crate::app) fn select_caption(&mut self) {
        if !self.layers.is_empty() {
            if let Some(layer) = self
                .subtitle_index
                .checked_sub(1)
                .and_then(|i| self.layers.get(i))
            {
                self.captions = layer.settings.clone();
            }
            return;
        }
        let selected = self
            .subtitle_index
            .checked_sub(1)
            .and_then(|i| self.subtitle_tracks.get(i))
            .map(|t| t.id.clone());
        if let Some(id) = self.queue(LiveAction::SelectSubtitle(selected)) {
            if self.error.as_ref().is_some_and(|e| {
                is(
                    e,
                    key::MESSAGES_SUBTITLES_SUBTITLE_SELECTION_SETTINGS_REJECTED,
                )
            }) {
                self.error = None;
            }
            self.render_revision = id.0;
            self.install_target();
        }
    }

    pub(in crate::app) fn removing_layer(&self, id: &player_state::LayerId) -> bool {
        self.pending_controls.iter().any(
            |(control, _)| matches!(control, Control::LayerRemoval(removing) if removing == id),
        )
    }

    // Compose later requests against earlier admitted removals. The native
    // snapshot remains authoritative for display, rejection and persistence.
    pub(in crate::app) fn selectable_layers(&self) -> impl Iterator<Item = &player_state::LayerId> {
        let pending = self.pending_control(&Control::LayerSelection);
        self.layers
            .iter()
            .map(|l| &l.id)
            .chain(
                self.desired_layers
                    .iter()
                    .filter(move |id| pending && !self.layers.iter().any(|l| &l.id == *id)),
            )
            .filter(|id| !self.removing_layer(id))
    }

    pub(in crate::app) fn enabled_layers(&self) -> Vec<player_state::LayerId> {
        if self.pending_control(&Control::LayerSelection) {
            return self
                .desired_layers
                .iter()
                .filter(|id| !self.removing_layer(id))
                .cloned()
                .collect();
        }
        // Preserve composition order from the last applied selection, then append new enables.
        let mut ids = self
            .snapshot
            .as_ref()
            .map_or_else(Vec::new, |s| s.enabled_subtitles.clone());
        ids.retain(|id| {
            self.layers
                .iter()
                .any(|l| &l.id == id && l.settings.enabled)
        });
        for layer in &self.layers {
            if layer.settings.enabled && !ids.contains(&layer.id) {
                ids.push(layer.id.clone());
            }
        }
        ids.retain(|id| !self.removing_layer(id));
        ids
    }

    pub(in crate::app) fn toggle_layer(&mut self, id: player_state::LayerId) {
        if self.removing_layer(&id) {
            return;
        }
        let mut ids = self.enabled_layers();
        if ids.contains(&id) {
            ids.retain(|old| old != &id);
        } else {
            ids.push(id);
        }
        self.layer_selection(ids);
    }

    pub(in crate::app) fn layer_selection(&mut self, ids: Vec<player_state::LayerId>) {
        if ids.len() > 4 {
            self.error = Some(key::MESSAGES_SUBTITLES_AT_MOST_FOUR_SUBTITLE.into());
            return;
        }
        if let Some(request) = self.tracked(
            LiveAction::EnableSelection(ids.clone()),
            Control::LayerSelection,
        ) {
            self.desired_layers = ids.clone();
            for layer in &mut self.layers {
                layer.settings.enabled = ids.contains(&layer.id);
            }
            self.render_revision = request.0;
            self.install_layer_target();
            // A keyed selection can precede its first native row. Refreshing
            // editor focus must not queue a legacy selection that disables it.
            if !self.layers.is_empty() {
                self.select_caption();
            }
            self.models_dirty = true;
        }
    }

    pub(in crate::app) fn install_target(&self) -> bool {
        // A concurrent native transition can change the accepted key between reads.
        // A failed bounded attempt defers all command sends until the next UI tick.
        (0..8).any(|_| {
            self.delivery.set_caption_target(
                self.delivery.accepted_key(),
                self.viewport_revision,
                self.render_revision,
            )
        })
    }

    pub(in crate::app) fn viewport(&mut self, viewport: CaptionViewport) {
        if viewport == self.viewport {
            return;
        }
        if self.target.is_none() {
            self.viewport = viewport;
            return;
        }
        self.enqueue_viewport(viewport);
    }

    pub(in crate::app) fn queue_viewport(&mut self) {
        self.enqueue_viewport(self.viewport);
    }

    pub(super) fn enqueue_viewport(&mut self, viewport: CaptionViewport) {
        let revision = self.viewport_revision + 1;
        if self
            .commands
            .push(LiveAction::Viewport { revision, viewport })
            .is_err()
        {
            // Keep the committed dimensions/revision and presenter target intact.
            // The next fitted-size observation retries this same resize after
            // the finite UI queue has room; no unreachable target is installed.
            return;
        }
        self.viewport = viewport;
        self.viewport_revision = revision;
        self.install_target();
    }

    pub(in crate::app) fn cancel_external_retry(&mut self, id: &player_state::LayerId) {
        let waiting = self.pending_import.as_ref().is_some_and(|request| {
            request.session.0 == self.delivery.accepted_key().session
                && request.reuse.as_ref() == Some(id)
        });
        if waiting {
            self.pending_import = None;
        }
        // A waiting request already superseded any earlier import. Removing
        // it must not revive that import or free the worker's single slot.
        if let Some(flight) = &self.load_flight
            && let LoadPurpose::Import(reuse) = &flight.purpose
            && (waiting || reuse.as_ref() == Some(id))
        {
            self.discarded_import_ticket = Some(flight.ticket);
        }
    }
}
