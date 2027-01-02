//! The terminal client: draws the server's view and turns keys into input
//! or commands. This is the only place key bindings are interpreted.

use crate::command::Command;
use crate::config::Config;
use crate::keys::Scanner;
use crate::proto::*;
use crate::route::Route;
use crate::server::socket_path;
use crate::settings::{Line, Settings, Typing};
use crate::ui::{Act, Confirming, Effect, Mode, Ui, WebAsk, WebDo, WebPanel, tab_bar};
use anyhow::{Context, Result, bail};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;
use vt100::MouseProtocolMode;

pub async fn connect(path: &Path, start: Option<&str>) -> Result<UnixStream> {
    if let Ok(s) = UnixStream::connect(path).await {
        return Ok(s);
    }
    let Some(name) = start else { fail!("client.no_server", path = path.display()) };
    crate::util::spawn_detached(&["-L", name, "server"], Some(&path.with_extension("log")))?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(s) = UnixStream::connect(path).await {
            return Ok(s);
        }
    }
    fail!("client.server_not_started", log = path.with_extension("log").display())
}

/// What the terminal peermux was started in says about itself.
#[derive(Default, Clone, Copy)]
pub struct TermInfo {
    /// It is a peermux pane.
    pub peermux: bool,
    /// It speaks the kitty keyboard protocol.
    pub kitty: bool,
}

