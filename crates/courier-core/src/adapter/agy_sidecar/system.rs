//! System-message transcript scans and modal wait bounds.
use super::*;
use std::sync::OnceLock;

fn system_message_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\[Message\] timestamp=\S+ sender=(\S+) priority=\S+ content=")
            .expect("system message header pattern")
    })
}

pub(super) fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |meta| meta.len())
}

/// Where the bounded tail window of a transcript starts.
pub(super) fn tail_start(path: &Path) -> u64 {
    file_len(path).saturating_sub(FULL_TRANSCRIPT_TAIL_SCAN_BYTES)
}

fn content_has_system_sender_marker(content: &str, marker: &BatchWitness, allow_headerless: bool) -> bool {
    let headers: Vec<_> = system_message_header_re().captures_iter(content).collect();
    if headers.is_empty() {
        if !allow_headerless || content.contains("sender=") {
            return false;
        }
        let body = content.trim();
        let body = body.strip_prefix(INLINE_SYS_PREAMBLE).unwrap_or(body);
        let body = body.trim();
        return match body.strip_prefix(OPEN_SYS_TAG) {
            Some(inner) => inner.strip_suffix(CLOSE_SYS_TAG).is_some_and(|s| marker.matches(s)),
            None => marker.matches(body),
        };
    }
    let headers: Vec<_> = headers.iter().filter_map(|header| Some((header.get(0)?.range(), &header[1]))).collect();
    let starts = headers.iter().map(|(span, _)| span.start);
    let ends = starts.skip(1).chain([content.len()]);
    headers.iter().zip(ends).any(|((span, sender), end)| {
        let body = content[span.end..end].trim();
        *sender == "system" && marker.matches(body.strip_suffix(CLOSE_SYS_TAG).unwrap_or(body))
    })
}

fn generic_content_has_inline_system_delivery(content: &str, marker: &BatchWitness) -> bool {
    let mut preambles = content.match_indices(INLINE_SYS_PREAMBLE);
    preambles.any(|(start, preamble)| {
        let at_line_boundary = start == 0 || content.as_bytes()[start - 1] == b'\n';
        // Expect `<SYSTEM_MESSAGE>\n...\n</SYSTEM_MESSAGE>` immediately after the preamble whitespace.
        let rest = content[start + preamble.len()..].trim_start_matches(['\r', '\n', ' ', '\t']);
        let block = rest.strip_prefix(OPEN_SYS_TAG).and_then(|block| block.split_once(CLOSE_SYS_TAG));
        at_line_boundary && block.is_some_and(|(inner, _)| content_has_system_sender_marker(inner, marker, false))
    })
}

pub(super) fn row_passes_created_floor(row: &Value, min_created_sec: i64) -> bool {
    !row["created_at"].is_string() || row_created_sec(row).is_some_and(|ts| ts >= min_created_sec)
}

pub(super) fn row_created_sec(row: &Value) -> Option<i64> {
    let created = DateTime::parse_from_rfc3339(row["created_at"].as_str()?).ok()?;
    Some(created.timestamp())
}

fn row_has_ask_question_tool_call(row: &Value) -> bool {
    let asks = |call: &Value| call["name"] == "ask_question" || call["name"] == "AskUserQuestion";
    row["tool_calls"].as_array().is_some_and(|calls| calls.iter().any(asks))
}

pub(super) fn wall_clock_sec() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .filter(|sec| *sec > 0)
}

pub(super) fn valid_receipt_clock(row: &Value, observed: Option<i64>) -> bool {
    // Older canonical records without this optional field still need
    // the full batch witness. A supplied timestamp must be credible.
    row.get("created_at").is_none()
        || row_created_sec(row)
            .zip(observed)
            .is_some_and(|(created, now)| now > 0 && created <= now.saturating_add(CREATED_AT_SLACK_SECS))
}

// Never extend a modal on a missing clock or a future-dated signal.
// Respect the same 15-second clock tolerance as scoped transcript checks.
pub(super) fn check_modal_clock(scan: &mut TranscriptScanOutcome, since_ms: i64, now_sec: Option<i64>) {
    let Some(now) = now_sec.filter(|sec| *sec > 0) else {
        scan.waiting_on_user = false;
        return;
    };
    let cutoff = since_ms.div_euclid(1_000);
    let latest = now.saturating_add(CREATED_AT_SLACK_SECS);
    if cutoff > latest || scan.waiting_since_sec.is_some_and(|t| t > latest) {
        scan.waiting_on_user = false;
        return;
    }
    apply_modal_wait_bound(scan, now.max(cutoff));
}

