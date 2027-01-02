//! Writing down what a pane prints, and showing it again. A cast
//! (asciicast v2) holds everything, with when it was printed, and can be
//! played; a text file holds the printed lines alone. What is typed is in
//! neither.

use anyhow::{Context, Result};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How much may wait to be written before the recording is given up: the
/// pane never waits for the disk.
const WAITING: usize = 256;

enum Item {
    Out(f64, Vec<u8>),
    Size(f64, u16, u16),
    /// The screen as a whole, in place of what the cast showed so far.
    Screen(f64, Vec<u8>),
}

pub struct Recorder {
    tx: Option<SyncSender<Item>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Why the writer gave up, if it did.
    failed: Arc<Mutex<Option<String>>>,
    pub path: PathBuf,
    pub text: bool,
    /// When it began, in seconds since 1970: a cast's times are from then.
    pub began: f64,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// The folder recordings go to when no file is named: the user's alone.
pub fn dir() -> Result<PathBuf> {
    let dir = crate::config::state_dir()?.join("recordings");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| msg!("io.creating", path = dir.display())),
    }
    Ok(dir)
}

/// A part of a file's name: what is not a letter, a digit, `-` or `_`
/// becomes `_`.
fn part(s: &str) -> String {
    let s: String = s.chars().take(40).map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if s.is_empty() { "_".into() } else { s }
}

fn stamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// A new file, never one that is there, never through a link, and for its
/// owner alone.
fn create(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)
}

impl Recorder {
    /// Begin: in `file`, which must not be there yet, or in a new file of
    /// the recordings folder named after the session, the tab and the
    /// pane. `picture` is what the pane shows now: where a cast starts.
    pub fn start(file: Option<PathBuf>, names: (&str, usize, u64), text: bool, size: (u16, u16), picture: Vec<u8>) -> Result<Recorder> {
        let (path, handle) = match file {
            Some(path) => {
                if !path.is_absolute() {
                    fail!("record.not_absolute", path = path.display());
                }
                let handle = create(&path).with_context(|| msg!("record.creating", path = path.display()))?;
                (path, handle)
            }
            None => {
                let dir = dir()?;
                let base = format!("{}-{}-{}-{}", part(names.0), names.1, names.2, stamp());
                let ext = if text { "txt" } else { "cast" };
                let mut made = None;
                for n in 1..100 {
                    let path = dir.join(if n == 1 { format!("{base}.{ext}") } else { format!("{base}-{n}.{ext}") });
                    match create(&path) {
                        Ok(handle) => {
                            made = Some((path, handle));
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e).with_context(|| msg!("record.creating", path = path.display())),
                    }
                }
                made.ok_or_else(|| err!("record.creating", path = dir.display()))?
            }
        };
        let began = now();
        let mut handle = handle;
        if !text {
            let (rows, cols) = size;
            let head = serde_json::json!({ "version": 2, "width": cols, "height": rows, "timestamp": began as u64 });
            writeln!(handle, "{head}").with_context(|| msg!("record.creating", path = path.display()))?;
        }
        let rec = Self::run(path, handle, text, began);
        if !text {
            let _ = rec.put(Item::Screen(0.0, picture));
        }
        Ok(rec)
    }

    /// Go on with a recording that a server before this one began.
    pub fn resume(path: PathBuf, text: bool, began: f64) -> Result<Recorder> {
        let handle = std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| msg!("record.creating", path = path.display()))?;
        if !handle.metadata().is_ok_and(|m| m.is_file()) {
            fail!("record.creating", path = path.display());
        }
        Ok(Self::run(path, handle, text, began))
    }

    fn run(path: PathBuf, handle: std::fs::File, text: bool, began: f64) -> Recorder {
        let (tx, rx) = sync_channel(WAITING);
        let failed = Arc::new(Mutex::new(None));
        let slot = failed.clone();
        let thread = std::thread::spawn(move || {
            if let Err(e) = write_all(handle, rx, text) {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
            }
        });
        Recorder { tx: Some(tx), thread: Some(thread), failed, path, text, began }
    }

    fn put(&self, item: Item) -> Result<(), String> {
        match self.tx.as_ref().map(|tx| tx.try_send(item)) {
            Some(Ok(())) => Ok(()),
            Some(Err(TrySendError::Full(_))) => Err(msg!("record.behind")),
            _ => Err(self.failed.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| msg!("record.behind"))),
        }
    }

    fn at(&self) -> f64 {
        (now() - self.began).max(0.0)
    }

    /// The pane printed this. An error is why the recording is over.
    pub fn output(&self, data: &[u8]) -> Result<(), String> {
        self.put(Item::Out(self.at(), data.to_vec()))
    }

    pub fn size(&self, rows: u16, cols: u16) -> Result<(), String> {
        self.put(Item::Size(self.at(), rows, cols))
    }

    pub fn screen(&self, picture: Vec<u8>) -> Result<(), String> {
        self.put(Item::Screen(self.at(), picture))
    }
}

