//! Authenticate the two Matroska/WebM WebVTT mappings against the exact selected
//! stream. GStreamer 1.28.9 emits their cue bytes but omits their CodecID in caps.
use super::{CaptionFailure, CaptionStream, io, protected_read};
use crate::timed_text::RawTextFormat;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
};

const EBML: u32 = 0x1A45_DFA3;
const DOCTYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_UID: u32 = 0x73C5;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const MAX_ELEMENTS: usize = 8192;

struct Reader<'a> {
    file: File,
    check: &'a dyn Fn() -> Result<(), CaptionFailure>,
    elements: usize,
}
struct Element {
    id: u32,
    payload: Range<u64>,
    unknown_size: bool,
}
struct Track {
    number: u64,
    uid: u64,
    format: Option<RawTextFormat>,
}

pub(super) fn authenticate(
    path: &Path,
    streams: &mut [CaptionStream],
    check: impl Fn() -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    if !streams
        .iter()
        .any(|stream| stream.codec == "application/x-subtitle-unknown")
    {
        return Ok(());
    }
    let parsed = (|| {
        let file = protected_read(path)?;
        let len = file.metadata().map_err(io)?.len();
        let mut reader = Reader {
            file,
            check: &check,
            elements: 0,
        };
        reader.tracks(len)
    })();
    check()?;
    // Metadata is optional for an already refused stream. A damaged or unknown
    // subtitle must not block playback or change the caps of a healthy sibling.
    let Ok(tracks) = parsed else { return Ok(()) };
    for track in tracks {
        if let Some(format) = track.format {
            // Exact suffix published by pinned matroskademux. The complete
            // acquired native ID and caps remain the packet scanner's authority.
            let suffix = format!("{:03}:{:03}", track.number, track.uid);
            for stream in streams.iter_mut().filter(|stream| {
                stream.codec == "application/x-subtitle-unknown"
                    && stream
                        .native_id
                        .rsplit_once('/')
                        .is_some_and(|(_, id)| id == suffix)
            }) {
                stream.webvtt = Some(format);
            }
        }
    }
    check()
}

