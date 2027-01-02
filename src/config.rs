//! Peermux's own configuration and runtime directory. Nothing outside these
//! is ever written: ssh options go on ssh's command line. The configuration
//! file is the user's, and is written only when they choose, in the list of
//! keys, what the hints bar shows (`set_hint_keys`).

use crate::keys;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Prefix key, tmux notation.
    pub prefix: String,
    /// Lines of history kept per pane.
    pub scrollback: usize,
    /// A split with no target opens on the focused pane's host.
    pub split_inherits_route: bool,
    /// Clicks select panes and windows, the wheel scrolls history. Off by
    /// default, as in tmux: the terminal's own selection keeps working.
    pub mouse: bool,
    /// The wheel over the tab bar the other way round: up is the next tab
    /// and down the one before.
    pub tab_wheel_reversed: bool,
    /// Say on a tab that something was printed in it, or the bell rung,
    /// while it was not shown.
    pub activity: bool,
    /// Ring this terminal's bell when one is rung in a tab not shown.
    pub bell: bool,
    /// Where the tabs are: "bottom", on the status line; "top", on a line
    /// of their own there; "left" or "right", one to a line in a column
    /// of `tabs_width` at that side.
    pub tabs: String,
    pub tabs_width: u16,
    /// Keys that can be pressed again without the prefix, and for how long
    /// (milliseconds) after the last one.
    pub repeat: Vec<String>,
    pub repeat_time: u64,
    /// Shell command that receives copied text on its standard input. The
    /// text is also sent to the terminal's clipboard (OSC 52).
    pub copy_command: Option<String>,
    /// A second bar, under the first, saying what the keys do right now.
    pub hints: bool,
    /// Start on a screen that lists sessions and hosts to open.
    pub welcome: bool,
    pub ssh: Ssh,
    pub osc: Osc,
    pub control: Control,
    pub web: Web,
    pub theme: Theme,
    /// Additions to the default table; an empty command unbinds the key.
    pub keys: BTreeMap<String, String>,
    /// The keys the hints bar shows, for each level (`ui::Level`) where
    /// that is not what it shows by itself. Written from the list of keys.
    pub hint_keys: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Ssh {
    pub command: String,
    pub control_persist: String,
    /// Use the remote agent when a host has one.
    pub agent: bool,
    /// A plain ssh pane whose connection is lost tries again by itself.
    pub reconnect: bool,
    /// Seconds before the first retry and the most between two; the wait
    /// doubles from one to the other.
    pub retry_first: u64,
    pub retry_max: u64,
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Osc {
    /// Routes (as shown in the status line, or `*`) whose panes may open tabs
    /// without confirmation.
    pub allow: Vec<String>,
}

/// A colour of the terminal's 256, or one of its own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Colour {
    Index(u8),
    Rgb(u8, u8, u8),
}

/// A colour as the settings name it: a number from 0 to 255, `#rrggbb`, or
/// one of the terminal's sixteen by name (`red`, `bright-blue`…).
pub fn colour(text: &str) -> Option<Colour> {
    const NAMES: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
    let text = text.trim().to_ascii_lowercase();
    if let Some(hex) = text.strip_prefix('#') {
        let part = |at: usize| hex.get(at..at + 2).and_then(|h| u8::from_str_radix(h, 16).ok());
        return (hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| Some(Colour::Rgb(part(0)?, part(2)?, part(4)?))).flatten();
    }
    if text.chars().all(|c| c.is_ascii_digit()) {
        return text.parse::<u8>().ok().map(Colour::Index);
    }
    let (name, bright) = match text.strip_prefix("bright-") {
        Some(name) => (name, 8),
        None => (text.as_str(), 0),
    };
    NAMES.iter().position(|n| *n == name).map(|at| Colour::Index(at as u8 + bright))
}

/// A colour in the file: its name in quotes, or a bare number.
fn colour_text<'de, D: serde::Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Written {
        Number(i64),
        Text(String),
    }
    Ok(match Written::deserialize(from)? {
        Written::Number(n) => n.to_string(),
        Written::Text(t) => t,
    })
}

