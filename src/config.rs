//! Peermux's own configuration and runtime directory. Nothing outside these
//! is ever written: ssh options go on ssh's command line.

use crate::keys;
use anyhow::{Context, Result, bail};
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
    pub ssh: Ssh,
    pub osc: Osc,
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
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Osc {
    /// Routes (as shown in the status line, or `*`) whose panes may open tabs
    /// without confirmation.
    pub allow: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            prefix: "C-b".into(),
            scrollback: 2000,
            split_inherits_route: true,
            ssh: Ssh::default(),
            osc: Osc::default(),
            keys: BTreeMap::new(),
        }
    }
}

impl Default for Ssh {
    fn default() -> Self {
        Ssh {
            command: "ssh".into(),
            control_persist: "10m".into(),
            agent: true,
        }
    }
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
                crate::command::parse_str(v).with_context(|| format!("binding for {k:?}"))?;
            }
        }
        Ok(cfg)
    }

    pub fn load() -> Result<Self> {
        let Some(path) = config_path() else {
            return Ok(Self::default());
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn prefix_bytes(&self) -> Result<Vec<u8>> {
        keys::key_bytes(&self.prefix)
            .with_context(|| format!("unsupported prefix key {:?}", self.prefix))
    }

    pub fn bindings(&self) -> BTreeMap<String, String> {
        let mut m = keys::default_bindings();
        m.insert(self.prefix.clone(), "send-prefix".into());
        for (k, v) in &self.keys {
            if v.trim().is_empty() {
                m.remove(k);
            } else {
                m.insert(k.clone(), v.clone());
            }
        }
        m
    }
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
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        bail!(
            "{} must be a directory owned by you with mode 0700",
            dir.display()
        );
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.prefix_bytes().unwrap(), [2]);
        assert_eq!(c.bindings()["c"], "new-window");
        assert_eq!(c.bindings()["C-b"], "send-prefix");
        let c = Config::parse(
            "prefix = 'C-a'\n[keys]\nc = ''\n'|' = 'split-window -h'\n[ssh]\nagent = false\n",
        )
        .unwrap();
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