impl Reader<'_> {
    fn read_at(&mut self, offset: u64, data: &mut [u8]) -> Result<(), CaptionFailure> {
        (self.check)()?;
        self.file.seek(SeekFrom::Start(offset)).map_err(io)?;
        self.file.read_exact(data).map_err(io)
    }

    fn element(&mut self, start: u64, end: u64) -> Result<Element, CaptionFailure> {
        self.elements += 1;
        if self.elements > MAX_ELEMENTS {
            return Err(CaptionFailure::ResourceLimit(
                "Matroska track metadata elements",
            ));
        }
        let mut header = [0; 12];
        let width = (end - start).min(12) as usize;
        self.read_at(start, &mut header[..width])?;
        let bytes = &header[..width];
        let (id, id_width, _) = vint(bytes, 4, true).ok_or_else(invalid)?;
        let (size, size_width, unknown_size) =
            vint(&bytes[id_width..], 8, false).ok_or_else(invalid)?;
        let begin = start
            .checked_add((id_width + size_width) as u64)
            .ok_or_else(invalid)?;
        let finish = if unknown_size {
            end
        } else {
            begin
                .checked_add(size)
                .filter(|n| *n <= end)
                .ok_or_else(invalid)?
        };
        Ok(Element {
            id: id as u32,
            payload: begin..finish,
            unknown_size,
        })
    }

    fn children(
        &mut self,
        range: Range<u64>,
        mut visit: impl FnMut(&mut Self, Element) -> Result<(), CaptionFailure>,
    ) -> Result<(), CaptionFailure> {
        let mut cursor = range.start;
        while cursor < range.end {
            let child = self.element(cursor, range.end)?;
            if child.unknown_size {
                return Err(invalid());
            }
            cursor = child.payload.end;
            visit(self, child)?;
        }
        Ok(())
    }

    fn tracks(&mut self, len: u64) -> Result<Vec<Track>, CaptionFailure> {
        let header = self.element(0, len)?;
        if header.id != EBML || header.unknown_size {
            return Ok(Vec::new());
        }
        let mut doctype = None;
        let segment_start = header.payload.end;
        self.children(header.payload, |reader, child| {
            if child.id == DOCTYPE {
                let mut data = [0; 8];
                let name = reader.small(child.payload, &mut data)?;
                insert(&mut doctype, matches!(name, b"matroska" | b"webm"))?;
            }
            Ok(())
        })?;
        if doctype != Some(true) {
            return Ok(Vec::new());
        }
        let mut cursor = segment_start;
        while cursor < len {
            let element = self.element(cursor, len)?;
            if element.id == SEGMENT {
                return self.segment_tracks(element.payload);
            }
            if element.unknown_size {
                break;
            }
            cursor = element.payload.end;
        }
        Ok(Vec::new())
    }

    fn segment_tracks(&mut self, range: Range<u64>) -> Result<Vec<Track>, CaptionFailure> {
        let mut cursor = range.start;
        while cursor < range.end {
            let element = self.element(cursor, range.end)?;
            if element.unknown_size {
                break;
            }
            if element.id == TRACKS {
                let mut tracks = Vec::new();
                self.children(element.payload, |reader, child| {
                    if child.id != TRACK_ENTRY {
                        return Ok(());
                    }
                    if tracks.len() >= 128 {
                        return Err(CaptionFailure::ResourceLimit("Matroska track count"));
                    }
                    let track = reader.track(child.payload)?;
                    if let Some(track) = track {
                        if tracks
                            .iter()
                            .any(|previous: &Track| previous.number == track.number)
                        {
                            return Err(invalid());
                        }
                        tracks.push(track);
                    }
                    Ok(())
                })?;
                return Ok(tracks);
            }
            cursor = element.payload.end;
        }
        Ok(Vec::new())
    }

    fn track(&mut self, range: Range<u64>) -> Result<Option<Track>, CaptionFailure> {
        let (mut number, mut uid, mut kind, mut codec) = (None, None, None, None);
        self.children(range, |reader, child| {
            match child.id {
                TRACK_NUMBER => insert(&mut number, reader.uint(child.payload)?)?,
                TRACK_UID => insert(&mut uid, reader.uint(child.payload)?)?,
                TRACK_TYPE => insert(&mut kind, reader.uint(child.payload)?)?,
                CODEC_ID => {
                    let mut data = [0; 32];
                    let format = if child.payload.end - child.payload.start <= data.len() as u64 {
                        match reader.small(child.payload, &mut data)? {
                            b"S_TEXT/WEBVTT" => Some(RawTextFormat::WebVtt),
                            b"D_WEBVTT/SUBTITLES" | b"D_WEBVTT/CAPTIONS" => {
                                Some(RawTextFormat::WebVttLegacy)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    insert(&mut codec, format)?;
                }
                _ => {}
            }
            Ok(())
        })?;
        let (Some(number), Some(uid)) = (number, uid) else {
            return Ok(None);
        };
        Ok(Some(Track {
            number,
            uid,
            format: if number != 0 && uid != 0 && kind == Some(17) {
                codec.flatten()
            } else {
                None
            },
        }))
    }

    fn small<'a>(
        &mut self,
        range: Range<u64>,
        buffer: &'a mut [u8],
    ) -> Result<&'a [u8], CaptionFailure> {
        let width = usize::try_from(range.end - range.start).map_err(|_| invalid())?;
        let data = buffer.get_mut(..width).ok_or_else(invalid)?;
        self.read_at(range.start, data)?;
        Ok(data)
    }

    fn uint(&mut self, range: Range<u64>) -> Result<u64, CaptionFailure> {
        let mut bytes = [0; 8];
        let width = range.end - range.start;
        if !(1..=8).contains(&width) {
            return Err(invalid());
        }
        let data = self.small(range, &mut bytes[8 - width as usize..])?;
        debug_assert_eq!(data.len(), width as usize);
        Ok(u64::from_be_bytes(bytes))
    }
}

