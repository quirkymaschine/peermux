//! The settings, changed inside peermux: every one of the configuration
//! file on a line of a list. What is changed there is in this list only,
//! until it is saved: then the file is written, those entries and nothing
//! else of it, and read again by the server and its clients.

use crate::config::Config;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Clone)]
pub enum Value {
    Bool(bool),
    Number(u64),
    Text(String),
    /// Words: keys, hosts, routes. None of them has a space in it.
    List(Vec<String>),
}

impl Value {
    /// As the list shows it, and as it is typed.
    pub fn shown(&self) -> String {
        match self {
            Value::Bool(true) => msg!("settings.on"),
            Value::Bool(false) => msg!("settings.off"),
            Value::Number(n) => n.to_string(),
            Value::Text(s) => s.clone(),
            Value::List(l) => l.join(" "),
        }
    }

    /// What was typed, as a value of this one's kind.
    fn typed(&self, text: &str) -> Result<Value> {
        Ok(match self {
            Value::Bool(on) => Value::Bool(!on),
            Value::Number(_) => Value::Number(text.trim().parse().map_err(|_| err!("settings.not_a_number", value = text.trim()))?),
            Value::Text(_) => Value::Text(text.trim().to_string()),
            Value::List(_) => Value::List(text.split([' ', ',']).filter(|w| !w.is_empty()).map(String::from).collect()),
        })
    }

    fn toml(&self) -> Result<toml_edit::Value> {
        Ok(match self {
            Value::Bool(b) => (*b).into(),
            Value::Number(n) => i64::try_from(*n).map_err(|_| err!("settings.not_a_number", value = *n))?.into(),
            Value::Text(s) => s.as_str().into(),
            Value::List(l) => toml_edit::Value::Array(l.iter().map(String::as_str).collect()),
        })
    }
}

/// A setting: the table of the file it is in (none for the first ones),
/// its name there, and how it is read from a configuration.
struct Item {
    table: &'static str,
    name: &'static str,
    get: fn(&Config) -> Value,
}

const ITEMS: &[Item] = &[
    Item { table: "", name: "prefix", get: |c| Value::Text(c.prefix.clone()) },
    Item { table: "", name: "scrollback", get: |c| Value::Number(c.scrollback as u64) },
    Item { table: "", name: "split_inherits_route", get: |c| Value::Bool(c.split_inherits_route) },
    Item { table: "", name: "mouse", get: |c| Value::Bool(c.mouse) },
    Item { table: "", name: "tab_wheel_reversed", get: |c| Value::Bool(c.tab_wheel_reversed) },
    Item { table: "", name: "activity", get: |c| Value::Bool(c.activity) },
    Item { table: "", name: "bell", get: |c| Value::Bool(c.bell) },
    Item { table: "", name: "tabs", get: |c| Value::Text(c.tabs.clone()) },
    Item { table: "", name: "tabs_width", get: |c| Value::Number(c.tabs_width as u64) },
    Item { table: "", name: "hints", get: |c| Value::Bool(c.hints) },
    Item { table: "", name: "welcome", get: |c| Value::Bool(c.welcome) },
    Item { table: "", name: "repeat", get: |c| Value::List(c.repeat.clone()) },
    Item { table: "", name: "repeat_time", get: |c| Value::Number(c.repeat_time) },
    Item { table: "", name: "copy_command", get: |c| Value::Text(c.copy_command.clone().unwrap_or_default()) },
    Item { table: "ssh", name: "command", get: |c| Value::Text(c.ssh.command.clone()) },
    Item { table: "ssh", name: "control_persist", get: |c| Value::Text(c.ssh.control_persist.clone()) },
    Item { table: "ssh", name: "agent", get: |c| Value::Bool(c.ssh.agent) },
    Item { table: "ssh", name: "reconnect", get: |c| Value::Bool(c.ssh.reconnect) },
    Item { table: "ssh", name: "retry_first", get: |c| Value::Number(c.ssh.retry_first) },
    Item { table: "ssh", name: "retry_max", get: |c| Value::Number(c.ssh.retry_max) },
    Item { table: "osc", name: "allow", get: |c| Value::List(c.osc.allow.clone()) },
    Item { table: "web", name: "listen", get: |c| Value::Text(c.web.listen.clone()) },
    Item { table: "web", name: "hosts", get: |c| Value::List(c.web.hosts.clone()) },
    Item { table: "web", name: "font", get: |c| Value::Text(c.web.font.clone()) },
    Item { table: "web", name: "passphrase_words", get: |c| Value::Number(c.web.passphrase_words as u64) },
    Item { table: "web", name: "passphrase_hours", get: |c| Value::Number(c.web.passphrase_hours) },
    Item { table: "control", name: "session", get: |c| Value::Text(c.control.session.clone()) },
    Item { table: "control", name: "all_panes", get: |c| Value::Bool(c.control.all_panes) },
    Item { table: "theme", name: "accent", get: |c| Value::Text(c.theme.accent.clone()) },
    Item { table: "theme", name: "bar", get: |c| Value::Text(c.theme.bar.clone()) },
    Item { table: "theme", name: "bar_text", get: |c| Value::Text(c.theme.bar_text.clone()) },
    Item { table: "theme", name: "tab", get: |c| Value::Text(c.theme.tab.clone()) },
    Item { table: "theme", name: "warn", get: |c| Value::Text(c.theme.warn.clone()) },
    Item { table: "theme", name: "dim", get: |c| Value::Text(c.theme.dim.clone()) },
    Item { table: "theme", name: "line", get: |c| Value::Text(c.theme.line.clone()) },
];

