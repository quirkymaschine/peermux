//! Layouts: the tabs of a session, their splits and where each pane is,
//! written down under a name and opened again as a new session. What ran
//! in the panes and what they showed is not part of one.
//!
//! A layout may name a program to run in a pane, so its file is trusted as
//! the file of the settings is: it is read only from the folder beside
//! that file, and only when the user asks for it by name.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    #[serde(default)]
    pub tab: Vec<Tab>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tab {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Which of its panes has the keyboard, counted from 0.
    #[serde(default)]
    pub focus: usize,
    pub pane: Vec<PaneSpec>,
    /// How they are split; side by side for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<Tree>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct PaneSpec {
    /// A host, or a chain of them (`bastion>host`); this machine for none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    /// Where its shell starts: a pane of this machine only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// What runs in it, if not a shell: a pane of this machine only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

/// A pane, by its place in the tab's list, or two parts: side by side
/// (`horizontal`) or one over the other, the first taking `ratio` of the
/// room.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum Tree {
    Pane { pane: usize },
    Split { horizontal: bool, ratio: f64, a: Box<Tree>, b: Box<Tree> },
}

/// The most tabs in a layout, and panes in a tab.
const MOST: usize = 64;

impl Tree {
    fn panes(&self, depth: usize, into: &mut Vec<usize>) -> Result<()> {
        match self {
            Tree::Pane { pane } => into.push(*pane),
            Tree::Split { ratio, a, b, .. } => {
                if depth > MOST || !(*ratio > 0.0 && *ratio < 1.0) {
                    fail!("layout.bad_split");
                }
                a.panes(depth + 1, into)?;
                b.panes(depth + 1, into)?;
            }
        }
        Ok(())
    }
}

impl Layout {
    /// Is it one that can be opened? Every tab has panes, and its splits
    /// name each of them once.
    pub fn check(&self) -> Result<()> {
        if self.tab.is_empty() || self.tab.len() > MOST {
            fail!("layout.no_tabs");
        }
        for tab in &self.tab {
            if tab.pane.is_empty() || tab.pane.len() > MOST || tab.focus >= tab.pane.len() {
                fail!("layout.bad_split");
            }
            if let Some(tree) = &tab.split {
                let mut named = Vec::new();
                tree.panes(0, &mut named)?;
                named.sort_unstable();
                if named != (0..tab.pane.len()).collect::<Vec<_>>() {
                    fail!("layout.bad_split");
                }
            }
            for p in &tab.pane {
                let route = crate::route::Route::parse(&p.target)?;
                if !route.is_local() && (p.command.is_some() || p.cwd.is_some()) {
                    fail!("layout.local_only", target = &p.target);
                }
                if p.command.as_ref().is_some_and(|c| c.is_empty() || c[0].is_empty()) {
                    fail!("layout.bad_split");
                }
            }
        }
        Ok(())
    }
}

/// A layout's name: letters, digits, `-` and `_`. It is part of a file's
/// name, and nothing else of a path may be.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        fail!("layout.bad_name", name = name);
    }
    Ok(())
}

/// The folder they are in: beside the usual file of the settings.
pub fn dir() -> Result<PathBuf> {
    let config = crate::config::usual_path().ok_or_else(|| err!("config.nowhere"))?;
    Ok(config.parent().map(|d| d.join("layouts")).unwrap_or_else(|| PathBuf::from("layouts")))
}

pub fn path(name: &str) -> Result<PathBuf> {
    check_name(name)?;
    Ok(dir()?.join(format!("{name}.toml")))
}

/// The names of the layouts there are, in order.
pub fn list() -> Vec<String> {
    let Ok(entries) = dir().and_then(|d| Ok(std::fs::read_dir(d)?)) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|f| f.strip_suffix(".toml").map(String::from))
        .filter(|n| check_name(n).is_ok())
        .collect();
    names.sort();
    names
}

