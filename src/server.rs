//! The local daemon: owns windows, panes and their terminal state; clients
//! attach and detach.

use crate::command::{Command, PaneSel, SwitchTo};
use crate::config::Config;
use crate::layout::{LAYOUTS, Node, Rect, neighbor};
use crate::proto::*;
use crate::pty::{Pty, shell_argv};
use crate::route::Route;
use crate::ssh::{Ssh, ensure_masters, run_quiet};
use crate::term::Term;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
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
    /// Titles changed a while ago: time to show them.
    Titles,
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
    /// When its current process was started.
    started: Instant,
    /// Opened from outside: programs other than the attached terminal may
    /// type into it, read it and close it.
    outside: bool,
    /// How much it has printed.
    out_bytes: u64,
    /// The title its program gave its terminal, if any: what its tab is
    /// called while the user has not named it.
    title: Option<String>,
}

struct Window {
    index: usize,
    name: Option<String>,
    root: Node,
    focus: PaneId,
    last_focus: Option<PaneId>,
    zoomed: bool,
    /// Where `next-layout` is in its cycle.
    layout: usize,
}

struct Session {
    id: u64,
    name: String,
    windows: Vec<Window>,
    active: usize,
    last_active: Option<usize>,
    /// Made for tabs opened from outside; only such a session takes them.
    outside: bool,
}

/// What is written down so that panes held by remote agents can be picked
/// up again by a new server after this one dies.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct SavedState {
    next_id: u64,
    sessions: Vec<SavedSession>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSession {
    name: String,
    #[serde(default)]
    outside: bool,
    windows: Vec<SavedWindow>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedWindow {
    index: usize,
    name: Option<String>,
    root: Node,
    focus: PaneId,
    panes: Vec<(PaneId, Vec<String>)>,
    /// The panes among them that were opened from outside.
    #[serde(default)]
    outside: Vec<PaneId>,
}

struct Client {
    tx: mpsc::UnboundedSender<S2C>,
    attached: bool,
    visible: HashSet<PaneId>,
    session: u64,
}

/// A pane's stage as the status line and `ls --json` name it.
fn state_name(stage: &Stage) -> &'static str {
    match stage {
        Stage::Starting | Stage::Connecting | Stage::Probing => "connecting",
        Stage::Local => "local",
        Stage::Ssh => "ssh",
        Stage::Agent => "agent",
        Stage::Reconnecting => "reconnecting",
        Stage::Dead => "dead",
    }
}

/// May a program other than the attached terminal type into, read or close
/// a pane? Its own panes, the ones opened from outside; every pane only
/// when the configuration says so.
fn outside_may(pane_outside: bool, all_panes: bool) -> bool {
    pane_outside || all_panes
}

/// The most that `send-keys` types at once.
const MAX_KEYS: usize = 1 << 20;

/// Is a pane on `pane_route`, at `stage`, one that the agent reached over
/// `link_route` may speak for?
fn agent_owns(link_route: &Route, pane_route: &Route, stage: &Stage) -> bool {
    *stage == Stage::Agent && pane_route == link_route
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
    sessions: Vec<Session>,
    /// The session the event being handled is about.
    cur: usize,
    /// The user's terminal speaks the kitty keyboard protocol.
    kitty: bool,
    state_path: Option<PathBuf>,
    saved: String,
    clients: HashMap<ClientId, Client>,
    links: HashMap<Route, Link>,
    agent_cache: HashMap<Route, bool>,
    /// Every route a shared connection may exist for.
    routes: HashSet<Route>,
    pending: HashMap<u64, (Route, u64)>,
    size: (u16, u16),
    next_id: u64,
    started: bool,
    quit: bool,
    /// When a program's title last changed what the clients see, and
    /// whether a later change is waiting to be shown: a program that
    /// animates its title is followed a few times a second, not more.
    titles_at: Option<Instant>,
    titles_due: bool,
}

/// How often at most the clients are told of a title that changed.
const TITLE_EVERY: Duration = Duration::from_millis(300);

/// A name for a tab as someone gave it, checked: `None` is no name, so
/// that the tab is called after its program again.
fn tab_name(name: &str) -> Result<Option<String>> {
    let name = name.trim();
    if name.chars().any(char::is_control) || name.chars().count() > MAX_TAB_NAME {
        fail!("server.bad_tab_name", limit = MAX_TAB_NAME);
    }
    Ok((!name.is_empty()).then(|| name.to_string()))
}

const MAX_TAB_NAME: usize = 64;

pub fn socket_path(name: &str) -> Result<PathBuf> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        fail!("server.invalid_name", name = name);
    }
    Ok(crate::config::runtime_dir()?.join(format!("{name}.sock")))
}

