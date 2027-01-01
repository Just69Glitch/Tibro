use super::*;
use serde_json::{Map, Value, json};
use std::io::{self, Write};
const LIMIT: usize = 16_384;
const STAGES: [&str; 7] = [
    "spawn_returned",
    "discovery",
    "engine_accepted",
    "native_ready",
    "app_ready",
    "controls_assigned",
    "spawn_started",
];
const OUTPUTS: [&str; 6] = [
    "native_video",
    "video_submitted",
    "captions_submitted",
    "pcm_captured",
    "video_assigned",
    "captions_assigned",
];
const OUTCOMES: [&str; 7] = [
    "pending",
    "applied",
    "ui_coalesced",
    "engine_superseded",
    "failed",
    "rejected",
    "cancelled",
];
const MODES: [&str; 3] = ["expected", "not_applicable", "unavailable"];
const RESTORATIONS: [&str; 3] = ["defaults", "restored", "fallback_or_partial"];
const FENCES: [&str; 2] = ["closed", "replaced"];
fn fact(f: OutputFact) -> Value {
    json!({"at_ns":f.at_ns,"pts_ns":f.pts_ns,"stream_ns":f.stream_ns,"sequence":f.sequence,"render_revision":f.revision,
    "viewport_revision":f.viewport_revision,"count":f.count,"preroll":f.preroll,"submission":f.submission})
}
fn row(r: Row) -> Value {
    let stages: Map<_, _> = STAGES
        .into_iter()
        .zip(r.owner)
        .map(|(k, v)| (k.into(), json!(v)))
        .collect();
    let outputs: Map<_, _> = OUTPUTS
        .into_iter()
        .zip(r.outputs)
        .map(|(k, v)| (k.into(), json!(v.map(fact))))
        .collect();
    json!({"session":r.operation.session.0,"request":r.operation.seek.map(|i|i.0),"serial":r.serial,"revision":r.revision,
   "accepted_ns":r.accepted_ns,"target_ns":r.target_ns,"key":r.key.map(|k|json!({"session":k.session.0,"transition":k.transition.0})),
   "outcome":OUTCOMES[r.outcome as usize],"finished_ns":r.finished_ns,"fence":r.fence.map(|v|FENCES[v as usize]),
   "modalities":r.modalities.map(|m|json!({"video":MODES[m.video as usize],"pcm":MODES[m.pcm as usize],"captions":MODES[m.captions as usize]})),
   "owner":stages,"outputs":outputs,"busy_count":r.busy_count,"restoration":r.restoration.map(|v|RESTORATIONS[v as usize]),"open_position_ns":r.open_position_ns})
}
impl Report {
    pub fn write_line(&self, writer: impl Write) -> io::Result<()> {
        self.write_line_with_route(writer, None)
    }
    pub fn write_line_with_route(
        &self,
        mut writer: impl Write,
        route: Option<&crate::route_context::RouteView>,
    ) -> io::Result<()> {
        let mut record = json!({"schema":"tibro-request-timing-v1","rows":self.rows.map(|r|r.map(row)),
    "overwritten":self.overwritten,"last_lost_serial":self.last_lost_serial,"ui_rejected":self.ui_rejected,"serial_exhausted":self.exhausted,
    "key_observation_evictions":self.evidence_evictions,"ui_video_route":if self.texture{"texture_unavailable"}else{"cpu"},
    "physical_audio":"unavailable","physical_display":"unavailable","content_correctness":"unmeasured"});
        if let Some(route) = route {
            record["route_context"] = crate::route_context::record_value(route);
        }
        serde_json::to_writer(&mut writer, &record).map_err(io::Error::other)?;
        writer.write_all(b"\n")
    }
}
fn keys(v: &Value, expected: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|o| o.len() == expected.len() && expected.iter().all(|k| o.contains_key(*k)))
}
fn optional(v: &Value, check: impl FnOnce(&Value) -> bool) -> bool {
    v.is_null() || check(v)
}
fn unsigned(v: &Value) -> bool {
    v.as_u64().is_some()
}
fn one(v: &Value, values: &[&str]) -> bool {
    v.as_str().is_some_and(|s| values.contains(&s))
}
fn valid_fact(v: &Value) -> bool {
    let nullable = [
        "pts_ns",
        "stream_ns",
        "sequence",
        "render_revision",
        "viewport_revision",
        "count",
        "submission",
    ];
    keys(
        v,
        &[
            "at_ns",
            "pts_ns",
            "stream_ns",
            "sequence",
            "render_revision",
            "viewport_revision",
            "count",
            "preroll",
            "submission",
        ],
    ) && unsigned(&v["at_ns"])
        && nullable.iter().all(|k| optional(&v[*k], unsigned))
        && v["sequence"]
            .as_u64()
            .is_none_or(|n| u32::try_from(n).is_ok())
        && optional(&v["preroll"], Value::is_boolean)
}
fn valid_row(v: &Value) -> bool {
    let scalar = ["session", "serial", "revision", "accepted_ns", "busy_count"];
    let nullable = ["request", "target_ns", "finished_ns", "open_position_ns"];
    keys(
        v,
        &[
            "session",
            "request",
            "serial",
            "revision",
            "accepted_ns",
            "target_ns",
            "key",
            "outcome",
            "finished_ns",
            "fence",
            "modalities",
            "owner",
            "outputs",
            "busy_count",
            "restoration",
            "open_position_ns",
        ],
    ) && scalar.iter().all(|k| unsigned(&v[*k]))
        && nullable.iter().all(|k| optional(&v[*k], unsigned))
        && optional(&v["key"], |k| {
            keys(k, &["session", "transition"])
                && k["session"] == v["session"]
                && unsigned(&k["transition"])
        })
        && one(&v["outcome"], &OUTCOMES)
        && optional(&v["fence"], |s| one(s, &FENCES))
        && optional(&v["restoration"], |s| one(s, &RESTORATIONS))
        && optional(&v["modalities"], |m| {
            keys(m, &["video", "pcm", "captions"])
                && ["video", "pcm", "captions"]
                    .iter()
                    .all(|k| one(&m[*k], &MODES))
        })
        && keys(&v["owner"], &STAGES)
        && STAGES.iter().all(|k| optional(&v["owner"][*k], unsigned))
        && keys(&v["outputs"], &OUTPUTS)
        && OUTPUTS
            .iter()
            .all(|k| optional(&v["outputs"][*k], valid_fact))
}
/// Accept one size-bounded, closed-schema record. Error text never includes input.
pub fn read_record(data: &[u8]) -> io::Result<Value> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid request timing v1 record",
        )
    };
    if data.len() > LIMIT {
        return Err(invalid());
    }
    let mut v: Value = serde_json::from_slice(data).map_err(|_| invalid())?;
    let route = v
        .as_object_mut()
        .and_then(|object| object.remove("route_context"));
    if route
        .as_ref()
        .is_some_and(|r| !crate::route_context::valid_value(r))
    {
        return Err(invalid());
    }
    let valid = keys(
        &v,
        &[
            "schema",
            "rows",
            "overwritten",
            "last_lost_serial",
            "ui_rejected",
            "serial_exhausted",
            "key_observation_evictions",
            "ui_video_route",
            "physical_audio",
            "physical_display",
            "content_correctness",
        ],
    ) && v["schema"] == "tibro-request-timing-v1"
        && v["physical_audio"] == "unavailable"
        && v["physical_display"] == "unavailable"
        && v["content_correctness"] == "unmeasured"
        && one(&v["ui_video_route"], &["cpu", "texture_unavailable"])
        && ["overwritten", "ui_rejected", "key_observation_evictions"]
            .iter()
            .all(|k| unsigned(&v[*k]))
        && optional(&v["last_lost_serial"], unsigned)
        && v["serial_exhausted"].is_boolean()
        && v["rows"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2 && rows.iter().all(|r| optional(r, valid_row)));
    if !valid {
        return Err(invalid());
    }
    if let Some(route) = route {
        v["route_context"] = route;
    }
    Ok(v)
}
