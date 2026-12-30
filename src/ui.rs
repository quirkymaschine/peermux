//! The client's interface state: what a key means right now. Pure, so it can
//! be tested without a terminal.

use crate::command::{self, Command};
use crate::keys::{Mouse, key_name, parse_mouse};
use crate::proto::*;
use crate::term::plain_parser;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroU16;
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Debug, PartialEq)]
pub enum Confirming {
    Local(Vec<String>),
    Server(u64),
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Normal,
    Prefix,
    Prompt {
        label: String,
        input: String,
        template: Option<String>,
    },
    Confirm {
        text: String,
        action: Confirming,
    },
    Copy,
    Keys,
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Send(C2S),
    Detach,
    Exit(String),
}

pub struct Ui {
    prefix: Vec<u8>,
    pub bindings: BTreeMap<String, String>,
    scrollback: usize,
    pub mode: Mode,
    in_paste: bool,
    pub view: View,
    pub parsers: HashMap<PaneId, vt100::Parser>,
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

impl Ui {
    pub fn new(prefix: Vec<u8>, bindings: BTreeMap<String, String>, scrollback: usize) -> Self {
        Ui {
            prefix,
            bindings,
            scrollback,
            mode: Mode::Normal,
            in_paste: false,
            view: View::default(),
            parsers: HashMap::new(),
            message: None,
            confirms: VecDeque::new(),
        }
    }

    pub fn focused(&self) -> Option<&PaneInfo> {
        self.view.panes.iter().find(|p| p.id == self.view.focus)
    }

    pub fn focused_screen(&self) -> Option<&vt100::Screen> {
        self.parsers.get(&self.view.focus).map(|p| p.screen())
    }

