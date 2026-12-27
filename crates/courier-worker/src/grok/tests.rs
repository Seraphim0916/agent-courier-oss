use super::*;
use serde_json::json;

#[test]
fn choose_model_checks_effort_before_any_create_body() {
    let models = json!([{"modelId": "grok-4.7", "parameters": [
        {"id": "context", "options": [{"value": "256k"}, {"value": "500k"}]},
        {"id": "reasoning_effort", "options": [
            {"value": "low"}, {"value": "medium"}, {"value": "high"}, {"value": "xhigh"}
        ]},
        {"id": "fast", "options": [{"value": "false"}]}
    ]}]);
    let list = json!({"defaultModelId": "grok-4.7", "models": models});
    let chosen = choose_model(&list, None, Some("high")).unwrap().unwrap();
    assert_eq!(chosen.model_id, "grok-4.7");
    let expected = [("context", "256k"), ("reasoning_effort", "high"), ("fast", "false")];
    let expected = expected.map(|(id, value)| (id.to_string(), value.to_string()));
    assert_eq!(chosen.parameters, expected);
    let no_default = json!({ "models": models });
    assert!(choose_model(&no_default, None, None).unwrap().is_none());
    assert!(choose_model(&no_default, None, Some("high")).is_err());
    for (model, effort, why) in
        [("grok-4.7", Some("none"), "reasoning_effort"), ("other", None, "not in ListModels")]
    {
        let err = choose_model(&list, Some(model), effort).unwrap_err();
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn messages_match_the_proven_shapes_and_never_delete() {
    let owner = RedactedOwnerId::new("owner-1");
    assert_eq!(
        create_body_with_owner("abc", &owner, "/proj"),
        json!({
            "sessionId": "abc", "clientInstanceId": "owner-1",
            "sessionOptions": {"workspacePaths": ["/proj"]}
        })
    );
    let model = ChosenModel {
        model_id: "grok-4.7".into(),
        effort: "high".into(),
        parameters: vec![("reasoning_effort".into(), "high".into())],
    };
    let parameters = json!([{"id": "reasoning_effort", "value": "high"}]);
    assert_eq!(
        send_body("abc", "hello", Some(&model))["requestedModel"],
        json!({"modelId": "grok-4.7", "parameters": parameters})
    );
    assert_eq!(archive_body("abc"), json!({"sessionId": "abc", "archived": true}));
    assert_eq!(list_sessions_body(true)["includeArchived"], true);
    let err = curl_post(Path::new("/no/such/socket"), "DeleteSession", &json!({})).unwrap_err();
    assert!(err.contains("refusing DeleteSession"));
}

#[test]
fn read_back_compares_only_our_session() {
    let title = "alpha · w1 (Grok)";
    let list = json!({"sessions": [
        {
            "sessionId": "other", "title": "SECRET OTHER TITLE",
            "status": "AGENT_HOST_SESSION_STATUS_IDLE",
            "workspace": {"workspacePaths": ["/secret"]},
            "requestedModel": {"modelId": "grok-4.7"}
        },
        {
            "sessionId": "ours", "title": title, "status": "RUNNING",
            "workspace": {"workspacePaths": ["/proj"]},
            "requestedModel": {"modelId": "grok-4.7"},
            "marks": {"archivedAtMs": 9}
        }
    ]});
    let session = our_session(&list, "ours").unwrap();
    require_match(session, "/proj", title, "grok-4.7").unwrap();
    assert!(status_is_running(session_status(session).unwrap()));
    assert!(!status_is_running("AGENT_HOST_SESSION_STATUS_IDLE"));
    assert!(!status_is_running("AWAITING_INPUT"));
    assert_eq!(archived_at_ms(session).unwrap(), 9);
    let missing = our_session(&list, "gone").unwrap_err();
    let bad = require_match(session, "/other", title, "grok-4.7").unwrap_err();
    assert!(!missing.contains("SECRET") && !bad.contains("SECRET"), "{missing} {bad}");
}

#[test]
fn sidebar_match_is_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, sidebar) = (tmp.path().join("proj"), tmp.path().join("sidebar-state.json"));
    std::fs::create_dir_all(&folder).unwrap();
    let state = json!({"workspaces": [{"path": folder, "lastUsedAtMs": 1}]}).to_string();
    std::fs::write(&sidebar, &state).unwrap();
    folder_known(&sidebar, &folder).unwrap();
    let err = folder_known(&sidebar, &tmp.path().join("missing")).unwrap_err();
    assert!(err.contains("open the folder once in Grok Build"), "{err}");
    assert_eq!(std::fs::read_to_string(&sidebar).unwrap(), state);
}
