//! Audited narrow libass 0.17.3 C boundary.
//! No native handles or borrowed bitmaps escape this module. No Send/Sync implementations.
// ASS_Image ABI declaration is adapted from libass ass.h:
// Copyright (C) 2006 Evgeniy Stepanov <eugeni.stepanov@gmail.com>
// Copyright (C) 2011 Grigori Goronzy <greg@chown.ath.cx>
// Permission to use, copy, modify, and distribute this software for any purpose with or
// without fee is hereby granted, provided that the above copyright notice and this
// permission notice appear in all copies.
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD
// TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS.
// IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR
// CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR
// PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION,
// ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
use crate::{
    FontAsset, FontPolicy, Source, SubtitleError, SubtitleFrame, SubtitleImage, SubtitlePacket,
    error,
};
use std::{
    ffi::{CString, c_char, c_int, c_void},
    marker::PhantomData,
    ptr,
    rc::Rc,
};

// Prefix layout transcribed from shipped ass.h. New trailing fields are not accessed.
// C int/u32/pointer fields and repr(C) preserve x64 MSVC padding and enum representation.
#[repr(C)]
struct Image {
    w: c_int,
    h: c_int,
    stride: c_int,
    bitmap: *mut u8,
    color: u32,
    dst_x: c_int,
    dst_y: c_int,
    next: *mut Image,
    kind: c_int,
}
// Independently checked by MSVC C11 static assertions against SDK ass.h; see native audit.
#[cfg(all(windows, target_pointer_width = "64"))]
const _: () = {
    assert!(std::mem::size_of::<Image>() == 56);
    assert!(std::mem::offset_of!(Image, bitmap) == 16);
    assert!(std::mem::offset_of!(Image, color) == 24);
    assert!(std::mem::offset_of!(Image, dst_x) == 28);
    assert!(std::mem::offset_of!(Image, dst_y) == 32);
    assert!(std::mem::offset_of!(Image, next) == 40);
    assert!(std::mem::offset_of!(Image, kind) == 48);
};
unsafe extern "C" {
    fn ass_library_version() -> c_int;
    fn ass_library_init() -> *mut c_void;
    fn ass_library_done(library: *mut c_void);
    fn ass_renderer_init(library: *mut c_void) -> *mut c_void;
    fn ass_renderer_done(renderer: *mut c_void);
    fn ass_new_track(library: *mut c_void) -> *mut c_void;
    fn ass_free_track(track: *mut c_void);
    fn ass_read_memory(
        library: *mut c_void,
        buf: *mut c_char,
        size: usize,
        codepage: *const c_char,
    ) -> *mut c_void;
    fn ass_process_codec_private(track: *mut c_void, data: *const c_char, size: c_int);
    fn ass_process_chunk(
        track: *mut c_void,
        data: *const c_char,
        size: c_int,
        time: i64,
        duration: i64,
    );
    fn ass_add_font(library: *mut c_void, name: *const c_char, data: *const c_char, size: c_int);
    fn ass_set_fonts(
        renderer: *mut c_void,
        default_font: *const c_char,
        family: *const c_char,
        provider: c_int,
        config: *const c_char,
        update: c_int,
    );
    fn ass_set_style_overrides(library: *mut c_void, list: *mut *mut c_char);
    fn ass_process_force_style(track: *mut c_void);
    fn ass_set_frame_size(renderer: *mut c_void, w: c_int, h: c_int);
    fn ass_set_storage_size(renderer: *mut c_void, w: c_int, h: c_int);
    fn ass_set_cache_limits(renderer: *mut c_void, glyphs: c_int, megabytes: c_int);
    fn ass_render_frame(
        renderer: *mut c_void,
        track: *mut c_void,
        time: i64,
        changed: *mut c_int,
    ) -> *mut Image;
}

