use super::*;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

const T: u64 = 9_000_000;

/// The fake core: t1 a plain shell, t2 an agent blocked on a question.
fn fake_core(method: &str, params: Value) -> Result<Value, RpcError> {
    let t = params["terminal"].as_str().unwrap_or_default();
    Ok(match method {
        "terminal.get" if t == "t2" => {
            json!({"address": "t2", "state": "live", "argv": ["claude"], "cwd": "/w", "reported": true, "status": {"state": "blocked", "kind": "permission"}})
        }
        "terminal.get" => {
            json!({"address": t, "state": "live", "argv": ["/bin/sh"], "cwd": r"C:\work", "reported": false})
        }
        "terminal.list" => {
            json!({"terminals": [{"address": "t2", "argv": ["claude"], "cwd": "/w", "state": "live", "status": {"state": "blocked", "kind": "permission"}}]})
        }
        _ => json!({}),
    })
}

struct Fixture {
    web: Arc<Web>,
    dir: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(hosts: Vec<String>) -> Fixture {
    fixture_via(hosts, None)
}

/// The same, answering as a vps reverse forward for `public` when there is one.
fn fixture_via(hosts: Vec<String>, public: Option<&str>) -> Fixture {
    let bridge = crate::bridge::scratch();
    let dir = bridge.dir.clone();
    let (notices, _) = tokio::sync::broadcast::channel(16);
    let web = Web {
        bridge: Mutex::new(bridge),
        core: Box::new(fake_core),
        hosts,
        key: e2e::ServerKey::generate(),
        notices,
        public: public.map(String::from),
        serve: None,
        unauthenticated: Default::default(),
        strikes: Default::default(),
        pair_strikes: Default::default(),
        login_ips: Default::default(),
        login_users: Default::default(),
    };
    Fixture { web: Arc::new(web), dir }
}

impl Fixture {
    fn code(&self, now: u64) -> String {
        self.web.bridge.lock().unwrap().pair("web", now).unwrap().0
    }

    fn say(&self, conn: &mut Conn, name: &str, data: Value, now: u64) -> Step {
        self.web.incoming(conn, &json!({"name": name, "data": data}).to_string(), now)
    }

    /// A paired connection and its session token.
    fn paired(&self) -> (Conn, String) {
        self.paired_at(T)
    }

    /// The same, paired at `now`: sessions are checked against the real clock on a live socket.
    fn paired_at(&self, now: u64) -> (Conn, String) {
        let mut conn = phone();
        let code = self.code(now);
        let step = self.say(&mut conn, "pair", json!({"token": code, "label": "phone"}), now);
        let session = step.out[0]["data"]["session"].as_str().unwrap().to_string();
        (conn, session)
    }
}

/// Two devices' long-term keys (32-byte secrets).
const PHONE: [u8; 32] = [7; 32];
const STRANGER: [u8; 32] = [9; 32];

/// A connection that came through the handshake with the phone's device key.
fn phone() -> Conn {
    with_device(&PHONE)
}

/// A connection whose hello carried the public half of `secret`.
fn with_device(secret: &[u8; 32]) -> Conn {
    let pending = e2e::client_start(secret).unwrap();
    let key = e2e::ServerKey::generate();
    Conn { device_key: Some(e2e::server_accept(pending.hello(), &key).unwrap().device), ..Conn::default() }
}

fn names(step: &Step) -> Vec<&str> {
    step.out.iter().map(|m| m["name"].as_str().unwrap()).collect()
}

#[test]
fn tailscale_mode_binds_only_a_tailnet_address() {
    let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
    for ok in ["100.64.0.0", "100.64.0.1", "100.100.100.100", "100.127.255.255"] {
        assert_eq!(tailscale_address(ip(ok)), Ok(ok.parse().unwrap()), "{ok}");
    }
    for bad in ["100.63.255.255", "100.128.0.0", "192.168.1.20", "10.0.0.5", "127.0.0.1", "fd7a:115c:a1e0::1", "::1"] {
        let err = tailscale_address(ip(bad)).unwrap_err();
        assert!(err.contains("Tailscale isn't connected"), "{bad}");
    }
    assert!(tailscale_address(None).unwrap_err().contains("choose Same Wi-Fi"));
}

#[test]
fn lan_mode_binds_only_a_private_ipv4_address() {
    let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
    for ok in ["192.168.1.20", "10.0.0.5", "172.16.0.1", "172.31.255.254", "100.64.0.1", "100.127.255.1"] {
        assert_eq!(lan_address(ip(ok)), Ok(ok.parse().unwrap()), "{ok}");
    }
    for bad in
        ["8.8.8.8", "172.32.0.1", "100.128.0.1", "127.0.0.1", "169.254.1.1", "0.0.0.0", "fe80::1", "::1", "2001:db8::1"]
    {
        assert!(lan_address(ip(bad)).is_err(), "{bad}");
    }
    assert!(lan_address(None).unwrap_err().contains("no network"));
    assert_eq!(hosts(Ipv4Addr::LOCALHOST, 8377), ["127.0.0.1:8377", "localhost:8377"]);
    assert_eq!(
        hosts("192.168.1.20".parse().unwrap(), 9),
        ["192.168.1.20:9"],
        "a LAN listener answers to its own address only"
    );
}

#[test]
fn the_pairing_link_draws_as_a_square_qr_code() {
    let art = qr("http://192.168.1.20:8377/#pair=ABCDEFGH");
    let lines: Vec<&str> = art.lines().collect();
    let width = lines[0].chars().count();
    assert!(width >= 25 && lines.iter().all(|l| l.chars().count() == width), "{art}");
    assert_eq!(lines.len(), width.div_ceil(2));
    assert!(lines[0].chars().all(|c| c == '█'), "a light quiet zone on top");
    assert!(art.contains(' ') && art.contains('▀') && art.contains('▄'));
}

#[test]
fn a_one_time_token_pairs_one_device_once() {
    let f = fixture(Vec::new());
    let mut conn = phone();
    let refused = f.say(&mut conn, "pair", json!({"token": "WRONGONE"}), T);
    assert_eq!((names(&refused), refused.close), (vec!["error"], true));
    assert_eq!(refused.out[0]["data"]["message"], "wrong or expired code");

    let code = f.code(T);
    let late = f.say(&mut phone(), "pair", json!({"token": code}), T + 5 * 60_000);
    assert!(late.close, "5 minutes for a web link");
    let code = f.code(T);
    let step = f.say(&mut conn, "pair", json!({"token": code.to_lowercase(), "label": "  Vijay's phone  "}), T);
    assert_eq!((names(&step), step.close), (vec!["paired", "snapshot"], false));
    let session = step.out[0]["data"]["session"].as_str().unwrap();
    assert_eq!(session.len(), 64);
    assert_eq!(step.out[0]["data"]["device"], "Vijay's phone");
    assert_eq!(step.out[1]["data"]["lines"], json!(["t2 · claude · /w · blocked"]));
    assert!(f.say(&mut phone(), "pair", json!({"token": code}), T).close, "single use");

    let bridge = f.web.bridge.lock().unwrap();
    let me = bridge.identities().unwrap().into_iter().find(|i| i.transport == "web").unwrap();
    assert_eq!(me.label, "Vijay's phone");
    let state = std::fs::read_to_string(f.dir.join("state.json")).unwrap();
    assert!(!state.contains(session), "only its hash is kept");
    assert!(state.contains(&sha::hex(&sha::sha256(session.as_bytes()))));
}

#[test]
fn guessing_tokens_disables_pairing_from_that_source() {
    let f = fixture(Vec::new());
    let code = f.code(T);
    let guesser = || Conn { peer: Some("192.168.1.7".parse().unwrap()), ..phone() };
    for n in 0..5 {
        assert!(f.say(&mut guesser(), "pair", json!({"token": "AAAAAAAA"}), T + n).close);
    }
    let blocked = f.say(&mut guesser(), "pair", json!({"token": code}), T + 10);
    assert!(blocked.out[0]["data"]["message"].as_str().unwrap().contains("too many"), "{blocked:?}");
}

#[test]
fn sessions_authenticate_until_revoked_and_obey_the_lock() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    let mut conn = phone();
    assert!(f.say(&mut conn, "command", json!({"cmd": "list"}), T).close, "pair or auth first");
    assert!(!f.say(&mut conn, "ping", Value::Null, T).close, "a ping is fine before");
    for bad in
        [json!({}), json!({"session": ""}), json!({"session": "0".repeat(64)}), json!({"session": session[..63]})]
    {
        let step = f.say(&mut phone(), "auth", bad.clone(), T);
        assert_eq!((names(&step), step.close), (vec!["error"], true), "{bad}");
    }
    let step = f.say(&mut conn, "auth", json!({"session": session}), T);
    assert_eq!((names(&step), step.close), (vec!["hello", "snapshot"], false));

    f.web.bridge.lock().unwrap().set_locked(true).unwrap();
    let locked = f.say(&mut conn, "command", json!({"cmd": "list", "id": 3}), T);
    assert_eq!(locked.out[0]["data"], json!({"kind": "locked", "id": 3}));
    let notice = Notice {
        terminal: "t2".into(),
        agent: String::new(),
        folder: String::new(),
        kind: Kind::NeedsYou,
        excerpt: String::new(),
        prompt: String::new(),
    };
    assert_eq!(f.web.notice_for(&conn, &notice), None, "no notices while locked");
    f.web.bridge.lock().unwrap().set_locked(false).unwrap();
    assert_eq!(f.web.notice_for(&conn, &notice).unwrap()["data"]["kind"], "needs_you");
    assert_eq!(f.web.notice_for(&phone(), &notice), None, "not to strangers");

    f.web.bridge.lock().unwrap().unpair(None).unwrap();
    let revoked = f.say(&mut conn, "command", json!({"cmd": "list"}), T);
    assert_eq!((revoked.out[0]["data"]["kind"].as_str(), revoked.close), (Some("not_paired"), true));
    assert_eq!(f.web.notice_for(&conn, &notice), None);
    assert!(f.say(&mut phone(), "auth", json!({"session": session}), T).close, "revoked for good");
    let state = std::fs::read_to_string(f.dir.join("state.json")).unwrap();
    assert!(state.contains("\"sessions\": {}"), "its hash went too: {state}");
    assert!(state.contains("\"devices\": {}"), "its device key went too: {state}");
}

#[test]
fn commands_round_trip_with_confirmations() {
    let f = fixture(Vec::new());
    let (mut conn, _) = f.paired();
    let ask = |conn: &mut Conn, data: Value| f.say(conn, "command", data, T).out.remove(0)["data"].clone();
    assert_eq!(
        ask(&mut conn, json!({"cmd": "approve", "terminal": "t2", "id": "a"}))["text"],
        "done: approve in t2: press enter"
    );
    let kill = ask(&mut conn, json!({"cmd": "kill", "terminal": "t1", "id": 1}));
    assert_eq!(
        (kill["kind"].as_str(), kill["what"].as_str()),
        (Some("needs_confirm"), Some(r"kill t1 (sh in C:\work)"))
    );
    let done = ask(&mut conn, json!({"cmd": "confirm", "token": kill["token"], "id": 2}));
    assert_eq!(done, json!({"kind": "done", "text": r"done: kill t1 (sh in C:\work)", "id": 2}));
    let run = ask(&mut conn, json!({"cmd": "run", "folder": r"\\server\share\app", "command": "claude"}));
    assert_eq!(
        run["kind"],
        if cfg!(windows) { "needs_confirm" } else { "failed" },
        "a UNC folder is only full on Windows"
    );
    let keys = ask(&mut conn, json!({"cmd": "keys", "terminal": "t2", "keys": ["Enter", "ctrl+c"]}));
    assert_eq!(keys["kind"], "done");
    for (bad, why) in [
        (json!({"cmd": "keys", "terminal": "t2", "keys": ["jump"]}), "unknown key \"jump\""),
        (json!({"cmd": "keys", "terminal": "t2"}), "missing keys"),
        (json!({"cmd": "send", "terminal": "t2"}), "missing text"),
        (json!({"cmd": "reboot"}), "unknown command \"reboot\""),
        (json!({}), "unknown command \"\""),
    ] {
        assert_eq!(ask(&mut conn, bad.clone())["message"], why, "{bad}");
    }
    let odd = f.say(&mut conn, "dance", Value::Null, T);
    assert_eq!((names(&odd), odd.close), (vec!["error"], false), "known devices aren't hung up on");
    assert!(f.web.incoming(&mut conn, "not json", T).close);
}

/// The server on a loopback port, answering to that address only.
fn start() -> (Fixture, SocketAddr) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let f = fixture(hosts(Ipv4Addr::LOCALHOST, addr.port()));
    let web = f.web.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move { serve(tokio::net::TcpListener::from_std(listener).unwrap(), web).await });
    });
    (f, addr)
}

/// A raw request and the whole answer.
fn request(addr: SocketAddr, head: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(head.replace('\n', "\r\n").as_bytes()).unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}

struct Client {
    stream: TcpStream,
    chan: Option<e2e::Channel>,
}

fn ws(addr: SocketAddr, origin: &str) -> Client {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let mut byte = [0u8];
    while !answer.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        answer.push(byte[0]);
    }
    let answer = String::from_utf8(answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 101 ") && answer.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{answer}");
    Client { stream, chan: None }
}

/// A WebSocket that has done the hello exchange as the device with this secret.
fn ws_secure(f: &Fixture, addr: SocketAddr, device: &[u8; 32]) -> Client {
    let mut client = ws(addr, &format!("http://{addr}"));
    client.secure(f, device);
    client
}

impl Client {
    /// One message: sealed once there is a handshake, a legacy clear text frame before it.
    fn send(&mut self, name: &str, data: Value) {
        let text = json!({"name": name, "data": data}).to_string();
        if self.chan.is_some() {
            self.send_sealed(text.as_bytes());
        } else {
            self.stream.write_all(&http::client_frame(1, text.as_bytes())).unwrap();
        }
    }

    /// The next server frame: its opcode and payload.
    fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut head = [0u8; 2];
        self.stream.read_exact(&mut head).ok()?;
        let len = match head[1] & 0x7f {
            126 => {
                let mut n = [0u8; 2];
                self.stream.read_exact(&mut n).ok()?;
                usize::from(u16::from_be_bytes(n))
            }
            127 => {
                let mut n = [0u8; 8];
                self.stream.read_exact(&mut n).ok()?;
                u64::from_be_bytes(n) as usize
            }
            n => usize::from(n),
        };
        let mut payload = vec![0; len];
        self.stream.read_exact(&mut payload).ok()?;
        Some((head[0] & 0x0f, payload))
    }

    /// The next message other than a heartbeat; None once closed. Every message
    /// is one sealed binary frame: anything else fails the test.
    fn recv(&mut self) -> Option<Value> {
        loop {
            let (opcode, payload) = self.frame()?;
            if opcode == 8 {
                return None;
            }
            assert_eq!(opcode, 2, "a message that is not sealed: {payload:?}");
            let plain = self.chan.as_mut().expect("a handshake first").open(&payload).unwrap();
            let msg: Value = serde_json::from_slice(&plain).unwrap();
            if msg["name"] != "heartbeat" {
                return Some(msg);
            }
        }
    }

    /// The hello exchange, as the page does it, from the device with this secret.
    fn secure(&mut self, f: &Fixture, device: &[u8; 32]) {
        self.shake(f, e2e::client_start(device).unwrap());
    }

    /// The same from a prepared client; returns the server hello.
    fn shake(&mut self, f: &Fixture, pending: e2e::ClientPending) -> Value {
        self.stream.write_all(&http::client_frame(1, pending.hello())).unwrap();
        let (opcode, hello) = self.frame().unwrap();
        assert_eq!(opcode, 1, "the server hello is the one text frame");
        self.chan = Some(pending.finish(&hello, &f.web.key.fp()).unwrap());
        serde_json::from_slice(&hello).unwrap()
    }

    /// Sends `frame` after sealing it, as if it were a message.
    fn send_sealed(&mut self, plain: &[u8]) {
        let sealed = self.chan.as_mut().expect("a handshake first").seal(plain).unwrap();
        self.stream.write_all(&http::client_frame(2, &sealed)).unwrap();
    }

    /// True when the server hangs up (a close frame, then nothing) without any
    /// message in between that is not sealed.
    fn hung_up(&mut self) -> bool {
        let last = std::iter::from_fn(|| self.frame()).find(|(op, _)| *op != 2);
        last.is_some_and(|(op, _)| op == 8) && self.frame().is_none()
    }
}

#[test]
fn a_phone_pairs_reconnects_commands_and_hears_notices_over_a_websocket() {
    let (f, addr) = start();
    let mut phone = ws_secure(&f, addr, &PHONE);
    phone.send("pair", json!({"token": f.code(crate::runtime::now_ms()), "label": "phone"}));
    let paired = phone.recv().unwrap();
    assert_eq!(paired["name"], "paired");
    assert_eq!(phone.recv().unwrap()["name"], "snapshot");
    let session = paired["data"]["session"].as_str().unwrap().to_string();
    drop(phone);

    let mut phone = ws_secure(&f, addr, &PHONE);
    phone.send("auth", json!({"session": session}));
    assert_eq!(phone.recv().unwrap()["name"], "hello");
    assert_eq!(phone.recv().unwrap()["data"]["lines"][0], "t2 · claude · /w · blocked");
    phone.send("command", json!({"cmd": "kill", "terminal": "t1", "id": 7}));
    let reply = phone.recv().unwrap();
    assert_eq!(
        (reply["name"].as_str(), reply["data"]["kind"].as_str(), &reply["data"]["id"]),
        (Some("reply"), Some("needs_confirm"), &json!(7))
    );

    let notice = Notice {
        terminal: "t2".into(),
        agent: "claude".into(),
        folder: "/w".into(),
        kind: Kind::Done,
        excerpt: "ok".into(),
        prompt: String::new(),
    };
    // The notice reaches every connected device; resend until this one is subscribed.
    let heard = (0..50).find_map(|_| {
        let _ = f.web.notices.send(notice.clone());
        phone.stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        phone.recv()
    });
    let heard = heard.expect("a notice");
    assert_eq!(
        heard["data"],
        json!({"terminal": "t2", "agent": "claude", "folder": "/w", "kind": "done", "excerpt": "ok"})
    );

    // A ping is answered with a pong carrying the same bytes.
    phone.stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    phone.stream.write_all(&http::client_frame(9, b"hi")).unwrap();
    let pong = std::iter::from_fn(|| phone.frame()).find(|(op, _)| *op == 10).unwrap();
    assert_eq!(pong, (10, b"hi".to_vec()));
}

#[test]
fn strangers_by_host_or_origin_and_oversized_frames_are_turned_away() {
    let (_f, addr) = start();
    let page = request(addr, &format!("GET / HTTP/1.1\nHost: {addr}\n\n"));
    assert!(
        page.starts_with("HTTP/1.1 200 ") && page.contains("default-src 'self'") && page.contains("/app.js"),
        "{page}"
    );
    assert!(
        request(addr, &format!("GET /app.js HTTP/1.1\nHost: localhost:{}\n\n", addr.port()))
            .starts_with("HTTP/1.1 200 ")
    );
    for (head, status) in [
        ("GET / HTTP/1.1\nHost: evil.example\n\n".to_string(), "403"),
        (format!("GET /ws HTTP/1.1\nHost: {addr}\nOrigin: http://evil.example\nUpgrade: websocket\n\n"), "403"),
        (format!("GET /nope HTTP/1.1\nHost: {addr}\n\n"), "404"),
        (format!("GET /ws HTTP/1.1\nHost: {addr}\n\n"), "426"),
        (format!("PUT / HTTP/1.1\nHost: {addr}\n\n"), "405"),
        (format!("GET / HTTP/1.1\nHost: {addr}\nX: {}\n\n", "y".repeat(9000)), "431"),
    ] {
        let answer = request(addr, &head);
        assert!(answer.starts_with(&format!("HTTP/1.1 {status} ")), "{status}: {answer}");
    }
    let mut big = ws(addr, &format!("http://{addr}"));
    let _ = big.stream.write_all(&http::client_frame(1, &vec![b'x'; http::MAX_FRAME + 1]));
    assert_eq!(std::iter::from_fn(|| big.frame()).map(|(op, _)| op).find(|op| *op != 1), Some(8), "closed");
    let mut plain = ws(addr, &format!("http://{addr}"));
    plain.stream.write_all(&http::encode(1, b"{}")).unwrap();
    assert_eq!(
        std::iter::from_fn(|| plain.frame()).map(|(op, _)| op).find(|op| *op != 1),
        Some(8),
        "unmasked frames are refused"
    );
}

#[test]
fn the_page_and_its_assets_are_served_whole_with_the_security_headers_and_nothing_else_is() {
    let (_f, addr) = start();
    let ask = |method: &str, path: &str| request(addr, &format!("{method} {path} HTTP/1.1\nHost: {addr}\n\n"));
    for (path, kind, content) in [
        ("/", "text/html", PAGE),
        ("/app.js", "text/javascript", SCRIPT),
        ("/style.css", "text/css", STYLE),
        ("/noble.js", "text/javascript", NOBLE),
        ("/pq.js", "text/javascript", PQ),
        ("/app.js?v=2", "text/javascript", SCRIPT),
        ("/style.css?", "text/css", STYLE),
        ("/app.js#top", "text/javascript", SCRIPT),
    ] {
        let answer = ask("GET", path);
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or_default();
        assert!(head.starts_with("HTTP/1.1 200 "), "{path}: {head}");
        for header in [
            format!("Content-Type: {kind}; charset=utf-8"),
            format!("Content-Length: {}", content.len()),
            "Content-Security-Policy: default-src 'self'".to_string(),
            "X-Content-Type-Options: nosniff".to_string(),
            "X-Frame-Options: DENY".to_string(),
            "Referrer-Policy: no-referrer".to_string(),
            "Cache-Control: no-store".to_string(),
        ] {
            assert!(head.contains(&format!("\r\n{header}")), "{path} lacks {header}: {head}");
        }
        assert_eq!(body, content, "{path}");
    }
    for path in [
        "/style.css/",
        "/app.js/",
        "/APP.JS",
        "/Style.css",
        "/app.js.map",
        "/NOBLE.JS",
        "/noble.js/",
        "/PQ.JS",
        "/pq.js/",
        "/style.css.map",
        "/static/app.js",
        "/./app.js",
        "/../app.js",
        "//app.js",
        "/app%2Ejs",
        "/style.css%00",
        "/page.html",
        "/assets.rs",
        "/favicon.ico",
        "/C:\\app.js",
        "/..\\app.js",
    ] {
        assert!(ask("GET", path).starts_with("HTTP/1.1 404 "), "{path}");
    }
    assert!(ask("GET", "app.js").starts_with("HTTP/1.1 400 "), "a path without its slash");
    for method in ["HEAD", "POST", "OPTIONS"] {
        for path in ["/app.js", "/style.css", "/noble.js", "/pq.js", "/app.js?v=2"] {
            assert!(ask(method, path).starts_with("HTTP/1.1 405 "), "{method} {path}");
        }
    }
}

#[test]
fn lan_mode_refuses_the_addresses_just_outside_the_private_ranges() {
    let lan = |s: &str| lan_address(Some(s.parse::<IpAddr>().unwrap()));
    for ok in
        ["10.0.0.0", "10.255.255.255", "172.16.0.0", "192.168.0.0", "192.168.255.255", "100.64.0.0", "100.127.255.255"]
    {
        assert!(lan(ok).is_ok(), "{ok}");
    }
    for bad in [
        "9.255.255.255",
        "11.0.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.167.255.255",
        "192.169.0.0",
        "100.63.255.255",
        "100.128.0.0",
        "169.254.0.1",
        "169.254.255.254",
        "224.0.0.1",
        "255.255.255.255",
        "::ffff:192.168.1.20",
        "fd00::1",
    ] {
        let err = lan(bad).unwrap_err();
        assert!(err.contains(bad) && err.contains("not a private LAN address"), "{bad}: {err}");
    }
}

