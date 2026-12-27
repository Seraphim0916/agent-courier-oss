//! A loopback HTTP server that answers JSON, in place of a language server.

use serde_json::Value;
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
pub struct Call {
    /// Request line and headers, as sent.
    pub head: String,
    pub body: Value,
}

impl Call {
    pub fn is(&self, method: &str) -> bool {
        self.head.lines().next().unwrap().contains(&format!("/{method} "))
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

async fn receive(socket: &mut TcpStream) -> Option<Call> {
    let mut reader = BufReader::new(socket);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).await.ok()? == 0 {
            return None;
        }
    }
    let mut call = Call { head, body: Value::Null };
    let length = call.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.ok()?;
    call.body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(call)
}

/// The handler gets the running number of the call (from 1) and answers status and body.
/// Odd answers go out chunked, even ones with a length, so clients meet both.
pub async fn serve<F>(
    handler: impl Fn(usize, Call) -> F + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Call>>>)
where
    F: Future<Output = (u16, String)> + Send,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (calls, handler) = (Arc::<Mutex<Vec<Call>>>::default(), Arc::new(handler));
    let seen = calls.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (seen, handler) = (seen.clone(), handler.clone());
            tokio::spawn(async move {
                let Some(call) = receive(&mut socket).await else {
                    return;
                };
                let number = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(call.clone());
                    seen.len()
                };
                let (status, body) = handler(number, call).await;
                let framed = if number % 2 == 1 {
                    let (a, b) = body.split_at(body.len() / 2);
                    let chunks = format!("{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len());
                    format!("Transfer-Encoding: chunked\r\n\r\n{chunks}")
                } else {
                    format!("Content-Length: {}\r\n\r\n{body}", body.len())
                };
                let head = "Content-Type: application/json\r\nConnection: close";
                let answer = format!("HTTP/1.1 {status} X\r\n{head}\r\n{framed}");
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    (address, calls)
}
