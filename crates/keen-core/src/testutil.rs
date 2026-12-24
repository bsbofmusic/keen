//! Test-only helpers shared by several modules.

use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

/// Deterministic 8-dim vector for a text (not normalized; the writer and the
/// KNN path normalize).
pub fn fake_vector(text: &str) -> Vec<f32> {
    let h = Sha256::digest(text.as_bytes());
    (0..8).map(|i| h[i] as f32 - 127.5).collect()
}

/// A local OpenAI-compatible `/v1/embeddings` stub on an ephemeral loopback
/// port. Returns the base URL and a log of every input it was asked to embed.
pub fn start_stub() -> (String, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let url = start_stub_response(move |req| {
        let texts: Vec<String> = req["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap().to_string())
            .collect();
        seen.lock().unwrap().extend(texts.iter().cloned());
        let data: Vec<serde_json::Value> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| serde_json::json!({ "index": i, "embedding": fake_vector(t) }))
            .collect();
        serde_json::json!({ "data": data }).to_string()
    });
    (url, log)
}

pub fn start_stub_response(reply: impl Fn(serde_json::Value) -> String + Send + 'static) -> String {
    start_stub_with_status(move |req| ("200 OK", reply(req)))
}

pub fn start_stub_with_status(
    reply: impl Fn(serde_json::Value) -> (&'static str, String) + Send + 'static,
) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut len, mut chunked) = (0usize, false);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                let l = line.trim().to_ascii_lowercase();
                if let Some(v) = l.strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                if l.starts_with("transfer-encoding:") && l.contains("chunked") {
                    chunked = true;
                }
            }
            let mut body = Vec::new();
            if chunked {
                loop {
                    let mut size = String::new();
                    reader.read_line(&mut size).unwrap();
                    let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                    let mut part = vec![0u8; n + 2];
                    reader.read_exact(&mut part).unwrap();
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&part[..n]);
                }
            } else {
                body.resize(len, 0);
                reader.read_exact(&mut body).unwrap();
            }
            let (status, out) = reply(serde_json::from_slice(&body).unwrap());
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                out.len(),
                out
            );
        }
    });
    url
}
