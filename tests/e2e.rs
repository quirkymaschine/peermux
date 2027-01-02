//! End-to-end tests: the real binary on a pseudo-terminal, with its own
//! runtime directory and config, and a stand-in for ssh.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_peermux");
static N: AtomicU32 = AtomicU32::new(0);

/// Most tests look at the panes and the bar alone.
const QUIET: &str = "welcome = false\nhints = false\n";

struct Env {
    dir: PathBuf,
    /// Use the real ssh, with the user's own keys and configuration.
    real: bool,
    /// The test terminal answers the kitty keyboard protocol query.
    kitty: bool,
}

struct Client {
    screen: Arc<Mutex<vt100::Parser>>,
    /// Everything the program wrote to the terminal.
    raw: Arc<Mutex<Vec<u8>>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
}

impl Env {
    fn new(config: &str) -> Env {
        let dir = PathBuf::from(format!("/tmp/pmt-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["rt", "home", "ssh", "state"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::set_permissions(dir.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let shim = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-ssh.sh");
        let ssh = format!("[ssh]\ncommand = '{shim}'\n");
        let config = config.replace("@DIR@", &dir.to_string_lossy());
        // A test's own [ssh] settings go into the same table.
        let config = if config.contains("[ssh]\n") { config.replace("[ssh]\n", &ssh) } else { format!("{config}\n{ssh}") };
        std::fs::write(dir.join("config.toml"), format!("{}{config}", if config.contains("welcome") { "" } else { QUIET })).unwrap();
        Env { dir, real: false, kitty: false }
    }

    fn real() -> Env {
        let mut env = Env::new("");
        // PEERMUX_TEST_SSH: an ssh command to use in place of `ssh`, such as
        // a wrapper that passes `-F` for a test host.
        let config = std::env::var("PEERMUX_TEST_SSH").map(|c| format!("[ssh]\ncommand = '{c}'\n")).unwrap_or_default();
        std::fs::write(env.dir.join("config.toml"), format!("{QUIET}{config}")).unwrap();
        env.real = true;
        env
    }

    fn command(&self, args: &[&str]) -> CommandBuilder {
        self.command_of(BIN, args)
    }

    /// The same, of another peermux than the one under test.
    fn command_of(&self, bin: &str, args: &[&str]) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(bin);
        cmd.args(args);
        cmd.env_clear();
        let bin_dir = PathBuf::from(BIN).parent().unwrap().to_path_buf();
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()));
        cmd.env("TERM", "xterm-256color");
        cmd.env("SHELL", "/bin/sh");
        if self.real {
            for k in ["HOME", "SSH_AUTH_SOCK", "USER"] {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
        } else {
            cmd.env("HOME", self.dir.join("home"));
        }
        cmd.env("PEERMUX_RUNTIME_DIR", self.dir.join("rt"));
        cmd.env("PEERMUX_CONFIG", self.dir.join("config.toml"));
        cmd.env("PEERMUX_STATE_DIR", self.dir.join("state"));
        cmd.env("PEERMUX_AGENT_EXIT_WHEN_IDLE", "1");
        cmd.env("FAKE_SSH_DIR", self.dir.join("ssh"));
        cmd.cwd(&self.dir);
        cmd
    }

    fn attach(&self) -> Client {
        self.run(&[])
    }

    fn run(&self, args: &[&str]) -> Client {
        self.spawn(self.command(args))
    }

    fn spawn(&self, cmd: CommandBuilder) -> Client {
        let (rows, cols) = (24, 100);
        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }).unwrap();
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let screen = Arc::new(Mutex::new(vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0)));
        let mut reader = pair.master.try_clone_reader().unwrap();
        let sink = screen.clone();
        let raw = Arc::new(Mutex::new(Vec::new()));
        let raw_sink = raw.clone();
        let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let answer = writer.clone();
        let kitty = self.kitty;
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().process(&buf[..n]);
                raw_sink.lock().unwrap().extend_from_slice(&buf[..n]);
                // Answer the start-up queries the way a terminal would.
                if buf[..n].windows(3).any(|w| w == b"\x1b[c") {
                    let reply: &[u8] = if kitty { b"\x1b[?0u\x1b[?62c" } else { b"\x1b[?62c" };
                    let mut w = answer.lock().unwrap();
                    let _ = w.write_all(reply);
                    let _ = w.flush();
                }
            }
        });
        Client { screen, raw, writer, child, _master: pair.master }
    }

    /// Run to completion without a terminal and return what it printed.
    fn output(&self, args: &[&str]) -> String {
        let mut cmd = std::process::Command::new(BIN);
        cmd.args(args)
            .env("PEERMUX_RUNTIME_DIR", self.dir.join("rt"))
            .env("PEERMUX_CONFIG", self.dir.join("config.toml"))
            .env("PEERMUX_STATE_DIR", self.dir.join("state"));
        let out = cmd.output().unwrap();
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    }

    /// A file the stand-in writes a moment after the pane says it is
    /// connected.
    fn read_when_written(&self, name: &str) -> String {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            match std::fs::read_to_string(self.dir.join(name)) {
                Ok(text) if !text.trim().is_empty() => return text,
                _ if Instant::now() > end => panic!("{name} was not written"),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn ssh_log(&self) -> String {
        std::fs::read_to_string(self.dir.join("ssh/log")).unwrap_or_default()
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.dir.join("ssh").join(name), "").unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.command(&["kill-server"]).as_unix_command_line().map(|_| ());
        let mut cmd = std::process::Command::new(BIN);
        cmd.arg("kill-server")
            .env("PEERMUX_RUNTIME_DIR", self.dir.join("rt"))
            .env("PEERMUX_CONFIG", self.dir.join("config.toml"))
            .env("PEERMUX_STATE_DIR", self.dir.join("state"));
        let _ = cmd.output();
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Client {
    fn text(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    fn send(&mut self, s: &str) {
        let mut w = self.writer.lock().unwrap();
        w.write_all(s.as_bytes()).unwrap();
        w.flush().unwrap();
    }

    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.raw.lock().unwrap()).into_owned()
    }

    #[track_caller]
    fn wait_raw(&self, needle: &str) {
        let end = Instant::now() + Duration::from_secs(15);
        while !self.raw().contains(needle) {
            assert!(Instant::now() < end, "timed out waiting for {needle:?} in the terminal output; screen:\n{}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn wait(&self, what: &str, pred: impl Fn(&str) -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let t = self.text();
            if pred(&t) {
                return;
            }
            if Instant::now() > end {
                panic!("timed out waiting for {what}; screen:\n{t}\n--");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn wait_for(&self, needle: &str) {
        self.wait(needle, |t| t.contains(needle));
    }

    fn status(&self) -> String {
        self.text().lines().last().unwrap_or("").to_string()
    }

    #[track_caller]
    fn wait_exit(&mut self) {
        let end = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "client did not exit; screen:\n{}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

const PREFIX: &str = "\x02";

#[test]
fn local_tabs_splits_detach_reattach() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send("echo one-$((40+2))\r");
    c.wait_for("one-42");

    // New window: tmux's `c`, shown tmux's way.
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 sh ▸1 sh ");
    assert!(!c.text().contains("one-42"));
    c.send("echo two-$((1+1))\r");
    c.wait_for("two-2");

    // Split: a separator appears and the new pane has the focus.
    c.send(&format!("{PREFIX}%"));
    c.wait("separator", |t| t.lines().take(20).all(|l| l.chars().nth(50) == Some('│')));
    c.send("echo three-$((2+1))\r");
    c.wait("output in the right pane", |t| t.lines().any(|l| l.chars().skip(51).collect::<String>().contains("three-3")));
    // Back to the left pane with an arrow; typing lands there.
    c.send(&format!("{PREFIX}\x1b[D"));
    c.send("echo four-$((2+2))\r");
    c.wait("output in the left pane", |t| t.lines().any(|l| l.chars().take(50).collect::<String>().contains("four-4")));

    // Zoom hides the separator; again restores it.
    c.send(&format!("{PREFIX}z"));
    c.wait_for(" zoom ");
    assert!(!c.text().contains('│'));
    c.send(&format!("{PREFIX}z"));
    c.wait("separator back", |t| t.contains('│'));

    // The prefix twice reaches the shell as a literal C-b.
    c.send("cat -v\r");
    c.send(&format!("{PREFIX}{PREFIX}\r"));
    c.wait_for("^B");
    c.send("\x04");

    // Another prefix for this client: C-a does what C-b did, C-b is the
    // pane's, and C-a twice is a literal C-a.
    let config = std::fs::read(env.dir.join("config.toml")).unwrap();
    c.send(&format!("{PREFIX}:set-option prefix C-a\r"));
    c.wait_for("prefix is now C-a");
    c.send("\x01z");
    c.wait_for(" zoom ");
    c.send("\x01z");
    c.wait("separator back", |t| t.contains('│'));
    c.send("cat -v\r");
    c.send(&format!("{PREFIX}z\x01\x01\r"));
    c.wait_for("^Bz^A");
    assert!(c.text().contains('│'));
    c.send("\x04");
    c.send("\x01:set-option prefix\r");
    c.wait_for("prefix: C-a");

    // Detach, then a new client sees the same windows and contents, and
    // has the prefix of the config, which was not written to.
    c.send("\x01d");
    c.wait_exit();
    assert_eq!(std::fs::read(env.dir.join("config.toml")).unwrap(), config);
    let mut c = env.attach();
    c.wait_for("·0 sh ▸1 sh ");
    c.wait_for("three-3");
    c.wait_for("four-4");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("one-42");
    c.wait_for("▸0 sh ·1 sh ");

    // The last shell exiting ends the server and the client.
    c.send("exit\r");
    c.wait_for("▸1 sh ");
    c.send("exit\r");
    c.wait("one pane left", |t| !t.contains('│'));
    c.send(&format!("{PREFIX}xy"));
    c.wait_exit();
}

#[test]
fn ssh_tab_and_tab_from_there() {
    let env = Env::new("[osc]\nallow = []\n");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");

    // Open a host: its password prompt shows up in the new tab.
    c.send(&format!("{PREFIX}S"));
    c.wait_for("Host:");
    c.send("alpha\r");
    c.wait_for("alpha password:");
    c.wait_for("▸1 alpha ");
    c.send("secret\r");
    c.wait_for("alpha ● ssh");
    c.send("echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-alpha-2");

    // One prefix press works in the remote tab exactly as in a local one.
    c.send(&format!("{PREFIX}%"));
    c.wait("split on the same host", |t| t.contains('│'));
    c.send("echo split-$FAKE_HOST-$((1+1))\r");
    c.wait_for("split-alpha-2");

    // A tab from here: `db` as reached from alpha, i.e. through it.
    c.send(&format!("{PREFIX}Fdb\r"));
    c.wait_for("db password:");
    assert!(!c.text().contains("alpha password:"));
    c.send("secret\r");
    c.wait_for("alpha›db ● ssh");
    c.send("echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-db-2");
    assert!(c.status().contains("▸2 alpha›db "), "{}", c.status());
    // db is reached through alpha's shared connection, which was not
    // authenticated a second time.
    let log = env.ssh_log();
    assert!(log.lines().any(|l| l.contains("ProxyCommand=") && l.contains("-W '[%h]:%p' -- alpha") && l.ends_with("-tt -- db")), "{log}");
    assert_eq!(log.lines().filter(|l| l.ends_with("-fN -- alpha")).count(), 1, "{log}");

    // Wrong password: the pane stays, and Enter tries again.
    c.send(&format!("{PREFIX}:new-window beta\r"));
    c.wait_for("beta password:");
    c.send("wrong\r");
    c.wait_for("could not connect");
    c.send("\r");
    c.wait("second prompt", |t| t.matches("beta password:").count() == 2);
    c.send("secret\r");
    c.wait_for("beta ● ssh");

    // A bad target is refused with a message, tmux style.
    c.send(&format!("{PREFIX}:new-window 'a;b'\r"));
    c.wait_for("invalid host");

    // Stopping the server closes the shared connections it made.
    assert!(env.dir.join("ssh/master.alpha").exists());
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
    let end = Instant::now() + Duration::from_secs(5);
    while env.dir.join("ssh/master.alpha").exists() || env.dir.join("ssh/master.db").exists() {
        assert!(Instant::now() < end, "shared connections were left open");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn no_nesting_requests_go_to_the_outer_peermux() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");

    // Started inside a pane, peermux refuses to nest. Without the
    // environment variable it still finds out, by asking the terminal.
    c.send("env -u PEERMUX -u PEERMUX_PANE peermux; echo rc-$?\r");
    c.wait_for("already a peermux pane");
    c.wait_for("rc-1");

    // `open` from a pane asks the outer peermux, which asks the user.
    c.send("clear; env -u PEERMUX -u PEERMUX_PANE peermux open gamma\r");
    c.wait_for("asks to open gamma — press C-b to answer");
    // The question does not take the keyboard: a y typed now is typed
    // into the shell, and nothing is opened.
    c.send("echo y-$((20+2))\r");
    c.wait_for("y-22");
    assert!(c.status().contains("asks to open gamma — press C-b to answer"), "{}", c.status());
    c.send(PREFIX);
    c.wait_for("asks to open gamma — allow? (y/n)");
    c.send("n");
    c.wait("prompt gone", |t| !t.contains("asks to open gamma"));
    assert!(c.status().starts_with(" 0 ▸0 sh "), "{}", c.status());
    c.send("clear; env -u PEERMUX -u PEERMUX_PANE peermux open gamma\r");
    c.wait_for("asks to open gamma — press C-b to answer");
    c.send(&format!("{PREFIX}y"));
    c.wait_for("gamma password:");
    c.wait_for("▸1 gamma ");

    // A raw escape sequence can ask too, but never for anything but ssh,
    // and never without the question.
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ");
    c.send(
        "clear; printf '\\033]7717;open;abs;-oProxyCommand=evil\\007\\033]7717;run;abs;x\\007\\033]7717;open;rel;local\\007'; echo done-$((1+1))\r",
    );
    c.wait_for("done-2");
    std::thread::sleep(Duration::from_millis(300));
    assert!(c.status().starts_with(" 0 ▸0 sh ·1 gamma "), "{}", c.status());

    // With the socket at hand (a local pane) no question is needed.
    c.send("clear; peermux open delta\r");
    c.wait_for("delta password:");
    c.wait_for("▸2 delta ");
}

#[test]
fn agent_pane_survives_a_dropped_link() {
    let env = Env::new("");
    env.touch("agent.omega");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}Somega\r"));
    c.wait_for("omega password:");
    c.send("secret\r");
    c.wait_for("omega ● persistent");
    c.send("KEEP=kept; echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-omega-2");

    // Cut the connection and keep it down for a moment.
    env.touch("down");
    std::fs::remove_file(env.dir.join("ssh/master.omega")).unwrap();
    let pid = std::fs::read_to_string(env.dir.join("ssh/bridge.pid")).unwrap();
    std::process::Command::new("kill").arg(pid.trim()).status().unwrap();
    c.wait_for("omega ● reconnecting");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(c.status().contains("reconnecting"));

    // Back up: the same shell is there, screen and state intact.
    std::fs::remove_file(env.dir.join("ssh/down")).unwrap();
    c.wait_for("omega ● persistent");
    c.wait_for("on-omega-2");
    c.send("echo still-$KEEP\r");
    c.wait_for("still-kept");

    // A second pane on the host shares the agent; exiting closes just it.
    c.send(&format!("{PREFIX}\""));
    c.wait("split", |t| t.contains('─'));
    c.send("echo second-$FAKE_HOST-$((1+1))\r");
    c.wait_for("second-omega-2");
    c.send("exit\r");
    c.wait("split closed", |t| !t.contains('─'));
    c.wait_for("still-kept");

    // A host without peermux falls back to plain ssh without a word.
    c.send(&format!("{PREFIX}Splain\r"));
    c.wait_for("plain password:");
    c.send("secret\r");
    c.wait_for("plain ● ssh");
}

#[test]
fn plain_ssh_pane_reconnects_by_itself() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}Splain\r"));
    c.wait_for("plain password:");
    c.send("secret\r");
    c.wait_for("plain ● ssh");
    c.send("MARK=old; echo up-$((1+1))\r");
    c.wait_for("up-2");

    // The connection goes: the pane says so and keeps trying.
    env.touch("down");
    // The shell first: it needs the connection to start at all.
    let pid = env.read_when_written("ssh/shell.plain.pid");
    std::fs::remove_file(env.dir.join("ssh/master.plain")).unwrap();
    std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
    c.wait_for("plain ● reconnecting");
    c.wait_for("connection lost; reconnecting");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(c.status().contains("reconnecting"), "{}", c.status());

    // The host is back: a new shell in the same pane, under what was there.
    std::fs::remove_file(env.dir.join("ssh/down")).unwrap();
    c.wait_for("plain ● ssh");
    c.wait_for("reconnected; this is a new shell");
    c.send("echo shell-${MARK:-new}\r");
    c.wait_for("shell-new");
    assert!(c.text().contains("up-2"), "{}", c.text());

    // A shell that ends by itself closes the pane, whatever its last
    // command returned: that is not a lost connection.
    c.send("false\r");
    c.send("exit\r");
    c.wait("the pane closed", |t| t.contains(" 0 ▸0 sh ") && !t.lines().last().unwrap_or("").contains("plain"));
}

#[test]
fn plain_ssh_pane_waits_for_enter_when_told_to() {
    let env = Env::new("[ssh]\nreconnect = false\n");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}Splain\r"));
    c.wait_for("plain password:");
    c.send("secret\r");
    c.wait_for("plain ● ssh");
    // The shell first: it needs the connection to start at all.
    let pid = env.read_when_written("ssh/shell.plain.pid");
    std::fs::remove_file(env.dir.join("ssh/master.plain")).unwrap();
    std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
    c.wait_for("plain ● disconnected");
    c.wait_for("connection lost; press Enter to reconnect");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(c.status().contains("disconnected"), "{}", c.status());
    c.send("\r");
    c.wait_for("plain ● ssh");
    c.send("echo back-$((1+1))\r");
    c.wait_for("back-2");
}

#[test]
fn welcome_screen_and_hints_bar() {
    let env = Env::new("welcome = true\nhints = true\n");
    std::fs::create_dir_all(env.dir.join("home/.ssh/config.d")).unwrap();
    std::fs::write(env.dir.join("home/.ssh/config"), "Host alpha\n  User me\nHost *.example beta\nInclude config.d/*\n").unwrap();
    std::fs::write(env.dir.join("home/.ssh/config.d/more"), "Host gamma\n").unwrap();
    let last2 = |t: &str| t.lines().rev().take(2).map(String::from).collect::<Vec<_>>();

    // A plain start opens on the welcome screen, with the hosts ssh knows.
    let mut c = env.attach();
    c.wait_for("Local shells and SSH hosts");
    c.wait_for("Continue in session 0");
    c.wait("hosts from the ssh configuration", |t| t.contains("alpha") && t.contains("beta") && t.contains("gamma") && !t.contains("example"));
    c.wait("hints for this screen", |t| {
        last2(t)[0].contains("Enter open") && last2(t)[0].contains("C-b ? all keys") && last2(t)[1].contains(" 0 ▸0 sh ")
    });

    // The prefix works from here: prefix ? is the list of this screen's
    // keys, not a ? typed into the field, and closing it is back here.
    c.send(&format!("{PREFIX}?"));
    c.wait("the key list from the welcome screen", |t| {
        t.contains("Keys on the welcome screen") && t.contains("type a host") && !t.contains("Local shells and SSH hosts")
    });
    c.send("q");
    c.wait("the key list closed", |t| !t.contains("Keys on the welcome screen") && t.contains("Local shells and SSH hosts"));
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let mut c = env.attach();
    c.wait_for("Local shells and SSH hosts");

    // Typing narrows the list; Enter opens the host as a tab.
    c.send("gam");
    c.wait("narrowed", |t| t.contains("gamma") && !t.contains("alpha") && !t.contains("Continue"));
    c.send("\r");
    c.wait_for("gamma password:");
    c.send("secret\r");
    c.wait_for("gamma ● ssh");
    assert!(!c.text().contains("Local shells and SSH hosts"));
    c.wait("the bar, then the hints under it", |t| last2(t)[1].contains("▸1 gamma") && last2(t)[0].starts_with(" C-b  c new tab  S ssh host"));
    // The panes get the rows above both bars.
    c.send("stty size\r");
    c.wait_for("22 100");

    // The hints follow what the keys mean.
    c.send(&format!("{PREFIX}["));
    c.wait("copy-mode hints", |t| last2(t)[0].contains("Space select") && last2(t)[0].contains("Enter copy"));
    c.send("q");
    c.send(&format!("{PREFIX}:"));
    c.wait("prompt hints", |t| last2(t)[0].contains("Enter run") && last2(t)[0].contains("Esc cancel"));
    c.send("\x1b");
    c.wait("back to the usual hints", |t| last2(t)[0].contains("c new tab"));

    // Coming back: the screen again, Escape leaves it as it was.
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let mut c = env.attach();
    c.wait_for("Continue in session 0");
    assert!(c.text().contains("2 tabs"), "{}", c.text());
    c.send("\x1b");
    c.wait("the panes again", |t| !t.contains("Local shells and SSH hosts") && t.contains("22 100"));
    // Naming a session skips it.
    let other = env.run(&["attach", "-t", "0"]);
    other.wait_for("▸1 gamma");
    assert!(!other.text().contains("Local shells and SSH hosts"));
}

#[test]
fn saved_aliases() {
    let env = Env::new("");
    let file = || std::fs::read_to_string(env.dir.join("aliases.toml")).unwrap_or_default();
    // The file is kept in the order of the names.
    let sorted = |text: &str| {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        lines.sort();
        lines
    };
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}Salpha\r"));
    c.wait_for("alpha password:");
    c.send("secret\r");
    c.wait_for("alpha ● ssh");
    c.send(&format!("{PREFIX}Fdb\r"));
    c.wait_for("db password:");
    c.send("secret\r");
    c.wait_for("alpha›db ● ssh");

    // Saving offers a name of four words; Enter keeps it.
    c.send(&format!("{PREFIX}A"));
    c.wait_for("Alias name: ");
    let status = c.status();
    let name = status.split("Alias name: ").nth(1).unwrap().split_whitespace().next().unwrap().to_string();
    assert!(name.split('-').count() == 4 && name.chars().all(|ch| ch.is_ascii_lowercase() || ch == '-'), "{status}");
    c.send("\r");
    c.wait_for(&format!("saved +{name} = alpha›db"));
    assert_eq!(file(), format!("{name} = \"alpha>db\"\n"));
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(env.dir.join("aliases.toml")).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);

    // Or the name is changed before it is saved.
    c.send(&format!("{PREFIX}A"));
    c.wait_for("Alias name: ");
    c.send("\x15work\r");
    c.wait_for("saved +work = alpha›db");

    // A name that is taken is not replaced without -f; a single host is
    // saved the same way; a local pane has nothing to save.
    c.send(&format!("{PREFIX}1"));
    c.wait_for("▸1 alpha ");
    c.send(&format!("{PREFIX}:save-alias work\r"));
    c.wait_for("+work already exists (it leads to alpha›db); use -f to replace it");
    c.send(&format!("{PREFIX}:save-alias +solo\r"));
    c.wait_for("saved +solo = alpha");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ");
    c.send(&format!("{PREFIX}:save-alias here\r"));
    c.wait_for("nothing to save");
    assert!(file().contains("solo = \"alpha\"\n") && file().contains("work = \"alpha>db\"\n") && !file().contains("here"), "{}", file());

    // An alias opens what it was saved for, alone or as part of a chain.
    c.send(&format!("{PREFIX}:new-window +work\r"));
    c.wait("the alias as a tab", |t| t.lines().last().unwrap().contains("▸3 alpha›db "));
    c.send("echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-db-2");
    c.send(&format!("{PREFIX}:new-window '+solo>gamma'\r"));
    c.wait_for("gamma password:");
    assert!(c.status().contains("▸4 alpha›gamma "), "{}", c.status());
    c.send(&format!("{PREFIX}:new-window +nope\r"));
    c.wait_for("no alias +nope");
    c.send(&format!("{PREFIX}:rename-alias work 'not ok'\r"));
    c.wait_for("\"not ok\" is not a valid alias name");
    c.send(&format!("{PREFIX}:rename-alias work prod\r"));
    c.wait_for("+work is now +prod");
    c.send(&format!("{PREFIX}:delete-alias solo\r"));
    c.wait_for("deleted +solo");
    assert_eq!(sorted(&file()), sorted(&format!("{name} = \"alpha>db\"\nprod = \"alpha>db\"\n")));

    // Aliases are this machine's. What a pane prints cannot ask for one,
    // though it can ask for a host as before.
    c.send(&format!("{PREFIX}1"));
    c.wait_for("▸1 alpha ");
    c.send("clear; printf '\\033]7717;open;abs;+prod\\007\\033]7717;open;rel;+prod\\007'; echo done-$((1+1))\r");
    c.wait_for("done-2");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!c.text().contains("asks to open") && !c.status().contains("·5 "), "{}", c.text());
    c.send("clear; printf '\\033]7717;open;abs;delta\\007'; echo done-$((2+2))\r");
    c.wait_for("alpha asks to open delta — press C-b to answer");
    c.send(&format!("{PREFIX}n"));
    c.wait("question gone", |t| !t.contains("asks to open"));

    // Nor from a local pane, where the bytes may be another host's; and
    // `open` without the server's socket says so.
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ");
    c.send("clear; printf '\\033]7717;open;abs;+prod\\007'; env -u PEERMUX -u PEERMUX_PANE peermux open +prod; echo rc-$?\r");
    c.wait_for("an alias can only be opened from a local pane");
    c.wait_for("rc-1");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!c.text().contains("asks to open") && !c.status().contains("·5 "), "{}", c.text());
    // With the socket at hand, `open` in a local pane opens it.
    c.send("clear; peermux open +prod\r");
    c.wait("the alias opened from a pane", |t| t.lines().last().unwrap().contains("▸5 alpha›db "));

    // The command line works on the same file.
    let listed = env.output(&["alias"]);
    assert!(listed.contains(&format!("+{name}")) && listed.contains("+prod") && listed.contains("alpha›db"), "{listed}");
    assert_eq!(env.output(&["alias", "ls"]), listed);
    assert!(env.output(&["alias", "add", "two", "+prod>x"]).contains("saved +two = alpha›db›x"));
    assert!(env.output(&["alias", "add", "two", "y"]).contains("+two already exists (it leads to alpha›db›x); use -f to replace it"));
    assert!(env.output(&["alias", "add", "-f", "+two", "y"]).contains("saved +two = y"));
    assert!(env.output(&["alias", "add", "a_b", "y"]).contains("\"a_b\" is not a valid alias name"));
    assert!(env.output(&["alias", "add", "bad", "a;b"]).contains("invalid host"));
    assert!(env.output(&["alias", "add", "bad", "+nope>x"]).contains("no alias +nope"));
    assert!(env.output(&["alias", "add", "bad", "local"]).contains("nothing to save"));
    assert!(env.output(&["alias", "mv", "two", "prod"]).contains("+prod already exists (it leads to alpha›db)\n"));
    assert!(env.output(&["alias", "mv", "two", "three"]).contains("+two is now +three"));
    assert!(env.output(&["alias", "rm", "+three"]).contains("deleted +three"));
    assert!(env.output(&["alias", "rm", "three"]).contains("no alias +three"));
    assert_eq!(sorted(&file()), sorted(&format!("{name} = \"alpha>db\"\nprod = \"alpha>db\"\n")));
    // A change made there reaches the running server.
    assert!(env.output(&["alias", "add", "late", "beta"]).contains("saved +late = beta"));
    c.send(&format!("{PREFIX}:new-window +late\r"));
    c.wait_for("beta password:");
}

