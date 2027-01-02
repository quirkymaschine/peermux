//! A pane's terminal state, kept by whoever holds its PTY output (the server,
//! or the agent on a remote). Besides the screen it answers the queries a
//! program expects a terminal to answer, and picks up peermux's own OSC.

use std::num::NonZeroU16;

/// Private OSC number for requests from inside a pane.
pub const OSC: &str = "7717";
const MAX_REQUEST: usize = 1024;

/// The kitty keyboard protocol flags a pane's program has asked for. The
/// main and alternate screens each have their own stack.
#[derive(Default, Clone, Debug)]
pub struct Kitty {
    main: Vec<u8>,
    alt: Vec<u8>,
}

impl Kitty {
    pub fn flags(&self, alt: bool) -> u8 {
        (if alt { &self.alt } else { &self.main }).last().copied().unwrap_or(0)
    }

    /// Handle `CSI > f u` (push), `CSI < n u` (pop), `CSI = f ; m u` (set).
    /// For the query `CSI ? u`, returns the flags to answer with.
    pub fn csi(&mut self, alt: bool, i1: Option<u8>, params: &[&[u16]], c: char) -> Option<u8> {
        if c != 'u' {
            return None;
        }
        let p = |i: usize| params.get(i).and_then(|p| p.first()).copied();
        let cur = self.flags(alt);
        let stack = if alt { &mut self.alt } else { &mut self.main };
        match i1 {
            Some(b'>') => {
                if stack.len() >= 16 {
                    stack.remove(0);
                }
                stack.push(p(0).unwrap_or(0) as u8 & 31);
            }
            Some(b'<') => {
                for _ in 0..p(0).unwrap_or(1).max(1) {
                    stack.pop();
                }
            }
            Some(b'=') => {
                let f = p(0).unwrap_or(0) as u8 & 31;
                let new = match p(1).unwrap_or(1) {
                    2 => cur | f,
                    3 => cur & !f,
                    _ => f,
                };
                match stack.last_mut() {
                    Some(top) => *top = new,
                    None => stack.push(new),
                }
            }
            Some(b'?') => return Some(cur),
            _ => {}
        }
        None
    }
}

/// Callbacks for a parser that only mirrors a pane (the client's).
#[derive(Default)]
pub struct MirrorCb {
    pub kitty: Kitty,
}

impl vt100::Callbacks for MirrorCb {
    fn unhandled_csi(&mut self, screen: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, params: &[&[u16]], c: char) {
        self.kitty.csi(screen.alternate_screen(), i1, params, c);
    }
}

pub type Mirror = vt100::Parser<MirrorCb>;

#[derive(Default)]
struct Cb {
    replies: Vec<u8>,
    requests: Vec<Vec<String>>,
    kitty: Kitty,
    /// The user's terminal speaks the kitty protocol, so say so when asked.
    kitty_ok: bool,
    /// The title the pane's program last gave its terminal, and whether
    /// it gave one since the last `feed`.
    title: String,
    title_news: bool,
    /// The bell was rung since the last `feed`.
    bell: bool,
}

/// How long a title a program gives its terminal may be.
pub const MAX_TITLE: usize = 40;

/// A title as a program sent it, made fit to show: it is text from
/// whatever runs in the pane, on this machine or another, so nothing in it
/// may move a cursor, and it is short.
pub fn clean_title(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let kept: String = text.chars().filter(|c| !c.is_control() && *c != '\u{fffd}').collect();
    kept.trim().chars().take(MAX_TITLE).collect::<String>().trim_end().to_string()
}

impl vt100::Callbacks for Cb {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn unhandled_csi(&mut self, screen: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, params: &[&[u16]], c: char) {
        let p0 = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        if c == 'u' {
            if let Some(flags) = self.kitty.csi(screen.alternate_screen(), i1, params, c)
                && self.kitty_ok
            {
                self.replies.extend_from_slice(format!("\x1b[?{flags}u").as_bytes());
            }
            return;
        }
        match (i1, c) {
            (None, 'n') if p0 == 5 => self.replies.extend_from_slice(b"\x1b[0n"),
            (None, 'n') if p0 == 6 => {
                let (r, col) = screen.cursor_position();
                self.replies.extend_from_slice(format!("\x1b[{};{}R", r + 1, col + 1).as_bytes());
            }
            (None, 'c') if p0 == 0 => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            (Some(b'>'), 'c') if p0 == 0 => self.replies.extend_from_slice(b"\x1b[>84;0;0c"),
            // XTVERSION: how a peermux started inside a pane knows not to nest.
            (Some(b'>'), 'q') if p0 == 0 => self.replies.extend_from_slice(format!("\x1bP>|peermux {}\x1b\\", env!("CARGO_PKG_VERSION")).as_bytes()),
            _ => {}
        }
    }

