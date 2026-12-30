//! `peermux web`: the client in a browser.
//!
//! A small HTTP server, apart from the peermux server. Each terminal a
//! browser opens is one more client on the server's socket, run by the same
//! code as the terminal client (`client::drive`) with a WebSocket where the
//! terminal would be. The browser only ever gets the frames that client
//! draws, never what a pane's program wrote as it wrote it.
//!
//! Who may use it: whoever has the link `peermux web` prints. The page
//! trades the secret in it for a session id, which it keeps for its own
//! origin and sends itself with each request. Not a cookie: a browser
//! sends cookies to every port of a host, and so to whatever else listens
//! there. Every request must also name this server as its host (against
//! DNS rebinding) and, if it changes anything or opens a terminal, come
//! from this server's own page.

use crate::client::{self, In, Opts, Out};
use crate::config::Config;
use crate::proto::SessionReq;
use crate::server::socket_path;
use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

/// The page and what it loads: path, type, content.
const ASSETS: &[(&str, &str, &[u8])] = &[
    ("/", "text/html; charset=utf-8", include_bytes!("../web/index.html")),
    ("/app.js", "text/javascript; charset=utf-8", include_bytes!("../web/app.js")),
    ("/app.css", "text/css; charset=utf-8", include_bytes!("../web/app.css")),
    ("/icon.svg", "image/svg+xml", include_bytes!("../web/icon.svg")),
    ("/vendor/xterm.js", "text/javascript; charset=utf-8", include_bytes!("../web/vendor/xterm.js")),
    ("/vendor/xterm.css", "text/css; charset=utf-8", include_bytes!("../web/vendor/xterm.css")),
    ("/vendor/addon-fit.js", "text/javascript; charset=utf-8", include_bytes!("../web/vendor/addon-fit.js")),
];

/// Scripts and styles from here only; xterm.js makes its own style elements.
const POLICY: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// A request body, a WebSocket message: no larger than this.
const BODY_MAX: usize = 64 * 1024;
const MESSAGE_MAX: usize = 1 << 20;
/// Frames waiting for a browser that does not read them; past this the
/// connection is closed.
const QUEUE_MAX: usize = 2048;
/// Browsers signed in at once; the oldest goes first.
const SESSIONS_MAX: usize = 32;
/// Wrong secrets allowed within `FAILS_WINDOW`.
const FAILS_MAX: usize = 10;
const FAILS_WINDOW: Duration = Duration::from_secs(60);
const FAIL_DELAY: Duration = Duration::from_millis(400);
/// How long a new WebSocket has to say who it is.
const SIGN_IN_WAIT: Duration = Duration::from_secs(10);

struct State {
    /// The peermux server's name (`-L`).
    server: String,
    token: String,
    /// The names this server answers to, lower case, without a port.
    names: Vec<String>,
    sessions: Mutex<VecDeque<String>>,
    fails: Mutex<VecDeque<Instant>>,
}

/// A request turned down: the status and why.
struct Refuse(StatusCode, String);
type Reply = Result<Response<Full<Bytes>>, Refuse>;

fn refuse<T>(code: StatusCode, why: String) -> Result<T, Refuse> {
    Err(Refuse(code, why))
}

fn bad(e: anyhow::Error) -> Refuse {
    Refuse(StatusCode::BAD_REQUEST, e.to_string())
}

fn reply(code: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(body.into()));
    *r.status_mut() = code;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    r
}

fn json_reply(code: StatusCode, v: &Value) -> Response<Full<Bytes>> {
    reply(code, "application/json", v.to_string())
}

/// 32 bytes from the system, in hex.
fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).context("/dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_secret(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The secret of the link: kept, so the link stays good across restarts.
fn token(renew: bool) -> Result<String> {
    let path = crate::config::state_dir()?.join("web-token");
    if !renew
        && let Ok(have) = std::fs::read_to_string(&path)
        && is_secret(have.trim())
    {
        // Only ours to read, whatever it was before.
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        return Ok(have.trim().to_string());
    }
    let new = random_hex()?;
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| msg!("io.creating", path = path.display()))?;
    f.write_all(new.as_bytes())?;
    Ok(new)
}

