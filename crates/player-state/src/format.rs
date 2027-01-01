//! How saved values are written and read back, with every limit checked.
use super::*;

pub(super) struct LimitedWriter(pub(super) Vec<u8>);

pub(super) fn encode_value(value: &Value) -> Result<Vec<u8>, Error> {
    let mut out = LimitedWriter(Vec::new());
    serde_json::to_writer(&mut out, value).map_err(|e| {
        if out.0.len() == MAX_DOCUMENT {
            Error::Bounds("document exceeds 2 MiB")
        } else {
            corrupt(&e.to_string())
        }
    })?;
    Ok(out.0)
}

impl Write for LimitedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let room = MAX_DOCUMENT - self.0.len();
        if bytes.len() > room {
            self.0.extend_from_slice(&bytes[..room]);
            return Err(std::io::Error::other("document budget"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn source_value(s: &SourceIdentity) -> Value {
    json!({"canonical_path":s.canonical_path,"byte_len":s.byte_len,"modified_ns":s.modified_ns.to_string()})
}

pub(super) fn track_value(k: &TrackKey) -> Value {
    json!({"source_index":k.source_index,"kind":match k.kind {TrackKind::Audio=>"audio",TrackKind::Subtitle=>"subtitle"},"codec":k.codec,"language":k.language,"title":k.title})
}

pub(super) fn style_value(s: &SubtitleStyle) -> Value {
    let mut value = json!({"font_family":s.font_family,"font_size":s.font_size,"color":s.color,"outline":s.outline,"background":s.background,"alignment":s.alignment,"margin_vertical":s.margin_vertical});
    if s.override_policy == StyleOverridePolicy::Authored {
        value["override_policy"] = json!("authored");
    }
    if let Some(size) = s.background_size {
        value["background_size"] = json!(size);
    }
    if let Some(color) = s.outline_color {
        value["outline_color"] = json!(color);
    }
    if let Some(margin) = s.margin_left {
        value["margin_left"] = json!(margin);
    }
    if let Some(margin) = s.margin_right {
        value["margin_right"] = json!(margin);
    }
    value
}

pub(super) fn playback_value(s: &PlaybackState) -> Value {
    json!({"master_gain":s.master_gain,"master_muted":s.master_muted,"rate":s.rate,"position_ms":s.position_ms,"audio":s.audio.iter().map(|a|json!({"key":track_value(&a.key),"gain":a.gain,"muted":a.muted,"enabled":a.enabled})).collect::<Vec<_>>(),"subtitles":s.subtitles.iter().map(|l|json!({"id":l.id.0,"source":match &l.source {SubtitleSource::Embedded(k)=>json!({"embedded":track_value(k)}),SubtitleSource::External(s)=>json!({"external":source_value(s)})},"enabled":l.enabled,"offset_ms":l.offset_ms,"style":style_value(&l.style),"font_policy":{"fallback_family":l.font_policy.fallback_family,"system_fonts":l.font_policy.system_fonts}})).collect::<Vec<_>>()})
}

pub(super) fn field<'a>(v: &'a Value, k: &str) -> Result<&'a Value, Error> {
    v.as_object()
        .and_then(|o| o.get(k))
        .ok_or_else(|| corrupt(&format!("missing object field {k}")))
}

pub(super) fn array(v: &Value, max: usize) -> Result<&Vec<Value>, Error> {
    let a = v.as_array().ok_or_else(|| corrupt("expected array"))?;
    if a.len() > max {
        return Err(Error::Bounds("array count"));
    }
    Ok(a)
}

pub(super) fn string(v: &Value) -> Result<String, Error> {
    let s = v.as_str().ok_or_else(|| corrupt("expected string"))?;
    if s.len() > MAX_STRING {
        return Err(Error::Bounds("string bytes"));
    }
    Ok(s.into())
}

pub(super) fn uint(v: &Value) -> Result<u64, Error> {
    v.as_u64()
        .ok_or_else(|| corrupt("expected exact unsigned integer"))
}

pub(super) fn float(v: &Value) -> Result<f64, Error> {
    v.as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| corrupt("expected finite number"))
}

pub(super) fn boolean(v: &Value) -> Result<bool, Error> {
    v.as_bool().ok_or_else(|| corrupt("expected boolean"))
}

