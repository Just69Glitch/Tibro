//! Explicit renderer selection and proof from the device used by Slint.
use slint::wgpu_30::wgpu::{AdapterInfo, Backend, DeviceType};
use std::{
    cell::RefCell,
    ffi::OsStr,
    fmt::{self, Write},
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
    thread::JoinHandle,
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RendererMode {
    Software,
    Gpu,
}
impl RendererMode {
    pub fn parse(value: Option<&OsStr>) -> Result<Self, RendererError> {
        match value.map(OsStr::to_str) {
            None | Some(Some("software")) => Ok(Self::Software),
            Some(Some("gpu")) => Ok(Self::Gpu),
            _ => Err(RendererError(
                "TIBRO_RENDERER must be exactly 'software' or 'gpu'; unset defaults to software",
            )),
        }
    }

    pub fn select(self) -> Result<(), RendererError> {
        self.start().select().map(drop)
    }

    /// Starts opening the graphics card, which takes most of a second, on its own thread.
    pub(crate) fn start(self) -> Selection {
        Selection {
            mode: self,
            card: (self == Self::Gpu && cfg!(target_os = "windows"))
                .then(|| std::thread::spawn(device)),
            fonts: i_slint_core::font_collection::prefetch(),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Gpu => "gpu",
        }
    }
}

pub(crate) struct Selection {
    mode: RendererMode,
    card: Option<JoinHandle<Result<Card, RendererError>>>,
    // Read on a thread of their own while the graphics card opens.
    fonts: Option<i_slint_core::font_collection::PrefetchGuard>,
}
/// The opened graphics card and the thread that prepares the first drawing with it.
type Card = (slint::wgpu_30::WGPUConfiguration, JoinHandle<()>);
impl Selection {
    /// The first drawing is quick once the returned thread has ended.
    pub(crate) fn select(self) -> Result<Option<JoinHandle<()>>, RendererError> {
        use i_slint_core::graphics::RequestedGraphicsAPI;
        let mut prepared = None;
        // `slint::BackendSelector` does the same, but first opens every graphics card once
        // more to see that there is one, for 0.12 s. `device` has seen to that.
        let builder = i_slint_backend_winit::Backend::builder()
            .with_window_attributes_hook(crate::app::window_attributes);
        let builder = match self.mode {
            RendererMode::Software => builder.with_renderer_name("software"),
            RendererMode::Gpu => {
                let (card, preparing) = self
                    .card
                    .ok_or(RendererError("GPU experiment is supported only on Windows"))?
                    .join()
                    .map_err(|_| RendererError("opening the graphics card failed"))??;
                // Like the DX12 device below, the queue must outlive Slint's TLS
                // teardown. In debug builds wgpu's last Queue::drop takes a traced
                // lock after the trace TLS has already been destroyed. Keep one
                // process-wide handle, never one per window, frame or media file.
                #[cfg(debug_assertions)]
                if let slint::wgpu_30::WGPUConfiguration::Manual { queue, .. } = &card {
                    static QUEUE: std::sync::OnceLock<slint::wgpu_30::wgpu::Queue> =
                        std::sync::OnceLock::new();
                    QUEUE.get_or_init(|| queue.clone());
                }
                prepared = Some(preparing);
                builder
                    .with_renderer_name("femtovg-wgpu")
                    .request_graphics_api(RequestedGraphicsAPI::WGPU30(card))
            }
        };
        let failed = "Slint could not select the requested renderer";
        let backend = builder.build().map_err(|_| RendererError(failed))?;
        slint::platform::set_platform(Box::new(backend)).map_err(|_| RendererError(failed))?;
        drop(self.fonts);
        Ok(prepared)
    }
}

/// Slint's automatic setup opens the graphics card three times, twice only to
/// see that there is one. That took over a second, so open it once, with the
/// same settings, and hand it over.
fn device() -> Result<Card, RendererError> {
    use slint::wgpu_30::{WGPUConfiguration, WGPUSettings, wgpu};
    // wgpu's native futures are complete when they are returned.
    fn now<T>(future: impl Future<Output = T>) -> Option<T> {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::pin!(future).poll(&mut context) {
            std::task::Poll::Ready(value) => Some(value),
            std::task::Poll::Pending => None,
        }
    }
    let settings = WGPUSettings::default();
    let open = |compiler, flags| {
        let mut backend_options = settings.backend_options.clone();
        backend_options.dx12.shader_compiler = compiler;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            flags: settings.instance_flags | flags,
            backend_options,
            memory_budget_thresholds: settings.instance_memory_budget_thresholds,
            display: None,
        });
        let adapter = now(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: settings.power_preference,
            ..Default::default()
        }));
        Some((instance, adapter?.ok()?))
    };
    // Without the file, or if it is damaged, Windows' own compiler does it, only slower. It
    // may skip optimizing then, which took a quarter of a second at every start. Playback costs
    // the graphics card the same, because its driver does it anyway.
    let (instance, adapter) = shipped_compiler()
        .and_then(|compiler| open(compiler, wgpu::InstanceFlags::empty()))
        .or_else(|| open(wgpu::Dx12Compiler::Fxc, wgpu::InstanceFlags::DEBUG))
        .ok_or(RendererError("no DX12 graphics adapter is available"))?;
    classify(&adapter.get_info()).map_err(RendererError)?;
    let mut limits = settings
        .device_required_limits
        .using_resolution(adapter.limits());
    // Memory for all of these is taken at the start, by default for a million. A picture of the
    // window needs some thousands at most.
    limits.max_non_sampler_bindings = 100_000;
    let (device, queue) = now(adapter.request_device(&wgpu::DeviceDescriptor {
        label: None,
        required_features: adapter.features() - wgpu::Features::all_experimental_mask(),
        required_limits: limits,
        experimental_features: settings.device_experimental_features,
        memory_hints: settings.device_memory_hints,
        trace: wgpu::Trace::default(),
    }))
    .and_then(Result::ok)
    .ok_or(RendererError(
        "the DX12 graphics device could not be opened",
    ))?;
    let (ahead_device, ahead_queue) = (device.clone(), queue.clone());
    let preparing = std::thread::spawn(move || draw_ahead(ahead_device, ahead_queue));
    // Slint lets go of the card when Windows already ends the program. Without a film that
    // was the last handle, and Windows then ends the program with an error (code 2170).
    std::mem::forget((instance.clone(), adapter.clone(), device.clone()));
    let configuration = WGPUConfiguration::Manual {
        instance,
        adapter,
        device,
        queue,
    };
    Ok((configuration, preparing))
}