/// Equal, in time that does not tell where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The name in a Host header: lower case, without port or brackets.
fn host_name(host: &str) -> String {
    let h = host.trim().to_ascii_lowercase();
    let port = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = h.strip_prefix('[') {
        // `[::1]` or `[::1]:7717`, and nothing else after the bracket.
        return match rest.split_once(']') {
            Some((name, after)) if after.is_empty() || after.strip_prefix(':').is_some_and(port) => name.to_string(),
            _ => String::new(),
        };
    }
    match h.rsplit_once(':') {
        Some((name, p)) if port(p) && !name.contains(':') => name.to_string(),
        _ => h,
    }
}

/// The names requests may come under: the address listened on, the
/// loopback names if that is where it listens, and what the config adds.
fn allowed_names(addr: &SocketAddr, extra: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    if !addr.ip().is_unspecified() {
        names.push(addr.ip().to_string());
    }
    if addr.ip().is_loopback() {
        names.extend(["localhost", "127.0.0.1", "::1"].map(String::from));
    }
    names.extend(extra.iter().map(|h| host_name(h)).filter(|h| !h.is_empty()));
    names.sort();
    names.dedup();
    names
}

/// The request comes from a page this server served under that same host.
fn origin_ok(origin: Option<&str>, host: &str) -> bool {
    let (Some(origin), host) = (origin, host.trim().to_ascii_lowercase()) else { return false };
    let origin = origin.trim().to_ascii_lowercase();
    !host.is_empty() && (origin == format!("http://{host}") || origin == format!("https://{host}"))
}

fn header_str<B>(req: &Request<B>, name: HeaderName) -> Option<&str> {
    req.headers().get(name).and_then(|v| v.to_str().ok())
}

/// `a=1&b=x%20y`, the value of one name.
fn query_value(query: &str, name: &str) -> Option<String> {
    let (_, v) = query.split('&').filter_map(|p| p.split_once('=')).find(|(n, _)| *n == name)?;
    let (mut out, mut bytes) = (Vec::new(), v.bytes());
    while let Some(b) = bytes.next() {
        match b {
            b'%' => {
                let hex = [bytes.next()?, bytes.next()?];
                out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
            }
            b'+' => out.push(b' '),
            _ => out.push(b),
        }
    }
    String::from_utf8(out).ok()
}

impl State {
    /// This is the id of a browser that signed in.
    fn knows(&self, id: &str) -> bool {
        is_secret(id) && self.sessions.lock().unwrap().iter().any(|s| same(s, id))
    }

    fn signed_in<B>(&self, req: &Request<B>) -> bool {
        header_str(req, header::AUTHORIZATION).and_then(|a| a.strip_prefix("Bearer ")).is_some_and(|id| self.knows(id))
    }

    /// One more wrong secret may be tried now.
    fn may_try(&self, now: Instant) -> bool {
        let mut fails = self.fails.lock().unwrap();
        while fails.front().is_some_and(|t| now.duration_since(*t) >= FAILS_WINDOW) {
            fails.pop_front();
        }
        fails.len() < FAILS_MAX
    }

