use super::*;
use crate::presentation::{OwnedVideoFrame, PresentationKey};
use slint::wgpu_30::wgpu;
use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
type ErrorFuture = Pin<Box<dyn Future<Output = Option<wgpu::Error>> + Send>>;
/// A picture prepared for the graphics card. Only the window's thread hands it over, see
/// [`Uploader`]. A drawing that is submitted later sees it complete.
#[derive(Clone)]
pub struct Uploaded {
    texture: Reused,
    done: Arc<AtomicBool>,
    waiting: Arc<Mutex<Option<Waiting>>>,
}
type Waiting = (wgpu::CommandBuffer, Vec<ErrorFuture>);
impl Uploaded {
    /// The reports of errors; none if it was handed over before.
    fn hand_over(&self, device: &wgpu::Device, queue: &wgpu::Queue) -> Vec<ErrorFuture> {
        let waiting = self
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some((commands, mut errors)) = waiting else {
            return Vec::new();
        };
        errors.extend(guarded(device, || queue.submit([commands])).1);
        let done = self.done.clone();
        queue.on_submitted_work_done(move || done.store(true, Ordering::Release));
        errors
    }
}
impl std::fmt::Debug for Uploaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Uploaded")
            .field(&self.texture.0.0.texture.size())
            .finish()
    }
}
struct Card {
    device: wgpu::Device,
    queue: wgpu::Queue,
    converter: Converter,
    free: Free,
}
/// Making and destroying a texture for every picture took longer than drawing it. A
/// texture comes back here when its last owner lets go of it, which is after the
/// drawing that replaced it. Later pictures are later in the queue, so none is overwritten.
type Free = Arc<Mutex<Vec<Slot>>>;
#[derive(Clone)]
struct Slot {
    texture: wgpu::Texture,
    planes: Option<Planes>,
}
#[derive(Clone)]
struct Reused(Arc<Returning>);
struct Returning(Slot, std::sync::Weak<Mutex<Vec<Slot>>>);
impl Drop for Returning {
    fn drop(&mut self) {
        if let Some(free) = self.1.upgrade() {
            let mut free = free.lock().unwrap_or_else(|e| e.into_inner());
            free.retain(|other| other.texture.size() == self.0.texture.size());
            // Three are with the window, one waits for it and one is being filled.
            if free.len() < 5 {
                free.push(self.0.clone());
            }
        }
    }
}
/// Prepares pictures for the graphics card on the decoder's thread, so that the window's
/// thread is free to draw. It works from the first drawing until the window closes.
///
/// It must not submit anything to the queue. For a new or resized window wgpu waits until
/// the queue is empty, and ended the player if another thread submitted at that moment.
#[derive(Clone, Default)]
pub struct Uploader(Arc<Mutex<Option<Card>>>);
impl Uploader {
    fn card(&self) -> std::sync::MutexGuard<'_, Option<Card>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Bytes and row length of both planes. None: the window has to upload the picture.
    pub fn upload(
        &self,
        width: u32,
        height: u32,
        planes: [(&[u8], u32); 2],
        nv12: &Nv12,
    ) -> Option<Uploaded> {
        let mut card = self.card();
        let Card {
            device,
            queue,
            converter,
            free,
        } = card.as_mut()?;
        if width.max(height) > device.limits().max_texture_dimension_2d {
            return None;
        }
        let ((slot, commands), errors) = guarded(device, || {
            let ready = free.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let (shown_width, shown_height) = nv12.turn.size(width, height);
            let mut slot = ready
                .filter(|s| (s.texture.width(), s.texture.height()) == (shown_width, shown_height))
                .unwrap_or_else(|| Slot {
                    texture: picture(device, shown_width, shown_height, usage_for_tests()),
                    planes: None,
                });
            let Slot {
                texture,
                planes: own,
            } = &mut slot;
            let size = (width, height);
            let commands = converter.draw(device, queue, size, planes, nv12, texture, own);
            (slot, commands)
        });
        Some(Uploaded {
            texture: Reused(Arc::new(Returning(slot, Arc::downgrade(free)))),
            done: Arc::new(AtomicBool::new(false)),
            waiting: Arc::new(Mutex::new(Some((commands, errors)))),
        })
    }
}
/// Three error scopes around one upload; they belong to the calling thread.
fn guarded<T>(device: &wgpu::Device, upload: impl FnOnce() -> T) -> (T, Vec<ErrorFuture>) {
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = upload();
    let errors: Vec<ErrorFuture> = vec![
        Box::pin(validation.pop()),
        Box::pin(internal.pop()),
        Box::pin(memory.pop()),
    ];
    (result, errors)
}
fn picture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    extra_usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("tibro-owned-rgba-upload"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_DST
            | extra_usage,
        view_formats: &[],
    })
}
struct Resource {
    origin: Option<crate::presentation::AssignedVideo>,
    image: slint::Image,