/// The colours of peermux's own bars, lines and lists. What a program in a
/// pane draws has its own.
#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Theme {
    /// The session's name, the current tab, what is chosen in a list, the
    /// lines around the focused pane.
    #[serde(deserialize_with = "colour_text")]
    pub accent: String,
    /// The bars, and the text on them.
    #[serde(deserialize_with = "colour_text")]
    pub bar: String,
    #[serde(deserialize_with = "colour_text")]
    pub bar_text: String,
    /// Behind the current tab.
    #[serde(deserialize_with = "colour_text")]
    pub tab: String,
    /// Messages, marks on tabs, what was found.
    #[serde(deserialize_with = "colour_text")]
    pub warn: String,
    /// What matters less: a default, a note.
    #[serde(deserialize_with = "colour_text")]
    pub dim: String,
    /// The lines between panes.
    #[serde(deserialize_with = "colour_text")]
    pub line: String,
}

impl Default for Theme {
    fn default() -> Self {
        let s = String::from;
        Theme { accent: s("75"), bar: s("236"), bar_text: s("250"), tab: s("239"), warn: s("221"), dim: s("245"), line: s("240") }
    }
}

/// Those colours, read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    pub accent: Colour,
    pub bar: Colour,
    pub bar_text: Colour,
    pub tab: Colour,
    pub warn: Colour,
    pub dim: Colour,
    pub line: Colour,
}

impl Theme {
    fn each(&self) -> [(&'static str, &str); 7] {
        [
            ("accent", &self.accent),
            ("bar", &self.bar),
            ("bar_text", &self.bar_text),
            ("tab", &self.tab),
            ("warn", &self.warn),
            ("dim", &self.dim),
            ("line", &self.line),
        ]
    }

    /// One that cannot be read is the one peermux has by itself: `parse`
    /// has refused such a file before this is asked.
    pub fn palette(&self) -> Palette {
        let default = Theme::default();
        let read = |mine: &str, usual: &str| colour(mine).or_else(|| colour(usual)).unwrap_or(Colour::Index(7));
        Palette {
            accent: read(&self.accent, &default.accent),
            bar: read(&self.bar, &default.bar),
            bar_text: read(&self.bar_text, &default.bar_text),
            tab: read(&self.tab, &default.tab),
            warn: read(&self.warn, &default.warn),
            dim: read(&self.dim, &default.dim),
            line: read(&self.line, &default.line),
        }
    }
}

/// What programs other than the attached terminal may do.
#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Control {
    /// Typing into, reading and closing panes from outside is for the panes
    /// that were opened from outside; this allows it for every pane.
    pub all_panes: bool,
    /// The session that tabs opened from outside go into.
    pub session: String,
}

/// `peermux web`.
#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Web {
    /// The address and port it listens on.
    pub listen: String,
    /// Names it is reached under besides that address, such as a name a
    /// proxy in front of it has.
    pub hosts: Vec<String>,
    /// A font for the terminal in the page, before the browser's own
    /// monospace fonts: one installed where the browser runs.
    pub font: String,
    /// How many words a passphrase has.
    pub passphrase_words: usize,
    /// After this many hours a passphrase is replaced and a browser's
    /// sign-in runs out; 0 for never.
    pub passphrase_hours: u64,
}

impl Default for Web {
    fn default() -> Self {
        Web { listen: "127.0.0.1:7717".into(), hosts: Vec::new(), font: String::new(), passphrase_words: 8, passphrase_hours: 24 }
    }
}

impl Default for Control {
    fn default() -> Self {
        Control { all_panes: false, session: "programs".into() }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            prefix: "C-b".into(),
            scrollback: 2000,
            split_inherits_route: true,
            mouse: true,
            tab_wheel_reversed: false,
            activity: true,
            bell: false,
            tabs: "bottom".into(),
            tabs_width: 24,
            repeat: ["C-Up", "C-Down", "C-Left", "C-Right", "M-Up", "M-Down", "M-Left", "M-Right"].map(String::from).to_vec(),
            repeat_time: 500,
            copy_command: cfg!(target_os = "macos").then(|| "pbcopy".to_string()),
            hints: true,
            welcome: true,
            ssh: Ssh::default(),
            osc: Osc::default(),
            control: Control::default(),
            web: Web::default(),
            theme: Theme::default(),
            keys: BTreeMap::new(),
            hint_keys: BTreeMap::new(),
        }
    }
}