pub(super) fn optional<T>(
    v: &Value,
    k: &str,
    parse: impl FnOnce(&Value) -> Result<T, Error>,
) -> Result<Option<T>, Error> {
    match v
        .as_object()
        .ok_or_else(|| corrupt("expected object"))?
        .get(k)
    {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse(v).map(Some),
    }
}

pub(super) fn parse_source(v: &Value) -> Result<SourceIdentity, Error> {
    let ns = string(field(v, "modified_ns")?)?;
    if ns.is_empty() || !ns.bytes().all(|b| b.is_ascii_digit()) {
        return Err(corrupt("invalid modification timestamp"));
    }
    Ok(SourceIdentity {
        canonical_path: string(field(v, "canonical_path")?)?,
        byte_len: uint(field(v, "byte_len")?)?,
        modified_ns: ns
            .parse()
            .map_err(|_| corrupt("modification timestamp overflow"))?,
    })
}

pub(super) fn parse_track(v: &Value) -> Result<TrackKey, Error> {
    Ok(TrackKey {
        source_index: u32::try_from(uint(field(v, "source_index")?)?)
            .map_err(|_| corrupt("track source index overflow"))?,
        kind: match field(v, "kind")?.as_str() {
            Some("audio") => TrackKind::Audio,
            Some("subtitle") => TrackKind::Subtitle,
            _ => return Err(corrupt("invalid track kind")),
        },
        codec: string(field(v, "codec")?)?,
        language: optional(v, "language", string)?,
        title: optional(v, "title", string)?,
    })
}

pub(super) fn rgba(v: &Value) -> Result<[u8; 4], Error> {
    let a = array(v, 4)?;
    if a.len() != 4 {
        return Err(corrupt("RGBA requires 4 channels"));
    }
    let mut out = [0; 4];
    for (target, value) in out.iter_mut().zip(a) {
        *target = u8::try_from(uint(value)?).map_err(|_| corrupt("RGBA channel overflow"))?;
    }
    Ok(out)
}

pub(super) fn parse_style(v: &Value) -> Result<SubtitleStyle, Error> {
    Ok(SubtitleStyle {
        override_policy: optional(v, "override_policy", |v| match v.as_str() {
            Some("style-defaults") => Ok(StyleOverridePolicy::StyleDefaults),
            Some("authored") => Ok(StyleOverridePolicy::Authored),
            _ => Err(corrupt("invalid subtitle override policy")),
        })?
        .unwrap_or_default(),
        font_family: optional(v, "font_family", string)?,
        font_size: optional(v, "font_size", float)?,
        color: optional(v, "color", rgba)?,
        outline: optional(v, "outline", float)?,
        outline_color: optional(v, "outline_color", rgba)?,
        background: optional(v, "background", rgba)?,
        background_size: optional(v, "background_size", float)?,
        alignment: optional(v, "alignment", |v| {
            u8::try_from(uint(v)?).map_err(|_| corrupt("alignment overflow"))
        })?,
        margin_left: optional(v, "margin_left", |v| {
            u32::try_from(uint(v)?).map_err(|_| corrupt("margin overflow"))
        })?,
        margin_right: optional(v, "margin_right", |v| {
            u32::try_from(uint(v)?).map_err(|_| corrupt("margin overflow"))
        })?,
        margin_vertical: optional(v, "margin_vertical", |v| {
            u32::try_from(uint(v)?).map_err(|_| corrupt("margin overflow"))
        })?,
    })
}