impl Recorder {
    /// Given up: whatever still waits to be written is left to the
    /// writer, and not waited for (the disk may be what is stuck).
    pub fn abandon(mut self) {
        self.tx.take();
        self.thread.take();
    }
}

impl Drop for Recorder {
    /// What was taken is written before this returns: a server that
    /// leaves right after loses none of it.
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The whole characters at the start of `pending`, which keeps the bytes
/// of one that is not all there yet. What is not text at all becomes the
/// replacement character.
fn take_text(pending: &mut Vec<u8>) -> String {
    let mut out = String::new();
    let mut at = 0;
    loop {
        match std::str::from_utf8(&pending[at..]) {
            Ok(s) => {
                out.push_str(s);
                at = pending.len();
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                out.push_str(&String::from_utf8_lossy(&pending[at..at + good]));
                at += good;
                match e.error_len() {
                    Some(n) => {
                        out.push('\u{fffd}');
                        at += n;
                    }
                    None => break,
                }
            }
        }
    }
    pending.drain(..at);
    out
}

fn event(out: &mut impl Write, t: f64, kind: &str, data: &str) -> std::io::Result<()> {
    let t = (t * 1e6).round() / 1e6;
    writeln!(out, "{}", serde_json::json!([t, kind, data]))
}

fn write_all(handle: std::fs::File, rx: Receiver<Item>, text: bool) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::new(handle);
    let mut pending = Vec::new();
    let mut plain = Plain::new(msg!("record.full_screen"));
    let mut lines = Vec::new();
    loop {
        // Written through whenever there is nothing more to take.
        let item = match rx.try_recv() {
            Ok(item) => item,
            Err(_) => {
                out.flush()?;
                match rx.recv() {
                    Ok(item) => item,
                    Err(_) => break,
                }
            }
        };
        match item {
            Item::Out(t, data) => {
                pending.extend_from_slice(&data);
                let s = take_text(&mut pending);
                if text {
                    plain.feed(&s, &mut lines);
                    for line in lines.drain(..) {
                        writeln!(out, "{line}")?;
                    }
                } else if !s.is_empty() {
                    event(&mut out, t, "o", &s)?;
                }
            }
            Item::Size(t, rows, cols) if !text => event(&mut out, t, "r", &format!("{cols}x{rows}"))?,
            Item::Screen(t, data) if !text => {
                pending.clear();
                event(&mut out, t, "o", &String::from_utf8_lossy(&data))?;
            }
            Item::Size(..) | Item::Screen(..) => {}
        }
    }
    if text {
        plain.end(&mut lines);
        for line in lines.drain(..) {
            writeln!(out, "{line}")?;
        }
    }
    out.flush()
}

// ---- text alone ----------------------------------------------------------

#[derive(PartialEq)]
enum St {
    Ground,
    Esc,
    Csi,
    /// A string (a title, a request): up to its end.
    Str,
    StrEsc,
    /// One more character belongs to the sequence.
    One,
}

/// Makes lines of text of what a program printed for a terminal: colours
/// and the like are left out, and what a line was changed to before it
/// ended (by going back over it) is what is kept. What a full-screen
/// program draws is not text in lines: said once, and left out.
pub struct Plain {
    st: St,
    params: String,
    line: Vec<char>,
    col: usize,
    alt: bool,
    notice: String,
}

/// A line without an end is ended after this many characters.
const LONGEST: usize = 100_000;

impl Plain {
    pub fn new(notice: String) -> Plain {
        Plain { st: St::Ground, params: String::new(), line: Vec::new(), col: 0, alt: false, notice }
    }

    fn put(&mut self, c: char) {
        if self.col >= LONGEST {
            return;
        }
        while self.line.len() < self.col {
            self.line.push(' ');
        }
        if self.col < self.line.len() {
            self.line[self.col] = c;
        } else {
            self.line.push(c);
        }
        self.col += 1;
    }

