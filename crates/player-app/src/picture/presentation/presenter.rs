//! Puts the newest picture and subtitles into the window.
use super::*;

pub struct Presenter {
    pub(super) delivery: LatestFrame,
    pub(super) session: u64,
    pub(super) rate: Rc<RefCell<VideoUpdateRate>>,
    pub(super) _wakeup: crate::wakeup::WakeRegistration,
    pub(super) _upload_timer: Option<slint::Timer>,
}

pub struct PresentationConfiguration {
    pub session: u64,
    pub delivery: LatestFrame,
    /// Static, authored native caption artifact for this standalone diagnostic ONLY.
    /// The integrated caller supplies actual SubtitleFrame with each submission.
    pub diagnostic_overlay: Option<SubtitleFrame>,
}

impl Presenter {
    pub(crate) fn clear_window_video(&self, window: &crate::PlayerWindow) {
        self.delivery
            .assign_window_video(window, slint::Image::default(), None);
    }
    pub fn attach(
        window: &crate::PlayerWindow,
        configuration: PresentationConfiguration,
    ) -> Result<Self, PresentationError> {
        Self::attach_internal(
            window,
            configuration.delivery,
            Some(configuration.session),
            configuration.diagnostic_overlay,
            crate::gpu_upload::GpuUpload::new(crate::gpu_upload::GpuUploadMode::Cpu),
        )
    }
    /// One UI attachment follows accepted worker transitions without a UI round trip.
    pub fn attach_keyed(
        window: &crate::PlayerWindow,
        delivery: LatestFrame,
    ) -> Result<Self, PresentationError> {
        Self::attach_keyed_with_upload(
            window,
            delivery,
            crate::gpu_upload::GpuUpload::new(crate::gpu_upload::GpuUploadMode::Cpu),
        )
    }
    pub fn attach_keyed_with_upload(
        window: &crate::PlayerWindow,
        delivery: LatestFrame,
        upload: crate::gpu_upload::GpuUpload,
    ) -> Result<Self, PresentationError> {
        Self::attach_internal(window, delivery, None, None, upload)
    }
    pub(super) fn attach_internal(
        window: &crate::PlayerWindow,
        delivery: LatestFrame,
        diagnostic_session: Option<u64>,
        diagnostic_overlay: Option<SubtitleFrame>,
        upload: crate::gpu_upload::GpuUpload,
    ) -> Result<Self, PresentationError> {
        use slint::ComponentHandle;
        let weak_window = window.as_weak();
        let applied_delivery = delivery.clone();
        let session = diagnostic_session.unwrap_or_else(|| delivery.accepted_key().session);
        let rate = Rc::new(RefCell::new(VideoUpdateRate::new(Instant::now())));
        let applied_rate = rate.clone();
        let applied_upload = upload.clone();
        if upload.mode() == crate::gpu_upload::GpuUploadMode::Texture {
            let _ = delivery.5.set(upload.uploader());
        }
        // All image allocation, Slint image/property changes and rate state stay on the UI thread.
        window.on_frame_ready(move || {
            let p = &applied_delivery.2;
            let _span = p.guard(Span::UiFrameCallback);
            p.add(Counter::UiCallbacks, 1);
            let key = applied_delivery.accepted_key();
            if diagnostic_session.is_some_and(|session| {
                key != (PresentationKey {
                    session,
                    transition: 0,
                })
            }) {
                return;
            }
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if applied_upload.mode() == crate::gpu_upload::GpuUploadMode::Texture {
                let _ = applied_upload.update(key, false, None);
            }
            let allow_video = applied_delivery.video_ready()
                && applied_delivery.shows(key)
                && (applied_upload.mode() == crate::gpu_upload::GpuUploadMode::Cpu
                    || applied_upload.can_accept());
            let mut received = frame_timing::Taken::default();
            let update = applied_delivery
                .take_with_receipts(key, allow_video, Some(&mut received))
                .unwrap_or(PresentationUpdate {
                    key,
                    video: None,
                    captions: None,
                    reset: false,
                    clear_video: false,
                });
            if update.reset {
                applied_rate.borrow_mut().reset_window(Instant::now());
            }
            if update.clear_video {
                *applied_rate.borrow_mut() = VideoUpdateRate::new(Instant::now());
                applied_delivery.assign_window_video(&window, slint::Image::default(), None);
                p.add(Counter::UiVideoClears, 1);
                window.set_ready(false);
            }
            let has_video = update.video.is_some();
            if applied_upload.mode() == crate::gpu_upload::GpuUploadMode::Texture {
                let _preparation = p.guard(Span::UiVideoPrepare);
                if let Some(prepared) = applied_upload.update_observed(
                    key,
                    update.clear_video,
                    update.video,
                    received.origin,
                ) && applied_delivery.video_ready()
                    && applied_delivery.accepted_key() == key
                    && applied_upload.commit(&prepared, applied_delivery.accepted_key())
                {
                    let _assignment = p.guard(Span::UiVideoAssign);
                    applied_delivery.assign_window_video(&window, prepared.image, prepared.origin);
                    p.add(Counter::UiVideoAssignments, 1);
                    applied_rate.borrow_mut().record_update(Instant::now());
                    window.set_video_ratio(
                        prepared.width as f32 / prepared.height as f32 * prepared.pixel_ratio,
                    );
                    window.set_ready(true);
                }
            } else if let Some(frame) = update.video {
                let width = frame.width;
                let height = frame.height;
                let pixel_ratio = frame.pixel_ratio;
                let Ok(pixels) = applied_delivery.prepare_video_pixels_owned(frame) else {
                    return;
                };
                let row = width as usize * 4;
                p.add(Counter::UiVideoCopiedBytes, (row * height as usize) as u64);
                applied_delivery.record_upload(row * height as usize);
                if !applied_delivery.video_ready() || !applied_delivery.shows(key) {
                    return;
                }
                {
                    let _assignment = p.guard(Span::UiVideoAssign);
                    applied_delivery.assign_window_video(
                        &window,
                        slint::Image::from_rgba8(pixels),
                        received.origin,
                    );
                    if let Some(receipt) = received.video {
                        applied_delivery.assigned(key, OutputStage::VideoAssigned, receipt);
                    }
                }
                p.add(Counter::UiVideoAssignments, 1);
                applied_rate.borrow_mut().record_update(Instant::now());
                window.set_video_ratio(width as f32 / height as f32 * pixel_ratio);
                window.set_ready(true);
            }
            let captions = if has_video {
                diagnostic_overlay.as_ref().or(update.captions.as_ref())
            } else {
                update.captions.as_ref()
            };
            if let Some(captions) = captions {
                if validate_subtitles(captions, captions.width, captions.height).is_err() {
                    return;
                }
                let building = p.guard(Span::UiCaptionBitmapModelBuild);
                let layers: Vec<_> = captions
                    .images
                    .iter()
                    .map(|image| {
                        let buffer =
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                image.rgba.as_slice(),
                                image.width,
                                image.height,
                            );
                        applied_delivery.record_caption_upload(image.rgba.len());
                        p.add(Counter::UiCaptionImagesBuilt, 1);
                        p.add(Counter::UiCaptionCopiedBytes, image.rgba.len() as u64);
                        crate::CaptionLayer {
                            bitmap: slint::Image::from_rgba8(buffer),
                            left: image.x as f32 / captions.width as f32,
                            top: image.y as f32 / captions.height as f32,
                            w: image.width as f32 / captions.width as f32,
                            h: image.height as f32 / captions.height as f32,
                        }
                    })
                    .collect();
                drop(building);
                if !applied_delivery.shows(key) {
                    return;
                }
                {
                    let _assignment = p.guard(Span::UiCaptionAssign);
                    let bottom = layers.iter().filter(|c| c.top > 0.5);
                    window.set_caption_bottom(bottom.map(|c| c.top + c.h).fold(0., f32::max));
                    window.set_captions(Rc::new(slint::VecModel::from(layers)).into());
                    if !(has_video && diagnostic_overlay.is_some())
                        && let Some(receipt) = received.caption
                    {
                        applied_delivery.assigned(key, OutputStage::CaptionsAssigned, receipt);
                    }
                }
                applied_delivery.record_caption_assignment(captions.images.is_empty());
            }
        });
        let weak_window = window.as_weak();
        let dispatcher: crate::wakeup::WakeDispatcher = Arc::new(move |ticket| {
            let weak_window = weak_window.clone();
            slint::invoke_from_event_loop(move || {
                // Release wake ownership BEFORE the handler takes the independent latest slots.
                if ticket.begin()
                    && let Some(window) = weak_window.upgrade()
                {
                    window.invoke_frame_ready();
                }
            })
            .map_err(|_| ())
        });
        let wakeup = if let Some(session) = diagnostic_session {
            delivery.set_wakeup(session, dispatcher)
        } else {
            delivery.set_keyed_wakeup(dispatcher)
        };
        let upload_timer = if upload.mode() == crate::gpu_upload::GpuUploadMode::Texture {
            let timer = slint::Timer::default();
            let weak = window.as_weak();
            let pending_delivery = delivery.clone();
            let (next, waiting) = (weak.clone(), delivery.clone());
            upload.set_after_drawing(move || {
                if waiting.stats().pending_frames != 0 {
                    let next = next.clone();
                    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                        if let Some(window) = next.upgrade() {
                            window.invoke_frame_ready();
                        }
                    });
                }
            });
            timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(8),
                move || {
                    if (upload.needs_pump() || pending_delivery.stats().pending_frames != 0)
                        && let Some(window) = weak.upgrade()
                    {
                        window.invoke_frame_ready();
                    }
                },
            );
            Some(timer)
        } else {
            None
        };
        Ok(Self {
            delivery,
            session,
            rate,
            _wakeup: wakeup,
            _upload_timer: upload_timer,
        })
    }
    pub fn submit(
        &self,
        frame: OwnedVideoFrame,
        subtitles: SubtitleFrame,
    ) -> Result<(), PresentationError> {
        self.delivery.submit(self.session, frame, subtitles)
    }
    pub fn stats(&self) -> FrameDeliveryStats {
        self.delivery.stats()
    }
    pub fn set_paused(&self, paused: bool) {
        self.rate.borrow_mut().set_paused(paused, Instant::now());
    }
    pub fn reset_rate_window(&self) {
        self.rate.borrow_mut().reset_window(Instant::now());
    }
    pub fn video_rate(&self) -> VideoRateSnapshot {
        self.rate.borrow().snapshot(Instant::now())
    }
}
