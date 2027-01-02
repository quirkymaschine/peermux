//! Raw input scanning. Bytes from the terminal are cut into units (one key or
//! one escape sequence) without re-encoding, so whatever is not a peermux
//! binding reaches the pane byte-for-byte.

use std::collections::BTreeMap;

#[derive(Default)]
pub struct Scanner {
    buf: Vec<u8>,
    /// Between the paste markers: what comes is text, not keys.
    in_paste: bool,
}

pub const PASTE_START: &[u8] = b"\x1b[200~";
pub const PASTE_END: &[u8] = b"\x1b[201~";

fn utf8_len(b: u8) -> usize {
    match b {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

impl Scanner {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// True when bytes are held back waiting for the rest of a sequence.
    pub fn pending(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Length of the unit at the start of the buffer, or None if incomplete.
    fn unit_len(&self) -> Option<usize> {
        let b = &self.buf;
        let first = *b.first()?;
        if first != 0x1b {
            let n = utf8_len(first);
            return (b.len() >= n).then_some(n);
        }
        let second = *b.get(1)?;
        match second {
            b'[' => {
                let mut i = 2;
                loop {
                    match *b.get(i)? {
                        0x20..=0x3f => i += 1,
                        0x40..=0x7e => return Some(i + 1),
                        _ => return Some(i), // malformed: pass through what we have
                    }
                }
            }
            b'O' => (b.len() >= 3).then_some(3),
            0x1b => Some(1),
            c => {
                let n = 1 + utf8_len(c);
                (b.len() >= n).then_some(n)
            }
        }
    }

    /// Next complete unit. With `flush`, an incomplete tail is returned as is
    /// (a lone ESC after the timeout is the Escape key).
    pub fn next(&mut self, flush: bool) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            return None;
        }
        if self.in_paste {
            return self.next_pasted(flush);
        }
        match self.unit_len() {
            Some(n) => {
                let unit: Vec<u8> = self.buf.drain(..n).collect();
                self.in_paste = unit == PASTE_START;
                Some(unit)
            }
            None if flush => Some(std::mem::take(&mut self.buf)),
            None => None,
        }
    }
}

impl Scanner {
    /// Inside a paste nothing is cut as a key: the text comes whole, up to
    /// the end marker, which is found wherever it is. Cutting by keys
    /// could take the start of the marker for the end of a sequence the
    /// text left open, and the paste would never end.
    fn next_pasted(&mut self, flush: bool) -> Option<Vec<u8>> {
        if self.buf.starts_with(PASTE_END) {
            self.in_paste = false;
            return Some(self.buf.drain(..PASTE_END.len()).collect());
        }
        let n = match self.buf.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
            Some(at) => at,
            None if flush => self.buf.len(),
            // Keep back an end that could be the marker's beginning.
            None => (0..PASTE_END.len()).rev().find(|k| self.buf.ends_with(&PASTE_END[..*k])).map_or(self.buf.len(), |k| self.buf.len() - k),
        };
        (n > 0).then(|| self.buf.drain(..n).collect())
    }
}

fn with_mods(m: u32, base: &str) -> String {
    let m = m.saturating_sub(1);
    let mut s = String::new();
    if m & 4 != 0 {
        s.push_str("C-");
    }
    if m & 2 != 0 {
        s.push_str("M-");
    }
    if m & 1 != 0 {
        s.push_str("S-");
    }
    s + base
}

