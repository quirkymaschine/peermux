//! The client's interface state: what a key means right now. Pure, so it can
//! be tested without a terminal.

use crate::command::{self, Command, PaneSel, SwitchTo};
use crate::config::Config;
use crate::keys::{Mouse, ignorable, key_bytes, key_name, kitty_bytes, parse_mouse};
use crate::proto::*;
use crate::term::{Mirror, mirror};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroU16;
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
}

#[derive(Debug, PartialEq, Clone)]
pub struct WelcomeItem {
    pub kind: String,
    pub text: String,
    pub note: String,
    /// What choosing it asks of the server; nothing for "stay here".
    pub command: Option<Command>,
}

/// What the keys do in the current mode, for the hints bar: an optional
/// leading key (the prefix) and then (keys, what they do).
pub struct Hints {
    pub lead: Option<String>,
    pub items: Vec<(String, String)>,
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
}

pub struct Ui {
    prefix: Vec<u8>,
    pub prefix_name: String,
    pub bindings: BTreeMap<String, String>,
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
    scrollback: usize,
    pub mode: Mode,
    in_paste: bool,
    pub view: View,
    pub parsers: HashMap<PaneId, Mirror>,
    pub message: Option<String>,
    confirms: VecDeque<(u64, String)>,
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
            defaults: crate::keys::default_bindings(),
            hints_on: cfg.hints,
            hosts: Vec::new(),
            aliases: Vec::new(),
            repeat: cfg.repeat.clone(),
            repeat_seq: 0,
            mouse_on: cfg.mouse,
            scrollback: cfg.scrollback,
            mode: Mode::Normal,
            in_paste: false,
            screen_cols: None,
            view: View::default(),
            parsers: HashMap::new(),
            message: None,
            confirms: VecDeque::new(),
        }
    }

    /// The key that now does what `default_key` does out of the box.
    fn key_for(&self, default_key: &str) -> Option<String> {
        let cmd = self.defaults.get(default_key)?;
        if self.bindings.get(default_key) == Some(cmd) {
            return Some(pretty(default_key));
        }
        self.bindings.iter().find(|(_, v)| *v == cmd).map(|(k, _)| pretty(k))
    }

    /// Several default keys as one hint: all that are still bound.
    fn keys_for(&self, default_keys: &[&str], sep: &str) -> Option<String> {
        let keys: Vec<String> = default_keys.iter().filter_map(|k| self.key_for(k)).collect();
        (!keys.is_empty()).then(|| keys.join(sep))
    }

    pub fn hints(&self) -> Hints {
        let fixed = |items: &[(&str, String)]| items.iter().map(|(k, l)| (k.to_string(), l.clone())).collect::<Vec<_>>();
        let arrows = "←↑↓→";
        match &self.mode {
            Mode::Normal | Mode::Prefix => {
                // Only a pane on another host has a route to save.
                let remote = self.focused().is_some_and(|p| p.state != "local");
                let list: [(Option<String>, String); 12] = [
                    (self.key_for("c"), msg!("hint.new_tab")),
                    (self.key_for("S"), msg!("hint.ssh")),
                    (self.key_for("F"), msg!("hint.ssh_here")),
                    (self.key_for("A").filter(|_| remote), msg!("hint.save_alias")),
                    (self.keys_for(&["%", "\""], " "), msg!("hint.split")),
                    (self.keys_for(&["Left", "Up", "Down", "Right"], ""), msg!("hint.pane")),
                    (self.keys_for(&["n", "p"], " "), msg!("hint.next_prev")),
                    (self.key_for("z"), msg!("hint.zoom")),
                    (self.key_for("["), msg!("hint.copy_mode")),
                    (self.key_for("w"), msg!("hint.sessions")),
                    (self.key_for("d"), msg!("hint.detach")),
                    (self.key_for("?"), msg!("hint.all_keys")),
                ];
                Hints { lead: Some(self.prefix_name.clone()), items: list.into_iter().filter_map(|(k, l)| Some((k?, l))).collect() }
            }
            Mode::Repeat => Hints {
                lead: None,
                items: fixed(&[(&format!("C-{arrows}"), msg!("hint.resize")), (&format!("M-{arrows}"), msg!("hint.resize_more"))])
                    .into_iter()
                    .filter(|(k, _)| self.repeat.iter().any(|r| r.starts_with(&k[..2])))
                    .collect(),
            },
            Mode::Prompt { .. } => {
                Hints { lead: None, items: fixed(&[("Enter", msg!("hint.run")), ("Esc", msg!("hint.cancel")), ("C-u", msg!("hint.clear"))]) }
            }
            Mode::Confirm { .. } => Hints { lead: None, items: vec![("y".into(), msg!("hint.yes")), (msg!("hint.other_key"), msg!("hint.no"))] },
            Mode::Copy(_) => Hints {
                lead: None,
                items: fixed(&[
                    (&format!("{arrows} hjkl"), msg!("hint.move")),
                    ("w b", msg!("hint.word")),
                    ("0 $", msg!("hint.line_ends")),
                    ("g G", msg!("hint.top_bottom")),
                    ("Space", msg!("hint.select")),
                    ("Enter", msg!("hint.copy")),
                    ("q", msg!("hint.quit")),
                ]),
            },
            Mode::Keys { .. } => Hints { lead: None, items: fixed(&[("↑↓ PgUp PgDn", msg!("hint.scroll")), ("q", msg!("hint.close"))]) },
            Mode::Tree { .. } => {
                Hints { lead: None, items: fixed(&[("↑↓", msg!("hint.move")), ("Enter", msg!("hint.switch")), ("q", msg!("hint.close"))]) }
            }
            Mode::Welcome { .. } => Hints {
                lead: None,
                items: fixed(&[
                    ("↑↓", msg!("hint.move")),
                    ("Enter", msg!("hint.open")),
                    ("a-z", msg!("hint.type_host")),
                    ("Esc", msg!("hint.close")),
                    (&format!("{} ?", self.prefix_name), msg!("hint.all_keys")),
                ]),
            },
        }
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
            if matches!(self.mode, Mode::Normal | Mode::Copy(_) | Mode::Repeat) {
                self.mouse(m, out);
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
            other => out.push(Effect::Send(C2S::Command(other))),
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

    /// The outer terminal reports in SGR form with screen coordinates. A pane
    /// that asked for the mouse gets it, in pane coordinates and its own
    /// encoding; otherwise, with `mouse` on, clicks select and the wheel
    /// scrolls history.
    fn mouse(&mut self, m: Mouse, out: &mut Vec<Effect>) {
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        let wheel = m.b & 64 != 0;
        let click = !m.release && !wheel && m.b & 32 == 0 && m.b & 3 == 0;
        if self.mouse_on && click && y + 1 == self.view.rows {
            if let Some((_, _, index)) = status_left(&self.view).1.into_iter().find(|(a, b, _)| x >= *a && x < *b) {
                out.push(Effect::Send(C2S::Command(Command::SelectWindow(index))));
            }
            return;
        }
        let Some(p) = self.view.panes.iter().find(|p| x >= p.x && x < p.x + p.w && y >= p.y && y < p.y + p.h).cloned() else { return };
        if p.id != self.view.focus {
            if self.mouse_on && click {
                if matches!(self.mode, Mode::Copy(_)) {
                    self.set_scroll(0);
                }
                self.mode = Mode::Normal;
                out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
            }
            return;
        }
        let Some(screen) = self.focused_screen() else { return };
        if screen.mouse_protocol_mode() != MouseProtocolMode::None && !matches!(self.mode, Mode::Copy(_)) {
            let (lx, ly) = (x - p.x + 1, y - p.y + 1);
            let bytes = match screen.mouse_protocol_encoding() {
                MouseProtocolEncoding::Sgr => format!("\x1b[<{};{};{}{}", m.b, lx, ly, if m.release { 'm' } else { 'M' }).into_bytes(),
                _ => {
                    if lx > 223 || ly > 223 || m.b > 223 {
                        return;
                    }
                    let b = if m.release { (m.b & !3) | 3 } else { m.b };
                    vec![0x1b, b'[', b'M', 32 + b as u8, 32 + lx as u8, 32 + ly as u8]
                }
            };
            return forward(out, &bytes);
        }
        if self.mouse_on && wheel {
            let up = m.b & 3 == 0;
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
    }

    pub fn on_server(&mut self, msg: S2C, out: &mut Vec<Effect>) {
        match msg {
            S2C::Hello { .. } | S2C::OpenResult(_) | S2C::Sessions(_) | S2C::Tree(_) | S2C::Opened(_) | S2C::Controlled(_) => {}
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
        let mut ui = ui();
        // Not requested by the pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), []);
        output(&mut ui, 1, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), [input(b"\x1b[<0;9;3M")]);
        // Outside the focused pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M"]), []);
        output(&mut ui, 1, b"\x1b[?1006l");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3m"]), [input(&[0x1b, b'[', b'M', 35, 41, 35])]);
    }

    #[test]
    fn mouse_option_selects_and_scrolls() {
        let mut ui = ui_with("mouse = true");
        // A click in the other pane focuses it; on a window name, selects it.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        assert_eq!(status_left(&ui.view).0, " 0 ·0 sh ▸1 db ");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;6;11M"]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;11;11M"]), [cmd(Command::SelectWindow(1))]);
        // The session name is not a tab.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;2;11M"]), []);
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
        let keys = |ui: &Ui| ui.hints().items.into_iter().map(|(k, l)| format!("{k} {l}")).collect::<Vec<_>>().join(" | ");
        assert_eq!(ui.hints().lead.as_deref(), Some("C-b"));
        assert_eq!(
            keys(&ui),
            "c new tab | S ssh host | F ssh via this host | A save alias | % \" split | ←↑↓→ switch pane | n p next/previous tab | z zoom | [ scroll and copy | w sessions and tabs | d detach | ? all keys"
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
        assert!(keys(&ui).starts_with("t new tab | F ssh via this host | A save alias | \" split | "), "{}", keys(&ui));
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
