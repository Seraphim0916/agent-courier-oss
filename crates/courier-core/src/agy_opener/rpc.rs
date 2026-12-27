//! Loopback Connect-RPC to the Antigravity language server.
use super::*;

const CONVERSATION_SERVICE: &str = "product.v1.ConversationService";
const LANGUAGE_SERVER_SERVICE: &str = "exa.language_server_pb.LanguageServerService";

pub fn validate_loopback_ls_address(addr: &str) -> Result<(&str, u16)> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        bail!("ANTIGRAVITY_LS_ADDRESS is empty");
    }
    let (host, port_str) = match trimmed.strip_prefix('[') {
        Some(rest) => {
            rest.split_once("]:").ok_or_else(|| anyhow!("invalid bracketed ANTIGRAVITY_LS_ADDRESS '{trimmed}'"))?
        }
        None => trimmed
            .rsplit_once(':')
            .ok_or_else(|| anyhow!("ANTIGRAVITY_LS_ADDRESS '{trimmed}' must be host:port"))?,
    };
    let port: u16 =
        port_str.parse().with_context(|| format!("invalid port in ANTIGRAVITY_LS_ADDRESS '{trimmed}'"))?;
    if port == 0 {
        bail!("port in ANTIGRAVITY_LS_ADDRESS cannot be 0");
    }
    if !host.eq_ignore_ascii_case("localhost") && host != "127.0.0.1" && host != "::1" {
        bail!("refusing non-loopback ANTIGRAVITY_LS_ADDRESS host '{host}'");
    }
    Ok((host, port))
}

fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = input.windows(2).position(|w| w == b"\r\n") else {
            bail!("truncated chunked transfer-encoding size line");
        };
        let size_line = std::str::from_utf8(&input[..line_end]).context("invalid UTF-8 in chunk size line")?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size =
            usize::from_str_radix(hex_part, 16).with_context(|| format!("invalid chunk size '{hex_part}'"))?;
        input = &input[line_end + 2..];
        if chunk_size == 0 {
            return Ok(out);
        }
        if input.len() < chunk_size + 2 {
            bail!("truncated chunked transfer-encoding payload");
        }
        out.extend_from_slice(&input[..chunk_size]);
        if &input[chunk_size..chunk_size + 2] != b"\r\n" {
            bail!("missing CRLF after chunk payload");
        }
        input = &input[chunk_size + 2..];
    }
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        bail!("incomplete HTTP response headers from Language Server");
    };
    let hdr_text = std::str::from_utf8(&raw[..hdr_end]).context("invalid UTF-8 in HTTP headers")?;
    let mut lines = hdr_text.split("\r\n");
    let status_code: u16 = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line"))?
        .parse()
        .context("invalid HTTP status code")?;
    let mut is_chunked = false;
    let mut content_len: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }

    let body_raw = &raw[hdr_end + 4..];
    let body = if is_chunked {
        decode_chunked_body(body_raw)?
    } else if let Some(len) = content_len {
        if body_raw.len() < len {
            let got = body_raw.len();
            bail!("truncated HTTP body (got {got} of {len} bytes)");
        }
        body_raw[..len].to_vec()
    } else {
        body_raw.to_vec()
    };
    Ok((status_code, body))
}

impl OpenerConfig {
    async fn call_rpc(&self, service: &str, method: &str, payload: &Value) -> Result<Value> {
        validate_loopback_ls_address(&self.ls_address)?;
        let address = self.ls_address.trim();
        let body = serde_json::to_vec(payload)?;
        let exchange = async {
            let mut stream = TcpStream::connect(address)
                .await
                .with_context(|| format!("cannot connect to ANTIGRAVITY_LS_ADDRESS '{address}'"))?;
            let head = format!(
                "POST /{service}/{method} HTTP/1.1\r\n\
                 Host: {address}\r\n\
                 Content-Type: application/json\r\n\
                 Connect-Protocol-Version: 1\r\n\
                 x-antigravity-csrf-token: {}\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                self.csrf_token.expose(),
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(&body).await?;
            let mut reply = Vec::with_capacity(1024);
            let mut limited = stream.take(MAX_HTTP_RESPONSE_BYTES as u64 + 1);
            limited.read_to_end(&mut reply).await?;
            if reply.len() > MAX_HTTP_RESPONSE_BYTES {
                bail!("{method} HTTP response exceeded 2 MiB limit");
            }
            Ok(reply)
        };
        let reply = tokio::time::timeout(HTTP_TIMEOUT, exchange)
            .await
            .map_err(|_| anyhow!("{method} timed out after {}s", HTTP_TIMEOUT.as_secs()))??;
        let (status, body) = parse_http_response(&reply)?;
        let text = self.csrf_token.redact(&String::from_utf8_lossy(&body));
        if !(200..300).contains(&status) {
            let snippet: String = text.chars().take(400).collect();
            bail!("{method} failed with HTTP {status}: {snippet}");
        }
        serde_json::from_str(&text).with_context(|| format!("{method} returned invalid JSON"))
    }

    /// The new conversation's id and, when the reply tells it, its model.
    pub(super) async fn create_conversation(
        &self,
        project_id: &str,
        title: &str,
        model: Option<&str>,
        prompt: &str,
    ) -> Result<(String, Option<String>)> {
        let mut payload = json!({ "projectId": project_id, "title": title, "prompt": [] });
        if let Some(model) = trimmed(model) {
            payload["model"] = json!(model);
        }
        if !prompt.is_empty() {
            payload["prompt"] = json!([{ "text": prompt }]);
        }
        let call = self.call_rpc(CONVERSATION_SERVICE, "CreateConversation", &payload);
        let reply = call.await?;
        let text = |path: &str| reply.pointer(path).and_then(Value::as_str);
        let id = text("/conversation/id")
            .or_else(|| text("/id"))
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("CreateConversation response contained no conversation.id"))?;
        let model = text("/conversation/model")
            .or_else(|| text("/conversation/metadata/model"))
            .or_else(|| text("/model"));
        Ok((id.to_string(), trimmed(model).map(str::to_string)))
    }

