//! Read-only views over the runtime's existing durable artifacts; not transcript resume.
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const FILE_LIMIT: usize = 1024 * 1024;
const SCAN_LIMIT: usize = 64 * 1024 * 1024;

fn directory(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!(
            "{} must be a real directory, not a symlink",
            path.display()
        ));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("run-") else {
        return false;
    };
    let Some((stamp, pid)) = rest.split_once('-') else {
        return false;
    };
    !stamp.is_empty()
        && !pid.is_empty()
        && stamp.bytes().all(|b| b.is_ascii_digit())
        && pid.bytes().all(|b| b.is_ascii_digit())
}

fn run_path(state: &Path, id: &str) -> Result<PathBuf, String> {
    if !valid_id(id) {
        return Err(
            "invalid run ID; use the exact run-<timestamp>-<pid> from sessions list".into(),
        );
    }
    directory(state)?;
    let path = state.join(id);
    directory(&path)?;
    Ok(path)
}

fn open_artifact(path: &Path) -> Result<Option<File>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(format!(
            "{} must be a regular file, not a symlink",
            path.display()
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("artifact is not a regular file".into());
    }
    Ok(Some(file))
}

#[derive(Default)]
struct StartDataSummary {
    task: Option<Value>,
    source: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum StartDataField {
    Task,
    Source,
    #[serde(other)]
    Ignore,
}

impl<'de> Deserialize<'de> for StartDataSummary {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StartDataVisitor;

        impl<'de> Visitor<'de> for StartDataVisitor {
            type Value = StartDataSummary;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StartDataSummary::default())
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                deserializer.deserialize_any(self)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(StartDataSummary::default())
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut summary = StartDataSummary::default();
                while let Some(key) = map.next_key::<StartDataField>()? {
                    match key {
                        StartDataField::Task => summary.task = Some(map.next_value()?),
                        StartDataField::Source => summary.source = Some(map.next_value()?),
                        StartDataField::Ignore => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(summary)
            }
        }

        deserializer.deserialize_any(StartDataVisitor)
    }
}

#[derive(Deserialize)]
struct StartEventSummary {
    kind: Option<Value>,
    #[serde(default)]
    data: StartDataSummary,
}

#[derive(Deserialize)]
struct ReportSummary {
    status: Option<Value>,
    summary: Option<Value>,
}

#[derive(Deserialize)]
struct ErrorSummary {
    status: Option<Value>,
}

fn read_artifact_bytes(
    path: &Path,
    first_line: bool,
    budget: &mut usize,
) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = open_artifact(path)? else {
        return Ok(None);
    };
    let limit = if first_line { 128 * 1024 } else { FILE_LIMIT };
    let mut bytes = Vec::new();
    let mut reader = BufReader::new(file.take((limit + 1) as u64));
    if first_line {
        reader
            .read_until(b'\n', &mut bytes)
            .map_err(|e| e.to_string())?;
    } else {
        reader.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    }
    *budget = budget
        .checked_sub(bytes.len())
        .ok_or("session scan exceeds 64 MiB")?;
    if bytes.len() > limit {
        return Err(format!("{} exceeds artifact read limit", path.display()));
    }
    // A run may exist before its first audit record is written.
    if first_line && bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn artifact(path: &Path, first_line: bool, budget: &mut usize) -> Result<Option<Value>, String> {
    let Some(bytes) = read_artifact_bytes(path, first_line, budget)? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
    if !value.is_object() {
        return Err(format!("{}: expected JSON object", path.display()));
    }
    Ok(Some(value))
}

fn artifact_typed<T: DeserializeOwned>(
    path: &Path,
    first_line: bool,
    budget: &mut usize,
) -> Result<Option<T>, String> {
    let Some(bytes) = read_artifact_bytes(path, first_line, budget)? else {
        return Ok(None);
    };
    if bytes
        .iter()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        != Some(&b'{')
    {
        serde_json::from_slice::<IgnoredAny>(&bytes)
            .map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
        return Err(format!("{}: expected JSON object", path.display()));
    }
    let value: T = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
    Ok(Some(value))
}

