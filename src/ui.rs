//! The client's interface state: what a key means right now. Pure, so it can
//! be tested without a terminal.

use crate::command::{self, Command, PaneSel, SwitchTo, WebOp};
use crate::config::Config;
use crate::keys::{Mouse, ignorable, key_bytes, key_name, kitty_bytes, parse_mouse};
use crate::proto::*;
use crate::term::{Mirror, mirror};
use crate::web::Standing;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::keys::{PASTE_END, PASTE_START};

#[derive(Debug, PartialEq)]
pub enum Confirming {
    Local(Vec<String>),
    Server(u64),
}

/// The copy-mode cursor. Rows count from the top of the history.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct CopyState {
    pub row: usize,
    pub col: u16,
    pub sel: Option<(usize, u16)>,
}

/// A mouse button held down, and what it took hold of.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Press {
    /// In a pane, at this row of its history and column; `moved` once the
    /// pointer has left that cell.
    Pane { id: PaneId, row: usize, col: u16, moved: bool },
    /// On the line right of a pane (`horizontal`) or below it.
    Divider { pane: PaneId, horizontal: bool },
}

/// Two clicks on a cell within this are a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

#[derive(Debug, PartialEq, Clone)]
pub struct TreeItem {
    pub session: String,
    pub window: Option<usize>,
    pub text: String,
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Normal,
    Prefix,
    /// Just after a repeatable binding: it can be pressed again bare.
    Repeat,
    Prompt {
        label: String,
        input: String,
        template: Option<String>,
    },
    Confirm {
        text: String,
        action: Confirming,
    },
    Copy(CopyState),
    /// The list of keys, `scroll` rows down.
    Keys {
        scroll: usize,
    },
    Tree {
        items: Vec<TreeItem>,
        sel: usize,
    },
    /// The first screen: what to open. `input` narrows the list, or names
    /// a host that is not on it.
    Welcome {
        input: String,
        sel: usize,
    },
    /// `peermux web` for this server: what it is doing, and keys for it.
    Web(WebPanel),
    /// Something that would end the peermux server, and with it the web
    /// server started from inside it, at `addr`: asked about first.
    Leave {
        addr: String,
        command: Command,
    },
}

/// What the client is to do about `peermux web`; it answers with
/// `Ui::web_result`.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WebDo {
    /// Only say how it stands.
    Look,
    Start {
        exposed_ok: bool,
    },
    Stop,
    Renew,
}

/// A yes or no the panel waits for.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WebAsk {
    /// Start where other machines can reach it.
    Exposed,
    /// A new passphrase: every browser is signed out.
    Renew,
    /// Stop with browsers signed in.
    Stop,
}

#[derive(Debug, PartialEq, Default)]
pub struct WebPanel {
    /// None until the client has looked.
    pub standing: Option<Standing>,
    /// The passphrase is drawn; otherwise only that there is one.
    pub shown: bool,
    pub ask: Option<WebAsk>,
    /// What the last key came to, or why it did not.
    pub note: Option<String>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct WelcomeItem {
    pub kind: String,
    pub text: String,
    pub note: String,
    /// What choosing it asks of the server; nothing for "stay here".
    pub command: Option<Command>,
}

/// What a click on something drawn does.
#[derive(Debug, PartialEq, Clone)]
pub enum Act {
    /// As if this key was pressed, in whatever mode the client is in.
    Key(Vec<u8>),
    /// The binding of this key after the prefix.
    Bound(String),
    /// The prefix itself.
    Prefix,
    /// This entry of the list on screen, chosen.
    Pick(usize),
}

/// A stretch of one row of the screen that a click acts on. They are
/// noted as each frame is drawn, so that what can be clicked is exactly
/// what is on screen.
#[derive(Debug, PartialEq, Clone)]
pub struct Zone {
    pub x0: u16,
    pub x1: u16,
    pub y: u16,
    pub act: Act,
}

/// One hint: its keys as shown, each with what a click on it does, what
/// goes between them, and what they do in words.
pub struct Hint {
    pub parts: Vec<(String, Option<Act>)>,
    pub sep: &'static str,
    pub what: String,
}

impl Hint {
    pub fn keys(&self) -> String {
        self.parts.iter().map(|(shown, _)| shown.as_str()).collect::<Vec<_>>().join(self.sep)
    }
}

/// What the keys do in the current mode, for the hints bar: an optional
/// leading key (the prefix) and then the hints.
pub struct Hints {
    pub lead: Option<String>,
    pub items: Vec<Hint>,
}

fn pretty(key: &str) -> String {
    match key {
        "Left" => "←".into(),
        "Right" => "→".into(),
        "Up" => "↑".into(),
        "Down" => "↓".into(),
        "PPage" => "PgUp".into(),
        "NPage" => "PgDn".into(),
        k => k.to_string(),
    }
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Send(C2S),
    Detach,
    Exit(String),
    /// Text for the clipboard.
    Copy(String),
    Web(WebDo),
    Transfer(Xfer),
}

/// A copy between this machine and a pane's host, asked for in the client.
#[derive(Debug, Clone, PartialEq)]
pub struct Xfer {
    pub pane: PaneId,
    /// From here to there.
    pub up: bool,
    pub recursive: bool,
    pub force: bool,
    pub from: String,
    pub to: Option<String>,
}

pub struct Ui {
    prefix: Vec<u8>,
    pub prefix_name: String,
    pub bindings: BTreeMap<String, String>,
    /// What `[keys]` in the config says, for making `bindings` again when
    /// the prefix changes.
    user_keys: BTreeMap<String, String>,
    defaults: BTreeMap<String, String>,
    /// Draw the hints bar.
    pub hints_on: bool,
    /// How wide this client's own screen is, when that is known. The
    /// view's width is the server's, and may be another client's.
    pub screen_cols: Option<u16>,
    /// Hosts the welcome screen offers.
    pub hosts: Vec<String>,
    /// Saved aliases for the welcome screen: name and route.
    pub aliases: Vec<(String, String)>,
    repeat: Vec<String>,
    /// Goes up each time repeat mode is (re)entered, to restart its timer.
    pub repeat_seq: u64,
    pub mouse_on: bool,
    press: Option<Press>,
    /// The last click: where, when, and how many in a row it made.
    last_click: Option<(u16, u16, Instant, u8)>,
    /// What was last copied here, for the middle button.
    last_copy: Option<String>,
    /// A pane the wheel was turned over while another had the focus.
    pending_wheel: Option<PaneId>,
    /// What the server said of itself; see `SERVER_LEVEL`.
    server_level: u32,
    scrollback: usize,
    pub mode: Mode,
    in_paste: bool,
    pub view: View,
    pub parsers: HashMap<PaneId, Mirror>,
    pub message: Option<String>,
    /// A copy that is going, as the status bar says it.
    pub transfer: Option<String>,
    confirms: VecDeque<(u64, String)>,
    /// This client sits at a terminal of this machine: not the web page's,
    /// not reached over SSH, not inside a pane. Only such a one may start
    /// or steer `peermux web`, or see its passphrase.
    pub local: bool,
    /// Where a `peermux web` started from inside peermux is listening: it
    /// ends when the server does, so leaving asks first.
    pub web_running: Option<String>,
    /// What the last frame drew to be clicked.
    pub zones: std::cell::RefCell<Vec<Zone>>,
    /// The mode that frame was drawn in: a click that comes after the mode
    /// changed and before the next frame is on nothing.
    pub zones_mode: std::cell::Cell<Option<std::mem::Discriminant<Mode>>>,
}

fn forward(out: &mut Vec<Effect>, bytes: &[u8]) {
    if let Some(Effect::Send(C2S::Input(v))) = out.last_mut() {
        v.extend_from_slice(bytes);
    } else {
        out.push(Effect::Send(C2S::Input(bytes.to_vec())));
    }
}

/// The left of the status line: the session, then one tab per window, the
/// active one marked `▸` and the one before it `·`. Also where each tab sits
/// (start column, end column, window index); the session takes what is
/// before the first.
pub fn status_left(view: &View) -> (String, Vec<(u16, u16, usize)>) {
    let mut left = format!(" {} ", view.session);
    let mut spans = Vec::new();
    for win in &view.windows {
        let mark = match (win.active, win.last) {
            (true, _) => '▸',
            (_, true) => '·',
            _ => ' ',
        };
        let start = left.chars().count() as u16;
        left.push_str(&format!("{mark}{} {} ", win.index, win.name));
        spans.push((start, left.chars().count() as u16, win.index));
    }
    (left, spans)
}

/// What a cell shows, for copying and word motion.
fn cell_text(screen: &vt100::Screen, row: u16, col: u16) -> &str {
    match screen.cell(row, col) {
        Some(c) if c.is_wide_continuation() => "",
        Some(c) if c.has_contents() => c.contents(),
        _ => " ",
    }
}

impl Ui {
    pub fn new(cfg: &Config) -> Self {
        Ui {
            prefix: key_bytes(&cfg.prefix).unwrap_or_else(|| vec![2]),
            prefix_name: cfg.prefix.clone(),
            bindings: cfg.bindings(),
            user_keys: cfg.keys.clone(),
            defaults: crate::keys::default_bindings(),
            hints_on: cfg.hints,
            hosts: Vec::new(),
            aliases: Vec::new(),
            repeat: cfg.repeat.clone(),
            repeat_seq: 0,
            mouse_on: cfg.mouse,
            press: None,
            last_click: None,
            last_copy: None,
            pending_wheel: None,
            server_level: 0,
            scrollback: cfg.scrollback,
            mode: Mode::Normal,
            in_paste: false,
            screen_cols: None,
            view: View::default(),
            parsers: HashMap::new(),
            message: None,
            transfer: None,
            confirms: VecDeque::new(),
            local: true,
            web_running: None,
            zones: Default::default(),
            zones_mode: Default::default(),
        }
    }

    /// The key that now does what `default_key` does out of the box, as
    /// the bar shows it, and what a click on it does.
    fn part_for(&self, default_key: &str) -> Option<(String, Option<Act>)> {
        let cmd = self.defaults.get(default_key)?;
        let key = match self.bindings.get(default_key) {
            Some(now) if now == cmd => default_key,
            _ => self.bindings.iter().find(|(_, v)| *v == cmd).map(|(k, _)| k.as_str())?,
        };
        Some((pretty(key), Some(Act::Bound(key.to_string()))))
    }

    /// Several default keys as one hint: all that are still bound.
    fn hint_for(&self, default_keys: &[&str], sep: &'static str, what: String) -> Option<Hint> {
        let parts: Vec<_> = default_keys.iter().filter_map(|k| self.part_for(k)).collect();
        (!parts.is_empty()).then_some(Hint { parts, sep, what })
    }

    pub fn hints(&self) -> Hints {
        // Keys of a mode of its own: a click is the key itself. One with
        // nothing to send is only shown.
        let fixed = |parts: &[(&str, &[u8])], sep: &'static str, what: String| Hint {
            parts: parts.iter().map(|(shown, bytes)| (shown.to_string(), (!bytes.is_empty()).then(|| Act::Key(bytes.to_vec())))).collect(),
            sep,
            what,
        };
        let arrows = "←↑↓→";
        let (up, down): (&[u8], &[u8]) = (b"\x1b[A", b"\x1b[B");
        match &self.mode {
            Mode::Normal | Mode::Prefix => {
                // Only a pane on another host has a route to save.
                let remote = self.focused().is_some_and(|p| p.state != "local");
                let list = [
                    self.hint_for(&["c"], "", msg!("hint.new_tab")),
                    self.hint_for(&["S"], "", msg!("hint.ssh")),
                    self.hint_for(&["F"], "", msg!("hint.ssh_here")),
                    self.hint_for(&["A"], "", msg!("hint.save_alias")).filter(|_| remote),
                    self.hint_for(&["U", "D"], " ", msg!("hint.files")).filter(|_| remote),
                    self.hint_for(&["%", "\""], " ", msg!("hint.split")),
                    self.hint_for(&["Left", "Up", "Down", "Right"], "", msg!("hint.pane")),
                    self.hint_for(&["n", "p"], " ", msg!("hint.next_prev")),
                    self.hint_for(&["z"], "", msg!("hint.zoom")),
                    self.hint_for(&["["], "", msg!("hint.copy_mode")),
                    self.hint_for(&["w"], "", msg!("hint.sessions")),
                    self.hint_for(&["d"], "", msg!("hint.detach")),
                    self.hint_for(&["?"], "", msg!("hint.all_keys")),
                ];
                Hints { lead: Some(self.prefix_name.clone()), items: list.into_iter().flatten().collect() }
            }
            Mode::Repeat => Hints {
                lead: None,
                items: [(format!("C-{arrows}"), msg!("hint.resize")), (format!("M-{arrows}"), msg!("hint.resize_more"))]
                    .into_iter()
                    .filter(|(k, _)| self.repeat.iter().any(|r| r.starts_with(&k[..2])))
                    .map(|(k, what)| fixed(&[(&k, b"")], "", what))
                    .collect(),
            },
            Mode::Prompt { .. } => Hints {
                lead: None,
                items: vec![
                    fixed(&[("Enter", b"\r")], "", msg!("hint.run")),
                    fixed(&[("Esc", b"\x1b")], "", msg!("hint.cancel")),
                    fixed(&[("C-u", b"\x15")], "", msg!("hint.clear")),
                ],
            },
            Mode::Confirm { .. } => Hints {
                lead: None,
                items: vec![fixed(&[("y", b"y")], "", msg!("hint.yes")), fixed(&[(&msg!("hint.other_key"), b"n")], "", msg!("hint.no"))],
            },
            Mode::Copy(_) => Hints {
                lead: None,
                items: vec![
                    fixed(&[(&format!("{arrows} hjkl"), b"")], "", msg!("hint.move")),
                    fixed(&[("w", b"w"), ("b", b"b")], " ", msg!("hint.word")),
                    fixed(&[("0", b"0"), ("$", b"$")], " ", msg!("hint.line_ends")),
                    fixed(&[("g", b"g"), ("G", b"G")], " ", msg!("hint.top_bottom")),
                    fixed(&[("Space", b" ")], "", msg!("hint.select")),
                    fixed(&[("Enter", b"\r")], "", msg!("hint.copy")),
                    fixed(&[("q", b"q")], "", msg!("hint.quit")),
                ],
            },
            Mode::Keys { .. } => Hints {
                lead: None,
                items: vec![
                    fixed(&[("↑", up), ("↓", down), (" PgUp", b"\x1b[5~"), (" PgDn", b"\x1b[6~")], "", msg!("hint.scroll")),
                    fixed(&[("q", b"q")], "", msg!("hint.close")),
                ],
            },
            Mode::Tree { .. } => Hints {
                lead: None,
                items: vec![
                    fixed(&[("↑", up), ("↓", down)], "", msg!("hint.move")),
                    fixed(&[("Enter", b"\r")], "", msg!("hint.switch")),
                    fixed(&[("q", b"q")], "", msg!("hint.close")),
                ],
            },
            Mode::Web(_) => Hints {
                lead: None,
                items: vec![
                    fixed(&[("s", b"s")], "", msg!("hint.web_start_stop")),
                    fixed(&[("n", b"n")], "", msg!("hint.web_new")),
                    fixed(&[("p", b"p")], "", msg!("hint.web_show")),
                    fixed(&[("y", b"y")], "", msg!("hint.copy")),
                    fixed(&[("q", b"q")], "", msg!("hint.close")),
                ],
            },
            Mode::Leave { .. } => Hints {
                lead: None,
                items: vec![
                    fixed(&[("x", b"x")], "", msg!("hint.leave_exit")),
                    fixed(&[("d", b"d")], "", msg!("hint.detach")),
                    fixed(&[("Esc", b"\x1b")], "", msg!("hint.cancel")),
                ],
            },
            Mode::Welcome { .. } => Hints {
                lead: None,
                items: vec![
                    fixed(&[("↑", up), ("↓", down)], "", msg!("hint.move")),
                    fixed(&[("Enter", b"\r")], "", msg!("hint.open")),
                    fixed(&[("a-z", b"")], "", msg!("hint.type_host")),
                    fixed(&[("Esc", b"\x1b")], "", msg!("hint.close")),
                    fixed(&[(&format!("{} ?", self.prefix_name), b"")], "", msg!("hint.all_keys")),
                ],
            },
        }
    }

