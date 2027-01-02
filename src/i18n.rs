//! Every text peermux shows comes from a catalogue of ICU MessageFormat 1
//! patterns: `locales/en.json` is built in, and a file for the user's
//! language (`$PEERMUX_LOCALE_DIR/<lang>.json`, or `locales/<lang>.json`
//! next to the configuration file) replaces the messages it has.
//!
//! The formatter is peermux's own and covers the part of MessageFormat 1
//! the catalogue needs: `{name}`, `{n, number}`, `{n, plural, …}` with
//! `offset:`, `=N` and `#`, `{n, selectordinal, …}`, `{x, select, …}`,
//! nesting, and apostrophe quoting. Numbers are written plainly.

use std::collections::BTreeMap;
use std::sync::OnceLock;

/// The text for `key` with its arguments filled in.
macro_rules! msg {
    ($key:literal $(, $name:ident = $val:expr)* $(,)?) => {
        $crate::i18n::text($key, &[$((stringify!($name), $crate::i18n::IntoVal::into_val($val))),*])
    };
}

/// An error whose text is a message.
macro_rules! err {
    ($($t:tt)*) => { anyhow::anyhow!(msg!($($t)*)) };
}

/// Return that error.
macro_rules! fail {
    ($($t:tt)*) => { return Err(err!($($t)*)) };
}

pub enum Val {
    Str(String),
    Num(i64),
}

pub trait IntoVal {
    fn into_val(self) -> Val;
}

macro_rules! num {
    ($($t:ty),*) => {$(
        impl IntoVal for $t {
            fn into_val(self) -> Val {
                Val::Num(self as i64)
            }
        }
    )*};
}
num!(u8, u16, u32, u64, usize, i32, i64);

impl IntoVal for &str {
    fn into_val(self) -> Val {
        Val::Str(self.to_string())
    }
}
impl IntoVal for String {
    fn into_val(self) -> Val {
        Val::Str(self)
    }
}
impl<T: IntoVal + Clone> IntoVal for &T {
    fn into_val(self) -> Val {
        self.clone().into_val()
    }
}
impl IntoVal for std::path::Display<'_> {
    fn into_val(self) -> Val {
        Val::Str(self.to_string())
    }
}
impl IntoVal for bool {
    /// For `select`: `yes` or `no`.
    fn into_val(self) -> Val {
        Val::Str(if self { "yes" } else { "no" }.to_string())
    }
}

#[derive(Debug, PartialEq)]
enum Part {
    Text(String),
    Arg(String),
    /// `#` in a plural: the number, less the offset.
    Pound,
    Plural {
        arg: String,
        ordinal: bool,
        offset: i64,
        cases: Vec<(String, Vec<Part>)>,
    },
    Select {
        arg: String,
        cases: Vec<(String, Vec<Part>)>,
    },
}