/// What a setting is for, in a line.
fn about(table: &str, name: &str) -> String {
    match (table, name) {
        ("", "prefix") => msg!("settings.about.prefix"),
        ("", "scrollback") => msg!("settings.about.scrollback"),
        ("", "split_inherits_route") => msg!("settings.about.split_inherits_route"),
        ("", "mouse") => msg!("settings.about.mouse"),
        ("", "tab_wheel_reversed") => msg!("settings.about.tab_wheel_reversed"),
        ("", "activity") => msg!("settings.about.activity"),
        ("", "bell") => msg!("settings.about.bell"),
        ("", "tabs") => msg!("settings.about.tabs"),
        ("", "tabs_width") => msg!("settings.about.tabs_width"),
        ("", "hints") => msg!("settings.about.hints"),
        ("", "welcome") => msg!("settings.about.welcome"),
        ("", "repeat") => msg!("settings.about.repeat"),
        ("", "repeat_time") => msg!("settings.about.repeat_time"),
        ("", "copy_command") => msg!("settings.about.copy_command"),
        ("ssh", "command") => msg!("settings.about.ssh.command"),
        ("ssh", "control_persist") => msg!("settings.about.ssh.control_persist"),
        ("ssh", "agent") => msg!("settings.about.ssh.agent"),
        ("ssh", "reconnect") => msg!("settings.about.ssh.reconnect"),
        ("ssh", "retry_first") => msg!("settings.about.ssh.retry_first"),
        ("ssh", "retry_max") => msg!("settings.about.ssh.retry_max"),
        ("osc", "allow") => msg!("settings.about.osc.allow"),
        ("web", "listen") => msg!("settings.about.web.listen"),
        ("web", "hosts") => msg!("settings.about.web.hosts"),
        ("web", "font") => msg!("settings.about.web.font"),
        ("web", "passphrase_words") => msg!("settings.about.web.passphrase_words"),
        ("web", "passphrase_hours") => msg!("settings.about.web.passphrase_hours"),
        ("control", "session") => msg!("settings.about.control.session"),
        ("control", "all_panes") => msg!("settings.about.control.all_panes"),
        ("theme", "accent") => msg!("settings.about.theme.accent"),
        ("theme", "bar") => msg!("settings.about.theme.bar"),
        ("theme", "bar_text") => msg!("settings.about.theme.bar_text"),
        ("theme", "tab") => msg!("settings.about.theme.tab"),
        ("theme", "warn") => msg!("settings.about.theme.warn"),
        ("theme", "dim") => msg!("settings.about.theme.dim"),
        ("theme", "line") => msg!("settings.about.theme.line"),
        _ => String::new(),
    }
}

