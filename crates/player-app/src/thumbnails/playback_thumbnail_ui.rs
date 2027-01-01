//! Bounded UI-thread handoff for maintained-player thumbnail diagnostics.
#![forbid(unsafe_code)]

use crate::{
    PlayerWindow,
    playback_thumbnails::{PlaybackThumbnails, ThumbnailBinding},
};
use player_engine::live_contracts::ThumbnailMetadata;
use player_state::ItemId;
use player_thumbnails::{
    RgbImage,
    client::{ClientState, SlotState, Snapshot},
};
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};
use std::sync::Arc;

pub(crate) struct PlaylistPosterImage {
    pub(crate) token: player_state::playlist::EntryToken,
    pub(crate) state: SlotState,
    pub(crate) image: Image,
}

struct ImageMemo {
    rgb: Arc<RgbImage>,
    image: Image,
}

/// UI-owned image handles only: one current poster and one current hover.
/// Poll revisions and statistics never become an image history.
#[derive(Default)]
pub struct PlaybackThumbnailUi {
    poster: Option<ImageMemo>,
    hover: Option<ImageMemo>,
    /// The last picture of the open strip that was shown.
    swift: Option<ImageMemo>,
    pixel_copies: u64,
    playlist: Vec<ImageMemo>,
}

impl PlaybackThumbnailUi {
    pub(crate) fn apply_playlist(
        &mut self,
        bridge: &PlaybackThumbnails,
        publish: impl FnOnce(&[PlaylistPosterImage]),
    ) -> bool {
        let Some(view) = bridge.playlist_view() else {
            self.playlist.clear();
            return false;
        };
        if !bridge.is_playlist_current(&view) {
            self.playlist.clear();
            return false;
        }
        let mut memo: Vec<ImageMemo> = Vec::with_capacity(16);
        let rows: Vec<_> = view
            .rows
            .iter()
            .map(|row| {
                let rgb = (row.state == SlotState::Ready)
                    .then_some(row.image.as_ref())
                    .flatten();
                let old = rgb.and_then(|rgb| {
                    self.playlist
                        .iter()
                        .chain(memo.iter())
                        .find(|memo| Arc::ptr_eq(&memo.rgb, rgb))
                });
                let (image, copied) = prepare(rgb, old);
                self.pixel_copies = self.pixel_copies.saturating_add(u64::from(copied));
                if let Some(rgb) = rgb {
                    memo.push(ImageMemo {
                        rgb: rgb.clone(),
                        image: image.clone(),
                    });
                }
                PlaylistPosterImage {
                    token: row.token.clone(),
                    state: row.state,
                    image,
                }
            })
            .collect();
        if !bridge.is_playlist_current(&view) {
            self.playlist.clear();
            return false;
        }
        self.playlist = memo;
        publish(&rows);
        true
    }
    /// Production handoff always derives authority from the real bridge and
    /// checks the coordinator's current worker-owned tuple independently.
    pub fn apply(
        &mut self,
        ui: &PlayerWindow,
        bridge: &PlaybackThumbnails,
        session_id: u64,
        item_id: Option<&ItemId>,
        metadata: Option<&ThumbnailMetadata>,
    ) -> bool {
        let Some(view) = bridge.view() else {
            self.invalidate_all(ui);
            ui.set_thumbnail_status("Unavailable".into());
            return false;
        };
        let shown = self.apply_with_currentness_for_diagnostic(
            ui,
            &view.binding,
            &view.snapshot,
            (session_id, item_id, metadata),
            || bridge.is_current(&view),
        );
        if shown {
            self.show_swift(ui, bridge);
        }
        shown
    }
    /// Straight after the pointer has moved, and whenever a nearer picture may be there.
    pub(crate) fn show_swift(&mut self, ui: &PlayerWindow, bridge: &PlaybackThumbnails) {
        let Some(rgb) = bridge.swift_picture() else {
            return;
        };
        let (image, copied) = prepare(Some(&rgb), self.swift.as_ref());
        self.pixel_copies = self.pixel_copies.saturating_add(u64::from(copied));
        ui.set_thumbnail_hover_image(image.clone());
        ui.set_thumbnail_hover_visible(true);
        self.swift = Some(ImageMemo { rgb, image });
    }

    /// Called synchronously after hover moves, leaves or transport revocation.
    pub fn invalidate_hover(&mut self, ui: &PlayerWindow) {
        self.hover = None;
        ui.set_thumbnail_hover_image(Image::default());
        ui.set_thumbnail_hover_visible(false);
        ui.set_thumbnail_hover_time("".into());
        ui.set_thumbnail_status("No hover".into());
    }

    /// Called synchronously after source, cache-clear and Close intents.
    pub fn invalidate_all(&mut self, ui: &PlayerWindow) {
        self.invalidate_hover(ui);
        self.poster = None;
        self.playlist.clear();
        ui.set_thumbnail_poster(Image::default());
        ui.set_thumbnail_status("No previews".into());
    }

    /// Saturating count of actual successful RGB-to-Slint conversions, including
    /// conversions discarded by the second authority check. No work history.
    pub fn pixel_copy_count(&self) -> u64 {
        self.pixel_copies
    }