impl Default for Ssh {
    fn default() -> Self {
        Ssh { command: "ssh".into(), control_persist: "10m".into(), agent: true, reconnect: true, retry_first: 1, retry_max: 30 }
    }
}

/// The hosts an ssh configuration names (no patterns), and the files it
/// includes.
fn hosts_in(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut hosts, mut includes) = (Vec::new(), Vec::new());
    for line in text.lines() {
        let line = line.trim().replacen('=', " ", 1);
        let mut words = line.split_whitespace();
        match words.next().map(str::to_lowercase).as_deref() {
            Some("host") => hosts.extend(words.map(|w| w.trim_matches('"')).filter(|w| !w.contains(['*', '?', '!'])).map(String::from)),
            Some("include") => includes.extend(words.map(|w| w.trim_matches('"').to_string())),
            _ => {}
        }
    }
    (hosts, includes)
}

/// Hosts to offer on the welcome screen, from the user's ssh configuration.
/// It is only read.
pub fn ssh_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return vec![] };
    let dir = home.join(".ssh");
    let read = |p: &std::path::Path| std::fs::read_to_string(p).map(|t| hosts_in(&t)).unwrap_or_default();
    let (mut hosts, includes) = read(&dir.join("config"));
    for inc in includes {
        let path = match inc.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => dir.join(&inc),
        };
        // One `*` in the file name is the only pattern followed.
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match name.split_once('*') {
            Some((pre, post)) => {
                let mut files: Vec<PathBuf> = std::fs::read_dir(path.parent().unwrap_or(&dir))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(pre) && n.to_string_lossy().ends_with(post)))
                    .collect();
                files.sort();
                files.iter().for_each(|p| hosts.extend(read(p).0));
            }
            None => hosts.extend(read(&path).0),
        }
    }
    let mut seen = std::collections::HashSet::new();
    hosts.retain(|h| seen.insert(h.clone()));
    hosts.truncate(200);
    hosts
}

/// The most lines of what scrolls off a pane that a holder keeps,
/// whatever it is told.
pub const MAX_SCROLLBACK: usize = 1_000_000;

/// Another file than the usual one, that the server was told to take the
/// settings from (`load-config`): for as long as this process runs.
static OTHER: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub fn use_path(path: Option<PathBuf>) {
    *OTHER.lock().unwrap_or_else(|e| e.into_inner()) = path;
}

pub fn other_path() -> Option<PathBuf> {
    OTHER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn config_path() -> Option<PathBuf> {
    other_path().or_else(usual_path)
}

/// Where the settings are unless the server was told otherwise, and where
/// what is kept beside them (aliases, languages) always is.
pub fn usual_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PEERMUX_CONFIG") {
        return Some(p.into());
    }
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(x) if !x.is_empty() => PathBuf::from(x),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("peermux/config.toml"))
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        cfg.prefix_bytes()?;
        if !["bottom", "top", "left", "right"].contains(&cfg.tabs.as_str()) {
            fail!("config.bad_tabs", value = &cfg.tabs);
        }
        if !(8..=60).contains(&cfg.tabs_width) {
            fail!("config.bad_tabs_width", value = cfg.tabs_width);
        }
        for (name, value) in cfg.theme.each() {
            if colour(value).is_none() {
                fail!("config.bad_colour", name = name, value = value);
            }
        }
        for (k, v) in &cfg.keys {
            if !v.trim().is_empty() {
                crate::command::parse_str(v).with_context(|| msg!("config.binding", key = k))?;
            }
        }
        // A key named there that is no longer one is let be: the list of
        // keys leaves it out when it next writes.
        if let Some(name) = cfg.hint_keys.keys().find(|name| crate::ui::Level::named(name).is_none()) {
            let levels = crate::ui::Level::ALL.map(|l| l.name()).join(", ");
            fail!("config.hint_level", name = name, levels = levels);
        }
        Ok(cfg)
    }

    pub fn load() -> Result<Self> {
        let Some(path) = config_path() else {
            return Ok(Self::default());
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| msg!("config.in_file", path = path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| msg!("config.reading", path = path.display())),
        }
    }

    pub fn prefix_bytes(&self) -> Result<Vec<u8>> {
        keys::key_bytes(&self.prefix).with_context(|| msg!("config.bad_prefix", key = &self.prefix))
    }

    pub fn bindings(&self) -> BTreeMap<String, String> {
        bindings_for(&self.prefix, &self.keys)
    }
}