#[test]
fn before_auth_only_ping_pair_and_auth_are_heard() {
    let f = fixture(Vec::new());
    for name in ["snapshot", "command", "hello", "paired", ""] {
        let mut conn = phone();
        let step = f.say(&mut conn, name, json!({"cmd": "list"}), T);
        assert_eq!((names(&step), step.close), (vec!["error"], true), "{name:?}");
        assert_eq!(step.out[0]["data"]["message"], "pair or auth first", "{name:?}");
        assert!(conn.device.is_none(), "{name:?}");
    }
    for raw in ["", "[]", "\"pair\"", "null", "{\"name\": 5}", "{\"data\": {}}", "{\"name\": \"auth\"", "\u{0}"] {
        let step = f.web.incoming(&mut phone(), raw, T);
        assert!(step.close && names(&step) == ["error"], "{raw:?}: {step:?}");
    }
    let pong = f.web.incoming(&mut phone(), r#"{"name": "ping"}"#, T);
    assert_eq!((names(&pong), pong.close), (vec!["pong"], false), "no data needed");
    assert!(f.say(&mut phone(), "pair", Value::Null, T).close, "a pair without a code");
}

#[test]
fn an_authenticated_socket_keeps_its_device() {
    let f = fixture(Vec::new());
    let (_, first) = f.paired();
    let (_, second) = f.paired();
    let mut conn = phone();
    assert!(!f.say(&mut conn, "auth", json!({"session": first}), T).close);
    let me = conn.device.clone().unwrap().user_id;
    let again = f.say(&mut conn, "auth", json!({"session": second}), T);
    assert_eq!((names(&again), again.close), (vec!["error"], false), "a second auth");
    let code = f.code(T);
    let pair = f.say(&mut conn, "pair", json!({"token": code}), T);
    assert_eq!((names(&pair), pair.close), (vec!["error"], false), "a pair after auth");
    assert_eq!(conn.device.map(|d| d.user_id), Some(me), "still the first device");
    let other = f.say(&mut phone(), "pair", json!({"token": code}), T);
    assert_eq!(other.out[0]["name"], "paired", "the code was not spent");
}

#[test]
fn a_session_token_matches_only_exactly() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    for bad in [
        json!(session.to_uppercase()),
        json!(format!(" {session}")),
        json!(format!("{session}\n")),
        json!(format!("{session}0")),
        json!(&session[1..]),
        json!(null),
        json!(42),
        json!([session.clone()]),
        json!({"session": session.clone()}),
    ] {
        let step = f.say(&mut phone(), "auth", json!({"session": bad}), T);
        assert_eq!((names(&step), step.close), (vec!["error"], true), "{bad}");
    }
    assert!(!f.say(&mut phone(), "auth", json!({"session": session}), T).close, "the exact token works");
}

#[test]
fn sessions_command_replies_with_structured_rows_and_obeys_auth_and_lock() {
    let f = fixture(Vec::new());
    assert!(f.say(&mut phone(), "command", json!({"cmd": "sessions"}), T).close, "pair or auth first");
    let (mut conn, _) = f.paired();
    let step = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 7}), T);
    assert_eq!(
        step.out[0]["data"],
        json!({"kind": "done", "id": 7, "sessions": [{"address": "t2", "name": "", "agent": "claude", "folder": "/w",
            "status": "blocked", "live": true, "kind": "permission", "msg": ""}]})
    );
    f.web.bridge.lock().unwrap().set_locked(true).unwrap();
    let locked = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 8}), T);
    assert_eq!(locked.out[0]["data"], json!({"kind": "locked", "id": 8}));
}

/// A fixture whose core answers with `core` instead of the fake one.
fn fixture_core(core: impl Fn(&str, Value) -> Result<Value, RpcError> + Send + Sync + 'static) -> Fixture {
    let mut f = fixture(Vec::new());
    Arc::get_mut(&mut f.web).unwrap().core = Box::new(core);
    f
}

/// The `sessions` reply's data for `terminals`, from a paired device.
fn sessions_reply(terminals: Value) -> Value {
    let f = fixture_core(move |_, params| {
        Ok(if params["all"] == true { json!({"terminals": terminals.clone()}) } else { json!({"terminals": []}) })
    });
    let (mut conn, _) = f.paired();
    let step = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 1}), T);
    assert!(!step.close, "{step:?}");
    step.out[0]["data"].clone()
}

#[test]
fn sessions_rows_carry_exactly_the_mobile_keys_and_finished_terminals_too() {
    let data = sessions_reply(json!([
        {"address": "t1", "name": "web", "argv": ["/bin/sh"], "cwd": "/w", "state": "live"},
        {"address": "t2", "argv": ["claude"], "cwd": "/w", "state": "live",
         "status": {"state": "blocked", "kind": "question", "msg": "Pick one"}},
        {"address": "t3", "argv": ["codex"], "state": "exited", "exit_code": 0},
        {"address": "t4", "argv": ["codex"], "state": "exited", "exit_code": -1},
        {"address": "t5", "argv": ["codex"], "state": "exited", "signal": 9},
        {"address": "t6", "state": "exited"},
    ]));
    let row = |address: &str, name: &str, agent: &str, folder: &str, status: &str, live: bool| {
        json!({"address": address, "name": name, "agent": agent, "folder": folder, "status": status,
               "live": live, "kind": null, "msg": ""})
    };
    let mut blocked = row("t2", "", "claude", "/w", "blocked", true);
    (blocked["kind"], blocked["msg"]) = (json!("question"), json!("Pick one"));
    assert_eq!(
        data,
        json!({"kind": "done", "id": 1, "sessions": [
            row("t1", "web", "sh", "/w", "running", true),
            blocked,
            row("t3", "", "codex", "", "exit 0", false),
            row("t4", "", "codex", "", "exit -1", false),
            row("t5", "", "codex", "", "signal 9", false),
            row("t6", "", "", "", "ended", false),
        ]})
    );
    assert!(data.get("text").is_none(), "rows, not text: {data}");
}

#[test]
fn no_terminals_or_an_odd_core_answer_is_an_empty_session_list() {
    for terminals in [json!([]), json!(null), json!({}), json!("t1"), json!(5)] {
        assert_eq!(sessions_reply(terminals.clone()), json!({"kind": "done", "id": 1, "sessions": []}), "{terminals}");
    }
    let rows = sessions_reply(json!([{}, null, 7]));
    let empty = json!({"address": "", "name": "", "agent": "", "folder": "", "status": "ended", "live": false,
                       "kind": null, "msg": ""});
    assert_eq!(rows["sessions"], json!([empty, empty, empty]), "rows with nothing in them still have every key");
}

#[test]
fn a_failing_core_is_a_failed_sessions_reply_with_its_secret_redacted() {
    let f = fixture_core(|_, params| match params["all"] == true {
        true => Err(RpcError::invalid_params("no core: token=abcdef0123456789")),
        false => Ok(json!({"terminals": []})),
    });
    let (mut conn, _) = f.paired();
    let step = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 4}), T);
    assert_eq!(step.out[0]["data"], json!({"kind": "failed", "id": 4, "message": "no core: token=[redacted]"}));
    assert!(!step.close);
}

#[test]
fn a_session_kind_is_null_unless_the_program_is_blocked() {
    let data = sessions_reply(json!([
        {"address": "t1", "state": "live", "status": {"state": "working", "kind": "permission"}},
        {"address": "t2", "state": "exited", "exit_code": 0, "status": {"state": "blocked", "kind": "permission"}},
        {"address": "t3", "state": "live", "status": {"state": "blocked", "kind": "permission"}},
        {"address": "t4", "state": "live", "status": {"state": "blocked"}},
        {"address": "t5", "state": "live", "status": {"state": "blocked", "kind": 5}},
    ]));
    let kinds: Vec<&Value> = data["sessions"].as_array().unwrap().iter().map(|s| &s["kind"]).collect();
    assert_eq!(
        kinds,
        [&json!(null), &json!(null), &json!("permission"), &json!(null), &json!(null)],
        "a working program, or a finished one, waits on nothing: {data}"
    );
}

#[test]
fn every_text_field_of_a_session_is_redacted_like_list() {
    let secrets = [
        "sk-proj-abcdefghijklmnop1234",
        "ghp_ABCDEFGHIJKLMNOPQRSTuvwx",
        "abcd1234efgh5678",
        "hunter22hunter",
        "c2VjcmV0c2VjcmV0",
        "0123456789abcdef",
        "eyJhbGciOiJIUzI1NiJ9",
    ];
    let data = sessions_reply(json!([{
        "address": "t1 sk-proj-abcdefghijklmnop1234",
        "name": "deploy ghp_ABCDEFGHIJKLMNOPQRSTuvwx",
        "argv": ["/usr/bin/claude"],
        "cwd": "/home/x/OPENAI_API_KEY=abcd1234efgh5678",
        "state": "live",
        "status": {"state": "blocked", "app": "PASSWORD='hunter22hunter'", "kind": "client_secret: c2VjcmV0c2VjcmV0",
                   "msg": "paste {\"auth_token\": \"0123456789abcdef\"} and Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.e30.x"},
    }]));
    let text = data.to_string();
    for secret in secrets {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let row = &data["sessions"][0];
    assert_eq!(row["address"], "t1 [redacted]");
    assert_eq!(row["name"], "deploy [redacted]");
    assert_eq!(row["agent"], "PASSWORD='[redacted]'");
    assert_eq!(row["folder"], "/home/x/OPENAI_API_KEY=[redacted]");
    assert_eq!(row["kind"], "client_secret: [redacted]");
    assert_eq!(row["msg"], "paste {\"auth_token\": \"[redacted]\"} and Authorization: Bearer [redacted]");
}

#[test]
fn a_session_status_word_is_redacted_like_list() {
    // `list` redacts its whole text; the program's own status word must not slip through `sessions`.
    let data = sessions_reply(json!([
        {"address": "t1", "state": "live", "status": {"state": "token=abcdef0123456789"}},
    ]));
    assert_eq!(data["sessions"][0]["status"], "token=[redacted]", "{data}");
}

#[test]
fn unicode_quotes_newlines_and_windows_paths_come_through_a_session_unchanged() {
    let name = "项目 🚀 \"quoted\" 'single' back\\slash\nsecond line\ttab";
    let data = sessions_reply(json!([
        {"address": "t1", "name": name, "argv": [r"C:\Program Files\Claude\claude.exe"], "cwd": r"C:\Users\x\proj",
         "state": "live", "status": {"state": "blocked", "msg": "Ünïcode ✓\n\"why?\""}},
        {"address": "t2", "argv": [r"\\server\share\bin\codex.exe"], "cwd": r"\\server\share\proj",
         "foreground": {"cwd": r"\\server\share\proj\sub dir"}, "state": "exited", "exit_code": 3},
        {"address": "t3", "argv": ["sh"], "cwd": "/home/jane doe/项目 🚀", "state": "live"},
    ]));
    let rows = &data["sessions"];
    assert_eq!(
        (&rows[0]["name"], &rows[0]["agent"], &rows[0]["folder"]),
        (&json!(name), &json!("claude"), &json!(r"C:\Users\x\proj"))
    );
    assert_eq!(rows[0]["msg"], "Ünïcode ✓\n\"why?\"");
    assert_eq!(
        (&rows[1]["agent"], &rows[1]["folder"]),
        (&json!("codex"), &json!(r"\\server\share\proj\sub dir")),
        "current folder first"
    );
    assert_eq!((&rows[1]["status"], &rows[1]["live"]), (&json!("exit 3"), &json!(false)));
    assert_eq!(rows[2]["folder"], "/home/jane doe/项目 🚀");
    let wire = message("reply", data.clone()).to_string();
    assert_eq!(serde_json::from_str::<Value>(&wire).unwrap()["data"], data, "the frame round-trips");
}

#[test]
fn sessions_ids_echo_as_given_and_extra_fields_are_ignored() {
    let f = fixture(Vec::new());
    let (mut conn, _) = f.paired();
    for id in [json!(u64::MAX), json!(i64::MIN), json!(1e300), json!(0), json!("7"), json!([1, 2]), json!(null)] {
        let step = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": id}), T);
        let data = &step.out[0]["data"];
        assert_eq!((&data["kind"], &data["id"], step.close), (&json!("done"), &id, false), "{id}");
        assert!(data["sessions"].is_array(), "{data}");
    }
    let missing = f.say(&mut conn, "command", json!({"cmd": "sessions"}), T);
    assert_eq!((&missing.out[0]["data"]["id"], &missing.out[0]["data"]["kind"]), (&Value::Null, &json!("done")));
    let extra = json!({"cmd": "sessions", "id": 2, "terminal": "t9", "lines": 5, "all": false, "zzz": [{"a": 1}]});
    let step = f.say(&mut conn, "command", extra, T);
    assert_eq!(step.out[0]["data"]["sessions"][0]["address"], "t2", "{step:?}");
    for odd in ["Sessions", "SESSIONS", " sessions", "sessions "] {
        let step = f.say(&mut conn, "command", json!({"cmd": odd, "id": 3}), T);
        assert_eq!(step.out[0]["data"]["kind"], "failed", "{odd:?}");
    }
}

#[test]
fn sessions_are_gated_like_list_before_auth_when_limited_and_after_unpairing_and_are_audited() {
    let f = fixture(Vec::new());
    let mut stranger = phone();
    let refused = f.say(&mut stranger, "command", json!({"cmd": "sessions", "id": 1}), T);
    assert!(refused.close && refused.out.iter().all(|m| m["data"].get("sessions").is_none()), "{refused:?}");

    let (mut conn, _) = f.paired();
    let replies: Vec<Value> = (0..40)
        .map(|n| f.say(&mut conn, "command", json!({"cmd": "sessions", "id": n}), T).out[0]["data"].clone())
        .collect();
    let limited =
        replies.iter().position(|r| r["kind"] == "rate_limited").expect("30 a minute, the pair's snapshot included");
    assert!(replies[..limited].iter().all(|r| r["kind"] == "done"), "{replies:?}");
    assert!(replies[limited..].iter().all(|r| r["kind"] == "rate_limited" && r.get("sessions").is_none()));
    let log = std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"command\":\"sessions\"").count(), limited, "each answered one, once: {log}");

    let later = T + 61_000;
    f.web.bridge.lock().unwrap().set_locked(true).unwrap();
    let locked = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 50}), later);
    assert_eq!((&locked.out[0]["data"], locked.close), (&json!({"kind": "locked", "id": 50}), false));
    f.web.bridge.lock().unwrap().set_locked(false).unwrap();
    assert_eq!(f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 51}), later).out[0]["data"]["kind"], "done");

    f.web.bridge.lock().unwrap().unpair(None).unwrap();
    let gone = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 52}), later);
    assert_eq!((&gone.out[0]["data"], gone.close), (&json!({"kind": "not_paired", "id": 52}), true));
}

#[test]
fn other_commands_keep_their_text_replies() {
    let f = fixture(Vec::new());
    let (mut conn, _) = f.paired();
    let list = f.say(&mut conn, "command", json!({"cmd": "list", "id": 1}), T);
    let data = &list.out[0]["data"];
    assert_eq!((&data["kind"], data["text"].is_string(), data.get("sessions")), (&json!("done"), true, None), "{data}");
    let read = f.say(&mut conn, "command", json!({"cmd": "read", "terminal": "t2", "id": 2}), T);
    assert_eq!(read.out[0]["data"].get("sessions"), None, "{read:?}");
}

#[test]
fn a_large_sessions_reply_is_one_whole_frame() {
    // About 300 bytes a row: 150 rows stay under the inbound cap, 400 go well over it; outbound frames are not capped.
    for n in [1usize, 150, 400] {
        let rows: Vec<Value> = (0..n)
            .map(|i| {
                json!({"address": format!("t{i}"), "name": "n".repeat(200), "argv": ["claude"], "cwd": "/w",
                            "state": "live"})
            })
            .collect();
        let data = sessions_reply(json!(rows));
        assert_eq!(data["kind"], "done", "{n} rows");
        let wire = message("reply", data).to_string();
        if n <= 150 {
            assert!(wire.len() <= http::MAX_FRAME, "{n} rows make {} bytes", wire.len());
        }
        let back: Value = serde_json::from_str(&wire).expect("one well-formed message");
        let got = back["data"]["sessions"].as_array().unwrap();
        assert_eq!(got.len(), n, "every row");
        assert_eq!(got[n - 1]["address"], format!("t{}", n - 1));
    }
}

#[test]
fn command_ids_echo_as_given_and_odd_data_is_a_failed_reply() {
    let f = fixture(Vec::new());
    let (mut conn, _) = f.paired();
    for id in [json!("a"), json!(-1), json!(1.5), json!({"n": [1]}), json!(null), json!(true)] {
        let step = f.say(&mut conn, "command", json!({"cmd": "list", "id": id}), T);
        assert_eq!((&step.out[0]["data"]["id"], step.close), (&id, false), "{id}");
    }
    let missing = f.say(&mut conn, "command", json!({"cmd": "list"}), T);
    assert_eq!(missing.out[0]["data"]["id"], Value::Null, "no id: null");
    for (data, why) in [
        (json!(5), "unknown command \"\""),
        (json!("list"), "unknown command \"\""),
        (json!(["list"]), "unknown command \"\""),
        (json!({"cmd": 5}), "unknown command \"\""),
        (json!({"cmd": "LIST"}), "unknown command \"LIST\""),
        (json!({"cmd": "read"}), "missing terminal"),
        (json!({"cmd": "read", "terminal": 2}), "missing terminal"),
        (json!({"cmd": "run", "folder": "/w"}), "missing command"),
        (json!({"cmd": "confirm"}), "missing token"),
        (json!({"cmd": "keys", "terminal": "t2", "keys": "Enter"}), "missing keys"),
        (json!({"cmd": "keys", "terminal": "t2", "keys": [5]}), "unknown key 5"),
    ] {
        let step = f.say(&mut conn, "command", data.clone(), T);
        let reply = &step.out[0]["data"];
        assert_eq!(
            (reply["kind"].as_str(), reply["message"].as_str(), step.close),
            (Some("failed"), Some(why), false),
            "{data}"
        );
    }
}

#[test]
fn a_device_label_is_trimmed_to_40_characters_or_defaulted() {
    let f = fixture(Vec::new());
    let label = |given: Value| {
        let step = f.say(&mut phone(), "pair", json!({"token": f.code(T), "label": given}), T);
        step.out[0]["data"]["device"].as_str().unwrap().to_string()
    };
    assert_eq!(label(json!("é".repeat(50))), "é".repeat(40), "characters, not bytes");
    assert_eq!(label(json!(format!("  {}x  ", "a".repeat(39)))), format!("{}x", "a".repeat(39)));
    for blank in [json!("   "), json!(""), json!(null), json!(7)] {
        assert_eq!(label(blank.clone()), "web device", "{blank}");
    }
}

#[test]
fn a_request_head_may_be_8_kib_and_not_a_byte_more() {
    let (_f, addr) = start();
    let head = |size: usize| {
        let start = format!("GET / HTTP/1.1\nHost: {addr}\nX: ");
        // Each \n goes out as \r\n: two more bytes before the padding.
        format!("{start}{}\n\n", "y".repeat(size - start.len() - 2))
    };
    let at = request(addr, &head(http::MAX_HEAD));
    assert!(at.starts_with("HTTP/1.1 200 "), "{}", &at[..at.len().min(200)]);
    let over = request(addr, &head(http::MAX_HEAD + 1));
    assert!(over.starts_with("HTTP/1.1 431 "), "{over}");
}

#[test]
fn binary_continuation_huge_bad_and_close_frames_end_the_socket() {
    let (f, addr) = start();
    let origin = format!("http://{addr}");
    let huge = vec![0x81, 0xff, 0x80, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4];
    let bye = [&1000u16.to_be_bytes()[..], b"bye"].concat();
    for (what, frame) in [
        ("binary before the hello", http::client_frame(2, b"hi")),
        ("continuation", http::client_frame(0, b"hi")),
        ("64-bit length", huge),
        ("bad UTF-8", http::client_frame(1, &[0xff])),
        ("close with a reason", http::client_frame(8, &bye)),
    ] {
        let mut client = ws(addr, &origin);
        client.stream.write_all(&frame).unwrap();
        let last = std::iter::from_fn(|| client.frame()).find(|(op, _)| *op != 1);
        assert_eq!(last.map(|(op, _)| op), Some(8), "{what}");
        assert!(client.frame().is_none(), "{what}: then the connection ends");
    }
    let mut early = ws_secure(&f, addr, &PHONE);
    early.send("command", json!({"cmd": "list"}));
    assert_eq!(early.recv().unwrap()["data"]["message"], "pair or auth first");
    assert_eq!(early.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "a policy violation");
}

/// A fixture for a loopback listener that is not serving yet.
fn unserved() -> (Fixture, std::net::TcpListener) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let f = fixture(hosts(Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));
    (f, listener)
}

fn upgrade_head(addr: SocketAddr) -> Vec<u8> {
    format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .into_bytes()
}

/// One connection on a paused clock: the client writes `sent`, then one byte
/// of `trickle` a second, then stays silent until the server hangs up.
/// Everything the server said, and how much (virtual) time that took.
fn on_a_paused_clock(f: &Fixture, listener: std::net::TcpListener, sent: &[u8], trickle: &[u8]) -> (Vec<u8>, Duration) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    runtime.block_on(async {
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (mut rd, mut wr) = client.into_split();
        wr.write_all(sent).await.unwrap();
        // The bytes are there before the server's clock starts.
        server.readable().await.unwrap();
        let start = tokio::time::Instant::now();
        let served = tokio::spawn(connection(server, f.web.clone()));
        let talk = async {
            for byte in trickle {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = wr.write_all(&[*byte]).await;
                // Time for the byte to arrive: idle, the clock would run on without it.
                let sent = std::time::Instant::now();
                while sent.elapsed() < Duration::from_millis(5) {
                    tokio::task::yield_now().await;
                }
            }
        };
        let mut heard = Vec::new();
        // A whole head is answered at once: the clock is held until then, or an idle jump
        // before the server has read it would move the server's own start.
        if sent.ends_with(b"\r\n\r\n") {
            heard.push(spinning(rd.read_u8()).await.unwrap());
        }
        let ((), _) = tokio::join!(talk, rd.read_to_end(&mut heard));
        let took = start.elapsed();
        served.await.unwrap();
        drop(wr);
        (heard, took)
    })
}

/// The server frames after its 101 answer: opcode and payload.
fn server_frames(heard: &[u8]) -> Vec<(u8, Vec<u8>)> {
    assert!(heard.starts_with(b"HTTP/1.1 101 "), "{}", String::from_utf8_lossy(heard));
    frames_from(&heard[heard.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..])
}

fn frames_from(heard: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut at = 0;
    let mut frames = Vec::new();
    while at < heard.len() {
        let (len, head) = match heard[at + 1] {
            126 => (usize::from(u16::from_be_bytes([heard[at + 2], heard[at + 3]])), 4),
            n => (usize::from(n), 2),
        };
        frames.push((heard[at] & 0x0f, heard[at + head..at + head + len].to_vec()));
        at += head + len;
    }
    frames
}

async fn read_frame(rd: &mut tokio::net::tcp::OwnedReadHalf) -> (u8, Vec<u8>) {
    let (b0, b1) = (rd.read_u8().await.unwrap(), rd.read_u8().await.unwrap());
    let len = match b1 {
        126 => usize::from(rd.read_u16().await.unwrap()),
        n => usize::from(n),
    };
    let mut payload = vec![0; len];
    rd.read_exact(&mut payload).await.unwrap();
    (b0 & 0x0f, payload)
}

/// Waits for `fut` without ever idling the runtime. An idle paused runtime jumps its clock
/// ahead, and the server's auth runs on a blocking thread, so on a slow machine the clock would
/// move (heartbeats, deadlines) before the work being waited on returns.
async fn spinning<T>(fut: impl std::future::Future<Output = T>) -> T {
    let mut fut = Box::pin(fut);
    loop {
        tokio::select! {
            biased;
            out = &mut fut => break out,
            () = tokio::task::yield_now() => {}
        }
    }
}

/// Like [`on_a_paused_clock`], with a device that says hello and then `first`
/// sealed, as the page does. What the server said after its hello, each sealed
/// message opened, and how much (virtual) time that took.
fn on_a_paused_clock_secure(
    f: &Fixture,
    listener: std::net::TcpListener,
    device: &[u8; 32],
    first: &Value,
) -> (Vec<(u8, Vec<u8>)>, Duration) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    runtime.block_on(async {
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (mut rd, mut wr) = client.into_split();
        let pending = e2e::client_start(device).unwrap();
        wr.write_all(&[upgrade_head(addr), http::client_frame(1, pending.hello())].concat()).await.unwrap();
        server.readable().await.unwrap();
        let start = tokio::time::Instant::now();
        let served = tokio::spawn(connection(server, f.web.clone()));
        // The handshake and the server's first answer arrive with the clock held, so the
        // measured wait starts where the server's deadline does.
        let (opcode, hello) = spinning(async {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(rd.read_u8().await.unwrap());
            }
            read_frame(&mut rd).await
        })
        .await;
        assert_eq!(opcode, 1);
        let mut chan = pending.finish(&hello, &f.web.key.fp()).unwrap();
        let sealed = chan.seal(first.to_string().as_bytes()).unwrap();
        wr.write_all(&http::client_frame(2, &sealed)).await.unwrap();
        // Up to the answer to `first`: the heartbeat due at once can come before it, and an idle
        // jump then would move the moment the server reads `first`.
        let mut frames = Vec::new();
        loop {
            let (op, payload) = spinning(read_frame(&mut rd)).await;
            let payload = if op == 2 { chan.open(&payload).unwrap() } else { payload };
            let beat = op == 2 && serde_json::from_slice::<Value>(&payload).unwrap()["name"] == "heartbeat";
            frames.push((op, payload));
            if !beat {
                break;
            }
        }
        let mut heard = Vec::new();
        rd.read_to_end(&mut heard).await.unwrap();
        let took = start.elapsed();
        served.await.unwrap();
        drop(wr);
        frames.extend(
            frames_from(&heard)
                .into_iter()
                .map(|(op, payload)| if op == 2 { (op, chan.open(&payload).unwrap()) } else { (op, payload) }),
        );
        (frames, took)
    })
}

