//! JSON bodies for Grok Build agent-host methods.

use super::{normalize, RedactedOwnerId};
use crate::model::text;
use serde_json::{json, Value};
use std::path::Path;

const DEFAULT_EFFORT: &str = "high";
const DEFAULT_CONTEXT: &str = "256k";

pub fn create_body_with_owner(session_id: &str, owner: &RedactedOwnerId, folder: &str) -> Value {
    json!({
        "sessionId": session_id, "clientInstanceId": owner.expose(),
        "sessionOptions": { "workspacePaths": [folder] }
    })
}

pub fn full_permissions_body(session_id: &str, owner: &RedactedOwnerId) -> Value {
    json!({
        "sessionId": session_id, "clientInstanceId": owner.expose(),
        "permissions": {
            "allow": ["Mcp(molten-glass-none:none)"], "deny": ["Mcp(molten-glass-none:none)"],
            "approvalMode": 1, "readBoundary": 1,
            "userConfiguredPolicy": { "type": 1, "readBoundary": 1, "networkAccess": true }
        }
    })
}

pub fn permissions_accepted(resp: &Value) -> bool {
    resp["accepted"] == true
}

pub fn session_turn_failed(session: &Value) -> bool {
    field_str(session, "lastTurnOutcome", "last_turn_outcome").is_some_and(|outcome| {
        let outcome = outcome.to_ascii_uppercase();
        outcome.contains("FAILED") || outcome.contains("ERROR")
    })
}

/// Without a chosen model the app decides, and `ListSessions` tells which one it took.
pub fn send_body(session_id: &str, text: &str, model: Option<&ChosenModel>) -> Value {
    let mut body = json!({"sessionId": session_id, "text": text});
    if let Some(model) = model {
        let parameter = |(id, value): &(String, String)| json!({"id": id, "value": value});
        let parameters: Vec<Value> = model.parameters.iter().map(parameter).collect();
        body["requestedModel"] = json!({"modelId": model.model_id, "parameters": parameters});
    }
    body
}

pub fn list_sessions_body(include_archived: bool) -> Value {
    if include_archived {
        json!({"allWorkspaces": true, "includeArchived": true})
    } else {
        json!({"allWorkspaces": true})
    }
}

pub fn archive_body(session_id: &str) -> Value {
    json!({"sessionId": session_id, "archived": true})
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenModel {
    pub model_id: String,
    pub effort: String,
    pub parameters: Vec<(String, String)>,
}

/// Check explicit `--model` (or `ListModels.defaultModelId` when reported by the daemon) and
/// `--effort` against `ListModels` before anything is created. Never guesses a model name when
/// `--model` is omitted and `ListModels` reports no `defaultModelId`: returns `Ok(None)` so the
/// caller opens the session without `requestedModel` and reads the model the app reports on the
/// opened session.
pub fn choose_model(
    list: &Value,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Option<ChosenModel>, String> {
    let models = array(list, "models").ok_or("ListModels response has no models array")?;
    let default = text(field(list, "defaultModelId", "default_model_id"));
    let Some(want) = model.or(default) else {
        return match effort {
            Some(_) => {
                Err("ListModels reported no defaultModelId to validate --effort against; pass --model".into())
            }
            None => Ok(None),
        };
    };
    let id = |model| field_str(model, "modelId", "model_id");
    let found = models.iter().find(|m| id(m) == Some(want)).ok_or_else(|| {
        let ids: Vec<&str> = models.iter().filter_map(id).collect();
        format!("model {want:?} is not in ListModels ({})", ids.join(", "))
    })?;
    let efforts = parameter_values(found, "reasoning_effort")?;
    let effort = effort.unwrap_or(DEFAULT_EFFORT);
    if !efforts.contains(&effort) {
        let shown = efforts.join(", ");
        return Err(format!("effort {effort:?} is not a reasoning_effort of {want} ({shown})"));
    }
    // A parameter that the model has must offer the value we need.
    let ours = |id: &str, value: &str, missing: &str| match parameter_values(found, id) {
        Ok(values) if !values.contains(&value) => {
            Err(format!("model {want} has no {missing} ({})", values.join(", ")))
        }
        values => Ok(values.ok().map(|_| (id.to_string(), value.to_string()))),
    };
    let context = ours("context", DEFAULT_CONTEXT, &format!("context {DEFAULT_CONTEXT}"))?;
    let fast = ours("fast", "false", "fast=false")?;
    let chosen_effort = Some(("reasoning_effort".to_string(), effort.to_string()));
    Ok(Some(ChosenModel {
        model_id: want.to_string(),
        effort: effort.to_string(),
        parameters: [context, chosen_effort, fast].into_iter().flatten().collect(),
    }))
}

fn parameter_values<'a>(model: &'a Value, id: &str) -> Result<Vec<&'a str>, String> {
    let options = array(model, "parameters")
        .ok_or_else(|| format!("model has no parameters array (looking for {id})"))?
        .iter()
        .find(|parameter| parameter["id"] == id)
        .ok_or_else(|| format!("model has no parameter {id}"))?;
    let options = array(options, "options").ok_or_else(|| format!("parameter {id} has no options array"))?;
    let values: Vec<&str> = options.iter().filter_map(|o| o["value"].as_str()).collect();
    if values.is_empty() {
        return Err(format!("parameter {id} has no option values"));
    }
    Ok(values)
}