    /// OSC 0 and OSC 2: what a tab without a name of its own is called.
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        // Said every time, the same as before or not: whoever keeps it
        // may have dropped it since (the pane's program was started again).
        self.title = clean_title(title);
        self.title_news = true;
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        let Some((first, rest)) = params.split_first() else {
            return;
        };
        if *first != OSC.as_bytes() || rest.is_empty() || rest.len() > 8 {
            return;
        }
        if rest.iter().map(|p| p.len()).sum::<usize>() > MAX_REQUEST || self.requests.len() >= 16 {
            return;
        }
        let Ok(parts) = rest.iter().map(|p| std::str::from_utf8(p).map(str::to_string)).collect::<Result<Vec<_>, _>>() else {
            return;
        };
        self.requests.push(parts);
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct TermOut {
    /// Bytes to write back to the pane's program.
    pub replies: Vec<u8>,
    pub requests: Vec<Vec<String>>,
    /// The receiver's copy of this pane may be stale; send a fresh snapshot.
    pub resync: bool,
    /// The program gave its terminal a title: this one, cleaned. Empty
    /// when it took its title away.
    pub title: Option<String>,
    /// The program rang the bell.
    pub bell: bool,
}

pub struct Term {
    parser: vt100::Parser<Cb>,
    resync_on_alt_exit: bool,
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n.max(1)).unwrap()
}

impl Term {
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        Term { parser: vt100::Parser::new_with_callbacks(nz(rows), nz(cols), scrollback, Cb::default()), resync_on_alt_exit: false }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> TermOut {
        let was_alt = self.parser.screen().alternate_screen();
        self.parser.process(bytes);
        let left_alt = was_alt && !self.parser.screen().alternate_screen();
        let cb = self.parser.callbacks_mut();
        let out = TermOut {
            replies: std::mem::take(&mut cb.replies),
            requests: std::mem::take(&mut cb.requests),
            resync: left_alt && self.resync_on_alt_exit,
            title: std::mem::take(&mut cb.title_news).then(|| cb.title.clone()),
            bell: std::mem::take(&mut cb.bell),
        };
        if out.resync {
            self.resync_on_alt_exit = false;
        }
        out
    }

    pub fn set_kitty_ok(&mut self, ok: bool) {
        self.parser.callbacks_mut().kitty_ok = ok;
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.set_size(nz(rows), nz(cols));
    }

    pub fn size(&self) -> (u16, u16) {
        let (r, c) = self.parser.screen().size();
        (r.get(), c.get())
    }