fn read_run_summary(state: &Path, id: &str, budget: &mut usize) -> Result<Value, String> {
    let path = run_path(state, id)?;
    let start: Option<StartEventSummary> =
        artifact_typed(&path.join("events.jsonl"), true, budget)?;
    if start
        .as_ref()
        .is_some_and(|v| v.kind.as_ref().and_then(Value::as_str) != Some("start"))
    {
        return Err("first audit event is not start".into());
    }
    let report: Option<ReportSummary> = artifact_typed(&path.join("report.json"), false, budget)?;
    let error: Option<ErrorSummary> = artifact_typed(&path.join("error.json"), false, budget)?;
    let status = error
        .as_ref()
        .map(|e| {
            e.status
                .as_ref()
                .and_then(Value::as_str)
                .unwrap_or("infrastructure_error")
        })
        .or_else(|| {
            report
                .as_ref()
                .and_then(|r| r.status.as_ref().and_then(Value::as_str))
        })
        .unwrap_or("incomplete");
    Ok(json!({
        "id": id,
        "run_dir": path,
        "status": status,
        "task": start.as_ref().and_then(|s| s.data.task.as_ref()),
        "source": start.as_ref().and_then(|s| s.data.source.as_ref()),
        "summary": report.as_ref().and_then(|r| r.summary.as_ref()),
    }))
}

fn read_run(state: &Path, id: &str, budget: &mut usize) -> Result<Value, String> {
    let path = run_path(state, id)?;
    let start = artifact(&path.join("events.jsonl"), true, budget)?;
    if start.as_ref().is_some_and(|v| v["kind"] != "start") {
        return Err("first audit event is not start".into());
    }
    let report = artifact(&path.join("report.json"), false, budget)?;
    let error = artifact(&path.join("error.json"), false, budget)?;
    let learning = artifact(&path.join("learning.json"), false, budget)?;
    let status = error
        .as_ref()
        .map(|e| e["status"].as_str().unwrap_or("infrastructure_error"))
        .or_else(|| report.as_ref().and_then(|r| r["status"].as_str()))
        .unwrap_or("incomplete");
    Ok(json!({"id":id,"run_dir":path,"status":status,
        "task":start.as_ref().map(|s| &s["data"]["task"]),
        "source":start.as_ref().map(|s| &s["data"]["source"]),
        "summary":report.as_ref().map(|r| &r["summary"]),
        "start":start,"report":report,"error":error,"learning":learning}))
}

/// Show one exact run ID without replaying tools or modifying state.
pub fn show(state: &Path, id: &str) -> Result<Value, String> {
    let mut budget = SCAN_LIMIT;
    read_run(state, id, &mut budget)
}

/// List or case-insensitively search task, summary, status and ID. No global discovery.
pub fn list(state: &Path, query: Option<&str>) -> Result<Value, String> {
    directory(state)?;
    if query.is_some_and(|q| q.trim().is_empty() || q.len() > 4096) {
        return Err("search query must be 1..4096 bytes".into());
    }
    let mut ids = Vec::new();
    for (index, entry) in fs::read_dir(state).map_err(|e| e.to_string())?.enumerate() {
        if index >= 10000 {
            return Err("state directory exceeds 10000 entries".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        if let Some(id) = entry.file_name().to_str().filter(|s| valid_id(s)) {
            ids.push(id.to_owned());
            if ids.len() > 1000 {
                return Err(
                    "session catalog exceeds 1000 runs; select a smaller state directory".into(),
                );
            }
        }
    }
    ids.sort();
    ids.reverse();
    let mut budget = SCAN_LIMIT;
    let mut sessions = Vec::new();
    let query = query.map(str::to_lowercase);
    for id in ids {
        let value = read_run_summary(state, &id, &mut budget)?;
        if query.as_ref().is_none_or(|q| {
            ["id", "task", "summary", "status"].iter().any(|key| {
                value[key]
                    .as_str()
                    .is_some_and(|s| s.to_lowercase().contains(q))
            })
        }) {
            sessions.push(value);
        }
    }
    Ok(
        json!({"sessions":sessions,"scope":"run metadata and final summaries; not a resumable transcript"}),
    )
}
