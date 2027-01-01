//! `peermux web`: the client in a browser.
//!
//! A small HTTP server, apart from the peermux server. Each terminal a
//! browser opens is one more client on the server's socket, run by the same
//! code as the terminal client (`client::drive`) with a WebSocket where the
//! terminal would be. The browser only ever gets the frames that client
//! draws, never what a pane's program wrote as it wrote it.
//!
//! Who may use it: whoever has the passphrase `peermux web` prints: words
//! from a list, good for one sign-in and for a day at most. The page
//! trades it for a session id, which it keeps for its own origin and sends
//! itself with each request, which counts only from the address that
//! signed in, and which runs out unless the page renews it. Not a cookie: a browser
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
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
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
    ("/vendor/HackNerdFontMono-Regular.ttf", "font/ttf", include_bytes!("../web/vendor/HackNerdFontMono-Regular.ttf")),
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
/// Wrong passphrases allowed within `FAILS_WINDOW`: from one address, and
/// from everywhere together.
const FAILS_EACH: usize = 5;
const FAILS_MAX: usize = 30;
const FAILS_WINDOW: Duration = Duration::from_secs(60);
const FAIL_DELAY: Duration = Duration::from_millis(400);
/// How long a new WebSocket has to say who it is.
const SIGN_IN_WAIT: Duration = Duration::from_secs(10);
/// A sign-in can be renewed this long before it runs out, at the earliest.
const RENEW_WINDOW: u64 = 3600;
/// The fewest and the most words a passphrase may have.
const WORDS_MIN: usize = 4;
const WORDS_MAX: usize = 12;

/// A browser that signed in.
struct Signed {
    /// What `--sessions` calls it.
    n: u64,
    id: String,
    /// Where it signed in from: the id counts only from there.
    addr: IpAddr,
    /// The browser, as it names itself.
    agent: String,
    since: u64,
    /// When it runs out, in seconds since 1970; None for never.
    until: Option<u64>,
    /// Dropped with the sign-in: its terminals end then.
    alive: tokio::sync::watch::Sender<()>,
}

/// A download the page asked for, for the browser to fetch by itself.
struct Ticket {
    id: String,
    /// Only for the address that asked.
    from: IpAddr,
    made: Instant,
    end: crate::transfer::Endpoint,
}

/// How long a ticket is good for, and how many may wait.
const TICKET_LIFE: Duration = Duration::from_secs(60);
const TICKETS_MAX: usize = 32;