    async fn login(&self, req: Request<Incoming>) -> Reply {
        if !self.may_try(Instant::now()) {
            return refuse(StatusCode::TOO_MANY_REQUESTS, msg!("web.too_many"));
        }
        let given = body_json(req).await?;
        if !same(given["token"].as_str().unwrap_or(""), &self.token) {
            self.fails.lock().unwrap().push_back(Instant::now());
            tokio::time::sleep(FAIL_DELAY).await;
            return refuse(StatusCode::FORBIDDEN, msg!("web.bad_token"));
        }
        let id = random_hex().map_err(|e| Refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut sessions = self.sessions.lock().unwrap();
        while sessions.len() >= SESSIONS_MAX {
            sessions.pop_front();
        }
        sessions.push_back(id.clone());
        Ok(json_reply(StatusCode::OK, &json!({ "session": id })))
    }
}

async fn body_json(req: Request<Incoming>) -> Result<Value, Refuse> {
    let body = Limited::new(req.into_body(), BODY_MAX).collect().await.map_err(|_| Refuse(StatusCode::PAYLOAD_TOO_LARGE, msg!("web.bad_request")))?;
    serde_json::from_slice(&body.to_bytes()).map_err(|_| Refuse(StatusCode::BAD_REQUEST, msg!("web.bad_request")))
}

/// The page's own words.
fn strings() -> Value {
    json!({
        "aliases": msg!("web.ui.aliases"),
        "attach": msg!("web.ui.attach"),
        "attached": msg!("web.ui.attached"),
        "bad_target": msg!("web.ui.bad_target"),
        "close": msg!("web.ui.close"),
        "delete": msg!("web.ui.delete"),
        "hosts": msg!("web.ui.hosts"),
        "keys": msg!("web.ui.keys"),
        "key_copy": msg!("web.ui.key_copy"),
        "key_paste": msg!("web.ui.key_paste"),
        "key_prefix": msg!("web.ui.key_prefix"),
        "key_split": msg!("web.ui.key_split"),
        "key_zoom": msg!("web.ui.key_zoom"),
        "new_session": msg!("web.ui.new_session"),
        "no_aliases": msg!("web.ui.no_aliases"),
        "no_hosts": msg!("web.ui.no_hosts"),
        "no_paste": msg!("web.ui.no_paste"),
        "no_programs": msg!("web.ui.no_programs"),
        "no_sessions": msg!("web.ui.no_sessions"),
        "open": msg!("web.ui.open"),
        "open_target": msg!("web.ui.open_target"),
        "programs": msg!("web.ui.programs"),
        "programs_what": msg!("web.ui.programs_what"),
        "rename": msg!("web.ui.rename"),
        "save": msg!("web.ui.save"),
        "sessions": msg!("web.ui.sessions"),
        "sure": msg!("web.ui.sure"),
        "target_hint": msg!("web.ui.target_hint"),
    })
}

/// What the page shows around the terminal: sessions, aliases, hosts.
async fn state(st: &State) -> Reply {
    // No server yet is no sessions yet.
    let sessions = crate::control::tree(&st.server).await.unwrap_or_default();
    let cfg = Config::load().map_err(bad)?;
    let aliases = crate::alias::Aliases::load(&crate::alias::path().map_err(bad)?).map_err(bad)?;
    Ok(json_reply(
        StatusCode::OK,
        &json!({
            "server": st.server,
            "sessions": sessions,
            "aliases": aliases.json(),
            "hosts": crate::config::ssh_hosts(),
            "suggest": crate::alias::suggest(),
            "hints": cfg.hints,
            "font": cfg.web.font,
            "prefix": cfg.prefix_bytes().map_err(bad)?,
            "strings": strings(),
        }),
    ))
}

/// Add, rename or delete a saved alias.
fn alias(ask: &Value) -> Reply {
    use crate::alias::{change, name_of};
    let text = |k: &str| ask[k].as_str().unwrap_or("");
    let done = match text("op") {
        "add" => name_of(text("name")).and_then(|name| {
            change(|all| {
                let route = crate::route::Route::parse(&all.expand(text("target"))?)?;
                if route.is_local() {
                    fail!("alias.local");
                }
                all.add(&name, route, ask["force"].as_bool().unwrap_or(false))
            })
        }),
        "delete" => name_of(text("name")).and_then(|name| change(|all| all.remove(&name).map(|_| ()))),
        "rename" => name_of(text("name")).and_then(|old| name_of(text("to")).and_then(|new| change(|all| all.rename(&old, &new)))),
        _ => return refuse(StatusCode::BAD_REQUEST, msg!("web.bad_request")),
    };
    done.map_err(bad)?;
    Ok(json_reply(StatusCode::OK, &json!({})))
}

/// The requests of the page, after the checks every one of them gets.
async fn route(st: &Arc<State>, req: Request<Incoming>) -> Reply {
    let host = header_str(&req, header::HOST).unwrap_or("").to_string();
    if !st.names.contains(&host_name(&host)) {
        return refuse(StatusCode::FORBIDDEN, msg!("web.refused_host"));
    }
    let (method, path) = (req.method().clone(), req.uri().path().to_string());
    if method == Method::GET
        && let Some((_, kind, body)) = ASSETS.iter().find(|a| a.0 == path)
    {
        return Ok(reply(StatusCode::OK, kind, *body));
    }
    let ours = origin_ok(header_str(&req, header::ORIGIN), &host);
    if (method != Method::GET || path == "/ws") && !ours {
        return refuse(StatusCode::FORBIDDEN, msg!("web.refused_origin"));
    }
    if method == Method::POST && path == "/api/login" {
        return st.login(req).await;
    }
    // A browser cannot put a header on a WebSocket: there the id is the
    // first thing said on it, before anything else is done.
    if method == Method::GET && path == "/ws" {
        return upgrade(st, req);
    }
    if !st.signed_in(&req) {
        return refuse(StatusCode::UNAUTHORIZED, msg!("web.needs_login"));
    }
    let pane = path.strip_prefix("/api/pane/").map(crate::control::parse_pane);
    match (method, path.as_str(), pane) {
        (Method::GET, "/api/state", _) => state(st).await,
        (Method::POST, "/api/alias", _) => alias(&body_json(req).await?),
        // Through the same door as any outside program: the server decides
        // which panes may be read and closed this way.
        (Method::GET, _, Some(pane)) => {
            let shown = crate::control::capture(&st.server, pane.map_err(bad)?, 0).await.map_err(bad)?;
            Ok(json_reply(StatusCode::OK, &json!(shown)))
        }
        (Method::DELETE, _, Some(pane)) => {
            crate::control::kill(&st.server, pane.map_err(bad)?).await.map_err(bad)?;
            Ok(json_reply(StatusCode::OK, &json!({})))
        }
        _ => refuse(StatusCode::NOT_FOUND, msg!("web.not_found")),
    }
}

async fn handle(st: Arc<State>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let mut r = match route(&st, req).await {
        Ok(r) => r,
        Err(Refuse(code, why)) => json_reply(code, &json!({ "error": why })),
    };
    for (name, value) in [
        ("content-security-policy", POLICY),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-resource-policy", "same-origin"),
        ("cache-control", "no-store"),
    ] {
        r.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    r
}

/// Answer a WebSocket handshake and run a terminal on the connection.
fn upgrade(st: &Arc<State>, req: Request<Incoming>) -> Reply {
    let lower = |name: HeaderName| header_str(&req, name).unwrap_or("").to_ascii_lowercase();
    let key = req.headers().get(header::SEC_WEBSOCKET_KEY).cloned();
    let (Some(key), true) = (key, lower(header::UPGRADE) == "websocket" && lower(header::SEC_WEBSOCKET_VERSION) == "13") else {
        return refuse(StatusCode::BAD_REQUEST, msg!("web.bad_request"));
    };
    let query = req.uri().query().unwrap_or("").to_string();
    let st = st.clone();
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else { return };
        let mut limits = WebSocketConfig::default();
        limits.max_message_size = Some(MESSAGE_MAX);
        limits.max_frame_size = Some(MESSAGE_MAX);
        let ws = WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(limits)).await;
        terminal(&st, ws, &query).await;
    });
    let mut r = Response::new(Full::new(Bytes::new()));
    *r.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    r.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    r.headers_mut().insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    r.headers_mut().insert(header::SEC_WEBSOCKET_ACCEPT, HeaderValue::from_str(&derive_accept_key(key.as_bytes())).expect("base64"));
    Ok(r)
}

