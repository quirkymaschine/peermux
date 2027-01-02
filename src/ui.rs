//! The client's interface state: what a key means right now. Pure, so it can
//! be tested without a terminal.

use crate::command::{self, Command, PaneSel, SwitchTo, WebOp};
use crate::config::Config;
use crate::keys::{Mouse, ignorable, key_bytes, key_name, kitty_bytes, parse_mouse};
use crate::proto::*;
use crate::term::{Mirror, mirror};
use crate::web::Standing;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::keys::{PASTE_END, PASTE_START};

#[derive(Debug, PartialEq)]
pub enum Confirming {
    Local(Vec<String>),
    Server(u64),
}

/// The copy-mode cursor. Rows count from the top of the history.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct CopyState {
    pub row: usize,
    pub col: u16,
    pub sel: Option<(usize, u16)>,
}

/// A mouse button held down, and what it took hold of.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Press {
    /// In a pane, at this row of its history and column; `moved` once the
    /// pointer has left that cell.
    Pane { id: PaneId, row: usize, col: u16, moved: bool },
    /// On the line right of a pane (`horizontal`) or below it.
    Divider { pane: PaneId, horizontal: bool },
    /// On a tab of the bar, the one with this number now: dragged over
    /// another it changes places with it. `sent` while the server has
    /// not yet shown the last such change.
    Tab { index: usize, sent: bool },
}

/// The tabs in a column at a side of the screen, this wide with the line
/// that parts it from the rest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Side {
    pub left: bool,
    pub width: u16,
}

/// The least of the screen that is left to the panes beside such a column:
/// on a narrower one the tabs are on the status line.
const BESIDE_TABS: u16 = 40;

/// What the mouse is over on a screen with the tabs on a line at the top.
#[derive(PartialEq, Clone, Copy)]
enum Over {
    Tabs,
    Status,
    Rest,
}

/// The least lines of a screen that has the tabs on one of their own at
/// the top: on a lower one they are on the status line.
const UNDER_TABS: u16 = 6;

/// Two clicks on a cell within this are a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

#[derive(Debug, PartialEq, Clone)]
pub struct TreeItem {
    pub session: String,
    pub window: Option<usize>,
    pub text: String,
    /// What it is called: the session's name, or the tab's.
    pub name: String,
}

/// What a prompt is naming, and what it is called now. `at` is which one,
/// where that is not the current tab or session.
#[derive(Debug, PartialEq, Clone)]
pub enum Renaming {
    Tab { at: Option<(String, usize)>, was: String },
    Session { at: Option<String>, was: String },
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Normal,
    Prefix,
    /// Just after a repeatable binding: it can be pressed again bare.
    Repeat,
    Prompt {
        label: String,
        input: String,
        template: Option<String>,
        /// The text is a new name for this, not a command: it starts as
        /// the name there is, Enter on that changes nothing, and for a tab
        /// no name at all is its own name again.
        rename: Option<Renaming>,
    },
    Confirm {
        text: String,
        action: Confirming,
    },
    Copy(CopyState),
    /// The keys of a level, `scroll` rows down; `back` is what closing it
    /// returns to. With `sel` it shows which of them the hints bar has,
    /// as ticks, and that is the one the keys act on.
    Keys {
        level: Level,
        scroll: usize,
        sel: Option<usize>,
        back: Box<Mode>,
    },
    /// The prefix was pressed over this: the key that lists the keys lists
    /// the ones of what is under it.
    Over(Box<Mode>),
    Tree {
        items: Vec<TreeItem>,
        sel: usize,
    },
    /// The first screen: what to open. `input` narrows the list, or names
    /// a host that is not on it.
    Welcome {
        input: String,
        sel: usize,
    },
    /// `peermux web` for this server: what it is doing, and keys for it.
    Web(WebPanel),
    /// Something that would end the peermux server, and with it the web
    /// server started from inside it, at `addr`: asked about first.
    Leave {
        addr: String,
        command: Command,
    },
    /// The settings, each on a line to be changed there.
    Settings(crate::settings::Settings),
    /// The copies the server keeps, to paste one of or to drop one.
    Buffers {
        items: Vec<BufInfo>,
        sel: usize,
    },
}

/// A place where the keys have meanings of their own, and the hints bar
/// keys of its own to show.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub enum Level {
    /// After the prefix.
    Prefix,
    Copy,
    /// The list of sessions and tabs.
    Sessions,
    Web,
    Leave,
    /// The list of keys itself.
    Keys,
    Welcome,
    Prompt,
    Confirm,
    /// The list of settings.
    Settings,
    /// The list of copies that are kept.
    Buffers,
}

impl Level {
    pub const ALL: [Level; 11] = [
        Level::Prefix,
        Level::Copy,
        Level::Sessions,
        Level::Web,
        Level::Leave,
        Level::Keys,
        Level::Welcome,
        Level::Prompt,
        Level::Confirm,
        Level::Settings,
        Level::Buffers,
    ];

    /// As `[hint_keys]` in the config names it.
    pub fn name(self) -> &'static str {
        match self {
            Level::Prefix => "prefix",
            Level::Copy => "copy",
            Level::Sessions => "sessions",
            Level::Web => "web",
            Level::Leave => "leave",
            Level::Keys => "keys",
            Level::Welcome => "welcome",
            Level::Prompt => "prompt",
            Level::Confirm => "confirm",
            Level::Settings => "settings",
            Level::Buffers => "buffers",
        }
    }

    pub fn named(name: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.name() == name)
    }
}

/// One line of a level's list of keys: the keys as shown, each with what
/// a click on it does, what they do in words, and whether the hints bar
/// shows it.
pub struct Row {
    /// As the config names it: for a key after the prefix the key, for
    /// the others a word.
    pub id: String,
    pub parts: Vec<(String, Option<Act>)>,
    pub sep: &'static str,
    pub what: String,
    /// The words on the bar, which are shorter after the prefix.
    pub hint: String,
    /// The command behind a key after the prefix.
    pub command: String,
    pub on: bool,
    /// Without a word from the user.
    pub default_on: bool,
    /// The way to the list of keys: on the bar whatever is ticked, so
    /// that the list, and with it the ticks, can always be found.
    pub always: bool,
    /// Where on the bar: rows with the same first number are one hint.
    place: (usize, usize),
    /// Not on the bar for now, though ticked.
    hidden: bool,
}

impl Row {
    pub fn keys(&self) -> String {
        self.parts.iter().map(|(shown, _)| shown.as_str()).collect::<Vec<_>>().join(self.sep)
    }
}

/// What the client is to do about `peermux web`; it answers with
/// `Ui::web_result`.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WebDo {
    /// Only say how it stands.
    Look,
    Start {
        exposed_ok: bool,
    },
    Stop,
    Renew,
}

/// A yes or no the panel waits for.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WebAsk {
    /// Start where other machines can reach it.
    Exposed,
    /// A new passphrase: every browser is signed out.
    Renew,
    /// Stop with browsers signed in.
    Stop,
}

#[derive(Debug, PartialEq, Default)]
pub struct WebPanel {
    /// None until the client has looked.
    pub standing: Option<Standing>,
    /// The passphrase is drawn; otherwise only that there is one.
    pub shown: bool,
    pub ask: Option<WebAsk>,
    /// What the last key came to, or why it did not.
    pub note: Option<String>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct WelcomeItem {
    pub kind: String,
    pub text: String,
    pub note: String,
    /// What choosing it asks of the server; nothing for "stay here".
    pub command: Option<Command>,
}

/// What a click on something drawn does.
#[derive(Debug, PartialEq, Clone)]
pub enum Act {
    /// As if this key was pressed, in whatever mode the client is in.
    Key(Vec<u8>),
    /// The binding of this key after the prefix.
    Bound(String),
    /// The prefix itself.
    Prefix,
    /// This entry of the list on screen, chosen.
    Pick(usize),
    /// The tick of this entry of the list of keys.
    Tick(usize),
}

/// A stretch of one row of the screen that a click acts on. They are
/// noted as each frame is drawn, so that what can be clicked is exactly
/// what is on screen.
#[derive(Debug, PartialEq, Clone)]
pub struct Zone {
    pub x0: u16,
    pub x1: u16,
    pub y: u16,
    pub act: Act,
}

/// One hint: its keys as shown, each with what a click on it does, what
/// goes between them, and what they do in words.
pub struct Hint {
    pub parts: Vec<(String, Option<Act>)>,
    pub sep: &'static str,
    pub what: String,
}

impl Hint {
    pub fn keys(&self) -> String {
        self.parts.iter().map(|(shown, _)| shown.as_str()).collect::<Vec<_>>().join(self.sep)
    }
}

/// What the keys do in the current mode, for the hints bar: an optional
/// leading key (the prefix) and then the hints.
pub struct Hints {
    pub lead: Option<String>,
    pub items: Vec<Hint>,
    /// The last one is the way to the list of all keys: it is shown also
    /// where the bar is too narrow for all of them.
    pub pinned: bool,
}

fn pretty(key: &str) -> String {
    match key {
        "Left" => "←".into(),
        "Right" => "→".into(),
        "Up" => "↑".into(),
        "Down" => "↓".into(),
        "PPage" => "PgUp".into(),
        "NPage" => "PgDn".into(),
        k => k.to_string(),
    }
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Send(C2S),
    Detach,
    Exit(String),
    /// Text for the clipboard.
    Copy(String),
    /// Ring the terminal's bell.
    Bell,
    Web(WebDo),
    Transfer(Xfer),
    /// The keys the hints bar shows on a level were chosen: to the config.
    /// None is back to what it shows by itself.
    SaveHints {
        level: &'static str,
        ids: Option<Vec<String>>,
    },
    /// The server is being started again: attach to the next one.
    Reattach,
    /// Show the list of settings, made from their file.
    OpenSettings,
    /// Write what was changed in the list of settings to their file.
    SaveSettings,
    /// The file of the settings in the user's editor, in a tab.
    EditFile,
    /// The settings from this file from now on; from the usual one for none.
    LoadConfig(Option<String>),
    /// The server read the settings again (from this file, if not the
    /// usual one): this client does too.
    Config(Option<String>),
}

/// A copy between this machine and a pane's host, asked for in the client.
#[derive(Debug, Clone, PartialEq)]
pub struct Xfer {
    pub pane: PaneId,
    /// From here to there.
    pub up: bool,
    pub recursive: bool,
    pub force: bool,
    pub from: String,
    pub to: Option<String>,
}

pub struct Ui {
    prefix: Vec<u8>,
    pub prefix_name: String,
    pub bindings: BTreeMap<String, String>,
    /// What `[keys]` in the config says, for making `bindings` again when
    /// the prefix changes.
    user_keys: BTreeMap<String, String>,
    defaults: BTreeMap<String, String>,
    /// Draw the hints bar.
    pub hints_on: bool,
    /// The keys it shows, for the levels where the user chose them.
    shown: BTreeMap<Level, Vec<String>>,
    /// How wide this client's own screen is, when that is known. The
    /// view's width is the server's, and may be another client's.
    pub screen_cols: Option<u16>,
    /// Hosts the welcome screen offers.
    pub hosts: Vec<String>,
    /// Saved aliases for the welcome screen: name and route.
    pub aliases: Vec<(String, String)>,
    repeat: Vec<String>,
    /// Goes up each time repeat mode is (re)entered, to restart its timer.
    pub repeat_seq: u64,
    pub mouse_on: bool,
    /// The wheel over the tab bar goes the other way round.
    pub tab_wheel_reversed: bool,
    /// Where the settings have the tabs, if at a side; and where they are
    /// on this screen (`lay`).
    side_wanted: Option<Side>,
    pub side: Option<Side>,
    /// The same for a line of their own at the top.
    top_wanted: bool,
    pub top: bool,
    /// The tab on each line of that column as it was last drawn.
    pub side_drawn: std::cell::RefCell<Vec<Option<usize>>>,
    press: Option<Press>,
    /// The last click: where, when, and how many in a row it made.
    last_click: Option<(u16, u16, Instant, u8)>,
    /// The tab last pressed on the bar, and when: twice is to name it.
    tab_click: Option<(usize, Instant)>,
    /// The tab that the list of sessions and tabs is to stay on, once the
    /// server shows it where it was sent: its session and number there.
    tree_follow: Option<(String, usize)>,
    /// The server has shown the list once since, without it there.
    tree_missed: bool,
    /// What was last copied here, for the middle button.
    last_copy: Option<String>,
    /// What the server said happened in tabs that are not shown, by
    /// their numbers (`MARK_OUTPUT`…); whether that is shown on them, and
    /// whether a bell there rings this terminal's.
    /// The colours of the bars, lines and lists.
    pub palette: crate::config::Palette,
    marks: HashMap<usize, u8>,
    /// The panes the server says are being recorded.
    recording: HashSet<PaneId>,
    /// The layouts the welcome screen offers.
    pub layouts: Vec<String>,
    /// They are of the session that is shown now.
    marks_known: bool,
    activity: bool,
    bell: bool,
    /// What copy mode last looked for.
    pub find: Option<String>,
    /// What is being typed there to look for.
    pub find_typing: Option<String>,
    /// A pane the wheel was turned over while another had the focus.
    pending_wheel: Option<PaneId>,
    /// What the server said of itself; see `SERVER_LEVEL`.
    server_level: u32,
    scrollback: usize,
    pub mode: Mode,
    in_paste: bool,
    pub view: View,
    pub parsers: HashMap<PaneId, Mirror>,
    pub message: Option<String>,
    /// A copy that is going, as the status bar says it.
    pub transfer: Option<String>,
    confirms: VecDeque<(u64, String)>,
    /// This client sits at a terminal of this machine: not the web page's,
    /// not reached over SSH, not inside a pane. Only such a one may start
    /// or steer `peermux web`, or see its passphrase.
    pub local: bool,
    /// Where a `peermux web` started from inside peermux is listening: it
    /// ends when the server does, so leaving asks first.
    pub web_running: Option<String>,
    /// What the last frame drew to be clicked.
    pub zones: std::cell::RefCell<Vec<Zone>>,
    /// The mode that frame was drawn in: a click that comes after the mode
    /// changed and before the next frame is on nothing.
    pub zones_mode: std::cell::Cell<Option<std::mem::Discriminant<Mode>>>,
    /// The tab bar as it was last drawn, if it was: a press on it is on
    /// what is on screen.
    pub tabs_drawn: std::cell::RefCell<Option<TabBar>>,
}

fn forward(out: &mut Vec<Effect>, bytes: &[u8]) {
    if let Some(Effect::Send(C2S::Input(v))) = out.last_mut() {
        v.extend_from_slice(bytes);
    } else {
        out.push(Effect::Send(C2S::Input(bytes.to_vec())));
    }
}

/// One tab as the bar shows it: its columns, which window it is, and its
/// words, the name cut short where the bar is too narrow for all of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tab {
    pub x0: u16,
    pub x1: u16,
    pub index: usize,
    pub text: String,
    pub active: bool,
}

/// Where the settings have the tabs, if that is at a side.
fn side_of(cfg: &Config) -> Option<Side> {
    matches!(cfg.tabs.as_str(), "left" | "right").then(|| Side { left: cfg.tabs == "left", width: cfg.tabs_width })
}

/// The left of the status line: the session, then the tabs there is room
/// for, the active one marked `▸` and the one before it `·`. Where not
/// all of them are shown, `before` and `after` are the columns of the
/// marks that say so, `‹` and `›`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TabBar {
    pub session: String,
    pub tabs: Vec<Tab>,
    pub before: Option<u16>,
    pub after: Option<u16>,
}

/// The least of a name that is kept when names are cut to make room: of
/// the current tab's, and of another's.
const NAME_KEEPS: (usize, usize) = (20, 12);

/// `text` in at most `width` columns, its end given up for `…` if it is
/// longer. Never half of a wide character.
pub fn cut_to(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) + 1 > width {
            break;
        }
        out.push(c);
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// The tab bar in `room` columns. Every tab whole if they fit; else their
/// names cut short, the longest first and the current tab's last; and if
/// that is not enough, only the tabs around the current one, which is
/// always there.
pub fn tab_bar(view: &View, room: u16) -> TabBar {
    let session = format!(" {} ", view.session);
    let avail = (room as usize).saturating_sub(session.width());
    let mut keep: Vec<usize> = view.windows.iter().map(|w| w.name.width()).collect();
    // What a tab takes beside its name: the mark, the number, two spaces.
    let around = |w: &WinInfo| 3 + w.index.to_string().len();
    let total = |keep: &[usize]| view.windows.iter().zip(keep).map(|(w, k)| around(w) + k).sum::<usize>();
    while total(&keep) > avail {
        let longest = |active: bool, least: usize| {
            view.windows.iter().enumerate().filter(|(i, w)| w.active == active && keep[*i] > least).max_by_key(|(i, _)| keep[*i]).map(|(i, _)| i)
        };
        match longest(false, NAME_KEEPS.1).or_else(|| longest(true, NAME_KEEPS.0)) {
            Some(i) => keep[i] -= 1,
            None => break,
        }
    }
    let text = |i: usize, keep: usize| {
        let w = &view.windows[i];
        let mark = match (w.active, w.last) {
            (true, _) => '▸',
            (_, true) => '·',
            _ => ' ',
        };
        format!("{mark}{} {} ", w.index, cut_to(&w.name, keep))
    };
    let mut texts: Vec<String> = keep.iter().enumerate().map(|(i, k)| text(i, *k)).collect();
    // Which of them are shown: all, or those around the current one, with
    // a column kept for the mark at each end that has more.
    let (mut lo, mut hi) = (0, texts.len());
    if texts.iter().map(|t| t.width()).sum::<usize>() > avail {
        let at = view.windows.iter().position(|w| w.active).unwrap_or(0);
        let avail = avail.saturating_sub((at > 0) as usize + (at + 1 < texts.len()) as usize);
        if texts[at].width() > avail {
            // Alone, and still too long: less of its name yet, and where
            // there is hardly room for the number, what fits of it.
            let name = avail.saturating_sub(around(&view.windows[at]));
            texts[at] = if name >= 2 {
                text(at, name)
            } else {
                let mut kept = String::new();
                for c in texts[at].chars() {
                    if kept.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) > avail {
                        break;
                    }
                    kept.push(c);
                }
                kept
            };
        }
        (lo, hi) = (at, at + 1);
        let mut used = texts[at].width();
        let take = |i: usize, used: &mut usize| {
            let fits = *used + texts[i].width() <= avail;
            if fits {
                *used += texts[i].width();
            }
            fits
        };
        // The one before it first, then on to the right, then further back.
        if lo > 0 && take(lo - 1, &mut used) {
            lo -= 1;
        }
        while hi < view.windows.len() && take(hi, &mut used) {
            hi += 1;
        }
        while lo > 0 && take(lo - 1, &mut used) {
            lo -= 1;
        }
    }
    // A mark only where it is on the bar: one that is past its room is
    // under what is drawn there, and is not to be pressed.
    let mut x = session.width().min(u16::MAX as usize) as u16;
    let before = (lo > 0 && x < room).then_some(x);
    x = x.saturating_add(before.is_some() as u16);
    let mut tabs = Vec::new();
    for (w, text) in view.windows.iter().zip(texts).take(hi).skip(lo) {
        let end = x.saturating_add(text.width() as u16);
        tabs.push(Tab { x0: x, x1: end, index: w.index, text, active: w.active });
        x = end;
    }
    let after = (hi < view.windows.len() && x < room).then_some(x);
    TabBar { session, tabs, before, after }
}

/// Characters in a row, or in rows that run on, and where each one is.
#[derive(Default)]
pub struct Text<P> {
    chars: Vec<char>,
    at: Vec<P>,
}

impl<P: Copy> Text<P> {
    pub fn push(&mut self, cell: &str, at: P) {
        for c in cell.chars() {
            self.chars.push(c);
            self.at.push(at);
        }
    }
}

/// Where `text` is in these lines: the first and the last place of each
/// time it is there. Small and capital letters are the same unless the
/// text has a capital.
pub fn find_in<P: Copy>(lines: &[Text<P>], text: &str) -> Vec<(P, P)> {
    let fold = !text.chars().any(char::is_uppercase);
    let norm = |c: char| if fold { c.to_lowercase().next().unwrap_or(c) } else { c };
    let want: Vec<char> = text.chars().map(norm).collect();
    let mut hits = Vec::new();
    if want.is_empty() {
        return hits;
    }
    for line in lines {
        let have: Vec<char> = line.chars.iter().map(|c| norm(*c)).collect();
        let mut i = 0;
        while i + want.len() <= have.len() {
            if have[i..i + want.len()] == want[..] {
                hits.push((line.at[i], line.at[i + want.len() - 1]));
                i += want.len();
            } else {
                i += 1;
            }
        }
    }
    hits
}

/// What a cell shows, for copying and word motion.
pub fn cell_text(screen: &vt100::Screen, row: u16, col: u16) -> &str {
    match screen.cell(row, col) {
        Some(c) if c.is_wide_continuation() => "",
        Some(c) if c.has_contents() => c.contents(),
        _ => " ",
    }
}

impl Ui {
    pub fn new(cfg: &Config) -> Self {
        Ui {
            prefix: key_bytes(&cfg.prefix).unwrap_or_else(|| vec![2]),
            prefix_name: cfg.prefix.clone(),
            bindings: cfg.bindings(),
            user_keys: cfg.keys.clone(),
            defaults: crate::keys::default_bindings(),
            hints_on: cfg.hints,
            shown: cfg.hint_keys.iter().filter_map(|(name, ids)| Some((Level::named(name)?, ids.clone()))).collect(),
            hosts: Vec::new(),
            aliases: Vec::new(),
            repeat: cfg.repeat.clone(),
            repeat_seq: 0,
            mouse_on: cfg.mouse,
            tab_wheel_reversed: cfg.tab_wheel_reversed,
            side_wanted: side_of(cfg),
            top_wanted: cfg.tabs == "top",
            top: false,
            side: None,
            side_drawn: Default::default(),
            press: None,
            last_click: None,
            tab_click: None,
            tree_follow: None,
            tree_missed: false,
            last_copy: None,
            palette: cfg.theme.palette(),
            marks: HashMap::new(),
            recording: HashSet::new(),
            layouts: Vec::new(),
            marks_known: false,
            activity: cfg.activity,
            bell: cfg.bell,
            find: None,
            find_typing: None,
            pending_wheel: None,
            server_level: 0,
            scrollback: cfg.scrollback,
            mode: Mode::Normal,
            in_paste: false,
            screen_cols: None,
            view: View::default(),
            parsers: HashMap::new(),
            message: None,
            transfer: None,
            confirms: VecDeque::new(),
            local: true,
            web_running: None,
            zones: Default::default(),
            zones_mode: Default::default(),
            tabs_drawn: Default::default(),
        }
    }

    /// The screen has this size: whether the tabs are at a side of it or
    /// on a line at the top, and how much of it is the rest's, which is
    /// what is said.
    pub fn lay(&mut self, rows: u16, cols: u16) -> (u16, u16) {
        self.side = self.side_wanted.filter(|s| cols >= s.width + BESIDE_TABS);
        self.top = self.top_wanted && rows >= UNDER_TABS;
        let inner = cols - self.side.map_or(0, |s| s.width);
        self.screen_cols = Some(inner);
        (rows - self.top as u16, inner)
    }

    /// The settings were read again: what this client has of them.
    pub fn apply_config(&mut self, cfg: &Config) {
        self.prefix = key_bytes(&cfg.prefix).unwrap_or_else(|| vec![2]);
        self.prefix_name = cfg.prefix.clone();
        self.bindings = cfg.bindings();
        self.user_keys = cfg.keys.clone();
        self.hints_on = cfg.hints;
        self.shown = cfg.hint_keys.iter().filter_map(|(name, ids)| Some((Level::named(name)?, ids.clone()))).collect();
        self.repeat = cfg.repeat.clone();
        self.mouse_on = cfg.mouse;
        self.press = None;
        self.tab_wheel_reversed = cfg.tab_wheel_reversed;
        self.activity = cfg.activity;
        self.bell = cfg.bell;
        self.palette = cfg.theme.palette();
        self.side_wanted = side_of(cfg);
        self.top_wanted = cfg.tabs == "top";
        self.scrollback = cfg.scrollback;
        // What was drawn to be clicked may be another key now.
        self.zones.borrow_mut().clear();
    }

