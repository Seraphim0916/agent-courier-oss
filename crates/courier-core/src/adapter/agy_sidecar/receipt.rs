//! Transcript receipt scans for Antigravity sidecar delivery.
use super::system::*;
use super::*;
use crate::adapter::ndjson_exec::{check_reply, NdjsonCheckWireResponse};

#[derive(Clone, Copy)]
pub(super) enum UserInputStepConstraint {
    After(Option<u64>),
    Exact(u64),
}

impl UserInputStepConstraint {
    fn allows(self, step_idx: u64) -> bool {
        match self {
            Self::After(floor) => floor.is_none_or(|floor| step_idx > floor),
            Self::Exact(target) => step_idx == target,
        }
    }

    fn from_marker(marker: Option<&str>) -> Option<Self> {
        let Some(raw) = marker else {
            return Some(Self::After(None));
        };
        if let Some(step) = raw.strip_prefix(USER_INPUT_STEP_PREFIX) {
            return step.parse().ok().map(Self::Exact);
        }
        match raw.strip_prefix(PRE_STEP_MARKER_PREFIX)? {
            "none" => Some(Self::After(None)),
            step => Some(Self::After(Some(step.parse().ok()?))),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum UserInputTarget<'a> {
    ExactPointer(&'a str),
    Witness(&'a BatchWitness),
}

impl UserInputTarget<'_> {
    fn matches(self, content: &str) -> bool {
        let request = extract_user_request_block(content);
        match self {
            Self::ExactPointer("") => false,
            Self::ExactPointer(pointer) => content == pointer || request == Some(pointer),
            Self::Witness(witness) => witness.matches(request.unwrap_or(content)),
        }
    }
}

/// What a `USER_INPUT` row must show to be the receipt of one batch.
pub(super) struct ReceiptQuery<'a> {
    pub(super) steps: UserInputStepConstraint,
    pub(super) target: UserInputTarget<'a>,
    pub(super) min_created_sec: i64,
}

enum BoundedLineRead {
    Eof,
    Line,
    OversizedSkipped,
}

fn drain_to_newline<R: BufRead>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(nl_pos + 1);
            return Ok(());
        }
        let len = available.len();
        reader.consume(len);
    }
}

fn read_bounded_jsonl_line<R: BufRead>(
    reader: &mut R,
    line_buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLineRead> {
    line_buf.clear();
    let n = reader.take((max_bytes as u64) + 1).read_until(b'\n', line_buf)?;
    if n == 0 {
        return Ok(BoundedLineRead::Eof);
    }
    if line_buf.len() > max_bytes {
        if line_buf.last() != Some(&b'\n') {
            drain_to_newline(reader)?;
        }
        line_buf.clear();
        return Ok(BoundedLineRead::OversizedSkipped);
    }
    Ok(BoundedLineRead::Line)
}

/// The JSON rows of a transcript from `offset` on. Oversized and malformed lines are skipped, and
/// `aligned` says that the offset is known to be the start of a line.
fn rows(path: &Path, offset: u64, aligned: bool) -> Option<impl Iterator<Item = Value>> {
    let mut fh = open_regular_nofollow_ro(path).ok()?;
    fh.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(fh);
    if !aligned && offset > 0 {
        drain_to_newline(&mut reader).ok()?;
    }
    let mut line = Vec::with_capacity(4096);
    Some(std::iter::from_fn(move || loop {
        match read_bounded_jsonl_line(&mut reader, &mut line, MAX_AGY_LINE_BYTES) {
            Ok(BoundedLineRead::Eof) | Err(_) => return None,
            Ok(BoundedLineRead::OversizedSkipped) => continue,
            Ok(BoundedLineRead::Line) => {}
        }
        if let Ok(row) = serde_json::from_str(String::from_utf8_lossy(&line).trim()) {
            return Some(row);
        }
    }))
}

pub(super) fn max_step_index_in_file(path: &Path) -> Option<u64> {
    rows(path, tail_start(path), false)?.filter_map(|row| row["step_index"].as_u64()).max()
}

pub(super) fn compute_pre_send_max_step_index(tfile: Option<&Path>, tfull: Option<&Path>) -> Option<u64> {
    let newest = |file: Option<&Path>| file.and_then(max_step_index_in_file);
    newest(tfile).max(newest(tfull))
}

fn extract_user_request_block(content: &str) -> Option<&str> {
    let trimmed = content.trim_start_matches([' ', '\t', '\r', '\n']);
    let body = trimmed.strip_prefix(OPEN_USER_REQ_TAG)?;
    let body = body.strip_prefix("\r\n").or_else(|| body.strip_prefix('\n')).unwrap_or(body);
    let (close, _) = body.rmatch_indices(CLOSE_USER_REQ_TAG).find(|(pos, tag)| {
        let tail = body[pos + tag.len()..].trim_start_matches([' ', '\t']);
        tail.is_empty() || tail.starts_with('\n') || tail.starts_with("\r\n")
    })?;
    let inner = &body[..close];
    inner.strip_suffix("\r\n").or_else(|| inner.strip_suffix('\n')).or(Some(inner))
}

impl ReceiptQuery<'_> {
    fn step_of(&self, row: &Value, observed: Option<i64>) -> Option<u64> {
        let step = row["step_index"].as_u64()?;
        let is_receipt = row["type"] == "USER_INPUT"
            && row["source"] == "USER_EXPLICIT"
            && row["status"] == "DONE"
            && self.steps.allows(step)
            && !row_has_truncated_content(row)
            && row_created_sec(row).is_some_and(|ts| ts >= self.min_created_sec)
            && valid_receipt_clock(row, observed)
            && self.target.matches(row["content"].as_str()?);
        is_receipt.then_some(step)
    }

    fn scan(&self, path: &Path, offset: u64, aligned: bool) -> Option<u64> {
        let observed = wall_clock_sec();
        rows(path, offset, aligned)?.find_map(|row| self.step_of(&row, observed))
    }

    fn scan_file(&self, path: &Path, offset_hint: Option<u64>) -> Option<u64> {
        if let Some(offset) = offset_hint.filter(|offset| file_len(path) >= *offset) {
            let hit = self.scan(path, offset, true);
            if hit.is_some() || offset == 0 {
                return hit;
            }
        }
        // Bounded tail fallback (also covers mid-turn compact-transcript rewrites that shrank the file).
        self.scan(path, tail_start(path), false)
    }

    /// The transcript file and `step_index` of the receipt; each file comes with its start offset.
    pub(super) fn find(
        &self,
        compact: (Option<&Path>, u64),
        full: (Option<&Path>, Option<u64>),
    ) -> Option<(&'static str, u64)> {
        let scan =
            |path: Option<&Path>, offset| path.filter(|p| p.is_file()).and_then(|p| self.scan_file(p, offset));
        if let Some(step) = scan(compact.0, Some(compact.1)) {
            return Some(("transcript.jsonl", step));
        }
        Some(("transcript_full.jsonl", scan(full.0, full.1)?))
    }
}