pub(super) struct Context {
    library: *mut c_void,
    renderer: *mut c_void,
    track: *mut c_void,
    _thread: PhantomData<Rc<()>>,
    cached: Option<SubtitleFrame>,
}
impl Context {
    pub(super) fn new(fonts: &[FontAsset], policy: &FontPolicy) -> Result<Self, SubtitleError> {
        let family = policy
            .fallback_family
            .as_deref()
            .map(|s| {
                if s.is_empty() || s.len() > 256 {
                    return Err(error("invalid fallback font family"));
                }
                CString::new(s).map_err(|_| error("fallback family contains NUL"))
            })
            .transpose()?;
        if fonts.len() > 64 {
            return Err(error("explicit font budget exceeds 64 fonts/32 MiB"));
        }
        let mut names = Vec::new();
        let mut costs = Vec::with_capacity(fonts.len());
        let mut total_cost = 0usize;
        for f in fonts {
            // The pinned SDK's ftoption.h disables FT_CONFIG_OPTION_USE_BROTLI and an
            // actual WOFF2 memory-font probe failed. Do not silently accept then lose glyphs.
            if f.data.starts_with(b"wOF2") {
                return Err(error(
                    "WOFF2 unsupported by this pinned native font build; convert to TTF/OTF or WOFF first",
                ));
            }
            if f.data.is_empty() || f.data.len() > 16 * 1024 * 1024 || f.name.len() > 1024 {
                return Err(error("font must contain 1 byte..16 MiB and a bounded name"));
            }
            let cost = crate::font_admission::font_cost(&f.data)
                .map_err(|failure| error(&format!("font admission: {failure}")))?;
            total_cost = total_cost
                .checked_add(cost)
                .filter(|cost| *cost <= 32 * 1024 * 1024)
                .ok_or_else(|| error("explicit font budget exceeds 64 fonts/32 MiB"))?;
            costs.push(cost);
            names.push(CString::new(f.name.as_str()).map_err(|_| error("font name contains NUL"))?);
        }
        // All structural/per-font/aggregate bounds precede decompression and
        // native construction. The shared validator uses bounded scratch and
        // rejects a corrupt compressed stream before it can replace live fonts.
        for (font, cost) in fonts.iter().zip(costs) {
            crate::font_admission::admit_font(&font.data, cost)
                .map_err(|failure| error(&format!("font admission: {failure}")))?;
        }
        // SAFETY: no arguments; exact runtime gate protects this hand-declared ABI.
        if unsafe { ass_library_version() } != 0x01703000 {
            return Err(error("unsupported libass runtime: expected exactly 0.17.3"));
        }
        // SAFETY: constructors return unique library and renderer handles, checked before use.
        let mut context = Self {
            library: unsafe { ass_library_init() },
            renderer: ptr::null_mut(),
            track: ptr::null_mut(),
            _thread: PhantomData,
            cached: None,
        };
        if context.library.is_null() {
            return Err(error("libass library initialization failed"));
        }
        // SAFETY: input strings and byte buffers live through calls; libass duplicates both.
        // Font sizes are bounded above by 16 MiB and therefore fit c_int.
        unsafe {
            for (font, name) in fonts.iter().zip(&names) {
                ass_add_font(
                    context.library,
                    name.as_ptr(),
                    font.data.as_ptr().cast(),
                    font.data.len() as c_int,
                );
            }
            context.renderer = ass_renderer_init(context.library);
        }
        if context.renderer.is_null() {
            return Err(error("libass renderer initialization failed"));
        }
        // SAFETY: renderer is live. Provider NONE can isolate explicit fixture fonts;
        // libass copies family. Null optional path/config pointers are supported by the API.
        unsafe {
            ass_set_fonts(
                context.renderer,
                ptr::null(),
                family.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                i32::from(policy.system_fonts),
                ptr::null(),
                0,
            );
            ass_set_cache_limits(context.renderer, 4096, 32);
        }
        Ok(context)
    }
    pub(super) fn reload(
        &mut self,
        source: &Source,
        overrides: &[String],
    ) -> Result<(), SubtitleError> {
        let strings: Vec<_> = overrides
            .iter()
            .map(|s| CString::new(s.as_str()).map_err(|_| error("style contains NUL")))
            .collect::<Result<_, _>>()?;
        let mut pointers: Vec<_> = strings.iter().map(|s| s.as_ptr().cast_mut()).collect();
        pointers.push(ptr::null_mut());
        // SAFETY: null-terminated pointers stay valid through call; library copies the list.
        unsafe {
            ass_set_style_overrides(self.library, pointers.as_mut_ptr());
        }
        let track = match source {
            Source::Packets(codec) => {
                // SAFETY: library is live; codec data valid through synchronous parser call.
                let track = unsafe { ass_new_track(self.library) };
                if !track.is_null() {
                    unsafe {
                        ass_process_codec_private(
                            track,
                            codec.as_ptr().cast(),
                            codec.len() as c_int,
                        );
                    }
                }
                track
            }
            Source::File(file) => {
                let mut copy = file.clone();
                // SAFETY: mutable input is owned through call, bounded, and UTF-8 validated.
                unsafe {
                    ass_read_memory(
                        self.library,
                        copy.as_mut_ptr().cast(),
                        copy.len(),
                        ptr::null(),
                    )
                }
            }
        };
        if track.is_null() {
            return Err(error("libass could not create ASS track"));
        }
        // SAFETY: track belongs to library; process_force_style only edits native-owned styles.
        // The old unique track has no image references exposed to any caller.
        unsafe {
            ass_process_force_style(track);
            if !self.track.is_null() {
                ass_free_track(self.track);
            }
        }
        self.track = track;
        self.cached = None;
        Ok(())
    }
    pub(super) fn push(&mut self, p: &SubtitlePacket) {
        // Packet replay can invalidate Rust output even when libass reports
        // detect_change=0 at the same time. Never reuse a pre-packet cache.
        self.cached = None;
        // SAFETY: validated bounded packet, live track, synchronous parsing copies event data.
        unsafe {
            ass_process_chunk(
                self.track,
                p.data.as_ptr().cast(),
                p.data.len() as c_int,
                p.pts_ms,
                p.duration_ms,
            );
        }
    }
    pub(super) fn render(
        &mut self,
        time: i64,
        viewport: (u32, u32),
        max_bytes: usize,
        max_images: usize,
    ) -> Result<SubtitleFrame, SubtitleError> {
        let mut changed = 0;
        // SAFETY: renderer/track live and thread-confined; validated dimensions fit c_int.
        let mut cursor = unsafe {
            ass_set_frame_size(self.renderer, viewport.0 as c_int, viewport.1 as c_int);
            ass_set_storage_size(self.renderer, viewport.0 as c_int, viewport.1 as c_int);
            ass_render_frame(self.renderer, self.track, time, &mut changed)
        };
        if changed == 0
            && let Some(frame) = &self.cached
            && (frame.width, frame.height) == viewport
        {
            if frame.images.len() > max_images
                || frame.images.iter().map(|i| i.rgba.len()).sum::<usize>() > max_bytes
            {
                return Err(error(
                    "cached subtitle frame exceeds admitted output budget",
                ));
            }
            let mut frame = frame.clone();
            frame.changed = false;
            return Ok(frame);
        }
        let mut images = Vec::new();
        let mut bytes = 0usize;
        let mut count = 0;
        while !cursor.is_null() {
            count += 1;
            if count > max_images.min(10_000) {
                return Err(error("native subtitle image count exceeds limit"));
            }
            // SAFETY: native linked list remains alive until next renderer mutation. This
            // function performs no native calls while walking/copying. Never dereference next
            // after returning; every output pixel is owned by Rust.
            let image = unsafe { &*cursor };
            cursor = image.next;
            if image.w == 0 || image.h == 0 {
                continue;
            }
            if image.w < 0
                || image.h < 0
                || image.stride < image.w
                || image.bitmap.is_null()
                || image.dst_x < 0
                || image.dst_y < 0
            {
                return Err(error("invalid libass bitmap geometry"));
            }
            let (w, h, x, y) = (
                image.w as u32,
                image.h as u32,
                image.dst_x as u32,
                image.dst_y as u32,
            );
            if u64::from(x) + u64::from(w) > u64::from(viewport.0)
                || u64::from(y) + u64::from(h) > u64::from(viewport.1)
            {
                return Err(error("libass bitmap exceeds viewport"));
            }
            let length = (w as usize)
                .checked_mul(h as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| error("bitmap size overflow"))?;
            bytes = bytes
                .checked_add(length)
                .ok_or_else(|| error("bitmap budget overflow"))?;
            if bytes > max_bytes.min(64 * 1024 * 1024) {
                return Err(error("owned subtitle frame exceeds 64 MiB"));
            }
            let stride = image.stride as usize;
            let last = (h as usize - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(w as usize))
                .ok_or_else(|| error("bitmap stride overflow"))?;
            if last > isize::MAX as usize {
                return Err(error("bitmap span exceeds pointer bounds"));
            }
            let mut rgba = Vec::with_capacity(length);
            let [r, g, b, a] = image.color.to_be_bytes();
            for row in 0..h as usize {
                // SAFETY: header guarantees stride*(h-1)+w bytes (last row unpadded).
                // Checked arithmetic above; copy only width samples, within live native data.
                let alpha = unsafe {
                    std::slice::from_raw_parts(image.bitmap.add(row * stride), w as usize)
                };
                for coverage in alpha {
                    rgba.extend_from_slice(&[
                        r,
                        g,
                        b,
                        ((u32::from(*coverage) * u32::from(255 - a) + 127) / 255) as u8,
                    ]);
                }
            }
            images.push(SubtitleImage {
                x,
                y,
                width: w,
                height: h,
                rgba: rgba.into(),
            });
        }
        let frame = SubtitleFrame {
            width: viewport.0,
            height: viewport.1,
            images,
            changed: changed != 0,
        };
        self.cached = Some(frame.clone());
        Ok(frame)
    }
}
impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: uniquely owned handles, no outstanding borrowed output. Library outlives
        // both track and renderer; null fields cover each partial initialization failure.
        unsafe {
            if !self.track.is_null() {
                ass_free_track(self.track);
            }
            if !self.renderer.is_null() {
                ass_renderer_done(self.renderer);
            }
            if !self.library.is_null() {
                ass_library_done(self.library);
            }
        }
    }
}
