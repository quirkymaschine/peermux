//! The terminal client: draws the server's view and turns keys into input
//! or commands. This is the only place key bindings are interpreted.

use crate::config::Config;
use crate::keys::Scanner;
use crate::proto::*;
use crate::route::Route;
use crate::server::socket_path;
use crate::ui::{Effect, Mode, Ui};
use anyhow::{Context, Result, bail};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use vt100::MouseProtocolMode;

pub async fn connect(path: &Path, start: Option<&str>) -> Result<UnixStream> {
    if let Ok(s) = UnixStream::connect(path).await {
        return Ok(s);
    }
    let Some(name) = start else {
        bail!("no peermux server on {}", path.display())
    };
    crate::util::spawn_detached(&["-L", name, "server"], Some(&path.with_extension("log")))?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(s) = UnixStream::connect(path).await {
            return Ok(s);
        }
    }
    bail!(
        "the peermux server did not start; see {}",
        path.with_extension("log").display()
    )
}

/// Is this terminal itself a peermux pane? Asks with XTVERSION, which travels
/// through any number of ssh hops; the DA1 query after it is answered by
/// every terminal and marks the end of the wait.
pub fn inside_peermux() -> bool {
    if std::env::var_os("PEERMUX").is_some() {
        return true;
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return false;
    }
    if crossterm::terminal::enable_raw_mode().is_err() {
        return false;
    }
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[>q\x1b[c");
    let _ = out.flush();
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(1000);
    loop {
        let left = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as i32;
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        if left == 0 || unsafe { libc::poll(&mut fd, 1, left) } <= 0 {
            break;
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
        // The DA1 answer: ESC [ ? … c
        if let Some(i) = got.windows(3).position(|w| w == b"\x1b[?")
            && got[i..].contains(&b'c')
        {
            break;
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
    got.windows(9).any(|w| w == b">|peermux")
}

/// `peermux open <target>`: from inside a pane, ask the peermux that owns the
/// pane; otherwise open it in the local server and attach.
pub async fn open(name: &str, target: &str, absolute: bool) -> Result<()> {
    let route = Route::parse(target)?;
    if let Some(sock) = std::env::var_os("PEERMUX") {
        let from_pane = std::env::var("PEERMUX_PANE")
            .ok()
            .and_then(|p| p.parse().ok());
        let mut s = connect(Path::new(&sock), None).await?;
        println!(
            "opened {}",
            open_on(&mut s, target, !absolute, from_pane).await?
        );
        return Ok(());
    }
    if inside_peermux() {
        let mode = if absolute { "abs" } else { "rel" };
        print!("\x1b]{};open;{};{}\x07", crate::term::OSC, mode, target);
        std::io::stdout().flush()?;
        println!("asked peermux to open {} (confirm it there)", route.label());
        return Ok(());
    }
    let path = socket_path(name)?;
    let mut s = connect(&path, Some(name)).await?;
    open_on(&mut s, target, false, None).await?;
    drop(s);
    attach(name, true).await
}

async fn open_on(
    s: &mut UnixStream,
    target: &str,
    relative: bool,
    from_pane: Option<PaneId>,
) -> Result<String> {
    write_frame(
        s,
        &C2S::Open {
            proto: PROTO_VERSION,
            target: target.into(),
            relative,
            from_pane,
        },
    )
    .await?;
    match read_frame::<_, S2C>(s).await? {
        Some(S2C::OpenResult(Ok(label))) => Ok(label),
        Some(S2C::OpenResult(Err(e))) => bail!("{e}"),
        _ => bail!("unexpected answer from the server"),
    }
}

pub async fn kill_server(name: &str) -> Result<()> {
    let mut s = connect(&socket_path(name)?, None).await?;
    write_frame(
        &mut s,
        &C2S::KillServer {
            proto: PROTO_VERSION,
        },
    )
    .await
}

/// What the outer terminal has been told to do on behalf of the focused pane.
#[derive(PartialEq, Clone, Copy)]
struct Outer {
    app_cursor: bool,
    app_keypad: bool,
    paste: bool,
    mouse: MouseProtocolMode,
}

const OUTER_OFF: Outer = Outer {
    app_cursor: false,
    app_keypad: false,
    paste: false,
    mouse: MouseProtocolMode::None,
};

impl Outer {
    fn wanted(ui: &Ui) -> Outer {
        match (ui.focused_screen(), &ui.mode) {
            (Some(s), Mode::Normal | Mode::Prefix) => Outer {
                app_cursor: s.application_cursor(),
                app_keypad: s.application_keypad(),
                paste: s.bracketed_paste(),
                mouse: s.mouse_protocol_mode(),
            },
            _ => OUTER_OFF,
        }
    }

    fn switch(self, to: Outer, out: &mut Vec<u8>) {
        if self.app_cursor != to.app_cursor {
            out.extend_from_slice(if to.app_cursor {
                b"\x1b[?1h"
            } else {
                b"\x1b[?1l"
            });
        }
        if self.app_keypad != to.app_keypad {
            out.extend_from_slice(if to.app_keypad { b"\x1b=" } else { b"\x1b>" });
        }
        if self.paste != to.paste {
            out.extend_from_slice(if to.paste {
                b"\x1b[?2004h"
            } else {
                b"\x1b[?2004l"
            });
        }
        if self.mouse != to.mouse {
            out.extend_from_slice(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l");
            match to.mouse {
                MouseProtocolMode::None => out.extend_from_slice(b"\x1b[?1006l"),
                MouseProtocolMode::Press | MouseProtocolMode::PressRelease => {
                    out.extend_from_slice(b"\x1b[?1000h\x1b[?1006h")
                }
                MouseProtocolMode::ButtonMotion => out.extend_from_slice(b"\x1b[?1002h\x1b[?1006h"),
                MouseProtocolMode::AnyMotion => out.extend_from_slice(b"\x1b[?1003h\x1b[?1006h"),
            }
        }
    }
}

struct Restore(Outer);

impl Drop for Restore {
    fn drop(&mut self) {
        let mut out = Vec::new();
        self.0.switch(OUTER_OFF, &mut out);
        out.extend_from_slice(b"\x1b[?25h\x1b[?1049l");
        let _ = std::io::stdout().write_all(&out);
        let _ = std::io::stdout().flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

pub async fn attach(name: &str, nest: bool) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("peermux needs a terminal");
    }
    if !nest && inside_peermux() {
        bail!(
            "this terminal is already a peermux pane: use `peermux open <host>` to open a tab next to it (or --nest to nest anyway)"
        );
    }
    let cfg = Config::load()?;
    let stream = connect(&socket_path(name)?, Some(name)).await?;
    let (mut rd, mut wr) = stream.into_split();

    crossterm::terminal::enable_raw_mode().context("entering raw mode")?;
    let mut restore = Restore(OUTER_OFF);
    std::io::stdout().write_all(b"\x1b[?1049h")?;
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))?;
    let (cols, rows) = crossterm::terminal::size()?;
    write_frame(
        &mut wr,
        &C2S::Hello {
            proto: PROTO_VERSION,
            rows,
            cols,
        },
    )
    .await?;

    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin().lock();
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if in_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let (srv_tx, mut srv_rx) = mpsc::unbounded_channel::<S2C>();
    tokio::spawn(async move {
        while let Ok(Some(m)) = read_frame::<_, S2C>(&mut rd).await {
            if srv_tx.send(m).is_err() {
                break;
            }
        }
    });
    let mut winch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;

    let mut ui = Ui::new(cfg.prefix_bytes()?, cfg.bindings(), cfg.scrollback);
    let mut scanner = Scanner::default();
    let mut effects = Vec::new();
    let bye;
    'main: loop {
        // A lone ESC is the Escape key only if nothing follows it shortly.
        let flush = async {
            if scanner.pending() {
                tokio::time::sleep(Duration::from_millis(40)).await
            } else {
                std::future::pending().await
            }
        };
        tokio::select! {
            bytes = in_rx.recv() => {
                let Some(bytes) = bytes else { bye = "[input closed]".to_string(); break };
                scanner.feed(&bytes);
                while let Some(u) = scanner.next(false) {
                    ui.on_unit(&u, &mut effects);
                }
            }
            _ = flush => {
                while let Some(u) = scanner.next(true) {
                    ui.on_unit(&u, &mut effects);
                }
            }
            msg = srv_rx.recv() => {
                let Some(msg) = msg else { bye = "[lost server]".to_string(); break };
                ui.on_server(msg, &mut effects);
                // Draw once for a burst of output.
                for _ in 0..256 {
                    match srv_rx.try_recv() {
                        Ok(m) => ui.on_server(m, &mut effects),
                        Err(_) => break,
                    }
                }
            }
            _ = winch.recv() => {
                let (cols, rows) = crossterm::terminal::size()?;
                effects.push(Effect::Send(C2S::Resize { rows, cols }));
            }
        }
        for e in effects.drain(..) {
            match e {
                Effect::Send(m) => write_frame(&mut wr, &m).await?,
                Effect::Detach => {
                    bye = "[detached]".to_string();
                    break 'main;
                }
                Effect::Exit(reason) => {
                    bye = reason;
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
        let want = Outer::wanted(&ui);
        if want != restore.0 {
            let mut out = Vec::new();
            restore.0.switch(want, &mut out);
            restore.0 = want;
            std::io::stdout().write_all(&out)?;
            std::io::stdout().flush()?;
        }
    }
    drop(terminal);
    drop(restore);
    println!("{bye}");
    Ok(())
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn put(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style) {
    let area = buf.area;
    if y < area.height && x < area.width {
        buf.set_stringn(x, y, text, (area.width - x) as usize, style);
    }
}

/// Draw the whole screen; returns where the cursor belongs, if visible.
pub fn draw(ui: &Ui, area: Rect, buf: &mut Buffer) -> Option<Position> {
    let (w, h) = (area.width, area.height);
    if w == 0 || h == 0 {
        return None;
    }
    let body = h - 1;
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
    let open = |x: i32, y: i32| {
        x >= 0
            && y >= 0
            && x < w as i32
            && y < body as i32
            && !covered[y as usize * w as usize + x as usize]
    };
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
            let fg = if near_focus[i] {
                Color::Green
            } else {
                Color::DarkGray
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
                let mut style = Style::default()
                    .fg(color(cell.fgcolor()))
                    .bg(color(cell.bgcolor()));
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
                let text = if cell.has_contents() {
                    cell.contents()
                } else {
                    " "
                };
                // A wide character in the last column has no room.
                if cell.is_wide() && col + 1 >= p.w {
                    continue;
                }
                buf[(x, y)].set_symbol(text).set_style(style);
            }
        }
        if p.id == ui.view.focus
            && matches!(ui.mode, Mode::Normal | Mode::Prefix)
            && !screen.hide_cursor()
            && screen.scrollback() == 0
        {
            let (r, c) = screen.cursor_position();
            if r < p.h && c < p.w && p.y + r < body && p.x + c < w {
                cursor = Some(Position::new(p.x + c, p.y + r));
            }
        }
    }

    if ui.mode == Mode::Keys {
        let style = Style::default();
        for y in 0..body {
            put(buf, 0, y, &" ".repeat(w as usize), style);
        }
        let width = 44u16;
        for (i, (k, v)) in ui.bindings.iter().enumerate() {
            let (col, row) = (
                (i / body.max(1) as usize) as u16,
                (i % body.max(1) as usize) as u16,
            );
            if col * width < w {
                let line: String = format!("{k:>8}  {v}")
                    .chars()
                    .take(width as usize - 1)
                    .collect();
                put(buf, col * width, row, &line, style);
            }
        }
    }

    // Status line, tmux style.
    let y = h - 1;
    let bar = Style::default().fg(Color::Black).bg(Color::Green);
    let alert = Style::default().fg(Color::Black).bg(Color::Yellow);
    let blank = " ".repeat(w as usize);
    match &ui.mode {
        Mode::Prompt { label, input, .. } => {
            let text = format!("{label} {input}");
            put(buf, 0, y, &blank, alert);
            put(buf, 0, y, &text, alert);
            cursor = Some(Position::new((text.chars().count() as u16).min(w - 1), y));
        }
        Mode::Confirm { text, .. } => {
            put(buf, 0, y, &blank, alert);
            put(buf, 0, y, text, alert);
        }
        _ if ui.message.is_some() => {
            put(buf, 0, y, &blank, alert);
            put(buf, 0, y, ui.message.as_deref().unwrap(), alert);
        }
        mode => {
            let mut left = String::from("[peermux] ");
            for win in &ui.view.windows {
                let flag = match (win.active, win.last) {
                    (true, _) if ui.view.zoomed => "*Z",
                    (true, _) => "*",
                    (_, true) => "-",
                    _ => "",
                };
                left.push_str(&format!("{}:{}{} ", win.index, win.name, flag));
            }
            let mut right = match ui.focused() {
                Some(p) => format!(" \"{}\" {} ", p.label, p.state),
                None => String::new(),
            };
            if *mode == Mode::Prefix {
                right.insert_str(0, " ^");
            }
            if let (Mode::Copy, Some(s)) = (mode, ui.focused_screen()) {
                right.insert_str(0, &format!(" [{}]", s.scrollback()));
            }
            put(buf, 0, y, &blank, bar);
            put(buf, 0, y, &left, bar);
            // The pane's state always shows; the window list gives way.
            let short = ui
                .focused()
                .map(|p| format!(" {} ", p.state))
                .unwrap_or_default();
            let lw = left.chars().count() as u16;
            let right = if right.chars().count() as u16 + lw <= w {
                right
            } else {
                short
            };
            let rw = (right.chars().count() as u16).min(w);
            put(buf, w - rw, y, &right, bar);
        }
    }
    cursor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_panes_separator_and_status() {
        let c = Config::default();
        let mut ui = Ui::new(vec![2], c.bindings(), 0);
        let mut out = vec![];
        ui.on_server(
            S2C::Snapshot {
                pane: 1,
                rows: 3,
                cols: 5,
                data: b"left".to_vec(),
            },
            &mut out,
        );
        ui.on_server(
            S2C::Snapshot {
                pane: 2,
                rows: 3,
                cols: 6,
                data: b"\x1b[31mright".to_vec(),
            },
            &mut out,
        );
        ui.on_server(
            S2C::View(View {
                rows: 4,
                cols: 12,
                windows: vec![WinInfo {
                    index: 0,
                    name: "zsh".into(),
                    active: true,
                    last: false,
                }],
                panes: vec![
                    PaneInfo {
                        id: 1,
                        x: 0,
                        y: 0,
                        w: 5,
                        h: 3,
                        label: "local".into(),
                        state: "local".into(),
                    },
                    PaneInfo {
                        id: 2,
                        x: 6,
                        y: 0,
                        w: 6,
                        h: 3,
                        label: "db".into(),
                        state: "ssh".into(),
                    },
                ],
                focus: 2,
                zoomed: false,
            }),
            &mut out,
        );
        let area = Rect::new(0, 0, 12, 4);
        let mut buf = Buffer::empty(area);
        let cursor = draw(&ui, area, &mut buf);
        let line = |y: u16| {
            (0..12)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        assert_eq!(line(0), "left │right ");
        assert_eq!(line(1), "     │      ");
        assert_eq!(line(3), "[peermu ssh ");
        assert_eq!(buf[(6, 0)].fg, Color::Indexed(1));
        assert_eq!(buf[(5, 0)].fg, Color::Green);
        assert_eq!(cursor, Some(Position::new(11, 0)));
        // Smaller than the view: must not panic.
        let area = Rect::new(0, 0, 3, 2);
        draw(&ui, area, &mut Buffer::empty(area));
    }
}
