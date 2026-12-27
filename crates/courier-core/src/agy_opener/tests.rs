use super::*;

#[test]
fn answer_path_ignores_hidden_and_answer_files() {
    let request = Path::new("/tmp/open-w1.json");
    let answer = PathBuf::from("/tmp/open-w1.answer.json");
    assert_eq!(answer_path_for_request(request), Some(answer));
    let claim = PathBuf::from("/tmp/open-w1.claim");
    assert_eq!(claim_path_for_request(request), Some(claim));
    for other in [
        "/tmp/open-w1.answer.json",
        "/tmp/open-w1.claim",
        "/tmp/open-w1.claim.json",
        "/tmp/.open-w1.json",
        "/tmp/notes.txt",
    ] {
        assert_eq!(answer_path_for_request(Path::new(other)), None, "{other}");
    }
}

#[test]
fn rejects_non_loopback_ls_addresses() {
    for (address, ok) in [
        ("localhost:62019", true),
        ("127.0.0.1:8080", true),
        ("[::1]:9000", true),
        ("example.com:80", false),
        ("192.0.2.5:8080", false),
    ] {
        assert_eq!(validate_loopback_ls_address(address).is_ok(), ok, "{address}");
    }
}

#[test]
fn redacted_token_never_displays_value() {
    let token = RedactedToken::new("secret-xyz-123");
    assert_eq!(format!("{token}"), "[REDACTED]");
    assert_eq!(format!("{token:?}"), "RedactedToken([REDACTED])");
    assert_eq!(token.redact("boom: secret-xyz-123!"), "boom: [REDACTED]!");
}

#[test]
fn resolves_and_validates_conversation_title() {
    let (longest, too_long) = ("測".repeat(80), "測".repeat(81));
    for (title, expected) in [
        (None, Some("alpha \u{00b7} w1 (Antigravity)")),
        (Some("  alpha｜lint｜Carbon  "), Some("alpha｜lint｜Carbon")),
        (Some(&longest), Some(longest.as_str())),
        (Some(&too_long), None),
        (Some(""), None),
        (Some("   "), None),
        (Some("bad\ntitle"), None),
        (Some("bad\0title"), None),
    ] {
        let resolved = resolve_conversation_title("alpha", "w1", title);
        assert_eq!(resolved.ok().as_deref(), expected, "{title:?}");
    }
}
