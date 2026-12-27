//! A stand-in for the Grok daemon: HTTP/2 on a Unix socket, spoken to by the real curl.

use crate::codex::Calls;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// `/agent.v1.AgentHostService/` and the methods behind it, as curl packs them (HPACK, Huffman).
const SERVICE: &[u8] = &[96, 115, 22, 164, 175, 220, 43, 195, 49, 106, 78, 51, 161, 59, 139, 103, 115, 16, 172];
const METHODS: &[(&str, &[u8])] = &[
    (
        "PushAgentHostSessionPermissions",
        &[107, 181, 19, 195, 49, 106, 78, 51, 161, 59, 138, 132, 24, 245, 107, 45, 148, 153, 8, 49, 234, 71],
    ),
    ("SetSessionArchived", &[110, 42, 119, 21, 8, 49, 234, 134, 194, 78, 110, 229, 147]),
    ("SetSessionTitle", &[110, 42, 119, 21, 8, 49, 234, 222, 100, 208, 95]),
    ("CreateSession", &[94, 176, 163, 73, 119, 21, 8, 49, 234]),
    ("ListSessions", &[103, 50, 19, 184, 168, 65, 143, 82, 63]),
    ("ListModels", &[103, 50, 19, 160, 242, 22, 132, 127]),
    ("SendMessage", &[110, 45, 82, 104, 42, 16, 57, 139]),
];

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const SETTINGS: u8 = 4;
const END_STREAM: u8 = 1;
const END_HEADERS: u8 = 4;

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = (payload.len() as u32).to_be_bytes()[1..].to_vec();
    frame.extend([kind, flags]);
    frame.extend(stream.to_be_bytes());
    frame.extend(payload);
    frame
}

fn method(headers: &[u8]) -> &'static str {
    let path = headers.windows(SERVICE.len()).position(|w| w == SERVICE);
    let rest = path.map_or(&[][..], |at| &headers[at + SERVICE.len()..]);
    let known = METHODS.iter().find(|(_, packed)| rest.starts_with(packed));
    known.map_or("Unknown", |(name, _)| name)
}

fn converse(
    mut stream: UnixStream,
    calls: &Calls,
    handler: &dyn Fn(&str, &Value) -> (u16, Value),
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.read_exact(&mut [0; 24])?;
    stream.write_all(&frame(SETTINGS, 0, 0, &[]))?;
    let (mut id, mut name, mut data, mut ended) = (1, "Unknown", Vec::new(), false);
    while !ended {
        let mut head = [0; 9];
        stream.read_exact(&mut head)?;
        let mut payload = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
        stream.read_exact(&mut payload)?;
        let (kind, flags) = (head[3], head[4]);
        match kind {
            SETTINGS if flags == 0 => stream.write_all(&frame(SETTINGS, 1, 0, &[]))?,
            HEADERS => {
                id = u32::from_be_bytes(head[5..].try_into().unwrap());
                name = method(&payload);
            }
            DATA => data.extend(payload),
            _ => {}
        }
        ended = matches!(kind, HEADERS | DATA) && flags & END_STREAM != 0;
    }
    let body = serde_json::from_slice(&data).unwrap_or_else(|_| json!({}));
    calls.lock().unwrap().push((name.into(), body.clone()));
    let (status, answer) = handler(name, &body);
    let status = match status {
        200 => &[0x88][..],
        _ => &[0x48, 3, b'5', b'0', b'0'],
    };
    stream.write_all(&frame(HEADERS, END_HEADERS, id, status))?;
    stream.write_all(&frame(DATA, END_STREAM, id, answer.to_string().as_bytes()))?;
    stream.shutdown(Shutdown::Write)?;
    // curl may still acknowledge; closing before that would reset the connection.
    stream.set_read_timeout(Some(Duration::from_millis(50)))?;
    stream.read(&mut [0; 64]).map(drop)
}

/// Serves until the test ends. The handler answers with 200 or with an error of 500.
pub fn serve(socket: &Path, handler: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static) -> Calls {
    let listener = UnixListener::bind(socket).unwrap();
    let (calls, handler) = (Calls::default(), Arc::new(handler));
    let seen = calls.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (seen, handler) = (seen.clone(), handler.clone());
            std::thread::spawn(move || converse(stream, &seen, &*handler));
        }
    });
    calls
}