#[test]
fn aliases_on_the_welcome_screen() {
    let env = Env::new("welcome = true\nhints = false\n");
    assert!(env.output(&["alias"]).contains("no saved aliases"));
    assert!(env.output(&["alias", "add", "work", "alpha>db"]).contains("saved +work = alpha›db"));
    let mut c = env.attach();
    c.wait_for("Local shells and SSH hosts");
    c.wait("the alias and its route", |t| t.lines().any(|l| l.contains("alias") && l.contains("+work") && l.contains("alpha›db")));
    c.send("+wo\r");
    c.wait_for("alpha password:");
    c.wait("the alias as a tab", |t| t.lines().last().unwrap().contains("▸1 alpha›db "));
}

/// Run to completion without a terminal: (exit status, stdout, stderr).
fn run_plain(env: &Env, args: &[&str]) -> (i32, String, String) {
    let mut cmd = std::process::Command::new(BIN);
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", env.dir.join("home"))
        .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
        .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
        .env("PEERMUX_STATE_DIR", env.dir.join("state"))
        .env("FAKE_SSH_DIR", env.dir.join("ssh"))
        .stdin(std::process::Stdio::null());
    let out = cmd.output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn run_a_command_on_a_target() {
    let env = Env::new("");
    // Nothing can be asked: a host that wants a password is not reached,
    // and the message names it. No server is needed or started.
    let (code, out, err) = run_plain(&env, &["run", "alpha", "--", "echo", "hi"]);
    assert_eq!((code, out.as_str()), (255, ""), "{err}");
    assert!(err.contains("could not connect to alpha. If it needs a password"), "{err}");
    assert!(!env.dir.join("rt/default.sock").exists());

    // Hosts that let this machine in without a question.
    for known in ["known.alpha", "known.db"] {
        env.touch(known);
    }
    let (code, out, err) = run_plain(&env, &["run", "alpha", "--", "sh", "-c", "echo on-$FAKE_HOST; echo oops >&2; exit 7"]);
    assert_eq!((code, out.as_str(), err.as_str()), (7, "on-alpha\n", "oops\n"));
    // Words stay whole, and options after the target are the command's.
    let (code, out, _) = run_plain(&env, &["run", "alpha", "printf", "%s|", "a b", "-n", "it's"]);
    assert_eq!((code, out.as_str()), (0, "a b|-n|it's|"));
    // Behind a bastion, through the bastion's shared connection; and the
    // hop that fails is the one named.
    let (code, out, _) = run_plain(&env, &["run", "alpha>db", "--", "sh", "-c", "echo on-$FAKE_HOST"]);
    assert_eq!((code, out.as_str()), (0, "on-db\n"));
    let log = env.ssh_log();
    assert!(log.lines().any(|l| l.contains("ProxyCommand=") && l.contains("BatchMode=yes -T -- db ")), "{log}");
    assert_eq!(log.lines().filter(|l| l.ends_with("-fN -o BatchMode=yes -- alpha")).count(), 2, "{log}");
    let (code, _, err) = run_plain(&env, &["run", "alpha>beta", "true"]);
    assert!(code == 255 && err.contains("could not connect to alpha›beta"), "{err}");

    // By alias, and on this machine.
    assert!(env.output(&["alias", "add", "work", "alpha>db"]).contains("saved +work"));
    let (code, out, _) = run_plain(&env, &["run", "+work", "--", "sh", "-c", "echo via-$FAKE_HOST"]);
    assert_eq!((code, out.as_str()), (0, "via-db\n"));
    let (code, out, _) = run_plain(&env, &["run", "local", "--", "sh", "-c", "echo here-${FAKE_HOST:-none}; exit 2"]);
    assert_eq!((code, out.as_str()), (2, "here-none\n"));

    // A time limit, and everything as one JSON object.
    let begun = Instant::now();
    let (code, out, err) = run_plain(&env, &["run", "--timeout", "1", "alpha", "--", "sh", "-c", "echo early; sleep 30"]);
    assert_eq!((code, out.as_str()), (124, "early\n"), "{err}");
    assert!(err.contains("timed out after 1 second") && begun.elapsed() < Duration::from_secs(10), "{err}");
    let (code, out, err) = run_plain(&env, &["run", "--json", "alpha", "--", "sh", "-c", "echo out; echo err >&2; exit 3"]);
    assert_eq!((code, err.as_str()), (3, ""));
    assert_eq!(out, "{\"exit\":3,\"stdout\":\"out\\n\",\"stderr\":\"err\\n\",\"timed_out\":false,\"truncated\":false}\n");
    let (code, out, _) = run_plain(&env, &["run", "--json", "gamma", "true"]);
    assert!(code == 255 && out.contains("\"exit\":255") && out.contains("could not connect to gamma"), "{out}");

    // Bad targets and missing commands are refused before anything runs.
    let (code, _, err) = run_plain(&env, &["run", "a;b", "true"]);
    assert!(code == 1 && err.contains("invalid host"), "{err}");
    let (code, _, err) = run_plain(&env, &["run", "+nope", "true"]);
    assert!(code == 1 && err.contains("no alias +nope"), "{err}");
    assert_ne!(run_plain(&env, &["run", "alpha"]).0, 0);

    // What can be named as a target.
    let (code, out, _) = run_plain(&env, &["hosts"]);
    assert_eq!(code, 0);
    assert!(out.contains("+work\talpha›db\n"), "{out}");
    let (_, out, _) = run_plain(&env, &["hosts", "--json"]);
    assert!(out.starts_with("{\"aliases\":[{\"name\":\"work\",\"route\":[\"alpha\",\"db\"],\"target\":\"+work\"}],\"hosts\":["), "{out}");
    let (_, out, _) = run_plain(&env, &["alias", "--json"]);
    assert_eq!(out, "[{\"name\":\"work\",\"route\":[\"alpha\",\"db\"],\"target\":\"+work\"}]\n");
    assert_eq!(run_plain(&env, &["alias", "ls", "--json"]).1, out);
}

#[test]
fn copying_files_between_machines() {
    let env = Env::new("");
    let dir = env.dir.join("files");
    std::fs::create_dir_all(dir.join("here/tree/sub")).unwrap();
    std::fs::create_dir_all(dir.join("there")).unwrap();
    let at = |p: &str| dir.join(p).to_string_lossy().into_owned();
    // More than one read's worth, and not text.
    let big: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
    std::fs::write(dir.join("here/big.bin"), &big).unwrap();
    std::fs::write(dir.join("here/tree/a.txt"), "a").unwrap();
    std::fs::write(dir.join("here/tree/sub/b.txt"), "b").unwrap();

    // Nothing can be asked: a host that wants a password is not reached.
    let (code, _, err) = run_plain(&env, &["cp", &at("here/big.bin"), &format!("alpha:{}", at("there"))]);
    assert!(code == 255 && err.contains("could not connect to alpha. If it needs a password"), "{err}");
    assert!(!dir.join("there/big.bin").exists());
    for known in ["known.alpha", "known.db", "known.beta"] {
        env.touch(known);
    }

    // Up to a host, into a directory; nothing is said when it goes well.
    let (code, out, err) = run_plain(&env, &["cp", &at("here/big.bin"), &format!("alpha:{}", at("there"))]);
    assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));
    assert!(std::fs::read(dir.join("there/big.bin")).unwrap() == big);
    // Down from a host behind a bastion, to a new name.
    let (code, _, err) = run_plain(&env, &["cp", &format!("alpha>db:{}", at("there/big.bin")), &at("here/back.bin")]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(std::fs::read(dir.join("here/back.bin")).unwrap() == big);
    let log = env.ssh_log();
    assert!(log.lines().any(|l| l.contains("ProxyCommand=") && l.contains("BatchMode=yes -T -- db ")), "{log}");
    // From one host to another, by alias, and what was copied as JSON.
    assert!(env.output(&["alias", "add", "work", "alpha>db"]).contains("saved +work"));
    let (code, out, err) = run_plain(&env, &["cp", "--json", &format!("+work:{}", at("there/big.bin")), &format!("beta:{}", at("there/third.bin"))]);
    assert_eq!((code, err.as_str()), (0, ""));
    let said: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(said["copied"][0]["bytes"], 1_200_000);
    assert_eq!(said["copied"][0]["to"], format!("beta:{}", at("there/third.bin")));
    assert!(std::fs::read(dir.join("there/third.bin")).unwrap() == big);

    // What is there is not replaced unless asked, and the host is named.
    let (code, _, err) = run_plain(&env, &["cp", &at("here/tree/a.txt"), &format!("alpha:{}", at("there/big.bin"))]);
    assert_eq!((code, err.as_str()), (1, format!("peermux: alpha:{} is already there: add -f to replace it\n", at("there/big.bin")).as_str()));
    let (code, _, _) = run_plain(&env, &["cp", "-f", &at("here/tree/a.txt"), &format!("alpha:{}", at("there/big.bin"))]);
    assert_eq!((code, std::fs::read(dir.join("there/big.bin")).unwrap()), (0, b"a".to_vec()));

    // A directory needs -r; several things go into a directory.
    let (code, _, err) = run_plain(&env, &["cp", &at("here/tree"), &format!("alpha:{}", at("there"))]);
    assert!(code == 1 && err.contains("is a directory: add -r to copy it"), "{err}");
    let (code, _, err) = run_plain(&env, &["cp", "-r", &at("here/tree"), &at("here/back.bin"), &format!("alpha>db:{}", at("there"))]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(std::fs::read_to_string(dir.join("there/tree/sub/b.txt")).unwrap(), "b");
    assert!(std::fs::read(dir.join("there/back.bin")).unwrap() == big);
    let (code, _, _) = run_plain(&env, &["cp", "-r", &format!("db:{}", at("there/tree")), &at("here/tree2")]);
    assert_eq!((code, std::fs::read_to_string(dir.join("here/tree2/a.txt")).unwrap().as_str()), (0, "a"));

    // Nothing of any of it is left lying about, and no server was needed.
    for d in ["here", "there"] {
        assert!(std::fs::read_dir(dir.join(d)).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".peermux-")));
    }
    assert!(!env.dir.join("rt/default.sock").exists());
    // Bad targets and too few paths are refused before anything runs.
    let (code, _, err) = run_plain(&env, &["cp", "a;b:x", &at("here")]);
    assert!(code == 1 && err.contains("invalid host"), "{err}");
    assert_ne!(run_plain(&env, &["cp", &at("here/big.bin")]).0, 0);
}

#[test]
fn files_are_sent_and_got_from_inside() {
    let env = Env::new("");
    env.touch("known.alpha");
    let dir = env.dir.join("files");
    std::fs::create_dir_all(dir.join("there")).unwrap();
    std::fs::write(dir.join("notes.txt"), "notes\n").unwrap();
    let at = |p: &str| dir.join(p).to_string_lossy().into_owned();
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // In a pane on this machine there is nothing to send.
    c.send(&format!("{PREFIX}U{} {}\r", at("notes.txt"), at("there")));
    c.wait_for("this pane is on this machine");
    // To the host of the focused pane, and back under another name.
    c.send(&format!("{PREFIX}:new-window alpha\r"));
    c.wait_for("▸1 alpha");
    c.send(&format!("{PREFIX}U{} {}\r", at("notes.txt"), at("there")));
    c.wait_for(&format!("copied to alpha:{} (6 B)", at("there/notes.txt")));
    assert_eq!(std::fs::read_to_string(dir.join("there/notes.txt")).unwrap(), "notes\n");
    c.send(&format!("{PREFIX}D{} {}\r", at("there/notes.txt"), at("back.txt")));
    c.wait_for(&format!("copied to {} (6 B)", at("back.txt")));
    assert_eq!(std::fs::read_to_string(dir.join("back.txt")).unwrap(), "notes\n");
    // Why not is said the same way.
    c.send(&format!("{PREFIX}D{} {}\r", at("there/notes.txt"), at("back.txt")));
    c.wait_for("is already there: add -f to replace it");
    c.send(&format!("{PREFIX}D{}\r", at("there/none")));
    c.wait_for("no such file or directory");
}

#[test]
fn tabs_opened_and_driven_from_outside() {
    let env = Env::new("");
    env.touch("known.alpha");
    // Without a server there is nothing to list.
    let (code, _, err) = run_plain(&env, &["ls", "--json"]);
    assert!(code == 1 && err.contains("no peermux server"), "{err}");

    // The user's own session.
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    let tree = |env: &Env| -> serde_json::Value { serde_json::from_str(&run_plain(env, &["ls", "--json"]).1).unwrap() };
    let mine = tree(&env)["sessions"][0]["windows"][0]["panes"][0].clone();
    assert_eq!((mine["state"].as_str(), mine["outside"].as_bool(), mine["label"].as_str()), (Some("local"), Some(false), Some("local")));
    let mine = format!("%{}", mine["id"]);

    // A tab from outside: it does not attach, lands in a session of its
    // own, and says which pane it is.
    let (code, out, err) = run_plain(&env, &["open", "--detached", "alpha"]);
    assert_eq!(code, 0, "{err}");
    let pane = out.trim().to_string();
    assert!(pane.starts_with('%') && pane[1..].parse::<u64>().is_ok(), "{out}");
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane, "--state", "ssh", "--timeout", "10"]).0, 0);
    let t = tree(&env);
    let agent = t["sessions"].as_array().unwrap().iter().find(|s| s["name"] == "programs").unwrap();
    assert_eq!((agent["outside"].as_bool(), agent["attached"].as_bool()), (Some(true), Some(false)));
    let p = &agent["windows"][0]["panes"][0];
    assert_eq!(format!("%{}", p["id"]), pane);
    assert_eq!((p["state"].as_str(), p["outside"].as_bool(), p["route"][0].as_str()), (Some("ssh"), Some(true), Some("alpha")));
    assert_eq!(t["sessions"][0]["outside"].as_bool(), Some(false));
    // The user's screen is as it was.
    assert!(c.status().starts_with(" 0 ▸0 sh "), "{}", c.status());

    // Type into it, wait for the answer, read it.
    assert_eq!(run_plain(&env, &["send-keys", "-t", &pane, "echo on-$FAKE_HOST-$((1+1))", "Enter"]).0, 0);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane, "--text", "on-alpha-2", "--timeout", "10"]).0, 0);
    let (code, out, _) = run_plain(&env, &["capture-pane", "-p", "-t", &pane]);
    assert!(code == 0 && out.lines().any(|l| l == "on-alpha-2"), "{out}");
    let shown: serde_json::Value = serde_json::from_str(&run_plain(&env, &["capture-pane", "-t", &pane, "--json"]).1).unwrap();
    assert_eq!((shown["state"].as_str(), shown["cols"].as_u64()), (Some("ssh"), Some(100)));
    assert!(shown["text"].as_str().unwrap().contains("on-alpha-2") && shown["output_bytes"].as_u64().unwrap() > 0, "{shown}");
    // -l: a word that names a key is text all the same.
    assert_eq!(run_plain(&env, &["send-keys", "-t", &pane, "-l", "echo Enter-"]).0, 0);
    assert_eq!(run_plain(&env, &["send-keys", "-t", &pane, "$((2+3))", "Enter"]).0, 0);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane, "--text", "Enter-5", "--timeout", "10"]).0, 0);
    // History: what scrolled away is still there to ask for.
    assert_eq!(run_plain(&env, &["send-keys", "-t", &pane, "seq 1 60", "Enter"]).0, 0);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane, "--quiet", "400", "--timeout", "10"]).0, 0);
    assert!(!run_plain(&env, &["capture-pane", "-t", &pane]).1.contains("on-alpha-2"));
    assert!(run_plain(&env, &["capture-pane", "-t", &pane, "-S", "200"]).1.contains("on-alpha-2"));
    // What does not come is not waited for longer than asked.
    let (code, _, err) = run_plain(&env, &["wait-for", "-t", &pane, "--text", "never-shown", "--timeout", "1"]);
    assert!(code == 124 && err.contains("timed out after 1 second"), "{err}");
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane]).0, 1);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane, "--state", "up"]).0, 1);

    // The user's own pane is not to be typed into, read or closed from
    // outside, and their session takes no tabs from outside.
    for args in [vec!["send-keys", "-t", &mine, "echo pwned", "Enter"], vec!["capture-pane", "-t", &mine], vec!["kill-pane", "-t", &mine]] {
        let (code, out, err) = run_plain(&env, &args);
        assert!(code == 1 && out.is_empty() && err.contains("was not opened with `open --detached`"), "{args:?}: {err}");
    }
    assert_eq!(run_plain(&env, &["wait-for", "-t", &mine, "--quiet", "0"]).0, 1);
    let (code, _, err) = run_plain(&env, &["open", "--detached", "--session", "0", "alpha"]);
    assert!(code == 1 && err.contains("session 0 is one you use yourself"), "{err}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!c.text().contains("pwned") && c.status().starts_with(" 0 ▸0 sh "), "{}", c.text());

    // A host that asks for a password: the question is there to read and
    // to answer.
    let opened: serde_json::Value = serde_json::from_str(&run_plain(&env, &["open", "--detached", "--json", "beta"]).1).unwrap();
    assert_eq!((opened["session"].as_str(), opened["window"].as_u64(), opened["target"].as_str()), (Some("programs"), Some(1), Some("beta")));
    let beta = format!("%{}", opened["pane"]);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &beta, "--text", "beta password:", "--timeout", "10"]).0, 0);
    assert_eq!(run_plain(&env, &["send-keys", "-t", &beta, "secret", "Enter"]).0, 0);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &beta, "--state", "ssh", "--timeout", "10"]).0, 0);

    // The user can look in on that session and take over; a pane they
    // split off there is theirs.
    c.send(&format!("{PREFIX}:switch-client -t programs\r"));
    c.wait_for(" programs ·0 alpha ▸1 beta ");

    // Closing, and names that are no pane.
    assert_eq!(run_plain(&env, &["kill-pane", "-t", &beta]).0, 0);
    c.wait_for(" programs ▸0 alpha ");
    let (code, _, err) = run_plain(&env, &["capture-pane", "-t", &beta]);
    assert!(code == 1 && err.contains(&format!("there is no pane {beta}")), "{err}");
    let (code, _, err) = run_plain(&env, &["capture-pane", "-t", "x"]);
    assert!(code == 1 && err.contains("\"x\" is not a valid pane id"), "{err}");
    c.send(&format!("{PREFIX}%"));
    c.wait("a split in the agent session", |t| t.contains('│'));
    let t = tree(&env);
    let agent = t["sessions"].as_array().unwrap().iter().find(|s| s["name"] == "programs").unwrap();
    let split = agent["windows"][0]["panes"].as_array().unwrap().iter().find(|p| p["outside"] == false).unwrap();
    let (code, _, err) = run_plain(&env, &["send-keys", "-t", &format!("%{}", split["id"]), "x"]);
    assert!(code == 1 && err.contains("was not opened with `open --detached`"), "{err}");
}