pub(super) fn apply_modal_wait_bound(scan: &mut TranscriptScanOutcome, ref_sec: i64) {
    if scan.waiting_on_user
        && scan.waiting_since_sec.is_none_or(|ws| ref_sec.saturating_sub(ws) > MAX_MODAL_WAIT_SECS)
    {
        scan.waiting_on_user = false;
    }
}

pub(super) fn row_has_truncated_content(row: &Value) -> bool {
    row["truncated_fields"].as_array().is_some_and(|fields| fields.iter().any(|field| field == "content"))
}

fn row_confirms_system_delivery(row: &Value, marker: &BatchWitness) -> bool {
    let Some(content) = row["content"].as_str() else {
        return false;
    };
    match (row["type"].as_str(), row["source"].as_str()) {
        (Some("SYSTEM_MESSAGE"), Some(source @ ("SYSTEM" | "SYSTEM_SDK"))) => {
            content_has_system_sender_marker(content, marker, source == "SYSTEM")
        }
        (Some("GENERIC"), _) => generic_content_has_inline_system_delivery(content, marker),
        _ => false,
    }
}

pub(super) fn scan_agy_transcript_with_full_fallback(
    compact_path: &Path,
    compact_offset: u64,
    full_path: Option<&Path>,
    explicit_full_offset: Option<u64>,
    marker: Option<&BatchWitness>,
    min_created_sec: i64,
) -> TranscriptScanOutcome {
    let scan =
        |path, offset, aligned| scan_agy_transcript_for_marker(path, offset, marker, min_created_sec, aligned);
    let mut out = scan(compact_path, compact_offset, true);
    let full_path = full_path.filter(|path| {
        out.matched_step.is_none() && out.saw_truncated_content && marker.is_some() && path.is_file()
    });
    if let Some(path) = full_path {
        let offset = explicit_full_offset.unwrap_or_else(|| tail_start(path));
        out.matched_step = scan(path, offset, explicit_full_offset.is_some()).matched_step;
    }
    out
}

fn scan_agy_transcript_for_marker(
    path: &Path,
    offset: u64,
    marker: Option<&BatchWitness>,
    min_created_sec: i64,
    aligned: bool,
) -> TranscriptScanOutcome {
    let mut out = TranscriptScanOutcome::default();
    let Ok(mut fh) = open_regular_nofollow_ro(path) else {
        return out;
    };
    if fh.seek(SeekFrom::Start(offset)).is_err() {
        return out;
    }
    let mut reader = BufReader::new(fh);
    let mut line_buf = Vec::with_capacity(4096);
    let mut read_line = |line: &mut Vec<u8>| {
        line.clear();
        let mut limited = (&mut reader).take(MAX_AGY_LINE_BYTES as u64);
        matches!(limited.read_until(b'\n', line), Ok(1..))
    };
    if !aligned && offset > 0 {
        read_line(&mut line_buf);
    }

    let observed = wall_clock_sec();
    while read_line(&mut line_buf) {
        let text = String::from_utf8_lossy(&line_buf);
        let Ok(row) = serde_json::from_str::<Value>(text.trim()) else {
            continue;
        };
        let text = |key: &str| row[key].as_str().unwrap_or("");
        let (row_type, source, status) = (text("type"), text("source"), text("status"));
        let step_idx = row["step_index"].as_u64().unwrap_or(0);
        let settled = matches!(status, "DONE" | "ERROR" | "CANCELED");
        let model_reply = source == "MODEL" && matches!(row_type, "PLANNER_RESPONSE" | "GENERIC");
        let opens_modal =
            (source == "MODEL" && row_type == "PLANNER_RESPONSE" && row_has_ask_question_tool_call(&row))
                || matches!(status, "WAITING" | "WAITING_FOR_USER")
                || (row_type == "ASK_QUESTION" && status != "DONE");
        if opens_modal {
            out.waiting_on_user = true;
            out.waiting_since_sec = row_created_sec(&row);
        } else if row_type == "USER_INPUT" || (settled && (row_type == "ASK_QUESTION" || model_reply)) {
            out.waiting_on_user = false;
            out.waiting_since_sec = None;
        }
        if !row_passes_created_floor(&row, min_created_sec) {
            continue;
        }
        if model_reply && status == "DONE" {
            out.latest_model_step = Some(format!("model_step:{step_idx}"));
        }
        out.saw_truncated_content |= row_has_truncated_content(&row);
        if marker.is_some_and(|marker| row_confirms_system_delivery(&row, marker))
            && valid_receipt_clock(&row, observed)
        {
            out.matched_step = Some(format!("sys_msg_step:{step_idx}"));
        }
    }
    out
}
