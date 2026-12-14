//! Test-only helpers: a tiny OpenAI-compatible chat server.

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves one reply per request, in order; after the queue empties it keeps
/// repeating the last one.
pub struct ChatServer {
    pub base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ChatServer {
    pub async fn start(replies: Vec<String>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let replies = Arc::new(Mutex::new(replies));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                let replies = Arc::clone(&replies);
                tokio::spawn(async move {
                    let Some(body) = read_json_body(&mut socket).await else {
                        return;
                    };
                    seen.lock().unwrap().push(body);
                    let content = {
                        let mut replies = replies.lock().unwrap();
                        if replies.len() > 1 {
                            replies.remove(0)
                        } else {
                            replies.first().cloned().unwrap_or_default()
                        }
                    };
                    let payload = serde_json::to_string(&json!({
                        "choices": [{"message": {"content": content}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }))
                    .unwrap();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            requests,
        }
    }

    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Body of the nth request, as the model would have seen it.
    pub fn request(&self, index: usize) -> Option<Value> {
        self.requests.lock().unwrap().get(index).cloned()
    }
}

async fn read_json_body(socket: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        let Some(head) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buf[..head]).to_ascii_lowercase();
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or_default();
        if buf.len() >= head + 4 + length {
            return serde_json::from_slice(&buf[head + 4..head + 4 + length]).ok();
        }
    }
}
