//! The loopback OTLP/HTTP JSON receiver agents send their telemetry to (ADR-158).
//!
//! One request per connection: `POST /v1/logs` is counted and saved, `/v1/metrics` and `/v1/traces`
//! are read and dropped. Loopback only, no TLS, no keep-alive; a request must carry
//! `x-h0x-token` (`telemetry::token`) and no `Origin`.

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
    let (mut token, mut origin) = (false, false);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { return 400 };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return 400;
        }
        origin |= name.eq_ignore_ascii_case("origin");
        token |= name.eq_ignore_ascii_case("x-h0x-token") && value.trim() == crate::telemetry::token();
        if name.eq_ignore_ascii_case("content-length") {
            let digits = value.trim();
            match digits.bytes().all(|b| b.is_ascii_digit()).then(|| digits.parse::<usize>()).and_then(Result::ok) {
                Some(n) if length.is_none() => length = Some(n),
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
    if !token || origin {
        return 403;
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
    // Off the runtime thread: parsing and saving take a while.
    let state = state.to_path_buf();
    let counted = tokio::task::spawn_blocking(move || {
        crate::telemetry::ingest_logs(&body).map(|_| crate::telemetry::save(&state))
    });
    if matches!(counted.await, Ok(Ok(()))) { 200 } else { 400 }
}

async fn reply(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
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

    /// `raw` with the token header added after its request line.
    fn signed(raw: &str) -> String {
        raw.replacen("\r\n", &format!("\r\nx-h0x-token: {}\r\n", crate::telemetry::token()), 1)
    }

    async fn send(addr: std::net::SocketAddr, raw: &str) -> String {
        exchange(addr, &signed(raw)).await
    }

    async fn exchange(addr: std::net::SocketAddr, raw: &str) -> String {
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
        s.write_all(signed("POST /v1/logs HTTP/1.1\r\ncontent-length: 10\r\n\r\n12").as_bytes()).await.unwrap();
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

    #[tokio::test]
    async fn telemetry_http_takes_a_body_of_exactly_the_cap_and_refuses_an_empty_one() {
        let (addr, dir) = up("cap-exact").await;
        let json = r#"{"resourceLogs":[]}"#;
        let full = format!("{json}{}", " ".repeat(MAX_BODY - json.len()));
        let out = send(addr, &post("/v1/logs", &full)).await;
        assert!(out.starts_with("HTTP/1.1 200"), "{}", &out[..out.len().min(200)]);
        assert!(dir.join("agent-usage.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(send(addr, &post("/v1/logs", "")).await.starts_with("HTTP/1.1 400"));
        assert!(send(addr, &post("/v1/metrics", "")).await.starts_with("HTTP/1.1 200"));
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_content_length_forms() {
        let (addr, dir) = up("length-forms").await;
        let with = |header: &str| format!("POST /v1/metrics HTTP/1.1\r\n{header}\r\n\r\n{{}}");
        for ok in
            ["Content-Length: 2", "CONTENT-LENGTH: 2", "content-length:2", "Content-Length: 0002", "Content-Length: 2 "]
        {
            let out = send(addr, &with(ok)).await;
            assert!(out.starts_with("HTTP/1.1 200"), "{ok:?}: {out}");
        }
        for bad in [
            "Content-Length: -1",
            "Content-Length: +5",
            "Content-Length:",
            "Content-Length: 2, 2",
            "Content-Length: 2\r\nContent-Length: 2",
            "Content-Length: 99999999999999999999999999",
            "Content-Length: 0x2",
        ] {
            let out = send(addr, &with(bad)).await;
            assert!(out.starts_with("HTTP/1.1 400"), "{bad:?}: {out}");
        }
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_malformed_heads_are_400() {
        let (addr, dir) = up("heads").await;
        let no_colon = "POST /v1/logs HTTP/1.1\r\ncontent-length 2\r\n\r\n{}";
        assert!(send(addr, no_colon).await.starts_with("HTTP/1.1 400"));
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"POST /v1/logs HTTP/1.1\r\nx-name: \xff\xfe\r\ncontent-length: 2\r\n\r\n{}").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_head_over_the_cap_is_431() {
        let (addr, dir) = up("head-cap").await;
        let raw = format!("POST /v1/logs HTTP/1.1\r\nx-pad: {}\r\ncontent-length: 2\r\n\r\n{{}}", "a".repeat(MAX_HEAD));
        let out = send(addr, &raw).await;
        assert!(out.starts_with("HTTP/1.1 431"), "{out}");
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_paths_match_exactly_and_http_1_0_works() {
        let (addr, dir) = up("paths").await;
        for path in ["/v1/logs?x=1", "/v1/logs/", "//v1/logs", "/V1/LOGS", "v1/logs", "/v1/logs#x", ""] {
            let out = send(addr, &post(path, LOGS)).await;
            assert!(out.starts_with("HTTP/1.1 404"), "{path:?}: {out}");
        }
        let lower = format!("post /v1/logs HTTP/1.1\r\ncontent-length: {}\r\n\r\n{LOGS}", LOGS.len());
        assert!(send(addr, &lower).await.starts_with("HTTP/1.1 405"));
        assert!(!dir.exists());
        let old = format!("POST /v1/logs HTTP/1.0\r\nContent-Length: {}\r\n\r\n{LOGS}", LOGS.len());
        assert!(send(addr, &old).await.starts_with("HTTP/1.1 200"));
        assert!(dir.join("agent-usage.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn telemetry_http_a_body_cut_short_by_the_client_is_400() {
        let (addr, dir) = up("short").await;
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(signed("POST /v1/logs HTTP/1.1\r\ncontent-length: 10\r\n\r\n{}").as_bytes()).await.unwrap();
        s.shutdown().await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn telemetry_http_replies_never_echo_the_request() {
        let (addr, dir) = up("echo").await;
        let identity = r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"user.email","value":{"stringValue":"who@example.com"}},{"key":"organization.id","value":{"stringValue":"org-9999"}}]},"scopeLogs":[{"logRecords":[{"attributes":[{"key":"event.name","value":{"stringValue":"api_request"}},{"key":"prompt","value":{"stringValue":"secret prompt"}}]}]}]}]}"#;
        let broken = &identity[..identity.len() - 1];
        let requests = [
            post("/v1/logs", identity),
            post("/v1/logs", broken),
            post("/who@example.com", identity),
            "GET /v1/logs HTTP/1.1\r\nx-email: who@example.com\r\nx-org: org-9999\r\n\r\n".to_string(),
        ];
        for (raw, status) in requests.iter().zip(["200", "400", "404", "405"]) {
            let out = send(addr, raw).await;
            assert!(out.starts_with(&format!("HTTP/1.1 {status}")), "{out}");
            let body = out.split_once("\r\n\r\n").map_or("", |(_, b)| b);
            assert_eq!(body, if status == "200" { "{}" } else { "" });
            for secret in ["example.com", "org-9999", "secret"] {
                assert!(!out.contains(secret), "{secret} echoed: {out}");
            }
        }
        let saved = std::fs::read_to_string(dir.join("agent-usage.json")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        for secret in ["example.com", "org-9999", "secret"] {
            assert!(!saved.contains(secret), "{secret} saved");
        }
    }

    #[tokio::test]
    async fn telemetry_http_counts_only_with_the_right_token_and_without_an_origin() {
        let (addr, dir) = up("token").await;
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("agent-usage.json");
        let token = crate::telemetry::token();
        assert!(token.len() == 32 && token == crate::telemetry::token(), "made once");
        let post = |path: &str, headers: &str, body: &str| {
            format!("POST {path} HTTP/1.1\r\n{headers}content-length: {}\r\n\r\n{body}", body.len())
        };
        let right = format!("x-h0x-token: {token}\r\n");
        let refused_logs = LOGS.replace(r#""stringValue":"m""#, r#""stringValue":"refused-model""#);
        assert_ne!(refused_logs, LOGS);
        for headers in [
            String::new(),
            "x-h0x-token:\r\n".into(),
            "x-h0x-token: \r\n".into(),
            format!("x-h0x-token: {}\r\n", "0".repeat(32)),
            format!("x-h0x-token: {}\r\n", &token[..31]),
            format!("x-h0x-token: {token}0\r\n"),
            format!("x-h0x-token: {}\r\n", token.to_uppercase()),
            format!("x-h0x-token: \"{token}\"\r\n"),
            format!("x-h0x-token: {} {}\r\n", &token[..16], &token[16..]),
            "x-h0x-token: wrong\r\n".repeat(2),
            format!("x-h0x-tokens: {token}\r\n"),
            format!("authorization: Bearer {token}\r\n"),
            format!("{right}origin: https://example.com\r\n"),
            format!("Origin: http://127.0.0.1\r\n{right}"),
            format!("{right}ORIGIN: null\r\n"),
            format!("{right}oRiGiN:\r\n"),
            format!("{right}origin:   \r\n"),
            format!("{right}origin: a\r\norigin: b\r\n"),
        ] {
            std::fs::write(&file, "as it was").unwrap();
            for path in ["/v1/logs", "/v1/metrics", "/v1/traces"] {
                let out = exchange(addr, &post(path, &headers, &refused_logs)).await;
                assert!(out.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{path} {headers:?}: {out}");
                assert!(!out.contains(token), "{out}");
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "as it was", "{headers:?}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "{headers:?}");
        }
        for headers in [
            right.clone(),
            format!("X-H0X-Token: {token}\r\n"),
            format!("x-h0x-token:{token}\r\n"),
            format!("x-h0x-token: \t {token} \t\r\n"),
            right.repeat(2),
            format!("{right}original: x\r\nx-origin: y\r\n"),
        ] {
            std::fs::write(&file, "as it was").unwrap();
            let out = exchange(addr, &post("/v1/logs", &headers, LOGS)).await;
            assert!(out.starts_with("HTTP/1.1 200"), "{headers:?}: {out}");
            let saved = std::fs::read_to_string(&file).unwrap();
            assert!(saved.contains("\"m\""), "{headers:?}: {saved}");
            assert!(!saved.contains("refused-model") && !saved.contains(token), "{saved}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