/// A kitty keyboard protocol key: `CSI code[:shifted[:base]] ; mods[:event] ; text u`.
fn kitty_name(params: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(params).ok()?;
    let mut fields = text.split(';');
    let mut codes = fields.next()?.split(':');
    let code: u32 = codes.next()?.parse().ok()?;
    let shifted: Option<u32> = codes.next().and_then(|c| c.parse().ok());
    let mods = fields.next().and_then(|m| m.split(':').next()).and_then(|m| m.parse::<u32>().ok()).unwrap_or(1).saturating_sub(1);
    // Caps lock and num lock do not make a different key; super and the
    // rest do, and no binding names them.
    if mods & !(1 | 2 | 4 | 64 | 128) != 0 {
        return None;
    }
    let (mut shift, alt, ctrl) = (mods & 1 != 0, mods & 2 != 0, mods & 4 != 0);
    let base = match code {
        13 => "Enter".to_string(),
        9 => "Tab".to_string(),
        27 => "Escape".to_string(),
        127 => "BSpace".to_string(),
        32 => "Space".to_string(),
        // Function and modifier keys in the private use area.
        57344..=63743 => return None,
        _ => {
            let mut c = char::from_u32(code).filter(|c| !c.is_control())?;
            if shift {
                if let Some(s) = shifted.and_then(char::from_u32) {
                    (c, shift) = (s, false);
                } else if c.is_ascii_lowercase() {
                    (c, shift) = (c.to_ascii_uppercase(), false);
                }
            }
            c.to_string()
        }
    };
    Some(format!("{}{}{}{base}", if ctrl { "C-" } else { "" }, if alt { "M-" } else { "" }, if shift { "S-" } else { "" }))
}

/// A unit that is not a key press: a key release, or a kitty report of a
/// modifier key on its own.
pub fn ignorable(unit: &[u8]) -> bool {
    let Some(body) = unit.strip_prefix(b"\x1b[") else { return false };
    let Some((fin, params)) = body.split_last() else { return false };
    if !fin.is_ascii_alphabetic() && *fin != b'~' {
        return false;
    }
    let Ok(text) = std::str::from_utf8(params) else { return false };
    let release = text.split(';').nth(1).is_some_and(|m| m.split(':').nth(1) == Some("3"));
    release || (*fin == b'u' && params.first().is_some_and(u8::is_ascii_digit) && kitty_name(params).is_none())
}

/// tmux-style name of a unit: `c`, `C-b`, `M-Up`, `Enter`, `PPage`…
pub fn key_name(unit: &[u8]) -> Option<String> {
    match unit {
        [0x1b, b'[', params @ .., b'u'] if params.first().is_some_and(u8::is_ascii_digit) => kitty_name(params),
        [0x1b] => Some("Escape".into()),
        [0x0d] | [0x0a] => Some("Enter".into()),
        [0x09] => Some("Tab".into()),
        [0x7f] | [0x08] => Some("BSpace".into()),
        [0x20] => Some("Space".into()),
        [0x00] => Some("C-Space".into()),
        [c @ 0x01..=0x1a] => Some(format!("C-{}", (c + 0x60) as char)),
        [0x1b, b'[', rest @ ..] | [0x1b, b'O', rest @ ..] => {
            let (fin, params) = rest.split_last()?;
            // A parameter may carry kitty sub-fields after a colon.
            let params: Vec<u32> =
                std::str::from_utf8(params).ok()?.split(';').map(|p| p.split(':').next().and_then(|p| p.parse().ok()).unwrap_or(1)).collect();
            let m = params.get(1).copied().unwrap_or(1);
            let base = match fin {
                b'A' => "Up",
                b'B' => "Down",
                b'C' => "Right",
                b'D' => "Left",
                b'H' => "Home",
                b'F' => "End",
                b'Z' => return Some("BTab".into()),
                b'~' => match params.first()? {
                    1 | 7 => "Home",
                    2 => "IC",
                    3 => "DC",
                    4 | 8 => "End",
                    5 => "PPage",
                    6 => "NPage",
                    _ => return None,
                },
                _ => return None,
            };
            Some(with_mods(m, base))
        }
        [0x1b, rest @ ..] => Some(format!("M-{}", key_name(rest)?)),
        _ => {
            let s = std::str::from_utf8(unit).ok()?;
            let mut it = s.chars();
            let c = it.next()?;
            (it.next().is_none() && !c.is_control()).then(|| c.to_string())
        }
    }
}

/// Bytes a terminal sends for a key name; only what a prefix can sensibly be.
pub fn key_bytes(name: &str) -> Option<Vec<u8>> {
    if let Some(rest) = name.strip_prefix("C-") {
        let c = match rest {
            "Space" => return Some(vec![0]),
            r if r.len() == 1 => r.as_bytes()[0].to_ascii_lowercase(),
            _ => return None,
        };
        return match c {
            b'a'..=b'z' => Some(vec![c - 0x60]),
            b'[' | b'\\' | b']' | b'^' | b'_' => Some(vec![c - 0x40]),
            _ => None,
        };
    }
    if let Some(rest) = name.strip_prefix("M-") {
        let mut v = vec![0x1b];
        v.extend(key_bytes(rest)?);
        return Some(v);
    }
    let mut it = name.chars();
    let c = it.next()?;
    (it.next().is_none() && !c.is_control()).then(|| c.to_string().into_bytes())
}

