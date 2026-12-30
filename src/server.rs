//! The local daemon: owns windows, panes and their terminal state; clients
//! attach and detach.

use crate::command::{Command, PaneSel};
use crate::config::Config;
use crate::layout::{Node, Rect, neighbor};
use crate::proto::*;
use crate::pty::{Pty, shell_argv};
use crate::route::Route;
use crate::ssh::{Ssh, run_quiet};
use crate::term::Term;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

type ClientId = u64;

enum Event {
    ClientNew(ClientId, mpsc::UnboundedSender<S2C>),
    ClientMsg(ClientId, C2S),
    ClientGone(ClientId),
    PaneOutput {
        id: PaneId,
        seq: u64,
        data: Vec<u8>,
    },
    PaneExit {
        id: PaneId,
        seq: u64,
        code: Option<u32>,
    },
    MasterChecked {
        id: PaneId,
        seq: u64,
        ok: bool,
    },
    Probed {
        id: PaneId,
        seq: u64,
        agent: bool,
    },
    AgentUp {
        route: Route,
        epoch: u64,
    },
    AgentMsg {
        route: Route,
        epoch: u64,
        evt: PaneEvt,
    },
    AgentDown {
        route: Route,
        epoch: u64,
    },
    RetryResult {
        route: Route,
        ok: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    /// Checking for a shared connection.
    Starting,
    /// ssh is authenticating on the pane's terminal.
    Connecting,
    Probing,
    Local,
    Ssh,
    Agent,
    Reconnecting,
    Dead,
}

struct Pane {
    route: Route,
    term: Term,
    seq: u64,
    stage: Stage,
    pty: Option<Pty>,
    /// The agent has (or is being asked for) this pane.
    agent_spawned: bool,
    /// The agent has answered for this pane at least once.
    agent_live: bool,
    /// How many hops of the route have their shared connection up.
    hop: usize,
    /// Keys typed while the connection was being set up, for the shell.
    typed: Vec<u8>,
}

struct Window {
    index: usize,
    name: Option<String>,
    root: Node,
    focus: PaneId,
    last_focus: Option<PaneId>,
    zoomed: bool,
}

struct Client {
    tx: mpsc::UnboundedSender<S2C>,
    attached: bool,
    visible: HashSet<PaneId>,
}

struct Link {
    tx: Option<mpsc::UnboundedSender<ToAgent>>,
    epoch: u64,
    up: bool,
    backoff: u64,
    retrying: bool,
}

struct Server {
    cfg: Config,
    ssh: Ssh,
    socket: PathBuf,
    owner: String,
    tx: mpsc::Sender<Event>,
    panes: HashMap<PaneId, Pane>,
    windows: Vec<Window>,
    active: usize,
    last_active: Option<usize>,
    clients: HashMap<ClientId, Client>,
    links: HashMap<Route, Link>,
    agent_cache: HashMap<Route, bool>,
    /// Every route a shared connection may exist for.
    routes: HashSet<Route>,
    pending: HashMap<u64, Route>,
    size: (u16, u16),
    next_id: u64,
    started: bool,
    quit: bool,
}

pub fn socket_path(name: &str) -> Result<PathBuf> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid server name {name:?}");
    }
    Ok(crate::config::runtime_dir()?.join(format!("{name}.sock")))
}

pub async fn run(name: &str) -> Result<()> {
    let cfg = Config::load()?;
    let socket = socket_path(name)?;
    if UnixStream::connect(&socket).await.is_ok() {
        bail!(
            "a peermux server is already running on {}",
            socket.display()
        );
    }
    let _ = std::fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    let (tx, mut rx) = mpsc::channel::<Event>(1024);

    let accept_tx = tx.clone();
    tokio::spawn(async move {
        let mut next: ClientId = 0;
        while let Ok((stream, _)) = listener.accept().await {
            next += 1;
            tokio::spawn(client_conn(stream, next, accept_tx.clone()));
        }
    });

    let runtime = socket.parent().unwrap().to_path_buf();
    let owner = format!(
        "{}-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut s = Server {
        ssh: Ssh::new(&cfg, &runtime),
        cfg,
        socket: socket.clone(),
        owner,
        tx,
        panes: HashMap::new(),
        windows: Vec::new(),
        active: 0,
        last_active: None,
        clients: HashMap::new(),
        links: HashMap::new(),
        agent_cache: HashMap::new(),
        routes: HashSet::new(),
        pending: HashMap::new(),
        size: (24, 80),
        next_id: 0,
        started: false,
        quit: false,
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    while !s.quit {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => s.handle(ev),
                None => break,
            },
            _ = term.recv() => break,
        }
    }
    s.shutdown();
    let _ = std::fs::remove_file(&socket);
    // Let the writers flush the goodbye.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