    width: u32,
    height: u32,
    pixel_ratio: f32,
    upload_done: Arc<AtomicBool>,
    // Only a previously displayed resource needs a render-retirement barrier.
    was_current: bool,
    retired_done: Option<Arc<AtomicBool>>,
    errors: Vec<ErrorFuture>,
    /// Gives a texture from the decoder's thread back once this record ends.
    _reused: Option<Reused>,
}
impl Resource {
    /// Collects the error reports that have arrived; true if one of them is an error.
    fn refused(&mut self) -> bool {
        let mut context = Context::from_waker(Waker::noop());
        let mut refused = false;
        self.errors
            .retain_mut(|report| match report.as_mut().poll(&mut context) {
                Poll::Pending => true,
                Poll::Ready(error) => {
                    refused |= error.is_some();
                    false
                }
            });
        refused
    }
    fn finished(&self) -> bool {
        self.upload_done.load(Ordering::Acquire)
            && self.errors.is_empty()
            && (!self.was_current
                || self
                    .retired_done
                    .as_ref()
                    .is_some_and(|d| d.load(Ordering::Acquire)))
    }
}
#[derive(Default)]
struct Stats {
    offered_bytes: u64,
    created: u64,
    assigned: u64,
    peak_slots: usize,
}
/// Eight bits a colour: the card mixes neighbouring colours itself.
const EIGHT: &str = "
        @group(0) @binding(0) var luma: texture_2d<f32>;
        @group(0) @binding(1) var chroma: texture_2d<f32>;
        @group(0) @binding(2) var smooth_sampler: sampler;
        fn bright(at: vec2<i32>) -> f32 { return textureLoad(luma, at, 0).r; }
        fn tint(at: vec2<f32>) -> vec2<f32> {
            let place = at / vec2<f32>(textureDimensions(chroma));
            return textureSampleLevel(chroma, smooth_sampler, place, 0.0).rg;
        }";
/// Ten bits in the upper part of 16. Not every card can mix those, so it is done here.
const TEN: &str = "
        @group(0) @binding(0) var luma: texture_2d<u32>;
        @group(0) @binding(1) var chroma: texture_2d<u32>;
        fn bright(at: vec2<i32>) -> f32 { return f32(textureLoad(luma, at, 0).r) / 65472.0; }
        fn one(at: vec2<i32>) -> vec2<f32> {
            let last = vec2<i32>(textureDimensions(chroma)) - 1;
            return vec2<f32>(textureLoad(chroma, clamp(at, vec2<i32>(0), last), 0).rg) / 65472.0;
        }
        fn tint(at: vec2<f32>) -> vec2<f32> {
            let corner = floor(at - 0.5);
            let part = at - 0.5 - corner;
            let p = vec2<i32>(corner);
            return mix(mix(one(p), one(p + vec2<i32>(1, 0)), part.x),
                       mix(one(p + vec2<i32>(0, 1)), one(p + vec2<i32>(1, 1)), part.x), part.y);
        }";
