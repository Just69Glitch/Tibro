//! Bounded external text snapshot preparation; libass remains on the owner thread.
use crate::{
    caption_runtime::{CaptionSettings, CaptionViewport},
    subtitle_session::{CaptionCancellation, CaptionFailure},
};
use player_state::SourceIdentity;
use player_subtitles::{SubtitleFrame, SubtitlePacket, SubtitleRenderer};
use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    io::Read,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
pub(crate) mod srt_markup;
const INPUT_LIMIT: usize = 8 * 1024 * 1024;
const SOURCE_LIMIT: usize = 8 * 1024 * 1024;
/// Animated signs in ASS files take thousands of events; the size limit bounds their memory.
const RECORD_LIMIT: usize = 65_536;
const PACKET_LIMIT: usize = 256 * 1024;
const HEADER: &[u8] = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Noto Sans,24,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1.5,0,2,18,18,24,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
fn invalid(message: &'static str) -> CaptionFailure {
    CaptionFailure::InvalidData(message)
}
fn check(cancel: &CaptionCancellation) -> Result<(), CaptionFailure> {
    if cancel.is_cancelled() {
        Err(CaptionFailure::Cancelled)
    } else {
        Ok(())
    }
}
fn io(error: impl std::fmt::Display) -> CaptionFailure {
    CaptionFailure::Source(error.to_string())
}
fn native(error: impl std::fmt::Display) -> CaptionFailure {
    CaptionFailure::Native(error.to_string())
}
enum Data {
    File(Vec<u8>),
    Packets(Vec<SubtitlePacket>),
}
/// Contains no native renderer. The retained Windows lease denies write/delete
/// from acquisition through owner commit. Immutable owned bytes survive lease release.
pub struct PreparedExternal {
    identity: SourceIdentity,
    _lease: Option<File>,
    data: Data,
}
impl PreparedExternal {
    pub fn identity(&self) -> &SourceIdentity {
        &self.identity
    }
    pub fn validate(&self) -> Result<(), CaptionFailure> {
        self.identity.check_fresh().map_err(io)
    }
    pub fn prepare(
        identity: SourceIdentity,
        refresh: bool,
        cancel: &CaptionCancellation,
        source_budget: usize,
    ) -> Result<Self, CaptionFailure> {
        check(cancel)?;
        if source_budget < SOURCE_LIMIT {
            return Err(CaptionFailure::ResourceLimit(
                "aggregate external preparation reservation",
            ));
        }
        let (current, mut lease) = protected_identity(&identity, refresh)?;
        let extension = Path::new(&current.canonical_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if current.byte_len == 0 || current.byte_len > INPUT_LIMIT as u64 {
            return Err(CaptionFailure::ResourceLimit(
                "external input 8MiB/nonempty",
            ));
        }
        let bytes = read_snapshot(&mut lease, current.byte_len as usize, cancel)?;
        check(cancel)?;
        if bytes.len() as u64 != current.byte_len {
            return Err(CaptionFailure::IdentityMismatch);
        }
        let decoded = decode(&bytes, chosen_alphabet());
        let text = decoded.trim_start_matches('\u{feff}');
        if text.contains('\0') {
            return Err(invalid("external NUL"));
        }
        let data = if ["srt", "vtt"].contains(&extension.as_str()) {
            let vtt = extension == "vtt";
            if vtt && !text.starts_with("WEBVTT") {
                return Err(invalid("WebVTT header"));
            }
            let budget = SOURCE_LIMIT.saturating_sub(text.len() + 16 * 1024 + HEADER.len() * 2);
            Data::Packets(parse_cues(text.lines(), vtt, cancel, budget)?)
        } else {
            let text = without_attachments(text);
            validate_file(&text, cancel)?;
            if text.len().saturating_mul(2) + 16 * 1024 > SOURCE_LIMIT {
                return Err(CaptionFailure::ResourceLimit(
                    "external authored source copies",
                ));
            }
            Data::File(text.into_bytes())
        };
        let prepared = Self {
            identity: current,
            _lease: Some(lease),
            data,
        };
        check(cancel)?;
        prepared.validate()?;
        Ok(prepared)
    }
}
/// What the user can choose for old files, in the order of the settings page. Some of them cannot
/// be told apart by their letters.
pub const ALPHABETS: [&str; 12] = [
    "WINDOWS-1252",
    "WINDOWS-1250",
    "WINDOWS-1251",
    "WINDOWS-1253",
    "WINDOWS-1254",
    "WINDOWS-1255",
    "WINDOWS-1256",
    "CP874",
    "CP932",
    "GB18030",
    "CP950",
    "CP949",
];
/// 0 recognizes the alphabet, the others are one more than their place in the list.
static CHOSEN: AtomicUsize = AtomicUsize::new(0);
/// Counts for files that are read from now on.
pub fn choose_alphabet(index: usize) {
    CHOSEN.store(index, Ordering::Relaxed);
}
fn chosen_alphabet() -> Option<&'static str> {
    let index = CHOSEN.load(Ordering::Relaxed).checked_sub(1)?;
    ALPHABETS.get(index).copied()
}
/// The Windows alphabet of an old file. Each language has other favourite letters, and they are
/// more than half of its text.
// ponytail: Polish, Czech, Turkish, Thai and East Asian files need the choice above.
fn windows_alphabet(bytes: &[u8]) -> &'static str {
    let latin = bytes.iter().filter(|b| b.is_ascii_alphabetic()).count();
    if bytes.iter().filter(|b| !b.is_ascii()).count() <= latin {
        return "WINDOWS-1252";
    }
    let favourites: [(&str, &[u8]); 4] = [
        // о е а и н т с р, small and large
        (
            "WINDOWS-1251",
            b"\xee\xe5\xe0\xe8\xed\xf2\xf1\xf0\xce\xc5\xc0\xc8\xcd\xd2\xd1\xd0",
        ),
        // α ο ι ε τ ν η σ
        ("WINDOWS-1253", b"\xe1\xef\xe9\xe5\xf4\xed\xe7\xf3"),
        // י ו ה ל א מ ר ת
        ("WINDOWS-1255", b"\xe9\xe5\xe4\xec\xe0\xee\xf8\xfa"),
        // The last one wins a tie: ا ي ل م و ن ر ت
        ("WINDOWS-1256", b"\xc7\xed\xe1\xe3\xe6\xe4\xd1\xca"),
    ];
    let found = |letters: &[u8]| bytes.iter().filter(|b| letters.contains(b)).count();
    let best = favourites.iter().max_by_key(|(_, letters)| found(letters));
    best.map_or("WINDOWS-1256", |(name, _)| name)
}
/// Most files are UTF-8. Older ones are UTF-16 or use the Windows alphabet of their language.
fn decode<'a>(bytes: &'a [u8], chosen: Option<&str>) -> Cow<'a, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }
    let unit = match bytes.get(..2) {
        Some([0xff, 0xfe]) => Some(u16::from_le_bytes as fn([u8; 2]) -> u16),
        Some([0xfe, 0xff]) => Some(u16::from_be_bytes as fn([u8; 2]) -> u16),
        _ => None,
    };
    if let Some(unit) = unit {
        let units = bytes.as_chunks::<2>().0.iter().map(|pair| unit(*pair));
        return char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
    }
    let (mut good, mut bad) = (0, 0);
    for part in bytes.utf8_chunks() {
        good += part.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!part.invalid().is_empty());
    }
    let lossy = String::from_utf8_lossy(bytes);
    if good > bad {
        return lossy;
    }
    let alphabet = chosen.unwrap_or_else(|| windows_alphabet(bytes));
    gstreamer::glib::convert(bytes, "UTF-8", alphabet)
        .ok()
        .and_then(|(text, _)| String::from_utf8(text.to_vec()).ok())
        .map_or(lossy, Cow::Owned)
}
fn read_snapshot(
    reader: &mut impl Read,
    expected: usize,
    cancel: &CaptionCancellation,
) -> Result<Vec<u8>, CaptionFailure> {
    let mut bytes = Vec::with_capacity(expected);
    let mut chunk = [0u8; 16 * 1024];
    loop {
        check(cancel)?;
        let count = reader.read(&mut chunk).map_err(io)?;
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > INPUT_LIMIT {
            return Err(CaptionFailure::ResourceLimit("external input 8MiB"));
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    check(cancel)?;
    Ok(bytes)
}
/// The kinds of files that can be read.
pub const EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];
fn protected_identity(
    identity: &SourceIdentity,
    refresh: bool,
) -> Result<(SourceIdentity, File), CaptionFailure> {
    let path = Path::new(&identity.canonical_path);
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !EXTENSIONS.contains(&extension.as_str()) {
        return Err(CaptionFailure::Unsupported(
            "external format: only ASS, SSA, SRT and VTT",
        ));
    }
    #[cfg(windows)]
    let lease = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(path)
            .map_err(io)?
    };
    #[cfg(not(windows))]
    let lease = OpenOptions::new().read(true).open(path).map_err(io)?;
    let current = SourceIdentity::capture(path).map_err(io)?;
    if !refresh && current != *identity {
        return Err(CaptionFailure::IdentityMismatch);
    }
    Ok((current, lease))
}
/// A protected freshness check for an inactive layer: no input bytes or renderer.
pub struct ExternalMetadata {
    identity: SourceIdentity,
    _lease: File,
}
impl ExternalMetadata {
    pub fn prepare(
        identity: SourceIdentity,
        refresh: bool,
        cancel: &CaptionCancellation,
    ) -> Result<Self, CaptionFailure> {
        check(cancel)?;
        let (identity, lease) = protected_identity(&identity, refresh)?;
        check(cancel)?;
        Ok(Self {
            identity,
            _lease: lease,
        })
    }
    pub fn commit(self) -> Result<SourceIdentity, CaptionFailure> {
        self.identity.check_fresh().map_err(io)?;
        Ok(self.identity)
    }
}
pub struct ExternalRuntime {
    prepared: PreparedExternal,
    renderer: SubtitleRenderer,
    dirty: bool,
    last: Option<(CaptionSettings, CaptionViewport)>,
    next_boundary: Option<i64>,
    last_q: i64,
    output_limit: (usize, usize),
}
impl ExternalRuntime {
    pub(crate) fn plain_text(&self) -> bool {
        matches!(self.prepared.data, Data::Packets(_))
    }