    fn emit(&mut self, out: &mut Vec<String>) {
        let line: String = self.line.drain(..).collect();
        out.push(line.trim_end().to_string());
        self.col = 0;
    }

    pub fn feed(&mut self, text: &str, out: &mut Vec<String>) {
        for c in text.chars() {
            self.step(c, out);
        }
    }

    /// Nothing more comes: a line that was begun is one.
    pub fn end(&mut self, out: &mut Vec<String>) {
        if !self.line.is_empty() {
            self.emit(out);
        }
    }

    fn step(&mut self, c: char, out: &mut Vec<String>) {
        match self.st {
            St::Ground => match c {
                '\x1b' => self.st = St::Esc,
                _ if self.alt => {}
                '\n' => self.emit(out),
                '\r' => self.col = 0,
                '\x08' => self.col = self.col.saturating_sub(1),
                '\t' => {
                    let to = ((self.col / 8 + 1) * 8).min(LONGEST);
                    while self.col < to {
                        let at = self.col;
                        let keep = self.line.get(at).copied().unwrap_or(' ');
                        self.put(keep);
                    }
                }
                c if c.is_control() => {}
                c => {
                    self.put(c);
                    if self.line.len() >= LONGEST {
                        self.emit(out);
                    }
                }
            },
            St::Esc => {
                self.st = match c {
                    '[' => {
                        self.params.clear();
                        St::Csi
                    }
                    ']' | 'P' | '_' | '^' | 'X' => St::Str,
                    '(' | ')' | '*' | '+' | '#' | ' ' | '%' => St::One,
                    '\x1b' => St::Esc,
                    _ => St::Ground,
                }
            }
            St::One => self.st = St::Ground,
            St::Str => match c {
                '\x07' => self.st = St::Ground,
                '\x1b' => self.st = St::StrEsc,
                _ => {}
            },
            St::StrEsc => {
                if c == '\\' {
                    self.st = St::Ground;
                } else {
                    // The string was given up for another sequence.
                    self.st = St::Esc;
                    self.step(c, out);
                }
            }
            St::Csi => match c {
                '\x20'..='\x3f' => {
                    if self.params.len() < 64 {
                        self.params.push(c);
                    }
                }
                '\x40'..='\x7e' => {
                    self.st = St::Ground;
                    self.csi(c, out);
                }
                '\x1b' => self.st = St::Esc,
                _ => {}
            },
        }
    }

    fn csi(&mut self, last: char, out: &mut Vec<String>) {
        if let Some(modes) = self.params.strip_prefix('?') {
            // The other screen, where full-screen programs draw.
            if matches!(last, 'h' | 'l') && modes.split(';').any(|m| matches!(m, "1049" | "1047" | "47")) {
                let alt = last == 'h';
                if alt && !self.alt {
                    if !self.line.is_empty() {
                        self.emit(out);
                    }
                    out.push(self.notice.clone());
                }
                self.alt = alt;
            }
            return;
        }
        if self.alt {
            return;
        }
        let n =
            |default: usize| self.params.split(';').next().and_then(|p| p.parse::<usize>().ok()).filter(|n| *n > 0).unwrap_or(default).min(LONGEST);
        match last {
            'K' => match self.params.as_str() {
                "" | "0" => self.line.truncate(self.col),
                "1" => {
                    for c in self.line.iter_mut().take(self.col + 1) {
                        *c = ' ';
                    }
                }
                "2" => self.line.clear(),
                _ => {}
            },
            'C' => self.col = (self.col + n(1)).min(LONGEST - 1),
            'D' => self.col = self.col.saturating_sub(n(1)),
            'G' => self.col = (n(1) - 1).min(LONGEST - 1),
            'P' => {
                let end = (self.col + n(1)).min(self.line.len());
                if self.col < end {
                    self.line.drain(self.col..end);
                }
            }
            '@' => {
                if self.col <= self.line.len() {
                    let add = n(1).min(LONGEST.saturating_sub(self.line.len()));
                    self.line.splice(self.col..self.col, std::iter::repeat_n(' ', add));
                }
            }
            'X' => {
                let end = (self.col + n(1)).min(self.line.len());
                for c in &mut self.line[self.col.min(end)..end] {
                    *c = ' ';
                }
            }
            _ => {}
        }
    }
}

