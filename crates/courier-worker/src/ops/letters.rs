//! Send a letter and list worker rows.

use super::grok_open::tool_opened_sessions;
use super::*;
use crate::grok;
use crate::mail::{send_letter, Party};
use crate::model::WORKERS_HEADER;

/// Re-push full permissions before delivering mail ONLY when the recipient is a Grok worker
/// created by `worker open` itself (`vendor == "grok" && kind == "open"`). Never touches
/// conversations registered via `add` or any other vendor.
pub fn cmd_send_with_grok(
    env: &Env,
    from: &str,
    to: &str,
    file: &Path,
    client: &mut dyn GrokClient,
) -> Result<PathBuf, StepError> {
    let projects = load_projects(&env.projects_file).step("project")?;
    let party = Party::parse(to).step("send")?;
    let path = progress_path(&env.mail_root, &party.project, party.mailbox_name());
    if let Some(p) = load_progress(&path).step("row")? {
        let ours = p.vendor == "grok" && p.kind == "open" && !p.session_id.is_empty();
        if ours && !p.closed && !p.closing {
            grok::require_socket(&env.grok_socket).step("socket")?;
            refresh_permissions(env, &p.session_id, client).step("permissions")?;
        }
    }
    send_letter(env, &projects, from, to, file).step("send")
}

/// Tries every window that may own the session until one is accepted.
fn refresh_permissions(env: &Env, session_id: &str, client: &mut dyn GrokClient) -> Result<(), String> {
    let owners = grok::read_exec_config_owners(&env.grok_db)?;
    let redact = |err: String| grok::redact_owner_ids(&owners, &err);
    let list = client.post("ListSessions", &grok::list_sessions_body(false)).ok();
    let by_tool = tool_opened_sessions(&env.mail_root);
    let windows =
        grok::resolve_repush_owners_for_session(&owners, session_id, list.as_ref(), &by_tool).map_err(redact)?;
    let mut refused = String::new();
    for window in &windows {
        let body = grok::full_permissions_body(session_id, window);
        refused = match client.post("PushAgentHostSessionPermissions", &body) {
            Ok(answer) if grok::permissions_accepted(&answer) => return Ok(()),
            Ok(_) => "Grok Build did not accept session permission refresh before send".into(),
            Err(err) => redact(err),
        };
    }
    Err(refused)
}

pub fn cmd_list(env: &Env, project: Option<&str>) -> Result<String, StepError> {
    let projects = load_projects(&env.projects_file).step("project")?;
    let selected = match project {
        Some(name) => vec![require_on(&projects, name).step("project")?],
        None => projects.iter().filter(|p| p.state == "on").collect(),
    };
    let mut lines = vec![format!("project\t{WORKERS_HEADER}")];
    for project in selected {
        for row in read_roster(&env.mail_root, &project.name).step("row")? {
            lines.push(format!("{}\t{}", project.name, row.to_line()));
        }
    }
    Ok(lines.join("\n"))
}