/// The HDR part is `player_video::hdr`, which explains it.
const SHADER: &str = "
        @group(0) @binding(3) var<uniform> colours: array<vec4<f32>, 5>;
        fn to_pq(nits: f32) -> f32 {
            let y = pow(max(nits, 0.0) / 10000.0, 0.15930176);
            return pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), 78.84375);
        }
        fn from_pq(value: vec3<f32>) -> vec3<f32> {
            let p = pow(clamp(value, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / 78.84375));
            let y = max(p - 0.8359375, vec3<f32>(0.0)) / (18.8515625 - 18.6875 * p);
            return 10000.0 * pow(y, vec3<f32>(1.0 / 0.15930176));
        }
        fn from_hlg(value: vec3<f32>) -> vec3<f32> {
            let v = clamp(value, vec3<f32>(0.0), vec3<f32>(1.0));
            let high = (exp((v - 0.5599107) / 0.17883277) + 0.28466892) / 12.0;
            let light = select(high, v * v / 3.0, v <= vec3<f32>(0.5));
            let sum = dot(light, vec3<f32>(0.2627, 0.6780, 0.0593));
            return 1000.0 * pow(max(sum, 0.000001), 0.2) * light;
        }
        fn ordinary(nits: vec3<f32>, peak: f32) -> vec3<f32> {
            let most = max(max(nits.r, nits.g), max(nits.b, 0.0001));
            let white = to_pq(203.0) / peak;
            let knee = 1.5 * white - 0.5;
            var value = min(to_pq(most) / peak, 1.0);
            if value >= knee && knee < 1.0 {
                let t = (value - knee) / (1.0 - knee);
                let t2 = t * t;
                let t3 = t2 * t;
                value = (2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee)
                    + (3.0 * t2 - 2.0 * t3) * white;
            }
            let c = nits * from_pq(vec3<f32>(value * peak)).x / most / 203.0;
            let rgb = vec3<f32>(dot(c, vec3<f32>(1.660491, -0.587641, -0.072850)),
                                dot(c, vec3<f32>(-0.124550, 1.132900, -0.008349)),
                                dot(c, vec3<f32>(-0.018151, -0.100579, 1.118730)));
            return pow(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / 2.4));
        }
        @vertex fn corner(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
            return vec4<f32>(f32(i & 1u) * 4.0 - 1.0, f32(i >> 1u) * 4.0 - 1.0, 0.0, 1.0);
        }
        @fragment fn colour(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
            let turn = colours[4];
            let size = vec2<f32>(textureDimensions(luma));
            let shown = abs(turn.xy) * size.x + abs(turn.zw) * size.y;
            let middle = at.xy - shown * 0.5;
            let place = vec2<f32>(dot(turn.xy, middle), dot(turn.zw, middle)) + size * 0.5;
            let value = vec4<f32>(bright(vec2<i32>(place)), tint(place * 0.5 + colours[3].xy), 1.0);
            let rgb = vec3<f32>(dot(colours[0], value), dot(colours[1], value), dot(colours[2], value));
            if colours[3].z == 1.0 { return vec4<f32>(ordinary(from_pq(rgb), colours[3].w), 1.0); }
            if colours[3].z == 2.0 { return vec4<f32>(ordinary(from_hlg(rgb), colours[3].w), 1.0); }
            return vec4<f32>(rgb, 1.0);
        }";