// ---- playing ---------------------------------------------------------------

/// What of a cast is shown again. A cast is a file from anywhere: it may
/// not put something on the clipboard, ask the terminal a question (the
/// answer would be typed into the shell), or change how keys and the mouse
/// are reported. Only what is known to draw is passed on; the rest is
/// left out.
#[derive(Default)]
pub struct Safe {
    st: SafeSt,
    seq: String,
    /// The cast is on the other screen.
    alt: bool,
    /// It set where the screen scrolls or what rows are counted from:
    /// undoing that moves the cursor.
    region: bool,
}

#[derive(Default, PartialEq)]
enum SafeSt {
    #[default]
    Ground,
    Esc,
    Csi,
    Str,
    StrEsc,
    One,
}

/// The modes (`CSI ? n h`) that change what is drawn, and nothing of what
/// the terminal types.
fn drawing_mode(mode: &str) -> bool {
    matches!(mode.parse::<u32>(), Ok(5 | 6 | 7 | 12 | 25 | 47 | 1047 | 1048 | 1049 | 2026))
        && mode.bytes().all(|b| b.is_ascii_digit())
        && !mode.starts_with('0')
}

/// A control sequence (`params`, then its last character) as it is passed
/// on, if it is: without the modes that are left out.
fn csi_passed(params: &str, last: char) -> Option<String> {
    let at = params.find(|c: char| ('\x20'..='\x2f').contains(&c)).unwrap_or(params.len());
    let (nums, marks) = params.split_at(at);
    if let Some(modes) = nums.strip_prefix('?') {
        if !marks.is_empty() || !matches!(last, 'h' | 'l') {
            return None;
        }
        let kept: Vec<&str> = modes.split(';').filter(|m| drawing_mode(m)).collect();
        return (!kept.is_empty()).then(|| format!("?{}", kept.join(";")));
    }
    if !nums.chars().all(|c| c.is_ascii_digit() || c == ';' || c == ':') {
        return None;
    }
    let ok = match (marks, last) {
        // The cursor, erasing, colours, scrolling, putting in and taking out.
        ("", '@' | 'A'..='M' | 'P' | 'S' | 'T' | 'X' | 'Z' | '`' | 'a' | 'b' | 'd' | 'e' | 'f' | 'g' | 'm' | 'r' | 's' | 'u') => true,
        // Characters are put in, not written over.
        ("", 'h' | 'l') => nums == "4",
        // The cursor's shape; and everything as it was.
        (" ", 'q') | ("!", 'p') => true,
        _ => false,
    };
    ok.then(|| params.to_string())
}

impl Safe {
    pub fn feed(&mut self, text: &str) -> String {
        let mut out = String::new();
        for c in text.chars() {
            self.step(c, &mut out);
        }
        out
    }

    /// What puts the terminal back as a shell expects it, after what was
    /// passed on.
    pub fn undo(&self) -> String {
        let mut out = String::new();
        if self.alt {
            out.push_str("\x1b[?1049l");
        }
        if self.region {
            out.push_str("\x1b[?6l\x1b[r\x1b[999;1H");
        }
        out.push_str("\x1b[4l\x1b[?5l\x1b(B\x0f\x1b[m\x1b[?25h\x1b[?7h\r\n");
        out
    }

