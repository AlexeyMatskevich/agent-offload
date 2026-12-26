//! Client for the local model server (OpenAI-compatible /v1/chat/completions) on std::net.
//! Any local server with this API works (for example, llama.cpp llama-server).
//! If the direct connection is refused and HTTP_PROXY is set to a local address
//! (the Claude Code sandbox proxy), the request is retried through the proxy: the sandbox
//! lets traffic to the OFFLOAD_URL address through only that way, and only if the command is allowed.
//! A proxy on a non-local address is not used: otherwise, with the model server
//! down, file text would leave the machine.

use crate::names::{names, setting};
use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

thread_local! {
    /// Cancel flag of the current MCP call (notifications/cancelled or closed stdin).
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}
/// Bind the cancel flag to the current thread (and pass it on to child threads).
pub fn set_cancel(c: Option<Arc<AtomicBool>>) {
    CANCEL.with(|x| *x.borrow_mut() = c);
}
pub fn current_cancel() -> Option<Arc<AtomicBool>> {
    CANCEL.with(|x| x.borrow().clone())
}
pub fn cancelled() -> bool {
    CANCEL.with(|x| x.borrow().as_ref().is_some_and(|f| f.load(Ordering::Relaxed)))
}

/// Model server address, OFFLOAD_URL. Default http://127.0.0.1:8090;
/// llama.cpp llama-server defaults to 8080.
pub fn base_url() -> String {
    setting("OFFLOAD_URL").filter(|v| !v.is_empty()).unwrap_or_else(|| "http://127.0.0.1:8090".into())
}

/// host:port from OFFLOAD_URL, for hints about the sandbox's allowed_domains.
pub fn host_port() -> String {
    let base = base_url();
    match parse_url(&base) {
        Some(u) => format!("{}:{}", u.host, u.port),
        None => base,
    }
}

/// OFFLOAD_MODEL. If unset, the request has no model field: a single-model server
/// (for example, llama.cpp llama-server) answers with its own.
fn model_env() -> Option<String> {
    setting("OFFLOAD_MODEL").filter(|v| !v.is_empty())
}

/// Model name from the server's last response.
static SERVED_MODEL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Model name for the stats line: OFFLOAD_MODEL, otherwise what the server reported.
pub fn model() -> String {
    model_env()
        .or_else(|| SERVED_MODEL.lock().ok().and_then(|m| m.clone()))
        .unwrap_or_else(|| "server default".into())
}

/// OFFLOAD_START_HINT: how the user starts the model server (for example,
/// "systemctl --user start llama-server"). For agents, only as a hint to pass to the user.
fn start_hint() -> String {
    match setting("OFFLOAD_START_HINT") {
        Some(h) if !h.trim().is_empty() => format!(" ({})", h.trim()),
        _ => String::new(),
    }
}
fn timeout() -> Duration {
    timeout_from(setting("OFFLOAD_TIMEOUT_MS"))
}

/// 0 or a non-number means the default: a socket does not accept a zero timeout
/// (InvalidInput), and the error would look like "server unavailable".
fn timeout_from(v: Option<String>) -> Duration {
    let ms = v.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&ms| ms > 0).unwrap_or(300_000);
    Duration::from_millis(ms)
}

/// How often reading the response checks the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub enum Error {
    /// Nothing answers at the address: worth saying how to start it.
    Down(String),
    /// The server answers but has no model for the request: short of memory, paused or crashed.
    NotReady(String),
    /// The caller's sandbox forbids the connection, which says nothing about the server.
    Blocked(String),
    Other(String),
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Down(why) => write!(
                f,
                "Local model server is not reachable at {} ({why}). Ask the user to start it{} - agents: do not start it yourself.",
                base_url(),
                start_hint()
            ),
            Error::NotReady(why) => write!(
                f,
                "The local model server is running, but the model is not available: {why}. Continue without it and tell the user. Do not start, wake or restart the server yourself."
            ),
            Error::Blocked(why) => write!(
                f,
                "The sandbox blocks the connection to the local model server at {} ({why}). Use the MCP tool {} or {}: it runs outside the sandbox.",
                base_url(),
                names().ask_tool,
                names().trace_tool
            ),
            Error::Other(s) => f.write_str(s),
        }
    }
}

struct Url {
    host: String,
    port: u16,
    path: String,
    user: Option<(String, String)>,
}

