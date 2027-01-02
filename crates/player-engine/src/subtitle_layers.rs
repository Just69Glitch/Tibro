//! Stable subtitle collection owned by the serialized playback thread.
use crate::external_subtitles::{ExternalMetadata, ExternalRuntime, PreparedExternal};
use crate::{
    caption_runtime::{CaptionRuntime, CaptionSettings, CaptionViewport},
    live_contracts::{CaptionStatus, SubtitleLayer},
    local_subtitles::LocalSubtitle,
    profiling::Profiler,
    session::{MediaInfo, TrackDescriptor, TrackId, TrackKind},
    subtitle_session::{CaptionScan, CaptionSource},
};
use player_core::subtitle_policy::SubtitlePreferences;
use player_state::{LayerId, SubtitleSource, TrackKey};
use player_subtitles::{SubtitleFrame, SubtitleImage, SubtitleStyle};

/// How the user wants all subtitles to look, in every film. Empty fields leave it to the file.
static GENERAL: std::sync::Mutex<Option<SubtitleStyle>> = std::sync::Mutex::new(None);
/// Counts from now on, also in a film that is open.
pub fn set_general_look(look: SubtitleStyle) {
    *GENERAL.lock().unwrap_or_else(|e| e.into_inner()) = Some(look);
}
/// The settings of the film come first, then the general look.
pub fn with_general_look(own: &SubtitleStyle) -> SubtitleStyle {
    let general = GENERAL.lock().unwrap_or_else(|e| e.into_inner());
    general
        .as_ref()
        .map_or_else(|| own.clone(), |look| filled(own, look))
}
fn filled(own: &SubtitleStyle, look: &SubtitleStyle) -> SubtitleStyle {
    SubtitleStyle {
        override_policy: own.override_policy,
        font_family: own.font_family.clone().or_else(|| look.font_family.clone()),
        font_size: own.font_size.or(look.font_size),
        color: own.color.or(look.color),
        outline: own.outline.or(look.outline),
        outline_color: own.outline_color.or(look.outline_color),
        background: own.background.or(look.background),
        // An own outline would otherwise lose against the general box.
        background_size: own.background_size.or(own.outline).or(look.background_size),
        alignment: own.alignment.or(look.alignment),
        margin_left: own.margin_left.or(look.margin_left),
        margin_right: own.margin_right.or(look.margin_right),
        margin_vertical: own.margin_vertical.or(look.margin_vertical),
    }
}

pub enum LayerPreparation {
    Embedded(TrackId),
    External(player_state::SourceIdentity, bool),
    ExternalMetadata(player_state::SourceIdentity, bool),
}
pub enum PreparedLayer {
    Embedded(Box<CaptionScan>),
    External(PreparedExternal),
    ExternalMetadata(ExternalMetadata),
}
enum Runtime {
    Embedded(Box<CaptionRuntime>),
    External(Box<ExternalRuntime>),
}
mod placement;

impl Runtime {
    fn plain_text(&self) -> bool {
        match self {
            Self::Embedded(runtime) => runtime.plain_text(),
            Self::External(runtime) => runtime.plain_text(),
        }
    }

    fn invalidate(&mut self) {
        match self {
            Self::Embedded(r) => r.invalidate(),
            Self::External(r) => r.invalidate(),
        }
    }
    fn set_output_limit(&mut self, b: usize, i: usize) {
        match self {
            Self::Embedded(r) => r.set_output_limit(b, i),
            Self::External(r) => r.set_output_limit(b, i),
        }
    }
    fn render(
        &mut self,
        t: i64,
        s: &CaptionSettings,
        v: CaptionViewport,
        f: bool,
    ) -> Result<Option<SubtitleFrame>, crate::subtitle_session::CaptionFailure> {
        match self {
            Self::Embedded(r) => r.render(t, s, v, f),
            Self::External(r) => r.render(t, s, v, f),
        }
    }
}