struct State {
    /// The peermux server's name (`-L`).
    server: String,
    /// The names this server answers to, lower case, without a port.
    names: Vec<String>,
    /// How many words a passphrase has.
    words: usize,
    /// How long a passphrase and a sign-in last, in seconds; None for ever.
    life: Option<u64>,
    sessions: Mutex<Vec<Signed>>,
    /// Downloads asked for and not yet fetched.
    tickets: Mutex<Vec<Ticket>>,
    next: Mutex<u64>,
    fails: Mutex<VecDeque<(Instant, IpAddr)>>,
    /// The passphrase last printed, so each is printed once.
    shown: Mutex<String>,
    /// One sign-in at a time: a passphrase works once.
    signing: Mutex<()>,
    /// Where it listens.
    addr: SocketAddr,
    /// Started from inside peermux, not in a terminal of its own: it
    /// prints nothing, and ends with the peermux server.
    background: bool,
    /// Asked to stop: `stop` is told once the answer is on its way.
    stopping: std::sync::atomic::AtomicBool,
    stop: tokio::sync::Notify,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A time as the user's clock shows it.
fn clock(unix: u64) -> String {
    let t = unix as libc::time_t;
    // SAFETY: localtime_r fills the struct it is given and keeps nothing.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

/// How long is left until `unix`, in its two largest units: `1d 2h`,
/// `23h 59m`, `12m`, `40s`. Minutes are rounded up, so a passphrase just
/// made for 24 hours says `24h`.
pub fn left(unix: u64) -> String {
    left_of(unix.saturating_sub(now()))
}

fn left_of(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs.div_ceil(60);
    let (d, h, m) = (mins / 1440, mins / 60 % 24, mins % 60);
    match (d, h, m) {
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (1, 0, 0) => "24h".to_string(),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// How long a passphrase and a sign-in last. (The variable is for tests,
/// which cannot wait hours.)
fn life(cfg: &Config) -> Option<u64> {
    let secs = std::env::var("PEERMUX_WEB_LIFE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(cfg.web.passphrase_hours.saturating_mul(3600));
    (secs > 0).then_some(secs)
}

/// From when a sign-in that runs out at `until` can be renewed.
fn renew_from(until: u64, life: u64) -> u64 {
    until.saturating_sub(RENEW_WINDOW.min(life / 2))
}

/// The passphrase a browser signs in with, and when it was made.
struct Pass {
    words: String,
    made: u64,
}

impl Pass {
    fn until(&self, life: Option<u64>) -> Option<u64> {
        life.map(|l| self.made.saturating_add(l))
    }
}

/// Where a server's passphrase is kept: each server name has its own, as
/// each has its own `peermux web`.
fn pass_path(server: &str) -> Result<PathBuf> {
    socket_path(server)?;
    Ok(crate::config::state_dir()?.join(format!("web-passphrase-{server}")))
}

/// Words from the list, each as likely as any other.
fn generate(count: usize) -> Result<String> {
    if !(WORDS_MIN..=WORDS_MAX).contains(&count) {
        fail!("web.bad_words", count = count, min = WORDS_MIN, max = WORDS_MAX);
    }
    let list = &crate::wordlist::WORDS;
    let mut random = std::fs::File::open("/dev/urandom").context("/dev/urandom")?;
    let mut words = Vec::new();
    while words.len() < count {
        let mut two = [0u8; 2];
        random.read_exact(&mut two).context("/dev/urandom")?;
        // 13 bits; those past the end of the list are thrown away, not
        // folded back, which would favour some words.
        if let Some(word) = list.get((u16::from_le_bytes(two) & 0x1fff) as usize) {
            words.push(*word);
        }
    }
    Ok(words.join(" "))
}

/// What counts of a passphrase: its letters. Spaces, dashes and capitals
/// are how it happened to be typed.
fn letters(typed: &str) -> String {
    typed.chars().filter(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_lowercase()).collect()
}

fn read_pass(server: &str) -> Option<Pass> {
    let text = std::fs::read_to_string(pass_path(server).ok()?).ok()?;
    let (made, words) = text.split_once('\n')?;
    let words = words.trim();
    (!letters(words).is_empty()).then_some(Pass { words: words.to_string(), made: made.trim().parse().ok()? })
}

/// Make a new passphrase and keep it, for the user alone to read.
fn new_pass(server: &str, count: usize) -> Result<Pass> {
    let pass = Pass { words: generate(count)?, made: now() };
    let path = pass_path(server)?;
    // A name of this process's own: another may be writing one too.
    let fresh = path.with_extension(format!("{}.new", std::process::id()));
    let _ = std::fs::remove_file(&fresh);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&fresh)
        .with_context(|| msg!("io.creating", path = fresh.display()))?;
    f.write_all(format!("{}\n{}\n", pass.made, pass.words).as_bytes())?;
    drop(f);
    std::fs::rename(&fresh, &path).with_context(|| msg!("io.creating", path = path.display()))?;
    // The secret of the links of earlier versions: not used any more.
    let _ = std::fs::remove_file(path.with_file_name("web-token"));
    Ok(pass)
}

/// The passphrase that is good now: the kept one, or a new one if there is
/// none or its time is up.
fn current_pass(server: &str, count: usize, life: Option<u64>) -> Result<Pass> {
    match read_pass(server) {
        Some(pass) if pass.until(life).is_none_or(|until| now() < until) => {
            // Only ours to read, whatever it was before.
            let _ = std::fs::set_permissions(pass_path(server)?, std::fs::Permissions::from_mode(0o600));
            Ok(pass)
        }
        _ => new_pass(server, count),
    }
}

/// The line that tells the user the passphrase.
fn pass_line(pass: &Pass, life: Option<u64>) -> String {
    match pass.until(life) {
        Some(until) => msg!("web.passphrase", words = &pass.words, left = left(until)),
        None => msg!("web.passphrase_kept", words = &pass.words),
    }
}

/// A request turned down: the status and why.
struct Refuse(StatusCode, String);
/// What is sent back: all at hand, or a file as it comes.
type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;
type Reply = Result<Response<Body>, Refuse>;

fn whole(body: impl Into<Bytes>) -> Body {
    Full::new(body.into()).map_err(|never| match never {}).boxed_unsync()
}

fn refuse<T>(code: StatusCode, why: String) -> Result<T, Refuse> {
    Err(Refuse(code, why))
}

fn bad(e: anyhow::Error) -> Refuse {
    Refuse(StatusCode::BAD_REQUEST, e.to_string())
}

fn reply(code: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Response<Body> {
    let mut r = Response::new(whole(body));
    *r.status_mut() = code;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    r
}

fn json_reply(code: StatusCode, v: &Value) -> Response<Body> {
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

/// What a signed-in browser is told about its sign-in.
fn signed_json(id: &str, until: Option<u64>, life: Option<u64>) -> Value {
    json!({ "session": id, "expires": until, "renew_from": until.zip(life).map(|(u, l)| renew_from(u, l)) })
}

fn inner(e: anyhow::Error) -> Refuse {
    Refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

impl State {
    /// The sign-in this id is, if it is one, has not run out, and is used
    /// from the address it was made from: its end, and what ends with it.
    fn knows(&self, id: &str, from: IpAddr) -> Option<(Option<u64>, tokio::sync::watch::Receiver<()>)> {
        if !is_secret(id) {
            return None;
        }
        let mut sessions = self.sessions.lock().unwrap();
        let now = now();
        sessions.retain(|s| s.until.is_none_or(|until| now < until));
        // Every one is compared, so that the time taken says nothing.
        let found = sessions.iter().fold(None, |found, s| if same(&s.id, id) && s.addr == from { Some(s) } else { found });
        found.map(|s| (s.until, s.alive.subscribe()))
    }

    fn bearer<'a, B>(&self, req: &'a Request<B>) -> Option<&'a str> {
        header_str(req, header::AUTHORIZATION).and_then(|a| a.strip_prefix("Bearer "))
    }

    fn signed_in<B>(&self, req: &Request<B>, from: IpAddr) -> bool {
        self.bearer(req).is_some_and(|id| self.knows(id, from).is_some())
    }

    /// One more passphrase may be tried from there now: if so it is
    /// counted as a wrong one at once, before anything of it is read, so
    /// that tries made together are not all let through.
    fn may_try(&self, now: Instant, from: IpAddr) -> bool {
        let mut fails = self.fails.lock().unwrap();
        while fails.front().is_some_and(|(t, _)| now.duration_since(*t) >= FAILS_WINDOW) {
            fails.pop_front();
        }
        let may = fails.len() < FAILS_MAX && fails.iter().filter(|(_, a)| *a == from).count() < FAILS_EACH;
        if may {
            fails.push_back((now, from));
        }
        may
    }

    /// That try was the right one after all.
    fn was_right(&self, at: Instant, from: IpAddr) {
        let mut fails = self.fails.lock().unwrap();
        if let Some(i) = fails.iter().position(|f| *f == (at, from)) {
            fails.remove(i);
        }
    }

    /// Print the passphrase, if it is not the one printed last.
    fn show(&self, pass: &Pass) {
        let mut shown = self.shown.lock().unwrap();
        if *shown != pass.words {
            *shown = pass.words.clone();
            // In the background what is printed lands in a file: never there.
            if !self.background {
                println!("{}", pass_line(pass, self.life));
            }
        }
    }

    /// A new sign-in from there, in place of `old` if that is given.
    fn sign_in(&self, from: IpAddr, agent: String, old: Option<&str>) -> Result<(String, Option<u64>)> {
        let id = random_hex()?;
        let until = self.life.map(|l| now().saturating_add(l));
        let mut sessions = self.sessions.lock().unwrap();
        let kept = old.and_then(|old| sessions.iter().position(|s| same(&s.id, old))).map(|i| sessions.remove(i));
        while sessions.len() >= SESSIONS_MAX {
            sessions.remove(0);
        }
        let n = match &kept {
            Some(s) => s.n,
            None => {
                let mut next = self.next.lock().unwrap();
                *next += 1;
                *next
            }
        };
        let since = kept.as_ref().map_or_else(now, |s| s.since);
        sessions.push(Signed { n, id: id.clone(), addr: from, agent, since, until, alive: tokio::sync::watch::channel(()).0 });
        Ok((id, until))
    }

    async fn login(&self, req: Request<Incoming>, from: IpAddr) -> Reply {
        let at = Instant::now();
        if !self.may_try(at, from) {
            return refuse(StatusCode::TOO_MANY_REQUESTS, msg!("web.too_many"));
        }
        let agent = agent_name(&req);
        let given = letters(body_json(req).await?["passphrase"].as_str().unwrap_or(""));
        let signed = {
            let _one = self.signing.lock().unwrap();
            let pass = current_pass(&self.server, self.words, self.life).map_err(inner)?;
            if same(&given, &letters(&pass.words)) {
                // Used: the next browser needs the next one.
                self.show(&new_pass(&self.server, self.words).map_err(inner)?);
                Some(self.sign_in(from, agent, None).map_err(inner)?)
            } else {
                // Its time may have been up: then this is a new one to show.
                self.show(&pass);
                None
            }
        };
        let Some((id, until)) = signed else {
            tokio::time::sleep(FAIL_DELAY).await;
            return refuse(StatusCode::FORBIDDEN, msg!("web.bad_passphrase"));
        };
        self.was_right(at, from);
        // Said where the user will see it: here, and on their terminals.
        let notice = msg!("web.signed_in", addr = from.to_string());
        // (In the background "here" is a file: the terminals are enough.)
        if !self.background {
            println!("{notice}");
        }
        let server = self.server.clone();
        tokio::spawn(async move {
            let _ = crate::control::notice(&server, notice).await;
        });
        Ok(json_reply(StatusCode::OK, &signed_json(&id, until, self.life)))
    }

    /// Trade a sign-in that is about to run out for a new one.
    fn renew<B>(&self, req: &Request<B>, from: IpAddr) -> Reply {
        let id = self.bearer(req).unwrap_or("");
        let Some((until, _)) = self.knows(id, from) else { return refuse(StatusCode::UNAUTHORIZED, msg!("web.needs_login")) };
        let (Some(until), Some(life)) = (until, self.life) else { return refuse(StatusCode::CONFLICT, msg!("web.renew_never")) };
        let open = renew_from(until, life);
        if now() < open {
            return refuse(StatusCode::CONFLICT, msg!("web.renew_early", time = clock(open)));
        }
        let (new, until) = self.sign_in(from, agent_name(req), Some(id)).map_err(inner)?;
        Ok(json_reply(StatusCode::OK, &signed_json(&new, until, self.life)))
    }

    /// Use up a ticket: where its download is, if it is one this address
    /// was given not long ago. It works once.
    fn ticket_used(&self, id: &str, from: IpAddr) -> Option<crate::transfer::Endpoint> {
        let mut tickets = self.tickets.lock().unwrap();
        tickets.retain(|t| t.made.elapsed() < TICKET_LIFE);
        let at = tickets.iter().position(|t| same(&t.id, id) && t.from == from)?;
        Some(tickets.remove(at).end)
    }

    /// End sign-ins: one by its number, or all. How many ended.
    fn sign_out(&self, which: Option<u64>) -> usize {
        let mut sessions = self.sessions.lock().unwrap();
        let before = sessions.len();
        sessions.retain(|s| which.is_some_and(|n| s.n != n));
        before - sessions.len()
    }
}

/// The browser as it names itself, made safe to print.
fn agent_name<B>(req: &Request<B>) -> String {
    header_str(req, header::USER_AGENT).unwrap_or("").chars().filter(|c| !c.is_control()).take(80).collect()
}

async fn body_json(req: Request<Incoming>) -> Result<Value, Refuse> {
    let body = Limited::new(req.into_body(), BODY_MAX).collect().await.map_err(|_| Refuse(StatusCode::PAYLOAD_TOO_LARGE, msg!("web.bad_request")))?;
    serde_json::from_slice(&body.to_bytes()).map_err(|_| Refuse(StatusCode::BAD_REQUEST, msg!("web.bad_request")))
}

/// The page's own words.
fn strings() -> Value {
    let words = [
        ("aliases", msg!("web.ui.aliases")),
        ("attach", msg!("web.ui.attach")),
        ("attached", msg!("web.ui.attached")),
        ("passphrase", msg!("web.ui.passphrase")),
        ("ran_out", msg!("web.ui.ran_out")),
        ("show", msg!("web.ui.show")),
        ("sign_in", msg!("web.ui.sign_in")),
        ("sign_in_what", msg!("web.ui.sign_in_what")),
        ("stay", msg!("web.ui.stay")),
        ("until", msg!("web.ui.until")),
        ("bad_target", msg!("web.ui.bad_target")),
        ("close", msg!("web.ui.close")),
        ("delete", msg!("web.ui.delete")),
        ("hosts", msg!("web.ui.hosts")),
        ("keys", msg!("web.ui.keys")),
        ("key_copy", msg!("web.ui.key_copy")),
        ("copy_selection", msg!("web.ui.copy_selection")),
        ("cancel", msg!("web.ui.cancel")),
        // The page puts the tab's number and name where `{tab}` is.
        ("close_tab", msg!("web.ui.close_tab", tab = "{tab}")),
        ("close_tab_ask", msg!("web.ui.close_tab_ask", tab = "{tab}")),
        ("close_pane_ask", msg!("web.ui.close_pane_ask")),
        ("menu", msg!("web.ui.menu")),
        ("menu_split_right", msg!("web.ui.menu_split_right")),
        ("menu_split_down", msg!("web.ui.menu_split_down")),
        ("menu_zoom", msg!("web.ui.menu_zoom")),
        ("menu_unzoom", msg!("web.ui.menu_unzoom")),
        ("menu_copy", msg!("web.ui.menu_copy")),
        ("menu_paste", msg!("web.ui.menu_paste")),
        ("menu_close", msg!("web.ui.menu_close")),
        ("menu_send", msg!("web.ui.menu_send")),
        ("menu_get", msg!("web.ui.menu_get")),
        // The page puts the names where the braces are.
        ("send_ask", msg!("web.ui.send_ask", host = "{host}")),
        ("get_ask", msg!("web.ui.get_ask", host = "{host}")),
        ("send", msg!("web.ui.send")),
        ("get", msg!("web.ui.get")),
        ("sending", msg!("web.ui.sending", name = "{name}", percent = "{percent}")),
        ("sent", msg!("web.ui.sent", to = "{to}")),
        ("send_failed", msg!("web.ui.send_failed", name = "{name}")),
        ("got", msg!("web.ui.got", name = "{name}")),
        ("get_failed", msg!("web.ui.get_failed", name = "{name}")),
        ("replace_ask", msg!("web.ui.replace_ask", name = "{name}")),
        ("replace", msg!("web.ui.replace")),
        ("key_paste", msg!("web.ui.key_paste")),
        ("key_prefix", msg!("web.ui.key_prefix")),
        ("key_split", msg!("web.ui.key_split")),
        ("key_zoom", msg!("web.ui.key_zoom")),
        ("new_session", msg!("web.ui.new_session")),
        ("no_aliases", msg!("web.ui.no_aliases")),
        ("no_hosts", msg!("web.ui.no_hosts")),
        ("no_paste", msg!("web.ui.no_paste")),
        ("no_programs", msg!("web.ui.no_programs")),
        ("no_sessions", msg!("web.ui.no_sessions")),
        ("open", msg!("web.ui.open")),
        ("open_target", msg!("web.ui.open_target")),
        ("programs", msg!("web.ui.programs")),
        ("programs_what", msg!("web.ui.programs_what")),
        ("rename", msg!("web.ui.rename")),
        ("save", msg!("web.ui.save")),
        ("sessions", msg!("web.ui.sessions")),
        ("add_alias", msg!("web.ui.add_alias")),
        ("add_alias_do", msg!("web.ui.add_alias_do")),
        ("alias_name", msg!("web.ui.alias_name")),
        ("close_sure", msg!("web.ui.close_sure")),
        ("delete_sure", msg!("web.ui.delete_sure")),
        ("key_alt", msg!("web.ui.key_alt")),
        ("key_ctrl", msg!("web.ui.key_ctrl")),
        ("key_down", msg!("web.ui.key_down")),
        ("key_esc", msg!("web.ui.key_esc")),
        ("key_left", msg!("web.ui.key_left")),
        ("key_right", msg!("web.ui.key_right")),
        ("key_tab", msg!("web.ui.key_tab")),
        ("key_up", msg!("web.ui.key_up")),
        ("name", msg!("web.ui.name")),
        ("new_tab", msg!("web.ui.new_tab")),
        ("next_tab", msg!("web.ui.next_tab")),
        ("prev_tab", msg!("web.ui.prev_tab")),
        ("route", msg!("web.ui.route")),
        ("session", msg!("web.ui.session")),
        ("state_agent", msg!("web.ui.state_agent")),
        ("state_connecting", msg!("web.ui.state_connecting")),
        ("state_dead", msg!("web.ui.state_dead")),
        ("state_local", msg!("web.ui.state_local")),
        ("state_reconnecting", msg!("web.ui.state_reconnecting")),
        ("state_ssh", msg!("web.ui.state_ssh")),
        ("target_label", msg!("web.ui.target_label")),
        ("to_start", msg!("web.ui.to_start")),
        ("to_terminal", msg!("web.ui.to_terminal")),
        ("word_pane", msg!("web.ui.word_pane")),
        ("word_session", msg!("web.ui.word_session")),
        ("word_tab", msg!("web.ui.word_tab")),
        ("target_hint", msg!("web.ui.target_hint")),
    ];
    Value::Object(words.into_iter().map(|(name, text)| (name.to_string(), Value::String(text))).collect())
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
async fn route(st: &Arc<State>, from: IpAddr, req: Request<Incoming>) -> Reply {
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
    // The page's words, for the sign-in form too.
    if method == Method::GET && path == "/api/strings" {
        return Ok(json_reply(StatusCode::OK, &strings()));
    }
    let ours = origin_ok(header_str(&req, header::ORIGIN), &host);
    if (method != Method::GET || path == "/ws") && !ours {
        return refuse(StatusCode::FORBIDDEN, msg!("web.refused_origin"));
    }
    if method == Method::POST && path == "/api/login" {
        return st.login(req, from).await;
    }
    // A browser cannot put a header on a WebSocket: there the id is the
    // first thing said on it, before anything else is done.
    if method == Method::GET && path == "/ws" {
        return upgrade(st, from, req);
    }
    // A download the page asked for a moment ago: the browser fetches it
    // itself, and cannot say who it is other than by the ticket.
    if let (&Method::GET, Some(ticket)) = (&method, path.strip_prefix("/api/file/")) {
        let Some(end) = st.ticket_used(ticket, from) else { return refuse(StatusCode::NOT_FOUND, msg!("web.not_found")) };
        return send(&end).await;
    }
    if !st.signed_in(&req, from) {
        return refuse(StatusCode::UNAUTHORIZED, msg!("web.needs_login"));
    }
    // A file on the machine a pane is on: sent there, or got from there.
    if let Some(pane) = path.strip_prefix("/api/pane/").and_then(|p| p.strip_suffix("/file")) {
        let pane = crate::control::parse_pane(pane).map_err(bad)?;
        return match method {
            Method::GET => download(st, pane, req.uri().query().unwrap_or("")).await,
            Method::POST if query_value(req.uri().query().unwrap_or(""), "ticket").is_some() => {
                ticket(st, from, pane, req.uri().query().unwrap_or("")).await
            }
            Method::POST => upload(st, pane, req).await,
            _ => refuse(StatusCode::NOT_FOUND, msg!("web.not_found")),
        };
    }
    let pane = path.strip_prefix("/api/pane/").map(crate::control::parse_pane);
    match (method, path.as_str(), pane) {
        (Method::GET, "/api/state", _) => state(st).await,
        (Method::POST, "/api/renew", _) => st.renew(&req, from),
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

/// A path the page names: nothing in it that is not a path's.
fn path_ok(path: &str) -> bool {
    path.len() <= 4096 && !path.chars().any(char::is_control)
}

/// A file's name the page gives: one name, not a way to somewhere else.
fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name != "." && name != ".." && !name.contains('/') && !name.chars().any(char::is_control)
}

/// `path` on the machine a pane is on. There, and here too, a path that
/// does not say otherwise starts from the home directory.
async fn place(st: &State, pane: crate::proto::PaneId, path: &str) -> Result<crate::transfer::Endpoint, Refuse> {
    if !path_ok(path) {
        return refuse(StatusCode::BAD_REQUEST, msg!("web.bad_request"));
    }
    let tree = crate::control::tree(&st.server).await.map_err(bad)?;
    let Some(found) = tree.iter().flat_map(|s| &s.windows).flat_map(|w| &w.panes).find(|p| p.id == pane) else {
        return refuse(StatusCode::NOT_FOUND, msg!("web.not_found"));
    };
    let route = crate::route::Route(found.route.clone());
    let path = if route.is_local() && !path.starts_with(['/', '~']) { format!("~/{path}") } else { path.to_string() };
    Ok(crate::transfer::Endpoint { route, path })
}

/// A name for the header that says what a download is called: what a
/// header can hold, and nothing that ends the quotes around it.
fn header_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect()
}

/// What is at a place, as the page is told it.
fn found_json(f: &crate::transfer::Found) -> Value {
    json!({ "directory": f.directory, "size": f.size, "name": if f.directory { format!("{}.tar", f.name) } else { f.name.clone() } })
}

/// A file from the machine a pane is on, as it comes; a directory as a
/// tar. With `look`, only what is there.
async fn download(st: &State, pane: crate::proto::PaneId, query: &str) -> Reply {
    let end = place(st, pane, &query_value(query, "path").unwrap_or_default()).await?;
    if query_value(query, "look").is_some() {
        let found = crate::transfer::look(&end, None).await.map_err(bad)?;
        return Ok(json_reply(StatusCode::OK, &json!({ "found": found.as_ref().map(found_json) })));
    }
    send(&end).await
}

/// A ticket for one download of what is at a place, for the browser to
/// fetch by itself and save as it comes. Why not, if there is nothing to
/// download, is said here, where the page can show it.
async fn ticket(st: &State, from: IpAddr, pane: crate::proto::PaneId, query: &str) -> Reply {
    let end = place(st, pane, &query_value(query, "path").unwrap_or_default()).await?;
    let Some(found) = crate::transfer::look(&end, None).await.map_err(bad)? else {
        return refuse(StatusCode::BAD_REQUEST, msg!("cp.no_such", path = end.shown()));
    };
    let id = random_hex().map_err(inner)?;
    let mut tickets = st.tickets.lock().unwrap();
    let now = Instant::now();
    tickets.retain(|t| now.duration_since(t.made) < TICKET_LIFE);
    if tickets.len() >= TICKETS_MAX {
        tickets.remove(0);
    }
    tickets.push(Ticket { id: id.clone(), from, made: now, end });
    let mut said = found_json(&found);
    said["ticket"] = json!(id);
    Ok(json_reply(StatusCode::OK, &said))
}

/// What is at a place, sent as it comes; a directory as a tar.
async fn send(end: &crate::transfer::Endpoint) -> Reply {
    use tokio::io::AsyncReadExt;
    let crate::transfer::Opened { found, bytes, sender } = crate::transfer::open(end, true, None).await.map_err(bad)?;
    // What ends early is an error to the browser, not a shorter file.
    let stream = futures_util::stream::unfold(Some((bytes, sender)), |state| async move {
        let (mut bytes, sender) = state?;
        let mut buf = vec![0u8; 64 * 1024];
        match bytes.read(&mut buf).await {
            Ok(0) => match sender.ended().await {
                Ok(()) => None,
                Err(e) => Some((Err(std::io::Error::other(e.to_string())), None)),
            },
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(Frame::data(Bytes::from(buf))), Some((bytes, sender))))
            }
            Err(e) => Some((Err(e), None)),
        }
    });
    let mut r = Response::new(StreamBody::new(stream).boxed_unsync());
    let (kind, name) =
        if found.directory { ("application/x-tar", format!("{}.tar", found.name)) } else { ("application/octet-stream", found.name.clone()) };
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", header_name(&name))) {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    if let Some(size) = found.size {
        r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    }
    Ok(r)
}

/// The request's body becomes a file in a directory on the machine a pane
/// is on. It is not kept here on the way: as much as the other end takes.
async fn upload(st: &State, pane: crate::proto::PaneId, req: Request<Incoming>) -> Reply {
    let query = req.uri().query().unwrap_or("").to_string();
    let Some(name) = query_value(&query, "name").filter(|n| name_ok(n)) else { return refuse(StatusCode::BAD_REQUEST, msg!("web.bad_request")) };
    let end = place(st, pane, &query_value(&query, "path").unwrap_or_default()).await?;
    let total = header_str(&req, header::CONTENT_LENGTH).and_then(|l| l.parse().ok());
    let opts = crate::transfer::Opts { force: query_value(&query, "force").as_deref() == Some("1"), ..Default::default() };
    let (mut pipe, bytes) = tokio::io::duplex(64 * 1024);
    let mut body = req.into_body();
    let feed = tokio::spawn(async move {
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| anyhow!(msg!("web.upload_cut")))?;
            if let Ok(data) = frame.into_data() {
                pipe.write_all(&data).await?;
            }
        }
        pipe.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    });
    let sent = async { feed.await.map_err(|_| anyhow!(msg!("web.upload_cut")))? };
    match crate::transfer::put(bytes, sent, &name, total, &end, &opts, &mut |_, _, _| {}).await {
        Ok((bytes, to)) => Ok(json_reply(StatusCode::OK, &json!({ "to": to, "bytes": bytes }))),
        Err(e) if e.is::<crate::transfer::Exists>() => refuse(StatusCode::CONFLICT, e.to_string()),
        Err(e) => Err(bad(e)),
    }
}

