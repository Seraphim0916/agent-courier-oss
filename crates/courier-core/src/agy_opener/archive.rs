//! Archive a worker conversation after the title matches.
use super::*;

pub(super) async fn handle_single_archive_request(cfg: &OpenerConfig, req: &ArchiveRequest) -> OpenAnswer {
    let given = |text: &str| trimmed(Some(text)).map(str::to_string);
    let mut answer = OpenAnswer {
        request_id: req.request_id.clone(),
        action: Some("archive".to_string()),
        project: given(&req.project),
        name: given(&req.name),
        conversation_id: given(&req.conversation_id),
        ..OpenAnswer::default()
    };
    match archive(cfg, req, &mut answer).await {
        Ok(()) => answer.ok = true,
        Err(err) => answer.error = Some(err.to_string()),
    }
    answer
}

/// Fills the answer with what is known so far, also when it then fails.
async fn archive(cfg: &OpenerConfig, req: &ArchiveRequest, answer: &mut OpenAnswer) -> Result<()> {
    let (project, worker) = (req.project.trim(), req.name.trim());
    let id = req.conversation_id.trim();
    if [project, worker, id].contains(&"") {
        bail!("archive request fields 'project', 'name', and 'conversation_id' must be non-empty");
    }
    if [project, worker, id].iter().any(|s| s.contains(['/', '\0'])) || id.chars().any(char::is_whitespace) {
        bail!("archive request fields contain forbidden path, NUL, or whitespace characters");
    }
    let expected =
        resolve_conversation_title(project, worker, req.title.as_deref()).map_err(anyhow::Error::msg)?;
    answer.title = Some(expected.clone());
    let before = cfg.conversation(id).await?;
    answer.project_id = before.project_id;
    if before.title != expected {
        answer.archived = Some(before.archived);
        bail!(
            "refusing to archive conversation '{id}': actual title '{}' does not match expected '{expected}'",
            before.title
        );
    }
    if !before.archived {
        cfg.annotate(id, json!({ "archived": true })).await?;
        let after = cfg
            .conversation(id)
            .await
            .map_err(|err| anyhow!("read-back GetConversation after UpdateConversation failed: {err}"))?;
        answer.project_id = after.project_id.or(answer.project_id.take());
        answer.archived = Some(after.archived);
        if !after.archived || after.title != expected {
            bail!("read-back after UpdateConversation did not confirm annotations.archived=true");
        }
    }
    answer.archived = Some(true);
    Ok(())
}
