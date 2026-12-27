//! Open and fork Antigravity worker conversations from request files.
use super::archive::*;
use super::bridges::*;
use super::*;
use std::io::Write as _;

/// Answer every waiting request. True asks for another look at a half-written one.
pub(super) async fn process_pending_requests(
    cfg: &OpenerConfig,
    known_agy_sessions: &mut BTreeSet<String>,
    retried_partial: &mut BTreeSet<PathBuf>,
) -> bool {
    let mut schedule_partial_retry = false;
    let entries = fs::read_dir(&cfg.requests_dir).into_iter().flatten();
    let mut req_paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    req_paths.sort();
    for req_path in req_paths {
        let paths = answer_path_for_request(&req_path).zip(claim_path_for_request(&req_path));
        let Some((answer_path, claim_path)) = paths else {
            continue;
        };
        let meta = fs::symlink_metadata(&req_path).ok();
        let Some(meta) = meta.filter(|meta| meta.is_file() && !answer_path.exists()) else {
            continue;
        };
        let publish = |answer: &OpenAnswer| {
            if let Err(err) = write_answer_atomic(&answer_path, answer, &cfg.csrf_token) {
                let path = answer_path.display();
                cfg.report(format_args!("failed writing answer '{path}': {err}"));
            }
        };
        if meta.len() > MAX_REQUEST_FILE_BYTES {
            let error = format!("request file exceeds {MAX_REQUEST_FILE_BYTES} byte limit");
            publish(&OpenAnswer::error_for(None, error));
            continue;
        }
        // The error comes with whether the file may still be being written.
        let parsed = match fs::read_to_string(&req_path) {
            Ok(raw) => serde_json::from_str::<Value>(&raw).map_err(|err| {
                let partial = raw.trim().is_empty() || err.is_eof();
                (format!("invalid request JSON: {err}"), partial)
            }),
            Err(err) => Err((format!("cannot read request JSON: {err}"), false)),
        };
        let answer = match parsed {
            Ok(doc) => answer_request(cfg, doc, &claim_path, known_agy_sessions).await,
            Err(_) if claim_path.exists() => Some(orphan_claim_answer(None, &claim_path)),
            Err((_, true)) if retried_partial.insert(req_path.clone()) => {
                schedule_partial_retry = true;
                continue;
            }
            Err((error, _)) => Some(OpenAnswer::error_for(None, error)),
        };
        retried_partial.remove(&req_path);
        if let Some(answer) = &answer {
            publish(answer);
        }
    }
    schedule_partial_retry
}

/// `None`: the claim file could not be created (e.g. unwritable directory), nothing was opened.
async fn answer_request(
    cfg: &OpenerConfig,
    doc: Value,
    claim_path: &Path,
    known_agy_sessions: &mut BTreeSet<String>,
) -> Option<OpenAnswer> {
    match doc["action"].as_str() {
        // Archive requests never create or consult a claim file (idempotent on retry).
        Some("archive") => {
            return Some(match serde_json::from_value::<ArchiveRequest>(doc) {
                Ok(req) => handle_single_archive_request(cfg, &req).await,
                Err(err) => OpenAnswer {
                    action: Some("archive".to_string()),
                    error: Some(format!("invalid archive request JSON: {err}")),
                    ..OpenAnswer::default()
                },
            });
        }
        Some("open") => {}
        None if doc["action"].is_null() => {}
        _ => {
            let action = &doc["action"];
            let error = format!("unsupported action {action}: only 'archive' or omitted/'open' are supported");
            return Some(OpenAnswer::error_for(None, error));
        }
    }
    let req = serde_json::from_value::<OpenRequest>(doc);
    // If a prior attempt or run already created `<stem>.claim` without `<stem>.answer.json`,
    // never call CreateConversation a second time.
    if claim_path.exists() {
        return Some(orphan_claim_answer(req.as_ref().ok(), claim_path));
    }
    let answer = match req {
        Ok(req) => handle_single_open_request(cfg, &req, claim_path).await?,
        Err(err) => OpenAnswer::error_for(None, format!("invalid request JSON: {err}")),
    };
    known_agy_sessions.extend(answer.conversation_id.clone());
    Some(answer)
}