/// Write to the configuration file which keys the hints bar shows on a
/// level; None for what it shows by itself, which takes the entry out.
pub fn set_hint_keys(level: &str, ids: Option<&[String]>) -> Result<()> {
    let path = config_path().with_context(|| msg!("config.nowhere"))?;
    set_hint_keys_in(&path, level, ids)
}

/// Only that entry of `[hint_keys]` changes: the comments, the order and
/// everything else in the file stay as they are.
fn set_hint_keys_in(path: &std::path::Path, level: &str, ids: Option<&[String]>) -> Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| msg!("config.reading", path = path.display())),
    };
    // A file Peermux cannot read is not one for it to write.
    Config::parse(&text).with_context(|| msg!("config.in_file", path = path.display()))?;
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| msg!("config.in_file", path = path.display()))?;
    match ids {
        Some(ids) => {
            let table = doc.entry("hint_keys").or_insert_with(toml_edit::table);
            let table = table.as_table_like_mut().with_context(|| msg!("config.in_file", path = path.display()))?;
            table.insert(level, toml_edit::value(ids.iter().map(String::as_str).collect::<toml_edit::Array>()));
        }
        None => {
            if let Some(table) = doc.get_mut("hint_keys").and_then(|t| t.as_table_like_mut()) {
                table.remove(level);
                if table.is_empty() {
                    doc.remove("hint_keys");
                }
            }
        }
    }
    let new = doc.to_string();
    if new == text {
        return Ok(());
    }
    Config::parse(&new).with_context(|| msg!("config.in_file", path = path.display()))?;
    replace_file(path, &new)
}

/// The file with this in it, and never by half.
pub fn replace_file(path: &std::path::Path, new: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // Through a link to where the file is, so that the link stays; beside
    // it under another name first, so that it is never there by half.
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = real.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| msg!("io.creating", path = dir.display()))?;
    let mode = std::fs::metadata(&real).map(|m| m.mode() & 0o7777).unwrap_or(0o600);
    let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // One process may write for several screens at once (the web's).
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = dir.join(format!(".{name}.{}-{n}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let written = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&temp)?;
        // As the file was, whatever the umask is.
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))?;
        file.write_all(new.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, &real)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.with_context(|| msg!("config.writing", path = real.display()))
}

/// The keys after the prefix: the defaults, the prefix itself for sending
/// it to the pane, and over those what `[keys]` says.
pub fn bindings_for(prefix: &str, keys: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut m = keys::default_bindings();
    m.insert(prefix.to_string(), "send-prefix".into());
    for (k, v) in keys {
        if v.trim().is_empty() {
            m.remove(k);
        } else {
            m.insert(k.clone(), v.clone());
        }
    }
    m
}

/// Private per-user directory for sockets (ours and ssh's control sockets).
/// Short on purpose: unix socket paths are limited to about 100 bytes.
pub fn runtime_dir() -> Result<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let dir = match std::env::var_os("PEERMUX_RUNTIME_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => PathBuf::from(format!("/tmp/peermux-{uid}")),
    };
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| msg!("io.creating", path = dir.display())),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        fail!("config.runtime_dir", path = dir.display());
    }
    Ok(dir)
}

