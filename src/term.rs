//! A pane's terminal state, kept by whoever holds its PTY output (the server,
//! or the agent on a remote). Besides the screen it answers the queries a
//! program expects a terminal to answer, and picks up peermux's own OSC.

use std::num::NonZeroU16;

/// Private OSC number for requests from inside a pane.
pub const OSC: &str = "7717";
const MAX_REQUEST: usize = 1024;

#[derive(Default)]
struct Cb {
    replies: Vec<u8>,
    requests: Vec<Vec<String>>,
}

impl vt100::Callbacks for Cb {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p0 = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c) {
            (None, 'n') if p0 == 5 => self.replies.extend_from_slice(b"\x1b[0n"),
            (None, 'n') if p0 == 6 => {
                let (r, col) = screen.cursor_position();
                self.replies
                    .extend_from_slice(format!("\x1b[{};{}R", r + 1, col + 1).as_bytes());
            }
            (None, 'c') if p0 == 0 => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            (Some(b'>'), 'c') if p0 == 0 => self.replies.extend_from_slice(b"\x1b[>84;0;0c"),
            // XTVERSION: how a peermux started inside a pane knows not to nest.
            (Some(b'>'), 'q') if p0 == 0 => self.replies.extend_from_slice(
                format!("\x1bP>|peermux {}\x1b\\", env!("CARGO_PKG_VERSION")).as_bytes(),
            ),
            _ => {}
        }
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
        let Ok(parts) = rest
            .iter()
            .map(|p| std::str::from_utf8(p).map(str::to_string))
            .collect::<Result<Vec<_>, _>>()
        else {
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
        Term {
            parser: vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                scrollback,
                Cb::default(),
            ),
            resync_on_alt_exit: false,
        }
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
        };
        if out.resync {
            self.resync_on_alt_exit = false;
        }
        out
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
        out.into_bytes()
    }
}

/// Apply a snapshot to a plain parser (the client's, or the server's copy of
/// an agent pane).
pub fn plain_parser(rows: u16, cols: u16, scrollback: usize, data: &[u8]) -> vt100::Parser {
    let mut p = vt100::Parser::new(nz(rows), nz(cols), scrollback);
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
    fn osc_requests() {
        let mut t = Term::new(24, 80, 0);
        let out = t.feed(b"\x1b]7717;open;rel;db\x07x\x1b]7717;open;abs;a>b\x1b\\");
        assert_eq!(
            out.requests,
            [vec!["open", "rel", "db"], vec!["open", "abs", "a>b"]]
        );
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
        let mut p = plain_parser(5, 20, 100, &snap);
        assert_eq!(text(p.screen()), text(t.screen()));
        assert_eq!(p.screen().cursor_position(), t.screen().cursor_position());
        assert_eq!(
            p.screen().cell(4, 0).unwrap().fgcolor(),
            vt100::Color::Idx(1)
        );
        // History: scroll all the way back and find the first line.
        p.screen_mut().set_scrollback(usize::MAX);
        assert!(
            p.screen().scrollback() >= 19,
            "scrollback {}",
            p.screen().scrollback()
        );
        assert!(
            text(p.screen()).starts_with("line 0\nline 1\n"),
            "{:?}",
            text(p.screen())
        );
        // The source was left at the bottom.
        assert_eq!(t.screen().scrollback(), 0);
    }

    #[test]
    fn snapshot_in_alternate_screen_resyncs_on_exit() {
        let mut t = Term::new(5, 20, 100);
        t.feed(b"shell\r\n\x1b[?1049h\x1b[Hvim");
        let mut p = plain_parser(5, 20, 100, &t.snapshot());
        assert!(p.screen().alternate_screen());
        assert_eq!(text(p.screen()), "vim");
        assert!(!t.feed(b"x").resync);
        assert!(t.feed(b"\x1b[?1049l").resync);
        // Only once, and only if a snapshot was taken in the alternate screen.
        assert!(!t.feed(b"\x1b[?1049h\x1b[?1049l").resync);
        p = plain_parser(5, 20, 100, &t.snapshot());
        assert_eq!(text(p.screen()), "shell");
    }
}