pub(super) fn parse_playback(v: &Value) -> Result<PlaybackState, Error> {
    let audio = array(field(v, "audio")?, 32)?
        .iter()
        .map(|a| {
            Ok(AudioState {
                key: parse_track(field(a, "key")?)?,
                gain: float(field(a, "gain")?)?,
                muted: boolean(field(a, "muted")?)?,
                enabled: boolean(field(a, "enabled")?)?,
            })
        })
        .collect::<Result<_, Error>>()?;
    let subtitles = array(field(v, "subtitles")?, 16)?
        .iter()
        .map(|l| {
            let source = field(l, "source")?;
            let source = match (source.get("embedded"), source.get("external")) {
                (Some(v), None) => SubtitleSource::Embedded(parse_track(v)?),
                (None, Some(v)) => SubtitleSource::External(parse_source(v)?),
                _ => return Err(corrupt("subtitle requires exactly one source")),
            };
            let p = field(l, "font_policy")?;
            Ok(SubtitleState {
                id: LayerId(string(field(l, "id")?)?),
                source,
                enabled: boolean(field(l, "enabled")?)?,
                offset_ms: field(l, "offset_ms")?
                    .as_i64()
                    .ok_or_else(|| corrupt("expected exact signed subtitle offset"))?,
                style: parse_style(field(l, "style")?)?,
                font_policy: FontPolicy {
                    fallback_family: optional(p, "fallback_family", string)?,
                    system_fonts: boolean(field(p, "system_fonts")?)?,
                },
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(PlaybackState {
        master_gain: float(field(v, "master_gain")?)?,
        master_muted: boolean(field(v, "master_muted")?)?,
        rate: float(field(v, "rate")?)?,
        position_ms: uint(field(v, "position_ms")?)?,
        audio,
        subtitles,
    })
}

// Validate lexical budgets before serde allocates object strings or array entries.
// Malformed syntax is subsequently rejected by serde_json with its recursion limit intact.
pub(super) fn preflight(bytes: &[u8]) -> Result<(), Error> {
    preflight_with_limit(bytes, MAX_RECORDS)
}

/// JSON from a file that others can write.
pub fn parse_bounded_json(bytes: &[u8]) -> Result<Value, Error> {
    preflight_with_limit(bytes, 4096)?;
    serde_json::from_slice(bytes).map_err(|e| corrupt(&e.to_string()))
}

// The independent manifest has a different collection cap. Other callers
// continue to use the unchanged 256-container preflight above.
pub(super) fn preflight_with_limit(bytes: &[u8], max_entries: usize) -> Result<(), Error> {
    if bytes.len() > MAX_DOCUMENT {
        return Err(Error::Bounds("document exceeds 2 MiB"));
    }
    struct Container {
        kind: u8,
        commas: usize,
        expect_key: bool,
        keys: std::collections::BTreeSet<String>,
    }
    let mut stack: Vec<Container> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let start = i;
                i += 1;
                let mut size = 0;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if i >= bytes.len() {
                            break;
                        }
                        if bytes[i] == b'u' {
                            if i + 4 >= bytes.len() {
                                break;
                            }
                            let value = std::str::from_utf8(&bytes[i + 1..i + 5])
                                .ok()
                                .and_then(|s| u16::from_str_radix(s, 16).ok());
                            size += match value {
                                Some(0..=0x7f) => 1,
                                Some(0x80..=0x7ff) => 2,
                                Some(0xd800..=0xdbff) => 1,
                                _ => 3,
                            };
                            i += 4;
                        } else {
                            size += 1;
                        }
                    } else {
                        size += 1;
                    }
                    if size > MAX_STRING {
                        return Err(Error::Bounds("string exceeds 4096 UTF-8 bytes"));
                    }
                    i += 1;
                }
                if let Some(container) = stack.last_mut()
                    && container.kind == b'{'
                    && container.expect_key
                    && i < bytes.len()
                {
                    let key: String = serde_json::from_slice(&bytes[start..=i])
                        .map_err(|e| corrupt(&e.to_string()))?;
                    if !container.keys.insert(key) {
                        return Err(corrupt("duplicate JSON object key"));
                    }
                    container.expect_key = false;
                }
            }
            b'[' | b'{' => {
                if stack.len() >= 64 {
                    return Err(Error::Bounds("JSON nesting"));
                }
                stack.push(Container {
                    kind: bytes[i],
                    commas: 0,
                    expect_key: bytes[i] == b'{',
                    keys: std::collections::BTreeSet::new(),
                });
            }
            b',' => {
                if let Some(container) = stack.last_mut() {
                    container.commas += 1;
                    if container.commas >= max_entries {
                        return Err(Error::Bounds(if max_entries == MAX_RECORDS {
                            "container count exceeds 256"
                        } else {
                            "manifest container count exceeds 4096"
                        }));
                    }
                    container.expect_key = container.kind == b'{';
                }
            }
            b']' | b'}' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}