#[test]
fn a_head_trickling_in_a_byte_a_second_still_times_out_after_10_seconds() {
    let (f, listener) = unserved();
    let (heard, took) = on_a_paused_clock(&f, listener, b"GET / HTTP/1.1\r\n", b"Host: 127");
    assert!(heard.starts_with(b"HTTP/1.1 408 "), "{}", String::from_utf8_lossy(&heard));
    assert!(took >= HEAD_TIMEOUT && took < HEAD_TIMEOUT + Duration::from_secs(1), "{took:?}");
}

#[test]
fn a_socket_that_never_authenticates_is_closed_after_the_auth_deadline() {
    let (f, listener) = unserved();
    let head = upgrade_head(listener.local_addr().unwrap());
    let (heard, took) = on_a_paused_clock(&f, listener, &head, b"");
    let frames = server_frames(&heard);
    assert_eq!(frames.last(), Some(&(8, 1001u16.to_be_bytes().to_vec())), "going away");
    assert_eq!(frames.len(), 1, "no heartbeat and nothing else is sent in the clear before the hello: {frames:?}");
    assert!(took >= AUTH && took <= AUTH + HEARTBEAT, "{took:?}");
}

#[test]
fn an_authenticated_socket_hears_heartbeats_and_closes_when_idle() {
    let (f, listener) = unserved();
    let (_, session) = f.paired_at(crate::runtime::now_ms());
    let auth = json!({"name": "auth", "data": {"session": session}});
    let (frames, took) = on_a_paused_clock_secure(&f, listener, &PHONE, &auth);
    let said: Vec<String> = frames
        .iter()
        .filter(|(op, _)| *op == 2)
        .map(|(_, text)| serde_json::from_slice::<Value>(text).unwrap()["name"].as_str().unwrap().to_string())
        .collect();
    assert!(frames.iter().all(|(op, _)| matches!(op, 2 | 8)), "nothing in the clear: {frames:?}");
    let replies: Vec<&str> = said.iter().map(String::as_str).filter(|name| *name != "heartbeat").collect();
    assert_eq!(replies, ["hello", "snapshot"], "{said:?}");
    let beats = said.iter().filter(|name| *name == "heartbeat").count() as u32;
    assert!(beats >= IDLE.as_secs() as u32 / HEARTBEAT.as_secs() as u32, "every 20 s: {said:?}");
    assert_eq!(frames.last(), Some(&(8, 1001u16.to_be_bytes().to_vec())), "going away");
    assert!(took >= IDLE && took <= IDLE + HEARTBEAT, "{took:?}");
}

#[test]
fn every_refusal_closes_with_its_own_code() {
    let (f, addr) = start();
    let origin = format!("http://{addr}");
    let masked = |first: u8| vec![first, 0x80, 0, 0, 0, 0];
    for (what, frame, code) in [
        ("unmasked", http::encode(1, b"{}"), 1002u16),
        ("reserved bits", masked(0xc1), 1002),
        ("fragmented", masked(0x01), 1002),
        ("continuation without a start", http::client_frame(0, b"hi"), 1002),
        ("unknown opcode", http::client_frame(3, b"hi"), 1002),
        ("binary before the hello", http::client_frame(2, b"hi"), 1008),
        ("invalid UTF-8", http::client_frame(1, &[0xff]), 1007),
        ("too big", http::client_frame(1, &vec![b'x'; http::MAX_FRAME + 1]), 1009),
    ] {
        let mut client = ws(addr, &origin);
        let _ = client.stream.write_all(&frame);
        let close = std::iter::from_fn(|| client.frame()).find(|(op, _)| *op != 1);
        assert_eq!(close, Some((8, code.to_be_bytes().to_vec())), "{what}");
    }
    let mut early = ws_secure(&f, addr, &PHONE);
    early.send("command", json!({"cmd": "list"}));
    assert_eq!(early.recv().unwrap()["data"]["message"], "pair or auth first");
    assert_eq!(early.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "policy");
}

#[test]
fn the_close_frame_survives_unread_data_in_the_servers_buffer() {
    let (_f, addr) = start();
    let mut client = ws(addr, &format!("http://{addr}"));
    // An unmasked header, then more bytes the server never reads on its own.
    let mut frame = http::encode(1, &vec![b'x'; 2000]);
    frame.extend_from_slice(&[0; 5000]);
    client.stream.write_all(&frame).unwrap();
    let close = std::iter::from_fn(|| client.frame()).find(|(op, _)| *op != 1);
    assert_eq!(close, Some((8, 1002u16.to_be_bytes().to_vec())));
    assert!(client.frame().is_none(), "then the server's end of the stream is shut");
}

#[test]
fn deadlines_are_exact_not_the_next_heartbeat() {
    let (f, listener) = unserved();
    let head = upgrade_head(listener.local_addr().unwrap());
    let (heard, took) = on_a_paused_clock(&f, listener, &head, b"");
    assert_eq!(server_frames(&heard).last(), Some(&(8, 1001u16.to_be_bytes().to_vec())));
    assert!(took >= AUTH && took <= Duration::from_secs(31), "{took:?}");

    let (f, listener) = unserved();
    let (_, session) = f.paired_at(crate::runtime::now_ms());
    let auth = json!({"name": "auth", "data": {"session": session}});
    let (frames, took) = on_a_paused_clock_secure(&f, listener, &PHONE, &auth);
    assert_eq!(frames.last(), Some(&(8, 1001u16.to_be_bytes().to_vec())));
    assert!(took >= IDLE && took <= Duration::from_secs(61), "{took:?}");
}

#[test]
fn five_failed_auths_from_one_address_block_it_and_are_logged_without_the_token() {
    let f = fixture(Vec::new());
    let (_, good) = f.paired();
    let ip: IpAddr = "192.168.1.7".parse().unwrap();
    let peer = || Conn { peer: Some(ip), ..phone() };
    for n in 0..5 {
        let step = f.say(&mut peer(), "auth", json!({"session": "secret-guess"}), T + n);
        assert!(step.close, "a failed auth closes");
    }
    let blocked = f.say(&mut peer(), "auth", json!({"session": good}), T + 10);
    assert!(blocked.close && blocked.out[0]["data"]["message"].as_str().unwrap().contains("too many"), "{blocked:?}");
    let mut other = Conn { peer: Some("192.168.1.8".parse().unwrap()), ..phone() };
    assert_eq!(names(&f.say(&mut other, "auth", json!({"session": good}), T + 10)), ["hello", "snapshot"]);
    let after = f.say(&mut peer(), "auth", json!({"session": good}), T + 60_000 + 5);
    assert_eq!(names(&after), ["hello", "snapshot"], "refused for 60 s only");
    let log = std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"command\":\"auth\"").count(), 5, "{log}");
    assert!(log.contains("web:192.168.1.7") && !log.contains("secret-guess") && !log.contains(&good), "{log}");
}

#[test]
fn control_characters_never_reach_a_device_label() {
    let f = fixture(Vec::new());
    let label = |given: &str| {
        let step = f.say(&mut phone(), "pair", json!({"token": f.code(T), "label": given}), T);
        step.out[0]["data"]["device"].as_str().unwrap().to_string()
    };
    assert_eq!(label("\u{1b}]0;x\u{7}ph\u{1b}[31mone\u{9b}\u{7f}\n"), "]0;xph[31mone");
    assert_eq!(label(&format!("{}{}", "\u{1}".repeat(50), "a".repeat(45))), "a".repeat(40), "stripped before the cut");
    assert_eq!(label("\u{1b}\u{85}"), "web device");
}

#[test]
fn an_empty_pair_code_is_usage_and_not_a_wrong_guess() {
    let f = fixture(Vec::new());
    let code = f.code(T);
    for blank in [json!(""), json!(null), json!(" - "), json!(7)] {
        let step = f.say(&mut phone(), "pair", json!({"token": blank}), T);
        assert!(step.close && step.out[0]["data"]["message"].as_str().unwrap().contains("usage"), "{step:?}");
    }
    assert!(f.say(&mut phone(), "pair", json!({}), T).close);
    for n in 0..4 {
        assert!(f.say(&mut phone(), "pair", json!({"token": "AAAAAAAA"}), T + n).close);
    }
    let paired = f.say(&mut phone(), "pair", json!({"token": code}), T + 5);
    assert_eq!(paired.out[0]["name"], "paired", "four real guesses, not five");
}

#[test]
fn qr_json_is_a_square_of_ones_and_zeros_and_refuses_empty_or_huge_text() {
    let q = qr_json("http://127.0.0.1:7777/#pair=ABCD2345").unwrap();
    assert_eq!(q["size"], 29);
    let rows: Vec<&str> = q["rows"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
    assert_eq!(rows.len(), 29);
    assert!(rows.iter().all(|r| r.len() == 29 && r.bytes().all(|b| b == b'0' || b == b'1')));
    assert_eq!(&rows[0][..7], "1111111");
    assert_eq!(&rows[1][..7], "1000001");
    let long = qr_json(&"x".repeat(2000)).unwrap();
    assert_eq!(long["rows"].as_array().unwrap().len() as u64, long["size"].as_u64().unwrap());
    assert_eq!(qr_json("").unwrap_err().kind, "invalid_params");
    assert_eq!(qr_json(&"x".repeat(3000)).unwrap_err().message, "that text is too long for a QR code");
    assert_eq!(qr(&"x".repeat(3000)), "", "no drawing for text that does not fit");
}

#[test]
fn the_ready_line_has_exactly_six_keys_with_nulls_for_what_is_absent() {
    let plain =
        ready_line("http://127.0.0.1:7777/", Some("http://127.0.0.1:7777/#pair=ABCD2345"), None, None, None, "lan");
    assert_eq!(
        plain,
        json!({"url": "http://127.0.0.1:7777/", "pair": "http://127.0.0.1:7777/#pair=ABCD2345", "tunnel": null, "via": null, "warning": null, "mode": "lan"})
    );
    let all = ready_line(
        "http://10.0.0.5:7777/",
        None,
        Some("https://a.trycloudflare.com/"),
        Some("h0x.example.com"),
        Some("careful"),
        "tunnel",
    );
    assert_eq!(all["pair"], Value::Null);
    assert_eq!(
        (all["tunnel"].as_str(), all["via"].as_str()),
        (Some("https://a.trycloudflare.com/"), Some("h0x.example.com"))
    );
    assert_eq!(all["warning"], "careful");
    assert_eq!(all.as_object().unwrap().len(), 6);
    assert_eq!(all["mode"], "tunnel");
    assert!(!all.to_string().contains('\n'), "one line");
}

#[test]
fn qr_json_takes_one_character_multibyte_text_and_a_newline_up_to_the_exact_byte_capacity() {
    let size = |text: &str| qr_json(text).map(|q| q["size"].as_u64().unwrap());
    assert_eq!(size("a"), Ok(21), "one character: version 1");
    let one = qr_json("a").unwrap();
    let rows: Vec<&str> = one["rows"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
    assert_eq!(rows.len(), 21);
    assert!(rows.iter().all(|r| r.len() == 21), "no quiet zone");
    assert_eq!(&rows[20][..7], "1111111", "the bottom-left finder starts at the edge");

    let line = qr_json("a\nb").unwrap();
    assert_eq!(line["size"], 21, "a newline is just a byte");
    assert!(line["rows"].as_array().unwrap().iter().all(|r| !r.as_str().unwrap().contains('\n')));
    assert!(size("héllo 🙂 ünïcode").is_ok());

    // Version 40 at medium correction holds 2331 bytes.
    assert_eq!(size(&"x".repeat(2331)), Ok(177), "exactly at capacity");
    let over = qr_json(&"x".repeat(2332)).unwrap_err();
    assert_eq!((over.kind.as_str(), over.message.as_str()), ("invalid_params", "that text is too long for a QR code"));
    // Capacity counts UTF-8 bytes, not characters: four bytes per emoji.
    assert_eq!(size(&"🙂".repeat(582)), Ok(177), "2328 bytes");
    assert_eq!(qr_json(&"🙂".repeat(583)).unwrap_err().message, "that text is too long for a QR code", "2332 bytes");
    assert_eq!(qr(&"🙂".repeat(583)), "");
    assert_eq!(qr_json("").unwrap_err().message, "no text to encode");
}

#[test]
fn qr_draws_terminal_blocks_two_module_rows_per_line_inside_a_quiet_zone() {
    let drawn = qr("a");
    let lines: Vec<&str> = drawn.lines().collect();
    assert_eq!(lines.len(), 13, "21 modules and a 2-module quiet zone, two rows per line");
    assert!(lines.iter().all(|l| l.chars().count() == 25), "{drawn}");
    assert!(drawn.chars().all(|c| matches!(c, ' ' | '▀' | '▄' | '█' | '\n')), "{drawn}");
    assert!(lines[0].chars().all(|c| c == '█'), "the quiet zone is light, drawn as full blocks");
}

#[test]
fn the_ready_line_keeps_null_pair_and_tunnel_when_locked_or_the_tunnel_failed() {
    let url = "http://127.0.0.1:7777/";
    for (line, via) in [
        (ready_line(url, None, None, None, None, "local"), Value::Null),
        (ready_line(url, None, None, Some("h0x.example.com"), None, "vps"), json!("h0x.example.com")),
    ] {
        let text = line.to_string();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        let keys = parsed.as_object().unwrap();
        assert_eq!(keys.len(), 6, "{text}");
        for key in ["url", "pair", "tunnel", "via", "warning", "mode"] {
            assert!(keys.contains_key(key), "{key} is present even when null: {text}");
        }
        assert_eq!((&parsed["url"], &parsed["pair"], &parsed["tunnel"]), (&json!(url), &Value::Null, &Value::Null));
        assert_eq!(parsed["via"], via);
        assert!(!text.contains('\n'), "one line");
    }
}

#[test]
fn a_session_is_good_only_from_the_device_key_it_paired_with() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    let state = std::fs::read_to_string(f.dir.join("state.json")).unwrap();
    assert!(state.contains(&e2e::b64(&phone().device_key.unwrap())), "the device key is kept: {state}");

    let ip: IpAddr = "192.168.1.7".parse().unwrap();
    for n in 0..5 {
        let mut thief = Conn { peer: Some(ip), ..with_device(&STRANGER) };
        let step = f.say(&mut thief, "auth", json!({"session": session}), T + n);
        assert!(step.close && thief.device.is_none(), "{step:?}");
        assert!(step.out[0]["data"]["message"].as_str().unwrap().contains("pair again"), "{step:?}");
    }
    let mut right_key_same_address = Conn { peer: Some(ip), ..phone() };
    let blocked = f.say(&mut right_key_same_address, "auth", json!({"session": session}), T + 10);
    assert!(blocked.out[0]["data"]["message"].as_str().unwrap().contains("too many"), "counted: {blocked:?}");
    let log = std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"command\":\"auth\"").count(), 5, "{log}");
    assert!(!log.contains(&session), "{log}");
    assert_eq!(names(&f.say(&mut phone(), "auth", json!({"session": session}), T + 10)), ["hello", "snapshot"]);
}

#[test]
fn a_session_from_before_device_keys_is_refused_and_the_old_state_still_loads() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    let path = f.dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(state.as_object_mut().unwrap().remove("devices").is_some());
    std::fs::write(&path, state.to_string()).unwrap();
    assert_eq!(f.web.bridge.lock().unwrap().identities().unwrap().len(), 1, "an old state.json still loads");

    let old = f.say(&mut phone(), "auth", json!({"session": session}), T);
    assert!(old.close && old.out[0]["data"]["message"].as_str().unwrap().contains("pair again"), "{old:?}");
    let code = f.code(T);
    let again = f.say(&mut phone(), "pair", json!({"token": code}), T);
    assert_eq!(names(&again), ["paired", "snapshot"], "pairing again works");
    let fresh = again.out[0]["data"]["session"].as_str().unwrap();
    assert_eq!(names(&f.say(&mut phone(), "auth", json!({"session": fresh}), T)), ["hello", "snapshot"]);
}

#[test]
fn a_connection_without_a_device_key_cannot_pair_or_auth_and_keeps_its_code() {
    let f = fixture(Vec::new());
    let code = f.code(T);
    let mut bare = Conn::default();
    let step = f.say(&mut bare, "pair", json!({"token": code}), T);
    assert!(step.close && step.out[0]["data"]["message"] == "no device key", "{step:?}");
    assert!(f.say(&mut bare, "auth", json!({"session": "0".repeat(64)}), T).close);
    assert_eq!(names(&f.say(&mut phone(), "pair", json!({"token": code}), T)), ["paired", "snapshot"]);
}

#[test]
fn links_carry_the_servers_fingerprint_and_it_survives_a_restart() {
    let bridge = crate::bridge::scratch();
    let key = server_key(&bridge).unwrap();
    assert_eq!(key.fp().len(), 43, "base64url of a SHA-256");
    assert_eq!(
        pair_link("http://192.168.1.20:8377", "ABCD2345", &key),
        format!("http://192.168.1.20:8377/#pair=ABCD2345&v=2&fp={}", key.fp())
    );
    let restarted = Bridge::at(bridge.dir.clone(), Default::default());
    assert_eq!(server_key(&restarted).unwrap().fp(), key.fp(), "stable across restarts");

    // A damaged entry is replaced (and stays replaced), never used.
    bridge.secret_put("web.key", b"short").unwrap();
    let fresh = server_key(&bridge).unwrap();
    assert_ne!(fresh.fp(), key.fp());
    assert_eq!(server_key(&bridge).unwrap().fp(), fresh.fp());
    bridge.secret_put("web.key", &[0; 32]).unwrap();
    assert_ne!(server_key(&bridge).unwrap().fp(), fresh.fp(), "zero is no key");
    let _ = bridge.secret_del("web.key");
    let _ = std::fs::remove_dir_all(&bridge.dir);
}

#[test]
fn a_plaintext_legacy_client_is_closed_and_its_code_is_not_spent() {
    let (f, addr) = start();
    let code = f.code(crate::runtime::now_ms());
    let mut old = ws(addr, &format!("http://{addr}"));
    old.send("pair", json!({"token": code, "label": "old"}));
    assert_eq!(old.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "closed, with not one byte in the clear");
    assert!(old.frame().is_none());

    let mut phone = ws_secure(&f, addr, &PHONE);
    phone.send("pair", json!({"token": code}));
    assert_eq!(phone.recv().unwrap()["name"], "paired", "the code was not consumed");
}

