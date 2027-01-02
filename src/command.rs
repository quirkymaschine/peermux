//! Commands, named and shaped after tmux's so bindings and the `:` prompt
//! feel the same.

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum PaneSel {
    Dir(Dir),
    Next,
    Prev,
    Last,
    Id(u64),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum SwitchTo {
    Next,
    Prev,
    Target { session: String, window: Option<usize> },
}

#[allow(clippy::enum_variant_names)]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Command {
    NewWindow {
        target: Option<String>,
        relative: bool,
    },
    SplitWindow {
        horizontal: bool,
        target: Option<String>,
        relative: bool,
    },
    SelectPane(PaneSel),
    NextWindow,
    PreviousWindow,
    LastWindow,
    SelectWindow(usize),
    KillPane,
    KillWindow,
    KillServer,
    Zoom,
    ResizePane(Dir, u16),
    RenameWindow(String),
    SwapPane {
        up: bool,
    },
    BreakPane,
    RespawnPane,
    NewSession(Option<String>),
    SwitchClient(SwitchTo),
    RenameSession(String),
    KillSession,
    /// None: the next layout in the cycle.
    SelectLayout(Option<String>),
    // Handled by the client:
    DetachClient,
    CopyMode {
        page_up: bool,
    },
    CommandPrompt {
        prompt: Option<String>,
        initial: Option<String>,
        template: Option<String>,
    },
    ConfirmBefore {
        prompt: Option<String>,
        command: Vec<String>,
    },
    ListKeys,
    ChooseTree,
    SendPrefix,
    DisplayMessage(String),
    /// Save the focused pane's route under a name. Without one the client
    /// asks, offering a generated name.
    SaveAlias {
        name: Option<String>,
        force: bool,
    },
    DeleteAlias(String),
    RenameAlias(String, String),
    /// Handled by the client, for itself: turn something on or off, or the
    /// other way round when no value is given.
    SetOption {
        name: String,
        value: Option<bool>,
    },
    /// Handled by the client: `peermux web` for this server, from inside
    /// peermux. Without a word, the panel that shows and steers it.
    Web(Option<WebOp>),
    /// Close the tab with this index, the active one or not.
    KillWindowAt(usize),
    /// Handled by the client, for itself: another prefix key until it
    /// detaches, or without a key, say which it is. (Last, as new commands
    /// are: the server knows them by their place.)
    SetPrefix(Option<String>),
    /// Handled by the client: copy between this machine and the focused
    /// pane's host. `up` is from here to there.
    Transfer {
        up: bool,
        recursive: bool,
        force: bool,
        from: String,
        to: Option<String>,
    },
    /// Name the tab with this index, the active one or not, in this
    /// session or the one named. An empty name is the tab's own again: its
    /// program's title, or what runs in it.
    RenameWindowAt {
        session: Option<String>,
        index: usize,
        name: String,
    },
    /// Name a session, the current one or not.
    RenameSessionAt {
        session: String,
        name: String,
    },
    /// Close a session, the current one or not, with all its tabs.
    KillSessionAt(String),
    /// Close a tab of a session that is not the current one.
    KillWindowIn {
        session: String,
        index: usize,
    },
    /// Two tabs of a session change places, and their numbers with them.
    SwapWindows {
        session: Option<String>,
        a: usize,
        b: usize,
    },
    /// A tab goes to another session: to its end, or as its first.
    MoveWindowTo {
        session: Option<String>,
        index: usize,
        to: String,
        first: bool,
    },
    /// Handled by the client: the current tab one place to the left or
    /// the right.
    ShiftWindow {
        left: bool,
    },
    /// The server starts again, as the installed version; what runs in
    /// its panes goes on.
    RestartServer,
    /// Handled by the client: the settings, in a list inside peermux, or
    /// (`file`) the file itself in an editor.
    EditConfig {
        file: bool,
    },
    /// The server and its clients read the settings again.
    ReloadConfig,
    /// The settings are in this file from now on, until the server stops;
    /// with none, in the usual one again.
    LoadConfig(Option<String>),
    /// Not typed: what the client makes of `edit-config -f`. A tab with
    /// the file of the settings in this editor, which is the client's.
    EditConfigFile {
        editor: String,
    },
    /// The tabs of a session (the client's, for none) are numbered from 0
    /// again, in the order they are in.
    RenumberWindows {
        session: Option<String>,
    },
    /// Handled by the client: copy mode, asking what to look for.
    CopySearch,
    /// What is typed goes into every pane of the tab, or into the focused
    /// one alone again; the other of the two, for no word.
    SyncPanes(Option<bool>),
    /// Write down the tabs of the session, their panes and where those
    /// are, under a name.
    SaveLayout(String),
    /// Open what was written down under a name as a new session.
    LoadLayout(String),
    /// Type a copy the server keeps into the focused pane: the newest,
    /// for none.
    PasteBuffer(Option<u64>),
    /// The copies the server keeps, to choose one from.
    ChooseBuffer,
    DeleteBuffer(u64),
    /// Write down what the focused pane prints, as a cast or (`text`) as
    /// text alone, in this file or one the server names; or stop doing so.
    /// With nothing said, the one of the two that it is not doing.
    Record {
        text: bool,
        file: Option<String>,
        stop: bool,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum WebOp {
    Start,
    Stop,
    NewPassphrase,
}

/// Split a command line into words; single and double quotes group, backslash
/// escapes outside single quotes.
pub fn split_words(s: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if have {
                    words.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' | '"' => {
                have = true;
                loop {
                    match chars.next() {
                        None => fail!("command.unterminated_quote"),
                        Some(q) if q == c => break,
                        Some('\\') if c == '"' => cur.push(chars.next().ok_or_else(|| err!("command.trailing_backslash"))?),
                        Some(x) => cur.push(x),
                    }
                }
            }
            '\\' => {
                have = true;
                cur.push(chars.next().ok_or_else(|| err!("command.trailing_backslash"))?);
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        words.push(cur);
    }
    Ok(words)
}

/// A tab said as `index`, `:index` or `session:index`.
fn window_target(t: &str) -> Result<(Option<String>, usize)> {
    let (session, index) = match t.rsplit_once(':') {
        Some(("", i)) => (None, i),
        Some((s, i)) => (Some(s.to_string()), i),
        None => (None, t),
    };
    Ok((session, index.parse().map_err(|_| err!("command.bad_index", value = t))?))
}

fn dir_flag(f: &str) -> Option<Dir> {
    Some(match f {
        "-U" => Dir::Up,
        "-D" => Dir::Down,
        "-L" => Dir::Left,
        "-R" => Dir::Right,
        _ => return None,
    })
}

pub fn parse_str(s: &str) -> Result<Command> {
    parse(&split_words(s)?)
}

pub fn parse(words: &[String]) -> Result<Command> {
    let (name, args) = words.split_first().ok_or_else(|| err!("command.empty"))?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let none = |c: Command| {
        if args.is_empty() { Ok(c) } else { Err(err!("command.unexpected_argument", command = name, argument = &args[0])) }
    };
    match name.as_str() {
        "new-window" | "neww" | "open" => {
            let mut relative = false;
            let mut target = None;
            for a in &args {
                match *a {
                    "-r" => relative = true,
                    a if a.starts_with('-') => fail!("command.unknown_flag", command = name, flag = a),
                    a if target.is_none() => target = Some(a.to_string()),
                    a => fail!("command.unexpected_argument", command = name, argument = a),
                }
            }
            Ok(Command::NewWindow { target, relative })
        }
        "split-window" | "splitw" => {
            let mut horizontal = false;
            let mut relative = false;
            let mut target = None;
            for a in &args {
                match *a {
                    "-h" => horizontal = true,
                    "-v" => horizontal = false,
                    "-r" => relative = true,
                    a if a.starts_with('-') => fail!("command.unknown_flag", command = name, flag = a),
                    a if target.is_none() => target = Some(a.to_string()),
                    a => fail!("command.unexpected_argument", command = name, argument = a),
                }
            }
            Ok(Command::SplitWindow { horizontal, target, relative })
        }
        "select-pane" | "selectp" => match args.as_slice() {
            [f] if dir_flag(f).is_some() => Ok(Command::SelectPane(PaneSel::Dir(dir_flag(f).unwrap()))),
            ["-l"] => Ok(Command::SelectPane(PaneSel::Last)),
            ["-t", ":.+"] => Ok(Command::SelectPane(PaneSel::Next)),
            ["-t", ":.-"] => Ok(Command::SelectPane(PaneSel::Prev)),
            ["-t", id] if id.starts_with('%') && id[1..].parse::<u64>().is_ok() => Ok(Command::SelectPane(PaneSel::Id(id[1..].parse().unwrap()))),
            _ => fail!("command.usage.select_pane"),
        },
        "last-pane" | "lastp" => none(Command::SelectPane(PaneSel::Last)),
        "next-window" | "next" => none(Command::NextWindow),
        "previous-window" | "prev" => none(Command::PreviousWindow),
        "last-window" | "last" => none(Command::LastWindow),
        "select-window" | "selectw" => match args.as_slice() {
            ["-t", n] | [n] => Ok(Command::SelectWindow(n.trim_start_matches(':').parse().map_err(|_| err!("command.bad_index", value = *n))?)),
            _ => fail!("command.usage.select_window"),
        },
        "kill-pane" | "killp" => none(Command::KillPane),
        "kill-window" | "killw" => match args.as_slice() {
            [] => Ok(Command::KillWindow),
            ["-t", t] => {
                let index = |n: &str| n.parse().map_err(|_| err!("command.bad_index", value = *t));
                match t.rsplit_once(':') {
                    Some(("", n)) => Ok(Command::KillWindowAt(index(n)?)),
                    Some((s, n)) => Ok(Command::KillWindowIn { session: s.to_string(), index: index(n)? }),
                    None => Ok(Command::KillWindowAt(index(t)?)),
                }
            }
            _ => fail!("command.usage.kill_window"),
        },
        "kill-server" => none(Command::KillServer),
        "restart-server" => none(Command::RestartServer),
        "edit-config" => match args.as_slice() {
            [] => Ok(Command::EditConfig { file: false }),
            ["-f"] => Ok(Command::EditConfig { file: true }),
            _ => fail!("command.usage.edit_config"),
        },
        "reload-config" => none(Command::ReloadConfig),
        "load-config" => match args.as_slice() {
            [] => Ok(Command::LoadConfig(None)),
            [path] => Ok(Command::LoadConfig(Some(path.to_string()))),
            _ => fail!("command.usage.load_config"),
        },
        "resize-pane" | "resizep" => match args.as_slice() {
            ["-Z"] => Ok(Command::Zoom),
            [f] if dir_flag(f).is_some() => Ok(Command::ResizePane(dir_flag(f).unwrap(), 1)),
            [f, n] if dir_flag(f).is_some() => {
                Ok(Command::ResizePane(dir_flag(f).unwrap(), n.parse().map_err(|_| err!("command.bad_amount", value = *n))?))
            }
            _ => fail!("command.usage.resize_pane"),
        },
        "rename-window" | "renamew" => match args.as_slice() {
            ["-t", t, n] => {
                let (session, index) = match t.rsplit_once(':') {
                    Some(("", i)) => (None, i),
                    Some((s, i)) => (Some(s.to_string()), i),
                    None => (None, *t),
                };
                let index = index.parse().map_err(|_| err!("command.bad_index", value = *t))?;
                Ok(Command::RenameWindowAt { session, index, name: n.to_string() })
            }
            [n] => Ok(Command::RenameWindow(n.to_string())),
            _ => fail!("command.usage.rename_window"),
        },
        "swap-window" | "swapw" => match args.as_slice() {
            ["-L"] => Ok(Command::ShiftWindow { left: true }),
            ["-R"] => Ok(Command::ShiftWindow { left: false }),
            ["-s", s, "-t", t] => {
                let (session, a) = window_target(s)?;
                let b = t.trim_start_matches(':').parse().map_err(|_| err!("command.bad_index", value = *t))?;
                Ok(Command::SwapWindows { session, a, b })
            }
            _ => fail!("command.usage.swap_window"),
        },
        "move-window" | "movew" => {
            let (first, rest) = match args.as_slice() {
                ["-b", rest @ ..] => (true, rest),
                rest => (false, rest),
            };
            match rest {
                // As in tmux: the numbers again, without gaps.
                ["-r"] if !first => Ok(Command::RenumberWindows { session: None }),
                ["-r", "-t", s] if !first => Ok(Command::RenumberWindows { session: Some(s.trim_end_matches(':').to_string()) }),
                ["-s", s, "-t", to] => {
                    let (session, index) = window_target(s)?;
                    Ok(Command::MoveWindowTo { session, index, to: to.to_string(), first })
                }
                _ => fail!("command.usage.move_window"),
            }
        }
        "renumber-windows" | "renumber-tabs" => match args.as_slice() {
            [] => Ok(Command::RenumberWindows { session: None }),
            ["-t", s] => Ok(Command::RenumberWindows { session: Some(s.trim_end_matches(':').to_string()) }),
            _ => fail!("command.usage.renumber_windows"),
        },
        "swap-pane" | "swapp" => match args.as_slice() {
            ["-U"] => Ok(Command::SwapPane { up: true }),
            ["-D"] => Ok(Command::SwapPane { up: false }),
            _ => fail!("command.usage.swap_pane"),
        },
        "break-pane" | "breakp" => none(Command::BreakPane),
        "respawn-pane" | "respawnp" => none(Command::RespawnPane),
        "new-session" | "new" => match args.as_slice() {
            [] => Ok(Command::NewSession(None)),
            ["-s", n] => Ok(Command::NewSession(Some(n.to_string()))),
            _ => fail!("command.usage.new_session"),
        },
        "switch-client" | "switchc" => match args.as_slice() {
            ["-n"] => Ok(Command::SwitchClient(SwitchTo::Next)),
            ["-p"] => Ok(Command::SwitchClient(SwitchTo::Prev)),
            ["-t", t] => {
                let (session, window) = match t.split_once(':') {
                    Some((s, w)) => (s, Some(w.parse().map_err(|_| err!("command.bad_window", value = w))?)),
                    None => (*t, None),
                };
                Ok(Command::SwitchClient(SwitchTo::Target { session: session.to_string(), window }))
            }
            _ => fail!("command.usage.switch_client"),
        },
        "rename-session" | "rename" => match args.as_slice() {
            ["-t", s, n] => Ok(Command::RenameSessionAt { session: s.to_string(), name: n.to_string() }),
            [n] => Ok(Command::RenameSession(n.to_string())),
            _ => fail!("command.usage.rename_session"),
        },
        "kill-session" => match args.as_slice() {
            [] => Ok(Command::KillSession),
            ["-t", s] => Ok(Command::KillSessionAt(s.to_string())),
            _ => fail!("command.usage.kill_session"),
        },
        "next-layout" | "nextl" => none(Command::SelectLayout(None)),
        "select-layout" | "selectl" => match args.as_slice() {
            [n] => Ok(Command::SelectLayout(Some(n.to_string()))),
            _ => fail!("command.usage.select_layout"),
        },
        "choose-tree" => Ok(Command::ChooseTree),
        "set-option" | "set" => {
            let value = |v: &str| match v {
                "on" => Ok(Some(true)),
                "off" => Ok(Some(false)),
                _ => Err(err!("command.usage.set_option")),
            };
            // -g is tmux's "everywhere"; here an option is the client's own.
            match args.strip_prefix(&["-g"]).unwrap_or(&args) {
                ["mouse"] => Ok(Command::SetOption { name: "mouse".into(), value: None }),
                ["mouse", v] => Ok(Command::SetOption { name: "mouse".into(), value: value(v)? }),
                ["tab-wheel-reversed"] => Ok(Command::SetOption { name: "tab-wheel-reversed".into(), value: None }),
                ["tab-wheel-reversed", v] => Ok(Command::SetOption { name: "tab-wheel-reversed".into(), value: value(v)? }),
                ["prefix"] => Ok(Command::SetPrefix(None)),
                ["prefix", key] if crate::keys::key_bytes(key).is_some() => Ok(Command::SetPrefix(Some(key.to_string()))),
                ["prefix", key] => fail!("config.bad_prefix", key = key),
                _ => fail!("command.usage.set_option"),
            }
        }
        "web" => match args.as_slice() {
            [] => Ok(Command::Web(None)),
            ["start"] => Ok(Command::Web(Some(WebOp::Start))),
            ["stop"] => Ok(Command::Web(Some(WebOp::Stop))),
            ["new-passphrase"] => Ok(Command::Web(Some(WebOp::NewPassphrase))),
            _ => fail!("command.usage.web"),
        },
        "detach-client" | "detach" => none(Command::DetachClient),
        "copy-mode" => match args.as_slice() {
            [] => Ok(Command::CopyMode { page_up: false }),
            ["-u"] => Ok(Command::CopyMode { page_up: true }),
            ["-s"] => Ok(Command::CopySearch),
            _ => fail!("command.usage.copy_mode"),
        },
        "command-prompt" => {
            let (mut prompt, mut initial, mut template) = (None, None, None);
            let mut it = args.iter();
            while let Some(a) = it.next() {
                match *a {
                    "-p" => prompt = Some(it.next().ok_or_else(|| err!("command.needs_value", flag = "-p"))?.to_string()),
                    "-I" => initial = Some(it.next().ok_or_else(|| err!("command.needs_value", flag = "-I"))?.to_string()),
                    a if template.is_none() => template = Some(a.to_string()),
                    a => fail!("command.unexpected_argument", command = "command-prompt", argument = a),
                }
            }
            Ok(Command::CommandPrompt { prompt, initial, template })
        }
        "confirm-before" | "confirm" => {
            let (prompt, rest) = match args.as_slice() {
                ["-p", p, rest @ ..] => (Some(p.to_string()), rest),
                rest => (None, rest),
            };
            if rest.is_empty() {
                fail!("command.usage.confirm_before");
            }
            let command: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            parse(&command)?;
            Ok(Command::ConfirmBefore { prompt, command })
        }
        "list-keys" | "lsk" => none(Command::ListKeys),
        "send-prefix" => none(Command::SendPrefix),
        "upload" | "download" => {
            let (mut recursive, mut force, mut paths) = (false, false, Vec::new());
            for a in &args {
                match *a {
                    "-r" => recursive = true,
                    "-f" => force = true,
                    "-rf" | "-fr" => (recursive, force) = (true, true),
                    a => paths.push(a.to_string()),
                }
            }
            let up = name == "upload";
            let mut paths = paths.into_iter();
            match (paths.next().filter(|p| !p.is_empty()), paths.next(), paths.next()) {
                (Some(from), to, None) => Ok(Command::Transfer { up, recursive, force, from, to }),
                _ if up => fail!("command.usage.upload"),
                _ => fail!("command.usage.download"),
            }
        }
        "save-alias" => match args.as_slice() {
            [] => Ok(Command::SaveAlias { name: None, force: false }),
            ["-f"] => Ok(Command::SaveAlias { name: None, force: true }),
            ["-f", n] | [n, "-f"] => Ok(Command::SaveAlias { name: Some(n.to_string()), force: true }),
            [n] if !n.starts_with('-') => Ok(Command::SaveAlias { name: Some(n.to_string()), force: false }),
            _ => fail!("command.usage.save_alias"),
        },
        "delete-alias" => match args.as_slice() {
            [n] => Ok(Command::DeleteAlias(n.to_string())),
            _ => fail!("command.usage.delete_alias"),
        },
        "rename-alias" => match args.as_slice() {
            [old, new] => Ok(Command::RenameAlias(old.to_string(), new.to_string())),
            _ => fail!("command.usage.rename_alias"),
        },
        "sync-panes" | "synchronize-panes" => match args.as_slice() {
            [] => Ok(Command::SyncPanes(None)),
            ["on"] => Ok(Command::SyncPanes(Some(true))),
            ["off"] => Ok(Command::SyncPanes(Some(false))),
            _ => fail!("command.usage.sync_panes"),
        },
        "save-layout" => match args.as_slice() {
            [n] => Ok(Command::SaveLayout(n.to_string())),
            _ => fail!("command.usage.save_layout"),
        },
        "load-layout" => match args.as_slice() {
            [n] => Ok(Command::LoadLayout(n.to_string())),
            _ => fail!("command.usage.load_layout"),
        },
        "paste-buffer" | "pasteb" => match args.as_slice() {
            [] => Ok(Command::PasteBuffer(None)),
            ["-b", n] => Ok(Command::PasteBuffer(Some(n.parse().map_err(|_| err!("command.bad_index", value = *n))?))),
            _ => fail!("command.usage.paste_buffer"),
        },
        "choose-buffer" => none(Command::ChooseBuffer),
        "delete-buffer" | "deleteb" => match args.as_slice() {
            ["-b", n] => Ok(Command::DeleteBuffer(n.parse().map_err(|_| err!("command.bad_index", value = *n))?)),
            _ => fail!("command.usage.delete_buffer"),
        },
        "record" => {
            let (mut text, mut stop, mut file) = (false, false, None);
            for a in &args {
                match *a {
                    "--text" => text = true,
                    "--stop" => stop = true,
                    a if a.starts_with('-') => fail!("command.unknown_flag", command = name, flag = a),
                    a if file.is_none() && !a.is_empty() => file = Some(a.to_string()),
                    _ => fail!("command.usage.record"),
                }
            }
            if stop && (text || file.is_some()) {
                fail!("command.usage.record");
            }
            Ok(Command::Record { text, file, stop })
        }
        "display-message" | "display" => Ok(Command::DisplayMessage(args.join(" "))),
        other => fail!("command.unknown", command = other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(split_words(r#"a 'b c' "d \"e\"" f\ g ''"#).unwrap(), ["a", "b c", "d \"e\"", "f g", ""]);
        assert!(split_words("a 'b").is_err());
    }

    #[test]
    fn commands() {
        assert_eq!(parse_str("split-window -h").unwrap(), Command::SplitWindow { horizontal: true, target: None, relative: false });
        assert_eq!(parse_str("new-window -r 'a>b'").unwrap(), Command::NewWindow { target: Some("a>b".into()), relative: true });
        assert_eq!(parse_str("save-alias").unwrap(), Command::SaveAlias { name: None, force: false });
        assert_eq!(parse_str("save-alias -f '+work'").unwrap(), Command::SaveAlias { name: Some("+work".into()), force: true });
        assert_eq!(parse_str("save-alias a-b").unwrap(), Command::SaveAlias { name: Some("a-b".into()), force: false });
        assert!(parse_str("save-alias a b").is_err() && parse_str("save-alias -x").is_err());
        assert_eq!(parse_str("delete-alias work").unwrap(), Command::DeleteAlias("work".into()));
        assert_eq!(parse_str("rename-alias a b").unwrap(), Command::RenameAlias("a".into(), "b".into()));
        assert!(parse_str("delete-alias").is_err() && parse_str("rename-alias a").is_err());
        assert_eq!(parse_str("select-pane -t :.+").unwrap(), Command::SelectPane(PaneSel::Next));
        assert_eq!(parse_str("select-window -t 3").unwrap(), Command::SelectWindow(3));
        assert_eq!(parse_str("resize-pane -L 5").unwrap(), Command::ResizePane(Dir::Left, 5));
        assert_eq!(parse_str("set -g mouse off").unwrap(), Command::SetOption { name: "mouse".into(), value: Some(false) });
        assert_eq!(parse_str("set-option mouse").unwrap(), Command::SetOption { name: "mouse".into(), value: None });
        assert_eq!(parse_str("set tab-wheel-reversed on").unwrap(), Command::SetOption { name: "tab-wheel-reversed".into(), value: Some(true) });
        assert_eq!(parse_str("set-option tab-wheel-reversed").unwrap(), Command::SetOption { name: "tab-wheel-reversed".into(), value: None });
        assert!(parse_str("set mouse maybe").is_err() && parse_str("set status off").is_err());
        assert_eq!(parse_str("set -g prefix C-a").unwrap(), Command::SetPrefix(Some("C-a".into())));
        assert_eq!(parse_str("set-option prefix '`'").unwrap(), Command::SetPrefix(Some("`".into())));
        assert_eq!(parse_str("set prefix").unwrap(), Command::SetPrefix(None));
        assert_eq!(
            parse_str("upload 'my notes.txt'").unwrap(),
            Command::Transfer { up: true, recursive: false, force: false, from: "my notes.txt".into(), to: None }
        );
        assert_eq!(
            parse_str("download -r -f /var/log logs").unwrap(),
            Command::Transfer { up: false, recursive: true, force: true, from: "/var/log".into(), to: Some("logs".into()) }
        );
        assert_eq!(parse_str("upload -rf a").unwrap(), Command::Transfer { up: true, recursive: true, force: true, from: "a".into(), to: None });
        assert!(parse_str("upload").is_err() && parse_str("download ''").is_err() && parse_str("upload a b c").is_err());
        assert!(parse_str("set prefix Up").is_err() && parse_str("set prefix C-a C-b").is_err());
        assert_eq!(parse_str("kill-window").unwrap(), Command::KillWindow);
        assert_eq!(parse_str("kill-window -t 2").unwrap(), Command::KillWindowAt(2));
        // A tab or a session that is not the current one, by where it is.
        let at = |session: Option<&str>, index, name: &str| Command::RenameWindowAt { session: session.map(String::from), index, name: name.into() };
        assert_eq!(parse_str("rename-window -t 2 'my tab'").unwrap(), at(None, 2, "my tab"));
        assert_eq!(parse_str("renamew -t :0 ''").unwrap(), at(None, 0, ""));
        assert_eq!(parse_str("rename-window -t work:3 \"it's\"").unwrap(), at(Some("work"), 3, "it's"));
        assert!(parse_str("rename-window -t x name").is_err() && parse_str("rename-window -t 1").is_err());
        assert_eq!(parse_str("rename-session -t work play").unwrap(), Command::RenameSessionAt { session: "work".into(), name: "play".into() });
        assert!(parse_str("rename-session -t work").is_err());
        assert_eq!(parse_str("kill-session -t work").unwrap(), Command::KillSessionAt("work".into()));
        assert_eq!(parse_str("kill-window -t work:2").unwrap(), Command::KillWindowIn { session: "work".into(), index: 2 });
        assert!(parse_str("kill-session work").is_err() && parse_str("kill-window -t work:x").is_err());
        // Tabs change places, or go to another session.
        assert_eq!(parse_str("swap-window -L").unwrap(), Command::ShiftWindow { left: true });
        assert_eq!(parse_str("swapw -s work:1 -t 3").unwrap(), Command::SwapWindows { session: Some("work".into()), a: 1, b: 3 });
        assert_eq!(parse_str("swap-window -s 0 -t :2").unwrap(), Command::SwapWindows { session: None, a: 0, b: 2 });
        assert_eq!(
            parse_str("move-window -s 2 -t work").unwrap(),
            Command::MoveWindowTo { session: None, index: 2, to: "work".into(), first: false }
        );
        assert_eq!(
            parse_str("movew -b -s a:0 -t b").unwrap(),
            Command::MoveWindowTo { session: Some("a".into()), index: 0, to: "b".into(), first: true }
        );
        assert!(parse_str("swap-window").is_err() && parse_str("move-window -t work").is_err() && parse_str("swap-window -s x -t 1").is_err());
        // The tabs' numbers again, without gaps.
        assert_eq!(parse_str("renumber-windows").unwrap(), Command::RenumberWindows { session: None });
        assert_eq!(parse_str("renumber-tabs -t work").unwrap(), Command::RenumberWindows { session: Some("work".into()) });
        assert_eq!(parse_str("move-window -r").unwrap(), Command::RenumberWindows { session: None });
        assert_eq!(parse_str("movew -r -t work:").unwrap(), Command::RenumberWindows { session: Some("work".into()) });
        assert!(parse_str("renumber-windows 3").is_err() && parse_str("move-window -b -r").is_err());
        // The settings: changed, read again, taken from another file.
        assert_eq!(parse_str("edit-config").unwrap(), Command::EditConfig { file: false });
        assert_eq!(parse_str("edit-config -f").unwrap(), Command::EditConfig { file: true });
        assert_eq!(parse_str("reload-config").unwrap(), Command::ReloadConfig);
        assert_eq!(parse_str("load-config").unwrap(), Command::LoadConfig(None));
        assert_eq!(parse_str("load-config '~/other one.toml'").unwrap(), Command::LoadConfig(Some("~/other one.toml".into())));
        assert!(parse_str("edit-config -x").is_err() && parse_str("load-config a b").is_err() && parse_str("reload-config now").is_err());
        assert_eq!(parse_str("killw -t :0").unwrap(), Command::KillWindowAt(0));
        assert!(parse_str("kill-window -t x").is_err() && parse_str("kill-window 2").is_err());
        assert_eq!(parse_str("web").unwrap(), Command::Web(None));
        assert_eq!(parse_str("web start").unwrap(), Command::Web(Some(WebOp::Start)));
        assert_eq!(parse_str("web stop").unwrap(), Command::Web(Some(WebOp::Stop)));
        assert_eq!(parse_str("web new-passphrase").unwrap(), Command::Web(Some(WebOp::NewPassphrase)));
        assert!(parse_str("web restart").is_err() && parse_str("web start now").is_err());
        assert_eq!(parse_str("resize-pane -Z").unwrap(), Command::Zoom);
        assert_eq!(
            parse_str("confirm-before -p 'kill? (y/n)' kill-pane").unwrap(),
            Command::ConfirmBefore { prompt: Some("kill? (y/n)".into()), command: vec!["kill-pane".into()] }
        );
        assert!(parse_str("confirm-before nonsense").is_err());
        // Typing into all panes, layouts, the copies kept, recording.
        assert_eq!(parse_str("sync-panes").unwrap(), Command::SyncPanes(None));
        assert_eq!(parse_str("synchronize-panes off").unwrap(), Command::SyncPanes(Some(false)));
        assert_eq!(parse_str("save-layout work").unwrap(), Command::SaveLayout("work".into()));
        assert_eq!(parse_str("load-layout work").unwrap(), Command::LoadLayout("work".into()));
        assert_eq!(parse_str("paste-buffer").unwrap(), Command::PasteBuffer(None));
        assert_eq!(parse_str("paste-buffer -b 3").unwrap(), Command::PasteBuffer(Some(3)));
        assert_eq!(parse_str("choose-buffer").unwrap(), Command::ChooseBuffer);
        assert_eq!(parse_str("delete-buffer -b 3").unwrap(), Command::DeleteBuffer(3));
        assert_eq!(parse_str("record").unwrap(), Command::Record { text: false, file: None, stop: false });
        assert_eq!(parse_str("record --text 'my log.txt'").unwrap(), Command::Record { text: true, file: Some("my log.txt".into()), stop: false });
        assert_eq!(parse_str("record --stop").unwrap(), Command::Record { text: false, file: None, stop: true });
        assert!(parse_str("sync-panes maybe").is_err() && parse_str("save-layout").is_err() && parse_str("paste-buffer 3").is_err());
        assert!(parse_str("record --stop a").is_err() && parse_str("record a b").is_err() && parse_str("record -x").is_err());
        assert!(parse_str("frobnicate").is_err());
        assert!(parse_str("kill-pane extra").is_err());
    }
}
