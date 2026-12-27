use super::*;
use std::os::unix::fs::symlink;

const SESSION: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const CODEX: &str = "type='codex_ws'\nws_url='ws://127.0.0.1:18796'";
const GROK: &str = "type='grok_desktop'";
const BRIDGE: &str = "type='local_bridge'";
const MODEL: &str = "model='gemini-4-hydrogen-high'";

/// A seat's id, inbox (below the site), session, model and effort lines, and adapter.
type Seat<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str);

struct Site(tempfile::TempDir);

impl Site {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("state/bridges")).unwrap();
        Self(tmp)
    }

    fn socket(&self, name: &str) -> String {
        let socket = self.0.path().join("state/bridges").join(name);
        format!("{BRIDGE}\nsocket_path='{}'", socket.display())
    }

    fn text(&self, seats: &[Seat]) -> String {
        let root = self.0.path().display();
        let mut text = format!("state_dir='{root}/state'\n");
        for (id, inbox, session, fields, adapter) in seats {
            text += &format!(
                "[[targets]]\nid='{id}'\nrole='{id}'\ncontroller='AgentA-1'\n\
                 inbox_dir='{root}/{inbox}'\nsession_id='{session}'\n{fields}\n\
                 [targets.adapter]\n{adapter}\n"
            );
        }
        text
    }

    fn config(&self, seats: &[Seat]) -> CourierConfig {
        toml::from_str(&self.text(seats)).unwrap()
    }

    /// Why this config is refused, empty when it is not.
    fn error(&self, seats: &[Seat]) -> String {
        let result = self.config(seats).validate();
        result.map_or_else(|err| err.to_string(), |()| String::new())
    }
}

#[test]
fn dispatch_model_config_round_trip() {
    let both = "model = 'sample-1'\neffort = 'high'";
    for (fields, model, effort) in [
        ("", None, None),
        ("model = 'sample-1'", Some("sample-1"), None),
        ("effort = 'medium'", None, Some("medium")),
        (both, Some("sample-1"), Some("high")),
    ] {
        let config = Site::new().config(&[("A", "in", "s", fields, CODEX)]);
        let out = serde_json::to_value(&config.targets[0]).unwrap();
        for (key, value) in [("model", model), ("effort", effort)] {
            assert_eq!(out.get(key), value.map(serde_json::Value::from).as_ref());
        }
    }
}

#[test]
fn dispatch_model_rejects_unsafe_identifiers_and_unsupported_adapters() {
    let site = Site::new();
    for (session, fields, adapter) in [
        ("s", "model=''", BRIDGE),
        ("s", "model='--option'", BRIDGE),
        ("s", "model='two words'", BRIDGE),
        ("s", "effort='high'", BRIDGE),
        ("s", MODEL, BRIDGE), // an Antigravity model needs a UUID session
        (SESSION, "model='grok-4.7'", GROK),
        (SESSION, "effort='high'", GROK),
    ] {
        assert_ne!(site.error(&[("A", "in", session, fields, adapter)]), "", "{fields}");
    }
    let codex = |effort: &str| {
        let fields = format!("model='gpt-6-luna'\neffort='{effort}'");
        site.error(&[("A", "in", SESSION, &fields, CODEX)])
    };
    for effort in ALLOWED_CODEX_EFFORTS {
        assert_eq!(codex(effort), "", "{effort}");
    }
    for bad in ["", "max", "meduim", "HIGH", "--high", "low medium"] {
        assert!(codex(bad).contains("invalid effort"), "{bad}");
    }
    // A sidecar still reads a refused config, to serve the other seats of its socket.
    let path = site.0.path().join("blocked.toml");
    fs::write(&path, site.text(&[("AgyW1", "in", "s1", MODEL, BRIDGE)])).unwrap();
    assert!(CourierConfig::load_from_path(&path).is_err());
    let raw = CourierConfig::load_unvalidated_from_path(&path).unwrap();
    assert_eq!(raw.targets.len(), 1);
    assert_eq!(raw.targets[0].model.as_deref(), Some("gemini-4-hydrogen-high"));
}