/// A screen no smaller or larger than makes sense.
fn size(rows: u64, cols: u64) -> (u16, u16) {
    (rows.clamp(2, 400) as u16, cols.clamp(2, 1000) as u16)
}

/// What the page says over the WebSocket besides keys.
fn said(text: &str) -> Option<In> {
    let v: Value = serde_json::from_str(text).ok()?;
    match v["type"].as_str()? {
        "resize" => {
            let (rows, cols) = size(v["rows"].as_u64()?, v["cols"].as_u64()?);
            Some(In::Resize { rows, cols })
        }
        "command" => {
            let text = v["text"].as_str()?;
            (text.len() <= 4096 && !text.chars().any(char::is_control)).then(|| In::Command(text.to_string()))
        }
        _ => None,
    }
}

/// One terminal: the client, with the WebSocket as its keys and screen.
async fn terminal<S>(st: &State, ws: WebSocketStream<S>, query: &str)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut to_page, mut from_page) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(QUEUE_MAX);
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if to_page.send(m).await.is_err() {
                break;
            }
        }
        let _ = to_page.close().await;
    });
    // First the id of a signed-in browser, and soon; nothing before that.
    let first = tokio::time::timeout(SIGN_IN_WAIT, from_page.next()).await;
    let known = match first {
        Ok(Some(Ok(Message::Text(t)))) => {
            serde_json::from_str::<Value>(t.as_str()).is_ok_and(|v| v["type"] == "auth" && st.knows(v["session"].as_str().unwrap_or("")))
        }
        _ => false,
    };
    if !known {
        let _ = out_tx.try_send(Message::text(json!({ "type": "bye", "text": msg!("web.needs_login"), "signed_out": true }).to_string()));
        drop(out_tx);
        let _ = writer.await;
        return;
    }
    let (in_tx, in_rx) = mpsc::unbounded_channel::<In>();
    tokio::spawn(async move {
        while let Some(Ok(m)) = from_page.next().await {
            let input = match m {
                Message::Binary(b) => Some(In::Bytes(b.to_vec())),
                Message::Text(t) => said(t.as_str()),
                Message::Close(_) => break,
                _ => None,
            };
            if input.is_some_and(|i| in_tx.send(i).is_err()) {
                break;
            }
        }
    });

    let number = |name: &str, default: u64| query_value(query, name).and_then(|v| v.parse().ok()).unwrap_or(default);
    let (rows, cols) = size(number("rows", 24), number("cols", 80));
    let run = async {
        let cfg = Config::load()?;
        let stream = client::connect(&socket_path(&st.server)?, Some(&st.server)).await?;
        let session = match query_value(query, "session").filter(|s| !s.is_empty()) {
            Some(name) => SessionReq::Named(name),
            None if query_value(query, "new").is_some() => SessionReq::New(None),
            None => SessionReq::Default,
        };
        let hints = cfg.hints && query_value(query, "hints").as_deref() != Some("0");
        let page = out_tx.clone();
        // A page that does not keep up is cut off rather than waited for.
        let mut sink = move |out: Out| -> Result<()> {
            let m = match out {
                Out::Bytes(bytes) => Message::binary(bytes),
                Out::Copy(text) => Message::text(json!({ "type": "copy", "text": text }).to_string()),
                Out::View(view) => Message::text(json!({ "type": "view", "view": view }).to_string()),
            };
            page.try_send(m).map_err(|_| anyhow!("the page does not keep up"))
        };
        // The page has its own start page for what the welcome screen offers.
        let opts = Opts { kitty: false, welcome: false, hints, summary: true, rows, cols, session };
        client::drive(&cfg, stream, in_rx, &mut sink, opts).await
    };
    let bye = run.await.unwrap_or_else(|e| e.to_string());
    let _ = out_tx.try_send(Message::text(json!({ "type": "bye", "text": bye }).to_string()));
    drop(out_tx);
    let _ = writer.await;
}