pub const MAX_LAYERS: usize = 16;
/// The exact bounded registration order used by playback and state import.
/// Unsupported metadata may occupy only the slots left by usable text tracks.
pub fn embedded_layer_ids(source: &CaptionSource) -> Vec<(TrackId, LayerId)> {
    let mut result = Vec::new();
    for preexisting in [true, false] {
        for track in source
            .media_info()
            .tracks
            .iter()
            .filter(|track| {
                source.streams().iter().any(|stream| {
                    stream.track_id() == &track.id && stream.preexisting_candidate() == preexisting
                })
            })
            .take(MAX_LAYERS - result.len())
        {
            result.push((
                track.id.clone(),
                LayerId(format!("embedded-subtitle-{}", track.source_index)),
            ));
        }
    }
    result
}
pub const MAX_ENABLED: usize = 4;
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_OUTPUT_IMAGES: usize = 256;

pub fn track_key(track: &TrackDescriptor) -> Option<TrackKey> {
    let kind = match track.kind {
        TrackKind::Audio => player_state::TrackKind::Audio,
        TrackKind::Subtitle => player_state::TrackKind::Subtitle,
        _ => return None,
    };
    Some(TrackKey {
        source_index: track.source_index,
        kind,
        codec: track.codec.clone(),
        language: track.language.clone(),
        title: track.title.clone(),
    })
}
pub fn resolve_track(info: &MediaInfo, key: &TrackKey) -> Option<TrackId> {
    info.tracks
        .iter()
        .find(|t| track_key(t).as_ref() == Some(key))
        .map(|t| t.id.clone())
}
struct Layer {
    snapshot: SubtitleLayer,
    generation: u64,
    runtime: Option<Runtime>,
    refresh_identity: bool,
    output: Vec<SubtitleImage>,
    pending: bool,
    configuration_failure: Option<String>,
    unsupported_failure: Option<crate::subtitle_session::CaptionFailure>,
    // Accounts the bounded renderer replay reservation, codec, fonts and disk.
    resources: (usize, usize, u64),
}
impl Layer {
    // Selection, retry and repaired configurations must all recheck the source.
    // Inactive external layers still need the metadata-only freshness check.
    fn schedule_preparation(&mut self) {
        let external = matches!(self.snapshot.source, SubtitleSource::External(_));
        self.pending = self.unsupported_failure.is_none()
            && (external
                || (self.snapshot.settings.enabled && self.snapshot.native_track.is_some()));
        self.snapshot.status = if let Some(error) = &self.unsupported_failure {
            CaptionStatus::Failed(error.to_string())
        } else if self.pending {
            CaptionStatus::Preparing
        } else if self.snapshot.native_track.is_none() && !external {
            CaptionStatus::Failed("embedded source unavailable".into())
        } else {
            CaptionStatus::Disabled
        };
    }
}
pub struct SubtitleLayers {
    layers: Vec<Layer>,
    enabled: Vec<LayerId>,
    next_generation: u64,
    processing_enabled: bool,
    dirty: bool,
    profiler: Profiler,
}
impl SubtitleLayers {
    /// Compatibility constructor: select the first intrinsically supported layer.
    pub fn new(source: &CaptionSource, profiler: Profiler) -> Self {
        let mut result = Self::registered(source, profiler, &[], &SubtitlePreferences::default());
        if let Some(id) = result.layers.iter().find_map(|layer| {
            source
                .streams()
                .iter()
                .any(|stream| {
                    layer.snapshot.native_track.as_ref() == Some(stream.track_id())
                        && stream.preexisting_candidate()
                })
                .then(|| layer.snapshot.id.clone())
        }) {
            result.select(vec![id], 0).unwrap();
        }
        result
    }
    /// Maintained-player constructor; native metadata and intrinsic support are
    /// independent of mutable presentation status and runtime explicit selection.
    pub fn new_with_selection(
        source: &CaptionSource,
        profiler: Profiler,
        preferences: &SubtitlePreferences,
        files: &[LocalSubtitle],
    ) -> Result<Self, String> {
        let mut result = Self::registered(source, profiler, files, preferences);
        result.choose(source, preferences, files)?;
        Ok(result)
    }
    /// Adds files that were found next to the film. One that the user added stays as it is, and
    /// one that was found before keeps its settings.
    pub(crate) fn offer(&mut self, files: &[LocalSubtitle], source: &CaptionSource) {
        for file in files {
            // Rows full of pictures that cannot be shown make room.
            if self.layers.len() >= MAX_LAYERS
                && self.index(&file.id).is_err()
                && let Some(useless) = (self.layers.iter()).rposition(|layer| {
                    layer.unsupported_failure.is_some() && !layer.snapshot.settings.enabled
                })
            {
                self.layers.remove(useless);
            }
            let identity = SubtitleSource::External(file.identity.clone());
            let _ = self.register(file.id.clone(), identity, source, 0);
        }
    }
    pub(crate) fn nothing_usable(&self) -> bool {
        (self.layers.iter()).all(|layer| layer.unsupported_failure.is_some())
    }
    /// The first choice for a film: files next to it come before its own tracks.
    pub(crate) fn choose(
        &mut self,
        source: &CaptionSource,
        preferences: &SubtitlePreferences,
        files: &[LocalSubtitle],
    ) -> Result<(), String> {
        let file = |layer: &Layer| files.iter().position(|file| file.id == layer.snapshot.id);
        let mut order: Vec<&Layer> = self.layers.iter().collect();
        order.sort_by_key(|layer| file(layer).unwrap_or(files.len()));
        let hints: Vec<_> = order
            .iter()
            .map(|layer| {
                if let Some(at) = file(layer) {
                    return files[at].name.hint(preferences);
                }
                let track = source
                    .media_info()
                    .tracks
                    .iter()
                    .find(|track| layer.snapshot.native_track.as_ref() == Some(&track.id));
                let eligible = source.streams().iter().any(|stream| {
                    layer.snapshot.native_track.as_ref() == Some(stream.track_id())
                        && stream.preexisting_candidate()
                });
                player_core::subtitle_policy::SubtitleTrackHint {
                    language: track.and_then(|track| track.language.as_deref()),
                    title: track.and_then(|track| track.title.as_deref()),
                    is_default: track.is_some_and(|track| track.is_default),
                    eligible,
                }
            })
            .collect();
        let decision =
            player_core::subtitle_policy::resolve_subtitle_selection(preferences, &hints)
                .map_err(|error| error.to_string())?;
        if let Some(index) = decision.selected_index {
            let chosen = order[index].snapshot.id.clone();
            self.select(vec![chosen], 0)?;
        }
        Ok(())
    }
    fn registered(
        source: &CaptionSource,
        profiler: Profiler,
        files: &[LocalSubtitle],
        preferences: &SubtitlePreferences,
    ) -> Self {
        let mut result = Self {
            layers: vec![],
            enabled: vec![],
            next_generation: 0,
            processing_enabled: true,
            dirty: true,
            profiler,
        };
        for file in files {
            if file.name.is_wanted(preferences) {
                result.offer(std::slice::from_ref(file), source);
            }
        }
        result.fill_with_tracks(source);
        result.offer(files, source);
        result
    }
    /// The tracks of the film that have no row yet, as far as there is room.
    pub(crate) fn fill_with_tracks(&mut self, source: &CaptionSource) {
        for (track_id, layer) in embedded_layer_ids(source) {
            if self.layers.len() >= MAX_LAYERS {
                break;
            }
            if self.index(&layer).is_ok() {
                continue;
            }
            let track = source
                .media_info()
                .tracks
                .iter()
                .find(|track| track.id == track_id)
                .expect("inventory comes from this acquired source");
            self.register(
                layer,
                SubtitleSource::Embedded(track_key(track).unwrap()),
                source,
                0,
            )
            .expect("bounded discovered layer");
        }
    }