#[test]
fn antigravity_models_are_allowed_on_real_seats_only() {
    let site = Site::new();
    let root = site.0.path();
    let (studio, mini) = (site.socket("AgentA-1.sock"), site.socket("AgentA-2.sock"));
    let session = |n| format!("00000000-0000-4000-8000-00000000000{n}");
    let sessions: Vec<_> = (0..6).map(session).collect();
    let [chief, w1, w2, w3, mini_chief, cue] = &sessions[..] else { unreachable!() };
    let (carbon, neon) = ("model='gemini-4-carbon-high'", "model='gemini-4-neon-high'");
    let (opus, sonnet) = ("model='claude-opus-5-5-high'", "model='claude-sonnet-5-5-high'");
    let valid = [
        ("AgentA-1", "in-0", chief.as_str(), "", studio.as_str()),
        ("AgentA-1-W1", "in-1", w1, carbon, &studio),
        ("AgentA-1-W2", "in-2", w2, opus, &studio),
        ("AgentA-1-W3", "in-3", w3, sonnet, &studio),
        ("AgentA-2", "in-4", mini_chief, neon, &mini),
        ("ClaudeAgent-1", "in-5", cue, "", BRIDGE),
    ];
    assert_eq!(site.error(&valid), "");
    let canary = site.socket("AgentA-1-Canary.sock");
    assert_eq!(site.error(&[("AgentA-1-Canary", "in", SESSION, MODEL, &canary)]), "");

    let (link, real) = (root.join("linked"), root.join("real"));
    fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();
    let bridges = root.join("state/bridges");
    symlink(bridges.join("AgentA-1.sock"), bridges.join("sym.sock")).unwrap();
    let linked_socket = site.socket("sym.sock");
    let with_effort = format!("{MODEL}\neffort='high'");
    let w1 = "AgentA-1-W1";
    for seat in [
        (w1, "in", SESSION, &*with_effort, &*studio),
        ("ClaudeAgent-1", "in", SESSION, opus, BRIDGE),
        (w1, "linked", SESSION, MODEL, &studio),
        (w1, "state/nested", SESSION, MODEL, &studio),
        (w1, "in", SESSION, MODEL, &linked_socket),
        (w1, "in", SESSION, "model='gemini=evil'", &studio),
        (w1, "in", SESSION, "model='gemini/evil'", &studio),
        (w1, "in", "not-a-36-char-uuid", MODEL, &studio),
    ] {
        assert_ne!(site.error(&[seat]), "", "{seat:?}");
    }
    let first = (w1, "in", SESSION, MODEL, &*studio);
    let same_session = SESSION.to_ascii_uppercase();
    assert_ne!(site.error(&[first, ("AgentA-1-W2", "in-2", &same_session, MODEL, &studio)]), "");
    let nested = ("AgentA-1-W2", "in/nested", "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff", "", &*studio);
    let err = site.error(&[first, nested]);
    assert!(err.contains("inbox_dir must not overlap"), "{err}");
}

#[test]
fn forbidden_conversations_are_refused_for_every_adapter() {
    let site = Site::new();
    let studio = site.socket("AgentA-1.sock");
    let mixed = "abcdefab-0123-4def-8abc-000000000001".to_string();
    let mut sessions = vec![mixed];
    for session in FORBIDDEN_CONVERSATION_SESSIONS {
        sessions.extend([session.to_string(), session.to_ascii_uppercase()]);
    }
    for session in &sessions {
        for (fields, adapter) in [(MODEL, &*studio), ("", &*studio), ("", CODEX), ("", GROK)] {
            let err = site.error(&[("AgentA-1-W1", "in", session, fields, adapter)]);
            assert!(err.contains("forbidden"), "{session} {adapter}: {err}");
        }
    }
}
