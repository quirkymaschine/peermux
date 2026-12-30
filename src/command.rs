//! Commands, named and shaped after tmux's so bindings and the `:` prompt
//! feel the same.

use anyhow::{Result, anyhow, bail};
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
                        None => bail!("unterminated quote"),
                        Some(q) if q == c => break,
                        Some('\\') if c == '"' => cur.push(chars.next().ok_or_else(|| anyhow!("trailing backslash"))?),
                        Some(x) => cur.push(x),
                    }
                }
            }
            '\\' => {
                have = true;
                cur.push(chars.next().ok_or_else(|| anyhow!("trailing backslash"))?);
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
    let (name, args) = words.split_first().ok_or_else(|| anyhow!("empty command"))?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let none = |c: Command| {
        if args.is_empty() { Ok(c) } else { Err(anyhow!("{name}: unexpected argument {:?}", args[0])) }
    };
    match name.as_str() {
        "new-window" | "neww" | "open" => {
            let mut relative = false;
            let mut target = None;
            for a in &args {
                match *a {
                    "-r" => relative = true,
                    a if a.starts_with('-') => bail!("{name}: unknown flag {a}"),
                    a if target.is_none() => target = Some(a.to_string()),
                    a => bail!("{name}: unexpected argument {a:?}"),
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
                    a if a.starts_with('-') => bail!("{name}: unknown flag {a}"),
                    a if target.is_none() => target = Some(a.to_string()),
                    a => bail!("{name}: unexpected argument {a:?}"),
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
            _ => bail!("select-pane: expected -U, -D, -L, -R, -l, or -t :.+ / :.-"),
        },
        "last-pane" | "lastp" => none(Command::SelectPane(PaneSel::Last)),
        "next-window" | "next" => none(Command::NextWindow),
        "previous-window" | "prev" => none(Command::PreviousWindow),
        "last-window" | "last" => none(Command::LastWindow),
        "select-window" | "selectw" => match args.as_slice() {
            ["-t", n] | [n] => Ok(Command::SelectWindow(n.trim_start_matches(':').parse().map_err(|_| anyhow!("select-window: bad index {n:?}"))?)),
            _ => bail!("select-window: expected -t <index>"),
        },
        "kill-pane" | "killp" => none(Command::KillPane),
        "kill-window" | "killw" => none(Command::KillWindow),
        "kill-server" => none(Command::KillServer),
        "resize-pane" | "resizep" => match args.as_slice() {
            ["-Z"] => Ok(Command::Zoom),
            [f] if dir_flag(f).is_some() => Ok(Command::ResizePane(dir_flag(f).unwrap(), 1)),
            [f, n] if dir_flag(f).is_some() => {
                Ok(Command::ResizePane(dir_flag(f).unwrap(), n.parse().map_err(|_| anyhow!("resize-pane: bad amount {n:?}"))?))
            }
            _ => bail!("resize-pane: expected -Z, or -U/-D/-L/-R [n]"),
        },
        "rename-window" | "renamew" => match args.as_slice() {
            [n] => Ok(Command::RenameWindow(n.to_string())),
            _ => bail!("rename-window: expected a name"),
        },
        "swap-pane" | "swapp" => match args.as_slice() {
            ["-U"] => Ok(Command::SwapPane { up: true }),
            ["-D"] => Ok(Command::SwapPane { up: false }),
            _ => bail!("swap-pane: expected -U or -D"),
        },
        "break-pane" | "breakp" => none(Command::BreakPane),
        "respawn-pane" | "respawnp" => none(Command::RespawnPane),
        "new-session" | "new" => match args.as_slice() {
            [] => Ok(Command::NewSession(None)),
            ["-s", n] => Ok(Command::NewSession(Some(n.to_string()))),
            _ => bail!("new-session: expected nothing or -s <name>"),
        },
        "switch-client" | "switchc" => match args.as_slice() {
            ["-n"] => Ok(Command::SwitchClient(SwitchTo::Next)),
            ["-p"] => Ok(Command::SwitchClient(SwitchTo::Prev)),
            ["-t", t] => {
                let (session, window) = match t.split_once(':') {
                    Some((s, w)) => (s, Some(w.parse().map_err(|_| anyhow!("switch-client: bad window {w:?}"))?)),
                    None => (*t, None),
                };
                Ok(Command::SwitchClient(SwitchTo::Target { session: session.to_string(), window }))
            }
            _ => bail!("switch-client: expected -n, -p or -t <session>[:<window>]"),
        },
        "rename-session" | "rename" => match args.as_slice() {
            [n] => Ok(Command::RenameSession(n.to_string())),
            _ => bail!("rename-session: expected a name"),
        },
        "kill-session" => none(Command::KillSession),
        "next-layout" | "nextl" => none(Command::SelectLayout(None)),
        "select-layout" | "selectl" => match args.as_slice() {
            [n] => Ok(Command::SelectLayout(Some(n.to_string()))),
            _ => bail!("select-layout: expected a layout name"),
        },
        "choose-tree" => Ok(Command::ChooseTree),
        "detach-client" | "detach" => none(Command::DetachClient),
        "copy-mode" => match args.as_slice() {
            [] => Ok(Command::CopyMode { page_up: false }),
            ["-u"] => Ok(Command::CopyMode { page_up: true }),
            _ => bail!("copy-mode: expected nothing or -u"),
        },
        "command-prompt" => {
            let (mut prompt, mut initial, mut template) = (None, None, None);
            let mut it = args.iter();
            while let Some(a) = it.next() {
                match *a {
                    "-p" => prompt = Some(it.next().ok_or_else(|| anyhow!("command-prompt: -p needs a value"))?.to_string()),
                    "-I" => initial = Some(it.next().ok_or_else(|| anyhow!("command-prompt: -I needs a value"))?.to_string()),
                    a if template.is_none() => template = Some(a.to_string()),
                    a => bail!("command-prompt: unexpected argument {a:?}"),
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
                bail!("confirm-before: expected a command");
            }
            let command: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            parse(&command)?;
            Ok(Command::ConfirmBefore { prompt, command })
        }
        "list-keys" | "lsk" => none(Command::ListKeys),
        "send-prefix" => none(Command::SendPrefix),
        "display-message" | "display" => Ok(Command::DisplayMessage(args.join(" "))),
        other => bail!("unknown command: {other}"),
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
        assert_eq!(parse_str("select-pane -t :.+").unwrap(), Command::SelectPane(PaneSel::Next));
        assert_eq!(parse_str("select-window -t 3").unwrap(), Command::SelectWindow(3));
        assert_eq!(parse_str("resize-pane -L 5").unwrap(), Command::ResizePane(Dir::Left, 5));
        assert_eq!(parse_str("resize-pane -Z").unwrap(), Command::Zoom);
        assert_eq!(
            parse_str("confirm-before -p 'kill? (y/n)' kill-pane").unwrap(),
            Command::ConfirmBefore { prompt: Some("kill? (y/n)".into()), command: vec!["kill-pane".into()] }
        );
        assert!(parse_str("confirm-before nonsense").is_err());
        assert!(parse_str("frobnicate").is_err());
        assert!(parse_str("kill-pane extra").is_err());
    }
}
