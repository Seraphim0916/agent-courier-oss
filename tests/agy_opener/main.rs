//! `bridge agy-opener`: opens, forks and archives Antigravity conversations on request files.

mod bridges;

use courier_core::agy_opener::{find_project_for_folder, OpenAnswer};
use courier_testkit::agy::{transcript, Conversation, LanguageServer, PROJECT};
use courier_testkit::{wait_until, write, Daemon, Lab, LIMIT};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::thread::sleep;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_agent-courier");
const TOKEN: &str = "TOP_SECRET_CSRF_TOKEN_DO_NOT_LEAK_777";
const OPENER: &str = "bridge agy-opener --requests @/requests --projects-dir @/projects \
                      --transcript-root @/brain --conversations-dir @/conversations";

fn project(lab: &Lab, id: &str, resource: Value) {
    let resources = json!({"resources":[resource]});
    let project = json!({"id":id, "name":"alpha", "projectResources":resources});
    write(lab.path(&format!("projects/{id}.json")), project.to_string(), 0o600);
}

/// A home where Antigravity knows the project `alpha` in `@/alpha`.
fn home() -> Lab {
    let lab = Lab::new(BIN);
    for folder in ["requests", "alpha", "brain", "conversations"] {
        fs::create_dir(lab.path(folder)).unwrap();
    }
    let folder = json!({"folderUri":format!("file://{}", lab.path("alpha").display())});
    project(&lab, PROJECT, json!({"gitFolder":folder}));
    lab.configure("");
    lab
}

fn start(lab: &Lab, server: &LanguageServer, args: &str) -> Daemon {
    let mut command = lab.command(args);
    command.env("ANTIGRAVITY_LS_ADDRESS", &server.address);
    command.env("ANTIGRAVITY_CSRF_TOKEN", TOKEN);
    command.env("PROJECT_AGY_OPENER_PROJECTS_DIR", lab.path("projects"));
    command.env("PROJECT_AGY_OPENER_CONVERSATIONS_DIR", lab.path("conversations"));
    command.env("PROJECT_AGY_OPENER_MODEL_WAIT_MS", "8000");
    Daemon::spawn(&mut command, &lab.path("log"))
}

fn post(lab: &Lab, stem: &str, request: &Value) {
    let draft = write(lab.path(&format!("requests/.{stem}")), request.to_string(), 0o600);
    fs::rename(draft, lab.path(&format!("requests/{stem}.json"))).unwrap();
}

/// Asks for a conversation of worker `stem`; `fields` are added to the usual ones.
fn post_open(lab: &Lab, stem: &str, fields: Value) {
    let mut request = json!({"project":"alpha", "folder":lab.path("alpha"), "name":stem, "prompt":"Start."});
    let fields = fields.as_object().unwrap().clone();
    request.as_object_mut().unwrap().extend(fields);
    post(lab, stem, &request);
}

fn answer(lab: &Lab, stem: &str) -> OpenAnswer {
    let name = format!("requests/{stem}.answer.json");
    lab.wait_for_file(&name);
    let answer = lab.read(&name);
    assert!(!answer.contains(TOKEN), "{answer}");
    serde_json::from_str(&answer).unwrap()
}

fn open(lab: &Lab, stem: &str, fields: Value) -> OpenAnswer {
    post_open(lab, stem, fields);
    answer(lab, stem)
}

/// Nothing was opened for sure; the answer sends the caller to look for the title.
fn sends_to_look(answer: &OpenAnswer, title: &str) {
    let error = answer.error.as_deref().unwrap();
    assert!(!answer.ok && error.contains(title));
    assert!(error.to_lowercase().contains("look"), "{error}");
}