#[test]
fn outside_control_of_every_pane_is_a_setting() {
    let env = Env::new("[control]\nall_panes = true\nsession = \"bots\"\n");
    let c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    let t: serde_json::Value = serde_json::from_str(&run_plain(&env, &["ls", "--json"]).1).unwrap();
    let mine = format!("%{}", t["sessions"][0]["windows"][0]["panes"][0]["id"]);
    assert_eq!(run_plain(&env, &["send-keys", "-t", &mine, "echo typed-$((3+4))", "Enter"]).0, 0);
    c.wait_for("typed-7");
    assert!(run_plain(&env, &["capture-pane", "-t", &mine]).1.contains("typed-7"));
    // Tabs from outside still go to their own session, here renamed.
    let opened: serde_json::Value = serde_json::from_str(&run_plain(&env, &["open", "--detached", "--json", "local"]).1).unwrap();
    assert_eq!(opened["session"].as_str(), Some("bots"));
}

#[test]
fn a_tab_from_outside_starts_the_server() {
    let env = Env::new("");
    let (code, out, err) = run_plain(&env, &["open", "--detached", "local"]);
    assert_eq!(code, 0, "{err}");
    let pane = out.trim().to_string();
    assert_eq!(run_plain(&env, &["send-keys", "-t", &pane, "echo alone-$((4+4))", "Enter"]).0, 0);
    assert_eq!(run_plain(&env, &["wait-for", "-t", &pane, "--text", "alone-8", "--timeout", "10"]).0, 0);
    // A person who starts peermux now gets a session of their own, not
    // the one a program is working in.
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    assert!(!c.text().contains("alone-8"), "{}", c.text());
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let mut c = env.run(&["open", "local"]);
    c.wait_for(" 0 ·0 sh ▸1 sh ");
    c.send(&format!("{PREFIX}:kill-session\r"));
    c.wait_exit();
    // Its last pane closed, the server is gone.
    assert_eq!(run_plain(&env, &["kill-pane", "-t", &pane]).0, 0);
    let end = Instant::now() + Duration::from_secs(5);
    while env.dir.join("rt/default.sock").exists() {
        assert!(Instant::now() < end, "the server stayed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn run_waits_for_the_user_to_sign_in() {
    let env = Env::new("");
    // Nobody to ask: no server, and then a server nobody is attached to.
    let (code, _, err) = run_plain(&env, &["run", "--wait-auth", "beta", "true"]);
    assert!(code == 255 && err.contains("beta needs an answer from you, and peermux could not ask: no peermux server"), "{err}");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");

    // The command waits; the host shows up as a tab in front of the user,
    // with the reason on the bar.
    let waiting = {
        let dir = env.dir.clone();
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new(BIN);
            cmd.args(["run", "--wait-auth", "alpha>beta", "--", "sh", "-c", "echo on-$FAKE_HOST"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", dir.join("home"))
                .env("PEERMUX_RUNTIME_DIR", dir.join("rt"))
                .env("PEERMUX_CONFIG", dir.join("config.toml"))
                .env("PEERMUX_STATE_DIR", dir.join("state"))
                .env("FAKE_SSH_DIR", dir.join("ssh"))
                .stdin(std::process::Stdio::null());
            let out = cmd.output().unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
        })
    };
    // The tab does not take the keyboard: what is being typed stays where
    // it was, and the user goes to the tab themselves.
    c.wait_for("a program is waiting for you to sign in to alpha›beta, in tab 1");
    c.send("echo mine-$((5+5))\r");
    c.wait_for("mine-10");
    assert!(!c.text().contains("alpha password:"), "{}", c.text());
    c.send(&format!("{PREFIX}l"));
    c.wait_for("alpha password:");
    c.send("secret\r");
    c.wait_for("beta password:");
    c.send("secret\r");
    let (code, out, err) = waiting.join().unwrap();
    assert_eq!((code, out.as_str()), (Some(0), "on-beta\n"), "{err}");
    assert!(err.contains("waiting for you to sign in to alpha›beta in peermux"), "{err}");
    // The tab is the user's, not the program's.
    let t: serde_json::Value = serde_json::from_str(&run_plain(&env, &["ls", "--json"]).1).unwrap();
    let pane = &t["sessions"][0]["windows"][1]["panes"][0];
    assert_eq!((pane["label"].as_str(), pane["outside"].as_bool()), (Some("alpha›beta"), Some(false)));

    // Nobody signs in: it gives up when its time is over. A tab that is
    // closed instead ends the wait at once.
    let begun = Instant::now();
    let (code, _, err) = run_plain(&env, &["run", "--wait-auth", "--timeout", "1", "gamma", "true"]);
    assert!(code == 255 && err.contains("nobody signed in to gamma within 1 second"), "{err}");
    assert!(begun.elapsed() < Duration::from_secs(10));
    c.send(&format!("{PREFIX}2"));
    c.wait_for("gamma password:");
    c.send("wrong\r");
    c.wait_for("could not connect");
}

#[test]
fn mcp_server_over_pipes() {
    use std::io::{BufRead, BufReader};
    let env = Env::new("");
    env.touch("known.alpha");
    let mut child = std::process::Command::new(BIN)
        .arg("mcp")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", env.dir.join("home"))
        .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
        .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
        .env("PEERMUX_STATE_DIR", env.dir.join("state"))
        .env("FAKE_SSH_DIR", env.dir.join("ssh"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut to = child.stdin.take().unwrap();
    let mut from = BufReader::new(child.stdout.take().unwrap());
    let mut next = 0;
    // Every line that comes back is one whole message.
    let mut ask = |method: &str, params: serde_json::Value| -> serde_json::Value {
        next += 1;
        writeln!(to, "{}", serde_json::json!({ "jsonrpc": "2.0", "id": next, "method": method, "params": params })).unwrap();
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        let answer: serde_json::Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(answer["id"], next, "{answer}");
        answer
    };
    let a = ask(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }),
    );
    assert_eq!((a["result"]["protocolVersion"].as_str(), a["result"]["serverInfo"]["name"].as_str()), (Some("2025-11-25"), Some("peermux")));
    assert_eq!(ask("tools/list", serde_json::json!({}))["result"]["tools"].as_array().unwrap().len(), 10);
    let mut tool = |name: &str, args: serde_json::Value| -> (bool, String) {
        let a = ask("tools/call", serde_json::json!({ "name": name, "arguments": args }));
        (a["result"]["isError"].as_bool().unwrap(), a["result"]["content"][0]["text"].as_str().unwrap().to_string())
    };
    let parsed = |text: &str| -> serde_json::Value { serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}")) };

    // A command on a host, and on one that would have to ask.
    let (failed, text) = tool("run", serde_json::json!({ "target": "alpha", "command": ["sh", "-c", "echo on-$FAKE_HOST; exit 5"] }));
    assert!(!failed, "{text}");
    assert_eq!(parsed(&text), serde_json::json!({ "exit": 5, "stdout": "on-alpha\n", "stderr": "", "timed_out": false, "truncated": false }));
    let (_, text) = tool("run", serde_json::json!({ "target": "beta", "command": ["true"] }));
    assert!(parsed(&text)["exit"] == 255 && text.contains("could not connect to beta"), "{text}");
    let (_, text) = tool("targets", serde_json::json!({}));
    assert!(parsed(&text)["aliases"].is_array() && parsed(&text)["hosts"].is_array(), "{text}");
    // No server yet: said in a result, not a broken connection.
    let (failed, text) = tool("list", serde_json::json!({}));
    assert!(failed && text.contains("no peermux server"), "{text}");

    // A tab: open, type, wait, read, close.
    let (failed, text) = tool("open", serde_json::json!({ "target": "alpha" }));
    assert!(!failed, "{text}");
    let pane = parsed(&text)["pane"].as_u64().unwrap();
    assert_eq!(parsed(&text)["session"], "programs");
    let (_, text) = tool("wait", serde_json::json!({ "pane": pane, "state": "ssh", "timeout_seconds": 10 }));
    assert_eq!(parsed(&text)["met"], true, "{text}");
    assert_eq!(tool("send_keys", serde_json::json!({ "pane": pane, "keys": ["echo typed-$((6+7))", "Enter"] })), (false, "typed".into()));
    let (_, text) = tool("wait", serde_json::json!({ "pane": format!("%{pane}"), "text": "typed-13", "timeout_seconds": 10 }));
    assert_eq!(parsed(&text)["met"], true, "{text}");
    let (_, text) = tool("capture", serde_json::json!({ "pane": pane }));
    assert!(parsed(&text)["text"].as_str().unwrap().lines().any(|l| l == "typed-13"), "{text}");
    let (_, text) = tool("wait", serde_json::json!({ "pane": pane, "text": "never-shown", "timeout_seconds": 1 }));
    assert_eq!(parsed(&text)["met"], false, "{text}");
    let (_, text) = tool("list", serde_json::json!({}));
    assert_eq!(parsed(&text)["sessions"][0]["windows"][0]["panes"][0]["outside"], true, "{text}");
    assert_eq!(tool("close", serde_json::json!({ "pane": pane })), (false, "closed".into()));
    let (failed, text) = tool("capture", serde_json::json!({ "pane": pane }));
    assert!(failed, "{text}");

    // The client hangs up: the server ends.
    drop(to);
    let end = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "peermux mcp stayed after its input closed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One HTTP request on its own connection: status, headers, body.
fn http(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        req += &format!("{name}: {value}\r\n");
    }
    s.write_all(format!("{req}\r\n{body}").as_bytes()).unwrap();
    let mut got = String::new();
    s.read_to_string(&mut got).unwrap();
    let (head, body) = got.split_once("\r\n\r\n").unwrap_or((&got, ""));
    let status = head.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, head.to_ascii_lowercase(), body.to_string())
}

/// `peermux web` on a free port, and the lines it prints. `life` is how
/// long a passphrase and a sign-in last, in seconds, instead of a day.
fn web_start(env: &Env, life: Option<&str>) -> (std::process::Child, Arc<Mutex<Vec<String>>>) {
    use std::io::BufRead;
    let mut cmd = std::process::Command::new(BIN);
    cmd.args(["web", "--listen", "127.0.0.1:0"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", env.dir.join("home"))
        .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
        .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
        .env("PEERMUX_STATE_DIR", env.dir.join("state"))
        .env("FAKE_SSH_DIR", env.dir.join("ssh"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(life) = life {
        cmd.env("PEERMUX_WEB_LIFE_SECS", life);
    }
    let mut child = cmd.spawn().unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let (sink, out) = (lines.clone(), child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            sink.lock().unwrap().push(line);
        }
    });
    (child, lines)
}

/// Wait for something among the lines `peermux web` printed.
fn web_line<T>(lines: &Arc<Mutex<Vec<String>>>, find: impl Fn(&[String]) -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(found) = find(&lines.lock().unwrap()) {
            return found;
        }
        assert!(Instant::now() < end, "not printed; lines: {:?}", lines.lock().unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn web_addr(lines: &Arc<Mutex<Vec<String>>>) -> String {
    web_line(lines, |l| l.iter().find_map(|l| l.strip_prefix("peermux web: http://")).map(|a| a.trim_end_matches('/').to_string()))
}

/// The `n`th passphrase it printed.
fn web_passphrase(lines: &Arc<Mutex<Vec<String>>>, n: usize) -> String {
    web_line(lines, |l| l.iter().filter_map(|l| l.strip_prefix("passphrase: ")).nth(n - 1).map(|p| p.split("   ").next().unwrap().to_string()))
}

#[test]
fn web_sign_in_runs_out() {
    use tungstenite::client::IntoClientRequest;
    let env = Env::new(QUIET);
    // Six seconds instead of a day; renewable in the last three.
    let (mut child, lines) = web_start(&env, Some("6"));
    let addr = web_addr(&lines);
    let addr = addr.as_str();
    let origin = format!("http://{addr}");
    let ours = |bearer: &str| vec![("Host", addr.to_string()), ("Origin", origin.clone()), ("Authorization", bearer.to_string())];
    let ask = |method: &str, path: &str, bearer: &str, body: &str| {
        let headers = ours(bearer);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        http(addr, method, path, &headers, body)
    };
    let parsed = |text: &str| -> serde_json::Value { serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}")) };
    let first = web_passphrase(&lines, 1);
    let (status, _, body) = ask("POST", "/api/login", "", &format!(r#"{{"passphrase":"{first}"}}"#));
    assert_eq!(status, 200, "{body}");
    let start = Instant::now();
    let signed = parsed(&body);
    assert_eq!(signed["expires"].as_u64().unwrap() - signed["renew_from"].as_u64().unwrap(), 3);
    let old = format!("Bearer {}", signed["session"].as_str().unwrap());
    // A terminal on that sign-in.
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut().insert("Origin", origin.parse().unwrap());
    let stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let mut ws = tungstenite::client(req, stream).unwrap().0;
    ws.send(tungstenite::Message::text(format!(r#"{{"type":"auth","session":"{}"}}"#, signed["session"].as_str().unwrap()))).unwrap();
    // Too early to renew.
    assert_eq!(ask("POST", "/api/renew", &old, "").0, 409);
    // In its last stretch: a new sign-in for the old one, without a passphrase.
    std::thread::sleep(Duration::from_millis(3600).saturating_sub(start.elapsed()));
    let (status, _, body) = ask("POST", "/api/renew", &old, "");
    assert_eq!(status, 200, "{body}");
    let new = format!("Bearer {}", parsed(&body)["session"].as_str().unwrap());
    assert!(new != old);
    assert_eq!((ask("GET", "/api/state", &old, "").0, ask("GET", "/api/state", &new, "").0), (401, 200));
    assert_eq!(ask("POST", "/api/renew", &old, "").0, 401);
    // What ran on the old one is told and closed.
    let end = Instant::now() + Duration::from_secs(5);
    let said = loop {
        assert!(Instant::now() < end, "the terminal stayed");
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) if t.contains("bye") => break t.to_string(),
            Ok(_) | Err(tungstenite::Error::Io(_)) => {}
            Err(e) => panic!("{e}"),
        }
    };
    assert!(said.contains("signed_out") && said.contains("has been signed out"), "{said}");
    // Not renewed, the new one runs out too.
    std::thread::sleep(Duration::from_millis(6500));
    assert_eq!(ask("GET", "/api/state", &new, "").0, 401);
    // And the passphrase: used once, then replaced when its time was up.
    let (second, third) = (web_passphrase(&lines, 2), web_passphrase(&lines, 3));
    assert!(first != second && second != third, "{:?}", lines.lock().unwrap());
    assert_eq!(ask("POST", "/api/login", "", &format!(r#"{{"passphrase":"{second}"}}"#)).0, 403);
    let _ = child.kill();
    let _ = child.wait();
    let _ = run_plain(&env, &["kill-server"]);
}

#[test]
fn web_ui() {
    use tungstenite::client::IntoClientRequest;
    let env = Env::new(QUIET);
    env.touch("known.alpha");
    let (mut child, lines) = web_start(&env, None);
    let addr = web_addr(&lines);
    let addr = addr.as_str();
    let origin = format!("http://{addr}");
    // The passphrase: eight words, kept for the user alone.
    let first = web_passphrase(&lines, 1);
    assert_eq!(first.split(' ').count(), 8, "{first}");
    use std::os::unix::fs::PermissionsExt;
    let kept = env.dir.join("state/web-passphrase-default");
    assert!(std::fs::read_to_string(&kept).unwrap().contains(&first));
    assert_eq!(std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600);
    // Asked for, it comes alone, as a script wants it; with -v, how long it
    // is still valid on a second line.
    let (code, out, _) = run_plain(&env, &["web", "--passphrase"]);
    assert!(code == 0 && out == format!("{first}\n"), "{out}");
    let (code, out, _) = run_plain(&env, &["web", "--passphrase", "-v"]);
    let said: Vec<&str> = out.lines().collect();
    assert!(code == 0 && said.len() == 2 && said[0] == first && !said[1].contains(&first), "{out}");
    assert!(said[1] == "24h" || said[1] == "23h 59m", "{out}");
    assert_ne!(run_plain(&env, &["web", "--verbose"]).0, 0);

    // The page is there for anyone who asks under the right name...
    let (status, head, body) = http(addr, "GET", "/", &[("Host", addr)], "");
    assert!(status == 200 && body.contains("/app.js") && head.contains("content-security-policy: default-src 'self'"), "{status} {head}");
    assert_eq!(http(addr, "GET", "/vendor/xterm.js", &[("Host", addr)], "").0, 200);
    let (status, _, body) = http(addr, "GET", "/api/strings", &[("Host", addr)], "");
    assert!(status == 200 && body.contains("Sign in"), "{status} {body}");
    // ...and nothing under another: a name someone pointed at this address.
    assert_eq!(http(addr, "GET", "/", &[("Host", "evil.example")], "").0, 403);
    assert_eq!(http(addr, "GET", "/", &[], "").0, 403);
    // Nothing else without signing in.
    let (status, _, body) = http(addr, "GET", "/api/state", &[("Host", addr)], "");
    assert!(status == 401 && body.contains("sign in with the passphrase"), "{status} {body}");
    assert_eq!(http(addr, "GET", "/api/pane/0", &[("Host", addr)], "").0, 401);

    // Signing in: the passphrase, from the page itself; however it is typed.
    let pass = |words: &str| format!(r#"{{"passphrase":"{words}"}}"#);
    let good = pass(&first.to_uppercase().replace(' ', "-"));
    let wrong = pass("correct horse battery staple");
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &wrong).0, 403);
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", "http://evil.example")], &good).0, 403);
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr)], &good).0, 403);
    let (status, head, body) = http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &good);
    // No cookie: a browser would send one to every port of this host.
    assert!(status == 200 && !head.contains("set-cookie"), "{head}");
    // It worked once: it is used up, and the next one is printed.
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &good).0, 403);
    let second = web_passphrase(&lines, 2);
    assert!(second != first && lines.lock().unwrap().iter().any(|l| l.contains("a browser at 127.0.0.1 signed in")));
    let parsed = |text: &str| -> serde_json::Value { serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}")) };
    let id = parsed(&body)["session"].as_str().unwrap().to_string();
    // A day, and renewable in its last hour: not now.
    let (expires, renew_from) = (parsed(&body)["expires"].as_u64().unwrap(), parsed(&body)["renew_from"].as_u64().unwrap());
    assert_eq!(expires - renew_from, 3600, "{body}");
    let bearer = format!("Bearer {id}");
    let signed = [("Host", addr), ("Authorization", bearer.as_str())];
    let signed_ours = [("Host", addr), ("Authorization", bearer.as_str()), ("Origin", origin.as_str())];
    assert_eq!(http(addr, "GET", "/api/state", &[("Host", addr), ("Authorization", &format!("Bearer {}", "0".repeat(64)))], "").0, 401);
    assert_eq!(http(addr, "GET", "/api/state", &[("Host", addr), ("Cookie", &format!("peermux-session={id}"))], "").0, 401);

    let (status, _, body) = http(addr, "POST", "/api/renew", &[("Host", addr), ("Authorization", &bearer), ("Origin", &origin)], "");
    assert!(status == 409 && body.contains("can renew from"), "{status} {body}");

    // Signed in. No server yet: no sessions.
    let (status, _, body) = http(addr, "GET", "/api/state", &signed, "");
    assert!(status == 200 && parsed(&body)["sessions"] == serde_json::json!([]), "{status} {body}");
    assert_eq!(parsed(&body)["strings"]["open"], serde_json::json!("Open"));
    // A terminal is not for another site's page.
    assert_eq!(http(addr, "GET", "/ws", &signed, "").0, 403);
    assert_eq!(http(addr, "GET", "/ws", &[("Host", addr), ("Authorization", &bearer), ("Origin", "http://evil.example")], "").0, 403);
    assert_eq!(http(addr, "POST", "/api/alias", &signed, r#"{"op":"add","name":"w","target":"alpha"}"#).0, 403);

    // Aliases.
    let aliases = env.dir.join("aliases.toml");
    assert_eq!(http(addr, "POST", "/api/alias", &signed_ours, r#"{"op":"add","name":"w1","target":"alpha>beta"}"#).0, 200);
    let (status, _, body) = http(addr, "POST", "/api/alias", &signed_ours, r#"{"op":"add","name":"w1","target":"gamma"}"#);
    assert!(status == 400 && body.contains("already"), "{status} {body}");
    assert_eq!(http(addr, "POST", "/api/alias", &signed_ours, r#"{"op":"rename","name":"w1","to":"w2"}"#).0, 200);
    assert!(std::fs::read_to_string(&aliases).unwrap().contains("w2"));
    let (_, _, body) = http(addr, "GET", "/api/state", &signed, "");
    assert_eq!(parsed(&body)["aliases"][0]["target"], "+w2", "{body}");
    assert_eq!(http(addr, "POST", "/api/alias", &signed_ours, r#"{"op":"delete","name":"w2"}"#).0, 200);
    assert!(!std::fs::read_to_string(&aliases).unwrap().contains("w2"));
    assert_eq!(http(addr, "POST", "/api/alias", &signed_ours, r#"{"op":"explode"}"#).0, 400);

    // A terminal: the client, over a WebSocket. It starts the server.
    let dial = || {
        let mut req = format!("ws://{addr}/ws?rows=24&cols=80").into_client_request().unwrap();
        req.headers_mut().insert("Origin", origin.parse().unwrap());
        let stream = std::net::TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        tungstenite::client(req, stream).unwrap().0
    };
    // The first thing said on it is who is asking; anything else ends it,
    // and no server was started for it.
    for first in [
        tungstenite::Message::binary(b"echo no\r".to_vec()),
        tungstenite::Message::text(format!(r#"{{"type":"auth","session":"{}"}}"#, "0".repeat(64))),
    ] {
        let mut ws = dial();
        ws.send(first).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let said = loop {
            assert!(Instant::now() < end);
            match ws.read() {
                Ok(tungstenite::Message::Text(t)) => break t.to_string(),
                Ok(other) => panic!("{other:?}"),
                Err(tungstenite::Error::Io(_)) => {}
                Err(e) => panic!("{e}"),
            }
        };
        assert!(said.contains("sign in with the passphrase") && said.contains("signed_out"), "{said}");
    }
    assert!(!env.dir.join("rt/default.sock").exists());
    let mut ws = dial();
    ws.send(tungstenite::Message::text(format!(r#"{{"type":"auth","session":"{id}"}}"#))).unwrap();
    let mut screen = vt100::Parser::new(24.try_into().unwrap(), 80.try_into().unwrap(), 0);
    let mut views: Vec<serde_json::Value> = Vec::new();
    let until = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
                 screen: &mut vt100::Parser,
                 views: &mut Vec<serde_json::Value>,
                 done: &dyn Fn(&str, &[serde_json::Value]) -> bool| {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let text = screen.screen().contents();
            if done(&text, views) {
                return;
            }
            assert!(Instant::now() < end, "not reached; screen:\n{text}\nviews: {views:?}");
            match ws.read() {
                Ok(tungstenite::Message::Binary(b)) => screen.process(&b),
                Ok(tungstenite::Message::Text(t)) => views.push(serde_json::from_str(t.as_str()).unwrap()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => panic!("{e}; screen:\n{text}\nviews: {views:?}"),
            }
        }
    };
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains(" 0 ▸0 sh ") && text.contains("$"));
    ws.send(tungstenite::Message::binary(b"echo web-$((20+3))\r".to_vec())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains("web-23"));
    // The page is told which tabs there are, and can say a command.
    assert_eq!(views.last().unwrap()["view"]["windows"], serde_json::json!([{ "index": 0, "name": "sh", "active": true }]));
    ws.send(tungstenite::Message::text(r#"{"type":"command","text":"new-window"}"#)).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, views| {
        text.contains(" 0 ·0 sh ▸1 sh ") && views.last().unwrap()["view"]["windows"][1]["active"] == true
    });
    ws.send(tungstenite::Message::text(r#"{"type":"command","text":"select-window -t 0"}"#)).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains(" 0 ▸0 sh ·1 sh ") && text.contains("web-23"));
    // The prefix keys, as in a terminal.
    ws.send(tungstenite::Message::binary(format!("{PREFIX}n").into_bytes())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains(" 0 ·0 sh ▸1 sh "));
    // The list of keys in the page's terminal: a tick there is written to
    // the config as from any other client.
    ws.send(tungstenite::Message::binary(format!("{PREFIX}?").into_bytes())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains("Keys after the prefix (C-b)"));
    ws.send(tungstenite::Message::binary(b"tj ".to_vec())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.lines().any(|l| l.trim_start().starts_with("[ ]") && l.contains("split top and bottom")));
    assert!(std::fs::read_to_string(env.dir.join("config.toml")).unwrap().contains("\n[hint_keys]\nprefix = ["));
    ws.send(tungstenite::Message::binary(b" q".to_vec())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| !text.contains("Keys after the prefix (C-b)"));
    assert!(!std::fs::read_to_string(env.dir.join("config.toml")).unwrap().contains("hint_keys"));
    // The page's own prefix key, which is not told which key that is: also
    // after it was changed in this client.
    ws.send(tungstenite::Message::text(r#"{"type":"prefix"}"#)).unwrap();
    ws.send(tungstenite::Message::binary(b"p".to_vec())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains(" 0 ▸0 sh ·1 sh "));
    ws.send(tungstenite::Message::text(r#"{"type":"command","text":"set-option prefix C-a"}"#)).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains("prefix is now C-a"));
    ws.send(tungstenite::Message::text(r#"{"type":"prefix"}"#)).unwrap();
    ws.send(tungstenite::Message::binary(b"n".to_vec())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains(" 0 ·0 sh ▸1 sh "));
    // A new size.
    ws.send(tungstenite::Message::text(r#"{"type":"resize","rows":30,"cols":100}"#)).unwrap();
    screen.set_size(30.try_into().unwrap(), 100.try_into().unwrap());
    ws.send(tungstenite::Message::binary(b"stty size\r".to_vec())).unwrap();
    until(&mut ws, &mut screen, &mut views, &|text, _| text.contains("29 100"));

    // A file to the machine a pane is on, and back: the page's own.
    let pane = views.last().unwrap()["view"]["pane"].as_u64().unwrap();
    let files = env.dir.join("web-files");
    std::fs::create_dir_all(&files).unwrap();
    let folder = files.to_string_lossy().replace('/', "%2F");
    let body: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
    let put = format!("/api/pane/{pane}/file?path={folder}&name=up%20load.txt");
    let (status, _, said) = http(addr, "POST", &put, &signed_ours, &body);
    assert!(status == 200 && parsed(&said)["bytes"] == body.len(), "{status} {said}");
    assert_eq!(std::fs::read_to_string(files.join("up load.txt")).unwrap(), body);
    // What is there is not replaced unless the page says so.
    let (status, _, said) = http(addr, "POST", &put, &signed_ours, "other");
    assert!(status == 409 && said.contains("is already there"), "{status} {said}");
    assert_eq!(http(addr, "POST", &format!("{put}&force=1"), &signed_ours, "other").0, 200);
    assert_eq!(std::fs::read_to_string(files.join("up load.txt")).unwrap(), "other");
    let (status, _, said) = http(addr, "GET", &format!("/api/pane/{pane}/file?path={folder}%2Fup%20load.txt&look=1"), &signed, "");
    assert!(status == 200 && parsed(&said)["found"]["size"] == 5, "{status} {said}");
    let (_, _, said) = http(addr, "GET", &format!("/api/pane/{pane}/file?path={folder}%2Fnone&look=1"), &signed, "");
    assert_eq!(parsed(&said)["found"], serde_json::Value::Null);
    std::fs::write(files.join("down.txt"), &body).unwrap();
    let (status, head, got) = http(addr, "GET", &format!("/api/pane/{pane}/file?path={folder}%2Fdown.txt"), &signed, "");
    assert!(status == 200 && got == body, "{status} {head}");
    assert!(
        head.contains("content-disposition: attachment; filename=\"down.txt\"") && head.contains(&format!("content-length: {}", body.len())),
        "{head}"
    );
    let (status, head, _) = http(addr, "GET", &format!("/api/pane/{pane}/file?path={folder}"), &signed, "");
    assert!(status == 200 && head.contains("content-type: application/x-tar") && head.contains("filename=\"web-files.tar\""), "{head}");
    // For the browser to save a download by itself the page gets a ticket:
    // it says what is there, works once, and only from where it was asked.
    let ask = format!("/api/pane/{pane}/file?path={folder}%2Fdown.txt&ticket=1");
    let (status, _, said) = http(addr, "POST", &ask, &signed_ours, "");
    assert!(status == 200 && parsed(&said)["name"] == "down.txt" && parsed(&said)["size"] == body.len(), "{status} {said}");
    let by = format!("/api/file/{}", parsed(&said)["ticket"].as_str().unwrap());
    let (status, head, got) = http(addr, "GET", &by, &[("Host", addr)], "");
    assert!(status == 200 && got == body && head.contains("content-disposition: attachment; filename=\"down.txt\""), "{status} {head}");
    assert_eq!(http(addr, "GET", &by, &[("Host", addr)], "").0, 404);
    assert_eq!(http(addr, "GET", &format!("/api/file/{}", "0".repeat(64)), &[("Host", addr)], "").0, 404);
    let (status, _, said) = http(addr, "POST", &format!("/api/pane/{pane}/file?path={folder}%2Fnone&ticket=1"), &signed_ours, "");
    assert!(status == 400 && said.contains("no such file or directory"), "{status} {said}");
    assert_eq!(http(addr, "POST", &ask, &[("Host", addr), ("Origin", origin.as_str())], "").0, 401);
    // Not a name that leads elsewhere, not a folder that is not there, not
    // for anyone who is not signed in, not from another site's page.
    for bad in ["..", "a%2Fb", ""] {
        assert_eq!(http(addr, "POST", &format!("/api/pane/{pane}/file?path={folder}&name={bad}"), &signed_ours, "x").0, 400, "{bad}");
    }
    assert_eq!(http(addr, "POST", &format!("/api/pane/{pane}/file?path={folder}%2Fnone&name=x"), &signed_ours, "x").0, 400);
    assert_eq!(http(addr, "GET", &format!("/api/pane/{pane}/file?path={folder}%2Fnone"), &signed, "").0, 400);
    assert_eq!(http(addr, "GET", &format!("/api/pane/99999/file?path={folder}"), &signed, "").0, 404);
    assert_eq!(http(addr, "GET", &format!("/api/pane/{pane}/file?path={folder}%2Fdown.txt"), &[("Host", addr)], "").0, 401);
    assert_eq!(http(addr, "POST", &put, &[("Host", addr), ("Origin", origin.as_str())], "x").0, 401);
    assert_eq!(http(addr, "POST", &put, &[("Host", addr), ("Authorization", bearer.as_str()), ("Origin", "http://evil.example")], "x").0, 403);
    assert_eq!(http(addr, "POST", &put, &signed, "x").0, 403);
    assert!(std::fs::read_dir(&files).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".peermux-")));

    // Panes of outside programs can be read and closed from the page; the
    // user's own cannot, this way.
    let (code, out, err) = run_plain(&env, &["open", "--detached", "alpha"]);
    assert_eq!(code, 0, "{err}");
    let pane = out.trim().trim_start_matches('%').to_string();
    let (_, _, body) = http(addr, "GET", "/api/state", &signed, "");
    let state = parsed(&body);
    assert_eq!(state["sessions"].as_array().unwrap().len(), 2, "{body}");
    let own = state["sessions"][0]["windows"][0]["panes"][0]["id"].as_u64().unwrap();
    let (status, _, body) = http(addr, "GET", &format!("/api/pane/{pane}"), &signed, "");
    assert!(status == 200 && parsed(&body)["text"].is_string(), "{status} {body}");
    assert_eq!(http(addr, "GET", &format!("/api/pane/{own}"), &signed, "").0, 400);
    assert_eq!(http(addr, "DELETE", &format!("/api/pane/{own}"), &signed_ours, "").0, 400);
    assert_eq!(http(addr, "DELETE", &format!("/api/pane/{pane}"), &signed, "").0, 403);
    assert_eq!(http(addr, "DELETE", &format!("/api/pane/{pane}"), &signed_ours, "").0, 200);
    assert_eq!(http(addr, "GET", &format!("/api/pane/{pane}"), &signed, "").0, 400);
    assert_eq!(http(addr, "GET", "/api/pane/x", &signed, "").0, 400);
    assert_eq!(http(addr, "GET", "/nothing", &signed, "").0, 404);

    // Another browser signs in, with the next passphrase: said on the
    // terminal of whoever is attached.
    let mut c = env.attach();
    c.wait_for(" 0 ·0 sh ▸1 sh ");
    let (status, _, body) =
        http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin), ("User-Agent", "Other Browser/1")], &pass(&second));
    assert_eq!(status, 200, "{body}");
    let other = format!("Bearer {}", parsed(&body)["session"].as_str().unwrap());
    c.wait_for("a browser at 127.0.0.1 signed in to peermux web");
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    // Who is signed in, without what signing in gave them; and ending one.
    let (code, out, _) = run_plain(&env, &["web", "--browsers"]);
    assert!(code == 0 && out.lines().count() == 2 && out.contains("2  127.0.0.1") && out.contains("Other Browser/1"), "{out:?}");
    assert!(!out.contains(&id) && !out.contains('\x1b'), "{out:?}");
    let (code, out, _) = run_plain(&env, &["web", "--sign-out", "2"]);
    assert!(code == 0 && out.contains("1 browser signed out"), "{out}");
    assert_eq!(http(addr, "GET", "/api/state", &[("Host", addr), ("Authorization", &other)], "").0, 401);
    assert_eq!(http(addr, "GET", "/api/state", &signed, "").0, 200);
    assert_ne!(run_plain(&env, &["web", "--sign-out", "x"]).0, 0);

    // A new passphrase on request ends every sign-in, open terminals too.
    let third = web_passphrase(&lines, 3);
    let (code, out, _) = run_plain(&env, &["web", "--new-passphrase"]);
    assert!(code == 0 && out.contains("1 browser signed out"), "{out}");
    let fourth = out.lines().find_map(|l| l.strip_prefix("passphrase: ")).unwrap().split("   ").next().unwrap().to_string();
    until(&mut ws, &mut screen, &mut views, &|_, views| views.last().is_some_and(|v| v["type"] == "bye" && v["signed_out"] == true));
    assert_eq!(http(addr, "GET", "/api/state", &signed, "").0, 401);
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &pass(&third)).0, 403);
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &pass(&fourth)).0, 200);
    let (code, out, _) = run_plain(&env, &["web", "--browsers"]);
    assert!(code == 0 && out.contains("3  127.0.0.1"), "{out}");

    // Too many wrong passphrases from one address: no more tries from there
    // for a while, not even a right one.
    let fifth = run_plain(&env, &["web", "--passphrase"]).1.trim().to_string();
    let tries: Vec<u16> = (0..4).map(|_| http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &wrong).0).collect();
    assert_eq!(tries.last(), Some(&429), "{tries:?}");
    assert_eq!(http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &pass(&fifth)).0, 429);

    // A second one for the same server is refused.
    let (code, _, err) = run_plain(&env, &["web", "--listen", "127.0.0.1:0"]);
    assert!(code != 0 && err.contains("already running"), "{err}");

    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}

#[test]
fn the_web_server_is_started_from_inside() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("[web]\nlisten = '127.0.0.1:0'\n");
    let words = || run_plain(&env, &["web", "--passphrase"]).1.trim().to_string();
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    assert_ne!(run_plain(&env, &["web", "--stop"]).0, 0);

    // The panel: not running, then started with a key.
    c.send(&format!("{PREFIX}W"));
    c.wait_for("Not running. It would listen on 127.0.0.1:0.");
    c.send("s");
    c.wait_for("Running at http://127.0.0.1:");
    c.wait_for("0 browsers signed in");
    let text = c.text();
    let addr = text.split("Running at http://").nth(1).unwrap().split('/').next().unwrap().to_string();
    let first = words();
    // The passphrase is there, but not on screen, nor in the file that
    // takes what the background process says, which is the user's alone.
    assert_eq!(first.split(' ').count(), 8, "{first}");
    assert!(text.contains("hidden (8 words)") && !text.contains(&first), "{text}");
    let log = env.dir.join("state/web-default.log");
    assert_eq!(std::fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!std::fs::read_to_string(&log).unwrap().contains(&first));
    // One per server.
    let (code, _, err) = run_plain(&env, &["web", "--listen", "127.0.0.1:0"]);
    assert!(code != 0 && err.contains("already running"), "{err}");

    // The page is there, and a browser signs in: the panel follows.
    let origin = format!("http://{addr}");
    assert_eq!(http(&addr, "GET", "/", &[("Host", &addr)], "").0, 200);
    let body = format!(r#"{{"passphrase":"{first}"}}"#);
    assert_eq!(http(&addr, "POST", "/api/login", &[("Host", &addr), ("Origin", &origin)], &body).0, 200);
    c.wait_for("1 browser signed in");
    // Shown when asked for: the next one, the first being used up.
    let second = words();
    assert_ne!(first, second);
    c.send("p");
    c.wait_for(&second);
    c.send("p");
    c.wait("hidden again", |t| !t.contains(&second));
    // A new one signs the browser out, after a yes.
    c.send("n");
    c.wait_for("signs every browser out");
    c.send("y");
    c.wait_for("0 browsers signed in");
    assert_ne!(words(), second);
    c.send("q");

    // Detaching leaves it running, and says so.
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    assert!(c.raw().contains(&format!("The web server is still running at http://{addr}/.")), "{}", c.raw());
    assert_eq!(http(&addr, "GET", "/", &[("Host", &addr)], "").0, 200);

    // Ending the server would end it: asked first, even by a client that
    // was not the one to start it.
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_for("web server still running — x: stop it and exit · d: detach · Esc: cancel");
    c.send("\x1b");
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_for("web server still running");
    c.send("x");
    c.wait_exit();
    assert!(c.raw().contains("The web server was stopped."), "{}", c.raw());
    assert_ne!(run_plain(&env, &["web", "--stop"]).0, 0);
    assert!(std::net::TcpStream::connect(&addr).is_err());
}

#[test]
fn the_web_server_is_not_started_from_afar() {
    let env = Env::new("[web]\nlisten = '127.0.0.1:0'\n");
    // Over SSH: neither the panel nor the command.
    let mut cmd = env.command(&[]);
    cmd.env("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22");
    let mut c = env.spawn(cmd);
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}W"));
    c.wait_for("managed only from a terminal on this machine");
    c.send(&format!("{PREFIX}:web start\r"));
    c.wait_for("managed only from a terminal on this machine");
    assert_ne!(run_plain(&env, &["web", "--stop"]).0, 0);
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
}

#[test]
fn hints_and_lists_take_clicks_and_a_tab_closes_by_number() {
    let env = Env::new("welcome = false\nhints = true\n");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // Where a piece of text is on screen, as the mouse counts: from 1.
    let at = |c: &Client, needle: &str| {
        let text = c.text();
        let (y, line) = text.lines().enumerate().find(|(_, l)| l.contains(needle)).unwrap_or_else(|| panic!("{needle:?} not in\n{text}"));
        (line[..line.find(needle).unwrap()].chars().count() + 1, y + 1)
    };
    let click = |c: &mut Client, needle: &str| {
        let (x, y) = at(c, needle);
        c.send(&format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m"));
    };
    // A hint: a new tab, then the list of sessions and tabs, and a row of it.
    click(&mut c, "new tab");
    c.wait_for(" 0 ·0 sh ▸1 sh ");
    c.send(&format!("{PREFIX}w"));
    c.wait_for("    0: sh");
    click(&mut c, "    0: sh");
    c.wait_for(" 0 ▸0 sh ·1 sh ");
    // A question is answered with a click.
    c.send(&format!("{PREFIX}%"));
    c.wait("split", |t| t.contains('│'));
    c.send(&format!("{PREFIX}x"));
    c.wait_for("Close this pane? (y/n)");
    click(&mut c, " y ");
    c.wait("one pane again", |t| !t.contains('│'));

    // A tab that is not the active one, closed by its number.
    c.send(&format!("{PREFIX}:kill-window -t 1\r"));
    c.wait("the other tab gone", |t| t.contains(" 0 ▸0 sh ") && !t.contains("1 sh"));
    c.send(&format!("{PREFIX}:kill-window -t 7\r"));
    c.wait_for("cannot find tab 7");
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
}

#[test]
fn messages_in_another_language() {
    let env = Env::new("");
    std::fs::create_dir_all(env.dir.join("locales")).unwrap();
    std::fs::write(
        env.dir.join("locales/fr.json"),
        r#"{"server.session_line": "{name} : {count, plural, one {# fenêtre} other {# fenêtres}}{attached, select, yes { (attachée)} other {}}",
            "server.duplicate_session": "session en double : {name}", "client.bye.detached": "[détaché]", "state.local": "ici"}"#,
    )
    .unwrap();
    let french = |cmd: &mut CommandBuilder| cmd.env("LANG", "fr_FR.UTF-8");
    let mut cmd = env.command(&[]);
    french(&mut cmd);
    let mut c = env.spawn(cmd);
    // What the catalogue has is used; the rest stays English.
    c.wait_for("local ● ici");
    c.send(&format!("{PREFIX}c"));
    c.wait_for("▸1 sh");
    c.send(&format!("{PREFIX}:new-session -s 0\r"));
    c.wait_for("session en double : 0");
    c.send(&format!("{PREFIX}:nope\r"));
    c.wait_for("unknown command \"nope\"");
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    assert!(c.raw().contains("[détaché]"), "{}", c.raw());
    let mut ls = std::process::Command::new(BIN);
    ls.arg("ls")
        .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
        .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
        .env("PEERMUX_STATE_DIR", env.dir.join("state"));
    let out = String::from_utf8_lossy(&ls.output().unwrap().stdout).into_owned();
    assert_eq!(out.trim(), "0 : 2 fenêtres");
}

/// The keys the hints bar shows are ticked in the list of keys, on each
/// level, and kept in the config file, which is otherwise as it was.
#[test]
fn the_hints_bar_shows_what_is_ticked() {
    let env = Env::new("# mine\nwelcome = false # no first screen\n");
    let path = env.dir.join("config.toml");
    let before = std::fs::read_to_string(&path).unwrap();
    let bar = |t: &str| t.lines().last().unwrap_or("").to_string();
    let entry = |t: &str, words: &str| t.lines().find(|l| l.contains(words)).map(|l| l.trim_start().chars().take(3).collect::<String>());
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.wait("the bar as it is by itself", |t| bar(t).contains("% \" split"));

    // After the prefix: the second entry is `"`, one of the two splits.
    c.send(&format!("{PREFIX}?"));
    // As it was before there were ticks, until `t`.
    c.wait("the list as it is by itself", |t| {
        t.contains("Keys after the prefix (C-b)") && t.contains("split top and bottom") && !t.contains("[x]") && !t.contains("[ ]")
    });
    c.wait("the keys of the list itself", |t| bar(t).contains("t hide/show hints") && !bar(t).contains("Space toggle"));
    c.send("t");
    c.wait("the list with its ticks", |t| {
        entry(t, "split top and bottom").as_deref() == Some("[x]") && entry(t, "rename the session").as_deref() == Some("[ ]")
    });
    c.wait("the keys for the ticks", |t| bar(t).contains("Space toggle"));
    c.send("j ");
    c.wait("the tick gone", |t| entry(t, "split top and bottom").as_deref() == Some("[ ]"));
    c.send("q");
    c.wait("the bar without it", |t| bar(t).contains("% split") && !bar(t).contains("% \" split"));
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.starts_with(&before) && after.contains("\n[hint_keys]\nprefix = [") && !after.contains("'\"'"), "{after}");

    // Copy mode has a list of its own, and closing it is back in copy mode.
    c.send(&format!("{PREFIX}["));
    c.wait("copy mode", |t| bar(t).contains("hjkl move") && bar(t).contains("? all keys") && !bar(t).contains("page up/down"));
    c.send("?");
    c.wait("the keys of copy mode", |t| t.contains("Keys in copy mode") && t.contains("page up/down") && !t.contains("[ ]"));
    c.send("t");
    c.wait("their ticks", |t| entry(t, "page up/down").as_deref() == Some("[ ]"));
    c.send("j ");
    c.wait("the tick", |t| entry(t, "page up/down").as_deref() == Some("[x]"));
    c.send("q");
    c.wait("copy mode again, with it", |t| bar(t).contains("hjkl move") && bar(t).contains("PgUp PgDn page up/down"));
    c.send("q");
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.starts_with(&before) && after.contains("\ncopy = [\"move\", \"page\", "), "{after}");

    // A client that starts later has it from the file.
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let mut c = env.attach();
    c.wait("the bar as it was left", |t| bar(t).contains("% split") && !bar(t).contains("% \" split"));
    // Ticked again, the file says nothing of that level.
    c.send(&format!("{PREFIX}?"));
    c.wait_for("Keys after the prefix (C-b)");
    c.send("tj ");
    c.wait("the tick back", |t| entry(t, "split top and bottom").as_deref() == Some("[x]"));
    c.send("q");
    c.wait("the bar with both", |t| bar(t).contains("% \" split"));
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.starts_with(&before) && !after.contains("prefix = [") && after.contains("copy = ["), "{after}");
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
}

#[test]
fn list_keys() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send("echo before-$((1+1))\r");
    c.wait_for("before-2");
    c.send(&format!("{PREFIX}?"));
    c.wait("the key list", |t| {
        t.contains("Keys after the prefix (C-b)") && t.contains("break-pane") && t.contains("copy-mode -s") && t.contains("rows 1–22 of")
    });
    assert!(!c.text().contains("before-2"), "{}", c.text());
    // Every binding can be read in full, a page at a time.
    let mut seen = c.text();
    for page in ["rows 23–44 of", "rows 45–66 of"] {
        c.send("\x1b[6~");
        c.wait("the next page", |t| t.contains(page));
        seen = format!("{seen}\n{}", c.text());
    }
    c.send("G");
    c.wait("the end of the list", |t| t.contains("swap-pane -D") && !t.contains("rows 1–22"));
    seen = format!("{seen}\n{}", c.text());
    for cmd in [
        "new-window",
        "new-window -r …",
        "split-window -h",
        "detach-client",
        "list-keys",
        "kill-pane ?",
        "kill-session ?",
        "swap-window -L",
        "copy-mode -u",
        "choose-tree",
        "next-layout",
        "select-layout main-horizontal",
        "select-window -t 9",
        "resize-pane -R 5",
        "rename-session …",
        "send-prefix",
        "set-option mouse",
        "upload …",
        "web",
    ] {
        assert!(seen.lines().any(|l| l.contains(&format!("  {cmd} ")) || l.trim_end().ends_with(&format!("  {cmd}"))), "missing {cmd}:\n{seen}");
    }
    // Other keys do nothing; q closes it and nothing reached the shell.
    c.send("xg");
    c.wait("the top again", |t| t.contains("rows 1–22 of"));
    c.send("q");
    c.wait("the pane again", |t| t.contains("before-2") && !t.contains("Keys after the prefix (C-b)"));
    c.send("echo after-$((1+1))\r");
    c.wait_for("after-2");
    assert!(!c.text().contains("xecho") && !c.text().contains("gecho"), "{}", c.text());
}

#[test]
fn pasted_text_is_never_keys() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // The outer terminal is asked to mark pastes whatever the pane wants.
    c.wait_raw("\x1b[?2004h");
    // This program has not asked for the markers, so it gets the text
    // alone; the prefix inside it is text too, and opens no window.
    c.send("cat -v\r");
    c.send(&format!("\x1b[200~one{PREFIX}c\x1b[201~\r"));
    c.wait_for("one^Bc");
    assert!(!c.text().contains("200~") && c.status().starts_with(" 0 ▸0 sh "), "{}", c.text());
    c.send("\x04");
    // A program that asks for them gets them.
    c.send("clear; printf '\\033[?2004hrea''dy\\n'; cat -v\r");
    c.wait_for("ready");
    c.send("\x1b[200~hello\x1b[201~\r");
    c.wait_for("^[[200~hello^[[201~");
}

#[test]
fn sessions() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send("echo first-$((1+1))\r");
    c.wait_for("first-2");

    // A second session, by name, from the command prompt.
    c.send(&format!("{PREFIX}:new-session -s work\r"));
    c.wait_for(" work ▸0 sh ");
    assert!(!c.text().contains("first-2"));
    c.send("echo second-$((1+1))\r");
    c.wait_for("second-2");
    c.send(&format!("{PREFIX}:new-session -s work\r"));
    c.wait_for("a session named \"work\" already exists");

    // Switch back and forth; the tree lists both.
    c.send(&format!("{PREFIX}("));
    c.wait_for(" 0 ▸0 sh ");
    c.wait_for("first-2");
    c.send(&format!("{PREFIX}s"));
    c.wait_for("work: 1 tab");
    c.send("jj\r");
    c.wait_for(" work ▸0 sh ");
    c.wait_for("second-2");
    c.send(&format!("{PREFIX}$"));
    c.wait_for("Rename session:");
    // It starts as the name there is.
    c.send("\x15play\r");
    c.wait_for(" play ▸0 sh ");

    // Another client can sit in the other session; `ls` shows who is where.
    let mut other = env.run(&["attach", "-t", "0"]);
    other.wait_for(" 0 ▸0 sh ");
    other.wait_for("first-2");
    let ls = env.output(&["ls"]);
    assert_eq!(ls.trim(), "0: 1 tab (attached)\nplay: 1 tab (attached)");
    let missing = env.run(&["attach", "-t", "nope"]);
    missing.wait_for("cannot find session \"nope\"");

    // Ending a session moves its client to one that is left.
    c.send("exit\r");
    c.wait_for(" 0 ▸0 sh ");
    assert_eq!(env.output(&["ls"]).trim(), "0: 1 tab (attached)");
    other.send(&format!("{PREFIX}d"));
    other.wait_exit();

    // `new` from the command line.
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let mut fresh = env.run(&["new", "-s", "third"]);
    fresh.wait_for(" third ▸0 sh ");
    // In the same server, next to the session that was there.
    assert_eq!(env.output(&["ls"]).trim(), "0: 1 tab\nthird: 1 tab (attached)");

    // A session is closed from the list of sessions, the current one or
    // not, after a yes.
    fresh.send(&format!("{PREFIX}w"));
    fresh.wait_for("third: 1 tab");
    fresh.send("kkkkx");
    fresh.wait_for("Close session 0 and all its tabs? (y/n)");
    fresh.send("n");
    assert_eq!(env.output(&["ls"]).trim(), "0: 1 tab\nthird: 1 tab (attached)");
    fresh.send(&format!("{PREFIX}w"));
    fresh.wait_for("third: 1 tab");
    fresh.send("kkkkx");
    fresh.wait_for("Close session 0 and all its tabs? (y/n)");
    fresh.send("y");
    fresh.wait("the other session is gone", |_| env.output(&["ls"]).trim() == "third: 1 tab (attached)");
    // Tabs change places and sessions. Three here, and a second session.
    fresh.send("echo zero-$((1+1))\r");
    fresh.wait_for("zero-2");
    fresh.send(&format!("{PREFIX}c"));
    fresh.wait_for("·0 sh ▸1 sh ");
    fresh.send(&format!("{PREFIX},"));
    fresh.wait_for("Rename tab");
    fresh.send("\x15one\r");
    fresh.wait_for("·0 sh ▸1 one ");
    // The key: the current tab one place to the left, and back.
    fresh.send(&format!("{PREFIX}<"));
    fresh.wait_for(" third ▸0 one ·1 sh ");
    fresh.send(&format!("{PREFIX}<"));
    fresh.send(&format!("{PREFIX}>"));
    fresh.wait_for(" third ·0 sh ▸1 one ");
    // In the list: up past the tab before it, then down again and on
    // into the next session, as its first tab. The list stays on it.
    fresh.send(&format!("{PREFIX}:new-session -s zeta\r"));
    fresh.wait_for(" zeta ▸0 sh ");
    fresh.send(&format!("{PREFIX}w"));
    fresh.wait_for("zeta: 1 tab");
    let chosen = |t: &str| t.lines().filter(|l| l.contains(": ")).map(|l| l.trim().to_string()).collect::<Vec<_>>().join(" | ");
    fresh.send("kkK");
    fresh.wait("one is first", |t| chosen(t).starts_with("third: 2 tabs | 0: one | 1: sh | zeta: 1 tab"));
    fresh.send("J");
    fresh.wait("one is second again", |t| chosen(t).starts_with("third: 2 tabs | 0: sh | 1: one | zeta: 1 tab"));
    fresh.send("J");
    fresh.wait("one is in the other session", |t| chosen(t).starts_with("third: 1 tab | 0: sh | zeta: 2 tabs | 0: one | 1: sh"));
    // Up again: back to the end of the session before. The tab it had
    // pushed along keeps the number that gave it.
    fresh.send("K");
    fresh.wait("one is back", |t| chosen(t).starts_with("third: 2 tabs | 0: sh | 1: one | zeta: 1 tab | 1: sh"));
    // Enter goes to what the list is on: the tab that was moved.
    fresh.send("\r");
    fresh.wait_for(" third ·0 sh ▸1 one ");
    // A session's last tab, sent to another: the session goes, and who
    // was in it is where the tab went.
    fresh.send(&format!("{PREFIX}:switch-client -t zeta\r"));
    fresh.wait_for(" zeta ▸1 sh ");
    fresh.send(&format!("{PREFIX}:move-window -s 1 -t third\r"));
    fresh.wait("in third, with the tab", |t| t.contains(" third ·0 sh ▸1 one ") && t.contains("2 sh "));
    // The current tab, sent away: the one used before it is current, as
    // when a tab is closed. (2, then 0, then 2 again: 0 was before it.)
    fresh.send(&format!("{PREFIX}2"));
    fresh.wait_for("▸2 sh ");
    fresh.send(&format!("{PREFIX}0"));
    fresh.wait_for("▸0 sh ");
    fresh.send(&format!("{PREFIX}:new-session -s away\r"));
    fresh.wait_for(" away ▸0 sh ");
    fresh.send(&format!("{PREFIX}:switch-client -t third\r"));
    fresh.wait_for(" third ▸0 sh ");
    fresh.send(&format!("{PREFIX}1"));
    fresh.wait_for("▸1 one ");
    fresh.send(&format!("{PREFIX}:move-window -s 1 -t away\r"));
    fresh.wait("tab 0 is current", |t| t.contains(" third ▸0 sh ") && !t.contains("1 one"));
    fresh.send(&format!("{PREFIX}:move-window -b -s away:1 -t third\r"));
    fresh.wait("it is back, as the first", |t| t.contains("0 one ▸1 sh ") && t.contains("2 sh "));
    fresh.send(&format!("{PREFIX}:swap-window -s 0 -t 1\r"));
    fresh.wait("as they were", |t| t.contains(" third ▸0 sh ") && t.contains("1 one "));
    fresh.send(&format!("{PREFIX}:kill-session -t away\r"));
    fresh.wait("away is gone", |_| !env.output(&["ls"]).contains("away:"));
    assert_eq!(env.output(&["ls"]).trim(), "third: 3 tabs (attached)");
    fresh.send(&format!("{PREFIX}:move-window -s 2 -t third\r"));
    fresh.wait_for("the tab is in that session already");
    fresh.send(&format!("{PREFIX}:kill-window -t third:2\r"));
    fresh.wait("two tabs again", |_| env.output(&["ls"]).trim() == "third: 2 tabs (attached)");

    // The key for the current one asks as well; it was the last, so the
    // server ends with it.
    fresh.send(&format!("{PREFIX}X"));
    fresh.wait_for("Close this session and all its tabs? (y/n)");
    fresh.send("y");
    fresh.wait_exit();
}

#[test]
fn tabs_are_named_by_the_user_or_by_their_program() {
    let env = Env::new("[control]\nall_panes = true\n");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // A program that gives its terminal a title: the tab is called that.
    c.send("printf '\\033]2;my title\\007'\r");
    c.wait_for(" 0 ▸0 my title ");

    // From the list of sessions and tabs, a tab that is not the current
    // one; the name is text, whatever is in it.
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 my title ▸1 sh ");
    c.send(&format!("{PREFIX}w"));
    c.wait_for("    0: my title");
    c.send("kr");
    c.wait_for("Rename tab (empty to reset):");
    c.send("\x15it's \"one\"\r");
    c.wait_for("·0 it's \"one\" ▸1 sh ");

    // A name that was given stays, whatever the program says next.
    c.send(&format!("{PREFIX}p"));
    c.wait_for("▸0 it's \"one\" ");
    c.send("printf '\\033]2;later\\007'; echo said-$((1+1))\r");
    c.wait_for("said-2");
    assert!(c.text().contains("▸0 it's \"one\" "), "{}", c.text());
    // Without a name the tab is its program's again.
    c.send(&format!("{PREFIX},"));
    c.wait_for("Rename tab (empty to reset):");
    c.send("\x15\r");
    c.wait_for("▸0 later ");

    // From outside, by a pane of the tab.
    let t: serde_json::Value = serde_json::from_str(&run_plain(&env, &["ls", "--json"]).1).unwrap();
    let pane = format!("%{}", t["sessions"][0]["windows"][0]["panes"][0]["id"]);
    let (code, _, err) = run_plain(&env, &["rename-tab", "-t", &pane, "from outside"]);
    assert_eq!(code, 0, "{err}");
    c.wait_for("▸0 from outside ");
    let t: serde_json::Value = serde_json::from_str(&run_plain(&env, &["ls", "--json"]).1).unwrap();
    assert_eq!(t["sessions"][0]["windows"][0]["name"].as_str(), Some("from outside"));
    let (code, _, err) = run_plain(&env, &["rename-tab", "-t", &pane, &"x".repeat(65)]);
    assert!(code != 0 && err.contains("at most 64"), "{err}");
    assert_eq!(run_plain(&env, &["rename-tab", "-t", &pane, "--reset"]).0, 0);
    c.wait_for("▸0 later ");
}

#[test]
fn the_tab_bar_follows_the_current_tab() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // More tabs, with longer names, than the bar is wide.
    for i in 0..6 {
        if i > 0 {
            c.send(&format!("{PREFIX}c"));
            c.wait_for(&format!("▸{i} sh "));
        }
        c.send(&format!("printf '\\033]2;a tab with a long title {i}\\007'\r"));
        c.wait_for(&format!("▸{i} a tab with a long"));
    }
    let bar = |t: &str| t.lines().find(|l| l.contains('▸')).unwrap_or_default().to_string();
    // The current one is the last: it is there, the first is not, and a
    // mark says there are more before it. The pane's state still shows.
    c.wait("the last tab and a mark", |t| bar(t).contains("▸5 a tab with a long") && bar(t).contains('‹') && !bar(t).contains('›'));
    let line = bar(&c.text());
    assert!(!line.contains(" 0 a tab") && line.contains('…') && line.trim_end().ends_with("● local"), "{line}");
    // Back to the first: the bar goes with it, and the mark is at the
    // other end.
    for i in (0..5).rev() {
        c.send(&format!("{PREFIX}p"));
        c.wait_for(&format!("▸{i} a tab with a long"));
    }
    c.wait("the first tab and a mark", |t| bar(t).contains("▸0 a tab with a long") && bar(t).contains('›') && !bar(t).contains('‹'));
    assert!(!bar(&c.text()).contains("5 a tab"), "{}", bar(&c.text()));
}

#[test]
fn a_new_server_picks_up_panes_held_by_agents() {
    let env = Env::new("");
    env.touch("agent.omega");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send("LOCAL=here; echo local-$((2+2))\r");
    c.wait_for("local-4");
    c.send(&format!("{PREFIX}Somega\r"));
    c.wait_for("omega password:");
    c.send("secret\r");
    c.wait_for("omega ● persistent");
    c.send("KEEP=kept; echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-omega-2");
    c.send(&format!("{PREFIX}\""));
    c.wait("split", |t| t.contains('─'));
    c.send("echo lower-$((1+1))\r");
    c.wait_for("lower-2");
    c.send(&format!("{PREFIX},"));
    c.wait_for("Rename tab");
    c.send("\x15remote\r");
    c.wait_for("▸1 remote ");

    // The server dies without a chance to tidy up.
    let pid = std::fs::read_to_string(env.dir.join("rt/default.pid")).unwrap();
    std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
    c.wait_exit();

    // A new one finds the remote window as it was: both panes, their
    // screens and their shells. And the local one, which is held too.
    let mut c = env.attach();
    c.wait_for("▸1 remote ");
    c.wait_for("omega ● persistent");
    c.wait_for("on-omega-2");
    c.wait_for("lower-2");
    assert!(c.text().contains('─'));
    assert!(c.status().contains("0 sh"), "{}", c.status());
    c.send(&format!("{PREFIX}\x1b[A"));
    c.send("echo still-$KEEP\r");
    c.wait_for("still-kept");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("local-4");
    c.send("echo still-$LOCAL\r");
    c.wait_for("still-here");
    // New panes do not collide with the ones picked up.
    c.send(&format!("{PREFIX}c"));
    c.wait_for("▸2 sh ");

    // Stopping it on purpose ends the remote panes too: nothing to pick up.
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
    assert!(!env.dir.join("state/default.json").exists());
    let c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    assert!(!c.status().contains("remote"));
}

/// The process with this id is there.
fn alive(pid: &str) -> bool {
    std::process::Command::new("kill").args(["-0", pid]).stderr(std::process::Stdio::null()).status().unwrap().success()
}

fn gone(pid: &str) {
    let end = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < end, "process {pid} is still there");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The id a shell printed as `shell-<id>-is`, most recently.
fn shell_id(c: &Client) -> String {
    // Not the command as it was typed, which has no number in it; after
    // whatever prompt the shell has.
    let id = |t: &str| {
        t.lines().rev().find_map(|l| {
            let n = l.trim_end().strip_suffix("-is")?.rsplit_once("shell-")?.1;
            (!n.is_empty() && n.chars().all(|c| c.is_ascii_digit())).then(|| n.to_string())
        })
    };
    c.wait("the shell's id", |t| id(t).is_some());
    id(&c.text()).unwrap()
}

#[test]
fn local_panes_outlive_the_server() {
    let env = Env::new("");
    let pid_of = |file: &str| std::fs::read_to_string(env.dir.join("rt").join(file)).unwrap_or_default().trim().to_string();
    let server_changes = |old: &str| {
        let end = Instant::now() + Duration::from_secs(10);
        while pid_of("default.pid").is_empty() || pid_of("default.pid") == old {
            assert!(Instant::now() < end, "no new server after {old}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // A shell that can be told from any other, in a directory of its own,
    // in a tab with a name, a split and a neighbour.
    c.send("mkdir -p sub && cd sub && KEEP=kept; echo shell-$$-is\r");
    let shell = shell_id(&c);
    assert!(alive(&shell), "{shell}");
    c.send(&format!("{PREFIX},"));
    c.wait_for("Rename tab");
    c.send("\x15work\r");
    c.wait_for("▸0 work ");
    c.send(&format!("{PREFIX}\""));
    c.wait("split", |t| t.contains('─'));
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 work ▸1 sh ");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 work ");
    c.send(&format!("{PREFIX}\x1b[A"));
    let same_shell = |c: &mut Client, word: &str| {
        c.send(&format!("echo {word}-$KEEP-$$\r"));
        c.wait_for(&format!("{word}-kept-{shell}"));
        assert!(c.text().contains('─') && c.status().contains("▸0 work ") && c.status().contains("1 sh "), "{}", c.text());
    };
    same_shell(&mut c, "first");
    // A line as wide as the pane nearly is, which a pane made narrower
    // on the way would lose the end of.
    let wide = format!("{}7", "0".repeat(94));
    c.send("printf '%095d\\n' 7\r");
    c.wait_for(&wide);

    // Asked to start again: the client is with the next server by itself,
    // where it was, and the shell is the same one.
    let old = pid_of("default.pid");
    c.send(&format!("{PREFIX}:restart-server\r"));
    c.wait_for("the server was started again");
    server_changes(&old);
    c.wait_for(&format!("first-kept-{shell}"));
    assert!(c.text().contains(&wide), "{}", c.text());
    same_shell(&mut c, "again");
    assert_eq!(env.output(&["ls"]).trim(), "0: 2 tabs (attached)");

    // From outside, with nobody attached.
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let old = pid_of("default.pid");
    env.output(&["restart-server"]);
    server_changes(&old);
    let mut c = env.attach();
    c.wait_for(&format!("again-kept-{shell}"));
    assert!(c.text().contains(&wide), "{}", c.text());
    same_shell(&mut c, "outside");

    // Told to die: the same.
    let old = pid_of("default.pid");
    std::process::Command::new("kill").args(["-TERM", &old]).status().unwrap();
    c.wait_exit();
    let mut c = env.attach();
    c.wait_for(&format!("outside-kept-{shell}"));
    same_shell(&mut c, "signal");

    // The machine was restarted, as far as the panes go: the server and
    // what holds them are gone, and so are the shells. What is left is
    // what was written down: the sessions and tabs come back, each pane a
    // new shell where the old one was, and that is said.
    let state = || std::fs::read_to_string(env.dir.join("state/default.json")).unwrap_or_default();
    let end = Instant::now() + Duration::from_secs(10);
    while !state().contains("/home/sub") {
        assert!(Instant::now() < end, "the directory is not written down: {}", state());
        std::thread::sleep(Duration::from_millis(50));
    }
    let (server, holder) = (pid_of("default.pid"), pid_of("hold-1.pid"));
    assert!(alive(&holder), "{holder}");
    std::process::Command::new("kill").args(["-TERM", &server]).status().unwrap();
    c.wait_exit();
    std::process::Command::new("kill").args(["-KILL", &holder]).status().unwrap();
    gone(&holder);
    gone(&shell);
    let mut c = env.attach();
    c.wait_for("what ran here ended while peermux was away");
    assert!(c.text().contains('─') && c.status().contains("▸0 work ") && c.status().contains("1 sh "), "{}", c.text());
    c.send("echo new-$KEEP-${PWD##*/}-$((3+3))\r");
    c.wait_for("new--sub-6");

    // Stopped on purpose: nothing is held, nothing is written down.
    c.send("echo shell-$$-is\r");
    let shell = shell_id(&c);
    assert!(alive(&shell), "{shell}");
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
    gone(&shell);
    assert!(!env.dir.join("state/default.json").exists());
    let c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    assert!(!c.status().contains("work"), "{}", c.status());
}

#[test]
fn the_settings_are_changed_inside_and_read_again() {
    let env = Env::new("# mine\nwelcome = false # no first screen\n");
    let path = env.dir.join("config.toml");
    let file = || std::fs::read_to_string(&path).unwrap();
    let bar = |t: &str| t.lines().last().unwrap_or("").to_string();
    let hints = |t: &str| bar(t).contains("% \" split");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.wait("the hints bar", hints);

    // The list: every setting with what it is now, and where the file is.
    c.send(&format!("{PREFIX}e"));
    c.wait("the settings", |t| {
        t.contains(" Settings ")
            && t.contains(&path.display().to_string())
            && t.contains("[general]")
            && t.lines().any(|l| l.contains("prefix") && l.contains("C-b") && l.contains("(default)"))
            && t.lines().any(|l| l.contains("welcome") && l.contains("off") && !l.contains("(default)"))
            && t.contains("The key before every peermux key")
            && bar(t).contains("s save")
    });
    c.send("?");
    c.wait_for("Keys in the settings");
    c.send("q");
    c.wait("the settings again", |t| t.contains("[general]") && !t.contains("Keys in the settings"));
    // A switch is turned; nothing happens to the file or the screen until
    // it is saved, and leaving asks first.
    c.send("jjjjjjjjj ");
    c.wait("hints off, in the list only", |t| {
        t.lines().any(|l| l.contains("* hints") && l.contains("off")) && t.contains("not saved") && bar(t).contains("s save")
    });
    assert!(!file().contains("hints"), "{}", file());
    c.send("q");
    c.wait_for("leave without saving what was changed? y/n");
    c.send("n");
    c.wait("still there", |t| t.contains("not saved") && !t.contains("leave without saving what was changed"));
    c.send("s");
    c.wait("saved, and the bar is gone", |t| t.lines().any(|l| l.trim() == "saved") && !t.contains("not saved") && !bar(t).contains("s save"));
    assert_eq!(file().lines().take(3).collect::<Vec<_>>(), ["# mine", "welcome = false # no first screen", "hints = false"]);
    // A key is added, and is a key at once.
    c.send("a");
    c.wait_for("key after the prefix: ");
    c.send("T\r");
    c.wait_for("command for T: ");
    c.send("no-such\r");
    c.wait("not a command, and no key", |t| t.contains("bad binding for \"T\"") && !t.contains("not saved"));
    c.send("aT\rnew-window\r");
    c.wait("the key in the list", |t| t.lines().any(|l| l.contains("* T") && l.contains("new-window")) && t.contains("not saved"));
    c.send("s");
    c.wait("saved", |t| !t.contains("not saved"));
    assert!(file().contains("[keys]\nT = \"new-window\"\n"), "{}", file());
    c.send("q");
    c.wait("the pane again", |t| !t.contains("[general]") && t.contains(" 0 ▸0 sh "));
    c.send(&format!("{PREFIX}T"));
    c.wait_for("·0 sh ▸1 sh ");

    // Written by hand: read when asked, from inside or from a shell.
    let good = format!("prefix = \"C-a\"\n{}", file());
    std::fs::write(&path, &good).unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait_for("the settings were read again");
    c.send("\x01c");
    c.wait_for("·1 sh ▸2 sh ");
    // One that cannot be read changes nothing, and says why.
    std::fs::write(&path, format!("mouse = 3\n{good}")).unwrap();
    let (code, _, err) = run_plain(&env, &["reload-config"]);
    assert!(code != 0 && err.contains("error in") && err.contains("config.toml"), "{code} {err}");
    c.send("\x01:reload-config\r");
    c.wait("why not", |t| t.contains("error in") && t.contains("config.toml"));
    c.send("\x01:edit-config\r");
    c.wait_for("edit-config -f opens the file in an editor");
    std::fs::write(&path, &good).unwrap();
    assert_eq!(run_plain(&env, &["reload-config"]).0, 0);
    c.send("\x01c");
    c.wait_for("·2 sh ▸3 sh ");

    // Another file, until the server stops: for every client, those that
    // come later too.
    let other = env.dir.join("home/other.toml");
    std::fs::write(&other, file().replace("prefix = \"C-a\"\n", "").replace("hints = false\n", "")).unwrap();
    c.send("\x01:load-config ~/nothing.toml\r");
    c.wait_for("no such file: ");
    c.send("\x01:load-config ~/other.toml\r");
    c.wait("the other file's settings", |t| t.contains("the settings are now read from") && hints(t));
    c.send(&format!("{PREFIX}e"));
    c.wait("the settings of that file", |t| t.contains(" Settings ") && t.contains(&other.display().to_string()));
    c.send("q");
    let mut late = env.attach();
    late.wait("the other file's settings for who comes later", hints);
    late.send(&format!("{PREFIX}d"));
    late.wait_exit();
    // The usual one again, from a shell.
    let (code, _, err) = run_plain(&env, &["load-config"]);
    assert_eq!((code, err.as_str()), (0, ""));
    c.wait("the usual file's settings", |t| !hints(t));
    c.send("\x01c");
    c.wait_for("·3 sh ▸4 sh ");

    // The file itself, in the editor of whoever asks, in a tab: what is
    // saved there counts at once, and what was saved last when it closes.
    std::fs::write(env.dir.join("one.toml"), good.replace("hints = false\n", "")).unwrap();
    std::fs::write(env.dir.join("two.toml"), good.replace("prefix = \"C-a\"\n", "")).unwrap();
    let script = env.dir.join("ed.sh");
    let d = env.dir.display();
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho editing-$1\ncp {d}/one.toml \"$1\"\nwhile [ ! -e {d}/go ]; do sleep 0.1; done\ncp {d}/two.toml \"$1\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut cmd = env.command(&[]);
    cmd.env("EDITOR", &script);
    let mut e = env.spawn(cmd);
    e.wait_for("▸4 sh ");
    e.send("\x01:edit-config -f\r");
    e.wait("the editor in a tab of its own", |t| t.contains(&format!("editing-{}", path.display())) && t.contains("▸5 config "));
    e.wait("what it saved counts", |t| t.contains("the settings were read again") && hints(t));
    c.wait("for the other client too", hints);
    std::fs::write(env.dir.join("go"), "").unwrap();
    e.wait("the tab closes, and what was saved last counts", |t| !t.contains(" config ") && !hints(t));
    c.wait("for the other client too", |t| !hints(t));
    e.send(&format!("{PREFIX}c"));
    e.wait_for("▸5 sh ");
    e.send(&format!("{PREFIX}d"));
    e.wait_exit();

    // An editor that is not there: said in the tab, which stays to be read.
    let mut cmd = env.command(&[]);
    cmd.env("VISUAL", "/nowhere/editor --wait");
    let mut e = env.spawn(cmd);
    e.wait_for(" sh ");
    e.send(&format!("{PREFIX}:edit-config -f\r"));
    e.wait("why there is no editor", |t| t.contains("/nowhere/editor --wait could not be started") && t.contains(" config "));
    e.send("\r");
    e.wait("the tab closes", |t| !t.contains(" config "));
}

#[test]
fn tabs_are_numbered_again_without_gaps() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    for n in 1..=4 {
        c.send(&format!("{PREFIX}c"));
        c.wait_for(&format!("▸{n} sh "));
    }
    // Tabs 1 and 3 close: 0, 2 and 4 are left, and 2 was used before 4.
    c.send(&format!("{PREFIX}3"));
    c.wait_for("▸3 sh ");
    c.send("exit\r");
    c.wait("tab 3 gone", |t| !t.contains("3 sh "));
    c.send(&format!("{PREFIX}1"));
    c.wait_for("▸1 sh ");
    c.send("exit\r");
    c.wait("tab 1 gone", |t| !t.contains("1 sh "));
    c.send(&format!("{PREFIX}2{PREFIX}4"));
    c.wait_for(" 0 sh ·2 sh ▸4 sh ");
    c.send(&format!("{PREFIX}:renumber-windows\r"));
    c.wait_for(" 0 sh ·1 sh ▸2 sh ");
    // The tab used before is still that one, and a new one is the next number.
    c.send(&format!("{PREFIX}l"));
    c.wait_for(" 0 sh ▸1 sh ·2 sh ");
    c.send(&format!("{PREFIX}c"));
    c.wait_for(" 2 sh ▸3 sh ");
    // As tmux has it, and for a session by its name; one that is not there is said.
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ");
    c.send("exit\r");
    c.wait("tab 0 gone", |t| !t.contains("0 sh "));
    c.send(&format!("{PREFIX}:move-window -r -t 0\r"));
    c.wait("from 0 again", |t| t.contains("0 sh ") && t.contains("2 sh ") && !t.contains("3 sh "));
    c.send(&format!("{PREFIX}:renumber-windows -t nowhere\r"));
    c.wait_for("nowhere");
}

#[test]
fn copy_mode_finds_what_was_printed() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send("for i in $(seq 1 60); do echo row-$i-end; done\r");
    c.wait_for("row-60-end");
    // Asked for from outside copy mode: typed on the status line, and
    // what is found is brought into view with the cursor on it.
    c.send(&format!("{PREFIX}/"));
    c.wait("asking", |t| t.lines().last().is_some_and(|l| l.starts_with(" / ")));
    c.send("ROW-7-");
    c.wait("typed", |t| t.lines().last().is_some_and(|l| l.starts_with(" /  ROW-7-")));
    c.send("\r");
    c.wait_for("is not there");
    c.send("/row-7-\r");
    c.wait_for("row-7-end");
    c.send("v$y");
    c.wait_for("copied 9 characters");
    c.wait_raw("\x1b]52;c;cm93LTctZW5k\x07");
}

#[test]
fn a_tab_not_shown_says_what_happened_in_it() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // Printed while another tab is shown: said on the tab, until it is looked at.
    c.send("sleep 3; echo done-here\r");
    c.send(&format!("{PREFIX}c"));
    c.wait_for("+0 sh ▸1 sh ");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ·1 sh ");
    c.wait_for("done-here");
    // A bell is said louder than that.
    c.send("sleep 3; printf '\\a'\r");
    c.send(&format!("{PREFIX}1"));
    c.wait_for("!0 sh ▸1 sh ");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ·1 sh ");
    // Not where the settings say not to.
    std::fs::write(env.dir.join("config.toml"), "activity = false\n").unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait_for("read again");
    c.send("sleep 3; echo once-more\r");
    c.send(&format!("{PREFIX}1"));
    std::thread::sleep(std::time::Duration::from_secs(5));
    c.wait_for("·0 sh ▸1 sh ");
}

#[test]
fn colours_follow_the_settings() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // The session's name is on the accent colour, whatever that is now.
    std::fs::write(env.dir.join("config.toml"), "[theme]\naccent = \"#102030\"\n").unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait_raw(";2;16;32;48");
    // One that is no colour is said, and changes nothing.
    std::fs::write(env.dir.join("config.toml"), "[theme]\naccent = \"mauve\"\n").unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait_for("mauve");
}

#[test]
fn shells_complete_sessions_and_targets() {
    let env = Env::new("");
    let c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    assert!(env.output(&["alias", "add", "work", "alpha>db"]).contains("saved +work"));
    // What the scripts ask for: a word to a line.
    assert_eq!(env.output(&["complete-words", "sessions"]), "0\n");
    assert!(env.output(&["complete-words", "targets"]).lines().any(|l| l == "+work"));
    // Asking starts no server.
    let idle = Env::new("");
    assert_eq!(idle.output(&["complete-words", "sessions"]), "");
    assert_eq!(std::fs::read_dir(idle.dir.join("rt")).unwrap().count(), 0);
    assert!(env.output(&["man"]).contains(".TH peermux"));

    // Each shell takes its script, and asks peermux where it should.
    let file = |shell: &str| {
        let script = env.output(&["completions", shell]);
        // What is peermux's own business is not offered.
        assert!(script.contains("complete-words") && script.contains("restart-server"), "{shell}: {script}");
        for own in ["peermux,agent)", "(agent)", "-a \"agent\"", "peermux,server)", "(server)", "-a \"server\""] {
            assert!(!script.contains(own), "{shell}: {own}");
        }
        let path = env.dir.join(format!("peermux.{shell}"));
        std::fs::write(&path, script).unwrap();
        path
    };
    let run = |shell: &str, args: &[&str]| {
        let bin_dir = PathBuf::from(BIN).parent().unwrap().to_path_buf();
        let out = std::process::Command::new(shell)
            .args(args)
            .arg(file(shell))
            .arg(env.dir.join("zcompdump"))
            .env_clear()
            .env("PATH", format!("{}:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin", bin_dir.display()))
            .env("HOME", env.dir.join("home"))
            .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
            .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
            .env("PEERMUX_STATE_DIR", env.dir.join("state"))
            .output();
        match out {
            Ok(out) => Some(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))),
            Err(_) => {
                eprintln!("no {shell} here: its script was made, not tried");
                None
            }
        }
    };
    let bash = r#"source "$1" || exit 1
        COMP_WORDS=(peermux attach -t ""); COMP_CWORD=3; _peermux_words peermux "" -t; printf '%s\n' "${COMPREPLY[@]}"
        COMP_WORDS=(peermux open +w); COMP_CWORD=2; _peermux_words peermux +w open; printf '%s\n' "${COMPREPLY[@]}"
        COMP_WORDS=(peermux open --absolute ""); COMP_CWORD=3; _peermux_words peermux "" --absolute; printf '%s\n' "${COMPREPLY[@]}" | grep -c '^+work$'
        COMP_WORDS=(peermux run +work ""); COMP_CWORD=3; _peermux_words peermux "" +work; printf '%s\n' "${COMPREPLY[@]}" | grep -c '^+work$'
        COMP_WORDS=(peermux -L nowhere attach -t ""); COMP_CWORD=5; _peermux_words peermux "" -t; echo "${#COMPREPLY[@]}"
        COMP_WORDS=(peermux rest); COMP_CWORD=1; _peermux_words peermux rest peermux; printf '%s\n' "${COMPREPLY[@]}"
        COMP_WORDS=(peermux comp); COMP_CWORD=1; _peermux_words peermux comp peermux; printf '%s\n' "${COMPREPLY[@]}""#;
    assert_eq!(run("bash", &["-c", bash, "bash"]).as_deref().map(str::trim), Some("0\n+work\n1\n0\n0\nrestart-server\ncompletions"));
    let zsh = r#"autoload -Uz compinit && compinit -u -d "$2" && source "$1" && print -r -- $_comps[peermux]"#;
    if let Some(said) = run("zsh", &["-f", "-c", zsh, "zsh"]) {
        assert_eq!(said.trim(), "_peermux_words");
    }
    if let Some(said) = run("fish", &["--no-config", "-c", "source $argv[1]; complete -C 'peermux attach -t '; complete -C 'peermux open +w'"]) {
        assert!(said.lines().any(|l| l.split('\t').next() == Some("0")) && said.lines().any(|l| l.starts_with("+work")), "{said}");
    }
}

#[test]
fn tabs_in_a_column_at_the_side() {
    let env = Env::new("tabs = \"left\"\ntabs_width = 16\n");
    let path = env.dir.join("config.toml");
    let line = |t: &str, n: usize| t.lines().nth(n).unwrap_or("").to_string();
    let cut = |l: &str, from: usize, n: usize| l.chars().skip(from).take(n).collect::<String>();
    let mut c = env.attach();
    // The session, then a tab to a line; the pane is beside them, and the
    // status line has no tabs.
    c.wait("the column", |t| line(t, 0).starts_with(" 0 ") && cut(&line(t, 1), 0, 16) == "▸0 sh          │" && !line(t, 23).contains("0 sh"));
    c.wait("the status line beside it", |t| line(t, 23).trim_end().ends_with("local ● local") && cut(&line(t, 23), 15, 1) == "│");
    c.send("echo wide-$(tput cols)-$((1+1))\r");
    c.wait("the pane knows its width", |t| cut(&line(t, 1), 16, 84).contains("wide-84-2") || t.contains("wide-84-2"));
    c.send(&format!("{PREFIX}c"));
    c.wait("a second tab under the first", |t| line(t, 1).starts_with("·0 sh") && line(t, 2).starts_with("▸1 sh"));
    c.send("echo in-one-$((2+2))\r");
    c.wait_for("in-one-4");
    // A click on a tab goes there; in the pane beside it, it is the pane's.
    c.send("\x1b[<0;3;2M\x1b[<0;3;2m");
    c.wait("the first tab", |t| line(t, 1).starts_with("▸0 sh") && t.contains("wide-84-2") && !t.contains("in-one-4"));
    // The wheel over the column: the next tab. Held and moved down: the
    // tabs change places.
    c.send("\x1b[<65;3;5M");
    c.wait("the second tab", |t| line(t, 2).starts_with("▸1 sh") && t.contains("in-one-4"));
    c.send(&format!("{PREFIX}:rename-window two\r"));
    c.wait("named", |t| line(t, 2).starts_with("▸1 two"));
    c.send("\x1b[<0;3;3M\x1b[<32;3;2M\x1b[<0;3;2m");
    c.wait("moved up", |t| line(t, 1).starts_with("▸0 two") && line(t, 2).starts_with("·1 sh"));
    // The session's name: the list of sessions and tabs, beside the column.
    c.send("\x1b[<0;2;1M\x1b[<0;2;1m");
    c.wait("the list", |t| cut(&line(t, 0), 0, 16) == " 0             │" && t.contains("0: 2 tabs") && t.contains("0: two"));
    c.send("q");
    // At the other side, and on the status line again, when the settings say so.
    std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("\"left\"", "\"right\"")).unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait("at the right", |t| cut(&line(t, 1), 84, 16) == "│▸0 two         " && cut(&line(t, 2), 84, 6) == "│·1 sh");
    c.send("\x1b[<0;90;3M\x1b[<0;90;3m");
    c.wait("a click there", |t| cut(&line(t, 2), 84, 6) == "│▸1 sh");
    // On a line of their own at the top: the pane is under it, a line lower.
    std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("\"right\"", "\"top\"")).unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait("at the top", |t| line(t, 0).starts_with(" 0 ·0 two ▸1 sh ") && !line(t, 23).contains("1 sh") && !line(t, 1).contains("│"));
    c.send("\rclear; echo high-$(tput lines)-$(tput cols)\r");
    c.wait("the pane knows its height", |t| line(t, 1).contains("high-22-100") || line(t, 2).contains("high-22-100"));
    c.send("\x1b[<0;6;1M\x1b[<0;6;1m");
    c.wait("a click there", |t| line(t, 0).starts_with(" 0 ▸0 two ·1 sh "));
    c.send(&format!("{PREFIX}1"));
    c.wait_for("·0 two ▸1 sh ");
    std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("\"top\"", "\"bottom\"")).unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait("read again", |t| line(t, 23).contains("the settings were read again") && !line(t, 1).contains("│"));
    // A key ends what the status line was saying.
    c.send("\r");
    c.wait("on the status line", |t| line(t, 23).contains("·0 two ▸1 sh ") && !line(t, 1).contains("│"));
    c.send("clear; echo full-$(tput cols)\r");
    c.wait_for("full-100");
}

#[test]
fn without_a_holder_local_panes_are_the_servers_own() {
    let env = Env::new("");
    // Nothing can listen where a directory is.
    std::fs::create_dir(env.dir.join("rt/hold-1.sock")).unwrap();
    let mut c = env.attach();
    c.wait("a pane all the same, and why it is not kept", |t| t.contains("this pane ends with the peermux server"));
    c.send("echo here-$((4+4))\r");
    c.wait_for("here-8");
    assert!(c.status().trim_end().ends_with("local ● local"), "{}", c.status());
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 sh ▸1 sh ");
    c.send("echo there-$((5+5))\r");
    c.wait_for("there-10");
}

#[test]
fn layouts_copy_mode_and_mouse() {
    // The mouse is on unless the config says otherwise.
    let env = Env::new("copy_command = 'cat > @DIR@/clip'\n");
    let clip = |want: &str| {
        let end = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(env.dir.join("clip")).unwrap_or_default() != want {
            assert!(Instant::now() < end, "clip: {:?}", std::fs::read_to_string(env.dir.join("clip")));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}%"));
    c.wait("split", |t| t.contains('│'));
    c.send(&format!("{PREFIX}\""));
    c.wait("second split", |t| t.contains('─'));

    // next-layout: three even columns.
    c.send(&format!("{PREFIX} "));
    c.wait("even-horizontal", |t| t.lines().take(23).all(|l| l.chars().nth(33) == Some('│') && l.chars().nth(67) == Some('│')));
    // Then three even rows.
    c.send(&format!("{PREFIX} "));
    c.wait("even-vertical", |t| !t.contains('│') && t.lines().filter(|l| l.starts_with("────")).count() == 2);
    c.send(&format!("{PREFIX}:select-layout tiled\r"));
    c.wait("tiled", |t| t.contains('┼') || (t.contains('│') && t.contains('─')));
    c.send(&format!("{PREFIX}:select-layout nope\r"));
    c.wait_for("unknown layout \"nope\"");

    // Copy mode: select a word on the line above and copy it.
    c.send(&format!("{PREFIX}:select-layout even-vertical\r"));
    c.wait("even-vertical again", |t| !t.contains('│'));
    c.send("clear; echo alpha beta-$((40+2)) gamma\r");
    c.wait_for("alpha beta-42 gamma");
    c.send(&format!("{PREFIX}[k0wve"));
    c.send("llllllly");
    c.wait_for("copied 7 characters");
    let end = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(env.dir.join("clip")).unwrap_or_default() != "beta-42" {
        assert!(Instant::now() < end, "clip: {:?}", std::fs::read_to_string(env.dir.join("clip")));
        std::thread::sleep(Duration::from_millis(20));
    }
    // The terminal's clipboard gets it too (OSC 52, base64).
    c.wait_raw("\x1b]52;c;YmV0YS00Mg==\x07");

    // Mouse: a click in the top pane moves the focus there.
    c.send("clear\r");
    c.send("\x1b[<0;10;2M\x1b[<0;10;2m");
    c.send("echo top-$((1+1))\r");
    c.wait("typing lands in the top pane", |t| t.lines().take(7).any(|l| l.contains("top-2")));
    // A click on a window in the status line selects it.
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 sh ▸1 sh ");
    c.send("\x1b[<0;6;24M\x1b[<0;6;24m");
    c.wait_for("▸0 sh ·1 sh ");

    // Three panes, one above the other, lines under rows 7 and 15. The
    // first line is dragged up to row 3.
    c.wait("even-vertical", |t| t.lines().nth(7).is_some_and(|l| l.starts_with("────")));
    c.send("\x1b[<0;10;8M\x1b[<32;10;6M\x1b[<32;10;4M\x1b[<0;10;4m");
    c.wait("the line moved", |t| t.lines().nth(3).is_some_and(|l| l.starts_with("────")) && !t.lines().nth(7).unwrap().starts_with("────"));

    // A double click selects a word; nothing is copied until asked.
    c.send("clear; echo one two-$((1+1)) three\r");
    c.wait("output", |t| t.lines().take(3).any(|l| l.starts_with("one two-2 three")));
    let y = c.text().lines().position(|l| l.starts_with("one two-2 three")).unwrap() + 1;
    let click = format!("\x1b[<0;6;{y}M\x1b[<0;6;{y}m");
    c.send(&click);
    c.send(&click);
    c.wait_for("copy · ");
    assert!(!c.text().contains("copied"));
    c.send("y");
    c.wait_for("copied 5 characters");
    clip("two-2");
    // A drag selects from where it began to where it ends.
    std::thread::sleep(Duration::from_millis(500));
    c.send(&format!("\x1b[<0;1;{y}M\x1b[<32;3;{y}M\x1b[<0;3;{y}m"));
    c.wait_for("copy · ");
    c.send("\r");
    c.wait_for("copied 3 characters");
    clip("one");
    // The middle button pastes it: here, and into a pane that is not the
    // focused one, which it then is.
    c.send("echo pasted-");
    c.send(&format!("\x1b[<1;5;{y}M\x1b[<1;5;{y}m"));
    c.send("\r");
    c.wait("pasted", |t| t.lines().take(3).any(|l| l.starts_with("pasted-one")));
    c.send("\x1b[<1;5;21M\x1b[<1;5;21m");
    c.wait("pasted below", |t| t.lines().skip(14).take(9).any(|l| l.contains("one")));
    c.send("\x03");
    // The mouse is turned off, and the terminal told to stop reporting it.
    c.send(&format!("{PREFIX}M"));
    c.wait_for("mouse off");
    c.wait_raw("\x1b[?1002l");
}

#[test]
fn kitty_keyboard_protocol_passes_through() {
    let mut env = Env::new("");
    env.kitty = true;
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // A program turns the protocol on: the real terminal is told.
    c.send("printf '\\033[>1u'; cat -v\r");
    c.wait_raw("\x1b[=1;1u");
    // Keys now arrive encoded, and go to the program as they are.
    c.send("\x1b[97;5u\r");
    c.wait_for("^[[97;5u");
    // The prefix arrives encoded too and still works with one press; while
    // peermux reads the next key the terminal is back in the plain encoding.
    c.send("\x1b[98;5u");
    c.wait_raw("\x1b[=0;1u");
    c.send("c");
    c.wait_for("·0 sh ▸1 sh ");
    // The new window's shell asked for nothing; the first still has it.
    c.send(&format!("{PREFIX}p"));
    c.wait_for("▸0 sh ·1 sh ");
    c.wait("protocol back on", |_| c.raw().matches("\x1b[=1;1u").count() >= 2);
    // A literal prefix reaches the program in the encoding it asked for.
    c.send("\x1b[98;5u");
    c.send(&format!("{PREFIX}\r"));
    c.wait_for("^[[98;5u");
    // On the way out the terminal gets its own keyboard mode back.
    c.send("\x1b[98;5u");
    c.send("d");
    c.wait_exit();
    assert!(c.raw().ends_with("[detached]\r\n") && c.raw().contains("\x1b[<u"), "{:?}", &c.raw()[c.raw().len().saturating_sub(80)..]);
}

/// Against a real host: `PEERMUX_TEST_HOST=user@host cargo test -- --ignored real_ssh`.
/// The host must accept this machine's key without a prompt.
#[test]
#[ignore]
fn real_ssh() {
    let host = std::env::var("PEERMUX_TEST_HOST").expect("set PEERMUX_TEST_HOST");
    let remote = |t: &str, tag: &str| t.split(&format!("{tag}-2-")).nth(1).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_hexdigit()));
    let env = Env::real();
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 ");
    c.send(&format!("{PREFIX}S{host}\r"));
    c.wait("a connected pane", |t| {
        let l = t.lines().last().unwrap_or("").trim_end().to_string();
        l.ends_with(" ssh") || l.ends_with(" persistent")
    });
    c.send("echo one-$((1+1))-$SSH_CONNECTION\r");
    c.wait("a remote shell", |t| remote(t, "one"));

    // Keys reach the remote program untouched; the prefix needs one press.
    c.send("cat -v\r");
    c.send(&format!("\x1b[A\x1bOB{PREFIX}{PREFIX}\r"));
    c.wait_for("^[[A^[OB^B");
    c.send("\x04");
    c.send(&format!("{PREFIX}\""));
    c.wait("split", |t| t.contains('─'));
    c.send("echo two-$((1+1))-$SSH_CONNECTION\r");
    c.wait("a second remote shell", |t| remote(t, "two"));

    // A second host, named as seen from the first: reached through it.
    if let Ok(host2) = std::env::var("PEERMUX_TEST_HOST2") {
        c.send(&format!("{PREFIX}F{host2}\r"));
        c.wait("the new tab", |t| t.contains('›'));
        c.wait("ssh state", |t| t.lines().last().unwrap_or("").trim_end().ends_with(" ssh"));
        // Whatever shell that host has: the command and its output. Give
        // its console a moment; some drop what is typed while they start.
        std::thread::sleep(Duration::from_secs(3));
        c.send("echo behind-bastion\r");
        c.wait("a shell behind the bastion", |t| t.matches("behind-bastion").count() >= 2);
    }
    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
}

#[test]
fn install_copies_the_binary_and_checks_it_runs() {
    let env = Env::new("");
    env.touch("agent.zeta");
    env.touch("master.zeta");
    let mut cmd = std::process::Command::new(BIN);
    cmd.args(["install", "zeta"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", env.dir.join("home"))
        .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
        .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
        .env("PEERMUX_STATE_DIR", env.dir.join("state"))
        .env("FAKE_SSH_DIR", env.dir.join("ssh"));
    let out = cmd.output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{text}");
    assert!(text.contains("installed ~/.local/bin/peermux on zeta (peermux-agent "), "{text}");
    let copy = env.dir.join("home/.local/bin/peermux");
    assert_eq!(std::fs::read(copy).unwrap().len(), std::fs::read(BIN).unwrap().len());

    // A host of another kind gets the binary built for it, if there is one.
    env.touch("agent.linux");
    env.touch("master.linux");
    std::fs::write(env.dir.join("ssh/uname.linux"), "Linux riscv64\n").unwrap();
    let dist = env.dir.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let run = |cmd: &mut std::process::Command| {
        let out = cmd.args(["install", "linux"]).env("PEERMUX_DIST", &dist).env("XDG_DATA_HOME", env.dir.join("data")).output().unwrap();
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    };
    let base = || {
        let mut cmd = std::process::Command::new(BIN);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", env.dir.join("home"))
            .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
            .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
            .env("PEERMUX_STATE_DIR", env.dir.join("state"))
            .env("FAKE_SSH_DIR", env.dir.join("ssh"));
        cmd
    };
    let (ok, text) = run(&mut base());
    assert!(!ok && text.contains("linux runs Linux riscv64") && text.contains("peermux-Linux-riscv64"), "{text}");
    // (The stand-in host is really this machine, so the "other" binary is a
    // marked copy of this one.)
    let mut marked = std::fs::read(BIN).unwrap();
    marked.extend_from_slice(b"marked");
    std::fs::write(dist.join("peermux-Linux-riscv64"), &marked).unwrap();
    let (ok, text) = run(&mut base());
    assert!(ok && text.contains("installed ~/.local/bin/peermux on linux (peermux-agent ") && text.contains("Linux riscv64"), "{text}");
    assert_eq!(std::fs::read(env.dir.join("home/.local/bin/peermux")).unwrap().len(), marked.len());

    // A host that describes itself with something other than a plain word
    // gets nothing: its answer is never used as part of a path.
    std::fs::create_dir_all(dist.join("peermux-x")).unwrap();
    std::fs::write(env.dir.join("secret"), "private").unwrap();
    std::fs::write(env.dir.join("ssh/uname.linux"), "x/../../secret riscv64\n").unwrap();
    let before = std::fs::read(env.dir.join("home/.local/bin/peermux")).unwrap();
    let (ok, text) = run(&mut base());
    assert!(!ok && text.contains("could not tell which system"), "{text}");
    assert_eq!(std::fs::read(env.dir.join("home/.local/bin/peermux")).unwrap(), before);

    // Not a remote target, or a bad one: refused before anything is run.
    for bad in ["local", "a b"] {
        let mut cmd = std::process::Command::new(BIN);
        cmd.args(["install", bad])
            .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
            .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
            .env("PEERMUX_STATE_DIR", env.dir.join("state"));
        assert!(!cmd.output().unwrap().status.success());
    }
}

/// Against a real host, without the agent: the pane loses its shell with the
/// connection and gets a new one by itself.
/// `PEERMUX_TEST_HOST=user@host cargo test -- --ignored real_reconnect`.
#[test]
#[ignore]
fn real_reconnect() {
    let host = std::env::var("PEERMUX_TEST_HOST").expect("set PEERMUX_TEST_HOST");
    let state = |c: &Client, s: &str| {
        let want = format!(" {s}");
        c.wait(s, |t| t.lines().last().unwrap_or("").trim_end().ends_with(&want));
    };
    let env = Env::real();
    let path = env.dir.join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    let config =
        if config.contains("[ssh]\n") { config.replace("[ssh]\n", "[ssh]\nagent = false\n") } else { format!("{config}[ssh]\nagent = false\n") };
    std::fs::write(&path, config).unwrap();
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 ");
    c.send(&format!("{PREFIX}S{host}\r"));
    state(&c, "ssh");
    c.send("KEEP=kept; echo one-$((1+1))-$SSH_CONNECTION\r");
    c.wait("a remote shell", |t| t.contains("one-2-"));

    let control = std::fs::read_dir(env.dir.join("rt"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("cm-"))
        .expect("a control socket");
    let ssh = std::env::var("PEERMUX_TEST_SSH").unwrap_or_else(|_| "ssh".into());
    let ok = std::process::Command::new(ssh)
        .args(["-o", &format!("ControlPath={}", control.display()), "-O", "exit", "--", &host])
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "could not close the shared connection");
    c.wait_for("connection lost; reconnecting");
    state(&c, "ssh");
    c.wait_for("reconnected; this is a new shell");
    c.send("echo shell-${KEEP:-new}\r");
    c.wait_for("shell-new");
    assert!(c.text().contains("one-2-"), "{}", c.text());

    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
}

/// Against a real host that has peermux installed: a pane there outlives
/// the local server. `PEERMUX_TEST_HOST=user@host cargo test -- --ignored real_restore`.
#[test]
#[ignore]
fn real_restore() {
    let host = std::env::var("PEERMUX_TEST_HOST").expect("set PEERMUX_TEST_HOST");
    let env = Env::real();
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}S{host}\r"));
    c.wait("an agent pane", |t| t.lines().last().is_some_and(|l| l.trim_end().ends_with(" persistent")));
    c.send("KEEP=kept; echo marker-$((20+3))\r");
    c.wait_for("marker-23");
    let pid = std::fs::read_to_string(env.dir.join("rt/default.pid")).unwrap();
    std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
    c.wait_exit();

    let mut c = env.attach();
    c.wait_for("marker-23");
    c.wait("an agent pane again", |t| t.lines().last().is_some_and(|l| l.trim_end().ends_with(" persistent")));
    c.send("echo still-$KEEP\r");
    c.wait_for("still-kept");
    c.send("exit\r");
}

/// Against a real host that has peermux installed (`peermux install`):
/// `PEERMUX_TEST_HOST=user@host cargo test -- --ignored real_agent`.
#[test]
#[ignore]
fn real_agent() {
    let host = std::env::var("PEERMUX_TEST_HOST").expect("set PEERMUX_TEST_HOST");
    let state = |c: &Client, s: &str| {
        let want = format!(" {s}");
        c.wait(s, |t| t.lines().last().unwrap_or("").trim_end().ends_with(&want));
    };
    let env = Env::real();
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 ");
    c.send(&format!("{PREFIX}S{host}\r"));
    state(&c, "agent");
    c.send("KEEP=kept; echo one-$((1+1))-$SSH_CONNECTION\r");
    c.wait("a remote shell", |t| t.contains("one-2-"));

    // Close the shared connection under it: the pane must come back with
    // the same shell.
    let control = std::fs::read_dir(env.dir.join("rt"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("cm-"))
        .expect("a control socket");
    let ok = std::process::Command::new("ssh")
        .args(["-o", &format!("ControlPath={}", control.display()), "-O", "exit", "--", &host])
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "could not close the shared connection");
    c.wait_for("connection lost; reconnecting");
    state(&c, "agent");
    c.wait_for("one-2-");
    c.send("echo still-$KEEP\r");
    c.wait_for("still-kept");

    c.send(&format!("{PREFIX}:kill-server\r"));
    c.wait_exit();
}

#[test]
fn typing_goes_into_every_pane_of_a_tab_when_asked() {
    let env = Env::new("[ssh]\nreconnect = false\n");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // A second pane, on another host.
    c.send(&format!("{PREFIX}:split-window -h plain\r"));
    c.wait_for("plain password:");
    c.send("secret\r");
    c.wait_for("plain ● ssh");
    c.send(&format!("{PREFIX}\x1b[D"));
    c.wait("the first pane again", |t| !t.lines().last().unwrap_or("").contains("plain"));
    c.send(&format!("{PREFIX}:sync-panes\r"));
    c.wait_for("goes into every pane");
    c.send("echo both-$((20+3))\r");
    c.wait("in both", |t| t.matches("both-23").count() == 2);
    // Said on the bar for as long as it is so.
    c.wait("the chip", |t| t.lines().last().is_some_and(|l| l.contains(" sync ")));
    // A pane that is gone is not started again by an Enter meant for the others.
    let pid = env.read_when_written("ssh/shell.plain.pid");
    std::fs::remove_file(env.dir.join("ssh/master.plain")).unwrap();
    std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
    c.wait_for("connection lost");
    let asked = c.text().matches("plain password:").count();
    c.send("echo alone-$((30+3))\r");
    c.wait("in the one that runs", |t| t.matches("alone-33").count() == 1);
    std::thread::sleep(Duration::from_millis(1500));
    let t = c.text();
    assert!(t.matches("plain password:").count() == asked && t.matches("alone-33").count() == 1, "{t}");
    // Off again: one pane.
    c.send(&format!("{PREFIX}:sync-panes off\r"));
    c.wait_for("goes into one pane again");
    c.send("echo done\r");
    c.wait("no chip", |t| t.lines().last().is_some_and(|l| !l.contains(" sync ")));
}

#[test]
fn a_layout_is_saved_and_opened_again() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // A tab with a name and a split, its first pane in a directory of
    // its own; and a second tab.
    c.send("mkdir -p sub && cd sub && echo there-$((1+1))\r");
    c.wait_for("there-2");
    c.send(&format!("{PREFIX}:rename-window work\r"));
    c.wait_for("▸0 work ");
    c.send(&format!("{PREFIX}\""));
    c.wait("split", |t| t.contains('─'));
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 work ▸1 sh ");
    // Saved, once the directory is known.
    let file = env.dir.join("layouts/dev.toml");
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        c.send(&format!("{PREFIX}:save-layout dev\r"));
        c.wait_for("layout saved");
        let text = std::fs::read_to_string(&file).unwrap();
        if text.contains("/sub\"") {
            assert!(text.contains("name = \"work\"") && text.contains("ratio = 0.5") && text.matches("[[tab]]").count() == 2, "{text}");
            break;
        }
        assert!(Instant::now() < end, "{text}");
        std::thread::sleep(Duration::from_millis(300));
        c.send("\r");
    }
    assert_eq!(env.output(&["layout"]).trim(), "dev");
    // A name that is not one, and one that is not there.
    c.send(&format!("{PREFIX}:load-layout ../dev\r"));
    c.wait_for("letters, digits");
    c.send(&format!("{PREFIX}:load-layout nope\r"));
    c.wait_for("there is no layout nope");
    // Opened as a session of its own, beside the one it was made from.
    c.send(&format!("{PREFIX}:load-layout dev\r"));
    c.wait("the new session", |t| t.lines().last().is_some_and(|l| l.starts_with(" dev ") && l.contains("▸0 work ") && l.contains("1 sh ")));
    c.wait("its split", |t| t.contains('─'));
    c.send(&format!("{PREFIX}\x1b[A"));
    c.send("pwd\r");
    c.wait("the directory", |t| t.lines().any(|l| l.trim_end().ends_with("/sub")));
    assert!(env.output(&["ls"]).contains("dev: 2 tabs"), "{}", env.output(&["ls"]));
    // Once more: under another name, as that one is taken.
    c.send(&format!("{PREFIX}:load-layout dev\r"));
    c.wait("the next session", |t| t.lines().last().is_some_and(|l| l.starts_with(" dev-2 ")));
    // One written by hand, with a program in its pane.
    std::fs::write(
        env.dir.join("layouts/made.toml"),
        "[[tab]]\nname = \"made\"\n[[tab.pane]]\ncommand = [\"/bin/sh\", \"-c\", \"echo made-$((40+2)); exec /bin/sh\"]\n",
    )
    .unwrap();
    c.send(&format!("{PREFIX}:load-layout made\r"));
    c.wait_for("made-42");
    c.wait("its session", |t| t.lines().last().is_some_and(|l| l.starts_with(" made ") && l.contains("▸0 made ")));
    // One that does not hold together opens nothing.
    std::fs::write(env.dir.join("layouts/bad.toml"), "[[tab]]\nfocus = 3\n[[tab.pane]]\n").unwrap();
    c.send(&format!("{PREFIX}:load-layout bad\r"));
    c.wait_for("of the layout do not fit");
    assert!(!env.output(&["ls"]).contains("bad"), "{}", env.output(&["ls"]));
}

