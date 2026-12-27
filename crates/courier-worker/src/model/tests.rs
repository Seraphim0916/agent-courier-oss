use super::*;

#[test]
fn labels_reject_dots_so_p_dot_n_splits_once() {
    assert!(validate_label("project", "alpha").is_ok());
    assert!(validate_label("name", "controller").is_ok());
    assert!(validate_label("name", "a.b").is_err());
}