pub fn require_turn_id(body: &Value) -> Result<(), String> {
    match field_str(body, "turnId", "turn_id") {
        None | Some("") => Err("SendMessage response has no turnId".into()),
        Some(_) => Ok(()),
    }
}

/// Our session only. The error does not include any other session.
pub fn our_session<'a>(list: &'a Value, session_id: &str) -> Result<&'a Value, String> {
    array(list, "sessions")
        .ok_or("ListSessions response has no sessions array")?
        .iter()
        .find(|s| field_str(s, "sessionId", "session_id") == Some(session_id))
        .ok_or_else(|| format!("session {session_id} is not in ListSessions"))
}

pub fn reported_session_model(session: &Value) -> Option<&str> {
    let requested =
        field(session, "requestedModel", "requested_model").and_then(|model| field(model, "modelId", "model_id"));
    let reported = field(session, "modelId", "model_id");
    text(requested.filter(|model| model.is_string()).or(reported))
}

pub fn require_match(session: &Value, folder: &str, title: &str, model: &str) -> Result<(), String> {
    let paths = field(&session["workspace"], "workspacePaths", "workspace_paths")
        .and_then(Value::as_array)
        .ok_or("session has no workspace.workspacePaths")?;
    let paths: Vec<&str> = paths.iter().filter_map(Value::as_str).collect();
    let wanted = normalize(Path::new(folder));
    if !paths.iter().any(|path| normalize(Path::new(path)) == wanted) {
        let wanted = wanted.display();
        return Err(format!("session folder {paths:?} does not match {wanted}"));
    }
    let got_title = session["title"].as_str().unwrap_or("");
    if got_title != title {
        return Err(format!("session title {got_title:?} != {title:?}"));
    }
    let got_model = reported_session_model(session).unwrap_or("");
    if got_model != model {
        return Err(format!("session model {got_model:?} != {model:?}"));
    }
    Ok(())
}

pub fn status_is_running(status: &str) -> bool {
    let token = status.rsplit(['_', '.']).next().unwrap_or(status);
    token.eq_ignore_ascii_case("RUNNING")
}

pub fn session_status(session: &Value) -> Result<&str, String> {
    match session["status"].as_str() {
        None | Some("") => Err("session has no status".into()),
        Some(status) => Ok(status),
    }
}

pub fn archived_at_ms(session: &Value) -> Result<u64, String> {
    let marks = session.get("marks").ok_or("session has no marks")?;
    let value = field(marks, "archivedAtMs", "archived_at_ms").ok_or("session has no marks.archivedAtMs")?;
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .ok_or_else(|| "marks.archivedAtMs is not a number".into())
}

fn array<'a>(value: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    value.get(key)?.as_array()
}

pub(super) fn field<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    value.get(camel).or_else(|| value.get(snake))
}

pub(super) fn field_str<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    field(value, camel, snake)?.as_str()
}