    /// Something drawn that a click acts on; see `Zone`.
    pub fn zone(&self, x0: u16, x1: u16, y: u16, act: Act) {
        self.zones.borrow_mut().push(Zone { x0, x1, y, act });
    }

    /// A press on something that was drawn to be clicked: done, and true.
    /// Anything else the mouse does over such a thing is true as well, and
    /// does nothing; the wheel and a drag that began elsewhere pass on.
    fn click(&mut self, m: Mouse, out: &mut Vec<Effect>) -> bool {
        if !self.mouse_on || m.b & 64 != 0 || self.press.is_some() {
            return false;
        }
        if self.zones_mode.get() != Some(std::mem::discriminant(&self.mode)) {
            return false;
        }
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        let Some(act) = self.zones.borrow().iter().find(|z| z.y == y && x >= z.x0 && x < z.x1).map(|z| z.act.clone()) else { return false };
        if m.release || m.b & 32 != 0 || m.b & 3 != 0 {
            return true;
        }
        match act {
            Act::Key(bytes) => self.on_unit(&bytes, out),
            Act::Prefix => self.press_prefix(out),
            Act::Bound(key) => {
                self.leave_copy();
                self.mode = Mode::Normal;
                self.message = None;
                self.bound(&key, out);
            }
            Act::Pick(i) => {
                if let Mode::Tree { sel, .. } | Mode::Welcome { sel, .. } = &mut self.mode {
                    *sel = i;
                    self.on_unit(b"\r", out);
                }
            }
        }
        true
    }

    /// The bindings as the key list shows them: the key, and what it does
    /// with the asking left out (`…` is what a prompt will ask for, `?` a
    /// confirmation).
    ///
    /// Each entry: the key, what it does in plain words, and the command
    /// behind it. A binding the words do not cover has the command alone.
    pub fn key_list(&self) -> Vec<(String, String, String)> {
        let show = |cmd: &String| match command::parse_str(cmd) {
            Ok(Command::CommandPrompt { template: Some(t), .. }) => t.replace("'%%'", "…").replace("%%", "…"),
            // A command that is typed as far as its name.
            Ok(Command::CommandPrompt { template: None, initial: Some(typed), .. }) => format!("{} …", typed.trim()),
            Ok(Command::ConfirmBefore { command, .. }) => format!("{} ?", command.join(" ")),
            Ok(Command::SaveAlias { name: None, .. }) => format!("{cmd} …"),
            _ => cmd.clone(),
        };
        self.bindings
            .iter()
            .map(|(k, v)| {
                let command = show(v);
                match describe(&command) {
                    Some(words) => (pretty(k), words, command),
                    None => (pretty(k), command, String::new()),
                }
            })
            .collect()
    }

    /// How the key list is laid out on a screen `w` wide: (columns, column
    /// width, rows, width of the keys). Every entry fits whole; what does
    /// not fit in height is reached by scrolling.
    pub fn key_layout(&self, w: u16) -> (usize, usize, usize, usize) {
        let list = self.key_list();
        let keys = list.iter().map(|(k, _, _)| k.chars().count()).max().unwrap_or(1);
        let widest = list.iter().map(|(_, v, c)| v.chars().count() + if c.is_empty() { 0 } else { c.chars().count() + 2 }).max().unwrap_or(1);
        let colw = (keys + widest + 6).min((w as usize).max(1));
        let cols = ((w as usize) / colw).max(1);
        (cols, colw, list.len().div_ceil(cols), keys)
    }

    /// Rows of the key list a screen shows: all but the bar and a heading.
    pub fn key_page(&self) -> usize {
        (self.view.rows.saturating_sub(2) as usize).max(1)
    }

    /// Start on the welcome screen.
    pub fn welcome(&mut self) {
        self.mode = Mode::Welcome { input: String::new(), sel: 0 };
    }

    /// What the welcome screen lists for what has been typed.
    pub fn welcome_items(&self, input: &str) -> Vec<WelcomeItem> {
        let mut items = Vec::new();
        let (session, local, ssh) = (msg!("welcome.kind.session"), msg!("welcome.kind.local"), msg!("welcome.kind.ssh"));
        let alias = msg!("welcome.kind.alias");
        for s in &self.view.sessions {
            let here = s.name == self.view.session;
            items.push(WelcomeItem {
                kind: session.clone(),
                text: if here { msg!("welcome.continue", name = &s.name) } else { msg!("welcome.switch", name = &s.name) },
                note: msg!("welcome.windows", count = s.windows.len()),
                command: (!here).then(|| Command::SwitchClient(SwitchTo::Target { session: s.name.clone(), window: None })),
            });
        }
        // The session being shown comes first: Enter alone carries on.
        items.sort_by_key(|i| i.command.is_some());
        items.push(WelcomeItem {
            kind: local.clone(),
            text: msg!("welcome.new_tab"),
            note: String::new(),
            command: Some(Command::NewWindow { target: None, relative: false }),
        });
        items.push(WelcomeItem { kind: session, text: msg!("welcome.new_session"), note: String::new(), command: Some(Command::NewSession(None)) });
        let open = |host: &str, note: String| WelcomeItem {
            kind: ssh.clone(),
            text: host.to_string(),
            note,
            command: Some(Command::NewWindow { target: Some(host.to_string()), relative: false }),
        };
        items.extend(self.aliases.iter().map(|(name, route)| {
            let target = format!("{}{name}", crate::alias::MARK);
            WelcomeItem {
                kind: alias.clone(),
                text: target.clone(),
                note: route.clone(),
                command: Some(Command::NewWindow { target: Some(target), relative: false }),
            }
        }));
        items.extend(self.hosts.iter().map(|h| open(h, msg!("welcome.from_ssh_config"))));
        let needle = input.trim().to_lowercase();
        if !needle.is_empty() {
            // An alias is found by its route as well as by its name.
            items.retain(|i| i.text.to_lowercase().contains(&needle) || (i.kind == alias && i.note.to_lowercase().contains(&needle)));
            // Something was typed: hosts are the likelier meaning.
            items.sort_by_key(|i| i.kind != ssh && i.kind != alias);
            if !self.hosts.iter().any(|h| h == input.trim()) && !items.iter().any(|i| i.kind == alias && i.text == input.trim()) {
                items.push(open(input.trim(), msg!("welcome.as_typed")));
            }
        }
        items
    }

    pub fn focused(&self) -> Option<&PaneInfo> {
        self.view.panes.iter().find(|p| p.id == self.view.focus)
    }

    pub fn focused_screen(&self) -> Option<&vt100::Screen> {
        self.parsers.get(&self.view.focus).map(|p| p.screen())
    }

    /// The kitty keyboard flags the focused pane's program asked for.
    pub fn focused_kitty(&self) -> u8 {
        self.parsers.get(&self.view.focus).map(|p| p.callbacks().kitty.flags(p.screen().alternate_screen())).unwrap_or(0)
    }

    fn is_prefix(&self, unit: &[u8]) -> bool {
        unit == self.prefix || (unit.ends_with(b"u") && !ignorable(unit) && key_name(unit).as_deref() == Some(&self.prefix_name))
    }

