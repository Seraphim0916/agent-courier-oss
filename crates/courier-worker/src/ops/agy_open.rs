//! Open or fork an Antigravity worker through the opener request folder.

use super::*;
use crate::agy::{self, AgyAnswer};
use serde_json::json;
use std::time::Duration;

/// `fork_from`: a conversation id, or the name of an Antigravity worker of this project.
pub fn cmd_open_agy_from(
    env: &Env,
    project: &str,
    name: &str,
    job_text: &str,
    model: Option<&str>,
    fork_from: Option<&str>,
    courier: &mut dyn CourierClient,
) -> Result<String, StepError> {
    if fork_from.is_some() && model.is_some() {
        return Err(fail("model", "a fork keeps the model of its source; leave --model out"));
    }
    validate_open(name, job_text, model, None)?;
    let (mut titles, folder) = open_project(env, project, job_text)?;
    let source = match fork_from.map(str::trim).filter(|s| !s.is_empty()) {
        Some(given) => {
            validate_session(given).step("fork-from")?;
            load_progress(&progress_path(&env.mail_root, project, given))
                .step("fork-from")?
                .filter(|p| p.vendor == "antigravity" && !p.session_id.is_empty())
                .map_or_else(|| given.to_string(), |p| p.session_id)
        }
        None => String::new(),
    };
    let mut progress = begin_open(env, project, name, "antigravity", &mut titles, folder)?;
    if !progress.agy_sent {
        fill(&mut progress.fork_from, &source);
    }
    fill(&mut progress.model, model.unwrap_or(""));
    fill_title(&titles, &mut progress)?;

    let stem = match progress.agy_open_stem.as_str() {
        "" => format!("{project}-{name}"),
        stem => stem.to_string(),
    };
    let file = agy::answer_path(&env.agy_requests, &stem);
    let check = |answer: AgyAnswer, request_id: &str| {
        let request_id = given(request_id);
        answer.verify_match(request_id.as_deref(), project, name, None).step("answer")?;
        Ok::<_, StepError>(answer)
    };
    let answered = file.is_file();
    let earlier = if progress.agy_sent {
        let limit = if answered { 0 } else { env.agy_wait_secs };
        let answer = agy::wait_answer(&file, Duration::from_secs(limit)).step("answer")?;
        Some(check(answer, &progress.agy_open_request_id)?)
    } else {
        None
    };
    let answer = match earlier {
        // A refusal that was there before is asked again; one that came just now is reported.
        Some(answer) if answer.ok || !answered => answer,
        _ => {
            let answer = send_request(env, &mut progress, &titles.project_label)?;
            check(answer, &progress.agy_open_request_id)?
        }
    };
    if !answer.ok {
        let _ = save(env, &progress);
        return Err(fail("answer", answer.error_text()));
    }
    let told = |value: &Option<String>| given(value.as_deref().unwrap_or("").trim());
    if progress.model.is_empty() {
        progress.model = told(&answer.model).ok_or_else(|| {
            let message = "Antigravity opener answer reported no model for the opened conversation";
            fail("model", message)
        })?;
    }
    if let Some(title) = told(&answer.title) {
        progress.title = title;
    }
    fill_title(&titles, &mut progress)?;
    let session = answer
        .conversation_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| fail("answer", format!("ok answer has no conversation_id: {}", answer.raw)))?;
    validate_session(&session).step("session")?;
    bind_session(&mut progress, &session)?;
    prepare_mailbox(env, &mut progress)?;
    finish_registration(env, &mut progress, courier)?;
    progress.introduced = true;
    persist(env, &progress)?;
    Ok(progress.session_id)
}

fn send_request(env: &Env, progress: &mut Progress, project_label: &str) -> Result<AgyAnswer, StepError> {
    let (request_id, stem) = agy::new_request("open", &progress.project, &progress.name);
    let mut body = json!({
        "request_id": request_id, "project": progress.project, "label": project_label,
        "job": progress.job, "name": progress.name, "folder": progress.folder,
        "prompt": intro_text("Antigravity", progress),
    });
    if !progress.title.is_empty() {
        body["title"] = json!(progress.title);
    }
    if !progress.model.is_empty() {
        body["model"] = json!(progress.model);
    }
    if !progress.fork_from.is_empty() {
        body["fork_from"] = json!(progress.fork_from);
        body["prompt"] = json!(format!(
            "This conversation is a fork: you know what was said before, but your role is new. \
             The task that was running before is not yours.\n{}",
            intro_text("Antigravity", progress)
        ));
    }
    agy::write_request(&env.agy_requests, &stem, &body).step("request")?;
    progress.agy_sent = true;
    progress.agy_open_stem = stem.clone();
    progress.agy_open_request_id = request_id;
    save(env, progress)?;
    let file = agy::answer_path(&env.agy_requests, &stem);
    agy::wait_answer(&file, Duration::from_secs(env.agy_wait_secs)).step("answer")
}
