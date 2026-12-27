//! Grok workers against a stand-in of the Grok daemon.

use super::*;
use courier_testkit::grok;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const OWNER: &str = "owner-live-secret-777";
const WINDOW: &str = "win-sess-newest";

#[derive(Default)]
struct App {
    /// Title and archive mark of each session that was opened here.
    sessions: BTreeMap<String, (String, bool)>,
    rejects_permissions: bool,
    signed_out: bool,
}

fn answer(app: &mut App, folder: &str, method: &str, body: &Value) -> Result<Value, Value> {
    let id = body["sessionId"].as_str().unwrap_or_default().to_owned();
    let session = |id: &str, title: &str, updated: Value| {
        json!({
            "sessionId":id, "title":title, "status":"AGENT_HOST_SESSION_STATUS_IDLE",
            "updatedAt":updated, "lastEventId":"10",
            "lastTurnOutcome":"AGENT_HOST_TURN_OUTCOME_COMPLETED",
            "workspace":{"workspacePaths":[folder]}, "requestedModel":{"modelId":"grok-4.7"}
        })
    };
    Ok(match method {
        "ListModels" => json!({"defaultModelId":"grok-4.7", "models":[{
            "modelId":"grok-4.7", "parameters":[
                {"id":"context", "options":[{"value":"256k"}]},
                {"id":"reasoning_effort", "options":[{"value":"low"}, {"value":"high"}]},
                {"id":"fast", "options":[{"value":"false"}]}
            ]
        }]}),
        "CreateSession" => {
            assert_eq!(body["sessionOptions"]["workspacePaths"][0], folder);
            app.sessions.insert(id, Default::default());
            json!({})
        }
        "PushAgentHostSessionPermissions" => {
            json!({"accepted":!app.rejects_permissions && body["clientInstanceId"] == OWNER})
        }
        "SetSessionTitle" => {
            app.sessions.get_mut(&id).unwrap().0 = body["title"].as_str().unwrap().into();
            json!({})
        }
        "SetSessionArchived" => {
            app.sessions.get_mut(&id).unwrap().1 = body["archived"].as_bool().unwrap();
            json!({})
        }
        "SendMessage" if app.signed_out => {
            let message = format!("The account that owns this agent signed out for {OWNER}");
            return Err(json!({"code":"unauthenticated", "message":message}));
        }
        "SendMessage" => json!({"turnId":"turn-ok-1"}),
        "ListSessions" => {
            let mut sessions = vec![
                session("win-sess-old", "Old Window Chat", json!({"seconds":"100"})),
                session(WINDOW, "Active Window Chat", json!({"seconds":"500"})),
            ];
            for (id, (title, archived)) in &app.sessions {
                let mut session = session(id, title, json!("2026-01-01T00:00:02Z"));
                if *archived && body["includeArchived"] != true {
                    continue;
                }
                if *archived {
                    session["marks"] = json!({"archivedAtMs":12345});
                }
                sessions.push(session);
            }
            json!({"sessions":sessions})
        }
        other => return Err(json!({"error":format!("unexpected {other}")})),
    })
}

/// A shop with the Grok app: a restarted window, the living one, and a key that is not text.
fn shop() -> (Shop, Arc<Mutex<App>>, Calls) {
    let mut shop = Shop::new();
    shop.options += " --grok-socket @/grok.sock --grok-sidebar @/sidebar.json --grok-db @/data.sqlite";
    let folder = shop.lab.path("proj").display().to_string();
    let sidebar = json!({"workspaces":[{"path":folder}]});
    write(shop.lab.path("sidebar.json"), sidebar.to_string(), 0o600);
    let db = rusqlite::Connection::open(shop.lab.path("data.sqlite")).unwrap();
    let table = "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)";
    db.execute(table, []).unwrap();
    let window = |owner: &str| {
        let window = json!({"owningClientInstanceId":owner, "workspacePaths":[folder]});
        window.to_string().into_bytes()
    };
    for (key, value) in [
        ("encryptionKey", vec![0xff, 0xfe, 0x00, 0xee]),
        ("execConfig:win-sess-old", window("owner-stale-111")),
        (&format!("execConfig:{WINDOW}"), window(OWNER)),
    ] {
        let row = (format!("agentHostDaemon:{key}"), value);
        db.execute("INSERT INTO ItemTable (key, value) VALUES (?1, ?2)", row).unwrap();
    }
    let app = Arc::<Mutex<App>>::default();
    let served = app.clone();
    let calls = grok::serve(&shop.lab.path("grok.sock"), move |method, body| {
        match answer(&mut served.lock().unwrap(), &folder, method, body) {
            Ok(answer) => (200, answer),
            Err(error) => (500, error),
        }
    });
    (shop, app, calls)
}