#[test]
fn after_the_handshake_only_sealed_binary_frames_are_heard() {
    let (f, addr) = start();
    let text = http::client_frame(1, br#"{"name":"ping"}"#);
    let second_hello = e2e::client_start(&PHONE).unwrap().hello().to_vec();
    let mut other_channel = ws_secure(&f, addr, &STRANGER).chan.take().unwrap();
    let junk = other_channel.seal(br#"{"name":"ping"}"#).unwrap();
    for (what, frame) in [
        ("a text frame", text),
        ("a second hello", http::client_frame(1, &second_hello)),
        ("a frame sealed under another key", http::client_frame(2, &junk)),
    ] {
        let mut client = ws_secure(&f, addr, &PHONE);
        client.stream.write_all(&frame).unwrap();
        assert!(client.hung_up(), "{what}");
    }

    let mut client = ws_secure(&f, addr, &PHONE);
    let mut sealed = client.chan.as_mut().unwrap().seal(br#"{"name":"ping"}"#).unwrap();
    let last = sealed.len() - 1;
    sealed[last] ^= 1;
    client.stream.write_all(&http::client_frame(2, &sealed)).unwrap();
    assert!(client.hung_up(), "a tampered frame");

    let mut client = ws_secure(&f, addr, &PHONE);
    let ping = client.chan.as_mut().unwrap().seal(br#"{"name":"ping"}"#).unwrap();
    client.stream.write_all(&http::client_frame(2, &ping)).unwrap();
    assert_eq!(client.recv().unwrap()["name"], "pong");
    client.stream.write_all(&http::client_frame(2, &ping)).unwrap();
    assert!(client.hung_up(), "a replayed frame");

    let mut client = ws_secure(&f, addr, &PHONE);
    client.send_sealed(&[0xff, 0xfe]);
    assert!(client.hung_up(), "sealed bytes that are not UTF-8");
    let mut client = ws_secure(&f, addr, &PHONE);
    client.send_sealed(b"not json");
    assert_eq!(client.recv().unwrap()["data"]["message"], "not JSON", "a sealed refusal is itself sealed");
    assert!(client.hung_up());
}

#[test]
fn a_first_frame_that_is_not_a_small_good_hello_closes_the_socket() {
    let (_f, addr) = start();
    let hello = String::from_utf8(e2e::client_start(&PHONE).unwrap().hello().to_vec()).unwrap();
    let padded = format!("{},\"x\":\"{}\"}}", hello.trim_end_matches('}'), "a".repeat(MAX_HELLO));
    let swapped = hello.replace("\"v\":1", "\"v\":2");
    for (what, frame) in [
        ("an empty text", http::client_frame(1, b"")),
        ("not JSON", http::client_frame(1, b"hello")),
        ("an old-style message", http::client_frame(1, br#"{"name":"auth","data":{"session":"x"}}"#)),
        ("a hello over the cap", http::client_frame(1, padded.as_bytes())),
        ("another version", http::client_frame(1, swapped.as_bytes())),
        ("binary", http::client_frame(2, hello.as_bytes())),
    ] {
        let mut client = ws(addr, &format!("http://{addr}"));
        client.stream.write_all(&frame).unwrap();
        assert_eq!(client.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "{what}");
    }
}

#[test]
fn auth_from_another_device_key_is_refused_and_counted_over_the_socket() {
    let (f, addr) = start();
    let mut phone = ws_secure(&f, addr, &PHONE);
    phone.send("pair", json!({"token": f.code(crate::runtime::now_ms()), "label": "phone"}));
    let session = phone.recv().unwrap()["data"]["session"].as_str().unwrap().to_string();

    let mut thief = ws_secure(&f, addr, &STRANGER);
    thief.send("auth", json!({"session": session}));
    let refused = thief.recv().unwrap();
    assert_eq!(refused["name"], "error");
    assert!(refused["data"]["message"].as_str().unwrap().contains("pair again"), "{refused}");
    assert!(thief.hung_up());
    let log = std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"command\":\"auth\"").count(), 1, "counted: {log}");

    let mut again = ws_secure(&f, addr, &PHONE);
    again.send("auth", json!({"session": session}));
    assert_eq!(again.recv().unwrap()["name"], "hello", "the paired device still gets in");
}

#[test]
fn a_hello_of_exactly_the_cap_is_answered_and_one_byte_more_closes() {
    let (f, addr) = start();
    let hello = String::from_utf8(e2e::client_start(&PHONE).unwrap().hello().to_vec()).unwrap();
    let base = hello.trim_end_matches('}');
    let padded = |len: usize| format!(r#"{base},"x":"{}"}}"#, "a".repeat(len - base.len() - 8));
    let (at_cap, over) = (padded(MAX_HELLO), padded(MAX_HELLO + 1));
    assert_eq!((at_cap.len(), over.len()), (MAX_HELLO, MAX_HELLO + 1));

    let mut client = ws(addr, &format!("http://{addr}"));
    client.stream.write_all(&http::client_frame(1, at_cap.as_bytes())).unwrap();
    let (opcode, answer) = client.frame().unwrap();
    assert_eq!(opcode, 1, "the server hello: {answer:?}");
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(answer["s"], e2e::b64(&f.web.key.public()), "{answer}");

    let mut client = ws(addr, &format!("http://{addr}"));
    client.stream.write_all(&http::client_frame(1, over.as_bytes())).unwrap();
    assert_eq!(client.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "one byte over the cap");
    assert!(client.frame().is_none());
}

/// A version 2 client with this device key.
fn start_v2(device: &[u8; 32]) -> e2e::ClientPending {
    let key = |secret: &[u8; 32]| p256::SecretKey::from_slice(secret).unwrap();
    e2e::start_v2(key(device), key(&[3; 32]), [5; 32], [6; 32])
}

#[test]
fn a_version_2_client_pairs_and_talks_beside_a_version_1_client() {
    let (f, addr) = start();
    let origin = format!("http://{addr}");
    let (mut new, mut old) = (ws(addr, &origin), ws(addr, &origin));
    assert!(new.shake(&f, start_v2(&PHONE)).get("c").is_some());
    assert!(old.shake(&f, e2e::client_start(&STRANGER).unwrap()).get("c").is_none());
    for client in [&mut new, &mut old] {
        client.send("pair", json!({"token": f.code(crate::runtime::now_ms()), "label": "phone"}));
        assert_eq!(client.recv().unwrap()["name"], "paired");
        assert_eq!(client.recv().unwrap()["name"], "snapshot");
    }
    for id in 0..3 {
        for client in [&mut new, &mut old] {
            client.send("command", json!({"cmd": "kill", "terminal": "t1", "id": id}));
            let reply = client.recv().unwrap();
            assert_eq!((&reply["data"]["kind"], &reply["data"]["id"]), (&json!("needs_confirm"), &json!(id)));
        }
    }
}

#[test]
fn a_version_2_hello_of_exactly_the_cap_works_and_one_byte_more_closes() {
    let (f, addr) = start();
    assert_eq!(MAX_HELLO, 2560);
    let padded = |len: usize| {
        let mut pending = start_v2(&PHONE);
        assert_eq!(pending.hello.pop(), Some(b'}'));
        let pad = "a".repeat(len - pending.hello.len() - r#","x":""}"#.len());
        pending.hello.extend_from_slice(format!(r#","x":"{pad}"}}"#).as_bytes());
        assert_eq!(pending.hello.len(), len);
        pending
    };
    let mut client = ws(addr, &format!("http://{addr}"));
    assert!(client.shake(&f, padded(MAX_HELLO)).get("c").is_some());
    client.send("ping", Value::Null);
    assert_eq!(client.recv().unwrap()["name"], "pong");

    let mut client = ws(addr, &format!("http://{addr}"));
    client.stream.write_all(&http::client_frame(1, padded(MAX_HELLO + 1).hello())).unwrap();
    assert_eq!(client.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "one byte over the cap");
    assert!(client.frame().is_none());
}

#[test]
fn a_bad_k_closes_with_1008_and_no_hello_comes_back() {
    let (_f, addr) = start();
    let hello = String::from_utf8(start_v2(&PHONE).hello().to_vec()).unwrap();
    let k = serde_json::from_str::<Value>(&hello).unwrap()["k"].as_str().unwrap().to_string();
    let good = format!(r#""k":"{k}""#);
    for (what, bad) in [
        ("null", r#""k":null"#.to_string()),
        ("a number", r#""k":1"#.to_string()),
        ("empty", r#""k":"""#.to_string()),
        ("not base64", r#""k":"***""#.to_string()),
        ("one byte short", format!(r#""k":"{}""#, e2e::b64(&[0; 1215]))),
        ("one byte long", format!(r#""k":"{}""#, e2e::b64(&[0; 1217]))),
        ("coefficients out of range", format!(r#""k":"{}""#, e2e::b64(&[0xff; 1216]))),
        ("twice", format!("{good},{good}")),
    ] {
        let bad = hello.replace(&good, &bad);
        assert_ne!(bad, hello);
        let mut client = ws(addr, &format!("http://{addr}"));
        client.stream.write_all(&http::client_frame(1, bad.as_bytes())).unwrap();
        assert_eq!(client.frame(), Some((8, 1008u16.to_be_bytes().to_vec())), "{what}");
        assert!(client.frame().is_none(), "{what}");
    }
}

#[test]
fn a_session_works_over_either_version_but_only_with_its_device_key() {
    let (f, addr) = start();
    let connect = |v2: bool, device: &[u8; 32]| {
        let mut client = ws(addr, &format!("http://{addr}"));
        client.shake(&f, if v2 { start_v2(device) } else { e2e::client_start(device).unwrap() });
        client
    };
    for paired_v2 in [false, true] {
        let mut phone = connect(paired_v2, &PHONE);
        phone.send("pair", json!({"token": f.code(crate::runtime::now_ms()), "label": "phone"}));
        let session = phone.recv().unwrap()["data"]["session"].as_str().unwrap().to_string();
        drop(phone);

        let mut thief = connect(!paired_v2, &STRANGER);
        thief.send("auth", json!({"session": session}));
        let refused = thief.recv().unwrap();
        assert!(refused["data"]["message"].as_str().unwrap().contains("pair again"), "{refused}");
        assert!(thief.hung_up());

        let mut phone = connect(!paired_v2, &PHONE);
        phone.send("auth", json!({"session": session}));
        assert_eq!(phone.recv().unwrap()["name"], "hello", "paired over version 2: {paired_v2}");
    }
}

#[test]
fn a_version_2_handshake_leaves_no_key_or_secret_in_the_log() {
    let (f, addr) = start();
    let mut phone = ws(addr, &format!("http://{addr}"));
    let pending = start_v2(&PHONE);
    let k = serde_json::from_slice::<Value>(pending.hello()).unwrap()["k"].as_str().unwrap().to_string();
    let c = phone.shake(&f, pending)["c"].as_str().unwrap().to_string();
    let code = f.code(crate::runtime::now_ms());
    phone.send("pair", json!({"token": code, "label": "phone"}));
    let session = phone.recv().unwrap()["data"]["session"].as_str().unwrap().to_string();

    let mut thief = ws(addr, &format!("http://{addr}"));
    thief.shake(&f, start_v2(&STRANGER));
    thief.send("auth", json!({"session": session}));
    assert!(thief.hung_up());

    let log = audit_of(&f);
    assert!(log.contains("\"command\":\"auth\""), "the refusal is logged: {log}");
    for (what, secret) in [("k", &k[..32]), ("c", &c[..32]), ("code", code.as_str()), ("session", session.as_str())] {
        assert!(!log.contains(secret), "{what} is in the log: {log}");
    }
}

#[test]
fn many_small_sealed_frames_keep_both_counters_in_step() {
    let (f, addr) = start();
    let mut client = ws_secure(&f, addr, &PHONE);
    for _ in 0..300 {
        client.send("ping", Value::Null);
    }
    for n in 0..300 {
        assert_eq!(client.recv().unwrap()["name"], "pong", "reply {n}");
    }
    client.send("command", json!({"cmd": "list"}));
    assert_eq!(client.recv().unwrap()["data"]["message"], "pair or auth first", "the channel still works");
}

#[test]
fn a_sealed_frame_may_fill_the_frame_cap_and_one_byte_more_closes_with_1009() {
    let (f, addr) = start();
    // The wire payload is the ciphertext then a 16-byte tag.
    let ping = |sealed_len: usize| {
        let pad = sealed_len - 16 - r#"{"name":"ping","data":""}"#.len();
        json!({"name": "ping", "data": "x".repeat(pad)}).to_string()
    };
    let mut client = ws_secure(&f, addr, &PHONE);
    let sealed = client.chan.as_mut().unwrap().seal(ping(http::MAX_FRAME).as_bytes()).unwrap();
    assert_eq!(sealed.len(), http::MAX_FRAME);
    client.stream.write_all(&http::client_frame(2, &sealed)).unwrap();
    assert_eq!(client.recv().unwrap()["name"], "pong", "exactly the cap is fine");

    let mut client = ws_secure(&f, addr, &PHONE);
    let sealed = client.chan.as_mut().unwrap().seal(ping(http::MAX_FRAME + 1).as_bytes()).unwrap();
    assert_eq!(sealed.len(), http::MAX_FRAME + 1);
    client.stream.write_all(&http::client_frame(2, &sealed)).unwrap();
    let close = std::iter::from_fn(|| client.frame()).find(|(op, _)| *op != 2);
    assert_eq!(close, Some((8, 1009u16.to_be_bytes().to_vec())), "too big");
    assert!(client.frame().is_none());
}

#[test]
fn a_hello_alone_does_not_extend_the_auth_deadline_and_nothing_is_said_in_the_clear() {
    let (f, listener) = unserved();
    let (frames, took) = on_a_paused_clock_secure(&f, listener, &PHONE, &json!({"name": "ping"}));
    assert_eq!(frames.last(), Some(&(8, 1001u16.to_be_bytes().to_vec())), "going away");
    let before = &frames[..frames.len() - 1];
    assert!(before.iter().all(|(op, _)| *op == 2), "only sealed frames after the hello: {frames:?}");
    let said: Vec<String> = before
        .iter()
        .map(|(_, plain)| serde_json::from_slice::<Value>(plain).unwrap()["name"].as_str().unwrap().to_string())
        .collect();
    let replies: Vec<&str> = said.iter().map(String::as_str).filter(|name| *name != "heartbeat").collect();
    assert_eq!(replies, ["pong"], "only the reply and sealed heartbeats: {said:?}");
    // The idle paused clock may jump over the server's linger before the client sees the close.
    assert!(took >= AUTH && took <= AUTH + LINGER, "the auth deadline, not a later one: {took:?}");
}

#[test]
fn two_users_get_in_only_with_their_own_device_keys_and_unpairing_one_keeps_the_other() {
    let f = fixture(Vec::new());
    let pair = |conn: &mut Conn| {
        let step = f.say(conn, "pair", json!({"token": f.code(T), "label": "device"}), T);
        let data = &step.out[0]["data"];
        (data["session"].as_str().unwrap().to_string(), u32::try_from(data["id"].as_u64().unwrap()).unwrap())
    };
    let (mine, my_id) = pair(&mut phone());
    let (theirs, _) = pair(&mut with_device(&STRANGER));

    for (session, device) in [(&mine, &STRANGER), (&theirs, &PHONE)] {
        let step = f.say(&mut with_device(device), "auth", json!({"session": session}), T);
        assert!(step.close && step.out[0]["data"]["message"].as_str().unwrap().contains("pair again"), "{step:?}");
    }
    assert_eq!(names(&f.say(&mut phone(), "auth", json!({"session": mine}), T)), ["hello", "snapshot"]);
    let other = f.say(&mut with_device(&STRANGER), "auth", json!({"session": theirs}), T);
    assert_eq!(names(&other), ["hello", "snapshot"]);

    f.web.bridge.lock().unwrap().unpair(Some(my_id)).unwrap();
    let gone = f.say(&mut phone(), "auth", json!({"session": mine}), T);
    assert!(gone.close, "the unpaired device's old session, from its own key: {gone:?}");
    let other = f.say(&mut with_device(&STRANGER), "auth", json!({"session": theirs}), T);
    assert_eq!(names(&other), ["hello", "snapshot"], "the other binding stays");
    let state: Value = serde_json::from_slice(&std::fs::read(f.dir.join("state.json")).unwrap()).unwrap();
    let devices = state["devices"].as_object().unwrap();
    assert_eq!(devices.len(), 1, "{state}");
    let stranger = e2e::b64(&with_device(&STRANGER).device_key.unwrap());
    assert!(devices.values().all(|d| *d == stranger), "{state}");
}

#[test]
fn a_damaged_stored_device_key_refuses_only_its_own_session() {
    let f = fixture(Vec::new());
    let (_, first) = f.paired();
    let path = f.dir.join("state.json");
    let state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let first_user = state["devices"].as_object().unwrap().keys().next().unwrap().clone();
    let (_, second) = f.paired();

    for garbage in [json!("!!not base64!!"), json!(""), json!("AAAA")] {
        let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["devices"][&first_user] = garbage.clone();
        std::fs::write(&path, state.to_string()).unwrap();
        assert_eq!(f.web.bridge.lock().unwrap().identities().unwrap().len(), 2, "it still loads: {garbage}");
        let refused = f.say(&mut phone(), "auth", json!({"session": first}), T);
        let message = refused.out[0]["data"]["message"].as_str().unwrap();
        assert!(refused.close && message.contains("pair again"), "{garbage}: {refused:?}");
        let fine = f.say(&mut phone(), "auth", json!({"session": second}), T);
        assert_eq!(names(&fine), ["hello", "snapshot"], "the other session is untouched: {garbage}");
    }
}

#[test]
fn a_missing_or_wrong_length_or_out_of_range_server_key_is_replaced_and_old_pins_fail() {
    let bridge = crate::bridge::scratch();
    let mut old = server_key(&bridge).unwrap();
    for damage in [None, Some(vec![1u8; 31]), Some(vec![1u8; 33]), Some(vec![1u8; 64]), Some(vec![0xff; 32])] {
        match &damage {
            None => assert!(bridge.secret_del("web.key").unwrap(), "there was one"),
            Some(bytes) => bridge.secret_put("web.key", bytes).unwrap(),
        }
        let fresh = server_key(&bridge).unwrap();
        assert_ne!(fresh.fp(), old.fp(), "{damage:?}");
        assert_eq!(server_key(&bridge).unwrap().fp(), fresh.fp(), "the new key is kept: {damage:?}");
        let pending = e2e::client_start(&PHONE).unwrap();
        let accepted = e2e::server_accept(pending.hello(), &fresh).unwrap();
        assert!(pending.finish(&accepted.server_hello, &old.fp()).is_err(), "pinned to the old key: {damage:?}");
        old = fresh;
    }
    let _ = bridge.secret_del("web.key");
    let _ = std::fs::remove_dir_all(&bridge.dir);
}

#[test]
fn a_bridge_folder_with_spaces_keeps_its_own_stable_fingerprint() {
    let root = std::env::temp_dir().join(format!("h0x core bridge {}", crate::platform::random_hex()));
    let (spaced, other) = (root.join("Program Files (x86)").join("my bridge"), root.join("my bridge 2"));
    let key = server_key(&Bridge::at(spaced.clone(), Default::default())).unwrap();
    let again = server_key(&Bridge::at(spaced.clone(), Default::default())).unwrap();
    assert_eq!(again.fp(), key.fp(), "stable across restarts");
    let neighbour = server_key(&Bridge::at(other.clone(), Default::default())).unwrap();
    assert_ne!(neighbour.fp(), key.fp(), "each bridge folder has its own key");
    for dir in [spaced, other] {
        let _ = Bridge::at(dir, Default::default()).secret_del("web.key");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A connection from `ip`.
fn from(ip: &str) -> Conn {
    Conn { peer: Some(ip.parse().unwrap()), ..phone() }
}

#[test]
fn every_way_to_reach_the_panel_but_localhost_warns_about_the_page() {
    assert_eq!(integrity_warning(false, false, false), None, "localhost only: nothing to say");
    for (lan, cloudflare, vps, path) in [
        (true, false, false, "your Wi-Fi"),
        (false, true, false, "Cloudflare"),
        (false, false, true, "your VPS"),
        (true, true, false, "your Wi-Fi, Cloudflare"),
        (true, true, true, "your Wi-Fi, Cloudflare, your VPS"),
    ] {
        let said = integrity_warning(lan, cloudflare, vps).unwrap();
        assert_eq!(
            said,
            format!(
                "messages are end-to-end encrypted, but the page itself is delivered by {path}, so an attacker who controls that path could change it"
            )
        );
    }
}

const DAY: u64 = 24 * 60 * 60_000;

#[test]
fn a_session_lasts_exactly_thirty_days_from_pairing() {
    assert_eq!(SESSION_MS, 30 * DAY);
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    let auth = |now: u64| f.say(&mut from("192.168.1.9"), "auth", json!({"session": session}), now);
    assert_eq!(names(&auth(T + 30 * DAY - 1)), ["hello", "snapshot"], "one millisecond before it turns 30 days old");
    let late = auth(T + 30 * DAY);
    assert!(late.close, "30 days old: expired");
    assert_eq!(late.out[0]["data"]["message"], "unknown or revoked session; pair again");
    assert!(auth(T + 400 * DAY).close, "and it stays expired");
    let again = f.say(&mut phone(), "pair", json!({"token": f.code(T + 31 * DAY)}), T + 31 * DAY);
    assert_eq!(names(&again), ["paired", "snapshot"], "the device pairs again and gets a fresh 30 days");
}

#[test]
fn a_session_saved_before_expiry_existed_counts_from_when_it_is_first_seen() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    let path = f.dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(state.as_object_mut().unwrap().remove("session_times").is_some(), "the new field is saved");
    std::fs::write(&path, state.to_string()).unwrap();
    let auth = |now: u64| f.say(&mut from("192.168.1.9"), "auth", json!({"session": session}), now);
    let first = T + 5 * DAY;
    assert_eq!(names(&auth(first)), ["hello", "snapshot"], "an old state.json still loads and works");
    let state = std::fs::read_to_string(&path).unwrap();
    assert!(state.contains("session_times") && state.contains(&first.to_string()), "dated now, kept: {state}");
    assert_eq!(names(&auth(first + 30 * DAY - 1)), ["hello", "snapshot"]);
    assert!(auth(first + 30 * DAY).close, "30 days after it was first seen");
}

#[test]
fn wrong_pairing_codes_are_limited_per_source_and_before_the_code_is_checked() {
    let f = fixture(Vec::new());
    let code = f.code(T);
    for n in 0..5 {
        assert!(f.say(&mut from("203.0.113.5"), "pair", json!({"token": "AAAAAAAA"}), T + n).close);
    }
    let block = T + 4 + PAIR_BLOCK_MS;
    for now in [T + 10, block - 1] {
        let refused = f.say(&mut from("203.0.113.5"), "pair", json!({"token": code}), now);
        assert!(refused.close && refused.out[0]["data"]["message"].as_str().unwrap().contains("too many"), "{now}");
    }
    let log = std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"command\":\"pair\"").count(), 5, "a refused source is not even checked: {log}");
    let mut second = from("203.0.113.6");
    let step = f.say(&mut second, "pair", json!({"token": code}), T + 20);
    assert_eq!(names(&step), ["paired", "snapshot"], "another source still pairs, and the code was not spent");
    let again = f.say(&mut from("203.0.113.5"), "pair", json!({"token": f.code(block)}), block);
    assert_eq!(names(&again), ["paired", "snapshot"], "the block ends after ten minutes");
}

#[test]
fn a_right_code_clears_the_sources_wrong_ones() {
    let f = fixture(Vec::new());
    let code = f.code(T);
    for n in 0..4 {
        assert!(f.say(&mut from("203.0.113.5"), "pair", json!({"token": "AAAAAAAA"}), T + n).close);
    }
    assert_eq!(names(&f.say(&mut from("203.0.113.5"), "pair", json!({"token": code}), T + 5)), ["paired", "snapshot"]);
    let code = f.code(T + 6);
    for n in 0..4 {
        assert!(f.say(&mut from("203.0.113.5"), "pair", json!({"token": "AAAAAAAA"}), T + 7 + n).close);
    }
    let step = f.say(&mut from("203.0.113.5"), "pair", json!({"token": code}), T + 12);
    assert_eq!(names(&step), ["paired", "snapshot"], "four wrong, one right, four wrong: never five in a row");
}

#[test]
fn web_failures_do_not_touch_telegram_pairing_and_the_other_way_round() {
    let f = fixture(Vec::new());
    for n in 0..20 {
        let ip = format!("203.0.113.{n}");
        assert!(f.say(&mut from(&ip), "pair", json!({"token": "AAAAAAAA"}), T + n).close);
    }
    let bridge = f.web.bridge.lock().unwrap();
    let (code, _) = bridge.pair("telegram", T + 30).unwrap();
    assert!(bridge.pair_verify("telegram", "42", "me", &code, T + 31).is_ok(), "telegram pairs after 20 web failures");
    for n in 0..5 {
        assert!(bridge.pair_verify("telegram", "666", "", "AAAAAAAA", T + 40 + n).is_err());
    }
    let err = bridge.pair_verify("telegram", "666", "", "AAAAAAAA", T + 50).unwrap_err();
    assert!(err.message.contains("disabled"), "telegram is blocked by its own failures: {}", err.message);
    let (web_code, _) = bridge.pair("web", T + 51).unwrap();
    drop(bridge);
    let step = f.say(&mut from("203.0.113.99"), "pair", json!({"token": web_code}), T + 52);
    assert_eq!(names(&step), ["paired", "snapshot"], "web pairing is not blocked by telegram failures");
}

#[test]
fn a_full_server_refuses_the_extra_connection_with_503_and_serves_again_when_one_leaves() {
    let (_f, addr) = start();
    let held: Vec<TcpStream> = (0..MAX_CONNECTIONS).map(|_| TcpStream::connect(addr).unwrap()).collect();
    let mut extra = TcpStream::connect(addr).unwrap();
    extra.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut answer = Vec::new();
    let _ = extra.read_to_end(&mut answer);
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer:?}");
    drop(held);
    let head = format!("GET / HTTP/1.1\nHost: {addr}\n\n");
    let served = (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        request(addr, &head).starts_with("HTTP/1.1 200 ")
    });
    assert!(served, "the slots came back");
}

#[test]
fn the_warning_names_every_path_in_one_fixed_order() {
    for (lan, cloudflare, vps, path) in
        [(true, false, true, "by your Wi-Fi, your VPS, so"), (false, true, true, "by Cloudflare, your VPS, so")]
    {
        let said = integrity_warning(lan, cloudflare, vps).unwrap();
        assert!(said.contains(path), "{said}");
    }
}

/// The `n`th of many distinct sources.
fn source(n: u32) -> Option<IpAddr> {
    Some(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + n)))
}

#[test]
fn the_strike_map_at_its_cap_forgets_only_the_sources_it_is_not_refusing() {
    let strikes = Strikes::default();
    for _ in 0..AUTH_STRIKES {
        strikes.add(source(0), T, PAIR_BLOCK_MS);
    }
    for n in 1..u32::try_from(MAX_SOURCES).unwrap() {
        strikes.add(source(n), T, PAIR_BLOCK_MS);
    }
    assert_eq!(strikes.0.lock().unwrap().len(), MAX_SOURCES, "full, not yet trimmed");
    let late = u32::try_from(MAX_SOURCES).unwrap();
    strikes.add(source(late), T + 1, PAIR_BLOCK_MS);
    assert_eq!(strikes.0.lock().unwrap().len(), MAX_SOURCES, "never past the cap");
    assert!(strikes.refused(source(0), T + 1), "a refused source stays refused at the cap");
    assert!(!strikes.0.lock().unwrap().contains_key(&source(late).unwrap()), "the newcomer goes untracked");
    for _ in 1..AUTH_STRIKES - 1 {
        strikes.add(source(1), T + 2, PAIR_BLOCK_MS);
    }
    assert!(!strikes.refused(source(1), T + 2), "a partial count survives the cap: 1 + 3 = 4 strikes");
    strikes.add(source(1), T + 3, PAIR_BLOCK_MS);
    assert!(strikes.refused(source(1), T + 3), "and the fifth refuses it, cap or no cap");
    assert_eq!(strikes.0.lock().unwrap().len(), MAX_SOURCES);
    // Once a block has ended it is room for a newcomer.
    strikes.add(source(late), T + PAIR_BLOCK_MS + 10, PAIR_BLOCK_MS);
    assert!(strikes.0.lock().unwrap().len() <= MAX_SOURCES);
    assert!(strikes.0.lock().unwrap().contains_key(&source(late).unwrap()), "tracked once a block ended");
}

#[test]
fn a_full_map_of_blocked_sources_stays_bounded() {
    let strikes = Strikes::default();
    for n in 0..u32::try_from(MAX_SOURCES).unwrap() + 50 {
        for _ in 0..AUTH_STRIKES {
            strikes.add(source(n), T, PAIR_BLOCK_MS);
        }
    }
    assert_eq!(strikes.0.lock().unwrap().len(), MAX_SOURCES);
    assert!(strikes.refused(source(0), T + 1));
    assert!(!strikes.refused(source(u32::try_from(MAX_SOURCES).unwrap() + 1), T + 1), "untracked, not refused");
}

#[test]
fn an_unknown_source_is_never_counted_nor_refused() {
    let strikes = Strikes::default();
    for n in 0..20 {
        strikes.add(None, T + n, PAIR_BLOCK_MS);
    }
    assert!(strikes.0.lock().unwrap().is_empty());
    assert!(!strikes.refused(None, T + 20));
    strikes.clear(None);
    strikes.clear(source(1));
}

#[test]
fn failed_auths_and_wrong_pairing_codes_are_counted_apart() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    for n in 0..5 {
        assert!(f.say(&mut from("203.0.113.7"), "auth", json!({"session": "nope"}), T + n).close);
    }
    let refused = f.say(&mut from("203.0.113.7"), "auth", json!({"session": session}), T + 10);
    assert!(refused.out[0]["data"]["message"].as_str().unwrap().contains("too many"), "{refused:?}");
    let step = f.say(&mut from("203.0.113.7"), "pair", json!({"token": f.code(T + 11)}), T + 11);
    assert_eq!(names(&step), ["paired", "snapshot"], "auth failures do not block pairing");

    f.code(T + 20);
    for n in 0..5 {
        assert!(f.say(&mut from("203.0.113.8"), "pair", json!({"token": "AAAAAAAA"}), T + 20 + n).close);
    }
    let auth = f.say(&mut from("203.0.113.8"), "auth", json!({"session": session}), T + 30);
    assert_eq!(names(&auth), ["hello", "snapshot"], "wrong codes do not block auth");
}

#[test]
fn web_and_telegram_pairing_blocks_end_independently() {
    let f = fixture(Vec::new());
    f.code(T);
    for n in 0..5 {
        assert!(f.say(&mut from("203.0.113.5"), "pair", json!({"token": "AAAAAAAA"}), T + n).close);
    }
    let web_ends = T + 4 + PAIR_BLOCK_MS;
    let chat = T + 100_000;
    let bridge = f.web.bridge.lock().unwrap();
    bridge.pair("telegram", chat).unwrap();
    for n in 0..5 {
        assert!(bridge.pair_verify("telegram", "666", "", "AAAAAAAA", chat + n).is_err());
    }
    let chat_ends = chat + 4 + crate::bridge::BLOCK_MS;
    assert!(web_ends < chat_ends);
    drop(bridge);

    let step = f.say(&mut from("203.0.113.5"), "pair", json!({"token": f.code(web_ends)}), web_ends);
    assert_eq!(names(&step), ["paired", "snapshot"], "the web block ended on its own clock");
    let bridge = f.web.bridge.lock().unwrap();
    let (code, _) = bridge.pair("telegram", web_ends).unwrap();
    assert!(bridge.pair_verify("telegram", "666", "", &code, chat_ends - 1).is_err(), "that account is still refused");
    assert!(bridge.pair_verify("telegram", "666", "", &code, chat_ends).is_ok(), "and telegram's on its own");
}

#[test]
fn a_session_survives_the_clock_going_back_but_still_expires_thirty_days_after_pairing() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    let auth = |now: u64| f.say(&mut from("192.168.1.9"), "auth", json!({"session": session}), now);
    assert_eq!(names(&auth(T / 2)), ["hello", "snapshot"], "a clock set back");
    assert_eq!(names(&auth(0)), ["hello", "snapshot"], "a clock at the epoch");
    assert_eq!(names(&auth(T + 30 * DAY - 1)), ["hello", "snapshot"]);
    assert!(auth(T + 30 * DAY).close, "going back did not move the pairing date");
}

#[test]
fn a_new_pairing_gets_a_new_thirty_days_and_unpairing_forgets_the_date() {
    let f = fixture(Vec::new());
    let (_, old) = f.paired();
    let later = T + 20 * DAY;
    let (_, session) = f.paired_at(later);
    let auth = |token: &str, now: u64| f.say(&mut from("192.168.1.9"), "auth", json!({"session": token}), now);
    assert!(auth(&old, later + 10 * DAY).close, "the first pairing's 30 days are its own");
    assert_eq!(names(&auth(&session, later + 30 * DAY - 1)), ["hello", "snapshot"]);
    assert!(auth(&session, later + 30 * DAY).close);

    assert_eq!(f.web.bridge.lock().unwrap().unpair(None).unwrap(), 2);
    let state: Value = serde_json::from_slice(&std::fs::read(f.dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["session_times"], json!({}), "{state}");
    assert!(auth(&session, later).close, "an unpaired device's session is gone");
}

const PANEL: &str = "panel.example.org";

/// The server on a loopback port, as the vps forward: `PANEL` is its public host.
fn start_via() -> (Fixture, SocketAddr) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let f = fixture_via(vps::with_public(hosts(Ipv4Addr::LOCALHOST, addr.port()), Some(PANEL)), Some(PANEL));
    let web = f.web.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move { serve(tokio::net::TcpListener::from_std(listener).unwrap(), web).await });
    });
    (f, addr)
}

/// A WebSocket upgrade as the vps proxy sends it for `visitor`: the head of the answer, and the open stream.
fn ws_via(addr: SocketAddr, visitor: &str) -> (String, TcpStream) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "GET /ws HTTP/1.1\r\nHost: {PANEL}\r\nOrigin: https://{PANEL}\r\nX-Forwarded-For: 6.6.6.6, {visitor}\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let mut byte = [0u8];
    while !answer.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
        answer.push(byte[0]);
    }
    (String::from_utf8_lossy(&answer).into_owned(), stream)
}

#[test]
fn one_source_cannot_hold_every_slot_before_it_authenticates() {
    let (_f, addr) = start_via();
    let (a, b) = ("198.51.100.7", "198.51.100.8");
    let mut open: Vec<_> = (0..MAX_UNAUTHENTICATED_PER_SOURCE).map(|_| ws_via(addr, a)).collect();
    assert!(open.iter().all(|(head, _)| head.starts_with("HTTP/1.1 101 ")), "up to the share is served");
    let (refused, _) = ws_via(addr, a);
    assert!(refused.starts_with("HTTP/1.1 503 "), "that source is full: {refused}");
    let (other, _keep) = ws_via(addr, b);
    assert!(other.starts_with("HTTP/1.1 101 "), "another source is still served: {other}");
    // Hanging up frees its place.
    open.truncate(MAX_UNAUTHENTICATED_PER_SOURCE - 1);
    let mut served = false;
    for _ in 0..100 {
        served = ws_via(addr, a).0.starts_with("HTTP/1.1 101 ");
        if served {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(served, "a closed connection gives its place back");
}

#[test]
fn behind_tailscale_serve_its_https_origin_is_served_and_sources_come_from_its_forward() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let serve_host = format!("box.tail1234.ts.net:{}", addr.port());
    let mut allowed = hosts(Ipv4Addr::LOCALHOST, addr.port());
    allowed.push(serve_host.clone());
    let mut f = fixture(allowed);
    Arc::get_mut(&mut f.web).unwrap().serve = Some(serve_host.clone());
    let web = f.web.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move { serve(tokio::net::TcpListener::from_std(listener).unwrap(), web).await });
    });
    let ws = |origin: &str, visitor: &str| {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "GET /ws HTTP/1.1\r\nHost: {serve_host}\r\nOrigin: {origin}\r\nX-Forwarded-For: 6.6.6.6, {visitor}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let mut byte = [0u8];
        while !answer.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
            answer.push(byte[0]);
        }
        (String::from_utf8_lossy(&answer).into_owned(), stream)
    };
    let ours = format!("https://{serve_host}");
    let wrong_port = format!("https://box.tail1234.ts.net:{}", addr.port() as u32 + 1);
    for bad in [wrong_port.as_str(), "https://evil.example", "https://127.0.0.1", "https://box.tail1234.ts.net"] {
        let (head, _) = ws(bad, "100.64.0.7");
        assert!(head.starts_with("HTTP/1.1 403 "), "{bad}: {head}");
    }
    // Each visitor behind serve has its own share of unauthenticated places.
    let (a, b) = ("100.64.0.7", "100.64.0.8");
    let open: Vec<_> = (0..MAX_UNAUTHENTICATED_PER_SOURCE).map(|_| ws(&ours, a)).collect();
    assert!(open.iter().all(|(head, _)| head.starts_with("HTTP/1.1 101 ")), "the serve origin is served");
    let (refused, _) = ws(&ours, a);
    assert!(refused.starts_with("HTTP/1.1 503 "), "that visitor is full: {refused}");
    let (other, _keep) = ws(&ours, b);
    assert!(other.starts_with("HTTP/1.1 101 "), "another visitor is still served: {other}");
}

#[test]
fn a_sources_places_are_counted_per_address_and_freed_on_drop() {
    let sources = Arc::new(Sources::default());
    let (a, b): (IpAddr, IpAddr) = ("203.0.113.5".parse().unwrap(), "2001:db8::5".parse().unwrap());
    let mut held: Vec<_> = (0..MAX_UNAUTHENTICATED_PER_SOURCE).map(|_| sources.take(a).unwrap()).collect();
    assert!(sources.take(a).is_none(), "the share is spent");
    assert!(sources.take(b).is_some(), "another address has its own");
    drop(held.pop());
    assert!(sources.take(a).is_some(), "one freed, one taken");
    drop(held);
    assert!(sources.0.lock().unwrap().is_empty(), "nothing is remembered for sources with no connection");
}

#[test]
fn a_flood_of_failures_cannot_push_real_entries_out_of_the_audit_log() {
    let f = fixture(Vec::new());
    let real = json!({"time_ms": T, "identity": "web:me", "command": "list", "result": "ok"});
    f.web.bridge.lock().unwrap().audit(real.clone()).unwrap();
    for n in 0..200u32 {
        let source = format!("203.0.{}.{}", n / 250, n % 250 + 1);
        assert!(f.say(&mut from(&source), "auth", json!({"session": "wrong"}), T + 10).close);
    }
    for n in 0..50u32 {
        let result = f.web.bridge.lock().unwrap().pair_verify("telegram", &n.to_string(), "", "AAAAAAAA", T + 20);
        assert!(result.is_err());
    }
    let read = || std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    let log = read();
    assert_eq!(log.matches("\"command\":\"list\"").count(), 1, "the real entry is still there, verbatim: {log}");
    assert!(log.contains(&real.to_string()));
    let attempts =
        log.lines().filter(|l| l.contains("\"command\":\"auth\"") || l.contains("\"command\":\"pair\"")).count();
    assert_eq!(attempts, 5, "only the first few failures of the minute are lines: {log}");
    assert!(log.len() < 2_000, "the log did not grow with the flood: {} bytes", log.len());
    // The next minute: an authenticated entry brings the summary first, then itself, verbatim.
    let later = json!({"time_ms": T + 70_000, "identity": "web:me", "command": "status", "result": "ok"});
    f.web.bridge.lock().unwrap().audit(later.clone()).unwrap();
    let log = read();
    let lines: Vec<&str> = log.lines().collect();
    assert!(
        lines[lines.len() - 2].contains("245 more failed attempts from 245 sources in the last minute"),
        "one aggregate line: {log}"
    );
    assert_eq!(lines[lines.len() - 1], later.to_string());
    // And a new minute writes its first failures verbatim again.
    assert!(f.say(&mut from("198.51.100.1"), "auth", json!({"session": "wrong"}), T + 71_000).close);
    assert_eq!(read().matches("\"command\":\"auth\"").count(), 6);
}

#[test]
fn an_open_socket_closes_at_the_next_heartbeat_once_its_session_turns_thirty_days_old() {
    let (f, listener) = unserved();
    let (_, session) = f.paired_at(crate::runtime::now_ms());
    let auth = json!({"name": "auth", "data": {"session": session}});
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    let (frames, took) = runtime.block_on(async {
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (mut rd, mut wr) = client.into_split();
        let pending = e2e::client_start(&PHONE).unwrap();
        wr.write_all(&[upgrade_head(addr), http::client_frame(1, pending.hello())].concat()).await.unwrap();
        server.readable().await.unwrap();
        let start = tokio::time::Instant::now();
        let served = tokio::spawn(connection(server, f.web.clone()));
        let (_, hello) = spinning(async {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(rd.read_u8().await.unwrap());
            }
            read_frame(&mut rd).await
        })
        .await;
        let mut chan = pending.finish(&hello, &f.web.key.fp()).unwrap();
        wr.write_all(&http::client_frame(2, &chan.seal(auth.to_string().as_bytes()).unwrap())).await.unwrap();
        // Authenticated: the snapshot has arrived. The wait spins instead of idling: an idle
        // paused runtime jumps the clock ahead, and the server would run its heartbeats before
        // the session below is aged.
        loop {
            let (op, payload) = spinning(read_frame(&mut rd)).await;
            assert_eq!(op, 2);
            let msg: Value = serde_json::from_slice(&chan.open(&payload).unwrap()).unwrap();
            if msg["name"] == "snapshot" {
                break;
            }
        }
        // The session now dates from the epoch: far more than 30 days old.
        let path = f.dir.join("state.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for made in state["session_times"].as_object_mut().unwrap().values_mut() {
            *made = json!(0);
        }
        std::fs::write(&path, state.to_string()).unwrap();
        let mut heard = Vec::new();
        rd.read_to_end(&mut heard).await.unwrap();
        let took = start.elapsed();
        served.await.unwrap();
        drop(wr);
        (frames_from(&heard), took)
    });
    assert_eq!(frames.last(), Some(&(8, 1008u16.to_be_bytes().to_vec())), "closed by policy: {frames:?}");
    assert!(frames.iter().all(|(op, _)| *op == 8), "not even a heartbeat after it expired: {frames:?}");
    assert!(took <= HEARTBEAT + Duration::from_secs(1) && took < IDLE, "at the next heartbeat, not at idle: {took:?}");
}

#[test]
fn an_open_sessions_age_ends_exactly_at_thirty_days_and_what_cannot_be_aged_stays_open() {
    let f = fixture(Vec::new());
    let (conn, _) = f.paired_at(T);
    assert!(f.web.session_alive(&conn, T + SESSION_MS - 1), "one millisecond under thirty days");
    assert!(!f.web.session_alive(&conn, T + SESSION_MS), "exactly thirty days: closed at that heartbeat");
    assert!(!f.web.session_alive(&conn, u64::MAX), "the far future");
    assert!(f.web.session_alive(&conn, 0), "a clock gone back does not end it");
    assert!(f.web.session_alive(&phone(), u64::MAX), "a socket that never authenticated has no session to age");
    let nobody = Conn { device: Some(Sender { transport: "web".into(), user_id: "nobody".into() }), ..phone() };
    assert!(!f.web.session_alive(&nobody, T), "a user the state does not know is closed at the heartbeat");
    let path = f.dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    state.as_object_mut().unwrap().remove("session_times");
    std::fs::write(&path, state.to_string()).unwrap();
    assert!(f.web.session_alive(&conn, u64::MAX), "still paired, from before dates: the next auth dates it");
    std::fs::write(f.dir.join("state.json"), "not json").unwrap();
    assert!(f.web.session_alive(&conn, u64::MAX), "an unreadable state: the next auth decides");
}

#[test]
fn authenticating_gives_one_place_back_to_its_source_and_closing_after_frees_nothing_more() {
    let (f, addr) = start_via();
    let (_, session) = f.paired_at(crate::runtime::now_ms());
    let a = "198.51.100.7";
    let mut open: Vec<_> = (0..MAX_UNAUTHENTICATED_PER_SOURCE).map(|_| ws_via(addr, a)).collect();
    assert!(open.iter().all(|(head, _)| head.starts_with("HTTP/1.1 101 ")), "up to the share is served");
    let (_, stream) = open.pop().unwrap();
    let mut phone = Client { stream, chan: None };
    phone.secure(&f, &PHONE);
    phone.send("auth", json!({"session": session}));
    assert_eq!(phone.recv().unwrap()["name"], "hello");
    let (freed, _freed) = ws_via(addr, a);
    assert!(freed.starts_with("HTTP/1.1 101 "), "the authenticated socket no longer holds a place: {freed}");
    let (full, _) = ws_via(addr, a);
    assert!(full.starts_with("HTTP/1.1 503 "), "one place came back, not more: {full}");
    // The same visitor's header on a request for this machine's own host is not the forward: uncapped.
    let mut local = TcpStream::connect(addr).unwrap();
    local.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nX-Forwarded-For: {a}\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    local.write_all(head.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let mut byte = [0u8];
    while !answer.ends_with(b"\r\n\r\n") && local.read_exact(&mut byte).is_ok() {
        answer.push(byte[0]);
    }
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 101 "), "localhost is counted by its socket, not the header: {answer}");
    // Its place went at auth: the authenticated socket leaving gives nothing back twice.
    drop(phone);
    std::thread::sleep(Duration::from_millis(300));
    let (still, _) = ws_via(addr, a);
    assert!(still.starts_with("HTTP/1.1 503 "), "still full: {still}");
}

#[test]
fn an_unpaired_or_revoked_devices_open_socket_is_closed_at_the_next_check() {
    let f = fixture(Vec::new());
    let (one, _) = f.paired_at(T);
    let (two, _) = f.paired_at(T);
    assert!(f.web.session_alive(&one, T + 1) && f.web.session_alive(&two, T + 1));
    let id = f.web.bridge.lock().unwrap().identities().unwrap()[0].id;
    f.web.bridge.lock().unwrap().unpair(Some(id)).unwrap();
    let alive = [&one, &two].map(|c| f.web.session_alive(c, T + 2));
    assert_eq!(alive.iter().filter(|a| **a).count(), 1, "exactly the unpaired device is closed: {alive:?}");
    f.web.bridge.lock().unwrap().unpair(None).unwrap();
    assert!(!f.web.session_alive(&one, T + 3) && !f.web.session_alive(&two, T + 3), "unpair all closes all");
}

#[test]
fn the_vps_host_is_the_public_host_with_or_without_its_default_port_only() {
    let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
    for (host, via) in [
        (PANEL, true),
        ("panel.example.org:443", true),
        ("panel.example.org:80", true),
        ("PANEL.Example.ORG:443", true),
        ("panel.example.org:8377", false),
        ("panel.example.org:4430", false),
        ("panel.example.org:", false),
        ("panel.example.org.evil.test", false),
        ("127.0.0.1:443", false),
    ] {
        let req = http::Request {
            method: "GET".into(),
            path: "/ws".into(),
            headers: vec![("host".into(), host.into()), ("x-forwarded-for".into(), "198.51.100.7".into())],
        };
        let seen = tunnel::client(&req, ip("127.0.0.1"), false, Some(PANEL));
        assert_eq!(seen, if via { ip("198.51.100.7") } else { ip("127.0.0.1") }, "{host}");
    }
}

// ---- EP-C1: the panel record (`bridge-web.json`) and `bridge pair --transport web --link` ----

const NO_PANEL: &str = "No phone panel is running. Start it with: h0x-core bridge web --lan | --tailscale | --tunnel";

/// A config folder under `root` (its bridge folder is `<sub>/bridge`); removed, with the
/// panel key it made in the secret store, on drop.
struct LinkHome {
    root: std::path::PathBuf,
    paths: Paths,
}

impl Drop for LinkHome {
    fn drop(&mut self) {
        if let Ok(b) = Bridge::open(&self.paths) {
            let _ = b.secret_del("web.key");
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn link_home_at(sub: &str) -> LinkHome {
    let root = std::env::temp_dir().join(format!("h0x-core-link-{}", crate::platform::random_hex()));
    let config_dir = root.join(sub);
    std::fs::create_dir_all(&config_dir).unwrap();
    let paths = Paths {
        socket: root.join("s.sock"),
        holder_socket: root.join("h.sock"),
        state: root.join("state"),
        config: config_dir.join("config.toml"),
    };
    LinkHome { root, paths }
}

fn link_home() -> LinkHome {
    link_home_at("config")
}

impl LinkHome {
    fn bridge(&self) -> Bridge {
        Bridge::open(&self.paths).unwrap()
    }
    fn record(&self) -> std::path::PathBuf {
        self.bridge().dir.join("bridge-web.json")
    }
    fn write_record(&self, body: &str) {
        let b = self.bridge();
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("bridge-web.json"), body).unwrap();
    }
}

/// A listening loopback port standing in for the panel; its `ip:port`.
fn listening() -> (std::net::TcpListener, String) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = l.local_addr().unwrap().to_string();
    (l, origin)
}

/// A loopback port nobody listens on.
fn closed_origin() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = l.local_addr().unwrap().to_string();
    drop(l);
    origin
}

/// The inverse of `percent_encode`, written independently: `%XX` to a byte, everything else as is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn no_panel(err: &RpcError) {
    assert_eq!((err.kind.as_str(), err.message.as_str()), ("bridge", NO_PANEL), "{err:?}");
}

#[test]
fn record_panel_writes_exactly_base_origin_mode_pid_and_start_and_no_secret() {
    let h = link_home();
    let b = h.bridge();
    let (code, _) = b.pair("web", T).unwrap();
    let fp = server_key(&b).unwrap().fp();
    let before = crate::runtime::now_ms();
    record_panel(&b, "http://192.168.1.20:8377", "192.168.1.20:8377", "lan");
    let after = crate::runtime::now_ms();
    let text = std::fs::read_to_string(h.record()).unwrap();
    let saved: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<&str> = saved.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), 6, "{text}");
    assert_eq!(saved["format"], 1, "{text}");
    for key in ["base", "origin", "mode", "pid", "started_ms"] {
        assert!(keys.contains(&key), "{key}: {text}");
    }
    assert_eq!(
        (&saved["base"], &saved["origin"], &saved["mode"], &saved["pid"]),
        (&json!("http://192.168.1.20:8377"), &json!("192.168.1.20:8377"), &json!("lan"), &json!(std::process::id()))
    );
    let started = saved["started_ms"].as_u64().unwrap();
    assert!((before..=after).contains(&started), "{started} in {before}..={after}");
    assert!(!text.contains(&code), "no pairing code in the record: {text}");
    assert!(!text.contains(&fp) && !text.contains("pair"), "no key or link in the record: {text}");
    assert!(!b.dir.join("bridge-web.json.tmp").exists(), "written atomically, no leftover");
}

#[cfg(unix)]
#[test]
fn the_panel_record_and_its_folder_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let h = link_home();
    let b = h.bridge();
    record_panel(&b, "http://127.0.0.1:1", "127.0.0.1:1", "local");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&b.dir), mode(&h.record())), (0o700, 0o600));
}

