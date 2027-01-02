//! The local daemon: owns windows, panes and their terminal state; clients
//! attach and detach.

use crate::command::{Command, PaneSel, SwitchTo};
use crate::config::Config;
use crate::layout::{LAYOUTS, Node, Rect, neighbor};
use crate::proto::*;
use crate::pty::{Pty, shell_argv};
use crate::record::Recorder;
use crate::route::Route;
use crate::ssh::{Ssh, ensure_masters, run_quiet};
use crate::term::Term;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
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
    /// Time to look whether the file of the settings was written, while
    /// it is open in an editor here.
    ConfigLook,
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
    /// The directory its shell was last seen in (a local pane): where a
    /// new shell is started if this one is gone when the server is back.
    cwd: Option<String>,
    /// To be said in it once its new shell shows: the first screen a
    /// holder sends takes the place of whatever was in the pane.
    said: Option<String>,
    /// It has been given a place on a screen, and with it a size.
    laid: bool,
    /// What runs in it, if that is not a shell, and what that is told
    /// besides what every pane is: a local pane only.
    argv: Option<Vec<String>>,
    env: Vec<(String, String)>,
    /// What it prints is being written down.
    rec: Option<Recorder>,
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
    /// What happened in it while it was not shown (`MARK_OUTPUT`…).
    marks: u8,
    /// When it was last left: what its programs print right after that
    /// (they are told they lost the focus, or draw once more) is not news.
    left: Option<Instant>,
    /// What is typed goes into all its panes.
    sync: bool,
}

struct Session {
    id: u64,
    name: String,
    windows: Vec<Window>,
    active: usize,
    last_active: Option<usize>,
    /// Made for tabs opened from outside; only such a session takes them.
    outside: bool,
    /// A pane of the tab that was the current one when the clients were
    /// last told how things are: a tab's number may change.
    shown: Option<PaneId>,
}

/// What is written down so that a new server has the sessions, tabs and
/// panes of this one: the panes that are held outside it (by the holder of
/// local panes, by remote agents) as they are, the rest started afresh.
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
    /// The numbers of the current tab and of the one used before it.
    #[serde(default)]
    active: Option<usize>,
    #[serde(default)]
    last_active: Option<usize>,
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
    /// The panes among them that are held outside the server. Not said by
    /// a server from before it wrote down the others too: all of them.
    #[serde(default)]
    held: Option<Vec<PaneId>>,
    /// Where the shells of local panes were last seen.
    #[serde(default)]
    cwd: Vec<(PaneId, String)>,
    /// The titles their programs gave their terminals: a program that is
    /// still there next time does not say its title again.
    #[serde(default)]
    titles: Vec<(PaneId, String)>,
    /// The panes among them that are being recorded: the file, whether
    /// as text alone, and when the recording began.
    #[serde(default)]
    recording: Vec<(PaneId, String, bool, f64)>,
    /// The panes among them in which the file of the settings is open in
    /// an editor.
    #[serde(default)]
    editing: Vec<PaneId>,
}

struct Client {
    tx: mpsc::UnboundedSender<S2C>,
    attached: bool,
    visible: HashSet<PaneId>,
    session: u64,
    /// What it said it understands (`C2S::Level`); 0 for one that did not.
    level: u32,
    /// The marks it was last sent, of tabs and of panes.
    marks: Marks,
}

/// What is said of tabs, by their numbers, and of panes.
type Marks = (Vec<(usize, u8)>, Vec<(PaneId, u8)>);

/// How many copies are kept to be pasted again, and how long one may be.
const MAX_BUFFERS: usize = 20;
const MAX_BUFFER: usize = 1 << 20;

/// How long after a tab was left what it prints is not news of it.
const QUIET_AFTER_LEAVING: Duration = Duration::from_secs(1);

/// A pane's stage as the status line and `ls --json` name it.
fn state_name(p: &Pane) -> &'static str {
    match &p.stage {
        // Held outside the server, as an agent's are; to its user it is
        // the local pane it always was.
        Stage::Agent if p.route.is_local() => "local",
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
    /// The holder of local panes could not be reached: they are this
    /// server's own, as they used to be, and end with it.
    hold_off: bool,
    /// Counts the links to agents that were opened.
    epochs: u64,
    /// Where the sockets are.
    runtime: PathBuf,
    /// The panes in which the file of the settings is open in an editor:
    /// while there are any, what is saved there is applied.
    editing: HashSet<PaneId>,
    /// The file of the settings as it was when last read: when it was
    /// written and how long it is.
    config_seen: Option<(std::time::SystemTime, u64)>,
    /// A look at that file is on its way.
    watching: bool,
    /// Leaving to be started again.
    restart: bool,
    /// What was copied in the clients, newest first, each with a number
    /// it is known by. In memory only: gone with the server.
    buffers: VecDeque<(u64, String)>,
    buffer_ids: u64,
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
    let machine = state_dir.as_deref().and_then(crate::config::machine_id);
    let named = machine.is_some();
    let owner = format!("{}-{name}", machine.unwrap_or_else(|| std::process::id().to_string()));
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
        // Without a name that the next server would have too, nothing
        // held could be found again: then nothing is held.
        hold_off: !named,
        epochs: 0,
        runtime: runtime.clone(),
        editing: HashSet::new(),
        config_seen: None,
        watching: false,
        restart: false,
        buffers: VecDeque::new(),
        buffer_ids: 0,
    };
    s.restore();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    // Asked to stop: everything goes. Told to die, or to start again: the
    // panes stay with who holds them, for the next server.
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
    let restart = s.restart && !keep_remote;
    if keep_remote || restart {
        // As things are at the very end, for the next server: what was
        // last written down may be from before a title changed.
        s.save_state();
    }
    if !keep_remote && !restart {
        // What is held elsewhere for this server is ended, and not left
        // until that has been heard of: a request still on its way when
        // this process goes would leave programs running that nobody can
        // reach. Not for ever: a holder that does not answer is left.
        let mut waiting = s.end_held();
        // Meanwhile nobody attaches to this server any more, and one
        // started now finds nothing of this one's to pick up.
        s.sessions.clear();
        s.save_state();
        let _ = std::fs::remove_file(&socket);
        let limit = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(limit);
        while !waiting.is_empty() {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Some(Event::AgentMsg { route, evt: PaneEvt::Gone { id }, .. }) if id == PaneId::MAX => waiting.retain(|r| *r != route),
                    Some(Event::AgentDown { route, .. }) => waiting.retain(|r| *r != route),
                    Some(_) => {}
                    None => break,
                },
                _ = &mut limit => break,
            }
        }
    }
    s.shutdown(!keep_remote && !restart, restart);
    // What was started from inside this server does not outlive it; one
    // that starts again finds it there.
    if !restart {
        crate::web::stop_background(&socket);
    }
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pid_file);
    if restart {
        // The next one: the program at this one's path, as it is now.
        let _ = crate::util::spawn_detached(&["-L", name, "server"], Some(&socket.with_extension("log")));
    }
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