/// The bytes for one word of `send-keys`: a key by its name (tmux's names),
/// or the word itself as text.
pub fn send_key_bytes(word: &str) -> Vec<u8> {
    let named: &[u8] = match word {
        "Enter" => b"\r",
        "Tab" => b"\t",
        "Escape" => b"\x1b",
        "Space" => b" ",
        "BSpace" => b"\x7f",
        "Up" => b"\x1b[A",
        "Down" => b"\x1b[B",
        "Right" => b"\x1b[C",
        "Left" => b"\x1b[D",
        "Home" => b"\x1b[H",
        "End" => b"\x1b[F",
        "IC" | "Insert" => b"\x1b[2~",
        "DC" | "Delete" => b"\x1b[3~",
        "PPage" | "PageUp" | "PgUp" => b"\x1b[5~",
        "NPage" | "PageDown" | "PgDn" => b"\x1b[6~",
        _ => b"",
    };
    if !named.is_empty() {
        return named.to_vec();
    }
    // C-x and M-x; a word that only looks like one is text.
    if word.len() > 2
        && (word.starts_with("C-") || word.starts_with("M-"))
        && let Some(bytes) = key_bytes(word)
    {
        return bytes;
    }
    word.as_bytes().to_vec()
}

/// How a terminal in kitty mode sends a key that `key_bytes` knows.
pub fn kitty_bytes(name: &str) -> Option<Vec<u8>> {
    let (mods, rest) = match (name.strip_prefix("C-"), name.strip_prefix("M-")) {
        (Some(r), _) => (5, r),
        (_, Some(r)) => (3, r),
        _ => return None,
    };
    let mut it = rest.chars();
    let c = it.next()?.to_ascii_lowercase();
    it.next().is_none().then(|| format!("\x1b[{};{mods}u", c as u32).into_bytes())
}

/// An SGR mouse report: `ESC [ < b ; x ; y (M|m)`, 1-based coordinates.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Mouse {
    pub b: u32,
    pub x: u16,
    pub y: u16,
    pub release: bool,
}

pub fn parse_mouse(unit: &[u8]) -> Option<Mouse> {
    let body = unit.strip_prefix(b"\x1b[<")?;
    let (fin, params) = body.split_last()?;
    let release = match fin {
        b'M' => false,
        b'm' => true,
        _ => return None,
    };
    let mut it = std::str::from_utf8(params).ok()?.split(';');
    let m = Mouse { b: it.next()?.parse().ok()?, x: it.next()?.parse().ok()?, y: it.next()?.parse().ok()?, release };
    it.next().is_none().then_some(m)
}

/// The default table: tmux's own bindings for everything tmux has, and keys
/// tmux leaves unbound (`S`, `F`) for what only peermux has.
/// A prompt's text, safe inside the single quotes of a binding.
fn label(text: String) -> String {
    text.replace('\'', "’")
}

