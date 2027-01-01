//! Takes finished pictures from the film.
use super::*;

/// A reusable sink only. The media session must own the surrounding pipeline/clock.
pub fn video_sink(session: u64, delivery: LatestFrame) -> gstreamer_app::AppSink {
    keyed_video_sink(
        delivery,
        Arc::new(move |_| {
            Some(PresentationKey {
                session,
                transition: 0,
            })
        }),
    )
}

/// How the film says its pictures have to be turned, like the ones from a phone held upright.
pub(super) fn turn_of(sink: &gstreamer_app::AppSink) -> Turn {
    use gstreamer::{event::Tag, prelude::*, tags::ImageOrientation};
    let Some(pad) = sink.static_pad("sink") else {
        return Turn::default();
    };
    (0..)
        .map_while(|index| pad.sticky_event::<Tag>(index))
        .filter_map(|event| Some(Turn::named(event.tag().get::<ImageOrientation>()?.get())))
        .last()
        .unwrap_or_default()
}

/// For a sink whose pictures go to the graphics card. That turns NV12, which most decoders
/// deliver, into RGB itself; doing it here took most of a processor core. Interlaced video
/// shares its colours between lines differently, so it stays with the converter.
pub fn graphics_card_caps() -> gstreamer::Caps {
    let caps = |format| gstreamer::Caps::builder("video/x-raw").field("format", format);
    let mut all = caps("NV12").field("interlace-mode", "progressive").build();
    // The same with ten bits a colour, for HDR. Larger ones are over the memory limit.
    let size = gstreamer::IntRange::new(1, 4096);
    let ten = caps("P010_10LE").field("interlace-mode", "progressive");
    all.merge(ten.field("width", size).field("height", size).build());
    all.merge(caps("RGBA").build());
    all
}