    pub fn snapshots(&self) -> Vec<SubtitleLayer> {
        self.layers
            .iter()
            .map(|l| {
                let mut snapshot = l.snapshot.clone();
                if !self.processing_enabled {
                    snapshot.status = CaptionStatus::Disabled;
                }
                snapshot
            })
            .collect()
    }
    pub fn processing_enabled(&self) -> bool {
        self.processing_enabled
    }
    /// Suspend processing without rewriting selection, source identity or style.
    /// A result admitted before suspension can never match a resumed generation.
    pub fn set_processing_enabled(&mut self, enabled: bool) -> bool {
        if self.processing_enabled == enabled {
            return false;
        }
        self.processing_enabled = enabled;
        for index in 0..self.layers.len() {
            let generation = self.generation();
            let layer = &mut self.layers[index];
            layer.generation = generation;
            if !enabled {
                layer.pending |=
                    layer.runtime.is_some() || layer.snapshot.status == CaptionStatus::Preparing;
                layer.runtime = None;
                layer.resources = (0, 0, 0);
                layer.output.clear();
            } else if layer.pending {
                layer.snapshot.status = CaptionStatus::Preparing;
            }
        }
        self.dirty = true;
        true
    }
    pub fn enabled(&self) -> Vec<LayerId> {
        self.enabled.clone()
    }
    pub fn id_for_track(&self, id: &TrackId) -> Option<LayerId> {
        self.layers
            .iter()
            .find(|l| l.snapshot.native_track.as_ref() == Some(id))
            .map(|l| l.snapshot.id.clone())
    }
    fn index(&self, id: &LayerId) -> Result<usize, String> {
        self.layers
            .iter()
            .position(|l| &l.snapshot.id == id)
            .ok_or_else(|| "unknown subtitle layer".into())
    }
    fn generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }
    pub fn register(
        &mut self,
        id: LayerId,
        source_ref: SubtitleSource,
        source: &CaptionSource,
        revision: u64,
    ) -> Result<(), String> {
        if let Some(index) = self.layers.iter().position(|l| l.snapshot.id == id) {
            let valid_replace = matches!((&self.layers[index].snapshot.source,&source_ref),
                (SubtitleSource::External(old),SubtitleSource::External(new)) if old.canonical_path==new.canonical_path && new.canonical_path.len()<=4096 && !new.canonical_path.contains('\0'));
            if !valid_replace {
                return Err("only same-path external replacement is allowed".into());
            }
            let generation = self.generation();
            let layer = &mut self.layers[index];
            layer.snapshot.source = source_ref;
            layer.snapshot.revision = revision;
            layer.generation = generation;
            layer.runtime = None;
            layer.output.clear();
            layer.resources = (0, 0, 0);
            layer.refresh_identity = false;
            layer.pending = layer.configuration_failure.is_none();
            layer.snapshot.status = if let Some(error) = &layer.configuration_failure {
                CaptionStatus::Failed(error.clone())
            } else {
                CaptionStatus::Preparing
            };
            self.dirty = true;
            return Ok(());
        }
        if id.0.is_empty()
            || id.0.len() > 4096
            || self.layers.len() >= MAX_LAYERS
            || self
                .layers
                .iter()
                .any(|l| l.snapshot.id == id || l.snapshot.source == source_ref || matches!((&l.snapshot.source,&source_ref),(SubtitleSource::External(a),SubtitleSource::External(b)) if a.canonical_path==b.canonical_path))
        {
            return Err("invalid, duplicate or excess subtitle layer".into());
        }
        let bounded_text =
            |text: &str| !text.is_empty() && text.len() <= 4096 && !text.contains('\0');
        let valid_source = match &source_ref {
            SubtitleSource::Embedded(key) => {
                key.kind == player_state::TrackKind::Subtitle
                    && bounded_text(&key.codec)
                    && key
                        .language
                        .as_ref()
                        .is_none_or(|s| s.len() <= 4096 && !s.contains('\0'))
                    && key
                        .title
                        .as_ref()
                        .is_none_or(|s| s.len() <= 4096 && !s.contains('\0'))
            }
            SubtitleSource::External(identity) => {
                bounded_text(&identity.canonical_path)
                    && std::path::Path::new(&identity.canonical_path).is_absolute()
            }
        };
        if !valid_source {
            return Err("invalid or oversized subtitle source metadata".into());
        }
        let native_track = match &source_ref {
            SubtitleSource::Embedded(key) => source
                .resolve_caption_track(key)
                .filter(|id| source.streams().iter().any(|s| s.track_id() == id)),
            SubtitleSource::External(_) => None,
        };
        if native_track.as_ref().is_some_and(|track| {
            self.layers
                .iter()
                .any(|layer| layer.snapshot.native_track.as_ref() == Some(track))
        }) {
            return Err("duplicate physical subtitle track alias".into());
        }
        let external = matches!(source_ref, SubtitleSource::External(_));
        let unsupported_failure = native_track.as_ref().and_then(|id| {
            source
                .streams()
                .iter()
                .find(|stream| stream.track_id() == id)
                .and_then(|stream| stream.unsupported_failure())
        });
        let status = if external {
            CaptionStatus::Preparing
        } else if let Some(error) = &unsupported_failure {
            CaptionStatus::Failed(error.to_string())
        } else if native_track.is_some() {
            CaptionStatus::Disabled
        } else {
            CaptionStatus::Failed("embedded source unavailable".into())
        };
        let generation = self.generation();
        let settings = CaptionSettings {
            enabled: false,
            ..Default::default()
        };
        self.layers.push(Layer {
            snapshot: SubtitleLayer {
                id,
                source: source_ref,
                native_track,
                settings,
                status,
                revision,
            },
            generation,
            runtime: None,
            refresh_identity: false,
            output: vec![],
            pending: external,
            configuration_failure: None,
            unsupported_failure,
            resources: (0, 0, 0),
        });
        self.dirty = true;
        Ok(())
    }
    pub fn select(&mut self, ids: Vec<LayerId>, revision: u64) -> Result<(), String> {
        if ids.len() > MAX_ENABLED {
            return Err("at most four enabled subtitle layers".into());
        }
        for (n, id) in ids.iter().enumerate() {
            self.index(id)?;
            if ids[..n].contains(id) {
                return Err("duplicate enabled subtitle layer".into());
            }
        }
        for index in 0..self.layers.len() {
            let enabled = ids.contains(&self.layers[index].snapshot.id);
            if self.layers[index].snapshot.settings.enabled != enabled {
                let generation = self.generation();
                let layer = &mut self.layers[index];
                layer.generation = generation;
                layer.snapshot.settings.enabled = enabled;
                layer.snapshot.revision = revision;
                layer.output.clear();
                if !enabled {
                    layer.runtime = None;
                    layer.resources = (0, 0, 0);
                    layer.pending = false;
                    layer.snapshot.status = CaptionStatus::Disabled;
                } else if let Some(error) = &layer.configuration_failure {
                    layer.pending = false;
                    layer.snapshot.status = CaptionStatus::Failed(error.clone());
                } else {
                    layer.schedule_preparation();
                }
            }
        }
        self.enabled = ids;
        self.dirty = true;
        Ok(())
    }
    pub fn settings(
        &mut self,
        id: &LayerId,
        settings: CaptionSettings,
        revision: u64,
    ) -> Result<(), String> {
        validate_settings(&settings)?;
        let index = self.index(id)?;
        if self.layers[index].snapshot.settings.enabled != settings.enabled {
            let mut ids = self.enabled.clone();
            ids.retain(|old| old != id);
            if settings.enabled {
                ids.push(id.clone());
            }
            self.select(ids, revision)?;
        }
        let layer = &mut self.layers[index];
        layer.snapshot.settings = settings;
        if layer.configuration_failure.take().is_some() {
            layer.schedule_preparation();
        }
        layer.snapshot.revision = revision;
        if let Some(runtime) = &mut layer.runtime {
            runtime.invalidate();
        }
        layer.output.clear();
        self.dirty = true;
        Ok(())
    }
    /// Restored settings keep their original values for editing/recovery. An
    /// unsupported layer never prevents common A/V or another layer becoming Ready.
    pub fn restore_settings(
        &mut self,
        id: &LayerId,
        settings: CaptionSettings,
        revision: u64,
    ) -> Result<(), String> {
        if let Err(error) = validate_settings(&settings) {
            let index = self.index(id)?;
            let layer = &mut self.layers[index];
            layer.snapshot.settings = settings;
            layer.snapshot.revision = revision;
            layer.snapshot.status = CaptionStatus::Failed(error.clone());
            layer.configuration_failure = Some(error);
            layer.pending = false;
            layer.runtime = None;
            layer.output.clear();
            layer.resources = (0, 0, 0);
            self.dirty = true;
            Ok(())
        } else {
            self.settings(id, settings, revision)
        }
    }
    pub fn reset(&mut self, id: &LayerId, timing: bool, revision: u64) -> Result<(), String> {
        let mut settings = self.layers[self.index(id)?].snapshot.settings.clone();
        if timing {
            settings.offset_ms = 0;
        } else {
            let default = CaptionSettings::default();
            settings.style = default.style;
            settings.font_policy = default.font_policy;
        }
        if self.layers[self.index(id)?].configuration_failure.is_some() {
            self.restore_settings(id, settings, revision)
        } else {
            self.settings(id, settings, revision)
        }
    }
    pub fn remove(&mut self, id: &LayerId) -> Result<(), String> {
        let index = self.index(id)?;
        self.layers.remove(index);
        self.enabled.retain(|old| old != id);
        self.dirty = true;
        Ok(())
    }
    pub fn retry(&mut self, id: &LayerId, revision: u64) -> Result<(), String> {
        let index = self.index(id)?;
        validate_settings(&self.layers[index].snapshot.settings)?;
        let generation = self.generation();
        let layer = &mut self.layers[index];
        layer.generation = generation;
        layer.runtime = None;
        layer.output.clear();
        layer.resources = (0, 0, 0);
        layer.snapshot.revision = revision;
        layer.refresh_identity = matches!(layer.snapshot.source, SubtitleSource::External(_));
        layer.schedule_preparation();
        self.dirty = true;
        Ok(())
    }
    pub fn invalidate(&mut self) {
        for layer in &mut self.layers {
            if let Some(runtime) = &mut layer.runtime {
                runtime.invalidate();
            }
            layer.output.clear();
        }
        self.dirty = true;
    }
    pub fn pending(&mut self) -> Option<(LayerId, u64, TrackId)> {
        if !self.processing_enabled {
            return None;
        }
        let id = self
            .enabled
            .iter()
            .find(|id| {
                self.layers.iter().any(|l| {
                    &l.snapshot.id == *id && l.pending && l.snapshot.native_track.is_some()
                })
            })?
            .clone();
        let layer = self
            .layers
            .iter_mut()
            .find(|l| l.snapshot.id == id)
            .unwrap();
        layer.pending = false;
        Some((id, layer.generation, layer.snapshot.native_track.clone()?))
    }
    pub fn has_pending_preparation(&self) -> bool {
        self.pending_preparation_id().is_some()
    }
    fn pending_preparation_id(&self) -> Option<&LayerId> {
        if !self.processing_enabled {
            return None;
        }
        self.enabled
            .iter()
            .find(|id| {
                self.layers
                    .iter()
                    .any(|l| &l.snapshot.id == *id && l.pending)
            })
            .or_else(|| {
                self.layers
                    .iter()
                    .find(|l| l.pending && matches!(l.snapshot.source, SubtitleSource::External(_)))
                    .map(|l| &l.snapshot.id)
            })
    }
    pub fn pending_preparation(&mut self) -> Option<(LayerId, u64, LayerPreparation)> {
        let id = self.pending_preparation_id()?.clone();
        let layer = self
            .layers
            .iter_mut()
            .find(|l| l.snapshot.id == id)
            .unwrap();
        layer.pending = false;
        let source = match &layer.snapshot.source {
            SubtitleSource::Embedded(_) => {
                LayerPreparation::Embedded(layer.snapshot.native_track.clone()?)
            }
            SubtitleSource::External(identity) => {
                if layer.snapshot.settings.enabled {
                    LayerPreparation::External(identity.clone(), layer.refresh_identity)
                } else {
                    LayerPreparation::ExternalMetadata(identity.clone(), layer.refresh_identity)
                }
            }
        };
        Some((id, layer.generation, source))
    }
    pub fn current(&self, id: &LayerId, generation: u64) -> bool {
        if !self.processing_enabled {
            return false;
        }
        self.layers.iter().any(|l| {
            &l.snapshot.id == id
                && l.generation == generation
                && (l.snapshot.settings.enabled
                    || (matches!(l.snapshot.source, SubtitleSource::External(_))
                        && l.snapshot.status == CaptionStatus::Preparing))
        })
    }
    pub fn remaining(&self) -> (usize, usize, u64) {
        let (source, fonts, disk) = self.layers.iter().fold((0, 0, 0), |a, l| {
            (
                a.0 + l.resources.0,
                a.1 + l.resources.1,
                a.2 + l.resources.2,
            )
        });
        (
            32 * 1024 * 1024 - source,
            32 * 1024 * 1024 - fonts,
            128 * 1024 * 1024 - disk,
        )
    }
    pub fn prepared(
        &mut self,
        id: &LayerId,
        generation: u64,
        result: Result<CaptionScan, crate::subtitle_session::CaptionFailure>,
    ) {
        self.prepared_layer(
            id,
            generation,
            result.map(|scan| PreparedLayer::Embedded(Box::new(scan))),
        );
    }
    pub fn prepared_layer(
        &mut self,
        id: &LayerId,
        generation: u64,
        result: Result<PreparedLayer, crate::subtitle_session::CaptionFailure>,
    ) {
        if !self.current(id, generation) {
            return;
        }
        let remaining = self.remaining();
        let result = result.and_then(|prepared| match prepared {
            PreparedLayer::Embedded(scan) => {
                let codec = scan.codec_private().len();
                let fonts = scan.font_resource_cost()?;
                let disk = scan
                    .evidence()
                    .map(|evidence| evidence.disk_bytes)
                    .or_else(|| {
                        scan.container_evidence()
                            .map(|evidence| evidence.disk_bytes)
                    })
                    .unwrap_or(0);
                let font_reservation = fonts.checked_mul(3).ok_or(
                    crate::subtitle_session::CaptionFailure::ResourceLimit(
                        "aggregate subtitle font reservation",
                    ),
                )?;
                let resources = (8 * 1024 * 1024, font_reservation, disk);
                if codec > 8 * 1024 * 1024
                    || resources.0 > remaining.0
                    || resources.1 > remaining.1
                    || resources.2 > remaining.2
                {
                    return Err(crate::subtitle_session::CaptionFailure::ResourceLimit(
                        "aggregate subtitle preparation",
                    ));
                }

                CaptionRuntime::new_profiled(*scan, self.profiler.clone())
                    .map(|r| (Some(Runtime::Embedded(Box::new(r))), resources, None))
            }
            PreparedLayer::ExternalMetadata(metadata) => metadata
                .commit()
                .map(|identity| (None, (0, 0, 0), Some(identity))),
            PreparedLayer::External(prepared) => {
                if remaining.0 < 8 * 1024 * 1024 {
                    return Err(crate::subtitle_session::CaptionFailure::ResourceLimit(
                        "aggregate external preparation",
                    ));
                }
                let identity = prepared.identity().clone();
                ExternalRuntime::new(prepared).map(|r| {
                    (
                        Some(Runtime::External(Box::new(r))),
                        (8 * 1024 * 1024, 0, 0),
                        Some(identity),
                    )
                })
            }
        });
        let layer = self
            .layers
            .iter_mut()
            .find(|l| &l.snapshot.id == id)
            .unwrap();
        match result {
            Ok((runtime, resources, identity)) => {
                if let Some(identity) = identity {
                    layer.snapshot.source = SubtitleSource::External(identity);
                }
                layer.runtime = runtime;
                layer.resources = resources;
                layer.refresh_identity = false;
                layer.snapshot.status = if layer.snapshot.settings.enabled {
                    CaptionStatus::Ready
                } else {
                    CaptionStatus::Disabled
                };
            }
            Err(error) => {
                layer.runtime = None;
                layer.output.clear();
                layer.resources = (0, 0, 0);
                layer.snapshot.status = CaptionStatus::Failed(error.to_string());
            }
        }
        self.dirty = true;
    }
    pub fn render(
        &mut self,
        media_ms: i64,
        viewport: CaptionViewport,
        force: bool,
    ) -> Option<SubtitleFrame> {
        let mut dirty = self.dirty || force;
        for id in self.enabled.clone() {
            let index = self.index(&id).unwrap();
            let (other_bytes, other_images) = self
                .layers
                .iter()
                .enumerate()
                .filter(|(n, _)| *n != index)
                .fold((0, 0), |a, (_, l)| {
                    (
                        a.0 + l.output.iter().map(|i| i.rgba.len()).sum::<usize>(),
                        a.1 + l.output.len(),
                    )
                });
            let layer = &mut self.layers[index];
            if let Some(runtime) = &mut layer.runtime {
                runtime.set_output_limit(
                    MAX_OUTPUT_BYTES.saturating_sub(other_bytes),
                    MAX_OUTPUT_IMAGES.saturating_sub(other_images),
                );
                let settings = CaptionSettings {
                    style: with_general_look(&layer.snapshot.settings.style),
                    ..layer.snapshot.settings.clone()
                };
                match runtime.render(media_ms, &settings, viewport, force || self.dirty) {
                    Ok(Some(frame)) => {
                        layer.output = frame.images;
                        dirty = true;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        layer.output.clear();
                        layer.runtime = None;
                        layer.resources = (0, 0, 0);
                        layer.snapshot.status = CaptionStatus::Failed(error.to_string());
                        dirty = true;
                    }
                }
            }
        }
        self.dirty = false;
        dirty.then(|| SubtitleFrame {
            width: viewport.width,
            height: viewport.height,
            images: placement::compose(
                self.enabled.iter().map(|id| {
                    let layer = &self.layers[self.index(id).unwrap()];
                    let movable = layer.runtime.as_ref().is_some_and(Runtime::plain_text)
                        && placement::automatic(&layer.snapshot.settings.style);
                    (layer.output.as_slice(), movable)
                }),
                viewport.height,
            ),
            changed: true,
        })
    }
}
pub fn validate_settings(settings: &CaptionSettings) -> Result<(), String> {
    if !(-60_000..=60_000).contains(&settings.offset_ms) {
        return Err("offset outside +/-60000ms".into());
    }
    settings.style.validate().map_err(|e| e.to_string())?;
    // Match the state document's font-family contract before accepting an edit.
    if settings
        .font_policy
        .fallback_family
        .as_ref()
        .is_some_and(|s| s.is_empty() || s.len() > 256 || s.contains(['\0', '\n', '\r', ',', '=']))
    {
        return Err("invalid fallback font family".into());
    }
    Ok(())
}