async fn handle(st: Arc<State>, from: IpAddr, req: Request<Incoming>) -> Response<Body> {
    let mut r = match route(&st, from, req).await {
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
fn upgrade(st: &Arc<State>, from: IpAddr, req: Request<Incoming>) -> Reply {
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
        terminal(&st, from, ws, &query).await;
    });
    let mut r = Response::new(whole(Bytes::new()));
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
        // The page does not know which key it is: it may have been changed
        // in this client since the page was loaded.
        "prefix" => Some(In::Prefix),
        _ => None,
    }
}

/// One terminal: the client, with the WebSocket as its keys and screen.
async fn terminal<S>(st: &State, from: IpAddr, ws: WebSocketStream<S>, query: &str)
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
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(t.as_str())
            .ok()
            .filter(|v| v["type"] == "auth")
            .and_then(|v| st.knows(v["session"].as_str().unwrap_or(""), from)),
        _ => None,
    };
    let signed_out = |text: String| Message::text(json!({ "type": "bye", "text": text, "signed_out": true }).to_string());
    let Some((until, mut alive)) = known else {
        let _ = out_tx.try_send(signed_out(msg!("web.needs_login")));
        drop(out_tx);
        let _ = writer.await;
        return;
    };
    // The terminal ends with the sign-in: when its time is up, or when it
    // is ended or traded for a new one.
    let over = async {
        let time_up = async {
            match until {
                Some(until) => tokio::time::sleep(Duration::from_secs(until.saturating_sub(now()))).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = time_up => {}
            _ = async { while alive.changed().await.is_ok() {} } => {}
        }
    };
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
                // The page has nothing of the settings but what is drawn.
                Out::Config(_) => return Ok(()),
                Out::Bytes(bytes) => Message::binary(bytes),
                Out::Copy(text) => Message::text(json!({ "type": "copy", "text": text }).to_string()),
                Out::View(view) => Message::text(json!({ "type": "view", "view": view }).to_string()),
            };
            page.try_send(m).map_err(|_| anyhow!("{}", msg!("web.slow_page")))
        };
        // The page has its own start page for what the welcome screen offers.
        // Not a client that may start or steer this very server.
        let opts = Opts { kitty: false, welcome: false, hints, summary: true, rows, cols, session, web: None, server: st.server.clone() };
        client::drive(&cfg, stream, in_rx, &mut sink, opts).await
    };
    let last = tokio::select! {
        bye = run => Message::text(json!({ "type": "bye", "text": bye.unwrap_or_else(|e| e.to_string()) }).to_string()),
        _ = over => signed_out(msg!("web.signed_out")),
    };
    let _ = out_tx.try_send(last);
    drop(out_tx);
    let _ = writer.await;
}