#[derive(Debug, PartialEq, Clone)]
pub enum Line {
    Heading(String),
    /// A setting: what it is now in this list, what it is when the file
    /// does not say, whether the file is to say (`in_file`), and whether
    /// any of that was changed here.
    Item {
        at: usize,
        value: Value,
        default: Value,
        in_file: bool,
        touched: bool,
    },
    /// A key after the prefix and its command, from `[keys]`. `was` is the
    /// command the file has for it; `removed` takes it out of the file.
    Key {
        key: String,
        command: String,
        was: Option<String>,
        removed: bool,
    },
    /// Where a key is added.
    AddKey,
}

/// What is being typed on the chosen line.
#[derive(Debug, PartialEq, Clone)]
pub enum Typing {
    /// Its value, or for a key its command.
    Value,
    /// The name of a key to add.
    KeyName,
    /// The command of the key of this name, which is added with it.
    KeyCommand(String),
}

/// What a key asked for that the list cannot do by itself.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Done {
    Close,
    Save,
    /// The file itself, in an editor.
    File,
}

#[derive(Debug, PartialEq)]
pub struct Settings {
    pub path: PathBuf,
    /// The file as it was when this list was made from it.
    text: String,
    /// Each setting then: what it was, and whether the file said so.
    was: Vec<(Value, bool)>,
    pub lines: Vec<Line>,
    pub sel: usize,
    pub typing: Option<(Typing, String)>,
    /// Asked whether what was changed may be lost, for this.
    pub leaving: Option<Done>,
    /// Said once, on the last line: why something was refused, or that
    /// it was saved.
    pub note: Option<String>,
}

/// One entry of a table of the file (of the file itself for no table):
/// set, with the comment that was beside the old value, or taken out.
fn put(doc: &mut toml_edit::DocumentMut, table: &str, name: &str, value: Option<toml_edit::Value>) -> Result<()> {
    let entries: &mut dyn toml_edit::TableLike = if table.is_empty() {
        doc.as_table_mut()
    } else {
        if value.is_none() && !doc.contains_key(table) {
            return Ok(());
        }
        // A table that is new has a line of nothing before it.
        let apart = !doc.as_table().is_empty();
        let new = || {
            let mut t = toml_edit::Table::new();
            if apart {
                t.decor_mut().set_prefix("\n");
            }
            toml_edit::Item::Table(t)
        };
        doc.entry(table).or_insert_with(new).as_table_like_mut().with_context(|| msg!("settings.not_a_table", name = table))?
    };
    match value {
        None => {
            entries.remove(name);
        }
        Some(mut new) => match entries.get_mut(name).and_then(|old| old.as_value_mut()) {
            Some(old) => {
                *new.decor_mut() = old.decor().clone();
                *old = new;
            }
            None => {
                entries.insert(name, toml_edit::Item::Value(new));
            }
        },
    }
    Ok(())
}