fn parse_url(s: &str) -> Option<Url> {
    let rest = s.strip_prefix("http://")?;
    let (auth, rest) = match rest.rfind('@') {
        Some(i) if rest[..i].find('/').is_none() => (Some(&rest[..i]), &rest[i + 1..]),
        _ => (None, rest),
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rfind(':') {
        Some(i) => (&hostport[..i], hostport[i + 1..].parse().ok()?),
        None => (hostport, 80),
    };
    let user = auth.map(|a| {
        let (u, p) = a.split_once(':').unwrap_or((a, ""));
        (pct_decode(u), pct_decode(p))
    });
    Some(Url { host: host.to_string(), port, path: path.to_string(), user })
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && let Some(hex) = s.get(i + 1..i + 3) && let Ok(v) = u8::from_str_radix(hex, 16) {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                out.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

struct Resp {
    status: u16,
    body: String,
}

fn exchange(connect: (&str, u16), request: &[u8]) -> std::io::Result<Resp> {
    let addr = format!("{}:{}", connect.0, connect.1);
    let s = TcpStream::connect(&addr)?;
    let deadline = std::time::Instant::now() + timeout();
    // Read with short waits: a cancelled MCP call drops the request at once
    // (the connection is closed) instead of holding a slot until generation ends.
    s.set_read_timeout(Some(CANCEL_POLL))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    exchange_stream(s, request, deadline)
}

fn exchange_stream(mut s: impl Read + Write, request: &[u8], deadline: std::time::Instant) -> std::io::Result<Resp> {
    s.write_all(request)?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 << 10];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if cancelled() {
                    return Err(std::io::Error::new(ErrorKind::Interrupted, "call cancelled"));
                }
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(ErrorKind::TimedOut, "read timed out"));
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "response without headers"))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = raw[split + 4..].to_vec();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "no status code in response"))?;
    let lower = head.to_ascii_lowercase();
    if lower.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    } else if let Some(len) = lower
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        body.truncate(len);
    }
    Ok(Resp { status, body: String::from_utf8_lossy(&body).into_owned() })
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(nl) = b.windows(2).position(|w| w == b"\r\n") {
        let size_str = String::from_utf8_lossy(&b[..nl]);
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        if size == 0 || b.len() < nl + 2 + size {
            break;
        }
        out.extend_from_slice(&b[nl + 2..nl + 2 + size]);
        b = &b[(nl + 2 + size + 2).min(b.len())..];
    }
    out
}

fn build(method: &str, target: &str, host: &str, extra: &[(String, String)], body: Option<&str>) -> Vec<u8> {
    let mut r = format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: application/json\r\n");
    for (k, v) in extra {
        r.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        r.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()));
    }
    r.push_str("\r\n");
    let mut bytes = r.into_bytes();
    if let Some(b) = body {
        bytes.extend_from_slice(b.as_bytes());
    }
    bytes
}

/// HTTP_PROXY for retrying the request, only if the proxy is on this machine
/// (localhost, 127.0.0.0/8, ::1): this is how the Claude Code sandbox proxy works.
/// Err(host): a proxy is set but not local; we do not go through it.
fn local_proxy(raw: Option<String>) -> Result<Option<Url>, String> {
    let Some(p) = raw.filter(|p| !p.trim().is_empty()).and_then(|p| parse_url(p.trim())) else {
        return Ok(None);
    };
    let host = p.host.trim_start_matches('[').trim_end_matches(']');
    let local = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if local { Ok(Some(p)) } else { Err(p.host) }
}

/// A model server explains a 503 in JSON. Anything else comes from a proxy in between.
fn unavailable(status: u16, body: &str) -> Error {
    let reason = serde_json::from_str::<Value>(body).ok().and_then(|v| v["error"]["message"].as_str().map(str::to_owned));
    match reason {
        Some(m) => Error::NotReady(crate::util::clip(m.trim_end_matches('.'), 300)),
        None => Error::Down(format!("HTTP {status}: {}", crate::util::clip(body, 200))),
    }
}

