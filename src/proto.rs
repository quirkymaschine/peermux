//! Wire protocol: length-prefixed postcard frames, used client<->server and
//! server<->agent.

use crate::command::Command;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTO_VERSION: u32 = 2;
/// What a server says of itself in its `Hello`. A client sends the requests
/// added since `PROTO_VERSION` (`InputTo`, `MoveDivider`) only to a server
/// that says at least this: an older one would hang up on them.
pub const SERVER_LEVEL: u32 = 11;
/// From this level a server knows `InputTo` and `MoveDivider`.
pub const LEVEL_MOUSE: u32 = 3;
/// From this one, `Command::KillWindowAt`.
pub const LEVEL_KILL_AT: u32 = 4;
/// From this one, `Command::RenameWindowAt` and `Command::RenameSessionAt`.
pub const LEVEL_RENAME_AT: u32 = 5;
/// From this one, `Command::KillSessionAt` and `Command::KillWindowIn`.
pub const LEVEL_KILL_IN: u32 = 6;
/// From this one, `Command::SwapWindows` and `Command::MoveWindowTo`.
pub const LEVEL_MOVE: u32 = 7;
/// From this one, `Command::RestartServer`; local panes are held outside
/// the server and are there for the next one.
pub const LEVEL_RESTART: u32 = 8;
/// From this one, the settings are read again while it runs:
/// `Command::ReloadConfig`, `LoadConfig` and `EditConfigFile`.
pub const LEVEL_CONFIG: u32 = 8;
/// From this one, `Command::RenumberWindows`.
pub const LEVEL_RENUMBER: u32 = 9;
/// The first level that says what happened in tabs that are not shown.
pub const LEVEL_MARKS: u32 = 10;
/// From this one: typing into every pane of a tab (`Command::SyncPanes`),
/// layouts that are saved and opened, the copies the server keeps
/// (`C2S::Copied`, `S2C::Buffers`), and recording what a pane prints.
pub const LEVEL_SYNC: u32 = 11;
/// What the holder of local panes speaks: the agent's frames, with
/// `PaneReq::SpawnWith` and `PaneEvt::Cwd`. In its socket's name, so one
/// of another version is never spoken to.
pub const HOLD_VERSION: u32 = 1;
/// Among what a pane's program is told when the holder starts it
/// (`PaneReq::SpawnWith`): not for the program, but for the holder, how
/// many lines of what scrolls off the pane to keep. Said this way so that
/// a holder from before it was said still understands the rest.
pub const SCROLLBACK_ENV: &str = "PEERMUX_SCROLLBACK";
const MAX_FRAME: usize = 64 << 20;

pub type PaneId = u64;

