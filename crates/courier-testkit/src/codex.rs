//! A loopback Codex app-server and the v2 bodies of codex-cli 0.177.3.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

pub fn read(thread_id: &str, status: Value) -> Value {
    json!({"thread":{
        "id":thread_id, "sessionId":thread_id, "status":status, "turns":[],
        "canAcceptDirectInput":true, "updatedAt":1, "createdAt":1,
        "cwd":"/fixture", "projectId":null, "cliVersion":"0.177.3",
        "ephemeral":false, "source":"cli", "modelProvider":"fixture", "preview":""
    }})
}

pub fn resume(thread_id: &str) -> Value {
    let thread = read(thread_id, json!({"type":"idle"}));
    json!({
        "thread":thread["thread"], "approvalPolicy":"on-request", "approvalsReviewer":"user",
        "model":"mock", "modelProvider":"fixture", "cwd":"/fixture",
        "sandbox":{"type":"readOnly","networkAccess":false}
    })
}

pub type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// Serves every connection until the test ends. The handler gets method and parameters and
/// returns the result, or `{"error": …}`; `None` closes the connection without an answer.
/// So does a call before the client has said `initialized`.
pub async fn serve(handler: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static) -> (String, Calls) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (calls, handler) = (Calls::default(), Arc::new(handler));
    let seen = calls.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (seen, handler) = (seen.clone(), handler.clone());
            tokio::spawn(async move {
                let Ok(mut socket) = accept_async(stream).await else {
                    return;
                };
                let mut ready = false;
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let call: Value = serde_json::from_str(&text).unwrap();
                    let method = call["method"].as_str().unwrap();
                    if method == "initialized" {
                        ready = true;
                        continue;
                    }
                    if !ready && method != "initialize" {
                        return;
                    }
                    seen.lock().unwrap().push((method.into(), call["params"].clone()));
                    let Some(answer) = handler(method, &call["params"]) else {
                        return;
                    };
                    let mut reply = match answer.get("error") {
                        Some(_) => answer,
                        None => json!({"result":answer}),
                    };
                    reply["id"] = call["id"].clone();
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, calls)
}