    fn step(&mut self, c: char, out: &mut String) {
        // Wherever they come: what asks the terminal to say what it is,
        // and control characters written as one character each.
        if c == '\x05' || ('\u{80}'..='\u{9f}').contains(&c) {
            return;
        }
        match self.st {
            SafeSt::Ground => match c {
                '\x1b' => self.st = SafeSt::Esc,
                c => out.push(c),
            },
            SafeSt::Esc => {
                self.seq.clear();
                self.st = SafeSt::Ground;
                match c {
                    '[' => self.st = SafeSt::Csi,
                    ']' | 'P' | '_' | '^' | 'X' => {
                        self.seq.push(c);
                        self.st = SafeSt::Str;
                    }
                    '(' | ')' | '*' | '+' | '#' | ' ' | '%' => {
                        self.seq.push(c);
                        self.st = SafeSt::One;
                    }
                    '\x1b' => self.st = SafeSt::Esc,
                    // The cursor kept and put back, a line down or up.
                    '7' | '8' | 'D' | 'E' | 'M' => {
                        out.push('\x1b');
                        out.push(c);
                    }
                    // Not a sequence after all: it acts as it would alone.
                    c if c.is_control() => out.push(c),
                    _ => {}
                }
            }
            SafeSt::One => {
                // Which characters a set has; nothing else of these.
                if matches!(self.seq.as_str(), "(" | ")" | "*" | "+") && c.is_ascii_alphanumeric() {
                    out.push('\x1b');
                    out.push_str(&self.seq);
                    out.push(c);
                }
                self.st = SafeSt::Ground;
            }
            SafeSt::Csi => match c {
                '\x20'..='\x3f' => {
                    if self.seq.len() < 256 {
                        self.seq.push(c);
                    }
                }
                '\x40'..='\x7e' => {
                    if let Some(params) = csi_passed(&self.seq, c) {
                        if let Some(modes) = params.strip_prefix('?') {
                            for mode in modes.split(';') {
                                match mode {
                                    "47" | "1047" | "1049" => self.alt = c == 'h',
                                    "6" => self.region = true,
                                    _ => {}
                                }
                            }
                        } else if c == 'r' {
                            self.region = true;
                        }
                        out.push_str("\x1b[");
                        out.push_str(&params);
                        out.push(c);
                    }
                    self.st = SafeSt::Ground;
                }
                '\x1b' => self.st = SafeSt::Esc,
                // A control character in the middle of one acts at once.
                c if c.is_control() => out.push(c),
                _ => {}
            },
            SafeSt::Str => match c {
                '\x07' => self.string(out),
                '\x1b' => self.st = SafeSt::StrEsc,
                // Nothing in a string that a terminal could act on.
                c if c.is_control() => {}
                c => {
                    if self.seq.len() < 1 << 16 {
                        self.seq.push(c);
                    }
                }
            },
            SafeSt::StrEsc => {
                self.string(out);
                if c != '\\' {
                    self.st = SafeSt::Esc;
                    self.step(c, out);
                }
            }
        }
    }

    /// A string has ended: only a title, a colour that is set, or a link
    /// is passed on.
    fn string(&mut self, out: &mut String) {
        self.st = SafeSt::Ground;
        let Some(body) = self.seq.strip_prefix(']') else { return };
        let number = body.split(';').next().unwrap_or("");
        let keep =
            matches!(number, "0" | "1" | "2" | "4" | "8" | "10" | "11" | "12" | "104" | "110" | "111" | "112") && !body.split(';').any(|p| p == "?");
        if keep {
            out.push_str("\x1b]");
            out.push_str(body);
            out.push_str("\x1b\\");
        }
    }
}

/// One line of a cast after the first: when, and what was printed then.
fn cast_event(line: &str) -> Option<(f64, String)> {
    let (t, kind, data): (f64, String, String) = serde_json::from_str(line).ok()?;
    (kind == "o").then_some((t, data))
}