struct Parser<'a> {
    src: &'a [char],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.src.get(self.at).copied()
    }

    fn ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    fn word(&mut self) -> String {
        let start = self.at;
        while self.peek().is_some_and(|c| !c.is_whitespace() && !"{},".contains(c)) {
            self.at += 1;
        }
        self.src[start..self.at].iter().collect()
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        if self.peek() == Some(c) {
            self.at += 1;
            Ok(())
        } else {
            Err(format!("expected {c:?} at {}", self.at))
        }
    }

    /// A message, up to the end or to the `}` that closes it.
    fn message(&mut self, nested: bool, plural: bool) -> Result<Vec<Part>, String> {
        let mut parts = Vec::new();
        let mut text = String::new();
        let flush = |text: &mut String, parts: &mut Vec<Part>| {
            if !text.is_empty() {
                parts.push(Part::Text(std::mem::take(text)));
            }
        };
        while let Some(c) = self.peek() {
            match c {
                '\'' => {
                    self.at += 1;
                    match self.peek() {
                        Some('\'') => {
                            text.push('\'');
                            self.at += 1;
                        }
                        // An apostrophe quotes only when syntax follows it.
                        Some(n) if n == '{' || n == '}' || (plural && n == '#') => loop {
                            match self.peek() {
                                None => break,
                                Some('\'') if self.src.get(self.at + 1) == Some(&'\'') => {
                                    text.push('\'');
                                    self.at += 2;
                                }
                                Some('\'') => {
                                    self.at += 1;
                                    break;
                                }
                                Some(q) => {
                                    text.push(q);
                                    self.at += 1;
                                }
                            }
                        },
                        _ => text.push('\''),
                    }
                }
                '{' => {
                    flush(&mut text, &mut parts);
                    self.at += 1;
                    parts.push(self.argument(plural)?);
                }
                '}' if nested => break,
                '}' => return Err(format!("unexpected }} at {}", self.at)),
                '#' if plural => {
                    flush(&mut text, &mut parts);
                    parts.push(Part::Pound);
                    self.at += 1;
                }
                _ => {
                    text.push(c);
                    self.at += 1;
                }
            }
        }
        flush(&mut text, &mut parts);
        Ok(parts)
    }

    /// After `{`: a name, then nothing more or a type and its style.
    fn argument(&mut self, plural: bool) -> Result<Part, String> {
        self.ws();
        let arg = self.word();
        if arg.is_empty() {
            return Err(format!("missing argument name at {}", self.at));
        }
        self.ws();
        if self.peek() == Some('}') {
            self.at += 1;
            return Ok(Part::Arg(arg));
        }
        self.expect(',')?;
        self.ws();
        let kind = self.word();
        self.ws();
        match kind.as_str() {
            "plural" | "selectordinal" | "select" => {
                self.expect(',')?;
                let numeric = kind != "select";
                let mut offset = 0;
                let mut cases = Vec::new();
                loop {
                    self.ws();
                    if self.peek() == Some('}') {
                        self.at += 1;
                        break;
                    }
                    let mut selector = self.word();
                    if numeric && selector == "offset:" {
                        self.ws();
                        selector = format!("offset:{}", self.word());
                    }
                    if let Some(n) = selector.strip_prefix("offset:").filter(|_| numeric) {
                        offset = n.parse().map_err(|_| format!("bad offset {n:?}"))?;
                        continue;
                    }
                    if selector.is_empty() {
                        return Err(format!("missing selector at {}", self.at));
                    }
                    self.ws();
                    self.expect('{')?;
                    // `#` keeps its meaning in a select inside a plural.
                    let body = self.message(true, numeric || plural)?;
                    self.expect('}')?;
                    cases.push((selector, body));
                }
                if !cases.iter().any(|(s, _)| s == "other") {
                    return Err(format!("{kind} for {arg:?} has no `other`"));
                }
                Ok(if numeric { Part::Plural { arg, ordinal: kind == "selectordinal", offset, cases } } else { Part::Select { arg, cases } })
            }
            // `number`, `date`, `time` and their styles: the value as it is.
            _ => {
                while self.peek().is_some_and(|c| c != '}') {
                    self.at += 1;
                }
                self.expect('}')?;
                Ok(Part::Arg(arg))
            }
        }
    }
}

fn parse(src: &str) -> Result<Vec<Part>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut p = Parser { src: &chars, at: 0 };
    p.message(false, false)
}

/// The CLDR plural category of a whole number, for the languages peermux
/// knows; any other language uses `other` for everything but one.
fn cardinal(lang: &str, n: i64) -> &'static str {
    let n = n.unsigned_abs();
    let (d, h) = (n % 10, n % 100);
    match lang {
        "ja" | "zh" | "ko" | "vi" | "th" | "id" | "ms" | "lo" | "km" | "my" => "other",
        "fr" | "pt" | "hy" => {
            if n <= 1 {
                "one"
            } else {
                "other"
            }
        }
        "ru" | "uk" | "be" | "sr" | "hr" | "bs" => match () {
            _ if d == 1 && h != 11 => "one",
            _ if (2..=4).contains(&d) && !(12..=14).contains(&h) => "few",
            _ => "many",
        },
        "pl" => match () {
            _ if n == 1 => "one",
            _ if (2..=4).contains(&d) && !(12..=14).contains(&h) => "few",
            _ => "many",
        },
        "cs" | "sk" => match n {
            1 => "one",
            2..=4 => "few",
            _ => "other",
        },
        "ar" => match n {
            0 => "zero",
            1 => "one",
            2 => "two",
            _ if (3..=10).contains(&h) => "few",
            _ if (11..=99).contains(&h) => "many",
            _ => "other",
        },
        "he" => match n {
            1 => "one",
            2 => "two",
            _ => "other",
        },
        _ => {
            if n == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

fn ordinal(lang: &str, n: i64) -> &'static str {
    let n = n.unsigned_abs();
    let (d, h) = (n % 10, n % 100);
    match lang {
        "en" => match () {
            _ if d == 1 && h != 11 => "one",
            _ if d == 2 && h != 12 => "two",
            _ if d == 3 && h != 13 => "few",
            _ => "other",
        },
        _ => "other",
    }
}

fn render(parts: &[Part], args: &[(&str, Val)], lang: &str, pound: Option<i64>, out: &mut String) {
    let find = |name: &str| args.iter().find(|(n, _)| *n == name).map(|(_, v)| v);
    let pick = |cases: &'_ [(String, Vec<Part>)], keys: &[&str]| -> usize {
        keys.iter().find_map(|k| cases.iter().position(|(s, _)| s == k)).or_else(|| cases.iter().position(|(s, _)| s == "other")).unwrap_or(0)
    };
    for part in parts {
        match part {
            Part::Text(t) => out.push_str(t),
            Part::Pound => out.push_str(&pound.unwrap_or(0).to_string()),
            Part::Arg(name) => match find(name) {
                Some(Val::Str(s)) => out.push_str(s),
                Some(Val::Num(n)) => out.push_str(&n.to_string()),
                None => out.push_str(&format!("{{{name}}}")),
            },
            Part::Plural { arg, ordinal: ord, offset, cases } => {
                let n = match find(arg) {
                    Some(Val::Num(n)) => *n,
                    Some(Val::Str(s)) => s.parse().unwrap_or(0),
                    None => 0,
                };
                let exact = format!("={n}");
                let category = if *ord { ordinal(lang, n - offset) } else { cardinal(lang, n - offset) };
                let i = pick(cases, &[&exact, category]);
                render(&cases[i].1, args, lang, Some(n - offset), out);
            }
            Part::Select { arg, cases } => {
                let key = match find(arg) {
                    Some(Val::Str(s)) => s.clone(),
                    Some(Val::Num(n)) => n.to_string(),
                    None => String::new(),
                };
                let i = pick(cases, &[&key]);
                render(&cases[i].1, args, lang, pound, out);
            }
        }
    }
}