/// `peermux web`
pub async fn serve(server: &str, listen: Option<String>, new_token: bool) -> Result<()> {
    let cfg = Config::load()?;
    socket_path(server)?;
    let want = listen.unwrap_or_else(|| cfg.web.listen.clone());
    let Ok(addr) = want.parse::<SocketAddr>() else { fail!("web.bad_listen", value = &want) };
    let token = token(new_token)?;
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| msg!("web.cannot_listen", addr = addr.to_string()))?;
    let addr = listener.local_addr()?;
    let st = Arc::new(State {
        server: server.to_string(),
        token,
        names: allowed_names(&addr, &cfg.web.hosts),
        sessions: Mutex::default(),
        fails: Mutex::default(),
    });
    println!("{}", msg!("web.link", link = format!("http://{addr}/#token={}", st.token)));
    if !addr.ip().is_loopback() {
        eprintln!("{}", msg!("web.exposed", names = st.names.join(", ")));
    }
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Out of descriptors, most likely: let some connections end.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let st = st.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                let st = st.clone();
                async move { Ok::<_, std::convert::Infallible>(handle(st, req).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).with_upgrades().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_names_and_who_may_ask() {
        for (given, name) in [
            ("127.0.0.1:7717", "127.0.0.1"),
            ("LocalHost:80", "localhost"),
            ("[::1]:7717", "::1"),
            ("[::1]", "::1"),
            ("[::1]evil.example", ""),
            ("mini.example", "mini.example"),
            ("", ""),
        ] {
            assert_eq!(host_name(given), name, "{given}");
        }
        let local = allowed_names(&"127.0.0.1:7717".parse().unwrap(), &[]);
        assert_eq!(local, ["127.0.0.1", "::1", "localhost"]);
        // Another site's name pointed at this address is not one of ours.
        assert!(!local.contains(&host_name("evil.example:7717")));
        let tailnet = allowed_names(&"100.64.0.7:7717".parse().unwrap(), &["Mini.Tailnet.Example:443".into()]);
        assert_eq!(tailnet, ["100.64.0.7", "mini.tailnet.example"]);
        assert_eq!(allowed_names(&"0.0.0.0:7717".parse().unwrap(), &[]), Vec::<String>::new());
    }

    #[test]
    fn origins() {
        assert!(origin_ok(Some("http://127.0.0.1:7717"), "127.0.0.1:7717"));
        assert!(origin_ok(Some("https://Mini.example"), "mini.example"));
        for (origin, host) in
            [(None, "127.0.0.1:7717"), (Some("http://evil.example"), "127.0.0.1:7717"), (Some("null"), "127.0.0.1:7717"), (Some("http://"), "")]
        {
            assert!(!origin_ok(origin, host), "{origin:?} {host}");
        }
        // The port is part of it.
        assert!(!origin_ok(Some("http://127.0.0.1:9000"), "127.0.0.1:7717"));
    }

    #[test]
    fn secrets_cookies_and_queries() {
        let a = random_hex().unwrap();
        assert!(is_secret(&a) && a != random_hex().unwrap());
        assert!(same(&a, &a.clone()) && !same(&a, &a[1..]) && !same(&a, &format!("{}0", &a[1..])));
        assert!(!is_secret("") && !is_secret(&"g".repeat(64)));
        assert_eq!(query_value("rows=30&session=my%20work&cols=100", "session").as_deref(), Some("my work"));
        assert_eq!(query_value("rows=30", "cols"), None);
        assert_eq!(query_value("session=%zz", "session"), None);
        assert_eq!(size(0, 99999), (2, 1000));
    }

    #[test]
    fn what_the_page_says() {
        assert!(matches!(said(r#"{"type":"resize","rows":30,"cols":100}"#), Some(In::Resize { rows: 30, cols: 100 })));
        assert!(matches!(said(r#"{"type":"command","text":"select-window -t 1"}"#), Some(In::Command(c)) if c == "select-window -t 1"));
        for odd in ["", "[]", r#"{"type":"resize"}"#, r#"{"type":"command","text":"a\nb"}"#, r#"{"type":"other"}"#] {
            assert!(said(odd).is_none(), "{odd}");
        }
    }

    #[test]
    fn wrong_secrets_are_counted() {
        let st = State { server: "x".into(), token: random_hex().unwrap(), names: vec![], sessions: Mutex::default(), fails: Mutex::default() };
        let now = Instant::now();
        assert!(st.may_try(now));
        st.fails.lock().unwrap().extend(std::iter::repeat_n(now, FAILS_MAX));
        assert!(!st.may_try(now + Duration::from_secs(1)));
        // Only ids that were given out are known.
        let id = random_hex().unwrap();
        assert!(!st.knows(&id) && !st.knows(""));
        st.sessions.lock().unwrap().push_back(id.clone());
        assert!(st.knows(&id) && !st.knows(&random_hex().unwrap()));
        assert!(st.may_try(now + FAILS_WINDOW));
    }
}