    /// Controlled-currentness seam for the full real component handoff. Tests
    /// may supply captured Client snapshots; production must call `apply`.
    /// This cannot manufacture the bridge's private publication authority.
    #[doc(hidden)]
    pub fn apply_with_currentness_for_diagnostic(
        &mut self,
        ui: &PlayerWindow,
        binding: &ThumbnailBinding,
        snapshot: &Snapshot,
        current: (u64, Option<&ItemId>, Option<&ThumbnailMetadata>),
        is_current: impl Fn() -> bool,
    ) -> bool {
        let (session_id, item_id, metadata) = current;
        if !matches_current_tuple(binding, session_id, item_id, metadata)
            || snapshot.state != ClientState::Ready
            || snapshot.failure.is_some()
            || snapshot.active_id != Some(binding.entry_id)
            || snapshot.posters.len() > 16
            || current_poster(&snapshot.posters, binding.entry_id).is_none()
            || !is_current()
        {
            self.invalidate_all(ui);
            ui.set_thumbnail_status("Unavailable".into());
            return false;
        }
        let poster =
            current_poster(&snapshot.posters, binding.entry_id).expect("checked current poster");
        let poster_rgb = (poster.state == SlotState::Ready)
            .then_some(poster.image.as_ref())
            .flatten();
        let hover_time = snapshot
            .hover
            .representative_ns
            .filter(|n| *n < binding.duration_ns);
        let hover_rgb = (snapshot.hover.state == SlotState::Ready
            && snapshot
                .hover
                .requested_ns
                .is_some_and(|n| n < binding.duration_ns)
            && hover_time.is_some())
        .then_some(snapshot.hover.image.as_ref())
        .flatten();
        let (poster_image, poster_copied) = prepare(poster_rgb, self.poster.as_ref());
        // While the pointer moves on, the last picture stays until the next one is made.
        let waiting =
            snapshot.hover.requested_ns.is_some() && snapshot.hover.state == SlotState::Pending;
        let hover_rgb = hover_rgb
            .cloned()
            .or_else(|| Some(self.hover.as_ref().filter(|_| waiting)?.rgb.clone()));
        let (hover_image, hover_copied) = prepare(hover_rgb.as_ref(), self.hover.as_ref());
        self.pixel_copies = self
            .pixel_copies
            .saturating_add(u64::from(poster_copied))
            .saturating_add(u64::from(hover_copied));
        // The owner can revoke while the bounded buffers are copied. Neither
        // memo nor displayed property accepts those pixels until this check.
        if !is_current() {
            self.invalidate_all(ui);
            ui.set_thumbnail_status("Unavailable".into());
            return false;
        }
        let poster_usable = poster_image.size().width > 0;
        let hover_usable = hover_image.size().width > 0;
        self.poster = poster_rgb.map(|rgb| ImageMemo {
            rgb: rgb.clone(),
            image: poster_image.clone(),
        });
        self.hover = hover_rgb.map(|rgb| ImageMemo {
            rgb: rgb.clone(),
            image: hover_image.clone(),
        });
        ui.set_thumbnail_poster(poster_image);
        ui.set_thumbnail_hover_image(hover_image);
        ui.set_thumbnail_hover_visible(hover_usable);
        ui.set_thumbnail_hover_time(if hover_usable {
            hover_time
                .map(|time| format!("{:.3} s", time as f64 / 1e9))
                .unwrap_or_default()
                .into()
        } else {
            "".into()
        });
        let hover_status = if snapshot.hover.requested_ns.is_none() {
            "No hover"
        } else {
            slot_status(snapshot.hover.state, hover_usable)
        };
        ui.set_thumbnail_status(
            format!(
                "Poster {} · Hover {}",
                slot_status(poster.state, poster_usable),
                hover_status
            )
            .into(),
        );
        true
    }
}

fn matches_current_tuple(
    binding: &ThumbnailBinding,
    session_id: u64,
    item_id: Option<&ItemId>,
    metadata: Option<&ThumbnailMetadata>,
) -> bool {
    metadata.is_some_and(|metadata| {
        binding.entry_id != 0
            && binding.session_id == session_id
            && binding.item_id.as_ref() == item_id
            && binding.source == metadata.source
            && binding.duration_ns == metadata.duration_ns
            && binding.duration_ns > 0
            && binding.duration_ns <= i64::MAX as u64
            && binding.video_ordinal == metadata.video_ordinal
            && binding.video_ordinal < 128
    })
}

fn image(rgb: &RgbImage) -> Option<Image> {
    let expected = usize::try_from(rgb.width)
        .ok()?
        .checked_mul(usize::try_from(rgb.height).ok()?)?
        .checked_mul(3)?;
    if rgb.width == 0 || rgb.height == 0 || expected > 2_073_600 || expected != rgb.pixels.len() {
        return None;
    }
    Some(Image::from_rgb8(
        SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&rgb.pixels, rgb.width, rgb.height),
    ))
}

fn prepare(rgb: Option<&Arc<RgbImage>>, memo: Option<&ImageMemo>) -> (Image, bool) {
    let Some(rgb) = rgb else {
        return (Image::default(), false);
    };
    if let Some(memo) = memo.filter(|memo| Arc::ptr_eq(&memo.rgb, rgb)) {
        return (memo.image.clone(), false);
    }
    match image(rgb) {
        Some(image) => (image, true),
        None => (Image::default(), false),
    }
}

fn slot_status(state: SlotState, usable: bool) -> &'static str {
    match state {
        SlotState::Pending => "Pending",
        SlotState::Ready if usable => "Ready",
        SlotState::Ready | SlotState::Unavailable => "Unavailable",
    }
}

fn current_poster(
    posters: &[player_thumbnails::client::Poster],
    entry_id: u64,
) -> Option<&player_thumbnails::client::Poster> {
    posters.iter().find(|poster| poster.id == entry_id)
}