    /// One key or escape sequence from the terminal.
    pub fn on_unit(&mut self, unit: &[u8], out: &mut Vec<Effect>) {
        self.message = None;
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => {
                if self.in_paste {
                    self.in_paste = unit != PASTE_END;
                    forward(out, unit);
                } else if unit == PASTE_START {
                    self.in_paste = true;
                    forward(out, unit);
                } else if unit == self.prefix {
                    self.mode = Mode::Prefix;
                } else if let Some(m) = parse_mouse(unit) {
                    self.mouse(m, out);
                } else {
                    forward(out, unit);
                }
            }
            Mode::Prefix => {
                if let Some(cmd) = key_name(unit).and_then(|k| self.bindings.get(&k)).cloned() {
                    self.run(&cmd, out);
                }
            }
            Mode::Prompt {
                label,
                mut input,
                template,
            } => match key_name(unit).as_deref() {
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
                    self.mode = Mode::Prompt {
                        label,
                        input,
                        template,
                    };
                }
            },
            Mode::Confirm { action, .. } => {
                let yes = matches!(unit, b"y" | b"Y");
                match action {
                    Confirming::Local(cmd) if yes => match command::parse(&cmd) {
                        Ok(c) => self.exec(c, out),
                        Err(e) => self.message = Some(e.to_string()),
                    },
                    Confirming::Local(_) => {}
                    Confirming::Server(id) => out.push(Effect::Send(C2S::Confirm { id, yes })),
                }
            }
            Mode::Copy => {
                let page = self.focused().map(|p| p.h as isize).unwrap_or(1);
                let delta = match key_name(unit).as_deref() {
                    Some("Up") | Some("k") => Some(1),
                    Some("Down") | Some("j") => Some(-1),
                    Some("PPage") | Some("C-b") => Some(page),
                    Some("NPage") | Some("C-f") | Some("Space") => Some(-page),
                    Some("C-u") => Some(page / 2),
                    Some("C-d") => Some(-page / 2),
                    Some("g") => Some(isize::MAX),
                    Some("G") => Some(isize::MIN),
                    Some("q") | Some("Escape") | Some("Enter") | Some("C-c") => None,
                    _ => Some(0),
                };
                match delta {
                    Some(d) => {
                        self.scroll(d);
                        self.mode = Mode::Copy;
                    }
                    None => self.scroll(isize::MIN),
                }
            }
            Mode::Keys => {}
        }
        self.next_confirm();
    }

    fn next_confirm(&mut self) {
        if self.mode == Mode::Normal
            && let Some((id, text)) = self.confirms.pop_front()
        {
            self.mode = Mode::Confirm {
                text,
                action: Confirming::Server(id),
            };
        }
    }

    fn scroll(&mut self, delta: isize) {
        if let Some(p) = self.parsers.get_mut(&self.view.focus) {
            let cur = p.screen().scrollback() as isize;
            p.screen_mut()
                .set_scrollback(cur.saturating_add(delta).max(0) as usize);
        }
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
                self.mode = Mode::Copy;
                if page_up {
                    self.scroll(self.focused().map(|p| p.h as isize).unwrap_or(1));
                }
            }
            Command::CommandPrompt {
                prompt,
                initial,
                template,
            } => {
                self.mode = Mode::Prompt {
                    label: prompt.unwrap_or_else(|| ":".into()),
                    input: initial.unwrap_or_default(),
                    template,
                }
            }
            Command::ConfirmBefore { prompt, command } => {
                let text =
                    prompt.unwrap_or_else(|| format!("Confirm '{}'? (y/n)", command.join(" ")));
                self.mode = Mode::Confirm {
                    text,
                    action: Confirming::Local(command),
                };
            }
            Command::ListKeys => self.mode = Mode::Keys,
            Command::SendPrefix => {
                let p = self.prefix.clone();
                forward(out, &p);
            }
            Command::DisplayMessage(m) => self.message = Some(m),
            other => out.push(Effect::Send(C2S::Command(other))),
        }
    }

    /// The outer terminal reports in SGR form with screen coordinates; the
    /// pane gets pane coordinates in the encoding it asked for.
    fn mouse(&mut self, m: Mouse, out: &mut Vec<Effect>) {
        let (Some(p), Some(screen)) = (self.focused(), self.focused_screen()) else {
            return;
        };
        if screen.mouse_protocol_mode() == MouseProtocolMode::None {
            return;
        }
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        if x < p.x || x >= p.x + p.w || y < p.y || y >= p.y + p.h {
            return;
        }
        let (lx, ly) = (x - p.x + 1, y - p.y + 1);
        let bytes = match screen.mouse_protocol_encoding() {
            MouseProtocolEncoding::Sgr => format!(
                "\x1b[<{};{};{}{}",
                m.b,
                lx,
                ly,
                if m.release { 'm' } else { 'M' }
            )
            .into_bytes(),
            _ => {
                if lx > 223 || ly > 223 || m.b > 223 {
                    return;
                }
                let b = if m.release { (m.b & !3) | 3 } else { m.b };
                vec![0x1b, b'[', b'M', 32 + b as u8, 32 + lx as u8, 32 + ly as u8]
            }
        };
        forward(out, &bytes);
    }

    pub fn on_server(&mut self, msg: S2C, out: &mut Vec<Effect>) {
        match msg {
            S2C::Hello { .. } | S2C::OpenResult(_) => {}
            S2C::View(v) => {
                self.parsers
                    .retain(|id, _| v.panes.iter().any(|p| p.id == *id));
                for p in &v.panes {
                    if let (Some(parser), Some(rows), Some(cols)) = (
                        self.parsers.get_mut(&p.id),
                        NonZeroU16::new(p.h),
                        NonZeroU16::new(p.w),
                    ) && parser.screen().size() != (rows, cols)
                    {
                        parser.set_size(rows, cols);
                    }
                }
                if v.focus != self.view.focus && self.mode == Mode::Copy {
                    self.scroll(isize::MIN);
                    self.mode = Mode::Normal;
                }
                self.view = v;
            }
            S2C::Output { pane, data } => {
                if let Some(p) = self.parsers.get_mut(&pane) {
                    p.process(&data);
                }
            }
            S2C::Snapshot {
                pane,
                rows,
                cols,
                data,
            } => {
                self.parsers
                    .insert(pane, plain_parser(rows, cols, self.scrollback, &data));
            }
            S2C::Message(m) => self.message = Some(m),
            S2C::Confirm { id, text } => {
                self.confirms.push_back((id, text));
                self.next_confirm();
            }
            S2C::Exit(reason) => out.push(Effect::Exit(reason)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::PaneSel;
    use crate::config::Config;
    use crate::keys::Scanner;

    fn ui() -> Ui {
        let c = Config::default();
        let mut ui = Ui::new(c.prefix_bytes().unwrap(), c.bindings(), 100);
        let mut out = vec![];
        ui.on_server(
            S2C::Snapshot {
                pane: 1,
                rows: 10,
                cols: 40,
                data: vec![],
            },
            &mut out,
        );
        ui.on_server(
            S2C::View(View {
                rows: 11,
                cols: 81,
                windows: vec![],
                panes: vec![
                    PaneInfo {
                        id: 2,
                        x: 0,
                        y: 0,
                        w: 40,
                        h: 10,
                        label: "local".into(),
                        state: "local".into(),
                    },
                    PaneInfo {
                        id: 1,
                        x: 41,
                        y: 0,
                        w: 40,
                        h: 10,
                        label: "a›b".into(),
                        state: "ssh".into(),
                    },
                ],
                focus: 1,
                zoomed: false,
            }),
            &mut out,
        );
        ui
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

    #[test]
    fn everything_but_the_prefix_passes_through_verbatim() {
        let mut ui = ui();
        let raw = b"ls -la\r\x1b[A\x1bOB\x1b[1;5C\x01\x03\x1bx\xe2\x82\xac\x1b[13;2u";
        assert_eq!(feed(&mut ui, &[raw]), [input(raw)]);
    }

    #[test]
    fn prefix_once_reaches_a_command() {
        let mut ui = ui();
        assert_eq!(
            feed(&mut ui, &[b"a\x02c", b"b"]),
            [
                input(b"a"),
                Effect::Send(C2S::Command(Command::NewWindow {
                    target: None,
                    relative: false
                })),
                input(b"b")
            ]
        );
        // Prefix and key split across reads, and an arrow as the key.
        assert_eq!(
            feed(&mut ui, &[b"\x02", b"\x1b", b"[D"]),
            [Effect::Send(C2S::Command(Command::SelectPane(
                PaneSel::Dir(crate::command::Dir::Left)
            )))]
        );
        // Unbound key after the prefix is swallowed.
        assert_eq!(feed(&mut ui, &[b"\x02Qz"]), [input(b"z")]);
    }

    #[test]
    fn prefix_twice_sends_it_literally() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02\x02x"]), [input(b"\x02x")]);
    }

    #[test]
    fn paste_is_never_interpreted() {
        let mut ui = ui();
        let raw = b"\x1b[200~a\x02d\x02c\x1b[201~";
        assert_eq!(feed(&mut ui, &[raw]), [input(raw)]);
        assert_eq!(feed(&mut ui, &[b"\x02d"]), [Effect::Detach]);
    }

    #[test]
    fn ssh_prompt_opens_a_target() {
        let mut ui = ui();
        assert_eq!(
            feed(&mut ui, &[b"\x02Sbastion>dx\x7fb\r"]),
            [Effect::Send(C2S::Command(Command::NewWindow {
                target: Some("bastion>db".into()),
                relative: false
            }))]
        );
        assert_eq!(
            feed(&mut ui, &[b"\x02Fdb\r"]),
            [Effect::Send(C2S::Command(Command::NewWindow {
                target: Some("db".into()),
                relative: true
            }))]
        );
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
        assert_eq!(
            feed(&mut ui, &[b"\x02xy"]),
            [Effect::Send(C2S::Command(Command::KillPane))]
        );
        // A server confirmation waits for the prompt in progress.
        let mut out = vec![];
        feed(&mut ui, &[b"\x02:"]);
        ui.on_server(
            S2C::Confirm {
                id: 7,
                text: "open?".into(),
            },
            &mut out,
        );
        assert!(matches!(ui.mode, Mode::Prompt { .. }));
        feed(&mut ui, &[b"\x1b\x1b"]);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        assert_eq!(
            feed(&mut ui, &[b"x"]),
            [Effect::Send(C2S::Confirm { id: 7, yes: false })]
        );
    }

    #[test]
    fn mouse_is_translated_into_the_focused_pane() {
        let mut ui = ui();
        // Not requested by the pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), []);
        ui.on_server(
            S2C::Output {
                pane: 1,
                data: b"\x1b[?1000h\x1b[?1006h".to_vec(),
            },
            &mut vec![],
        );
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), [input(b"\x1b[<0;9;3M")]);
        // Outside the focused pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M"]), []);
        ui.on_server(
            S2C::Output {
                pane: 1,
                data: b"\x1b[?1006l".to_vec(),
            },
            &mut vec![],
        );
        assert_eq!(
            feed(&mut ui, &[b"\x1b[<0;50;3m"]),
            [input(&[0x1b, b'[', b'M', 35, 41, 35])]
        );
    }

    #[test]
    fn copy_mode_scrolls_locally() {
        let mut ui = ui();
        let mut text = Vec::new();
        for i in 0..50 {
            text.extend(format!("l{i}\r\n").into_bytes());
        }
        ui.on_server(
            S2C::Output {
                pane: 1,
                data: text,
            },
            &mut vec![],
        );
        assert_eq!(feed(&mut ui, &[b"\x02[kk"]), []);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 2);
        feed(&mut ui, &[b"g"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 41);
        feed(&mut ui, &[b"q"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        assert_eq!(ui.mode, Mode::Normal);
    }
}