/// What the film's picture is copied into, before it is drawn as RGB. The copies run with the
/// next submission of any kind, so a picture that is not handed over yet keeps its own.
#[derive(Clone)]
struct Planes {
    luma: wgpu::Texture,
    chroma: wgpu::Texture,
    colours: wgpu::Buffer,
    group: wgpu::BindGroup,
}
/// Draws NV12 pictures as RGB.
struct Converter {
    eight: wgpu::RenderPipeline,
    /// Made with the first picture that needs it.
    ten: Option<wgpu::RenderPipeline>,
    sampler: wgpu::Sampler,
    /// For pictures from the window's thread, which are handed over at once.
    planes: Option<Planes>,
}
impl Converter {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            eight: Self::pipeline(device, EIGHT),
            ten: None,
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            planes: None,
        }
    }
    fn pipeline(device: &wgpu::Device, reading: &str) -> wgpu::RenderPipeline {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tibro-nv12"),
            source: wgpu::ShaderSource::Wgsl([reading, SHADER].concat().into()),
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tibro-nv12"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("corner"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("colour"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            multiview_mask: None,
            cache: None,
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        (width, height): (u32, u32),
        planes: [(&[u8], u32); 2],
        nv12: &Nv12,
        target: &wgpu::Texture,
        own: &mut Option<Planes>,
    ) -> wgpu::CommandBuffer {
        let size = |width, height| wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let whole = size(width, height);
        let half = size(width.div_ceil(2), height.div_ceil(2));
        let pipeline = if nv12.deep {
            self.ten.get_or_insert_with(|| Self::pipeline(device, TEN))
        } else {
            &self.eight
        };
        let (one, two) = if nv12.deep {
            (wgpu::TextureFormat::R16Uint, wgpu::TextureFormat::Rg16Uint)
        } else {
            (wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm)
        };
        let fits = |p: &wgpu::Texture| p.size() == whole && p.format() == one;
        if own.as_ref().is_none_or(|p| !fits(&p.luma)) {
            let plane = |size, format| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("tibro-nv12-plane"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let luma = plane(whole, one);
            let chroma = plane(half, two);
            let colours = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tibro-nv12-colours"),
                size: 80,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let entry = |binding, resource| wgpu::BindGroupEntry { binding, resource };
            let (y, uv) = (
                luma.create_view(&Default::default()),
                chroma.create_view(&Default::default()),
            );
            let mut entries = vec![
                entry(0, wgpu::BindingResource::TextureView(&y)),
                entry(1, wgpu::BindingResource::TextureView(&uv)),
                entry(3, colours.as_entire_binding()),
            ];
            if !nv12.deep {
                entries.push(entry(2, wgpu::BindingResource::Sampler(&self.sampler)));
            }
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("tibro-nv12"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &entries,
            });
            *own = Some(Planes {
                luma,
                chroma,
                colours,
                group,
            });
        }
        let own = own.as_ref().expect("planes were just made");
        for (texture, (bytes, row), size) in [
            (&own.luma, planes[0], whole),
            (&own.chroma, planes[1], half),
        ] {
            let layout = wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            };
            queue.write_texture(texture.as_image_copy(), bytes, layout, size);
        }
        let mut colours = [0; 80];
        for (bytes, value) in colours
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(nv12.uniform.iter().flatten())
        {
            *bytes = value.to_le_bytes();
        }
        queue.write_buffer(&own.colours, 0, &colours);
        let mut encoder = device.create_command_encoder(&Default::default());
        let view = target.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("tibro-nv12"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &own.group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        encoder.finish()
    }
}
struct State {
    uploader: Uploader,
    mode: GpuUploadMode,
    failure: Option<&'static str>,
    device: Option<(wgpu::Device, wgpu::Queue)>,
    lost: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    ownership: Ownership<Resource>,
    stats: Stats,
    /// When the window got its picture, until it has drawn it.
    undrawn: Option<Instant>,
    after_drawing: Option<Box<dyn Fn()>>,
}
/// A window that does not draw, because it is covered, must not stop the pictures.
const DRAWS_WITHIN: Duration = Duration::from_millis(20);
#[derive(Clone)]
pub struct GpuUpload(Rc<RefCell<State>>, crate::native_frame::NativeFramePool);
pub struct Prepared {
    pub origin: Option<crate::presentation::AssignedVideo>,
    pub image: slint::Image,
    pub width: u32,
    pub height: u32,
    pub pixel_ratio: f32,
    index: usize,
    key: Key,
}
fn key(key: PresentationKey) -> Key {
    Key {
        session: key.session,
        transition: key.transition,
    }
}
fn completion(queue: &wgpu::Queue) -> Arc<AtomicBool> {
    let done = Arc::new(AtomicBool::new(false));
    let callback = done.clone();
    queue.on_submitted_work_done(move || callback.store(true, Ordering::Release));
    done
}
impl GpuUpload {
    pub fn new(mode: GpuUploadMode) -> Self {
        Self::new_with_pool(
            mode,
            crate::native_frame::NativeFramePool::new(crate::native_frame::NativeFrameMode::Copy),
        )
    }
    pub fn new_with_pool(mode: GpuUploadMode, pool: crate::native_frame::NativeFramePool) -> Self {
        Self(
            Rc::new(RefCell::new(State {
                uploader: Uploader::default(),
                mode,
                failure: None,
                device: None,
                lost: Arc::new(AtomicBool::new(false)),
                closed: Arc::new(AtomicBool::new(false)),
                ownership: Ownership::new(Key {
                    session: 0,
                    transition: 0,
                }),
                stats: Stats::default(),
                undrawn: None,
                after_drawing: None,
            })),
            pool,
        )
    }
    pub fn mode(&self) -> GpuUploadMode {
        self.0.borrow().mode
    }
    pub fn uploader(&self) -> Uploader {
        self.0.borrow().uploader.clone()
    }
    pub fn failure(&self) -> Option<&'static str> {
        let mut s = self.0.borrow_mut();
        // The existing control poll also drives completion/loss callbacks
        // while paused with only a current image and no redraw or new frame.
        if let Some((device, _)) = &s.device
            && device.poll(wgpu::PollType::Poll).is_err()
        {
            s.failure
                .get_or_insert("texture upload device polling failed");
        }

