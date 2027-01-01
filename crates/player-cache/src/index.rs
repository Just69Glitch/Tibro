use crate::{CacheError, ErrorCode, Limits, METADATA_RESERVATION, OperationKey, Stage};
use serde_json::Value;
use std::collections::HashSet;
fn bad() -> CacheError {
    let mut e = crate::invalid(ErrorCode::Corrupt);
    e.stage = Stage::IndexRead;
    e
}
fn object<'a>(
    v: &'a Value,
    names: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, CacheError> {
    let m = v.as_object().ok_or_else(bad)?;
    if m.len() != names.len() || names.iter().any(|k| !m.contains_key(*k)) {
        return Err(bad());
    }
    Ok(m)
}
fn uint(m: &serde_json::Map<String, Value>, k: &str) -> Result<u64, CacheError> {
    m.get(k).and_then(Value::as_u64).ok_or_else(bad)
}
fn string<'a>(m: &'a serde_json::Map<String, Value>, k: &str) -> Result<&'a str, CacheError> {
    m.get(k).and_then(Value::as_str).ok_or_else(bad)
}
fn hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(crate) fn encode(value: &Value) -> Result<Vec<u8>, CacheError> {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    serde_json::to_vec(&sorted).map_err(|_| bad())
}
pub(crate) fn parse(bytes: &[u8], limits: Limits) -> Result<Value, CacheError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| bad())?;
    if encode(&value)? != bytes {
        return Err(bad());
    }
    let root = object(&value, &["version", "epoch", "next_id", "entries"])?;
    let version = uint(root, "version")?;
    if version != 1 {
        let mut e = bad();
        if version > 1 {
            e.code = ErrorCode::UnsupportedVersion;
        }
        return Err(e);
    }
    let epoch = uint(root, "epoch")?;
    let next = uint(root, "next_id")?;
    if epoch == 0 || next == 0 {
        return Err(bad());
    }
    let rows = root["entries"].as_array().ok_or_else(bad)?;
    if rows.len() > 512 {
        return Err(bad());
    }
    let mut ids = HashSet::new();
    let mut ready = HashSet::new();
    let mut charge = METADATA_RESERVATION;
    for row in rows {
        let m = object(
            row,
            &[
                "id",
                "epoch",
                "state",
                "file",
                "length",
                "charge",
                "source_path",
                "source_length",
                "source_modified_ns",
                "category",
                "slug",
                "operation_version",
                "parameters",
            ],
        )?;
        let id = string(m, "id")?;
        if id.len() != 16 || !hex(id) {
            return Err(bad());
        }
        let n = u64::from_str_radix(id, 16).map_err(|_| bad())?;
        if n == 0 || n >= next || !ids.insert(n) {
            return Err(bad());
        }
        let row_epoch = uint(m, "epoch")?;
        let len = uint(m, "length")?;
        let charged = uint(m, "charge")?;
        if row_epoch == 0 || row_epoch > epoch || len > charged || charged > limits.artifact_bytes {
            return Err(bad());
        }
        let state = string(m, "state")?;
        let file = string(m, "file")?;
        if !matches!(file, "unallocated" | "part" | "publishing" | "blob")
            || (state == "staging" && file == "blob")
            || (state == "ready" && file != "blob")
            || (file == "unallocated" && (len != 0 || charged == 0))
        {
            return Err(bad());
        }
        if !matches!(state, "ready" | "staging" | "retired")
            || (state == "ready" && len != charged)
            || (state == "staging" && (charged == 0 || row_epoch != epoch))
        {
            return Err(bad());
        }
        charge = charge.checked_add(charged).ok_or_else(bad)?;
        let path = string(m, "source_path")?;
        if path.is_empty()
            || path.len() > 4096
            || path.contains('\0')
            || !std::path::Path::new(path).is_absolute()
        {
            return Err(bad());
        }
        let _ = uint(m, "source_length")?;
        let modified = string(m, "source_modified_ns")?;
        let parsed = modified.parse::<u128>().map_err(|_| bad())?;
        if parsed.to_string() != modified {
            return Err(bad());
        }
        let category = string(m, "category")?;
        if !matches!(category, "preparation" | "thumbnail" | "font") {
            return Err(bad());
        }
        let params = string(m, "parameters")?;
        if params.len() > 8192 || params.len() % 2 != 0 || !hex(params) {
            return Err(bad());
        }
        let version = u32::try_from(uint(m, "operation_version")?).map_err(|_| bad())?;
        OperationKey::new(string(m, "slug")?, version, &[]).map_err(|_| bad())?;
        let key = (
            path.to_owned(),
            uint(m, "source_length")?,
            modified.to_owned(),
            category.to_owned(),
            string(m, "slug")?.to_owned(),
            version,
            params.to_owned(),
        );
        if state == "ready" && !ready.insert(key) {
            return Err(bad());
        }
    }
    if charge > limits.owned_bytes {
        return Err(bad());
    }
    Ok(value)
}