#[test]
fn every_mode_word_round_trips_through_the_record() {
    let h = link_home();
    let b = h.bridge();
    for mode in ["lan", "tailscale", "tunnel", "vps", "local"] {
        record_panel(&b, "https://h.example", "127.0.0.1:1", mode);
        assert_eq!(recorded(&b), Some(("https://h.example".into(), mode.into())), "{mode}");
    }
}

#[test]
fn the_panel_record_goes_when_its_guard_drops() {
    let h = link_home();
    let b = h.bridge();
    record_panel(&b, "http://127.0.0.1:1", "127.0.0.1:1", "local");
    assert!(h.record().is_file());
    drop(PanelRecord(h.record()));
    assert!(!h.record().exists(), "removed on exit");
    drop(PanelRecord(h.record()));
}

#[test]
fn a_tunnel_ending_restores_the_fallback_or_removes_the_record() {
    let h = link_home();
    let b = h.bridge();
    record_panel(&b, "https://a.trycloudflare.com", "10.0.0.5:8377", "tunnel");
    unrecord_tunnel(&b, Some(&("http://10.0.0.5:8377".into(), "lan".into())), "10.0.0.5:8377");
    let saved: Value = serde_json::from_slice(&std::fs::read(h.record()).unwrap()).unwrap();
    assert_eq!(
        (&saved["base"], &saved["origin"], &saved["mode"]),
        (&json!("http://10.0.0.5:8377"), &json!("10.0.0.5:8377"), &json!("lan"))
    );
    record_panel(&b, "https://a.trycloudflare.com", "127.0.0.1:1", "tunnel");
    unrecord_tunnel(&b, None, "127.0.0.1:1");
    assert!(!h.record().exists(), "nothing a phone can use: no record");
    unrecord_tunnel(&b, None, "127.0.0.1:1");
}

#[test]
fn pair_running_gives_link_app_link_code_expiry_and_qr_for_the_live_panel() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    let base = format!("http://{origin}");
    record_panel(&h.bridge(), &base, &origin, "local");
    let now = crate::runtime::now_ms();
    let (out, human) = pair_running(&h.paths, now).unwrap();
    let keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), 5, "{out}");
    for key in ["link", "app_link", "code", "expires_ms", "qr"] {
        assert!(keys.contains(&key), "{key}: {out}");
    }
    let code = out["code"].as_str().unwrap();
    let fp = server_key(&h.bridge()).unwrap().fp();
    let link = out["link"].as_str().unwrap();
    assert_eq!(link, format!("{base}/#pair={code}&v=2&fp={fp}"));
    assert_eq!(out["expires_ms"].as_u64().unwrap(), now + 5 * 60_000, "absolute epoch ms, five minutes on");
    let app = out["app_link"].as_str().unwrap();
    let encoded = app.strip_prefix("hyperox://pair?link=").expect(app);
    assert_eq!(percent_decode(encoded), link);
    assert!(human.contains(link) && human.contains("works once, expires in 5 minutes"), "{human}");
    assert!(human.contains(&qr(link)), "the terminal QR code of the link");
    let size = usize::try_from(out["qr"]["size"].as_u64().unwrap()).unwrap();
    let rows = out["qr"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), size);
    for row in rows {
        let row = row.as_str().unwrap();
        assert_eq!(row.len(), size, "{row}");
        assert!(row.bytes().all(|c| c == b'0' || c == b'1'), "{row}");
    }
    assert_eq!(out["qr"], qr_json(link).unwrap());
    // The code is the pending web code: it pairs, once.
    let b = h.bridge();
    b.pair_verify("web", "phone", "", code, now + 1).unwrap();
    assert!(b.pair_verify("web", "phone2", "", code, now + 2).is_err(), "works once");
}

