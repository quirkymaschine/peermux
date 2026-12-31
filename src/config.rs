//! Peermux's own configuration and runtime directory. Nothing outside these
//! is ever written: ssh options go on ssh's command line.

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
    /// Additions to the default table; an empty command unbinds the key.
    pub keys: BTreeMap<String, String>,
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
            repeat: ["C-Up", "C-Down", "C-Left", "C-Right", "M-Up", "M-Down", "M-Left", "M-Right"].map(String::from).to_vec(),
            repeat_time: 500,
            copy_command: cfg!(target_os = "macos").then(|| "pbcopy".to_string()),
            hints: true,
            welcome: true,
            ssh: Ssh::default(),
            osc: Osc::default(),
            control: Control::default(),
            web: Web::default(),
            keys: BTreeMap::new(),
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

pub fn config_path() -> Option<PathBuf> {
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
        for (k, v) in &cfg.keys {
            if !v.trim().is_empty() {
                crate::command::parse_str(v).with_context(|| msg!("config.binding", key = k))?;
            }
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
    fn the_example_is_the_defaults() {
        let c = Config::parse(include_str!("../config.example.toml")).unwrap();
        let d = Config::default();
        assert_eq!(c.bindings(), d.bindings());
        assert_eq!((c.prefix, c.scrollback, c.split_inherits_route, c.mouse), (d.prefix, d.scrollback, d.split_inherits_route, d.mouse));
        assert_eq!((c.hints, c.welcome), (d.hints, d.welcome));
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
    fn rejects_bad_config() {
        assert!(Config::parse("prefix = 'Up'").is_err());
        assert!(Config::parse("[keys]\nq = 'nonsense'").is_err());
        assert!(Config::parse("unknown = 1").is_err());
    }
}