fn vint(bytes: &[u8], max_width: usize, keep_marker: bool) -> Option<(u64, usize, bool)> {
    let first = *bytes.first()?;
    let width = first.leading_zeros() as usize + 1;
    if width > max_width {
        return None;
    }
    let rest = bytes.get(1..width)?;
    let first = if keep_marker {
        first
    } else {
        first & !(0x80 >> (width - 1))
    };
    let value = rest.iter().fold(u64::from(first), |value, byte| {
        value << 8 | u64::from(*byte)
    });
    let unknown = !keep_marker && value == (1 << (width * 7)) - 1;
    Some((value, width, unknown))
}

fn insert<T>(slot: &mut Option<T>, value: T) -> Result<(), CaptionFailure> {
    if slot.replace(value).is_some() {
        return Err(invalid());
    }
    Ok(())
}
fn invalid() -> CaptionFailure {
    CaptionFailure::InvalidData("Matroska track metadata")
}

// Reuse the existing protected Matroska reader. Failure makes only the
// fractional-frame adjacency optimization unavailable.
impl super::CaptionSource {
    pub(crate) fn retained_video_cadence(&self) -> Option<(u64, u64)> {
        let name = self.path().extension()?.to_str()?;
        if !["mkv", "mk3d", "webm"]
            .iter()
            .any(|extension| name.eq_ignore_ascii_case(extension))
        {
            return None;
        }
        let file = protected_read(self.path()).ok()?;
        let len = file.metadata().ok()?.len();
        let reads = std::cell::Cell::new(0usize);
        let check = || {
            let n = reads.get();
            if n >= 256 {
                return Err(invalid());
            }
            reads.set(n + 1);
            Ok(())
        };
        Reader {
            file,
            check: &check,
            elements: 0,
        }
        .video_cadence(len)
        .ok()
        .flatten()
    }
}

impl Reader<'_> {
    fn video_cadence(&mut self, len: u64) -> Result<Option<(u64, u64)>, CaptionFailure> {
        let header = self.element(0, len)?;
        if header.id != EBML || header.unknown_size || header.payload.end > 4096 {
            return Ok(None);
        }
        let mut doc = None;
        let start = header.payload.end;
        self.children(header.payload, |r, c| {
            if c.id == DOCTYPE {
                let mut b = [0; 8];
                insert(
                    &mut doc,
                    matches!(r.small(c.payload, &mut b)?, b"matroska" | b"webm"),
                )?;
            }
            Ok(())
        })?;
        if doc != Some(true) {
            return Ok(None);
        }
        let segment = self.element(start, len)?;
        if segment.id != SEGMENT {
            return Ok(None);
        }
        let mut pos = segment.payload.start;
        let (mut tick, mut nominal) = (None, None);
        while pos < segment.payload.end && pos < 65536 {
            let el = self.element(pos, segment.payload.end)?;
            pos = el.payload.end;
            if el.unknown_size || pos > 65536 || el.id == 0x1F43_B675 {
                return Ok(None);
            }
            match el.id {
                0x1549_A966 => self.children(el.payload, |r, c| {
                    if c.id == 0x2AD7B1 {
                        insert(&mut tick, r.uint(c.payload)?)?;
                    }
                    Ok(())
                })?,
                TRACKS => self.children(el.payload, |r, c| {
                    if c.id != TRACK_ENTRY {
                        return Ok(());
                    }
                    let (mut kind, mut duration, mut scaled) = (None, None, false);
                    r.children(c.payload, |r, t| {
                        match t.id {
                            TRACK_TYPE => insert(&mut kind, r.uint(t.payload)?)?,
                            0x23E383 => insert(&mut duration, r.uint(t.payload)?)?,
                            // Decline optional per-track clock/offset transformations.
                            0x23314F | 0x537F => scaled = true,
                            _ => (),
                        }
                        Ok(())
                    })?;
                    if kind == Some(1) {
                        if scaled || duration.is_none() {
                            return Err(invalid());
                        }
                        insert(&mut nominal, duration.unwrap())?;
                    }
                    Ok(())
                })?,
                _ => (),
            }
            if let (Some(tick), Some(nominal)) = (tick, nominal) {
                return Ok(tick
                    .checked_mul(2)
                    .is_some_and(|twice| tick > 0 && twice < nominal)
                    .then_some((tick, nominal)));
            }
        }
        Ok(None)
    }
}