    pub fn new(mut prepared: PreparedExternal) -> Result<Self, CaptionFailure> {
        prepared.validate()?;
        prepared._lease.take(); // immutable owned snapshot after protected owner commit
        let renderer = match &prepared.data {
            Data::File(bytes) => SubtitleRenderer::load_ass(bytes, &[]),
            Data::Packets(_) => SubtitleRenderer::from_codec_private(HEADER, &[]),
        }
        .map_err(native)?;
        Ok(Self {
            prepared,
            renderer,
            dirty: true,
            last: None,
            next_boundary: None,
            last_q: i64::MIN,
            output_limit: (16 * 1024 * 1024, 256),
        })
    }
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }
    pub fn set_output_limit(&mut self, bytes: usize, images: usize) {
        self.output_limit = (bytes, images);
    }
    pub fn render(
        &mut self,
        media_ms: i64,
        settings: &CaptionSettings,
        viewport: CaptionViewport,
        force: bool,
    ) -> Result<Option<SubtitleFrame>, CaptionFailure> {
        let q = media_ms
            .checked_add(settings.offset_ms)
            .ok_or_else(|| invalid("external query overflow"))?;
        let changed = self
            .last
            .as_ref()
            .is_none_or(|(s, v)| s != settings || *v != viewport);
        if self
            .last
            .as_ref()
            .is_none_or(|(s, _)| s.font_policy != settings.font_policy)
        {
            self.renderer
                .set_font_policy(settings.font_policy.clone())
                .map_err(native)?;
        }
        if let Data::Packets(packets) = &self.prepared.data {
            if self.dirty
                || changed
                || q < self.last_q
                || self.next_boundary.is_some_and(|b| q >= b)
                || self.last_q == i64::MIN
            {
                self.renderer.reset_for_seek(q).map_err(native)?;
                self.next_boundary = None;
                for packet in packets {
                    let end = packet.pts_ms + packet.duration_ms;
                    for boundary in [packet.pts_ms, end] {
                        if boundary > q {
                            self.next_boundary =
                                Some(self.next_boundary.map_or(boundary, |b| b.min(boundary)));
                        }
                    }
                    if packet.pts_ms <= q && end > q {
                        self.renderer.push_packet(packet.clone()).map_err(native)?;
                    }
                }
            }
        } else if self.dirty {
            self.renderer.reset_for_seek(q).map_err(native)?;
        }
        let mut frame = self
            .renderer
            .render_bounded(
                media_ms,
                settings.offset_ms,
                &settings.style,
                (viewport.width, viewport.height),
                self.output_limit.0,
                self.output_limit.1,
            )
            .map_err(native)?;
        frame.changed |= self.dirty || changed || force;
        self.last = Some((settings.clone(), viewport));
        self.last_q = q;
        self.dirty = false;
        Ok(frame.changed.then_some(frame))
    }
}
fn timestamp(text: &str) -> Result<i64, CaptionFailure> {
    if text.len() > 32 {
        return Err(CaptionFailure::ResourceLimit("external timestamp bytes"));
    }
    let (clock, fraction) = text
        .split_once('.')
        .ok_or_else(|| invalid("subtitle timestamp fraction"))?;
    let fields = clock.split(':').collect::<Vec<_>>();
    if fields.len() != 3
        || fields[0].is_empty()
        || fields[1].len() != 2
        || fields[2].len() != 2
        || fraction.len() != 2
        || !fields
            .iter()
            .chain(std::iter::once(&fraction))
            .all(|s| s.bytes().all(|c| c.is_ascii_digit()))
    {
        return Err(invalid("subtitle timestamp syntax"));
    }
    let h = fields[0]
        .parse::<i64>()
        .map_err(|_| invalid("subtitle hours overflow"))?;
    let m = fields[1]
        .parse::<i64>()
        .map_err(|_| invalid("subtitle minutes"))?;
    let s = fields[2]
        .parse::<i64>()
        .map_err(|_| invalid("subtitle seconds"))?;
    let f = fraction
        .parse::<i64>()
        .map_err(|_| invalid("subtitle fraction"))?;
    if m > 59 || s > 59 {
        return Err(invalid("subtitle timestamp range"));
    }
    h.checked_mul(3_600_000)
        .and_then(|n| n.checked_add(m * 60_000 + s * 1000 + f * 10))
        .ok_or_else(|| invalid("subtitle timestamp overflow"))
}
/// The times of a cue. Hours may be missing, and both signs before the fraction are in use.
fn cue_times(line: &str) -> Option<(i64, i64)> {
    fn at(text: &str) -> Option<i64> {
        let number = |digits: &str| {
            let plain = digits.len() <= 9 && digits.bytes().all(|b| b.is_ascii_digit());
            plain.then(|| digits.parse::<i64>().ok()).flatten()
        };
        let (clock, fraction) = text.split_once([',', '.']).unwrap_or((text, "0"));
        let mut fields = clock.rsplitn(3, ':');
        let (s, m) = (number(fields.next()?)?, number(fields.next()?)?);
        let h = fields.next().map_or(Some(0), number)?;
        let fraction = number(&format!("{fraction:0<3}")).filter(|_| fraction.len() <= 3)?;
        (m < 60 && s < 60).then_some(((h * 60 + m) * 60 + s) * 1000 + fraction)
    }
    let (start, end) = line.split_once("-->")?;
    // Places on the screen can follow the end.
    Some((at(start.trim())?, at(end.split_whitespace().next()?)?))
}
/// Reads what can be read, like other players. A cue that makes no sense is left out.
fn parse_cues<'a>(
    lines: impl Iterator<Item = &'a str>,
    vtt: bool,
    cancel: &CaptionCancellation,
    output_budget: usize,
) -> Result<Vec<SubtitlePacket>, CaptionFailure> {
    let blank = |line: &&str| line.trim().is_empty();
    let mut packets = Vec::new();
    let mut bytes = 0usize;
    let (mut cue, mut text, mut size) = (None, Vec::new(), 0usize);
    // The end of the file ends the last cue.
    for line in lines.map(Some).chain([None]) {
        check(cancel)?;
        // The text of an SRT cue can hold blank lines, so only the next times end it.
        if let Some(line) = line
            && !(line.contains("-->")
                && line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
            && !(vtt && blank(&line))
        {
            if cue.is_some() {
                size += line.len() + 1;
                if size > 2 * PACKET_LIMIT {
                    return Err(CaptionFailure::ResourceLimit("external raw cue 256KiB"));
                }
                text.push(line);
            }
            continue;
        }
        if let Some((pts, end)) = cue.take() {
            let digits =
                |line: &&str| !blank(line) && line.trim().bytes().all(|b| b.is_ascii_digit());
            if !vtt && line.is_some() {
                text.pop_if(|line| digits(&&**line)); // the number of the next cue
            }
            while text.pop_if(|line| blank(&&**line)).is_some() {}
            let raw_len = text
                .iter()
                .map(|l| l.len() + 1)
                .sum::<usize>()
                .saturating_sub(1);
            if end > pts && text.iter().any(|line| !blank(line)) {
                if packets.len() >= RECORD_LIMIT {
                    return Err(CaptionFailure::ResourceLimit("external records 65536"));
                }
                let mut output = format!("{},0,Default,,0,0,0,,", packets.len());
                srt_markup::reserve_raw(bytes, raw_len, output.len(), output_budget)?;
                let raw = text.join("\n");
                let mut packet = SubtitlePacket {
                    data: Vec::new(),
                    pts_ms: pts,
                    duration_ms: end - pts,
                };
                let read = if vtt {
                    packet.data = raw.into_bytes();
                    let format = crate::timed_text::RawTextFormat::WebVtt;
                    let n = packets.len() as u64;
                    crate::timed_text::encode_packet(&packet, n, format, cancel)
                        .or_else(|_| crate::timed_text::encode_plain(&packet, n, format, cancel))
                } else {
                    srt_markup::append_cue(&raw, &mut output, cancel, bytes, output_budget).map(
                        |()| {
                            packet.data = output.into_bytes();
                            packet
                        },
                    )
                };
                check(cancel)?;
                match read {
                    Ok(packet) => {
                        bytes += packet.data.len();
                        packets.push(packet);
                    }
                    Err(CaptionFailure::InvalidData(_)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        text.clear();
        size = 0;
        cue = line.and_then(cue_times);
    }
    if packets.is_empty() {
        return Err(invalid("no cues"));
    }
    Ok(packets)
}
/// Fonts and pictures inside the file are left out: only fonts of films are checked before use.
fn without_attachments(text: &str) -> String {
    let mut kept = true;
    text.split_inclusive('\n')
        .filter(|line| {
            let line = line.trim();
            if line.starts_with('[') && line.ends_with(']') {
                kept = !["[Fonts]", "[Graphics]"]
                    .iter()
                    .any(|name| line.eq_ignore_ascii_case(name));
            }
            kept
        })
        .collect()
}
/// Something to show and no more than fits. The renderer itself passes over odd lines.
fn validate_file(text: &str, cancel: &CaptionCancellation) -> Result<(), CaptionFailure> {
    let header = |line: &str| line.trim().eq_ignore_ascii_case("[Script Info]");
    if !text.lines().any(header) {
        return Err(invalid("ASS/SSA script header"));
    }
    let mut events = false;
    let mut format = Vec::new();
    let (mut count, mut shown) = (0, 0);
    let mut styles = 0;
    let mut records = 0;
    for line in text.lines() {
        check(cancel)?;
        records += 1;
        if records > 4 * RECORD_LIMIT || line.len() > PACKET_LIMIT {
            return Err(CaptionFailure::ResourceLimit(
                "external authored records/line",
            ));
        }
        let line = line.trim();
        if line.starts_with('[') {
            events = line.eq_ignore_ascii_case("[Events]");
        }
        if line.starts_with("Style:") {
            styles += 1;
            if styles > 256 {
                return Err(CaptionFailure::ResourceLimit("external styles 256"));
            }
        }
        if !events {
            continue;
        }
        if let Some(fields) = line.strip_prefix("Format:") {
            format = fields.split(',').take(33).map(str::trim).collect();
            if format.len() > 32 {
                return Err(invalid("ASS event fields"));
            }
        }
        if let Some(dialogue) = line.strip_prefix("Dialogue:") {
            count += 1;
            if count > RECORD_LIMIT {
                return Err(CaptionFailure::ResourceLimit("external records 65536"));
            }
            let fields = dialogue
                .trim_start()
                .splitn(format.len(), ',')
                .collect::<Vec<_>>();
            let get = |name: &str| {
                let at = format.iter().position(|f| *f == name)?;
                fields.get(at).copied()
            };
            let time = |name| get(name).and_then(|text| timestamp(text.trim()).ok());
            let lasts = time("Start").zip(time("End")).is_some_and(|(a, b)| a < b);
            shown += usize::from(lasts && get("Text").is_some_and(|text| !text.is_empty()));
        }
    }
    if shown == 0 {
        return Err(invalid("ASS/SSA no dialogue"));
    }
    Ok(())
}