fn open(shop: &Shop, name: &str) -> Run {
    let open = "open --project alpha --vendor grok --job check --model grok-4.7 --effort low";
    let run = shop.run(&format!("{open} --name {name}"));
    assert!(!format!("{run:?}").contains(OWNER), "{run:?}");
    run
}

#[test]
fn an_opened_worker_gets_full_permissions_and_both_kinds_are_woken_over_the_socket() {
    let (shop, _, calls) = shop();
    let opened = open(&shop, "w1");
    assert_eq!(opened.code, 0, "{opened:?}");
    let id = opened.out.trim();
    assert_eq!(sent(&calls, "CreateSession")[0]["clientInstanceId"], OWNER);
    let push = "PushAgentHostSessionPermissions";
    let pushed = sent(&calls, push).remove(0);
    assert_eq!((&pushed["sessionId"], &pushed["clientInstanceId"]), (&json!(id), &json!(OWNER)));
    let permissions = &pushed["permissions"];
    assert_eq!((&permissions["approvalMode"], &permissions["readBoundary"]), (&json!(1), &json!(1)));
    let policy = &permissions["userConfiguredPolicy"];
    assert_eq!((&policy["type"], &policy["readBoundary"]), (&json!(1), &json!(1)));
    assert_eq!(policy["networkAccess"], true);

    // The daemon forgets permissions when it restarts, so every letter renews them; a conversation
    // that was only added keeps its own.
    shop.add("alpha", "grok", "manual", WINDOW);
    shop.lab.letter("TASK-WAKE.md", "answer TASK-WAKE\n");
    for (name, pushes) in [("w1", 2), ("manual", 2)] {
        let out = shop.ok(&format!("send --from alpha --to alpha.{name} -- @/TASK-WAKE.md"));
        assert!(!out.contains(OWNER));
        assert_eq!(sent(&calls, push).len(), pushes, "{name}");
    }
    let config = shop.config();
    assert_eq!(config.matches("type = \"grok_agent_host\"").count(), 2, "{config}");
    assert!(!config.contains("grok_cli") && !config.contains("headless_resume"), "{config}");
    shop.lab.ok("daemon --once");
    for target in shop.lab.json("status --json")["targets"].as_array().unwrap() {
        assert_eq!(target["halted"], false, "{target}");
        assert_eq!(target["consecutive_uncertain"], 0, "{target}");
        assert_eq!(target["rate_used_in_window"], 1, "{target}");
    }
    let woken = sent(&calls, "SendMessage");
    for id in [id, WINDOW] {
        let letter =
            |call: &Value| call["sessionId"] == id && call["text"].as_str().unwrap().contains("TASK-WAKE.md");
        assert!(woken.iter().any(letter), "{id}: {woken:?}");
    }
}

#[test]
fn a_worker_without_permissions_or_first_turn_goes_to_the_archive() {
    let (shop, app, _) = shop();
    assert_eq!(open(&shop, "w1").code, 0);
    app.lock().unwrap().rejects_permissions = true;
    assert_ne!(open(&shop, "w2").code, 0);
    app.lock().unwrap().rejects_permissions = false;
    app.lock().unwrap().signed_out = true;
    assert_ne!(open(&shop, "w3").code, 0);
    let archived = app.lock().unwrap().sessions.values().filter(|session| session.1).count();
    assert_eq!((archived, app.lock().unwrap().sessions.len()), (2, 3));
    let config = shop.config();
    assert!(config.contains("alpha.w1"), "{config}");
    assert!(!config.contains("alpha.w2") && !config.contains("alpha.w3"), "{config}");
}