/// Where the running `peermux web` takes requests from `peermux web
/// --sessions` and the like: a socket beside the server's, for the user
/// alone.
fn admin_path(server: &str) -> Result<PathBuf> {
    Ok(socket_path(server)?.with_extension("web.sock"))
}

/// One request of those: a line of JSON in, a line out.
fn admin_answer(st: &State, ask: &Value) -> Value {
    match ask["op"].as_str() {
        Some("sessions") => {
            let sessions = st.sessions.lock().unwrap();
            let now = now();
            // Never the ids: they are what signing in gives.
            let list: Vec<Value> = sessions
                .iter()
                .filter(|s| s.until.is_none_or(|until| now < until))
                .map(|s| json!({ "n": s.n, "address": s.addr.to_string(), "browser": s.agent, "since": s.since, "until": s.until }))
                .collect();
            json!({ "sessions": list })
        }
        Some("sign_out") => json!({ "ended": st.sign_out(ask["n"].as_u64()) }),
        Some("new_passphrase") => {
            let _one = st.signing.lock().unwrap();
            match new_pass(&st.server, st.words) {
                Ok(pass) => {
                    st.show(&pass);
                    json!({ "ended": st.sign_out(None) })
                }
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        Some("status") => {
            let now = now();
            let browsers = st.sessions.lock().unwrap().iter().filter(|s| s.until.is_none_or(|until| now < until)).count();
            json!({ "addr": st.addr.to_string(), "exposed": !st.addr.ip().is_loopback(), "background": st.background, "browsers": browsers })
        }
        // `background_only`: the peermux server ending takes with it only
        // what was started from inside it.
        Some("stop") if ask["background_only"] == true && !st.background => json!({ "stopped": false }),
        Some("stop") => {
            st.stopping.store(true, std::sync::atomic::Ordering::SeqCst);
            json!({ "stopped": true })
        }
        _ => json!({ "error": msg!("web.bad_request") }),
    }
}

async fn admin_serve(st: Arc<State>, listener: tokio::net::UnixListener) {
    while let Ok((stream, _)) = listener.accept().await {
        let st = st.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = stream.into_split();
            let mut line = String::new();
            let read = tokio::io::BufReader::new(tokio::io::AsyncReadExt::take(rd, BODY_MAX as u64)).read_line(&mut line).await;
            if read.is_ok() {
                let answer = admin_answer(&st, &serde_json::from_str(&line).unwrap_or(Value::Null));
                let _ = wr.write_all(format!("{answer}\n").as_bytes()).await;
                let _ = wr.shutdown().await;
            }
            // Only now: the one who asked has the answer.
            if st.stopping.load(std::sync::atomic::Ordering::SeqCst) {
                st.stop.notify_one();
            }
        });
    }
}