pub fn default_bindings() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let mut b = |k: &str, v: &str| {
        m.insert(k.to_string(), v.to_string());
    };
    b("c", "new-window");
    b("%", "split-window -h");
    b("\"", "split-window -v");
    b("o", "select-pane -t :.+");
    b(";", "last-pane");
    b("Up", "select-pane -U");
    b("Down", "select-pane -D");
    b("Left", "select-pane -L");
    b("Right", "select-pane -R");
    b("n", "next-window");
    b("p", "previous-window");
    b("l", "last-window");
    for i in 0..10 {
        b(&i.to_string(), &format!("select-window -t {i}"));
    }
    b("x", &format!("confirm-before -p '{}' kill-pane", label(msg!("prompt.kill_pane"))));
    b("&", &format!("confirm-before -p '{}' kill-window", label(msg!("prompt.kill_window"))));
    b("X", &format!("confirm-before -p '{}' kill-session", label(msg!("prompt.kill_session"))));
    b("z", "resize-pane -Z");
    b("d", "detach-client");
    b("[", "copy-mode");
    b("PPage", "copy-mode -u");
    b("/", "copy-mode -s");
    b("]", "paste-buffer");
    b("=", "choose-buffer");
    b(":", "command-prompt");
    b(",", &format!("command-prompt -p '{}' \"rename-window '%%'\"", label(msg!("prompt.rename_window"))));
    b("'", &format!("command-prompt -p '{}' \"select-window -t '%%'\"", label(msg!("prompt.index"))));
    for (k, f) in [("Up", "-U"), ("Down", "-D"), ("Left", "-L"), ("Right", "-R")] {
        b(&format!("C-{k}"), &format!("resize-pane {f}"));
        b(&format!("M-{k}"), &format!("resize-pane {f} 5"));
    }
    b("{", "swap-pane -U");
    b("}", "swap-pane -D");
    b("!", "break-pane");
    b("e", "edit-config");
    b("<", "swap-window -L");
    b(">", "swap-window -R");
    b("?", "list-keys");
    b("Space", "next-layout");
    for (i, l) in crate::layout::LAYOUTS.iter().enumerate() {
        b(&format!("M-{}", i + 1), &format!("select-layout {l}"));
    }
    b("w", "choose-tree");
    b("s", "choose-tree");
    b("$", &format!("command-prompt -p '{}' \"rename-session '%%'\"", label(msg!("prompt.rename_session"))));
    b("(", "switch-client -p");
    b(")", "switch-client -n");
    b("S", &format!("command-prompt -p '{}' \"new-window '%%'\"", label(msg!("prompt.ssh"))));
    b("F", &format!("command-prompt -p '{}' \"new-window -r '%%'\"", label(msg!("prompt.ssh_here"))));
    b("A", "save-alias");
    b("U", "command-prompt -I 'upload '");
    b("D", "command-prompt -I 'download '");
    b("M", "set-option mouse");
    b("W", "web");
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_of_send_keys() {
        assert_eq!(send_key_bytes("Enter"), b"\r");
        assert_eq!(send_key_bytes("C-c"), [3]);
        assert_eq!(send_key_bytes("M-x"), b"\x1bx");
        assert_eq!(send_key_bytes("Up"), b"\x1b[A");
        assert_eq!(send_key_bytes("PgDn"), b"\x1b[6~");
        // Anything else is the text itself.
        assert_eq!(send_key_bytes("echo hi"), b"echo hi");
        assert_eq!(send_key_bytes("C-"), b"C-");
        assert_eq!(send_key_bytes("C-word"), b"C-word");
        assert_eq!(send_key_bytes("enter"), b"enter");
        assert_eq!(send_key_bytes("é"), "é".as_bytes());
        assert_eq!(send_key_bytes(""), b"");
    }

    fn units(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut s = Scanner::default();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c);
            while let Some(u) = s.next(false) {
                out.push(u);
            }
        }
        while let Some(u) = s.next(true) {
            out.push(u);
        }
        out
    }

    #[test]
    fn scanning() {
        assert_eq!(units(&[b"a\x02c"]), [b"a".to_vec(), b"\x02".to_vec(), b"c".to_vec()]);
        assert_eq!(units(&[b"\x1b[1;5A\x1bOB\x1bx"]), [b"\x1b[1;5A".to_vec(), b"\x1bOB".to_vec(), b"\x1bx".to_vec()]);
        assert_eq!(units(&["é€".as_bytes()]), ["é".as_bytes().to_vec(), "€".as_bytes().to_vec()]);
    }

    #[test]
    fn split_across_reads() {
        assert_eq!(units(&[b"\x1b", b"[", b"1;5", b"A"]), [b"\x1b[1;5A".to_vec()]);
        assert_eq!(units(&[&"€".as_bytes()[..1], &"€".as_bytes()[1..]]), ["€".as_bytes().to_vec()]);
        // A lone ESC is only a key once the flush says nothing follows.
        let mut s = Scanner::default();
        s.feed(b"\x1b");
        assert_eq!(s.next(false), None);
        assert!(s.pending());
        assert_eq!(s.next(true), Some(b"\x1b".to_vec()));
    }

    #[test]
    fn names() {
        assert_eq!(key_name(b"c").unwrap(), "c");
        assert_eq!(key_name(b"\x02").unwrap(), "C-b");
        assert_eq!(key_name(b"\x1b[A").unwrap(), "Up");
        assert_eq!(key_name(b"\x1bOA").unwrap(), "Up");
        assert_eq!(key_name(b"\x1b[1;5D").unwrap(), "C-Left");
        assert_eq!(key_name(b"\x1b[1;3C").unwrap(), "M-Right");
        assert_eq!(key_name(b"\x1b[5~").unwrap(), "PPage");
        assert_eq!(key_name(b"\x1b1").unwrap(), "M-1");
        assert_eq!(key_name(b"\r").unwrap(), "Enter");
        assert_eq!(key_name(b"\x1b[200~"), None);
    }

    #[test]
    fn kitty_keys() {
        assert_eq!(key_name(b"\x1b[98;5u").unwrap(), "C-b");
        assert_eq!(key_name(b"\x1b[98;5:1u").unwrap(), "C-b");
        assert_eq!(key_name(b"\x1b[99u").unwrap(), "c");
        assert_eq!(key_name(b"\x1b[99;2u").unwrap(), "C");
        assert_eq!(key_name(b"\x1b[53:37;2u").unwrap(), "%");
        assert_eq!(key_name(b"\x1b[53;2u").unwrap(), "S-5");
        assert_eq!(key_name(b"\x1b[13u").unwrap(), "Enter");
        assert_eq!(key_name(b"\x1b[27u").unwrap(), "Escape");
        assert_eq!(key_name(b"\x1b[97;3u").unwrap(), "M-a");
        assert_eq!(key_name(b"\x1b[98;69u").unwrap(), "C-b"); // caps lock on
        assert_eq!(key_name(b"\x1b[98;13u"), None); // super
        assert_eq!(key_name(b"\x1b[1;5:2A").unwrap(), "C-Up");
        // Releases and bare modifiers are not key presses.
        assert!(ignorable(b"\x1b[98;5:3u"));
        assert!(ignorable(b"\x1b[57441;2u"));
        assert!(ignorable(b"\x1b[1;1:3A"));
        assert!(!ignorable(b"\x1b[98;5u"));
        assert!(!ignorable(b"\x1b[98;5:2u"));
        assert!(!ignorable(b"\x1b[A"));
        assert!(!ignorable(b"\x02"));
        assert!(!ignorable(b"\x1b[<0;1;1M"));
        assert_eq!(kitty_bytes("C-b").unwrap(), b"\x1b[98;5u");
        assert_eq!(kitty_bytes("M-a").unwrap(), b"\x1b[97;3u");
        assert_eq!(kitty_bytes("`"), None);
    }

    #[test]
    fn prefix_bytes() {
        assert_eq!(key_bytes("C-b").unwrap(), [2]);
        assert_eq!(key_bytes("C-a").unwrap(), [1]);
        assert_eq!(key_bytes("C-Space").unwrap(), [0]);
        assert_eq!(key_bytes("M-a").unwrap(), [0x1b, b'a']);
        assert_eq!(key_bytes("`").unwrap(), b"`");
        assert_eq!(key_bytes("Up"), None);
        for k in ["C-b", "C-a", "M-a", "`"] {
            assert_eq!(key_name(&key_bytes(k).unwrap()).unwrap(), k);
        }
    }

    #[test]
    fn mouse() {
        assert_eq!(parse_mouse(b"\x1b[<0;10;5M"), Some(Mouse { b: 0, x: 10, y: 5, release: false }));
        assert!(parse_mouse(b"\x1b[<64;1;1m").unwrap().release);
        assert_eq!(parse_mouse(b"\x1b[A"), None);
        assert_eq!(parse_mouse(b"\x1b[<0;1M"), None);
    }

    #[test]
    fn defaults_parse() {
        for (k, v) in default_bindings() {
            crate::command::parse_str(&v).unwrap_or_else(|e| panic!("{k}: {e}"));
        }
    }
}