fn chmod(lab: &Lab, name: &str, mode: u32) {
    fs::set_permissions(lab.path(name), fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_folder_finds_its_project() {
    let lab = Lab::new(BIN);
    let uri = |folder: &str| json!({"folderUri":format!("file://{}", lab.path(folder).display())});
    for folder in ["work/demo-app", "work/alpha", "My Projects/docs"] {
        fs::create_dir_all(lab.path(folder)).unwrap();
    }
    project(&lab, "direct", uri("work/demo-app"));
    project(&lab, "git", json!({"gitFolder":uri("work/alpha")}));
    project(&lab, "spaced", uri("My%20Projects/docs"));
    let sidecar = json!({"id":"999", "name":"watcher", "projectResources":{}, "sidecar":{}});
    write(lab.path("projects/sidecar.json"), sidecar.to_string(), 0o600);
    let (projects, home) = (lab.path("projects"), lab.path(""));
    let find = |folder: &str, name| find_project_for_folder(&projects, folder, name, Some(&home));
    let alpha = lab.path("work/alpha");
    for (folder, name, id) in [
        ("~/work/demo-app/", Some("demo-app"), "direct"),
        (alpha.to_str().unwrap(), Some("alpha"), "git"),
        ("~/My Projects/docs", None, "spaced"),
    ] {
        assert_eq!(find(folder, name).unwrap().id, id);
    }
    let error = find("~/work/never-opened", None).unwrap_err().to_string();
    assert!(error.contains("open this folder once in Antigravity"), "{error}");
    assert!(error.contains("creates no project"), "{error}");
    assert_eq!(fs::read_dir(projects).unwrap().count(), 4);
}

#[test]
fn a_session_bridge_needs_a_target_and_the_opener_takes_none() {
    let lab = home();
    assert_eq!(lab.run("bridge agy-sidecar").code, 2);
    let opener = "bridge --target alpha.w1 agy-opener --requests @/requests";
    assert_eq!(lab.run(opener).code, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_file_opens_a_conversation_and_never_a_project() {
    let (lab, server) = (home(), LanguageServer::start().await);
    let mut opener = start(&lab, &server, OPENER);
    sleep(Duration::from_millis(300));
    let fields = json!({"model":"gemini-4-carbon-high", "prompt":"You are alpha worker w1."});
    let opened = open(&lab, "w1", fields);
    let title = "alpha · w1 (Antigravity)";
    assert!(opened.ok, "{opened:?}");
    assert_eq!(opened.project_id.as_deref(), Some(PROJECT));
    let id = "aaaaaaaa-1111-4111-8111-000000000001";
    assert_eq!(opened.conversation_id.as_deref(), Some(id));
    assert_eq!(opened.title.as_deref(), Some(title));

    let missing = open(&lab, "w2", json!({"folder":lab.path("not-in-agy"), "model":"flash_lite"}));
    assert!(!missing.ok);
    let error = missing.error.unwrap();
    assert!(error.contains("open this folder once in Antigravity"), "{error}");
    assert_eq!(fs::read_dir(lab.path("projects")).unwrap().count(), 1);

    let calls = server.take_calls();
    assert_eq!(calls.len(), 1);
    let line = "POST /product.v1.ConversationService/CreateConversation HTTP/1.1\r\n";
    assert!(calls[0].head.starts_with(line), "{}", calls[0].head);
    assert_eq!(calls[0].header("connect-protocol-version"), Some("1"));
    assert_eq!(calls[0].header("x-antigravity-csrf-token"), Some(TOKEN));
    let body = &calls[0].body;
    assert_eq!((&body["title"], &body["model"]), (&json!(title), &json!("gemini-4-carbon-high")));
    assert_eq!(body["prompt"], json!([{"text":"You are alpha worker w1."}]));

    server.state().broken = true;
    assert!(!open(&lab, "w3", json!({"model":"flash_lite"})).ok);
    assert!(opener.stop().success());
    assert!(!lab.read("log").contains(TOKEN));
}

/// Without `--requests` the opener watches a folder in the home, and `projects` of Antigravity.
#[tokio::test(flavor = "multi_thread")]
async fn the_opener_has_default_folders() {
    let (lab, server) = (home(), LanguageServer::start().await);
    fs::create_dir_all(lab.path(".gemini/config")).unwrap();
    fs::rename(lab.path("projects"), lab.path(".gemini/config/projects")).unwrap();
    let mut command = lab.command("bridge agy-opener");
    command.env("ANTIGRAVITY_LS_ADDRESS", &server.address);
    command.env("ANTIGRAVITY_CSRF_TOKEN", TOKEN);
    let _opener = Daemon::spawn(&mut command, &lab.path("log"));
    let requests = ".local/state/project-worker/agy-requests";
    lab.wait_for_file(requests);
    fs::remove_dir(lab.path("requests")).unwrap();
    std::os::unix::fs::symlink(lab.path(requests), lab.path("requests")).unwrap();
    let opened = open(&lab, "w1", json!({"model":"flash"}));
    assert!(opened.ok, "{opened:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_does_not_open_a_second_conversation() {
    let (lab, server) = (home(), LanguageServer::start().await);
    server.state().opening_takes = Duration::from_millis(600);
    let _opener = start(&lab, &server, OPENER);
    post_open(&lab, "once", json!({"model":"flash"}));
    assert!(wait_until(LIMIT, || lab.path("requests/once.claim").exists()));
    chmod(&lab, "requests", 0o555);
    let opened = wait_until(LIMIT, || !server.state().conversations.is_empty());
    sleep(Duration::from_millis(250));
    let answered = lab.path("requests/once.answer.json").exists();
    chmod(&lab, "requests", 0o755);
    assert!(opened && !answered);
    write(lab.path("requests/.poke"), "wake", 0o600);
    sends_to_look(&answer(&lab, "once"), "alpha · once (Antigravity)");
    sleep(Duration::from_millis(200));
    assert_eq!(server.take_calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_comes_before_the_call_and_outlives_its_process() {
    let (lab, server) = (home(), LanguageServer::start().await);
    write(lab.path("requests/orphan.claim"), "claimed by a run that ended", 0o600);
    post_open(&lab, "orphan", json!({"model":"flash"}));
    let mut opener = start(&lab, &server, OPENER);
    sends_to_look(&answer(&lab, "orphan"), "alpha · orphan (Antigravity)");
    sleep(Duration::from_millis(200));
    assert!(!lab.path("requests/orphan.claim.answer.json").exists());
    opener.stop();

    // Where no claim can be made, nothing is opened.
    post_open(&lab, "read-only", json!({"model":"flash"}));
    chmod(&lab, "requests", 0o555);
    let mut opener = start(&lab, &server, OPENER);
    sleep(Duration::from_millis(500));
    opener.stop();
    chmod(&lab, "requests", 0o755);
    assert!(server.take_calls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_given_title_is_used_as_it_is_or_refused() {
    let (lab, server) = (home(), LanguageServer::start().await);
    let _opener = start(&lab, &server, OPENER);
    let (longest, too_long) = ("測".repeat(80), "測".repeat(81));
    let bad = ["", "   ", "alpha｜bad\ntitle｜Carbon", &too_long];
    for (number, title) in bad.into_iter().enumerate() {
        let stem = format!("bad-{number}");
        assert!(!open(&lab, &stem, json!({"title":title, "model":"flash"})).ok, "{title:?}");
        assert!(!lab.path(&format!("requests/{stem}.claim")).exists());
    }
    assert!(server.take_calls().is_empty());
    for (stem, fields, title) in [
        ("w1", json!({"title":"  alpha｜審查規則｜Carbon  ", "model":"m"}), "alpha｜審查規則｜Carbon"),
        ("w80", json!({"title":longest}), longest.as_str()),
        ("w2", json!({}), "alpha · w2 (Antigravity)"),
    ] {
        let opened = open(&lab, stem, fields);
        assert!(opened.ok, "{opened:?}");
        assert_eq!(opened.title.as_deref(), Some(title));
        let claim: Value = serde_json::from_str(&lab.read(&format!("requests/{stem}.claim"))).unwrap();
        assert_eq!(claim["title"], title);
        let calls = server.take_calls();
        assert_eq!((calls.len(), &calls[0].body["title"]), (1, &json!(title)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_title_names_the_model_that_the_conversation_reports() {
    let (lab, server) = (home(), LanguageServer::start().await);
    lab.configure("[worker]\ntitle_suffix = '（node）'\n[worker.models]\n'gemini-4-helium-high' = 'Helium'\n");
    let _opener = start(&lab, &server, OPENER);
    post_open(&lab, "w1", json!({"label":"Alpha Web", "job":"check cards"}));
    assert!(wait_until(LIMIT, || !server.state().conversations.is_empty()));
    let id = server.state().conversations.keys().next().unwrap().clone();
    let row = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","model":"gemini-4-helium-high"}"#;
    write(transcript(&lab, &id), format!("{row}\n"), 0o600);
    let opened = answer(&lab, "w1");
    let title = "Alpha Web｜check cards｜Helium（node）";
    assert!(opened.ok, "{opened:?}");
    assert_eq!(opened.model.as_deref(), Some("gemini-4-helium-high"));
    assert_eq!(opened.title.as_deref(), Some(title));
    assert_eq!(server.state().conversations[&id].title, title);

    // No model is guessed: the new conversation goes to the archive.
    let silent = open(&lab, "w2", json!({"label":"Alpha Web", "job":"no model"}));
    assert!(!silent.ok && silent.error.unwrap().contains("did not report"));
    let archived = server.state().conversations.iter().filter(|(_, known)| known.archived).count();
    assert_eq!(archived, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_keeps_the_model_and_gets_a_name_and_a_letter() {
    let (lab, server) = (home(), LanguageServer::start().await);
    for (id, project) in [("src-own", PROJECT), ("src-other", "someone-elses-project")] {
        let (project, title) = (project.into(), "alpha talk".into());
        let source = Conversation { project, title, ..Default::default() };
        server.state().conversations.insert(id.into(), source);
    }
    // The source changed its model: the newest entry names the fork. The turn at 8 still runs.
    let rows = [
        json!({"step_index":0, "type":"USER_INPUT", "status":"DONE"}),
        json!({"step_index":4, "type":"PLANNER_RESPONSE", "status":"DONE", "model":"old-model"}),
        json!({"step_index":5, "type":"USER_INPUT", "status":"DONE"}),
        json!({"step_index":6, "type":"PLANNER_RESPONSE", "status":"DONE", "model":"new-model"}),
        json!({"step_index":7, "type":"USER_INPUT", "status":"DONE"}),
        json!({"step_index":8, "type":"PLANNER_RESPONSE", "status":"DONE", "tool_calls":[{"name":"x"}]}),
    ];
    let rows: String = rows.iter().map(|row| format!("{row}\n")).collect();
    write(transcript(&lab, "src-own"), rows, 0o600);
    let _opener = start(&lab, &server, OPENER);
    let fork = |stem: &str, source: &str, fields: Value| {
        let mut all = json!({"job":"look", "prompt":"your new role", "fork_from":source});
        all.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        open(&lab, stem, all)
    };
    let forked = fork("f1", "src-own", json!({}));
    assert!(forked.ok, "{forked:?}");
    assert_eq!(forked.conversation_id.as_deref(), Some("fork-new-1"));
    assert_eq!(forked.model.as_deref(), Some("new-model"));
    let title = forked.title.unwrap();
    assert!(title.starts_with("alpha｜look｜"), "{title}");
    let calls = server.take_calls();
    let call = |method: &str| &calls.iter().find(|call| call.is(method)).unwrap().body;
    assert_eq!(call("ForkConversation")["targetForkWorkspace"], "FORK_TARGET_CURRENT_WORKSPACE");
    assert_eq!(call("ForkConversation")["forkAtStepIndex"], 6);
    assert_eq!(call("SendAgentMessage")["recipient"], "fork-new-1");
    assert_eq!(call("SendAgentMessage")["content"], "your new role");
    assert!(!calls.iter().any(|call| call.is("CreateConversation")));
    assert_eq!(server.state().conversations["fork-new-1"].title, title);

    let foreign = fork("f2", "src-other", json!({}));
    assert!(!foreign.ok && foreign.error.unwrap().contains("does not belong"));
    let other = fork("f3", "src-own", json!({"model":"another-model"}));
    assert!(!other.ok && other.error.unwrap().contains("keeps the model"));
    assert!(!server.take_calls().iter().any(|call| call.is("ForkConversation")));
    assert!(!server.state().conversations["src-own"].archived);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_named_conversation_of_the_worker_is_archived() {
    let (lab, server) = (home(), LanguageServer::start().await);
    let id = |number: u8| format!("cccccccc-1111-4111-8111-{number:012}");
    for (number, project, title) in [
        (1, PROJECT, "alpha · w1 (Antigravity)"),
        (2, "someone-elses-project", "Interactive Main Session"),
        (3, PROJECT, "alpha · w3 (Antigravity)"),
        (4, PROJECT, "alpha · w4 (Antigravity)"),
        (5, PROJECT, "alpha｜審查規則｜Carbon"),
    ] {
        let known = Conversation {
            project: project.into(),
            title: title.into(),
            archived: false,
            refuses_update: number == 3,
            ignores_update: number == 4,
        };
        server.state().conversations.insert(id(number), known);
    }
    let mut opener = start(&lab, &server, OPENER);
    let (get, update) = ("GetConversation", "UpdateConversation");
    let all = &[get, update, get][..];
    for (stem, number, name, title, ok, methods) in [
        ("first", 1, "w1", None, true, all),
        ("again", 1, "w1", None, true, &[get]),
        ("wrong", 2, "w1", None, false, &[get]),
        ("failure", 3, "w3", None, false, &[get, update]),
        ("no-change", 4, "w4", None, false, all),
        ("other-title", 5, "w1", Some("alpha｜別的任務｜Carbon"), false, &[get]),
        ("no-title", 5, "w1", None, false, &[get]),
        ("title", 5, "w1", Some("  alpha｜審查規則｜Carbon  "), true, all),
    ] {
        let id = id(number);
        let mut request = json!({"project":"alpha", "action":"archive", "name":name, "conversation_id":id});
        if let Some(title) = title {
            request["title"] = json!(title);
        }
        post(&lab, stem, &request);
        let answer = answer(&lab, stem);
        assert_eq!(answer.ok, ok, "{stem}: {answer:?}");
        assert_eq!(answer.action.as_deref(), Some("archive"));
        assert_eq!(server.state().conversations[&id].archived, ok, "{stem}");
        assert!(!lab.path(&format!("requests/{stem}.claim")).exists());
        if ok {
            assert_eq!(answer.archived, Some(true));
            assert_eq!(answer.conversation_id, Some(id));
            assert!(title.is_none() || answer.title.as_deref() == title.map(str::trim));
        }
        let calls = server.take_calls();
        assert_eq!(calls.len(), methods.len(), "{stem}");
        for (call, method) in calls.iter().zip(methods) {
            assert!(call.is(method), "{stem}: {}", call.head);
            assert!(*method == get || call.body["annotations"]["archived"] == true);
        }
    }
    opener.stop();
    assert!(!lab.read("log").contains(TOKEN));
}