/// Ask the running `peermux web`; None if there is none.
async fn admin_ask(server: &str, ask: Value) -> Result<Option<Value>> {
    let Ok(mut stream) = tokio::net::UnixStream::connect(admin_path(server)?).await else { return Ok(None) };
    stream.write_all(format!("{ask}\n").as_bytes()).await?;
    let mut line = String::new();
    tokio::io::BufReader::new(&mut stream).read_line(&mut line).await?;
    Ok(Some(serde_json::from_str(&line)?))
}

/// What `peermux web` does besides serving.
pub enum Admin {
    /// Print the passphrase, alone on its line: a script can take it as
    /// it is. With `until`, a second line says how long it is still valid.
    Show { until: bool },
    /// Make a new one and end every sign-in.
    Renew,
    /// List who is signed in.
    Sessions,
    /// End a sign-in, or all.
    SignOut(String),
    /// Stop the running one.
    Stop,
}

/// The running `peermux web`, as the panel inside peermux shows it.
#[derive(Debug, PartialEq, Clone)]
pub struct Running {
    pub addr: String,
    /// Other machines can reach it.
    pub exposed: bool,
    /// Started from inside peermux.
    pub background: bool,
    /// How many browsers are signed in.
    pub browsers: u64,
    /// The passphrase a browser can sign in with now.
    pub words: String,
    /// Until when that one is valid: seconds since 1970.
    pub until: Option<u64>,
}

