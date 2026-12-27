//! Antigravity open and archive requests.
//!
//! A hidden temporary file is renamed into place. The opener ignores names
//! that start with `.`. Every open or archive attempt carries its own unique
//! request identifier and file stem; an unanswered open request is never sent
//! twice, while an answered refusal (`ok: false`) lets the next `open` write
//! a fresh request under a new file name.

use crate::model::{cannot, clip, since_epoch, write_tmp};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyAnswer {
    pub ok: bool,
    pub request_id: Option<String>,
    pub action: Option<String>,
    pub project: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub conversation_id: Option<String>,
    pub archived: Option<bool>,
    pub error: Option<String>,
    pub raw: String,
}

impl AgyAnswer {
    /// Refuses an answer that names another request, worker, action, or conversation than ours.
    /// `archived` is the conversation of an archive request; an open request has none.
    pub fn verify_match(
        &self,
        request_id: Option<&str>,
        project: &str,
        name: &str,
        archived: Option<&str>,
    ) -> Result<(), String> {
        let same = |what: &str, got: &Option<String>, want: Option<&str>| match (got, want) {
            (Some(got), Some(want)) if got != want => {
                Err(format!("{what} {got:?} does not match expected {want:?}"))
            }
            _ => Ok(()),
        };
        same("answer request_id", &self.request_id, request_id)?;
        same("answer project", &self.project, Some(project))?;
        same("answer worker name", &self.name, Some(name))?;
        match (self.action.as_deref(), archived) {
            (Some("archive"), None) => {
                return Err("open answer has unexpected action \"archive\"".into());
            }
            (Some(action), Some(_)) if action != "archive" => {
                return Err(format!("archive answer has unexpected action {action:?}"));
            }
            _ => {}
        }
        let conversation = &self.conversation_id;
        same("archive answer conversation_id", conversation, archived)?;
        match archived {
            Some(want) if self.ok && conversation.is_none() => {
                Err(format!("archive answer is missing conversation_id (expected {want:?})"))
            }
            _ => Ok(()),
        }
    }

    pub fn error_text(&self) -> &str {
        self.error.as_deref().filter(|err| !err.is_empty()).unwrap_or(&self.raw)
    }
}

/// A new request identifier and its file stem. The length before the project keeps `("a-b", "c")`
/// and `("a", "b-c")` apart.
pub fn new_request(kind: &str, project: &str, name: &str) -> (String, String) {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let (nanos, pid) = (since_epoch().as_nanos(), std::process::id());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let id = format!("{kind}-{nanos:x}-{pid:x}-{seq:x}");
    let stem = format!("p{}_{project}-{name}-{id}", project.len());
    (id, stem)
}

pub fn answer_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.answer.json"))
}

/// Write `stem.json` by renaming a hidden temporary file. Does not overwrite
/// an existing request.
pub fn write_request(dir: &Path, stem: &str, body: &Value) -> Result<PathBuf, String> {
    if stem.is_empty() || stem.starts_with('.') || stem.contains(['/', '\0']) {
        return Err(format!("refusing request stem {stem:?}"));
    }
    if dir.is_symlink() {
        return Err(format!("refusing symlink {}", dir.display()));
    }
    fs::create_dir_all(dir).map_err(cannot("create", dir))?;
    let path = dir.join(format!("{stem}.json"));
    if !path.exists() {
        let tmp = dir.join(format!(".{stem}.json.tmp.{}", std::process::id()));
        write_tmp(&tmp, format!("{body:#}").as_bytes())?;
        fs::rename(&tmp, &path).map_err(cannot("place", &path))?;
    }
    Ok(path)
}

fn parse_answer(raw: &str) -> Result<AgyAnswer, String> {
    let value: Value =
        serde_json::from_str(raw.trim()).map_err(|err| format!("answer is not JSON ({err}): {}", clip(raw)))?;
    let flag = |key: &str| value.get(key).and_then(Value::as_bool);
    let field = |key: &str| Some(value.get(key)?.as_str()?.to_string());
    Ok(AgyAnswer {
        ok: flag("ok").ok_or_else(|| format!("answer has no ok: {}", clip(raw)))?,
        request_id: field("request_id"),
        action: field("action"),
        project: field("project"),
        name: field("name"),
        title: field("title"),
        model: field("model"),
        conversation_id: field("conversation_id"),
        archived: flag("archived"),
        error: field("error"),
        raw: raw.trim().to_string(),
    })
}

/// Wait until the answer file exists and is complete. Does not write the request again.
/// A zero `timeout` reads it once.
pub fn wait_answer(path: &Path, timeout: Duration) -> Result<AgyAnswer, String> {
    let start = Instant::now();
    let mut problem = format!("no answer at {} after {}s", path.display(), timeout.as_secs());
    loop {
        if path.is_file() {
            let read = fs::read_to_string(path).map_err(cannot("read", path));
            match read.and_then(|raw| parse_answer(&raw)) {
                Ok(answer) => return Ok(answer),
                Err(err) => problem = err,
            }
        }
        if start.elapsed() >= timeout {
            return Err(problem);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_is_hidden_then_renamed_and_not_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |body| write_request(tmp.path(), "alpha-w1", &body).unwrap();
        let path = write(json!({"prompt": "hello"}));
        assert_eq!(path, tmp.path().join("alpha-w1.json"));
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        assert_eq!(write(json!({"project": "no"})), path);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\n  \"prompt\": \"hello\"\n}");
        let stem = |project, name| new_request("open", project, name).1;
        assert!(stem("a-b", "c").starts_with("p3_a-b-c-open-"));
        assert!(stem("a", "b-c").starts_with("p1_a-b-c-open-"));
    }

    #[test]
    fn answer_ok_false_is_printed_as_itself() {
        let ans = parse_answer(r#"{"ok":false,"error":"title mismatch"}"#).unwrap();
        assert!(!ans.ok);
        assert_eq!(ans.error_text(), "title mismatch");
        let good = parse_answer(r#"{"ok":true,"conversation_id":"c1","archived":true}"#).unwrap();
        assert_eq!(good.conversation_id.as_deref(), Some("c1"));
        assert_eq!(good.archived, Some(true));
    }
}
