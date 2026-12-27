//! One trial machine for the unit tests.

use crate::model::Env;
use std::fs;
use std::path::Path;

/// Projects `alpha` and `beta` are on, `old` is off; the Grok database knows one window.
pub(crate) fn env(root: &Path) -> Env {
    let folder = root.join("alpha");
    fs::create_dir_all(&folder).unwrap();
    let folder = folder.display();
    let mut projects = "project\tstate\tfolder_desk\tfolder_node\n".to_string();
    for (name, state) in [("alpha", "on"), ("beta", "on"), ("old", "off")] {
        projects += &format!("{name}\t{state}\t{folder}\t{folder}\n");
    }
    fs::write(root.join("PROJECTS.tsv"), projects).unwrap();
    let grok_db = root.join("grok-data.sqlite");
    let db = rusqlite::Connection::open(&grok_db).unwrap();
    db.execute_batch(
        "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
         INSERT INTO ItemTable VALUES ('agentHostDaemon:execConfig:win-1',
             CAST('{\"owningClientInstanceId\":\"test-window-owner-id\"}' AS BLOB));",
    )
    .unwrap();
    Env {
        projects_file: root.join("PROJECTS.tsv"),
        mail_root: root.join("mail"),
        ws_url: "ws://127.0.0.1:9".into(),
        courier_config: root.join("courier.toml"),
        courier_bin: "agent-courier".into(),
        host: "desk".into(),
        home: root.into(),
        hostname: "desk".into(),
        now: "2026-12-26T03:00:00Z".into(),
        grok_socket: root.join("grok.sock"),
        grok_sidebar: root.join("sidebar.json"),
        grok_db,
        agy_requests: root.join("agy-requests"),
        agy_wait_secs: 1,
    }
}