/// `peermux play`: show a cast again as it went, `speed` times as fast and
/// never waiting longer than `idle` seconds; or (`text`) print what it
/// printed as text alone.
pub async fn play(file: &Path, speed: f64, idle: Option<f64>, text: bool) -> Result<()> {
    if !speed.is_finite() || speed <= 0.0 {
        fail!("record.bad_speed");
    }
    let body = std::fs::read_to_string(file).with_context(|| msg!("io.opening", path = file.display()))?;
    let mut lines = body.lines();
    let head: Option<serde_json::Value> = lines.next().and_then(|l| serde_json::from_str(l).ok());
    if head.as_ref().and_then(|h| h.get("version")).and_then(|v| v.as_u64()) != Some(2) {
        fail!("record.not_a_cast", path = file.display());
    }
    let mut stdout = std::io::stdout();
    if text {
        let mut plain = Plain::new(msg!("record.full_screen"));
        let mut out = Vec::new();
        for (_, data) in lines.filter_map(cast_event) {
            plain.feed(&data, &mut out);
        }
        plain.end(&mut out);
        for line in out {
            writeln!(stdout, "{line}")?;
        }
        return Ok(());
    }
    let mut safe = Safe::default();
    let mut last = 0.0f64;
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    let mut stopped = false;
    for (t, data) in lines.filter_map(cast_event) {
        let mut wait = (t - last).max(0.0);
        last = last.max(t);
        if let Some(idle) = idle.filter(|i| i.is_finite() && *i >= 0.0) {
            wait = wait.min(idle);
        }
        let wait = Duration::try_from_secs_f64(wait / speed).unwrap_or(Duration::ZERO).min(Duration::from_secs(3600));
        if !wait.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = &mut stop => {
                    stopped = true;
                    break;
                }
            }
        }
        stdout.write_all(safe.feed(&data).as_bytes())?;
        stdout.flush()?;
    }
    // The terminal as a shell expects it, whatever the cast left.
    stdout.write_all(safe.undo().as_bytes())?;
    stdout.flush()?;
    if stopped {
        std::process::exit(130);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(chunks: &[&str]) -> Vec<String> {
        let mut p = Plain::new("[full screen]".into());
        let mut out = Vec::new();
        for c in chunks {
            p.feed(c, &mut out);
        }
        p.end(&mut out);
        out
    }

    #[test]
    fn text_alone_is_what_the_lines_ended_as() {
        // Colours go; a line that was gone back over is what it became.
        assert_eq!(plain(&["\x1b[1;32mgreen\x1b[m plain\r\n", "abc\x08\x08XY\r\n"]), ["green plain", "aXY"]);
        assert_eq!(plain(&["progress 10%\rprogress 100%\r\n", "long line\r\x1b[Kshort\r\n"]), ["progress 100%", "short"]);
        // A sequence cut in two, a title, a tab, what is left without an end.
        assert_eq!(plain(&["a\x1b[3", "1mb\x1b]0;title\x07c\x1b]2;t\x1b\\d\r\n", "x\ty\r\nno end"]), ["abcd", "x       y", "no end"]);
        // Characters deleted and put in, as a shell does when a line is edited.
        assert_eq!(plain(&["hello\r\x1b[2C\x1b[1P\x1b[@L\n", "abc\x1b[5Gz\n"]), ["heLlo", "abc z"]);
        // A full-screen program: said once, not written down.
        // Far to the right is not the end of what the line can take.
        assert_eq!(plain(&["\x1b[999999Cx\r\nnext\n"]).last().map(String::as_str), Some("next"));
        assert_eq!(plain(&["$ top\r\n", "\x1b[?1049h\x1b[Hdrawn\r\nmore", "\x1b[?1049l$ done\r\n"]), ["$ top", "[full screen]", "$ done"]);
    }

    #[test]
    fn a_character_in_two_pieces_is_kept_whole() {
        let mut pending = "é".as_bytes()[..1].to_vec();
        assert_eq!(take_text(&mut pending), "");
        pending.extend_from_slice(&"é".as_bytes()[1..]);
        pending.extend_from_slice(b"x\xffy\xe2\x82");
        assert_eq!(take_text(&mut pending), "éx\u{fffd}y");
        assert_eq!(pending, b"\xe2\x82");
        pending.extend_from_slice(b"\xac");
        assert_eq!(take_text(&mut pending), "€");
        assert!(pending.is_empty());
    }

    #[test]
    fn a_cast_played_again_cannot_reach_the_clipboard_or_ask() {
        let mut s = Safe::default();
        // Text, colours, the cursor, a title and the other screen pass.
        let plain = "a\x1b[1;31mb\x1b[m\x1b[2;3H\x1b[?1049h\x1b[?25l\x1b]0;title\x1b\\\x1b(Bc\r\n";
        assert_eq!(s.feed(plain), plain);
        // The clipboard, questions, and how keys and the mouse are
        // reported do not; nor a sequence in pieces.
        for bad in [
            "\x1b]52;c;aGk=\x07",
            "\x1b]52;c;aGk=\x1b\\",
            "\x1b]11;?\x07",
            "\x1b[c",
            "\x1b[>c",
            "\x1b[6n",
            "\x1b[?6n",
            "\x1b[21t",
            "\x1b[?2004h",
            "\x1b[?1000;1006h",
            "\x1b[>1u",
            "\x1b[?u",
            "\x1b[>q",
            "\x1b[?1$p",
            "\x1bP+q544e\x1b\\",
            "\x1bZ",
            "\x05",
            "\x1b_Gi=1;AAAA\x1b\\",
            // Numbers written another way, and modes that are not listed.
            "\x1b[?01000h",
            "\x1b[?02004h",
            "\x1b[?2048h",
            "\x1b[?1h",
            "\x1b[2h",
            "\x1b[20h",
            "\x1b=",
            "\x1bc",
            "\x1b F",
            // Questions that are not the common ones.
            "\x1b[1;1;1;1;80;24*y",
            "\x1b[&u",
            "\x1b[#|",
            "\x1b[\"v",
            "\x1b[5i",
        ] {
            assert_eq!(s.feed(&format!("x{bad}y")), "xy", "{bad:?}");
        }
        // Control characters written as one character each are not there
        // to start or to end anything.
        assert_eq!(s.feed("x\x1b\u{9b}[6ny"), "xy");
        assert_eq!(s.feed("x\x1b\x05[6ny\x1b(\x05By"), "xy\x1b(By");
        assert_eq!(s.feed("\x1b]0;t\u{9c}\u{9d}52;c;aGk=\x07"), "\x1b]0;t52;c;aGk=\x1b\\");
        assert_eq!(s.feed("\x1b]2;a\x1b[cb\x07"), "\x1b]2;a\x1b\\b\x07");
        // What it changed is put back, and only that.
        assert_eq!(Safe::default().undo(), "\x1b[4l\x1b[?5l\x1b(B\x0f\x1b[m\x1b[?25h\x1b[?7h\r\n");
        let mut full = Safe::default();
        assert_eq!(full.feed("\x1b[?1049h\x1b[2;10r"), "\x1b[?1049h\x1b[2;10r");
        assert!(full.undo().starts_with("\x1b[?1049l\x1b[?6l\x1b[r\x1b[999;1H"));
        assert_eq!(s.feed("\x1b]5"), "");
        assert_eq!(s.feed("2;c;aGk=\x07ok\x1b["), "ok");
        assert_eq!(s.feed("6"), "");
        assert_eq!(s.feed("nz"), "z");
        // Of several modes at once, the ones that change what is typed go.
        assert_eq!(s.feed("\x1b[?1049;2004h\x1b[?25;1000l"), "\x1b[?1049h\x1b[?25l");
        // A colour that is set, not asked for.
        assert_eq!(s.feed("\x1b]11;#101010\x07"), "\x1b]11;#101010\x1b\\");
    }

    #[test]
    fn a_cast_is_written_and_read_again() {
        let dir = std::env::temp_dir().join(format!("peermux-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.cast");
        let rec = Recorder::start(Some(path.clone()), ("s", 0, 1), false, (24, 80), b"screen".to_vec()).unwrap();
        rec.output(b"one\r\n\xc3").unwrap();
        rec.output(b"\xa9").unwrap();
        rec.size(30, 100).unwrap();
        drop(rec);
        let body = std::fs::read_to_string(&path).unwrap();
        let mut lines = body.lines();
        let head: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!((head["version"].as_u64(), head["width"].as_u64(), head["height"].as_u64()), (Some(2), Some(80), Some(24)));
        let events: Vec<(f64, String, String)> = lines.map(|l| serde_json::from_str(l).unwrap()).collect();
        let said: Vec<(&str, &str)> = events.iter().map(|(_, k, d)| (k.as_str(), d.as_str())).collect();
        assert_eq!(said, [("o", "screen"), ("o", "one\r\n"), ("o", "é"), ("r", "100x30")]);
        // For its owner alone; and never over a file that is there, or
        // through a link to somewhere else.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(Recorder::start(Some(path.clone()), ("s", 0, 1), false, (24, 80), vec![]).is_err());
        let link = dir.join("link.cast");
        std::os::unix::fs::symlink(dir.join("elsewhere"), &link).unwrap();
        assert!(Recorder::start(Some(link), ("s", 0, 1), true, (24, 80), vec![]).is_err());
        assert!(!dir.join("elsewhere").exists());
        assert!(Recorder::start(Some("relative.cast".into()), ("s", 0, 1), false, (24, 80), vec![]).is_err());
        // Gone on with by the next server, at the end of what is there.
        let rec = Recorder::resume(path.clone(), false, 0.0).unwrap();
        rec.output(b"two").unwrap();
        drop(rec);
        assert!(std::fs::read_to_string(&path).unwrap().lines().last().unwrap().ends_with(r#""o","two"]"#));
        // As text: the lines, and what was left of one at the end.
        let path = dir.join("a.txt");
        let rec = Recorder::start(Some(path.clone()), ("s", 0, 1), true, (24, 80), b"screen".to_vec()).unwrap();
        rec.output(b"\x1b[32mone\x1b[m\r\ntwo").unwrap();
        drop(rec);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        assert_eq!(part("a b/c:d"), "a_b_c_d");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