/// Requests to whoever hosts a pane's PTY (the remote agent).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum PaneReq {
    Spawn {
        id: PaneId,
        rows: u16,
        cols: u16,
    },
    Attach {
        id: PaneId,
    },
    Input {
        id: PaneId,
        data: Vec<u8>,
    },
    Resize {
        id: PaneId,
        rows: u16,
        cols: u16,
    },
    Kill {
        id: PaneId,
    },
    /// Only to the holder of local panes: this program (a shell, for
    /// none) with this environment added, in this directory.
    SpawnWith {
        id: PaneId,
        rows: u16,
        cols: u16,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cwd: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum PaneEvt {
    Output {
        id: PaneId,
        data: Vec<u8>,
    },
    /// Full state; replaces whatever the receiver had for this pane.
    Snapshot {
        id: PaneId,
        rows: u16,
        cols: u16,
        data: Vec<u8>,
    },
    Exit {
        id: PaneId,
        code: Option<u32>,
    },
    /// Attach named a pane the agent does not have.
    Gone {
        id: PaneId,
    },
    /// A program in the pane emitted a peermux OSC request.
    Request {
        id: PaneId,
        payload: Vec<String>,
    },
    /// Only from the holder of local panes: the directory the pane's
    /// shell is in.
    Cwd {
        id: PaneId,
        path: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ToAgent {
    Hello {
        proto: u32,
        owner: String,
        kitty: bool,
    },
    /// Whether the user's terminal speaks the kitty keyboard protocol.
    Caps {
        kitty: bool,
    },
    Req(PaneReq),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum FromAgent {
    Hello { proto: u32 },
    Evt(PaneEvt),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum SessionReq {
    /// The first session; one is made if there is none.
    Default,
    Named(String),
    New(Option<String>),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum C2S {
    /// Attach as an interactive client.
    Hello {
        proto: u32,
        rows: u16,
        cols: u16,
        kitty: bool,
        session: SessionReq,
    },
    /// One-shot: open a target, then the server answers `OpenResult`.
    Open {
        proto: u32,
        target: String,
        relative: bool,
        from_pane: Option<PaneId>,
    },
    /// One-shot: stop the server.
    KillServer {
        proto: u32,
    },
    Input(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
    },
    Command(Command),
    Confirm {
        id: u64,
        yes: bool,
    },
    /// One-shot: list sessions.
    List {
        proto: u32,
    },
    // The requests below are for programs, not for a person at a
    // terminal. They come last so that the ones above keep their numbers.
    /// One-shot: everything there is, for `ls --json`.
    Tree {
        proto: u32,
    },
    /// One-shot: open a target as a tab in a session for outside programs.
    OpenDetached {
        proto: u32,
        target: String,
        session: Option<String>,
    },
    /// One-shot: open a route as a tab in front of the user, who has to
    /// sign in to it for a program that is waiting. Answered with `Opened`.
    Auth {
        proto: u32,
        target: String,
    },
    /// One-shot: act on a pane from outside.
    Control {
        proto: u32,
        pane: PaneId,
        op: ControlOp,
    },
    /// One-shot: a line for the bar of every attached client, from another
    /// part of peermux that has something to tell the user. Answered with
    /// `Controlled`.
    Notice {
        proto: u32,
        text: String,
    },
    /// Input for a pane of the tab being shown that is not the focused one
    /// (the wheel, a paste with the mouse).
    InputTo {
        pane: PaneId,
        data: Vec<u8>,
    },
    /// Move the divider at the right edge (`horizontal`) or the bottom edge
    /// of a pane to this column or row of the screen.
    MoveDivider {
        pane: PaneId,
        horizontal: bool,
        to: u16,
    },
    /// One-shot: the server leaves its panes where they are held and
    /// starts again.
    RestartServer {
        proto: u32,
    },
    /// One-shot: read the settings again; with `load`, from that file from
    /// now on (from the usual one for none). Answered with `Controlled`.
    Config {
        proto: u32,
        load: Option<Option<String>>,
    },
    /// From an attached client, once it knows the server would understand:
    /// what it understands itself, as `SERVER_LEVEL` says for a server.
    Level(u32),
    /// From an attached client: text that was copied there, for the
    /// server to keep and paste again.
    Copied(String),
    /// One-shot: open a saved layout as a new session. Answered with
    /// `OpenResult`, which names the session.
    Layout {
        proto: u32,
        name: String,
    },
    /// One-shot: how the server is, for `peermux doctor`. Answered with
    /// `S2C::Doctor`.
    Doctor {
        proto: u32,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ControlOp {
    /// Bytes to type into the pane.
    Keys(Vec<u8>),
    /// The screen as text, with this many lines of history before it.
    Capture {
        history: u32,
    },
    Kill,
    /// Name the tab the pane is in; an empty name is the tab's own again.
    /// (Last, as new ones are: an older server does not know it.)
    Rename(String),
    /// Write down what the pane prints from now on: as a cast that can be
    /// played again, or (`text`) as the text alone; in this file, or in one
    /// the server names. Answered with `ControlOut::File`.
    Record {
        text: bool,
        file: Option<String>,
    },
    /// No longer. Answered with the file it was.
    RecordStop,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ControlOut {
    Done,
    Screen(Captured),
    /// The file a recording is written to.
    File(String),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Captured {
    pub pane: PaneId,
    pub text: String,
    pub rows: u16,
    pub cols: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub state: String,
    /// How much the pane has printed since it was made: unchanged between
    /// two looks means nothing was printed in between.
    pub output_bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Opened {
    pub pane: PaneId,
    pub session: String,
    pub window: usize,
    pub target: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TreeSession {
    pub name: String,
    pub attached: bool,
    /// Made for outside programs.
    pub outside: bool,
    pub windows: Vec<TreeWindow>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TreeWindow {
    pub index: usize,
    pub name: String,
    pub active: bool,
    pub panes: Vec<TreePane>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TreePane {
    pub id: PaneId,
    pub route: Vec<String>,
    pub label: String,
    pub state: String,
    pub rows: u16,
    pub cols: u16,
    pub focused: bool,
    /// Opened from outside: such a pane can be typed into and read from
    /// outside.
    pub outside: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum S2C {
    Hello {
        proto: u32,
    },
    View(View),
    Output {
        pane: PaneId,
        data: Vec<u8>,
    },
    Snapshot {
        pane: PaneId,
        rows: u16,
        cols: u16,
        data: Vec<u8>,
    },
    Message(String),
    Confirm {
        id: u64,
        text: String,
    },
    Exit(String),
    OpenResult(Result<String, String>),
    Sessions(Vec<String>),
    Tree(Vec<TreeSession>),
    Opened(Result<Opened, String>),
    Controlled(Result<ControlOut, String>),
    /// The server leaves and another takes its place, with the same panes:
    /// attach to that one.
    Restart,
    /// The settings were read again; from this file, if it is not the
    /// usual one. A client reads them too.
    Config(Option<String>),
    /// What there is to say of the tabs of the client's session, by their
    /// numbers, and of panes: `MARK_OUTPUT` and the like, added up. Only
    /// the ones with something to say; only to a client that said it
    /// understands (`C2S::Level`).
    Marks {
        tabs: Vec<(usize, u8)>,
        panes: Vec<(PaneId, u8)>,
    },
    /// The copies the server keeps, newest first: to choose from.
    Buffers(Vec<BufInfo>),
    /// How the server is, as JSON: more can be said in it later.
    Doctor(String),
}

/// One copy the server keeps: what it is known by, how many characters
/// it has, and how it begins.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct BufInfo {
    pub id: u64,
    pub chars: u64,
    pub preview: String,
}

/// Something was printed in a tab while it was not shown.
pub const MARK_OUTPUT: u8 = 1;
/// A program there rang the bell.
pub const MARK_BELL: u8 = 2;
/// A pane there is being recorded. This and the next are said of the tab
/// that is shown as well.
pub const MARK_REC: u8 = 4;
/// What is typed there goes into all its panes.
pub const MARK_SYNC: u8 = 8;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct View {
    pub rows: u16,
    pub cols: u16,
    pub windows: Vec<WinInfo>,
    pub panes: Vec<PaneInfo>,
    pub focus: PaneId,
    pub zoomed: bool,
    pub session: String,
    pub sessions: Vec<SessInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessInfo {
    pub name: String,
    pub windows: Vec<(usize, String)>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WinInfo {
    pub index: usize,
    pub name: String,
    pub active: bool,
    pub last: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PaneInfo {
    pub id: PaneId,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub label: String,
    pub state: String,
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let body = postcard::to_stdvec(msg)?;
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    w.write_all(&encode(msg)?).await?;
    w.flush().await?;
    Ok(())
}

/// `Ok(None)` on a clean end of stream.
pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        fail!("proto.frame_too_large", len = len);
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.context(msg!("proto.truncated"))?;
    Ok(Some(postcard::from_bytes(&body).context(msg!("proto.malformed"))?))
}

pub fn check_proto(theirs: u32) -> Result<()> {
    if theirs != PROTO_VERSION {
        fail!("proto.mismatch", ours = PROTO_VERSION, theirs = theirs);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip() {
        let msgs = vec![
            C2S::Hello { proto: PROTO_VERSION, rows: 24, cols: 80, kitty: false, session: SessionReq::Default },
            C2S::Input(vec![0, 1, 2, 255]),
            C2S::Command(Command::SelectWindow(3)),
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_frame(&mut buf, m).await.unwrap();
        }
        let mut r = &buf[..];
        for m in &msgs {
            assert_eq!(read_frame::<_, C2S>(&mut r).await.unwrap().as_ref(), Some(m));
        }
        assert_eq!(read_frame::<_, C2S>(&mut r).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rejects_garbage_and_oversize() {
        let mut r = &[3u8, 0, 0, 0, 0xff, 0xff, 0xff][..];
        assert!(read_frame::<_, C2S>(&mut r).await.is_err());
        let mut r = &[0xffu8, 0xff, 0xff, 0xff, 1][..];
        assert!(read_frame::<_, C2S>(&mut r).await.is_err());
        let mut r = &[9u8, 0, 0, 0, 1][..];
        assert!(read_frame::<_, C2S>(&mut r).await.is_err());
    }

    #[test]
    fn version_mismatch() {
        assert!(check_proto(PROTO_VERSION).is_ok());
        assert!(check_proto(PROTO_VERSION + 1).is_err());
    }
}