fn format(pattern: &str, args: &[(&str, Val)], lang: &str) -> String {
    match parse(pattern) {
        Ok(parts) => {
            let mut out = String::new();
            render(&parts, args, lang, None, &mut out);
            out
        }
        // A broken translation still says something.
        Err(_) => pattern.to_string(),
    }
}

struct Catalog {
    lang: String,
    /// The user's language, where it has the message.
    local: BTreeMap<String, String>,
    en: BTreeMap<String, String>,
}

const EN: &str = include_str!("../locales/en.json");

/// `pt_BR.UTF-8` gives `pt_BR` then `pt`.
fn tags(locale: &str) -> Vec<String> {
    let full = locale.split(['.', '@']).next().unwrap_or("").replace('-', "_");
    let lang = full.split('_').next().unwrap_or("").to_lowercase();
    if lang.is_empty() || lang == "c" || lang == "posix" {
        return vec![];
    }
    if full.eq_ignore_ascii_case(&lang) { vec![lang] } else { vec![full, lang] }
}

fn load() -> Catalog {
    let en: BTreeMap<String, String> = serde_json::from_str(EN).unwrap_or_default();
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty())).unwrap_or_default();
    let tags = tags(&locale);
    let lang = tags.last().cloned().unwrap_or_else(|| "en".to_string());
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("PEERMUX_LOCALE_DIR") {
        dirs.push(std::path::PathBuf::from(d));
    }
    if let Some(d) = crate::config::usual_path().and_then(|p| p.parent().map(|d| d.join("locales"))) {
        dirs.push(d);
    }
    let mut local = BTreeMap::new();
    // The plain language first, so a regional file can replace parts of it.
    for tag in tags.iter().rev() {
        for dir in dirs.iter().rev() {
            if let Some(m) =
                std::fs::read_to_string(dir.join(format!("{tag}.json"))).ok().and_then(|t| serde_json::from_str::<BTreeMap<String, String>>(&t).ok())
            {
                local.extend(m);
            }
        }
    }
    Catalog { lang, local, en }
}

fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(load)
}

/// The message for `key`, if the catalogue has one.
pub fn lookup(key: &str, args: &[(&str, Val)]) -> Option<String> {
    let c = catalog();
    match c.local.get(key) {
        Some(pattern) => Some(format(pattern, args, &c.lang)),
        None => c.en.get(key).map(|pattern| format(pattern, args, "en")),
    }
}