#[test]
fn what_was_copied_is_kept_and_pasted_again() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    // Nothing yet.
    c.send(&format!("{PREFIX}]"));
    c.wait_for("no such copy");
    c.send(&format!("{PREFIX}="));
    c.wait_for("nothing was copied yet");
    c.send("echo first-word; echo second-word\r");
    c.wait("printed", |t| t.lines().any(|l| l.trim_end() == "second-word"));
    for (word, count) in [("first-word", 10), ("second-word", 11)] {
        c.send(&format!("{PREFIX}/{word}\r"));
        c.send("v$y");
        c.wait_for(&format!("copied {count} characters"));
    }
    // The newest, with one key.
    c.send("echo got-");
    c.send(&format!("{PREFIX}]"));
    c.send("\r");
    c.wait("the newest", |t| t.lines().any(|l| l.trim_end() == "got-second-word"));
    // An older one, from the list.
    c.send("echo old-");
    c.send(&format!("{PREFIX}="));
    c.wait_for("Copies kept");
    c.wait("both listed", |t| t.contains("11 characters") && t.contains("10 characters"));
    c.send("j\r");
    c.send("\r");
    c.wait("the older", |t| t.lines().any(|l| l.trim_end() == "old-first-word"));
    // Dropped from the list, one by one.
    c.send(&format!("{PREFIX}="));
    c.wait_for("Copies kept");
    c.send("d");
    c.wait("one left", |t| !t.contains("11 characters") && t.contains("10 characters"));
    c.send("d");
    c.wait_for("nothing was copied yet");
}