fn request(method: &str, path: &str, body: Option<&str>, headers: &[(String, String)]) -> Result<Value, Error> {
    let base = base_url();
    let u = parse_url(&base).ok_or_else(|| Error::Other(format!("OFFLOAD_URL is not http://: {base}")))?;
    let hostport = format!("{}:{}", u.host, u.port);
    let target = format!("{}{}", u.path.trim_end_matches('/'), path);
    let direct = build(method, &target, &hostport, headers, body);
    let cancelled_err = || Error::Other("call cancelled".into());
    let resp = match exchange((&u.host, u.port), &direct) {
        Ok(r) => r,
        Err(e) if e.kind() == ErrorKind::Interrupted => return Err(cancelled_err()),
        Err(e) => {
            // The macOS sandbox denies a direct connection, the Linux one has nothing listening inside it.
            let denied = e.kind() == ErrorKind::PermissionDenied;
            let refused = denied || matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable);
            let proxy = local_proxy(std::env::var("HTTP_PROXY").or_else(|_| std::env::var("http_proxy")).ok());
            match (refused, proxy) {
                (true, Ok(Some(p))) => {
                    let mut h = headers.to_vec();
                    if let Some((user, pass)) = &p.user {
                        h.push(("Proxy-Authorization".into(), format!("Basic {}", base64(format!("{user}:{pass}").as_bytes()))));
                    }
                    let absolute = format!("http://{hostport}{target}");
                    let req = build(method, &absolute, &hostport, &h, body);
                    let r = match exchange((&p.host, p.port), &req) {
                        Ok(r) => r,
                        Err(e2) if e2.kind() == ErrorKind::Interrupted => return Err(cancelled_err()),
                        Err(e2) => {
                            let why = format!("{e}; via proxy: {e2}");
                            return Err(if denied { Error::Blocked(why) } else { Error::Down(why) });
                        }
                    };
                    if r.status == 403 || r.status == 407 {
                        return Err(Error::Blocked(format!(
                            "the sandbox proxy answered HTTP {}; Claude Code can allow {hostport} for sandboxed commands",
                            r.status
                        )));
                    }
                    r
                }
                (true, Err(host)) if !denied => {
                    return Err(Error::Down(format!("{e}; HTTP_PROXY ({host}) is not on this machine, so it is not used for the model server")));
                }
                _ if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                    // The server responds, but generation did not finish within OFFLOAD_TIMEOUT_MS.
                    return Err(Error::Other(format!(
                        "the local model server did not answer within {} s (OFFLOAD_TIMEOUT_MS); narrow the question or the files",
                        timeout().as_secs()
                    )));
                }
                _ if denied => return Err(Error::Blocked(e.to_string())),
                _ => return Err(Error::Down(e.to_string())),
            }
        }
    };
    if resp.status == 502 || resp.status == 503 {
        return Err(unavailable(resp.status, &resp.body));
    }
    if !(200..300).contains(&resp.status) {
        return Err(Error::Other(format!("model server HTTP {}: {}", resp.status, crate::util::clip(&resp.body, 500))));
    }
    serde_json::from_str(&resp.body).map_err(|_| Error::Other(format!("model server returned non-JSON: {}", crate::util::clip(&resp.body, 200))))
}

pub fn health() -> Result<Value, Error> {
    request("GET", "/health", None, &[])
}

/// Optional Basalt/llama.cpp endpoint. Only masked tool output is sent.
pub fn token_count(text: &str) -> Option<usize> {
    let body = json!({"content":text, "add_special":false, "parse_special":false});
    let result = request("POST", "/tokenize", Some(&body.to_string()), &[]).ok()?;
    let tokens = result["tokens"].as_array()?;
    (!tokens.is_empty() || text.is_empty()).then_some(tokens.len())
}

pub struct Reply {
    pub message: Value,
    pub truncated: bool,
    pub prompt_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub completion_tokens: u64,
}

#[derive(Clone, Copy)]
pub enum Task { Digest, Locate }

impl Task {
    fn resolve(self, get: impl Fn(&str) -> Option<String>) -> String {
        let (specific, default) = match self {
            Self::Digest => ("OFFLOAD_ASK_EFFORT", "low"),
            Self::Locate => ("OFFLOAD_TRACE_EFFORT", "low"),
        };
        [specific, "OFFLOAD_EFFORT"].iter().filter_map(|name| get(name))
            .find(|v| !v.trim().is_empty()).unwrap_or_else(|| default.into())
    }

    pub fn effort(self) -> String {
        self.resolve(setting)
    }
}