async fn client_conn(stream: UnixStream, id: ClientId, tx: mpsc::Sender<Event>) {
    let (mut r, mut w) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<S2C>();
    if tx.send(Event::ClientNew(id, out_tx)).await.is_err() {
        return;
    }
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if write_frame(&mut w, &m).await.is_err() {
                break;
            }
        }
    });
    while let Ok(Some(m)) = read_frame::<_, C2S>(&mut r).await {
        if tx.send(Event::ClientMsg(id, m)).await.is_err() {
            return;
        }
    }
    let _ = tx.send(Event::ClientGone(id)).await;
}

async fn agent_bridge(
    argv: Vec<String>,
    owner: String,
    route: Route,
    epoch: u64,
    mut rx: mpsc::UnboundedReceiver<ToAgent>,
    tx: mpsc::Sender<Event>,
) {
    let spawned = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    if let Ok(mut child) = spawned {
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let writer = tokio::spawn(async move {
            if write_frame(
                &mut stdin,
                &ToAgent::Hello {
                    proto: PROTO_VERSION,
                    owner,
                },
            )
            .await
            .is_err()
            {
                return;
            }
            while let Some(m) = rx.recv().await {
                if write_frame(&mut stdin, &m).await.is_err() {
                    break;
                }
            }
        });
        loop {
            let ev = match read_frame::<_, FromAgent>(&mut stdout).await {
                Ok(Some(FromAgent::Hello { proto })) if proto == PROTO_VERSION => Event::AgentUp {
                    route: route.clone(),
                    epoch,
                },
                Ok(Some(FromAgent::Evt(evt))) => Event::AgentMsg {
                    route: route.clone(),
                    epoch,
                    evt,
                },
                _ => break,
            };
            if tx.send(ev).await.is_err() {
                break;
            }
        }
        writer.abort();
        let _ = child.kill().await;
    }
    let _ = tx.send(Event::AgentDown { route, epoch }).await;
}

fn shell_name() -> String {
    let argv = shell_argv();
    argv[0].rsplit('/').next().unwrap_or("sh").to_string()
}

impl Server {
    fn handle(&mut self, ev: Event) {
        match ev {
            Event::ClientNew(id, tx) => {
                self.clients.insert(
                    id,
                    Client {
                        tx,
                        attached: false,
                        visible: HashSet::new(),
                    },
                );
            }
            Event::ClientGone(id) => {
                self.clients.remove(&id);
            }
            Event::ClientMsg(id, msg) => self.client_msg(id, msg),
            Event::PaneOutput { id, seq, data } => self.pane_output(id, seq, &data),
            Event::PaneExit { id, seq, code } => self.pane_exit(id, seq, code),
            Event::MasterChecked { id, seq, ok } => {
                if !self.current(id, seq, Stage::Starting) {
                    return;
                }
                let p = self.panes.get_mut(&id).unwrap();
                if ok {
                    p.hop += 1;
                    self.connect_step(id);
                } else {
                    let hop = p.route.prefixes()[p.hop].clone();
                    let argv = self.ssh.master(&hop, false);
                    self.spawn_pty(id, argv, Stage::Connecting);
                    self.sync();
                }
            }
            Event::Probed { id, seq, agent } => {
                if let Some(p) = self.panes.get(&id) {
                    self.agent_cache.insert(p.route.clone(), agent);
                }
                if self.current(id, seq, Stage::Probing) {
                    self.proceed(id, agent);
                }
            }
            Event::AgentUp { route, epoch } => {
                if let Some(l) = self.links.get_mut(&route).filter(|l| l.epoch == epoch) {
                    l.up = true;
                    l.backoff = 0;
                }
            }
            Event::AgentMsg { route, epoch, evt } => {
                if self.links.get(&route).is_some_and(|l| l.epoch == epoch) {
                    self.agent_evt(evt);
                }
            }
            Event::AgentDown { route, epoch } => self.agent_down(route, epoch),
            Event::RetryResult { route, ok } => self.retry_result(route, ok),
        }
    }

    fn current(&self, id: PaneId, seq: u64, stage: Stage) -> bool {
        self.panes
            .get(&id)
            .is_some_and(|p| p.seq == seq && p.stage == stage)
    }