pub fn load(name: &str) -> Result<Layout> {
    let path = path(name)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => fail!("layout.none", name = name),
        Err(e) => return Err(e).with_context(|| msg!("io.opening", path = path.display())),
    };
    if text.len() > 1 << 20 {
        fail!("layout.bad_split");
    }
    let layout: Layout = toml::from_str(&text).with_context(|| msg!("config.in_file", path = path.display()))?;
    layout.check().with_context(|| msg!("config.in_file", path = path.display()))?;
    Ok(layout)
}

/// Write one down, in place of one of that name. Where it is.
pub fn save(name: &str, layout: &Layout) -> Result<PathBuf> {
    let path = path(name)?;
    layout.check()?;
    let text = toml::to_string(layout)?;
    crate::config::replace_file(&path, &text)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_is_written_and_read_again() {
        let split = Tree::Split {
            horizontal: true,
            ratio: 0.5,
            a: Box::new(Tree::Pane { pane: 0 }),
            b: Box::new(Tree::Split { horizontal: false, ratio: 0.333, a: Box::new(Tree::Pane { pane: 2 }), b: Box::new(Tree::Pane { pane: 1 }) }),
        };
        let layout = Layout {
            tab: vec![
                Tab {
                    name: Some("work".into()),
                    focus: 1,
                    pane: vec![
                        PaneSpec { cwd: Some("/tmp".into()), ..Default::default() },
                        PaneSpec { target: "bastion>db".into(), ..Default::default() },
                        PaneSpec { command: Some(vec!["top".into(), "-d".into(), "5".into()]), ..Default::default() },
                    ],
                    split: Some(split),
                },
                Tab { name: None, focus: 0, pane: vec![PaneSpec::default()], split: None },
            ],
        };
        layout.check().unwrap();
        let text = toml::to_string(&layout).unwrap();
        assert_eq!(toml::from_str::<Layout>(&text).unwrap(), layout, "{text}");
        // As someone would write one by hand.
        let typed = r#"
            [[tab]]
            name = "logs"
            split = { horizontal = true, ratio = 0.7, a = { pane = 0 }, b = { pane = 1 } }
            [[tab.pane]]
            command = ["tail", "-f", "/var/log/system.log"]
            [[tab.pane]]
            target = "web1"
        "#;
        let read: Layout = toml::from_str(typed).unwrap();
        read.check().unwrap();
        assert_eq!(read.tab[0].pane[1].target, "web1");
        assert_eq!(
            read.tab[0].split,
            Some(Tree::Split { horizontal: true, ratio: 0.7, a: Box::new(Tree::Pane { pane: 0 }), b: Box::new(Tree::Pane { pane: 1 }) })
        );
        // Not one without tabs or panes, with a pane named twice or not
        // at all, with a program for another machine, or with a word that
        // is not known.
        for bad in [
            "",
            "[[tab]]\npane = []",
            "[[tab]]\nfocus = 1\n[[tab.pane]]",
            "[[tab]]\nsplit = { horizontal = true, ratio = 0.5, a = { pane = 0 }, b = { pane = 0 } }\n[[tab.pane]]\n[[tab.pane]]",
            "[[tab]]\nsplit = { horizontal = true, ratio = 1.5, a = { pane = 0 }, b = { pane = 1 } }\n[[tab.pane]]\n[[tab.pane]]",
            "[[tab]]\nsplit = { pane = 3 }\n[[tab.pane]]",
            "[[tab]]\n[[tab.pane]]\ntarget = \"web1\"\ncommand = [\"top\"]",
            "[[tab]]\n[[tab.pane]]\ntarget = \"-oProxyCommand=x\"",
            "[[tab]]\n[[tab.pane]]\ncommand = []",
            "[[tab]]\nrun = \"x\"\n[[tab.pane]]",
        ] {
            assert!(toml::from_str::<Layout>(bad).map(|l| l.check().is_err()).unwrap_or(true), "{bad}");
        }
    }

    #[test]
    fn a_layout_is_known_by_a_plain_name() {
        for good in ["work", "a-b_c", "2"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "..", "a/b", "../x", "a.toml", "a b", "é", &"x".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }
}