/// Ask the terminal who it is. XTVERSION travels through any number of ssh
/// hops, so a peermux pane is recognised without any environment; the DA1
/// query at the end is answered by every terminal and ends the wait.
pub fn probe_terminal() -> TermInfo {
    let mut info = TermInfo { peermux: std::env::var_os("PEERMUX").is_some(), kitty: false };
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return info;
    }
    if crossterm::terminal::enable_raw_mode().is_err() {
        return info;
    }
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[>q\x1b[?u\x1b[c");
    let _ = out.flush();
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(1000);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as i32;
        let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        if left == 0 || unsafe { libc::poll(&mut fd, 1, left) } <= 0 {
            break;
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
        if terminal_answers(&got).2 {
            break;
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
    let (peermux, kitty, _) = terminal_answers(&got);
    info.peermux |= peermux;
    info.kitty = kitty;
    info
}

/// (is peermux, speaks kitty, the DA1 answer has arrived)
fn terminal_answers(got: &[u8]) -> (bool, bool, bool) {
    let peermux = got.windows(9).any(|w| w == b">|peermux");
    let (mut kitty, mut done) = (false, false);
    // Answers of the form ESC [ ? digits… (u | c)
    let mut i = 0;
    while let Some(at) = got[i..].windows(3).position(|w| w == b"\x1b[?") {
        let rest = &got[i + at + 3..];
        let n = rest.iter().take_while(|b| b.is_ascii_digit() || **b == b';').count();
        match rest.get(n) {
            Some(b'u') => kitty = true,
            Some(b'c') => done = true,
            _ => {}
        }
        i += at + 3;
    }
    (peermux, kitty, done)
}

/// `peermux open <target>`: from inside a pane, ask the peermux that owns the
/// pane; otherwise open it in the local server and attach.
pub async fn open(name: &str, target: &str, absolute: bool) -> Result<()> {
    // A target with an alias in it is for the peermux that owns the
    // aliases to work out: here it may be another machine's.
    let label = if target.contains(crate::alias::MARK) { target.trim().to_string() } else { Route::parse(target)?.label() };
    if let Some(sock) = std::env::var_os("PEERMUX") {
        let from_pane = std::env::var("PEERMUX_PANE").ok().and_then(|p| p.parse().ok());
        let mut s = connect(Path::new(&sock), None).await?;
        println!("{}", msg!("client.opened", target = open_on(&mut s, target, !absolute, from_pane).await?));
        return Ok(());
    }
    let info = probe_terminal();
    if info.peermux {
        // Asked through the terminal, an alias is refused: the request
        // could have come from any host.
        if target.contains(crate::alias::MARK) {
            fail!("alias.not_by_request");
        }
        let mode = if absolute { "abs" } else { "rel" };
        print!("\x1b]{};open;{};{}\x07", crate::term::OSC, mode, target);
        std::io::stdout().flush()?;
        println!("{}", msg!("client.asked_open", target = label));
        return Ok(());
    }
    let path = socket_path(name)?;
    let mut s = connect(&path, Some(name)).await?;
    open_on(&mut s, target, false, None).await?;
    drop(s);
    attach_with(name, SessionReq::Default, info, false).await
}

async fn open_on(s: &mut UnixStream, target: &str, relative: bool, from_pane: Option<PaneId>) -> Result<String> {
    write_frame(s, &C2S::Open { proto: PROTO_VERSION, target: target.into(), relative, from_pane }).await?;
    match read_frame::<_, S2C>(s).await? {
        Some(S2C::OpenResult(Ok(label))) => Ok(label),
        Some(S2C::OpenResult(Err(e))) => bail!("{e}"),
        _ => fail!("client.unexpected_answer"),
    }
}

pub async fn restart_server(name: &str) -> Result<()> {
    let mut s = connect(&socket_path(name)?, None).await?;
    write_frame(&mut s, &C2S::RestartServer { proto: PROTO_VERSION }).await?;
    // It says that it does, and then goes: the next one is started by it
    // as it goes. One from before it knew how says nothing and hangs up.
    let mut said = false;
    while let Ok(Some(m)) = read_frame::<_, S2C>(&mut s).await {
        said |= m == S2C::Restart;
    }
    if !said {
        fail!("ui.old_server_restart");
    }
    Ok(())
}

/// `peermux reload-config` and `load-config`: the running server reads its
/// settings again, from this file if one is named.
pub async fn config(name: &str, load: Option<Option<String>>) -> Result<()> {
    let path = socket_path(name)?;
    let Ok(mut s) = UnixStream::connect(&path).await else { fail!("client.no_server", path = path.display()) };
    write_frame(&mut s, &C2S::Config { proto: PROTO_VERSION, load }).await?;
    // One from before it knew how says nothing and hangs up.
    match read_frame::<_, S2C>(&mut s).await {
        Ok(Some(S2C::Controlled(Ok(_)))) => Ok(()),
        Ok(Some(S2C::Controlled(Err(e)))) => anyhow::bail!("{e}"),
        _ => fail!("ui.old_server"),
    }
}

/// A path as the user wrote it, from the root: the server is somewhere
/// else than where it was typed.
pub fn full_path(typed: &str) -> String {
    let path = match (typed.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(typed),
    };
    std::path::absolute(&path).unwrap_or(path).to_string_lossy().into_owned()
}

/// The server that takes the place of one that said it starts again, once
/// it is there: attached to as the session this client was in.
async fn reattach(opts: &Opts, rows: u16, cols: u16, session: &str) -> Option<(tokio::net::unix::OwnedWriteHalf, mpsc::UnboundedReceiver<S2C>)> {
    let path = socket_path(&opts.server).ok()?;
    for tries in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        // It starts its successor itself. If none shows, this client does.
        let stream = match UnixStream::connect(&path).await {
            Ok(s) => s,
            Err(_) if tries == 60 => connect(&path, Some(&opts.server)).await.ok()?,
            Err(_) => continue,
        };
        let (mut rd, mut wr) = stream.into_split();
        let session = if session.is_empty() { SessionReq::Default } else { SessionReq::Named(session.to_string()) };
        let hello = C2S::Hello { proto: PROTO_VERSION, rows: server_rows(opts.hints, rows), cols, kitty: opts.kitty, session };
        write_frame(&mut wr, &hello).await.ok()?;
        let (tx, rx) = mpsc::unbounded_channel::<S2C>();
        tokio::spawn(async move {
            while let Ok(Some(m)) = read_frame::<_, S2C>(&mut rd).await {
                if tx.send(m).is_err() {
                    break;
                }
            }
        });
        return Some((wr, rx));
    }
    None
}

pub async fn kill_server(name: &str) -> Result<()> {
    let mut s = connect(&socket_path(name)?, None).await?;
    write_frame(&mut s, &C2S::KillServer { proto: PROTO_VERSION }).await
}

pub async fn list(name: &str) -> Result<()> {
    let mut s = connect(&socket_path(name)?, None).await?;
    write_frame(&mut s, &C2S::List { proto: PROTO_VERSION }).await?;
    match read_frame::<_, S2C>(&mut s).await? {
        Some(S2C::Sessions(lines)) => lines.iter().for_each(|l| println!("{l}")),
        _ => fail!("client.unexpected_answer"),
    }
    Ok(())
}

/// What the outer terminal has been told to do on behalf of the focused pane.
#[derive(PartialEq, Clone, Copy)]
struct Outer {
    app_cursor: bool,
    app_keypad: bool,
    paste: bool,
    mouse: MouseProtocolMode,
    kitty: u8,
}

const OUTER_OFF: Outer = Outer { app_cursor: false, app_keypad: false, paste: false, mouse: MouseProtocolMode::None, kitty: 0 };

impl Outer {
    fn wanted(ui: &Ui, kitty_ok: bool) -> Outer {
        let mut want = match (ui.focused_screen(), &ui.mode) {
            (Some(s), Mode::Normal | Mode::Prefix | Mode::Repeat) => Outer {
                app_cursor: s.application_cursor(),
                app_keypad: s.application_keypad(),
                paste: s.bracketed_paste(),
                mouse: s.mouse_protocol_mode(),
                kitty: 0,
            },
            _ => OUTER_OFF,
        };
        // Always: what is pasted comes marked, so it is never read as
        // keys. The pane sees the markers only if it asked for them.
        want.paste = true;
        // With the mouse on, dragging is peermux's own: motion while a
        // button is down is always asked for.
        if ui.mouse_on && matches!(want.mouse, MouseProtocolMode::None | MouseProtocolMode::Press | MouseProtocolMode::PressRelease) {
            want.mouse = MouseProtocolMode::ButtonMotion;
        }
        // Only while keys go straight to the pane: peermux's own modes read
        // keys in the plain encoding.
        if kitty_ok && ui.mode == Mode::Normal {
            want.kitty = ui.focused_kitty();
        }
        want
    }

    fn switch(self, to: Outer, out: &mut Vec<u8>) {
        if self.app_cursor != to.app_cursor {
            out.extend_from_slice(if to.app_cursor { b"\x1b[?1h" } else { b"\x1b[?1l" });
        }
        if self.app_keypad != to.app_keypad {
            out.extend_from_slice(if to.app_keypad { b"\x1b=" } else { b"\x1b>" });
        }
        if self.paste != to.paste {
            out.extend_from_slice(if to.paste { b"\x1b[?2004h" } else { b"\x1b[?2004l" });
        }
        if self.mouse != to.mouse {
            out.extend_from_slice(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l");
            match to.mouse {
                MouseProtocolMode::None => out.extend_from_slice(b"\x1b[?1006l"),
                MouseProtocolMode::Press | MouseProtocolMode::PressRelease => out.extend_from_slice(b"\x1b[?1000h\x1b[?1006h"),
                MouseProtocolMode::ButtonMotion => out.extend_from_slice(b"\x1b[?1002h\x1b[?1006h"),
                MouseProtocolMode::AnyMotion => out.extend_from_slice(b"\x1b[?1003h\x1b[?1006h"),
            }
        }
        if self.kitty != to.kitty {
            out.extend_from_slice(format!("\x1b[={};1u", to.kitty).as_bytes());
        }
    }
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Put text on the clipboard: through the terminal (OSC 52), and through the
/// configured command if there is one.
fn copy_out(cfg: &Config, text: String) -> Result<()> {
    let mut out = std::io::stdout();
    out.write_all(format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).as_bytes())?;
    out.flush()?;
    if let Some(cmd) = cfg.copy_command.clone().filter(|c| !c.trim().is_empty()) {
        std::thread::spawn(move || {
            let child = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let _ = child.wait();
            }
        });
    }
    Ok(())
}

pub async fn attach(name: &str, nest: bool, session: SessionReq) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        fail!("client.needs_terminal");
    }
    let info = probe_terminal();
    if !nest && info.peermux {
        fail!("client.already_pane");
    }
    // The welcome screen is for a plain start, not for a named session.
    let welcome = matches!(session, SessionReq::Default);
    attach_with(name, session, info, welcome).await
}

/// The rows the server lays panes and its bar out in: all but the hints bar.
fn server_rows(hints: bool, rows: u16) -> u16 {
    if hints && rows >= 4 { rows - 1 } else { rows }
}

/// What reaches the client from its own side: the terminal, or a browser.
pub enum In {
    /// Keys, mouse and paste, as a terminal sends them.
    Bytes(Vec<u8>),
    /// The screen has this size now.
    Resize { rows: u16, cols: u16 },
    /// A command, as typed at the command prompt.
    Command(String),
    /// The prefix key, whichever it is now.
    Prefix,
}

/// What the client has for its own side.
pub enum Out {
    /// For the screen.
    Bytes(Vec<u8>),
    /// For the clipboard.
    Copy(String),
    /// Which session and tabs there are now, when asked for.
    View(serde_json::Value),
    /// The settings were read again: these are they.
    Config(Box<Config>),
}

pub struct Opts {
    /// The screen speaks the kitty keyboard protocol.
    pub kitty: bool,
    /// Start on the welcome screen.
    pub welcome: bool,
    /// Draw the hints bar.
    pub hints: bool,
    /// Say which session and tabs there are whenever that changes.
    pub summary: bool,
    pub rows: u16,
    pub cols: u16,
    pub session: SessionReq,
    /// The server's name, for a client that may start and steer `peermux
    /// web` for it: one at a terminal of this machine. None for the web
    /// page's own clients, over SSH, and inside a pane.
    pub web: Option<String>,
    /// The server's name, for looking up where a pane is.
    pub server: String,
}

/// News of a copy asked for in this client.
enum XferNews {
    At(String, u64, Option<u64>),
    Done(Result<String, String>),
}

/// Where a download goes when it is not said: the user's downloads, if
/// they have such a directory.
fn downloads() -> String {
    let there = std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Downloads")).is_some_and(|d| d.is_dir());
    if there { "~/Downloads".into() } else { "~".into() }
}

/// Copy between this machine and a pane's host, saying how far it is.
async fn transfer(server: String, x: crate::ui::Xfer, news: mpsc::UnboundedSender<XferNews>) {
    use crate::transfer::{Endpoint, Opts, copy, size};
    let said = news.clone();
    let mut last = std::time::Instant::now() - Duration::from_secs(1);
    let mut progress = move |name: &str, done: u64, total: Option<u64>| {
        if last.elapsed() >= Duration::from_millis(200) || total == Some(done) {
            last = std::time::Instant::now();
            let _ = said.send(XferNews::At(name.to_string(), done, total));
        }
    };
    let result = async {
        let tree = crate::control::tree(&server).await?;
        let pane = tree.iter().flat_map(|s| &s.windows).flat_map(|w| &w.panes).find(|p| p.id == x.pane);
        let Some(route) = pane.map(|p| crate::route::Route(p.route.clone())).filter(|r| !r.is_local()) else { fail!("ui.transfer.local") };
        let here = |path: String| Endpoint { route: crate::route::Route::local(), path };
        let there = |path: String| Endpoint { route: route.clone(), path };
        let (from, to) = match x.up {
            true => (here(x.from), there(x.to.unwrap_or_default())),
            false => (there(x.from), here(x.to.unwrap_or_else(downloads))),
        };
        let opts = Opts { recursive: x.recursive, force: x.force, ..Default::default() };
        let copied = copy(&[from], &to, &opts, &mut progress).await?;
        let done = copied.first().ok_or_else(|| err!("cp.usage"))?;
        Ok(msg!("ui.transfer.done", to = &done.to, size = size(done.bytes)))
    }
    .await;
    let _ = news.send(XferNews::Done(result.map_err(|e: anyhow::Error| e.to_string())));
}

/// Do what the panel asked of `peermux web`, and say how it stands then.
async fn web_do(server: &str, did: WebDo) -> Result<crate::web::Standing, String> {
    let done = match did {
        WebDo::Look => Ok(()),
        WebDo::Start { exposed_ok } => crate::web::start(server, exposed_ok).await,
        WebDo::Stop => crate::web::stop(server).await.map(|_| ()),
        WebDo::Renew => crate::web::renew(server).await,
    };
    match done {
        Ok(()) => crate::web::standing(server).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Where ratatui draws: memory, handed on after each frame.
#[derive(Clone, Default)]
struct Frame(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for Frame {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The keys a line of text offers, as `x: what · y: what`, made to take a
/// click: each from its key to the end of what it does.
fn key_zones(ui: &Ui, line: &str, x: u16, y: u16) {
    let key = |name: &str| match name {
        "Esc" => Some(b"\x1b".to_vec()),
        "Enter" => Some(b"\r".to_vec()),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => Some(k.as_bytes().to_vec()),
        _ => None,
    };
    let mut col = x;
    for part in line.split(" · ") {
        let width = part.width() as u16;
        // The last "k: " of the part: what is before it is a sentence.
        let found = part.match_indices(": ").filter_map(|(i, _)| {
            let name = part[..i].rsplit(' ').next().unwrap_or("");
            key(name).map(|bytes| (i - name.len(), bytes))
        });
        if let Some((start, bytes)) = found.last() {
            ui.zone(col + part[..start].width() as u16, col + width, y, Act::Key(bytes));
        }
        col += width + 3;
    }
}

/// Text in lines no wider than `w`, broken between words.
fn wrap(text: &str, w: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let last = lines.last_mut().unwrap();
        if !last.is_empty() && last.width() + 1 + word.width() > w {
            lines.push(word.to_string());
        } else {
            if !last.is_empty() {
                last.push(' ');
            }
            last.push_str(word);
        }
    }
    lines
}

/// The panel for `peermux web`: how it stands, and what the keys do.
fn web_panel(ui: &Ui, panel: &WebPanel, w: u16, body: u16, buf: &mut Buffer) {
    let t = theme(ui);
    use crate::web::Standing;
    let dim = Style::default().fg(t.dim);
    let warn = Style::default().fg(t.warn);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines: Vec<(String, Style)> = Vec::new();
    let mut say = |text: String, style: Style| {
        for line in wrap(&text, (w as usize).saturating_sub(2).max(1)) {
            lines.push((line, style));
        }
    };
    match &panel.standing {
        None => say(msg!("ui.web.looking"), dim),
        Some(Standing::Off { addr, exposed }) => {
            say(msg!("ui.web.off", addr = addr), Style::default());
            if *exposed {
                say(String::new(), dim);
                say(msg!("ui.web.exposed"), warn);
            }
            say(String::new(), dim);
            say(msg!("ui.web.keys_off"), dim);
        }
        Some(Standing::On(r)) => {
            say(msg!("ui.web.on", link = format!("http://{}/", r.addr)), bold);
            say(if r.background { msg!("ui.web.here") } else { msg!("ui.web.elsewhere") }, dim);
            if r.exposed {
                say(msg!("ui.web.exposed"), warn);
            }
            say(String::new(), dim);
            say(msg!("ui.web.browsers", count = r.browsers), Style::default());
            let life = match &r.until {
                Some(until) => msg!("ui.web.until", left = crate::web::left(*until)),
                None => msg!("ui.web.kept"),
            };
            // The words only when asked for: someone may be looking on.
            let words = if panel.shown { r.words.clone() } else { msg!("ui.web.hidden", count = r.words.split(' ').count()) };
            say(format!("{}: {words}", msg!("ui.web.passphrase")), Style::default());
            say(life, dim);
            say(String::new(), dim);
            say(msg!("ui.web.keys_on"), dim);
        }
    }
    let ask = match (&panel.ask, &panel.standing) {
        (Some(WebAsk::Exposed), _) => Some(msg!("ui.web.ask_exposed")),
        (Some(WebAsk::Renew), _) => Some(msg!("ui.web.ask_renew")),
        (Some(WebAsk::Stop), Some(Standing::On(r))) => Some(msg!("ui.web.ask_stop", count = r.browsers)),
        _ => None,
    };
    if let Some(text) = ask.or_else(|| panel.note.clone()) {
        say(String::new(), dim);
        say(text, warn.add_modifier(Modifier::BOLD));
    }
    put(buf, 0, 0, &format!(" {} ", msg!("ui.web.title")), Style::default().fg(t.accent).add_modifier(Modifier::BOLD));
    for (i, (line, style)) in lines.iter().enumerate().take(body.saturating_sub(2) as usize) {
        put(buf, 1, i as u16 + 2, line, *style);
        key_zones(ui, line, 1, i as u16 + 2);
    }
}

/// Undo what the client asked of the terminal, whatever state it is in.
struct Restore {
    kitty_ok: bool,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let mut out = b"\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l".to_vec();
        if self.kitty_ok {
            // Give back the keyboard mode that was there before us.
            out.extend_from_slice(b"\x1b[=0;1u\x1b[<u");
        }
        out.extend_from_slice(b"\x1b[?25h\x1b[?1049l");
        let _ = std::io::stdout().write_all(&out);
        let _ = std::io::stdout().flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The client in a terminal: its keys in, its screen out.
async fn attach_with(name: &str, session: SessionReq, info: TermInfo, welcome: bool) -> Result<()> {
    let cfg = Config::load()?;
    let stream = connect(&socket_path(name)?, Some(name)).await?;

    crossterm::terminal::enable_raw_mode().context(msg!("client.raw_mode"))?;
    let restore = Restore { kitty_ok: info.kitty };
    std::io::stdout().write_all(if info.kitty { b"\x1b[?1049h\x1b[>u" } else { b"\x1b[?1049h" })?;
    let (cols, rows) = crossterm::terminal::size()?;

    let (in_tx, in_rx) = mpsc::unbounded_channel::<In>();
    let keys = in_tx.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin().lock();
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if keys.send(In::Bytes(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut winch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    // Holds the channel weakly: when the keys end, the client ends.
    let sizes = in_tx.downgrade();
    drop(in_tx);
    tokio::spawn(async move {
        while winch.recv().await.is_some() {
            let (Some(tx), Ok((cols, rows))) = (sizes.upgrade(), crossterm::terminal::size()) else { break };
            if tx.send(In::Resize { rows, cols }).is_err() {
                break;
            }
        }
    });

    let mut now = cfg.clone();
    let mut sink = move |out: Out| -> Result<()> {
        match out {
            Out::Bytes(bytes) => {
                let mut stdout = std::io::stdout();
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            Out::Copy(text) => copy_out(&now, text)?,
            Out::View(_) => {}
            Out::Config(new) => now = *new,
        }
        Ok(())
    };
    // Driven from somewhere else, this client does not get to open a way
    // in from yet another place.
    let far = info.peermux || ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].iter().any(|v| std::env::var_os(v).is_some());
    let web = (!far).then(|| name.to_string());
    let opts = Opts {
        kitty: info.kitty,
        welcome: welcome && cfg.welcome,
        hints: cfg.hints,
        summary: false,
        rows,
        cols,
        session,
        web,
        server: name.to_string(),
    };
    let bye = drive(&cfg, stream, in_rx, &mut sink, opts).await;
    drop(restore);
    println!("{}", bye?);
    Ok(())
}

/// The client itself, wherever its screen is: keys and sizes come in on a
/// channel, what to show goes out through `sink`. Returns its last words.
pub async fn drive(
    cfg: &Config,
    stream: UnixStream,
    mut inputs: mpsc::UnboundedReceiver<In>,
    sink: &mut (dyn FnMut(Out) -> Result<()> + Send),
    mut opts: Opts,
) -> Result<String> {
    let mut cfg = cfg.clone();
    let (mut rd, mut wr) = stream.into_split();
    let frame = Frame::default();
    // A fixed viewport: the size is what we are told, never asked of a tty
    // (there may be none). A new size is a new one of these, on a cleared
    // screen: resizing one in place would ask the tty how large it is.
    let screen = |rows: u16, cols: u16| {
        ratatui::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(frame.clone()),
            ratatui::TerminalOptions { viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, cols, rows)) },
        )
    };
    let mut terminal = screen(opts.rows, opts.cols)?;
    let mut ui = Ui::new(&cfg);
    let hello = C2S::Hello {
        proto: PROTO_VERSION,
        // Less a line or a column of tabs, if they are not on the status line.
        rows: server_rows(opts.hints, ui.lay(opts.rows, opts.cols).0),
        cols: ui.lay(opts.rows, opts.cols).1,
        kitty: opts.kitty,
        session: opts.session.clone(),
    };
    write_frame(&mut wr, &hello).await?;

    let (srv_tx, mut srv_rx) = mpsc::unbounded_channel::<S2C>();
    tokio::spawn(async move {
        while let Ok(Some(m)) = read_frame::<_, S2C>(&mut rd).await {
            if srv_tx.send(m).is_err() {
                break;
            }
        }
    });

    ui.hints_on = opts.hints;
    if opts.welcome {
        ui.hosts = crate::config::ssh_hosts();
        ui.aliases = crate::alias::listed();
        ui.layouts = crate::layouts::list();
        ui.welcome();
    }
    ui.local = opts.web.is_some();
    if let Some(server) = &opts.web {
        // One started earlier from inside peermux may still be running.
        ui.web_result(WebDo::Look, web_do(server, WebDo::Look).await);
    }
    let mut web_tick = tokio::time::interval(Duration::from_secs(2));
    web_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut web_ticks = 0u32;
    let mut outer = OUTER_OFF;
    let mut summary = serde_json::Value::Null;
    let mut scanner = Scanner::default();
    let mut effects = Vec::new();
    let (xfer_tx, mut xfer_rx) = mpsc::unbounded_channel::<XferNews>();
    let mut xfer_up = true;
    let mut repeat_seq = ui.repeat_seq;
    let mut repeat_until = tokio::time::Instant::now();
    let (mut rows, mut cols) = (opts.rows, opts.cols);
    let mut restarting = false;
    let mut bye;
    'main: loop {
        // A lone ESC is the Escape key only if nothing follows it shortly.
        let flush = async { if scanner.pending() { tokio::time::sleep(Duration::from_millis(40)).await } else { std::future::pending().await } };
        tokio::select! {
            input = inputs.recv() => match input {
                None => { bye = msg!("client.bye.input_closed"); break }
                Some(In::Bytes(bytes)) => {
                    scanner.feed(&bytes);
                    while let Some(u) = scanner.next(false) {
                        ui.on_unit(&u, &mut effects);
                    }
                }
                Some(In::Resize { rows: r, cols: c }) => {
                    (rows, cols) = (r, c);
                    terminal = screen(rows, cols)?;
                    // Whatever the screen made of its old contents at its
                    // new size (wrapped, scrolled) goes. Not its history:
                    // in a terminal that is the user's own scrollback.
                    frame.0.lock().unwrap().extend_from_slice(b"\x1b[r\x1b[H\x1b[2J");
                    let (under, beside) = ui.lay(rows, cols);
                    effects.push(Effect::Send(C2S::Resize { rows: server_rows(opts.hints, under), cols: beside }));
                }
                Some(In::Command(cmd)) => ui.run(&cmd, &mut effects),
                Some(In::Prefix) => ui.press_prefix(&mut effects),
            },
            _ = flush => {
                while let Some(u) = scanner.next(true) {
                    ui.on_unit(&u, &mut effects);
                }
            }
            msg = srv_rx.recv() => {
                let Some(msg) = msg else {
                    // It said it would be back: to the one in its place.
                    let next = if restarting { reattach(&opts, rows - ui.top as u16, ui.screen_cols.unwrap_or(cols), &ui.view.session).await } else { None };
                    let Some((w, rx)) = next else { bye = msg!("client.bye.lost_server"); break };
                    (wr, srv_rx, restarting) = (w, rx, false);
                    // A server that has just come up takes its settings
                    // from the usual file, whatever the one before it was
                    // told; and what was saved meanwhile is read now.
                    effects.push(Effect::Config(None));
                    ui.message = Some(msg!("ui.restarted"));
                    // What was typed while there was no server was for
                    // nobody. A new size is one still.
                    let mut size = None;
                    while let Ok(input) = inputs.try_recv() {
                        if let In::Resize { rows: r, cols: c } = input {
                            size = Some((r, c));
                        }
                    }
                    if let Some((r, c)) = size {
                        (rows, cols) = (r, c);
                        terminal = screen(rows, cols)?;
                        frame.0.lock().unwrap().extend_from_slice(b"\x1b[r\x1b[H\x1b[2J");
                        let (under, beside) = ui.lay(rows, cols);
                        effects.push(Effect::Send(C2S::Resize { rows: server_rows(opts.hints, under), cols: beside }));
                    }
                    continue 'main;
                };
                ui.on_server(msg, &mut effects);
                // Draw once for a burst of output.
                for _ in 0..256 {
                    match srv_rx.try_recv() {
                        Ok(m) => ui.on_server(m, &mut effects),
                        Err(_) => break,
                    }
                }
            }
            Some(news) = xfer_rx.recv() => match news {
                XferNews::At(name, done, total) => ui.transfer_at(xfer_up, &name, done, total),
                XferNews::Done(result) => ui.transfer_done(result),
            },
            _ = tokio::time::sleep_until(repeat_until), if ui.mode == Mode::Repeat => ui.end_repeat(),
            // The passphrase changes with each sign-in, and browsers come
            // and go: the open panel follows; without it, a look now and
            // then is enough.
            _ = web_tick.tick(), if opts.web.is_some() && ui.web_watch().is_some() => {
                web_ticks = web_ticks.wrapping_add(1);
                if ui.web_watch() == Some(true) || web_ticks.is_multiple_of(15) {
                    effects.push(Effect::Web(WebDo::Look));
                }
            }
        }
        if ui.repeat_seq != repeat_seq {
            repeat_seq = ui.repeat_seq;
            repeat_until = tokio::time::Instant::now() + Duration::from_millis(cfg.repeat_time);
        }
        for e in effects.drain(..) {
            match e {
                // To a server that is leaving to start again, nothing more
                // is said: what is typed meanwhile is not for the next one.
                Effect::Send(_) if restarting => {}
                // A file to record into is where it was typed: the server
                // is somewhere else.
                Effect::Send(C2S::Command(Command::Record { text, file: Some(file), stop })) => {
                    write_frame(&mut wr, &C2S::Command(Command::Record { text, file: Some(full_path(&file)), stop })).await?
                }
                Effect::Send(m) => write_frame(&mut wr, &m).await?,
                Effect::Reattach => restarting = true,
                Effect::OpenSettings => match crate::config::config_path() {
                    Some(path) => match Settings::load(&path) {
                        Ok(st) => ui.mode = Mode::Settings(st),
                        // One that cannot be read is for an editor to mend.
                        Err(e) => ui.message = Some(msg!("settings.unreadable", reason = format!("{e:#}"))),
                    },
                    None => ui.message = Some(msg!("config.nowhere")),
                },
                Effect::SaveSettings => {
                    if let Mode::Settings(st) = &mut ui.mode {
                        match st.save() {
                            Ok(text) => {
                                st.saved(text);
                                if !restarting {
                                    write_frame(&mut wr, &C2S::Command(Command::ReloadConfig)).await?;
                                }
                            }
                            Err(e) => st.note = Some(format!("{e:#}")),
                        }
                    }
                }
                // In the editor of whoever asks, as a shell of theirs
                // would start it.
                Effect::EditFile if !restarting => {
                    let editor = ["VISUAL", "EDITOR"].iter().find_map(|v| std::env::var(v).ok().filter(|e| !e.trim().is_empty()));
                    let editor = editor.unwrap_or_else(|| "vi".into());
                    write_frame(&mut wr, &C2S::Command(Command::EditConfigFile { editor })).await?;
                }
                Effect::LoadConfig(path) if !restarting => {
                    write_frame(&mut wr, &C2S::Command(Command::LoadConfig(path.map(|p| full_path(&p))))).await?;
                }
                Effect::EditFile | Effect::LoadConfig(_) => {}
                Effect::Config(path) => {
                    crate::config::use_path(path.map(PathBuf::from));
                    match Config::load() {
                        Ok(new) => {
                            // A screen that was told to have no hints bar
                            // whatever the settings say keeps having none.
                            let hints = if opts.hints == cfg.hints { new.hints } else { opts.hints };
                            let was = (rows - ui.top as u16, ui.screen_cols.unwrap_or(cols));
                            ui.apply_config(&new);
                            ui.hints_on = hints;
                            // The bar of hints, or a line or a column of
                            // tabs, came or went: the rest has another size.
                            let (under, beside) = ui.lay(rows, cols);
                            if hints != opts.hints || was != (under, beside) {
                                opts.hints = hints;
                                if !restarting {
                                    write_frame(&mut wr, &C2S::Resize { rows: server_rows(hints, under), cols: beside }).await?;
                                }
                            }
                            sink(Out::Config(Box::new(new.clone())))?;
                            cfg = new;
                        }
                        Err(e) => ui.message = Some(msg!("config.not_applied", reason = format!("{e:#}"))),
                    }
                    // The list of them, if it is open, is of that file.
                    if let Mode::Settings(st) = &mut ui.mode {
                        if crate::config::config_path().as_deref() == Some(st.path.as_path()) {
                            st.refresh();
                        } else {
                            ui.mode = Mode::Normal;
                            ui.message = Some(msg!("settings.moved"));
                        }
                    }
                }
                Effect::Copy(text) => sink(Out::Copy(text))?,
                Effect::Bell => sink(Out::Bytes(vec![7]))?,
                Effect::Transfer(x) => {
                    xfer_up = x.up;
                    tokio::spawn(transfer(opts.server.clone(), x, xfer_tx.clone()));
                }
                // Written where the settings are read from; what is ticked
                // holds for this client whether or not that works.
                Effect::SaveHints { level, ids } => {
                    if let Err(e) = crate::config::set_hint_keys(level, ids.as_deref()) {
                        ui.message = Some(msg!("ui.hints_not_saved", reason = format!("{e:#}")));
                    }
                }
                Effect::Web(did) => {
                    if let Some(server) = &opts.web {
                        ui.web_result(did, web_do(server, did).await);
                    }
                }
                Effect::Detach => {
                    bye = match &ui.web_running {
                        Some(addr) => {
                            format!("{}\n{}", msg!("client.bye.detached"), msg!("client.bye.web_running", link = format!("http://{addr}/")))
                        }
                        None => msg!("client.bye.detached"),
                    };
                    break 'main;
                }
                Effect::Exit(reason) => {
                    bye = reason;
                    // The server takes with it the web server started from
                    // inside it: said, once that is so.
                    if let (Some(server), true) = (&opts.web, ui.web_running.is_some()) {
                        for _ in 0..20 {
                            if let Ok(crate::web::Standing::Off { .. }) = web_do(server, WebDo::Look).await {
                                bye = format!("{bye}\n{}", msg!("client.bye.web_stopped"));
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                    break 'main;
                }
            }
        }
        terminal.draw(|f| {
            let area = f.area();
            if let Some(pos) = draw(&ui, area, f.buffer_mut()) {
                f.set_cursor_position(pos);
            }
        })?;
        let mut out = std::mem::take(&mut *frame.0.lock().unwrap());
        let want = Outer::wanted(&ui, opts.kitty);
        if want != outer {
            outer.switch(want, &mut out);
            outer = want;
        }
        if !out.is_empty() {
            sink(Out::Bytes(out))?;
        }
        if opts.summary {
            let v = &ui.view;
            let windows: Vec<_> = v.windows.iter().map(|w| serde_json::json!({ "index": w.index, "name": w.name, "active": w.active })).collect();
            let sessions: Vec<_> = v.sessions.iter().map(|s| &s.name).collect();
            // Whether text is selected: a touch screen offers to copy it.
            let selecting = matches!(ui.mode, Mode::Copy(crate::ui::CopyState { sel: Some(_), .. }));
            // Whether the focused pane's program has the mouse: then a
            // right-click is its own, not a menu's.
            let grabbed = ui.focused_screen().is_some_and(|s| s.mouse_protocol_mode() != MouseProtocolMode::None);
            // Which pane has the focus and where it is: files go there.
            let host = match ui.focused() {
                Some(p) if p.state == "local" => msg!("web.ui.host_local"),
                Some(p) => p.label.clone(),
                None => String::new(),
            };
            let now = serde_json::json!({ "session": v.session, "sessions": sessions, "windows": windows, "zoomed": v.zoomed, "selecting": selecting, "grabbed": grabbed, "pane": v.focus, "host": host });
            if now != summary {
                summary = now.clone();
                sink(Out::View(now))?;
            }
        }
    }
    Ok(bye)
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Peermux's colours. The bar is dark with one blue accent; a host's state
/// is a dot: grey local, blue ssh, green agent, yellow on its way, red dead.
/// The colours of peermux's own parts of the screen, as the settings
/// have them.
#[derive(Clone, Copy)]
struct Theme {
    accent: Color,
    bar: Color,
    bar_text: Color,
    tab: Color,
    warn: Color,
    dim: Color,
    line: Color,
}

fn theme(ui: &Ui) -> Theme {
    let of = |c: crate::config::Colour| match c {
        crate::config::Colour::Index(i) => Color::Indexed(i),
        crate::config::Colour::Rgb(r, g, b) => Color::Rgb(r, g, b),
    };
    let p = &ui.palette;
    Theme { accent: of(p.accent), bar: of(p.bar), bar_text: of(p.bar_text), tab: of(p.tab), warn: of(p.warn), dim: of(p.dim), line: of(p.line) }
}

fn state_color(t: Theme, state: &str) -> Color {
    match state {
        "local" => t.dim,
        "ssh" => t.accent,
        "agent" => Color::Indexed(114),
        "dead" => Color::Indexed(203),
        _ => t.warn,
    }
}

fn put(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style) {
    let area = buf.area;
    if y < area.height && x < area.width {
        // Names, labels and messages can come from another machine. A
        // control character in one would be an instruction to the real
        // terminal, so none is ever drawn.
        let clean: std::borrow::Cow<str> =
            if text.contains(char::is_control) { text.chars().filter(|c| !c.is_control()).collect::<String>().into() } else { text.into() };
        buf.set_stringn(x, y, &clean, (area.width - x) as usize, style);
    }
}

/// Empty the rows above the bar for a screen that covers the panes. The
/// cells are reset, not written over with spaces: a space in the default
/// style keeps the colours of what was drawn there before.
fn blank(buf: &mut Buffer, w: u16, rows: u16) {
    let area = buf.area;
    for y in 0..rows.min(area.height) {
        for x in 0..w.min(area.width) {
            buf[(x, y)].reset();
        }
    }
}

/// Draw the whole screen; returns where the cursor belongs, if visible.
pub fn draw(ui: &Ui, area: Rect, buf: &mut Buffer) -> Option<Position> {
    let t = theme(ui);
    let (w, h) = (area.width, area.height);
    if ui.top && h > 1 && w > 0 {
        // Everything else as it is without that line, under it.
        ui.side_drawn.borrow_mut().clear();
        let mut rest = Buffer::empty(Rect::new(0, 0, w, h - 1));
        let cursor = draw_main(ui, rest.area, &mut rest);
        for y in 0..h - 1 {
            for x in 0..w {
                buf[(x, y + 1)] = rest[(x, y)].clone();
            }
        }
        let bar = Style::default().fg(t.bar_text).bg(t.bar);
        put(buf, 0, 0, &" ".repeat(w as usize), bar);
        let tabs = tab_bar(&ui.view, w);
        put(buf, 0, 0, &tabs.session, Style::default().fg(Color::Black).bg(t.accent).add_modifier(Modifier::BOLD));
        for tab in &tabs.tabs {
            let style = if tab.active { Style::default().fg(t.accent).bg(t.tab).add_modifier(Modifier::BOLD) } else { bar };
            put(buf, tab.x0, 0, &tab.text, style);
            if let Some(mark) = ui.mark_of(tab.index).filter(|_| !tab.active && tab.x1 > tab.x0) {
                put(buf, tab.x0, 0, mark, Style::default().fg(t.warn).bg(t.bar).add_modifier(Modifier::BOLD));
            }
        }
        for (at, mark) in [(tabs.before, "‹"), (tabs.after, "›")] {
            if let Some(x) = at {
                put(buf, x, 0, mark, Style::default().fg(Color::White).bg(t.bar));
            }
        }
        // Where the mouse finds them.
        *ui.tabs_drawn.borrow_mut() = Some(tabs);
        return cursor.map(|p| Position::new(p.x, p.y + 1));
    }
    let Some(side) = ui.side.filter(|s| s.width >= 2 && w > s.width && h > 0) else {
        ui.side_drawn.borrow_mut().clear();
        return draw_main(ui, area, buf);
    };
    // Everything else as it is without the column, beside it.
    let inner = w - side.width;
    let mut rest = Buffer::empty(Rect::new(0, 0, inner, h));
    let cursor = draw_main(ui, rest.area, &mut rest);
    let (x0, sx) = if side.left { (side.width, 0) } else { (0, inner) };
    for y in 0..h {
        for x in 0..inner {
            buf[(x0 + x, y)] = rest[(x, y)].clone();
        }
    }
    // The column: the session, then a tab to a line, and a line between
    // it and the rest.
    let bar = Style::default().fg(t.bar_text).bg(t.bar);
    let (tx, lx, room) = if side.left { (sx, sx + side.width - 1, side.width - 1) } else { (sx + 1, sx, side.width - 1) };
    let fill = " ".repeat(room as usize);
    let line = Style::default().fg(t.line);
    for y in 0..h {
        put(buf, tx, y, &fill, bar);
        put(buf, lx, y, "│", line);
    }
    let chip = Style::default().fg(Color::Black).bg(t.accent).add_modifier(Modifier::BOLD);
    // By width, not by letters: a wide one takes two columns, and none
    // of a name is over the line or the pane.
    let fit = |text: &str| {
        let text = crate::ui::cut_to(text, room as usize);
        format!("{text}{}", " ".repeat((room as usize).saturating_sub(text.width())))
    };
    put(buf, tx, 0, &fit(&format!(" {}", ui.view.session)), chip);
    // Those around the current one, where there are more than lines.
    let wins = &ui.view.windows;
    let lines = h.saturating_sub(1) as usize;
    let at = wins.iter().position(|w| w.active).unwrap_or(0);
    let first = at.saturating_sub(lines / 2).min(wins.len().saturating_sub(lines));
    let mut drawn = vec![None; h as usize];
    for (row, win) in wins.iter().enumerate().skip(first).take(lines) {
        let y = (row - first) as u16 + 1;
        let mark = match (win.active, win.last) {
            (true, _) => '▸',
            (_, true) => '·',
            _ => ' ',
        };
        let head = format!("{mark}{} ", win.index);
        let text = format!("{head}{}", crate::ui::cut_to(&win.name, (room as usize).saturating_sub(head.width())));
        let style = if win.active { Style::default().fg(t.accent).bg(t.tab).add_modifier(Modifier::BOLD) } else { bar };
        put(buf, tx, y, &fit(&text), style);
        if let Some(mark) = ui.mark_of(win.index).filter(|_| !win.active && room > 0) {
            put(buf, tx, y, mark, Style::default().fg(t.warn).bg(t.bar).add_modifier(Modifier::BOLD));
        }
        drawn[y as usize] = Some(win.index);
    }
    // More of them above or below: said on the line between.
    if first > 0 && h > 1 {
        put(buf, lx, 1, "▲", line);
    }
    if first + lines < wins.len() && h > 1 {
        put(buf, lx, h - 1, "▼", line);
    }
    *ui.side_drawn.borrow_mut() = drawn;
    cursor.map(|p| Position::new(p.x + x0, p.y))
}

/// The screen without a column of tabs at its side.
fn draw_main(ui: &Ui, area: Rect, buf: &mut Buffer) -> Option<Position> {
    let t = theme(ui);
    ui.zones.borrow_mut().clear();
    ui.zones_mode.set(Some(std::mem::discriminant(&ui.mode)));
    let (w, h) = (area.width, area.height);
    if w == 0 || h == 0 {
        return None;
    }
    let hints = ui.hints_on && h >= 4;
    let body = h - 1 - hints as u16;
    let mut cursor = None;

    // Whatever no pane covers is a separator.
    let mut covered = vec![false; w as usize * body as usize];
    let mut near_focus = vec![false; covered.len()];
    for p in &ui.view.panes {
        for y in p.y..(p.y + p.h).min(body) {
            for x in p.x..(p.x + p.w).min(w) {
                covered[y as usize * w as usize + x as usize] = true;
            }
        }
        if p.id == ui.view.focus && ui.view.panes.len() > 1 {
            for y in p.y.saturating_sub(1)..(p.y + p.h + 1).min(body) {
                for x in p.x.saturating_sub(1)..(p.x + p.w + 1).min(w) {
                    near_focus[y as usize * w as usize + x as usize] = true;
                }
            }
        }
    }
    let open = |x: i32, y: i32| x >= 0 && y >= 0 && x < w as i32 && y < body as i32 && !covered[y as usize * w as usize + x as usize];
    let sync = ui.sync_on();
    for y in 0..body {
        for x in 0..w {
            let i = y as usize * w as usize + x as usize;
            if covered[i] {
                continue;
            }
            let (xi, yi) = (x as i32, y as i32);
            let v = open(xi, yi - 1) || open(xi, yi + 1);
            let hz = open(xi - 1, yi) || open(xi + 1, yi);
            let glyph = match (v, hz) {
                (true, true) => "┼",
                (false, true) => "─",
                _ => "│",
            };
            // Where keys go into every pane, every line says so.
            let fg = if sync {
                t.warn
            } else if near_focus[i] {
                t.accent
            } else {
                t.line
            };
            put(buf, x, y, glyph, Style::default().fg(fg));
        }
    }

    for p in &ui.view.panes {
        let Some(parser) = ui.parsers.get(&p.id) else {
            continue;
        };
        let screen = parser.screen();
        for row in 0..p.h {
            let y = p.y + row;
            if y >= body {
                break;
            }
            for col in 0..p.w {
                let x = p.x + col;
                if x >= w {
                    break;
                }
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let mut style = Style::default().fg(color(cell.fgcolor())).bg(color(cell.bgcolor()));
                for (on, m) in [
                    (cell.bold(), Modifier::BOLD),
                    (cell.dim(), Modifier::DIM),
                    (cell.italic(), Modifier::ITALIC),
                    (cell.underline(), Modifier::UNDERLINED),
                    (cell.inverse(), Modifier::REVERSED),
                ] {
                    if on {
                        style = style.add_modifier(m);
                    }
                }
                // Nor from a pane: its cells hold what was printed, and
                // that may include C1 controls written as characters.
                let text = if cell.has_contents() && !cell.contents().contains(char::is_control) { cell.contents() } else { " " };
                // A wide character in the last column has no room.
                if cell.is_wide() && col + 1 >= p.w {
                    continue;
                }
                buf[(x, y)].set_symbol(text).set_style(style);
            }
        }
        if p.id == ui.view.focus && matches!(ui.mode, Mode::Normal | Mode::Prefix | Mode::Repeat) && !screen.hide_cursor() && screen.scrollback() == 0
        {
            let (r, c) = screen.cursor_position();
            if r < p.h && c < p.w && p.y + r < body && p.x + c < w {
                cursor = Some(Position::new(p.x + c, p.y + r));
            }
        }
    }

    // Copy mode: the selection, and its own cursor.
    if let (Mode::Copy(st), Some(p), Some(screen)) = (&ui.mode, ui.focused(), ui.focused_screen()) {
        let top = screen.scrollback_len() - screen.scrollback();
        // What was looked for, wherever it is on these rows.
        if let Some(text) = &ui.find {
            let (rows, cols) = (p.h.min(body.saturating_sub(p.y)), p.w.min(w.saturating_sub(p.x)));
            let mut lines = Vec::new();
            let mut line = crate::ui::Text::default();
            for row in 0..rows {
                for col in 0..p.w {
                    line.push(crate::ui::cell_text(screen, row, col), (row, col));
                }
                if !screen.row_wrapped(row) {
                    lines.push(std::mem::take(&mut line));
                }
            }
            lines.push(line);
            for (start, end) in crate::ui::find_in(&lines, text) {
                for row in start.0..=end.0 {
                    let (c0, c1) = (if row == start.0 { start.1 } else { 0 }, if row == end.0 { end.1 } else { p.w - 1 });
                    for col in c0..=c1.min(cols.saturating_sub(1)) {
                        if col < cols {
                            buf[(p.x + col, p.y + row)].set_style(Style::default().fg(Color::Black).bg(t.warn));
                        }
                    }
                }
            }
        }
        if let Some((start, end)) = Ui::copy_range(st) {
            for row in 0..p.h.min(body.saturating_sub(p.y)) {
                for col in 0..p.w.min(w.saturating_sub(p.x)) {
                    let at = (top + row as usize, col);
                    if at >= start && at <= end {
                        let cell = &mut buf[(p.x + col, p.y + row)];
                        cell.set_style(Style::default().fg(Color::Black).bg(t.accent));
                    }
                }
            }
        }
        if st.row >= top && st.row - top < p.h as usize && p.y + ((st.row - top) as u16) < body && p.x + st.col < w {
            cursor = Some(Position::new(p.x + st.col, p.y + (st.row - top) as u16));
        }
    }

    if let Mode::Tree { items, sel } = &ui.mode {
        blank(buf, w, body);
        // Keep the selection on screen.
        let first = sel.saturating_sub(body.saturating_sub(1) as usize);
        for (row, (i, item)) in items.iter().enumerate().skip(first).take(body as usize).enumerate() {
            let style = if i == *sel { Style::default().fg(Color::Black).bg(t.accent) } else { Style::default() };
            let line: String = format!("{:<1$}", item.text, w as usize).chars().take(w as usize).collect();
            put(buf, 0, row as u16, &line, style);
            ui.zone(0, w, row as u16, Act::Pick(i));
        }
    }

    if let Mode::Buffers { items, sel } = &ui.mode {
        blank(buf, w, body);
        put(buf, 0, 0, &format!(" {} ", msg!("buffers.title")), Style::default().fg(t.accent).add_modifier(Modifier::BOLD));
        let page = body.saturating_sub(1) as usize;
        let first = (sel + 1).saturating_sub(page);
        for (row, (i, item)) in items.iter().enumerate().skip(first).take(page).enumerate() {
            let y = row as u16 + 1;
            let style = if i == *sel { Style::default().fg(Color::Black).bg(t.accent) } else { Style::default() };
            let text = format!(" {}  {}", msg!("buffers.line", id = item.id, count = item.chars), item.preview);
            let mut line = String::new();
            for c in text.chars() {
                if line.width() + c.to_string().width() > w as usize {
                    break;
                }
                line.push(c);
            }
            put(buf, 0, y, &" ".repeat(w as usize), style);
            put(buf, 0, y, &line, style);
            ui.zone(0, w, y, Act::Pick(i));
        }
    }

    if let Mode::Settings(st) = &ui.mode {
        blank(buf, w, body);
        let dim = Style::default().fg(t.dim);
        let title = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
        put(buf, 0, 0, &format!(" {} ", msg!("settings.title")), title);
        let mut x = msg!("settings.title").width() as u16 + 3;
        if st.dirty() {
            let mark = msg!("settings.not_saved");
            put(buf, x, 0, &mark, Style::default().fg(Color::Indexed(214)));
            x += mark.width() as u16 + 2;
        }
        put(buf, x, 0, &st.path.display().to_string(), dim);
        // The last two lines say what the chosen one is for, and what
        // went wrong or is asked.
        let page = body.saturating_sub(3).max(1) as usize;
        let first = (st.sel + 1).saturating_sub(page).min(st.lines.len().saturating_sub(page));
        // A heading is shown with the first line under it.
        let first = if first > 0 && st.sel == first { first - 1 } else { first };
        let names = (0..st.lines.len()).map(|i| st.shown(i).0.width()).max().unwrap_or(0).min(w as usize / 2);
        for (row, i) in (first..st.lines.len()).take(page).enumerate() {
            let y = row as u16 + 1;
            let (name, value, quiet) = st.shown(i);
            if matches!(st.lines[i], Line::Heading(_)) {
                put(buf, 1, y, &format!("[{name}]"), title);
                continue;
            }
            let chosen = i == st.sel;
            let lit = Style::default().fg(Color::Black).bg(t.accent);
            let (plain, soft) = if chosen { (lit, lit) } else { (Style::default(), dim) };
            if chosen {
                put(buf, 0, y, &" ".repeat(w as usize), lit);
            }
            ui.zone(0, w, y, Act::Pick(i));
            put(buf, 1, y, if st.changed(i) { "*" } else { " " }, plain);
            let vx = names as u16 + 5;
            match &st.typing {
                // What is typed is where the value was, with the cursor;
                // for a key that is added, after what is asked.
                Some((what, text)) if chosen => {
                    let ask = match what {
                        Typing::Value => None,
                        Typing::KeyName => Some(msg!("settings.ask_key")),
                        Typing::KeyCommand(key) => Some(msg!("settings.ask_command", key = key)),
                    };
                    let tx = match &ask {
                        None => {
                            put(buf, 3, y, &name, plain.add_modifier(Modifier::BOLD));
                            vx
                        }
                        Some(ask) => {
                            put(buf, 3, y, ask, plain);
                            3 + ask.width() as u16
                        }
                    };
                    // The end of a long one is what is being typed.
                    let room = w.saturating_sub(tx + 1) as usize;
                    let mut tail: Vec<char> = Vec::new();
                    let mut used = 0;
                    for c in text.chars().rev() {
                        used += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                        if used > room {
                            break;
                        }
                        tail.push(c);
                    }
                    let tail: String = tail.into_iter().rev().collect();
                    put(buf, tx, y, &tail, plain);
                    cursor = Some(Position::new(tx + tail.width() as u16, y));
                }
                _ => {
                    put(buf, 3, y, &name, plain.add_modifier(Modifier::BOLD));
                    put(buf, vx, y, &value, if quiet { soft } else { plain });
                    if quiet && matches!(st.lines[i], Line::Item { .. }) {
                        put(buf, vx + value.width() as u16 + 2, y, &msg!("settings.default"), soft);
                    }
                }
            }
        }
        if body >= 3 {
            put(buf, 1, body - 2, &st.about(), dim);
            let (said, style) = match (&st.leaving, &st.note) {
                (Some(_), _) => (msg!("settings.ask_discard"), Style::default().fg(Color::Indexed(214))),
                (None, Some(note)) => (note.clone(), Style::default().fg(Color::Indexed(214))),
                (None, None) => (String::new(), dim),
            };
            put(buf, 1, body - 1, &said, style);
        }
    }

    if let Mode::Keys { level, scroll, sel, .. } = &ui.mode {
        blank(buf, w, body);
        let list = ui.rows(*level);
        // The room for a tick is before every entry, shown or not, so
        // that the list stays where it is when the ticks come and go.
        let ticks = 4;
        let (_, colw, rows, keys) = ui.key_layout(*level, w);
        let page = body.saturating_sub(1) as usize;
        let scroll = (*scroll).min(rows.saturating_sub(page));
        put(buf, 0, 0, &format!(" {} ", ui.keys_title(*level)), Style::default().fg(t.accent).add_modifier(Modifier::BOLD));
        if rows > page {
            let range = format!(" {} ", msg!("keys.range", first = scroll + 1, last = (scroll + page).min(rows), total = rows));
            put(buf, w.saturating_sub(range.width() as u16), 0, &range, Style::default().fg(t.dim));
        }
        for (i, entry) in list.iter().enumerate() {
            let (col, row) = (i / rows.max(1), i % rows.max(1));
            if row < scroll || row >= scroll + page {
                continue;
            }
            let (x, y) = ((col * colw) as u16, (row - scroll) as u16 + 1);
            // The one the keys act on, where the ticks are.
            let (plain, dim) = if *sel == Some(i) {
                let lit = Style::default().fg(Color::Black).bg(t.accent);
                put(buf, x, y, &" ".repeat(colw.saturating_sub(1)), lit);
                (lit, lit)
            } else {
                (Style::default(), Style::default().fg(t.dim))
            };
            // A click on an entry is its key; on its tick, the tick. The
            // way to this list has none: it is on the bar whatever is
            // ticked, so there is nothing to tick.
            if sel.is_some() && !entry.always {
                ui.zone(x, x + ticks, y, Act::Tick(i));
                put(buf, x, y, if entry.on { "[x]" } else { "[ ]" }, plain);
            }
            ui.zone(x + ticks, x + colw as u16, y, Act::Pick(i));
            let k = entry.keys();
            put(buf, x + ticks + 1, y, &format!("{k:>keys$}"), plain.add_modifier(Modifier::BOLD));
            put(buf, x + ticks + keys as u16 + 3, y, &entry.what, plain);
            // The command behind the words, for those who know tmux.
            put(buf, x + ticks + (keys + 5 + entry.what.width()) as u16, y, &entry.command, dim);
        }
    }

    if let Mode::Web(panel) = &ui.mode {
        blank(buf, w, body);
        web_panel(ui, panel, w, body, buf);
    }

    if let Mode::Welcome { input, sel } = &ui.mode {
        cursor = welcome(ui, input, *sel, w, body, buf);
    }

    // The bar.
    let y = body;
    let bar = Style::default().fg(t.bar_text).bg(t.bar);
    let chip = Style::default().fg(Color::Black).bg(t.accent).add_modifier(Modifier::BOLD);
    let warn = Style::default().fg(Color::Black).bg(t.warn).add_modifier(Modifier::BOLD);
    let bright = Style::default().fg(Color::White).bg(t.bar);
    put(buf, 0, y, &" ".repeat(w as usize), bar);
    // Pieces in a row from `x`; returns where the next one goes.
    let row = |buf: &mut Buffer, mut x: u16, parts: &[(&str, Style)]| {
        for (text, style) in parts {
            put(buf, x, y, text, *style);
            x = x.saturating_add(text.chars().count() as u16);
        }
        x
    };
    // The tabs, where this frame shows them.
    let mut drawn = None;
    match &ui.mode {
        Mode::Prompt { label, input, .. } => {
            let x = row(buf, 0, &[(&format!(" {label} "), chip), (" ", bar), (input, bright)]);
            cursor = Some(Position::new(x.min(w - 1), y));
        }
        Mode::Copy(_) if ui.find_typing.is_some() => {
            let x = row(buf, 0, &[(" / ", chip), (" ", bar), (ui.find_typing.as_deref().unwrap_or(""), bright)]);
            cursor = Some(Position::new(x.min(w - 1), y));
        }
        // Never a question with its end cut off: what is asked is at
        // the end. (A y to it is a no as well.)
        Mode::Confirm { text, action: Confirming::Server(_) } if text.chars().count() + 5 > w as usize || !ui.fits(text) => {
            row(buf, 0, &[(" ? ", warn), (" ", bar), (&msg!("ui.ask_too_long"), bright)]);
        }
        Mode::Confirm { text, .. } => {
            let x = row(buf, 0, &[(" ? ", warn), (" ", bar), (text, bright)]);
            // Yes and no to click, where there is room after the question.
            if x.saturating_add(9) <= w {
                put(buf, x + 1, y, " y ", chip);
                put(buf, x + 5, y, " n ", chip);
                ui.zone(x + 1, x + 4, y, Act::Key(b"y".to_vec()));
                ui.zone(x + 5, x + 8, y, Act::Key(b"n".to_vec()));
            }
        }
        // Short enough to be read whole on a narrow screen: the three
        // answers are at its end.
        Mode::Leave { .. } => {
            let text = msg!("ui.web.leave");
            row(buf, 0, &[(" ? ", warn), (" ", bar), (&text, bright)]);
            key_zones(ui, &text, 4, y);
        }
        Mode::Normal if ui.asking().is_some() => {
            row(buf, 0, &[(" ? ", warn), (" ", bar), (&ui.asking().unwrap(), bright)]);
        }
        _ if ui.message.is_some() => {
            row(buf, 0, &[(" ", bar), (ui.message.as_deref().unwrap(), Style::default().fg(t.warn).bg(t.bar))]);
        }
        mode => {
            // What peermux is doing with the keys, then the focused pane's
            // host and how it is held.
            let note = match (mode, ui.focused_screen()) {
                (Mode::Prefix | Mode::Over(_), _) => Some((format!(" {} ", ui.prefix_name), chip)),
                (Mode::Repeat, _) => Some((format!(" {}… ", ui.prefix_name), chip)),
                (Mode::Copy(_), Some(s)) => Some((format!(" {} ", msg!("bar.copy", offset = s.scrollback(), total = s.scrollback_len())), warn)),
                _ if ui.transfer.is_some() => Some((format!(" {} ", ui.transfer.as_deref().unwrap_or("")), warn)),
                _ if ui.view.zoomed => Some((format!(" {} ", msg!("bar.zoom")), warn)),
                _ => None,
            };
            let (label, state) = ui.focused().map(|p| (format!(" {} ", p.label), p.state.clone())).unwrap_or_default();
            let dot = Style::default().fg(state_color(t, &state)).bg(t.bar);
            // The state's name in the user's language; its colour goes by
            // the name the server uses.
            let state = format!(" {} ", crate::i18n::lookup(&format!("state.{state}"), &[]).unwrap_or(state));
            // What must not be missed: keys go into every pane of the
            // tab, and what this pane prints is written down.
            let (sync, rec) = (format!(" {} ", msg!("bar.sync")), format!(" {} ", msg!("bar.rec")));
            let mut parts: Vec<(&str, Style)> = Vec::new();
            if let Some((text, style)) = &note {
                parts.push((text, *style));
            }
            if ui.sync_on() {
                parts.push((&sync, warn));
            }
            if ui.view.panes.iter().any(|p| ui.recorded(p.id)) {
                parts.push((&rec, Style::default().fg(Color::White).bg(Color::Indexed(160)).add_modifier(Modifier::BOLD)));
            }
            parts.push((&label, bright));
            if !state.trim().is_empty() {
                parts.push(("●", dot));
                parts.push((&state, bar));
            }
            // The pane's state always shows. The tabs have what is left of
            // that; where the screen is narrow the note and the host's name
            // give way to them.
            let width = |parts: &[(&str, Style)]| parts.iter().map(|(t, _)| t.chars().count() as u16).sum::<u16>();
            while parts.len() > 2 && width(&parts) > w / 2 {
                parts.remove(0);
            }
            let rw = width(&parts).min(w);
            // At a side of the screen they are not here as well.
            let tabs = if ui.side.is_some() || ui.top { Default::default() } else { tab_bar(&ui.view, w - rw) };
            put(buf, 0, y, &tabs.session, chip);
            for tab in &tabs.tabs {
                let style = if tab.active { Style::default().fg(t.accent).bg(t.tab).add_modifier(Modifier::BOLD) } else { bar };
                put(buf, tab.x0, y, &tab.text, style);
                if let Some(mark) = ui.mark_of(tab.index).filter(|_| !tab.active && tab.x1 > tab.x0) {
                    put(buf, tab.x0, y, mark, Style::default().fg(t.warn).bg(t.bar).add_modifier(Modifier::BOLD));
                }
            }
            // After the tabs, so that no name is over a mark.
            for (at, mark) in [(tabs.before, "‹"), (tabs.after, "›")] {
                if let Some(x) = at {
                    put(buf, x, y, mark, bright);
                }
            }
            row(buf, w - rw, &parts);
            drawn = Some(tabs);
        }
    }
    *ui.tabs_drawn.borrow_mut() = drawn;
    if hints {
        let y = h - 1;
        let bg = Color::Indexed(234);
        let key = Style::default().fg(Color::White).bg(bg).add_modifier(Modifier::BOLD);
        let label = Style::default().fg(t.dim).bg(bg);
        put(buf, 0, y, &" ".repeat(w as usize), label);
        let list = ui.hints();
        let mut x = 0u16;
        let on_row = |x0: u16, x1: u16, act: &Act| ui.zone(x0, x1.min(w), y, act.clone());
        if let Some(lead) = &list.lead {
            // Lit while peermux waits for the key after the prefix.
            let style = if matches!(ui.mode, Mode::Prefix | Mode::Over(_)) {
                Style::default().fg(Color::Black).bg(t.accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.accent).bg(t.tab).add_modifier(Modifier::BOLD)
            };
            let text = format!(" {lead} ");
            put(buf, 0, y, &text, style);
            x = text.width() as u16;
            on_row(0, x, &Act::Prefix);
        }
        let width = |hint: &crate::ui::Hint| (hint.keys().width() + hint.what.width() + 3) as u16;
        // Room is kept for the way to all keys, which comes last.
        let kept = list.items.last().filter(|_| list.pinned).map(width).unwrap_or(0);
        let mut full = false;
        for (i, hint) in list.items.iter().enumerate() {
            let (keys, what) = (hint.keys(), &hint.what);
            let need = width(hint);
            let last = i + 1 == list.items.len();
            if x + need > if last { w } else { w.saturating_sub(kept) } {
                full = true;
            }
            if full && !(last && list.pinned && x + need <= w) {
                continue;
            }
            put(buf, x + 1, y, &keys, key);
            put(buf, x + 2 + keys.width() as u16, y, what, label);
            // Each key takes a click for itself; the words, for the first.
            let mut at = x + 1;
            for (shown, act) in &hint.parts {
                let end = at + shown.width() as u16;
                if let Some(act) = act {
                    on_row(at, end, act);
                }
                at = end + hint.sep.width() as u16;
            }
            if let Some(first) = hint.parts.iter().find_map(|(_, act)| act.as_ref()) {
                on_row(x + 1 + keys.width() as u16, x + need - 1, first);
            }
            x += need;
        }
    }
    cursor
}

/// The welcome screen, over the panes; returns where its cursor is.
fn welcome(ui: &Ui, input: &str, sel: usize, w: u16, body: u16, buf: &mut Buffer) -> Option<Position> {
    let t = theme(ui);
    let plain = Style::default();
    let dim = Style::default().fg(t.dim);
    blank(buf, w, body);
    if w < 20 || body < 6 {
        return None;
    }
    let width = (w - 4).min(72);
    let x0 = (w - width) / 2;
    let items = ui.welcome_items(input);
    let sel = sel.min(items.len().saturating_sub(1));
    // Title, tagline, a gap, the input, a gap, the list, a gap, the footer.
    let room = body.saturating_sub(7).max(1) as usize;
    let shown = items.len().min(room);
    let top = (body.saturating_sub(shown as u16 + 7) / 3).min(6);
    put(buf, x0, top, "peermux", Style::default().fg(t.accent).add_modifier(Modifier::BOLD));
    put(buf, x0 + 8, top, env!("CARGO_PKG_VERSION"), dim);
    put(buf, x0, top + 1, &msg!("welcome.tagline"), dim);
    let prompt = format!(" {} ", msg!("welcome.prompt"));
    put(buf, x0, top + 3, &prompt, Style::default().fg(Color::Black).bg(t.accent).add_modifier(Modifier::BOLD));
    let ix = x0 + prompt.width() as u16 + 1;
    if input.is_empty() {
        put(buf, ix, top + 3, &msg!("welcome.placeholder"), dim);
    } else {
        put(buf, ix, top + 3, input, plain);
    }
    let kinds = items.iter().map(|i| i.kind.width()).max().unwrap_or(0);
    let first = sel.saturating_sub(shown.saturating_sub(1));
    for (row, (i, item)) in items.iter().enumerate().skip(first).take(shown).enumerate() {
        let y = top + 5 + row as u16;
        ui.zone(x0, x0 + width, y, Act::Pick(i));
        let on = i == sel;
        let line = if on { Style::default().fg(Color::Black).bg(t.accent) } else { plain };
        let side = if on { line } else { dim };
        put(buf, x0, y, &" ".repeat(width as usize), line);
        put(buf, x0 + 1, y, &item.kind, side);
        put(buf, x0 + 3 + kinds as u16, y, &item.text, if on { line.add_modifier(Modifier::BOLD) } else { line });
        let note = item.note.width() as u16;
        if note > 0 && 4 + kinds as u16 + item.text.width() as u16 + note + 2 <= width {
            put(buf, x0 + width - note - 1, y, &item.note, side);
        }
    }
    let foot = top + 6 + shown as u16;
    if foot < body {
        put(buf, x0, foot, &msg!("welcome.footer"), dim);
    }
    Some(Position::new((ix + input.width() as u16).min(w - 1), top + 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outer_terminal_reports_dragging_while_the_mouse_is_on() {
        let mut ui = Ui::new(&Config::parse("").unwrap());
        assert!(Outer::wanted(&ui, false).mouse == MouseProtocolMode::ButtonMotion);
        ui.mouse_on = false;
        assert!(Outer::wanted(&ui, false).mouse == MouseProtocolMode::None);
    }

    /// A screen 100 wide and 12 high: two panes side by side, the bar, and
    /// the hints under it. Pane 1, on the right, has the focus.
    fn screen() -> (Ui, Rect) {
        let mut ui = Ui::new(&Config::parse("").unwrap());
        let mut out = vec![];
        ui.on_server(S2C::Hello { proto: SERVER_LEVEL }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 1, rows: 10, cols: 49, data: vec![] }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 2, rows: 10, cols: 50, data: vec![] }, &mut out);
        ui.on_server(
            S2C::View(View {
                rows: 11,
                cols: 100,
                windows: vec![
                    WinInfo { index: 0, name: "sh".into(), active: true, last: false },
                    WinInfo { index: 1, name: "db".into(), active: false, last: true },
                ],
                panes: vec![
                    PaneInfo { id: 2, x: 0, y: 0, w: 50, h: 10, label: "local".into(), state: "local".into() },
                    PaneInfo { id: 1, x: 51, y: 0, w: 49, h: 10, label: "local".into(), state: "local".into() },
                ],
                focus: 1,
                zoomed: false,
                session: "0".into(),
                sessions: vec![
                    SessInfo { name: "0".into(), windows: vec![(0, "sh".into()), (1, "db".into())] },
                    SessInfo { name: "work".into(), windows: vec![(0, "vim".into())] },
                ],
            }),
            &mut out,
        );
        ui.screen_cols = Some(100);
        (ui, Rect::new(0, 0, 100, 12))
    }

    /// Keys, as typed.
    fn keys(ui: &mut Ui, bytes: &[u8]) -> Vec<Effect> {
        let mut scanner = Scanner::default();
        let mut out = vec![];
        scanner.feed(bytes);
        while let Some(u) = scanner.next(false) {
            ui.on_unit(&u, &mut out);
        }
        out
    }

    /// Draw the screen, then press and release the left button on the
    /// first cell of `needle`, which must be on screen (on `row`, if given).
    #[track_caller]
    fn click(ui: &mut Ui, area: Rect, row: Option<u16>, needle: &str) -> Vec<Effect> {
        let mut buf = Buffer::empty(area);
        draw(ui, area, &mut buf);
        let lines: Vec<String> = (0..area.height).map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect();
        let found = lines.iter().enumerate().filter(|(y, _)| row.is_none_or(|r| r as usize == *y)).find_map(|(y, l)| Some((l.find(needle)?, y, l)));
        let Some((at, y, line)) = found else { panic!("{needle:?} is not on screen:\n{}", lines.join("\n")) };
        let x = line[..at].chars().count();
        let mut out = vec![];
        ui.on_unit(format!("\x1b[<0;{};{}M", x + 1, y + 1).as_bytes(), &mut out);
        ui.on_unit(format!("\x1b[<0;{};{}m", x + 1, y + 1).as_bytes(), &mut out);
        out
    }

    #[test]
    fn what_is_drawn_to_be_chosen_takes_a_click() {
        let (mut ui, area) = screen();
        // By keys, on a screen of its own, for what a click should do.
        let typed = |bytes: &[u8]| keys(&mut screen().0, bytes);

        // The hints bar: the words and each key of a hint.
        assert_eq!(click(&mut ui, area, Some(11), "new tab"), typed(b"\x02c"));
        assert_eq!(click(&mut ui, area, Some(11), "% \""), typed(b"\x02%"));
        assert_eq!(click(&mut ui, area, Some(11), "\" split"), typed(b"\x02\""));
        assert_eq!(click(&mut ui, area, Some(11), "split"), typed(b"\x02%"));
        // Each arrow of the four is its own; the words are the first.
        let said = |out: Vec<Effect>| format!("{out:?}");
        assert_eq!(said(click(&mut ui, area, Some(11), "switch pane")), "[Send(Command(SelectPane(Dir(Left))))]");
        assert_eq!(said(click(&mut ui, area, Some(11), "↑")), "[Send(Command(SelectPane(Dir(Up))))]");
        assert_eq!(said(click(&mut ui, area, Some(11), "→")), "[Send(Command(SelectPane(Dir(Right))))]");
        ui.end_repeat();
        assert_eq!(ui.mode, Mode::Normal);
        // The prefix chip is the prefix; the key after it may be typed.
        assert_eq!(click(&mut ui, area, Some(11), "C-b"), []);
        assert_eq!(ui.mode, Mode::Prefix);
        assert_eq!(keys(&mut ui, b"z"), typed(b"\x02z"));
        // What was drawn in one mode is not there to click in the next,
        // until that is drawn.
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        keys(&mut ui, b"\x02:");
        assert_eq!(keys(&mut ui, b"\x1b[<0;8;12M\x1b[<0;8;12m"), []);
        assert!(matches!(ui.mode, Mode::Prompt { .. }), "{:?}", ui.mode);
        keys(&mut ui, b"\x15");
        assert_eq!(click(&mut ui, area, Some(11), "cancel"), []);
        assert_eq!(ui.mode, Mode::Normal);
        // Beside the hints: nothing, and nothing changes.
        assert_eq!(click(&mut ui, area, Some(11), "   "), []);
        assert_eq!(ui.mode, Mode::Normal);
        // A program that has the mouse does not have the bars.
        ui.on_server(S2C::Output { pane: 1, data: b"\x1b[?1000h\x1b[?1006h".to_vec() }, &mut vec![]);
        assert_eq!(click(&mut ui, area, Some(11), "new tab"), typed(b"\x02c"));
        assert!(matches!(click(&mut ui, area, Some(3), "│")[..], []));
        ui.on_server(S2C::Output { pane: 1, data: b"\x1b[?1000l".to_vec() }, &mut vec![]);

        // In a mode of its own the hints are that mode's keys.
        keys(&mut ui, b"\x02[");
        assert!(matches!(ui.mode, Mode::Copy(_)));
        assert_eq!(click(&mut ui, area, Some(11), "Enter copy"), []);
        assert_eq!(ui.mode, Mode::Normal);
        // The list of that mode's keys: the tick of an entry, and the entry.
        keys(&mut ui, b"\x02[?");
        // As the list is by itself there are no ticks; `t` shows them.
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        let lines = |buf: &Buffer| {
            (1..area.height - 2).map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        let before = lines(&buf);
        assert!(!before.iter().any(|l| l.contains("[ ]") || l.contains("[x]")));
        keys(&mut ui, b"t");
        // They come where room was left for them: nothing else moves.
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        let after = lines(&buf);
        assert!(after.iter().any(|l| l.contains("[x]")) && after.iter().any(|l| l.contains("[ ]")));
        // Every key has a tick but the one that lists the keys.
        let ticks = |l: &String| l.matches("[x]").count() + l.matches("[ ]").count();
        assert_eq!(after.iter().map(ticks).sum::<usize>() + 1, ui.rows(crate::ui::Level::Copy).len());
        let line = after.iter().find(|l| l.contains("all keys")).unwrap();
        let entry: String = line[..line.find("all keys").unwrap()].chars().rev().take(12).collect();
        assert!(!entry.contains(']'), "{line:?}");
        assert_eq!(after.iter().map(|l| l.replace("[x]", "   ").replace("[ ]", "   ")).collect::<Vec<_>>(), before);
        assert_eq!(
            click(&mut ui, area, None, "[ ]"),
            [Effect::SaveHints {
                level: "copy",
                ids: Some(
                    ["move", "page", "word", "line_ends", "top_bottom", "select", "copy", "quit", "find", "all_keys"].map(String::from).to_vec()
                ),
            }]
        );
        assert!(matches!(ui.mode, Mode::Keys { level: crate::ui::Level::Copy, sel: Some(1), .. }), "{:?}", ui.mode);
        assert_eq!(click(&mut ui, area, None, "leave"), []);
        assert_eq!(ui.mode, Mode::Normal);

        // The list of sessions and tabs: a row is chosen and switched to.
        keys(&mut ui, b"\x02w");
        let work = Effect::Send(C2S::Command(Command::SwitchClient(crate::command::SwitchTo::Target { session: "work".into(), window: None })));
        assert_eq!(click(&mut ui, area, None, "work: 1 tab"), [work]);
        assert_eq!(ui.mode, Mode::Normal);
        keys(&mut ui, b"\x02w");
        assert_eq!(click(&mut ui, area, Some(11), "q close"), []);
        assert_eq!(ui.mode, Mode::Normal);

        // The list of keys: an entry is its key.
        keys(&mut ui, b"\x02?");
        assert_eq!(click(&mut ui, area, None, "split left and right"), typed(b"\x02%"));
        assert_eq!(ui.mode, Mode::Normal);

        // A question: yes and no after it.
        keys(&mut ui, b"\x02x");
        assert_eq!(click(&mut ui, area, Some(10), " n "), []);
        assert_eq!(ui.mode, Mode::Normal);
        keys(&mut ui, b"\x02x");
        assert_eq!(click(&mut ui, area, Some(10), " y "), typed(b"\x02xy"));
        assert!(!typed(b"\x02xy").is_empty());

        // The web panel's keys, and the question on leaving.
        keys(&mut ui, b"\x02W");
        ui.web_result(WebDo::Look, Ok(crate::web::Standing::Off { addr: "127.0.0.1:7717".into(), exposed: false }));
        assert_eq!(click(&mut ui, area, None, "s: start"), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        assert_eq!(click(&mut ui, area, None, "close"), []);
        assert_eq!(ui.mode, Mode::Normal);
        ui.web_running = Some("127.0.0.1:7717".into());
        keys(&mut ui, b"\x02:kill-server\r");
        assert_eq!(click(&mut ui, area, Some(10), "cancel"), []);
        assert_eq!(ui.mode, Mode::Normal);
        keys(&mut ui, b"\x02:kill-server\r");
        assert_eq!(click(&mut ui, area, Some(10), "d: detach"), [Effect::Detach]);
        keys(&mut ui, b"\x02:kill-server\r");
        assert_eq!(click(&mut ui, area, Some(10), "stop it and exit"), [Effect::Send(C2S::Command(Command::KillServer))]);

        // The welcome screen: an entry is opened.
        ui.web_running = None;
        ui.welcome();
        assert_eq!(click(&mut ui, area, None, "New local tab"), keys(&mut screen().0, b"\x02c"));
    }

    #[test]
    fn draws_panes_separator_and_status() {
        let mut ui = Ui::new(&Config::parse("hints = false").unwrap());
        let mut out = vec![];
        ui.on_server(S2C::Snapshot { pane: 1, rows: 3, cols: 5, data: b"left".to_vec() }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 2, rows: 3, cols: 6, data: b"\x1b[31mright".to_vec() }, &mut out);
        ui.on_server(
            S2C::View(View {
                rows: 4,
                cols: 12,
                windows: vec![WinInfo { index: 0, name: "zsh".into(), active: true, last: false }],
                panes: vec![
                    PaneInfo { id: 1, x: 0, y: 0, w: 5, h: 3, label: "local".into(), state: "local".into() },
                    PaneInfo { id: 2, x: 6, y: 0, w: 6, h: 3, label: "db".into(), state: "ssh".into() },
                ],
                focus: 2,
                zoomed: false,
                session: "0".into(),
                sessions: vec![],
            }),
            &mut out,
        );
        let area = Rect::new(0, 0, 12, 4);
        let mut buf = Buffer::empty(area);
        let cursor = draw(&ui, area, &mut buf);
        let line = |y: u16| (0..12).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        assert_eq!(line(0), "left │right ");
        assert_eq!(line(1), "     │      ");
        assert_eq!(line(3), " 0 ▸0 ● ssh ");
        assert_eq!(buf[(6, 0)].fg, Color::Indexed(1));
        assert_eq!(buf[(5, 0)].fg, Color::Indexed(75));
        // The session chip, the active tab, the state dot.
        assert_eq!((buf[(1, 3)].bg, buf[(3, 3)].fg, buf[(6, 3)].fg), (Color::Indexed(75), Color::Indexed(75), Color::Indexed(75)));
        // By the settings, other colours for all of that.
        let mut themed = Ui::new(&crate::config::Config::default());
        std::mem::swap(&mut themed, &mut ui);
        let cfg = "hints = false\n[theme]\naccent = \"#102030\"\nbar = \"red\"\nbar_text = \"bright-white\"\ntab = \"17\"\nline = \"3\"\n";
        themed.apply_config(&crate::config::Config::parse(cfg).unwrap());
        let mut buf = Buffer::empty(area);
        draw(&themed, area, &mut buf);
        let accent = Color::Rgb(16, 32, 48);
        assert_eq!((buf[(5, 0)].fg, buf[(1, 3)].bg, buf[(3, 3)].fg, buf[(3, 3)].bg), (accent, accent, accent, Color::Indexed(17)));
        assert_eq!((buf[(6, 3)].fg, buf[(6, 3)].bg, buf[(11, 3)].fg), (accent, Color::Indexed(1), Color::Indexed(15)));
        std::mem::swap(&mut themed, &mut ui);
        // With room: tabs on the left, the host and its state on the right.
        let area = Rect::new(0, 0, 40, 4);
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        let bar = (0..40).map(|x| buf[(x, 3)].symbol().to_string()).collect::<String>();
        assert_eq!(bar, format!(" 0 ▸0 zsh {:>30}", " db ● ssh "));
        assert_eq!(cursor, Some(Position::new(11, 0)));
        // The hints bar takes the last row, under the bar; the welcome
        // screen covers the panes.
        ui.hints_on = true;
        ui.hosts = vec!["alpha".into()];
        ui.welcome();
        let area = Rect::new(0, 0, 60, 16);
        let mut buf = Buffer::empty(area);
        let cursor = draw(&ui, area, &mut buf);
        let line = |y: u16| (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        let all: Vec<String> = (0..16).map(line).collect();
        assert!(all[14].starts_with(" 0 ▸0 zsh "), "{all:#?}");
        // Where not every hint fits, the way to all keys still does.
        assert!(all[15].starts_with(" ↑↓ move  Enter open  a-z type a host  C-b ? all keys"), "{all:#?}");
        assert!(all.iter().any(|l| l.contains("Local shells and SSH hosts")), "{all:#?}");
        assert!(all.iter().any(|l| l.contains("ssh") && l.contains("alpha") && l.contains("from your SSH config")), "{all:#?}");
        assert!(!all.iter().any(|l| l.contains("left")), "{all:#?}");
        // Nothing of the panes shows through, their colours included
        // ("right" was red), on any screen that covers them.
        let covered = |buf: &Buffer| !buf.content().iter().any(|c| c.fg == Color::Indexed(1));
        assert!(covered(&buf));
        let at = cursor.unwrap();
        assert!(all[at.y as usize].contains("Open") && all[at.y as usize].contains("host, user@host"), "{all:#?}");
        for mode in
            [Mode::Keys { level: crate::ui::Level::Prefix, scroll: 0, sel: None, back: Box::new(Mode::Normal) }, Mode::Tree { items: vec![], sel: 0 }]
        {
            ui.mode = mode;
            let mut buf = Buffer::empty(area);
            draw(&ui, area, &mut buf);
            assert!(covered(&buf) && buf[(0, 0)].symbol() != "l", "{:?}", ui.mode);
        }
        ui.mode = Mode::Normal;
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        assert_eq!(buf[(6, 0)].fg, Color::Indexed(1));
        let last = (0..60).map(|x| buf[(x, 15)].symbol().to_string()).collect::<String>();
        assert!(last.starts_with(" C-b  c new tab  S ssh host  F ssh from here  ? all keys "), "{last}");
        // Smaller than the view: must not panic.
        let area = Rect::new(0, 0, 3, 2);
        draw(&ui, area, &mut Buffer::empty(area));
        let area = Rect::new(0, 0, 60, 16);
        // No control character reaches the real terminal, from a pane (a
        // C1 control printed as a character) or from a name or a message.
        ui.on_server(S2C::Snapshot { pane: 1, rows: 3, cols: 5, data: "a\u{9b}31mb\u{9d}".as_bytes().to_vec() }, &mut out);
        ui.on_server(S2C::Message("no\x1b]52;c;eA==\x07pe\u{9b}2J".into()), &mut out);
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        let all: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(!all.contains(char::is_control), "{all:?}");
        assert!(all.contains("no]52;c;eA==pe2J"), "{all:?}");
        ui.message = None;
        ui.on_server(S2C::Confirm { id: 1, text: "open\x1b[2J x".into() }, &mut out);
        let mut buf = Buffer::empty(area);
        draw(&ui, area, &mut buf);
        let all: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(!all.contains(char::is_control) && all.contains(" ?  open[2J x — press C-b to answer"), "{all:?}");
    }
}