    #[cfg(test)]
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// Where the cursor is: (row, column), from 0.
    pub fn cursor(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    /// The screen as plain text, after up to `history` lines of what
    /// scrolled off it. Blank space at the ends of lines and blank lines at
    /// the end are left out.
    pub fn text(&mut self, history: usize) -> String {
        let (rows, cols) = self.size();
        let screen = self.parser.screen_mut();
        let mut lines: Vec<String> = Vec::new();
        screen.set_scrollback(history);
        let mut off = screen.scrollback();
        while off > 0 {
            screen.set_scrollback(off);
            let take = off.min(rows as usize);
            lines.extend(screen.rows(0, cols).take(take));
            off -= take;
        }
        screen.set_scrollback(0);
        lines.extend(screen.rows(0, cols));
        while lines.last().is_some_and(|l| l.trim_end().is_empty()) {
            lines.pop();
        }
        lines.iter().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n")
    }

    /// Does the program want what is pasted to be marked as that?
    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    /// Escape sequences that draw the screen as it is now, without what
    /// scrolled off it, over whatever a terminal shows.
    pub fn picture(&self) -> Vec<u8> {
        let screen = self.parser.screen();
        let mut out = if screen.alternate_screen() { b"\x1b[?1049h".to_vec() } else { b"\x1b[?1049l".to_vec() };
        out.extend_from_slice(screen.state_formatted().as_bytes());
        out
    }

    /// Escape sequences that rebuild this pane, scrollback included, in a
    /// fresh parser of the same size.
    pub fn snapshot(&mut self) -> Vec<u8> {
        let (rows, cols) = self.size();
        let mut out = String::new();
        if self.parser.screen().alternate_screen() {
            // The main screen and its history are out of reach until the
            // program leaves the alternate screen; resync then.
            self.resync_on_alt_exit = true;
            out.push_str("\x1b[?1049h");
        } else {
            let screen = self.parser.screen_mut();
            let len = screen.scrollback_len();
            let mut off = len;
            let mut any = false;
            while off > 0 {
                screen.set_scrollback(off);
                let take = off.min(rows as usize);
                for row in screen.rows_formatted(0, cols).take(take) {
                    out.push_str("\x1b[m");
                    out.push_str(&row);
                    out.push_str("\r\n");
                    any = true;
                }
                off -= take;
            }
            screen.set_scrollback(0);
            if any {
                // Push the history off the top before the screen is drawn.
                out.push_str("\x1b[m");
                for _ in 1..rows {
                    out.push_str("\r\n");
                }
            }
        }
        out.push_str(&self.parser.screen().state_formatted());
        let flags = self.parser.callbacks().kitty.flags(self.parser.screen().alternate_screen());
        if flags != 0 {
            out.push_str(&format!("\x1b[={flags};1u"));
        }
        out.into_bytes()
    }
}

/// A mirror of a pane, built from a snapshot.
pub fn mirror(rows: u16, cols: u16, scrollback: usize, data: &[u8]) -> Mirror {
    let mut p = vt100::Parser::new_with_callbacks(nz(rows), nz(cols), scrollback, MirrorCb::default());
    p.process(data);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_queries() {
        let mut t = Term::new(24, 80, 0);
        assert_eq!(t.feed(b"ab\r\ncd\x1b[6n").replies, b"\x1b[2;3R");
        assert_eq!(t.feed(b"\x1b[5n").replies, b"\x1b[0n");
        assert_eq!(t.feed(b"\x1b[c").replies, b"\x1b[?1;2c");
        let v = t.feed(b"\x1b[>q").replies;
        assert!(String::from_utf8(v).unwrap().starts_with("\x1bP>|peermux "));
    }

    #[test]
    fn text_of_the_screen_and_its_history() {
        let mut t = Term::new(3, 10, 100);
        t.feed(b"one\r\ntwo  \r\n\x1b[31mthree\x1b[m\r\nfour\r\nfive");
        assert_eq!(t.text(0), "three\nfour\nfive");
        assert_eq!(t.text(1), "two\nthree\nfour\nfive");
        assert_eq!(t.text(1000), "one\ntwo\nthree\nfour\nfive");
        assert_eq!(t.cursor(), (2, 4));
        // Looking does not move the view.
        assert_eq!(t.text(0), "three\nfour\nfive");
        let mut t = Term::new(3, 10, 100);
        t.feed(b"a\r\n\r\nb\r\n");
        assert_eq!(t.text(5), "a\n\nb");
        assert_eq!(Term::new(3, 10, 0).text(5), "");
    }

    #[test]
    fn a_title_is_kept_clean_and_short() {
        let mut t = Term::new(5, 20, 0);
        // OSC 2 and OSC 0, ended either way.
        assert_eq!(t.feed(b"\x1b]2;my title\x07").title.as_deref(), Some("my title"));
        assert_eq!(t.feed(b"\x1b]0;  other \x1b\\").title.as_deref(), Some("other"));
        // The icon's name is not a title, and plain text gives none.
        assert_eq!(t.feed(b"\x1b]1;icon\x07text").title, None);
        // The same again is said again: the one before may be forgotten.
        assert_eq!(t.feed(b"\x1b]2;other\x07").title.as_deref(), Some("other"));
        // Nothing in it moves a cursor, and it is not long.
        assert_eq!(clean_title(b"a\x1b[2Jb\rc\x9b\xffd"), "a[2Jbcd");
        let long = t.feed(format!("\x1b]2;{}\x07", "\u{e9}".repeat(100)).as_bytes()).title.unwrap();
        assert_eq!(long.chars().count(), MAX_TITLE);
        // Taken away again.
        assert_eq!(t.feed(b"\x1b]2;\x07").title.as_deref(), Some(""));
    }

    #[test]
    fn osc_requests() {
        let mut t = Term::new(24, 80, 0);
        let out = t.feed(b"\x1b]7717;open;rel;db\x07x\x1b]7717;open;abs;a>b\x1b\\");
        assert_eq!(out.requests, [vec!["open", "rel", "db"], vec!["open", "abs", "a>b"]]);
        assert!(out.replies.is_empty());
        // Other OSC numbers, bad UTF-8, empty and oversized payloads are dropped.
        assert!(t.feed(b"\x1b]7718;open;rel;db\x07").requests.is_empty());
        assert!(t.feed(b"\x1b]7717\x07").requests.is_empty());
        assert!(t.feed(b"\x1b]7717;open;\xff\xfe\x07").requests.is_empty());
        let mut big = b"\x1b]7717;open;rel;".to_vec();
        big.extend(std::iter::repeat_n(b'a', 5000));
        big.push(7);
        assert!(t.feed(&big).requests.is_empty());
        // Split across feeds still works.
        assert!(t.feed(b"\x1b]7717;op").requests.is_empty());
        assert_eq!(t.feed(b"en;rel;x\x07").requests, [vec!["open", "rel", "x"]]);
    }

    #[test]
    fn kitty_keyboard_flags() {
        let mut t = Term::new(5, 20, 0);
        // Asked before the terminal is known to support it: silence.
        assert!(t.feed(b"\x1b[?u").replies.is_empty());
        t.set_kitty_ok(true);
        assert_eq!(t.feed(b"\x1b[?u").replies, b"\x1b[?0u");
        assert_eq!(t.feed(b"\x1b[>1u\x1b[?u").replies, b"\x1b[?1u");
        assert_eq!(t.feed(b"\x1b[=4;2u\x1b[?u").replies, b"\x1b[?5u");
        assert_eq!(t.feed(b"\x1b[=1;3u\x1b[?u").replies, b"\x1b[?4u");
        // The alternate screen has its own stack; a snapshot carries the flags.
        assert_eq!(t.feed(b"\x1b[?1049h\x1b[?u").replies, b"\x1b[?0u");
        t.feed(b"\x1b[>3u");
        let m = mirror(5, 20, 0, &t.snapshot());
        assert_eq!(m.callbacks().kitty.flags(true), 3);
        assert_eq!(m.callbacks().kitty.flags(false), 0);
        assert_eq!(t.feed(b"\x1b[<u\x1b[?1049l\x1b[?u").replies, b"\x1b[?4u");
        assert_eq!(t.feed(b"\x1b[<5u\x1b[?u").replies, b"\x1b[?0u");
    }

    fn text(p: &vt100::Screen) -> String {
        p.contents()
    }

    #[test]
    fn snapshot_restores_screen_and_history() {
        let mut t = Term::new(5, 20, 100);
        for i in 0..23 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        t.feed(b"\x1b[31mred\x1b[m prompt$ ");
        let snap = t.snapshot();
        let mut p = mirror(5, 20, 100, &snap);
        assert_eq!(text(p.screen()), text(t.screen()));
        assert_eq!(p.screen().cursor_position(), t.screen().cursor_position());
        assert_eq!(p.screen().cell(4, 0).unwrap().fgcolor(), vt100::Color::Idx(1));
        // History: scroll all the way back and find the first line.
        p.screen_mut().set_scrollback(usize::MAX);
        assert!(p.screen().scrollback() >= 19, "scrollback {}", p.screen().scrollback());
        assert!(text(p.screen()).starts_with("line 0\nline 1\n"), "{:?}", text(p.screen()));
        // The source was left at the bottom.
        assert_eq!(t.screen().scrollback(), 0);
    }

    #[test]
    fn snapshot_in_alternate_screen_resyncs_on_exit() {
        let mut t = Term::new(5, 20, 100);
        t.feed(b"shell\r\n\x1b[?1049h\x1b[Hvim");
        let mut p = mirror(5, 20, 100, &t.snapshot());
        assert!(p.screen().alternate_screen());
        assert_eq!(text(p.screen()), "vim");
        assert!(!t.feed(b"x").resync);
        assert!(t.feed(b"\x1b[?1049l").resync);
        // Only once, and only if a snapshot was taken in the alternate screen.
        assert!(!t.feed(b"\x1b[?1049h\x1b[?1049l").resync);
        p = mirror(5, 20, 100, &t.snapshot());
        assert_eq!(text(p.screen()), "shell");
    }
}