/// Use the same setting on every request, including a tool-free final locate turn.
pub fn chat(messages: &Value, tools: Option<&Value>, max_tokens: u32, session: &str, effort: &str) -> Result<Reply, Error> {
    if cancelled() {
        return Err(Error::Other("call cancelled".into()));
    }
    let mut body = json!({
        "messages": messages,
        "max_tokens": max_tokens,
        "reasoning_effort": effort,
        "temperature": 0.2,
        "stream": false,
    });
    if let Some(m) = model_env() {
        body["model"] = json!(m);
    }
    if let Some(t) = tools {
        body["tools"] = t.clone();
        body["tool_choice"] = json!("auto");
    }
    let res = request(
        "POST",
        "/v1/chat/completions",
        Some(&body.to_string()),
        &[("x-session-id".into(), session.to_string())],
    )?;
    if let Some(m) = res["model"].as_str().filter(|m| !m.is_empty())
        && let Ok(mut g) = SERVED_MODEL.lock()
    {
        *g = Some(m.to_string());
    }
    let message = res["choices"][0]["message"].clone();
    if message.is_null() {
        return Err(Error::Other("model server: empty response".into()));
    }
    Ok(Reply {
        message,
        truncated: res["choices"][0]["finish_reason"] == "length",
        prompt_tokens: res["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        cached_tokens: res["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64(),
        completion_tokens: res["usage"]["completion_tokens"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn task_effort_precedes_global_and_ignores_blank_values() {
        let get = |key: &str| match key {
            "OFFLOAD_EFFORT" => Some("none".into()),
            "OFFLOAD_TRACE_EFFORT" => Some("high".into()),
            "OFFLOAD_ASK_EFFORT" => Some(" ".into()),
            _ => None,
        };
        assert_eq!(Task::Digest.resolve(get), "none");
        assert_eq!(Task::Locate.resolve(get), "high");
        assert_eq!(Task::Digest.resolve(|_| None), "low");
        assert_eq!(Task::Locate.resolve(|_| None), "low");
    }

    #[test]
    fn url_and_b64() {
        let u = parse_url("http://us%40r:p%3Ass@127.0.0.1:3128").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("127.0.0.1", 3128));
        assert_eq!(u.user, Some(("us@r".into(), "p:ss".into())));
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), b"abcde");
    }

    /// Retry only through a proxy on this machine: otherwise, with the
    /// model server down, file text and the proxy password would leave the machine.
    #[test]
    fn refusal_from_the_model_server_is_not_reported_as_an_unreachable_server() {
        let e = unavailable(503, r#"{"error":{"type":"server_error","message":"RAM is short (now 25 GiB)."}}"#);
        assert!(matches!(&e, Error::NotReady(m) if m == "RAM is short (now 25 GiB)"), "{e:?}");
        assert!(!e.to_string().contains("Ask the user to start it"), "{e}");
        assert!(matches!(unavailable(502, "<html>Bad Gateway</html>"), Error::Down(_)));
        assert!(matches!(unavailable(503, ""), Error::Down(_)));
    }

    #[test]
    fn proxy_fallback_only_to_loopback() {
        for p in ["http://127.0.0.1:3128", "http://u:p@localhost:8888", "http://127.1.2.3:1", "http://[::1]:3128/"] {
            assert!(local_proxy(Some(p.into())).is_ok_and(|u| u.is_some()), "{p}");
        }
        for p in ["http://proxy.corp.example:3128", "http://bob:s3cret@10.0.0.5:3128", "http://192.168.1.1:8080", "http://[2001:db8::1]:3128"] {
            assert!(local_proxy(Some(p.into())).is_err(), "{p}");
        }
        assert!(local_proxy(None).is_ok_and(|u| u.is_none()));
        assert!(local_proxy(Some(String::new())).is_ok_and(|u| u.is_none()));
    }

    /// OFFLOAD_TIMEOUT_MS=0 does not turn into "server unavailable".
    #[test]
    fn zero_timeout_means_default() {
        assert_eq!(timeout_from(Some("0".into())), Duration::from_secs(300));
        assert_eq!(timeout_from(Some("abc".into())), Duration::from_secs(300));
        assert_eq!(timeout_from(None), Duration::from_secs(300));
        assert_eq!(timeout_from(Some("1500".into())), Duration::from_millis(1500));
    }

    /// Cancelling a call aborts a request that is already waiting for the server's response.
    #[test]
    fn cancel_interrupts_request_in_flight() {
        // Hold the peer open without replying or binding a network port.
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(CANCEL_POLL)).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        set_cancel(Some(flag.clone()));
        let cancel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let r = exchange_stream(stream, b"GET / HTTP/1.1\r\n\r\n", started + Duration::from_secs(5));
        set_cancel(None);
        cancel.join().unwrap();
        let e = r.err().expect("the request must be interrupted");
        assert_eq!(e.kind(), ErrorKind::Interrupted, "{e}");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }
}
