use super::super::system::{check_modal_clock, row_passes_created_floor, valid_receipt_clock};
use super::*;

const NOW: i64 = 1_800_000_000;

fn still_waiting(opened: Option<i64>, since: i64, clock: Option<i64>) -> bool {
    let mut scan =
        TranscriptScanOutcome { waiting_on_user: true, waiting_since_sec: opened, ..Default::default() };
    check_modal_clock(&mut scan, since * 1000, clock);
    scan.waiting_on_user
}

#[test]
fn modal_ages_from_the_question_and_needs_a_credible_clock() {
    const SLACK: i64 = CREATED_AT_SLACK_SECS;
    const MAX: i64 = MAX_MODAL_WAIT_SECS;
    for (opened, since, clock, waiting) in [
        (Some(NOW), NOW - 1, Some(NOW + MAX), true),
        (Some(NOW), NOW - 1, Some(NOW + MAX + 1), false),
        (Some(NOW), NOW - 1, Some(NOW + MAX + 2), false),
        (Some(NOW), NOW, None, false),
        (Some(NOW), NOW, Some(0), false),
        (None, NOW, Some(NOW), false),
        (Some(NOW + SLACK + 1), NOW, Some(NOW), false),
        (Some(NOW), NOW + SLACK + 1, Some(NOW), false),
        (Some(NOW - MAX), NOW + 1, Some(NOW), false),
    ] {
        let case = format!("question={opened:?} floor={since} clock={clock:?}");
        assert_eq!(still_waiting(opened, since, clock), waiting, "{case}");
    }
}

#[test]
fn receipt_times_have_a_ceiling_and_a_floor() {
    const SLACK: i64 = CREATED_AT_SLACK_SECS;
    let at = |delta| {
        let time = DateTime::from_timestamp(NOW + delta, 0).unwrap();
        json!({"created_at": time.to_rfc3339()})
    };
    for (row, clock, valid) in [
        (at(SLACK), Some(NOW), true),
        (at(SLACK + 1), Some(NOW), false),
        (at(1), None, false),
        (json!({"created_at": null}), Some(NOW), false),
        (json!({"created_at": "invalid"}), Some(NOW), false),
    ] {
        assert_eq!(valid_receipt_clock(&row, clock), valid, "{row} {clock:?}");
    }
    assert!(row_passes_created_floor(&at(-SLACK), NOW - SLACK));
    assert!(!row_passes_created_floor(&at(-SLACK - 1), NOW - SLACK));
}