/// When the file of the settings was written, and how long it is.
fn config_stat() -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(crate::config::config_path()?).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// What a pane's program is told of where it runs.
fn pane_env(socket: &Path, id: PaneId) -> Vec<(String, String)> {
    vec![("PEERMUX".to_string(), socket.to_string_lossy().into_owned()), ("PEERMUX_PANE".to_string(), id.to_string())]
}

fn shell_name() -> String {
    let argv = shell_argv();
    argv[0].rsplit('/').next().unwrap_or("sh").to_string()
}

impl Server {
    fn handle(&mut self, ev: Event) {
        match ev {
            Event::ClientNew(id, tx) => {
                self.clients.insert(id, Client { tx, attached: false, visible: HashSet::new(), session: 0, level: 0, marks: Default::default() });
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
            Event::ConfigLook => {
                self.watching = false;
                self.editing.retain(|id| self.panes.contains_key(id));
                self.config_look();
                self.watch_config();
            }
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
        self.sessions.push(Session { id, name, windows: Vec::new(), active: 0, last_active: None, outside: false, shown: None });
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
                        // The settings are somewhere else than this
                        // client has read them from.
                        if let Some(path) = crate::config::other_path() {
                            self.send(id, S2C::Config(Some(path.to_string_lossy().into_owned())));
                        }
                    }
                    Err(e) => {
                        self.send(id, S2C::Exit(e.to_string()));
                        self.clients.remove(&id);
                    }
                }
                self.sync();
            }
            C2S::Level(level) => {
                if let Some(c) = self.clients.get_mut(&id) {
                    c.level = level;
                }
                self.marks();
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
            C2S::Config { proto, load } => {
                let res = check_proto(proto).and_then(|_| match load {
                    None => self.reload_config(),
                    Some(path) => self.load_config(path).map(|_| ()),
                });
                self.send(id, S2C::Controlled(res.map(|_| ControlOut::Done).map_err(|e| format!("{e:#}"))));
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
            // Whatever version asks: what is said names this one.
            C2S::Doctor { .. } => self.send(id, S2C::Doctor(self.doctor())),
            C2S::KillServer { .. } => self.quit = true,
            C2S::RestartServer { .. } => (self.restart, self.quit) = (true, true),
            C2S::Input(data) => {
                if self.enter_client(id) {
                    for pane in self.typing_into() {
                        self.pane_input(pane, &data);
                    }
                }
            }
            C2S::Copied(text) => {
                let attached = self.clients.get(&id).is_some_and(|c| c.attached);
                if attached && !text.is_empty() && text.len() <= MAX_BUFFER && self.buffers.front().is_none_or(|(_, t)| *t != text) {
                    self.buffer_ids += 1;
                    self.buffers.push_front((self.buffer_ids, text));
                    self.buffers.truncate(MAX_BUFFERS);
                }
            }
            C2S::Layout { proto, name } => {
                let res = check_proto(proto).and_then(|_| self.load_layout(&name));
                let res = res.map(|sid| self.sessions.iter().find(|s| s.id == sid).map(|s| s.name.clone()).unwrap_or_default());
                self.send(id, S2C::OpenResult(res.map_err(|e| format!("{e:#}"))));
                self.sync();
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
                    // With why, on one line: it is said on a bar.
                    self.send(id, S2C::Message(format!("{e:#}").split_whitespace().collect::<Vec<_>>().join(" ")));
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
                state: state_name(p).into(),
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
                    state: state_name(p).into(),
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
            ControlOp::Record { text, file } => return Ok(ControlOut::File(self.record(pane, text, file, false, false)?.1)),
            ControlOp::RecordStop => return Ok(ControlOut::File(self.record(pane, false, None, true, false)?.1)),
        }
        Ok(ControlOut::Done)
    }

    /// How this server is, for `peermux doctor`.
    fn doctor(&self) -> String {
        let links: Vec<serde_json::Value> = self
            .routes
            .iter()
            .filter(|r| !r.is_local() && self.panes.values().any(|p| p.route == **r))
            .map(|r| {
                let link = self.links.get(r).is_some_and(|l| l.up);
                let agent = link || self.panes.values().any(|p| p.route == *r && p.stage == Stage::Agent);
                let up = link || self.panes.values().any(|p| p.route == *r && p.stage == Stage::Ssh);
                serde_json::json!({ "route": r.label(), "agent": agent, "up": up })
            })
            .collect();
        let recordings: Vec<serde_json::Value> = self
            .panes
            .iter()
            .filter_map(|(id, p)| p.rec.as_ref().map(|r| serde_json::json!({ "pane": id, "file": r.path.to_string_lossy() })))
            .collect();
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "level": SERVER_LEVEL,
            "pid": std::process::id(),
            "config": crate::config::config_path().map(|p| p.to_string_lossy().into_owned()),
            "config_error": Config::load().err().map(|e| format!("{e:#}")),
            "held": !self.hold_off,
            "sessions": self.sessions.len(),
            "panes": self.panes.len(),
            "clients": self.clients.values().filter(|c| c.attached).count(),
            "links": links,
            "recordings": recordings,
        })
        .to_string()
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
        p.laid = true;
        if p.term.size() == (rows, cols) {
            return;
        }
        p.term.resize(rows, cols);
        // If that cannot be written down, what is printed next says so.
        if let Some(rec) = &p.rec {
            let _ = rec.size(rows, cols);
        }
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
        self.marks();
        self.save_state();
    }

    /// Tell the clients what happened in the tabs they are not looking at,
    /// where that is not what they were last told. A tab that is looked
    /// at has nothing to be said of it.
    fn marks(&mut self) {
        for s in &mut self.sessions {
            let now = s.windows.get(s.active).map(|w| w.focus);
            let was = s.shown.and_then(|p| s.windows.iter().position(|w| w.root.contains(p)));
            if was != Some(s.active)
                && let Some(w) = was.and_then(|at| s.windows.get_mut(at))
            {
                w.left = Some(Instant::now());
            }
            s.shown = now;
            if let Some(w) = s.windows.get_mut(s.active) {
                w.marks = 0;
            }
        }
        let panes = &self.panes;
        let recorded = |w: &Window| w.root.panes().into_iter().filter(|id| panes.get(id).is_some_and(|p| p.rec.is_some())).collect::<Vec<_>>();
        for c in self.clients.values_mut().filter(|c| c.attached && c.level >= LEVEL_MARKS) {
            let Some(s) = self.sessions.iter().find(|s| s.id == c.session) else { continue };
            let mut now = Marks::default();
            for w in &s.windows {
                let recorded = recorded(w);
                let marks = w.marks | if w.sync { MARK_SYNC } else { 0 } | if recorded.is_empty() { 0 } else { MARK_REC };
                if marks != 0 {
                    now.0.push((w.index, marks));
                }
                now.1.extend(recorded.into_iter().map(|id| (id, MARK_REC)));
            }
            if now != c.marks {
                c.marks = now.clone();
                let _ = c.tx.send(S2C::Marks { tabs: now.0, panes: now.1 });
            }
        }
    }

    /// The panes that take what is typed: the focused one, and where the
    /// tab says so every other one of it that runs. Not one that is gone
    /// (a line's end would start it again) or still signing in (the keys
    /// would be its password).
    fn typing_into(&self) -> Vec<PaneId> {
        let s = &self.sessions[self.cur];
        let Some(w) = s.windows.get(s.active) else { return Vec::new() };
        if !w.sync {
            return vec![w.focus];
        }
        let runs = |id: &PaneId| self.panes.get(id).is_some_and(|p| matches!(p.stage, Stage::Local | Stage::Ssh | Stage::Agent));
        w.root.panes().into_iter().filter(|id| *id == w.focus || runs(id)).collect()
    }

    /// Type a copy that was kept, as a terminal pastes: the ends of lines
    /// as the Enter key, nothing that is not text, and marked as pasted
    /// for a program that asked for that.
    fn paste(&mut self, text: &str) {
        let clean: String = text
            .replace("\r\n", "\r")
            .chars()
            .map(|c| if c == '\n' { '\r' } else { c })
            .filter(|c| matches!(c, '\t' | '\r') || !c.is_control())
            .collect();
        for id in self.typing_into() {
            let marked = self.panes.get(&id).is_some_and(|p| p.term.bracketed_paste());
            let bytes = if marked { format!("\x1b[200~{clean}\x1b[201~") } else { clean.clone() };
            self.pane_input(id, bytes.as_bytes());
        }
    }

    fn buffers_msg(&self) -> S2C {
        let info = |(id, text): &(u64, String)| BufInfo {
            id: *id,
            chars: text.chars().count() as u64,
            preview: text.chars().take(200).map(|c| if c.is_control() { ' ' } else { c }).collect(),
        };
        S2C::Buffers(self.buffers.iter().map(info).collect())
    }

    /// Start writing down what a pane prints, or stop. With `toggle`,
    /// asked for with no more said: whichever it is not doing. Whether it
    /// was started, and the file.
    fn record(&mut self, id: PaneId, text: bool, file: Option<String>, stop: bool, toggle: bool) -> Result<(bool, String)> {
        let place = self.sessions.iter().find_map(|s| Some((s.name.clone(), s.windows.iter().find(|w| w.root.contains(id))?.index)));
        let (Some(p), Some((session, tab))) = (self.panes.get_mut(&id), place) else { fail!("control.no_pane", pane = id) };
        if stop || (toggle && file.is_none() && !text && p.rec.is_some()) {
            let Some(rec) = p.rec.take() else { fail!("record.not_recording") };
            return Ok((false, rec.path.display().to_string()));
        }
        if let Some(rec) = &p.rec {
            fail!("record.already", path = rec.path.display());
        }
        let rec = Recorder::start(file.map(PathBuf::from), (&session, tab, id), text, p.term.size(), p.term.picture())?;
        let path = rec.path.display().to_string();
        p.rec = Some(rec);
        Ok((true, path))
    }

    /// A recording could not go on: it is over, and that is said to who
    /// looks at the pane's session.
    fn record_over(&mut self, id: PaneId, why: String) {
        let Some(rec) = self.panes.get_mut(&id).and_then(|p| p.rec.take()) else { return };
        let said = msg!("record.over", path = rec.path.display(), reason = why);
        // Not waited for: the server never waits for the disk.
        rec.abandon();
        let sid = self.session_of(id).map(|i| self.sessions[i].id);
        for c in self.clients.values().filter(|c| c.attached && Some(c.session) == sid) {
            let _ = c.tx.send(S2C::Message(said.clone()));
        }
        self.marks();
    }

    /// The tabs of the current session, their splits and where their
    /// panes are, written down under a name. Where.
    fn save_layout(&mut self, name: &str) -> Result<PathBuf> {
        use crate::layouts::{Layout, PaneSpec, Tab, Tree};
        fn tree(node: &Node, ids: &[PaneId]) -> Tree {
            match node {
                Node::Leaf(id) => Tree::Pane { pane: ids.iter().position(|i| i == id).unwrap_or(0) },
                Node::Split { horizontal, ratio, a, b } => Tree::Split {
                    horizontal: *horizontal,
                    ratio: ((f64::from(*ratio) * 1000.0).round() / 1000.0).clamp(0.05, 0.95),
                    a: Box::new(tree(a, ids)),
                    b: Box::new(tree(b, ids)),
                },
            }
        }
        let mut layout = Layout::default();
        for w in &self.sessions[self.cur].windows {
            let ids: Vec<PaneId> = w.root.panes().into_iter().filter(|id| self.panes.contains_key(id)).collect();
            let Some(root) = w.root.filter(&|id| ids.contains(&id)) else { continue };
            let spec = |id: &PaneId| {
                let p = &self.panes[id];
                PaneSpec {
                    target: p.route.0.join(">"),
                    cwd: p.cwd.clone().filter(|_| p.route.is_local()),
                    // Not the editor of the settings: that is not a
                    // program someone asked to have in a layout.
                    command: p.argv.clone().filter(|_| p.route.is_local() && !self.editing.contains(id)),
                }
            };
            layout.tab.push(Tab {
                name: w.name.clone(),
                focus: ids.iter().position(|id| *id == w.focus).unwrap_or(0),
                pane: ids.iter().map(spec).collect(),
                split: (ids.len() > 1).then(|| tree(&root, &ids)),
            });
        }
        crate::layouts::save(name, &layout)
    }

    /// A new session as a layout says: named after it, with a number
    /// after that if there is one of that name. It becomes the current one.
    fn load_layout(&mut self, name: &str) -> Result<u64> {
        use crate::layouts::Tree;
        fn node(tree: &Tree, ids: &[PaneId]) -> Node {
            match tree {
                Tree::Pane { pane } => Node::Leaf(ids[*pane]),
                Tree::Split { horizontal, ratio, a, b } => {
                    Node::Split { horizontal: *horizontal, ratio: *ratio as f32, a: Box::new(node(a, ids)), b: Box::new(node(b, ids)) }
                }
            }
        }
        let layout = crate::layouts::load(name)?;
        // All of it is looked at before anything is made.
        let mut tabs = Vec::new();
        for tab in &layout.tab {
            let name = match &tab.name {
                Some(n) => tab_name(n)?,
                None => None,
            };
            let routes = tab.pane.iter().map(|p| Route::parse(&p.target)).collect::<Result<Vec<_>>>()?;
            tabs.push((name, routes));
        }
        let session = (1..)
            .map(|n| if n == 1 { name.to_string() } else { format!("{name}-{n}") })
            .find(|n| self.sessions.iter().all(|s| s.name != *n))
            .unwrap();
        self.check_session_name(&session)?;
        self.next_id += 1;
        let sid = self.next_id;
        let mut windows = Vec::new();
        let mut made = Vec::new();
        for (index, (tab, (name, routes))) in layout.tab.iter().zip(tabs).enumerate() {
            let mut ids = Vec::new();
            for (spec, route) in tab.pane.iter().zip(routes) {
                let id = self.new_pane(route);
                let p = self.panes.get_mut(&id).unwrap();
                (p.cwd, p.argv) = (spec.cwd.clone(), spec.command.clone());
                ids.push(id);
            }
            let root = match &tab.split {
                Some(tree) => node(tree, &ids),
                None => Node::preset("even-horizontal", &ids).unwrap(),
            };
            windows.push(Window {
                index,
                name,
                root,
                focus: ids[tab.focus],
                last_focus: None,
                zoomed: false,
                layout: LAYOUTS.len() - 1,
                marks: 0,
                left: Some(Instant::now()),
                sync: false,
            });
            made.extend(ids);
        }
        self.sessions.push(Session { id: sid, name: session, windows, active: 0, last_active: None, outside: false, shown: None });
        self.cur = self.sessions.len() - 1;
        self.started = true;
        self.layout();
        for id in made {
            self.start_pane(id);
        }
        Ok(sid)
    }

    /// A pane printed something, and perhaps rang the bell: news of its
    /// tab, if that is not the one its session shows.
    fn mark(&mut self, id: PaneId, bell: bool) {
        let Some(s) = self.sessions.iter_mut().find(|s| s.windows.iter().any(|w| w.root.contains(id))) else { return };
        let active = s.active;
        let Some((at, w)) = s.windows.iter_mut().enumerate().find(|(_, w)| w.root.contains(id)) else { return };
        let add = if bell { MARK_OUTPUT | MARK_BELL } else { MARK_OUTPUT };
        if at == active || w.marks & add == add || (!bell && w.left.is_some_and(|t| t.elapsed() < QUIET_AFTER_LEAVING)) {
            return;
        }
        w.marks |= add;
        self.marks();
    }

    /// Write down the sessions, their tabs and their panes.
    fn save_state(&mut self) {
        let Some(path) = &self.state_path else {
            return;
        };
        let mut state = SavedState { next_id: self.next_id, sessions: Vec::new() };
        for s in &self.sessions {
            let windows: Vec<SavedWindow> = s
                .windows
                .iter()
                .filter_map(|w| {
                    let ids: Vec<PaneId> = w.root.panes().into_iter().filter(|id| self.panes.contains_key(id)).collect();
                    let root = w.root.filter(&|id| ids.contains(&id))?;
                    let pane = |id: &PaneId| &self.panes[id];
                    Some(SavedWindow {
                        index: w.index,
                        name: w.name.clone(),
                        focus: if root.contains(w.focus) { w.focus } else { ids[0] },
                        root,
                        panes: ids.iter().map(|id| (*id, pane(id).route.0.clone())).collect(),
                        outside: ids.iter().copied().filter(|id| pane(id).outside).collect(),
                        held: Some(ids.iter().copied().filter(|id| pane(id).agent_spawned).collect()),
                        cwd: ids.iter().filter_map(|id| Some((*id, pane(id).cwd.clone()?))).collect(),
                        titles: ids.iter().filter_map(|id| Some((*id, pane(id).title.clone()?))).collect(),
                        // Not of another file than the usual one: the
                        // next server reads the usual one.
                        editing: ids.iter().copied().filter(|id| self.editing.contains(id) && crate::config::other_path().is_none()).collect(),
                        recording: ids
                            .iter()
                            .filter_map(|id| pane(id).rec.as_ref().map(|r| (*id, r.path.to_string_lossy().into_owned(), r.text, r.began)))
                            .collect(),
                    })
                })
                .collect();
            if !windows.is_empty() {
                state.sessions.push(SavedSession {
                    name: s.name.clone(),
                    outside: s.outside,
                    windows,
                    active: s.windows.get(s.active).map(|w| w.index),
                    last_active: s.last_active,
                });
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

    /// Pick up what a previous server left: its sessions and tabs, with
    /// the panes that are still held for it, and new shells for the rest.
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
                let bad = |id: &PaneId| !routes.contains_key(id) || self.panes.contains_key(id);
                if panes.is_empty() || panes.iter().any(bad) || windows.iter().any(|x| x.index == w.index) {
                    continue;
                }
                for id in &panes {
                    self.new_pane_with(*id, routes[id].clone());
                    let held = w.held.as_ref().is_none_or(|h| h.contains(id));
                    let p = self.panes.get_mut(id).unwrap();
                    (p.agent_spawned, p.agent_live) = (held, held && !p.route.is_local());
                    p.outside = w.outside.contains(id);
                    p.cwd = w.cwd.iter().find(|(i, _)| i == id).map(|(_, d)| d.clone()).filter(|_| p.route.is_local());
                    // Of the program that is still held; a new one names
                    // itself (the title is taken away where one is started).
                    p.title =
                        w.titles.iter().find(|(i, _)| i == id).map(|(_, t)| crate::term::clean_title(t.as_bytes())).filter(|t| held && !t.is_empty());
                    // The file of the settings is still open in it: what
                    // is saved there still counts. (Only where the editor
                    // itself is still there: a new shell is not one.)
                    if w.editing.contains(id) && held && p.route.is_local() {
                        self.editing.insert(*id);
                    }
                    let p = self.panes.get_mut(id).unwrap();
                    // A recording goes on in its file, from a screen
                    // that is drawn anew: the cast is right after the gap.
                    if let Some((_, path, text, began)) = w.recording.iter().find(|r| r.0 == *id) {
                        p.rec = Recorder::resume(PathBuf::from(path), *text, *began).ok();
                        if let Some(rec) = &p.rec {
                            let _ = rec.screen(p.term.picture());
                        }
                    }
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
                    marks: 0,
                    // What the shells say as they come back is not news.
                    left: Some(Instant::now()),
                    sync: false,
                });
            }
            if !windows.is_empty() {
                windows.sort_by_key(|w| w.index);
                self.next_id += 1;
                let active = windows.iter().position(|w| Some(w.index) == ss.active).unwrap_or(0);
                let last_active = ss.last_active.filter(|l| windows.iter().any(|w| w.index == *l) && Some(*l) != ss.active);
                self.sessions.push(Session { id: self.next_id, name: ss.name, windows, active, last_active, outside: ss.outside, shown: None });
            }
        }
        self.next_id = ids.iter().copied().max().unwrap_or(0).max(self.next_id);
        self.started = !self.sessions.is_empty();
        for id in ids {
            self.start_pane(id);
        }
        if !self.editing.is_empty() {
            self.config_seen = config_stat();
            self.watch_config();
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
                    Some(PaneInfo { id, x: r.x, y: r.y, w: r.w, h: r.h, label: p.route.label(), state: state_name(p).into() })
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
                cwd: None,
                said: None,
                laid: false,
                argv: None,
                env: Vec::new(),
                rec: None,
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
            Window {
                index,
                name: None,
                root: Node::Leaf(pane),
                focus: pane,
                last_focus: None,
                zoomed: false,
                layout: LAYOUTS.len() - 1,
                marks: 0,
                left: None,
                sync: false,
            },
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
        // The editor of the settings is done: what it last wrote counts.
        if self.editing.remove(&id) {
            self.config_look();
        }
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
        let mut env = pane_env(&self.socket, id);
        env.extend(p.env.iter().filter(|_| stage == Stage::Local).cloned());
        let (otx, etx) = (self.tx.clone(), self.tx.clone());
        let res = Pty::spawn(
            &argv,
            &env,
            p.cwd.as_deref().filter(|_| stage == Stage::Local),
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

    /// A pane on this machine: with the holder, so that it is there for the
    /// next server. In this server itself if there is no holder to be had.
    fn start_local(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if self.hold_off {
            p.agent_spawned = false;
            let argv = p.argv.clone().unwrap_or_else(shell_argv);
            return self.spawn_pty(id, argv, Stage::Local);
        }
        p.seq += 1;
        p.stage = Stage::Agent;
        p.started = Instant::now();
        let (rows, cols) = p.term.size();
        let req = if p.agent_spawned {
            PaneReq::Attach { id }
        } else {
            p.title = None;
            let mut env = pane_env(&self.socket, id);
            env.extend(p.env.iter().cloned());
            // As the settings are now, not as they were when the holder
            // was started.
            env.push((SCROLLBACK_ENV.to_string(), self.cfg.scrollback.to_string()));
            PaneReq::SpawnWith { id, rows, cols, argv: p.argv.clone().unwrap_or_default(), env, cwd: p.cwd.clone() }
        };
        p.agent_spawned = true;
        let typed = std::mem::take(&mut p.typed);
        let route = Route::local();
        self.ensure_link(&route);
        self.to_agent(&route, req);
        if !typed.is_empty() {
            self.to_agent(&route, PaneReq::Input { id, data: typed });
        }
    }

    fn start_pane(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        p.pty = None;
        if p.route.is_local() {
            return self.start_local(id);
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
        if route.is_local() {
            self.start_local(id);
            return self.sync();
        }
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
        let bell = out.bell;
        let failed = p.rec.as_ref().and_then(|r| r.output(data).err());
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
        if let Some(why) = failed {
            self.record_over(id, why);
        }
        self.mark(id, bell);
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
        // Never one that a link of this route has had before: what an
        // earlier one still has to say is then not taken for this one's.
        self.epochs += 1;
        link.epoch = self.epochs;
        link.up = false;
        let (tx, rx) = mpsc::unbounded_channel();
        link.tx = Some(tx);
        // To an agent over ssh; to the holder of this machine's own panes
        // through this program itself.
        let argv = if route.is_local() {
            let exe = crate::util::this_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            vec![exe, "agent".into(), "--stdio".into(), "--hold".into()]
        } else {
            self.ssh.agent(route, "--stdio")
        };
        tokio::spawn(agent_bridge(argv, self.owner.clone(), self.kitty, route.clone(), link.epoch, rx, self.tx.clone()));
    }

    fn agent_evt(&mut self, route: &Route, evt: PaneEvt) {
        // An agent speaks only for the panes it holds. Whatever it says
        // about a pane of another host, or a local one, is dropped: a host
        // that has been taken over must not reach beyond itself.
        let (PaneEvt::Output { id, .. }
        | PaneEvt::Snapshot { id, .. }
        | PaneEvt::Exit { id, .. }
        | PaneEvt::Gone { id }
        | PaneEvt::Request { id, .. }
        | PaneEvt::Cwd { id, .. }) = &evt;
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
                if let Some(why) = p.rec.as_ref().and_then(|r| r.output(&data).err()) {
                    self.record_over(id, why);
                }
                self.to_viewers(id, S2C::Output { pane: id, data });
                if let Some(title) = out.title {
                    self.pane_title(id, title);
                }
                if out.resync
                    && let Some(m) = self.snapshot_msg(id)
                {
                    self.to_viewers(id, m);
                }
                self.mark(id, out.bell);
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
                // A cast goes on from this screen.
                if let Some(rec) = &p.rec {
                    let _ = rec.screen(p.term.picture());
                }
                p.agent_live = true;
                let said = p.said.take();
                self.to_viewers(id, S2C::Snapshot { pane: id, rows, cols, data });
                if let Some(said) = said {
                    self.note(id, &said);
                }
                // The size it has here, if it has been given one. A pane
                // picked up from who held it, and not yet shown to anyone,
                // keeps the size it comes with: to make it the size of a
                // pane nobody has looked at would cut its lines short.
                if self.panes[&id].laid {
                    self.resize_pane(id, want.0, want.1);
                }
                self.sync();
            }
            PaneEvt::Exit { id, .. } => {
                let Some(p) = self.panes.get_mut(&id) else { return };
                p.agent_spawned = false;
                if p.route.is_local() && !p.agent_live {
                    // It never showed: the shell could not be started.
                    // Said, and not a pane that is gone without a word.
                    self.die(id, &msg!("pty.starting", program = &shell_argv()[0]));
                } else {
                    self.close_pane(id);
                }
                self.sync();
            }
            PaneEvt::Gone { id } => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.agent_spawned = false;
                    p.agent_live = false;
                    if p.route.is_local() {
                        // What ran here ended with whatever held it (the
                        // machine was restarted, say): a new shell, where
                        // the old one was, and that said.
                        p.said = Some(msg!("pane.program_gone"));
                        // A new shell is not the editor of the settings.
                        self.editing.remove(&id);
                        self.start_local(id);
                    } else {
                        self.die(id, &msg!("pane.session_gone"));
                    }
                    self.sync();
                }
            }
            // Only the holder of this machine's own panes is believed.
            PaneEvt::Cwd { id, path } => {
                if let Some(p) = self.panes.get_mut(&id).filter(|p| p.route.is_local()) {
                    p.cwd = Some(path);
                    self.save_state();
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
        if route.is_local() && !was_up && ids.iter().all(|id| !self.panes[id].agent_live) {
            // The holder never answered: these are this server's own panes
            // then, and that is said in them.
            self.hold_off = true;
            for id in ids {
                // A shell started in its place is not the editor.
                if self.panes[&id].argv.is_none() {
                    self.editing.remove(&id);
                }
                self.start_local(id);
                self.note(id, &msg!("pane.not_held"));
            }
            return self.sync();
        }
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
        let agent = route.is_local() || self.cfg.ssh.agent && self.agent_cache.get(&route) != Some(&false);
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
            Command::RestartServer => (self.restart, self.quit) = (true, true),
            Command::ReloadConfig => {
                self.reload_config()?;
                self.send(client, S2C::Message(msg!("config.reloaded")));
            }
            Command::LoadConfig(path) => {
                let now = self.load_config(path)?;
                self.send(client, S2C::Message(msg!("config.loaded", path = now)));
            }
            Command::EditConfigFile { editor } => {
                let path = crate::config::config_path().ok_or_else(|| err!("config.nowhere"))?;
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // The editor as the client has it, words and all; and if
                // it could not be started or went wrong, that stays to be
                // read and does not go with the tab.
                let script = r#"$PEERMUX_EDITOR "$1"; s=$?; [ "$s" -eq 0 ] || { printf '%s\n' "$2"; read -r _; }"#;
                let failed = msg!("config.editor_failed", editor = &editor);
                let id = self.new_pane(Route::local());
                let p = self.panes.get_mut(&id).unwrap();
                p.argv = Some(vec!["/bin/sh".into(), "-c".into(), script.into(), "peermux".into(), path.to_string_lossy().into_owned(), failed]);
                p.env = vec![("PEERMUX_EDITOR".into(), editor)];
                self.add_window_with(id);
                self.win().name = Some(msg!("config.tab"));
                self.layout();
                self.start_pane(id);
                self.config_seen = config_stat();
                self.editing.insert(id);
                self.watch_config();
            }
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
            Command::SwapWindows { session, a, b } => {
                let si = match &session {
                    Some(s) => self.sessions.iter().position(|x| x.name == *s).ok_or_else(|| err!("server.no_session", name = s))?,
                    None => self.cur,
                };
                let s = &mut self.sessions[si];
                let at = |s: &Session, n: usize| s.windows.iter().position(|w| w.index == n).ok_or_else(|| err!("server.no_window", index = n));
                let (pa, pb) = (at(s, a)?, at(s, b)?);
                if pa != pb {
                    // Each takes the other's place and number; what was
                    // current, and what was before it, stay the same tabs.
                    s.windows.swap(pa, pb);
                    s.windows[pa].index = a;
                    s.windows[pb].index = b;
                    s.active = if s.active == pa {
                        pb
                    } else if s.active == pb {
                        pa
                    } else {
                        s.active
                    };
                    s.last_active = s.last_active.map(|i| {
                        if i == a {
                            b
                        } else if i == b {
                            a
                        } else {
                            i
                        }
                    });
                }
            }
            Command::RenumberWindows { session } => {
                let si = match &session {
                    Some(s) => self.sessions.iter().position(|x| x.name == *s).ok_or_else(|| err!("server.no_session", name = s))?,
                    None => self.cur,
                };
                // In the order they are in; the current tab, and the one
                // before it, stay the same tabs.
                let s = &mut self.sessions[si];
                let last = s.last_active.and_then(|n| s.windows.iter().position(|w| w.index == n));
                for (n, w) in s.windows.iter_mut().enumerate() {
                    w.index = n;
                }
                s.last_active = last;
            }
            Command::MoveWindowTo { session, index, to, first } => {
                let si = match &session {
                    Some(s) => self.sessions.iter().position(|x| x.name == *s).ok_or_else(|| err!("server.no_session", name = s))?,
                    None => self.cur,
                };
                let ti = self.sessions.iter().position(|x| x.name == to).ok_or_else(|| err!("server.no_session", name = &to))?;
                if si == ti {
                    fail!("server.same_session");
                }
                let pos = self.sessions[si].windows.iter().position(|w| w.index == index).ok_or_else(|| err!("server.no_window", index = index))?;
                let from = &mut self.sessions[si];
                let current = from.windows[from.active].index;
                let mut w = from.windows.remove(pos);
                if from.last_active == Some(index) {
                    from.last_active = None;
                }
                // As when a tab is closed: the current one stays that; if
                // it was this one, the one used before it, else the nearest.
                let next = if current == index { from.last_active.take() } else { Some(current) };
                from.active = from.windows.iter().position(|x| Some(x.index) == next).unwrap_or(pos.min(from.windows.len().saturating_sub(1)));
                // The current tab there stays the current one.
                let into = &mut self.sessions[ti];
                if first {
                    // It is tab 0; those whose numbers that takes move up.
                    let mut taken = 0;
                    for x in into.windows.iter_mut() {
                        if x.index != taken {
                            break;
                        }
                        x.index += 1;
                        taken += 1;
                    }
                    into.last_active = into.last_active.map(|i| if i < taken { i + 1 } else { i });
                    w.index = 0;
                    into.windows.insert(0, w);
                    if into.windows.len() > 1 {
                        into.active += 1;
                    }
                } else {
                    w.index = into.windows.last().map_or(0, |l| l.index + 1);
                    into.windows.push(w);
                }
                // It was the session's last: the session goes (`sync`),
                // and who was in it is in the one the tab went to.
                if self.sessions[si].windows.is_empty() {
                    let (gone, to) = (self.sessions[si].id, self.sessions[ti].id);
                    for c in self.clients.values_mut().filter(|c| c.session == gone) {
                        c.session = to;
                    }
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
            Command::SyncPanes(on) => {
                let w = self.win();
                w.sync = on.unwrap_or(!w.sync);
                let said = if w.sync { msg!("server.sync_on") } else { msg!("server.sync_off") };
                self.send(client, S2C::Message(said));
            }
            Command::SaveLayout(name) => {
                let path = self.save_layout(&name)?;
                self.send(client, S2C::Message(msg!("layout.saved", path = path.display())));
            }
            Command::LoadLayout(name) => {
                let sid = self.load_layout(&name)?;
                if let Some(c) = self.clients.get_mut(&client) {
                    c.session = sid;
                }
            }
            Command::PasteBuffer(id) => {
                let found = match id {
                    None => self.buffers.front(),
                    Some(id) => self.buffers.iter().find(|(i, _)| *i == id),
                };
                let text = found.map(|(_, t)| t.clone()).ok_or_else(|| err!("server.no_buffer"))?;
                self.paste(&text);
            }
            Command::ChooseBuffer => self.send(client, self.buffers_msg()),
            Command::DeleteBuffer(id) => {
                self.buffers.retain(|(i, _)| *i != id);
                self.send(client, self.buffers_msg());
            }
            Command::Record { text, file, stop } => {
                let (started, path) = self.record(focus, text, file, stop, true)?;
                self.send(client, S2C::Message(if started { msg!("record.started", path = path) } else { msg!("record.stopped", path = path) }));
            }
            other => fail!("server.not_server_command", command = format!("{other:?}")),
        }
        Ok(())
    }

    /// With `kill`, panes held by remote agents are ended too; without, they
    /// stay with their agents and the saved state says where they are.
    /// Read the settings again, and have every client do so. As they were
    /// if the file is not one that can be read.
    fn reload_config(&mut self) -> Result<()> {
        // With why, on one line: it is said on a bar.
        let cfg = Config::load().map_err(|e| anyhow::anyhow!("{}", format!("{e:#}").split_whitespace().collect::<Vec<_>>().join(" ")))?;
        self.ssh = Ssh::new(&cfg, &self.runtime);
        self.cfg = cfg;
        self.config_seen = config_stat();
        let other = crate::config::other_path().map(|p| p.to_string_lossy().into_owned());
        for c in self.clients.values().filter(|c| c.attached) {
            let _ = c.tx.send(S2C::Config(other.clone()));
        }
        Ok(())
    }

    /// The settings are in this file from now on (in the usual one, for
    /// none). Where they are then.
    fn load_config(&mut self, path: Option<String>) -> Result<String> {
        if let Some(p) = path.as_deref().filter(|p| !Path::new(p).is_absolute() || !Path::new(p).is_file()) {
            fail!("config.no_file", path = p);
        }
        // Not from under an editor: what it saves would go to the file
        // that is no longer read.
        self.editing.retain(|id| self.panes.contains_key(id));
        if !self.editing.is_empty() {
            fail!("config.being_edited");
        }
        // As it was, if the file is not one that can be read.
        let before = crate::config::other_path();
        crate::config::use_path(path.map(PathBuf::from));
        if let Err(e) = self.reload_config() {
            crate::config::use_path(before);
            return Err(e);
        }
        Ok(crate::config::config_path().map(|p| p.display().to_string()).unwrap_or_default())
    }

    /// The file of the settings was written since it was read: read it
    /// again, and say how that went.
    fn config_look(&mut self) {
        let now = config_stat();
        if now == self.config_seen {
            return;
        }
        self.config_seen = now;
        let said = match self.reload_config() {
            Ok(()) => msg!("config.reloaded"),
            Err(e) => msg!("config.not_applied", reason = format!("{e:#}")),
        };
        for c in self.clients.values().filter(|c| c.attached) {
            let _ = c.tx.send(S2C::Message(said.clone()));
        }
    }

    /// Look at the file of the settings again in a while, as long as it is
    /// open in an editor here.
    fn watch_config(&mut self) {
        if self.watching || self.editing.is_empty() {
            return;
        }
        self.watching = true;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = tx.send(Event::ConfigLook).await;
        });
    }

    /// Have every pane that is held for this server elsewhere ended. Each
    /// holder is then asked for a pane that there cannot be: its answer,
    /// that there is none, comes after it has done the rest. Who to hear
    /// that from.
    fn end_held(&mut self) -> Vec<Route> {
        for (id, p) in &self.panes {
            if p.agent_spawned {
                self.to_agent(&p.route, PaneReq::Kill { id: *id });
            }
        }
        let asked: Vec<Route> = self.links.iter().filter(|(_, l)| l.tx.is_some()).map(|(r, _)| r.clone()).collect();
        for route in &asked {
            self.to_agent(route, PaneReq::Attach { id: PaneId::MAX });
        }
        asked
    }

    fn shutdown(&mut self, kill: bool, restart: bool) {
        for c in self.clients.values() {
            let _ = c.tx.send(if restart { S2C::Restart } else { S2C::Exit(msg!("server.bye.server_exited")) });
        }
        if kill {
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
    fn what_an_older_server_wrote_down_is_still_read() {
        // Before it wrote down every pane: only the ones agents held, and
        // nothing of which were held, where they were or which tab was current.
        let old =
            r#"{"next_id":7,"sessions":[{"name":"0","windows":[{"index":1,"name":"remote","root":{"Leaf":3},"focus":3,"panes":[[3,["omega"]]]}]}]}"#;
        let state: SavedState = serde_json::from_str(old).unwrap();
        let (s, w) = (&state.sessions[0], &state.sessions[0].windows[0]);
        assert_eq!((state.next_id, s.active, s.last_active, s.outside), (7, None, None, false));
        assert!(w.held.is_none() && w.cwd.is_empty() && w.outside.is_empty());
        // What is written now says all of it.
        let new = r#"{"next_id":7,"sessions":[{"name":"0","active":1,"last_active":0,"windows":[{"index":1,"name":null,"root":{"Leaf":3},"focus":3,"panes":[[3,[]]],"held":[3],"cwd":[[3,"/tmp"]]}]}]}"#;
        let state: SavedState = serde_json::from_str(new).unwrap();
        let w = &state.sessions[0].windows[0];
        assert_eq!((state.sessions[0].active, w.held.clone(), w.cwd.clone()), (Some(1), Some(vec![3]), vec![(3, "/tmp".to_string())]));
    }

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