    fn send(&self, client: ClientId, msg: S2C) {
        if let Some(c) = self.clients.get(&client) {
            let _ = c.tx.send(msg);
        }
    }

    fn to_viewers(&self, pane: PaneId, msg: S2C) {
        for c in self.clients.values().filter(|c| c.visible.contains(&pane)) {
            let _ = c.tx.send(msg.clone());
        }
    }

    fn snapshot_msg(&mut self, id: PaneId) -> Option<S2C> {
        let p = self.panes.get_mut(&id)?;
        let (rows, cols) = p.term.size();
        Some(S2C::Snapshot {
            pane: id,
            rows,
            cols,
            data: p.term.snapshot(),
        })
    }

    // ---- clients -------------------------------------------------------

    fn client_msg(&mut self, id: ClientId, msg: C2S) {
        match msg {
            C2S::Hello { proto, rows, cols } => {
                if let Err(e) = check_proto(proto) {
                    self.send(id, S2C::Exit(e.to_string()));
                    self.clients.remove(&id);
                    return;
                }
                self.size = (rows, cols);
                if let Some(c) = self.clients.get_mut(&id) {
                    c.attached = true;
                }
                self.send(
                    id,
                    S2C::Hello {
                        proto: PROTO_VERSION,
                    },
                );
                if self.windows.is_empty() {
                    self.add_window(Route::local());
                }
                self.sync();
            }
            C2S::Open {
                proto,
                target,
                relative,
                from_pane,
            } => {
                let res = check_proto(proto).and_then(|_| {
                    let base = from_pane
                        .and_then(|p| self.panes.get(&p))
                        .map(|p| p.route.clone())
                        .unwrap_or_default();
                    let r = Route::parse(&target)?;
                    let r = if relative { r.relative_to(&base) } else { r };
                    self.add_window(r.clone());
                    Ok(r.label())
                });
                self.send(id, S2C::OpenResult(res.map_err(|e| e.to_string())));
                self.sync();
            }
            C2S::KillServer { .. } => self.quit = true,
            C2S::Input(data) => {
                if let Some(focus) = self.windows.get(self.active).map(|w| w.focus) {
                    self.pane_input(focus, &data);
                }
            }
            C2S::Resize { rows, cols } => {
                self.size = (rows, cols);
                self.sync();
            }
            C2S::Command(cmd) => {
                if let Err(e) = self.command(cmd) {
                    self.send(id, S2C::Message(e.to_string()));
                }
                self.sync();
            }
            C2S::Confirm { id: cid, yes } => {
                if let Some(route) = self.pending.remove(&cid)
                    && yes
                {
                    self.add_window(route);
                    self.sync();
                }
            }
        }
    }

