//! Wire protocol: length-prefixed postcard frames, used client<->server and
//! server<->agent.

use crate::command::Command;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTO_VERSION: u32 = 2;
const MAX_FRAME: usize = 64 << 20;

pub type PaneId = u64;

/// Requests to whoever hosts a pane's PTY (the remote agent).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum PaneReq {
    Spawn { id: PaneId, rows: u16, cols: u16 },
    Attach { id: PaneId },
    Input { id: PaneId, data: Vec<u8> },
    Resize { id: PaneId, rows: u16, cols: u16 },
    Kill { id: PaneId },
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
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum S2C {
    Hello { proto: u32 },
    View(View),
    Output { pane: PaneId, data: Vec<u8> },
    Snapshot { pane: PaneId, rows: u16, cols: u16, data: Vec<u8> },
    Message(String),
    Confirm { id: u64, text: String },
    Exit(String),
    OpenResult(Result<String, String>),
    Sessions(Vec<String>),
}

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
        bail!("frame of {len} bytes is too large");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.context("truncated frame")?;
    Ok(Some(postcard::from_bytes(&body).context("malformed frame")?))
}

pub fn check_proto(theirs: u32) -> Result<()> {
    if theirs != PROTO_VERSION {
        bail!("protocol mismatch: ours {PROTO_VERSION}, theirs {theirs} (restart the peermux server or update the other side)");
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