pub fn text(key: &str, args: &[(&str, Val)]) -> String {
    lookup(key, args).unwrap_or_else(|| key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(pattern: &str, args: &[(&str, Val)]) -> String {
        format(pattern, args, "en")
    }

    #[test]
    fn arguments_plurals_and_selects() {
        assert_eq!(f("opened {target}", &[("target", Val::Str("a›b".into()))]), "opened a›b");
        assert_eq!(f("{ n , number } left, {missing}", &[("n", Val::Num(3))]), "3 left, {missing}");
        let p = "{count, plural, =0 {nothing} one {# window} other {# windows}}";
        for (n, want) in [(0, "nothing"), (1, "1 window"), (2, "2 windows"), (21, "21 windows")] {
            assert_eq!(f(p, &[("count", Val::Num(n))]), want);
        }
        let p = "{n, plural, offset:1 =0 {nobody} =1 {{who}} one {{who} and # other} other {{who} and # others}}";
        let who = || ("who", Val::Str("ann".into()));
        assert_eq!(f(p, &[("n", Val::Num(1)), who()]), "ann");
        assert_eq!(f(p, &[("n", Val::Num(2)), who()]), "ann and 1 other");
        assert_eq!(f(p, &[("n", Val::Num(4)), who()]), "ann and 3 others");
        let p = "{n, selectordinal, one {#st} two {#nd} few {#rd} other {#th}}";
        for (n, want) in [(1, "1st"), (2, "2nd"), (3, "3rd"), (4, "4th"), (11, "11th"), (22, "22nd")] {
            assert_eq!(f(p, &[("n", Val::Num(n))]), want);
        }
        let p = "x{a, select, yes { (attached)} other {}}";
        assert_eq!(f(p, &[("a", true.into_val())]), "x (attached)");
        assert_eq!(f(p, &[("a", false.into_val())]), "x");
        // A select inside a plural still sees the plural's number.
        assert_eq!(f("{n, plural, other {{k, select, other {#!}}}}", &[("n", Val::Num(7)), ("k", Val::Str("z".into()))]), "7!");
    }

    #[test]
    fn apostrophes() {
        assert_eq!(f("Confirm ''{c}''? don't", &[("c", Val::Str("x".into()))]), "Confirm 'x'? don't");
        assert_eq!(f("'{'literal'}' and '{it''s}' # {n, plural, other {'#' is #}}", &[("n", Val::Num(2))]), "{literal} and {it's} # # is 2");
    }

    #[test]
    fn other_languages() {
        let p = "{n, plural, one {# okno} few {# okna} many {# okien} other {# okna}}";
        for (n, want) in [(1, "1 okno"), (3, "3 okna"), (5, "5 okien"), (22, "22 okna"), (12, "12 okien")] {
            assert_eq!(format(p, &[("n", Val::Num(n))], "pl"), want);
        }
        assert_eq!(format("{n, plural, one {# fenêtre} other {# fenêtres}}", &[("n", Val::Num(0))], "fr"), "0 fenêtre");
        assert_eq!(format("{n, plural, one {x} other {# 個}}", &[("n", Val::Num(1))], "ja"), "1 個");
        assert_eq!(tags("pt_BR.UTF-8"), ["pt_BR", "pt"]);
        assert_eq!(tags("de"), ["de"]);
        assert!(tags("C.UTF-8").is_empty() && tags("").is_empty());
    }

    #[test]
    fn broken_patterns_are_reported() {
        for bad in ["{", "{n, plural, one {x}}", "a } b", "{n, plural, other {x}", "{, select, other {}}"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(f("{n, plural, one {x}}", &[]), "{n, plural, one {x}}");
    }

    /// The catalogue and the code agree: every key used exists, every
    /// message is used, and all of them parse.
    #[test]
    fn catalogue_matches_the_code() {
        let en: BTreeMap<String, String> = serde_json::from_str(EN).unwrap();
        for (key, pattern) in &en {
            assert!(parse(pattern).is_ok(), "{key}: {:?}", parse(pattern));
        }
        let sources = [
            include_str!("agent.rs"),
            include_str!("alias.rs"),
            include_str!("client.rs"),
            include_str!("command.rs"),
            include_str!("config.rs"),
            include_str!("control.rs"),
            include_str!("doctor.rs"),
            include_str!("install.rs"),
            include_str!("keys.rs"),
            include_str!("layout.rs"),
            include_str!("layouts.rs"),
            include_str!("record.rs"),
            include_str!("main.rs"),
            include_str!("proto.rs"),
            include_str!("pty.rs"),
            include_str!("route.rs"),
            include_str!("run.rs"),
            include_str!("web.rs"),
            include_str!("server.rs"),
            include_str!("settings.rs"),
            include_str!("ssh.rs"),
            include_str!("term.rs"),
            include_str!("transfer.rs"),
            include_str!("ui.rs"),
            include_str!("util.rs"),
        ];
        let mut used = std::collections::BTreeSet::new();
        for src in sources {
            for call in ["msg!(", "err!(", "fail!("] {
                for (at, _) in src.match_indices(call) {
                    let rest = src[at + call.len()..].trim_start();
                    if let Some(key) = rest.strip_prefix('"').and_then(|r| r.split('"').next()) {
                        assert!(en.contains_key(key), "no message for {key:?}");
                        used.insert(key.to_string());
                    }
                }
            }
        }
        // Looked up by name: a pane's state, and the hints.
        let dynamic = |k: &str| k.starts_with("state.") || k.starts_with("hint.");
        let unused: Vec<&String> = en.keys().filter(|k| !used.contains(*k) && !dynamic(k)).collect();
        assert!(unused.is_empty(), "unused messages: {unused:?}");
    }
}