impl Settings {
    pub fn load(path: &Path) -> Result<Settings> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| msg!("config.reading", path = path.display())),
        };
        Settings::from_text(path.to_path_buf(), text)
    }

    /// The list for a file with this in it. Not for one that peermux
    /// cannot read: that one is for an editor.
    pub fn from_text(path: PathBuf, text: String) -> Result<Settings> {
        let cfg = Config::parse(&text).with_context(|| msg!("config.in_file", path = path.display()))?;
        let doc: toml_edit::DocumentMut = text.parse().with_context(|| msg!("config.in_file", path = path.display()))?;
        let default = Config::default();
        let mut lines = Vec::new();
        let mut table = None;
        let mut was = Vec::new();
        for (at, item) in ITEMS.iter().enumerate() {
            if table != Some(item.table) {
                table = Some(item.table);
                lines.push(Line::Heading(if item.table.is_empty() { msg!("settings.general") } else { item.table.to_string() }));
            }
            let entries = if item.table.is_empty() { Some(doc.as_item()) } else { doc.get(item.table) };
            let in_file = entries.and_then(|t| t.as_table_like()).is_some_and(|t| t.contains_key(item.name));
            was.push(((item.get)(&cfg), in_file));
            lines.push(Line::Item { at, value: (item.get)(&cfg), default: (item.get)(&default), in_file, touched: false });
        }
        lines.push(Line::Heading("keys".into()));
        for (key, command) in &cfg.keys {
            lines.push(Line::Key { key: key.clone(), command: command.clone(), was: Some(command.clone()), removed: false });
        }
        lines.push(Line::AddKey);
        Ok(Settings { path, text, was, lines, sel: 1, typing: None, leaving: None, note: None })
    }

    /// The file with what was changed here in it, on top of `text` (the
    /// file as it is now). Nothing that peermux could not read back.
    fn render(&self, text: &str) -> Result<String> {
        let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| msg!("config.in_file", path = self.path.display()))?;
        for line in &self.lines {
            match line {
                Line::Item { at, value, in_file, touched: true, .. } => {
                    let item = &ITEMS[*at];
                    put(&mut doc, item.table, item.name, if *in_file { Some(value.toml()?) } else { None })?;
                }
                Line::Key { key, removed: true, .. } => put(&mut doc, "keys", key, None)?,
                Line::Key { key, command, was, .. } if was.as_ref() != Some(command) => put(&mut doc, "keys", key, Some(command.as_str().into()))?,
                _ => {}
            }
        }
        let new = doc.to_string();
        Config::parse(&new)?;
        Ok(new)
    }

    /// Something here is not what the file says.
    pub fn dirty(&self) -> bool {
        self.render(&self.text).map_or(true, |new| new != self.text)
    }

    /// Write the file. What it says then.
    pub fn save(&self) -> Result<String> {
        let now = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| msg!("config.reading", path = self.path.display())),
        };
        // On top of the file as it is now, which someone may have changed
        // since this list was made: only what was changed here is written.
        let new = self.render(&now)?;
        if new != now {
            crate::config::replace_file(&self.path, &new)?;
        }
        Ok(new)
    }

    /// The list again, from what the file says now, on the same line.
    pub fn saved(&mut self, text: String) {
        self.fresh(Settings::from_text(self.path.clone(), text));
        self.note = Some(msg!("settings.saved"));
    }

    /// The file was read again by everyone: so it is here, unless
    /// something is being changed.
    pub fn refresh(&mut self) {
        if self.typing.is_none() && self.leaving.is_none() && !self.dirty() {
            self.fresh(Settings::load(&self.path));
        }
    }

    fn fresh(&mut self, fresh: Result<Settings>) {
        let Ok(mut fresh) = fresh else { return };
        fresh.sel = self.sel.min(fresh.lines.len() - 1);
        if matches!(fresh.lines[fresh.sel], Line::Heading(_)) {
            fresh.step(1);
        }
        fresh.note = self.note.take();
        *self = fresh;
    }

    /// The name and the value of a line as they are shown, and whether
    /// the value is the one peermux has by itself.
    pub fn shown(&self, at: usize) -> (String, String, bool) {
        match &self.lines[at] {
            Line::Heading(name) => (name.clone(), String::new(), false),
            Line::Item { at, value, in_file, .. } => (ITEMS[*at].name.to_string(), value.shown(), !in_file),
            Line::Key { key, removed: true, .. } => (key.clone(), msg!("settings.key_removed"), true),
            Line::Key { key, command, .. } if command.trim().is_empty() => (key.clone(), msg!("settings.key_unbound"), true),
            Line::Key { key, command, .. } => (key.clone(), command.clone(), false),
            Line::AddKey => (msg!("settings.add_key"), String::new(), false),
        }
    }

    /// Changed here and not yet saved.
    pub fn changed(&self, at: usize) -> bool {
        match &self.lines[at] {
            Line::Item { touched, .. } => *touched,
            Line::Key { command, was, removed, .. } => *removed || was.as_ref() != Some(command),
            _ => false,
        }
    }

    /// What the chosen line is for.
    pub fn about(&self) -> String {
        match &self.lines[self.sel] {
            Line::Item { at, .. } => about(ITEMS[*at].table, ITEMS[*at].name),
            Line::Key { .. } | Line::AddKey => msg!("settings.about.keys"),
            Line::Heading(_) => String::new(),
        }
    }

    /// To the next line that is not a heading, `by` lines on.
    fn step(&mut self, by: isize) {
        let n = self.lines.len() as isize;
        let mut at = self.sel as isize;
        for _ in 0..by.unsigned_abs() {
            let mut next = at + by.signum();
            while (0..n).contains(&next) && matches!(self.lines[next as usize], Line::Heading(_)) {
                next += by.signum();
            }
            if !(0..n).contains(&next) {
                break;
            }
            at = next;
        }
        self.sel = at as usize;
    }

    /// Go back to `before` if the file with this in it would not be one
    /// peermux can read, and say why.
    fn checked(&mut self, before: Vec<Line>) {
        // Changed and changed back is not changed.
        for line in &mut self.lines {
            if let Line::Item { at, value, in_file, touched, .. } = line {
                let Some((was, named)) = self.was.get(*at) else { continue };
                // What it was again is in the file or not as it was.
                if *in_file && value == was {
                    *in_file = *named;
                }
                *touched = (was, named) != (&*value, &*in_file);
            }
        }
        if let Err(e) = self.render(&self.text) {
            self.lines = before;
            self.note = Some(format!("{e:#}"));
        }
    }

    /// Enter on the chosen line: a switch is turned, anything else typed.
    fn change(&mut self) {
        let before = self.lines.clone();
        match &mut self.lines[self.sel] {
            Line::Item { value: Value::Bool(on), in_file, touched, .. } => {
                (*on, *in_file, *touched) = (!*on, true, true);
                self.checked(before);
            }
            Line::Item { value, .. } => self.typing = Some((Typing::Value, value.shown())),
            Line::Key { command, removed: false, .. } => self.typing = Some((Typing::Value, command.clone())),
            Line::Key { .. } | Line::Heading(_) => {}
            Line::AddKey => self.typing = Some((Typing::KeyName, String::new())),
        }
    }

    /// `x` on the chosen line: a setting is what peermux has by itself
    /// again, and no longer in the file; a key is taken out of the file,
    /// or put back.
    fn reset(&mut self) {
        let before = self.lines.clone();
        match &mut self.lines[self.sel] {
            Line::Item { value, default, in_file, touched, .. } => (*value, *in_file, *touched) = (default.clone(), false, true),
            Line::Key { was: None, .. } => {
                self.lines.remove(self.sel);
            }
            Line::Key { removed, .. } => *removed = !*removed,
            _ => {}
        }
        self.checked(before);
    }

    /// What was typed is done with.
    fn commit(&mut self, what: Typing, text: String) {
        let before = self.lines.clone();
        match (what, &mut self.lines[self.sel]) {
            (Typing::Value, Line::Item { value, in_file, touched, .. }) => match value.typed(&text) {
                // Typed as it was: nothing for the file.
                Ok(new) if new == *value => {}
                Ok(new) => (*value, *in_file, *touched) = (new, true, true),
                Err(e) => self.note = Some(format!("{e:#}")),
            },
            (Typing::Value, Line::Key { command, .. }) => *command = text.trim().to_string(),
            (Typing::KeyName, _) => {
                let name = text.trim().to_string();
                if name.is_empty() {
                    return;
                }
                if name.contains(char::is_whitespace) {
                    self.note = Some(msg!("settings.not_a_key", name = &name));
                    return;
                }
                // One that is there already is changed where it is.
                let there = self.lines.iter().position(|l| matches!(l, Line::Key { key, .. } if *key == name));
                match there {
                    Some(at) => {
                        self.sel = at;
                        if let Line::Key { removed, .. } = &mut self.lines[at] {
                            *removed = false;
                        }
                        self.change();
                    }
                    None => self.typing = Some((Typing::KeyCommand(name), String::new())),
                }
                return;
            }
            (Typing::KeyCommand(key), _) => {
                let at = self.lines.iter().position(|l| *l == Line::AddKey).unwrap_or(self.lines.len());
                self.lines.insert(at, Line::Key { key, command: text.trim().to_string(), was: None, removed: false });
                self.sel = at;
            }
            _ => {}
        }
        let lines = self.lines.len();
        self.checked(before);
        if self.lines.len() != lines {
            self.sel = self.sel.min(self.lines.len() - 1);
        }
    }

    /// A key, by its name. What it asks for that is not done here.
    pub fn key(&mut self, key: Option<&str>) -> Option<Done> {
        self.note = None;
        if let Some(to) = self.leaving.take() {
            return matches!(key, Some("y" | "Y")).then_some(to);
        }
        if let Some((what, mut text)) = self.typing.take() {
            match key {
                Some("Enter") => self.commit(what, text),
                Some("Escape" | "C-c") => {}
                other => {
                    match other {
                        Some("BSpace") => {
                            text.pop();
                        }
                        Some("C-u") => text.clear(),
                        Some("Space") => text.push(' '),
                        Some(k) if k.chars().count() == 1 => text.push_str(k),
                        _ => {}
                    }
                    self.typing = Some((what, text));
                }
            }
            return None;
        }
        match key {
            Some("Up" | "k") => self.step(-1),
            Some("Down" | "j") => self.step(1),
            Some("PPage") => self.step(-10),
            Some("NPage") => self.step(10),
            Some("g" | "Home") => {
                self.sel = 0;
                self.step(1);
            }
            Some("G" | "End") => self.sel = self.lines.len() - 1,
            Some("Enter" | "Space") => self.change(),
            Some("x") => self.reset(),
            Some("a") => {
                self.sel = self.lines.len() - 1;
                self.change();
            }
            Some("s") if self.dirty() => return Some(Done::Save),
            Some("s") => self.note = Some(msg!("settings.nothing_to_save")),
            Some("e") if self.dirty() => self.leaving = Some(Done::File),
            Some("e") => return Some(Done::File),
            Some("q" | "Escape" | "C-c") if self.dirty() => self.leaving = Some(Done::Close),
            Some("q" | "Escape" | "C-c") => return Some(Done::Close),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(text: &str) -> Settings {
        Settings::from_text("/nowhere/config.toml".into(), text.to_string()).unwrap()
    }

    fn keys(s: &mut Settings, keys: &[&str]) -> Option<Done> {
        let mut done = None;
        for k in keys {
            done = s.key(Some(k));
        }
        done
    }

    fn typed(s: &mut Settings, text: &str) {
        for c in text.chars() {
            s.key(Some(if c == ' ' { "Space".to_string() } else { c.to_string() }.as_str()));
        }
    }

    fn at(s: &mut Settings, name: &str) {
        s.sel = (0..s.lines.len()).find(|i| !matches!(s.lines[*i], Line::Heading(_)) && s.shown(*i).0 == name).unwrap_or_else(|| panic!("{name}"));
    }

    #[test]
    fn every_setting_of_the_file_is_in_the_list() {
        // What the example names, apart from its tables: the list has it.
        let example = include_str!("../config.example.toml");
        let s = list(example);
        let names: Vec<String> = (0..s.lines.len()).filter(|i| matches!(s.lines[*i], Line::Item { .. })).map(|i| s.shown(i).0).collect();
        let doc: toml_edit::DocumentMut = example.parse().unwrap();
        for (name, item) in doc.iter() {
            match item.as_table_like() {
                Some(table) if name != "keys" => {
                    for (inner, _) in table.iter() {
                        assert!(ITEMS.iter().any(|i| i.table == name && i.name == inner), "{name}.{inner}");
                    }
                }
                Some(_) => {}
                None => assert!(names.iter().any(|n| n == name), "{name}"),
            }
        }
        // And each says what it is for.
        for item in ITEMS {
            assert!(!about(item.table, item.name).is_empty(), "{}.{}", item.table, item.name);
        }
        assert!(!s.dirty());
        // The first line chosen is a setting, and the list ends where a key is added.
        assert_eq!((s.shown(s.sel).0.as_str(), s.lines.last()), ("prefix", Some(&Line::AddKey)));
    }

    #[test]
    fn what_is_changed_is_written_and_nothing_else() {
        let text =
            "# mine\nmouse = false # not for me\n\n[ssh]\n# the other one\ncommand = \"ssh2\"\n\n[keys]\n\"|\" = \"split-window -h\" # as in tmux\n";
        let mut s = list(text);
        assert_eq!(s.render(text).unwrap(), text);

        // A switch: Enter or Space turns it. One the file did not name is named.
        at(&mut s, "mouse");
        assert_eq!((s.shown(s.sel), s.changed(s.sel)), (("mouse".into(), "off".into(), false), false));
        assert_eq!(keys(&mut s, &["Enter"]), None);
        assert_eq!((s.shown(s.sel), s.changed(s.sel), s.dirty()), (("mouse".into(), "on".into(), false), true, true));
        at(&mut s, "hints");
        assert_eq!(s.shown(s.sel), ("hints".into(), "on".into(), true));
        keys(&mut s, &["Space"]);
        // A number and a text are typed, over what was there.
        at(&mut s, "scrollback");
        keys(&mut s, &["Enter", "C-u"]);
        typed(&mut s, "50000");
        keys(&mut s, &["Enter"]);
        at(&mut s, "command");
        keys(&mut s, &["Enter"]);
        assert_eq!(s.typing, Some((Typing::Value, "ssh2".into())));
        keys(&mut s, &["BSpace"]);
        typed(&mut s, " -v");
        keys(&mut s, &["Enter"]);
        // Words, with spaces or commas between them.
        at(&mut s, "allow");
        keys(&mut s, &["Enter"]);
        typed(&mut s, "alpha, beta");
        keys(&mut s, &["Enter"]);
        assert_eq!(s.shown(s.sel).1, "alpha beta");
        // A key that is there gets another command; one is added.
        at(&mut s, "|");
        keys(&mut s, &["Enter", "C-u"]);
        typed(&mut s, "split-window -v");
        keys(&mut s, &["Enter"]);
        // Turned and turned back, or typed as it was, is not a change.
        at(&mut s, "welcome");
        keys(&mut s, &["Space", "Space", "Down", "Enter", "Enter"]);
        at(&mut s, "copy_command");
        keys(&mut s, &["Enter", "Enter"]);
        assert!(!(0..s.lines.len()).any(|i| ["welcome", "repeat", "copy_command"].contains(&s.shown(i).0.as_str()) && s.changed(i)));
        keys(&mut s, &["a"]);
        assert_eq!(s.typing, Some((Typing::KeyName, String::new())));
        typed(&mut s, "C-t");
        keys(&mut s, &["Enter"]);
        assert_eq!(s.typing, Some((Typing::KeyCommand("C-t".into()), String::new())));
        typed(&mut s, "new-window");
        keys(&mut s, &["Enter"]);
        assert_eq!((s.shown(s.sel), s.lines.last()), (("C-t".into(), "new-window".into(), false), Some(&Line::AddKey)));

        // Only those entries change: the comments and the rest stay.
        let want = "# mine\nmouse = true # not for me\nscrollback = 50000\nhints = false\n\n[ssh]\n# the other one\ncommand = \"ssh -v\"\n\n[keys]\n\"|\" = \"split-window -v\" # as in tmux\nC-t = \"new-window\"\n\n[osc]\nallow = [\"alpha\", \"beta\"]\n";
        assert_eq!(s.render(text).unwrap(), want);
        // On top of what someone else wrote to the file meanwhile.
        assert!(s.render("welcome = false\n").unwrap().starts_with("welcome = false\nscrollback = 50000\nmouse = true\nhints = false\n"));

        // `x`: what peermux has by itself, and out of the file; for a key
        // of the file out of it, and back; one added here is gone.
        at(&mut s, "mouse");
        keys(&mut s, &["x"]);
        assert_eq!(s.shown(s.sel), ("mouse".into(), "on".into(), true));
        at(&mut s, "|");
        keys(&mut s, &["x"]);
        assert_eq!(s.shown(s.sel), ("|".into(), "out of the file".into(), true));
        at(&mut s, "C-t");
        keys(&mut s, &["x"]);
        let new = s.render(text).unwrap();
        assert!(!new.contains("mouse") && !new.contains("split-window") && !new.contains("C-t") && new.contains("[keys]"), "{new}");
        at(&mut s, "|");
        keys(&mut s, &["x"]);
        assert!(s.render(text).unwrap().contains("\"|\" = \"split-window -v\""));
    }

    #[test]
    fn nothing_that_peermux_could_not_read_back() {
        let mut s = list("");
        // Not a number; not a key; not a command: each is said, and the
        // list is as it was.
        at(&mut s, "repeat_time");
        keys(&mut s, &["Enter", "C-u"]);
        typed(&mut s, "soon");
        keys(&mut s, &["Enter"]);
        assert_eq!((s.note.as_deref(), s.shown(s.sel).1.as_str()), (Some("not a number: soon"), "500"));
        at(&mut s, "prefix");
        keys(&mut s, &["Enter", "C-u"]);
        typed(&mut s, "C-bb");
        keys(&mut s, &["Enter"]);
        assert!(s.note.take().is_some() && s.shown(s.sel).1 == "C-b" && !s.dirty(), "{s:?}");
        keys(&mut s, &["a"]);
        typed(&mut s, "z");
        keys(&mut s, &["Enter"]);
        typed(&mut s, "no-such-command");
        keys(&mut s, &["Enter"]);
        assert!(s.note.take().is_some() && !s.dirty() && s.lines.last() == Some(&Line::AddKey), "{s:?}");
        assert_eq!(s.sel, s.lines.len() - 1);
        // A key with no command is one taken from the defaults.
        keys(&mut s, &["Enter"]);
        typed(&mut s, "c");
        keys(&mut s, &["Enter", "Enter"]);
        assert_eq!((s.shown(s.sel), s.render("").unwrap().as_str()), (("c".into(), "no command: unbound".into(), true), "[keys]\nc = \"\"\n"));
        // Esc while typing changes nothing.
        at(&mut s, "scrollback");
        keys(&mut s, &["Enter"]);
        typed(&mut s, "9");
        keys(&mut s, &["Escape"]);
        assert_eq!((s.shown(s.sel).1.as_str(), &s.typing), ("2000", &None));
        // A file that peermux cannot read is not one for this list.
        assert!(Settings::from_text("/x".into(), "mouse = 3\n".into()).is_err());
    }

    #[test]
    fn saving_closing_and_the_file_itself() {
        let mut s = list("");
        // Nothing changed: nothing to save, and it closes at once.
        assert_eq!((keys(&mut s, &["s"]), s.note.as_deref()), (None, Some("nothing is changed")));
        assert_eq!((keys(&mut s, &["e"]), keys(&mut s, &["q"])), (Some(Done::File), Some(Done::Close)));
        // Changed: saved when asked; leaving asks first, and only `y` is a yes.
        at(&mut s, "welcome");
        keys(&mut s, &["Space"]);
        assert_eq!(keys(&mut s, &["s"]), Some(Done::Save));
        assert_eq!((keys(&mut s, &["q"]), s.leaving), (None, Some(Done::Close)));
        assert_eq!((keys(&mut s, &["n"]), s.leaving, s.dirty()), (None, None, true));
        assert_eq!(keys(&mut s, &["e", "y"]), Some(Done::File));
        assert_eq!(keys(&mut s, &["Escape", "y"]), Some(Done::Close));
        // Saved: the list is what the file says, on the same line.
        let sel = s.sel;
        let text = s.render("").unwrap();
        s.saved(text);
        assert_eq!((s.sel, s.dirty(), s.shown(s.sel), s.note.as_deref()), (sel, false, ("welcome".into(), "off".into(), false), Some("saved")));
        // The lines between the headings, up and down and to the ends.
        keys(&mut s, &["g"]);
        assert_eq!(s.shown(s.sel).0, "prefix");
        keys(&mut s, &["Up", "k"]);
        assert_eq!(s.shown(s.sel).0, "prefix");
        for _ in 0..14 {
            keys(&mut s, &["Down"]);
        }
        assert_eq!(s.shown(s.sel).0, "command");
        keys(&mut s, &["G", "j"]);
        assert_eq!(s.lines[s.sel], Line::AddKey);
    }
}
