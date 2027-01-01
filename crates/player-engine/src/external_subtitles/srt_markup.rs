//! Bounded, tolerant conversion of SRT text, from a separate file or a film.

use super::{CaptionCancellation, CaptionFailure, PACKET_LIMIT, check};

const TAG_BYTES: usize = 256;
const ENTITY_BYTES: usize = 32;

fn resource() -> CaptionFailure {
    CaptionFailure::ResourceLimit("external packet/text source copies")
}

pub(super) fn reserve_raw(
    previous: usize,
    raw: usize,
    prefix: usize,
    budget: usize,
) -> Result<(), CaptionFailure> {
    // Before raw appends reserve two copies of P + R + prefix. This is the
    // contract's conservative admission while only the fixed prefix exists.
    let total = previous
        .checked_add(raw)
        .and_then(|size| size.checked_add(prefix))
        .and_then(|size| size.checked_mul(2))
        .ok_or_else(resource)?;
    if raw > PACKET_LIMIT || prefix > PACKET_LIMIT || total > budget {
        return Err(resource());
    }
    Ok(())
}

struct Output<'a> {
    text: &'a mut String,
    previous: usize,
    raw: usize,
    budget: usize,
}

impl Output<'_> {
    fn append(&mut self, text: &str) -> Result<(), CaptionFailure> {
        let output = self
            .text
            .len()
            .checked_add(text.len())
            .ok_or_else(resource)?;
        let retained = self.previous.checked_add(output).ok_or_else(resource)?;
        // R lives until conversion finishes; two copies of retained packet
        // bytes are separately reserved for the existing renderer handoff.
        if output > PACKET_LIMIT
            || retained.checked_add(self.raw).ok_or_else(resource)? > self.budget
            || retained.checked_mul(2).ok_or_else(resource)? > self.budget
        {
            return Err(resource());
        }
        self.text.push_str(text);
        Ok(())
    }

    fn color(&mut self, color: Option<[u8; 3]>) -> Result<(), CaptionFailure> {
        let Some(rgb) = color else {
            return self.append("{\\c}");
        };
        let mut command = *b"{\\c&H000000&}";
        let hex = b"0123456789ABCDEF";
        for (index, channel) in rgb.into_iter().rev().enumerate() {
            command[5 + index * 2] = hex[usize::from(channel >> 4)];
            command[6 + index * 2] = hex[usize::from(channel & 15)];
        }
        // Every command byte originates from fixed ASCII or the ASCII table.
        self.append(std::str::from_utf8(&command).expect("ASCII color command"))
    }

    fn literal(&mut self, c: char, previous_cr: &mut bool) -> Result<(), CaptionFailure> {
        match c {
            '\r' => {
                self.append("\\N")?;
                *previous_cr = true;
            }
            '\n' => {
                if !*previous_cr {
                    self.append("\\N")?;
                }
                *previous_cr = false;
            }
            _ => {
                *previous_cr = false;
                match c {
                    '{' => self.append("\\{")?,
                    '}' => self.append("\\}")?,
                    '\\' => self.append("\\\u{2060}")?,
                    _ => self.append(c.encode_utf8(&mut [0; 4]))?,
                }
            }
        }
        Ok(())
    }
}

/// `<font ...>`: the colour, if there is one, and the length. Face and size are left out.
fn font_tag(text: &str) -> Option<(Option<[u8; 3]>, usize)> {
    let bytes = text.as_bytes();
    let named = bytes.get(..5)?.eq_ignore_ascii_case(b"<font");
    if !named || !matches!(bytes.get(5)?, b' ' | b'\t' | b'\n' | b'\r' | b'>') {
        return None;
    }
    let end = bytes[..bytes.len().min(TAG_BYTES)]
        .iter()
        .position(|b| *b == b'>')?;
    let tag = text[5..end].to_ascii_lowercase();
    let color = tag.split_once("color").and_then(|(_, rest)| {
        let value = rest.trim_start().strip_prefix('=')?.trim_start();
        let value = value.trim_start_matches(['"', '\'']);
        let end = value.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '/'));
        crate::timed_text::color(&value.as_bytes()[..end.unwrap_or(value.len())])
    });
    Some((color, end + 1))
}

