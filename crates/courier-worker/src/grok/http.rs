//! One HTTP/2 POST to the Grok Build agent-host socket.

use super::require_socket;
use crate::model::clip;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// One POST. No retry, no HTTP/1 fallback, no window.
pub fn curl_post(socket: &Path, method: &str, body: &Value) -> Result<Value, String> {
    if method == "DeleteSession" || method == "DeleteSessions" {
        return Err("refusing DeleteSession".into());
    }
    require_socket(socket)?;
    let url = format!("http://localhost/agent.v1.AgentHostService/{method}");
    let output = Command::new("/usr/bin/curl")
        .args("-sS -m 25 --http2-prior-knowledge --unix-socket".split(' '))
        .arg(socket)
        .args(["-H", "content-type: application/json"])
        .args(["-H", "connect-protocol-version: 1"])
        .args(["-d", &body.to_string(), "-w", "\n%{http_code}"])
        .arg(url)
        .output()
        .map_err(|err| format!("cannot run /usr/bin/curl: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if !output.status.success() && stdout.trim().is_empty() {
        let code = output.status.code().unwrap_or(-1);
        return Err(format!("{method} failed: curl exit {code}: {stderr}"));
    }
    let (answer, status) = stdout
        .rsplit_once('\n')
        .and_then(|(answer, code)| Some((answer, code.trim().parse::<u16>().ok()?)))
        .unwrap_or((&stdout, 0));
    if status != 200 {
        let detail = match stderr {
            "" => String::new(),
            stderr => format!(" ({stderr})"),
        };
        return Err(format!("{method} HTTP {status}: {}{detail}", clip(answer)));
    }
    let answer = answer.trim();
    let start = clip(answer);
    match serde_json::from_str(if answer.is_empty() { "{}" } else { answer }) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(format!("{method}: response is not an object: {start}")),
        Err(err) => Err(format!("{method}: response is not JSON ({err}): {start}")),
    }
}