#[test]
fn what_a_pane_prints_is_recorded() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
    // As a cast, in a file the server names.
    c.send(&format!("{PREFIX}:record\r"));
    c.wait_for("recording to");
    c.send("stty -echo; read x; stty echo; echo shown-$((1+1))\r");
    // Once the shell no longer shows what is typed: before that, the
    // terminal itself prints it.
    c.wait_for("echo shown-$((1+1))");
    std::thread::sleep(Duration::from_millis(1000));
    c.send("hidden-word\r");
    c.wait_for("shown-2");
    c.wait("said on the bar", |t| t.lines().last().is_some_and(|l| l.contains(" rec ")));
    // Said on its tab while another is shown.
    c.send(&format!("{PREFIX}c"));
    c.wait_for("●0 sh ▸1 sh ");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 sh ");
    c.send(&format!("{PREFIX}:record\r"));
    c.wait_for("recording stopped");
    let folder = env.dir.join("state/recordings");
    let casts: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!((casts.len(), mode(&folder)), (1, 0o700), "{casts:?}");
    let cast = read(&casts[0]);
    assert!(casts[0].extension().is_some_and(|e| e == "cast") && mode(&casts[0]) == 0o600, "{casts:?}");
    assert!(cast.starts_with("{\"") && cast.contains("\"version\":2") && cast.contains("shown-2"), "{cast}");
    // What was typed is not in it, only what was printed.
    assert!(!cast.contains("hidden-word"), "{cast}");
    c.send("x\r");
    c.wait("no longer", |t| t.lines().last().is_some_and(|l| !l.contains(" rec ")));
    // As text, in a file that is named; not over one that is there.
    let log = env.dir.join("log.txt");
    c.send(&format!("{PREFIX}:record --text {}\r", log.display()));
    c.wait_for("recording to");
    c.send("printf '\\033[31mline-%s\\033[m\\n' $((3+4))\r");
    c.wait_for("line-7");
    c.send(&format!("{PREFIX}:record --stop\r"));
    c.wait_for("recording stopped");
    let text = read(&log);
    assert!(text.lines().any(|l| l == "line-7") && !text.contains('\x1b') && mode(&log) == 0o600, "{text:?}");
    c.send(&format!("{PREFIX}:record --text {}\r", log.display()));
    c.wait_for("could not record to");
    c.send(&format!("{PREFIX}:record --stop\r"));
    c.wait_for("is not being recorded");
    // A file named as it is typed is where it was typed; and the
    // recording goes on when the server starts again.
    c.send(&format!("{PREFIX}:record kept.cast\r"));
    c.wait_for("recording to");
    c.send("echo before-$((1+1))\r");
    c.wait_for("before-2");
    c.send(&format!("{PREFIX}:restart-server\r"));
    c.wait_for("the server was started again");
    c.send("echo after-$((2+2))\r");
    c.wait_for("after-4");
    c.wait("still said", |t| t.lines().last().is_some_and(|l| l.contains(" rec ")));
    c.send(&format!("{PREFIX}:record --stop\r"));
    c.wait_for("recording stopped");
    let kept = env.dir.join("kept.cast");
    let cast = read(&kept);
    assert!(cast.contains("before-2") && cast.contains("after-4"), "{cast}");
    assert!(cast.lines().skip(1).all(|l| serde_json::from_str::<(f64, String, String)>(l).is_ok()), "{cast}");
    // Read again as text.
    let played = env.output(&["play", "--text", &kept.to_string_lossy()]);
    assert!(played.lines().any(|l| l.trim_end().ends_with("after-4")) && !played.contains('\x1b'), "{played:?}");
    assert!(env.output(&["play", &log.to_string_lossy()]).contains("not a recording"));
    // From outside: only a pane that was opened from outside.
    let own = env.output(&["open", "--detached", "local"]);
    let own = own.trim();
    assert!(own.starts_with('%'), "{own}");
    let path = env.output(&["record", "-t", own]);
    assert!(path.trim().ends_with(".cast") && std::path::Path::new(path.trim()).exists(), "{path}");
    assert!(env.output(&["record", "-t", own]).contains("already being recorded"));
    assert_eq!(env.output(&["record", "-t", own, "--stop"]).trim(), path.trim());
    let theirs = env.output(&["ls", "--json"]);
    let tree: serde_json::Value = serde_json::from_str(&theirs).unwrap();
    let user =
        tree["sessions"].as_array().unwrap().iter().flat_map(|s| s["windows"].as_array().unwrap()).flat_map(|w| w["panes"].as_array().unwrap());
    let user = user.filter(|p| !p["outside"].as_bool().unwrap()).map(|p| p["id"].as_u64().unwrap()).next().unwrap();
    let refused = env.output(&["record", "-t", &format!("%{user}")]);
    assert!(!refused.contains(".cast"), "{refused}");
}