    /// Fork `source` into the same workspace. Refuses a source of another Antigravity project.
    pub(super) async fn fork_conversation(
        &self,
        source: &str,
        project_id: &str,
        at_step: Option<i64>,
    ) -> Result<(String, Option<String>)> {
        let origin = self.conversation(source).await?;
        if origin.project_id.as_deref() != Some(project_id) {
            bail!("conversation '{source}' does not belong to this Antigravity project; not forking it");
        }
        let step = at_step.or_else(|| last_finished_step(&self.transcript(source)?)).ok_or_else(|| {
            anyhow!("conversation '{source}' has no finished turn to fork from; wait until it is idle")
        })?;
        let payload = json!({
            "sourceCascadeId": source, "targetForkWorkspace": "FORK_TARGET_CURRENT_WORKSPACE", "forkAtStepIndex": step,
        });
        let call = self.call_rpc(LANGUAGE_SERVER_SERVICE, "ForkConversation", &payload);
        let reply = call.await?;
        let id = reply["newCascadeId"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && *s != source)
            .ok_or_else(|| anyhow!("ForkConversation response contained no new conversation id"))?;
        Ok((id.to_string(), self.reported_model(source)))
    }

    /// First message of a fork: it brings the history along, so its new role is told as a message.
    pub(super) async fn send_first_message(&self, conversation_id: &str, text: &str) -> Result<()> {
        let payload = json!({ "recipient": conversation_id, "content": text });
        self.call_rpc(LANGUAGE_SERVER_SERVICE, "SendAgentMessage", &payload).await?;
        Ok(())
    }

    /// Set the title or the archived flag of a conversation.
    pub(super) async fn annotate(&self, conversation_id: &str, annotations: Value) -> Result<()> {
        let payload = json!({ "conversationId": conversation_id, "annotations": annotations });
        self.call_rpc(CONVERSATION_SERVICE, "UpdateConversation", &payload).await?;
        Ok(())
    }

    pub(super) async fn conversation(&self, id: &str) -> Result<ConversationSnapshot> {
        let query = json!({ "conversationId": id });
        let call = self.call_rpc(CONVERSATION_SERVICE, "GetConversation", &query);
        let reply = call.await?;
        let conversation = reply.get("conversation").unwrap_or(&reply);
        let annotations = &conversation["annotations"];
        let project_id = conversation["metadata"]["projectId"].as_str();
        Ok(ConversationSnapshot {
            title: annotations["title"].as_str().unwrap_or("").to_string(),
            archived: annotations["archived"].as_bool().unwrap_or(false),
            project_id: project_id.filter(|s| !s.is_empty()).map(str::to_string),
        })
    }

    fn transcript(&self, conversation_id: &str) -> Option<String> {
        let dir = self.transcript_root.join(conversation_id);
        fs::read_to_string(dir.join(".system_generated/logs/transcript.jsonl")).ok()
    }

    /// The newest entry counts: a conversation can have changed its model.
    fn reported_model(&self, conversation_id: &str) -> Option<String> {
        let transcript = self.transcript(conversation_id)?;
        let mut docs = newest_first(&transcript);
        docs.find_map(|doc| trimmed(doc["model"].as_str()).map(str::to_string))
    }

    pub(super) async fn wait_for_reported_model(&self, conversation_id: &str) -> Option<String> {
        let wait_ms = std::env::var("PROJECT_AGY_OPENER_MODEL_WAIT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n >= 20)
            .unwrap_or(12_000);
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let model = self.reported_model(conversation_id);
            if model.is_some() || Instant::now() >= deadline {
                return model;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
}

fn newest_first(transcript: &str) -> impl Iterator<Item = Value> + '_ {
    transcript.lines().rev().filter_map(|line| serde_json::from_str(line).ok())
}

/// Antigravity forks only at the end of a turn: the last step of an idle conversation, or the
/// step right before a user message. A running turn is left out.
fn last_finished_step(transcript: &str) -> Option<i64> {
    let mut steps = newest_first(transcript).filter(|doc| doc["step_index"].is_i64()).peekable();
    let last = steps.peek()?;
    let calls = last["tool_calls"].as_array().map_or(0, Vec::len);
    if last["type"] == "PLANNER_RESPONSE" && last["status"] == "DONE" && calls == 0 {
        return last["step_index"].as_i64();
    }
    steps
        .find(|doc| doc["type"] == "USER_INPUT")
        .and_then(|doc| doc["step_index"].as_i64())
        .filter(|step| *step > 0)
        .map(|step| step - 1)
}

pub(super) struct ConversationSnapshot {
    pub(super) title: String,
    pub(super) archived: bool,
    pub(super) project_id: Option<String>,
}