    /// One key or escape sequence from the terminal.
    pub fn on_unit(&mut self, unit: &[u8], out: &mut Vec<Effect>) {
        // The outer terminal always marks what is pasted, so pasted text
        // is never read as keys: it cannot press the prefix or answer a
        // question, whatever it contains.
        if self.in_paste || unit == PASTE_START {
            let marker = if self.in_paste { unit == PASTE_END } else { true };
            self.in_paste = !(marker && unit == PASTE_END);
            // The pane gets the markers only if it asked for them.
            let wanted = !marker || self.focused_screen().is_some_and(|s| s.bracketed_paste());
            match &mut self.mode {
                Mode::Normal if wanted => forward(out, unit),
                Mode::Prompt { input, .. } | Mode::Welcome { input, .. } if !marker => {
                    input.extend(String::from_utf8_lossy(unit).chars().filter(|c| !c.is_control()));
                }
                _ => {}
            }
            return;
        }
        if let Some(m) = parse_mouse(unit) {
            if self.click(m, out) {
            } else if matches!(self.mode, Mode::Normal | Mode::Copy(_) | Mode::Repeat) {
                self.mouse(m, out);
            } else if m.b & 64 != 0 && self.mouse_on {
                // The wheel in a list: as its arrow keys.
                let rows = match self.mode {
                    Mode::Tree { .. } | Mode::Welcome { .. } => 1,
                    Mode::Keys { .. } => 3,
                    _ => 0,
                };
                for _ in 0..rows {
                    self.on_unit(if m.b & 1 == 0 { b"\x1b[A" } else { b"\x1b[B" }, out);
                }
            }
            return;
        }
        // In any mode but the plain one, key releases and bare modifiers
        // (which a pane may have asked the terminal to report) mean nothing.
        if self.mode != Mode::Normal && ignorable(unit) {
            return;
        }
        self.message = None;
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => {
                if self.is_prefix(unit) {
                    // A question from the server waits here: what is being
                    // typed keeps going to the pane, and only the prefix,
                    // which no program's output can press, opens it.
                    match self.confirms.pop_front().map(|(id, question)| (id, msg!("ui.ask", question = question))) {
                        Some((id, text)) if self.fits(&text) => self.mode = Mode::Confirm { text, action: Confirming::Server(id) },
                        // Never a yes to something that cannot be read whole.
                        Some((id, _)) => self.refuse_unread(id, out),
                        None => self.mode = Mode::Prefix,
                    }
                } else {
                    forward(out, unit);
                }
            }
            Mode::Prefix => {
                if let Some(key) = key_name(unit) {
                    self.bound(&key, out);
                }
            }
            Mode::Repeat => match key_name(unit) {
                Some(key) if self.repeat.contains(&key) && self.bindings.contains_key(&key) => self.bound(&key, out),
                _ => self.on_unit(unit, out),
            },
            Mode::Prompt { label, mut input, template } => match key_name(unit).as_deref() {
                Some("Enter") => {
                    if !input.is_empty() {
                        let cmd = match template {
                            Some(t) => t.replace("%%", &input),
                            None => input,
                        };
                        self.run(&cmd, out);
                    }
                }
                Some("Escape") | Some("C-c") => {}
                other => {
                    match other {
                        Some("BSpace") => {
                            input.pop();
                        }
                        Some("C-u") => input.clear(),
                        Some("Space") => input.push(' '),
                        Some(k) if k.chars().count() == 1 => input.push_str(k),
                        _ => {}
                    }
                    self.mode = Mode::Prompt { label, input, template };
                }
            },
            Mode::Confirm { action, text } => {
                let yes = matches!(key_name(unit).as_deref(), Some("y") | Some("Y"));
                match action {
                    // The screen may have become narrower since it was asked.
                    Confirming::Server(id) if yes && !self.fits(&text) => self.refuse_unread(id, out),
                    Confirming::Local(cmd) if yes => match command::parse(&cmd) {
                        Ok(c) => self.exec(c, out),
                        Err(e) => self.message = Some(e.to_string()),
                    },
                    Confirming::Local(_) => {}
                    Confirming::Server(id) => out.push(Effect::Send(C2S::Confirm { id, yes })),
                }
            }
            Mode::Copy(state) => self.copy_key(state, key_name(unit).as_deref(), out),
            Mode::Keys { mut scroll } => {
                let page = self.key_page();
                let max = self.key_layout(self.view.cols).2.saturating_sub(page);
                match key_name(unit).as_deref() {
                    Some("q") | Some("Escape") | Some("Enter") | Some("C-c") => {}
                    key => {
                        match key {
                            Some("Up") | Some("k") => scroll = scroll.saturating_sub(1),
                            Some("Down") | Some("j") => scroll += 1,
                            Some("PPage") | Some("C-b") => scroll = scroll.saturating_sub(page),
                            Some("NPage") | Some("C-f") | Some("Space") => scroll += page,
                            Some("g") | Some("Home") => scroll = 0,
                            Some("G") | Some("End") => scroll = max,
                            _ => {}
                        }
                        self.mode = Mode::Keys { scroll: scroll.min(max) };
                    }
                }
            }
            // The prefix works from the welcome screen as from a pane: it
            // closes the screen and the next key is a command.
            Mode::Welcome { .. } if self.is_prefix(unit) => self.mode = Mode::Prefix,
            Mode::Welcome { mut input, mut sel } => {
                let items = self.welcome_items(&input);
                sel = sel.min(items.len().saturating_sub(1));
                match key_name(unit).as_deref() {
                    Some("Enter") => {
                        if let Some(cmd) = items.get(sel).and_then(|i| i.command.clone()) {
                            out.push(Effect::Send(C2S::Command(cmd)));
                        }
                    }
                    Some("Escape") | Some("C-c") => {}
                    key => {
                        match key {
                            Some("Up") | Some("C-p") => sel = sel.saturating_sub(1),
                            Some("Down") | Some("C-n") | Some("Tab") => sel = (sel + 1).min(items.len().saturating_sub(1)),
                            Some("BSpace") => {
                                input.pop();
                                sel = 0;
                            }
                            Some("C-u") => {
                                input.clear();
                                sel = 0;
                            }
                            Some(k) if k.chars().count() == 1 => {
                                input.push_str(k);
                                sel = 0;
                            }
                            _ => {}
                        }
                        self.mode = Mode::Welcome { input, sel };
                    }
                }
            }
            Mode::Web(mut p) => {
                let key = key_name(unit);
                p.note = None;
                if let Some(ask) = p.ask.take() {
                    if matches!(key.as_deref(), Some("y") | Some("Y")) {
                        out.push(Effect::Web(match ask {
                            WebAsk::Exposed => WebDo::Start { exposed_ok: true },
                            WebAsk::Renew => WebDo::Renew,
                            WebAsk::Stop => WebDo::Stop,
                        }));
                    }
                    self.mode = Mode::Web(p);
                } else if !matches!(key.as_deref(), Some("q") | Some("Escape") | Some("C-c")) {
                    match (key.as_deref(), &p.standing) {
                        (Some("r"), _) => out.push(Effect::Web(WebDo::Look)),
                        (Some("s") | Some("Enter"), Some(Standing::Off { exposed: true, .. })) => p.ask = Some(WebAsk::Exposed),
                        (Some("s") | Some("Enter"), Some(Standing::Off { .. })) => out.push(Effect::Web(WebDo::Start { exposed_ok: false })),
                        (Some("s"), Some(Standing::On(r))) if r.browsers > 0 => p.ask = Some(WebAsk::Stop),
                        (Some("s"), Some(Standing::On(_))) => out.push(Effect::Web(WebDo::Stop)),
                        (Some("n"), Some(Standing::On(_))) => p.ask = Some(WebAsk::Renew),
                        (Some("p"), Some(Standing::On(_))) => p.shown = !p.shown,
                        // To the clipboard without ever being on screen.
                        (Some("y"), Some(Standing::On(r))) => {
                            out.push(Effect::Copy(r.words.clone()));
                            p.note = Some(msg!("ui.web.copied"));
                        }
                        _ => {}
                    }
                    self.mode = Mode::Web(p);
                }
            }
            Mode::Leave { command, .. } => match key_name(unit).as_deref() {
                // Straight to the server: it has been asked about.
                Some("x") | Some("X") => out.push(Effect::Send(C2S::Command(command))),
                Some("d") | Some("D") => out.push(Effect::Detach),
                _ => {}
            },
            Mode::Tree { items, mut sel } => match key_name(unit).as_deref() {
                Some("Enter") => {
                    if let Some(it) = items.get(sel) {
                        out.push(Effect::Send(C2S::Command(Command::SwitchClient(SwitchTo::Target {
                            session: it.session.clone(),
                            window: it.window,
                        }))));
                    }
                }
                Some("q") | Some("Escape") | Some("C-c") => {}
                key => {
                    match key {
                        Some("Up") | Some("k") => sel = sel.saturating_sub(1),
                        Some("Down") | Some("j") => sel = (sel + 1).min(items.len().saturating_sub(1)),
                        _ => {}
                    }
                    self.mode = Mode::Tree { items, sel };
                }
            },
        }
    }

    /// Run the binding for `key`, if any; a repeatable one leaves the door
    /// open for another press without the prefix.
    fn bound(&mut self, key: &str, out: &mut Vec<Effect>) {
        let Some(cmd) = self.bindings.get(key).cloned() else { return };
        self.run(&cmd, out);
        if self.mode == Mode::Normal && self.repeat.iter().any(|k| k == key) {
            self.mode = Mode::Repeat;
            self.repeat_seq += 1;
        }
    }

    /// The repeat window has passed.
    pub fn end_repeat(&mut self) {
        if self.mode == Mode::Repeat {
            self.mode = Mode::Normal;
        }
    }

    /// Does a question fit on the bar whole, after its mark, on the
    /// screen it is read on?
    pub fn fits(&self, text: &str) -> bool {
        let cols = self.screen_cols.map_or(self.view.cols, |own| own.min(self.view.cols));
        text.chars().count() + 5 <= cols as usize
    }

    fn refuse_unread(&mut self, id: u64, out: &mut Vec<Effect>) {
        out.push(Effect::Send(C2S::Confirm { id, yes: false }));
        self.message = Some(msg!("ui.ask_too_long"));
    }

    /// The question waiting for an answer, as the bar announces it.
    pub fn asking(&self) -> Option<String> {
        let (_, question) = self.confirms.front()?;
        Some(msg!("ui.ask_notice", question = question, prefix = &self.prefix_name))
    }

    /// How far the copy is that was asked for with `Effect::Transfer`.
    pub fn transfer_at(&mut self, up: bool, name: &str, done: u64, total: Option<u64>) {
        let arrow = if up { "↑" } else { "↓" };
        let name: String = name.chars().filter(|c| !c.is_control()).take(24).collect();
        self.transfer = Some(match total {
            Some(t) if t > 0 => format!("{arrow} {name} {}%", done.min(t) * 100 / t),
            _ => format!("{arrow} {name} {}", crate::transfer::size(done)),
        });
    }

    /// What came of it: where the copy is now, or why there is none.
    pub fn transfer_done(&mut self, result: Result<String, String>) {
        self.transfer = None;
        self.message = Some(result.unwrap_or_else(|why| why));
    }

    /// Press the prefix, whichever key it is now.
    pub fn press_prefix(&mut self, out: &mut Vec<Effect>) {
        let prefix = self.prefix.clone();
        self.on_unit(&prefix, out);
    }

    /// Another prefix key for this client, until it detaches: the config is
    /// not touched. Sending the prefix to the pane moves to the new key, and
    /// the old one is bound again as it was.
    fn set_prefix(&mut self, name: &str) {
        let Some(bytes) = key_bytes(name) else {
            self.message = Some(msg!("config.bad_prefix", key = name));
            return;
        };
        self.prefix = bytes;
        self.prefix_name = name.to_string();
        self.bindings = crate::config::bindings_for(name, &self.user_keys);
        self.message = Some(msg!("ui.prefix_set", key = name));
    }

    pub fn run(&mut self, cmd: &str, out: &mut Vec<Effect>) {
        match command::parse_str(cmd) {
            Ok(c) => self.exec(c, out),
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    fn exec(&mut self, cmd: Command, out: &mut Vec<Effect>) {
        match cmd {
            Command::DetachClient => out.push(Effect::Detach),
            Command::CopyMode { page_up } => {
                if let Some(mut state) = self.copy_start() {
                    if page_up {
                        let page = self.focused().map(|p| p.h as isize).unwrap_or(1);
                        self.copy_move(&mut state, page);
                    }
                    self.mode = Mode::Copy(state);
                }
            }
            Command::CommandPrompt { prompt, initial, template } => {
                self.mode = Mode::Prompt { label: prompt.unwrap_or_else(|| ":".into()), input: initial.unwrap_or_default(), template }
            }
            Command::ConfirmBefore { prompt, command } => {
                let text = prompt.unwrap_or_else(|| msg!("ui.confirm", command = command.join(" ")));
                self.mode = Mode::Confirm { text, action: Confirming::Local(command) };
            }
            Command::ListKeys => self.mode = Mode::Keys { scroll: 0 },
            // A name is offered, to keep or to change, before anything is
            // saved.
            Command::SaveAlias { name: None, force } => {
                self.mode = Mode::Prompt {
                    label: msg!("prompt.alias"),
                    input: crate::alias::suggest(),
                    template: Some(if force { "save-alias -f '%%'" } else { "save-alias '%%'" }.into()),
                }
            }
            Command::ChooseTree => {
                let mut items = Vec::new();
                let mut sel = 0;
                for s in &self.view.sessions {
                    if s.name == self.view.session {
                        sel = items.len();
                    }
                    items.push(TreeItem {
                        session: s.name.clone(),
                        window: None,
                        text: msg!("tree.session", name = &s.name, count = s.windows.len()),
                    });
                    for (index, name) in &s.windows {
                        if s.name == self.view.session && self.view.windows.iter().any(|w| w.active && w.index == *index) {
                            sel = items.len();
                        }
                        items.push(TreeItem { session: s.name.clone(), window: Some(*index), text: format!("    {index}: {name}") });
                    }
                }
                self.mode = Mode::Tree { items, sel };
            }
            Command::SendPrefix => {
                // In the encoding the pane's program asked its terminal for.
                let bytes = match self.focused_kitty() {
                    0 => self.prefix.clone(),
                    _ => kitty_bytes(&self.prefix_name).unwrap_or_else(|| self.prefix.clone()),
                };
                forward(out, &bytes);
            }
            Command::DisplayMessage(m) => self.message = Some(m),
            Command::SetOption { name, value } if name == "mouse" => {
                self.mouse_on = value.unwrap_or(!self.mouse_on);
                self.press = None;
                self.message = Some(if self.mouse_on { msg!("ui.mouse_on") } else { msg!("ui.mouse_off") });
            }
            Command::Transfer { up, recursive, force, from, to } => {
                // Between this machine and itself there is `cp`.
                if self.focused().is_none_or(|p| p.state == "local") {
                    self.message = Some(msg!("ui.transfer.local"));
                } else if self.transfer.is_some() {
                    self.message = Some(msg!("ui.transfer.busy"));
                } else {
                    self.transfer = Some(if up { "↑".into() } else { "↓".into() });
                    out.push(Effect::Transfer(Xfer { pane: self.view.focus, up, recursive, force, from, to }));
                }
            }
            Command::SetPrefix(Some(key)) => self.set_prefix(&key),
            Command::SetPrefix(None) => self.message = Some(msg!("ui.prefix_is", key = &self.prefix_name)),
            Command::Web(_) if !self.local => self.message = Some(msg!("ui.web.not_local")),
            Command::Web(None) => {
                self.mode = Mode::Web(WebPanel::default());
                out.push(Effect::Web(WebDo::Look));
            }
            Command::Web(Some(op)) => out.push(Effect::Web(match op {
                // Where other machines can reach it, only from the panel,
                // which asks.
                WebOp::Start => WebDo::Start { exposed_ok: false },
                WebOp::Stop => WebDo::Stop,
                WebOp::NewPassphrase => WebDo::Renew,
            })),
            // A server from before it knew the request would hang up on it.
            Command::KillWindowAt(_) if self.server_level < LEVEL_KILL_AT => self.message = Some(msg!("ui.old_server")),
            c if self.web_running.is_some() && self.ends_server(&c) => {
                self.mode = Mode::Leave { addr: self.web_running.clone().unwrap_or_default(), command: c };
            }
            other => out.push(Effect::Send(C2S::Command(other))),
        }
    }

    /// Would this leave the server with nothing to keep it going? Judged
    /// from what this client sees; a zoomed tab shows one pane of perhaps
    /// several, and counts as its last.
    fn ends_server(&self, cmd: &Command) -> bool {
        let one_session = self.view.sessions.len() <= 1;
        let one_window = one_session && self.view.windows.len() <= 1;
        match cmd {
            Command::KillServer => true,
            Command::KillSession => one_session,
            Command::KillWindow | Command::KillWindowAt(_) => one_window,
            Command::KillPane => one_window && self.view.panes.len() <= 1,
            _ => false,
        }
    }

    /// What came of something asked with `Effect::Web`: how `peermux web`
    /// stands now, or why it could not be done.
    pub fn web_result(&mut self, did: WebDo, result: Result<Standing, String>) {
        if let Ok(standing) = &result {
            self.web_running = match standing {
                Standing::On(r) if r.background => Some(r.addr.clone()),
                _ => None,
            };
        }
        match (&mut self.mode, result) {
            (Mode::Web(p), Ok(standing)) => {
                if matches!(standing, Standing::Off { .. }) {
                    p.shown = false;
                }
                p.standing = Some(standing);
            }
            (Mode::Web(p), Err(why)) => p.note = Some(why),
            (_, _) if did == WebDo::Look => {}
            (_, Ok(Standing::On(r))) => self.message = Some(msg!("ui.web.is_on", link = format!("http://{}/", r.addr))),
            (_, Ok(Standing::Off { .. })) => self.message = Some(msg!("ui.web.is_off")),
            (_, Err(why)) => self.message = Some(why),
        }
    }

    /// The client should look again now and then: the panel is open, or
    /// there is a web server whose end would matter.
    pub fn web_watch(&self) -> Option<bool> {
        match self.mode {
            Mode::Web(_) => Some(true),
            _ if self.web_running.is_some() => Some(false),
            _ => None,
        }
    }

    // ---- copy mode ---------------------------------------------------------

    fn copy_start(&self) -> Option<CopyState> {
        let s = self.focused_screen()?;
        let (r, c) = s.cursor_position();
        Some(CopyState { row: s.scrollback_len() - s.scrollback() + r as usize, col: c, sel: None })
    }

    /// (history length, first visible row, height, width) of the focused pane.
    fn copy_geom(&self) -> (usize, usize, usize, u16) {
        match self.focused_screen() {
            Some(s) => {
                let (h, w) = s.size();
                (s.scrollback_len(), s.scrollback_len() - s.scrollback(), h.get() as usize, w.get())
            }
            None => (0, 0, 1, 1),
        }
    }

    fn set_scroll(&mut self, off: usize) {
        if let Some(p) = self.parsers.get_mut(&self.view.focus) {
            p.screen_mut().set_scrollback(off);
        }
    }

    /// Move the cursor `up` rows (negative: down), scrolling to keep it in view.
    fn copy_move(&mut self, st: &mut CopyState, up: isize) {
        let (len, top, h, _) = self.copy_geom();
        st.row = (st.row as isize).saturating_sub(up).clamp(0, (len + h - 1) as isize) as usize;
        if st.row < top {
            self.set_scroll(len - st.row);
        } else if st.row >= top + h {
            self.set_scroll(len.saturating_sub(st.row + 1 - h));
        }
    }

    /// Scroll the view `up` rows, dragging the cursor along if it leaves.
    fn copy_scroll(&mut self, st: &mut CopyState, up: isize) {
        let (len, top, h, _) = self.copy_geom();
        let off = ((len - top) as isize + up).clamp(0, len as isize) as usize;
        self.set_scroll(off);
        st.row = st.row.clamp(len - off, len - off + h - 1);
    }

    /// The cursor's row as cell texts.
    fn copy_row(&self, st: &CopyState) -> Vec<String> {
        let (_, top, _, w) = self.copy_geom();
        match self.focused_screen() {
            Some(s) => (0..w).map(|c| cell_text(s, (st.row - top) as u16, c).to_string()).collect(),
            None => vec![],
        }
    }

    fn copy_key(&mut self, mut st: CopyState, key: Option<&str>, out: &mut Vec<Effect>) {
        let (_, _, h, w) = self.copy_geom();
        let page = h as isize;
        let blank = |s: &String| s.trim().is_empty();
        let mut stay = true;
        match key {
            Some("Up") | Some("k") => self.copy_move(&mut st, 1),
            Some("Down") | Some("j") => self.copy_move(&mut st, -1),
            Some("PPage") | Some("C-b") => self.copy_move(&mut st, page),
            Some("NPage") | Some("C-f") => self.copy_move(&mut st, -page),
            Some("C-u") => self.copy_move(&mut st, page / 2),
            Some("C-d") => self.copy_move(&mut st, -page / 2),
            Some("g") => self.copy_move(&mut st, isize::MAX / 2),
            Some("G") => self.copy_move(&mut st, isize::MIN / 2),
            Some("Left") | Some("h") => st.col = st.col.saturating_sub(1),
            Some("Right") | Some("l") => st.col = (st.col + 1).min(w - 1),
            Some("0") | Some("Home") => st.col = 0,
            Some("$") | Some("End") => st.col = self.copy_row(&st).iter().rposition(|c| !blank(c)).unwrap_or(0) as u16,
            Some("^") => st.col = self.copy_row(&st).iter().position(|c| !blank(c)).unwrap_or(0) as u16,
            Some("w") => {
                let row = self.copy_row(&st);
                let mut c = st.col as usize;
                while c < row.len() && !blank(&row[c]) {
                    c += 1;
                }
                while c < row.len() && blank(&row[c]) {
                    c += 1;
                }
                if c < row.len() {
                    st.col = c as u16;
                }
            }
            Some("b") => {
                let row = self.copy_row(&st);
                let mut c = st.col as usize;
                while c > 0 && blank(&row[c - 1]) {
                    c -= 1;
                }
                while c > 0 && !blank(&row[c - 1]) {
                    c -= 1;
                }
                st.col = c as u16;
            }
            Some("Space") | Some("v") => st.sel = if st.sel.is_some() { None } else { Some((st.row, st.col)) },
            Some("Escape") if st.sel.is_some() => st.sel = None,
            Some("Enter") | Some("y") => {
                if st.sel.is_some() {
                    let text = self.copy_text(&st);
                    self.message = Some(msg!("ui.copied", count = text.chars().count()));
                    self.last_copy = Some(text.clone());
                    out.push(Effect::Copy(text));
                }
                stay = false;
            }
            Some("q") | Some("Escape") | Some("C-c") => stay = false,
            _ => {}
        }
        if stay {
            self.mode = Mode::Copy(st);
        } else {
            self.set_scroll(0);
        }
    }

    /// The selection's ends in reading order.
    pub fn copy_range(st: &CopyState) -> Option<((usize, u16), (usize, u16))> {
        let a = st.sel?;
        let b = (st.row, st.col);
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    fn copy_text(&mut self, st: &CopyState) -> String {
        let Some((start, end)) = Self::copy_range(st) else { return String::new() };
        let (len, top, h, w) = self.copy_geom();
        let mut text = String::new();
        let Some(p) = self.parsers.get_mut(&self.view.focus) else { return text };
        for row in start.0..=end.0 {
            // Bring the row into view to read it.
            let off = len.saturating_sub(row).min(len);
            p.screen_mut().set_scrollback(off);
            let s = p.screen();
            let vrow = (row - (len - off)) as u16;
            let (c0, c1) = (if row == start.0 { start.1 } else { 0 }, if row == end.0 { end.1 } else { w - 1 });
            let line: String = (c0..=c1).map(|c| cell_text(s, vrow, c)).collect();
            let wrapped = c1 == w - 1 && s.row_wrapped(vrow);
            if wrapped {
                text.push_str(&line);
            } else {
                text.push_str(line.trim_end());
                if row != end.0 {
                    text.push('\n');
                }
            }
        }
        let _ = h;
        p.screen_mut().set_scrollback(len - top);
        text
    }

    // ---- mouse ---------------------------------------------------------------

    fn leave_copy(&mut self) {
        if matches!(self.mode, Mode::Copy(_)) {
            self.set_scroll(0);
        }
        self.mode = Mode::Normal;
    }

    /// Input for a pane on screen: the focused one as keys are, another by
    /// name, which only a server that knows the request is sent.
    fn input_to(&self, pane: PaneId, bytes: &[u8], out: &mut Vec<Effect>) {
        if pane == self.view.focus {
            forward(out, bytes);
        } else if self.server_level >= LEVEL_MOUSE {
            out.push(Effect::Send(C2S::InputTo { pane, data: bytes.to_vec() }));
        }
    }

    /// A mouse report as the program in pane `p` asked to get it: in pane
    /// coordinates and its own encoding. Nothing if it did not ask; empty
    /// for a report it did not ask for or that its encoding cannot carry.
    fn report(&self, p: &PaneInfo, m: Mouse, x: u16, y: u16) -> Option<Vec<u8>> {
        let screen = self.parsers.get(&p.id)?.screen();
        let mode = screen.mouse_protocol_mode();
        if mode == MouseProtocolMode::None {
            return None;
        }
        // The outer terminal reports motion for peermux's own dragging.
        let motion = m.b & 32 != 0 && m.b & 64 == 0;
        if motion && matches!(mode, MouseProtocolMode::Press | MouseProtocolMode::PressRelease) {
            return Some(vec![]);
        }
        let (lx, ly) = (x - p.x + 1, y - p.y + 1);
        Some(match screen.mouse_protocol_encoding() {
            MouseProtocolEncoding::Sgr => format!("\x1b[<{};{};{}{}", m.b, lx, ly, if m.release { 'm' } else { 'M' }).into_bytes(),
            _ if lx > 223 || ly > 223 || m.b > 223 => vec![],
            _ => {
                let b = if m.release { (m.b & !3) | 3 } else { m.b };
                vec![0x1b, b'[', b'M', 32 + b as u8, 32 + lx as u8, 32 + ly as u8]
            }
        })
    }

    /// The outer terminal reports in SGR form with screen coordinates. The
    /// focused pane's program gets the mouse if it asked for it. Otherwise,
    /// with `mouse` on: a press focuses, a drag selects or moves the line
    /// between panes, the wheel scrolls what is under it, the middle
    /// button pastes, and the bar takes clicks.
    fn mouse(&mut self, m: Mouse, out: &mut Vec<Effect>) {
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        let (wheel, motion) = (m.b & 64 != 0, m.b & 32 != 0);
        let under = self.view.panes.iter().find(|p| x >= p.x && x < p.x + p.w && y >= p.y && y < p.y + p.h).cloned();
        if self.press.is_none()
            && !matches!(self.mode, Mode::Copy(_))
            && let Some(p) = under.as_ref().filter(|p| p.id == self.view.focus)
            && let Some(bytes) = self.report(p, m, x, y)
        {
            if !bytes.is_empty() {
                forward(out, &bytes);
            }
            return;
        }
        if !self.mouse_on {
            return;
        }
        if wheel {
            return self.wheel(m, x, y, under, out);
        }
        if m.release {
            return self.released(x, y);
        }
        if motion {
            return self.dragged(x, y, out);
        }
        // A button went down: as a key, it ends what the bar was saying.
        self.message = None;
        self.press = None;
        self.pending_wheel = None;
        match m.b & 3 {
            0 => self.pressed(x, y, under, out),
            1 => self.middle(under, out),
            // The right button brings the pane under it forward, for
            // whoever shows a menu for it; no more than that here.
            2 => {
                if let Some(p) = under.filter(|p| p.id != self.view.focus) {
                    self.leave_copy();
                    out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
                }
            }
            _ => {}
        }
    }

    fn pressed(&mut self, x: u16, y: u16, under: Option<PaneInfo>, out: &mut Vec<Effect>) {
        if y.checked_add(1) == Some(self.view.rows) {
            let tabs = status_left(&self.view).1;
            if let Some((_, _, index)) = tabs.iter().find(|(a, b, _)| x >= *a && x < *b) {
                out.push(Effect::Send(C2S::Command(Command::SelectWindow(*index))));
            } else if tabs.first().is_none_or(|t| x < t.0) {
                // The session's name: the sessions and their tabs.
                self.leave_copy();
                self.exec(Command::ChooseTree, out);
            }
            return;
        }
        let Some(p) = under else {
            // The line between panes: right of one, or below one.
            let panes = &self.view.panes;
            let right = panes.iter().find(|p| p.x + p.w == x && y >= p.y && y < p.y + p.h);
            let below = panes.iter().find(|p| p.y + p.h == y && x >= p.x && x < p.x + p.w);
            self.press = match (right, below) {
                (Some(p), _) => Some(Press::Divider { pane: p.id, horizontal: true }),
                (_, Some(p)) => Some(Press::Divider { pane: p.id, horizontal: false }),
                _ => None,
            };
            return;
        };
        let focused = p.id == self.view.focus;
        if !focused {
            self.leave_copy();
            out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
        }
        let Some(s) = self.parsers.get(&p.id).map(|q| q.screen()) else { return };
        // A program that has the mouse: the press only brought it forward.
        if s.mouse_protocol_mode() != MouseProtocolMode::None && !(focused && matches!(self.mode, Mode::Copy(_))) {
            return;
        }
        let top = s.scrollback_len() - s.scrollback();
        self.press = Some(Press::Pane { id: p.id, row: top + (y - p.y) as usize, col: x - p.x, moved: false });
    }

    fn dragged(&mut self, x: u16, y: u16, out: &mut Vec<Effect>) {
        match self.press {
            Some(Press::Divider { pane, horizontal }) => {
                if self.server_level >= LEVEL_MOUSE {
                    out.push(Effect::Send(C2S::MoveDivider { pane, horizontal, to: if horizontal { x } else { y } }));
                }
            }
            // Selecting: from where the button went down to the pointer.
            // Once the pane is the focused one, if the press focused it.
            Some(Press::Pane { id, row, col, moved }) if id == self.view.focus => {
                let Some(p) = self.focused().cloned() else { return };
                let mut st = match self.mode {
                    Mode::Copy(st) if moved => st,
                    _ => CopyState { row, col, sel: Some((row, col)) },
                };
                let (_, top, h, w) = self.copy_geom();
                if y < p.y {
                    st.row = top;
                    self.copy_move(&mut st, 1);
                } else if y >= p.y + p.h {
                    st.row = top + h - 1;
                    self.copy_move(&mut st, -1);
                } else {
                    st.row = top + (y - p.y) as usize;
                }
                st.col = x.saturating_sub(p.x).min(w - 1);
                self.mode = Mode::Copy(st);
                self.press = Some(Press::Pane { id, row, col, moved: true });
            }
            _ => {}
        }
    }

    /// The button came up. After a drag the selection stands; without one
    /// it was a click: one places the copy-mode cursor, two select the
    /// word, three the line.
    fn released(&mut self, x: u16, y: u16) {
        let Some(Press::Pane { id, row, col, moved: false }) = self.press.take() else { return };
        let now = Instant::now();
        let count = match self.last_click {
            Some((cx, cy, at, n)) if (cx, cy) == (x, y) && now.duration_since(at) < DOUBLE_CLICK => n % 3 + 1,
            _ => 1,
        };
        self.last_click = Some((x, y, now, count));
        let (_, top, h, w) = self.copy_geom();
        if id != self.view.focus || row < top || row >= top + h || col >= w {
            return;
        }
        let at = CopyState { row, col, sel: None };
        match count {
            1 => {
                if matches!(self.mode, Mode::Copy(_)) {
                    self.mode = Mode::Copy(at);
                }
            }
            2 => {
                let cells = self.copy_row(&at);
                let blank = |c: usize| cells[c].trim().is_empty();
                let c = col as usize;
                if !blank(c) {
                    let start = (0..c).rev().find(|i| blank(*i)).map_or(0, |i| i + 1);
                    let end = (c..cells.len()).find(|i| blank(*i)).unwrap_or(cells.len()) - 1;
                    self.mode = Mode::Copy(CopyState { row, col: end as u16, sel: Some((row, start as u16)) });
                }
            }
            _ => self.mode = Mode::Copy(CopyState { row, col: w - 1, sel: Some((row, 0)) }),
        }
    }

    fn wheel(&mut self, m: Mouse, x: u16, y: u16, under: Option<PaneInfo>, out: &mut Vec<Effect>) {
        let up = match m.b & 3 {
            0 => true,
            1 => false,
            _ => return,
        };
        if y.checked_add(1) == Some(self.view.rows) {
            out.push(Effect::Send(C2S::Command(if up { Command::PreviousWindow } else { Command::NextWindow })));
            return;
        }
        let Some(p) = under else { return };
        let focused = p.id == self.view.focus;
        if !(focused && matches!(self.mode, Mode::Copy(_))) {
            // To the program, if it takes the wheel: as a report if it
            // asked for the mouse, as arrow keys on the alternate screen
            // (a pager, an editor), which has no history to scroll.
            let Some(s) = self.parsers.get(&p.id).map(|q| q.screen()) else { return };
            let keys = match (self.report(&p, m, x, y), s.alternate_screen()) {
                (Some(bytes), _) => Some(bytes),
                (None, true) => Some(match (s.application_cursor(), up) {
                    (true, true) => b"\x1bOA".repeat(3),
                    (true, false) => b"\x1bOB".repeat(3),
                    (false, true) => b"\x1b[A".repeat(3),
                    (false, false) => b"\x1b[B".repeat(3),
                }),
                (None, false) => None,
            };
            if let Some(bytes) = keys {
                if !bytes.is_empty() {
                    self.input_to(p.id, &bytes, out);
                }
                return;
            }
        }
        if !focused {
            // Its history is read in copy mode, which is the focused
            // pane's: scroll once it is that.
            if up {
                self.leave_copy();
                self.pending_wheel = Some(p.id);
                out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
            }
            return;
        }
        let state = match self.mode {
            Mode::Copy(st) => Some(st),
            _ if up => self.copy_start(),
            _ => None,
        };
        if let Some(mut st) = state {
            self.copy_scroll(&mut st, if up { 3 } else { -3 });
            self.mode = Mode::Copy(st);
        }
    }

    /// The middle button: what was last copied here, into the pane under
    /// the pointer, as text and nothing else.
    fn middle(&mut self, under: Option<PaneInfo>, out: &mut Vec<Effect>) {
        let (Some(p), Some(text)) = (under, &self.last_copy) else { return };
        let Some(s) = self.parsers.get(&p.id).map(|q| q.screen()) else { return };
        if s.mouse_protocol_mode() != MouseProtocolMode::None {
            return;
        }
        let clean: String = text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).map(|c| if c == '\n' { '\r' } else { c }).collect();
        let bytes = if s.bracketed_paste() { [PASTE_START, clean.as_bytes(), PASTE_END].concat() } else { clean.into_bytes() };
        if p.id != self.view.focus {
            if self.server_level < LEVEL_MOUSE {
                return;
            }
            out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
        }
        self.leave_copy();
        self.input_to(p.id, &bytes, out);
    }

    pub fn on_server(&mut self, msg: S2C, out: &mut Vec<Effect>) {
        match msg {
            S2C::Hello { proto } => self.server_level = proto,
            S2C::OpenResult(_) | S2C::Sessions(_) | S2C::Tree(_) | S2C::Opened(_) | S2C::Controlled(_) => {}
            S2C::View(v) => {
                self.parsers.retain(|id, _| v.panes.iter().any(|p| p.id == *id));
                for p in &v.panes {
                    if let (Some(parser), Some(rows), Some(cols)) = (self.parsers.get_mut(&p.id), NonZeroU16::new(p.h), NonZeroU16::new(p.w))
                        && parser.screen().size() != (rows, cols)
                    {
                        parser.set_size(rows, cols);
                    }
                }
                let moved = v.focus != self.view.focus || v.session != self.view.session;
                if moved && matches!(self.mode, Mode::Copy(_)) {
                    self.set_scroll(0);
                    self.mode = Mode::Normal;
                }
                self.view = v;
                // The wheel was turned over this pane before it had the focus.
                if self.pending_wheel == Some(self.view.focus) {
                    self.pending_wheel = None;
                    if let Some(mut st) = self.copy_start() {
                        self.copy_scroll(&mut st, 3);
                        self.mode = Mode::Copy(st);
                    }
                }
            }
            S2C::Output { pane, data } => {
                if let Some(p) = self.parsers.get_mut(&pane) {
                    p.process(&data);
                }
            }
            S2C::Snapshot { pane, rows, cols, data } => {
                self.parsers.insert(pane, mirror(rows, cols, self.scrollback, &data));
                if pane == self.view.focus && matches!(self.mode, Mode::Copy(_)) {
                    self.mode = Mode::Normal;
                }
            }
            S2C::Message(m) => self.message = Some(m),
            S2C::Confirm { id, text } => {
                self.confirms.push_back((id, text));
            }
            S2C::Exit(reason) => out.push(Effect::Exit(reason)),
        }
    }
}

/// What a command of the key list does, in plain words: for the commands
/// the default keys are bound to, as the key list shows them.
fn describe(shown: &str) -> Option<String> {
    Some(match shown {
        "new-window" => msg!("keys.do.new_tab"),
        "new-window …" => msg!("keys.do.open_host"),
        "new-window -r …" => msg!("keys.do.open_host_here"),
        "split-window -h" => msg!("keys.do.split_h"),
        "split-window -v" => msg!("keys.do.split_v"),
        "select-pane -t :.+" => msg!("keys.do.next_pane"),
        "last-pane" => msg!("keys.do.last_pane"),
        "select-pane -U" => msg!("keys.do.pane_up"),
        "select-pane -D" => msg!("keys.do.pane_down"),
        "select-pane -L" => msg!("keys.do.pane_left"),
        "select-pane -R" => msg!("keys.do.pane_right"),
        "next-window" => msg!("keys.do.next_tab"),
        "previous-window" => msg!("keys.do.prev_tab"),
        "last-window" => msg!("keys.do.last_tab"),
        "select-window -t …" => msg!("keys.do.goto_tab"),
        "kill-pane ?" => msg!("keys.do.close_pane"),
        "kill-window ?" => msg!("keys.do.close_tab"),
        "resize-pane -Z" => msg!("keys.do.zoom"),
        "detach-client" => msg!("keys.do.detach"),
        "copy-mode" => msg!("keys.do.copy_mode"),
        "copy-mode -u" => msg!("keys.do.page_up"),
        "command-prompt" => msg!("keys.do.command"),
        "rename-window …" => msg!("keys.do.rename_tab"),
        "rename-session …" => msg!("keys.do.rename_session"),
        "resize-pane -U" => msg!("keys.do.resize_up"),
        "resize-pane -D" => msg!("keys.do.resize_down"),
        "resize-pane -L" => msg!("keys.do.resize_left"),
        "resize-pane -R" => msg!("keys.do.resize_right"),
        "resize-pane -U 5" => msg!("keys.do.resize_up_more"),
        "resize-pane -D 5" => msg!("keys.do.resize_down_more"),
        "resize-pane -L 5" => msg!("keys.do.resize_left_more"),
        "resize-pane -R 5" => msg!("keys.do.resize_right_more"),
        "swap-pane -U" => msg!("keys.do.swap_prev"),
        "swap-pane -D" => msg!("keys.do.swap_next"),
        "break-pane" => msg!("keys.do.break_pane"),
        "list-keys" => msg!("keys.do.list_keys"),
        "next-layout" => msg!("keys.do.next_layout"),
        "choose-tree" => msg!("keys.do.tree"),
        "switch-client -p" => msg!("keys.do.prev_session"),
        "switch-client -n" => msg!("keys.do.next_session"),
        "save-alias …" => msg!("keys.do.save_alias"),
        "send-prefix" => msg!("keys.do.send_prefix"),
        "upload …" => msg!("keys.do.upload"),
        "download …" => msg!("keys.do.download"),
        "set-option mouse" => msg!("keys.do.mouse"),
        other if other.strip_prefix("set-option prefix ").or(other.strip_prefix("set prefix ")).is_some_and(|k| !k.contains(' ')) => {
            msg!("keys.do.prefix", key = other.rsplit(' ').next().unwrap_or(""))
        }
        "web" => msg!("keys.do.web"),
        other => match (other.strip_prefix("select-window -t "), other.strip_prefix("select-layout ")) {
            (Some(n), _) if n.parse::<u32>().is_ok() => msg!("keys.do.tab", n = n),
            (_, Some(name)) => msg!("keys.do.layout", name = name),
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Dir;
    use crate::keys::Scanner;

    fn ui_with(cfg: &str) -> Ui {
        let mut ui = Ui::new(&Config::parse(cfg).unwrap());
        let mut out = vec![];
        ui.on_server(S2C::Hello { proto: SERVER_LEVEL }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 1, rows: 10, cols: 40, data: vec![] }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 2, rows: 10, cols: 40, data: vec![] }, &mut out);
        ui.on_server(
            S2C::View(View {
                rows: 11,
                cols: 81,
                windows: vec![
                    WinInfo { index: 0, name: "sh".into(), active: false, last: true },
                    WinInfo { index: 1, name: "db".into(), active: true, last: false },
                ],
                panes: vec![
                    PaneInfo { id: 2, x: 0, y: 0, w: 40, h: 10, label: "local".into(), state: "local".into() },
                    PaneInfo { id: 1, x: 41, y: 0, w: 40, h: 10, label: "a›b".into(), state: "ssh".into() },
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
        ui
    }

    fn ui() -> Ui {
        ui_with("")
    }

    fn feed(ui: &mut Ui, chunks: &[&[u8]]) -> Vec<Effect> {
        let mut s = Scanner::default();
        let mut out = vec![];
        for c in chunks {
            s.feed(c);
            while let Some(u) = s.next(false) {
                ui.on_unit(&u, &mut out);
            }
        }
        out
    }

    fn input(b: &[u8]) -> Effect {
        Effect::Send(C2S::Input(b.to_vec()))
    }

    fn cmd(c: Command) -> Effect {
        Effect::Send(C2S::Command(c))
    }

    fn output(ui: &mut Ui, pane: PaneId, data: &[u8]) {
        ui.on_server(S2C::Output { pane, data: data.to_vec() }, &mut vec![]);
    }

    #[test]
    fn everything_but_the_prefix_passes_through_verbatim() {
        let mut ui = ui();
        let raw = b"ls -la\r\x1b[A\x1bOB\x1b[1;5C\x01\x03\x1bx\xe2\x82\xac\x1b[13;2u\x1b[97;5u\x1b[98;5:3u";
        assert_eq!(feed(&mut ui, &[raw]), [input(raw)]);
    }

    #[test]
    fn prefix_once_reaches_a_command() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"a\x02c", b"b"]), [input(b"a"), cmd(Command::NewWindow { target: None, relative: false }), input(b"b")]);
        // Prefix and key split across reads, and an arrow as the key.
        assert_eq!(feed(&mut ui, &[b"\x02", b"\x1b", b"[D"]), [cmd(Command::SelectPane(PaneSel::Dir(Dir::Left)))]);
        // Unbound key after the prefix is swallowed.
        assert_eq!(feed(&mut ui, &[b"\x02Qz"]), [input(b"z")]);
    }

    #[test]
    fn prefix_twice_sends_it_literally() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02\x02x"]), [input(b"\x02x")]);
    }

    #[test]
    fn the_prefix_can_be_changed_for_this_client() {
        let mut ui = ui();
        let before = ui.bindings.clone();
        ui.run("set-option prefix", &mut vec![]);
        assert_eq!(ui.message.take().as_deref(), Some("prefix: C-b"));
        // Through the prompt, as a user does it.
        assert_eq!(feed(&mut ui, &[b"\x02:set -g prefix C-a\r"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("prefix is now C-a, for this client until it detaches"));
        assert_eq!((ui.prefix_name.as_str(), ui.hints().lead.as_deref()), ("C-a", Some("C-a")));
        // The new key is the prefix, the old one the pane's.
        assert_eq!(feed(&mut ui, &[b"\x01c", b"\x02c"]), [cmd(Command::NewWindow { target: None, relative: false }), input(b"\x02c")]);
        // Twice sends the new one, and only the new one is bound to that.
        assert_eq!(feed(&mut ui, &[b"\x01\x01x"]), [input(b"\x01x")]);
        assert_eq!((ui.bindings.get("C-a").map(String::as_str), ui.bindings.get("C-b")), (Some("send-prefix"), None));
        assert_eq!(feed(&mut ui, &[b"\x01\x02x"]), [input(b"x")]);
        // In the kitty protocol too.
        output(&mut ui, 1, b"\x1b[>1u");
        assert_eq!(feed(&mut ui, &[b"\x1b[97;5u%"]), [cmd(Command::SplitWindow { horizontal: true, target: None, relative: false })]);
        assert_eq!(feed(&mut ui, &[b"\x1b[97;5u\x01", b"\x1b[98;5u"]), [input(b"\x1b[97;5u\x1b[98;5u")]);
        output(&mut ui, 1, b"\x1b[<u");
        // A key that cannot be one is refused, and nothing changes.
        ui.run("set-option prefix Up", &mut vec![]);
        assert_eq!(ui.message.take().as_deref(), Some("unsupported prefix key \"Up\""));
        assert_eq!(ui.prefix_name, "C-a");
        // What the page's prefix key and a click on the chip press.
        let mut out = vec![];
        ui.press_prefix(&mut out);
        assert_eq!((ui.mode == Mode::Prefix, out.len()), (true, 0));
        feed(&mut ui, &[b"Q"]);
        // Back again, the keys are as they were.
        ui.run("set-option prefix C-b", &mut vec![]);
        assert_eq!(ui.bindings, before);
        assert_eq!(feed(&mut ui, &[b"\x02\x02\x01"]), [input(b"\x02\x01")]);
    }

    #[test]
    fn files_are_sent_to_and_got_from_the_focused_panes_host() {
        let mut ui = ui();
        // The key types the command's name; the path is the user's.
        assert_eq!(feed(&mut ui, &[b"\x02U"]), []);
        let Mode::Prompt { input, .. } = &ui.mode else { panic!("{:?}", ui.mode) };
        assert_eq!(input, "upload ");
        let asked = Xfer { pane: 1, up: true, recursive: false, force: false, from: "notes.txt".into(), to: None };
        assert_eq!(feed(&mut ui, &[b"notes.txt\r"]), [Effect::Transfer(asked)]);
        // How far it is shows on the bar; a name from another machine is
        // cut short and has nothing in it that moves the cursor.
        assert_eq!(ui.transfer.as_deref(), Some("↑"));
        ui.transfer_at(true, "notes.txt", 50, Some(200));
        assert_eq!(ui.transfer.as_deref(), Some("↑ notes.txt 25%"));
        ui.transfer_at(false, "a\x1b[2Jb", 3 << 20, None);
        assert_eq!(ui.transfer.as_deref(), Some("↓ a[2Jb 3.0 MiB"));
        // One at a time.
        let mut out = vec![];
        ui.run("download -r /var/log logs", &mut out);
        assert_eq!((out.len(), ui.message.take().as_deref()), (0, Some("another copy is still going: wait for it to end")));
        ui.transfer_done(Ok("copied to a›b:notes.txt (4 B)".into()));
        assert_eq!((ui.transfer.take(), ui.message.take().as_deref()), (None, Some("copied to a›b:notes.txt (4 B)")));
        feed(&mut ui, &[b"\x02D"]);
        let asked = Xfer { pane: 1, up: false, recursive: true, force: true, from: "/var/log".into(), to: Some("logs".into()) };
        assert_eq!(feed(&mut ui, &[b"-rf /var/log logs\r"]), [Effect::Transfer(asked)]);
        ui.transfer_done(Err("a›b:/var/log: no such file or directory".into()));
        assert_eq!(ui.message.take().as_deref(), Some("a›b:/var/log: no such file or directory"));
        // Not in a pane on this machine.
        ui.view.focus = 2;
        ui.run("upload notes.txt", &mut out);
        assert!(out.is_empty() && ui.transfer.is_none() && ui.message.take().is_some_and(|m| m.starts_with("this pane is on this machine")));
    }

    #[test]
    fn prefix_in_the_kitty_protocol() {
        let mut ui = ui();
        // The pane's program turned the protocol on; the terminal now sends
        // C-b as an escape sequence, with releases if asked.
        output(&mut ui, 1, b"\x1b[>3u");
        assert_eq!(ui.focused_kitty(), 3);
        // Press prefix, release prefix, a bare Shift, then `%` three ways.
        for pct in [&b"%"[..], b"\x1b[53:37;2u", b"\x1b[37u"] {
            assert_eq!(
                feed(&mut ui, &[b"\x1b[98;5u\x1b[98;5:3u\x1b[57441;2u", pct]),
                [cmd(Command::SplitWindow { horizontal: true, target: None, relative: false })]
            );
        }
        // The key's own release reaches the pane, as it asked.
        assert_eq!(feed(&mut ui, &[b"\x1b[37;1:3u"]), [input(b"\x1b[37;1:3u")]);
        // A literal prefix goes to the pane in the encoding it expects.
        assert_eq!(feed(&mut ui, &[b"\x1b[98;5u\x02"]), [input(b"\x1b[98;5u")]);
        // Other keys in that encoding are the pane's.
        assert_eq!(feed(&mut ui, &[b"\x1b[97;5u"]), [input(b"\x1b[97;5u")]);
        // Back to legacy when the program pops its flags.
        output(&mut ui, 1, b"\x1b[<u");
        assert_eq!(ui.focused_kitty(), 0);
        assert_eq!(feed(&mut ui, &[b"\x02\x02"]), [input(b"\x02")]);
    }

    #[test]
    fn paste_is_never_interpreted() {
        let mut ui = ui();
        let raw = b"\x1b[200~a\x02d\x02c\x1b[<0;1;1M\x1b[201~";
        // The pane has not asked for the markers: it gets the text alone.
        assert_eq!(feed(&mut ui, &[raw]), [input(b"a\x02d\x02c\x1b[<0;1;1M")]);
        assert_eq!(feed(&mut ui, &[b"\x02d"]), [Effect::Detach]);
        // A paste cannot open a waiting question or answer it.
        let mut out = vec![];
        ui.on_server(S2C::Confirm { id: 7, text: "open db".into() }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x1b[200~\x02y\x1b[201~"]), [input(b"\x02y")]);
        assert!(ui.asking().is_some() && ui.mode == Mode::Normal);
        feed(&mut ui, &[b"\x02"]);
        assert_eq!(feed(&mut ui, &[b"\x1b[200~y\x1b[201~"]), []);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        assert_eq!(feed(&mut ui, &[b"n"]), [Effect::Send(C2S::Confirm { id: 7, yes: false })]);
        // Text that leaves a sequence open does not swallow the end of the
        // paste: keys after it are keys again.
        for open in [&b"\x1bO"[..], b"\x1b", b"\xf0", b"\x1b\xf0", b"\x1b[1;"] {
            let paste = [&b"\x1b[200~x"[..], open, b"\x1b[201~"].concat();
            assert_eq!(feed(&mut ui, &[&paste[..], b"\x02d"]), [input(&[&b"x"[..], open].concat()), Effect::Detach], "{open:?}");
        }
        // The end marker may come in pieces.
        assert_eq!(feed(&mut ui, &[b"\x1b[200~ab\x1b[20", b"1~", b"\x02d"]), [input(b"ab"), Effect::Detach]);
        // Nor reach a command after the prefix; into a prompt it is text.
        assert_eq!(feed(&mut ui, &[b"\x02", b"\x1b[200~d\x1b[201~", b"d"]), [Effect::Detach]);
        assert_eq!(
            feed(&mut ui, &[b"\x02S", b"\x1b[200~a>\x1b[201~", b"b\r"]),
            [cmd(Command::NewWindow { target: Some("a>b".into()), relative: false })]
        );
    }

    #[test]
    fn ssh_prompt_opens_a_target() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02Sbastion>dx\x7fb\r"]), [cmd(Command::NewWindow { target: Some("bastion>db".into()), relative: false })]);
        assert_eq!(feed(&mut ui, &[b"\x02Fdb\r"]), [cmd(Command::NewWindow { target: Some("db".into()), relative: true })]);
        // Escape cancels.
        let mut s = Scanner::default();
        let mut out = vec![];
        s.feed(b"\x02Sx\x1b");
        while let Some(u) = s.next(true) {
            ui.on_unit(&u, &mut out);
        }
        assert_eq!(out, []);
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn confirmations() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02xn"]), []);
        assert_eq!(feed(&mut ui, &[b"\x02xy"]), [cmd(Command::KillPane)]);
        // A question from the server never takes the keyboard: what is
        // typed, a y included, still goes to the pane.
        let mut out = vec![];
        ui.on_server(S2C::Confirm { id: 7, text: "open db".into() }, &mut out);
        ui.on_server(S2C::Confirm { id: 8, text: "open web".into() }, &mut out);
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(ui.asking().as_deref(), Some("open db — press C-b to answer"));
        assert_eq!(feed(&mut ui, &[b"yY\r"]), [input(b"yY\r")]);
        assert_eq!(ui.mode, Mode::Normal);
        // The prefix opens it; then y allows, anything else refuses.
        feed(&mut ui, &[b"\x02"]);
        assert!(matches!(&ui.mode, Mode::Confirm { text, .. } if text == "open db — allow? (y/n)"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Send(C2S::Confirm { id: 7, yes: true })]);
        assert_eq!(ui.asking().as_deref(), Some("open web — press C-b to answer"));
        assert_eq!(feed(&mut ui, &[b"\x02x"]), [Effect::Send(C2S::Confirm { id: 8, yes: false })]);
        assert_eq!((ui.asking(), &ui.mode), (None, &Mode::Normal));
        // A question too long to read whole on this screen (81 wide) is
        // refused, never allowed.
        let long = format!("a program on bastion asks to open {}>evil", "trusted.example.com>".repeat(3));
        ui.on_server(S2C::Confirm { id: 9, text: long }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x02"]), [Effect::Send(C2S::Confirm { id: 9, yes: false })]);
        assert_eq!((&ui.mode, ui.message.as_deref()), (&Mode::Normal, Some("refused a request too long to show whole on this screen")));
        assert_eq!(feed(&mut ui, &[b"y"]), [input(b"y")]);
        // What counts is this screen, not the width the server has from
        // another client: 60 wide here, the question is 61 with its mark.
        ui.screen_cols = Some(60);
        let q = format!("a program on bastion asks to open {}", "h".repeat(7));
        ui.on_server(S2C::Confirm { id: 10, text: q.clone() }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x02"]), [Effect::Send(C2S::Confirm { id: 10, yes: false })]);
        // It fits at 61; narrowed while it is open, a y is a no.
        ui.screen_cols = Some(61);
        ui.on_server(S2C::Confirm { id: 11, text: q }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x02"]), []);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        ui.screen_cols = Some(60);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Send(C2S::Confirm { id: 11, yes: false })]);
        ui.screen_cols = None;
        // With nothing waiting the prefix is the prefix again.
        assert_eq!(feed(&mut ui, &[b"\x02c"]), [cmd(Command::NewWindow { target: None, relative: false })]);
    }

    #[test]
    fn repeatable_keys_need_the_prefix_once() {
        let mut ui = ui();
        let up = || cmd(Command::ResizePane(Dir::Up, 1));
        // C-Up three times after one prefix; then a plain key ends it and
        // goes to the pane.
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[1;5A\x1b[1;5A\x1b[1;5Ax"]), [up(), up(), up(), input(b"x")]);
        assert_eq!(ui.mode, Mode::Normal);
        // A bound but not repeatable key is the pane's, not a command.
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[1;5Ac"]), [up(), input(b"c")]);
        // The window closes by itself.
        let seq = ui.repeat_seq;
        feed(&mut ui, &[b"\x02\x1b[1;5A"]);
        assert_eq!(ui.mode, Mode::Repeat);
        assert_eq!(ui.repeat_seq, seq + 1);
        ui.end_repeat();
        assert_eq!(feed(&mut ui, &[b"\x1b[1;5A"]), [input(b"\x1b[1;5A")]);
        // Arrows that move between panes do not repeat unless configured.
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[A\x1b[A"]), [cmd(Command::SelectPane(PaneSel::Dir(Dir::Up))), input(b"\x1b[A")]);
        let mut ui = ui_with("repeat = ['Up']");
        let sel = || cmd(Command::SelectPane(PaneSel::Dir(Dir::Up)));
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[A\x1b[A"]), [sel(), sel()]);
    }

    #[test]
    fn mouse_is_translated_into_the_focused_pane() {
        let mut ui = ui_with("mouse = false");
        // Not requested by the pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), []);
        // Nor does a report from nowhere on the screen do anything.
        let mut on = ui_with("");
        assert_eq!(feed(&mut on, &[b"\x1b[<0;0;0M\x1b[<64;0;0M\x1b[<32;0;0M\x1b[<0;0;0m\x1b[<1;9999;9999M"]), []);
        output(&mut ui, 1, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), [input(b"\x1b[<0;9;3M")]);
        // Outside the focused pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M"]), []);
        output(&mut ui, 1, b"\x1b[?1006l");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3m"]), [input(&[0x1b, b'[', b'M', 35, 41, 35])]);
    }

    #[test]
    fn mouse_option_selects_and_scrolls() {
        let mut ui = ui();
        // A click in the other pane focuses it; on a window name, selects it.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        assert_eq!(status_left(&ui.view).0, " 0 ·0 sh ▸1 db ");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;6;11M"]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;11;11M"]), [cmd(Command::SelectWindow(1))]);
        // The session name opens the list of sessions and tabs.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;2;11M\x1b[<0;2;11m"]), []);
        assert!(matches!(ui.mode, Mode::Tree { .. }));
        feed(&mut ui, &[b"q"]);
        // The wheel on the bar goes through the tabs.
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;30;11M\x1b[<65;30;11M"]), [cmd(Command::PreviousWindow), cmd(Command::NextWindow)]);
        // The wheel scrolls history in copy mode and back out of it.
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("l{i}\r\n").into_bytes()).collect();
        output(&mut ui, 1, &lines);
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;50;3M"]), []);
        assert!(matches!(ui.mode, Mode::Copy(_)));
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 3);
        feed(&mut ui, &[b"\x1b[<65;50;3M"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        // A pane that wants the mouse still gets it.
        feed(&mut ui, &[b"q"]);
        output(&mut ui, 1, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;50;3M"]), [input(b"\x1b[<64;9;3M")]);
    }

    /// Pane 1 (focused, columns 41 to 80) showing "line 41 here" to
    /// "line 49 here" and a prompt.
    fn ui_with_lines() -> Ui {
        let mut ui = ui();
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("line {i} here\r\n").into_bytes()).collect();
        output(&mut ui, 1, &lines);
        output(&mut ui, 1, b"$ ");
        ui
    }

    /// As if the last click was long ago.
    fn wait(ui: &mut Ui) {
        ui.last_click = ui.last_click.map(|(x, y, at, n)| (x, y, at - Duration::from_secs(1), n));
    }

    #[test]
    fn dragging_selects_and_keys_copy() {
        let mut ui = ui_with_lines();
        // Down on the "4" of "line 43 here": nothing yet.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;47;3M"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // Dragged to the next line: a selection, which stays on release.
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;51;4M\x1b[<0;51;4m"]), []);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 9, sel: Some((_, 5)), .. })), "{:?}", ui.mode);
        // Nothing is copied until asked.
        assert_eq!(feed(&mut ui, &[b"\r"]), [Effect::Copy("43 here\nline 44 he".into())]);
        assert_eq!(ui.mode, Mode::Normal);
        // Dragging past the bottom scrolls towards the present, a row for
        // each report; past the pane's sides the column stops at its edge.
        feed(&mut ui, &[b"\x1b[<64;50;3M\x1b[<64;50;3M"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 6);
        feed(&mut ui, &[b"\x1b[<0;47;3M\x1b[<32;10;11M"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 5);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 0, sel: Some(_), .. })));
        feed(&mut ui, &[b"\x1b[<0;10;11m", b"q"]);
        assert_eq!((ui.focused_screen().unwrap().scrollback(), &ui.mode), (0, &Mode::Normal));
    }

    #[test]
    fn clicks_place_the_cursor_and_select_words_and_lines() {
        let mut ui = ui_with_lines();
        let click: &[u8] = b"\x1b[<0;51;3M\x1b[<0;51;3m";
        // One click outside copy mode is only a click.
        assert_eq!(feed(&mut ui, &[click]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // The second on the same cell selects the word under it.
        feed(&mut ui, &[click]);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 11, sel: Some((_, 8)), .. })), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("here".into())]);
        // The third, the line.
        feed(&mut ui, &[click]);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("line 43 here".into())]);
        // Then it starts over; so it does on another cell or after a pause.
        feed(&mut ui, &[click]);
        assert_eq!(ui.mode, Mode::Normal);
        feed(&mut ui, &[b"\x1b[<0;52;3M\x1b[<0;52;3m"]);
        assert_eq!(ui.mode, Mode::Normal);
        wait(&mut ui);
        feed(&mut ui, &[b"\x1b[<0;52;3M\x1b[<0;52;3m"]);
        assert_eq!(ui.mode, Mode::Normal);
        // Between words there is nothing to select.
        wait(&mut ui);
        feed(&mut ui, &[b"\x1b[<0;49;3M\x1b[<0;49;3m\x1b[<0;49;3M\x1b[<0;49;3m"]);
        assert_eq!(ui.mode, Mode::Normal);
        // In copy mode a click puts the cursor there and drops a selection.
        wait(&mut ui);
        feed(&mut ui, &[b"\x02[v", click]);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 9, sel: None, .. })), "{:?}", ui.mode);
    }

    #[test]
    fn dragging_the_line_between_panes_moves_it() {
        let mut ui = ui();
        // Column 40 is the line right of pane 2.
        let moved = |to| Effect::Send(C2S::MoveDivider { pane: 2, horizontal: true, to });
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;41;3M\x1b[<32;31;3M\x1b[<32;25;4M\x1b[<0;25;4m"]), [moved(30), moved(24)]);
        // Let go: motion means nothing any more.
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;20;4M"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // A server from before the request is not sent it.
        ui.on_server(S2C::Hello { proto: PROTO_VERSION }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;41;3M\x1b[<32;31;3M\x1b[<0;31;3m"]), []);
    }

    #[test]
    fn the_wheel_works_on_the_pane_under_it() {
        let mut ui = ui();
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("l{i}\r\n").into_bytes()).collect();
        output(&mut ui, 2, &lines);
        let to = |data: &[u8]| Effect::Send(C2S::InputTo { pane: 2, data: data.to_vec() });
        // Over the other pane: it is focused, and scrolls once it is.
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;5;3M"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        assert_eq!(ui.mode, Mode::Normal);
        let mut view = ui.view.clone();
        view.focus = 2;
        ui.on_server(S2C::View(view.clone()), &mut vec![]);
        assert!(matches!(ui.mode, Mode::Copy(_)));
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 3);
        // Down, where there is nothing below, asks for nothing.
        feed(&mut ui, &[b"q"]);
        view.focus = 1;
        ui.on_server(S2C::View(view), &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
        // A program there that asked for the mouse gets the wheel, where
        // the pointer is in its pane, without the focus moving.
        output(&mut ui, 2, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;5;3M"]), [to(b"\x1b[<64;5;3M")]);
        // One on the alternate screen that did not: arrow keys.
        output(&mut ui, 2, b"\x1b[?1000l\x1b[?1049h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), [to(b"\x1b[B\x1b[B\x1b[B")]);
        output(&mut ui, 1, b"\x1b[?1049h\x1b[?1h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;50;3M"]), [input(b"\x1bOA\x1bOA\x1bOA")]);
        // Not to a server from before the request.
        ui.on_server(S2C::Hello { proto: PROTO_VERSION }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
    }

    #[test]
    fn the_middle_button_pastes_what_was_copied() {
        let mut ui = ui_with_lines();
        // Nothing copied yet.
        assert_eq!(feed(&mut ui, &[b"\x1b[<1;50;3M\x1b[<1;50;3m"]), []);
        let click: &[u8] = b"\x1b[<0;51;3M\x1b[<0;51;3m";
        feed(&mut ui, &[click, click, b"y"]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<1;50;3M\x1b[<1;50;3m"]), [input(b"here")]);
        // Into another pane: focused, and marked as a paste if its program
        // asked. Only text arrives: nothing in it can end the paste.
        output(&mut ui, 2, b"\x1b[?2004h");
        ui.last_copy = Some("a\x1b[201~b\nc\x07\u{9b}d\te".into());
        assert_eq!(
            feed(&mut ui, &[b"\x1b[<1;5;3M"]),
            [cmd(Command::SelectPane(PaneSel::Id(2))), Effect::Send(C2S::InputTo { pane: 2, data: b"\x1b[200~a[201~b\rcd\te\x1b[201~".to_vec() })]
        );
        // A program that has the mouse is not pasted into.
        output(&mut ui, 2, b"\x1b[?1000h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<1;5;3M"]), []);
    }

    #[test]
    fn a_program_that_asked_for_the_mouse_keeps_it() {
        let mut ui = ui_with_lines();
        // Press, drag and release are its own, in its coordinates.
        output(&mut ui, 1, b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;47;3M\x1b[<32;51;4M\x1b[<0;51;4m"]), [input(b"\x1b[<0;6;3M\x1b[<32;10;4M\x1b[<0;10;4m")]);
        assert_eq!(ui.mode, Mode::Normal);
        // One that asked for presses only is not sent the dragging.
        output(&mut ui, 1, b"\x1b[?1002l\x1b[?1000h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;47;3M\x1b[<32;51;4M\x1b[<0;51;4m"]), [input(b"\x1b[<0;6;3M\x1b[<0;10;4m")]);
        assert_eq!(ui.mode, Mode::Normal);
    }

    fn on(browsers: u64, background: bool) -> Standing {
        Standing::On(crate::web::Running {
            addr: "127.0.0.1:7717".into(),
            exposed: false,
            background,
            browsers,
            words: "one two three".into(),
            until: None,
        })
    }

    fn off(exposed: bool) -> Standing {
        Standing::Off { addr: "127.0.0.1:7717".into(), exposed }
    }

    fn panel(ui: &Ui) -> &WebPanel {
        match &ui.mode {
            Mode::Web(p) => p,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_web_server_is_started_and_steered_from_a_panel() {
        let mut ui = ui();
        // The panel opens and asks how things stand.
        assert_eq!(feed(&mut ui, &[b"\x02W"]), [Effect::Web(WebDo::Look)]);
        assert_eq!(panel(&ui).standing, None);
        // Nothing to start or stop until that is known.
        assert_eq!(feed(&mut ui, &[b"s", b"n", b"p", b"y"]), []);
        ui.web_result(WebDo::Look, Ok(off(false)));
        assert_eq!(feed(&mut ui, &[b"n", b"p", b"y"]), []);
        assert_eq!(feed(&mut ui, &[b"s"]), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        // It could not: said in the panel, which stays.
        ui.web_result(WebDo::Start { exposed_ok: false }, Err("cannot listen".into()));
        assert_eq!(panel(&ui).note.as_deref(), Some("cannot listen"));
        assert_eq!(ui.web_running, None);
        assert_eq!(feed(&mut ui, &[b"\r"]), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        ui.web_result(WebDo::Start { exposed_ok: false }, Ok(on(0, true)));
        assert_eq!((panel(&ui).note.as_deref(), ui.web_running.as_deref()), (None, Some("127.0.0.1:7717")));

        // The passphrase is not shown until asked for, and is copied
        // without being shown.
        assert!(!panel(&ui).shown);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("one two three".into())]);
        assert!(!panel(&ui).shown && panel(&ui).note.is_some());
        assert_eq!(feed(&mut ui, &[b"p"]), []);
        assert!(panel(&ui).shown && panel(&ui).note.is_none());
        assert_eq!(feed(&mut ui, &[b"p"]), []);
        assert!(!panel(&ui).shown);

        // A new passphrase signs browsers out: asked first, and only y is yes.
        assert_eq!(feed(&mut ui, &[b"n", b"x"]), []);
        assert_eq!(panel(&ui).ask, None);
        assert_eq!(feed(&mut ui, &[b"n", b"y"]), [Effect::Web(WebDo::Renew)]);
        // Stopping at once with nobody signed in; asked first otherwise.
        assert_eq!(feed(&mut ui, &[b"s"]), [Effect::Web(WebDo::Stop)]);
        ui.web_result(WebDo::Look, Ok(on(2, true)));
        assert_eq!(feed(&mut ui, &[b"s"]), []);
        assert_eq!(panel(&ui).ask, Some(WebAsk::Stop));
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert_eq!(feed(&mut ui, &[b"s", b"y"]), [Effect::Web(WebDo::Stop)]);
        // Stopped: a passphrase that was showing is put away.
        feed(&mut ui, &[b"p"]);
        ui.web_result(WebDo::Stop, Ok(off(false)));
        assert!(!panel(&ui).shown && ui.web_running.is_none());
        assert_eq!(feed(&mut ui, &[b"r"]), [Effect::Web(WebDo::Look)]);
        assert_eq!(feed(&mut ui, &[b"q"]), []);
        assert_eq!(ui.mode, Mode::Normal);

        // Where other machines can reach it: only after a yes.
        feed(&mut ui, &[b"\x02W"]);
        ui.web_result(WebDo::Look, Ok(off(true)));
        assert_eq!(feed(&mut ui, &[b"s", b"n"]), []);
        assert_eq!(feed(&mut ui, &[b"s", b"y"]), [Effect::Web(WebDo::Start { exposed_ok: true })]);
        assert_eq!(feed(&mut ui, &[b"q"]), []);

        // As commands, without the panel: the answer is on the bar.
        assert_eq!(feed(&mut ui, &[b"\x02:web start\r"]), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        ui.web_result(WebDo::Start { exposed_ok: false }, Ok(on(0, true)));
        assert_eq!(ui.message.as_deref(), Some("web server running at http://127.0.0.1:7717/"));
        assert_eq!(feed(&mut ui, &[b"\x02:web stop\r"]), [Effect::Web(WebDo::Stop)]);
        ui.web_result(WebDo::Stop, Ok(off(false)));
        assert_eq!(ui.message.as_deref(), Some("web server not running"));
        // A look by the clock says nothing.
        ui.message = None;
        ui.web_result(WebDo::Look, Err("no".into()));
        assert_eq!(ui.message, None);
    }

    #[test]
    fn a_client_driven_from_elsewhere_cannot_touch_the_web_server() {
        let mut ui = ui();
        ui.local = false;
        for keys in [&b"\x02W"[..], b"\x02:web start\r", b"\x02:web stop\r", b"\x02:web new-passphrase\r"] {
            assert_eq!(feed(&mut ui, &[keys]), []);
            assert_eq!(ui.mode, Mode::Normal);
            assert!(ui.message.as_deref().is_some_and(|m| m.contains("only from a terminal on this machine")), "{:?}", ui.message);
        }
    }

    #[test]
    fn leaving_asks_while_a_web_server_started_here_runs() {
        let mut ui = ui();
        // None running, or one started in a terminal of its own: no question.
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r"]), [cmd(Command::KillServer)]);
        ui.web_result(WebDo::Look, Ok(on(0, false)));
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r"]), [cmd(Command::KillServer)]);

        ui.web_result(WebDo::Look, Ok(on(0, true)));
        // What leaves the server running does not ask: other sessions,
        // tabs and panes remain.
        for (line, c) in [("kill-session", Command::KillSession), ("kill-window", Command::KillWindow), ("kill-pane", Command::KillPane)] {
            assert_eq!(feed(&mut ui, &[format!("\x02:{line}\r").as_bytes()]), [cmd(c)], "{line}");
        }
        assert_eq!(feed(&mut ui, &[b"\x02d"]), [Effect::Detach]);
        // What ends it does, with three answers.
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r"]), []);
        assert!(matches!(&ui.mode, Mode::Leave { addr, .. } if addr == "127.0.0.1:7717"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"n"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r", b"d"]), [Effect::Detach]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r", b"y"]), []);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r", b"x"]), [cmd(Command::KillServer)]);

        // The last session, its last tab, its last pane.
        ui.view.sessions.truncate(1);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-session\r", b"x"]), [cmd(Command::KillSession)]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window\r"]), [cmd(Command::KillWindow)]);
        ui.view.windows.truncate(1);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window\r", b"x"]), [cmd(Command::KillWindow)]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-pane\r"]), [cmd(Command::KillPane)]);
        ui.view.panes.truncate(1);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-pane\r"]), []);
        assert!(matches!(ui.mode, Mode::Leave { .. }));
        assert_eq!(feed(&mut ui, &[b"x"]), [cmd(Command::KillPane)]);
        // Stopped: no more questions.
        ui.web_result(WebDo::Stop, Ok(off(false)));
        assert_eq!(feed(&mut ui, &[b"\x02:kill-pane\r"]), [cmd(Command::KillPane)]);
    }

    #[test]
    fn the_wheel_moves_through_lists_and_the_right_button_focuses() {
        let mut ui = ui();
        feed(&mut ui, &[b"\x02w"]);
        let at = |ui: &Ui| match &ui.mode {
            Mode::Tree { sel, .. } => *sel,
            other => panic!("{other:?}"),
        };
        let start = at(&ui);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
        assert_eq!(at(&ui), start + 1);
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;5;3M"]), []);
        assert_eq!(at(&ui), start);
        feed(&mut ui, &[b"q\x02?"]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
        assert!(matches!(ui.mode, Mode::Keys { scroll: 3 }), "{:?}", ui.mode);
        // A press there that is on nothing does nothing.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m"]), []);
        assert!(matches!(ui.mode, Mode::Keys { .. }));
        feed(&mut ui, &[b"q"]);

        // The right button: the pane under it comes forward, no more.
        assert_eq!(feed(&mut ui, &[b"\x1b[<2;5;3M\x1b[<2;5;3m"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<2;50;3M\x1b[<2;50;3m"]), []);
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn a_tab_is_closed_by_its_number_on_a_server_that_knows_how() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window -t 0\r"]), [cmd(Command::KillWindowAt(0))]);
        ui.on_server(S2C::Hello { proto: LEVEL_KILL_AT - 1 }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window -t 0\r"]), []);
        assert!(ui.message.as_deref().is_some_and(|m| m.contains("older than this client")), "{:?}", ui.message);
        // The older request still goes.
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window\r"]), [cmd(Command::KillWindow)]);
    }

    #[test]
    fn the_mouse_is_turned_off_and_on() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02M"]), []);
        assert_eq!((ui.mouse_on, ui.message.as_deref()), (false, Some("mouse off: your terminal has it")));
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m\x1b[<64;5;3M"]), []);
        feed(&mut ui, &[b"\x02M"]);
        assert_eq!((ui.mouse_on, ui.message.as_deref()), (true, Some("mouse on")));
        assert_eq!(feed(&mut ui, &[b"\x02:set -g mouse off\r"]), []);
        assert!(!ui.mouse_on);
    }

    #[test]
    fn copy_mode_moves_selects_and_copies() {
        let mut ui = ui();
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("line {i} here\r\n").into_bytes()).collect();
        output(&mut ui, 1, &lines);
        output(&mut ui, 1, b"$ ");
        // The cursor starts where the pane's is and scrolls when it leaves the top.
        assert_eq!(feed(&mut ui, &[b"\x02[kk"]), []);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        feed(&mut ui, &[b"kkkkkkkkk"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 2);
        feed(&mut ui, &[b"g"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 41);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { row: 0, .. })));
        // Select from the second word of line 0 to the first of line 1.
        assert_eq!(feed(&mut ui, &[b"0wvjb$b"]), []);
        let out = feed(&mut ui, &[b"y"]);
        assert_eq!(out, [Effect::Copy("0 here\nline 1 h".into())]);
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        // Escape drops a selection first, then leaves; q leaves at once.
        feed(&mut ui, &[b"\x02[v"]);
        let mut s = Scanner::default();
        s.feed(b"\x1b");
        ui.on_unit(&s.next(true).unwrap(), &mut vec![]);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { sel: None, .. })));
        assert_eq!(feed(&mut ui, &[b"q"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // Backwards selections and wrapped lines.
        output(&mut ui, 1, b"\r\n0123456789012345678901234567890123456789wrapped tail\r\n");
        assert_eq!(feed(&mut ui, &[b"\x02[kk0vj$y"]), [Effect::Copy("0123456789012345678901234567890123456789wrapped tail".into())]);
        assert_eq!(feed(&mut ui, &[b"\x02[k$vky"]), [Effect::Copy("12345678901234567890123456789wrapped tail".into())]);
    }

    #[test]
    fn welcome_screen() {
        // The prefix is the prefix here too: it does not type into the
        // field, it closes the screen for the command that follows.
        let mut ui = ui();
        ui.welcome();
        feed(&mut ui, &[b"\x02?"]);
        assert_eq!(ui.mode, Mode::Keys { scroll: 0 });
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"\x02c"]), [cmd(Command::NewWindow { target: None, relative: false })]);
        assert_eq!(ui.mode, Mode::Normal);
        let mut ui = ui_with("");
        ui.hosts = vec!["alpha".into(), "alice".into(), "db".into()];
        ui.welcome();
        let texts = |ui: &Ui, input: &str| ui.welcome_items(input).into_iter().map(|i| i.text).collect::<Vec<_>>();
        assert_eq!(texts(&ui, ""), ["Continue in session 0", "Switch to session work", "New local tab", "New session", "alpha", "alice", "db"]);
        assert_eq!(ui.welcome_items("")[0].note, "2 tabs");
        assert_eq!(ui.welcome_items("")[1].note, "1 tab");
        // Typing narrows the list; what was typed is itself a host to try.
        assert_eq!(texts(&ui, "al"), ["alpha", "alice", "New local tab", "al"]);
        assert_eq!(texts(&ui, "db"), ["db"]);
        assert_eq!(texts(&ui, "new"), ["New local tab", "New session", "new"]);
        // Keys go to the screen, not the pane. Enter alone carries on.
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"alx\x7f\x1b[B\r"]), [cmd(Command::NewWindow { target: Some("alice".into()), relative: false })]);
        assert_eq!(ui.mode, Mode::Normal);
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"u@h>x\r"]), [cmd(Command::NewWindow { target: Some("u@h>x".into()), relative: false })]);
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"\x1b[B\r"]), [cmd(Command::SwitchClient(SwitchTo::Target { session: "work".into(), window: None }))]);
        ui.welcome();
        assert_eq!(
            feed(&mut ui, &[b"\x1b[B\x1b[B\x1b[B\x1b[A\x1b[A\x1b[A\x1b[A\x1b[B\x1b[B\r"]),
            [cmd(Command::NewWindow { target: None, relative: false })]
        );
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"\x03x"]), [input(b"x")]);
    }

    #[test]
    fn hints_follow_the_mode_and_the_bindings() {
        let mut ui = ui();
        let keys = |ui: &Ui| ui.hints().items.into_iter().map(|h| format!("{} {}", h.keys(), h.what)).collect::<Vec<_>>().join(" | ");
        assert_eq!(ui.hints().lead.as_deref(), Some("C-b"));
        assert_eq!(
            keys(&ui),
            "c new tab | S ssh host | F ssh via this host | A save alias | U D send/get a file | % \" split | ←↑↓→ switch pane | n p next/previous tab | z zoom | [ scroll and copy | w sessions and tabs | d detach | ? all keys"
        );
        // Only a pane on another host has a route to save.
        ui.view.focus = 2;
        assert!(keys(&ui).starts_with("c new tab | S ssh host | F ssh via this host | % \" split | "), "{}", keys(&ui));
        ui.view.focus = 1;
        feed(&mut ui, &[b"\x02["]);
        assert_eq!(keys(&ui), "←↑↓→ hjkl move | w b word | 0 $ line start/end | g G top/bottom | Space select | Enter copy | q leave");
        feed(&mut ui, &[b"q\x02:"]);
        assert_eq!(keys(&ui), "Enter run | Esc cancel | C-u clear");
        feed(&mut ui, &[b"\x03\x02x"]);
        assert_eq!(keys(&ui), "y yes | any other key no");
        feed(&mut ui, &[b"n\x02\x1b[1;5A"]);
        assert_eq!(keys(&ui), "C-←↑↓→ resize | M-←↑↓→ resize by 5");
        // A key that was moved shows where it is now; one that was removed
        // is not offered.
        let ui = ui_with("[keys]\n\"c\" = \"\"\n\"t\" = \"new-window\"\n\"S\" = \"\"\n\"%\" = \"\"");
        assert!(keys(&ui).starts_with("t new tab | F ssh via this host | A save alias | U D send/get a file | \" split | "), "{}", keys(&ui));
    }

    #[test]
    fn saving_an_alias_offers_a_name() {
        let mut ui = ui();
        feed(&mut ui, &[b"\x02A"]);
        let Mode::Prompt { label, input, template } = &ui.mode else { panic!("{:?}", ui.mode) };
        assert_eq!((label.as_str(), template.as_deref()), ("Alias name:", Some("save-alias '%%'")));
        let offered = input.clone();
        assert!(offered.split('-').count() == 4 && crate::alias::valid_name(&offered), "{offered}");
        // Enter keeps the name offered.
        assert_eq!(feed(&mut ui, &[b"\r"]), [cmd(Command::SaveAlias { name: Some(offered), force: false })]);
        // Or it is changed first: C-u clears the field.
        assert_eq!(feed(&mut ui, &[b"\x02A", b"\x15work-db\r"]), [cmd(Command::SaveAlias { name: Some("work-db".into()), force: false })]);
        // Escape saves nothing.
        feed(&mut ui, &[b"\x02A"]);
        let mut s = Scanner::default();
        let mut out = vec![];
        s.feed(b"\x1b");
        while let Some(u) = s.next(true) {
            ui.on_unit(&u, &mut out);
        }
        assert_eq!((out, &ui.mode), (vec![], &Mode::Normal));
        // The welcome screen lists aliases with their routes, before hosts.
        ui.hosts = vec!["alpha".into()];
        ui.aliases = vec![("work".into(), "bastion›db".into())];
        ui.welcome();
        let items = ui.welcome_items("");
        let at = items.iter().position(|i| i.text == "+work").unwrap();
        assert_eq!((items[at].kind.as_str(), items[at].note.as_str()), ("alias", "bastion›db"));
        assert_eq!(items[at].command, Some(Command::NewWindow { target: Some("+work".into()), relative: false }));
        assert_eq!(items[at + 1].text, "alpha");
        // Found by name or by route; typed in full it is not offered twice.
        let texts = |ui: &Ui, input: &str| ui.welcome_items(input).into_iter().map(|i| i.text).collect::<Vec<_>>();
        assert_eq!(texts(&ui, "+wo"), ["+work", "+wo"]);
        assert_eq!(texts(&ui, "bastion"), ["+work", "bastion"]);
        assert_eq!(texts(&ui, "+work"), ["+work"]);
        assert_eq!(texts(&ui, "+work>db"), ["+work>db"]);
    }

    #[test]
    fn key_list_fits_and_scrolls() {
        let mut ui = ui();
        let list = ui.key_list();
        let find = |k: &str| list.iter().find(|(key, _, _)| key == k).map(|(_, v, c)| (v.as_str(), c.as_str())).unwrap();
        assert_eq!(find("c"), ("new local tab", "new-window"));
        assert_eq!(find("S"), ("open a host", "new-window …"));
        assert_eq!(find("A"), ("save this pane’s route as an alias", "save-alias …"));
        assert_eq!((find("U"), find("D")), (("send a file to this pane’s host", "upload …"), ("get a file from this pane’s host", "download …")));
        assert_eq!(find("$"), ("rename the session", "rename-session …"));
        assert_eq!(find("x"), ("close this pane (asks)", "kill-pane ?"));
        assert_eq!(find("←"), ("pane to the left", "select-pane -L"));
        assert_eq!((find("3"), find("M-1").0.starts_with("layout ")), (("tab 3", "select-window -t 3"), true));
        // Every default key says what it does.
        assert!(list.iter().all(|(_, _, c)| !c.is_empty()), "{:?}", list.iter().filter(|(_, _, c)| c.is_empty()).collect::<Vec<_>>());
        // 140 columns: two whole columns.
        let (cols, colw, rows, _) = ui.key_layout(140);
        assert!(cols == 2 && cols * colw <= 140 && rows == list.len().div_ceil(2), "{cols} {colw} {rows}");
        assert!(list.iter().all(|(k, v, c)| k.chars().count() + 4 + v.chars().count() + c.chars().count() < colw));
        // This screen is 81 wide and shows 9 rows: one column, scrolled.
        let (cols, _, rows, _) = ui.key_layout(81);
        assert!(cols == 1 && rows == list.len() && rows > ui.key_page());
        // Too narrow for one: still one column.
        assert_eq!(ui.key_layout(10).0, 1);
        feed(&mut ui, &[b"\x02?"]);
        assert_eq!(ui.mode, Mode::Keys { scroll: 0 });
        feed(&mut ui, &[b"jj\x1b[A"]);
        assert_eq!(ui.mode, Mode::Keys { scroll: 1 });
        feed(&mut ui, &[b"G"]);
        assert_eq!(ui.mode, Mode::Keys { scroll: rows - ui.key_page() });
        feed(&mut ui, &[b"jjjj \x1b[6~"]);
        assert_eq!(ui.mode, Mode::Keys { scroll: rows - ui.key_page() });
        feed(&mut ui, &[b"g"]);
        assert_eq!(ui.mode, Mode::Keys { scroll: 0 });
        // Other keys neither close it nor reach the pane; q closes.
        assert_eq!(feed(&mut ui, &[b"xc"]), []);
        assert_eq!(ui.mode, Mode::Keys { scroll: 0 });
        assert_eq!(feed(&mut ui, &[b"qz"]), [input(b"z")]);
    }

    #[test]
    fn choose_tree_switches_session_and_window() {
        let mut ui = ui();
        feed(&mut ui, &[b"\x02w"]);
        let Mode::Tree { items, sel } = &ui.mode else { panic!() };
        assert_eq!(items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(), ["0: 2 tabs", "    0: sh", "    1: db", "work: 1 tab", "    0: vim"]);
        assert_eq!(*sel, 2);
        assert_eq!(feed(&mut ui, &[b"jj\r"]), [cmd(Command::SwitchClient(SwitchTo::Target { session: "work".into(), window: Some(0) }))]);
        assert_eq!(feed(&mut ui, &[b"\x02skkkkkk\r"]), [cmd(Command::SwitchClient(SwitchTo::Target { session: "0".into(), window: None }))]);
        assert_eq!(feed(&mut ui, &[b"\x02sq"]), []);
    }
}