        if s.lost.load(Ordering::Acquire) {
            s.failure.get_or_insert("texture upload device was lost");
        }
        // Replaced pictures end here too, when no further one comes.
        s.ownership.reap(Resource::finished);
        s.failure
    }
    pub fn fail(&self, reason: &'static str) {
        self.0.borrow_mut().failure.get_or_insert(reason);
    }
    pub fn setup(&self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let mut s = self.0.borrow_mut();
        if s.mode == GpuUploadMode::Cpu || s.ownership.closed || s.failure.is_some() {
            return;
        }
        if s.device.is_some() {
            s.failure
                .get_or_insert("texture upload setup repeated without teardown");
            return;
        }
        // Pinned Slint/FemtoVG installs no device-lost callback. Do not replace
        // its uncaptured-error handler. This bounded callback never enters UI.
        let lost = s.lost.clone();
        let closed = s.closed.clone();
        device.set_device_lost_callback(move |_, _| {
            record_device_loss(&lost, &closed);
        });
        *s.uploader.card() = Some(Card {
            converter: Converter::new(device),
            free: Free::default(),
            device: device.clone(),
            queue: queue.clone(),
        });
        s.device = Some((device.clone(), queue.clone()));
    }
    pub fn teardown(&self) {
        let mut s = self.0.borrow_mut();
        if s.mode == GpuUploadMode::Texture && !s.ownership.closed {
            s.failure
                .get_or_insert("texture upload renderer tore down before Close");
        }
        s.closed.store(true, Ordering::Release);
        s.ownership.close();
        s.ownership.slots.clear();
        s.device = None;
        s.uploader.card().take();
    }
    /// Owner invokes this before hiding. It invalidates every pending key;
    /// queued callbacks contain only bounded completion flags, never frames.
    pub fn close(&self) {
        let mut s = self.0.borrow_mut();
        s.closed.store(true, Ordering::Release);
        s.uploader.card().take();
        s.ownership.close();
        if let Some((_, queue)) = s.device.clone() {
            for slot in &mut s.ownership.slots {
                if slot.resource.was_current && slot.resource.retired_done.is_none() {
                    slot.resource.retired_done = Some(completion(&queue));
                }
            }
        }
    }
    /// AfterRendering occurs after FemtoVG submit and texture-cache drain in
    /// pinned1.19.1. One barrier per retired resource bounds callback storage.
    pub fn after_rendering(&self) {
        let mut s = self.0.borrow_mut();
        if s.undrawn.take().is_some()
            && let Some(wake) = &s.after_drawing
        {
            wake();
        }
        let Some((_, queue)) = s.device.clone() else {
            return;
        };
        for slot in &mut s.ownership.slots {
            if slot.phase == Phase::Retired
                && slot.resource.was_current
                && slot.resource.retired_done.is_none()
            {
                slot.resource.retired_done = Some(completion(&queue));
            }
        }
    }
    /// Runs after the drawing of a new picture, when the next one may follow. Must not
    /// call back at once.
    pub fn set_after_drawing(&self, wake: impl Fn() + 'static) {
        self.0.borrow_mut().after_drawing = Some(Box::new(wake));
    }
    /// The sound device's clock moves in steps of about 10 ms, so two pictures often come
    /// together. The second one waits for the first to be drawn, or the first was lost.
    pub fn can_accept(&self) -> bool {
        let s = self.0.borrow();
        !s.ownership.closed
            && s.undrawn.is_none_or(|since| since.elapsed() > DRAWS_WITHIN)
            && s.failure.is_none()
            && s.device.is_some()
            && s.ownership.slots.len() < 3
    }
    pub fn needs_pump(&self) -> bool {
        let s = self.0.borrow();
        s.mode == GpuUploadMode::Texture
            && !s.ownership.closed
            && s.failure.is_none()
            && (s
                .ownership
                .slots
                .iter()
                .any(|slot| slot.phase == Phase::Uploading))
    }
    pub fn update(
        &self,
        accepted: PresentationKey,
        clear: bool,
        frame: Option<OwnedVideoFrame>,
    ) -> Option<Prepared> {
        self.update_observed(accepted, clear, frame, None)
    }
    pub(crate) fn update_observed(
        &self,
        accepted: PresentationKey,
        clear: bool,
        frame: Option<OwnedVideoFrame>,
        origin: Option<crate::presentation::AssignedVideo>,
    ) -> Option<Prepared> {
        let prepared = self.update_inner(accepted, clear, frame.as_ref(), origin);
        // queue.write_texture has synchronously copied the source into staging.
        // No pending GPU resource borrows these bytes; all early rejects are consumed too.
        if let Some(frame) = frame {
            self.1.recycle(frame.rgba);
        }
        prepared
    }
    fn update_inner(
        &self,
        accepted: PresentationKey,
        clear: bool,
        frame: Option<&OwnedVideoFrame>,
        origin: Option<crate::presentation::AssignedVideo>,
    ) -> Option<Prepared> {
        let mut s = self.0.borrow_mut();
        if s.mode != GpuUploadMode::Texture || s.ownership.closed {
            return None;
        }
        s.ownership.retarget(key(accepted), clear);
        if s.lost.load(Ordering::Acquire) {
            s.failure.get_or_insert("texture upload device was lost");
        }
        if s.failure.is_some() {
            return None;
        }
        let (device, queue) = s.device.clone()?;
        // A window that is not drawn, a minimized one, takes no more pictures. The card keeps
        // the bytes of all that the decoder prepares until something is handed over.
        if s.ownership.slots.len() >= 3 {
            queue.submit([]);
        }
        // Poll never waits. Completion callbacks and scope futures only set or
        // consume bounded state; Slint's UI/native callbacks never block.
        if device.poll(wgpu::PollType::Poll).is_err() {
            s.failure
                .get_or_insert("texture upload device polling failed");
            return None;
        }
        let mut failed = false;
        for slot in &mut s.ownership.slots {
            failed |= slot.resource.refused();
        }
        if failed {
            s.failure
                .get_or_insert("texture upload validation, memory or internal failure");
            return None;
        }
        s.ownership.reap(Resource::finished);
        if s.ownership.slots.len() < 3
            && let Some(frame) = frame
        {
            let uploaded = frame.nv12.as_ref().and_then(|nv12| nv12.uploaded.as_ref());
            let resource = if let Some(uploaded) = uploaded {
                let errors = uploaded.hand_over(&device, &queue);
                let (texture, done) = (&uploaded.texture, uploaded.done.clone());
                imported(frame, texture.0.0.texture.clone(), done, errors).map(|resource| {
                    Resource {
                        _reused: Some(texture.clone()),
                        ..resource
                    }
                })
            } else {
                let mut card = s.uploader.card();
                let converter = card.as_mut().map(|card| &mut card.converter);
                create_resource(&device, &queue, frame, converter)
            };
            match resource {
                Ok(mut resource) => {
                    if resource.refused() {
                        s.failure
                            .get_or_insert("texture upload validation, memory or internal failure");
                        return None;
                    }
                    resource.origin = origin;
                    s.stats.offered_bytes =
                        s.stats
                            .offered_bytes
                            .saturating_add(if frame.rgba.is_empty() {
                                let size = (frame.width, frame.height);
                                let nv12 = frame.nv12.as_ref();
                                nv12.map_or(0, |nv12| nv12.bytes(size.0, size.1).1 as u64)
                            } else {
                                frame.rgba.len() as u64
                            });
                    s.stats.created = s.stats.created.saturating_add(1);
                    s.ownership.admit(resource);
                    s.stats.peak_slots = s.stats.peak_slots.max(s.ownership.slots.len());
                }
                Err(reason) => {
                    s.failure.get_or_insert(reason);
                    return None;
                }
            }
        }
        s.ownership
            .slots
            .iter()
            .enumerate()
            .rev()
            .find(|(_, slot)| {
                slot.phase == Phase::Uploading
                        && slot.key == key(accepted)
                        // The upload is ahead of any drawing in the same queue, so the
                        // picture can be used at once. Waiting for its end lost every fourth.
                        && slot.resource.errors.is_empty()
            })
            .map(|(index, slot)| Prepared {
                origin: slot.resource.origin,
                image: slot.resource.image.clone(),
                width: slot.resource.width,
                height: slot.resource.height,
                pixel_ratio: slot.resource.pixel_ratio,
                index,
                key: slot.key,
            })
    }
    pub fn commit(&self, prepared: &Prepared, accepted: PresentationKey) -> bool {
        let mut s = self.0.borrow_mut();
        if s.failure.is_some() || s.lost.load(Ordering::Acquire) || prepared.key != key(accepted) {
            return false;
        }
        s.ownership.retarget(key(accepted), false);
        if !s.ownership.promote(prepared.index) {
            return false;
        }
        s.ownership.slots[prepared.index].resource.was_current = true;
        s.stats.assigned = s.stats.assigned.saturating_add(1);
        s.undrawn = Some(Instant::now());
        true
    }

    pub fn diagnostic(&self) -> String {
        let s = self.0.borrow();
        format!(
            "gpu_upload_stats={{\"version\":1,\"mode\":\"{}\",\"offered_source_bytes\":{},\"textures_created\":{},\"assignments\":{},\"peak_retained_slots\":{},\"pending_frame_limit\":1,\"slot_limit\":3,\"failed\":{},\"closed\":{}}}",
            if s.mode == GpuUploadMode::Cpu {
                "cpu"
            } else {
                "texture"
            },
            s.stats.offered_bytes,
            s.stats.created,
            s.stats.assigned,
            s.stats.peak_slots,
            s.failure.is_some() || s.lost.load(Ordering::Acquire),
            s.ownership.closed
        )
    }
}
fn create_resource(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    frame: &OwnedVideoFrame,
    converter: Option<&mut Converter>,
) -> Result<Resource, &'static str> {
    create_resource_with_usage(device, queue, frame, converter, usage_for_tests())
}
/// Unit builds retain a readback capability for actual consumer overwrite proof.
fn usage_for_tests() -> wgpu::TextureUsages {
    if cfg!(test) {
        wgpu::TextureUsages::COPY_SRC
    } else {
        wgpu::TextureUsages::empty()
    }
}
fn create_resource_with_usage(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    frame: &OwnedVideoFrame,
    converter: Option<&mut Converter>,
    extra_usage: wgpu::TextureUsages,
) -> Result<Resource, &'static str> {
    let limit = device.limits().max_texture_dimension_2d;
    let bytes_per_row = match &frame.nv12 {
        None => {
            let (stride, length) = (frame.row_stride, frame.rgba.len());
            Layout::checked(frame.width, frame.height, stride, length, limit)?.bytes_per_row
        }
        // The graphics card makes the large picture itself, so the limit for copied bytes
        // is not for it: 8K takes 133 MB there, but only 50 MB here.
        Some(nv12) => {
            let (width, height) = (frame.width, frame.height);
            if width.max(height) > limit || frame.rgba.len() != nv12.bytes(width, height).1 {
                return Err("invalid NV12 picture size");
            }
            0
        }
    };
    // The scopes end before Slint can render. Their reports stay in the resource record.
    let (texture, errors) = guarded(device, || -> Result<_, &'static str> {
        let mut commands = None;
        let texture = picture(device, frame.width, frame.height, extra_usage);
        if let Some(nv12) = &frame.nv12 {
            let converter = converter.ok_or("NV12 picture before the device setup")?;
            let size = nv12.turn.size(frame.width, frame.height);
            let bytes = if nv12.deep { 2 } else { 1 };
            let (y, uv) = frame.rgba.split_at((size.0 * size.1 * bytes) as usize);
            let planes = [(y, size.0 * bytes), (uv, size.0.div_ceil(2) * 2 * bytes)];
            let mut own = converter.planes.take();
            commands = Some(converter.draw(device, queue, size, planes, nv12, &texture, &mut own));
            converter.planes = own;
        } else {
            queue.write_texture(
                texture.as_image_copy(),
                &frame.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(frame.height),
                },
                texture.size(),
            );
        }
        // Queue writes execute on submit. Flush now; never depend on a subsequent
        // Slint redraw to make this first paused frame's upload progress.
        queue.submit(commands);
        Ok(texture)
    });
    imported(frame, texture?, completion(queue), errors)
}
fn imported(
    frame: &OwnedVideoFrame,
    texture: wgpu::Texture,
    upload_done: Arc<AtomicBool>,
    errors: Vec<ErrorFuture>,
) -> Result<Resource, &'static str> {
    Ok(Resource {
        origin: None,
        image: slint::Image::try_from(texture.clone()).map_err(|_| "texture import rejected")?,

        width: frame.width,
        height: frame.height,
        pixel_ratio: frame.pixel_ratio,
        upload_done,
        was_current: false,
        retired_done: None,
        errors,
        _reused: None,
    })
}