/// Exact native-sample qualification belongs to the session adapter. Never label samples
/// with the latest accepted key: an old streaming callback may be delayed across a seek.
pub fn keyed_video_sink(
    delivery: LatestFrame,
    key_reader: SampleKeyReader,
) -> gstreamer_app::AppSink {
    use gstreamer as gst;
    let sink = gstreamer_app::AppSink::builder()
        .name("tibro-presentation")
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .build(),
        )
        .max_buffers(1)
        .max_bytes(MAX_VIDEO_BYTES as u64)
        .leaky_type(gstreamer_app::AppLeakyType::Downstream)
        .wait_on_eos(false)
        .sync(true)
        .build();
    let preroll_delivery = delivery.clone();
    // pull_sample replays pull_preroll's buffer when transitioning to PLAYING.
    // Retain just that native buffer reference until the next sample; avoid a
    // second CPU copy, UI replacement, or applied-image count for the replay.
    let preroll_buffer = Arc::new(Mutex::new(None::<(gstreamer::Buffer, PresentationKey)>));
    let sample_preroll = preroll_buffer.clone();
    let preroll_key_reader = key_reader.clone();
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_preroll(move |sink| {
                let p = &preroll_delivery.2;
                let _span = p.guard(Span::NativePrerollCallback);
                p.add(Counter::NativePrerolls, 1);
                let sample = sink.pull_preroll().map_err(|_| {
                    p.add(Counter::NativeErrors, 1);
                    gst::FlowError::Eos
                })?;
                let Some(key) = preroll_key_reader(&sample) else {
                    p.add(Counter::UnknownKeys, 1);
                    return Ok(gst::FlowSuccess::Ok);
                };
                let buffer = sample.buffer_owned();
                let committed = accept_sample(sample, key, &preroll_delivery, true, turn_of(sink))
                    .inspect_err(|_| p.add(Counter::NativeErrors, 1))?;
                *preroll_buffer.lock().unwrap_or_else(|e| e.into_inner()) = if committed {
                    buffer.map(|buffer| (buffer, key))
                } else {
                    None
                };
                Ok(gst::FlowSuccess::Ok)
            })
            .new_sample(move |sink| {
                let p = &delivery.2;
                let _span = p.guard(Span::NativeSampleCallback);
                p.add(Counter::NativeSamples, 1);
                let sample = sink.pull_sample().map_err(|_| {
                    p.add(Counter::NativeErrors, 1);
                    gst::FlowError::Eos
                })?;
                let Some(key) = key_reader(&sample) else {
                    p.add(Counter::UnknownKeys, 1);
                    return Ok(gst::FlowSuccess::Ok);
                };
                let preroll = sample_preroll
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if preroll.as_ref().zip(sample.buffer()).is_some_and(
                    |((previous, previous_key), current)| {
                        *previous_key == key
                            && std::ptr::eq(previous.as_ref(), current)
                            && delivery.shows(key)
                    },
                ) {
                    p.add(Counter::DuplicatePrerolls, 1);
                    return Ok(gst::FlowSuccess::Ok);
                }
                accept_sample(sample, key, &delivery, false, turn_of(sink))
                    .inspect_err(|_| p.add(Counter::NativeErrors, 1))?;
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    sink
}

pub(super) fn accept_sample(
    sample: gstreamer::Sample,
    key: PresentationKey,
    delivery: &LatestFrame,
    preroll: bool,
    turn: Turn,
) -> Result<bool, gstreamer::FlowError> {
    use gstreamer as gst;
    use gstreamer_video::{VideoFormat, VideoFrameExt, VideoFrameRef, VideoInfo};
    let (accepted, timed) = {
        let mut state = delivery.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key == key
            && let Some(t) = &mut state.timing
        {
            t.sample(key, &sample, preroll);
        }
        (state.shows(key), state.timing.is_some())
    };
    if !accepted {
        delivery.2.add(Counter::VideoRejected, 1);
        return Ok(false);
    }
    let caps = sample.caps().ok_or(gst::FlowError::NotNegotiated)?;
    let info = VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::NotNegotiated)?;
    {
        let fps = info.fps();
        let mut state = delivery.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.key == key {
            state.stats.source_fps = (fps.numer() > 0 && fps.denom() > 0)
                .then(|| f64::from(fps.numer()) / f64::from(fps.denom()));
        }
    }
    let map_span = delivery.2.guard(Span::NativeMapCopy);
    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
    let mapping = delivery.2.guard(Span::NativeVideoMap);
    let mapped = VideoFrameRef::from_buffer_ref_readable(buffer, &info);
    drop(mapping);
    let mapped = mapped.map_err(|_| gst::FlowError::Error)?;
    let (width, height) = (info.width(), info.height());
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err(gst::FlowError::NotNegotiated);
    }
    let (w, h) = (width as usize, height as usize);
    // Bytes of a row and number of rows, for each plane.
    let (mut nv12, planes) = match info.format() {
        VideoFormat::Rgba => (None, &[(w * 4, h)][..]),
        VideoFormat::Nv12 => (
            Some(Nv12::of(&info, caps, turn)),
            &[(w, h), (w.div_ceil(2) * 2, h.div_ceil(2))][..],
        ),
        VideoFormat::P01010le => (
            Some(Nv12::of(&info, caps, turn)),
            &[(w * 2, h), (w.div_ceil(2) * 4, h.div_ceil(2))][..],
        ),
        _ => return Err(gst::FlowError::NotNegotiated),
    };
    let size = planes.iter().map(|(row, rows)| row * rows).sum();
    if size > MAX_VIDEO_BYTES {
        return Err(gst::FlowError::NotNegotiated);
    }
    // Use mapped VideoFrame's actual stride (including VideoMeta), not width*4 assumptions.
    let source = |plane: usize| {
        let stride = usize::try_from(mapped.plane_stride()[plane])
            .ok()
            .filter(|stride| *stride >= planes[plane].0)
            .ok_or(gst::FlowError::NotNegotiated)?;
        let bytes = mapped
            .plane_data(plane as u32)
            .map_err(|_| gst::FlowError::Error)?;
        Ok((bytes, stride))
    };
    if let Some(nv12) = &mut nv12
        && let Some(uploader) = delivery.5.get()
    {
        let (luma, chroma) = (source(0)?, source(1)?);
        // Each plane has to hold all its rows; the last one may end without padding.
        let whole = |(bytes, stride): (&[u8], usize), (row, rows): (usize, usize)| {
            bytes.len() >= stride * (rows - 1) + row
        };
        if !whole(luma, planes[0]) || !whole(chroma, planes[1]) {
            return Err(gst::FlowError::Error);
        }
        let planes = [(luma.0, luma.1 as u32), (chroma.0, chroma.1 as u32)];
        let _copying = delivery.2.guard(Span::NativeVideoRowCopy);
        nv12.uploaded = uploader.upload(width, height, planes, nv12);
    }
    let uploaded = nv12.as_ref().is_some_and(|nv12| nv12.uploaded.is_some());
    let allocation = delivery.2.guard(Span::NativeVideoAllocate);
    let mut rgba = if uploaded {
        Vec::new()
    } else {
        delivery.3.acquire(size)
    };
    drop(allocation);
    let copying = delivery.2.guard(Span::NativeVideoRowCopy);
    let kept = if uploaded { &[][..] } else { planes };
    for (plane, &(row, rows)) in kept.iter().enumerate() {
        let (source, stride) = source(plane)?;
        if stride == row {
            rgba.extend_from_slice(source.get(..row * rows).ok_or(gst::FlowError::Error)?);
        } else {
            for y in 0..rows {
                let start = y.checked_mul(stride).ok_or(gst::FlowError::Error)?;
                let pixels = source
                    .get(start..start + row)
                    .ok_or(gst::FlowError::Error)?;
                rgba.extend_from_slice(pixels);
            }
        }
    }
    let rgba = if nv12.is_none() {
        // The graphics card does this while it draws. Without one, the picture is changed here.
        if let Some(tones) = player_video::hdr::ToneMap::of(&info, caps) {
            tones.apply_to_picture(&mut rgba);
        }
        turn.pixels(rgba, width, height)
    } else {
        rgba
    };
    drop(copying);
    // Observed map-to-owned CPU copy. Mapping may also trigger an opaque native
    // GPU readback, which this counter does not instrument. No zero-copy claim.
    delivery.record_readback(size);
    delivery.2.add(Counter::NativeCopiedBytes, size as u64);
    drop(map_span);
    let shape = info.par();
    let shape = (f64::from(shape.numer()) / f64::from(shape.denom())) as f32;
    let shape = if (0.1..=10.0).contains(&shape) {
        shape
    } else {
        1.0
    };
    let (shown_width, shown_height) = turn.size(width, height);
    let frame = OwnedVideoFrame {
        width: shown_width,
        height: shown_height,
        row_stride: if nv12.is_some() {
            planes[0].0
        } else {
            shown_width as usize * 4
        },
        rgba,
        pts_ns: buffer.pts().map(|p| p.nseconds()),
        nv12,
        pixel_ratio: if turn.sideways() {
            shape.recip()
        } else {
            shape
        },
    };
    let observing = delivery
        .4
        .get()
        .is_some_and(|observer| (observer.pending)());
    let origin = (timed || observing)
        .then(|| {
            let pts = buffer.pts()?;
            let stream = sample
                .segment()?
                .downcast_ref::<gst::ClockTime>()?
                .to_stream_time(pts)?;
            let stamp = player_engine::native_epoch::sample_stamp(&sample)?;
            (stamp.key == frame_timing::key(key)).then_some(AssignedVideo {
                key,
                pts_ns: pts.nseconds(),
                stream_ns: stream.nseconds(),
                sequence: stamp.segment_seqnum,
                preroll,
            })
        })
        .flatten();
    let accepted = delivery.submit_video_from(key, frame, origin, observing);
    Ok(accepted.is_ok())
}