    fn area(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.size.1,
            h: self.size.0.saturating_sub(1),
        }
    }

    fn rects(&self) -> Vec<(PaneId, Rect)> {
        match self.windows.get(self.active) {
            None => vec![],
            Some(w) if w.zoomed => Node::Leaf(w.focus).rects(self.area()),
            Some(w) => w.root.rects(self.area()),
        }
    }

    /// Give every visible pane its size.
    fn layout(&mut self) {
        for (id, r) in self.rects() {
            self.resize_pane(id, r.h, r.w);
        }
    }

    fn resize_pane(&mut self, id: PaneId, rows: u16, cols: u16) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if p.term.size() == (rows, cols) {
            return;
        }
        p.term.resize(rows, cols);
        if let Some(pty) = &p.pty {
            pty.resize(rows, cols);
        }
        if p.stage == Stage::Agent {
            let route = p.route.clone();
            self.to_agent(&route, PaneReq::Resize { id, rows, cols });
        }
    }

    /// Bring sizes and every attached client up to date.
    fn sync(&mut self) {
        if self.windows.is_empty() {
            if self.started {
                for c in self.clients.values() {
                    let _ = c.tx.send(S2C::Exit("[exited]".into()));
                }
                self.quit = true;
            }
            return;
        }
        self.layout();
        let view = self.view();
        let now: HashSet<PaneId> = view.panes.iter().map(|p| p.id).collect();
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.attached)
            .map(|(id, _)| *id)
            .collect();
        for cid in ids {
            let new: Vec<PaneId> = now
                .difference(&self.clients[&cid].visible)
                .copied()
                .collect();
            for p in new {
                if let Some(m) = self.snapshot_msg(p) {
                    self.send(cid, m);
                }
            }
            let c = self.clients.get_mut(&cid).unwrap();
            c.visible = now.clone();
            let _ = c.tx.send(S2C::View(view.clone()));
        }
    }

    fn window_name(&self, w: &Window) -> String {
        if let Some(n) = &w.name {
            return n.clone();
        }
        match self.panes.get(&w.focus) {
            Some(p) if !p.route.is_local() => p.route.label(),
            _ => shell_name(),
        }
    }

    fn view(&self) -> View {
        let w = &self.windows[self.active];
        View {
            rows: self.size.0,
            cols: self.size.1,
            windows: self
                .windows
                .iter()
                .enumerate()
                .map(|(i, w)| WinInfo {
                    index: w.index,
                    name: self.window_name(w),
                    active: i == self.active,
                    last: Some(w.index) == self.last_active,
                })
                .collect(),
            panes: self
                .rects()
                .into_iter()
                .filter_map(|(id, r)| {
                    let p = self.panes.get(&id)?;
                    let state = match p.stage {
                        Stage::Starting | Stage::Connecting | Stage::Probing => "connecting",
                        Stage::Local => "local",
                        Stage::Ssh => "ssh",
                        Stage::Agent => "agent",
                        Stage::Reconnecting => "reconnecting",
                        Stage::Dead => "dead",
                    };
                    Some(PaneInfo {
                        id,
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                        label: p.route.label(),
                        state: state.into(),
                    })
                })
                .collect(),
            focus: w.focus,
            zoomed: w.zoomed,
        }
    }

    // ---- windows and panes ---------------------------------------------

    fn new_pane(&mut self, route: Route) -> PaneId {
        self.next_id += 1;
        let id = self.next_id;
        self.panes.insert(
            id,
            Pane {
                route,
                term: Term::new(24, 80, self.cfg.scrollback),
                seq: 0,
                stage: Stage::Dead,
                pty: None,
                agent_spawned: false,
                agent_live: false,
                typed: Vec::new(),
                hop: 0,
            },
        );
        id
    }

    fn add_window_with(&mut self, pane: PaneId) {
        let index = (0..)
            .find(|i| self.windows.iter().all(|w| w.index != *i))
            .unwrap();
        let pos = self
            .windows
            .iter()
            .position(|w| w.index > index)
            .unwrap_or(self.windows.len());
        if !self.windows.is_empty() {
            self.last_active = Some(self.windows[self.active].index);
        }
        self.windows.insert(
            pos,
            Window {
                index,
                name: None,
                root: Node::Leaf(pane),
                focus: pane,
                last_focus: None,
                zoomed: false,
            },
        );
        self.active = pos;
        self.started = true;
    }

    fn add_window(&mut self, route: Route) {
        let id = self.new_pane(route);
        self.add_window_with(id);
        self.layout();
        self.start_pane(id);
    }

    fn select(&mut self, pos: usize) {
        if pos != self.active && pos < self.windows.len() {
            self.last_active = Some(self.windows[self.active].index);
            self.active = pos;
        }
    }

    fn focus(&mut self, id: PaneId) {
        let w = &mut self.windows[self.active];
        if w.focus != id {
            w.last_focus = Some(w.focus);
            w.focus = id;
            w.zoomed = false;
        }
    }

    fn close_pane(&mut self, id: PaneId) {
        let Some(p) = self.panes.remove(&id) else {
            return;
        };
        if p.agent_spawned {
            self.to_agent(&p.route, PaneReq::Kill { id });
        }
        if !self.panes.values().any(|q| q.route == p.route) {
            self.links.remove(&p.route);
        }
        let Some(pos) = self.windows.iter().position(|w| w.root.contains(id)) else {
            return;
        };
        let active_index = self.windows[self.active].index;
        let w = &mut self.windows[pos];
        match std::mem::replace(&mut w.root, Node::Leaf(0)).remove(id) {
            Some(root) => {
                w.root = root;
                w.zoomed = false;
                if w.last_focus == Some(id) {
                    w.last_focus = None;
                }
                if w.focus == id {
                    w.focus = w
                        .last_focus
                        .take()
                        .filter(|f| w.root.contains(*f))
                        .unwrap_or_else(|| w.root.panes()[0]);
                }
            }
            None => {
                let gone = self.windows.remove(pos).index;
                if self.last_active == Some(gone) {
                    self.last_active = None;
                }
                if self.windows.is_empty() {
                    return;
                }
                self.active = if gone == active_index {
                    // Go back to the last window, else the nearest.
                    let last = self.last_active.take();
                    self.windows
                        .iter()
                        .position(|w| Some(w.index) == last)
                        .unwrap_or(pos.min(self.windows.len() - 1))
                } else {
                    self.windows
                        .iter()
                        .position(|w| w.index == active_index)
                        .unwrap()
                };
            }
        }
    }

    fn note(&mut self, id: PaneId, msg: &str) {
        let text = format!("\r\n\x1b[m\x1b[1;33m[peermux: {msg}]\x1b[m\r\n").into_bytes();
        if let Some(p) = self.panes.get_mut(&id) {
            p.term.feed(&text);
            self.to_viewers(
                id,
                S2C::Output {
                    pane: id,
                    data: text,
                },
            );
        }
    }

    fn die(&mut self, id: PaneId, msg: &str) {
        if let Some(p) = self.panes.get_mut(&id) {
            p.stage = Stage::Dead;
            p.pty = None;
        }
        self.note(id, &format!("{msg} — press Enter to reconnect"));
    }

    // ---- pane lifecycle --------------------------------------------------

    fn spawn_pty(&mut self, id: PaneId, argv: Vec<String>, stage: Stage) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.seq += 1;
        let seq = p.seq;
        let (rows, cols) = p.term.size();
        let env = vec![
            (
                "PEERMUX".to_string(),
                self.socket.to_string_lossy().into_owned(),
            ),
            ("PEERMUX_PANE".to_string(), id.to_string()),
        ];
        let (otx, etx) = (self.tx.clone(), self.tx.clone());
        let res = Pty::spawn(
            &argv,
            &env,
            rows,
            cols,
            move |data| {
                let _ = otx.blocking_send(Event::PaneOutput { id, seq, data });
            },
            move |code| {
                let _ = etx.blocking_send(Event::PaneExit { id, seq, code });
            },
        );
        match res {
            Ok(pty) => {
                // Typed-ahead keys are for a shell, never for a password prompt.
                if stage != Stage::Connecting && !p.typed.is_empty() {
                    pty.write(&std::mem::take(&mut p.typed));
                }
                p.pty = Some(pty);
                p.stage = stage;
            }
            Err(e) => self.die(id, &format!("{e:#}")),
        }
    }

    fn start_pane(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.pty = None;
        if p.route.is_local() {
            self.spawn_pty(id, shell_argv(), Stage::Local);
            return;
        }
        p.hop = 0;
        let label = p.route.label();
        self.routes.extend(p.route.prefixes());
        self.note(id, &format!("connecting to {label}"));
        self.connect_step(id);
    }

    /// Bring up the shared connection of each hop in turn, nearest first, so
    /// each is authenticated once and reused by everything behind it.
    fn connect_step(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.pty = None;
        let hops = p.route.prefixes();
        if p.hop >= hops.len() {
            return self.after_master(id);
        }
        p.seq += 1;
        p.stage = Stage::Starting;
        let (seq, argv, tx) = (p.seq, self.ssh.check(&hops[p.hop]), self.tx.clone());
        tokio::spawn(async move {
            let ok = run_quiet(&argv, Duration::from_secs(5))
                .await
                .is_some_and(|(ok, _)| ok);
            let _ = tx.send(Event::MasterChecked { id, seq, ok }).await;
        });
    }

    /// The shared connection is up: decide between agent and plain ssh.
    fn after_master(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.pty = None;
        if !self.cfg.ssh.agent {
            return self.proceed(id, false);
        }
        if let Some(agent) = self.agent_cache.get(&p.route).copied() {
            return self.proceed(id, agent);
        }
        p.seq += 1;
        p.stage = Stage::Probing;
        let (seq, argv, tx) = (p.seq, self.ssh.agent(&p.route, "--probe"), self.tx.clone());
        tokio::spawn(async move {
            let want = format!("peermux-agent {PROTO_VERSION}");
            let agent = run_quiet(&argv, Duration::from_secs(10))
                .await
                .is_some_and(|(ok, out)| ok && out.trim() == want);
            let _ = tx.send(Event::Probed { id, seq, agent }).await;
        });
    }

    fn proceed(&mut self, id: PaneId, agent: bool) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let route = p.route.clone();
        if agent {
            p.seq += 1;
            p.stage = Stage::Agent;
            let (rows, cols) = p.term.size();
            let req = if p.agent_spawned {
                PaneReq::Attach { id }
            } else {
                PaneReq::Spawn { id, rows, cols }
            };
            p.agent_spawned = true;
            let typed = std::mem::take(&mut p.typed);
            self.ensure_link(&route);
            self.to_agent(&route, req);
            if !typed.is_empty() {
                self.to_agent(&route, PaneReq::Input { id, data: typed });
            }
        } else {
            let argv = self.ssh.shell(&route);
            self.spawn_pty(id, argv, Stage::Ssh);
        }
        self.sync();
    }

    fn pane_input(&mut self, id: PaneId, data: &[u8]) {
        let Some(p) = self.panes.get(&id) else { return };
        match p.stage {
            Stage::Local | Stage::Ssh | Stage::Connecting => {
                if let Some(pty) = &p.pty {
                    pty.write(data);
                }
            }
            Stage::Agent => {
                let route = p.route.clone();
                self.to_agent(
                    &route,
                    PaneReq::Input {
                        id,
                        data: data.to_vec(),
                    },
                );
            }
            Stage::Dead | Stage::Reconnecting => {
                if data.contains(&b'\r') || data.contains(&b'\n') {
                    self.start_pane(id);
                    self.sync();
                }
            }
            Stage::Starting | Stage::Probing => {
                if let Some(p) = self
                    .panes
                    .get_mut(&id)
                    .filter(|p| p.typed.len() + data.len() <= 65536)
                {
                    p.typed.extend_from_slice(data);
                }
            }
        }
    }

    fn pane_output(&mut self, id: PaneId, seq: u64, data: &[u8]) {
        let Some(p) = self.panes.get_mut(&id).filter(|p| p.seq == seq) else {
            return;
        };
        let out = p.term.feed(data);
        if !out.replies.is_empty()
            && let Some(pty) = &p.pty
        {
            pty.write(&out.replies);
        }
        self.to_viewers(
            id,
            S2C::Output {
                pane: id,
                data: data.to_vec(),
            },
        );
        if out.resync
            && let Some(m) = self.snapshot_msg(id)
        {
            self.to_viewers(id, m);
        }
        for req in out.requests {
            self.request(id, req);
        }
    }

    fn pane_exit(&mut self, id: PaneId, seq: u64, code: Option<u32>) {
        let Some(p) = self.panes.get(&id).filter(|p| p.seq == seq) else {
            return;
        };
        match (&p.stage, code) {
            (Stage::Connecting, Some(0)) => {
                self.panes.get_mut(&id).unwrap().hop += 1;
                return self.connect_step(id);
            }
            (Stage::Connecting, _) => self.die(id, "could not connect"),
            (Stage::Ssh, c) if c != Some(0) => self.die(id, "connection lost"),
            (Stage::Local | Stage::Ssh, _) => self.close_pane(id),
            _ => return,
        }
        self.sync();
    }

    // ---- agents ----------------------------------------------------------

    fn to_agent(&self, route: &Route, req: PaneReq) {
        if let Some(tx) = self.links.get(route).and_then(|l| l.tx.as_ref()) {
            let _ = tx.send(ToAgent::Req(req));
        }
    }

    fn ensure_link(&mut self, route: &Route) {
        let link = self.links.entry(route.clone()).or_insert(Link {
            tx: None,
            epoch: 0,
            up: false,
            backoff: 0,
            retrying: false,
        });
        if link.tx.is_some() {
            return;
        }
        link.epoch += 1;
        link.up = false;
        let (tx, rx) = mpsc::unbounded_channel();
        link.tx = Some(tx);
        tokio::spawn(agent_bridge(
            self.ssh.agent(route, "--stdio"),
            self.owner.clone(),
            route.clone(),
            link.epoch,
            rx,
            self.tx.clone(),
        ));
    }

    fn agent_evt(&mut self, evt: PaneEvt) {
        match evt {
            PaneEvt::Output { id, data } => {
                let Some(p) = self.panes.get_mut(&id).filter(|p| p.stage == Stage::Agent) else {
                    return;
                };
                // The agent already answered queries and reports requests itself.
                let out = p.term.feed(&data);
                self.to_viewers(id, S2C::Output { pane: id, data });
                if out.resync
                    && let Some(m) = self.snapshot_msg(id)
                {
                    self.to_viewers(id, m);
                }
            }
            PaneEvt::Snapshot {
                id,
                rows,
                cols,
                data,
            } => {
                let Some(p) = self.panes.get_mut(&id).filter(|p| p.stage == Stage::Agent) else {
                    return;
                };
                let want = p.term.size();
                p.term = Term::new(rows, cols, self.cfg.scrollback);
                p.term.feed(&data);
                p.agent_live = true;
                self.to_viewers(
                    id,
                    S2C::Snapshot {
                        pane: id,
                        rows,
                        cols,
                        data,
                    },
                );
                self.resize_pane(id, want.0, want.1);
                self.sync();
            }
            PaneEvt::Exit { id, .. } => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.agent_spawned = false;
                }
                self.close_pane(id);
                self.sync();
            }
            PaneEvt::Gone { id } => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.agent_spawned = false;
                    p.agent_live = false;
                    self.die(id, "the remote session is gone");
                    self.sync();
                }
            }
            PaneEvt::Request { id, payload } => self.request(id, payload),
        }
    }

    fn agent_down(&mut self, route: Route, epoch: u64) {
        let Some(link) = self.links.get_mut(&route).filter(|l| l.epoch == epoch) else {
            return;
        };
        link.tx = None;
        let was_up = std::mem::replace(&mut link.up, false);
        let ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.route == route && p.stage == Stage::Agent)
            .map(|(id, _)| *id)
            .collect();
        let mut waiting = false;
        for id in ids {
            let p = self.panes.get_mut(&id).unwrap();
            if !p.agent_live && !was_up {
                // The agent never answered: this host is served by plain ssh.
                self.agent_cache.insert(route.clone(), false);
                p.agent_spawned = false;
                self.proceed(id, false);
            } else {
                if !p.agent_live {
                    p.agent_spawned = false;
                }
                p.stage = Stage::Reconnecting;
                waiting = true;
                self.note(id, "connection lost; reconnecting (Enter to retry now)");
            }
        }
        if waiting {
            self.schedule_retry(&route);
        }
        self.sync();
    }

    fn schedule_retry(&mut self, route: &Route) {
        let Some(link) = self.links.get_mut(route) else {
            return;
        };
        if link.retrying {
            return;
        }
        link.retrying = true;
        link.backoff = (link.backoff * 2).clamp(1, 30);
        let steps: Vec<_> = route
            .prefixes()
            .iter()
            .map(|r| (self.ssh.check(r), self.ssh.master(r, true)))
            .collect();
        let (delay, tx, route) = (link.backoff, self.tx.clone(), route.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            let mut ok = true;
            for (check, master) in steps {
                ok = run_quiet(&check, Duration::from_secs(5))
                    .await
                    .is_some_and(|(ok, _)| ok)
                    || run_quiet(&master, Duration::from_secs(20))
                        .await
                        .is_some_and(|(ok, _)| ok);
                if !ok {
                    break;
                }
            }
            let _ = tx.send(Event::RetryResult { route, ok }).await;
        });
    }

    fn retry_result(&mut self, route: Route, ok: bool) {
        let Some(link) = self.links.get_mut(&route) else {
            return;
        };
        link.retrying = false;
        let ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.route == route && p.stage == Stage::Reconnecting)
            .map(|(id, _)| *id)
            .collect();
        if ids.is_empty() {
            return;
        }
        if !ok {
            return self.schedule_retry(&route);
        }
        for id in ids {
            self.proceed(id, true);
        }
    }

    /// A request a program in a pane made through the private OSC. It can
    /// only ever open an ssh target, and only after the user agrees.
    fn request(&mut self, id: PaneId, payload: Vec<String>) {
        let Some(p) = self.panes.get(&id) else { return };
        let [verb, mode, target] = payload.as_slice() else {
            return;
        };
        if verb != "open" || !(mode == "rel" || mode == "abs") {
            return;
        }
        let Ok(r) = Route::parse(target) else { return };
        let route = if mode == "rel" {
            r.relative_to(&p.route)
        } else {
            r
        };
        if route.is_local() {
            return;
        }
        let from = p.route.label();
        if self.cfg.osc.allow.iter().any(|a| a == "*" || *a == from) {
            self.add_window(route);
            self.sync();
        } else if self.pending.len() < 8 {
            self.next_id += 1;
            let text = format!(
                "a program on {from} asks to open {} — allow? (y/n)",
                route.label()
            );
            for c in self.clients.values().filter(|c| c.attached) {
                let _ = c.tx.send(S2C::Confirm {
                    id: self.next_id,
                    text: text.clone(),
                });
            }
            self.pending.insert(self.next_id, route);
        }
    }

    // ---- commands --------------------------------------------------------

    fn target(&self, target: Option<String>, relative: bool, default_here: bool) -> Result<Route> {
        let here = self
            .windows
            .get(self.active)
            .and_then(|w| self.panes.get(&w.focus))
            .map(|p| p.route.clone())
            .unwrap_or_default();
        Ok(match target {
            None if relative || default_here => here,
            None => Route::local(),
            Some(t) => {
                let r = Route::parse(&t)?;
                if relative { r.relative_to(&here) } else { r }
            }
        })
    }

    fn command(&mut self, cmd: Command) -> Result<()> {
        if self.windows.is_empty() {
            bail!("no windows");
        }
        let focus = self.windows[self.active].focus;
        match cmd {
            Command::NewWindow { target, relative } => {
                let r = self.target(target, relative, false)?;
                self.add_window(r);
            }
            Command::SplitWindow {
                horizontal,
                target,
                relative,
            } => {
                let r = self.target(target, relative, self.cfg.split_inherits_route)?;
                let id = self.new_pane(r);
                let w = &mut self.windows[self.active];
                w.zoomed = false;
                w.root.split(focus, id, horizontal);
                self.focus(id);
                self.layout();
                self.start_pane(id);
            }
            Command::SelectPane(sel) => {
                let order = self.windows[self.active].root.panes();
                let i = order.iter().position(|p| *p == focus).unwrap_or(0);
                let to = match sel {
                    PaneSel::Dir(d) => {
                        let w = &self.windows[self.active];
                        neighbor(&w.root.rects(self.area()), focus, d)
                    }
                    PaneSel::Next => Some(order[(i + 1) % order.len()]),
                    PaneSel::Prev => Some(order[(i + order.len() - 1) % order.len()]),
                    PaneSel::Last => self.windows[self.active].last_focus,
                };
                if let Some(to) = to {
                    self.focus(to);
                }
            }
            Command::NextWindow => self.select((self.active + 1) % self.windows.len()),
            Command::PreviousWindow => {
                self.select((self.active + self.windows.len() - 1) % self.windows.len())
            }
            Command::LastWindow => {
                let pos = self
                    .windows
                    .iter()
                    .position(|w| Some(w.index) == self.last_active)
                    .ok_or_else(|| anyhow!("no last window"))?;
                self.select(pos);
            }
            Command::SelectWindow(n) => {
                let pos = self
                    .windows
                    .iter()
                    .position(|w| w.index == n)
                    .ok_or_else(|| anyhow!("can't find window: {n}"))?;
                self.select(pos);
            }
            Command::KillPane => self.close_pane(focus),
            Command::KillWindow => {
                for id in self.windows[self.active].root.panes() {
                    self.close_pane(id);
                }
            }
            Command::KillServer => self.quit = true,
            Command::Zoom => {
                let w = &mut self.windows[self.active];
                w.zoomed = !w.zoomed && w.root.panes().len() > 1;
            }
            Command::ResizePane(dir, n) => {
                let area = self.area();
                self.windows[self.active].root.resize(area, focus, dir, n);
            }
            Command::RenameWindow(name) => {
                self.windows[self.active].name = (!name.is_empty()).then_some(name)
            }
            Command::SwapPane { up } => {
                let w = &mut self.windows[self.active];
                let order = w.root.panes();
                let i = order.iter().position(|p| *p == focus).unwrap_or(0);
                let other = order[(i + if up { order.len() - 1 } else { 1 }) % order.len()];
                if other != focus {
                    // Swap through a placeholder id.
                    w.root.swap(focus, 0);
                    w.root.swap(other, focus);
                    w.root.swap(0, other);
                }
            }
            Command::BreakPane => {
                let w = &mut self.windows[self.active];
                if w.root.panes().len() < 2 {
                    bail!("can't break with only one pane");
                }
                w.root = std::mem::replace(&mut w.root, Node::Leaf(0))
                    .remove(focus)
                    .unwrap();
                w.zoomed = false;
                w.focus = w
                    .last_focus
                    .take()
                    .filter(|f| w.root.contains(*f))
                    .unwrap_or_else(|| w.root.panes()[0]);
                self.add_window_with(focus);
            }
            Command::RespawnPane => match self.panes[&focus].stage {
                Stage::Dead | Stage::Reconnecting => self.start_pane(focus),
                _ => bail!("pane is still active"),
            },
            other => bail!("not a server command: {other:?}"),
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        for c in self.clients.values() {
            let _ = c.tx.send(S2C::Exit("[server exited]".into()));
        }
        for (id, p) in &self.panes {
            if p.agent_spawned {
                self.to_agent(&p.route, PaneReq::Kill { id: *id });
            }
        }
        self.panes.clear();
        // Do not leave shared ssh connections behind.
        let closing: Vec<_> = self
            .routes
            .iter()
            .filter_map(|r| {
                let argv = self.ssh.exit(r);
                std::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()
            })
            .collect();
        for mut c in closing {
            let _ = c.wait();
        }
    }
}