#[test]
fn the_doctor_says_how_things_are() {
    let env = Env::new("");
    env.touch("known.alpha");
    // Nothing running: said, and no server is started to say it.
    let (code, out, _) = run_plain(&env, &["doctor"]);
    assert!(code == 0 && out.contains("no server is running") && out.contains("read well") && out.ends_with("nothing is wrong\n"), "{out}");
    assert!(!env.dir.join("rt/default.sock").exists());
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send(&format!("{PREFIX}:record\r"));
    c.wait_for("recording to");
    c.send(&format!("{PREFIX}:open alpha\r"));
    c.wait_for("▸1 alpha ");
    let (code, out, _) = run_plain(&env, &["doctor"]);
    assert!(code == 0, "{out}");
    for said in [
        concat!("ok    peermux ", env!("CARGO_PKG_VERSION")),
        "1 session, 2 panes, 1 client attached",
        "hold-1.sock: holds the panes of this machine",
        "alpha: plain ssh",
        "peermux install alpha",
        "is being recorded to",
        "nothing is wrong",
    ] {
        assert!(out.contains(said), "{said}: {out}");
    }
    let (code, out, _) = run_plain(&env, &["doctor", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert!(code == 0 && json["problems"] == 0, "{out}");
    let checks = json["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["check"] == "server" && c["status"] == "ok"), "{out}");
    assert!(checks.iter().any(|c| c["check"] == "host" && c["status"] == "note" && c["advice"].is_string()), "{out}");
    // Settings that cannot be read: said once, with what to do, and the
    // exit status says so too.
    let path = env.dir.join("config.toml");
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("scrollback = \"many\"\n{good}")).unwrap();
    let (code, out, _) = run_plain(&env, &["doctor"]);
    assert!(code == 1 && out.contains("cannot be used") && out.contains("edit-config -f") && out.ends_with("1 thing is wrong\n"), "{out}");
    std::fs::write(&path, good).unwrap();
    assert_eq!(run_plain(&env, &["doctor"]).0, 0);
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}

#[test]
fn the_holder_keeps_as_many_lines_as_the_settings_say_now() {
    // The holder is started while little is kept.
    let env = Env::new("scrollback = 10\n");
    let path = env.dir.join("config.toml");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("scrollback = 10\n", "")).unwrap();
    c.send(&format!("{PREFIX}:reload-config\r"));
    c.wait_for("the settings were read again");
    // A pane started after that: what it prints is all there for the next
    // server, which has it from the holder.
    c.send(&format!("\r{PREFIX}c"));
    c.wait_for("▸1 sh ");
    c.send("for i in $(seq 300); do echo L-$i-; done\r");
    c.wait_for("L-300-");
    c.send(&format!("{PREFIX}:restart-server\r"));
    c.wait_for("the server was started again");
    c.wait_for("L-300-");
    c.send(&format!("\r{PREFIX}[g"));
    c.wait("the first line printed", |t| t.contains("L-1-") && !t.contains("L-300-"));
    c.send("q");
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}

#[test]
fn the_settings_in_an_editor_are_still_watched_after_a_restart() {
    let env = Env::new("welcome = false\n");
    let path = env.dir.join("config.toml");
    let hints = |t: &str| t.lines().last().unwrap_or("").contains("% \" split");
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(env.dir.join("two.toml"), format!("hints = false\n{good}")).unwrap();
    std::fs::write(env.dir.join("home/other.toml"), &good).unwrap();
    let script = env.dir.join("ed.sh");
    let d = env.dir.display();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho editing-$1\nwhile [ ! -e {d}/go ]; do sleep 0.1; done\ncp {d}/two.toml \"$1\"\nwhile [ ! -e {d}/end ]; do sleep 0.1; done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut cmd = env.command(&[]);
    cmd.env("EDITOR", &script);
    let mut c = env.spawn(cmd);
    c.wait("the hints bar", |t| t.contains(" 0 ▸0 sh ") && hints(t));
    c.send(&format!("{PREFIX}:edit-config -f\r"));
    c.wait("the editor in a tab", |t| t.contains("editing-") && t.contains("▸1 config "));
    // Not another file while this one is open: what the editor saves
    // would no longer count.
    c.send(&format!("{PREFIX}:load-config ~/other.toml\r"));
    c.wait_for("open in an editor");
    c.send(&format!("\r{PREFIX}:restart-server\r"));
    c.wait_for("the server was started again");
    c.send("\r");
    c.wait("the editor is still there", |t| t.contains("editing-") && t.contains("▸1 config ") && hints(t));
    // What it saves now counts, as before the restart.
    std::fs::write(env.dir.join("go"), "").unwrap();
    c.wait("what it saved counts", |t| !hints(t));
    std::fs::write(env.dir.join("end"), "").unwrap();
    c.send("\r");
    c.wait("the tab closes", |t| t.contains("▸0 sh ") && !t.contains(" config "));
    // And then another file can be read.
    c.send(&format!("\r{PREFIX}:load-config ~/other.toml\r"));
    c.wait("the other file", hints);
    c.send(&format!("\r{PREFIX}d"));
    c.wait_exit();
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}

#[test]
fn a_web_terminal_goes_through_a_restart_and_shows_the_lists() {
    use tungstenite::client::IntoClientRequest;
    let env = Env::new(QUIET);
    let path = env.dir.join("config.toml");
    let (mut child, lines) = web_start(&env, None);
    let addr = web_addr(&lines);
    let addr = addr.as_str();
    let origin = format!("http://{addr}");
    let pass = format!(r#"{{"passphrase":"{}"}}"#, web_passphrase(&lines, 1));
    let (status, _, body) = http(addr, "POST", "/api/login", &[("Host", addr), ("Origin", &origin)], &pass);
    assert_eq!(status, 200, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["session"].as_str().unwrap().to_string();
    let mut req = format!("ws://{addr}/ws?rows=24&cols=80").into_client_request().unwrap();
    req.headers_mut().insert("Origin", origin.parse().unwrap());
    let stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let mut ws = tungstenite::client(req, stream).unwrap().0;
    ws.send(tungstenite::Message::text(format!(r#"{{"type":"auth","session":"{id}"}}"#))).unwrap();
    let mut screen = vt100::Parser::new(24.try_into().unwrap(), 80.try_into().unwrap(), 0);
    let until = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, screen: &mut vt100::Parser, what: &str, done: &dyn Fn(&str) -> bool| {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let text = screen.screen().contents();
            if done(&text) {
                return;
            }
            assert!(Instant::now() < end, "{what}: not reached; screen:\n{text}");
            match ws.read() {
                Ok(tungstenite::Message::Binary(b)) => screen.process(&b),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => panic!("{what}: {e}; screen:\n{text}"),
            }
        }
    };
    let say = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, text: &str| {
        ws.send(tungstenite::Message::text(format!(r#"{{"type":"command","text":"{text}"}}"#))).unwrap();
    };
    let keys = |ws: &mut tungstenite::WebSocket<std::net::TcpStream>, after_prefix: bool, keys: &str| {
        if after_prefix {
            ws.send(tungstenite::Message::text(r#"{"type":"prefix"}"#)).unwrap();
        }
        ws.send(tungstenite::Message::binary(keys.as_bytes().to_vec())).unwrap();
    };
    let line = |t: &str, n: usize| t.lines().nth(n).unwrap_or("").to_string();
    until(&mut ws, &mut screen, "a shell", &|t| t.contains(" 0 ▸0 sh ") && t.contains('$'));
    keys(&mut ws, false, "KEEP=kept; echo web-$((20+3))\r");
    until(&mut ws, &mut screen, "typed", &|t| t.contains("web-23"));

    // The server is started again: the page's terminal is with the next
    // one by itself, and the shell is the one it was.
    say(&mut ws, "restart-server");
    until(&mut ws, &mut screen, "the next server", &|t| t.contains("the server was started again") && t.contains("web-23"));
    keys(&mut ws, false, "\recho again-$KEEP-$((30+3))\r");
    until(&mut ws, &mut screen, "the same shell", &|t| t.contains("again-kept-33"));

    // The settings, as a list.
    keys(&mut ws, true, "e");
    until(&mut ws, &mut screen, "the settings", &|t| t.contains(" Settings ") && t.contains("[general]") && t.contains("scrollback"));
    keys(&mut ws, false, "q");
    until(&mut ws, &mut screen, "the pane again", &|t| !t.contains("[general]") && t.contains("again-kept-33"));

    // The tabs in a column at a side, and on a line at the top.
    say(&mut ws, "new-window");
    until(&mut ws, &mut screen, "two tabs", &|t| t.contains(" 0 ·0 sh ▸1 sh "));
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("tabs = \"left\"\ntabs_width = 16\n{good}")).unwrap();
    say(&mut ws, "reload-config");
    until(&mut ws, &mut screen, "the column", &|t| line(t, 1).starts_with("·0 sh") && line(t, 2).starts_with("▸1 sh") && line(t, 1).contains('│'));
    keys(&mut ws, false, "\recho wide-$(tput cols)-$((1+1))\r");
    until(&mut ws, &mut screen, "the pane beside it", &|t| t.contains("wide-64-2"));
    std::fs::write(&path, format!("tabs = \"top\"\n{good}")).unwrap();
    say(&mut ws, "reload-config");
    until(&mut ws, &mut screen, "the line at the top", &|t| line(t, 0).starts_with(" 0 ·0 sh ▸1 sh ") && !line(t, 1).contains('│'));
    keys(&mut ws, false, "\rclear; echo high-$(tput lines)-$(tput cols)\r");
    until(&mut ws, &mut screen, "the pane under it", &|t| t.contains("high-22-80"));

    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}

/// From the release before to this one, with `PEERMUX_OLD` naming that
/// release's binary: what runs goes on, and each pair of an old and a new
/// client and server either works or says what to do.
#[test]
#[ignore]
fn an_upgrade_keeps_what_runs() {
    let old = std::env::var("PEERMUX_OLD").expect("PEERMUX_OLD: the binary of the release before");
    let env = Env::new("");
    // Installed where it can be replaced, as on a user's machine.
    let bin = env.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let installed = bin.join("peermux");
    std::fs::copy(&old, &installed).unwrap();
    let installed_str = installed.to_string_lossy().into_owned();
    let pid_of = |file: &str| std::fs::read_to_string(env.dir.join("rt").join(file)).unwrap_or_default().trim().to_string();

    // The old server, by the old client: a named tab with a split, and a
    // second tab.
    let mut c = env.spawn(env.command_of(&installed_str, &[]));
    c.wait_for(" 0 ▸0 sh ");
    c.send("KEEP=kept; echo shell-$$-is\r");
    let shell = shell_id(&c);
    c.send(&format!("{PREFIX},"));
    c.wait_for("Rename tab");
    c.send("\x15work\r");
    c.wait_for("▸0 work ");
    c.send(&format!("{PREFIX}\""));
    c.wait("split", |t| t.contains('─'));
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 work ▸1 sh ");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("▸0 work ");
    c.send(&format!("{PREFIX}\x1b[A"));
    c.send("echo first-$KEEP-$$\r");
    c.wait_for(&format!("first-kept-{shell}"));

    // The new client with the old server: it works, and what the server
    // cannot do yet is said, with what to do.
    let mut n = env.attach();
    n.wait_for(&format!("first-kept-{shell}"));
    n.send(&format!("{PREFIX}:sync-panes\r"));
    // (A release before that already knows the command does it.)
    n.wait("done, or what to do", |t| {
        t.contains("older than this client: restart it") || t.contains("what is typed goes into every pane of this tab")
    });
    n.send(&format!("{PREFIX}:sync-panes off\r"));
    n.wait("as it was", |t| !t.contains("what is typed goes into every pane of this tab"));
    n.send(&format!("\r{PREFIX}d"));
    n.wait_exit();

    // The program is replaced, and the server started again from it: the
    // old client is with the new server, and everything is as it was.
    let next = bin.join("peermux.new");
    std::fs::copy(BIN, &next).unwrap();
    std::fs::rename(&next, &installed).unwrap();
    let before = pid_of("default.pid");
    let mut r = std::process::Command::new(&installed);
    r.arg("restart-server")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", env.dir.join("home"))
        .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
        .env("PEERMUX_CONFIG", env.dir.join("config.toml"))
        .env("PEERMUX_STATE_DIR", env.dir.join("state"));
    assert!(r.status().unwrap().success());
    let end = Instant::now() + Duration::from_secs(10);
    while pid_of("default.pid").is_empty() || pid_of("default.pid") == before {
        assert!(Instant::now() < end, "no new server");
        std::thread::sleep(Duration::from_millis(50));
    }
    c.wait_for("the server was started again");
    c.send("\r");
    c.wait("the old client, the new server", |t| t.contains(&format!("first-kept-{shell}")) && t.contains('─'));
    c.send("echo again-$KEEP-$$\r");
    c.wait_for(&format!("again-kept-{shell}"));
    assert!(c.status().contains("▸0 work ") && c.status().contains("1 sh "), "{}", c.text());
    let (code, out, _) = run_plain(&env, &["doctor"]);
    assert!(code == 0 && out.contains(concat!("the server is peermux ", env!("CARGO_PKG_VERSION"))), "{out}");

    // The new client and the new server: what is new works.
    let mut n = env.attach();
    n.wait_for(&format!("again-kept-{shell}"));
    n.send(&format!("{PREFIX}:sync-panes on\r"));
    n.wait_for("what is typed goes into every pane of this tab");
    n.send(&format!("{PREFIX}:sync-panes off\r{PREFIX}d"));
    n.wait_exit();
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}

#[test]
fn a_title_a_program_gave_is_kept_when_the_server_starts_again() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for(" 0 ▸0 sh ");
    c.send("printf '\\033]2;my-title\\007'\r");
    c.wait_for(" 0 ▸0 my-title ");
    c.send(&format!("{PREFIX}c"));
    c.wait_for("·0 my-title ▸1 sh ");
    c.send(&format!("{PREFIX}:restart-server\r"));
    c.wait_for("the server was started again");
    c.send("\r");
    c.wait_for("·0 my-title ▸1 sh ");
    // A shell started anew in its place (the holder is gone, as after a
    // reboot) has given none.
    let pid_of = |file: &str| std::fs::read_to_string(env.dir.join("rt").join(file)).unwrap_or_default().trim().to_string();
    let (server, holder) = (pid_of("default.pid"), pid_of("hold-1.pid"));
    std::process::Command::new("kill").args(["-TERM", &server]).status().unwrap();
    c.wait_exit();
    std::process::Command::new("kill").args(["-KILL", &holder]).status().unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while std::process::Command::new("kill").args(["-0", &holder]).stderr(std::process::Stdio::null()).status().unwrap().success() {
        assert!(Instant::now() < end, "the holder is still there");
        std::thread::sleep(Duration::from_millis(50));
    }
    let c = env.attach();
    c.wait("no title", |t| t.contains("0 sh ") && t.contains("1 sh ") && !t.contains("my-title "));
    assert_eq!(run_plain(&env, &["kill-server"]).0, 0);
}
