//! The remote side: a per-user daemon that holds panes on this host so they
//! survive the ssh connection, and the stdio bridge ssh runs to reach it.
//! It never interprets keys.

use crate::config::{Config, runtime_dir};
use crate::proto::*;
use crate::pty::{Pty, shell_argv};
use crate::term::Term;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

type ConnId = u64;
type Key = (String, PaneId);

enum Ev {
    ConnNew(ConnId, mpsc::UnboundedSender<FromAgent>),
    ConnMsg(ConnId, ToAgent),
    ConnGone(ConnId),
    Output(Key, Vec<u8>),
    Exit(Key, Option<u32>),
}

pub fn probe() {
    println!("peermux-agent {PROTO_VERSION}");
}

/// Connect stdin/stdout to the daemon, starting it if needed.
/// One daemon per protocol version: after an upgrade, an older daemon that
/// still holds panes keeps serving the servers that speak its version, and
/// the new one starts beside it.
fn socket() -> Result<std::path::PathBuf> {
    Ok(runtime_dir()?.join(format!("agent-{PROTO_VERSION}.sock")))
}

pub async fn stdio() -> Result<()> {
    let sock = socket()?;
    let mut stream = match UnixStream::connect(&sock).await {
        Ok(s) => s,
        Err(_) => {
            crate::util::spawn_detached(&["agent", "--daemon"], None)?;
            let mut tries = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                match UnixStream::connect(&sock).await {
                    Ok(s) => break s,
                    Err(e) if tries > 100 => {
                        return Err(e).context("the peermux agent did not start");
                    }
                    Err(_) => tries += 1,
                }
            }
        }
    };
    let (mut r, mut w) = stream.split();
    let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
    tokio::select! {
        _ = tokio::io::copy(&mut stdin, &mut w) => {}
        _ = async {
            let mut buf = vec![0u8; 16384];
            loop {
                match tokio::io::AsyncReadExt::read(&mut r, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if stdout.write_all(&buf[..n]).await.is_err() || stdout.flush().await.is_err() {
                            break;
                        }
                    }
                }
            }
        } => {}
    }
    Ok(())
}

async fn conn(stream: UnixStream, id: ConnId, tx: mpsc::Sender<Ev>) {
    let (mut r, mut w) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<FromAgent>();
    if tx.send(Ev::ConnNew(id, out_tx)).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            m = read_frame::<_, ToAgent>(&mut r) => match m {
                Ok(Some(m)) => {
                    if tx.send(Ev::ConnMsg(id, m)).await.is_err() {
                        return;
                    }
                }
                _ => break,
            },
            m = out_rx.recv() => match m {
                Some(m) => {
                    if write_frame(&mut w, &m).await.is_err() {
                        break;
                    }
                }
                // The daemon dropped us.
                None => break,
            },
        }
    }
    let _ = tx.send(Ev::ConnGone(id)).await;
}

struct APane {
    term: Term,
    pty: Pty,
}

struct Agent {
    scrollback: usize,
    tx: mpsc::Sender<Ev>,
    panes: HashMap<Key, APane>,
    conns: HashMap<ConnId, (Option<String>, mpsc::UnboundedSender<FromAgent>)>,
    owners: HashMap<String, ConnId>,
    /// Per owner: its terminal speaks the kitty keyboard protocol.
    kitty: HashMap<String, bool>,
}

pub async fn daemon() -> Result<()> {
    let sock = socket()?;
    if UnixStream::connect(&sock).await.is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    let (tx, mut rx) = mpsc::channel::<Ev>(1024);
    let accept_tx = tx.clone();
    tokio::spawn(async move {
        let mut next = 0;
        while let Ok((s, _)) = listener.accept().await {
            next += 1;
            tokio::spawn(conn(s, next, accept_tx.clone()));
        }
    });
    let scrollback = Config::load().map(|c| c.scrollback).unwrap_or(2000);
    let mut a = Agent { scrollback, tx, panes: HashMap::new(), conns: HashMap::new(), owners: HashMap::new(), kitty: HashMap::new() };
    let mut idle = 0;
    let period = Duration::from_secs(if std::env::var_os("PEERMUX_AGENT_EXIT_WHEN_IDLE").is_some() { 1 } else { 10 });
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => a.handle(ev),
                None => break,
            },
            _ = tick.tick() => {
                // Nothing to hold and nobody connected: leave.
                idle = if a.panes.is_empty() && a.conns.is_empty() { idle + 1 } else { 0 };
                if idle >= 3 || (idle >= 2 && std::env::var_os("PEERMUX_AGENT_EXIT_WHEN_IDLE").is_some()) {
                    break;
                }
            }
        }
    }
    let _ = std::fs::remove_file(&sock);
    Ok(())
}

