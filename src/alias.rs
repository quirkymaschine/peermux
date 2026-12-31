//! Saved names for routes. `+name` stands for the route it was saved for,
//! alone or as part of a chain. The mark keeps an alias apart from a host:
//! no host name may hold a `+`.
//!
//! They live in `aliases.toml` beside peermux's own configuration, one
//! `name = "bastion>host"` a line, read anew at each use so that a change
//! made on the command line reaches a server that is running.

use crate::route::Route;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const MARK: char = '+';

/// Letters, digits and dashes, beginning with a letter or a digit so that a
/// name is never taken for an option.
pub fn valid_name(n: &str) -> bool {
    n.len() <= 64 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') && n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
}

/// The name in what was typed, with or without the mark.
pub fn name_of(typed: &str) -> Result<String> {
    let n = typed.trim();
    let n = n.strip_prefix(MARK).unwrap_or(n);
    if !valid_name(n) {
        fail!("alias.bad_name", name = n);
    }
    Ok(n.to_string())
}

pub fn path() -> Result<PathBuf> {
    Ok(crate::config::config_path().ok_or_else(|| err!("config.no_home"))?.with_file_name("aliases.toml"))
}

#[derive(Default, Debug, PartialEq)]
pub struct Aliases(pub BTreeMap<String, Route>);