/// What there is to say of `peermux web` for this server.
#[derive(Debug, PartialEq, Clone)]
pub enum Standing {
    /// Not running: where it would listen, and whether other machines
    /// could reach it there.
    Off {
        addr: String,
        exposed: bool,
    },
    On(Running),
}

pub async fn standing(server: &str) -> Result<Standing> {
    let cfg = Config::load()?;
    let Some(answer) = admin_ask(server, json!({ "op": "status" })).await? else {
        let exposed = cfg.web.listen.parse::<SocketAddr>().map_or(true, |a| !a.ip().is_loopback());
        return Ok(Standing::Off { addr: cfg.web.listen.clone(), exposed });
    };
    let life = life(&cfg);
    let pass = current_pass(server, cfg.web.passphrase_words, life)?;
    Ok(Standing::On(Running {
        addr: answer["addr"].as_str().unwrap_or("").to_string(),
        exposed: answer["exposed"].as_bool().unwrap_or(true),
        background: answer["background"].as_bool().unwrap_or(false),
        browsers: answer["browsers"].as_u64().unwrap_or(0),
        until: pass.until(life),
        words: pass.words,
    }))
}

/// Where a `peermux web` started in the background says why it could not
/// start. For the user alone, and never the passphrase: in the background
/// that is not printed.
fn log_path(server: &str) -> Result<PathBuf> {
    socket_path(server)?;
    Ok(crate::config::state_dir()?.join(format!("web-{server}.log")))
}

/// Start `peermux web` in the background, as the `[web]` settings have it.
/// On an address other machines can reach only if `exposed_ok`.
pub async fn start(server: &str, exposed_ok: bool) -> Result<()> {
    if admin_ask(server, json!({ "op": "status" })).await?.is_some() {
        fail!("web.already", name = server);
    }
    let cfg = Config::load()?;
    let Ok(addr) = cfg.web.listen.parse::<SocketAddr>() else { fail!("web.bad_listen", value = &cfg.web.listen) };
    if !addr.ip().is_loopback() && !exposed_ok {
        fail!("web.exposed_unconfirmed", addr = addr.to_string());
    }
    let log = log_path(server)?;
    let _ = std::fs::remove_file(&log);
    crate::util::spawn_detached(&["-L", server, "web", "--background"], Some(&log))?;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(75)).await;
        if admin_ask(server, json!({ "op": "status" })).await?.is_some() {
            return Ok(());
        }
    }
    // Why not, in its own words.
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    match said.lines().rev().find(|l| !l.trim().is_empty()) {
        Some(why) => anyhow::bail!("{}", why.trim().chars().filter(|c| !c.is_control()).take(200).collect::<String>()),
        None => fail!("web.no_start"),
    }
}