/// Microsoft's newer compiler for shaders, which makes the start faster. Only the one beside
/// the player: by its name alone Windows would take one from any folder of the search path.
fn shipped_compiler() -> Option<slint::wgpu_30::wgpu::Dx12Compiler> {
    let path = std::env::current_exe()
        .ok()?
        .with_file_name("dxcompiler.dll");
    let dxc_path = path.to_str().filter(|_| path.is_file())?.to_owned();
    Some(slint::wgpu_30::wgpu::Dx12Compiler::DynamicDxc { dxc_path })
}

/// Windows translates the shaders of Slint's renderer at its first drawing, which stopped
/// the window for most of a second. The device keeps every translation, so a small
/// drawing out of sight leaves nothing to translate. Without it the window is only later.
fn draw_ahead(device: slint::wgpu_30::wgpu::Device, queue: slint::wgpu_30::wgpu::Queue) {
    use femtovg::{Canvas, Color, ImageFlags, Paint, Path, PixelFormat, RenderTarget};
    use slint::wgpu_30::wgpu;
    let output = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("tibro-drawn-ahead"),
        size: wgpu::Extent3d {
            width: 8,
            height: 8,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let renderer = femtovg::renderer::WGPURenderer::new(device, queue.clone());
    let Ok(mut canvas) = Canvas::new(renderer) else {
        return;
    };
    canvas.set_size(8, 8, 1.0);
    let mut square = Path::new();
    square.rect(1.0, 1.0, 4.0, 4.0);
    let white = Paint::color(Color::white());
    canvas.fill_path(&square, &white);
    // Pictures of parts of the window have a vertex shader of their own.
    if let Ok(part) = canvas.create_image_empty(8, 8, PixelFormat::Rgba8, ImageFlags::empty()) {
        canvas.set_render_target(RenderTarget::Image(part));
        canvas.fill_path(&square, &white);
        canvas.set_render_target(RenderTarget::Screen);
    }
    queue.submit(canvas.flush_to_output(&output));
}

#[derive(Clone, Eq, PartialEq)]
pub struct RendererError(&'static str);
impl fmt::Debug for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Renderer failure: {}. Explicit fallback: run TIBRO_RENDERER=software in a separate process.",
            self.0
        )
    }
}
impl std::error::Error for RendererError {}

fn classify(info: &AdapterInfo) -> Result<(), &'static str> {
    if info.backend != Backend::Dx12 {
        return Err("actual WGPU device is not DX12");
    }
    if !matches!(
        info.device_type,
        DeviceType::IntegratedGpu | DeviceType::DiscreteGpu
    ) {
        return Err("actual WGPU adapter is not an integrated or discrete hardware GPU");
    }
    Ok(())
}
fn software_notifier_result(
    result: Result<(), slint::SetRenderingNotifierError>,
) -> Result<(), &'static str> {
    match result {
        Err(slint::SetRenderingNotifierError::Unsupported) => Ok(()),
        _ => Err(
            "software renderer selection could not be confirmed; unexpected notifier support or existing notifier",
        ),
    }
}