impl Aliases {
    /// What the file holds. A missing file is no aliases; an entry that is
    /// not a name and a route to somewhere is left out.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| msg!("io.opening", path = path.display())),
        };
        let table: toml::Table = toml::from_str(&text).with_context(|| msg!("config.reading", path = path.display()))?;
        let mut all = BTreeMap::new();
        for (name, value) in table {
            if let Some(route) = value.as_str().and_then(|v| Route::parse(v).ok()).filter(|r| !r.is_local())
                && valid_name(&name)
            {
                all.insert(name, route);
            }
        }
        Ok(Aliases(all))
    }

    /// Write the whole file, then put it in place: a reader never sees half.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| msg!("io.creating", path = dir.display()))?;
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let text: String = self.0.iter().map(|(name, route)| format!("{name} = \"{}\"\n", route.0.join(">"))).collect();
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .and_then(|_| std::fs::rename(&tmp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written.with_context(|| msg!("io.creating", path = path.display()))
    }

    /// The target with every `+name` in it replaced by that alias's hops.
    pub fn expand(&self, target: &str) -> Result<String> {
        let mut hops: Vec<String> = Vec::new();
        for hop in target.trim().split(['>', '›']) {
            let hop = hop.trim();
            match hop.strip_prefix(MARK) {
                Some(name) => hops.extend(self.0.get(name).ok_or_else(|| err!("alias.unknown", name = name))?.0.iter().cloned()),
                None => hops.push(hop.to_string()),
            }
        }
        Ok(hops.join(">"))
    }

    pub fn add(&mut self, name: &str, route: Route, force: bool) -> Result<()> {
        if !valid_name(name) {
            fail!("alias.bad_name", name = name);
        }
        if route.is_local() {
            fail!("alias.local");
        }
        if let Some(old) = self.0.get(name).filter(|old| !force && **old != route) {
            fail!("alias.exists", name = name, route = old.label());
        }
        self.0.insert(name.to_string(), route);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<Route> {
        self.0.remove(name).ok_or_else(|| err!("alias.unknown", name = name))
    }

    pub fn rename(&mut self, old: &str, new: &str) -> Result<()> {
        if !valid_name(new) {
            fail!("alias.bad_name", name = new);
        }
        if old != new
            && let Some(taken) = self.0.get(new)
        {
            fail!("alias.taken", name = new, route = taken.label());
        }
        let route = self.remove(old)?;
        self.0.insert(new.to_string(), route);
        Ok(())
    }

    /// For scripts: each alias with the target that names it and its hops.
    pub fn json(&self) -> serde_json::Value {
        self.0.iter().map(|(name, route)| serde_json::json!({ "name": name, "target": format!("{MARK}{name}"), "route": route.0 })).collect()
    }

    /// A name of four words that is not taken.
    pub fn generate(&self) -> Result<String> {
        let mut random = std::fs::File::open("/dev/urandom").with_context(|| msg!("io.opening", path = "/dev/urandom"))?;
        for _ in 0..32 {
            let mut bytes = [0u8; 4];
            std::io::Read::read_exact(&mut random, &mut bytes)?;
            let name = bytes.map(|b| crate::words::WORDS[b as usize]).join("-");
            if !self.0.contains_key(&name) {
                return Ok(name);
            }
        }
        fail!("alias.no_name");
    }
}

/// A target as a route, with the aliases in it expanded. The file is read
/// only when the target names one.
pub fn resolve(target: &str) -> Result<Route> {
    if !target.contains(MARK) {
        return Route::parse(target);
    }
    Route::parse(&Aliases::load(&path()?)?.expand(target)?)
}

/// Change the file: read it, apply, write it back.
pub fn change<T>(apply: impl FnOnce(&mut Aliases) -> Result<T>) -> Result<T> {
    let path = path()?;
    let mut all = Aliases::load(&path)?;
    let out = apply(&mut all)?;
    all.save(&path)?;
    Ok(out)
}

/// A name to offer for a new alias; nothing if one cannot be made.
pub fn suggest() -> String {
    path().and_then(|p| Aliases::load(&p)).unwrap_or_default().generate().unwrap_or_default()
}

/// The aliases as the welcome screen lists them: name and route.
pub fn listed() -> Vec<(String, String)> {
    let all = path().and_then(|p| Aliases::load(&p)).unwrap_or_default();
    all.0.iter().map(|(name, route)| (name.clone(), route.label())).collect()
}

/// `peermux alias …`
pub enum Cli {
    List { json: bool },
    Add { name: String, route: String, force: bool },
    Remove { name: String },
    Rename { old: String, new: String },
}

pub fn cli(cmd: Cli) -> Result<()> {
    match cmd {
        Cli::List { json: true } => println!("{}", Aliases::load(&path()?)?.json()),
        Cli::List { json: false } => {
            let all = Aliases::load(&path()?)?;
            if all.0.is_empty() {
                println!("{}", msg!("alias.none"));
            }
            let width = all.0.keys().map(|n| n.len()).max().unwrap_or(0);
            for (name, route) in &all.0 {
                println!("{MARK}{name:<width$}  {}", route.label());
            }
        }
        Cli::Add { name, route, force } => {
            let name = name_of(&name)?;
            let route = change(|all| {
                let route = Route::parse(&all.expand(&route)?)?;
                all.add(&name, route.clone(), force)?;
                Ok(route)
            })?;
            println!("{}", msg!("alias.saved", name = &name, route = route.label()));
        }
        Cli::Remove { name } => {
            let name = name_of(&name)?;
            change(|all| all.remove(&name))?;
            println!("{}", msg!("alias.deleted", name = &name));
        }
        Cli::Rename { old, new } => {
            let (old, new) = (name_of(&old)?, name_of(&new)?);
            change(|all| all.rename(&old, &new))?;
            println!("{}", msg!("alias.renamed", old = &old, new = &new));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn route(s: &str) -> Route {
        Route::parse(s).unwrap()
    }

    #[test]
    fn names() {
        for good in ["a", "a-b-1", "amber-otter-maple-drift", "9x", &"a".repeat(64)] {
            assert!(valid_name(good), "{good}");
        }
        for bad in ["", "-x", "a_b", "a b", "a>b", "a.b", "+a", "é", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(name_of(" +work ").unwrap(), "work");
        assert_eq!(name_of("work").unwrap(), "work");
        assert!(name_of("++work").is_err() && name_of("+").is_err());
    }

    #[test]
    fn generated_names_are_four_words_and_free() {
        let mut all = Aliases::default();
        for _ in 0..50 {
            let name = all.generate().unwrap();
            let words: Vec<&str> = name.split('-').collect();
            assert!(words.len() == 4 && words.iter().all(|w| crate::words::WORDS.contains(w)) && valid_name(&name), "{name}");
            all.add(&name, route("h"), false).unwrap();
        }
        assert_eq!(all.0.len(), 50);
    }

    #[test]
    fn expansion() {
        let mut all = Aliases::default();
        all.add("work", route("bastion>me@db:2200"), false).unwrap();
        all.add("one", route("h"), false).unwrap();
        assert_eq!(all.expand("+work").unwrap(), "bastion>me@db:2200");
        assert_eq!(all.expand(" +work > x ").unwrap(), "bastion>me@db:2200>x");
        assert_eq!(all.expand("a>+one>b").unwrap(), "a>h>b");
        assert_eq!(all.expand("a › +work").unwrap(), "a>bastion>me@db:2200");
        assert_eq!(all.expand("a>b").unwrap(), "a>b");
        assert_eq!(all.expand("").unwrap(), "");
        assert_eq!(all.expand("+nope").unwrap_err().to_string(), "no alias +nope");
        // What comes out is checked as any route is: a mark left in a hop,
        // or too many hops, is refused there.
        assert!(Route::parse(&all.expand("a+work").unwrap()).is_err());
        let long = ["+work"; 9].join(">");
        assert!(Route::parse(&all.expand(&long).unwrap()).is_err());
    }

    #[test]
    fn adding_removing_renaming() {
        let mut all = Aliases::default();
        all.add("work", route("a>b"), false).unwrap();
        // The same again is nothing new; another route needs -f.
        all.add("work", route("a>b"), false).unwrap();
        assert_eq!(all.add("work", route("c"), false).unwrap_err().to_string(), "+work already exists (it leads to a›b); use -f to replace it");
        all.add("work", route("c"), true).unwrap();
        assert_eq!(all.0["work"], route("c"));
        assert!(all.add("-bad", route("c"), false).is_err());
        assert!(all.add("here", Route::local(), false).is_err());
        all.add("other", route("d"), false).unwrap();
        assert!(all.rename("work", "other").is_err() && all.rename("nope", "x").is_err() && all.rename("work", "a b").is_err());
        all.rename("work", "home").unwrap();
        all.rename("home", "home").unwrap();
        assert_eq!(all.0.keys().collect::<Vec<_>>(), ["home", "other"]);
        assert_eq!(all.remove("home").unwrap(), route("c"));
        assert!(all.remove("home").is_err());
    }

    #[test]
    fn the_file() {
        let dir = std::env::temp_dir().join(format!("peermux-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sub/aliases.toml");
        assert_eq!(Aliases::load(&path).unwrap(), Aliases::default());
        let mut all = Aliases::default();
        all.add("work", route("bastion>me@[fe80::1%en0]:2200"), false).unwrap();
        all.add("amber-otter-maple-drift", route("h"), false).unwrap();
        all.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "amber-otter-maple-drift = \"h\"\nwork = \"bastion>me@[fe80::1%en0]:2200\"\n");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(Aliases::load(&path).unwrap(), all);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        // Entries that are not a name and a route to somewhere are left out.
        std::fs::write(&path, "ok = \"a>b\"\n\"bad name\" = \"h\"\n-x = \"h\"\nnum = 3\nhere = \"local\"\ninj = \"a;b\"\nnest = \"+ok\"\n").unwrap();
        assert_eq!(Aliases::load(&path).unwrap().0.keys().collect::<Vec<_>>(), ["ok"]);
        std::fs::write(&path, "not toml [").unwrap();
        assert!(Aliases::load(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
