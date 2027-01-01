use super::*;
use serde_json::{Value, json};

pub(crate) fn factory_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
const FORMATS: &[&str] = &[
    "S8",
    "U8",
    "S16LE",
    "S16BE",
    "U16LE",
    "U16BE",
    "S24LE",
    "S24BE",
    "S24_32LE",
    "S24_32BE",
    "S32LE",
    "S32BE",
    "F32LE",
    "F32BE",
    "F64LE",
    "F64BE",
    "RGB",
    "BGR",
    "RGBx",
    "BGRx",
    "xRGB",
    "xBGR",
    "ARGB",
    "ABGR",
    "RGBA",
    "BGRA",
    "I420",
    "YV12",
    "NV12",
    "NV21",
    "YUY2",
    "UYVY",
    "Y444",
    "Y42B",
    "GRAY8",
    "GRAY16_LE",
    "P010_10LE",
    "I420_10LE",
    "I422_10LE",
    "Y444_10LE",
    "GBR",
    "GBRA",
];
pub(crate) fn format_name(s: &str) -> Option<&'static str> {
    FORMATS.iter().copied().find(|&f| f == s)
}
pub(crate) fn layout_name(s: &str) -> Option<&'static str> {
    match s {
        "interleaved" => Some("interleaved"),
        "non-interleaved" => Some("non-interleaved"),
        _ => None,
    }
}
fn key(k: DeliveryKey) -> Value {
    json!({"session":k.session.0,"transition":k.transition.0})
}
fn caps(c: Caps) -> Value {
    json!({"format":c.format,"width":c.width,"height":c.height,"fps":c.fps,"hz":c.hz,"channels":c.channels,"mask":c.mask,"layout":c.layout})
}
fn branch(b: &Branch) -> Value {
    json!({"kind":match b.kind{Kind::Audio=>"audio",Kind::Video=>"video"},"index":b.index,
    "source":match b.source{Source::Original=>"original", Source::Prepared=>"prepared"},
    "boundary":match b.boundary{Boundary::Decoder=>"decoder",Boundary::RawPassThrough=>"raw_pass_through",Boundary::Unavailable=>"unavailable",Boundary::Limit=>"limit"},
    "decoder":b.decoder,"egress":b.egress.map(caps)})
}
fn observed(c: &RouteContext) -> Value {
    json!({"key":key(c.key),"at_ns":c.at_ns,"graph":match c.graph{Graph::Active=>"active",Graph::Idle=>"idle",Graph::Unavailable=>"unavailable"},
    "selected_audio":c.selected_audio,"selected_video":c.selected_video,"omitted":c.omitted,
    "audio_sink":match c.audio_sink{AudioSink::Capture=>"capture",AudioSink::Device=>"device",AudioSink::NoAudio=>"no_audio",AudioSink::Unavailable=>"unavailable"},
    "sink_factory":c.sink_factory,"audio_ingress":c.audio_ingress.map(caps),"video_ingress":c.video_ingress.map(caps),
    "clock_policy":c.clock_policy.map(|p| match p{ClockMode::AudioOutput=>"audio_output",ClockMode::SystemFallback=>"system_fallback",ClockMode::ControlledCapture=>"controlled_capture"}),
    "clock_class":c.clock_class.map(|p|match p{ClockClass::Audio=>"audio",ClockClass::System=>"system",ClockClass::Other=>"other"}),
    "branches":c.branches.iter().map(branch).collect::<Vec<_>>(),"decoder_hardware":"unavailable"})
}
pub fn record_value(view: &RouteView) -> Value {
    json!({"state":view.state.map(|s| match s{State::Pending=>"pending",State::Current=>"current",State::Closed=>"closed",State::Replaced=>"replaced"}),
    "key":view.key.map(key),"observed":view.observed.as_deref().map(observed),"overwritten":view.overwritten})
}
fn fields(v: &Value, names: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.len() == names.len() && names.iter().all(|k| o.contains_key(*k)))
}
fn optional(v: &Value, f: impl FnOnce(&Value) -> bool) -> bool {
    v.is_null() || f(v)
}
fn one(v: &Value, names: &[&str]) -> bool {
    v.as_str().is_some_and(|s| names.contains(&s))
}
fn uint(v: &Value) -> bool {
    v.as_u64().is_some()
}
fn small(v: &Value) -> bool {
    v.as_u64().is_some_and(|n| u32::try_from(n).is_ok())
}
fn factory(v: &Value) -> bool {
    v.as_str().is_some_and(factory_name)
}
fn valid_key(v: &Value) -> bool {
    fields(v, &["session", "transition"]) && uint(&v["session"]) && uint(&v["transition"])
}
fn valid_caps(v: &Value) -> bool {
    fields(
        v,
        &[
            "format", "width", "height", "fps", "hz", "channels", "mask", "layout",
        ],
    ) && optional(&v["format"], |f| one(f, FORMATS))
        && optional(&v["layout"], |l| l.as_str().and_then(layout_name).is_some())
        && ["width", "height", "hz", "channels"]
            .iter()
            .all(|k| optional(&v[*k], small))
        && optional(&v["mask"], uint)
        && optional(&v["fps"], |fps| {
            fps.as_array().is_some_and(|pair| {
                pair.len() == 2
                    && pair
                        .iter()
                        .all(|x| x.as_u64().is_some_and(|n| i32::try_from(n).is_ok()))
                    && pair[1] != 0
            })
        })
}
fn valid_branch(v: &Value) -> bool {
    fields(
        v,
        &["kind", "index", "source", "boundary", "decoder", "egress"],
    ) && one(&v["kind"], &["audio", "video"])
        && small(&v["index"])
        && one(&v["source"], &["original", "prepared"])
        && one(
            &v["boundary"],
            &["decoder", "raw_pass_through", "unavailable", "limit"],
        )
        && if v["boundary"] == "decoder" {
            factory(&v["decoder"]) && optional(&v["egress"], valid_caps)
        } else {
            v["decoder"].is_null() && optional(&v["egress"], valid_caps)
        }
}
fn valid_observed(v: &Value) -> bool {
    fields(
        v,
        &[
            "key",
            "at_ns",
            "graph",
            "selected_audio",
            "selected_video",
            "omitted",
            "audio_sink",
            "sink_factory",
            "audio_ingress",
            "video_ingress",
            "clock_policy",
            "clock_class",
            "branches",
            "decoder_hardware",
        ],
    ) && valid_key(&v["key"])
        && uint(&v["at_ns"])
        && small(&v["selected_audio"])
        && v["selected_video"].is_boolean()
        && small(&v["omitted"])
        && v["decoder_hardware"] == "unavailable"
        && one(&v["graph"], &["active", "idle", "unavailable"])
        && one(
            &v["audio_sink"],
            &["capture", "device", "no_audio", "unavailable"],
        )
        && optional(&v["sink_factory"], factory)
        && optional(&v["audio_ingress"], valid_caps)
        && optional(&v["video_ingress"], valid_caps)
        && optional(&v["clock_policy"], |p| {
            one(
                p,
                &["audio_output", "system_fallback", "controlled_capture"],
            )
        })
        && optional(&v["clock_class"], |p| one(p, &["audio", "system", "other"]))
        && v["branches"]
            .as_array()
            .is_some_and(|b| b.len() <= 16 && b.iter().all(valid_branch))
}
pub fn valid_value(v: &Value) -> bool {
    fields(v, &["state", "key", "observed", "overwritten"])
        && uint(&v["overwritten"])
        && optional(&v["state"], |s| {
            one(s, &["pending", "current", "closed", "replaced"])
        })
        && optional(&v["key"], valid_key)
        && optional(&v["observed"], valid_observed)
        && (v["state"].is_null() == v["key"].is_null())
        && (v["observed"].is_null() || v["observed"]["key"]["session"] == v["key"]["session"])
        && (v["state"] != "current"
            || (!v["observed"].is_null() && v["observed"]["key"] == v["key"]))
}