// JSON strings are bounded by Unicode scalar count before escaping, with no raw
// controls/newlines. This record contains adapter metadata, never media identity.
fn bounded(value: &str) -> String {
    value.chars().take(128).collect()
}
fn json_string(value: &str) -> String {
    let mut output = String::from("\"");
    for ch in value.chars().take(128) {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if ch.is_control() => {
                let _ = write!(output, "\\u{:04x}", u32::from(ch));
            }
            ch => output.push(ch),
        }
    }
    output.push('"');
    output
}

struct DeviceEvidence {
    backend: Backend,
    device_type: DeviceType,
    adapter: String,
    driver: String,
    driver_info: String,
    identity: u64,
}
impl DeviceEvidence {
    fn new(info: &AdapterInfo) -> Self {
        // Hash complete identity strings so changes beyond diagnostic truncation
        // still invalidate a run, without retaining unbounded driver metadata.
        let mut identity = DefaultHasher::new();
        (
            info.backend,
            info.device_type,
            info.vendor,
            info.device,
            &info.name,
            &info.driver,
            &info.driver_info,
            &info.device_pci_bus_id,
        )
            .hash(&mut identity);
        Self {
            backend: info.backend,
            device_type: info.device_type,
            adapter: bounded(&info.name),
            driver: bounded(&info.driver),
            driver_info: bounded(&info.driver_info),
            identity: identity.finish(),
        }
    }
}
#[derive(Default)]
struct ProofState {
    evidence: Option<DeviceEvidence>,
    failure: Option<&'static str>,
    unexpected_api: bool,
}
impl ProofState {
    fn observe(&mut self, info: &AdapterInfo) {
        if let Err(reason) = classify(info) {
            self.fail(reason);
        }
        let evidence = DeviceEvidence::new(info);
        if let Some(first) = &self.evidence {
            if first.identity != evidence.identity {
                self.fail("actual adapter identity changed after initial setup");
            }
        } else {
            self.evidence = Some(evidence);
        }
    }
    fn fail(&mut self, reason: &'static str) {
        self.failure.get_or_insert(reason);
    }
    fn ready(&mut self, elapsed: Duration) -> Result<bool, &'static str> {
        if self.evidence.is_none() && elapsed >= Duration::from_secs(10) {
            self.fail(
                "no actual RenderingSetup device observed within the 10-second startup deadline",
            );
        }
        if let Some(reason) = self.failure {
            return Err(reason);
        }
        Ok(self.evidence.is_some())
    }
    fn finish(&self) -> Result<(), &'static str> {
        if let Some(reason) = self.failure {
            return Err(reason);
        }
        self.evidence
            .as_ref()
            .map(|_| ())
            .ok_or("no actual RenderingSetup device was observed")
    }
}

struct Observation {
    mode: RendererMode,
    proof: ProofState,
    software_confirmed: bool,
    observer_installed: bool,
    emitted: bool,
}

/// Shared only on Slint's UI thread. Rendering callbacks capture bounded proof;
/// ordinary control code consumes diagnostics and owns all failure/shutdown work.
#[derive(Clone)]
pub struct RendererObserver(Rc<RefCell<Observation>>, crate::gpu_upload::GpuUpload);
impl RendererObserver {
    pub fn new(mode: RendererMode) -> Self {
        Self::with_upload(
            mode,
            crate::gpu_upload::GpuUpload::new(crate::gpu_upload::GpuUploadMode::Cpu),
        )
    }

    pub fn with_upload(mode: RendererMode, upload: crate::gpu_upload::GpuUpload) -> Self {
        Self(
            Rc::new(RefCell::new(Observation {
                mode,
                proof: ProofState::default(),
                software_confirmed: false,
                observer_installed: false,
                emitted: false,
            })),
            upload,
        )
    }