async fn handle_single_open_request(
    cfg: &OpenerConfig,
    req: &OpenRequest,
    claim_path: &Path,
) -> Option<OpenAnswer> {
    let refuse = |why: &str| Some(OpenAnswer::error_for(Some(req), why.to_string()));
    let (project, worker) = (req.project.trim(), req.name.trim());
    if project.is_empty() || worker.is_empty() {
        return refuse("request fields 'project' and 'name' must be non-empty");
    }
    if project.contains(['/', '\0']) || worker.contains(['/', '\0']) {
        return refuse("request fields 'project' and 'name' must not contain '/' or NUL");
    }
    let model = trimmed(req.model.as_deref());
    let fork_from = trimmed(req.fork_from.as_deref());
    if let Some(source) = fork_from {
        if source.contains(['/', '\0']) || source.chars().any(char::is_whitespace) {
            return refuse("'fork_from' is not a conversation id");
        }
        if model.is_some() {
            return refuse("a fork keeps the model of its source; leave 'model' out");
        }
    }

    let label = trimmed(req.label.as_deref()).unwrap_or(project);
    let settings = crate::config::load_worker_settings_from_path(&cfg.courier_config).unwrap_or_default();
    // The title is made from the job only when none is given.
    let job = req.job.as_deref();
    let job = job.filter(|job| req.title.is_none() && !job.trim().is_empty());
    // When `model` is omitted too, we must open first, observe the model Antigravity actually
    // reports, and rename via UpdateConversation.
    let late_title_job = job.filter(|_| model.is_none());
    let title = match (job, model) {
        (Some(job), None) => crate::config::validate_worker_title_job(job).and_then(|()| {
            let temp = format!("{label}｜{}", job.trim());
            resolve_conversation_title(project, worker, Some(&temp))
        }),
        (Some(job), Some(model)) => settings.format_conversation_title(label, job, model),
        (None, _) => resolve_conversation_title(project, worker, req.title.as_deref()),
    };
    let title = match title {
        Ok(title) => title,
        Err(why) => return refuse(&why),
    };
    let matched = find_project_for_folder(&cfg.projects_dir, &req.folder, Some(project), None);
    let project_id = match matched {
        Ok(matched) => matched.id,
        Err(err) => return refuse(&err.to_string()),
    };
    // Create exclusive `<stem>.claim` (`create_new`) BEFORE calling CreateConversation.
    let mut claim = match fs::File::create_new(claim_path) {
        Ok(claim) => claim,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Some(orphan_claim_answer(Some(req), claim_path));
        }
        Err(e) => {
            let path = claim_path.display();
            cfg.report(format_args!("cannot create claim '{path}': {e}; opening nothing"));
            return None;
        }
    };
    let record = json!({
        "request_id": req.request_id, "project": project, "name": worker, "title": title,
        "project_id": project_id, "pid": std::process::id(),
    });
    let written = claim.write_all(format!("{record}\n").as_bytes());
    if let Err(e) = written.and_then(|()| claim.sync_all()) {
        let path = claim_path.display();
        cfg.report(format_args!("failed syncing claim '{path}': {e}; opening nothing"));
        return None;
    }

    let opened = match fork_from {
        Some(source) => cfg.fork_conversation(source, &project_id, req.fork_at_step).await,
        None => cfg.create_conversation(&project_id, &title, model, &req.prompt).await,
    };
    let mut answer = OpenAnswer {
        request_id: req.request_id.clone(),
        project: Some(project.into()),
        name: Some(worker.into()),
        title: Some(title.clone()),
        project_id: Some(project_id),
        model: model.map(str::to_string),
        ..OpenAnswer::default()
    };
    let (id, reported_model) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            answer.error = Some(err.to_string());
            return Some(answer);
        }
    };
    answer.model = answer.model.or(reported_model);
    let finish = async {
        let mut title = title;
        if let Some(job) = late_title_job {
            if answer.model.is_none() {
                answer.model = cfg.wait_for_reported_model(&id).await;
            }
            let model = answer
                .model
                .as_deref()
                .ok_or("Antigravity did not report the opened conversation's model in response or transcript")?;
            title = settings.format_conversation_title(label, job, model)?;
            answer.title = Some(title.clone());
        }
        if late_title_job.is_some() || fork_from.is_some() {
            let renamed = cfg.annotate(&id, json!({ "title": title })).await;
            renamed.map_err(|e| e.to_string())?;
        }
        if fork_from.is_some() && !req.prompt.trim().is_empty() {
            let sent = cfg.send_first_message(&id, &req.prompt).await;
            sent.map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(())
    };
    let Err(error) = finish.await else {
        answer.ok = true;
        answer.conversation_id = Some(id);
        return Some(answer);
    };
    let archived = cfg.annotate(&id, json!({ "archived": true })).await;
    answer.error = Some(match archived {
        Err(e) => format!("{error}; failed to archive '{id}': {e}"),
        Ok(()) if fork_from.is_some() => format!("fork '{id}' was made, then archived: {error}"),
        Ok(()) => error,
    });
    Some(answer)
}