/// Stop the running one; false if there was none.
pub async fn stop(server: &str) -> Result<bool> {
    Ok(admin_ask(server, json!({ "op": "stop" })).await?.is_some())
}

/// A new passphrase from the running one, which signs every browser out.
pub async fn renew(server: &str) -> Result<()> {
    match admin_ask(server, json!({ "op": "new_passphrase" })).await? {
        None => fail!("web.not_running"),
        Some(answer) => match answer["error"].as_str() {
            Some(e) => anyhow::bail!("{e}"),
            None => Ok(()),
        },
    }
}

/// The peermux server whose socket this is has ended: a `peermux web`
/// started from inside it ends too. Not async, and never long: it is
/// called on the way out.
pub fn stop_background(socket: &std::path::Path) {
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket.with_extension("web.sock")) else { return };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    if stream.write_all(format!("{}\n", json!({ "op": "stop", "background_only": true })).as_bytes()).is_ok() {
        let _ = stream.read(&mut [0u8; 64]);
    }
}

pub async fn admin(server: &str, what: Admin) -> Result<()> {
    let cfg = Config::load()?;
    let life = life(&cfg);
    let ended = |answer: Option<Value>| answer.map_or(0, |a| a["ended"].as_u64().unwrap_or(0));
    match what {
        Admin::Show { until } => {
            let pass = current_pass(server, cfg.web.passphrase_words, life)?;
            println!("{}", pass.words);
            if until {
                match pass.until(life) {
                    Some(at) => println!("{}", left(at)),
                    None => println!("{}", msg!("web.passphrase_never")),
                }
            }
        }
        Admin::Renew => {
            // The running one makes it, between two sign-ins and not during
            // one; with none running there is nobody to wait for.
            let (pass, n) = match admin_ask(server, json!({ "op": "new_passphrase" })).await? {
                Some(answer) => {
                    if let Some(e) = answer["error"].as_str() {
                        anyhow::bail!("{e}");
                    }
                    let Some(pass) = read_pass(server) else { fail!("web.bad_request") };
                    (pass, ended(Some(answer)))
                }
                None => (new_pass(server, cfg.web.passphrase_words)?, 0),
            };
            println!("{}", pass_line(&pass, life));
            println!("{}", msg!("web.signed_out_count", count = n));
        }
        Admin::Sessions => {
            let Some(answer) = admin_ask(server, json!({ "op": "sessions" })).await? else { fail!("web.not_running") };
            let list = answer["sessions"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("{}", msg!("web.nobody"));
            }
            for s in list {
                let text = |k: &str| s[k].as_str().unwrap_or("").to_string();
                let until = s["until"].as_u64().map_or_else(|| "-".to_string(), clock);
                let since = clock(s["since"].as_u64().unwrap_or(0));
                println!(
                    "{}",
                    msg!(
                        "web.session_line",
                        n = s["n"].as_u64().unwrap_or(0),
                        addr = text("address"),
                        since = since,
                        until = until,
                        browser = text("browser")
                    )
                );
            }
        }
        Admin::SignOut(which) => {
            let n = match which.as_str() {
                "all" => None,
                n => match n.parse::<u64>() {
                    Ok(n) => Some(n),
                    Err(_) => fail!("web.bad_sign_out", value = &which),
                },
            };
            let Some(answer) = admin_ask(server, json!({ "op": "sign_out", "n": n })).await? else { fail!("web.not_running") };
            println!("{}", msg!("web.signed_out_count", count = ended(Some(answer))));
        }
        Admin::Stop => {
            if !stop(server).await? {
                fail!("web.not_running");
            }
            println!("{}", msg!("web.stopped"));
        }
    }
    Ok(())
}