impl Agent {
    fn send(&self, owner: &str, evt: PaneEvt) {
        if let Some((_, tx)) = self.owners.get(owner).and_then(|c| self.conns.get(c)) {
            let _ = tx.send(FromAgent::Evt(evt));
        }
    }

    fn snapshot(&mut self, key: &Key) {
        let evt = match self.panes.get_mut(key) {
            Some(p) => {
                let (rows, cols) = p.term.size();
                PaneEvt::Snapshot { id: key.1, rows, cols, data: p.term.snapshot() }
            }
            None => PaneEvt::Gone { id: key.1 },
        };
        self.send(&key.0, evt);
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::ConnNew(id, tx) => {
                self.conns.insert(id, (None, tx));
            }
            Ev::ConnGone(id) => {
                if let Some((Some(owner), _)) = self.conns.remove(&id)
                    && self.owners.get(&owner) == Some(&id)
                {
                    self.owners.remove(&owner);
                }
            }
            Ev::ConnMsg(id, ToAgent::Hello { proto, owner, kitty }) => {
                if proto != PROTO_VERSION {
                    self.conns.remove(&id);
                    return;
                }
                if let Some(c) = self.conns.get_mut(&id) {
                    c.0 = Some(owner.clone());
                    let _ = c.1.send(FromAgent::Hello { proto: PROTO_VERSION });
                    self.owners.insert(owner.clone(), id);
                    self.set_kitty(owner, kitty);
                }
            }
            Ev::ConnMsg(id, ToAgent::Caps { kitty }) => {
                if let Some(owner) = self.conns.get(&id).and_then(|c| c.0.clone()) {
                    self.set_kitty(owner, kitty);
                }
            }
            Ev::ConnMsg(id, ToAgent::Req(req)) => {
                let Some(owner) = self.conns.get(&id).and_then(|c| c.0.clone()) else {
                    return;
                };
                self.request(owner, req);
            }
            Ev::Output(key, data) => {
                let Some(p) = self.panes.get_mut(&key) else {
                    return;
                };
                let out = p.term.feed(&data);
                if !out.replies.is_empty() {
                    p.pty.write(&out.replies);
                }
                self.send(&key.0, PaneEvt::Output { id: key.1, data });
                if out.resync {
                    self.snapshot(&key);
                }
                for payload in out.requests {
                    self.send(&key.0, PaneEvt::Request { id: key.1, payload });
                }
            }
            Ev::Exit(key, code) => {
                if self.panes.remove(&key).is_some() {
                    self.send(&key.0, PaneEvt::Exit { id: key.1, code });
                }
            }
        }
    }

    fn set_kitty(&mut self, owner: String, kitty: bool) {
        for (key, p) in self.panes.iter_mut() {
            if key.0 == owner {
                p.term.set_kitty_ok(kitty);
            }
        }
        self.kitty.insert(owner, kitty);
    }

    fn request(&mut self, owner: String, req: PaneReq) {
        match req {
            PaneReq::Spawn { id, rows, cols } => {
                let key = (owner, id);
                if !self.panes.contains_key(&key) {
                    let (otx, etx, okey, ekey) = (self.tx.clone(), self.tx.clone(), key.clone(), key.clone());
                    let pty = Pty::spawn(
                        &shell_argv(),
                        &[],
                        rows,
                        cols,
                        move |data| {
                            let _ = otx.blocking_send(Ev::Output(okey.clone(), data));
                        },
                        move |code| {
                            let _ = etx.blocking_send(Ev::Exit(ekey, code));
                        },
                    );
                    match pty {
                        Ok(pty) => {
                            let mut term = Term::new(rows, cols, self.scrollback);
                            term.set_kitty_ok(self.kitty.get(&key.0).copied().unwrap_or(false));
                            self.panes.insert(key.clone(), APane { term, pty });
                        }
                        Err(_) => return self.send(&key.0, PaneEvt::Exit { id, code: None }),
                    }
                }
                self.snapshot(&key);
            }
            PaneReq::Attach { id } => self.snapshot(&(owner, id)),
            PaneReq::Input { id, data } => {
                if let Some(p) = self.panes.get(&(owner, id)) {
                    p.pty.write(&data);
                }
            }
            PaneReq::Resize { id, rows, cols } => {
                if let Some(p) = self.panes.get_mut(&(owner, id)) {
                    p.term.resize(rows, cols);
                    p.pty.resize(rows, cols);
                }
            }
            PaneReq::Kill { id } => {
                self.panes.remove(&(owner, id));
            }
        }
    }
}
