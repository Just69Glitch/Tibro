//! Preserve the original track timing metadata that GStreamer's Matroska
//! muxer does not expose for AAC. Only the controlled mux header is edited.
use super::*;
use std::io::Read;
use std::ops::Range;
const LIMIT: usize = 1024 * 1024;
const EBML: u64 = 0x1a45dfa3;
const SEGMENT: u64 = 0x18538067;
const INFO: u64 = 0x1549a966;
const TRACKS: u64 = 0x1654ae6b;
const CLUSTER: u64 = 0x1f43b675;
const TRACK: u64 = 0xae;
mod tracks;
use tracks::Track;
fn invalid() -> JobFailure {
    failure("unsupported or malformed Matroska preparation header")
}
#[derive(Clone)]
struct Element {
    id: u64,
    size_field: Range<usize>,
    body: usize,
    size: Option<usize>,
}
impl Element {
    fn end(&self) -> Result<usize, JobFailure> {
        self.body
            .checked_add(self.size.ok_or_else(invalid)?)
            .ok_or_else(invalid)
    }
    fn bytes<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], JobFailure> {
        data.get(self.body..self.end()?).ok_or_else(invalid)
    }
}
fn unsigned(bytes: &[u8]) -> Result<u64, JobFailure> {
    if bytes.is_empty() || bytes.len() > 8 {
        return Err(invalid());
    }
    Ok(bytes.iter().fold(0, |v, b| (v << 8) | u64::from(*b)))
}
fn element_at(data: &[u8], pos: usize) -> Result<Option<Element>, JobFailure> {
    let Some(&head) = data.get(pos) else {
        return Ok(None);
    };
    let id_width = head.leading_zeros() as usize + 1;
    if id_width > 4 {
        return Err(invalid());
    }
    let size_pos = pos + id_width;
    let Some(&head) = data.get(size_pos) else {
        return Ok(None);
    };
    let width = head.leading_zeros() as usize + 1;
    if width > 8 {
        return Err(invalid());
    }
    let body = size_pos + width;
    let Some(raw) = data.get(size_pos..body) else {
        return Ok(None);
    };
    let size = unsigned(raw)? ^ (1u64 << (7 * width));
    let size = if size == (1u64 << (7 * width)) - 1 {
        None
    } else {
        Some(usize::try_from(size).map_err(|_| invalid())?)
    };
    Ok(Some(Element {
        id: unsigned(&data[pos..size_pos])?,
        size_field: size_pos..body,
        body,
        size,
    }))
}
fn fields(data: &[u8], master: &Element) -> Result<Vec<Element>, JobFailure> {
    let end = master.end()?;
    if end > data.len() {
        return Err(invalid());
    }
    let mut p = master.body;
    let mut list = Vec::new();
    while p < end {
        if list.len() >= 512 {
            return Err(budget("too many Matroska header elements"));
        }
        let child = element_at(data, p)?.ok_or_else(invalid)?;
        p = child.end()?;
        if p > end {
            return Err(invalid());
        }
        list.push(child);
    }
    Ok(list)
}
fn field(rows: &[Element], id: u64) -> Result<Option<&Element>, JobFailure> {
    let mut matches = rows.iter().filter(|v| v.id == id);
    let first = matches.next();
    if matches.next().is_some() {
        return Err(invalid());
    }
    Ok(first)
}
fn value<'a>(data: &'a [u8], rows: &[Element], id: u64) -> Result<Option<&'a [u8]>, JobFailure> {
    field(rows, id)?.map(|e| e.bytes(data)).transpose()
}
fn integer(data: &[u8], rows: &[Element], id: u64) -> Result<Option<u64>, JobFailure> {
    value(data, rows, id)?.map(unsigned).transpose()
}
fn document(data: &[u8], header: &Element, output: bool) -> Result<bool, JobFailure> {
    if header.id != EBML {
        return Err(invalid());
    }
    let rows = fields(data, header)?;
    if output && rows.iter().any(|r| r.id == 0xbf) {
        return Err(invalid());
    }
    let kind = value(data, &rows, 0x4282)?.ok_or_else(invalid)?;
    if kind != b"matroska" && kind != b"matroska\0" {
        return Ok(false);
    }
    let version = integer(data, &rows, 0x4287)?.unwrap_or(1);
    let needed = integer(data, &rows, 0x4285)?.unwrap_or(1);
    if needed > 4 || version < needed || output && version != 4 {
        return Err(invalid());
    }
    Ok(true)
}
pub(super) struct Timing {
    pub(super) scale: u64,
    tracks: Vec<Track>,
}
impl Timing {
    /// A missing EBML signature is an ordinary non-Matroska source. After a
    /// recognized signature, every error is explicit. Read no cluster payload.
    pub(super) fn read(
        source: &mut impl Read,
        requested: &[TrackDescriptor],
        mut checkpoint: impl FnMut() -> Result<(), JobFailure>,
    ) -> Result<Option<Self>, JobFailure> {
        let mut data = Vec::new();
        let mut pos = 0;
        let mut in_segment = false;
        let mut segment_end = None;
        let mut header_seen = false;
        let mut scale = None;
        let mut audio = None;
        let mut grow = |data: &mut Vec<u8>, end: usize| -> Result<bool, JobFailure> {
            if end > LIMIT {
                return Err(budget("Matroska source header exceeds one MiB"));
            }
            while data.len() < end {
                checkpoint()?;
                let old = data.len();
                let next = (old + MAX_STEP_WRITE_BYTES).min(end);
                data.resize(next, 0);
                let got = source
                    .read(&mut data[old..next])
                    .map_err(|_| failure("could not read protected Matroska header"))?;
                data.truncate(old + got);
                if got == 0 {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        if !grow(&mut data, 4)? || data.as_slice() != [0x1a, 0x45, 0xdf, 0xa3] {
            return Ok(None);
        }
        for _ in 0..512 {
            let el = loop {
                if let Some(e) = element_at(&data, pos)? {
                    break e;
                }
                let end = data.len() + 1;
                if !grow(&mut data, end)? {
                    return Err(invalid());
                }
            };
            if el.id == SEGMENT && header_seen && !in_segment {
                in_segment = true;
                segment_end = el.size.map(|_| el.end()).transpose()?;
                pos = el.body;
                continue;
            }
            if in_segment && el.id == CLUSTER {
                return Err(invalid());
            }
            let end = el.end()?;
            if segment_end.is_some_and(|z| end > z) || !grow(&mut data, end)? {
                return Err(invalid());
            }
            match (header_seen, in_segment, el.id) {
                (false, false, EBML) => {
                    if !document(&data, &el, false)? {
                        return Ok(None);
                    }
                    header_seen = true;
                }
                (true, true, INFO) if scale.is_none() => {
                    let rows = fields(&data, &el)?;
                    let n = integer(&data, &rows, 0x2ad7b1)?.unwrap_or(1_000_000);
                    if n == 0 || n > 1_000_000_000 {
                        return Err(invalid());
                    }
                    scale = Some(n);
                }
                (true, true, TRACKS) if audio.is_none() => {
                    audio = Some(tracks::source(&data, &el, requested)?)
                }
                (true, true, 0x114d9b74 | 0x1254c367 | 0x1941a469 | 0x1043a770 | 0xec | 0xbf) => (),
                (true, false, 0xec) => (),
                _ => return Err(invalid()),
            }
            if let (Some(scale), Some(_)) = (scale, &audio) {
                return Ok(audio.take().flatten().map(|tracks| Self { scale, tracks }));
            }
            pos = end;
        }
        Err(budget("too many Matroska prefix elements"))
    }
    pub(super) fn check_caps(&self, ordinal: usize, caps: &gst::CapsRef) -> bool {
        self.tracks.get(ordinal).is_some_and(|t| t.check_caps(caps))
    }
    /// Keep a fragmented generated prefix intact until the first Cluster header
    /// arrives. All changes are proved before any bytes are mutated.
    pub(super) fn relay(&self, data: &mut Vec<u8>) -> Result<bool, JobFailure> {
        let Some(table) = self.generated_table(data)? else {
            return Ok(false);
        };
        tracks::relay(data, &table, &self.tracks)?;
        Ok(true)
    }
    /// A manifest authenticates the exact leased bytes. Validation never
    /// applies the producer's repair to the input or the bytes being hashed.
    pub(super) fn verify(&self, data: &[u8]) -> Result<bool, JobFailure> {
        let Some(table) = self.generated_table(data)? else {
            return Ok(false);
        };
        tracks::verify(data, &table, &self.tracks)?;
        Ok(true)
    }
    fn generated_table(&self, data: &[u8]) -> Result<Option<Element>, JobFailure> {
        let Some(header) = element_at(data, 0)? else {
            return Ok(None);
        };
        if header.end()? > data.len() {
            return Ok(None);
        }
        if !document(data, &header, true)? {
            return Err(invalid());
        }
        let Some(segment) = element_at(data, header.end()?)? else {
            return Ok(None);
        };
        if segment.id != SEGMENT || segment.size.is_some() {
            return Err(invalid());
        }
        let mut p = segment.body;
        let mut info = false;
        let mut tracks = None;
        for _ in 0..512 {
            let Some(el) = element_at(data, p)? else {
                return Ok(None);
            };
            if el.id == CLUSTER {
                if !info {
                    return Err(invalid());
                }
                return tracks.map(Some).ok_or_else(invalid);
            }
            let end = el.end()?;
            if end > LIMIT {
                return Err(budget("generated Matroska prefix exceeds one MiB"));
            }
            if end > data.len() {
                return Ok(None);
            }
            match el.id {
                INFO if !info => {
                    let rows = fields(data, &el)?;
                    if rows.iter().any(|r| r.id == 0xbf)
                        || integer(data, &rows, 0x2ad7b1)?.unwrap_or(1_000_000) != self.scale
                    {
                        return Err(invalid());
                    }
                    info = true;
                }
                TRACKS if tracks.is_none() => tracks = Some(el),
                0x1254c367 | 0xec => (),
                _ => return Err(invalid()),
            }
            p = end;
        }
        Err(budget("too many generated Matroska prefix elements"))
    }
}