pub async fn run(name: &str) -> Result<()> {
    let cfg = Config::load()?;
    let socket = socket_path(name)?;
    if UnixStream::connect(&socket).await.is_ok() {
        fail!("server.already_running", path = socket.display());
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).with_context(|| msg!("io.binding", path = socket.display()))?;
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
    let pid_file = socket.with_extension("pid");
    let _ = std::fs::write(&pid_file, std::process::id().to_string());
    // The same name across restarts, so a new server finds the panes that
    // remote agents still hold for the old one.
    let state_dir = crate::config::state_dir().ok();
    let owner = format!("{}-{name}", state_dir.as_deref().and_then(crate::config::machine_id).unwrap_or_else(|| std::process::id().to_string()));
    let mut s = Server {
        ssh: Ssh::new(&cfg, &runtime),
        cfg,
        socket: socket.clone(),
        owner,
        tx,
        panes: HashMap::new(),
        sessions: Vec::new(),
        cur: 0,
        kitty: false,
        state_path: state_dir.map(|d| d.join(format!("{name}.json"))),
        saved: String::new(),
        clients: HashMap::new(),
        links: HashMap::new(),
        agent_cache: HashMap::new(),
        routes: HashSet::new(),
        pending: HashMap::new(),
        size: (24, 80),
        next_id: 0,
        started: false,
        quit: false,
        titles_at: None,
        titles_due: false,
    };
    s.restore();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    // Asked to stop: everything goes. Told to die: remote panes stay with
    // their agents for the next server.
    let mut keep_remote = false;
    while !s.quit && !keep_remote {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => s.handle(ev),
                None => break,
            },
            _ = term.recv() => keep_remote = true,
            _ = hup.recv() => keep_remote = true,
        }
    }
    s.shutdown(!keep_remote);
    // What was started from inside this server does not outlive it.
    crate::web::stop_background(&socket);
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pid_file);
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
    kitty: bool,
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
            if write_frame(&mut stdin, &ToAgent::Hello { proto: PROTO_VERSION, owner, kitty }).await.is_err() {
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
                Ok(Some(FromAgent::Hello { proto })) if proto == PROTO_VERSION => Event::AgentUp { route: route.clone(), epoch },
                Ok(Some(FromAgent::Evt(evt))) => Event::AgentMsg { route: route.clone(), epoch, evt },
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
                self.clients.insert(id, Client { tx, attached: false, visible: HashSet::new(), session: 0 });
            }
            Event::ClientGone(id) => {
                self.clients.remove(&id);
            }
            Event::ClientMsg(id, msg) => self.client_msg(id, msg),
            Event::PaneOutput { id, seq, data } => self.pane_output(id, seq, &data),
            Event::Titles => {
                self.titles_due = false;
                self.titles_at = Some(Instant::now());
                self.sync();
            }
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
                    self.agent_evt(&route, evt);
                }
            }
            Event::AgentDown { route, epoch } => self.agent_down(route, epoch),
            Event::RetryResult { route, ok } => self.retry_result(route, ok),
        }
    }

    fn current(&self, id: PaneId, seq: u64, stage: Stage) -> bool {
        self.panes.get(&id).is_some_and(|p| p.seq == seq && p.stage == stage)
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
        Some(S2C::Snapshot { pane: id, rows, cols, data: p.term.snapshot() })
    }

    // ---- clients -------------------------------------------------------

    /// The current session's active window.
    fn win(&mut self) -> &mut Window {
        let s = &mut self.sessions[self.cur];
        &mut s.windows[s.active]
    }

    fn session_of(&self, pane: PaneId) -> Option<usize> {
        self.sessions.iter().position(|s| s.windows.iter().any(|w| w.root.contains(pane)))
    }

    /// Make the session holding `pane` the current one.
    fn enter(&mut self, pane: PaneId) -> bool {
        match self.session_of(pane) {
            Some(i) => {
                self.cur = i;
                true
            }
            None => false,
        }
    }

    fn enter_client(&mut self, client: ClientId) -> bool {
        let sid = self.clients.get(&client).filter(|c| c.attached).map(|c| c.session);
        match self.sessions.iter().position(|s| Some(s.id) == sid) {
            Some(i) => {
                self.cur = i;
                true
            }
            None => false,
        }
    }

    fn check_session_name(&self, name: &str) -> Result<()> {
        if name.is_empty() || name.contains([':', '.']) || name.chars().any(char::is_control) {
            fail!("server.bad_session_name", name = name);
        }
        if self.sessions.iter().any(|s| s.name == name) {
            fail!("server.duplicate_session", name = name);
        }
        Ok(())
    }

    /// A new session with one window on `route`; it becomes current.
    fn new_session(&mut self, name: Option<String>, route: Route) -> Result<u64> {
        let name = match name {
            Some(n) => n,
            None => (0..).map(|i| i.to_string()).find(|n| self.sessions.iter().all(|s| s.name != *n)).unwrap(),
        };
        self.check_session_name(&name)?;
        self.next_id += 1;
        let id = self.next_id;
        self.sessions.push(Session { id, name, windows: Vec::new(), active: 0, last_active: None, outside: false });
        self.cur = self.sessions.len() - 1;
        self.add_window(route);
        Ok(id)
    }

    fn set_kitty(&mut self, kitty: bool) {
        if self.kitty == kitty {
            return;
        }
        self.kitty = kitty;
        for p in self.panes.values_mut() {
            p.term.set_kitty_ok(kitty);
        }
        for tx in self.links.values().filter_map(|l| l.tx.as_ref()) {
            let _ = tx.send(ToAgent::Caps { kitty });
        }
    }

    fn client_msg(&mut self, id: ClientId, msg: C2S) {
        match msg {
            C2S::Hello { proto, rows, cols, kitty, session } => {
                let found = check_proto(proto).and_then(|_| {
                    self.size = (rows, cols);
                    self.set_kitty(kitty);
                    match session {
                        // Not into a session made for outside programs: what
                        // is typed and shown there is theirs to read. That
                        // one is entered by name only.
                        SessionReq::Default => match self.sessions.iter().find(|s| !s.outside) {
                            Some(s) => Ok(s.id),
                            None => self.new_session(None, Route::local()),
                        },
                        SessionReq::Named(n) => {
                            self.sessions.iter().find(|s| s.name == n).map(|s| s.id).ok_or_else(|| err!("server.no_session", name = n))
                        }
                        SessionReq::New(n) => self.new_session(n, Route::local()),
                    }
                });
                match found {
                    Ok(sid) => {
                        if let Some(c) = self.clients.get_mut(&id) {
                            c.attached = true;
                            c.session = sid;
                        }
                        self.send(id, S2C::Hello { proto: SERVER_LEVEL });
                    }
                    Err(e) => {
                        self.send(id, S2C::Exit(e.to_string()));
                        self.clients.remove(&id);
                    }
                }
                self.sync();
            }
            C2S::Open { proto, target, relative, from_pane } => {
                let res = check_proto(proto).and_then(|_| {
                    let base = from_pane.and_then(|p| self.panes.get(&p)).map(|p| p.route.clone()).unwrap_or_default();
                    let r = crate::alias::resolve(&target)?;
                    let r = if relative { r.relative_to(&base) } else { r };
                    if from_pane.is_some_and(|p| self.enter(p)) {
                        self.add_window(r.clone());
                    } else if let Some(i) = self.sessions.iter().position(|s| !s.outside) {
                        self.cur = i;
                        self.add_window(r.clone());
                    } else {
                        self.new_session(None, r.clone())?;
                    }
                    Ok(r.label())
                });
                self.send(id, S2C::OpenResult(res.map_err(|e| e.to_string())));
                self.sync();
            }
            C2S::Tree { proto } => {
                if check_proto(proto).is_ok() {
                    self.send(id, S2C::Tree(self.tree()));
                }
            }
            C2S::OpenDetached { proto, target, session } => {
                let res = check_proto(proto).and_then(|_| self.open_detached(&target, session));
                self.send(id, S2C::Opened(res.map_err(|e| e.to_string())));
                self.sync();
            }
            C2S::Auth { proto, target } => {
                let res = check_proto(proto).and_then(|_| self.open_for_auth(&target));
                self.send(id, S2C::Opened(res.map_err(|e| e.to_string())));
                self.sync();
            }
            C2S::Control { proto, pane, op } => {
                let res = check_proto(proto).and_then(|_| self.control(pane, op));
                // The answer first: if that was the last pane, the server
                // says goodbye to everyone next.
                self.send(id, S2C::Controlled(res.map_err(|e| e.to_string())));
                self.sync();
            }
            C2S::Notice { proto, text } => {
                let res = check_proto(proto).map(|_| {
                    let text: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
                    for c in self.clients.values().filter(|c| c.attached) {
                        let _ = c.tx.send(S2C::Message(text.clone()));
                    }
                    ControlOut::Done
                });
                self.send(id, S2C::Controlled(res.map_err(|e| e.to_string())));
            }
            C2S::List { .. } => {
                let lines = self
                    .sessions
                    .iter()
                    .map(|s| {
                        let attached = self.clients.values().any(|c| c.attached && c.session == s.id);
                        msg!("server.session_line", name = &s.name, count = s.windows.len(), attached = attached)
                    })
                    .collect();
                self.send(id, S2C::Sessions(lines));
            }
            C2S::KillServer { .. } => self.quit = true,
            C2S::Input(data) => {
                if self.enter_client(id) {
                    let s = &self.sessions[self.cur];
                    let focus = s.windows[s.active].focus;
                    self.pane_input(focus, &data);
                }
            }
            // Only into a pane this client is looking at.
            C2S::InputTo { pane, data } => {
                if self.enter_client(id) && self.rects().iter().any(|(p, _)| *p == pane) {
                    self.pane_input(pane, &data);
                }
            }
            C2S::MoveDivider { pane, horizontal, to } => {
                if self.enter_client(id) {
                    let area = self.area();
                    let w = self.win();
                    if !w.zoomed {
                        w.root.move_divider(area, pane, horizontal, to);
                    }
                    self.sync();
                }
            }
            C2S::Resize { rows, cols } => {
                self.size = (rows, cols);
                self.sync();
            }
            C2S::Command(cmd) => {
                if self.enter_client(id)
                    && let Err(e) = self.command(id, cmd)
                {
                    self.send(id, S2C::Message(e.to_string()));
                }
                self.sync();
            }
            C2S::Confirm { id: cid, yes } => {
                if let Some((route, sid)) = self.pending.remove(&cid)
                    && yes
                {
                    match self.sessions.iter().position(|s| s.id == sid) {
                        Some(i) => {
                            self.cur = i;
                            self.add_window(route);
                        }
                        None => {
                            let _ = self.new_session(None, route);
                        }
                    }
                    self.sync();
                }
            }
        }
    }

    // ---- for programs ---------------------------------------------------

    fn tree(&self) -> Vec<TreeSession> {
        let pane = |id: PaneId, w: &Window| {
            let p = self.panes.get(&id)?;
            let (rows, cols) = p.term.size();
            Some(TreePane {
                id,
                route: p.route.0.clone(),
                label: p.route.label(),
                state: state_name(&p.stage).into(),
                rows,
                cols,
                focused: id == w.focus,
                outside: p.outside,
            })
        };
        self.sessions
            .iter()
            .map(|s| TreeSession {
                name: s.name.clone(),
                attached: self.clients.values().any(|c| c.attached && c.session == s.id),
                outside: s.outside,
                windows: s
                    .windows
                    .iter()
                    .enumerate()
                    .map(|(i, w)| TreeWindow {
                        index: w.index,
                        name: self.window_name(w),
                        active: i == s.active,
                        panes: w.root.panes().into_iter().filter_map(|id| pane(id, w)).collect(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// A tab for a program that is not the attached terminal. It goes into
    /// a session made for such tabs, never among the user's own, and its
    /// pane is marked as the program's to control.
    fn open_detached(&mut self, target: &str, session: Option<String>) -> Result<Opened> {
        let route = crate::alias::resolve(target)?;
        let name = session.unwrap_or_else(|| self.cfg.control.session.clone());
        match self.sessions.iter().position(|s| s.name == name) {
            Some(i) if self.sessions[i].outside => {
                self.cur = i;
                self.add_window(route.clone());
            }
            Some(_) => fail!("control.session_is_yours", name = name),
            None => {
                self.new_session(Some(name.clone()), route.clone())?;
                self.sessions[self.cur].outside = true;
            }
        }
        let s = &self.sessions[self.cur];
        let (pane, window) = (s.windows[s.active].focus, s.windows[s.active].index);
        if let Some(p) = self.panes.get_mut(&pane) {
            p.outside = true;
        }
        Ok(Opened { pane, session: name, window, target: route.label() })
    }

    /// A program cannot reach a route without a password or another answer
    /// only a person can give: open it as a tab in front of them, in their
    /// own session, and say why. The pane is theirs, not the program's.
    fn open_for_auth(&mut self, target: &str) -> Result<Opened> {
        let route = Route::parse(target)?;
        if route.is_local() {
            fail!("alias.local");
        }
        let Some(sid) = self.clients.iter().filter(|(_, c)| c.attached).min_by_key(|(id, _)| **id).map(|(_, c)| c.session) else {
            fail!("server.auth_nobody");
        };
        let Some(i) = self.sessions.iter().position(|s| s.id == sid) else { fail!("server.auth_nobody") };
        // The tab does not take the keyboard: what the user is typing just
        // now must not end up in a password prompt. They go to it
        // themselves; it is the last window, so `last-window` leads there.
        self.cur = i;
        let before = self.sessions[i].windows[self.sessions[i].active].index;
        self.add_window(route.clone());
        let s = &mut self.sessions[i];
        let (pane, window, session) = (s.windows[s.active].focus, s.windows[s.active].index, s.name.clone());
        if let Some(pos) = s.windows.iter().position(|w| w.index == before) {
            s.active = pos;
            s.last_active = Some(window);
        }
        let notice = msg!("server.auth_notice", target = route.label(), window = window);
        for c in self.clients.values().filter(|c| c.attached && c.session == sid) {
            let _ = c.tx.send(S2C::Message(notice.clone()));
        }
        Ok(Opened { pane, session, window, target: route.label() })
    }

    fn control(&mut self, pane: PaneId, op: ControlOp) -> Result<ControlOut> {
        let all = self.cfg.control.all_panes;
        let Some(p) = self.panes.get_mut(&pane) else { fail!("control.no_pane", pane = pane) };
        if !outside_may(p.outside, all) {
            fail!("control.not_yours", pane = pane);
        }
        match op {
            ControlOp::Keys(bytes) => {
                if bytes.len() > MAX_KEYS {
                    fail!("control.too_much", limit = MAX_KEYS);
                }
                self.pane_input(pane, &bytes);
            }
            ControlOp::Capture { history } => {
                let (rows, cols) = p.term.size();
                let (cursor_row, cursor_col) = p.term.cursor();
                return Ok(ControlOut::Screen(Captured {
                    pane,
                    text: p.term.text(history as usize),
                    rows,
                    cols,
                    cursor_row,
                    cursor_col,
                    state: state_name(&p.stage).into(),
                    output_bytes: p.out_bytes,
                }));
            }
            ControlOp::Kill => self.close_pane(pane),
            ControlOp::Rename(name) => {
                let name = tab_name(&name)?;
                let Some(w) = self.sessions.iter_mut().flat_map(|s| s.windows.iter_mut()).find(|w| w.root.contains(pane)) else {
                    fail!("control.no_pane", pane = pane)
                };
                w.name = name;
            }
        }
        Ok(ControlOut::Done)
    }

    fn area(&self) -> Rect {
        Rect { x: 0, y: 0, w: self.size.1, h: self.size.0.saturating_sub(1) }
    }

    fn rects(&self) -> Vec<(PaneId, Rect)> {
        match self.sessions[self.cur].windows.get(self.sessions[self.cur].active) {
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

    /// Bring sizes, every attached client and the saved state up to date.
    fn sync(&mut self) {
        self.sessions.retain(|s| !s.windows.is_empty());
        if self.sessions.is_empty() {
            if self.started {
                for c in self.clients.values() {
                    let _ = c.tx.send(S2C::Exit(msg!("server.bye.exited")));
                }
                self.quit = true;
            }
            self.save_state();
            return;
        }
        // A client whose session is gone lands in the first one of the
        // user's own. If only sessions made for outside programs are left,
        // it is over for that client: it is not moved into one of those.
        let first = self.sessions.iter().find(|s| !s.outside).map(|s| s.id);
        for c in self.clients.values_mut().filter(|c| c.attached) {
            if self.sessions.iter().all(|s| s.id != c.session) {
                match first {
                    Some(id) => c.session = id,
                    None => {
                        c.attached = false;
                        let _ = c.tx.send(S2C::Exit(msg!("server.bye.exited")));
                    }
                }
            }
        }
        let keep = self.cur.min(self.sessions.len() - 1);
        for si in 0..self.sessions.len() {
            let sid = self.sessions[si].id;
            let ids: Vec<ClientId> = self.clients.iter().filter(|(_, c)| c.attached && c.session == sid).map(|(id, _)| *id).collect();
            if ids.is_empty() {
                continue;
            }
            self.cur = si;
            self.layout();
            let view = self.view();
            let now: HashSet<PaneId> = view.panes.iter().map(|p| p.id).collect();
            for cid in ids {
                let new: Vec<PaneId> = now.difference(&self.clients[&cid].visible).copied().collect();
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
        self.cur = keep;
        self.save_state();
    }

    /// Write down the panes that remote agents hold, with their windows.
    fn save_state(&mut self) {
        let Some(path) = &self.state_path else {
            return;
        };
        let held = |id: PaneId| self.panes.get(&id).is_some_and(|p| p.agent_spawned);
        let mut state = SavedState { next_id: self.next_id, sessions: Vec::new() };
        for s in &self.sessions {
            let windows: Vec<SavedWindow> = s
                .windows
                .iter()
                .filter_map(|w| {
                    let root = w.root.filter(&held)?;
                    let panes = root.panes().into_iter().map(|id| (id, self.panes[&id].route.0.clone())).collect();
                    let focus = if root.contains(w.focus) { w.focus } else { root.panes()[0] };
                    let outside = root.panes().into_iter().filter(|id| self.panes[id].outside).collect();
                    Some(SavedWindow { index: w.index, name: w.name.clone(), root, focus, panes, outside })
                })
                .collect();
            if !windows.is_empty() {
                state.sessions.push(SavedSession { name: s.name.clone(), outside: s.outside, windows });
            }
        }
        let json = if state.sessions.is_empty() { String::new() } else { serde_json::to_string(&state).unwrap_or_default() };
        if json == self.saved {
            return;
        }
        if json.is_empty() {
            let _ = std::fs::remove_file(path);
        } else {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, &json).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
        self.saved = json;
    }

    /// Pick up the panes a previous server left with remote agents.
    fn restore(&mut self) {
        let Some(text) = self.state_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) else {
            return;
        };
        let Ok(state) = serde_json::from_str::<SavedState>(&text) else {
            return;
        };
        self.next_id = state.next_id;
        let mut ids = Vec::new();
        for ss in state.sessions {
            if self.check_session_name(&ss.name).is_err() {
                continue;
            }
            let mut windows: Vec<Window> = Vec::new();
            for w in ss.windows {
                // The file is ours, but a route is never taken unchecked.
                let routes: HashMap<PaneId, Route> = w.panes.into_iter().filter_map(|(id, hops)| Some((id, Route::from_hops(hops)?))).collect();
                let panes = w.root.panes();
                let bad = |id: &PaneId| !routes.contains_key(id) || routes[id].is_local() || self.panes.contains_key(id);
                if panes.is_empty() || panes.iter().any(bad) || windows.iter().any(|x| x.index == w.index) {
                    continue;
                }
                for id in &panes {
                    self.new_pane_with(*id, routes[id].clone());
                    let p = self.panes.get_mut(id).unwrap();
                    (p.agent_spawned, p.agent_live) = (true, true);
                    p.outside = w.outside.contains(id);
                    ids.push(*id);
                }
                let focus = if panes.contains(&w.focus) { w.focus } else { panes[0] };
                windows.push(Window {
                    index: w.index,
                    name: w.name,
                    root: w.root,
                    focus,
                    last_focus: None,
                    zoomed: false,
                    layout: LAYOUTS.len() - 1,
                });
            }
            if !windows.is_empty() {
                windows.sort_by_key(|w| w.index);
                self.next_id += 1;
                self.sessions.push(Session { id: self.next_id, name: ss.name, windows, active: 0, last_active: None, outside: ss.outside });
            }
        }
        self.next_id = ids.iter().copied().max().unwrap_or(0).max(self.next_id);
        self.started = !self.sessions.is_empty();
        for id in ids {
            self.start_pane(id);
        }
    }

    fn window_name(&self, w: &Window) -> String {
        if let Some(n) = &w.name {
            return n.clone();
        }
        // What its program calls itself, if it says.
        if let Some(title) = self.panes.get(&w.focus).and_then(|p| p.title.clone()) {
            return title;
        }
        match self.panes.get(&w.focus) {
            Some(p) if !p.route.is_local() => p.route.label(),
            _ => shell_name(),
        }
    }

    fn view(&self) -> View {
        let w = &self.sessions[self.cur].windows[self.sessions[self.cur].active];
        View {
            rows: self.size.0,
            cols: self.size.1,
            windows: self.sessions[self.cur]
                .windows
                .iter()
                .enumerate()
                .map(|(i, w)| WinInfo {
                    index: w.index,
                    name: self.window_name(w),
                    active: i == self.sessions[self.cur].active,
                    last: Some(w.index) == self.sessions[self.cur].last_active,
                })
                .collect(),
            panes: self
                .rects()
                .into_iter()
                .filter_map(|(id, r)| {
                    let p = self.panes.get(&id)?;
                    Some(PaneInfo { id, x: r.x, y: r.y, w: r.w, h: r.h, label: p.route.label(), state: state_name(&p.stage).into() })
                })
                .collect(),
            focus: w.focus,
            zoomed: w.zoomed,
            session: self.sessions[self.cur].name.clone(),
            sessions: self
                .sessions
                .iter()
                .map(|s| SessInfo { name: s.name.clone(), windows: s.windows.iter().map(|w| (w.index, self.window_name(w))).collect() })
                .collect(),
        }
    }

    // ---- windows and panes ---------------------------------------------

    fn new_pane(&mut self, route: Route) -> PaneId {
        self.next_id += 1;
        self.new_pane_with(self.next_id, route)
    }

    fn new_term(&self, rows: u16, cols: u16) -> Term {
        let mut term = Term::new(rows, cols, self.cfg.scrollback);
        term.set_kitty_ok(self.kitty);
        term
    }

    fn new_pane_with(&mut self, id: PaneId, route: Route) -> PaneId {
        self.panes.insert(
            id,
            Pane {
                route,
                term: self.new_term(24, 80),
                seq: 0,
                stage: Stage::Dead,
                pty: None,
                agent_spawned: false,
                agent_live: false,
                typed: Vec::new(),
                started: Instant::now(),
                hop: 0,
                outside: false,
                out_bytes: 0,
                title: None,
            },
        );
        id
    }

    fn add_window_with(&mut self, pane: PaneId) {
        let index = (0..).find(|i| self.sessions[self.cur].windows.iter().all(|w| w.index != *i)).unwrap();
        let pos = self.sessions[self.cur].windows.iter().position(|w| w.index > index).unwrap_or(self.sessions[self.cur].windows.len());
        if !self.sessions[self.cur].windows.is_empty() {
            self.sessions[self.cur].last_active = Some(self.sessions[self.cur].windows[self.sessions[self.cur].active].index);
        }
        self.sessions[self.cur].windows.insert(
            pos,
            Window { index, name: None, root: Node::Leaf(pane), focus: pane, last_focus: None, zoomed: false, layout: LAYOUTS.len() - 1 },
        );
        self.sessions[self.cur].active = pos;
        self.started = true;
    }

    fn add_window(&mut self, route: Route) {
        let id = self.new_pane(route);
        self.add_window_with(id);
        self.layout();
        self.start_pane(id);
    }

    fn select(&mut self, pos: usize) {
        if pos != self.sessions[self.cur].active && pos < self.sessions[self.cur].windows.len() {
            self.sessions[self.cur].last_active = Some(self.sessions[self.cur].windows[self.sessions[self.cur].active].index);
            self.sessions[self.cur].active = pos;
        }
    }

    fn focus(&mut self, id: PaneId) {
        let w = self.win();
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
        if !self.enter(id) {
            return;
        }
        let pos = self.sessions[self.cur].windows.iter().position(|w| w.root.contains(id)).unwrap();
        let active_index = self.sessions[self.cur].windows[self.sessions[self.cur].active].index;
        let w = &mut self.sessions[self.cur].windows[pos];
        match std::mem::replace(&mut w.root, Node::Leaf(0)).remove(id) {
            Some(root) => {
                w.root = root;
                w.zoomed = false;
                if w.last_focus == Some(id) {
                    w.last_focus = None;
                }
                if w.focus == id {
                    w.focus = w.last_focus.take().filter(|f| w.root.contains(*f)).unwrap_or_else(|| w.root.panes()[0]);
                }
            }
            None => {
                let gone = self.sessions[self.cur].windows.remove(pos).index;
                if self.sessions[self.cur].last_active == Some(gone) {
                    self.sessions[self.cur].last_active = None;
                }
                if self.sessions[self.cur].windows.is_empty() {
                    self.sessions.remove(self.cur);
                    self.cur = 0;
                    return;
                }
                self.sessions[self.cur].active = if gone == active_index {
                    // Go back to the last window, else the nearest.
                    let last = self.sessions[self.cur].last_active.take();
                    self.sessions[self.cur]
                        .windows
                        .iter()
                        .position(|w| Some(w.index) == last)
                        .unwrap_or(pos.min(self.sessions[self.cur].windows.len() - 1))
                } else {
                    self.sessions[self.cur].windows.iter().position(|w| w.index == active_index).unwrap()
                };
            }
        }
    }

    fn note(&mut self, id: PaneId, msg: &str) {
        let text = format!("\r\n\x1b[m\x1b[1;33m{}\x1b[m\r\n", msg!("pane.note", message = msg)).into_bytes();
        if let Some(p) = self.panes.get_mut(&id) {
            p.term.feed(&text);
            self.to_viewers(id, S2C::Output { pane: id, data: text });
        }
    }

    fn die(&mut self, id: PaneId, msg: &str) {
        if let Some(p) = self.panes.get_mut(&id) {
            p.stage = Stage::Dead;
            p.pty = None;
        }
        self.note(id, &msg!("pane.reconnect_hint", reason = msg));
    }

    // ---- pane lifecycle --------------------------------------------------

    fn spawn_pty(&mut self, id: PaneId, argv: Vec<String>, stage: Stage) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.seq += 1;
        let seq = p.seq;
        let (rows, cols) = p.term.size();
        let env = vec![("PEERMUX".to_string(), self.socket.to_string_lossy().into_owned()), ("PEERMUX_PANE".to_string(), id.to_string())];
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
                p.started = Instant::now();
                // What ran here before named itself; this has not yet.
                p.title = None;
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
        self.note(id, &msg!("pane.connecting", host = &label));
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
            let ok = run_quiet(&argv, Duration::from_secs(5)).await.is_some_and(|(ok, _)| ok);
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
            let agent = run_quiet(&argv, Duration::from_secs(10)).await.is_some_and(|(ok, out)| ok && out.trim() == want);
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
            let req = if p.agent_spawned { PaneReq::Attach { id } } else { PaneReq::Spawn { id, rows, cols } };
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
                self.to_agent(&route, PaneReq::Input { id, data: data.to_vec() });
            }
            Stage::Dead | Stage::Reconnecting => {
                if data.contains(&b'\r') || data.contains(&b'\n') {
                    self.start_pane(id);
                    self.sync();
                }
            }
            Stage::Starting | Stage::Probing => {
                if let Some(p) = self.panes.get_mut(&id).filter(|p| p.typed.len() + data.len() <= 65536) {
                    p.typed.extend_from_slice(data);
                }
            }
        }
    }

    fn pane_output(&mut self, id: PaneId, seq: u64, data: &[u8]) {
        let Some(p) = self.panes.get_mut(&id).filter(|p| p.seq == seq) else {
            return;
        };
        p.out_bytes += data.len() as u64;
        let out = p.term.feed(data);
        if !out.replies.is_empty()
            && let Some(pty) = &p.pty
        {
            pty.write(&out.replies);
        }
        self.to_viewers(id, S2C::Output { pane: id, data: data.to_vec() });
        if let Some(title) = out.title {
            self.pane_title(id, title);
        }
        if out.resync
            && let Some(m) = self.snapshot_msg(id)
        {
            self.to_viewers(id, m);
        }
        for req in out.requests {
            self.request(id, req);
        }
    }

    /// A pane's program gave its terminal a title, or took it away. The
    /// clients hear of it where it changes what a tab is called, and then
    /// not at once every time.
    fn pane_title(&mut self, id: PaneId, title: String) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let title = (!title.is_empty()).then_some(title);
        if p.title == title {
            return;
        }
        p.title = title;
        let shows = self.sessions.iter().flat_map(|s| &s.windows).any(|w| w.focus == id && w.name.is_none());
        if !shows || self.titles_due {
            return;
        }
        match self.titles_at.map(|at| at.elapsed()) {
            Some(since) if since < TITLE_EVERY => {
                self.titles_due = true;
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(TITLE_EVERY - since).await;
                    let _ = tx.send(Event::Titles).await;
                });
            }
            _ => {
                self.titles_at = Some(Instant::now());
                self.sync();
            }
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
            (Stage::Connecting, _) => self.die(id, &msg!("pane.could_not_connect")),
            // ssh itself failing is 255 (or a signal); anything else is the
            // remote shell's own exit status, however it ended.
            (Stage::Ssh, None | Some(255)) if self.cfg.ssh.reconnect => {
                let route = p.route.clone();
                let settled = p.started.elapsed() > Duration::from_secs(10);
                let p = self.panes.get_mut(&id).unwrap();
                p.stage = Stage::Reconnecting;
                p.pty = None;
                self.note(id, &msg!("pane.link_lost"));
                let link = self.links.entry(route.clone()).or_insert(Link { tx: None, epoch: 0, up: false, backoff: 0, retrying: false });
                // A connection that had held starts over with short waits;
                // one that keeps failing at once waits longer each time.
                if settled {
                    link.backoff = 0;
                }
                self.schedule_retry(&route);
            }
            (Stage::Ssh, None | Some(255)) => self.die(id, &msg!("pane.connection_lost")),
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
        let link = self.links.entry(route.clone()).or_insert(Link { tx: None, epoch: 0, up: false, backoff: 0, retrying: false });
        if link.tx.is_some() {
            return;
        }
        link.epoch += 1;
        link.up = false;
        let (tx, rx) = mpsc::unbounded_channel();
        link.tx = Some(tx);
        tokio::spawn(agent_bridge(self.ssh.agent(route, "--stdio"), self.owner.clone(), self.kitty, route.clone(), link.epoch, rx, self.tx.clone()));
    }

    fn agent_evt(&mut self, route: &Route, evt: PaneEvt) {
        // An agent speaks only for the panes it holds. Whatever it says
        // about a pane of another host, or a local one, is dropped: a host
        // that has been taken over must not reach beyond itself.
        let (PaneEvt::Output { id, .. }
        | PaneEvt::Snapshot { id, .. }
        | PaneEvt::Exit { id, .. }
        | PaneEvt::Gone { id }
        | PaneEvt::Request { id, .. }) = &evt;
        if !self.panes.get(id).is_some_and(|p| agent_owns(route, &p.route, &p.stage)) {
            return;
        }
        match evt {
            PaneEvt::Output { id, data } => {
                let Some(p) = self.panes.get_mut(&id).filter(|p| p.stage == Stage::Agent) else {
                    return;
                };
                // The agent already answered queries and reports requests itself.
                p.out_bytes += data.len() as u64;
                let out = p.term.feed(&data);
                self.to_viewers(id, S2C::Output { pane: id, data });
                if let Some(title) = out.title {
                    self.pane_title(id, title);
                }
                if out.resync
                    && let Some(m) = self.snapshot_msg(id)
                {
                    self.to_viewers(id, m);
                }
            }
            PaneEvt::Snapshot { id, rows, cols, data } => {
                let Some(p) = self.panes.get_mut(&id).filter(|p| p.stage == Stage::Agent) else {
                    return;
                };
                let want = p.term.size();
                let fresh = self.new_term(rows, cols);
                let p = self.panes.get_mut(&id).unwrap();
                p.term = fresh;
                p.term.feed(&data);
                p.agent_live = true;
                self.to_viewers(id, S2C::Snapshot { pane: id, rows, cols, data });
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
                    self.die(id, &msg!("pane.session_gone"));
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
        let ids: Vec<PaneId> = self.panes.iter().filter(|(_, p)| p.route == route && p.stage == Stage::Agent).map(|(id, _)| *id).collect();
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
                self.note(id, &msg!("pane.link_lost"));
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
        let (first, max) = (self.cfg.ssh.retry_first.max(1), self.cfg.ssh.retry_max.max(self.cfg.ssh.retry_first.max(1)));
        link.backoff = link.backoff.saturating_mul(2).clamp(first, max);
        let (delay, tx, route, ssh) = (link.backoff, self.tx.clone(), route.clone(), self.ssh.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            let ok = ensure_masters(&ssh, &route).await.is_ok();
            let _ = tx.send(Event::RetryResult { route, ok }).await;
        });
    }

    fn retry_result(&mut self, route: Route, ok: bool) {
        let Some(link) = self.links.get_mut(&route) else {
            return;
        };
        link.retrying = false;
        let ids: Vec<PaneId> = self.panes.iter().filter(|(_, p)| p.route == route && p.stage == Stage::Reconnecting).map(|(id, _)| *id).collect();
        if ids.is_empty() {
            return;
        }
        if !ok {
            return self.schedule_retry(&route);
        }
        // Panes the agent holds are attached again; a plain ssh pane gets
        // a new shell.
        let agent = self.cfg.ssh.agent && self.agent_cache.get(&route) != Some(&false);
        for id in ids {
            if !agent {
                // Said in the pane, so nothing meant for the old shell (the
                // rest of a password, say) is typed into the new one unawares.
                self.note(id, &msg!("pane.reconnected"));
            }
            self.proceed(id, agent);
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
        // Aliases are this machine's, and what a pane prints may come from
        // anywhere (a plain ssh in a local shell, a file shown): a request
        // never names one, so none can be used or probed this way. No
        // route holds the mark, so parsing refuses it.
        let Ok(r) = Route::parse(target) else { return };
        let route = if mode == "rel" { r.relative_to(&p.route) } else { r };
        if route.is_local() {
            return;
        }
        let from = p.route.label();
        if !self.enter(id) {
            return;
        }
        if self.cfg.osc.allow.iter().any(|a| a == "*" || *a == from) {
            self.add_window(route);
            self.sync();
        } else if self.pending.len() < 8 {
            self.next_id += 1;
            let text = msg!("server.osc_confirm", from = &from, target = route.label());
            for c in self.clients.values().filter(|c| c.attached) {
                let _ = c.tx.send(S2C::Confirm { id: self.next_id, text: text.clone() });
            }
            self.pending.insert(self.next_id, (route, self.sessions[self.cur].id));
        }
    }

    // ---- commands --------------------------------------------------------

    fn target(&self, target: Option<String>, relative: bool, default_here: bool) -> Result<Route> {
        let here = self.sessions[self.cur]
            .windows
            .get(self.sessions[self.cur].active)
            .and_then(|w| self.panes.get(&w.focus))
            .map(|p| p.route.clone())
            .unwrap_or_default();
        Ok(match target {
            None if relative || default_here => here,
            None => Route::local(),
            Some(t) => {
                let r = crate::alias::resolve(&t)?;
                if relative { r.relative_to(&here) } else { r }
            }
        })
    }

    fn command(&mut self, client: ClientId, cmd: Command) -> Result<()> {
        let focus = self.sessions[self.cur].windows[self.sessions[self.cur].active].focus;
        match cmd {
            Command::NewWindow { target, relative } => {
                let r = self.target(target, relative, false)?;
                self.add_window(r);
            }
            Command::SplitWindow { horizontal, target, relative } => {
                let r = self.target(target, relative, self.cfg.split_inherits_route)?;
                let id = self.new_pane(r);
                let w = self.win();
                w.zoomed = false;
                w.root.split(focus, id, horizontal);
                self.focus(id);
                self.layout();
                self.start_pane(id);
            }
            Command::SelectPane(sel) => {
                let order = self.sessions[self.cur].windows[self.sessions[self.cur].active].root.panes();
                let i = order.iter().position(|p| *p == focus).unwrap_or(0);
                let to = match sel {
                    PaneSel::Dir(d) => {
                        let w = &self.sessions[self.cur].windows[self.sessions[self.cur].active];
                        neighbor(&w.root.rects(self.area()), focus, d)
                    }
                    PaneSel::Next => Some(order[(i + 1) % order.len()]),
                    PaneSel::Prev => Some(order[(i + order.len() - 1) % order.len()]),
                    PaneSel::Last => self.sessions[self.cur].windows[self.sessions[self.cur].active].last_focus,
                    PaneSel::Id(id) => order.contains(&id).then_some(id),
                };
                if let Some(to) = to {
                    self.focus(to);
                }
            }
            Command::NextWindow => self.select((self.sessions[self.cur].active + 1) % self.sessions[self.cur].windows.len()),
            Command::PreviousWindow => {
                self.select((self.sessions[self.cur].active + self.sessions[self.cur].windows.len() - 1) % self.sessions[self.cur].windows.len())
            }
            Command::LastWindow => {
                let pos = self.sessions[self.cur]
                    .windows
                    .iter()
                    .position(|w| Some(w.index) == self.sessions[self.cur].last_active)
                    .ok_or_else(|| err!("server.no_last_window"))?;
                self.select(pos);
            }
            Command::SelectWindow(n) => {
                let pos = self.sessions[self.cur].windows.iter().position(|w| w.index == n).ok_or_else(|| err!("server.no_window", index = n))?;
                self.select(pos);
            }
            Command::KillPane => self.close_pane(focus),
            Command::KillWindow => {
                for id in self.sessions[self.cur].windows[self.sessions[self.cur].active].root.panes() {
                    self.close_pane(id);
                }
            }
            Command::KillWindowAt(n) => {
                let pos = self.sessions[self.cur].windows.iter().position(|w| w.index == n).ok_or_else(|| err!("server.no_window", index = n))?;
                for id in self.sessions[self.cur].windows[pos].root.panes() {
                    self.close_pane(id);
                }
            }
            Command::KillServer => self.quit = true,
            Command::Zoom => {
                let w = self.win();
                w.zoomed = !w.zoomed && w.root.panes().len() > 1;
            }
            Command::ResizePane(dir, n) => {
                let area = self.area();
                self.win().root.resize(area, focus, dir, n);
            }
            Command::RenameWindow(name) => self.win().name = tab_name(&name)?,
            Command::RenameWindowAt { session, index, name } => {
                let name = tab_name(&name)?;
                let si = match &session {
                    Some(s) => self.sessions.iter().position(|x| x.name == *s).ok_or_else(|| err!("server.no_session", name = s))?,
                    None => self.cur,
                };
                let w = self.sessions[si].windows.iter_mut().find(|w| w.index == index).ok_or_else(|| err!("server.no_window", index = index))?;
                w.name = name;
            }
            Command::RenameSessionAt { session, name } => {
                let si = self.sessions.iter().position(|x| x.name == session).ok_or_else(|| err!("server.no_session", name = &session))?;
                if name != session {
                    self.check_session_name(&name)?;
                    self.sessions[si].name = name;
                }
            }
            Command::SwapPane { up } => {
                let w = self.win();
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
                let w = self.win();
                if w.root.panes().len() < 2 {
                    fail!("server.break_one_pane");
                }
                w.root = std::mem::replace(&mut w.root, Node::Leaf(0)).remove(focus).unwrap();
                w.zoomed = false;
                w.focus = w.last_focus.take().filter(|f| w.root.contains(*f)).unwrap_or_else(|| w.root.panes()[0]);
                self.add_window_with(focus);
            }
            Command::RespawnPane => match self.panes[&focus].stage {
                Stage::Dead | Stage::Reconnecting => self.start_pane(focus),
                _ => fail!("server.pane_active"),
            },
            Command::NewSession(name) => {
                let sid = self.new_session(name, Route::local())?;
                if let Some(c) = self.clients.get_mut(&client) {
                    c.session = sid;
                }
            }
            Command::SwitchClient(to) => {
                let n = self.sessions.len();
                let idx = match to {
                    SwitchTo::Next => (self.cur + 1) % n,
                    SwitchTo::Prev => (self.cur + n - 1) % n,
                    SwitchTo::Target { session, window } => {
                        let i = self.sessions.iter().position(|s| s.name == session).ok_or_else(|| err!("server.no_session", name = &session))?;
                        if let Some(w) = window {
                            let pos =
                                self.sessions[i].windows.iter().position(|x| x.index == w).ok_or_else(|| err!("server.no_window", index = w))?;
                            self.cur = i;
                            self.select(pos);
                        }
                        i
                    }
                };
                self.cur = idx;
                if let Some(c) = self.clients.get_mut(&client) {
                    c.session = self.sessions[idx].id;
                }
            }
            Command::RenameSession(name) => {
                self.check_session_name(&name)?;
                self.sessions[self.cur].name = name;
            }
            Command::SaveAlias { name, force } => {
                let route = self.panes.get(&focus).map(|p| p.route.clone()).unwrap_or_default();
                if route.is_local() {
                    fail!("alias.local");
                }
                let name = crate::alias::change(|all| {
                    let name = match &name {
                        Some(n) => crate::alias::name_of(n)?,
                        None => all.generate()?,
                    };
                    all.add(&name, route.clone(), force)?;
                    Ok(name)
                })?;
                self.send(client, S2C::Message(msg!("alias.saved", name = &name, route = route.label())));
            }
            Command::DeleteAlias(name) => {
                let name = crate::alias::name_of(&name)?;
                crate::alias::change(|all| all.remove(&name))?;
                self.send(client, S2C::Message(msg!("alias.deleted", name = &name)));
            }
            Command::RenameAlias(old, new) => {
                let (old, new) = (crate::alias::name_of(&old)?, crate::alias::name_of(&new)?);
                crate::alias::change(|all| all.rename(&old, &new))?;
                self.send(client, S2C::Message(msg!("alias.renamed", old = &old, new = &new)));
            }
            Command::KillSession => {
                let ids: Vec<PaneId> = self.sessions[self.cur].windows.iter().flat_map(|w| w.root.panes()).collect();
                for id in ids {
                    self.close_pane(id);
                }
            }
            Command::KillSessionAt(name) => {
                let si = self.sessions.iter().position(|s| s.name == name).ok_or_else(|| err!("server.no_session", name = &name))?;
                let ids: Vec<PaneId> = self.sessions[si].windows.iter().flat_map(|w| w.root.panes()).collect();
                for id in ids {
                    self.close_pane(id);
                }
            }
            Command::KillWindowIn { session, index } => {
                let si = self.sessions.iter().position(|s| s.name == session).ok_or_else(|| err!("server.no_session", name = &session))?;
                let w = self.sessions[si].windows.iter().find(|w| w.index == index).ok_or_else(|| err!("server.no_window", index = index))?;
                for id in w.root.panes() {
                    self.close_pane(id);
                }
            }
            Command::SelectLayout(name) => {
                let w = self.win();
                let idx = match &name {
                    Some(n) => LAYOUTS.iter().position(|l| l == n).ok_or_else(|| err!("server.unknown_layout", name = n))?,
                    None => (w.layout + 1) % LAYOUTS.len(),
                };
                w.root = Node::preset(LAYOUTS[idx], &w.root.panes()).unwrap();
                w.layout = idx;
                w.zoomed = false;
            }
            other => fail!("server.not_server_command", command = format!("{other:?}")),
        }
        Ok(())
    }

    /// With `kill`, panes held by remote agents are ended too; without, they
    /// stay with their agents and the saved state says where they are.
    fn shutdown(&mut self, kill: bool) {
        for c in self.clients.values() {
            let _ = c.tx.send(S2C::Exit(msg!("server.bye.server_exited")));
        }
        if kill {
            for (id, p) in &self.panes {
                if p.agent_spawned {
                    self.to_agent(&p.route, PaneReq::Kill { id: *id });
                }
            }
            self.sessions.clear();
            self.save_state();
        }
        self.panes.clear();
        // Do not leave shared ssh connections behind.
        let closing: Vec<_> = self
            .routes
            .iter()
            .filter_map(|r| {
                let argv = self.ssh.exit(r);
                std::process::Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()
            })
            .collect();
        for mut c in closing {
            let _ = c.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_programs_control_only_their_own_panes() {
        assert!(outside_may(true, false));
        assert!(!outside_may(false, false));
        assert!(outside_may(false, true) && outside_may(true, true));
    }

    #[test]
    fn an_agent_speaks_only_for_its_own_panes() {
        let (a, b, ab) = (Route::parse("a").unwrap(), Route::parse("b").unwrap(), Route::parse("a>b").unwrap());
        assert!(agent_owns(&a, &a, &Stage::Agent));
        // Not for another host's panes, a host behind it, or local ones.
        assert!(!agent_owns(&a, &b, &Stage::Agent));
        assert!(!agent_owns(&a, &ab, &Stage::Agent));
        assert!(!agent_owns(&ab, &a, &Stage::Agent));
        assert!(!agent_owns(&a, &Route::local(), &Stage::Local));
        // Nor for a pane on its host that it does not hold: a plain ssh
        // pane, one still connecting, one waiting to reconnect.
        for stage in [Stage::Ssh, Stage::Connecting, Stage::Starting, Stage::Probing, Stage::Reconnecting, Stage::Dead, Stage::Local] {
            assert!(!agent_owns(&a, &a, &stage), "{stage:?}");
        }
    }
}
