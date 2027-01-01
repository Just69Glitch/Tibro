//! Bounded conversion of embedded raw timed text into the existing ASS packet path.
use crate::external_subtitles::srt_markup::{append_cue, leading_mark};
use crate::subtitle_session::tx3g_samples::Span;
use crate::subtitle_session::{CaptionCancellation, CaptionFailure};
use player_subtitles::SubtitlePacket;
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawTextFormat {
    Utf8,
    PangoMarkup,
    WebVtt,
    WebVttLegacy,
}

pub(crate) const MAX_TEXT_PACKET_BYTES: usize = 256 * 1024;
pub(crate) const MAX_MARKUP_DEPTH: usize = 32;
// Intentionally matches the existing external plain-text renderer's fixed header.
// This is not an authored ASS style policy or a header fallback for ASS input.
pub(crate) const DEFAULT_ASS_HEADER: &[u8] = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Noto Sans,24,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1.5,0,2,18,18,24,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

pub(crate) fn encode_packet(
    raw: &SubtitlePacket,
    ordinal: u64,
    format: RawTextFormat,
    cancel: &CaptionCancellation,
) -> Result<SubtitlePacket, CaptionFailure> {
    encode_with_checkpoint(raw, ordinal, format, cancel, |_, _| {})
}

/// What can be read of a cue whose markup or characters are broken.
pub(crate) fn encode_plain(
    raw: &SubtitlePacket,
    ordinal: u64,
    format: RawTextFormat,
    cancel: &CaptionCancellation,
) -> Result<SubtitlePacket, CaptionFailure> {
    if raw.data.len() > MAX_TEXT_PACKET_BYTES {
        return Err(resource("embedded text packet 256KiB"));
    }
    let mut text = String::from_utf8_lossy(&raw.data).into_owned();
    if format == RawTextFormat::WebVttLegacy {
        text = text.splitn(3, '\n').nth(2).unwrap_or_default().to_owned();
    }
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'));
    let mut packet = SubtitlePacket {
        data: Vec::new(),
        pts_ms: raw.pts_ms,
        duration_ms: raw.duration_ms,
    };
    if format == RawTextFormat::PangoMarkup {
        let mut output = format!("{ordinal},0,Default,,0,0,0,,");
        append_cue(&text, &mut output, cancel, 0, 4 * MAX_TEXT_PACKET_BYTES)?;
        packet.data = output.into_bytes();
        return Ok(packet);
    }
    if format != RawTextFormat::Utf8 {
        text = without_tags(&text);
    }
    if text.trim().is_empty() {
        return Err(invalid("empty embedded text cue"));
    }
    packet.data = text.into_bytes();
    encode_packet(&packet, ordinal, RawTextFormat::Utf8, cancel)
}

/// Only what looks like a tag goes: "a < b" and "<3" stay.
fn without_tags(mut rest: &str) -> String {
    let mut words = String::new();
    while let Some(at) = rest.find(['<', '&']) {
        words.push_str(&rest[..at]);
        rest = &rest[at..];
        let named = rest[1..].starts_with(|c: char| c == '/' || c.is_ascii_alphabetic());
        let tag = rest[1..].find(['<', '>']).map(|end| end + 1);
        let tag = tag.filter(|end| named && rest[*end..].starts_with('>'));
        let entity = [("&amp;", '&'), ("&lt;", '<'), ("&gt;", '>')]
            .into_iter()
            .find(|(name, _)| rest.starts_with(name));
        rest = if let Some(end) = tag {
            &rest[end + 1..]
        } else if let Some((name, character)) = entity {
            words.push(character);
            &rest[name.len()..]
        } else {
            words.push_str(&rest[..1]);
            &rest[1..]
        };
    }
    words + rest
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    Count,
    Emit,
    BeforePublish,
}