    /// What is shown on a tab for what happened in it unseen: `!` for a
    /// bell, `+` for something printed. And for what is going on in it,
    /// seen or not: `●` while a pane of it is recorded.
    pub fn mark_of(&self, index: usize) -> Option<&'static str> {
        match self.marks.get(&index)? {
            m if m & MARK_BELL != 0 && self.activity => Some("!"),
            m if m & MARK_OUTPUT != 0 && self.activity => Some("+"),
            m if m & MARK_REC != 0 => Some("●"),
            _ => None,
        }
    }

    /// What is typed goes into every pane of the tab that is shown.
    pub fn sync_on(&self) -> bool {
        self.view.windows.iter().find(|w| w.active).is_some_and(|w| self.marks.get(&w.index).is_some_and(|m| m & MARK_SYNC != 0))
    }

    /// What this pane prints is being written down.
    pub fn recorded(&self, pane: PaneId) -> bool {
        self.recording.contains(&pane)
    }

    /// The key that now does what `default_key` does out of the box.
    fn key_for(&self, default_key: &str) -> Option<&str> {
        let cmd = self.defaults.get(default_key)?;
        match self.bindings.get_key_value(default_key) {
            Some((key, now)) if now == cmd => Some(key.as_str()),
            _ => self.bindings.iter().find(|(_, v)| *v == cmd).map(|(k, _)| k.as_str()),
        }
    }

    /// The key after the prefix that lists the keys, as it is shown.
    fn list_key(&self) -> Option<String> {
        self.bindings.iter().find(|(_, v)| matches!(command::parse_str(v), Ok(Command::ListKeys))).map(|(k, _)| pretty(k))
    }

    /// The level whose keys a mode has.
    pub fn level_of(mode: &Mode) -> Level {
        match mode {
            Mode::Normal | Mode::Prefix | Mode::Repeat => Level::Prefix,
            Mode::Prompt { .. } => Level::Prompt,
            Mode::Confirm { .. } => Level::Confirm,
            Mode::Copy(_) => Level::Copy,
            Mode::Keys { .. } => Level::Keys,
            Mode::Over(under) => Self::level_of(under),
            Mode::Tree { .. } => Level::Sessions,
            Mode::Welcome { .. } => Level::Welcome,
            Mode::Web(_) => Level::Web,
            Mode::Leave { .. } => Level::Leave,
            Mode::Settings(_) => Level::Settings,
            Mode::Buffers { .. } => Level::Buffers,
        }
    }

    /// Every key of a level, in the order its list shows them, each with
    /// whether the hints bar shows it.
    pub fn rows(&self, level: Level) -> Vec<Row> {
        let chosen = self.shown.get(&level);
        let ticked = |id: &str, default_on: bool| chosen.map_or(default_on, |ids| ids.iter().any(|i| i == id));
        if level == Level::Prefix {
            // Only a pane on another host has a route to save.
            let remote = self.focused().is_some_and(|p| p.state != "local");
            // What the bar says by itself: the keys that out of the box are
            // these, some of them as one hint.
            let hints: [(&[&str], &'static str, String, bool); 13] = [
                (&["c"], "", msg!("hint.new_tab"), false),
                (&["S"], "", msg!("hint.ssh"), false),
                (&["F"], "", msg!("hint.ssh_here"), false),
                (&["A"], "", msg!("hint.save_alias"), !remote),
                (&["U", "D"], " ", msg!("hint.files"), !remote),
                (&["%", "\""], " ", msg!("hint.split"), false),
                (&["Left", "Up", "Down", "Right"], "", msg!("hint.pane"), false),
                (&["n", "p"], " ", msg!("hint.next_prev"), false),
                (&["z"], "", msg!("hint.zoom"), false),
                (&["["], "", msg!("hint.copy_mode"), false),
                (&["w"], "", msg!("hint.sessions"), false),
                (&["d"], "", msg!("hint.detach"), false),
                (&["?"], "", msg!("hint.all_keys"), false),
            ];
            let mut placed: HashMap<&str, (usize, usize)> = HashMap::new();
            for (g, (keys, ..)) in hints.iter().enumerate() {
                for (i, default_key) in keys.iter().enumerate() {
                    if let Some(key) = self.key_for(default_key) {
                        placed.entry(key).or_insert((g, i));
                    }
                }
            }
            let show = |cmd: &String| match command::parse_str(cmd) {
                Ok(Command::CommandPrompt { template: Some(t), .. }) => t.replace("'%%'", "…").replace("%%", "…"),
                // A command that is typed as far as its name.
                Ok(Command::CommandPrompt { template: None, initial: Some(typed), .. }) => format!("{} …", typed.trim()),
                Ok(Command::ConfirmBefore { command, .. }) => format!("{} ?", command.join(" ")),
                Ok(Command::SaveAlias { name: None, .. }) => format!("{cmd} …"),
                _ => cmd.clone(),
            };
            return self
                .bindings
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let command = show(v);
                    let (what, command) = match describe(&command) {
                        Some(words) => (words, command),
                        None => (command, String::new()),
                    };
                    let always = matches!(command::parse_str(v), Ok(Command::ListKeys));
                    let at = placed.get(k.as_str()).copied();
                    let (sep, hint, hidden) = match at {
                        // However many keys list the keys, and whatever
                        // they are: one hint, in the bar's words for it.
                        _ if always => (" ", msg!("hint.all_keys"), false),
                        Some((g, _)) => (hints[g].1, hints[g].2.clone(), hints[g].3),
                        None => ("", what.clone(), false),
                    };
                    Row {
                        id: k.clone(),
                        parts: vec![(pretty(k), Some(Act::Bound(k.clone())))],
                        sep,
                        what,
                        hint,
                        command,
                        on: always || ticked(k, at.is_some()),
                        default_on: always || at.is_some(),
                        always,
                        // Last, where the bar keeps room for it.
                        place: if always { (usize::MAX, i) } else { at.unwrap_or((hints.len() + i, 0)) },
                        hidden,
                    }
                })
                .collect();
        }
        // Keys of a level of its own: a click is the key itself. One with
        // nothing to send is only shown.
        let arrows = "←↑↓→";
        let (up, down): (&'static [u8], &'static [u8]) = (b"\x1b[A", b"\x1b[B");
        // Where typing is text, the list of keys is behind the prefix.
        let behind = self.list_key().map(|key| format!("{} {key}", self.prefix_name));
        let all = |bare: bool| match (bare, &behind) {
            (true, _) => Some(("all_keys", vec![("?".to_string(), &b"?"[..])], "", msg!("hint.all_keys"), true)),
            (false, Some(keys)) => Some(("all_keys", vec![(keys.clone(), &b""[..])], "", msg!("hint.all_keys"), true)),
            (false, None) => None,
        };
        let row = |id: &'static str, parts: &[(&str, &'static [u8])], sep: &'static str, what: String, on: bool| {
            Some((id, parts.iter().map(|(shown, bytes)| (shown.to_string(), *bytes)).collect::<Vec<_>>(), sep, what, on))
        };
        let table = match level {
            Level::Prefix => vec![],
            Level::Copy => vec![
                row("move", &[(&format!("{arrows} hjkl"), b"")], "", msg!("hint.move"), true),
                row("page", &[("PgUp", b"\x1b[5~"), ("PgDn", b"\x1b[6~")], " ", msg!("hint.page"), false),
                row("half_page", &[("C-u", b"\x15"), ("C-d", b"\x04")], " ", msg!("hint.half_page"), false),
                row("word", &[("w", b"w"), ("b", b"b")], " ", msg!("hint.word"), true),
                row("line_ends", &[("0", b"0"), ("$", b"$")], " ", msg!("hint.line_ends"), true),
                row("first", &[("^", b"^")], "", msg!("hint.first_char"), false),
                row("top_bottom", &[("g", b"g"), ("G", b"G")], " ", msg!("hint.top_bottom"), true),
                row("select", &[("Space", b" ")], "", msg!("hint.select"), true),
                row("unselect", &[("Esc", b"\x1b")], "", msg!("hint.unselect"), false),
                row("copy", &[("Enter", b"\r")], "", msg!("hint.copy"), true),
                row("quit", &[("q", b"q")], "", msg!("hint.quit"), true),
                // Last, and so the first that a narrow screen has no room for.
                row("find", &[("/", b"/")], "", msg!("hint.find"), true),
                row("find_next", &[("n", b"n"), ("N", b"N")], " ", msg!("hint.find_next"), false),
                all(true),
            ],
            Level::Keys => vec![
                row("move", &[("↑", up), ("↓", down), (" PgUp", b"\x1b[5~"), (" PgDn", b"\x1b[6~")], "", msg!("hint.scroll"), true),
                row("ticks", &[("t", b"t")], "", msg!("hint.ticks"), true),
                row("tick", &[("Space", b" ")], "", msg!("hint.tick"), true),
                row("do", &[("Enter", b"\r")], "", msg!("hint.do"), true),
                row("close", &[("q", b"q")], "", msg!("hint.close"), true),
            ],
            // While something is typed there, or asked, the keys are for that.
            Level::Settings if matches!(&self.mode, Mode::Settings(s) if s.typing.is_some()) => vec![
                row("keep", &[("Enter", b"\r")], "", msg!("hint.settings_keep"), true),
                row("cancel", &[("Esc", b"\x1b")], "", msg!("hint.cancel"), true),
                row("clear", &[("C-u", b"\x15")], "", msg!("hint.clear"), true),
            ],
            Level::Settings if matches!(&self.mode, Mode::Settings(s) if s.leaving.is_some()) => {
                vec![row("yes", &[("y", b"y")], "", msg!("hint.settings_discard"), true), row("no", &[("n", b"n")], "", msg!("hint.cancel"), true)]
            }
            Level::Settings => vec![
                row("move", &[("↑", up), ("↓", down)], "", msg!("hint.move"), true),
                row("change", &[("Enter", b"\r")], "", msg!("hint.settings_change"), true),
                row("reset", &[("x", b"x")], "", msg!("hint.settings_reset"), true),
                row("add", &[("a", b"a")], "", msg!("hint.settings_add"), true),
                row("save", &[("s", b"s")], "", msg!("hint.settings_save"), true),
                row("file", &[("e", b"e")], "", msg!("hint.settings_file"), true),
                row("close", &[("q", b"q")], "", msg!("hint.close"), true),
                all(true),
            ],
            Level::Buffers => vec![
                row("move", &[("↑", up), ("↓", down)], "", msg!("hint.move"), true),
                row("paste", &[("Enter", b"\r")], "", msg!("hint.paste"), true),
                row("delete", &[("d", b"d")], "", msg!("hint.buffer_delete"), true),
                row("close", &[("q", b"q")], "", msg!("hint.close"), true),
                all(true),
            ],
            Level::Sessions => vec![
                row("move", &[("↑", up), ("↓", down)], "", msg!("hint.move"), true),
                row("switch", &[("Enter", b"\r")], "", msg!("hint.switch"), true),
                row("rename", &[("r", b"r")], "", msg!("hint.rename"), true),
                row("reorder", &[("K", b"K"), ("J", b"J")], " ", msg!("hint.tree_move"), true),
                row("kill", &[("x", b"x")], "", msg!("hint.tree_kill"), true),
                row("close", &[("q", b"q")], "", msg!("hint.close"), true),
                all(true),
            ],
            Level::Web => vec![
                row("start_stop", &[("s", b"s")], "", msg!("hint.web_start_stop"), true),
                row("new", &[("n", b"n")], "", msg!("hint.web_new"), true),
                row("show", &[("p", b"p")], "", msg!("hint.web_show"), true),
                row("copy", &[("y", b"y")], "", msg!("hint.copy"), true),
                row("look", &[("r", b"r")], "", msg!("hint.web_look"), false),
                row("close", &[("q", b"q")], "", msg!("hint.close"), true),
                all(true),
            ],
            Level::Leave => vec![
                row("exit", &[("x", b"x")], "", msg!("hint.leave_exit"), true),
                row("detach", &[("d", b"d")], "", msg!("hint.detach"), true),
                row("cancel", &[("Esc", b"\x1b")], "", msg!("hint.cancel"), true),
                all(true),
            ],
            Level::Welcome => vec![
                row("move", &[("↑", up), ("↓", down)], "", msg!("hint.move"), true),
                row("open", &[("Enter", b"\r")], "", msg!("hint.open"), true),
                row("type", &[("a-z", b"")], "", msg!("hint.type_host"), true),
                row("clear", &[("C-u", b"\x15")], "", msg!("hint.clear"), false),
                row("close", &[("Esc", b"\x1b")], "", msg!("hint.close"), true),
                all(false),
            ],
            Level::Prompt => vec![
                row("run", &[("Enter", b"\r")], "", msg!("hint.run"), true),
                row("cancel", &[("Esc", b"\x1b")], "", msg!("hint.cancel"), true),
                row("clear", &[("C-u", b"\x15")], "", msg!("hint.clear"), true),
                row("erase", &[("Backspace", b"\x7f")], "", msg!("hint.erase"), false),
                all(false),
            ],
            Level::Confirm => vec![
                row("yes", &[("y", b"y")], "", msg!("hint.yes"), true),
                row("no", &[(&msg!("hint.other_key"), b"n")], "", msg!("hint.no"), true),
                all(false),
            ],
        };
        table
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, (id, parts, sep, what, default_on))| Row {
                id: id.to_string(),
                parts: parts.into_iter().map(|(shown, bytes)| (shown, (!bytes.is_empty()).then(|| Act::Key(bytes.to_vec())))).collect(),
                sep,
                hint: what.clone(),
                what,
                command: String::new(),
                on: id == "all_keys" || ticked(id, default_on),
                default_on,
                always: id == "all_keys",
                place: (i, 0),
                hidden: false,
            })
            .collect()
    }

    /// What the hints bar shows: the ticked keys of the level the mode is.
    pub fn hints(&self) -> Hints {
        let arrows = "←↑↓→";
        if self.mode == Mode::Repeat {
            let mut items: Vec<Hint> = [(format!("C-{arrows}"), msg!("hint.resize")), (format!("M-{arrows}"), msg!("hint.resize_more"))]
                .into_iter()
                .filter(|(k, _)| self.repeat.iter().any(|r| r.starts_with(&k[..2])))
                .map(|(k, what)| Hint { parts: vec![(k, None)], sep: "", what })
                .collect();
            if let Some(key) = self.list_key() {
                items.push(Hint { parts: vec![(format!("{} {key}", self.prefix_name), Some(Act::Prefix))], sep: "", what: msg!("hint.all_keys") });
            }
            return Hints { lead: None, pinned: self.list_key().is_some(), items };
        }
        // Text to look for is typed as any other text is.
        let typing = self.find_typing.is_some() && self.in_copy();
        let level = if typing { Level::Prompt } else { Self::level_of(&self.mode) };
        let mut rows: Vec<Row> = self.rows(level).into_iter().filter(|r| r.on && !r.hidden && !(typing && r.id == "all_keys")).collect();
        // The keys for the ticks are for when the ticks are there.
        if let Mode::Keys { sel: None, .. } = self.mode {
            rows.retain(|r| r.id != "tick" && r.id != "do");
        }
        rows.sort_by_key(|r| r.place);
        let mut items: Vec<(usize, Hint)> = Vec::new();
        for r in rows {
            match items.last_mut() {
                Some((g, hint)) if *g == r.place.0 => hint.parts.extend(r.parts),
                _ => items.push((r.place.0, Hint { parts: r.parts, sep: r.sep, what: r.hint })),
            }
        }
        // The prefix leads where the next key is one after it.
        let lead = matches!(self.mode, Mode::Normal | Mode::Prefix | Mode::Over(_)).then(|| self.prefix_name.clone());
        // After the prefix a key is not what it says here: nothing to click.
        if matches!(self.mode, Mode::Over(_)) {
            items.iter_mut().flat_map(|(_, h)| h.parts.iter_mut()).for_each(|(_, act)| *act = None);
        }
        let pinned = items.last().is_some_and(|(_, h)| h.what == msg!("hint.all_keys"));
        Hints { lead, pinned, items: items.into_iter().map(|(_, h)| h).collect() }
    }

    /// The heading of a level's list of keys.
    pub fn keys_title(&self, level: Level) -> String {
        match level {
            Level::Prefix => msg!("keys.title", prefix = &self.prefix_name),
            Level::Copy => msg!("keys.title.copy"),
            Level::Sessions => msg!("keys.title.sessions"),
            Level::Web => msg!("keys.title.web"),
            Level::Leave => msg!("keys.title.leave"),
            Level::Keys => msg!("keys.title.keys"),
            Level::Welcome => msg!("keys.title.welcome"),
            Level::Prompt => msg!("keys.title.prompt"),
            Level::Confirm => msg!("keys.title.confirm"),
            Level::Settings => msg!("keys.title.settings"),
            Level::Buffers => msg!("keys.title.buffers"),
        }
    }

    /// The list of a level's keys, over `back`.
    fn open_keys(&mut self, level: Level, back: Mode) {
        self.mode = Mode::Keys { level, scroll: 0, sel: None, back: Box::new(back) };
    }

    /// In copy mode, or in a list of keys that was opened over it.
    fn in_copy(&self) -> bool {
        let mut mode = &self.mode;
        while let Mode::Keys { back, .. } = mode {
            mode = back;
        }
        matches!(mode, Mode::Copy(_))
    }

    /// Tick or untick an entry of a level's list: the bar follows, and the
    /// config is to be told.
    fn tick(&mut self, level: Level, i: usize, out: &mut Vec<Effect>) {
        let mut rows = self.rows(level);
        let Some(row) = rows.get_mut(i) else { return };
        if row.always {
            self.message = Some(msg!("ui.hint_always"));
            return;
        }
        row.on = !row.on;
        let ids: Vec<String> = rows.iter().filter(|r| r.on).map(|r| r.id.clone()).collect();
        // As it is by itself, it is not said.
        let ids = (!rows.iter().all(|r| r.on == r.default_on)).then_some(ids);
        match &ids {
            Some(ids) => self.shown.insert(level, ids.clone()),
            None => self.shown.remove(&level),
        };
        out.push(Effect::SaveHints { level: level.name(), ids });
    }

    /// Do what an entry of a level's list is the key for, where the list
    /// was opened from.
    fn do_row(&mut self, level: Level, i: usize, back: Mode, out: &mut Vec<Effect>) {
        let rows = self.rows(level);
        // The keys for the ticks, chosen in the list of a list's own keys
        // while that list shows none: they are what it then shows.
        let for_ticks = level == Level::Keys && rows.get(i).is_some_and(|r| r.id == "tick" || r.id == "do");
        if for_ticks && matches!(back, Mode::Keys { sel: None, .. }) {
            self.mode = back;
            return self.on_unit(b"t", out);
        }
        match rows.get(i).and_then(|r| r.parts.iter().find_map(|(_, act)| act.clone())) {
            Some(Act::Bound(key)) => {
                self.mode = Mode::Normal;
                self.bound(&key, out);
            }
            Some(Act::Key(bytes)) => {
                self.mode = back;
                self.on_unit(&bytes, out);
            }
            _ => self.mode = back,
        }
    }

    /// Something drawn that a click acts on; see `Zone`.
    pub fn zone(&self, x0: u16, x1: u16, y: u16, act: Act) {
        self.zones.borrow_mut().push(Zone { x0, x1, y, act });
    }

    /// A press on something that was drawn to be clicked: done, and true.
    /// Anything else the mouse does over such a thing is true as well, and
    /// does nothing; the wheel and a drag that began elsewhere pass on.
    fn click(&mut self, m: Mouse, out: &mut Vec<Effect>) -> bool {
        if !self.mouse_on || m.b & 64 != 0 || self.press.is_some() {
            return false;
        }
        if self.zones_mode.get() != Some(std::mem::discriminant(&self.mode)) {
            return false;
        }
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        let Some(act) = self.zones.borrow().iter().find(|z| z.y == y && x >= z.x0 && x < z.x1).map(|z| z.act.clone()) else { return false };
        if m.release || m.b & 32 != 0 || m.b & 3 != 0 {
            return true;
        }
        match act {
            Act::Key(bytes) => self.on_unit(&bytes, out),
            Act::Prefix => self.press_prefix(out),
            Act::Bound(key) => {
                self.leave_copy();
                self.mode = Mode::Normal;
                self.message = None;
                self.bound(&key, out);
            }
            Act::Pick(i) => {
                if let Mode::Tree { sel, .. } | Mode::Welcome { sel, .. } | Mode::Buffers { sel, .. } = &mut self.mode {
                    *sel = i;
                    self.on_unit(b"\r", out);
                } else if let Mode::Settings(st) = &mut self.mode {
                    // A line of the settings: it is the one chosen, and
                    // changed as Enter changes it. Not while one is typed.
                    if st.typing.is_none() && st.leaving.is_none() && i < st.lines.len() {
                        st.sel = i;
                        self.on_unit(b"\r", out);
                    }
                } else if matches!(self.mode, Mode::Keys { .. }) {
                    // An entry of the list of keys is its key.
                    if let Mode::Keys { level, back, .. } = std::mem::replace(&mut self.mode, Mode::Normal) {
                        self.do_row(level, i, *back, out);
                    }
                }
            }
            Act::Tick(i) => {
                if let Mode::Keys { level, sel: sel @ Some(_), .. } = &mut self.mode {
                    *sel = Some(i);
                    let level = *level;
                    self.tick(level, i, out);
                }
            }
        }
        true
    }

    /// How a level's list of keys is laid out on a screen `w` wide:
    /// (columns, column width, rows, width of the keys). Every entry fits
    /// whole, after the room for its tick: that room is there whether the
    /// ticks are shown or not, so that nothing moves when they come and
    /// go. What does not fit in height is reached by scrolling.
    pub fn key_layout(&self, level: Level, w: u16) -> (usize, usize, usize, usize) {
        let list = self.rows(level);
        let keys = list.iter().map(|r| r.keys().chars().count()).max().unwrap_or(1);
        let widest =
            list.iter().map(|r| r.what.chars().count() + if r.command.is_empty() { 0 } else { r.command.chars().count() + 2 }).max().unwrap_or(1);
        let colw = (keys + widest + 10).min((w as usize).max(1));
        let cols = ((w as usize) / colw).max(1);
        (cols, colw, list.len().div_ceil(cols), keys)
    }

    /// Rows of the key list a screen shows: all but the bar and a heading.
    pub fn key_page(&self) -> usize {
        (self.view.rows.saturating_sub(2) as usize).max(1)
    }

    /// Start on the welcome screen.
    pub fn welcome(&mut self) {
        self.mode = Mode::Welcome { input: String::new(), sel: 0 };
    }

    /// What the welcome screen lists for what has been typed.
    pub fn welcome_items(&self, input: &str) -> Vec<WelcomeItem> {
        let mut items = Vec::new();
        let (session, local, ssh) = (msg!("welcome.kind.session"), msg!("welcome.kind.local"), msg!("welcome.kind.ssh"));
        let alias = msg!("welcome.kind.alias");
        let layout = msg!("welcome.kind.layout");
        for s in &self.view.sessions {
            let here = s.name == self.view.session;
            items.push(WelcomeItem {
                kind: session.clone(),
                text: if here { msg!("welcome.continue", name = &s.name) } else { msg!("welcome.switch", name = &s.name) },
                note: msg!("welcome.windows", count = s.windows.len()),
                command: (!here).then(|| Command::SwitchClient(SwitchTo::Target { session: s.name.clone(), window: None })),
            });
        }
        // The session being shown comes first: Enter alone carries on.
        items.sort_by_key(|i| i.command.is_some());
        items.push(WelcomeItem {
            kind: local.clone(),
            text: msg!("welcome.new_tab"),
            note: String::new(),
            command: Some(Command::NewWindow { target: None, relative: false }),
        });
        items.push(WelcomeItem { kind: session, text: msg!("welcome.new_session"), note: String::new(), command: Some(Command::NewSession(None)) });
        let open = |host: &str, note: String| WelcomeItem {
            kind: ssh.clone(),
            text: host.to_string(),
            note,
            command: Some(Command::NewWindow { target: Some(host.to_string()), relative: false }),
        };
        items.extend(self.aliases.iter().map(|(name, route)| {
            let target = format!("{}{name}", crate::alias::MARK);
            WelcomeItem {
                kind: alias.clone(),
                text: target.clone(),
                note: route.clone(),
                command: Some(Command::NewWindow { target: Some(target), relative: false }),
            }
        }));
        // After the sessions: what was saved to be opened as one.
        if self.server_level >= LEVEL_SYNC {
            items.extend(self.layouts.iter().map(|name| WelcomeItem {
                kind: layout.clone(),
                text: name.clone(),
                note: msg!("welcome.layout"),
                command: Some(Command::LoadLayout(name.clone())),
            }));
        }
        items.extend(self.hosts.iter().map(|h| open(h, msg!("welcome.from_ssh_config"))));
        let needle = input.trim().to_lowercase();
        if !needle.is_empty() {
            // An alias is found by its route as well as by its name.
            items.retain(|i| i.text.to_lowercase().contains(&needle) || (i.kind == alias && i.note.to_lowercase().contains(&needle)));
            // Something was typed: hosts are the likelier meaning.
            items.sort_by_key(|i| i.kind != ssh && i.kind != alias);
            if !self.hosts.iter().any(|h| h == input.trim()) && !items.iter().any(|i| i.kind == alias && i.text == input.trim()) {
                items.push(open(input.trim(), msg!("welcome.as_typed")));
            }
        }
        items
    }

    pub fn focused(&self) -> Option<&PaneInfo> {
        self.view.panes.iter().find(|p| p.id == self.view.focus)
    }

    pub fn focused_screen(&self) -> Option<&vt100::Screen> {
        self.parsers.get(&self.view.focus).map(|p| p.screen())
    }

    /// The kitty keyboard flags the focused pane's program asked for.
    pub fn focused_kitty(&self) -> u8 {
        self.parsers.get(&self.view.focus).map(|p| p.callbacks().kitty.flags(p.screen().alternate_screen())).unwrap_or(0)
    }

    fn is_prefix(&self, unit: &[u8]) -> bool {
        unit == self.prefix || (unit.ends_with(b"u") && !ignorable(unit) && key_name(unit).as_deref() == Some(&self.prefix_name))
    }

    /// One key or escape sequence from the terminal.
    pub fn on_unit(&mut self, unit: &[u8], out: &mut Vec<Effect>) {
        // The outer terminal always marks what is pasted, so pasted text
        // is never read as keys: it cannot press the prefix or answer a
        // question, whatever it contains.
        if self.in_paste || unit == PASTE_START {
            let marker = if self.in_paste { unit == PASTE_END } else { true };
            self.in_paste = !(marker && unit == PASTE_END);
            // The pane gets the markers only if it asked for them.
            let wanted = !marker || self.focused_screen().is_some_and(|s| s.bracketed_paste());
            match &mut self.mode {
                Mode::Normal if wanted => forward(out, unit),
                Mode::Prompt { input, .. } | Mode::Welcome { input, .. } if !marker => {
                    input.extend(String::from_utf8_lossy(unit).chars().filter(|c| !c.is_control()));
                }
                // The prefix was pressed over a field: what is pasted is
                // still for the field.
                Mode::Over(under) if !marker => {
                    if let Mode::Prompt { input, .. } | Mode::Welcome { input, .. } = &mut **under {
                        input.extend(String::from_utf8_lossy(unit).chars().filter(|c| !c.is_control()));
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(m) = parse_mouse(unit) {
            let Some(m) = self.side_mouse(m, out) else { return };
            let plain = matches!(self.mode, Mode::Normal | Mode::Copy(_) | Mode::Repeat);
            // Let go where a list or a question is: nothing is held there.
            if m.release && !plain {
                self.press = None;
            }
            // Where the tabs are on a line at the top, that line is the
            // tabs' only, and the status line is not theirs at all.
            let (m, over) = if self.top { self.top_mouse(m) } else { (m, Over::Rest) };
            let going_on = m.release || (m.b & 32 != 0 && m.b & 64 == 0);
            let tab_held = matches!(self.press, Some(Press::Tab { .. }));
            if over == Over::Tabs {
                if plain {
                    self.mouse(m, out);
                }
            } else if self.click(m, out) {
            } else if plain && over == Over::Status && !(going_on && !tab_held) {
                // No tab is there to be pressed, turned to with the wheel
                // or moved over.
                if m.release || !going_on {
                    self.press = None;
                }
            } else if plain {
                self.mouse(m, out);
            } else if m.b & 64 != 0 && self.mouse_on {
                // The wheel in a list: as its arrow keys.
                let rows = match self.mode {
                    Mode::Tree { .. } | Mode::Welcome { .. } | Mode::Buffers { .. } => 1,
                    Mode::Keys { .. } | Mode::Settings(_) => 3,
                    _ => 0,
                };
                for _ in 0..rows {
                    self.on_unit(if m.b & 1 == 0 { b"\x1b[A" } else { b"\x1b[B" }, out);
                }
            }
            return;
        }
        // In any mode but the plain one, key releases and bare modifiers
        // (which a pane may have asked the terminal to report) mean nothing.
        if self.mode != Mode::Normal && ignorable(unit) {
            return;
        }
        self.message = None;
        // A key in a list of keys may change what it shows, or which list
        // it is: what was drawn to be clicked is not there any more, until
        // the next frame.
        if matches!(self.mode, Mode::Keys { .. }) {
            self.zones.borrow_mut().clear();
        }
        // The list of a level's keys: `?` where that is not text or an
        // answer, and where it is, the prefix first.
        let lists = match &self.mode {
            Mode::Copy(_) => self.find_typing.is_none(),
            Mode::Tree { .. } | Mode::Leave { .. } | Mode::Buffers { .. } => true,
            Mode::Web(panel) => panel.ask.is_none(),
            Mode::Keys { level, .. } => *level != Level::Keys,
            Mode::Settings(s) => s.typing.is_none() && s.leaving.is_none(),
            _ => false,
        };
        if lists && key_name(unit).as_deref() == Some("?") {
            let back = std::mem::replace(&mut self.mode, Mode::Normal);
            return self.open_keys(Self::level_of(&back), back);
        }
        if matches!(self.mode, Mode::Welcome { .. } | Mode::Prompt { .. } | Mode::Confirm { .. }) && self.is_prefix(unit) {
            let under = std::mem::replace(&mut self.mode, Mode::Normal);
            self.mode = Mode::Over(Box::new(under));
            return;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Over(under) => {
                let key = key_name(unit);
                let listing =
                    key.as_deref().and_then(|k| self.bindings.get(k)).is_some_and(|c| matches!(command::parse_str(c), Ok(Command::ListKeys)));
                match *under {
                    under if listing => self.open_keys(Self::level_of(&under), under),
                    // From the welcome screen the prefix is the prefix: the
                    // screen closes for the command that follows.
                    Mode::Welcome { .. } => {
                        if let Some(key) = key {
                            self.bound(&key, out);
                        }
                    }
                    // A prompt goes on; a prefix that is a character is
                    // typed by pressing it twice.
                    Mode::Prompt { label, mut input, template, rename } => {
                        if let Some(k) = key.as_deref().filter(|k| self.is_prefix(unit) && k.chars().count() == 1) {
                            input.push_str(k);
                        }
                        self.mode = Mode::Prompt { label, input, template, rename };
                    }
                    // Any key but `y` is a no, and so is this one.
                    under => {
                        self.mode = under;
                        self.on_unit(b"n", out);
                    }
                }
            }
            Mode::Normal => {
                if self.is_prefix(unit) {
                    // A question from the server waits here: what is being
                    // typed keeps going to the pane, and only the prefix,
                    // which no program's output can press, opens it.
                    match self.confirms.pop_front().map(|(id, question)| (id, msg!("ui.ask", question = question))) {
                        Some((id, text)) if self.fits(&text) => self.mode = Mode::Confirm { text, action: Confirming::Server(id) },
                        // Never a yes to something that cannot be read whole.
                        Some((id, _)) => self.refuse_unread(id, out),
                        None => self.mode = Mode::Prefix,
                    }
                } else {
                    forward(out, unit);
                }
            }
            Mode::Prefix => {
                if let Some(key) = key_name(unit) {
                    self.bound(&key, out);
                }
            }
            Mode::Repeat => match key_name(unit) {
                Some(key) if self.repeat.contains(&key) && self.bindings.contains_key(&key) => self.bound(&key, out),
                _ => self.on_unit(unit, out),
            },
            Mode::Prompt { label, mut input, template, rename } => match key_name(unit).as_deref() {
                // A name goes as it is typed, whatever is in it: it is
                // never read as a command.
                Some("Enter") if rename.is_some() => {
                    let name = input.trim().to_string();
                    let cmd = match rename.unwrap() {
                        Renaming::Tab { was, .. } | Renaming::Session { was, .. } if was == name => None,
                        Renaming::Tab { at: None, .. } => Some(Command::RenameWindow(name)),
                        Renaming::Tab { at: Some((session, index)), .. } => Some(Command::RenameWindowAt { session: Some(session), index, name }),
                        // A session is always called something.
                        Renaming::Session { .. } if name.is_empty() => None,
                        Renaming::Session { at: None, .. } => Some(Command::RenameSession(name)),
                        Renaming::Session { at: Some(session), .. } => Some(Command::RenameSessionAt { session, name }),
                    };
                    if let Some(cmd) = cmd {
                        self.exec(cmd, out);
                    }
                }
                Some("Enter") => {
                    if !input.is_empty() {
                        let cmd = match template {
                            Some(t) => t.replace("%%", &input),
                            None => input,
                        };
                        self.run(&cmd, out);
                    }
                }
                Some("Escape") | Some("C-c") => {}
                other => {
                    match other {
                        Some("BSpace") => {
                            input.pop();
                        }
                        Some("C-u") => input.clear(),
                        Some("Space") => input.push(' '),
                        Some(k) if k.chars().count() == 1 => input.push_str(k),
                        _ => {}
                    }
                    self.mode = Mode::Prompt { label, input, template, rename };
                }
            },
            Mode::Confirm { action, text } => {
                let yes = matches!(key_name(unit).as_deref(), Some("y") | Some("Y"));
                match action {
                    // The screen may have become narrower since it was asked.
                    Confirming::Server(id) if yes && !self.fits(&text) => self.refuse_unread(id, out),
                    Confirming::Local(cmd) if yes => match command::parse(&cmd) {
                        Ok(c) => self.exec(c, out),
                        Err(e) => self.message = Some(e.to_string()),
                    },
                    Confirming::Local(_) => {}
                    Confirming::Server(id) => out.push(Effect::Send(C2S::Confirm { id, yes })),
                }
            }
            Mode::Copy(state) => self.copy_key(state, key_name(unit).as_deref(), out),
            Mode::Settings(mut st) => {
                use crate::settings::Done;
                match st.key(key_name(unit).as_deref()) {
                    None => self.mode = Mode::Settings(st),
                    Some(Done::Close) => {}
                    // The client writes the file; the list stays.
                    Some(Done::Save) => {
                        self.mode = Mode::Settings(st);
                        out.push(Effect::SaveSettings);
                    }
                    Some(Done::File) => out.push(Effect::EditFile),
                }
            }
            Mode::Keys { level, mut scroll, sel, back } => {
                let page = self.key_page();
                let (count, per_col) = (self.rows(level).len(), self.key_layout(level, self.view.cols).2.max(1));
                let last = count.saturating_sub(1);
                let key = key_name(unit);
                match (key.as_deref(), sel) {
                    (Some("q") | Some("Escape") | Some("C-c"), _) | (Some("Enter"), None) => self.mode = *back,
                    // The ticks: there, or not. They come with one entry
                    // chosen: at a question the answer that does nothing,
                    // so that Enter alone is never a yes.
                    (Some("t"), Some(_)) => self.mode = Mode::Keys { level, scroll, sel: None, back },
                    (Some("t"), None) => {
                        let safe = match level {
                            Level::Confirm => "no",
                            Level::Leave => "cancel",
                            _ => "",
                        };
                        let sel = self.rows(level).iter().position(|r| r.id == safe).unwrap_or(scroll.min(last));
                        // The one chosen is to be on screen.
                        let row = sel % per_col;
                        let scroll = if row < scroll {
                            row
                        } else if row >= scroll + page {
                            row + 1 - page
                        } else {
                            scroll
                        };
                        self.mode = Mode::Keys { level, scroll: scroll.min(per_col.saturating_sub(page)), sel: Some(sel), back };
                    }
                    // As it is without them: the keys scroll.
                    (key, None) => {
                        match key {
                            Some("Up") | Some("k") => scroll = scroll.saturating_sub(1),
                            Some("Down") | Some("j") => scroll += 1,
                            Some("PPage") | Some("C-b") => scroll = scroll.saturating_sub(page),
                            Some("NPage") | Some("C-f") | Some("Space") => scroll += page,
                            Some("g") | Some("Home") => scroll = 0,
                            Some("G") | Some("End") => scroll = per_col,
                            _ => {}
                        }
                        self.mode = Mode::Keys { level, scroll: scroll.min(per_col.saturating_sub(page)), sel: None, back };
                    }
                    (Some("Enter"), Some(sel)) => self.do_row(level, sel, *back, out),
                    (key, Some(mut sel)) => {
                        match key {
                            Some("Up") | Some("k") => sel = sel.saturating_sub(1),
                            Some("Down") | Some("j") => sel += 1,
                            Some("Left") | Some("h") => sel = sel.checked_sub(per_col).unwrap_or(sel),
                            Some("Right") | Some("l") if sel + per_col <= last => sel += per_col,
                            // A page: the list and the one chosen both.
                            Some("PPage") | Some("C-b") => (sel, scroll) = (sel.saturating_sub(page), scroll.saturating_sub(page)),
                            Some("NPage") | Some("C-f") => (sel, scroll) = (sel + page, scroll + page),
                            Some("g") | Some("Home") => sel = 0,
                            Some("G") | Some("End") => sel = last,
                            Some("Space") | Some("x") => self.tick(level, sel, out),
                            _ => {}
                        }
                        // The one chosen stays on screen.
                        sel = sel.min(last);
                        scroll = scroll.min(per_col.saturating_sub(page));
                        let row = sel % per_col;
                        if row < scroll {
                            scroll = row;
                        } else if row >= scroll + page {
                            scroll = row + 1 - page;
                        }
                        self.mode = Mode::Keys { level, scroll: scroll.min(per_col.saturating_sub(page)), sel: Some(sel), back };
                    }
                }
            }
            Mode::Welcome { mut input, mut sel } => {
                let items = self.welcome_items(&input);
                sel = sel.min(items.len().saturating_sub(1));
                match key_name(unit).as_deref() {
                    Some("Enter") => {
                        if let Some(cmd) = items.get(sel).and_then(|i| i.command.clone()) {
                            out.push(Effect::Send(C2S::Command(cmd)));
                        }
                    }
                    Some("Escape") | Some("C-c") => {}
                    key => {
                        match key {
                            Some("Up") | Some("C-p") => sel = sel.saturating_sub(1),
                            Some("Down") | Some("C-n") | Some("Tab") => sel = (sel + 1).min(items.len().saturating_sub(1)),
                            Some("BSpace") => {
                                input.pop();
                                sel = 0;
                            }
                            Some("C-u") => {
                                input.clear();
                                sel = 0;
                            }
                            Some(k) if k.chars().count() == 1 => {
                                input.push_str(k);
                                sel = 0;
                            }
                            _ => {}
                        }
                        self.mode = Mode::Welcome { input, sel };
                    }
                }
            }
            Mode::Web(mut p) => {
                let key = key_name(unit);
                p.note = None;
                if let Some(ask) = p.ask.take() {
                    if matches!(key.as_deref(), Some("y") | Some("Y")) {
                        out.push(Effect::Web(match ask {
                            WebAsk::Exposed => WebDo::Start { exposed_ok: true },
                            WebAsk::Renew => WebDo::Renew,
                            WebAsk::Stop => WebDo::Stop,
                        }));
                    }
                    self.mode = Mode::Web(p);
                } else if !matches!(key.as_deref(), Some("q") | Some("Escape") | Some("C-c")) {
                    match (key.as_deref(), &p.standing) {
                        (Some("r"), _) => out.push(Effect::Web(WebDo::Look)),
                        (Some("s") | Some("Enter"), Some(Standing::Off { exposed: true, .. })) => p.ask = Some(WebAsk::Exposed),
                        (Some("s") | Some("Enter"), Some(Standing::Off { .. })) => out.push(Effect::Web(WebDo::Start { exposed_ok: false })),
                        (Some("s"), Some(Standing::On(r))) if r.browsers > 0 => p.ask = Some(WebAsk::Stop),
                        (Some("s"), Some(Standing::On(_))) => out.push(Effect::Web(WebDo::Stop)),
                        (Some("n"), Some(Standing::On(_))) => p.ask = Some(WebAsk::Renew),
                        (Some("p"), Some(Standing::On(_))) => p.shown = !p.shown,
                        // To the clipboard without ever being on screen.
                        (Some("y"), Some(Standing::On(r))) => {
                            out.push(Effect::Copy(r.words.clone()));
                            p.note = Some(msg!("ui.web.copied"));
                        }
                        _ => {}
                    }
                    self.mode = Mode::Web(p);
                }
            }
            Mode::Leave { command, .. } => match key_name(unit).as_deref() {
                // Straight to the server: it has been asked about.
                Some("x") | Some("X") => out.push(Effect::Send(C2S::Command(command))),
                Some("d") | Some("D") => out.push(Effect::Detach),
                _ => {}
            },
            Mode::Buffers { items, mut sel } => match key_name(unit).as_deref() {
                Some("Enter") => {
                    if let Some(it) = items.get(sel) {
                        out.push(Effect::Send(C2S::Command(Command::PasteBuffer(Some(it.id)))));
                    }
                }
                Some("q") | Some("Escape") | Some("C-c") => {}
                // The list stays, and is shown again as the server has it.
                Some("d") | Some("x") => {
                    if let Some(it) = items.get(sel) {
                        out.push(Effect::Send(C2S::Command(Command::DeleteBuffer(it.id))));
                    }
                    self.mode = Mode::Buffers { items, sel };
                }
                key => {
                    match key {
                        Some("Up") | Some("k") => sel = sel.saturating_sub(1),
                        Some("Down") | Some("j") => sel = (sel + 1).min(items.len().saturating_sub(1)),
                        _ => {}
                    }
                    self.mode = Mode::Buffers { items, sel };
                }
            },
            Mode::Tree { items, mut sel } => match key_name(unit).as_deref() {
                Some("Enter") => {
                    if let Some(it) = items.get(sel) {
                        out.push(Effect::Send(C2S::Command(Command::SwitchClient(SwitchTo::Target {
                            session: it.session.clone(),
                            window: it.window,
                        }))));
                    }
                }
                Some("q") | Some("Escape") | Some("C-c") => {}
                // Another name for the one chosen, a tab or a session.
                Some("r") => match items.get(sel) {
                    Some(it) => match it.window {
                        Some(index) => self.rename_tab(it.session.clone(), index, it.name.clone()),
                        None => {
                            let rename = Renaming::Session { at: Some(it.session.clone()), was: it.name.clone() };
                            self.mode =
                                Mode::Prompt { label: msg!("prompt.rename_session"), input: it.name.clone(), template: None, rename: Some(rename) };
                        }
                    },
                    None => self.mode = Mode::Tree { items, sel },
                },
                // The tab chosen, one place up or down; the list stays.
                Some(key @ ("K" | "J")) => {
                    if let Some(it) = items.get(sel).cloned() {
                        self.tree_move(&it, key == "K", out);
                    }
                    self.mode = Mode::Tree { items, sel };
                }
                // Close the one chosen, after a yes: a tab with its panes,
                // or a session with its tabs. It is said by name which, so
                // that the yes is for what was asked wherever this client
                // is by then; only to a server from before it knew that,
                // what is in the current session goes as it always did.
                Some("x") => match items.get(sel) {
                    Some(it) => {
                        let here = it.session == self.view.session && self.server_level < LEVEL_KILL_IN;
                        let (text, command) = match it.window {
                            Some(index) => (
                                msg!("tree.kill_tab", index = index, name = &it.name),
                                vec![
                                    "kill-window".to_string(),
                                    "-t".into(),
                                    if here { index.to_string() } else { format!("{}:{index}", it.session) },
                                ],
                            ),
                            None if here => (msg!("tree.kill_session", name = &it.name), vec!["kill-session".to_string()]),
                            None => (msg!("tree.kill_session", name = &it.name), vec!["kill-session".to_string(), "-t".into(), it.session.clone()]),
                        };
                        self.mode = Mode::Confirm { text, action: Confirming::Local(command) };
                    }
                    None => self.mode = Mode::Tree { items, sel },
                },
                key => {
                    match key {
                        Some("Up") | Some("k") => sel = sel.saturating_sub(1),
                        Some("Down") | Some("j") => sel = (sel + 1).min(items.len().saturating_sub(1)),
                        _ => {}
                    }
                    self.mode = Mode::Tree { items, sel };
                }
            },
        }
    }

    /// The sessions and their tabs, as the list of them shows them.
    fn tree_items(&self) -> Vec<TreeItem> {
        let mut items = Vec::new();
        for s in &self.view.sessions {
            items.push(TreeItem {
                session: s.name.clone(),
                window: None,
                text: msg!("tree.session", name = &s.name, count = s.windows.len()),
                name: s.name.clone(),
            });
            for (index, name) in &s.windows {
                items.push(TreeItem { session: s.name.clone(), window: Some(*index), text: format!("    {index}: {name}"), name: name.clone() });
            }
        }
        items
    }

    /// In the list of sessions and tabs, the chosen tab one place up or
    /// down: past the tab beside it, or at the end of its session, into
    /// the session before (as its last tab) or after (as its first). The
    /// list stays on it.
    fn tree_move(&mut self, it: &TreeItem, up: bool, out: &mut Vec<Effect>) {
        let Some(index) = it.window else { return };
        // One at a time: the list is not what it will be until the server
        // has shown the last one, and a move worked out from it would be
        // of the wrong tab.
        if self.tree_follow.is_some() {
            return;
        }
        if self.server_level < LEVEL_MOVE {
            self.message = Some(msg!("ui.old_server"));
            return;
        }
        let all = &self.view.sessions;
        let Some(sp) = all.iter().position(|s| s.name == it.session) else { return };
        let Some(wp) = all[sp].windows.iter().position(|(i, _)| *i == index) else { return };
        let session = Some(it.session.clone());
        let beside = if up { wp.checked_sub(1) } else { Some(wp + 1) }.and_then(|i| all[sp].windows.get(i));
        let other = if up { sp.checked_sub(1) } else { Some(sp + 1) }.and_then(|i| all.get(i));
        let (command, lands) = match (beside, other) {
            (Some((b, _)), _) => (Command::SwapWindows { session, a: index, b: *b }, (it.session.clone(), *b)),
            (None, Some(s)) => {
                let number = if up { s.windows.last().map_or(0, |(i, _)| i + 1) } else { 0 };
                (Command::MoveWindowTo { session, index, to: s.name.clone(), first: !up }, (s.name.clone(), number))
            }
            (None, None) => return,
        };
        self.tree_follow = Some(lands);
        self.tree_missed = false;
        out.push(Effect::Send(C2S::Command(command)));
    }

    /// Ask for another name for a tab, the current one or not.
    fn rename_tab(&mut self, session: String, index: usize, was: String) {
        let rename = Renaming::Tab { at: Some((session, index)), was: was.clone() };
        self.mode = Mode::Prompt { label: msg!("prompt.rename_window"), input: was, template: None, rename: Some(rename) };
    }

    /// Run the binding for `key`, if any; a repeatable one leaves the door
    /// open for another press without the prefix.
    fn bound(&mut self, key: &str, out: &mut Vec<Effect>) {
        let Some(cmd) = self.bindings.get(key).cloned() else { return };
        self.run(&cmd, out);
        if self.mode == Mode::Normal && self.repeat.iter().any(|k| k == key) {
            self.mode = Mode::Repeat;
            self.repeat_seq += 1;
        }
    }

    /// The repeat window has passed.
    pub fn end_repeat(&mut self) {
        if self.mode == Mode::Repeat {
            self.mode = Mode::Normal;
        }
    }

    /// Does a question fit on the bar whole, after its mark, on the
    /// screen it is read on?
    pub fn fits(&self, text: &str) -> bool {
        let cols = self.screen_cols.map_or(self.view.cols, |own| own.min(self.view.cols));
        text.chars().count() + 5 <= cols as usize
    }

    fn refuse_unread(&mut self, id: u64, out: &mut Vec<Effect>) {
        out.push(Effect::Send(C2S::Confirm { id, yes: false }));
        self.message = Some(msg!("ui.ask_too_long"));
    }

    /// The question waiting for an answer, as the bar announces it.
    pub fn asking(&self) -> Option<String> {
        let (_, question) = self.confirms.front()?;
        Some(msg!("ui.ask_notice", question = question, prefix = &self.prefix_name))
    }

    /// How far the copy is that was asked for with `Effect::Transfer`.
    pub fn transfer_at(&mut self, up: bool, name: &str, done: u64, total: Option<u64>) {
        let arrow = if up { "↑" } else { "↓" };
        let name: String = name.chars().filter(|c| !c.is_control()).take(24).collect();
        self.transfer = Some(match total {
            Some(t) if t > 0 => format!("{arrow} {name} {}%", done.min(t) * 100 / t),
            _ => format!("{arrow} {name} {}", crate::transfer::size(done)),
        });
    }

    /// What came of it: where the copy is now, or why there is none.
    pub fn transfer_done(&mut self, result: Result<String, String>) {
        self.transfer = None;
        self.message = Some(result.unwrap_or_else(|why| why));
    }

    /// Press the prefix, whichever key it is now.
    pub fn press_prefix(&mut self, out: &mut Vec<Effect>) {
        let prefix = self.prefix.clone();
        self.on_unit(&prefix, out);
    }

    /// Another prefix key for this client, until it detaches: the config is
    /// not touched. Sending the prefix to the pane moves to the new key, and
    /// the old one is bound again as it was.
    fn set_prefix(&mut self, name: &str) {
        let Some(bytes) = key_bytes(name) else {
            self.message = Some(msg!("config.bad_prefix", key = name));
            return;
        };
        self.prefix = bytes;
        self.prefix_name = name.to_string();
        self.bindings = crate::config::bindings_for(name, &self.user_keys);
        self.message = Some(msg!("ui.prefix_set", key = name));
    }

    pub fn run(&mut self, cmd: &str, out: &mut Vec<Effect>) {
        match command::parse_str(cmd) {
            Ok(c) => self.exec(c, out),
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    fn exec(&mut self, cmd: Command, out: &mut Vec<Effect>) {
        match cmd {
            Command::DetachClient => out.push(Effect::Detach),
            Command::CopyMode { page_up } => {
                if let Some(mut state) = self.copy_start() {
                    if page_up {
                        let page = self.focused().map(|p| p.h as isize).unwrap_or(1);
                        self.copy_move(&mut state, page);
                    }
                    self.find_typing = None;
                    self.mode = Mode::Copy(state);
                }
            }
            Command::CopySearch => {
                if let Some(state) = self.copy_start() {
                    self.find_typing = Some(String::new());
                    self.mode = Mode::Copy(state);
                }
            }
            Command::CommandPrompt { prompt, initial, template } => {
                // A prompt for a name starts with the name there is.
                let rename = match template.as_deref().map(|t| command::parse_str(&t.replace("%%", "x"))) {
                    Some(Ok(Command::RenameWindow(_))) => {
                        let was = self.view.windows.iter().find(|w| w.active).map(|w| w.name.clone()).unwrap_or_default();
                        Some(Renaming::Tab { at: None, was })
                    }
                    Some(Ok(Command::RenameSession(_))) => Some(Renaming::Session { at: None, was: self.view.session.clone() }),
                    _ => None,
                };
                let input = match (&rename, initial) {
                    (_, Some(typed)) => typed,
                    (Some(Renaming::Tab { was, .. } | Renaming::Session { was, .. }), None) => was.clone(),
                    (None, None) => String::new(),
                };
                self.mode = Mode::Prompt { label: prompt.unwrap_or_else(|| ":".into()), input, template, rename }
            }
            Command::ConfirmBefore { prompt, command } => {
                let text = prompt.unwrap_or_else(|| msg!("ui.confirm", command = command.join(" ")));
                self.mode = Mode::Confirm { text, action: Confirming::Local(command) };
            }
            Command::ListKeys => self.open_keys(Level::Prefix, Mode::Normal),
            // A name is offered, to keep or to change, before anything is
            // saved.
            Command::SaveAlias { name: None, force } => {
                self.mode = Mode::Prompt {
                    label: msg!("prompt.alias"),
                    input: crate::alias::suggest(),
                    template: Some(if force { "save-alias -f '%%'" } else { "save-alias '%%'" }.into()),
                    rename: None,
                }
            }
            Command::ChooseTree => {
                let items = self.tree_items();
                // On the current tab.
                let current = self.view.windows.iter().find(|w| w.active).map(|w| w.index);
                let sel = items.iter().position(|it| it.session == self.view.session && it.window == current).unwrap_or(0);
                self.tree_follow = None;
                self.mode = Mode::Tree { items, sel };
            }
            Command::SendPrefix => {
                // In the encoding the pane's program asked its terminal for.
                let bytes = match self.focused_kitty() {
                    0 => self.prefix.clone(),
                    _ => kitty_bytes(&self.prefix_name).unwrap_or_else(|| self.prefix.clone()),
                };
                forward(out, &bytes);
            }
            Command::DisplayMessage(m) => self.message = Some(m),
            Command::SetOption { name, value } if name == "mouse" => {
                self.mouse_on = value.unwrap_or(!self.mouse_on);
                self.press = None;
                self.message = Some(if self.mouse_on { msg!("ui.mouse_on") } else { msg!("ui.mouse_off") });
            }
            Command::SetOption { name, value } if name == "tab-wheel-reversed" => {
                self.tab_wheel_reversed = value.unwrap_or(!self.tab_wheel_reversed);
                self.message = Some(if self.tab_wheel_reversed { msg!("ui.tab_wheel_reversed") } else { msg!("ui.tab_wheel_plain") });
            }
            Command::Transfer { up, recursive, force, from, to } => {
                // Between this machine and itself there is `cp`.
                if self.focused().is_none_or(|p| p.state == "local") {
                    self.message = Some(msg!("ui.transfer.local"));
                } else if self.transfer.is_some() {
                    self.message = Some(msg!("ui.transfer.busy"));
                } else {
                    self.transfer = Some(if up { "↑".into() } else { "↓".into() });
                    out.push(Effect::Transfer(Xfer { pane: self.view.focus, up, recursive, force, from, to }));
                }
            }
            Command::SetPrefix(Some(key)) => self.set_prefix(&key),
            Command::SetPrefix(None) => self.message = Some(msg!("ui.prefix_is", key = &self.prefix_name)),
            Command::Web(_) if !self.local => self.message = Some(msg!("ui.web.not_local")),
            Command::Web(None) => {
                self.mode = Mode::Web(WebPanel::default());
                out.push(Effect::Web(WebDo::Look));
            }
            Command::Web(Some(op)) => out.push(Effect::Web(match op {
                // Where other machines can reach it, only from the panel,
                // which asks.
                WebOp::Start => WebDo::Start { exposed_ok: false },
                WebOp::Stop => WebDo::Stop,
                WebOp::NewPassphrase => WebDo::Renew,
            })),
            // A server from before it knew the request would hang up on it.
            Command::KillWindowAt(_) if self.server_level < LEVEL_KILL_AT => self.message = Some(msg!("ui.old_server")),
            Command::RenameWindowAt { .. } | Command::RenameSessionAt { .. } if self.server_level < LEVEL_RENAME_AT => {
                self.message = Some(msg!("ui.old_server"))
            }
            Command::KillSessionAt(_) | Command::KillWindowIn { .. } if self.server_level < LEVEL_KILL_IN => {
                self.message = Some(msg!("ui.old_server"))
            }
            Command::RestartServer if self.server_level < LEVEL_RESTART => self.message = Some(msg!("ui.old_server_restart")),
            Command::RenumberWindows { .. } if self.server_level < LEVEL_RENUMBER => self.message = Some(msg!("ui.old_server")),
            Command::SyncPanes(_)
            | Command::SaveLayout(_)
            | Command::LoadLayout(_)
            | Command::PasteBuffer(_)
            | Command::ChooseBuffer
            | Command::DeleteBuffer(_)
            | Command::Record { .. }
                if self.server_level < LEVEL_SYNC =>
            {
                self.message = Some(msg!("ui.old_server"))
            }
            // The settings are read again by a server that knows how.
            Command::EditConfig { .. } | Command::ReloadConfig | Command::LoadConfig(_) if self.server_level < LEVEL_CONFIG => {
                self.message = Some(msg!("ui.old_server"))
            }
            Command::EditConfig { file: false } => out.push(Effect::OpenSettings),
            Command::EditConfig { file: true } => out.push(Effect::EditFile),
            // Where the file is, is for the client to say: the path is
            // as its user typed it.
            Command::LoadConfig(path) => out.push(Effect::LoadConfig(path)),
            Command::SwapWindows { .. } | Command::MoveWindowTo { .. } | Command::ShiftWindow { .. } if self.server_level < LEVEL_MOVE => {
                self.message = Some(msg!("ui.old_server"))
            }
            // The current tab and the one beside it change places.
            Command::ShiftWindow { left } => {
                let tabs = &self.view.windows;
                let other =
                    tabs.iter().position(|w| w.active).and_then(|at| if left { at.checked_sub(1) } else { Some(at + 1) }).and_then(|i| tabs.get(i));
                if let (Some(a), Some(b)) = (tabs.iter().find(|w| w.active), other) {
                    out.push(Effect::Send(C2S::Command(Command::SwapWindows { session: Some(self.view.session.clone()), a: a.index, b: b.index })));
                }
            }
            c if self.web_running.is_some() && self.ends_server(&c) => {
                self.mode = Mode::Leave { addr: self.web_running.clone().unwrap_or_default(), command: c };
            }
            other => out.push(Effect::Send(C2S::Command(other))),
        }
    }

    /// Would this leave the server with nothing to keep it going? Judged
    /// from what this client sees; a zoomed tab shows one pane of perhaps
    /// several, and counts as its last.
    fn ends_server(&self, cmd: &Command) -> bool {
        let one_session = self.view.sessions.len() <= 1;
        let one_window = one_session && self.view.windows.len() <= 1;
        match cmd {
            Command::KillServer => true,
            Command::KillSession | Command::KillSessionAt(_) => one_session,
            Command::KillWindow | Command::KillWindowAt(_) | Command::KillWindowIn { .. } => one_window,
            Command::KillPane => one_window && self.view.panes.len() <= 1,
            _ => false,
        }
    }

    /// What came of something asked with `Effect::Web`: how `peermux web`
    /// stands now, or why it could not be done.
    pub fn web_result(&mut self, did: WebDo, result: Result<Standing, String>) {
        if let Ok(standing) = &result {
            self.web_running = match standing {
                Standing::On(r) if r.background => Some(r.addr.clone()),
                _ => None,
            };
        }
        match (&mut self.mode, result) {
            (Mode::Web(p), Ok(standing)) => {
                if matches!(standing, Standing::Off { .. }) {
                    p.shown = false;
                }
                p.standing = Some(standing);
            }
            (Mode::Web(p), Err(why)) => p.note = Some(why),
            (_, _) if did == WebDo::Look => {}
            (_, Ok(Standing::On(r))) => self.message = Some(msg!("ui.web.is_on", link = format!("http://{}/", r.addr))),
            (_, Ok(Standing::Off { .. })) => self.message = Some(msg!("ui.web.is_off")),
            (_, Err(why)) => self.message = Some(why),
        }
    }

    /// The client should look again now and then: the panel is open, or
    /// there is a web server whose end would matter.
    pub fn web_watch(&self) -> Option<bool> {
        match self.mode {
            Mode::Web(_) => Some(true),
            _ if self.web_running.is_some() => Some(false),
            _ => None,
        }
    }

    // ---- copy mode ---------------------------------------------------------

    fn copy_start(&self) -> Option<CopyState> {
        let s = self.focused_screen()?;
        let (r, c) = s.cursor_position();
        Some(CopyState { row: s.scrollback_len() - s.scrollback() + r as usize, col: c, sel: None })
    }

    /// (history length, first visible row, height, width) of the focused pane.
    fn copy_geom(&self) -> (usize, usize, usize, u16) {
        match self.focused_screen() {
            Some(s) => {
                let (h, w) = s.size();
                (s.scrollback_len(), s.scrollback_len() - s.scrollback(), h.get() as usize, w.get())
            }
            None => (0, 0, 1, 1),
        }
    }

    fn set_scroll(&mut self, off: usize) {
        if let Some(p) = self.parsers.get_mut(&self.view.focus) {
            p.screen_mut().set_scrollback(off);
        }
    }

    /// Move the cursor `up` rows (negative: down), scrolling to keep it in view.
    fn copy_move(&mut self, st: &mut CopyState, up: isize) {
        let (len, top, h, _) = self.copy_geom();
        st.row = (st.row as isize).saturating_sub(up).clamp(0, (len + h - 1) as isize) as usize;
        if st.row < top {
            self.set_scroll(len - st.row);
        } else if st.row >= top + h {
            self.set_scroll(len.saturating_sub(st.row + 1 - h));
        }
    }

    /// Scroll the view `up` rows, dragging the cursor along if it leaves.
    fn copy_scroll(&mut self, st: &mut CopyState, up: isize) {
        let (len, top, h, _) = self.copy_geom();
        let off = ((len - top) as isize + up).clamp(0, len as isize) as usize;
        self.set_scroll(off);
        st.row = st.row.clamp(len - off, len - off + h - 1);
    }

    /// The cursor's row as cell texts.
    fn copy_row(&self, st: &CopyState) -> Vec<String> {
        let (_, top, _, w) = self.copy_geom();
        match self.focused_screen() {
            Some(s) => (0..w).map(|c| cell_text(s, (st.row - top) as u16, c).to_string()).collect(),
            None => vec![],
        }
    }

    /// A row of the focused pane's history and screen, brought into view
    /// to be read.
    fn at_row<R>(&mut self, row: usize, read: impl FnOnce(&vt100::Screen, u16) -> R) -> Option<R> {
        let len = self.copy_geom().0;
        let p = self.parsers.get_mut(&self.view.focus)?;
        let off = len.saturating_sub(row).min(len);
        p.screen_mut().set_scrollback(off);
        Some(read(p.screen(), (row - (len - off)) as u16))
    }

    /// The first row of the line that `row` is of: a row that ran on into
    /// the next is one line with it.
    fn line_start(&mut self, mut row: usize) -> usize {
        while row > 0 && self.at_row(row - 1, |s, r| s.row_wrapped(r)) == Some(true) {
            row -= 1;
        }
        row
    }

    /// The line that starts at `row`: each character and the row and
    /// column it is at; and the row after it.
    fn line_from(&mut self, mut row: usize, total: usize) -> (Text<(usize, u16)>, usize) {
        let w = self.copy_geom().3;
        let mut line = Text::default();
        while row < total {
            let wrapped = self.at_row(row, |s, r| {
                for col in 0..w {
                    line.push(cell_text(s, r, col), (row, col));
                }
                s.row_wrapped(r)
            });
            row += 1;
            if wrapped != Some(true) {
                break;
            }
        }
        (line, row)
    }

    /// Go to where the text last looked for is next: up from the cursor,
    /// or down from it. A line at a time, and no further than it is.
    fn find_go(&mut self, st: &mut CopyState, down: bool) {
        let Some(text) = self.find.clone() else {
            self.message = Some(msg!("ui.find_nothing"));
            return;
        };
        let (len, top, h, _) = self.copy_geom();
        let (total, here) = (len + h, (st.row, st.col));
        let first = self.line_start(st.row.min(total - 1));
        // From the cursor's line that way, and round to it again.
        let (mut at, mut round, mut found) = (first, false, None);
        loop {
            let (line, end) = self.line_from(at, total);
            let hits = find_in(std::slice::from_ref(&line), &text);
            let hit = match (down, !round && at == first) {
                (true, true) => hits.iter().find(|(a, _)| *a > here),
                (false, true) => hits.iter().rev().find(|(a, _)| *a < here),
                (true, false) => hits.first(),
                (false, false) => hits.last(),
            };
            if let Some(hit) = hit {
                found = Some(hit.0);
                break;
            }
            if round && at == first {
                break;
            }
            if down {
                at = end;
                if at >= total {
                    (at, round) = (0, true);
                }
            } else if at == 0 {
                (at, round) = (self.line_start(total - 1), true);
            } else {
                at = self.line_start(at - 1);
            }
        }
        self.set_scroll(len - top);
        let Some(to) = found else {
            self.message = Some(msg!("ui.find_none", text = text));
            return;
        };
        if round {
            self.message = Some(if down { msg!("ui.find_from_top") } else { msg!("ui.find_from_bottom") });
        }
        (st.row, st.col) = to;
        // Into view, with some of what is around it.
        if st.row < top || st.row >= top + h {
            self.set_scroll(len.saturating_sub(st.row.saturating_sub(h / 2)).min(len));
        }
    }

    fn copy_key(&mut self, mut st: CopyState, key: Option<&str>, out: &mut Vec<Effect>) {
        // Text to look for is being typed: every key is part of that.
        if let Some(mut text) = self.find_typing.take() {
            match key {
                Some("Enter") => {
                    // Nothing typed: what was looked for last.
                    if !text.is_empty() {
                        self.find = Some(text);
                    }
                    self.find_go(&mut st, false);
                }
                Some("Escape") | Some("C-c") => {}
                // Taking away more than there is gives it up.
                Some("BSpace") if text.is_empty() => {}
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
                    self.find_typing = Some(text);
                }
            }
            self.mode = Mode::Copy(st);
            return;
        }
        let (_, _, h, w) = self.copy_geom();
        let page = h as isize;
        let blank = |s: &String| s.trim().is_empty();
        let mut stay = true;
        match key {
            Some("Up") | Some("k") => self.copy_move(&mut st, 1),
            Some("Down") | Some("j") => self.copy_move(&mut st, -1),
            Some("PPage") | Some("C-b") => self.copy_move(&mut st, page),
            Some("NPage") | Some("C-f") => self.copy_move(&mut st, -page),
            Some("C-u") => self.copy_move(&mut st, page / 2),
            Some("C-d") => self.copy_move(&mut st, -page / 2),
            Some("g") => self.copy_move(&mut st, isize::MAX / 2),
            Some("G") => self.copy_move(&mut st, isize::MIN / 2),
            Some("Left") | Some("h") => st.col = st.col.saturating_sub(1),
            Some("Right") | Some("l") => st.col = (st.col + 1).min(w - 1),
            Some("0") | Some("Home") => st.col = 0,
            Some("$") | Some("End") => st.col = self.copy_row(&st).iter().rposition(|c| !blank(c)).unwrap_or(0) as u16,
            Some("^") => st.col = self.copy_row(&st).iter().position(|c| !blank(c)).unwrap_or(0) as u16,
            Some("w") => {
                let row = self.copy_row(&st);
                let mut c = st.col as usize;
                while c < row.len() && !blank(&row[c]) {
                    c += 1;
                }
                while c < row.len() && blank(&row[c]) {
                    c += 1;
                }
                if c < row.len() {
                    st.col = c as u16;
                }
            }
            Some("b") => {
                let row = self.copy_row(&st);
                let mut c = st.col as usize;
                while c > 0 && blank(&row[c - 1]) {
                    c -= 1;
                }
                while c > 0 && !blank(&row[c - 1]) {
                    c -= 1;
                }
                st.col = c as u16;
            }
            Some("Space") | Some("v") => st.sel = if st.sel.is_some() { None } else { Some((st.row, st.col)) },
            Some("Escape") if st.sel.is_some() => st.sel = None,
            Some("/") => self.find_typing = Some(String::new()),
            Some("n") => self.find_go(&mut st, false),
            Some("N") => self.find_go(&mut st, true),
            Some("Enter") | Some("y") => {
                if st.sel.is_some() {
                    let text = self.copy_text(&st);
                    self.message = Some(msg!("ui.copied", count = text.chars().count()));
                    self.last_copy = Some(text.clone());
                    // The server keeps it too, to be pasted again.
                    if self.server_level >= LEVEL_SYNC && text.len() <= 1 << 20 {
                        out.push(Effect::Send(C2S::Copied(text.clone())));
                    }
                    out.push(Effect::Copy(text));
                }
                stay = false;
            }
            Some("q") | Some("Escape") | Some("C-c") => stay = false,
            _ => {}
        }
        if stay {
            self.mode = Mode::Copy(st);
        } else {
            self.set_scroll(0);
        }
    }

    /// The selection's ends in reading order.
    pub fn copy_range(st: &CopyState) -> Option<((usize, u16), (usize, u16))> {
        let a = st.sel?;
        let b = (st.row, st.col);
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    fn copy_text(&mut self, st: &CopyState) -> String {
        let Some((start, end)) = Self::copy_range(st) else { return String::new() };
        let (len, top, h, w) = self.copy_geom();
        let mut text = String::new();
        let Some(p) = self.parsers.get_mut(&self.view.focus) else { return text };
        for row in start.0..=end.0 {
            // Bring the row into view to read it.
            let off = len.saturating_sub(row).min(len);
            p.screen_mut().set_scrollback(off);
            let s = p.screen();
            let vrow = (row - (len - off)) as u16;
            let (c0, c1) = (if row == start.0 { start.1 } else { 0 }, if row == end.0 { end.1 } else { w - 1 });
            let line: String = (c0..=c1).map(|c| cell_text(s, vrow, c)).collect();
            let wrapped = c1 == w - 1 && s.row_wrapped(vrow);
            if wrapped {
                text.push_str(&line);
            } else {
                text.push_str(line.trim_end());
                if row != end.0 {
                    text.push('\n');
                }
            }
        }
        let _ = h;
        p.screen_mut().set_scrollback(len - top);
        text
    }

    // ---- mouse ---------------------------------------------------------------

    fn leave_copy(&mut self) {
        if matches!(self.mode, Mode::Copy(_)) {
            self.find_typing = None;
            self.set_scroll(0);
        }
        self.mode = Mode::Normal;
    }

    /// Input for a pane on screen: the focused one as keys are, another by
    /// name, which only a server that knows the request is sent.
    fn input_to(&self, pane: PaneId, bytes: &[u8], out: &mut Vec<Effect>) {
        // Not as keys where keys go into every pane of the tab: what the
        // mouse does is for the pane it is over.
        if pane == self.view.focus && !(self.sync_on() && self.server_level >= LEVEL_SYNC) {
            forward(out, bytes);
        } else if self.server_level >= LEVEL_MOUSE {
            out.push(Effect::Send(C2S::InputTo { pane, data: bytes.to_vec() }));
        }
    }

    /// A mouse report as the program in pane `p` asked to get it: in pane
    /// coordinates and its own encoding. Nothing if it did not ask; empty
    /// for a report it did not ask for or that its encoding cannot carry.
    fn report(&self, p: &PaneInfo, m: Mouse, x: u16, y: u16) -> Option<Vec<u8>> {
        let screen = self.parsers.get(&p.id)?.screen();
        let mode = screen.mouse_protocol_mode();
        if mode == MouseProtocolMode::None {
            return None;
        }
        // The outer terminal reports motion for peermux's own dragging.
        let motion = m.b & 32 != 0 && m.b & 64 == 0;
        if motion && matches!(mode, MouseProtocolMode::Press | MouseProtocolMode::PressRelease) {
            return Some(vec![]);
        }
        let (lx, ly) = (x - p.x + 1, y - p.y + 1);
        Some(match screen.mouse_protocol_encoding() {
            MouseProtocolEncoding::Sgr => format!("\x1b[<{};{};{}{}", m.b, lx, ly, if m.release { 'm' } else { 'M' }).into_bytes(),
            _ if lx > 223 || ly > 223 || m.b > 223 => vec![],
            _ => {
                let b = if m.release { (m.b & !3) | 3 } else { m.b };
                vec![0x1b, b'[', b'M', 32 + b as u8, 32 + lx as u8, 32 + ly as u8]
            }
        })
    }

    /// The outer terminal reports in SGR form with screen coordinates. The
    /// focused pane's program gets the mouse if it asked for it. Otherwise,
    /// with `mouse` on: a press focuses, a drag selects or moves the line
    /// between panes, the wheel scrolls what is under it, the middle
    /// button pastes, and the bar takes clicks.
    fn mouse(&mut self, m: Mouse, out: &mut Vec<Effect>) {
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        let (wheel, motion) = (m.b & 64 != 0, m.b & 32 != 0);
        let under = self.view.panes.iter().find(|p| x >= p.x && x < p.x + p.w && y >= p.y && y < p.y + p.h).cloned();
        if self.press.is_none()
            && !matches!(self.mode, Mode::Copy(_))
            && let Some(p) = under.as_ref().filter(|p| p.id == self.view.focus)
            && let Some(bytes) = self.report(p, m, x, y)
        {
            if !bytes.is_empty() {
                self.input_to(p.id, &bytes, out);
            }
            return;
        }
        if !self.mouse_on {
            return;
        }
        if wheel {
            return self.wheel(m, x, y, under, out);
        }
        if m.release {
            return self.released(x, y);
        }
        if motion {
            return self.dragged(x, y, out);
        }
        // A button went down: as a key, it ends what the bar was saying.
        self.message = None;
        self.press = None;
        self.pending_wheel = None;
        match m.b & 3 {
            0 => self.pressed(x, y, under, out),
            1 => self.middle(under, out),
            // The right button brings the pane under it forward, for
            // whoever shows a menu for it; no more than that here.
            2 => {
                if let Some(p) = under.filter(|p| p.id != self.view.focus) {
                    self.leave_copy();
                    out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
                }
            }
            _ => {}
        }
    }

    /// A mouse report where the tabs are at a side: what of it is for
    /// that column is done here; the rest goes on as if the column were
    /// not there.
    fn side_mouse(&mut self, mut m: Mouse, out: &mut Vec<Effect>) -> Option<Mouse> {
        let Some(side) = self.side else { return Some(m) };
        let inner = self.screen_cols.unwrap_or(self.view.cols);
        let (x, y) = (m.x.wrapping_sub(1), m.y.wrapping_sub(1));
        let (on_side, beside) = if side.left { (x < side.width, x.saturating_sub(side.width)) } else { (x >= inner, x.min(inner.saturating_sub(1))) };
        // A tab that is held stays the column's wherever the pointer goes,
        // and anything else that is held goes on at the nearest column,
        // until the button is let go. A press or the wheel is for what
        // is under it, whatever was held and never let go.
        let tab_held = matches!(self.press, Some(Press::Tab { .. }));
        let going_on = m.release || (m.b & 32 != 0 && m.b & 64 == 0);
        let mine = if going_on { tab_held || on_side && self.press.is_none() } else { on_side };
        if !mine {
            m.x = beside + 1;
            return Some(m);
        }
        if m.release {
            self.press = None;
            return None;
        }
        if !self.mouse_on || !matches!(self.mode, Mode::Normal | Mode::Copy(_) | Mode::Repeat) {
            return None;
        }
        let at = if on_side { self.side_drawn.borrow().get(y as usize).copied().flatten() } else { None };
        if m.b & 64 != 0 {
            // The wheel: as over the tabs on the status line.
            let before = match m.b & 3 {
                0 => !self.tab_wheel_reversed,
                1 => self.tab_wheel_reversed,
                _ => return None,
            };
            out.push(Effect::Send(C2S::Command(if before { Command::PreviousWindow } else { Command::NextWindow })));
        } else if m.b & 32 != 0 {
            // Held and moved over another tab: they change places. One
            // change at a time, as on the status line.
            if let (Some(Press::Tab { index, sent: false }), Some(over)) = (self.press, at)
                && over != index
                && self.server_level >= LEVEL_MOVE
            {
                self.tab_click = None;
                self.press = Some(Press::Tab { index: over, sent: true });
                out.push(Effect::Send(C2S::Command(Command::SwapWindows { session: Some(self.view.session.clone()), a: index, b: over })));
            }
        } else {
            self.message = None;
            self.press = None;
            self.pending_wheel = None;
            match (m.b & 3, at) {
                (0, Some(index)) => self.tab_pressed(index, out),
                // The session's name, at the top: the sessions and their tabs.
                (0, None) if y == 0 => {
                    self.leave_copy();
                    self.exec(Command::ChooseTree, out);
                }
                _ => {}
            }
        }
        None
    }

    /// A mouse report where the tabs are on a line at the top, as one
    /// for the screen without that line, and what it is over. On that
    /// line it is given the place the status line has, where the tabs
    /// are looked for.
    fn top_mouse(&self, mut m: Mouse) -> (Mouse, Over) {
        let tab_held = matches!(self.press, Some(Press::Tab { .. }));
        let going_on = m.release || (m.b & 32 != 0 && m.b & 64 == 0);
        let bar = self.view.rows;
        if m.y <= 1 {
            // What is held in a pane goes on at the pane's first line.
            if going_on && self.press.is_some() && !tab_held {
                return (m, Over::Rest);
            }
            m.y = bar;
            return (m, Over::Tabs);
        }
        m.y -= 1;
        (m, if m.y == bar { Over::Status } else { Over::Rest })
    }

    /// The button went down on the tab with this number.
    fn tab_pressed(&mut self, index: usize, out: &mut Vec<Effect>) {
        let now = Instant::now();
        let twice = self.tab_click.take().is_some_and(|(i, at)| i == index && now.duration_since(at) < DOUBLE_CLICK);
        let name = self.view.windows.iter().find(|w| w.index == index).map(|w| w.name.clone());
        match name {
            // The first press went there; the second names it.
            Some(was) if twice => {
                self.leave_copy();
                self.rename_tab(self.view.session.clone(), index, was);
            }
            _ => {
                self.tab_click = Some((index, now));
                // Held and moved along the tabs, it goes along.
                self.press = Some(Press::Tab { index, sent: false });
                out.push(Effect::Send(C2S::Command(Command::SelectWindow(index))));
            }
        }
    }

    fn pressed(&mut self, x: u16, y: u16, under: Option<PaneInfo>, out: &mut Vec<Effect>) {
        if y.checked_add(1) == Some(self.view.rows) {
            let bar = self.tabs_drawn.borrow().clone().unwrap_or_else(|| tab_bar(&self.view, self.view.cols));
            if let Some(index) = bar.tabs.iter().find(|t| x >= t.x0 && x < t.x1).map(|t| t.index) {
                self.tab_pressed(index, out);
            } else if bar.before == Some(x) || bar.after == Some(x) {
                // The mark that there are more tabs that way: one on.
                out.push(Effect::Send(C2S::Command(if bar.before == Some(x) { Command::PreviousWindow } else { Command::NextWindow })));
            } else if (x as usize) < bar.session.width() {
                // The session's name: the sessions and their tabs.
                self.leave_copy();
                self.exec(Command::ChooseTree, out);
            }
            return;
        }
        let Some(p) = under else {
            // The line between panes: right of one, or below one.
            let panes = &self.view.panes;
            let right = panes.iter().find(|p| p.x + p.w == x && y >= p.y && y < p.y + p.h);
            let below = panes.iter().find(|p| p.y + p.h == y && x >= p.x && x < p.x + p.w);
            self.press = match (right, below) {
                (Some(p), _) => Some(Press::Divider { pane: p.id, horizontal: true }),
                (_, Some(p)) => Some(Press::Divider { pane: p.id, horizontal: false }),
                _ => None,
            };
            return;
        };
        let focused = p.id == self.view.focus;
        if !focused {
            self.leave_copy();
            out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
        }
        let Some(s) = self.parsers.get(&p.id).map(|q| q.screen()) else { return };
        // A program that has the mouse: the press only brought it forward.
        if s.mouse_protocol_mode() != MouseProtocolMode::None && !(focused && matches!(self.mode, Mode::Copy(_))) {
            return;
        }
        let top = s.scrollback_len() - s.scrollback();
        self.press = Some(Press::Pane { id: p.id, row: top + (y - p.y) as usize, col: x - p.x, moved: false });
    }

    fn dragged(&mut self, x: u16, y: u16, out: &mut Vec<Effect>) {
        match self.press {
            Some(Press::Divider { pane, horizontal }) => {
                if self.server_level >= LEVEL_MOUSE {
                    out.push(Effect::Send(C2S::MoveDivider { pane, horizontal, to: if horizontal { x } else { y } }));
                }
            }
            // A tab, over another: they change places, and it is the one
            // with that number then. One change at a time: the next when
            // the bar shows this one.
            Some(Press::Tab { index, sent: false }) if self.server_level >= LEVEL_MOVE && y.checked_add(1) == Some(self.view.rows) => {
                let bar = self.tabs_drawn.borrow().clone().unwrap_or_else(|| tab_bar(&self.view, self.view.cols));
                // Only where the pointer is over it still once they have:
                // else, of two tabs of different widths, the wider would
                // be under the pointer again and they would change back.
                let width = bar.tabs.iter().find(|t| t.index == index).map_or(0, |t| t.x1 - t.x0);
                let over = bar.tabs.iter().find(|t| x >= t.x0 && x < t.x1).filter(|t| t.index != index);
                if let Some(over) =
                    over.filter(|t| if t.index > index { x >= t.x1.saturating_sub(width) } else { x < t.x0.saturating_add(width) }).map(|t| t.index)
                {
                    self.tab_click = None;
                    self.press = Some(Press::Tab { index: over, sent: true });
                    out.push(Effect::Send(C2S::Command(Command::SwapWindows { session: Some(self.view.session.clone()), a: index, b: over })));
                }
            }
            // Selecting: from where the button went down to the pointer.
            // Once the pane is the focused one, if the press focused it.
            Some(Press::Pane { id, row, col, moved }) if id == self.view.focus => {
                let Some(p) = self.focused().cloned() else { return };
                let mut st = match self.mode {
                    Mode::Copy(st) if moved => st,
                    _ => CopyState { row, col, sel: Some((row, col)) },
                };
                let (_, top, h, w) = self.copy_geom();
                if y < p.y {
                    st.row = top;
                    self.copy_move(&mut st, 1);
                } else if y >= p.y + p.h {
                    st.row = top + h - 1;
                    self.copy_move(&mut st, -1);
                } else {
                    st.row = top + (y - p.y) as usize;
                }
                st.col = x.saturating_sub(p.x).min(w - 1);
                self.mode = Mode::Copy(st);
                self.press = Some(Press::Pane { id, row, col, moved: true });
            }
            _ => {}
        }
    }

    /// The button came up. After a drag the selection stands; without one
    /// it was a click: one places the copy-mode cursor, two select the
    /// word, three the line.
    fn released(&mut self, x: u16, y: u16) {
        let Some(Press::Pane { id, row, col, moved: false }) = self.press.take() else { return };
        let now = Instant::now();
        let count = match self.last_click {
            Some((cx, cy, at, n)) if (cx, cy) == (x, y) && now.duration_since(at) < DOUBLE_CLICK => n % 3 + 1,
            _ => 1,
        };
        self.last_click = Some((x, y, now, count));
        let (_, top, h, w) = self.copy_geom();
        if id != self.view.focus || row < top || row >= top + h || col >= w {
            return;
        }
        let at = CopyState { row, col, sel: None };
        match count {
            1 => {
                if matches!(self.mode, Mode::Copy(_)) {
                    self.mode = Mode::Copy(at);
                }
            }
            2 => {
                let cells = self.copy_row(&at);
                let blank = |c: usize| cells[c].trim().is_empty();
                let c = col as usize;
                if !blank(c) {
                    let start = (0..c).rev().find(|i| blank(*i)).map_or(0, |i| i + 1);
                    let end = (c..cells.len()).find(|i| blank(*i)).unwrap_or(cells.len()) - 1;
                    self.mode = Mode::Copy(CopyState { row, col: end as u16, sel: Some((row, start as u16)) });
                }
            }
            _ => self.mode = Mode::Copy(CopyState { row, col: w - 1, sel: Some((row, 0)) }),
        }
    }

    fn wheel(&mut self, m: Mouse, x: u16, y: u16, under: Option<PaneInfo>, out: &mut Vec<Effect>) {
        let up = match m.b & 3 {
            0 => true,
            1 => false,
            _ => return,
        };
        if y.checked_add(1) == Some(self.view.rows) {
            // Up is the tab before, unless the user has it the other way.
            let before = up != self.tab_wheel_reversed;
            out.push(Effect::Send(C2S::Command(if before { Command::PreviousWindow } else { Command::NextWindow })));
            return;
        }
        let Some(p) = under else { return };
        let focused = p.id == self.view.focus;
        if !(focused && matches!(self.mode, Mode::Copy(_))) {
            // To the program, if it takes the wheel: as a report if it
            // asked for the mouse, as arrow keys on the alternate screen
            // (a pager, an editor), which has no history to scroll.
            let Some(s) = self.parsers.get(&p.id).map(|q| q.screen()) else { return };
            let keys = match (self.report(&p, m, x, y), s.alternate_screen()) {
                (Some(bytes), _) => Some(bytes),
                (None, true) => Some(match (s.application_cursor(), up) {
                    (true, true) => b"\x1bOA".repeat(3),
                    (true, false) => b"\x1bOB".repeat(3),
                    (false, true) => b"\x1b[A".repeat(3),
                    (false, false) => b"\x1b[B".repeat(3),
                }),
                (None, false) => None,
            };
            if let Some(bytes) = keys {
                if !bytes.is_empty() {
                    self.input_to(p.id, &bytes, out);
                }
                return;
            }
        }
        if !focused {
            // Its history is read in copy mode, which is the focused
            // pane's: scroll once it is that.
            if up {
                self.leave_copy();
                self.pending_wheel = Some(p.id);
                out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
            }
            return;
        }
        let state = match self.mode {
            Mode::Copy(st) => Some(st),
            _ if up => self.copy_start(),
            _ => None,
        };
        if let Some(mut st) = state {
            self.copy_scroll(&mut st, if up { 3 } else { -3 });
            self.mode = Mode::Copy(st);
        }
    }

    /// The middle button: what was last copied here, into the pane under
    /// the pointer, as text and nothing else.
    fn middle(&mut self, under: Option<PaneInfo>, out: &mut Vec<Effect>) {
        let (Some(p), Some(text)) = (under, &self.last_copy) else { return };
        let Some(s) = self.parsers.get(&p.id).map(|q| q.screen()) else { return };
        if s.mouse_protocol_mode() != MouseProtocolMode::None {
            return;
        }
        let clean: String = text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).map(|c| if c == '\n' { '\r' } else { c }).collect();
        let bytes = if s.bracketed_paste() { [PASTE_START, clean.as_bytes(), PASTE_END].concat() } else { clean.into_bytes() };
        if p.id != self.view.focus {
            if self.server_level < LEVEL_MOUSE {
                return;
            }
            out.push(Effect::Send(C2S::Command(Command::SelectPane(PaneSel::Id(p.id)))));
        }
        self.leave_copy();
        self.input_to(p.id, &bytes, out);
    }

    pub fn on_server(&mut self, msg: S2C, out: &mut Vec<Effect>) {
        match msg {
            S2C::Hello { proto } => {
                self.server_level = proto;
                self.marks.clear();
                self.recording.clear();
                self.marks_known = false;
                // It would not know what this is before that.
                if proto >= LEVEL_MARKS {
                    out.push(Effect::Send(C2S::Level(SERVER_LEVEL)));
                }
            }
            S2C::Buffers(items) => {
                let sel = match &self.mode {
                    Mode::Buffers { sel, .. } => Some(*sel),
                    Mode::Normal | Mode::Prefix | Mode::Repeat => Some(0),
                    // Something else is being done by now.
                    _ => None,
                };
                if items.is_empty() {
                    if sel.is_some() {
                        self.mode = Mode::Normal;
                        self.message = Some(msg!("ui.no_buffers"));
                    }
                } else if let Some(sel) = sel {
                    self.mode = Mode::Buffers { sel: sel.min(items.len() - 1), items };
                }
            }
            S2C::Marks { tabs, panes } => {
                self.recording = panes.into_iter().filter(|(_, m)| m & MARK_REC != 0).map(|(id, _)| id).collect();
                let rang = |marks: &HashMap<usize, u8>, tab: &usize| marks.get(tab).is_some_and(|m| m & MARK_BELL != 0);
                let now: HashMap<usize, u8> = tabs.into_iter().collect();
                // Not for what rang before this client was there to hear
                // it, or in the session it was in before.
                if self.bell && self.marks_known && now.keys().any(|tab| rang(&now, tab) && !rang(&self.marks, tab)) {
                    out.push(Effect::Bell);
                }
                self.marks_known = true;
                self.marks = now;
            }
            S2C::OpenResult(_) | S2C::Sessions(_) | S2C::Tree(_) | S2C::Opened(_) | S2C::Controlled(_) | S2C::Doctor(_) => {}
            S2C::View(v) => {
                self.parsers.retain(|id, _| v.panes.iter().any(|p| p.id == *id));
                for p in &v.panes {
                    if let (Some(parser), Some(rows), Some(cols)) = (self.parsers.get_mut(&p.id), NonZeroU16::new(p.h), NonZeroU16::new(p.w))
                        && parser.screen().size() != (rows, cols)
                    {
                        parser.set_size(rows, cols);
                    }
                }
                let moved = v.focus != self.view.focus || v.session != self.view.session;
                if moved && self.in_copy() {
                    self.set_scroll(0);
                    self.find_typing = None;
                    self.mode = Mode::Normal;
                }
                if v.session != self.view.session {
                    self.marks_known = false;
                }
                self.view = v;
                // The list of sessions and tabs shows what there is now,
                // and stays on what it was on: a tab that was sent
                // elsewhere, once it is there.
                if let Mode::Tree { items, sel } = &self.mode {
                    let was = items.get(*sel).map(|it| (it.session.clone(), it.window));
                    let now = self.tree_items();
                    let find = |session: &str, window: Option<usize>| now.iter().position(|it| it.session == session && it.window == window);
                    let moved = self.tree_follow.as_ref().and_then(|(s, i)| find(s, Some(*i)));
                    // Not there after a second look: it went elsewhere
                    // (someone else changed the tabs), and is not waited for.
                    if moved.is_some() || self.tree_missed {
                        self.tree_follow = None;
                    }
                    self.tree_missed = self.tree_follow.is_some();
                    let sel = moved.or_else(|| was.and_then(|(s, w)| find(&s, w))).unwrap_or((*sel).min(now.len().saturating_sub(1)));
                    self.mode = Mode::Tree { items: now, sel };
                }
                if let Some(Press::Tab { index, .. }) = self.press {
                    self.press = Some(Press::Tab { index, sent: false });
                }
                // The wheel was turned over this pane before it had the focus.
                if self.pending_wheel == Some(self.view.focus) {
                    self.pending_wheel = None;
                    if let Some(mut st) = self.copy_start() {
                        self.copy_scroll(&mut st, 3);
                        self.mode = Mode::Copy(st);
                    }
                }
            }
            S2C::Output { pane, data } => {
                if let Some(p) = self.parsers.get_mut(&pane) {
                    p.process(&data);
                }
            }
            S2C::Snapshot { pane, rows, cols, data } => {
                self.parsers.insert(pane, mirror(rows, cols, self.scrollback, &data));
                if pane == self.view.focus && self.in_copy() {
                    self.find_typing = None;
                    self.mode = Mode::Normal;
                }
            }
            S2C::Message(m) => {
                // What was asked may not have been done: nothing to wait
                // for, and a tab being dragged may not be where it was put.
                self.tree_follow = None;
                if matches!(self.press, Some(Press::Tab { .. })) {
                    self.press = None;
                }
                self.message = Some(m)
            }
            S2C::Confirm { id, text } => {
                self.confirms.push_back((id, text));
            }
            S2C::Exit(reason) => out.push(Effect::Exit(reason)),
            S2C::Config(path) => out.push(Effect::Config(path)),
            S2C::Restart => {
                self.message = Some(msg!("ui.restarting"));
                out.push(Effect::Reattach);
            }
        }
    }
}

/// What a command of the key list does, in plain words: for the commands
/// the default keys are bound to, as the key list shows them.
fn describe(shown: &str) -> Option<String> {
    Some(match shown {
        "new-window" => msg!("keys.do.new_tab"),
        "edit-config" => msg!("keys.do.settings"),
        "new-window …" => msg!("keys.do.open_host"),
        "new-window -r …" => msg!("keys.do.open_host_here"),
        "split-window -h" => msg!("keys.do.split_h"),
        "split-window -v" => msg!("keys.do.split_v"),
        "select-pane -t :.+" => msg!("keys.do.next_pane"),
        "last-pane" => msg!("keys.do.last_pane"),
        "select-pane -U" => msg!("keys.do.pane_up"),
        "select-pane -D" => msg!("keys.do.pane_down"),
        "select-pane -L" => msg!("keys.do.pane_left"),
        "select-pane -R" => msg!("keys.do.pane_right"),
        "next-window" => msg!("keys.do.next_tab"),
        "previous-window" => msg!("keys.do.prev_tab"),
        "last-window" => msg!("keys.do.last_tab"),
        "select-window -t …" => msg!("keys.do.goto_tab"),
        "kill-pane ?" => msg!("keys.do.close_pane"),
        "kill-window ?" => msg!("keys.do.close_tab"),
        "kill-session ?" => msg!("keys.do.close_session"),
        "resize-pane -Z" => msg!("keys.do.zoom"),
        "detach-client" => msg!("keys.do.detach"),
        "copy-mode" => msg!("keys.do.copy_mode"),
        "copy-mode -u" => msg!("keys.do.page_up"),
        "copy-mode -s" => msg!("keys.do.find"),
        "paste-buffer" => msg!("keys.do.paste"),
        "choose-buffer" => msg!("keys.do.buffers"),
        "command-prompt" => msg!("keys.do.command"),
        "rename-window …" => msg!("keys.do.rename_tab"),
        "rename-session …" => msg!("keys.do.rename_session"),
        "resize-pane -U" => msg!("keys.do.resize_up"),
        "resize-pane -D" => msg!("keys.do.resize_down"),
        "resize-pane -L" => msg!("keys.do.resize_left"),
        "resize-pane -R" => msg!("keys.do.resize_right"),
        "resize-pane -U 5" => msg!("keys.do.resize_up_more"),
        "resize-pane -D 5" => msg!("keys.do.resize_down_more"),
        "resize-pane -L 5" => msg!("keys.do.resize_left_more"),
        "resize-pane -R 5" => msg!("keys.do.resize_right_more"),
        "swap-pane -U" => msg!("keys.do.swap_prev"),
        "swap-pane -D" => msg!("keys.do.swap_next"),
        "break-pane" => msg!("keys.do.break_pane"),
        "swap-window -L" => msg!("keys.do.tab_left"),
        "swap-window -R" => msg!("keys.do.tab_right"),
        "list-keys" => msg!("keys.do.list_keys"),
        "next-layout" => msg!("keys.do.next_layout"),
        "choose-tree" => msg!("keys.do.tree"),
        "switch-client -p" => msg!("keys.do.prev_session"),
        "switch-client -n" => msg!("keys.do.next_session"),
        "save-alias …" => msg!("keys.do.save_alias"),
        "send-prefix" => msg!("keys.do.send_prefix"),
        "upload …" => msg!("keys.do.upload"),
        "download …" => msg!("keys.do.download"),
        "set-option mouse" => msg!("keys.do.mouse"),
        other if other.strip_prefix("set-option prefix ").or(other.strip_prefix("set prefix ")).is_some_and(|k| !k.contains(' ')) => {
            msg!("keys.do.prefix", key = other.rsplit(' ').next().unwrap_or(""))
        }
        "web" => msg!("keys.do.web"),
        other => match (other.strip_prefix("select-window -t "), other.strip_prefix("select-layout ")) {
            (Some(n), _) if n.parse::<u32>().is_ok() => msg!("keys.do.tab", n = n),
            (_, Some(name)) => msg!("keys.do.layout", name = name),
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Dir;
    use crate::keys::Scanner;

    fn ui_with(cfg: &str) -> Ui {
        let mut ui = Ui::new(&Config::parse(cfg).unwrap());
        let mut out = vec![];
        ui.on_server(S2C::Hello { proto: SERVER_LEVEL }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 1, rows: 10, cols: 40, data: vec![] }, &mut out);
        ui.on_server(S2C::Snapshot { pane: 2, rows: 10, cols: 40, data: vec![] }, &mut out);
        ui.on_server(
            S2C::View(View {
                rows: 11,
                cols: 81,
                windows: vec![
                    WinInfo { index: 0, name: "sh".into(), active: false, last: true },
                    WinInfo { index: 1, name: "db".into(), active: true, last: false },
                ],
                panes: vec![
                    PaneInfo { id: 2, x: 0, y: 0, w: 40, h: 10, label: "local".into(), state: "local".into() },
                    PaneInfo { id: 1, x: 41, y: 0, w: 40, h: 10, label: "a›b".into(), state: "ssh".into() },
                ],
                focus: 1,
                zoomed: false,
                session: "0".into(),
                sessions: vec![
                    SessInfo { name: "0".into(), windows: vec![(0, "sh".into()), (1, "db".into())] },
                    SessInfo { name: "work".into(), windows: vec![(0, "vim".into())] },
                ],
            }),
            &mut out,
        );
        ui
    }

    fn ui() -> Ui {
        ui_with("")
    }

    fn feed(ui: &mut Ui, chunks: &[&[u8]]) -> Vec<Effect> {
        let mut out = feed_all(ui, chunks);
        // What is copied is also sent to the server to keep: looked at
        // where that is what a test is about.
        out.retain(|e| !matches!(e, Effect::Send(C2S::Copied(_))));
        out
    }

    fn feed_all(ui: &mut Ui, chunks: &[&[u8]]) -> Vec<Effect> {
        let mut s = Scanner::default();
        let mut out = vec![];
        for c in chunks {
            s.feed(c);
            while let Some(u) = s.next(false) {
                ui.on_unit(&u, &mut out);
            }
        }
        out
    }

    fn input(b: &[u8]) -> Effect {
        Effect::Send(C2S::Input(b.to_vec()))
    }

    fn cmd(c: Command) -> Effect {
        Effect::Send(C2S::Command(c))
    }

    fn output(ui: &mut Ui, pane: PaneId, data: &[u8]) {
        ui.on_server(S2C::Output { pane, data: data.to_vec() }, &mut vec![]);
    }

    #[test]
    fn everything_but_the_prefix_passes_through_verbatim() {
        let mut ui = ui();
        let raw = b"ls -la\r\x1b[A\x1bOB\x1b[1;5C\x01\x03\x1bx\xe2\x82\xac\x1b[13;2u\x1b[97;5u\x1b[98;5:3u";
        assert_eq!(feed(&mut ui, &[raw]), [input(raw)]);
    }

    #[test]
    fn prefix_once_reaches_a_command() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"a\x02c", b"b"]), [input(b"a"), cmd(Command::NewWindow { target: None, relative: false }), input(b"b")]);
        // Prefix and key split across reads, and an arrow as the key.
        assert_eq!(feed(&mut ui, &[b"\x02", b"\x1b", b"[D"]), [cmd(Command::SelectPane(PaneSel::Dir(Dir::Left)))]);
        // Unbound key after the prefix is swallowed.
        assert_eq!(feed(&mut ui, &[b"\x02Qz"]), [input(b"z")]);
    }

    #[test]
    fn prefix_twice_sends_it_literally() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02\x02x"]), [input(b"\x02x")]);
    }

    #[test]
    fn the_prefix_can_be_changed_for_this_client() {
        let mut ui = ui();
        let before = ui.bindings.clone();
        ui.run("set-option prefix", &mut vec![]);
        assert_eq!(ui.message.take().as_deref(), Some("prefix: C-b"));
        // Through the prompt, as a user does it.
        assert_eq!(feed(&mut ui, &[b"\x02:set -g prefix C-a\r"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("prefix is now C-a, for this client until it detaches"));
        assert_eq!((ui.prefix_name.as_str(), ui.hints().lead.as_deref()), ("C-a", Some("C-a")));
        // The new key is the prefix, the old one the pane's.
        assert_eq!(feed(&mut ui, &[b"\x01c", b"\x02c"]), [cmd(Command::NewWindow { target: None, relative: false }), input(b"\x02c")]);
        // Twice sends the new one, and only the new one is bound to that.
        assert_eq!(feed(&mut ui, &[b"\x01\x01x"]), [input(b"\x01x")]);
        assert_eq!((ui.bindings.get("C-a").map(String::as_str), ui.bindings.get("C-b")), (Some("send-prefix"), None));
        assert_eq!(feed(&mut ui, &[b"\x01\x02x"]), [input(b"x")]);
        // In the kitty protocol too.
        output(&mut ui, 1, b"\x1b[>1u");
        assert_eq!(feed(&mut ui, &[b"\x1b[97;5u%"]), [cmd(Command::SplitWindow { horizontal: true, target: None, relative: false })]);
        assert_eq!(feed(&mut ui, &[b"\x1b[97;5u\x01", b"\x1b[98;5u"]), [input(b"\x1b[97;5u\x1b[98;5u")]);
        output(&mut ui, 1, b"\x1b[<u");
        // A key that cannot be one is refused, and nothing changes.
        ui.run("set-option prefix Up", &mut vec![]);
        assert_eq!(ui.message.take().as_deref(), Some("unsupported prefix key \"Up\""));
        assert_eq!(ui.prefix_name, "C-a");
        // What the page's prefix key and a click on the chip press.
        let mut out = vec![];
        ui.press_prefix(&mut out);
        assert_eq!((ui.mode == Mode::Prefix, out.len()), (true, 0));
        feed(&mut ui, &[b"Q"]);
        // Back again, the keys are as they were.
        ui.run("set-option prefix C-b", &mut vec![]);
        assert_eq!(ui.bindings, before);
        assert_eq!(feed(&mut ui, &[b"\x02\x02\x01"]), [input(b"\x02\x01")]);
    }

    #[test]
    fn files_are_sent_to_and_got_from_the_focused_panes_host() {
        let mut ui = ui();
        // The key types the command's name; the path is the user's.
        assert_eq!(feed(&mut ui, &[b"\x02U"]), []);
        let Mode::Prompt { input, .. } = &ui.mode else { panic!("{:?}", ui.mode) };
        assert_eq!(input, "upload ");
        let asked = Xfer { pane: 1, up: true, recursive: false, force: false, from: "notes.txt".into(), to: None };
        assert_eq!(feed(&mut ui, &[b"notes.txt\r"]), [Effect::Transfer(asked)]);
        // How far it is shows on the bar; a name from another machine is
        // cut short and has nothing in it that moves the cursor.
        assert_eq!(ui.transfer.as_deref(), Some("↑"));
        ui.transfer_at(true, "notes.txt", 50, Some(200));
        assert_eq!(ui.transfer.as_deref(), Some("↑ notes.txt 25%"));
        ui.transfer_at(false, "a\x1b[2Jb", 3 << 20, None);
        assert_eq!(ui.transfer.as_deref(), Some("↓ a[2Jb 3.0 MiB"));
        // One at a time.
        let mut out = vec![];
        ui.run("download -r /var/log logs", &mut out);
        assert_eq!((out.len(), ui.message.take().as_deref()), (0, Some("another copy is still going: wait for it to end")));
        ui.transfer_done(Ok("copied to a›b:notes.txt (4 B)".into()));
        assert_eq!((ui.transfer.take(), ui.message.take().as_deref()), (None, Some("copied to a›b:notes.txt (4 B)")));
        feed(&mut ui, &[b"\x02D"]);
        let asked = Xfer { pane: 1, up: false, recursive: true, force: true, from: "/var/log".into(), to: Some("logs".into()) };
        assert_eq!(feed(&mut ui, &[b"-rf /var/log logs\r"]), [Effect::Transfer(asked)]);
        ui.transfer_done(Err("a›b:/var/log: no such file or directory".into()));
        assert_eq!(ui.message.take().as_deref(), Some("a›b:/var/log: no such file or directory"));
        // Not in a pane on this machine.
        ui.view.focus = 2;
        ui.run("upload notes.txt", &mut out);
        assert!(out.is_empty() && ui.transfer.is_none() && ui.message.take().is_some_and(|m| m.starts_with("this pane is on this machine")));
    }

    #[test]
    fn prefix_in_the_kitty_protocol() {
        let mut ui = ui();
        // The pane's program turned the protocol on; the terminal now sends
        // C-b as an escape sequence, with releases if asked.
        output(&mut ui, 1, b"\x1b[>3u");
        assert_eq!(ui.focused_kitty(), 3);
        // Press prefix, release prefix, a bare Shift, then `%` three ways.
        for pct in [&b"%"[..], b"\x1b[53:37;2u", b"\x1b[37u"] {
            assert_eq!(
                feed(&mut ui, &[b"\x1b[98;5u\x1b[98;5:3u\x1b[57441;2u", pct]),
                [cmd(Command::SplitWindow { horizontal: true, target: None, relative: false })]
            );
        }
        // The key's own release reaches the pane, as it asked.
        assert_eq!(feed(&mut ui, &[b"\x1b[37;1:3u"]), [input(b"\x1b[37;1:3u")]);
        // A literal prefix goes to the pane in the encoding it expects.
        assert_eq!(feed(&mut ui, &[b"\x1b[98;5u\x02"]), [input(b"\x1b[98;5u")]);
        // Other keys in that encoding are the pane's.
        assert_eq!(feed(&mut ui, &[b"\x1b[97;5u"]), [input(b"\x1b[97;5u")]);
        // Back to legacy when the program pops its flags.
        output(&mut ui, 1, b"\x1b[<u");
        assert_eq!(ui.focused_kitty(), 0);
        assert_eq!(feed(&mut ui, &[b"\x02\x02"]), [input(b"\x02")]);
    }

    #[test]
    fn paste_is_never_interpreted() {
        let mut ui = ui();
        let raw = b"\x1b[200~a\x02d\x02c\x1b[<0;1;1M\x1b[201~";
        // The pane has not asked for the markers: it gets the text alone.
        assert_eq!(feed(&mut ui, &[raw]), [input(b"a\x02d\x02c\x1b[<0;1;1M")]);
        assert_eq!(feed(&mut ui, &[b"\x02d"]), [Effect::Detach]);
        // A paste cannot open a waiting question or answer it.
        let mut out = vec![];
        ui.on_server(S2C::Confirm { id: 7, text: "open db".into() }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x1b[200~\x02y\x1b[201~"]), [input(b"\x02y")]);
        assert!(ui.asking().is_some() && ui.mode == Mode::Normal);
        feed(&mut ui, &[b"\x02"]);
        assert_eq!(feed(&mut ui, &[b"\x1b[200~y\x1b[201~"]), []);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        assert_eq!(feed(&mut ui, &[b"n"]), [Effect::Send(C2S::Confirm { id: 7, yes: false })]);
        // Text that leaves a sequence open does not swallow the end of the
        // paste: keys after it are keys again.
        for open in [&b"\x1bO"[..], b"\x1b", b"\xf0", b"\x1b\xf0", b"\x1b[1;"] {
            let paste = [&b"\x1b[200~x"[..], open, b"\x1b[201~"].concat();
            assert_eq!(feed(&mut ui, &[&paste[..], b"\x02d"]), [input(&[&b"x"[..], open].concat()), Effect::Detach], "{open:?}");
        }
        // The end marker may come in pieces.
        assert_eq!(feed(&mut ui, &[b"\x1b[200~ab\x1b[20", b"1~", b"\x02d"]), [input(b"ab"), Effect::Detach]);
        // Nor reach a command after the prefix; into a prompt it is text.
        assert_eq!(feed(&mut ui, &[b"\x02", b"\x1b[200~d\x1b[201~", b"d"]), [Effect::Detach]);
        assert_eq!(
            feed(&mut ui, &[b"\x02S", b"\x1b[200~a>\x1b[201~", b"b\r"]),
            [cmd(Command::NewWindow { target: Some("a>b".into()), relative: false })]
        );
    }

    #[test]
    fn ssh_prompt_opens_a_target() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02Sbastion>dx\x7fb\r"]), [cmd(Command::NewWindow { target: Some("bastion>db".into()), relative: false })]);
        assert_eq!(feed(&mut ui, &[b"\x02Fdb\r"]), [cmd(Command::NewWindow { target: Some("db".into()), relative: true })]);
        // Escape cancels.
        let mut s = Scanner::default();
        let mut out = vec![];
        s.feed(b"\x02Sx\x1b");
        while let Some(u) = s.next(true) {
            ui.on_unit(&u, &mut out);
        }
        assert_eq!(out, []);
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn confirmations() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02xn"]), []);
        assert_eq!(feed(&mut ui, &[b"\x02xy"]), [cmd(Command::KillPane)]);
        // A question from the server never takes the keyboard: what is
        // typed, a y included, still goes to the pane.
        let mut out = vec![];
        ui.on_server(S2C::Confirm { id: 7, text: "open db".into() }, &mut out);
        ui.on_server(S2C::Confirm { id: 8, text: "open web".into() }, &mut out);
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(ui.asking().as_deref(), Some("open db — press C-b to answer"));
        assert_eq!(feed(&mut ui, &[b"yY\r"]), [input(b"yY\r")]);
        assert_eq!(ui.mode, Mode::Normal);
        // The prefix opens it; then y allows, anything else refuses.
        feed(&mut ui, &[b"\x02"]);
        assert!(matches!(&ui.mode, Mode::Confirm { text, .. } if text == "open db — allow? (y/n)"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Send(C2S::Confirm { id: 7, yes: true })]);
        assert_eq!(ui.asking().as_deref(), Some("open web — press C-b to answer"));
        assert_eq!(feed(&mut ui, &[b"\x02x"]), [Effect::Send(C2S::Confirm { id: 8, yes: false })]);
        assert_eq!((ui.asking(), &ui.mode), (None, &Mode::Normal));
        // A question too long to read whole on this screen (81 wide) is
        // refused, never allowed.
        let long = format!("a program on bastion asks to open {}>evil", "trusted.example.com>".repeat(3));
        ui.on_server(S2C::Confirm { id: 9, text: long }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x02"]), [Effect::Send(C2S::Confirm { id: 9, yes: false })]);
        assert_eq!((&ui.mode, ui.message.as_deref()), (&Mode::Normal, Some("refused a request too long to show whole on this screen")));
        assert_eq!(feed(&mut ui, &[b"y"]), [input(b"y")]);
        // What counts is this screen, not the width the server has from
        // another client: 60 wide here, the question is 61 with its mark.
        ui.screen_cols = Some(60);
        let q = format!("a program on bastion asks to open {}", "h".repeat(7));
        ui.on_server(S2C::Confirm { id: 10, text: q.clone() }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x02"]), [Effect::Send(C2S::Confirm { id: 10, yes: false })]);
        // It fits at 61; narrowed while it is open, a y is a no.
        ui.screen_cols = Some(61);
        ui.on_server(S2C::Confirm { id: 11, text: q }, &mut out);
        assert_eq!(feed(&mut ui, &[b"\x02"]), []);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        ui.screen_cols = Some(60);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Send(C2S::Confirm { id: 11, yes: false })]);
        ui.screen_cols = None;
        // With nothing waiting the prefix is the prefix again.
        assert_eq!(feed(&mut ui, &[b"\x02c"]), [cmd(Command::NewWindow { target: None, relative: false })]);
    }

    #[test]
    fn repeatable_keys_need_the_prefix_once() {
        let mut ui = ui();
        let up = || cmd(Command::ResizePane(Dir::Up, 1));
        // C-Up three times after one prefix; then a plain key ends it and
        // goes to the pane.
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[1;5A\x1b[1;5A\x1b[1;5Ax"]), [up(), up(), up(), input(b"x")]);
        assert_eq!(ui.mode, Mode::Normal);
        // A bound but not repeatable key is the pane's, not a command.
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[1;5Ac"]), [up(), input(b"c")]);
        // The window closes by itself.
        let seq = ui.repeat_seq;
        feed(&mut ui, &[b"\x02\x1b[1;5A"]);
        assert_eq!(ui.mode, Mode::Repeat);
        assert_eq!(ui.repeat_seq, seq + 1);
        ui.end_repeat();
        assert_eq!(feed(&mut ui, &[b"\x1b[1;5A"]), [input(b"\x1b[1;5A")]);
        // Arrows that move between panes do not repeat unless configured.
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[A\x1b[A"]), [cmd(Command::SelectPane(PaneSel::Dir(Dir::Up))), input(b"\x1b[A")]);
        let mut ui = ui_with("repeat = ['Up']");
        let sel = || cmd(Command::SelectPane(PaneSel::Dir(Dir::Up)));
        assert_eq!(feed(&mut ui, &[b"\x02\x1b[A\x1b[A"]), [sel(), sel()]);
    }

    #[test]
    fn mouse_is_translated_into_the_focused_pane() {
        let mut ui = ui_with("mouse = false");
        // Not requested by the pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), []);
        // Nor does a report from nowhere on the screen do anything.
        let mut on = ui_with("");
        assert_eq!(feed(&mut on, &[b"\x1b[<0;0;0M\x1b[<64;0;0M\x1b[<32;0;0M\x1b[<0;0;0m\x1b[<1;9999;9999M"]), []);
        output(&mut ui, 1, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3M"]), [input(b"\x1b[<0;9;3M")]);
        // Outside the focused pane: dropped.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M"]), []);
        output(&mut ui, 1, b"\x1b[?1006l");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;50;3m"]), [input(&[0x1b, b'[', b'M', 35, 41, 35])]);
    }

    #[test]
    fn mouse_option_selects_and_scrolls() {
        let mut ui = ui();
        // A click in the other pane focuses it; on a window name, selects it.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        let words = |bar: &TabBar| format!("{}{}", bar.session, bar.tabs.iter().map(|t| t.text.as_str()).collect::<String>());
        assert_eq!(words(&tab_bar(&ui.view, 100)), " 0 ·0 sh ▸1 db ");
        // Where a tab is, in columns: a name with wide characters in it
        // takes more of them than it has characters.
        let mut wide = ui.view.clone();
        wide.windows[0].name = "日本".into();
        assert_eq!(tab_bar(&wide, 100).tabs.iter().map(|t| (t.x0, t.x1, t.index)).collect::<Vec<_>>(), [(3, 11, 0), (11, 17, 1)]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;6;11M"]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;11;11M"]), [cmd(Command::SelectWindow(1))]);
        // The session name opens the list of sessions and tabs.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;2;11M\x1b[<0;2;11m"]), []);
        assert!(matches!(ui.mode, Mode::Tree { .. }));
        feed(&mut ui, &[b"q"]);
        // The wheel on the bar goes through the tabs.
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;30;11M\x1b[<65;30;11M"]), [cmd(Command::PreviousWindow), cmd(Command::NextWindow)]);
        // Or the other way round, for who has it so; until it is set back.
        assert_eq!(feed(&mut ui, &[b"\x02:set-option tab-wheel-reversed\r"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("the wheel over the tabs: up is the next tab"));
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;30;11M\x1b[<65;30;11M"]), [cmd(Command::NextWindow), cmd(Command::PreviousWindow)]);
        assert_eq!(feed(&mut ui, &[b"\x02:set tab-wheel-reversed off\r"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("the wheel over the tabs: up is the tab before"));
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;30;11M"]), [cmd(Command::PreviousWindow)]);
        assert!(ui_with("tab_wheel_reversed = true\n").tab_wheel_reversed);
        // The wheel scrolls history in copy mode and back out of it.
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("l{i}\r\n").into_bytes()).collect();
        output(&mut ui, 1, &lines);
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;50;3M"]), []);
        assert!(matches!(ui.mode, Mode::Copy(_)));
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 3);
        feed(&mut ui, &[b"\x1b[<65;50;3M"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        // A pane that wants the mouse still gets it.
        feed(&mut ui, &[b"q"]);
        output(&mut ui, 1, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;50;3M"]), [input(b"\x1b[<64;9;3M")]);
    }

    /// Pane 1 (focused, columns 41 to 80) showing "line 41 here" to
    /// "line 49 here" and a prompt.
    fn ui_with_lines() -> Ui {
        let mut ui = ui();
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("line {i} here\r\n").into_bytes()).collect();
        output(&mut ui, 1, &lines);
        output(&mut ui, 1, b"$ ");
        ui
    }

    /// As if the last click was long ago.
    fn wait(ui: &mut Ui) {
        ui.last_click = ui.last_click.map(|(x, y, at, n)| (x, y, at - Duration::from_secs(1), n));
    }

    #[test]
    fn marks_on_tabs_that_are_not_shown() {
        let marks = || S2C::Marks { tabs: vec![(0, MARK_OUTPUT), (3, MARK_OUTPUT | MARK_BELL)], panes: vec![] };
        let mut ui = ui();
        let mut out = vec![];
        // Said only to a server that would understand.
        ui.on_server(S2C::Hello { proto: LEVEL_MARKS - 1 }, &mut out);
        assert_eq!(out, []);
        ui.on_server(S2C::Hello { proto: LEVEL_MARKS }, &mut out);
        assert_eq!(std::mem::take(&mut out), [Effect::Send(C2S::Level(SERVER_LEVEL))]);
        ui.on_server(marks(), &mut out);
        assert_eq!((ui.mark_of(0), ui.mark_of(3), ui.mark_of(1), out.len()), (Some("+"), Some("!"), None, 0));
        // Another server knows nothing of them.
        ui.on_server(S2C::Hello { proto: LEVEL_MARKS }, &mut out);
        assert_eq!(ui.mark_of(0), None);
        // By the settings: not shown, and a bell rung here, once.
        // Not one that rang before this client came.
        let mut ui = ui_with("activity = false\nbell = true\n");
        let mut out = vec![];
        ui.on_server(marks(), &mut out);
        assert_eq!((ui.mark_of(3), out.len()), (None, 0));
        ui.on_server(S2C::Marks { tabs: vec![(0, MARK_OUTPUT | MARK_BELL), (3, MARK_OUTPUT | MARK_BELL)], panes: vec![] }, &mut out);
        assert_eq!(std::mem::take(&mut out), [Effect::Bell]);
        ui.on_server(marks(), &mut out);
        ui.on_server(marks(), &mut out);
        assert_eq!(out, []);
    }

    #[test]
    fn copies_kept_are_chosen_from_a_list() {
        let buf = |id, preview: &str| BufInfo { id, chars: preview.len() as u64, preview: preview.into() };
        let mut ui = ui();
        // An older server is not asked for what it does not know.
        ui.on_server(S2C::Hello { proto: LEVEL_SYNC - 1 }, &mut vec![]);
        for keys in [&b"\x02]"[..], b"\x02=", b"\x02:sync-panes\r", b"\x02:record\r", b"\x02:save-layout a\r", b"\x02:load-layout a\r"] {
            assert_eq!(feed(&mut ui, &[keys]), [], "{keys:?}");
            assert!(ui.message.take().is_some_and(|m| m.contains("older")));
        }
        ui.on_server(S2C::Hello { proto: SERVER_LEVEL }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02]"]), [cmd(Command::PasteBuffer(None))]);
        assert_eq!(feed(&mut ui, &[b"\x02="]), [cmd(Command::ChooseBuffer)]);
        // None: said, and no list.
        ui.on_server(S2C::Buffers(vec![]), &mut vec![]);
        assert_eq!((&ui.mode, ui.message.take().as_deref()), (&Mode::Normal, Some("nothing was copied yet")));
        // The list: down, and Enter pastes the one chosen.
        let all = vec![buf(7, "newest"), buf(5, "older"), buf(2, "oldest")];
        ui.on_server(S2C::Buffers(all.clone()), &mut vec![]);
        assert_eq!(ui.mode, Mode::Buffers { items: all.clone(), sel: 0 });
        assert_eq!(Ui::level_of(&ui.mode), Level::Buffers);
        assert_eq!(feed(&mut ui, &[b"jj"]), []);
        // One is dropped: the list stays, and is the server's again.
        assert_eq!(feed(&mut ui, &[b"d"]), [cmd(Command::DeleteBuffer(2))]);
        ui.on_server(S2C::Buffers(all[..2].to_vec()), &mut vec![]);
        assert_eq!(ui.mode, Mode::Buffers { items: all[..2].to_vec(), sel: 1 });
        assert_eq!(feed(&mut ui, &[b"\r"]), [cmd(Command::PasteBuffer(Some(5)))]);
        assert_eq!(ui.mode, Mode::Normal);
        // Not over something else that is being done by then.
        feed(&mut ui, &[b"\x02:"]);
        ui.on_server(S2C::Buffers(all.clone()), &mut vec![]);
        assert!(matches!(ui.mode, Mode::Prompt { .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"\x03"]);
        // What is copied goes to the server as well as to the clipboard.
        let mut ui = ui_with_lines();
        ui.on_server(S2C::Hello { proto: SERVER_LEVEL }, &mut vec![]);
        let copied = feed_all(&mut ui, &[b"\x02[0v$y"]);
        let [Effect::Send(C2S::Copied(kept)), Effect::Copy(text)] = copied.as_slice() else { panic!("{copied:?}") };
        assert!(kept == text && !text.is_empty());
    }

    #[test]
    fn what_goes_on_in_a_tab_is_said_of_it() {
        let mut ui = ui();
        let mut out = vec![];
        ui.on_server(S2C::Hello { proto: SERVER_LEVEL }, &mut out);
        let active = ui.view.windows.iter().find(|w| w.active).map(|w| w.index).unwrap();
        assert!(!ui.sync_on() && !ui.recorded(ui.view.focus));
        ui.on_server(S2C::Marks { tabs: vec![(active, MARK_SYNC | MARK_REC), (9, MARK_REC)], panes: vec![(ui.view.focus, MARK_REC)] }, &mut out);
        assert!(ui.sync_on() && ui.recorded(ui.view.focus) && !ui.recorded(999));
        // A recording is shown on a tab whatever the settings say of
        // what was printed unseen.
        assert_eq!(ui.mark_of(9), Some("●"));
        let mut quiet = ui_with("activity = false\n");
        quiet.on_server(S2C::Marks { tabs: vec![(9, MARK_REC | MARK_OUTPUT)], panes: vec![] }, &mut out);
        assert_eq!(quiet.mark_of(9), Some("●"));
        // Gone when the server says so, and with the server.
        ui.on_server(S2C::Marks { tabs: vec![], panes: vec![] }, &mut out);
        assert!(!ui.sync_on() && !ui.recorded(ui.view.focus));
    }

    #[test]
    fn copy_mode_finds_text() {
        let at = |ui: &Ui| match &ui.mode {
            Mode::Copy(st) => (st.row, st.col),
            other => panic!("{other:?}"),
        };
        let mut ui = ui_with_lines();
        // From outside: copy mode, asking at once.
        feed(&mut ui, &[b"\x02/"]);
        assert!(matches!(ui.mode, Mode::Copy(_)) && ui.find_typing.as_deref() == Some(""), "{:?}", ui.mode);
        // Up from the cursor, and into view.
        feed(&mut ui, &[b"line 7 \r"]);
        assert_eq!((at(&ui), &ui.find_typing, ui.message.as_deref()), ((7, 0), &None, None));
        let top = ui.focused_screen().unwrap().scrollback_len() - ui.focused_screen().unwrap().scrollback();
        assert!(top <= 7 && 7 < top + 10, "{top}");
        // The only one: found again, from the other end.
        feed(&mut ui, &[b"n"]);
        assert_eq!((at(&ui), ui.message.clone()), ((7, 0), Some(msg!("ui.find_from_bottom"))));
        // The next one up, then back down; nothing typed is the same text again.
        feed(&mut ui, &[b"/here\r"]);
        assert_eq!(at(&ui), (6, 7));
        feed(&mut ui, &[b"N"]);
        assert_eq!(at(&ui), (7, 7));
        feed(&mut ui, &[b"/\r"]);
        assert_eq!(at(&ui), (6, 7));
        feed(&mut ui, &[b"N"]);
        // A capital makes capitals matter.
        feed(&mut ui, &[b"/Here\r"]);
        assert_eq!((at(&ui), ui.message.clone()), ((7, 7), Some(msg!("ui.find_none", text = "Here"))));
        feed(&mut ui, &[b"/LINE 5\x7f3\r"]);
        assert_eq!(ui.message, Some(msg!("ui.find_none", text = "LINE 3")));
        // `?` is text there, not the list of keys; giving up leaves what was looked for.
        feed(&mut ui, &[b"/?"]);
        assert_eq!(ui.find_typing.as_deref(), Some("?"));
        feed(&mut ui, &[b"\x7f\x7f"]);
        assert_eq!((&ui.find_typing, ui.find.as_deref()), (&None, Some("LINE 3")));
        feed(&mut ui, &[b"/x\x03"]);
        assert!(matches!(ui.mode, Mode::Copy(_)) && ui.find_typing.is_none());
        // A selection goes on to what is found.
        feed(&mut ui, &[b"v/line 5\r"]);
        assert_eq!(at(&ui), (5, 0));
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("line 5 here\nline 6 here\nline 7 h".into())]);

        // Over the end of a row that runs on, and after wide characters.
        let mut ui = self::ui();
        output(&mut ui, 1, format!("{}needle\r\n\u{65e5}\u{672c} abc Needle\r\n$ ", "x".repeat(38)).as_bytes());
        feed(&mut ui, &[b"\x02[/needle\r"]);
        assert_eq!(at(&ui), (2, 9));
        feed(&mut ui, &[b"n"]);
        assert_eq!(at(&ui), (0, 38));
        feed(&mut ui, &[b"/abc\r"]);
        assert_eq!(at(&ui), (2, 5));
        let lines = [ui.line_from(0, 4).0, ui.line_from(2, 4).0];
        ui.set_scroll(0);
        assert_eq!(find_in(&lines, "needle"), [((0, 38), (1, 3)), ((2, 9), (2, 14))]);
        assert_eq!(find_in(&lines, "Needle"), [((2, 9), (2, 14))]);
    }

    #[test]
    fn dragging_selects_and_keys_copy() {
        let mut ui = ui_with_lines();
        // Down on the "4" of "line 43 here": nothing yet.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;47;3M"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // Dragged to the next line: a selection, which stays on release.
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;51;4M\x1b[<0;51;4m"]), []);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 9, sel: Some((_, 5)), .. })), "{:?}", ui.mode);
        // Nothing is copied until asked.
        assert_eq!(feed(&mut ui, &[b"\r"]), [Effect::Copy("43 here\nline 44 he".into())]);
        assert_eq!(ui.mode, Mode::Normal);
        // Dragging past the bottom scrolls towards the present, a row for
        // each report; past the pane's sides the column stops at its edge.
        feed(&mut ui, &[b"\x1b[<64;50;3M\x1b[<64;50;3M"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 6);
        feed(&mut ui, &[b"\x1b[<0;47;3M\x1b[<32;10;11M"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 5);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 0, sel: Some(_), .. })));
        feed(&mut ui, &[b"\x1b[<0;10;11m", b"q"]);
        assert_eq!((ui.focused_screen().unwrap().scrollback(), &ui.mode), (0, &Mode::Normal));
    }

    #[test]
    fn clicks_place_the_cursor_and_select_words_and_lines() {
        let mut ui = ui_with_lines();
        let click: &[u8] = b"\x1b[<0;51;3M\x1b[<0;51;3m";
        // One click outside copy mode is only a click.
        assert_eq!(feed(&mut ui, &[click]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // The second on the same cell selects the word under it.
        feed(&mut ui, &[click]);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 11, sel: Some((_, 8)), .. })), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("here".into())]);
        // The third, the line.
        feed(&mut ui, &[click]);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("line 43 here".into())]);
        // Then it starts over; so it does on another cell or after a pause.
        feed(&mut ui, &[click]);
        assert_eq!(ui.mode, Mode::Normal);
        feed(&mut ui, &[b"\x1b[<0;52;3M\x1b[<0;52;3m"]);
        assert_eq!(ui.mode, Mode::Normal);
        wait(&mut ui);
        feed(&mut ui, &[b"\x1b[<0;52;3M\x1b[<0;52;3m"]);
        assert_eq!(ui.mode, Mode::Normal);
        // Between words there is nothing to select.
        wait(&mut ui);
        feed(&mut ui, &[b"\x1b[<0;49;3M\x1b[<0;49;3m\x1b[<0;49;3M\x1b[<0;49;3m"]);
        assert_eq!(ui.mode, Mode::Normal);
        // In copy mode a click puts the cursor there and drops a selection.
        wait(&mut ui);
        feed(&mut ui, &[b"\x02[v", click]);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { col: 9, sel: None, .. })), "{:?}", ui.mode);
    }

    #[test]
    fn dragging_the_line_between_panes_moves_it() {
        let mut ui = ui();
        // Column 40 is the line right of pane 2.
        let moved = |to| Effect::Send(C2S::MoveDivider { pane: 2, horizontal: true, to });
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;41;3M\x1b[<32;31;3M\x1b[<32;25;4M\x1b[<0;25;4m"]), [moved(30), moved(24)]);
        // Let go: motion means nothing any more.
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;20;4M"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // A server from before the request is not sent it.
        ui.on_server(S2C::Hello { proto: PROTO_VERSION }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;41;3M\x1b[<32;31;3M\x1b[<0;31;3m"]), []);
    }

    #[test]
    fn the_wheel_works_on_the_pane_under_it() {
        let mut ui = ui();
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("l{i}\r\n").into_bytes()).collect();
        output(&mut ui, 2, &lines);
        let to = |data: &[u8]| Effect::Send(C2S::InputTo { pane: 2, data: data.to_vec() });
        // Over the other pane: it is focused, and scrolls once it is.
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;5;3M"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        assert_eq!(ui.mode, Mode::Normal);
        let mut view = ui.view.clone();
        view.focus = 2;
        ui.on_server(S2C::View(view.clone()), &mut vec![]);
        assert!(matches!(ui.mode, Mode::Copy(_)));
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 3);
        // Down, where there is nothing below, asks for nothing.
        feed(&mut ui, &[b"q"]);
        view.focus = 1;
        ui.on_server(S2C::View(view), &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
        // A program there that asked for the mouse gets the wheel, where
        // the pointer is in its pane, without the focus moving.
        output(&mut ui, 2, b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;5;3M"]), [to(b"\x1b[<64;5;3M")]);
        // One on the alternate screen that did not: arrow keys.
        output(&mut ui, 2, b"\x1b[?1000l\x1b[?1049h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), [to(b"\x1b[B\x1b[B\x1b[B")]);
        output(&mut ui, 1, b"\x1b[?1049h\x1b[?1h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;50;3M"]), [input(b"\x1bOA\x1bOA\x1bOA")]);
        // Not to a server from before the request.
        ui.on_server(S2C::Hello { proto: PROTO_VERSION }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
    }

    #[test]
    fn the_middle_button_pastes_what_was_copied() {
        let mut ui = ui_with_lines();
        // Nothing copied yet.
        assert_eq!(feed(&mut ui, &[b"\x1b[<1;50;3M\x1b[<1;50;3m"]), []);
        let click: &[u8] = b"\x1b[<0;51;3M\x1b[<0;51;3m";
        feed(&mut ui, &[click, click, b"y"]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<1;50;3M\x1b[<1;50;3m"]), [input(b"here")]);
        // Into another pane: focused, and marked as a paste if its program
        // asked. Only text arrives: nothing in it can end the paste.
        output(&mut ui, 2, b"\x1b[?2004h");
        ui.last_copy = Some("a\x1b[201~b\nc\x07\u{9b}d\te".into());
        assert_eq!(
            feed(&mut ui, &[b"\x1b[<1;5;3M"]),
            [cmd(Command::SelectPane(PaneSel::Id(2))), Effect::Send(C2S::InputTo { pane: 2, data: b"\x1b[200~a[201~b\rcd\te\x1b[201~".to_vec() })]
        );
        // A program that has the mouse is not pasted into.
        output(&mut ui, 2, b"\x1b[?1000h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<1;5;3M"]), []);
    }

    #[test]
    fn a_program_that_asked_for_the_mouse_keeps_it() {
        let mut ui = ui_with_lines();
        // Press, drag and release are its own, in its coordinates.
        output(&mut ui, 1, b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;47;3M\x1b[<32;51;4M\x1b[<0;51;4m"]), [input(b"\x1b[<0;6;3M\x1b[<32;10;4M\x1b[<0;10;4m")]);
        assert_eq!(ui.mode, Mode::Normal);
        // One that asked for presses only is not sent the dragging.
        output(&mut ui, 1, b"\x1b[?1002l\x1b[?1000h");
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;47;3M\x1b[<32;51;4M\x1b[<0;51;4m"]), [input(b"\x1b[<0;6;3M\x1b[<0;10;4m")]);
        assert_eq!(ui.mode, Mode::Normal);
    }

    fn on(browsers: u64, background: bool) -> Standing {
        Standing::On(crate::web::Running {
            addr: "127.0.0.1:7717".into(),
            exposed: false,
            background,
            browsers,
            words: "one two three".into(),
            until: None,
        })
    }

    fn off(exposed: bool) -> Standing {
        Standing::Off { addr: "127.0.0.1:7717".into(), exposed }
    }

    fn panel(ui: &Ui) -> &WebPanel {
        match &ui.mode {
            Mode::Web(p) => p,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_web_server_is_started_and_steered_from_a_panel() {
        let mut ui = ui();
        // The panel opens and asks how things stand.
        assert_eq!(feed(&mut ui, &[b"\x02W"]), [Effect::Web(WebDo::Look)]);
        assert_eq!(panel(&ui).standing, None);
        // Nothing to start or stop until that is known.
        assert_eq!(feed(&mut ui, &[b"s", b"n", b"p", b"y"]), []);
        ui.web_result(WebDo::Look, Ok(off(false)));
        assert_eq!(feed(&mut ui, &[b"n", b"p", b"y"]), []);
        assert_eq!(feed(&mut ui, &[b"s"]), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        // It could not: said in the panel, which stays.
        ui.web_result(WebDo::Start { exposed_ok: false }, Err("cannot listen".into()));
        assert_eq!(panel(&ui).note.as_deref(), Some("cannot listen"));
        assert_eq!(ui.web_running, None);
        assert_eq!(feed(&mut ui, &[b"\r"]), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        ui.web_result(WebDo::Start { exposed_ok: false }, Ok(on(0, true)));
        assert_eq!((panel(&ui).note.as_deref(), ui.web_running.as_deref()), (None, Some("127.0.0.1:7717")));

        // The passphrase is not shown until asked for, and is copied
        // without being shown.
        assert!(!panel(&ui).shown);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Copy("one two three".into())]);
        assert!(!panel(&ui).shown && panel(&ui).note.is_some());
        assert_eq!(feed(&mut ui, &[b"p"]), []);
        assert!(panel(&ui).shown && panel(&ui).note.is_none());
        assert_eq!(feed(&mut ui, &[b"p"]), []);
        assert!(!panel(&ui).shown);

        // A new passphrase signs browsers out: asked first, and only y is yes.
        assert_eq!(feed(&mut ui, &[b"n", b"x"]), []);
        assert_eq!(panel(&ui).ask, None);
        assert_eq!(feed(&mut ui, &[b"n", b"y"]), [Effect::Web(WebDo::Renew)]);
        // Stopping at once with nobody signed in; asked first otherwise.
        assert_eq!(feed(&mut ui, &[b"s"]), [Effect::Web(WebDo::Stop)]);
        ui.web_result(WebDo::Look, Ok(on(2, true)));
        assert_eq!(feed(&mut ui, &[b"s"]), []);
        assert_eq!(panel(&ui).ask, Some(WebAsk::Stop));
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert_eq!(feed(&mut ui, &[b"s", b"y"]), [Effect::Web(WebDo::Stop)]);
        // Stopped: a passphrase that was showing is put away.
        feed(&mut ui, &[b"p"]);
        ui.web_result(WebDo::Stop, Ok(off(false)));
        assert!(!panel(&ui).shown && ui.web_running.is_none());
        assert_eq!(feed(&mut ui, &[b"r"]), [Effect::Web(WebDo::Look)]);
        assert_eq!(feed(&mut ui, &[b"q"]), []);
        assert_eq!(ui.mode, Mode::Normal);

        // Where other machines can reach it: only after a yes.
        feed(&mut ui, &[b"\x02W"]);
        ui.web_result(WebDo::Look, Ok(off(true)));
        assert_eq!(feed(&mut ui, &[b"s", b"n"]), []);
        assert_eq!(feed(&mut ui, &[b"s", b"y"]), [Effect::Web(WebDo::Start { exposed_ok: true })]);
        assert_eq!(feed(&mut ui, &[b"q"]), []);

        // As commands, without the panel: the answer is on the bar.
        assert_eq!(feed(&mut ui, &[b"\x02:web start\r"]), [Effect::Web(WebDo::Start { exposed_ok: false })]);
        ui.web_result(WebDo::Start { exposed_ok: false }, Ok(on(0, true)));
        assert_eq!(ui.message.as_deref(), Some("web server running at http://127.0.0.1:7717/"));
        assert_eq!(feed(&mut ui, &[b"\x02:web stop\r"]), [Effect::Web(WebDo::Stop)]);
        ui.web_result(WebDo::Stop, Ok(off(false)));
        assert_eq!(ui.message.as_deref(), Some("web server not running"));
        // A look by the clock says nothing.
        ui.message = None;
        ui.web_result(WebDo::Look, Err("no".into()));
        assert_eq!(ui.message, None);
    }

    #[test]
    fn a_client_driven_from_elsewhere_cannot_touch_the_web_server() {
        let mut ui = ui();
        ui.local = false;
        for keys in [&b"\x02W"[..], b"\x02:web start\r", b"\x02:web stop\r", b"\x02:web new-passphrase\r"] {
            assert_eq!(feed(&mut ui, &[keys]), []);
            assert_eq!(ui.mode, Mode::Normal);
            assert!(ui.message.as_deref().is_some_and(|m| m.contains("only from a terminal on this machine")), "{:?}", ui.message);
        }
    }

    #[test]
    fn leaving_asks_while_a_web_server_started_here_runs() {
        let mut ui = ui();
        // None running, or one started in a terminal of its own: no question.
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r"]), [cmd(Command::KillServer)]);
        ui.web_result(WebDo::Look, Ok(on(0, false)));
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r"]), [cmd(Command::KillServer)]);

        ui.web_result(WebDo::Look, Ok(on(0, true)));
        // What leaves the server running does not ask: other sessions,
        // tabs and panes remain.
        for (line, c) in [("kill-session", Command::KillSession), ("kill-window", Command::KillWindow), ("kill-pane", Command::KillPane)] {
            assert_eq!(feed(&mut ui, &[format!("\x02:{line}\r").as_bytes()]), [cmd(c)], "{line}");
        }
        assert_eq!(feed(&mut ui, &[b"\x02d"]), [Effect::Detach]);
        // What ends it does, with three answers.
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r"]), []);
        assert!(matches!(&ui.mode, Mode::Leave { addr, .. } if addr == "127.0.0.1:7717"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"n"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r", b"d"]), [Effect::Detach]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r", b"y"]), []);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-server\r", b"x"]), [cmd(Command::KillServer)]);

        // The last session, its last tab, its last pane.
        ui.view.sessions.truncate(1);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-session\r", b"x"]), [cmd(Command::KillSession)]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window\r"]), [cmd(Command::KillWindow)]);
        ui.view.windows.truncate(1);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window\r", b"x"]), [cmd(Command::KillWindow)]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-pane\r"]), [cmd(Command::KillPane)]);
        ui.view.panes.truncate(1);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-pane\r"]), []);
        assert!(matches!(ui.mode, Mode::Leave { .. }));
        assert_eq!(feed(&mut ui, &[b"x"]), [cmd(Command::KillPane)]);
        // Stopped: no more questions.
        ui.web_result(WebDo::Stop, Ok(off(false)));
        assert_eq!(feed(&mut ui, &[b"\x02:kill-pane\r"]), [cmd(Command::KillPane)]);
    }

    #[test]
    fn the_wheel_moves_through_lists_and_the_right_button_focuses() {
        let mut ui = ui();
        feed(&mut ui, &[b"\x02w"]);
        let at = |ui: &Ui| match &ui.mode {
            Mode::Tree { sel, .. } => *sel,
            other => panic!("{other:?}"),
        };
        let start = at(&ui);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
        assert_eq!(at(&ui), start + 1);
        assert_eq!(feed(&mut ui, &[b"\x1b[<64;5;3M"]), []);
        assert_eq!(at(&ui), start);
        feed(&mut ui, &[b"q\x02?"]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;5;3M"]), []);
        assert!(matches!(ui.mode, Mode::Keys { scroll: 3, sel: None, .. }), "{:?}", ui.mode);
        // A press there that is on nothing does nothing.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m"]), []);
        assert!(matches!(ui.mode, Mode::Keys { .. }));
        feed(&mut ui, &[b"q"]);

        // The right button: the pane under it comes forward, no more.
        assert_eq!(feed(&mut ui, &[b"\x1b[<2;5;3M\x1b[<2;5;3m"]), [cmd(Command::SelectPane(PaneSel::Id(2)))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<2;50;3M\x1b[<2;50;3m"]), []);
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn a_tab_is_closed_by_its_number_on_a_server_that_knows_how() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window -t 0\r"]), [cmd(Command::KillWindowAt(0))]);
        ui.on_server(S2C::Hello { proto: LEVEL_KILL_AT - 1 }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window -t 0\r"]), []);
        assert!(ui.message.as_deref().is_some_and(|m| m.contains("older than this client")), "{:?}", ui.message);
        // The older request still goes.
        assert_eq!(feed(&mut ui, &[b"\x02:kill-window\r"]), [cmd(Command::KillWindow)]);
    }

    #[test]
    fn the_mouse_is_turned_off_and_on() {
        let mut ui = ui();
        assert_eq!(feed(&mut ui, &[b"\x02M"]), []);
        assert_eq!((ui.mouse_on, ui.message.as_deref()), (false, Some("mouse off: your terminal has it")));
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;5;3M\x1b[<0;5;3m\x1b[<64;5;3M"]), []);
        feed(&mut ui, &[b"\x02M"]);
        assert_eq!((ui.mouse_on, ui.message.as_deref()), (true, Some("mouse on")));
        assert_eq!(feed(&mut ui, &[b"\x02:set -g mouse off\r"]), []);
        assert!(!ui.mouse_on);
    }

    #[test]
    fn copy_mode_moves_selects_and_copies() {
        let mut ui = ui();
        let lines: Vec<u8> = (0..50).flat_map(|i| format!("line {i} here\r\n").into_bytes()).collect();
        output(&mut ui, 1, &lines);
        output(&mut ui, 1, b"$ ");
        // The cursor starts where the pane's is and scrolls when it leaves the top.
        assert_eq!(feed(&mut ui, &[b"\x02[kk"]), []);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        feed(&mut ui, &[b"kkkkkkkkk"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 2);
        feed(&mut ui, &[b"g"]);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 41);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { row: 0, .. })));
        // Select from the second word of line 0 to the first of line 1.
        assert_eq!(feed(&mut ui, &[b"0wvjb$b"]), []);
        let out = feed(&mut ui, &[b"y"]);
        assert_eq!(out, [Effect::Copy("0 here\nline 1 h".into())]);
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(ui.focused_screen().unwrap().scrollback(), 0);
        // Escape drops a selection first, then leaves; q leaves at once.
        feed(&mut ui, &[b"\x02[v"]);
        let mut s = Scanner::default();
        s.feed(b"\x1b");
        ui.on_unit(&s.next(true).unwrap(), &mut vec![]);
        assert!(matches!(ui.mode, Mode::Copy(CopyState { sel: None, .. })));
        assert_eq!(feed(&mut ui, &[b"q"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // Backwards selections and wrapped lines.
        output(&mut ui, 1, b"\r\n0123456789012345678901234567890123456789wrapped tail\r\n");
        assert_eq!(feed(&mut ui, &[b"\x02[kk0vj$y"]), [Effect::Copy("0123456789012345678901234567890123456789wrapped tail".into())]);
        assert_eq!(feed(&mut ui, &[b"\x02[k$vky"]), [Effect::Copy("12345678901234567890123456789wrapped tail".into())]);
    }

    #[test]
    fn welcome_screen() {
        // The prefix is the prefix here too: it does not type into the
        // field, it closes the screen for the command that follows.
        let mut ui = ui();
        ui.welcome();
        feed(&mut ui, &[b"\x02"]);
        assert!(matches!(&ui.mode, Mode::Over(under) if matches!(**under, Mode::Welcome { .. })), "{:?}", ui.mode);
        // The key that lists the keys lists the ones of this screen, and
        // closing that list is back on it.
        feed(&mut ui, &[b"?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Welcome, .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"q"]);
        assert!(matches!(ui.mode, Mode::Welcome { .. }), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"\x02c"]), [cmd(Command::NewWindow { target: None, relative: false })]);
        assert_eq!(ui.mode, Mode::Normal);
        let mut ui = ui_with("");
        ui.hosts = vec!["alpha".into(), "alice".into(), "db".into()];
        ui.welcome();
        let texts = |ui: &Ui, input: &str| ui.welcome_items(input).into_iter().map(|i| i.text).collect::<Vec<_>>();
        assert_eq!(texts(&ui, ""), ["Continue in session 0", "Switch to session work", "New local tab", "New session", "alpha", "alice", "db"]);
        assert_eq!(ui.welcome_items("")[0].note, "2 tabs");
        assert_eq!(ui.welcome_items("")[1].note, "1 tab");
        // Typing narrows the list; what was typed is itself a host to try.
        assert_eq!(texts(&ui, "al"), ["alpha", "alice", "New local tab", "al"]);
        assert_eq!(texts(&ui, "db"), ["db"]);
        assert_eq!(texts(&ui, "new"), ["New local tab", "New session", "new"]);
        // Keys go to the screen, not the pane. Enter alone carries on.
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"alx\x7f\x1b[B\r"]), [cmd(Command::NewWindow { target: Some("alice".into()), relative: false })]);
        assert_eq!(ui.mode, Mode::Normal);
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"u@h>x\r"]), [cmd(Command::NewWindow { target: Some("u@h>x".into()), relative: false })]);
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"\x1b[B\r"]), [cmd(Command::SwitchClient(SwitchTo::Target { session: "work".into(), window: None }))]);
        ui.welcome();
        assert_eq!(
            feed(&mut ui, &[b"\x1b[B\x1b[B\x1b[B\x1b[A\x1b[A\x1b[A\x1b[A\x1b[B\x1b[B\r"]),
            [cmd(Command::NewWindow { target: None, relative: false })]
        );
        ui.welcome();
        assert_eq!(feed(&mut ui, &[b"\x03x"]), [input(b"x")]);
    }

    #[test]
    fn hints_follow_the_mode_and_the_bindings() {
        let mut ui = ui();
        let keys = |ui: &Ui| ui.hints().items.into_iter().map(|h| format!("{} {}", h.keys(), h.what)).collect::<Vec<_>>().join(" | ");
        assert_eq!(ui.hints().lead.as_deref(), Some("C-b"));
        assert_eq!(
            keys(&ui),
            "c new tab | S ssh host | F ssh from here | A save alias | U D send/get a file | % \" split | ←↑↓→ switch pane | n p next/previous tab | z zoom | [ scroll and copy | w sessions and tabs | d detach | ? all keys"
        );
        // Only a pane on another host has a route to save.
        ui.view.focus = 2;
        assert!(keys(&ui).starts_with("c new tab | S ssh host | F ssh from here | % \" split | "), "{}", keys(&ui));
        ui.view.focus = 1;
        feed(&mut ui, &[b"\x02["]);
        assert_eq!(
            keys(&ui),
            "←↑↓→ hjkl move | w b word | 0 $ line start/end | g G top/bottom | Space select | Enter copy | q leave | / find | ? all keys"
        );
        feed(&mut ui, &[b"q\x02:"]);
        assert_eq!(keys(&ui), "Enter run | Esc cancel | C-u clear | C-b ? all keys");
        feed(&mut ui, &[b"\x03\x02x"]);
        assert_eq!(keys(&ui), "y yes | any other key no | C-b ? all keys");
        feed(&mut ui, &[b"n\x02\x1b[1;5A"]);
        assert_eq!(keys(&ui), "C-←↑↓→ resize | M-←↑↓→ resize by 5 | C-b ? all keys");
        // A key that was moved shows where it is now; one that was removed
        // is not offered.
        let ui = ui_with("[keys]\n\"c\" = \"\"\n\"t\" = \"new-window\"\n\"S\" = \"\"\n\"%\" = \"\"");
        assert!(keys(&ui).starts_with("t new tab | F ssh from here | A save alias | U D send/get a file | \" split | "), "{}", keys(&ui));
    }

    #[test]
    fn saving_an_alias_offers_a_name() {
        let mut ui = ui();
        feed(&mut ui, &[b"\x02A"]);
        let Mode::Prompt { label, input, template, .. } = &ui.mode else { panic!("{:?}", ui.mode) };
        assert_eq!((label.as_str(), template.as_deref()), ("Alias name:", Some("save-alias '%%'")));
        let offered = input.clone();
        assert!(offered.split('-').count() == 4 && crate::alias::valid_name(&offered), "{offered}");
        // Enter keeps the name offered.
        assert_eq!(feed(&mut ui, &[b"\r"]), [cmd(Command::SaveAlias { name: Some(offered), force: false })]);
        // Or it is changed first: C-u clears the field.
        assert_eq!(feed(&mut ui, &[b"\x02A", b"\x15work-db\r"]), [cmd(Command::SaveAlias { name: Some("work-db".into()), force: false })]);
        // Escape saves nothing.
        feed(&mut ui, &[b"\x02A"]);
        let mut s = Scanner::default();
        let mut out = vec![];
        s.feed(b"\x1b");
        while let Some(u) = s.next(true) {
            ui.on_unit(&u, &mut out);
        }
        assert_eq!((out, &ui.mode), (vec![], &Mode::Normal));
        // The welcome screen lists aliases with their routes, before hosts.
        ui.hosts = vec!["alpha".into()];
        ui.aliases = vec![("work".into(), "bastion›db".into())];
        ui.welcome();
        let items = ui.welcome_items("");
        let at = items.iter().position(|i| i.text == "+work").unwrap();
        assert_eq!((items[at].kind.as_str(), items[at].note.as_str()), ("alias", "bastion›db"));
        assert_eq!(items[at].command, Some(Command::NewWindow { target: Some("+work".into()), relative: false }));
        assert_eq!(items[at + 1].text, "alpha");
        // Found by name or by route; typed in full it is not offered twice.
        let texts = |ui: &Ui, input: &str| ui.welcome_items(input).into_iter().map(|i| i.text).collect::<Vec<_>>();
        assert_eq!(texts(&ui, "+wo"), ["+work", "+wo"]);
        assert_eq!(texts(&ui, "bastion"), ["+work", "bastion"]);
        assert_eq!(texts(&ui, "+work"), ["+work"]);
        assert_eq!(texts(&ui, "+work>db"), ["+work>db"]);
    }

    #[test]
    fn key_list_fits_and_scrolls() {
        let mut ui = ui();
        let list = ui.rows(Level::Prefix);
        let find = |k: &str| list.iter().find(|r| r.keys() == k).map(|r| (r.what.as_str(), r.command.as_str())).unwrap();
        assert_eq!(find("c"), ("new local tab", "new-window"));
        assert_eq!(find("S"), ("open a host", "new-window …"));
        assert_eq!(find("A"), ("save this pane’s route as an alias", "save-alias …"));
        assert_eq!((find("U"), find("D")), (("send a file to this pane’s host", "upload …"), ("get a file from this pane’s host", "download …")));
        assert_eq!(find("$"), ("rename the session", "rename-session …"));
        assert_eq!(find("x"), ("close this pane (asks)", "kill-pane ?"));
        assert_eq!(find("←"), ("pane to the left", "select-pane -L"));
        assert_eq!((find("3"), find("M-1").0.starts_with("layout ")), (("tab 3", "select-window -t 3"), true));
        // Every default key says what it does.
        assert!(list.iter().all(|r| !r.command.is_empty()), "{:?}", list.iter().filter(|r| r.command.is_empty()).map(Row::keys).collect::<Vec<_>>());
        // 140 columns: two whole columns.
        let (cols, colw, rows, _) = ui.key_layout(Level::Prefix, 140);
        assert!(cols == 2 && cols * colw <= 140 && rows == list.len().div_ceil(2), "{cols} {colw} {rows}");
        // With the room for a tick before each, shown or not.
        assert!(list.iter().all(|r| r.keys().chars().count() + 8 + r.what.chars().count() + r.command.chars().count() < colw));
        // This screen is 81 wide and shows 9 rows: one column, scrolled.
        let (cols, _, rows, _) = ui.key_layout(Level::Prefix, 81);
        let page = ui.key_page();
        assert!(cols == 1 && rows == list.len() && rows > page);
        // Too narrow for one: still one column.
        assert_eq!(ui.key_layout(Level::Prefix, 10).0, 1);
        let at = |ui: &Ui| match &ui.mode {
            Mode::Keys { level: Level::Prefix, scroll, sel, .. } => (*scroll, *sel),
            other => panic!("{other:?}"),
        };
        // As it is by itself the list only scrolls.
        feed(&mut ui, &[b"\x02?"]);
        assert_eq!(at(&ui), (0, None));
        feed(&mut ui, &[b"jj\x1b[A"]);
        assert_eq!(at(&ui), (1, None));
        feed(&mut ui, &[b"G"]);
        assert_eq!(at(&ui), (rows - page, None));
        feed(&mut ui, &[b"jjjj \x1b[6~"]);
        assert_eq!(at(&ui), (rows - page, None));
        feed(&mut ui, &[b"g"]);
        assert_eq!(at(&ui), (0, None));
        // Other keys neither close it nor reach the pane, and nothing is
        // ticked; q closes, and so does Enter.
        assert_eq!(feed(&mut ui, &[b"xc "]), []);
        assert_eq!(at(&ui), (page, None));
        assert_eq!(feed(&mut ui, &[b"qz"]), [input(b"z")]);
        assert_eq!(feed(&mut ui, &[b"\x02?\rz"]), [input(b"z")]);

        // `t` brings the ticks, and with them one entry that is chosen:
        // the first on screen. It moves, and the list only when it would
        // leave.
        feed(&mut ui, &[b"\x02?jjt"]);
        assert_eq!(at(&ui), (2, Some(2)));
        feed(&mut ui, &[b"gjj\x1b[A"]);
        assert_eq!(at(&ui), (0, Some(1)));
        feed(&mut ui, &[b"\x1b[6~"]);
        assert_eq!(at(&ui), (page, Some(1 + page)));
        feed(&mut ui, &[b"\x1b[5~"]);
        assert_eq!(at(&ui), (0, Some(1)));
        feed(&mut ui, &[b"G"]);
        assert_eq!(at(&ui), (rows - page, Some(rows - 1)));
        feed(&mut ui, &[b"jjjj\x1b[6~k"]);
        assert_eq!(at(&ui), (rows - page, Some(rows - 2)));
        // `t` again and they are gone; the list stays where it is.
        feed(&mut ui, &[b"t"]);
        assert_eq!(at(&ui), (rows - page, None));
        feed(&mut ui, &[b"q"]);
        // With the ticks, Enter is the key that is chosen.
        let c = list.iter().position(|r| r.id == "c").unwrap();
        feed(&mut ui, &[b"\x02?tg"]);
        for _ in 0..c {
            feed(&mut ui, &[b"j"]);
        }
        assert_eq!(feed(&mut ui, &[b"\r"]), [cmd(Command::NewWindow { target: None, relative: false })]);
        assert_eq!(ui.mode, Mode::Normal);
    }

    #[test]
    fn the_keys_the_bar_shows_are_ticked_in_the_list() {
        let mut ui = ui();
        let bar = |ui: &Ui| ui.hints().items.into_iter().map(|h| format!("{} {}", h.keys(), h.what)).collect::<Vec<_>>().join(" | ");
        let saved = |level: &'static str, ids: &[&str]| Effect::SaveHints { level, ids: Some(ids.iter().map(|s| s.to_string()).collect()) };
        let to = |ui: &mut Ui, level: Level, id: &str| {
            let i = ui.rows(level).iter().position(|r| r.id == id).unwrap();
            feed(ui, &[b"g"]);
            for _ in 0..i {
                feed(ui, &[b"j"]);
            }
        };
        // By itself a level has ticks where the bar had hints, and no two
        // entries of a level have one name.
        for level in Level::ALL {
            let rows = ui.rows(level);
            let mut ids: Vec<_> = rows.iter().map(|r| r.id.as_str()).collect();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), rows.len(), "{level:?}");
            assert!(rows.iter().all(|r| r.on == r.default_on) && rows.iter().any(|r| r.on), "{level:?}");
        }

        // After the prefix: a key that was not on the bar is put there,
        // after the ones that are, in its own words.
        feed(&mut ui, &[b"\x02?t"]);
        to(&mut ui, Level::Prefix, "x");
        let out = feed(&mut ui, &[b" "]);
        let Some(Effect::SaveHints { level: "prefix", ids: Some(ids) }) = out.first() else { panic!("{out:?}") };
        assert_eq!(ids.join(" "), "\" % ? A D Down F Left Right S U Up [ c d n p w x z");
        feed(&mut ui, &[b"q"]);
        assert!(bar(&ui).ends_with("| d detach | x close this pane (asks) | ? all keys"), "{}", bar(&ui));
        // One of two that share a hint goes: the other stays under it.
        feed(&mut ui, &[b"\x02?t"]);
        to(&mut ui, Level::Prefix, "%");
        feed(&mut ui, &[b"x"]);
        to(&mut ui, Level::Prefix, "x");
        feed(&mut ui, &[b" q"]);
        assert!(bar(&ui).contains("| \" split | ←↑↓→ switch pane |") && bar(&ui).ends_with("| ? all keys"), "{}", bar(&ui));
        // Ticked again, it is as it is by itself, which is not a list.
        feed(&mut ui, &[b"\x02?t"]);
        to(&mut ui, Level::Prefix, "%");
        assert_eq!(feed(&mut ui, &[b" "]), [Effect::SaveHints { level: "prefix", ids: None }]);
        feed(&mut ui, &[b"q"]);
        assert!(bar(&ui).contains("| % \" split |"), "{}", bar(&ui));

        // Copy mode: `?` lists its keys, and closing the list is back in
        // it, where it was.
        feed(&mut ui, &[b"\x02[k"]);
        let Mode::Copy(was) = &ui.mode else { panic!("{:?}", ui.mode) };
        let was = *was;
        feed(&mut ui, &[b"?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Copy, .. }), "{:?}", ui.mode);
        // As it was before there were ticks; Space pages and ticks nothing.
        assert_eq!(bar(&ui), "↑↓ PgUp PgDn scroll | t hide/show hints | q close");
        assert_eq!(feed(&mut ui, &[b" x"]), []);
        feed(&mut ui, &[b"t"]);
        assert_eq!(bar(&ui), "↑↓ PgUp PgDn scroll | t hide/show hints | Space toggle | Enter do it | q close");
        to(&mut ui, Level::Copy, "half_page");
        assert_eq!(
            feed(&mut ui, &[b" "]),
            [saved("copy", &["move", "half_page", "word", "line_ends", "top_bottom", "select", "copy", "quit", "find", "all_keys"])]
        );
        // The way to this list is not one of them: it stays on the bar.
        to(&mut ui, Level::Copy, "all_keys");
        assert_eq!(feed(&mut ui, &[b" "]), []);
        assert_eq!(ui.message.take().as_deref(), Some("all keys is always on the bar"));
        assert!(ui.rows(Level::Copy).iter().any(|r| r.id == "all_keys" && r.on && r.always));
        // The list of keys has keys too; from there `?` is nothing more.
        feed(&mut ui, &[b"?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Keys, .. }), "{:?}", ui.mode);
        // Its key for a tick, chosen while the list under it shows none,
        // shows them there and ticks nothing.
        feed(&mut ui, &[b"qt?t"]);
        to(&mut ui, Level::Keys, "tick");
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Copy, sel: Some(_), .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"?"]);
        feed(&mut ui, &[b"?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Keys, .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"q"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Copy, .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"q"]);
        assert_eq!(ui.mode, Mode::Copy(was));
        assert_eq!(
            bar(&ui),
            "←↑↓→ hjkl move | C-u C-d half a page up/down | w b word | 0 $ line start/end | g G top/bottom | Space select | Enter copy | q leave | / find | ? all keys"
        );
        // Unticked, the key still does it; and Enter on an entry is its key.
        feed(&mut ui, &[b"?t"]);
        to(&mut ui, Level::Copy, "quit");
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert_eq!(ui.mode, Mode::Normal);

        // The pane under a list over copy mode changes: the list closes,
        // for there is no copy mode to go back to.
        feed(&mut ui, &[b"\x02[?"]);
        let mut view = ui.view.clone();
        view.focus = 2;
        ui.on_server(S2C::View(view), &mut vec![]);
        assert_eq!(ui.mode, Mode::Normal);
        let mut view = ui.view.clone();
        view.focus = 1;
        ui.on_server(S2C::View(view), &mut vec![]);

        // The other lists.
        feed(&mut ui, &[b"\x02w"]);
        let Mode::Tree { sel: was, .. } = &ui.mode else { panic!("{:?}", ui.mode) };
        let was = *was;
        feed(&mut ui, &[b"k?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Sessions, .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"q"]);
        assert!(matches!(ui.mode, Mode::Tree { sel, .. } if sel + 1 == was), "{:?}", ui.mode);
        feed(&mut ui, &[b"q\x02W?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Web, .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"q"]);
        assert!(matches!(ui.mode, Mode::Web(_)), "{:?}", ui.mode);
        feed(&mut ui, &[b"q"]);

        // Where typing is text, `?` is text and the prefix comes first.
        feed(&mut ui, &[b"\x02:new?"]);
        assert!(matches!(&ui.mode, Mode::Prompt { input, .. } if input == "new?"), "{:?}", ui.mode);
        feed(&mut ui, &[b"\x02?"]);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Prompt, .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"t"]);
        to(&mut ui, Level::Prompt, "clear");
        assert_eq!(feed(&mut ui, &[b" q"]), [saved("prompt", &["run", "cancel", "all_keys"])]);
        assert!(matches!(&ui.mode, Mode::Prompt { input, .. } if input == "new?"), "{:?}", ui.mode);
        assert_eq!(bar(&ui), "Enter run | Esc cancel | C-b ? all keys");
        // The prefix and another key: the prompt goes on as it was.
        feed(&mut ui, &[b"\x02c-"]);
        assert!(matches!(&ui.mode, Mode::Prompt { input, .. } if input == "new?-"), "{:?}", ui.mode);
        // What is pasted after the prefix is for the prompt all the same.
        feed(&mut ui, &[b"\x02", b"\x1b[200~y?\x1b[201~", b"c"]);
        assert!(matches!(&ui.mode, Mode::Prompt { input, .. } if input == "new?-y?"), "{:?}", ui.mode);
        feed(&mut ui, &[b"\x03"]);

        // A question is not answered by asking for its keys; `?` alone is
        // a no, as any key but y is, and so is the prefix and another key.
        ui.on_server(S2C::Confirm { id: 7, text: "open db".into() }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02", b"\x02?"]), []);
        assert!(matches!(ui.mode, Mode::Keys { level: Level::Confirm, .. }), "{:?}", ui.mode);
        // With the ticks, Enter there is on "no" until the user moves to
        // "yes"; without them it closes the list.
        feed(&mut ui, &[b"t"]);
        assert!(matches!(ui.mode, Mode::Keys { sel: Some(1), .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"t"]);
        // On a screen with room for one entry, "no" is the one in view.
        let rows = std::mem::replace(&mut ui.view.rows, 3);
        feed(&mut ui, &[b"t"]);
        assert!(matches!(ui.mode, Mode::Keys { scroll: 1, sel: Some(1), .. }), "{:?}", ui.mode);
        feed(&mut ui, &[b"tg"]);
        ui.view.rows = rows;
        // What was drawn of a list is not there to click once a key has
        // changed it.
        ui.zones.borrow_mut().push(Zone { x0: 0, x1: 9, y: 1, act: Act::Pick(0) });
        ui.zones_mode.set(Some(std::mem::discriminant(&ui.mode)));
        feed(&mut ui, &[b"j"]);
        assert!(ui.zones.borrow().is_empty());
        assert!(ui.hints().items.iter().all(|h| h.parts.iter().all(|(_, act)| matches!(act, Some(Act::Key(_))))));
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert!(matches!(ui.mode, Mode::Confirm { action: Confirming::Server(7), .. }), "{:?}", ui.mode);
        // After the prefix its hints are not for clicking: a key is a no.
        feed(&mut ui, &[b"\x02"]);
        assert!(ui.hints().items.iter().all(|h| h.parts.iter().all(|(_, act)| act.is_none())));
        feed(&mut ui, &[b"?q"]);
        assert_eq!(feed(&mut ui, &[b"y"]), [Effect::Send(C2S::Confirm { id: 7, yes: true })]);
        for keys in [&b"?"[..], b"\x02y", b"\x02\x02"] {
            ui.on_server(S2C::Confirm { id: 8, text: "open db".into() }, &mut vec![]);
            feed(&mut ui, &[b"\x02"]);
            assert_eq!(feed(&mut ui, &[keys]), [Effect::Send(C2S::Confirm { id: 8, yes: false })], "{keys:?}");
            assert_eq!(ui.mode, Mode::Normal);
        }

        // What the config says is what is ticked; a key that is not one
        // any more is not in the way.
        let ui = ui_with("[hint_keys]\nprefix = ['d', 'c', 'F12']\ncopy = []\n");
        assert_eq!(bar(&ui), "c new tab | d detach | ? all keys");
        // A second key for the list, or another in place of `?`: still the
        // one hint, last, with room kept for it.
        let two = ui_with("[keys]\n\"/\" = \"list-keys\"\n[hint_keys]\nprefix = ['x']\n");
        assert_eq!(bar(&two), "x close this pane (asks) | / ? all keys");
        let other = ui_with("[keys]\n\"?\" = \"\"\n\"K\" = \"lsk\"\n[hint_keys]\nprefix = []\n");
        assert_eq!(bar(&other), "K all keys");
        assert!(two.hints().pinned && other.hints().pinned);
        assert!(ui.rows(Level::Copy).iter().all(|r| r.on == (r.id == "all_keys")));
        // On every level that has one, and last, where the bar keeps room
        // for it.
        for level in Level::ALL {
            let rows = ui.rows(level);
            assert!(
                rows.iter().filter(|r| r.always).count() == usize::from(level != Level::Keys) && rows.iter().all(|r| !r.always || r.on),
                "{level:?}"
            );
        }
    }

    #[test]
    fn choose_tree_switches_session_and_window() {
        let mut ui = ui();
        feed(&mut ui, &[b"\x02w"]);
        let Mode::Tree { items, sel } = &ui.mode else { panic!() };
        assert_eq!(items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(), ["0: 2 tabs", "    0: sh", "    1: db", "work: 1 tab", "    0: vim"]);
        assert_eq!(*sel, 2);
        assert_eq!(feed(&mut ui, &[b"jj\r"]), [cmd(Command::SwitchClient(SwitchTo::Target { session: "work".into(), window: Some(0) }))]);
        assert_eq!(feed(&mut ui, &[b"\x02skkkkkk\r"]), [cmd(Command::SwitchClient(SwitchTo::Target { session: "0".into(), window: None }))]);
        assert_eq!(feed(&mut ui, &[b"\x02sq"]), []);
    }

    #[test]
    fn the_tab_bar_makes_room_and_keeps_the_current_tab() {
        let view = |names: &[&str], active: usize| View {
            session: "0".into(),
            windows: names.iter().enumerate().map(|(i, n)| WinInfo { index: i, name: n.to_string(), active: i == active, last: false }).collect(),
            ..View::default()
        };
        let words = |bar: &TabBar| format!("{}{}", bar.session, bar.tabs.iter().map(|t| t.text.as_str()).collect::<String>());
        // Room for all: every name whole, no marks.
        let names = ["a long name for a tab", "another long name here", "sh"];
        let all = tab_bar(&view(&names, 1), 80);
        assert_eq!(words(&all), " 0  0 a long name for a tab ▸1 another long name here  2 sh ");
        assert_eq!((all.before, all.after), (None, None));
        // Less: the longest names are cut, the current tab's last.
        let cut = tab_bar(&view(&names, 1), 56);
        assert_eq!(words(&cut), " 0  0 a long name for … ▸1 another long name here  2 sh ");
        assert!(cut.tabs.last().unwrap().x1 <= 56 && (cut.before, cut.after) == (None, None));
        let cut = tab_bar(&view(&names, 1), 50);
        assert_eq!(words(&cut), " 0  0 a long name… ▸1 another long name he…  2 sh ");
        assert!(cut.tabs.last().unwrap().x1 <= 50 && (cut.before, cut.after) == (None, None));
        // Never half of a wide character.
        assert_eq!(cut_to("日本語のタブ", 6), "日本…");
        assert_eq!((cut_to("abc", 3), cut_to("abcd", 3), cut_to("abcd", 0)), ("abc".to_string(), "ab…".to_string(), String::new()));

        // Too many for any cutting: the current tab is there whichever it
        // is, with its neighbours, and a mark on each side that has more.
        let many: Vec<String> = (0..12).map(|i| format!("a tab with a long title {i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        for active in 0..12 {
            let bar = tab_bar(&view(&many, active), 80);
            let shown: Vec<usize> = bar.tabs.iter().map(|t| t.index).collect();
            assert!(shown.contains(&active) && shown.len() >= 3, "{active}: {shown:?}");
            assert!(shown.windows(2).all(|w| w[1] == w[0] + 1), "{shown:?}");
            assert_eq!((bar.before.is_some(), bar.after.is_some()), (shown[0] > 0, *shown.last().unwrap() < 11), "{active}: {shown:?}");
            // In order, none over another, nothing past the room.
            let mut x = bar.before.map_or(3, |x| x + 1);
            for t in &bar.tabs {
                assert_eq!((t.x0, t.x1 as usize), (x, x as usize + t.text.width()), "{active}");
                x = t.x1;
            }
            assert!(bar.after.unwrap_or(x) < 80 && bar.after.is_none_or(|a| a == x), "{active}");
            assert_eq!(bar.tabs.iter().filter(|t| t.active).map(|t| t.index).collect::<Vec<_>>(), [active]);
        }
        // The one before the current tab stays in view.
        assert_eq!(tab_bar(&view(&many, 6), 80).tabs[0].index, 5);
        // One tab, and no room for it: as much of it as there is.
        let one = tab_bar(&view(&["a name that is much too long for this"], 0), 20);
        assert!(words(&one).starts_with(" 0 ▸0 a name that") && words(&one).ends_with("… "), "{:?}", words(&one));
        assert!(one.tabs[0].x1 <= 20);
        // Hardly room for its number: what fits, and no mark for more.
        let tiny = tab_bar(&view(&["sh"], 0), 6);
        assert_eq!((words(&tiny).as_str(), tiny.before, tiny.after), (" 0 ▸0 ", None, None));
        // No mark past the room: what is drawn there is something else.
        let tight = tab_bar(&view(&names, 1), 4);
        assert!(tight.before.is_none_or(|x| x < 4) && tight.after.is_none_or(|x| x < 4), "{tight:?}");
        let long = tab_bar(&View { session: "a session with a long name".into(), ..view(&names, 1) }, 10);
        assert_eq!((long.before, long.after), (None, None));
        assert_eq!(tab_bar(&view(&[], 0), 20).tabs, []);
        assert_eq!(tab_bar(&view(&names, 0), 0).tabs.len(), 1);
    }

    #[test]
    fn the_marks_for_more_tabs_go_one_on() {
        let mut ui = ui();
        ui.view.windows = (0..12).map(|i| WinInfo { index: i, name: format!("a tab with a long title {i}"), active: i == 6, last: false }).collect();
        let bar = tab_bar(&ui.view, 100);
        let (before, after, first) = (bar.before.unwrap() + 1, bar.after.unwrap() + 1, bar.tabs[0].clone());
        *ui.tabs_drawn.borrow_mut() = Some(bar);
        let press = |x: u16| format!("\x1b[<0;{x};11M\x1b[<0;{x};11m").into_bytes();
        assert_eq!(feed(&mut ui, &[&press(before)]), [cmd(Command::PreviousWindow)]);
        assert_eq!(feed(&mut ui, &[&press(after)]), [cmd(Command::NextWindow)]);
        // A tab is the one drawn there, not the one that would be there
        // if the bar began with the first.
        assert_eq!(feed(&mut ui, &[&press(first.x0 + 2)]), [cmd(Command::SelectWindow(first.index))]);
        assert!(first.index > 0);
    }

    #[test]
    fn tabs_at_a_side_take_the_mouse_there_and_nowhere_else() {
        let mut ui = ui_with("tabs = \"left\"\ntabs_width = 16\n");
        let select = |i| Effect::Send(C2S::Command(Command::SelectWindow(i)));
        // On a screen too narrow for it there is no column.
        assert_eq!((ui.lay(12, 50), ui.side), ((12, 50), None));
        assert_eq!((ui.lay(12, 97), ui.side), ((12, 81), Some(Side { left: true, width: 16 })));
        *ui.side_drawn.borrow_mut() = vec![None, Some(0), Some(1)];
        // A press on a tab goes there; let go, nothing more.
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;3;2M"]), [select(0)]);
        assert_eq!(ui.press, Some(Press::Tab { index: 0, sent: false }));
        // Moved over the other, wherever the pointer was meanwhile: they change places.
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;40;2M"]), []);
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;3;3M"]), [Effect::Send(C2S::Command(Command::SwapWindows { session: Some("0".into()), a: 0, b: 1 }))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;3;3m"]), []);
        assert_eq!(ui.press, None);
        // The wheel there is the tabs'; the session's name opens the list.
        assert_eq!(feed(&mut ui, &[b"\x1b[<65;3;9M"]), [Effect::Send(C2S::Command(Command::NextWindow))]);
        // One held and never let go does not keep the next press, which
        // is for the pane beside the column, at its own column.
        feed(&mut ui, &[b"\x1b[<0;3;2M"]);
        assert!(matches!(ui.press, Some(Press::Tab { .. })));
        feed(&mut ui, &[b"\x1b[<0;21;3M"]);
        assert_eq!(ui.press, Some(Press::Pane { id: 2, row: 2, col: 4, moved: false }), "{:?}", ui.press);
        feed(&mut ui, &[b"\x1b[<0;21;3m"]);
        // Let go in a list, the tab is let go all the same.
        feed(&mut ui, &[b"\x1b[<0;3;2M", b"\x02w", b"\x1b[<0;3;2m"]);
        assert_eq!(ui.press, None);
    }

    #[test]
    fn tabs_on_a_line_at_the_top_take_the_mouse_there() {
        let mut ui = ui_with("tabs = \"top\"\n");
        let select = |i| Effect::Send(C2S::Command(Command::SelectWindow(i)));
        // On a screen too low for it they are on the status line.
        assert_eq!((ui.lay(5, 81), ui.top), ((5, 81), false));
        assert_eq!((ui.lay(12, 81), ui.top), ((11, 81), true));
        let bar = tab_bar(&ui.view, 81);
        let (x0, x1) = (bar.tabs[0].x0 + 2, bar.tabs[1].x0 + 2);
        *ui.tabs_drawn.borrow_mut() = Some(bar);
        let at = |b: u32, x: u16, y: u16, up: bool| format!("\x1b[<{b};{x};{y}{}", if up { 'm' } else { 'M' }).into_bytes();
        // A press on a tab of the first line goes there; on the same
        // place of the status line, which has no tabs then, nothing.
        assert_eq!(feed(&mut ui, &[&at(0, x0, 1, false), &at(0, x0, 1, true)]), [select(0)]);
        assert_eq!(ui.press, None);
        assert_eq!(feed(&mut ui, &[&at(0, x1, 12, false), &at(0, x1, 12, true), &at(65, x1, 12, false)]), []);
        // The wheel over the first line: the next tab.
        assert_eq!(feed(&mut ui, &[&at(65, x0, 1, false)]), [Effect::Send(C2S::Command(Command::NextWindow))]);
        // A press in the pane under it is a line up from where it is on
        // the screen: the second line of the screen is the pane's first.
        feed(&mut ui, &[&at(0, 5, 2, false)]);
        assert_eq!(ui.press, Some(Press::Pane { id: 2, row: 0, col: 4, moved: false }), "{:?}", ui.press);
        feed(&mut ui, &[&at(0, 5, 2, true)]);
        // A question on the status line is answered there, by a click on
        // its own line and not by one on the line of tabs above.
        feed(&mut ui, &[b"\x02x"]);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        ui.zones.borrow_mut().clear();
        ui.zones_mode.set(Some(std::mem::discriminant(&ui.mode)));
        ui.zone(10, 13, 10, Act::Key(b"y".to_vec()));
        assert_eq!(feed(&mut ui, &[&at(0, 12, 1, false), &at(0, 12, 1, true)]), []);
        assert!(matches!(ui.mode, Mode::Confirm { .. }));
        assert_eq!(feed(&mut ui, &[&at(0, 12, 12, false)]), [cmd(Command::KillPane)]);
    }

    #[test]
    fn tabs_change_places_and_sessions() {
        let mut ui = ui();
        let swap = |session: &str, a, b| cmd(Command::SwapWindows { session: Some(session.into()), a, b });
        // The keys: the current tab (1, "db") and the one beside it. At
        // the end there is none.
        assert_eq!(feed(&mut ui, &[b"\x02<"]), [swap("0", 1, 0)]);
        assert_eq!(feed(&mut ui, &[b"\x02>"]), []);

        // In the list: past the tab beside it; at the end of its session,
        // into the next as its first tab, or the one before as its last.
        feed(&mut ui, &[b"\x02w"]);
        assert!(ui.hints().items.iter().any(|h| h.keys() == "K J" && h.what == "move the tab up/down"));
        assert_eq!(feed(&mut ui, &[b"K"]), [swap("0", 1, 0)]);
        // Not again until the server has shown that one, or said no.
        assert_eq!(feed(&mut ui, &[b"K", b"J"]), []);
        ui.on_server(S2C::Message("no".into()), &mut vec![]);
        let to = |index, to: &str, first| cmd(Command::MoveWindowTo { session: Some("0".into()), index, to: to.into(), first });
        assert_eq!(feed(&mut ui, &[b"J"]), [to(1, "work", true)]);
        // The list shows what the server says next, and is on the tab
        // where it went.
        let mut view = ui.view.clone();
        view.sessions = vec![
            SessInfo { name: "0".into(), windows: vec![(0, "sh".into())] },
            SessInfo { name: "work".into(), windows: vec![(0, "db".into()), (1, "vim".into())] },
        ];
        ui.on_server(S2C::View(view), &mut vec![]);
        let Mode::Tree { items, sel } = &ui.mode else { panic!("{:?}", ui.mode) };
        assert_eq!(items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(), ["0: 1 tab", "    0: sh", "work: 2 tabs", "    0: db", "    1: vim"]);
        assert_eq!((*sel, items[*sel].name.as_str()), (3, "db"));
        // Up from the first of a session: the last of the one before.
        assert_eq!(feed(&mut ui, &[b"K"]), [cmd(Command::MoveWindowTo { session: Some("work".into()), index: 0, to: "0".into(), first: false })]);
        assert_eq!(ui.tree_follow.take(), Some(("0".into(), 1)));
        // A session is not moved, and nothing is past the ends.
        assert_eq!(feed(&mut ui, &[b"kkkK", b"jjjjjjJ"]), []);
        assert_eq!(feed(&mut ui, &[b"K"]), [swap("work", 1, 0)]);
        feed(&mut ui, &[b"q"]);
        ui.message = None;

        // On the bar: a tab held and drawn over another changes places
        // with it, once until the bar shows it.
        let (down, over, up): (&[u8], &[u8], &[u8]) = (b"\x1b[<0;6;11M", b"\x1b[<32;11;11M", b"\x1b[<0;11;11m");
        assert_eq!(feed(&mut ui, &[down]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[over]), [swap("0", 0, 1)]);
        assert_eq!(feed(&mut ui, &[over]), []);
        let view = ui.view.clone();
        ui.on_server(S2C::View(view), &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<32;6;11M"]), [swap("0", 1, 0)]);
        assert_eq!(feed(&mut ui, &[up, over]), []);

        // A narrow tab over a wide one: only where it will be under the
        // pointer still, or the wide one would be, and they would change
        // back with the next movement.
        ui.view.windows[1].name = "a-long-name".into();
        *ui.tabs_drawn.borrow_mut() = None;
        let bar = tab_bar(&ui.view, ui.view.cols);
        let (narrow, wide) = (bar.tabs[0].clone(), bar.tabs[1].clone());
        assert!(wide.x1 - wide.x0 > narrow.x1 - narrow.x0 + 2, "{bar:?}");
        let at = |b: u8, x: u16, end: char| format!("\x1b[<{b};{};11{end}", x + 1).into_bytes();
        assert_eq!(feed(&mut ui, &[&at(0, narrow.x0, 'M')]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[&at(32, wide.x0, 'M')]), []);
        assert_eq!(feed(&mut ui, &[&at(32, wide.x1 - 1, 'M')]), [swap("0", 0, 1)]);
        // The server said no: the tab is not the one held any more.
        ui.on_server(S2C::Message("no".into()), &mut vec![]);
        let view = ui.view.clone();
        ui.on_server(S2C::View(view), &mut vec![]);
        assert_eq!(feed(&mut ui, &[&at(32, narrow.x0, 'M'), &at(0, narrow.x0, 'm')]), []);
        ui.message = None;

        // A server from before it knew how is not asked.
        ui.on_server(S2C::Hello { proto: LEVEL_MOVE - 1 }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02<"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("the running peermux server is older than this client: restart it to do that"));
        assert_eq!(feed(&mut ui, &[b"\x02w", b"jK"]), []);
        assert!(ui.message.take().is_some());
        feed(&mut ui, &[b"q"]);
        assert_eq!(feed(&mut ui, &[down, over]), [cmd(Command::SelectWindow(0))]);
    }

    #[test]
    fn tabs_and_sessions_are_named_where_they_are_seen() {
        let mut ui = ui();
        let tab = |session: &str, index, name: &str| cmd(Command::RenameWindowAt { session: Some(session.into()), index, name: name.into() });
        // The key for it starts with the name there is; Enter on that
        // changes nothing.
        feed(&mut ui, &[b"\x02,"]);
        let Mode::Prompt { label, input, .. } = &ui.mode else { panic!("{:?}", ui.mode) };
        assert_eq!((label.as_str(), input.as_str()), ("Rename tab (empty to reset):", "db"));
        assert_eq!(feed(&mut ui, &[b"\r"]), []);
        assert_eq!(ui.mode, Mode::Normal);
        // A name is a name whatever is in it: quotes, spaces, a command.
        assert_eq!(
            feed(&mut ui, &[b"\x02,", b"\x15it's \"my\" tab; kill-server\r"]),
            [cmd(Command::RenameWindow("it's \"my\" tab; kill-server".into()))]
        );
        // None at all: the tab is called after its program again.
        assert_eq!(feed(&mut ui, &[b"\x02,", b"\x15\r"]), [cmd(Command::RenameWindow(String::new()))]);
        // A session is always called something.
        assert_eq!(feed(&mut ui, &[b"\x02$", b"\x15\r"]), []);
        assert_eq!(feed(&mut ui, &[b"\x02$", b"1\r"]), [cmd(Command::RenameSession("01".into()))]);

        // In the list of sessions and tabs: the one chosen, current or not.
        feed(&mut ui, &[b"\x02w"]);
        assert!(ui.hints().items.iter().any(|h| h.keys() == "r" && h.what == "rename"));
        feed(&mut ui, &[b"kr"]);
        assert!(matches!(&ui.mode, Mode::Prompt { input, .. } if input == "sh"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"ell\r"]), [tab("0", 0, "shell")]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"jjr", b"\x15\r"]), [tab("work", 0, "")]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"jr", b"-2\r"]), [cmd(Command::RenameSessionAt { session: "work".into(), name: "work-2".into() })]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"r", b"\x03"]), []);
        assert_eq!(ui.mode, Mode::Normal);

        // On the bar: a second press on a tab soon after the first.
        let press: &[u8] = b"\x1b[<0;6;11M\x1b[<0;6;11m";
        assert_eq!(feed(&mut ui, &[press]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[press]), []);
        assert!(
            matches!(&ui.mode, Mode::Prompt { input, rename: Some(Renaming::Tab { at: Some((s, 0)), .. }), .. } if input == "sh" && s == "0"),
            "{:?}",
            ui.mode
        );
        assert_eq!(feed(&mut ui, &[b"!\r"]), [tab("0", 0, "sh!")]);
        // Not after a while, and not on another tab.
        assert_eq!(feed(&mut ui, &[press]), [cmd(Command::SelectWindow(0))]);
        ui.tab_click = ui.tab_click.map(|(i, at)| (i, at - Duration::from_secs(1)));
        assert_eq!(feed(&mut ui, &[press]), [cmd(Command::SelectWindow(0))]);
        assert_eq!(feed(&mut ui, &[b"\x1b[<0;11;11M\x1b[<0;11;11m"]), [cmd(Command::SelectWindow(1))]);
        assert_eq!(ui.mode, Mode::Normal);

        // Closing from the list asks first; in another session it says
        // which one.
        feed(&mut ui, &[b"\x02w", b"kx"]);
        assert!(matches!(&ui.mode, Mode::Confirm { text, .. } if text == "Close tab 0: sh? (y/n)"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"n"]), []);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"kx", b"y"]), [cmd(Command::KillWindowIn { session: "0".into(), index: 0 })]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"jjx", b"y"]), [cmd(Command::KillWindowIn { session: "work".into(), index: 0 })]);
        feed(&mut ui, &[b"\x02w", b"jx"]);
        assert!(matches!(&ui.mode, Mode::Confirm { text, .. } if text == "Close session work and all its tabs? (y/n)"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"y"]), [cmd(Command::KillSessionAt("work".into()))]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"kkx", b"y"]), [cmd(Command::KillSessionAt("0".into()))]);
        // The key for the current session asks too.
        feed(&mut ui, &[b"\x02X"]);
        assert!(matches!(&ui.mode, Mode::Confirm { text, .. } if text == "Close this session and all its tabs? (y/n)"), "{:?}", ui.mode);
        assert_eq!(feed(&mut ui, &[b"y"]), [cmd(Command::KillSession)]);
        ui.on_server(S2C::Hello { proto: LEVEL_KILL_IN - 1 }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"jx", b"y"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("the running peermux server is older than this client: restart it to do that"));
        // What is in the current session it can still close.
        assert_eq!(feed(&mut ui, &[b"\x02w", b"kx", b"y"]), [cmd(Command::KillWindowAt(0))]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"kkx", b"y"]), [cmd(Command::KillSession)]);

        // A server from before it knew these is not sent them.
        ui.on_server(S2C::Hello { proto: LEVEL_RENAME_AT - 1 }, &mut vec![]);
        assert_eq!(feed(&mut ui, &[b"\x02w", b"kr", b"x\r"]), []);
        assert_eq!(ui.message.take().as_deref(), Some("the running peermux server is older than this client: restart it to do that"));
        assert_eq!(feed(&mut ui, &[b"\x02,", b"x\r"]), [cmd(Command::RenameWindow("dbx".into()))]);
    }
}