/// `peermux web`
pub async fn serve(server: &str, listen: Option<String>, background: bool) -> Result<()> {
    let cfg = Config::load()?;
    let want = listen.unwrap_or_else(|| cfg.web.listen.clone());
    let Ok(addr) = want.parse::<SocketAddr>() else { fail!("web.bad_listen", value = &want) };
    let life = life(&cfg);
    let pass = current_pass(server, cfg.web.passphrase_words, life)?;
    // One per server name: the other would not hear of sign-outs.
    let admin = admin_path(server)?;
    if tokio::net::UnixStream::connect(&admin).await.is_ok() {
        fail!("web.already", name = server);
    }
    let _ = std::fs::remove_file(&admin);
    let admin_listener = tokio::net::UnixListener::bind(&admin).with_context(|| msg!("io.creating", path = admin.display()))?;
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| msg!("web.cannot_listen", addr = addr.to_string()))?;
    let addr = listener.local_addr()?;
    let st = Arc::new(State {
        server: server.to_string(),
        names: allowed_names(&addr, &cfg.web.hosts),
        words: cfg.web.passphrase_words,
        life,
        sessions: Mutex::default(),
        tickets: Mutex::default(),
        next: Mutex::default(),
        fails: Mutex::default(),
        shown: Mutex::default(),
        signing: Mutex::default(),
        addr,
        background,
        stopping: Default::default(),
        stop: tokio::sync::Notify::new(),
    });
    if !background {
        println!("{}", msg!("web.link", link = format!("http://{addr}/")));
    }
    st.show(&pass);
    if !addr.ip().is_loopback() {
        eprintln!("{}", msg!("web.exposed", names = st.names.join(", ")));
    }
    tokio::spawn(admin_serve(st.clone(), admin_listener));
    // A passphrase whose time is up is replaced, and one that another
    // `peermux web --new-passphrase` made is noticed: both are shown.
    let watch = st.clone();
    tokio::spawn(async move {
        let every = Duration::from_secs(watch.life.map_or(30, |l| (l / 4).clamp(1, 30)));
        loop {
            tokio::time::sleep(every).await;
            let _one = watch.signing.lock().unwrap();
            if let Ok(pass) = current_pass(&watch.server, watch.words, watch.life) {
                watch.show(&pass);
            }
        }
    });
    let serve = async {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                // Out of descriptors, most likely: let some connections end.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let st = st.clone();
            // One address in one form, however the listener sees it.
            let from = peer.ip().to_canonical();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let st = st.clone();
                    async move { Ok::<_, std::convert::Infallible>(handle(st, from, req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).with_upgrades().await;
            });
        }
    };
    let mut ended = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = serve => {}
        _ = tokio::signal::ctrl_c() => {}
        _ = ended.recv() => {}
        _ = st.stop.notified() => {}
    }
    let _ = std::fs::remove_file(&admin);
    Ok(())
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
        assert_eq!(clock(now()).len(), 16);
        for (secs, said) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (61, "2m"),
            (3600, "1h"),
            (3601, "1h 1m"),
            (86_340, "23h 59m"),
            (86_399, "24h"),
            (86_400, "24h"),
            (90_000, "1d 1h"),
            (172_800, "2d"),
            (200_000, "2d 7h"),
        ] {
            assert_eq!(left_of(secs), said, "{secs}");
        }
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
        assert!(matches!(said(r#"{"type":"prefix"}"#), Some(In::Prefix)));
        for odd in ["", "[]", r#"{"type":"resize"}"#, r#"{"type":"command","text":"a\nb"}"#, r#"{"type":"other"}"#] {
            assert!(said(odd).is_none(), "{odd}");
        }
    }

    fn state(life: Option<u64>) -> State {
        State {
            server: "x".into(),
            names: vec![],
            words: 8,
            life,
            sessions: Mutex::default(),
            tickets: Mutex::default(),
            next: Mutex::default(),
            fails: Mutex::default(),
            shown: Mutex::default(),
            signing: Mutex::default(),
            addr: "127.0.0.1:7717".parse().unwrap(),
            background: false,
            stopping: Default::default(),
            stop: tokio::sync::Notify::new(),
        }
    }

    #[test]
    fn how_it_stands_and_stopping_it() {
        use std::sync::atomic::Ordering;
        let mut st = state(None);
        st.sign_in("127.0.0.1".parse().unwrap(), "a browser".into(), None).unwrap();
        let said = admin_answer(&st, &json!({ "op": "status" }));
        assert_eq!(said, json!({ "addr": "127.0.0.1:7717", "exposed": false, "background": false, "browsers": 1 }));
        // Never who is signed in, nor what signing in gave them.
        assert!(!said.to_string().contains("a browser"));
        // The peermux server ending stops only one started from inside it.
        assert_eq!(admin_answer(&st, &json!({ "op": "stop", "background_only": true })), json!({ "stopped": false }));
        assert!(!st.stopping.load(Ordering::SeqCst));
        st.background = true;
        st.addr = "0.0.0.0:7717".parse().unwrap();
        assert_eq!(admin_answer(&st, &json!({ "op": "status" }))["exposed"], true);
        assert_eq!(admin_answer(&st, &json!({ "op": "stop", "background_only": true })), json!({ "stopped": true }));
        assert!(st.stopping.load(Ordering::SeqCst));
        // Asked by hand, either kind stops.
        let st = state(None);
        assert_eq!(admin_answer(&st, &json!({ "op": "stop" })), json!({ "stopped": true }));
    }

    #[test]
    fn wrong_passphrases_are_counted_by_address() {
        let st = state(None);
        let (a, b): (IpAddr, IpAddr) = ("100.64.0.1".parse().unwrap(), "100.64.0.2".parse().unwrap());
        let t = Instant::now();
        // Each try counts from when it is made; a right one is taken back.
        assert!((0..FAILS_EACH).all(|_| st.may_try(t, a)) && !st.may_try(t, a));
        st.was_right(t, a);
        assert!(st.may_try(t, a));
        // One address guessing does not keep another out...
        assert!(!st.may_try(t + Duration::from_secs(1), a) && st.may_try(t + Duration::from_secs(1), b));
        // ...until there are too many from everywhere.
        for i in 0..FAILS_MAX {
            st.fails.lock().unwrap().push_back((t + Duration::from_secs(1), format!("100.64.1.{i}").parse().unwrap()));
        }
        assert!(!st.may_try(t + Duration::from_secs(2), b));
        // A minute on, all of it is forgotten.
        assert!(st.may_try(t + Duration::from_secs(1) + FAILS_WINDOW, a) && st.fails.lock().unwrap().len() == 1);
    }

    #[test]
    fn passphrases() {
        let list = &crate::wordlist::WORDS;
        let mut sorted = list.to_vec();
        sorted.dedup();
        assert_eq!(sorted.len(), 7776);
        assert!(list.iter().all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')));
        let p = generate(8).unwrap();
        assert_eq!(p.split(' ').count(), 8);
        assert!(p.split(' ').all(|w| list.contains(&w)) && p != generate(8).unwrap());
        assert!(generate(3).is_err() && generate(13).is_err() && generate(4).is_ok() && generate(12).is_ok());
        // However it is typed.
        assert_eq!(letters("Yo-Yo  t-shirt\tABACUS\n"), "yoyotshirtabacus");
        assert!(same(&letters("drop-down felt-tip"), &letters("DropDown-FeltTip")));
        assert_eq!(letters("12 34 !"), "");
    }

    #[test]
    fn sign_ins_run_out_and_belong_to_an_address() {
        let (a, b): (IpAddr, IpAddr) = ("100.64.0.1".parse().unwrap(), "100.64.0.2".parse().unwrap());
        let st = state(Some(7200));
        assert!(st.knows(&random_hex().unwrap(), a).is_none() && st.knows("", a).is_none());
        let (id, until) = st.sign_in(a, "browser".into(), None).unwrap();
        assert!(until.is_some_and(|u| u > now() + 7000));
        assert!(st.knows(&id, a).is_some());
        // The id alone, from somewhere else, is nothing.
        assert!(st.knows(&id, b).is_none());
        // Renewing gives a new id and retires the old one, under the same number.
        let (alive, n) = (st.knows(&id, a).unwrap().1, st.sessions.lock().unwrap()[0].n);
        let (new, _) = st.sign_in(a, "browser".into(), Some(&id)).unwrap();
        assert!(st.knows(&id, a).is_none() && st.knows(&new, a).is_some());
        assert_eq!(st.sessions.lock().unwrap().iter().map(|s| s.n).collect::<Vec<_>>(), [n]);
        assert!(alive.has_changed().is_err(), "what hung on the old sign-in was not told");
        // Its time up, it is gone.
        st.sessions.lock().unwrap()[0].until = Some(now() - 1);
        assert!(st.knows(&new, a).is_none() && st.sessions.lock().unwrap().is_empty());
        // Ending them: one, all.
        let (one, _) = st.sign_in(a, String::new(), None).unwrap();
        let (two, _) = st.sign_in(b, String::new(), None).unwrap();
        let first = st.sessions.lock().unwrap()[0].n;
        assert_eq!(st.sign_out(Some(first)), 1);
        assert!(st.knows(&one, a).is_none() && st.knows(&two, b).is_some());
        assert_eq!((st.sign_out(Some(999)), st.sign_out(None)), (0, 1));
        // Renewal: in the last hour, or the last half of a short life.
        assert_eq!((renew_from(100_000, 86_400), renew_from(100_000, 600)), (96_400, 99_700));
    }
}