#[test]
fn the_link_fingerprint_is_the_one_the_panel_itself_pairs_with() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    let base = format!("http://{origin}");
    record_panel(&h.bridge(), &base, &origin, "local");
    let panel_key = server_key(&h.bridge()).unwrap();
    let (out, _) = pair_running(&h.paths, T).unwrap();
    let own = pair_link(&base, out["code"].as_str().unwrap(), &panel_key);
    assert_eq!(out["link"].as_str().unwrap(), own);
    let (again, _) = pair_running(&h.paths, T + 1).unwrap();
    let fp_of = |v: &Value| v["link"].as_str().unwrap().rsplit("&fp=").next().unwrap().to_string();
    assert_eq!(fp_of(&out), fp_of(&again), "the key persists between calls");
}

#[test]
fn a_second_link_makes_a_new_code_and_the_first_no_longer_pairs() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    record_panel(&h.bridge(), &format!("http://{origin}"), &origin, "lan");
    let (one, _) = pair_running(&h.paths, T).unwrap();
    let (two, _) = pair_running(&h.paths, T + 1).unwrap();
    let (c1, c2) = (one["code"].as_str().unwrap(), two["code"].as_str().unwrap());
    assert_ne!(c1, c2);
    assert_ne!(one["link"], two["link"]);
    let b = h.bridge();
    assert!(b.pair_verify("web", "a", "", c1, T + 2).is_err(), "one pending code: the first is replaced");
    b.pair_verify("web", "b", "", c2, T + 3).unwrap();
}

#[test]
fn a_link_code_expires_after_five_minutes_to_the_millisecond() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    record_panel(&h.bridge(), &format!("http://{origin}"), &origin, "lan");
    let (out, _) = pair_running(&h.paths, T).unwrap();
    let code = out["code"].as_str().unwrap().to_string();
    let b = h.bridge();
    assert!(b.pair_verify("web", "late", "", &code, T + 300_000).is_err(), "expired at exactly five minutes");
    let (out, _) = pair_running(&h.paths, T).unwrap();
    b.pair_verify("web", "in time", "", out["code"].as_str().unwrap(), T + 299_999).unwrap();
}

#[test]
fn no_record_is_no_panel() {
    let h = link_home();
    no_panel(&pair_running(&h.paths, T).unwrap_err());
    assert!(!h.bridge().dir.join("state.json").exists(), "no code was made");
}

#[test]
fn a_record_whose_port_is_closed_is_no_panel() {
    let h = link_home();
    let origin = closed_origin();
    record_panel(&h.bridge(), &format!("http://{origin}"), &origin, "lan");
    no_panel(&pair_running(&h.paths, T).unwrap_err());
}

#[test]
fn a_damaged_record_is_no_panel_and_never_a_panic() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    for body in [
        String::new(),
        "garbage".into(),
        "{\"base\": ".into(),
        "null".into(),
        "[]".into(),
        "\"http://127.0.0.1:1\"".into(),
        "{}".into(),
        format!("{{\"origin\": \"{origin}\", \"mode\": \"lan\"}}"),
        format!("{{\"base\": 7, \"origin\": \"{origin}\"}}"),
        "{\"base\": \"http://x\", \"origin\": 8377}".into(),
        format!("{{\"base\": null, \"origin\": \"{origin}\"}}"),
        format!("{{\"base\": [\"http://x\"], \"origin\": \"{origin}\"}}"),
        "{\"base\": \"http://x\", \"origin\": \"not an address\"}".into(),
        "{\"base\": \"http://x\", \"origin\": \"127.0.0.1\"}".into(),
        "{\"base\": \"http://x\", \"origin\": \"127.0.0.1:99999\"}".into(),
        "{\"base\": \"http://x\", \"origin\": \"\"}".into(),
        "\u{feff}{}".into(),
    ] {
        h.write_record(&body);
        let got = std::panic::catch_unwind(|| pair_running(&h.paths, T));
        let err = got.unwrap_or_else(|_| panic!("panicked on {body:?}")).expect_err(&body);
        no_panel(&err);
    }
}

#[test]
fn recorded_ignores_damaged_or_mistyped_records() {
    let h = link_home();
    let b = h.bridge();
    assert_eq!(recorded(&b), None, "no file");
    for body in
        ["", "garbage", "[]", "{}", "{\"base\": \"x\"}", "{\"mode\": \"lan\"}", "{\"base\": 1, \"mode\": \"lan\"}"]
    {
        h.write_record(body);
        assert_eq!(recorded(&b), None, "{body:?}");
    }
}

#[test]
fn a_base_with_or_without_a_trailing_slash_makes_no_double_slash() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    for base in [format!("http://{origin}"), format!("http://{origin}/")] {
        record_panel(&h.bridge(), &base, &origin, "local");
        let (out, _) = pair_running(&h.paths, T).unwrap();
        let link = out["link"].as_str().unwrap();
        assert!(!link.contains("//#"), "{base} -> {link}");
        assert!(link.starts_with(&format!("http://{origin}/#pair=")), "{base} -> {link}");
    }
}

#[test]
fn percent_encode_leaves_only_unreserved_bytes_and_round_trips_exactly() {
    for text in [
        "",
        "plain-._~AZaz09",
        "https://a.trycloudflare.com/#pair=ABCD2345&fp=x+y/z=",
        "100% sure & more = ok + / : ? # [ ]",
        "http://[fd7a:115c:a1e0::1]:8377/#pair=ABCD2345&fp=a-b_c",
        "http://[::1]:8377/#pair=X",
        "https://panel.example.org/#pair=\u{c4}\u{d6}\u{dc}&fp=\u{65e5}\u{672c}\u{1f600}",
        "%25 already encoded %2F",
        "line\nbreak\ttab\u{0}nul",
    ] {
        let encoded = percent_encode(text);
        assert!(encoded.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)), "{text:?} -> {encoded}");
        assert!(!encoded.contains(['#', '&', '=', '+', '/', ':', '[', ']', '?', ' ']), "{encoded}");
        assert_eq!(percent_decode(&encoded), text, "{encoded}");
    }
    assert_eq!(percent_encode("a b+c%"), "a%20b%2Bc%25", "upper-case hex, space is %20 not +");
    assert_eq!(percent_encode("\u{e9}"), "%C3%A9", "UTF-8 bytes");
}

#[test]
fn an_ipv6_and_unicode_base_survives_the_app_link() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    for base in ["http://[fd7a:115c:a1e0::5]:8377", "https://p\u{e4}nel.example.org"] {
        record_panel(&h.bridge(), base, &origin, "tailscale");
        let (out, _) = pair_running(&h.paths, T).unwrap();
        let link = out["link"].as_str().unwrap();
        assert!(link.starts_with(&format!("{base}/#pair=")), "{link}");
        let app = out["app_link"].as_str().unwrap();
        assert_eq!(percent_decode(app.strip_prefix("hyperox://pair?link=").unwrap()), link);
    }
}

#[test]
fn a_locked_bridge_makes_no_link_code() {
    let h = link_home();
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    record_panel(&h.bridge(), &format!("http://{origin}"), &origin, "lan");
    h.bridge().set_locked(true).unwrap();
    let err = pair_running(&h.paths, T).unwrap_err();
    assert_eq!(err.message, "remote control is locked", "{err:?}");
}

#[test]
fn a_windows_style_bridge_folder_with_spaces_holds_the_record_and_links() {
    let h = link_home_at(r"Users\Jane Q Public\AppData\Roaming\h0x core");
    let b = h.bridge();
    assert!(b.dir.display().to_string().contains("Jane Q Public"), "{}", b.dir.display());
    let (_live, origin) = listening();
    let _panel = hold_panel(&h.bridge(), &origin);
    record_panel(&b, &format!("http://{origin}"), &origin, "lan");
    assert!(b.dir.join("bridge-web.json").is_file());
    let (out, _) = pair_running(&h.paths, T).unwrap();
    assert!(out["link"].as_str().unwrap().starts_with(&format!("http://{origin}/#pair=")));
}

#[test]
fn the_ready_line_mode_is_each_of_the_five_words() {
    for mode in ["lan", "tailscale", "tunnel", "vps", "local"] {
        let line = ready_line("http://127.0.0.1:7777/", None, None, None, None, mode);
        assert_eq!(line["mode"], mode);
        assert_eq!(line.as_object().unwrap().len(), 6, "url, pair, tunnel, via, warning kept");
    }
}

const PASSWORD: &str = "a long password!";

/// A fixture with the browser login on for `ana`, and her ten recovery codes.
fn login_fixture() -> (Fixture, Vec<String>) {
    let f = fixture(Vec::new());
    let setup = f.web.bridge.lock().unwrap().login_set("ana", Some(PASSWORD), T).unwrap();
    (f, setup.recovery)
}

fn attempt(f: &Fixture, ip: &str, user: &str, password: &str, code: &str, now: u64) -> Step {
    f.say(&mut from(ip), "login", json!({"user": user, "password": password, "code": code, "label": "laptop"}), now)
}

fn code_of(step: &Step) -> &Value {
    &step.out[0]["data"]["code"]
}

fn recovery_left(f: &Fixture) -> usize {
    f.web.bridge.lock().unwrap().login_status().unwrap().recovery_left
}

#[test]
fn a_login_pairs_a_device_like_a_pairing_and_its_session_authenticates() {
    let (f, recovery) = login_fixture();
    let mut conn = from("192.168.1.7");
    let step = f.say(
        &mut conn,
        "login",
        json!({"user": "ana", "password": PASSWORD, "code": recovery[0], "label": " laptop "}),
        T,
    );
    assert_eq!((names(&step), step.close), (vec!["paired", "snapshot"], false));
    let session = step.out[0]["data"]["session"].as_str().unwrap();
    assert_eq!(session.len(), 64);
    assert_eq!(step.out[0]["data"]["device"], "login:ana · laptop");
    assert!(conn.device.is_some());
    let me = f.web.bridge.lock().unwrap().identities().unwrap().into_iter().find(|i| i.transport == "web").unwrap();
    assert_eq!(me.label, "login:ana · laptop");
    let state = std::fs::read_to_string(f.dir.join("state.json")).unwrap();
    assert!(!state.contains(session), "only its hash is kept");
    // The session works on a new socket from the same device, and the log has the login but no secret.
    let back = f.say(&mut from("192.168.1.7"), "auth", json!({"session": session}), T + 1);
    assert_eq!(names(&back), ["hello", "snapshot"]);
    let audit = std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap();
    assert!(audit.contains(r#""command":"login""#) && audit.contains(r#""what":"ana""#), "{audit}");
    assert!(!audit.contains(PASSWORD) && !audit.contains(&recovery[0]));
    // A login without a page label is just `login:<user>`.
    let plain =
        f.say(&mut from("192.168.1.7"), "login", json!({"user": "ana", "password": PASSWORD, "code": recovery[1]}), T);
    assert_eq!(plain.out[0]["data"]["device"], "login:ana");
}

#[test]
fn a_wrong_user_password_or_code_all_give_the_same_reply() {
    let (f, recovery) = login_fixture();
    let replies = [
        attempt(&f, "10.0.0.1", "bob", PASSWORD, &recovery[0], T),
        attempt(&f, "10.0.0.2", "ana", "not the password", &recovery[0], T),
        attempt(&f, "10.0.0.3", "ana", PASSWORD, "000000", T),
        attempt(&f, "10.0.0.4", "", "", "", T),
    ];
    for step in &replies {
        assert_eq!(step.out, replies[0].out);
        assert!(step.close);
        assert_eq!(code_of(step), "login_failed");
        assert!(step.out[0]["data"].get("retry_ms").is_none());
    }
    assert_eq!(recovery_left(&f), 10, "nothing was used up");
    let bridge = f.web.bridge.lock().unwrap();
    assert!(bridge.identities().unwrap().is_empty());
}

#[test]
fn the_fifth_wrong_login_still_fails_and_the_sixth_is_locked_with_the_time_left() {
    let (f, recovery) = login_fixture();
    for n in 0..5 {
        let step = attempt(&f, "10.0.0.1", "ana", "wrong wrong wrong", "000000", T + n);
        assert_eq!(code_of(&step), "login_failed", "failure {}", n + 1);
    }
    let locked = attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T + 10);
    assert_eq!((code_of(&locked), locked.close), (&json!("login_locked"), true));
    assert_eq!(locked.out[0]["data"]["retry_ms"], LOGIN_LOCK_MS - 6);
    assert_eq!(recovery_left(&f), 10, "a locked attempt never reached the check, even with right secrets");
    assert_eq!(f.web.bridge.lock().unwrap().load().unwrap().login.unwrap().last_step, 0);
    // The lock ends on time and the right login then works and clears the count.
    let end = T + 4 + LOGIN_LOCK_MS;
    assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], end - 1)), "login_locked");
    let ok = attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], end);
    assert_eq!(names(&ok), ["paired", "snapshot"]);
    for n in 0..4 {
        assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", "wrong wrong wrong", "0", end + n)), "login_failed");
    }
}

#[test]
fn an_address_and_a_user_name_are_locked_independently() {
    let (f, recovery) = login_fixture();
    // One address, many names: the address locks, another address still gets in.
    for n in 0..5 {
        attempt(&f, "10.0.0.1", &format!("user{n}"), "x", "0", T);
    }
    assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T + 1)), "login_locked");
    assert_eq!(names(&attempt(&f, "10.0.0.2", "ana", PASSWORD, &recovery[0], T + 1)), ["paired", "snapshot"]);
    // One name, many addresses: the name locks, a fresh name from a fresh address is fine.
    for n in 0..LOGIN_NAME_STRIKES {
        attempt(&f, &format!("10.0.1.{n}"), "bob", "x", "0", T);
    }
    let locked = attempt(&f, "10.0.2.1", "bob", "x", "0", T + 1);
    assert_eq!(code_of(&locked), "login_locked");
    assert_eq!(code_of(&attempt(&f, "10.0.2.1", "carol", "x", "0", T + 1)), "login_failed");
    // A locked name also locks the real user's own address: ana from a clean address is unaffected.
    assert_eq!(names(&attempt(&f, "10.0.3.1", "ana", PASSWORD, &recovery[1], T + 1)), ["paired", "snapshot"]);
}

#[test]
fn each_further_lock_doubles_up_to_a_day() {
    let locks = Lockouts::<u8>::default();
    let mut now = T;
    let mut seen = Vec::new();
    for _ in 0..9 {
        for n in 0..LOGIN_STRIKES {
            assert_eq!(locks.add(1, now), n + 1 == LOGIN_STRIKES);
        }
        let left = locks.left(&1, now).unwrap();
        seen.push(left);
        now += left;
        assert_eq!(locks.left(&1, now), None, "free the moment it ends");
    }
    let min = LOGIN_LOCK_MS;
    assert_eq!(seen[..4], [min, 2 * min, 4 * min, 8 * min]);
    assert_eq!(seen[6], 64 * min, "16 h");
    assert_eq!(seen[7], LOGIN_LOCK_MAX_MS, "128 x 15 min is capped at 24 h");
    assert_eq!(seen[8], LOGIN_LOCK_MAX_MS);
    locks.clear(&1);
    assert_eq!(locks.left(&1, now), None);
    for _ in 0..LOGIN_STRIKES {
        locks.add(1, now);
    }
    assert_eq!(locks.left(&1, now), Some(min), "a success starts the doubling over");
}

#[test]
fn a_full_lockout_map_stays_bounded_and_forgets_only_idle_entries() {
    let locks = Lockouts::<u32>::default();
    for _ in 0..LOGIN_STRIKES {
        locks.add(0, T);
    }
    for n in 1..u32::try_from(MAX_SOURCES).unwrap() {
        locks.add(n, T);
    }
    locks.add(u32::MAX, T + 1);
    assert_eq!(locks.0.lock().unwrap().len(), MAX_SOURCES);
    assert!(locks.left(&0, T + 1).is_some(), "a locked key stays locked at the cap");
}

#[test]
fn a_public_address_over_plain_http_may_not_log_in_but_the_private_ranges_and_https_may() {
    let (f, recovery) = login_fixture();
    let refused = attempt(&f, "203.0.113.7", "ana", PASSWORD, &recovery[0], T);
    assert_eq!((code_of(&refused), refused.close), (&json!("login_insecure"), true));
    assert_eq!(recovery_left(&f), 10);
    assert_eq!(code_of(&attempt(&f, "2001:db8::1", "ana", PASSWORD, &recovery[0], T)), "login_insecure");
    assert_eq!(
        code_of(&attempt(&f, "172.32.0.1", "ana", PASSWORD, &recovery[0], T)),
        "login_insecure",
        "just outside 172.16/12"
    );
    assert_eq!(
        code_of(&attempt(&f, "100.128.0.1", "ana", PASSWORD, &recovery[0], T)),
        "login_insecure",
        "just outside 100.64/10"
    );
    // Refusals for the address do not count as wrong tries.
    for _ in 0..6 {
        attempt(&f, "203.0.113.7", "ana", "x", "0", T);
    }
    assert_eq!(f.web.login_users.left(&"ana".to_string(), T), None);
    for (n, ip) in [
        "127.0.0.1",
        "::1",
        "::ffff:127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.0.9",
        "169.254.1.1",
        "100.64.0.1",
        "100.127.255.1",
        "fd7a:115c:a1e0::1",
    ]
    .into_iter()
    .enumerate()
    {
        let step = attempt(&f, ip, "ana", PASSWORD, &recovery[n], T);
        assert_eq!(names(&step), ["paired", "snapshot"], "{ip}");
    }
    // Through the https tunnel any visitor address will do.
    let mut via = Conn { tunnel: true, peer: Some("203.0.113.7".parse().unwrap()), ..phone() };
    let step = f.say(&mut via, "login", json!({"user": "ana", "password": PASSWORD, "code": "zzzzz-zzzzz"}), T);
    assert_eq!(code_of(&step), "login_failed", "not refused as insecure");
}

#[test]
fn login_is_refused_while_it_is_off() {
    let f = fixture(Vec::new());
    let step = attempt(&f, "10.0.0.1", "ana", PASSWORD, "000000", T);
    assert_eq!((code_of(&step), step.close), (&json!("login_off"), true));
    let (f, recovery) = login_fixture();
    f.web.bridge.lock().unwrap().login_off(T).unwrap();
    assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T)), "login_off");
}

#[test]
fn a_login_needs_a_device_key_and_pairing_by_link_still_works_while_login_is_on() {
    let (f, _) = login_fixture();
    let keyless = f.web.incoming(&mut Conn::default(), r#"{"name":"login","data":{"user":"ana"}}"#, T);
    assert!(keyless.close && keyless.out[0]["data"]["message"] == "no device key");
    assert!(f.say(&mut phone(), "login", Value::Null, T).close, "a login with no fields");
    let (conn, session) = f.paired();
    assert!(conn.device.is_some());
    assert_eq!(names(&f.say(&mut phone(), "auth", json!({"session": session}), T + 1)), ["hello", "snapshot"]);
}

/// The audit log as text (empty when nothing was written yet).
fn audit_of(f: &Fixture) -> String {
    std::fs::read_to_string(f.dir.join("audit.jsonl")).unwrap_or_default()
}

/// Whether `session` still authenticates on a fresh socket at `now`.
fn authenticates(f: &Fixture, session: &str, now: u64) -> bool {
    !f.say(&mut phone(), "auth", json!({"session": session}), now).close
}

#[test]
fn login_set_again_and_login_off_sign_out_login_browsers_but_keep_paired_ones() {
    let (f, recovery) = login_fixture();
    let login = attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T);
    let login_session = login.out[0]["data"]["session"].as_str().unwrap().to_string();
    let (_, paired_session) = f.paired();
    assert!(authenticates(&f, &login_session, T + 1) && authenticates(&f, &paired_session, T + 1));

    let again = f.web.bridge.lock().unwrap().login_set("ana", Some(PASSWORD), T + 2).unwrap();
    assert_eq!(again.revoked, 1);
    assert!(!authenticates(&f, &login_session, T + 3), "the login session is gone");
    assert!(authenticates(&f, &paired_session, T + 3), "the device paired by link stays");
    let old = attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[1], T + 4);
    assert_eq!(code_of(&old), "login_failed", "the old recovery codes went with the old login");

    let second = attempt(&f, "10.0.0.1", "ana", PASSWORD, &again.recovery[0], T + 5);
    let second = second.out[0]["data"]["session"].as_str().unwrap().to_string();
    assert_eq!(f.web.bridge.lock().unwrap().login_off(T + 6).unwrap(), 1);
    assert!(!authenticates(&f, &second, T + 7));
    assert!(authenticates(&f, &paired_session, T + 7));
}

#[test]
fn a_device_paired_by_link_with_a_label_starting_login_is_not_signed_out_by_login_off() {
    let (f, _) = login_fixture();
    let code = f.code(T);
    let step = f.say(&mut phone(), "pair", json!({"token": code, "label": "login:ana"}), T);
    assert_eq!(names(&step), ["paired", "snapshot"]);
    let session = step.out[0]["data"]["session"].as_str().unwrap().to_string();
    let revoked = f.web.bridge.lock().unwrap().login_off(T + 1).unwrap();
    assert_eq!(revoked, 0, "a pairing is never a login session, whatever label the page sends");
    assert!(authenticates(&f, &session, T + 2));
}

#[test]
fn login_locks_are_kept_apart_from_pairing_and_session_strikes() {
    let (f, recovery) = login_fixture();
    let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
    // Five wrong logins lock the address for logins only (another name, so ana's stays free).
    for n in 0..5 {
        attempt(&f, "10.0.0.1", "mallory", "wrong wrong wrong", "000000", T + n);
    }
    assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T + 5)), "login_locked");
    assert!(!f.web.pair_strikes.refused(ip("10.0.0.1"), T + 5) && !f.web.strikes.refused(ip("10.0.0.1"), T + 5));
    let code = f.code(T + 5);
    let paired = f.say(&mut from("10.0.0.1"), "pair", json!({"token": code, "label": "phone"}), T + 5);
    assert_eq!(names(&paired), ["paired", "snapshot"], "pairing from a login-locked address");
    let session = paired.out[0]["data"]["session"].as_str().unwrap().to_string();
    let back = f.say(&mut from("10.0.0.1"), "auth", json!({"session": session}), T + 6);
    assert_eq!(names(&back), ["hello", "snapshot"], "a session from a login-locked address");

    // Wrong pairing codes and wrong sessions block those, never the login.
    for n in 0..6 {
        f.say(&mut from("10.0.0.9"), "pair", json!({"token": "WRONG-CODE"}), T + 10 + n);
        f.say(&mut from("10.0.0.9"), "auth", json!({"session": "not a session"}), T + 10 + n);
    }
    assert!(f.web.pair_strikes.refused(ip("10.0.0.9"), T + 20) && f.web.strikes.refused(ip("10.0.0.9"), T + 20));
    assert_eq!(f.web.login_ips.left(&"10.0.0.9".parse().unwrap(), T + 20), None);
    assert_eq!(names(&attempt(&f, "10.0.0.9", "ana", PASSWORD, &recovery[1], T + 20)), ["paired", "snapshot"]);
}

#[test]
fn a_success_clears_only_its_own_address_and_name_and_never_another_lock() {
    let (f, recovery) = login_fixture();
    for n in 0..5 {
        attempt(&f, "10.0.0.1", "bob", "x", "0", T + n);
    }
    // The rest of the name's count, from other addresses.
    for n in 5..LOGIN_NAME_STRIKES {
        attempt(&f, &format!("10.0.5.{n}"), "bob", "x", "0", T + 4);
    }
    assert_eq!(names(&attempt(&f, "10.0.0.2", "ana", PASSWORD, &recovery[0], T + 5)), ["paired", "snapshot"]);
    let still = attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[1], T + 6);
    assert_eq!(code_of(&still), "login_locked", "ana's success elsewhere does not unlock 10.0.0.1");
    assert_eq!(still.out[0]["data"]["retry_ms"], LOGIN_LOCK_MS - 2, "nor shorten its lock");
    assert_eq!(code_of(&attempt(&f, "10.0.0.3", "bob", "x", "0", T + 6)), "login_locked", "nor bob's");
    assert_eq!(recovery_left(&f), 9, "the locked try spent nothing");
}