fn encode_with_checkpoint(
    raw: &SubtitlePacket,
    ordinal: u64,
    format: RawTextFormat,
    cancel: &CaptionCancellation,
    checkpoint: impl FnMut(Pass, usize),
) -> Result<SubtitlePacket, CaptionFailure> {
    encode(raw, ordinal, TextSource::Raw(format), cancel, checkpoint)
}

pub(crate) fn encode_tx3g(
    raw: &SubtitlePacket,
    ordinal: u64,
    spans: &[Span<'_>],
    cancel: &CaptionCancellation,
) -> Result<SubtitlePacket, CaptionFailure> {
    if spans.is_empty() {
        return encode_packet(raw, ordinal, RawTextFormat::Utf8, cancel);
    }
    encode(raw, ordinal, TextSource::Styled(spans), cancel, |_, _| {})
}

#[derive(Clone, Copy)]
enum TextSource<'a> {
    Raw(RawTextFormat),
    Styled(&'a [Span<'a>]),
}

fn encode(
    raw: &SubtitlePacket,
    ordinal: u64,
    source: TextSource<'_>,
    cancel: &CaptionCancellation,
    mut checkpoint: impl FnMut(Pass, usize),
) -> Result<SubtitlePacket, CaptionFailure> {
    check(cancel, Pass::Count, 0, &mut checkpoint)?;
    if raw.data.is_empty() {
        return Err(invalid("empty embedded text packet"));
    }
    if raw.data.len() > MAX_TEXT_PACKET_BYTES {
        return Err(resource("embedded text packet 256KiB"));
    }
    if raw.pts_ms < 0 || raw.duration_ms <= 0 || raw.pts_ms.checked_add(raw.duration_ms).is_none() {
        return Err(invalid("embedded text packet timing"));
    }
    if ordinal > i32::MAX as u64 {
        return Err(resource("embedded text ReadOrder"));
    }
    let prefix = format!("{ordinal},0,Default,,0,0,0,,");
    let mut length = prefix.len();
    walk(
        &raw.data,
        source,
        cancel,
        Pass::Count,
        &mut checkpoint,
        |bytes| {
            length = length
                .checked_add(bytes.len())
                .filter(|length| *length <= MAX_TEXT_PACKET_BYTES)
                .ok_or_else(|| resource("converted embedded packet 256KiB"))?;
            Ok(())
        },
    )?;
    // No output allocation until the complete bounded conversion is valid.
    let mut data = Vec::with_capacity(length);
    data.extend_from_slice(prefix.as_bytes());
    walk(
        &raw.data,
        source,
        cancel,
        Pass::Emit,
        &mut checkpoint,
        |bytes| {
            if data.len().saturating_add(bytes.len()) > MAX_TEXT_PACKET_BYTES {
                return Err(resource("converted embedded packet 256KiB"));
            }
            data.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    check(cancel, Pass::BeforePublish, raw.data.len(), &mut checkpoint)?;
    debug_assert_eq!(data.len(), length);
    Ok(SubtitlePacket {
        data,
        pts_ms: raw.pts_ms,
        duration_ms: raw.duration_ms,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Emphasis {
    Italic,
    Bold,
    Underline,
}
impl Emphasis {
    fn index(self) -> usize {
        match self {
            Self::Italic => 0,
            Self::Bold => 1,
            Self::Underline => 2,
        }
    }
    fn command(self, enabled: bool) -> &'static [u8] {
        match (self, enabled) {
            (Self::Italic, true) => b"{\\i1}",
            (Self::Italic, false) => b"{\\i0}",
            (Self::Bold, true) => b"{\\b1}",
            (Self::Bold, false) => b"{\\b0}",
            (Self::Underline, true) => b"{\\u1}",
            (Self::Underline, false) => b"{\\u0}",
        }
    }
}
#[derive(Clone, Copy)]
enum Scope {
    Emphasis(Emphasis, bool),
    Color(Option<[u8; 3]>),
}
#[derive(Clone, Copy)]
enum Tag {
    Open(Emphasis),
    Close(Emphasis),
    Color([u8; 3]),
    EndColor,
}

fn walk(
    raw: &[u8],
    source: TextSource<'_>,
    cancel: &CaptionCancellation,
    pass: Pass,
    checkpoint: &mut impl FnMut(Pass, usize),
    emit: impl FnMut(&[u8]) -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    match source {
        TextSource::Raw(format @ (RawTextFormat::Utf8 | RawTextFormat::PangoMarkup)) => {
            walk_raw(raw, format, cancel, pass, checkpoint, emit)
        }
        TextSource::Raw(format) => walk_webvtt(raw, format, cancel, pass, checkpoint, emit),
        TextSource::Styled(spans) => walk_tx3g(raw, spans, cancel, pass, checkpoint, emit),
    }
}

fn walk_raw(
    raw: &[u8],
    format: RawTextFormat,
    cancel: &CaptionCancellation,
    pass: Pass,
    checkpoint: &mut impl FnMut(Pass, usize),
    mut emit: impl FnMut(&[u8]) -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    let mut cursor = 0;
    let mut checked_at = 0;
    let mut previous_cr = false;
    let mut has_text = false;
    let mut enabled = [false; 3];
    let mut color = None;
    let mut stack = [Scope::Emphasis(Emphasis::Italic, false); MAX_MARKUP_DEPTH];
    let mut depth = 0;
    check(cancel, pass, 0, checkpoint)?;
    if format == RawTextFormat::PangoMarkup
        && let Ok(text) = std::str::from_utf8(raw)
        && let Some((place, bytes)) = leading_mark(text)
    {
        emit(place.unwrap_or_default().as_bytes())?;
        cursor = bytes;
    }
    while cursor < raw.len() {
        if cursor - checked_at >= 64 {
            check(cancel, pass, cursor, checkpoint)?;
            checked_at = cursor;
        }
        if format == RawTextFormat::PangoMarkup && raw[cursor] == b'<' {
            check(cancel, pass, cursor, checkpoint)?;
            checked_at = cursor;
            let (tag, next) = parse_tag(raw, cursor, cancel, pass, checkpoint)?;
            match tag {
                Tag::Open(emphasis) => {
                    if depth == MAX_MARKUP_DEPTH {
                        return Err(resource("embedded markup depth 32"));
                    }
                    stack[depth] = Scope::Emphasis(emphasis, enabled[emphasis.index()]);
                    depth += 1;
                    enabled[emphasis.index()] = true;
                    emit(emphasis.command(true))?;
                }
                Tag::Close(emphasis) => {
                    let Some(Scope::Emphasis(opened, previous)) =
                        depth.checked_sub(1).map(|index| stack[index])
                    else {
                        return Err(invalid("misnested embedded markup"));
                    };
                    if opened != emphasis {
                        return Err(invalid("misnested embedded markup"));
                    }
                    depth -= 1;
                    enabled[emphasis.index()] = previous;
                    emit(emphasis.command(previous))?;
                }
                Tag::Color(rgb) => {
                    if depth == MAX_MARKUP_DEPTH {
                        return Err(resource("embedded markup depth 32"));
                    }
                    stack[depth] = Scope::Color(color);
                    depth += 1;
                    color = Some(rgb);
                    emit_color(color, &mut emit)?;
                }
                Tag::EndColor => {
                    let Some(Scope::Color(previous)) =
                        depth.checked_sub(1).map(|index| stack[index])
                    else {
                        return Err(invalid("misnested embedded markup"));
                    };
                    depth -= 1;
                    color = previous;
                    emit_color(color, &mut emit)?;
                }
            }
            cursor = next;
            continue;
        }
        let (character, next) = if format == RawTextFormat::PangoMarkup && raw[cursor] == b'&' {
            check(cancel, pass, cursor, checkpoint)?;
            checked_at = cursor;
            parse_entity(raw, cursor)?
        } else {
            decode_character(raw, cursor)?
        };
        if format == RawTextFormat::PangoMarkup && !xml_character(character) {
            return Err(invalid("invalid embedded XML character"));
        }
        emit_literal(character, &mut previous_cr, &mut emit)?;
        has_text = true;
        cursor = next;
    }
    check(cancel, pass, cursor, checkpoint)?;
    if depth != 0 {
        return Err(invalid("unclosed embedded markup"));
    }
    if !has_text {
        return Err(invalid("empty embedded text cue"));
    }
    Ok(())
}

fn walk_webvtt(
    raw: &[u8],
    format: RawTextFormat,
    cancel: &CaptionCancellation,
    pass: Pass,
    checkpoint: &mut impl FnMut(Pass, usize),
    mut emit: impl FnMut(&[u8]) -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    let text = if format == RawTextFormat::WebVttLegacy {
        // Legacy WebM packets contain identifier and settings lines even when
        // those fields are empty. They are never shown as cue text.
        raw.splitn(3, |byte| *byte == b'\n')
            .nth(2)
            .ok_or_else(|| invalid("WebM WebVTT cue framing"))?
    } else {
        raw
    };
    std::str::from_utf8(raw).map_err(|_| invalid("WebVTT UTF-8"))?;
    let mut position = 0;
    let mut checked_at = 0;
    let mut previous_cr = false;
    let mut visible = false;
    while position < text.len() {
        if position - checked_at >= 64 {
            check(cancel, pass, position, checkpoint)?;
            checked_at = position;
        }
        if text[position] == b'<' {
            let tag_start = position + 1;
            let mut end = tag_start;
            while end < text.len() && !matches!(text[end], b'<' | b'>') {
                if end - checked_at >= 64 {
                    check(cancel, pass, end, checkpoint)?;
                    checked_at = end;
                }
                end += 1;
            }
            if text.get(end) != Some(&b'>') {
                return Err(invalid("malformed WebVTT cue tag"));
            }
            let name = text[tag_start..end]
                .split(|byte| *byte == b'.' || byte.is_ascii_whitespace())
                .next()
                .unwrap_or_default();
            if let Some((emphasis, enabled)) = match name {
                b"b" => Some((Emphasis::Bold, true)),
                b"/b" => Some((Emphasis::Bold, false)),
                b"i" => Some((Emphasis::Italic, true)),
                b"/i" => Some((Emphasis::Italic, false)),
                b"u" => Some((Emphasis::Underline, true)),
                b"/u" => Some((Emphasis::Underline, false)),
                _ => None,
            } {
                emit(emphasis.command(enabled))?;
            }
            position = end + 1;
            continue;
        }
        let rest = &text[position..];
        if rest.starts_with(b"&nbsp;") {
            emit(b"\\h")?;
            position += 6;
            previous_cr = false;
            visible = true;
            continue;
        }
        let entity = [
            (b"&amp;".as_slice(), '&'),
            (b"&lt;".as_slice(), '<'),
            (b"&gt;".as_slice(), '>'),
            (b"&lrm;".as_slice(), '\u{200e}'),
            (b"&rlm;".as_slice(), '\u{200f}'),
        ]
        .into_iter()
        .find(|(name, _)| rest.starts_with(name));
        let (character, next) = match entity {
            Some((name, character)) => (character, position + name.len()),
            None => decode_character(text, position)?,
        };
        emit_literal(character, &mut previous_cr, &mut emit)?;
        visible = true;
        position = next;
    }
    check(cancel, pass, position, checkpoint)?;
    if !visible {
        return Err(invalid("empty WebVTT text cue"));
    }
    Ok(())
}

fn walk_tx3g(
    raw: &[u8],
    spans: &[Span<'_>],
    cancel: &CaptionCancellation,
    pass: Pass,
    checkpoint: &mut impl FnMut(Pass, usize),
    mut emit: impl FnMut(&[u8]) -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    let mut position = 0;
    let mut checked_at = 0;
    let mut previous_cr = false;
    let mut spans = spans.iter().peekable();
    let mut end = None;
    while position < raw.len() {
        if position - checked_at >= 64 {
            check(cancel, pass, position, checkpoint)?;
            checked_at = position;
        }
        if end == Some(position) {
            emit(b"{\\r}")?;
            end = None;
        }
        if spans.peek().is_some_and(|span| span.start == position) {
            let span = spans
                .next()
                .ok_or_else(|| invalid("missing tx3g style span"))?;
            let mut overrides = String::from("{");
            for (tag, value) in ['b', 'i', 'u'].into_iter().zip(span.emphasis) {
                if let Some(value) = value {
                    write!(overrides, "\\{tag}{}", u8::from(value)).unwrap();
                }
            }
            if let Some(size) = span.size {
                write!(overrides, "\\fs{size}").unwrap();
            }
            if let Some([red, green, blue]) = span.rgb {
                write!(overrides, "\\1c&H{blue:02X}{green:02X}{red:02X}&").unwrap();
            }
            if let Some(alpha) = span.alpha {
                write!(overrides, "\\1a&H{alpha:02X}&").unwrap();
            }
            if let Some(family) = span.family {
                write!(overrides, "\\fn{family}").unwrap();
            }
            overrides.push('}');
            emit(overrides.as_bytes())?;
            end = Some(span.end);
        }
        let (character, next) = decode_character(raw, position)?;
        emit_literal(character, &mut previous_cr, &mut emit)?;
        position = next;
    }
    // A span ending with the cue needs no reset: each ASS event begins from
    // its own effective style. No overrides escape the packet.
    check(cancel, pass, position, checkpoint)
}

fn parse_tag(
    raw: &[u8],
    start: usize,
    cancel: &CaptionCancellation,
    pass: Pass,
    checkpoint: &mut impl FnMut(Pass, usize),
) -> Result<(Tag, usize), CaptionFailure> {
    // Only the newly supported font profile has a 64-byte tag bound.
    // Existing unknown-tag refusal and literal UTF8 behavior stay unchanged.
    let font = raw[start..].starts_with(b"<font")
        && raw.get(start + 5).is_some_and(|byte| ascii_spacing(*byte));
    let mut cursor = start + 1;
    let mut checked_at = start;
    let mut quote = None;
    while cursor < raw.len() {
        if cursor - checked_at >= 64 {
            check(cancel, pass, cursor, checkpoint)?;
            checked_at = cursor;
        }
        if font && cursor - start >= 64 {
            return Err(resource("embedded font tag 64 bytes"));
        }
        let (character, next) = decode_character(raw, cursor)?;
        if !xml_character(character) || character == '<' {
            return Err(invalid("malformed embedded markup"));
        }
        if font && matches!(character, '\'' | '"') {
            if quote == Some(character) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(character);
            }
        }
        if character == '>' && quote.is_none() {
            let tag = match &raw[start..next] {
                b"<i>" => Tag::Open(Emphasis::Italic),
                b"</i>" => Tag::Close(Emphasis::Italic),
                b"<b>" => Tag::Open(Emphasis::Bold),
                b"</b>" => Tag::Close(Emphasis::Bold),
                b"<u>" => Tag::Open(Emphasis::Underline),
                b"</u>" => Tag::Close(Emphasis::Underline),
                b"</font>" => Tag::EndColor,
                bytes if font => Tag::Color(parse_font_color(bytes)?),
                _ => {
                    return Err(CaptionFailure::Unsupported(
                        "embedded text markup or attributes",
                    ));
                }
            };
            return Ok((tag, next));
        }
        cursor = next;
    }
    Err(invalid("unterminated embedded markup"))
}

fn ascii_spacing(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

fn parse_font_color(tag: &[u8]) -> Result<[u8; 3], CaptionFailure> {
    let unsupported = || CaptionFailure::Unsupported("embedded text markup or attributes");
    let mut rest = &tag[5..tag.len() - 1];
    rest = trim_spacing_start(rest);
    // The scanner recognizes only a font followed by space/tab; subsequent
    // separators are equally narrow, with no XML attribute entity decoding.
    rest = rest.strip_prefix(b"color").ok_or_else(unsupported)?;
    rest = trim_spacing_start(rest);
    rest = rest.strip_prefix(b"=").ok_or_else(unsupported)?;
    rest = trim_spacing_start(rest);
    let quote = *rest.first().ok_or_else(unsupported)?;
    if !matches!(quote, b'\'' | b'"') {
        return Err(unsupported());
    }
    rest = &rest[1..];
    let end = rest
        .iter()
        .position(|byte| *byte == quote)
        .ok_or_else(|| invalid("malformed embedded font quote"))?;
    let value = &rest[..end];
    if !trim_spacing_start(&rest[end + 1..]).is_empty() {
        return Err(unsupported());
    }
    if !value.starts_with(b"#") && value.first().is_some_and(u8::is_ascii_digit) {
        return Err(unsupported());
    }
    color(value).ok_or_else(unsupported)
}

/// `#RRGGBB`, also without the sign, or one of the sixteen names of HTML.
pub(crate) fn color(value: &[u8]) -> Option<[u8; 3]> {
    let digits = value.strip_prefix(b"#").unwrap_or(value);
    if digits.len() == 6 && digits.iter().all(u8::is_ascii_hexdigit) {
        let digit = |at: usize| char::from(digits[at]).to_digit(16).unwrap_or(0) as u8;
        return Some([0, 2, 4].map(|at| digit(at) * 16 + digit(at + 1)));
    }
    for (name, rgb) in [
        (b"black".as_slice(), [0x00, 0x00, 0x00]),
        (b"silver", [0xC0, 0xC0, 0xC0]),
        (b"gray", [0x80, 0x80, 0x80]),
        (b"white", [0xFF, 0xFF, 0xFF]),
        (b"maroon", [0x80, 0x00, 0x00]),
        (b"red", [0xFF, 0x00, 0x00]),
        (b"purple", [0x80, 0x00, 0x80]),
        (b"fuchsia", [0xFF, 0x00, 0xFF]),
        (b"green", [0x00, 0x80, 0x00]),
        (b"lime", [0x00, 0xFF, 0x00]),
        (b"olive", [0x80, 0x80, 0x00]),
        (b"yellow", [0xFF, 0xFF, 0x00]),
        (b"navy", [0x00, 0x00, 0x80]),
        (b"blue", [0x00, 0x00, 0xFF]),
        (b"teal", [0x00, 0x80, 0x80]),
        (b"aqua", [0x00, 0xFF, 0xFF]),
    ] {
        if value.eq_ignore_ascii_case(name) {
            return Some(rgb);
        }
    }
    None
}

fn trim_spacing_start(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(|byte| ascii_spacing(*byte)) {
        bytes = &bytes[1..];
    }
    bytes
}

fn emit_color(
    color: Option<[u8; 3]>,
    emit: &mut impl FnMut(&[u8]) -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    let Some(rgb) = color else {
        // Reset primary color to the effective style, preserving emphasis and
        // all other user style defaults instead of hardcoding white or \r.
        return emit(b"{\\c}");
    };
    let mut command = *b"{\\c&H000000&}";
    let hex = b"0123456789ABCDEF";
    for (index, channel) in rgb.into_iter().rev().enumerate() {
        command[5 + index * 2] = hex[usize::from(channel >> 4)];
        command[6 + index * 2] = hex[usize::from(channel & 0x0F)];
    }
    emit(&command)
}

fn parse_entity(raw: &[u8], start: usize) -> Result<(char, usize), CaptionFailure> {
    let mut end = start + 1;
    loop {
        if end - start >= 32 {
            return Err(resource("embedded entity reference 32 bytes"));
        }
        let byte = *raw
            .get(end)
            .ok_or_else(|| invalid("unterminated embedded entity"))?;
        if byte == b';' {
            break;
        }
        end += 1;
    }
    let name = &raw[start + 1..end];
    let value = match name {
        b"amp" => '&',
        b"lt" => '<',
        b"gt" => '>',
        b"quot" => '"',
        b"apos" => '\'',
        _ => {
            let numeric = name
                .strip_prefix(b"#")
                .ok_or_else(|| invalid("unknown embedded entity"))?;
            let (digits, radix) = numeric
                .strip_prefix(b"x")
                .map_or((numeric, 10), |digits| (digits, 16));
            if digits.is_empty() {
                return Err(invalid("empty embedded numeric entity"));
            }
            let mut scalar = 0_u32;
            for digit in digits {
                let value = char::from(*digit)
                    .to_digit(radix)
                    .ok_or_else(|| invalid("invalid embedded numeric entity"))?;
                scalar = scalar
                    .checked_mul(radix)
                    .and_then(|scalar| scalar.checked_add(value))
                    .ok_or_else(|| invalid("overflowing embedded numeric entity"))?;
            }
            char::from_u32(scalar)
                .filter(|value| xml_character(*value))
                .ok_or_else(|| invalid("invalid embedded numeric scalar"))?
        }
    };
    Ok((value, end + 1))
}

fn decode_character(raw: &[u8], start: usize) -> Result<(char, usize), CaptionFailure> {
    let first = raw[start];
    if first < 0x80 {
        return Ok((char::from(first), start + 1));
    }
    let width = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return Err(invalid("invalid embedded UTF8")),
    };
    let end = start + width;
    let bytes = raw
        .get(start..end)
        .ok_or_else(|| invalid("truncated embedded UTF8"))?;
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("invalid embedded UTF8"))?;
    let character = text
        .chars()
        .next()
        .ok_or_else(|| invalid("empty embedded UTF8 scalar"))?;
    Ok((character, end))
}

fn emit_literal(
    character: char,
    previous_cr: &mut bool,
    emit: &mut impl FnMut(&[u8]) -> Result<(), CaptionFailure>,
) -> Result<(), CaptionFailure> {
    if character < ' ' && !matches!(character, '\t' | '\r' | '\n') {
        return Err(invalid("embedded text control character"));
    }
    match character {
        '\r' => {
            emit(b"\\N")?;
            *previous_cr = true;
        }
        '\n' => {
            if !*previous_cr {
                emit(b"\\N")?;
            }
            *previous_cr = false;
        }
        _ => {
            *previous_cr = false;
            match character {
                '{' => emit(b"\\{")?,
                '}' => emit(b"\\}")?,
                '\\' => emit("\\\u{2060}".as_bytes())?,
                _ => {
                    let mut bytes = [0; 4];
                    emit(character.encode_utf8(&mut bytes).as_bytes())?;
                }
            }
        }
    }
    Ok(())
}
fn xml_character(value: char) -> bool {
    matches!(value, '\t' | '\r' | '\n' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}
fn check(
    cancel: &CaptionCancellation,
    pass: Pass,
    visited: usize,
    checkpoint: &mut impl FnMut(Pass, usize),
) -> Result<(), CaptionFailure> {
    checkpoint(pass, visited);
    if cancel.is_cancelled() {
        Err(CaptionFailure::Cancelled)
    } else {
        Ok(())
    }
}
fn invalid(message: &'static str) -> CaptionFailure {
    CaptionFailure::InvalidData(message)
}
fn resource(message: &'static str) -> CaptionFailure {
    CaptionFailure::ResourceLimit(message)
}
