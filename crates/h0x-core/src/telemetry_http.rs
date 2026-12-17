//! The loopback OTLP/HTTP JSON receiver agents send their telemetry to (ADR-158).
//!
//! One request per connection: `POST /v1/logs` is counted and saved, `/v1/metrics` and `/v1/traces`
//! are read and dropped. No TLS, no auth (loopback only), no keep-alive.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Connections served at once; more get a 503.
const MAX_CONNECTIONS: usize = 16;
/// A whole request (head and body) must arrive this fast.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest request body taken.
const MAX_BODY: usize = 1024 * 1024;
/// The largest request head taken.
const MAX_HEAD: usize = 8 * 1024;

/// Binds an ephemeral loopback port, remembers it for `telemetry::port` and serves it. A bind failure
/// is logged and ignored: telemetry is optional.
pub async fn start(state: PathBuf) {
    match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await {
        Ok(listener) => match listener.local_addr() {
            Ok(addr) => {
                crate::telemetry::set_port(addr.port());
                tokio::spawn(serve(listener, state));
            }
            Err(e) => eprintln!("telemetry receiver: {e}"),
        },
        Err(e) => eprintln!("telemetry receiver: {e}"),
    }
}

/// Accepts connections on `listener` forever.
pub async fn serve(listener: TcpListener, state: PathBuf) {
    let open = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(state);
    while let Ok((mut stream, _)) = listener.accept().await {
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            tokio::spawn(async move { reply(&mut stream, 503, "").await });
            continue;
        }
        let (open, state) = (open.clone(), state.clone());
        tokio::spawn(async move {
            let status = tokio::time::timeout(READ_TIMEOUT, handle(&mut stream, &state)).await.unwrap_or(408);
            reply(&mut stream, status, if status == 200 { "{}" } else { "" }).await;
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Reads one request and returns the status to answer with.
async fn handle(stream: &mut TcpStream, state: &Path) -> u16 {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if buf.len() > MAX_HEAD {
            return 431;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return 400,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    if end > MAX_HEAD {
        return 431;
    }
    let Ok(head) = std::str::from_utf8(&buf[..end]) else { return 400 };
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or("").split(' ');
    let (method, path) = (request.next().unwrap_or(""), request.next().unwrap_or(""));
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { return 400 };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return 400;
        }
        if name.eq_ignore_ascii_case("content-length") {
            match value.trim().parse::<usize>() {
                Ok(n) if length.is_none() => length = Some(n),
                _ => return 400,
            }
        }
    }
    let logs = match path {
        "/v1/logs" => true,
        "/v1/metrics" | "/v1/traces" => false,
        _ => return 404,
    };
    if method != "POST" {
        return 405;
    }
    let Some(length) = length else { return 411 };
    if length > MAX_BODY {
        return 413;
    }
    let mut body = buf.split_off(end + 4);
    body.truncate(length);
    let missing = length - body.len();
    if missing > 0 {
        let start = body.len();
        body.resize(length, 0);
        if stream.read_exact(&mut body[start..]).await.is_err() {
            return 400;
        }
    }
    if !logs {
        return 200;
    }
    match crate::telemetry::ingest_logs(&body) {
        Ok(_) => {
            crate::telemetry::save(state);
            200
        }
        Err(_) => 400,
    }
}

async fn reply(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const LOGS: &str = r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"attributes":[{"key":"event.name","value":{"stringValue":"api_request"}},{"key":"model","value":{"stringValue":"m"}},{"key":"input_tokens","value":{"intValue":"3"}}]}]}]}]}"#;

    async fn up(name: &str) -> (std::net::SocketAddr, PathBuf) {
        let dir = std::env::temp_dir().join(format!("h0x-telemetry-http-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, dir.clone()));
        (addr, dir)
    }

    async fn send(addr: std::net::SocketAddr, raw: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(raw.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    fn post(path: &str, body: &str) -> String {
        format!("POST {path} HTTP/1.1\r\ncontent-length: {}\r\n\r\n{body}", body.len())
    }

    #[tokio::test]
    async fn telemetry_http_logs_are_counted_and_saved() {
        let (addr, dir) = up("logs").await;
        let out = send(addr, &post("/v1/logs", LOGS)).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert!(out.ends_with("{}"), "{out}");
        assert!(out.contains("content-type: application/json"));
        assert!(dir.join("agent-usage.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn telemetry_http_metrics_and_traces_are_ignored() {
        let (addr, dir) = up("ignored").await;
        for path in ["/v1/metrics", "/v1/traces"] {
            let out = send(addr, &post(path, "not json")).await;
            assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        }
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_rejects_bad_requests() {
        let (addr, dir) = up("bad").await;
        let big = format!("POST /v1/logs HTTP/1.1\r\ncontent-length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(send(addr, &big).await.starts_with("HTTP/1.1 413"));
        assert!(send(addr, &post("/v1/other", "{}")).await.starts_with("HTTP/1.1 404"));
        assert!(send(addr, "GET /v1/logs HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 405"));
        assert!(send(addr, "POST /v1/logs HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 411"));
        assert!(send(addr, "POST /v1/logs HTTP/1.1\r\ncontent-length: x\r\n\r\n").await.starts_with("HTTP/1.1 400"));
        let chunked = "POST /v1/logs HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n";
        assert!(send(addr, chunked).await.starts_with("HTTP/1.1 400"));
        assert!(send(addr, &post("/v1/logs", "{nope")).await.starts_with("HTTP/1.1 400"));
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_slow_client_times_out() {
        let (addr, _dir) = up("slow").await;
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"POST /v1/logs HTTP/1.1\r\ncontent-length: 10\r\n\r\n12").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 408"), "{out}");
    }

    #[tokio::test]
    async fn telemetry_http_caps_connections() {
        let (addr, _dir) = up("cap").await;
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            held.push(TcpStream::connect(addr).await.unwrap());
        }
        // Let the accept loop take all of them before the extra one.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(send(addr, "").await.starts_with("HTTP/1.1 503"));
    }

    #[tokio::test]
    async fn telemetry_http_binds_loopback_only() {
        crate::telemetry_http::start(std::env::temp_dir().join("h0x-telemetry-http-bind")).await;
        let port = crate::telemetry::port().expect("port set");
        assert!(TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await.is_ok());
    }
}