/// Where the server notes which panes remote agents hold for it.
pub fn state_dir() -> Result<PathBuf> {
    let dir = match (std::env::var_os("PEERMUX_STATE_DIR"), std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME")) {
        (Some(d), _, _) if !d.is_empty() => PathBuf::from(d),
        (_, Some(x), _) if !x.is_empty() => PathBuf::from(x).join("peermux"),
        (_, _, Some(h)) => PathBuf::from(h).join(".local/state/peermux"),
        _ => fail!("config.no_home"),
    };
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).with_context(|| msg!("io.creating", path = dir.display()))?;
    Ok(dir)
}

/// A random name for this installation, made once. Remote agents file a
/// server's panes under it, so it has to survive restarts.
pub fn machine_id(state: &std::path::Path) -> Option<String> {
    let path = state.join("id");
    if let Ok(id) = std::fs::read_to_string(&path) {
        let id = id.trim().to_string();
        if id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(id);
        }
    }
    let mut bytes = [0u8; 16];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").ok()?, &mut bytes).ok()?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(&path, &id).ok()?;
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_by_number_hex_and_name() {
        assert_eq!(colour("75"), Some(Colour::Index(75)));
        assert_eq!(colour(" #1020Ff "), Some(Colour::Rgb(16, 32, 255)));
        assert_eq!(
            (colour("Red"), colour("bright-blue"), colour("white")),
            (Some(Colour::Index(1)), Some(Colour::Index(12)), Some(Colour::Index(7)))
        );
        for bad in ["", "256", "-1", "#12345", "#1234567", "#12345g", "#é2345", "#+1+2+3", "+5", "bright-", "bright-bright-red", "mauve"] {
            assert_eq!(colour(bad), None, "{bad}");
        }
        // Said when the file is read, with its name; what is not named is as it is by itself.
        let e = Config::parse("[theme]\nwarn = \"mauve\"\n").unwrap_err().to_string();
        assert!(e.contains("theme.warn") && e.contains("mauve"), "{e}");
        let p = Config::parse("[theme]\nwarn = \"9\"\nline = 3\n").unwrap().theme.palette();
        assert_eq!((p.warn, p.accent, p.line), (Colour::Index(9), Colour::Index(75), Colour::Index(3)));
        assert!(Config::parse("[theme]\nline = 300\n").is_err() && Config::parse("[theme]\nline = -3\n").is_err());
        assert!(Config::parse("[theme]\nglow = \"9\"\n").is_err());
    }

    #[test]
    fn the_example_is_the_defaults() {
        let c = Config::parse(include_str!("../config.example.toml")).unwrap();
        let d = Config::default();
        assert_eq!(c.bindings(), d.bindings());
        assert_eq!((c.prefix, c.scrollback, c.split_inherits_route, c.mouse), (d.prefix, d.scrollback, d.split_inherits_route, d.mouse));
        assert_eq!((c.hints, c.welcome), (d.hints, d.welcome));
        assert_eq!(c.theme.palette(), d.theme.palette());
        assert_eq!((c.repeat, c.repeat_time), (d.repeat, d.repeat_time));
        assert_eq!((c.ssh.command, c.ssh.control_persist, c.ssh.agent), (d.ssh.command, d.ssh.control_persist, d.ssh.agent));
        assert_eq!((c.ssh.reconnect, c.ssh.retry_first, c.ssh.retry_max), (d.ssh.reconnect, d.ssh.retry_first, d.ssh.retry_max));
        // Every default binding is a command that parses.
        for (key, cmd) in Config::default().bindings() {
            assert!(crate::command::parse_str(&cmd).is_ok(), "{key}: {cmd}");
        }
    }

    #[test]
    fn hosts_from_an_ssh_configuration() {
        let text = "Host alpha beta *.corp !gamma\n  HostName 10.0.0.1\nhost=delta\nInclude config.d/* \"~/more\"\nMatch host x\n# Host no\n";
        assert_eq!(hosts_in(text), (vec!["alpha".to_string(), "beta".into(), "delta".into()], vec!["config.d/*".to_string(), "~/more".into()]));
    }

    #[test]
    fn defaults_and_overrides() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.prefix_bytes().unwrap(), [2]);
        assert_eq!(c.bindings()["c"], "new-window");
        assert_eq!(c.bindings()["C-b"], "send-prefix");
        let c = Config::parse("prefix = 'C-a'\n[keys]\nc = ''\n'|' = 'split-window -h'\n[ssh]\nagent = false\n").unwrap();
        assert_eq!(c.prefix_bytes().unwrap(), [1]);
        let b = c.bindings();
        assert!(!b.contains_key("c"));
        assert_eq!(b["|"], "split-window -h");
        assert_eq!(b["C-a"], "send-prefix");
        assert!(!c.ssh.agent);
    }

    #[test]
    fn the_hint_keys_are_written_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("peermux-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        let ids = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // A file with comments, in an order of its own, behind a link.
        let before = "# mine\nprefix = \"C-a\"   # not C-b\n\n[keys]\n\"|\" = \"split-window -h\" # a bar\n\n[ssh]\nagent = false\n";
        let real = dir.join("real/config.toml");
        std::fs::write(&real, before).unwrap();
        std::fs::set_permissions(&real, std::os::unix::fs::PermissionsExt::from_mode(0o640)).unwrap();
        let path = dir.join("config.toml");
        std::os::unix::fs::symlink(&real, &path).unwrap();
        set_hint_keys_in(&path, "prefix", Some(&ids(&["c", "\"", "?"]))).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, format!("{before}\n[hint_keys]\nprefix = [\"c\", '\"', \"?\"]\n"));
        assert_eq!(Config::parse(&after).unwrap().hint_keys["prefix"], ids(&["c", "\"", "?"]));
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::metadata(&real).unwrap().mode() & 0o777, 0o640);
        // Another level beside it, and none ticked is a list with nothing.
        set_hint_keys_in(&path, "copy", Some(&[])).unwrap();
        set_hint_keys_in(&path, "prefix", Some(&ids(&["d"]))).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, format!("{before}\n[hint_keys]\nprefix = [\"d\"]\ncopy = []\n"));
        // Back to what the bar shows by itself: the entry goes, and with
        // the last one the table.
        set_hint_keys_in(&path, "prefix", None).unwrap();
        set_hint_keys_in(&path, "copy", None).unwrap();
        set_hint_keys_in(&path, "web", None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // Nothing is left beside it.
        let names =
            |d: &std::path::Path| std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!((names(&dir.join("real")), names(&dir).len()), (vec!["config.toml".to_string()], 2));
        // No file yet: one is made, and its directory.
        let new = dir.join("new/peermux/config.toml");
        set_hint_keys_in(&new, "copy", Some(&ids(&["quit"]))).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "[hint_keys]\ncopy = [\"quit\"]\n");
        set_hint_keys_in(&new, "copy", None).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "");
        // A file that cannot be read as settings is left as it is.
        for broken in ["prefix = [", "unknown = 1\n", "[hint_keys]\nnowhere = []\n"] {
            std::fs::write(&real, broken).unwrap();
            assert!(set_hint_keys_in(&path, "prefix", Some(&ids(&["c"]))).is_err(), "{broken}");
            assert_eq!(std::fs::read_to_string(&real).unwrap(), broken);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_bad_config() {
        let no = Config::parse("[hint_keys]\nprefix = []\nnowhere = []").unwrap_err().to_string();
        assert!(no.contains("nowhere") && no.contains("prefix, copy, sessions"), "{no}");
        // A key that is not one any more is not an error.
        assert_eq!(Config::parse("[hint_keys]\nprefix = ['c', 'F12']").unwrap().hint_keys["prefix"], ["c", "F12"]);
        assert!(Config::parse("prefix = 'Up'").is_err());
        assert!(Config::parse("[keys]\nq = 'nonsense'").is_err());
        assert!(Config::parse("unknown = 1").is_err());
    }
}