/// Marks such as `{\an8}` at the start of a cue: where it stands is used, the rest is left out.
pub(crate) fn leading_mark(text: &str) -> Option<(Option<&'static str>, usize)> {
    const PLACES: [&str; 9] = [
        "{\\an1}", "{\\an2}", "{\\an3}", "{\\an4}", "{\\an5}", "{\\an6}", "{\\an7}", "{\\an8}",
        "{\\an9}",
    ];
    let bytes = text.as_bytes();
    let end = bytes[..bytes.len().min(TAG_BYTES)]
        .iter()
        .position(|b| *b == b'}')?;
    let inside = text[..end].strip_prefix("{\\")?;
    let place = inside.split('\\').find_map(|mark| {
        let digit = mark.strip_prefix("an")?.parse::<usize>().ok()?;
        PLACES.get(digit.checked_sub(1)?).copied()
    });
    Some((place, end + 1))
}

fn entity(text: &str) -> Option<(char, usize)> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'&') {
        return None;
    }
    let end = bytes[..bytes.len().min(ENTITY_BYTES)]
        .iter()
        .position(|byte| *byte == b';')?;
    let name = &bytes[1..end];
    let value = match name {
        b"amp" => '&',
        b"lt" => '<',
        b"gt" => '>',
        b"quot" => '"',
        b"apos" => '\'',
        _ => {
            let numeric = name.strip_prefix(b"#")?;
            let (digits, radix) = numeric
                .strip_prefix(b"x")
                .map_or((numeric, 10), |hex| (hex, 16));
            if digits.is_empty() {
                return None;
            }
            let mut scalar = 0u32;
            for digit in digits {
                scalar = scalar
                    .checked_mul(radix)?
                    .checked_add(char::from(*digit).to_digit(radix)?)?;
            }
            char::from_u32(scalar).filter(|value| matches!(u32::from(*value), 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF))?
        }
    };
    Some((value, end + 1))
}

pub(crate) fn append_cue(
    raw: &str,
    output: &mut String,
    cancel: &CaptionCancellation,
    previous: usize,
    budget: usize,
) -> Result<(), CaptionFailure> {
    let mut sink = Output {
        text: output,
        previous,
        raw: raw.len(),
        budget,
    };
    let mut fonts: Vec<Option<[u8; 3]>> = Vec::new();
    let mut previous_cr = false;
    let mut rest = raw;
    if let Some((place, bytes)) = leading_mark(raw) {
        sink.append(place.unwrap_or_default())?;
        rest = &raw[bytes..];
    }
    while !rest.is_empty() {
        check(cancel)?;
        let outer = fonts.last().copied().flatten();
        if let Some((color, bytes)) = font_tag(rest) {
            fonts.push(color.or(outer));
            if color.is_some() {
                sink.color(color)?;
            }
            previous_cr = false;
            rest = &rest[bytes..];
            continue;
        }
        let starts = |tag: &str| {
            let start = rest.as_bytes().get(..tag.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(tag.as_bytes()))
        };
        if starts("</font>") {
            fonts.pop();
            let now = fonts.last().copied().flatten();
            if now != outer {
                sink.color(now)?;
            }
            previous_cr = false;
            rest = &rest[7..];
            continue;
        }
        if let Some((tag, command)) = [
            ("<i>", "{\\i1}"),
            ("</i>", "{\\i0}"),
            ("<b>", "{\\b1}"),
            ("</b>", "{\\b0}"),
            ("<u>", "{\\u1}"),
            ("</u>", "{\\u0}"),
        ]
        .into_iter()
        .find(|(tag, _)| starts(tag))
        {
            sink.append(command)?;
            previous_cr = false;
            rest = &rest[tag.len()..];
            continue;
        }
        if let Some((character, consumed)) = entity(rest) {
            sink.literal(character, &mut previous_cr)?;
            rest = &rest[consumed..];
            continue;
        }
        let character = rest.chars().next().expect("nonempty cue");
        sink.literal(character, &mut previous_cr)?;
        rest = &rest[character.len_utf8()..];
    }
    check(cancel)
}
