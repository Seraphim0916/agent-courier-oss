use super::validate::validate_adapter;
use super::*;

fn parse(extra: &str) -> AdapterConfig {
    toml::from_str(&format!("type = \"grok_desktop\"\n{extra}")).unwrap()
}

#[test]
fn window_fields_absent_parse_to_none_and_serialize_unchanged() {
    let config = parse("");
    let absent =
        matches!(&config, AdapterConfig::GrokDesktop { agents_window_title: None, cua_driver_bin: None, .. });
    assert!(absent, "{config:?}");
    validate_adapter("t", &config).unwrap();
    let out = toml::to_string(&config).unwrap();
    assert!(!out.contains("agents_window_title"), "{out}");
    assert!(!out.contains("cua_driver_bin"), "{out}");
}

#[test]
fn duplicate_agents_window_titles_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().display();
    let validate = |titles: [&str; 2]| {
        let mut text = format!("state_dir = \"{root}/state\"\n");
        for (n, title) in titles.iter().enumerate() {
            text += &format!(
                "[[targets]]\nid = \"w{n}\"\ninbox_dir = \"{root}/w{n}\"\n\
                 session_id = \"00000000-0000-4000-8000-00000000000{n}\"\n[targets.adapter]\n\
                 type = \"grok_desktop\"\nagents_window_title = \"{title}\"\n"
            );
        }
        toml::from_str::<CourierConfig>(&text).unwrap().validate()
    };
    validate(["Seat 1", "Seat 2"]).unwrap();
    let err = validate(["Seat 1", "Seat 1"]).unwrap_err().to_string();
    assert!(err.contains("share agents_window_title"), "{err}");
}

#[test]
fn window_fields_are_validated() {
    let ok = "agents_window_title = \"Node B GrokBuild Ultra 被控端1\"\n\
              cua_driver_bin = \"/srv/example/.local/bin/cua-driver\"";
    validate_adapter("t", &parse(ok)).unwrap();
    for bad in [
        "agents_window_title = \"\"",
        "agents_window_title = \" padded\"",
        "agents_window_title = \"a\\nb\"",
        "agents_window_title = \"x\"\ncua_driver_bin = \"relative/cua-driver\"",
        "cua_driver_bin = \"/abs/cua-driver\"",
    ] {
        assert!(validate_adapter("t", &parse(bad)).is_err(), "{bad}");
    }
}