    /// The window opens while `prepared` still translates what its first drawing needs.
    pub fn install(&self, window: &slint::Window, mut prepared: Option<JoinHandle<()>>) {
        let observed = self.clone();
        let result = window.set_rendering_notifier(move |state, api| {
            match state {
                slint::RenderingState::AfterRendering => {
                    observed.1.after_rendering();
                    return;
                }
                slint::RenderingState::RenderingTeardown => {
                    observed.1.teardown();
                    return;
                }
                slint::RenderingState::RenderingSetup => {
                    // Drawing now would only do the same work a second time.
                    if let Some(prepared) = prepared.take() {
                        let _ = prepared.join();
                    }
                }
                _ => return,
            }
            let upload = observed.1.clone();
            let mut observed = observed.0.borrow_mut();
            match api {
                slint::GraphicsAPI::WGPU30 { device, queue, .. } => {
                    observed.proof.observe(&device.adapter_info());
                    if observed.proof.failure.is_none() {
                        upload.setup(device, queue);
                    }
                }
                _ => {
                    observed.proof.unexpected_api = true;
                    observed
                        .proof
                        .fail("actual RenderingSetup API is not WGPU30");
                }
            }
        });
        let mut observed = self.0.borrow_mut();
        observed.observer_installed = result.is_ok();
        match observed.mode {
            RendererMode::Software => match software_notifier_result(result) {
                Ok(()) => observed.software_confirmed = true,
                Err(reason) => observed.proof.fail(reason),
            },
            RendererMode::Gpu => {
                if result.is_err() {
                    observed.proof.fail(
                        "actual renderer does not support installing the required setup notifier",
                    );
                }
            }
        }
    }

    pub fn fail(&self, reason: &'static str) -> RendererError {
        self.0.borrow_mut().proof.fail(reason);
        RendererError(reason)
    }

    /// The startup deadline needs a responsive event loop. A blocked driver or
    /// event loop needs external process supervision, not an in-process timer.
    pub fn ready(&self, elapsed: Duration) -> Result<bool, RendererError> {
        if let Some(reason) = self.1.failure() {
            return Err(self.fail(reason));
        }
        let mut observed = self.0.borrow_mut();
        if observed.mode == RendererMode::Software {
            return observed
                .proof
                .failure
                .map_or(Ok(observed.software_confirmed), |reason| {
                    Err(RendererError(reason))
                });
        }
        observed.proof.ready(elapsed).map_err(RendererError)
    }

    pub fn finish(&self) -> Result<(), RendererError> {
        if let Some(reason) = self.1.failure() {
            return Err(self.fail(reason));
        }
        let observed = self.0.borrow();
        if let Some(reason) = observed.proof.failure {
            return Err(RendererError(reason));
        }
        if observed.mode == RendererMode::Software {
            return observed
                .software_confirmed
                .then_some(())
                .ok_or(RendererError("actual software renderer was not confirmed"));
        }
        observed.proof.finish().map_err(RendererError)
    }

    pub fn label(&self) -> &'static str {
        let observed = self.0.borrow();
        match observed.mode {
            RendererMode::Software => "software presentation",
            RendererMode::Gpu if observed.proof.finish().is_ok() => {
                "DX12 hardware GPU presentation"
            }
            RendererMode::Gpu => "GPU setup unverified",
        }
    }

    /// At most one setup record. Final nonzero exit invalidates even an earlier
    /// confirmed record if a later setup changes device or fails classification.
    pub fn take_diagnostic(&self) -> Option<String> {
        let mut observed = self.0.borrow_mut();
        if observed.emitted
            || (observed.proof.evidence.is_none()
                && observed.proof.failure.is_none()
                && !observed.software_confirmed)
        {
            return None;
        }
        observed.emitted = true;
        let source = if observed.software_confirmed {
            "software_notifier_unsupported"
        } else if observed.proof.evidence.is_some() || observed.proof.unexpected_api {
            "RenderingSetup"
        } else {
            "not_observed"
        };
        let status = if observed.proof.failure.is_some() {
            "failed"
        } else if observed.software_confirmed {
            "software_selected"
        } else {
            "hardware_confirmed"
        };
        let (api, backend, device_type, adapter, driver, driver_info) =
            match &observed.proof.evidence {
                Some(info) => (
                    "WGPU30",
                    format!("{:?}", info.backend),
                    format!("{:?}", info.device_type),
                    info.adapter.as_str(),
                    info.driver.as_str(),
                    info.driver_info.as_str(),
                ),
                None => (
                    if observed.proof.unexpected_api {
                        "unexpected"
                    } else {
                        "not_observed"
                    },
                    "not_observed".into(),
                    "not_observed".into(),
                    "",
                    "",
                    "",
                ),
            };
        Some(format!(
            "renderer_setup={{\"requested\":\"{}\",\"proof_source\":\"{source}\",\"status\":\"{status}\",\"api\":\"{api}\",\"backend\":{},\"device_type\":{},\"adapter\":{},\"driver\":{},\"driver_info\":{},\"observer_installed\":{}}}",
            observed.mode.name(),
            json_string(&backend),
            json_string(&device_type),
            json_string(adapter),
            json_string(driver),
            json_string(driver_info),
            observed.observer_installed
        ))
    }
}