#[test]
fn a_user_name_locks_on_the_twentieth_wrong_login_within_an_hour_of_the_first() {
    let hour = LOGIN_NAME_WINDOW_MS;
    let locks = Lockouts::<&str, LOGIN_NAME_STRIKES, LOGIN_NAME_WINDOW_MS>::default();
    // The first, then all but one of the rest late in the hour.
    let nearly = |name: &'static str| {
        locks.add(name, T);
        for _ in 2..LOGIN_NAME_STRIKES {
            assert!(!locks.add(name, T + hour - 2));
        }
        assert_eq!(locks.left(&name, T + hour - 2), None, "nineteen do not lock");
    };
    nearly("in time");
    assert!(locks.add("in time", T + hour - 1));
    assert_eq!(locks.left(&"in time", T + hour - 1), Some(LOGIN_LOCK_MS));
    // Once the hour is over the count starts again, with an hour of its own.
    nearly("late");
    for _ in 1..LOGIN_NAME_STRIKES {
        assert!(!locks.add("late", T + hour));
    }
    assert!(locks.add("late", T + 2 * hour - 1));
    // After a lock it takes as many again, and the next lock is twice as long.
    let after = T + hour - 1 + LOGIN_LOCK_MS;
    for _ in 1..LOGIN_NAME_STRIKES {
        assert!(!locks.add("in time", after));
    }
    assert!(locks.add("in time", after));
    assert_eq!(locks.left(&"in time", after), Some(2 * LOGIN_LOCK_MS));
    // An address has no such hour: its fifth counts however late it comes.
    let ips = Lockouts::<u8>::default();
    for _ in 1..LOGIN_STRIKES {
        ips.add(1, T);
    }
    assert!(ips.add(1, T + 365 * DAY));
}

#[test]
fn one_address_that_keeps_trying_never_locks_the_name_for_others() {
    let (f, recovery) = login_fixture();
    let ip: IpAddr = "10.0.0.1".parse().unwrap();
    let mut now = T;
    // As fast as its own locks let it, for more wrong logins in all than lock a name.
    for _ in 0..5 {
        for _ in 0..LOGIN_STRIKES {
            assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", "x", "0", now)), "login_failed");
            assert_eq!(f.web.login_users.left(&"ana".to_string(), now), None);
        }
        assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", "x", "0", now)), "login_locked");
        now += f.web.login_ips.left(&ip, now).unwrap();
    }
    assert_eq!(names(&attempt(&f, "10.0.0.2", "ana", PASSWORD, &recovery[0], now)), ["paired", "snapshot"]);
}

#[test]
fn a_try_that_meets_a_lock_counts_for_neither_the_address_nor_the_name() {
    let (f, recovery) = login_fixture();
    let (_, paired) = f.paired();
    let login = attempt(&f, "10.0.0.8", "ana", PASSWORD, &recovery[0], T);
    let session = login.out[0]["data"]["session"].as_str().unwrap().to_string();
    let ana = "ana".to_string();
    let counted = || f.web.login_users.0.lock().unwrap().get("ana").map_or(0, |s| s.0);
    for _ in 0..LOGIN_STRIKES {
        attempt(&f, "10.0.0.1", "ana", "x", "0", T);
    }
    // The address is locked: the name's count stays where it is.
    for _ in 0..LOGIN_NAME_STRIKES {
        assert_eq!(code_of(&attempt(&f, "10.0.0.1", "ana", "x", "0", T + 1)), "login_locked");
    }
    assert_eq!(counted(), LOGIN_STRIKES);
    // The name is locked: an address that tries it is not counted.
    while !f.web.login_users.add(ana.clone(), T + 1) {}
    for _ in 0..=LOGIN_STRIKES {
        let step = attempt(&f, "10.0.0.2", "ana", PASSWORD, &recovery[1], T + 2);
        assert_eq!(code_of(&step), "login_locked");
        assert_eq!(step.out[0]["data"]["retry_ms"], LOGIN_LOCK_MS - 1, "nor does it make the lock longer");
    }
    assert!(!f.web.login_ips.0.lock().unwrap().contains_key(&"10.0.0.2".parse::<IpAddr>().unwrap()));
    assert_eq!(recovery_left(&f), 9, "nor is a code spent");
    // Who was signed in or paired before stays so, from the locked address too.
    for session in [&session, &paired] {
        assert!(authenticates(&f, session, T + 2));
        let back = f.say(&mut from("10.0.0.1"), "auth", json!({"session": session}), T + 2);
        assert_eq!(names(&back), ["hello", "snapshot"]);
    }
    // The lock ends on time.
    let end = T + 1 + LOGIN_LOCK_MS;
    assert_eq!(code_of(&attempt(&f, "10.0.0.2", "ana", PASSWORD, &recovery[1], end - 1)), "login_locked");
    assert_eq!(names(&attempt(&f, "10.0.0.2", "ana", PASSWORD, &recovery[1], end)), ["paired", "snapshot"]);
}

#[test]
fn a_success_starts_the_count_of_its_user_name_over() {
    let (f, recovery) = login_fixture();
    let ana = "ana".to_string();
    let nearly = |now: u64| (1..LOGIN_NAME_STRIKES).for_each(|_| assert!(!f.web.login_users.add(ana.clone(), now)));
    nearly(T);
    assert_eq!(names(&attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T + 1)), ["paired", "snapshot"]);
    nearly(T + 2);
    assert_eq!(code_of(&attempt(&f, "10.0.0.2", "ana", "x", "0", T + 3)), "login_failed", "the twentieth since");
    assert_eq!(f.web.login_users.left(&ana, T + 3), Some(LOGIN_LOCK_MS));
}

#[test]
fn a_login_behind_the_proxy_needs_two_headers_that_agree_on_a_private_address() {
    let (f, addr) = start_via();
    let recovery = f.web.bridge.lock().unwrap().login_set("ana", Some(PASSWORD), T).unwrap().recovery;
    // From the request's headers to the first answer to a login over that connection.
    let login = |forwarded: &str, real: &str, password: &str, code: &str| {
        let (head, stream) = ws_via(addr, &format!("{forwarded}\r\nX-Real-IP: {real}"));
        assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
        let mut client = Client { stream, chan: None };
        client.secure(&f, &PHONE);
        client.send("login", json!({"user": "ana", "password": password, "code": code}));
        client.recv().unwrap()
    };
    for (forwarded, real, password) in [
        ("10.0.0.7", "10.0.0.8", PASSWORD),
        ("10.0.0.7", "10.0.0.8", "x"),
        ("198.51.100.7", "127.0.0.1", PASSWORD),
        ("198.51.100.7", "198.51.100.7", PASSWORD), // they agree, on a public address
    ] {
        let refused = login(forwarded, real, password, &recovery[0]);
        assert_eq!(refused["data"]["code"], "login_insecure", "{forwarded} {real}: {refused}");
    }
    assert!(f.web.login_ips.0.lock().unwrap().is_empty(), "no address was counted");
    assert!(f.web.login_users.0.lock().unwrap().is_empty(), "nor the name");
    assert_eq!(recovery_left(&f), 10);
    for (n, (forwarded, real)) in
        [("10.0.0.7", "10.0.0.7"), ("10.0.0.7", "::ffff:10.0.0.7"), ("::ffff:10.0.0.7", "10.0.0.7")].iter().enumerate()
    {
        let paired = login(forwarded, real, PASSWORD, &recovery[n]);
        assert_eq!(paired["name"], "paired", "{forwarded} {real}: {paired}");
    }
}

