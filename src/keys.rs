//! Raw input scanning. Bytes from the terminal are cut into units (one key or
//! one escape sequence) without re-encoding, so whatever is not a peermux
//! binding reaches the pane byte-for-byte.

use std::collections::BTreeMap;

#[derive(Default)]
pub struct Scanner {
    buf: Vec<u8>,
}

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
        match self.unit_len() {
            Some(n) => Some(self.buf.drain(..n).collect()),
            None if flush => Some(std::mem::take(&mut self.buf)),
            None => None,
        }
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

/// tmux-style name of a unit: `c`, `C-b`, `M-Up`, `Enter`, `PPage`…
pub fn key_name(unit: &[u8]) -> Option<String> {
    match unit {
        [0x1b] => Some("Escape".into()),
        [0x0d] | [0x0a] => Some("Enter".into()),
        [0x09] => Some("Tab".into()),
        [0x7f] | [0x08] => Some("BSpace".into()),
        [0x20] => Some("Space".into()),
        [0x00] => Some("C-Space".into()),
        [c @ 0x01..=0x1a] => Some(format!("C-{}", (c + 0x60) as char)),
        [0x1b, b'[', rest @ ..] | [0x1b, b'O', rest @ ..] => {
            let (fin, params) = rest.split_last()?;
            let params: Vec<u32> = std::str::from_utf8(params)
                .ok()?
                .split(';')
                .map(|p| p.parse().unwrap_or(1))
                .collect();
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
    let m = Mouse {
        b: it.next()?.parse().ok()?,
        x: it.next()?.parse().ok()?,
        y: it.next()?.parse().ok()?,
        release,
    };
    it.next().is_none().then_some(m)
}

/// The default table: tmux's own bindings for everything tmux has, and keys
/// tmux leaves unbound (`S`, `F`) for what only peermux has.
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
    b("x", "confirm-before -p 'kill-pane? (y/n)' kill-pane");
    b("&", "confirm-before -p 'kill-window? (y/n)' kill-window");
    b("z", "resize-pane -Z");
    b("d", "detach-client");
    b("[", "copy-mode");
    b("PPage", "copy-mode -u");
    b(":", "command-prompt");
    b(
        ",",
        "command-prompt -p '(rename-window)' \"rename-window '%%'\"",
    );
    b("'", "command-prompt -p '(index)' \"select-window -t '%%'\"");
    for (k, f) in [
        ("Up", "-U"),
        ("Down", "-D"),
        ("Left", "-L"),
        ("Right", "-R"),
    ] {
        b(&format!("C-{k}"), &format!("resize-pane {f}"));
        b(&format!("M-{k}"), &format!("resize-pane {f} 5"));
    }
    b("{", "swap-pane -U");
    b("}", "swap-pane -D");
    b("!", "break-pane");
    b("?", "list-keys");
    b("S", "command-prompt -p '(ssh)' \"new-window '%%'\"");
    b(
        "F",
        "command-prompt -p '(ssh from here)' \"new-window -r '%%'\"",
    );
    m
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            units(&[b"a\x02c"]),
            [b"a".to_vec(), b"\x02".to_vec(), b"c".to_vec()]
        );
        assert_eq!(
            units(&[b"\x1b[1;5A\x1bOB\x1bx"]),
            [b"\x1b[1;5A".to_vec(), b"\x1bOB".to_vec(), b"\x1bx".to_vec()]
        );
        assert_eq!(
            units(&["é€".as_bytes()]),
            ["é".as_bytes().to_vec(), "€".as_bytes().to_vec()]
        );
    }

    #[test]
    fn split_across_reads() {
        assert_eq!(
            units(&[b"\x1b", b"[", b"1;5", b"A"]),
            [b"\x1b[1;5A".to_vec()]
        );
        assert_eq!(
            units(&[&"€".as_bytes()[..1], &"€".as_bytes()[1..]]),
            ["€".as_bytes().to_vec()]
        );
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
        assert_eq!(
            parse_mouse(b"\x1b[<0;10;5M"),
            Some(Mouse {
                b: 0,
                x: 10,
                y: 5,
                release: false
            })
        );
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