pub(super) fn check_agy_transcript(
    cfg: &AgySidecarShimConfig,
    req: &CheckStartedRequest,
) -> Result<NdjsonCheckWireResponse> {
    let (path, full_path) = transcripts(cfg, &req.target_session);
    let Some(path) = path else {
        let evidence = "transcript_root not configured or invalid session_id";
        return Ok(check_reply(false, None, evidence));
    };
    let is_user_mode_marker = req
        .last_known_marker
        .as_deref()
        .is_some_and(|m| m.starts_with(PRE_STEP_MARKER_PREFIX) || m.starts_with(USER_INPUT_STEP_PREFIX));
    let (mailbox, bindings) = (&req.mailbox_id, &cfg.model_bindings);
    let active_model = bindings.active_model_for(mailbox, &req.target_session);
    let user_mode = is_user_mode_marker || active_model.is_some();
    if !path.is_file() && !(req.batch_id.is_some() && user_mode && full_path.as_deref().is_some_and(Path::is_file))
    {
        return Ok(check_reply(false, None, "transcript.jsonl absent"));
    }

    let batch_id = req.batch_id.as_deref();
    let witness = batch_id.and_then(|id| BatchWitness::new(mailbox, id));
    let min_created_sec = req.since_ms.div_euclid(1_000).saturating_sub(CREATED_AT_SLACK_SECS);
    let mut scan = scan_agy_transcript_with_full_fallback(
        &path,
        0,
        full_path.as_deref(),
        None,
        witness.as_ref(),
        min_created_sec,
    );
    // A receipt can predate the most recent wait refresh. Its cutoff
    // must not freeze the age of an unrelated open question.
    check_modal_clock(&mut scan, req.since_ms, wall_clock_sec());
    let Some(batch_id) = batch_id else {
        let evidence = "inspected Antigravity transcript.jsonl";
        return Ok(check_reply(false, scan.latest_model_step, evidence));
    };
    let confirmed = |evidence| Ok(check_reply(true, Some(batch_id.to_string()), evidence));
    // Pre-cutover legacy crash recovery (F3): only when this pending batch did NOT carry a
    // user-mode `pre_step:` / `user_input_step:` marker may a legacy SYSTEM_MESSAGE confirm it.
    if let Some(step) = scan.matched_step.filter(|_| !is_user_mode_marker) {
        return confirmed(format!("inspected Antigravity transcript.jsonl (confirmed {step})"));
    }
    let steps = UserInputStepConstraint::from_marker(req.last_known_marker.as_deref());
    if let (true, Some(witness), Some(steps)) = (user_mode, &witness, steps) {
        let query = ReceiptQuery { steps, target: UserInputTarget::Witness(witness), min_created_sec };
        if let Some((file, step)) = query.find((Some(&path), 0), (full_path.as_deref(), None)) {
            return confirmed(format!(
                "inspected Antigravity {file} (confirmed USER_INPUT USER_EXPLICIT DONE at step_index={step})"
            ));
        }
    }
    let evidence = if scan.waiting_on_user {
        "waiting_on_user: inspected Antigravity transcript.jsonl (modal/ask_question open)"
    } else if is_user_mode_marker || bindings.is_model_bound(mailbox, &req.target_session) {
        "no matching USER_INPUT USER_EXPLICIT DONE transcript witness found for user-mode batch"
    } else {
        "inspected Antigravity transcript.jsonl"
    };
    Ok(check_reply(false, None, evidence))
}