#[test]
fn a_totp_code_and_a_recovery_code_each_sign_in_once_over_the_socket() {
    let f = fixture(Vec::new());
    let setup = f.web.bridge.lock().unwrap().login_set("ana", Some(PASSWORD), T).unwrap();
    // The seed from the otpauth link (RFC 4648 base32), and RFC 6238 codes from it.
    let secret = setup.otpauth.split("secret=").nth(1).unwrap().split('&').next().unwrap();
    let (mut seed, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in secret.bytes() {
        acc = (acc << 5) | u32::from(if c.is_ascii_uppercase() { c - b'A' } else { c - b'2' + 26 });
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            seed.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    let totp = |step: u64| {
        use hmac::{KeyInit, Mac};
        let mut mac = <hmac::Hmac<sha1::Sha1> as KeyInit>::new_from_slice(&seed).unwrap();
        mac.update(&step.to_be_bytes());
        let h = mac.finalize().into_bytes();
        let at = usize::from(h[19] & 15);
        format!("{:06}", u32::from_be_bytes([h[at] & 0x7f, h[at + 1], h[at + 2], h[at + 3]]) % 1_000_000)
    };
    let step = T / 30_000;
    assert_eq!(names(&attempt(&f, "10.0.0.1", "ana", PASSWORD, &totp(step), T)), ["paired", "snapshot"]);
    assert_eq!(code_of(&attempt(&f, "10.0.0.2", "ana", PASSWORD, &totp(step), T + 1)), "login_failed", "replayed");
    assert_eq!(code_of(&attempt(&f, "10.0.0.3", "ana", PASSWORD, &totp(step - 1), T + 2)), "login_failed", "older");
    assert_eq!(names(&attempt(&f, "10.0.0.4", "ana", PASSWORD, &totp(step + 1), T + 3)), ["paired", "snapshot"]);

    assert_eq!(names(&attempt(&f, "10.0.0.5", "ana", PASSWORD, &setup.recovery[0], T + 4)), ["paired", "snapshot"]);
    let reused = attempt(&f, "10.0.0.6", "ana", PASSWORD, &setup.recovery[0], T + 5);
    assert_eq!(code_of(&reused), "login_failed", "a recovery code works once");
    assert_eq!(recovery_left(&f), 9);
}

#[test]
fn login_fields_of_the_wrong_type_or_missing_are_a_plain_wrong_login() {
    let (f, recovery) = login_fixture();
    let shapes = [
        json!({}),
        json!("ana"),
        json!([PASSWORD, recovery[0]]),
        json!({"user": 7, "password": true, "code": 123_456}),
        json!({"user": "ana", "password": PASSWORD, "code": 0}),
        json!({"user": ["ana"], "password": PASSWORD, "code": recovery[0]}),
        json!({"user": "ana", "password": {"value": PASSWORD}, "code": recovery[0]}),
    ];
    for (n, data) in shapes.into_iter().enumerate() {
        let step = f.say(&mut from(&format!("10.0.4.{n}")), "login", data.clone(), T);
        assert_eq!((code_of(&step), step.close), (&json!("login_failed"), true), "{data}");
    }
    assert_eq!(recovery_left(&f), 10, "nothing was used up");
    assert!(f.web.bridge.lock().unwrap().identities().unwrap().is_empty());
}

#[test]
fn a_user_name_longer_than_64_characters_is_not_cut_down_to_the_real_one() {
    let f = fixture(Vec::new());
    let long = "a".repeat(64);
    let setup = f.web.bridge.lock().unwrap().login_set(&long, Some(PASSWORD), T).unwrap();
    let step = attempt(&f, "10.0.0.1", &format!("{long}b"), PASSWORD, &setup.recovery[0], T);
    assert_eq!(code_of(&step), "login_failed", "a 65-character name is not the 64-character user");
    assert_eq!(recovery_left(&f), 10);
    assert_eq!(names(&attempt(&f, "10.0.0.1", &long, PASSWORD, &setup.recovery[1], T + 1)), ["paired", "snapshot"]);
}

#[test]
fn every_login_path_logs_a_clean_short_name_and_never_a_password_or_code() {
    let (f, recovery) = login_fixture();
    let big = "p".repeat(1 << 20);
    let long_name = "ä".repeat(100);
    let sneaky = "ana\u{1b}[2J\r\n{\"result\":\"ok\"}";
    // Insecure, wrong (unicode and oversized, control characters), locked, then right; a minute apart so
    // the rate limit of failed lines keeps each.
    assert_eq!(code_of(&attempt(&f, "203.0.113.7", "ana", PASSWORD, &recovery[0], T)), "login_insecure");
    assert_eq!(code_of(&attempt(&f, "10.0.0.1", &long_name, &big, "123456", T)), "login_failed");
    assert_eq!(code_of(&attempt(&f, "10.0.0.2", sneaky, PASSWORD, &recovery[1], T)), "login_failed");
    for n in 0..5 {
        attempt(&f, "10.0.0.3", "mallory", PASSWORD, &recovery[2], T + 60_000 + n);
    }
    let locked = attempt(&f, "10.0.0.3", "ana", PASSWORD, &recovery[3], T + 120_000);
    assert_eq!(code_of(&locked), "login_locked");
    assert_eq!(names(&attempt(&f, "10.0.0.4", "ana", PASSWORD, &recovery[4], T + 180_000)), ["paired", "snapshot"]);

    let audit = audit_of(&f);
    for secret in
        [PASSWORD, "123456", "pppppppppppppppp"].iter().copied().chain(recovery[..5].iter().map(String::as_str))
    {
        assert!(!audit.contains(secret), "{secret} in the log");
    }
    let lines: Vec<Value> = audit.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let logins: Vec<&Value> = lines.iter().filter(|l| l["command"] == "login").collect();
    for line in &logins {
        let what = line["what"].as_str().unwrap();
        assert!(what.chars().count() <= 64 && !what.contains(char::is_control), "{line}");
    }
    let has = |what: &str, result: &str| logins.iter().any(|l| l["what"] == what && l["result"] == result);
    assert!(has("ana", "refused: not https or a private address"), "{audit}");
    assert!(has(&"ä".repeat(64), "refused: wrong login"), "{audit}");
    assert!(has("ana[2J{\"result\":\"ok\"}", "refused: wrong login"), "{audit}");
    assert!(has("ana", "refused: locked") && has("ana", "ok"), "{audit}");
}

#[test]
fn the_first_lock_of_an_address_is_in_the_log() {
    let (f, _) = login_fixture();
    for n in 0..5 {
        attempt(&f, "10.0.0.1", "ana", "wrong wrong wrong", "000000", T + n);
    }
    assert_eq!(f.web.login_ips.left(&"10.0.0.1".parse().unwrap(), T + 5), Some(LOGIN_LOCK_MS - 1));
    let audit = audit_of(&f);
    assert!(audit.contains(r#""result":"locked: address""#), "the lock event is kept, not rate-limited away: {audit}");
}

#[test]
fn a_page_label_loses_control_characters_and_stops_at_40_characters() {
    let (f, recovery) = login_fixture();
    let device = |n: usize, label: Value| {
        let data = json!({"user": "ana", "password": PASSWORD, "code": recovery[n], "label": label});
        f.say(&mut from("10.0.0.1"), "login", data, T).out[0]["data"]["device"].clone()
    };
    let e = "é".repeat(50);
    assert_eq!(device(0, json!(format!("\u{7}\t {e}\n"))), json!(format!("login:ana · {}", "é".repeat(40))));
    assert_eq!(device(1, json!(" \r\n\t ")), json!("login:ana"), "only blanks and controls");
    assert_eq!(device(2, json!(42)), json!("login:ana"), "not a string");
    assert_eq!(device(3, json!("lap\u{0}top\u{1b}")), json!("login:ana · laptop"));
    let forty = "x".repeat(40);
    assert_eq!(device(4, json!(forty.as_str())), json!(format!("login:ana · {forty}")), "exactly 40 is kept");
    assert_eq!(device(5, json!(format!("{forty}y"))), json!(format!("login:ana · {forty}")), "41 is cut");
    assert_eq!(device(6, json!(r"C:\Users\ana\laptop")), json!(r"login:ana · C:\Users\ana\laptop"));
    let labels: Vec<String> = f.web.bridge.lock().unwrap().identities().unwrap().into_iter().map(|i| i.label).collect();
    assert_eq!(labels.len(), 7);
    assert!(labels.iter().all(|l| l.starts_with("login:ana") && !l.contains(char::is_control)), "{labels:?}");
}

#[test]
fn mapped_and_ipv6_addresses_are_judged_at_the_edges_of_the_private_ranges() {
    let (f, recovery) = login_fixture();
    for ip in [
        "::ffff:203.0.113.7",
        "::ffff:8.8.8.8",
        "::ffff:100.128.0.1",
        "::a00:1",
        "fec0::1",
        "fbff:ffff::1",
        "fe00::1",
        "100.63.255.255",
        "0.0.0.0",
        "::",
        "255.255.255.255",
        "192.0.2.1",
    ] {
        assert_eq!(code_of(&attempt(&f, ip, "ana", PASSWORD, &recovery[0], T)), "login_insecure", "{ip}");
    }
    let unknown = f.say(&mut phone(), "login", json!({"user": "ana", "password": PASSWORD, "code": recovery[0]}), T);
    assert_eq!(code_of(&unknown), "login_insecure", "no peer address and no tunnel");
    assert_eq!(recovery_left(&f), 10);
    for (n, ip) in [
        "::ffff:192.168.1.2",
        "::ffff:100.64.0.1",
        "fe80::1",
        "febf:ffff::1",
        "fc00::1",
        "fdff:ffff::1",
        "10.255.255.255",
        "172.31.255.255",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(names(&attempt(&f, ip, "ana", PASSWORD, &recovery[n], T)), ["paired", "snapshot"], "{ip}");
    }
}

#[test]
fn a_locked_bridge_refuses_a_right_login_without_spending_its_code() {
    let (f, recovery) = login_fixture();
    f.web.bridge.lock().unwrap().set_locked(true).unwrap();
    let step = attempt(&f, "10.0.0.1", "ana", PASSWORD, &recovery[0], T);
    assert!(step.close);
    assert_eq!(step.out[0]["data"]["message"], "remote control is locked");
    assert!(f.web.bridge.lock().unwrap().identities().unwrap().is_empty());
    assert_eq!(recovery_left(&f), 10, "a refused login spends no recovery code");
}

type Writer = fn(&Bridge) -> Result<(), RpcError>;

/// Everything that changes the bridge state, in an order in which each one gets to its write.
const WRITERS: [(&str, Writer); 12] = [
    ("reset", |b| b.reset(T).map(drop)),
    ("pair", |b| b.pair("web", T).map(drop)),
    ("pair_verify", |b| b.pair_verify("telegram", "666", "", "AAAAAAAA", T).map(drop)),
    ("lock", |b| b.set_locked(true)),
    ("unlock", |b| b.set_locked(false)),
    ("add_session", |b| b.add_session("u1", "token", &[1; 65], false, T)),
    ("session_user", |b| b.session_user("token", &[1; 65], false, T).map(drop)),
    ("login_set", |b| b.login_set("ana", Some(PASSWORD), T).map(drop)),
    ("login_check", |b| b.login_check("ana", PASSWORD, "no code", T).map(drop)),
    ("add_login_session", |b| {
        b.add_login_session("login:ana".into(), "u2", "t2", (&[2; 65], false), T, b.epoch()?).map(drop)
    }),
    ("unpair", |b| b.unpair(None).map(drop)),
    ("login_off", |b| b.login_off(T).map(drop)),
];

/// A paired web device: only one of these can have a session.
fn paired(b: &Bridge, users: &[String]) {
    let mut st = b.load().unwrap();
    for user in users {
        st.last_id += 1;
        let (id, transport, label) = (st.last_id, "web".into(), "Phone".into());
        st.identities.push(crate::bridge::Identity { id, transport, user_id: user.clone(), label, paired_at_ms: T });
    }
    b.save(&st).unwrap();
}

#[test]
fn every_writer_takes_the_state_lock_once() {
    let b = crate::bridge::scratch();
    for (name, write) in WRITERS {
        if name == "add_session" {
            paired(&b, &["u1".into()]);
        }
        let began = std::time::Instant::now();
        let done = write(&b);
        assert_eq!(done.is_err(), name == "pair_verify", "{name}: {done:?}");
        // The login ones also hash a password, which is slow on purpose.
        let limit = if name.starts_with("login") { 5 } else { 1 };
        assert!(began.elapsed() < Duration::from_secs(limit), "{name}: {:?}", began.elapsed());
    }
    std::fs::remove_dir_all(&b.dir).unwrap();
}

#[test]
fn a_writer_that_cannot_get_the_lock_says_so_and_changes_nothing() {
    let b = crate::bridge::scratch();
    b.login_set("ana", Some(PASSWORD), T).unwrap();
    paired(&b, &["u1".into()]);
    b.add_session("u1", "token", &[1; 65], false, T).unwrap();
    let kept = || (std::fs::read(b.dir.join("state.json")).unwrap(), b.secret_get("web.login").unwrap());
    let before = kept();
    // A folder in the lock file's place: it can never be opened.
    std::fs::remove_file(b.dir.join("state.lock")).unwrap();
    std::fs::create_dir(b.dir.join("state.lock")).unwrap();
    for (name, write) in WRITERS {
        let err = write(&b).expect_err(name);
        assert!(!err.message.is_empty(), "{name}");
        assert!(kept() == before, "{name} changed something");
    }
    std::fs::remove_dir(b.dir.join("state.lock")).unwrap();
    b.login_off(T).unwrap();
    std::fs::remove_dir_all(&b.dir).unwrap();
}

#[test]
fn writers_at_the_same_moment_never_undo_each_other() {
    let b = crate::bridge::scratch();
    paired(
        &b,
        &(0..8)
            .flat_map(|n| (0..5).map(move |i| format!("u{n}-{i}")))
            .filter(|u| u.as_bytes()[1] % 2 == 1)
            .collect::<Vec<_>>(),
    );
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|s| {
        for n in 0..8 {
            let own = Bridge::at(b.dir.clone(), Default::default());
            let start = &start;
            s.spawn(move || {
                start.wait();
                for i in 0..5 {
                    let user = format!("u{n}-{i}");
                    match n % 2 {
                        0 => drop(
                            own.add_login_session("login:ana".into(), &user, "token", (&[1; 65], false), T, (0, 0))
                                .unwrap(),
                        ),
                        _ => own.add_session(&user, "token", &[1; 65], false, T).unwrap(),
                    }
                }
            });
        }
    });
    let st = b.load().unwrap();
    assert_eq!((st.last_id, st.identities.len(), st.sessions.len()), (40, 40, 40));
    std::fs::remove_dir_all(&b.dir).unwrap();
}

#[test]
fn wrong_tries_at_the_same_moment_never_pass_more_than_allowed() {
    let (f, _) = login_fixture();
    f.code(T);
    let login = json!({"user": "ana", "password": "wrong wrong wrong", "code": "000000"});
    for (name, data) in [("pair", json!({"token": "AAAAAAAA"})), ("auth", json!({"session": "nope"})), ("login", login)]
    {
        let start = std::sync::Barrier::new(9);
        let refused: Vec<bool> = std::thread::scope(|s| {
            let tries: Vec<_> = (0..9)
                .map(|_| {
                    s.spawn(|| {
                        let mut conn = from("10.0.0.1");
                        start.wait();
                        let step = f.say(&mut conn, name, data.clone(), T);
                        assert!(step.close && conn.device.is_none(), "{name}");
                        step.out[0]["data"]["message"].as_str().unwrap().contains("too many")
                    })
                })
                .collect();
            tries.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(refused.iter().filter(|r| !**r).count(), 5, "{name}: five were looked at");
    }
}

#[test]
fn a_right_session_clears_the_wrong_ones_of_its_address() {
    let f = fixture(Vec::new());
    let (_, session) = f.paired();
    for round in 0..3 {
        for _ in 0..4 {
            assert!(f.say(&mut from("10.0.0.1"), "auth", json!({"session": "nope"}), T + round).close);
        }
        let step = f.say(&mut from("10.0.0.1"), "auth", json!({"session": session}), T + round);
        assert_eq!(names(&step), ["hello", "snapshot"], "round {round}");
    }
}

#[test]
fn a_full_table_refuses_new_sources_but_not_a_paired_phone_until_entries_end() {
    let (f, recovery) = login_fixture();
    let (_, session) = f.paired();
    for n in 0..u32::try_from(MAX_SOURCES).unwrap() {
        f.web.pair_strikes.add(source(n), T, PAIR_BLOCK_MS);
        f.web.strikes.add(source(n), T, AUTH_BLOCK_MS);
        f.web.login_ips.add(source(n).unwrap(), T);
    }
    let auth = f.say(&mut from("192.168.9.9"), "auth", json!({"session": session}), T + 1);
    assert_eq!(names(&auth), ["hello", "snapshot"], "a paired phone from a new address");
    let login = attempt(&f, "192.168.9.9", "ana", PASSWORD, &recovery[0], T + 1);
    assert_eq!((code_of(&login), recovery_left(&f)), (&json!("login_locked"), 10), "refused, no code spent");

    let last = T + PAIR_BLOCK_MS - 1;
    let code = f.code(last);
    let step = f.say(&mut from("192.168.9.9"), "pair", json!({"token": code}), last);
    assert!(step.out[0]["data"]["message"].as_str().unwrap().contains("too many"), "{step:?}");
    assert_eq!(f.web.pair_strikes.0.lock().unwrap().len(), MAX_SOURCES);
    let step = f.say(&mut from("192.168.9.9"), "pair", json!({"token": code}), last + 1);
    assert_eq!(names(&step), ["paired", "snapshot"], "ended entries made room, and the code was not spent");
}

#[test]
fn a_full_lockout_table_takes_a_new_key_only_once_an_entry_has_ended() {
    fn check<const S: u32, const W: u64>(locks: Lockouts<usize, S, W>, kept_ms: u64) {
        for n in 0..MAX_SOURCES {
            assert_eq!(locks.take(n, T), Ok(false));
        }
        assert_eq!(locks.take(MAX_SOURCES, T + 1), Err(LOGIN_LOCK_MS));
        assert_eq!(locks.left(&MAX_SOURCES, T + 1), Some(LOGIN_LOCK_MS));
        assert_eq!(locks.take(0, T + 1), Ok(false), "a known key still gets its tries");
        assert!(locks.take(MAX_SOURCES, T + kept_ms - 1).is_err());
        assert_eq!(locks.0.lock().unwrap().len(), MAX_SOURCES, "never past the cap");
        assert_eq!(locks.take(MAX_SOURCES, T + kept_ms), Ok(false));
        assert_eq!(locks.0.lock().unwrap().len(), 2, "the newcomer and the one that tried later");
    }
    check(Lockouts::<usize>::default(), LOGIN_LOCK_MAX_MS);
    check(Lockouts::<usize, LOGIN_NAME_STRIKES, LOGIN_NAME_WINDOW_MS>::default(), LOGIN_NAME_WINDOW_MS);
}

#[test]
fn a_login_changed_or_off_since_the_password_was_checked_signs_nobody_in() {
    let (f, _) = login_fixture();
    let bridge = f.web.bridge.lock().unwrap();
    let add = |checked| bridge.add_login_session("login:ana".into(), "u1", "token", (&[1; 65], false), T + 5, checked);
    let first = bridge.epoch().unwrap();
    assert!(add(first).is_ok(), "unchanged");
    bridge.login_set("ana", Some(PASSWORD), T + 1).unwrap();
    let second = bridge.epoch().unwrap();
    assert!(add(first).unwrap_err().message.contains("login changed"));
    bridge.login_off(T + 2).unwrap();
    assert!(add(second).unwrap_err().message.contains("login changed"));
    let st = bridge.load().unwrap();
    assert!(st.identities.is_empty() && st.sessions.is_empty() && st.devices.is_empty());
}

/// The web users recorded with the quantum-safe key exchange, as `bridge ls` reads them.
fn quantum_safe_users(f: &Fixture) -> Vec<String> {
    f.web.bridge.lock().unwrap().identities_and_quantum_safe().unwrap().1.into_iter().collect()
}

#[test]
fn the_key_exchange_of_each_devices_last_connection_is_kept_over_the_socket() {
    let (f, addr) = start();
    let connect = |v2: bool| {
        let mut client = ws(addr, &format!("http://{addr}"));
        client.shake(&f, if v2 { start_v2(&PHONE) } else { e2e::client_start(&PHONE).unwrap() });
        client
    };
    let mut expected = Vec::new();
    for paired_v2 in [true, false] {
        let mut phone = connect(paired_v2);
        phone.send("pair", json!({"token": f.code(crate::runtime::now_ms()), "label": "phone"}));
        let session = phone.recv().unwrap()["data"]["session"].as_str().unwrap().to_string();
        let user = f.web.bridge.lock().unwrap().identities().unwrap().pop().unwrap().user_id;
        assert_eq!(quantum_safe_users(&f).contains(&user), paired_v2, "on pairing");

        for v2 in [!paired_v2, paired_v2, paired_v2] {
            let before = quantum_safe_users(&f);
            let mut phone = connect(v2);
            assert_eq!(quantum_safe_users(&f), before, "a hello alone records nothing");
            phone.send("auth", json!({"session": session}));
            assert_eq!(phone.recv().unwrap()["name"], "hello");
            assert_eq!(quantum_safe_users(&f).contains(&user), v2, "paired over version 2: {paired_v2}");
        }
        if paired_v2 {
            expected.push(user);
        }
    }
    assert_eq!(quantum_safe_users(&f), expected, "each device has its own");
}

#[test]
fn a_login_records_its_key_exchange_and_a_removed_device_leaves_none_behind() {
    let (f, recovery) = login_fixture();
    let over = |quantum_safe: bool| Conn { quantum_safe, ..from("192.168.1.7") };
    let login = |quantum_safe: bool, code: &str| {
        let mut conn = over(quantum_safe);
        let data = json!({"user": "ana", "password": PASSWORD, "code": code});
        let step = f.say(&mut conn, "login", data, T);
        (conn.device.unwrap().user_id, step.out[0]["data"]["session"].as_str().unwrap().to_string())
    };
    let pair = || {
        let mut conn = over(true);
        assert!(!f.say(&mut conn, "pair", json!({"token": f.code(T)}), T).close);
        conn.device.unwrap().user_id
    };
    let sorted = |users: &[&String]| {
        let mut users: Vec<String> = users.iter().map(|user| user.to_string()).collect();
        users.sort();
        users
    };
    let (new, session) = login(true, &recovery[0]);
    let (old, _) = login(false, &recovery[1]);
    let (kept, other) = (pair(), pair());
    assert_eq!(quantum_safe_users(&f), sorted(&[&new, &kept, &other]), "not {old}");

    for (quantum_safe, users) in [(false, sorted(&[&kept, &other])), (true, sorted(&[&new, &kept, &other]))] {
        assert!(!f.say(&mut over(quantum_safe), "auth", json!({"session": session}), T + 1).close);
        assert_eq!(quantum_safe_users(&f), users);
    }

    assert_eq!(f.web.bridge.lock().unwrap().login_off(T + 2).unwrap(), 2);
    assert_eq!(quantum_safe_users(&f), sorted(&[&kept, &other]), "signed out");
    let last = f.web.bridge.lock().unwrap().identities().unwrap().pop().unwrap();
    assert_eq!(last.user_id, other);
    f.web.bridge.lock().unwrap().unpair(Some(last.id)).unwrap();
    assert_eq!(quantum_safe_users(&f), [kept], "only the unpaired one went");
    f.web.bridge.lock().unwrap().unpair(None).unwrap();
    let state: Value = serde_json::from_slice(&std::fs::read(f.dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["quantum_safe"], json!([]), "{state}");
}

#[test]
fn only_a_good_auth_that_changes_the_key_exchange_writes_the_state() {
    let f = fixture(Vec::new());
    let (removed, removed_session) = f.paired();
    f.web.bridge.lock().unwrap().unpair(None).unwrap();
    let (mine, session) = f.paired();
    let user = mine.device.unwrap().user_id;
    let path = f.dir.join("state.json");
    let on_disk = || std::fs::read_to_string(&path).unwrap();
    // The bridge saves indented JSON: a file put on one line shows any later write.
    let flatten = || {
        let flat = serde_json::from_str::<Value>(&on_disk()).unwrap().to_string();
        std::fs::write(&path, &flat).unwrap();
        flat
    };
    let blocked: Option<IpAddr> = Some("192.168.1.7".parse().unwrap());
    for n in 0..5 {
        assert!(f.say(&mut from("192.168.1.7"), "auth", json!({"session": "0"}), T + n).close);
    }

    for recorded in [true, false] {
        let auth = |quantum_safe: bool, conn: Conn, session: &str, now: u64| {
            f.say(&mut Conn { quantum_safe, ..conn }, "auth", json!({"session": session}), now)
        };
        assert!(!auth(recorded, phone(), &session, T).close);
        let flat = flatten();
        let unknown = "0".repeat(64);
        for (what, conn, token, now) in [
            ("no token", phone(), "", T),
            ("an unknown token", phone(), unknown.as_str(), T),
            ("an unpaired device", phone(), removed_session.as_str(), T),
            ("another device key", with_device(&STRANGER), session.as_str(), T),
            ("a blocked address", Conn { peer: blocked, ..phone() }, session.as_str(), T + 10),
            ("an expired session", phone(), session.as_str(), T + SESSION_MS),
        ] {
            assert!(auth(!recorded, conn, token, now).close, "{what}");
            assert_eq!(on_disk(), flat, "{what} wrote the state");
        }
        assert!(!auth(recorded, phone(), &session, T + SESSION_MS - 1).close);
        assert_eq!(on_disk(), flat, "nothing changed, nothing written");

        assert!(!auth(!recorded, phone(), &session, T + 1).close);
        assert_ne!(on_disk(), flat, "a change is written");
        assert_eq!(quantum_safe_users(&f).contains(&user), !recorded);
        let flat = flatten();
        assert!(!auth(!recorded, phone(), &session, T + 2).close);
        assert_eq!(on_disk(), flat, "and only once");

        let in_the_way = f.dir.join("state.json.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        assert!(!auth(recorded, phone(), &session, T + 3).close, "a save that fails refuses no good session");
        assert_eq!(on_disk(), flat);
        std::fs::remove_dir(&in_the_way).unwrap();
    }
    assert!(!quantum_safe_users(&f).contains(&removed.device.unwrap().user_id));
}

#[test]
fn a_state_without_key_exchanges_reads_as_standard_and_one_with_them_keeps_them() {
    let f = fixture(Vec::new());
    let (conn, session) = f.paired();
    let user = conn.device.unwrap().user_id;
    let path = f.dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let fields = state.as_object_mut().unwrap();
    assert!(fields.remove("quantum_safe").is_some(), "the new field is saved");
    assert!(fields.remove("session_times").is_some());
    std::fs::write(&path, state.to_string()).unwrap();

    let (identities, quantum_safe) = f.web.bridge.lock().unwrap().identities_and_quantum_safe().unwrap();
    assert_eq!((identities.len(), quantum_safe.len()), (1, 0), "paired, and standard");
    // The first auth both dates the session and records its key exchange.
    let mut conn = Conn { quantum_safe: true, ..phone() };
    assert!(!f.say(&mut conn, "auth", json!({"session": session}), T + 5).close);
    for locked in [true, false] {
        f.web.bridge.lock().unwrap().set_locked(locked).unwrap();
    }
    let state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!((&state["quantum_safe"], &state["session_times"][&user]), (&json!([user]), &json!(T + 5)), "{state}");
}

#[test]
fn a_panel_approve_after_the_question_changed_presses_nothing_and_says_so() {
    let asked = Arc::new(Mutex::new("Deploy? token=abcdef0123456789".to_string()));
    let pressed = Arc::new(Mutex::new(Vec::new()));
    let (now, keys) = (asked.clone(), pressed.clone());
    let f = fixture_core(move |method, params| {
        let t = json!({"address": "t2", "state": "live", "argv": ["claude"], "cwd": r"C:\w", "reported": true,
            "status": {"state": "blocked", "kind": "permission", "msg": now.lock().unwrap().clone()}});
        Ok(match method {
            "terminal.get" => t,
            "terminal.list" => json!({"terminals": [t]}),
            _ => {
                keys.lock().unwrap().push(params["keys"].clone());
                json!({})
            }
        })
    });
    let (mut conn, _) = f.paired();
    let rows = f.say(&mut conn, "command", json!({"cmd": "sessions"}), T);
    let shown = rows.out[0]["data"]["sessions"][0]["msg"].as_str().unwrap().to_string();
    assert!(!shown.contains("abcdef0123456789"), "{shown}");
    let yes = json!({"cmd": "approve", "terminal": "t2", "prompt_sha256": sha::hex(&sha::sha256(shown.as_bytes()))});
    *asked.lock().unwrap() = "Delete the database?".into();
    let step = f.say(&mut conn, "command", yes.clone(), T);
    let reply = &step.out[0]["data"];
    assert_eq!(reply["kind"], "failed");
    assert!(reply["message"].as_str().unwrap().contains("nothing was pressed"), "{reply}");
    assert!(pressed.lock().unwrap().is_empty());
    *asked.lock().unwrap() = "Deploy? token=abcdef0123456789".into();
    assert_eq!(f.say(&mut conn, "command", yes, T).out[0]["data"]["kind"], "done", "the question it was shown");
    assert_eq!(*pressed.lock().unwrap(), [json!(["enter"])]);
}

#[test]
fn a_write_the_client_does_not_take_in_time_fails_and_a_slow_one_does_not() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    runtime.block_on(async {
        let (mut ours, _theirs) = tokio::io::duplex(16);
        assert!(write(&mut ours, &[0; 16]).await, "it fits without a reader");
        let began = tokio::time::Instant::now();
        assert!(!write(&mut ours, &[0; 1]).await, "nobody reads");
        assert!(began.elapsed() >= WRITE && began.elapsed() < WRITE + Duration::from_secs(1), "{:?}", began.elapsed());

        let (mut ours, mut theirs) = tokio::io::duplex(16);
        let slow = tokio::spawn(async move {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_secs(9)).await;
                theirs.read_exact(&mut [0; 16]).await.unwrap();
            }
        });
        assert!(write(&mut ours, &[0; 48]).await, "all of it taken in time");
        slow.await.unwrap();
        assert!(!write(&mut ours, &[0; 1]).await, "the client is gone");
    });
}

#[test]
fn a_client_that_keeps_pinging_but_never_signs_in_is_closed_in_time() {
    let (f, listener) = unserved();
    let head = upgrade_head(listener.local_addr().unwrap());
    // One ping is six bytes, so one every six seconds.
    let pings = http::client_frame(9, b"").repeat(5);
    let (heard, _) = on_a_paused_clock(&f, listener, &head, &pings);
    let frames = server_frames(&heard);
    assert_eq!(frames.last(), Some(&(8, 1001u16.to_be_bytes().to_vec())), "{frames:?}");
    let pongs = frames.iter().filter(|(op, _)| *op == 10).count();
    assert!((1..=5).contains(&pongs), "answered until then, not past 30 s: {frames:?}");
}

#[test]
fn a_panel_record_counts_only_while_a_panel_holds_it() {
    let h = link_home();
    let (_other_program, origin) = listening();
    record_panel(&h.bridge(), &format!("http://{origin}"), &origin, "lan");
    no_panel(&pair_running(&h.paths, T).unwrap_err());
    let elsewhere = hold_panel(&h.bridge(), "127.0.0.1:1").unwrap();
    no_panel(&pair_running(&h.paths, T).unwrap_err());
    drop(elsewhere);
    let panel = hold_panel(&h.bridge(), &origin).unwrap();
    for _ in 0..2 {
        assert!(pair_running(&h.paths, T).is_ok(), "a running one is found, each time");
    }
    drop(panel);
    no_panel(&pair_running(&h.paths, T).unwrap_err());
}

#[test]
fn a_panel_that_starts_while_a_link_is_made_still_holds_its_record() {
    let h = link_home();
    let looking = panel_lock(&h.bridge(), "127.0.0.1:1").unwrap();
    assert!(crate::platform::try_lock(&looking));
    let bridge = h.bridge();
    let panel = std::thread::spawn(move || hold_panel(&bridge, "127.0.0.1:1").is_some());
    std::thread::sleep(Duration::from_millis(150));
    drop(looking);
    assert!(panel.join().unwrap());
}

#[test]
fn only_a_well_formed_no_link_of_a_local_panel_holds_its_link_back() {
    let root = std::env::temp_dir().join(format!("h0x-core-Ünï cfg-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("s"),
        holder_socket: root.join("h"),
        state: root.join("state"),
        config: root.join("config.toml"),
    };
    let bridge = Bridge::open(&paths).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = listener.local_addr().unwrap().to_string();
    let _live = hold_panel(&bridge, &origin).unwrap();
    let base = format!("http://{origin}");
    let linked = |mode: &str, no_link: Option<&Value>| {
        let mut saved = json!({"base": base, "origin": origin, "mode": mode, "pid": 1, "started_ms": 1, "format": 1});
        if let Some(no_link) = no_link {
            saved["no_link"] = no_link.clone();
        }
        bridge.write_private(super::PANEL, saved.to_string().as_bytes()).unwrap();
        pair_running(&paths, T).map(|(out, _)| out["link"].as_str().unwrap().starts_with(&format!("{base}/#pair=")))
    };
    let held = [json!(["starting", "The tunnel is still starting."]), json!(["tunnel", "It failed. Trying again."])];
    for no_link in &held {
        let refused = linked("local", Some(no_link)).unwrap_err();
        assert_eq!(json!([refused.kind, refused.message]), *no_link);
        for mode in ["lan", "tailscale", "vps", "tunnel"] {
            assert_eq!(linked(mode, Some(no_link)), Ok(true), "{mode} works without the tunnel");
        }
    }
    // Anything odd counts as none.
    assert_eq!(linked("local", None), Ok(true));
    for odd in [json!(null), json!("starting"), json!([]), json!(["starting"]), json!([1, 2]), json!({"0": "a"})] {
        assert_eq!(linked("local", Some(&odd)), Ok(true), "{odd}");
    }
    bridge.set_locked(true).unwrap();
    let refused = linked("local", Some(&held[0])).unwrap_err();
    assert_eq!(refused.message, "remote control is locked", "the lock is what to undo first");
    let _ = bridge.secret_del("web.key");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_panel_from_before_the_update_gives_no_link_and_leaves_the_live_codes_alone() {
    let h = link_home();
    let b = h.bridge();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = listener.local_addr().unwrap().to_string();
    let _panel = hold_panel(&b, &origin);
    let (web, _) = b.pair("web", T).unwrap();
    let (chat, _) = b.pair("telegram", T).unwrap();
    let state = std::fs::read(b.dir.join("state.json")).unwrap();
    for mode in ["local", "lan", "tailscale", "tunnel", "vps"] {
        h.write_record(
            &json!({"base": format!("http://{origin}"), "origin": origin, "mode": mode, "pid": 1, "started_ms": 1})
                .to_string(),
        );
        let refused = pair_running(&h.paths, T).unwrap_err();
        assert_eq!(
            (refused.kind.as_str(), refused.message.as_str()),
            ("old_panel", "The phone panel is still the old version. Stop it and start it again."),
            "{mode}"
        );
    }
    assert_eq!(std::fs::read(b.dir.join("state.json")).unwrap(), state, "no code made, none dropped");
    assert!(b.pair_verify("web", "phone", "", &web, T).is_ok());
    assert!(b.pair_verify("telegram", "42", "", &chat, T).is_ok());

    // Started again, it links.
    record_panel(&b, &format!("http://{origin}"), &origin, "local");
    assert!(pair_running(&h.paths, T).is_ok());
}

#[test]
fn a_taken_port_is_waited_for_then_named_and_never_swapped_for_another() {
    let held = || {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    };
    let timed = |bridge: &Bridge, ip: Ipv4Addr, port: u16| {
        let began = std::time::Instant::now();
        (listen(bridge, ip, port).map(|(port, _)| port), began.elapsed())
    };
    // Side by side: each refusal takes the whole 5 s.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let bridge = crate::bridge::scratch();
            let (listener, port) = held();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                drop(listener);
            });
            let (got, took) = timed(&bridge, Ipv4Addr::LOCALHOST, port);
            assert_eq!(got, Ok(port), "taken over once it is free");
            assert!(took >= Duration::from_millis(300) && took < PORT_WAIT, "{took:?}");
        });
        // Ours and running; ours but gone, so another program has the port now; never ours.
        for (recorded, running) in [(true, true), (true, false), (false, false)] {
            scope.spawn(move || {
                let bridge = crate::bridge::scratch();
                let (_listener, port) = held();
                let origin = format!("127.0.0.1:{port}");
                let _live = running.then(|| hold_panel(&bridge, &origin).unwrap());
                if recorded {
                    // Its base is a tunnel's now; the port is in the origin.
                    record_panel(&bridge, "https://a-b.trycloudflare.com", &origin, "tunnel");
                }
                let (got, took) = timed(&bridge, Ipv4Addr::LOCALHOST, port);
                let refused = got.unwrap_err();
                let message = if running {
                    format!("A phone panel is already running on port {port}.")
                } else {
                    format!("Port {port} is used by another program. Close it, or choose another with --port.")
                };
                assert_eq!((refused.kind.as_str(), refused.message), ("port", message));
                assert!(took >= Duration::from_millis(4500), "tried for about 5 s: {took:?}");
                let _ = std::fs::remove_dir_all(&bridge.dir);
            });
        }
        scope.spawn(|| {
            let bridge = crate::bridge::scratch();
            // Not an address of this machine (TEST-NET-1).
            let (got, took) = timed(&bridge, Ipv4Addr::new(192, 0, 2, 1), 8377);
            let refused = got.unwrap_err();
            assert_eq!(refused.kind, "bridge");
            assert!(refused.message.starts_with("192.0.2.1:8377: "), "{}", refused.message);
            assert!(took < Duration::from_secs(3), "at once: {took:?}");
        });
    });
}

#[test]
fn computers_that_did_not_answer_are_in_the_machines_field_and_the_snapshot_lines() {
    let answer = |machines: Value| {
        let f = fixture_core(move |_, _| {
            let t = json!({"address": "t1", "argv": ["claude"], "cwd": r"C:\w", "state": "live", "status": null});
            let mut list = json!({"terminals": [t]});
            if !machines.is_null() {
                list["machines"] = machines.clone();
            }
            Ok(list)
        });
        let (mut conn, _) = f.paired();
        let sessions = f.say(&mut conn, "command", json!({"cmd": "sessions", "id": 1}), T).out[0]["data"].clone();
        let snapshot = f.say(&mut conn, "snapshot", Value::Null, T).out[0]["data"]["lines"].clone();
        (sessions, snapshot)
    };
    let (mut before, lines) = answer(Value::Null);
    assert_eq!(lines.as_array().unwrap().len(), 1, "{lines}");
    assert!(before.get("machines").is_none(), "{before}");
    let up = json!({"name": "ok", "state": "connected"});
    assert_eq!(answer(json!([up])), (before.clone(), lines.clone()), "all answered: as without computers");
    assert_eq!(answer(json!([])), (before.clone(), lines.clone()));

    let silent = json!({"name": "mac", "state": "connected", "why": "not answering"});
    let (sessions, snapshot) = answer(json!([silent, up, {"name": "box", "state": "unreachable", "why": "x"}]));
    before["machines"] = json!(["mac is not answering", "box is offline"]);
    assert_eq!(sessions, before, "beside the rows, not among them");
    assert_eq!(snapshot, json!([lines[0], "mac is not answering", "box is offline"]));
}

#[test]
fn a_running_panel_whose_address_is_gone_is_not_called_no_panel() {
    let h = link_home();
    for (host, mode) in [("192.168.1.5", "lan"), ("box.tail1.ts.net", "tailscale"), ("127.0.0.1", "local")] {
        let origin = closed_origin();
        let panel = hold_panel(&h.bridge(), &origin).unwrap();
        record_panel(&h.bridge(), &format!("http://{host}:1"), &origin, mode);
        let refused = pair_running(&h.paths, T).unwrap_err();
        assert_ne!(refused.kind, "bridge", "{mode}: a kind of its own: {refused:?}");
        assert!(!refused.message.contains("No phone panel is running"), "{mode}: {refused:?}");
        let message = refused.message.to_lowercase();
        assert!(message.contains("again") || message.contains("restart"), "{mode}: what to do: {refused:?}");
        assert!(!h.bridge().dir.join("state.json").exists(), "{mode}: no code was made");
        // Once that panel has ended, it is simply none.
        drop(panel);
        no_panel(&pair_running(&h.paths, T).unwrap_err());
    }
}

#[test]
fn the_core_sees_the_lock_a_serving_panel_holds() {
    let root = std::env::temp_dir().join(format!("h0x-core-panel-awake-{}", crate::platform::random_hex()));
    let bridge = Bridge::at(root.join("bridge"), Default::default());
    let config = root.join("config.toml");
    let live = hold_panel(&bridge, "127.0.0.1:8377").unwrap();
    assert!(crate::bridge::remote_running(&config));
    drop(live);
    assert!(!crate::bridge::remote_running(&config));
    std::fs::remove_dir_all(root).unwrap();
}
