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

struct Env {
    dir: PathBuf,
    /// Use the real ssh, with the user's own keys and configuration.
    real: bool,
}

struct Client {
    screen: Arc<Mutex<vt100::Parser>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
}

impl Env {
    fn new(config: &str) -> Env {
        let dir = PathBuf::from(format!(
            "/tmp/pmt-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["rt", "home", "ssh"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::set_permissions(
            dir.join("rt"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let shim = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-ssh.sh");
        std::fs::write(
            dir.join("config.toml"),
            format!("{config}\n[ssh]\ncommand = '{shim}'\n"),
        )
        .unwrap();
        Env { dir, real: false }
    }

    fn real() -> Env {
        let mut env = Env::new("");
        std::fs::write(env.dir.join("config.toml"), "").unwrap();
        env.real = true;
        env
    }

    fn command(&self, args: &[&str]) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(BIN);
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
        cmd.env("PEERMUX_AGENT_EXIT_WHEN_IDLE", "1");
        cmd.env("FAKE_SSH_DIR", self.dir.join("ssh"));
        cmd.cwd(&self.dir);
        cmd
    }

    fn attach(&self) -> Client {
        self.run(&[])
    }

    fn run(&self, args: &[&str]) -> Client {
        let (rows, cols) = (24, 100);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let child = pair.slave.spawn_command(self.command(args)).unwrap();
        drop(pair.slave);
        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            rows.try_into().unwrap(),
            cols.try_into().unwrap(),
            0,
        )));
        let mut reader = pair.master.try_clone_reader().unwrap();
        let sink = screen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().process(&buf[..n]);
            }
        });
        Client {
            screen,
            writer: pair.master.take_writer().unwrap(),
            child,
            _master: pair.master,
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
        let _ = self
            .command(&["kill-server"])
            .as_unix_command_line()
            .map(|_| ());
        let mut cmd = std::process::Command::new(BIN);
        cmd.arg("kill-server")
            .env("PEERMUX_RUNTIME_DIR", self.dir.join("rt"))
            .env("PEERMUX_CONFIG", self.dir.join("config.toml"));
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
        self.writer.write_all(s.as_bytes()).unwrap();
        self.writer.flush().unwrap();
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
            assert!(
                Instant::now() < end,
                "client did not exit; screen:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

const PREFIX: &str = "\x02";

#[test]
fn local_tabs_splits_detach_reattach() {
    let env = Env::new("");
    let mut c = env.attach();
    c.wait_for("[peermux] 0:sh*");
    c.send("echo one-$((40+2))\r");
    c.wait_for("one-42");

    // New window: tmux's `c`, shown tmux's way.
    c.send(&format!("{PREFIX}c"));
    c.wait_for("0:sh- 1:sh*");
    assert!(!c.text().contains("one-42"));
    c.send("echo two-$((1+1))\r");
    c.wait_for("two-2");

    // Split: a separator appears and the new pane has the focus.
    c.send(&format!("{PREFIX}%"));
    c.wait("separator", |t| {
        t.lines().take(20).all(|l| l.chars().nth(50) == Some('│'))
    });
    c.send("echo three-$((2+1))\r");
    c.wait("output in the right pane", |t| {
        t.lines()
            .any(|l| l.chars().skip(51).collect::<String>().contains("three-3"))
    });
    // Back to the left pane with an arrow; typing lands there.
    c.send(&format!("{PREFIX}\x1b[D"));
    c.send("echo four-$((2+2))\r");
    c.wait("output in the left pane", |t| {
        t.lines()
            .any(|l| l.chars().take(50).collect::<String>().contains("four-4"))
    });

    // Zoom hides the separator; again restores it.
    c.send(&format!("{PREFIX}z"));
    c.wait_for("1:sh*Z");
    assert!(!c.text().contains('│'));
    c.send(&format!("{PREFIX}z"));
    c.wait("separator back", |t| t.contains('│'));

    // The prefix twice reaches the shell as a literal C-b.
    c.send("cat -v\r");
    c.send(&format!("{PREFIX}{PREFIX}\r"));
    c.wait_for("^B");
    c.send("\x04");

    // Detach, then a new client sees the same windows and contents.
    c.send(&format!("{PREFIX}d"));
    c.wait_exit();
    let mut c = env.attach();
    c.wait_for("0:sh- 1:sh*");
    c.wait_for("three-3");
    c.wait_for("four-4");
    c.send(&format!("{PREFIX}0"));
    c.wait_for("one-42");
    c.wait_for("0:sh* 1:sh-");

    // The last shell exiting ends the server and the client.
    c.send("exit\r");
    c.wait_for("1:sh*");
    c.send("exit\r");
    c.wait("one pane left", |t| !t.contains('│'));
    c.send(&format!("{PREFIX}xy"));
    c.wait_exit();
}

#[test]
fn ssh_tab_and_tab_from_there() {
    let env = Env::new("[osc]\nallow = []\n");
    let mut c = env.attach();
    c.wait_for("[peermux] 0:sh*");

    // Open a host: its password prompt shows up in the new tab.
    c.send(&format!("{PREFIX}S"));
    c.wait_for("(ssh)");
    c.send("alpha\r");
    c.wait_for("alpha password:");
    c.wait_for("1:alpha*");
    c.send("secret\r");
    c.wait_for("\"alpha\" ssh");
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
    c.wait_for("\"alpha›db\" ssh");
    c.send("echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-db-2");
    assert!(c.status().contains("2:alpha›db*"), "{}", c.status());
    // db is reached through alpha's shared connection, which was not
    // authenticated a second time.
    let log = env.ssh_log();
    assert!(
        log.lines().any(|l| l.contains("ProxyCommand=")
            && l.contains("-W [%h]:%p -- alpha")
            && l.ends_with("-tt -- db")),
        "{log}"
    );
    assert_eq!(
        log.lines().filter(|l| l.ends_with("-fN -- alpha")).count(),
        1,
        "{log}"
    );

    // Wrong password: the pane stays, and Enter tries again.
    c.send(&format!("{PREFIX}:new-window beta\r"));
    c.wait_for("beta password:");
    c.send("wrong\r");
    c.wait_for("could not connect");
    c.send("\r");
    c.wait("second prompt", |t| {
        t.matches("beta password:").count() == 2
    });
    c.send("secret\r");
    c.wait_for("\"beta\" ssh");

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
    c.wait_for("[peermux] 0:sh*");

    // Started inside a pane, peermux refuses to nest. Without the
    // environment variable it still finds out, by asking the terminal.
    c.send("env -u PEERMUX -u PEERMUX_PANE peermux; echo rc-$?\r");
    c.wait_for("already a peermux pane");
    c.wait_for("rc-1");

    // `open` from a pane asks the outer peermux, which asks the user.
    c.send("clear; env -u PEERMUX -u PEERMUX_PANE peermux open gamma\r");
    c.wait_for("asks to open gamma");
    c.send("n");
    c.wait("prompt gone", |t| !t.contains("asks to open gamma"));
    assert!(c.status().starts_with("[peermux] 0:sh* "), "{}", c.status());
    c.send("clear; env -u PEERMUX -u PEERMUX_PANE peermux open gamma\r");
    c.wait_for("asks to open gamma");
    c.send("y");
    c.wait_for("gamma password:");
    c.wait_for("1:gamma*");

    // A raw escape sequence can ask too, but never for anything but ssh,
    // and never without the question.
    c.send(&format!("{PREFIX}0"));
    c.wait_for("0:sh*");
    c.send("clear; printf '\\033]7717;open;abs;-oProxyCommand=evil\\007\\033]7717;run;abs;x\\007\\033]7717;open;rel;local\\007'; echo done-$((1+1))\r");
    c.wait_for("done-2");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        c.status().starts_with("[peermux] 0:sh* 1:gamma- "),
        "{}",
        c.status()
    );

    // With the socket at hand (a local pane) no question is needed.
    c.send("clear; peermux open delta\r");
    c.wait_for("delta password:");
    c.wait_for("2:delta*");
}

#[test]
fn agent_pane_survives_a_dropped_link() {
    let env = Env::new("");
    env.touch("agent.omega");
    let mut c = env.attach();
    c.wait_for("[peermux] 0:sh*");
    c.send(&format!("{PREFIX}Somega\r"));
    c.wait_for("omega password:");
    c.send("secret\r");
    c.wait_for("\"omega\" agent");
    c.send("KEEP=kept; echo on-$FAKE_HOST-$((1+1))\r");
    c.wait_for("on-omega-2");

    // Cut the connection and keep it down for a moment.
    env.touch("down");
    std::fs::remove_file(env.dir.join("ssh/master.omega")).unwrap();
    let pid = std::fs::read_to_string(env.dir.join("ssh/bridge.pid")).unwrap();
    std::process::Command::new("kill")
        .arg(pid.trim())
        .status()
        .unwrap();
    c.wait_for("\"omega\" reconnecting");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(c.status().contains("reconnecting"));

    // Back up: the same shell is there, screen and state intact.
    std::fs::remove_file(env.dir.join("ssh/down")).unwrap();
    c.wait_for("\"omega\" agent");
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
    c.wait_for("\"plain\" ssh");
}

/// Against a real host: `PEERMUX_TEST_HOST=user@host cargo test -- --ignored real_ssh`.
/// The host must accept this machine's key without a prompt.
#[test]
#[ignore]
fn real_ssh() {
    let host = std::env::var("PEERMUX_TEST_HOST").expect("set PEERMUX_TEST_HOST");
    let remote = |t: &str, tag: &str| {
        t.split(&format!("{tag}-2-"))
            .nth(1)
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_hexdigit()))
    };
    let env = Env::real();
    let mut c = env.attach();
    c.wait_for("[peermux] 0:");
    c.send(&format!("{PREFIX}S{host}\r"));
    c.wait("a connected pane", |t| {
        let l = t.lines().last().unwrap_or("").trim_end().to_string();
        l.ends_with(" ssh") || l.ends_with(" agent")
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
        c.wait("ssh state", |t| {
            t.lines().last().unwrap_or("").trim_end().ends_with(" ssh")
        });
        // Whatever shell that host has: the command and its output. Give
        // its console a moment; some drop what is typed while they start.
        std::thread::sleep(Duration::from_secs(3));
        c.send("echo behind-bastion\r");
        c.wait("a shell behind the bastion", |t| {
            t.matches("behind-bastion").count() >= 2
        });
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
        .env("FAKE_SSH_DIR", env.dir.join("ssh"));
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("installed ~/.local/bin/peermux on zeta (peermux-agent 1)"),
        "{text}"
    );
    let copy = env.dir.join("home/.local/bin/peermux");
    assert_eq!(
        std::fs::read(copy).unwrap().len(),
        std::fs::read(BIN).unwrap().len()
    );

    // Not a remote target, or a bad one: refused before anything is run.
    for bad in ["local", "a b"] {
        let mut cmd = std::process::Command::new(BIN);
        cmd.args(["install", bad])
            .env("PEERMUX_RUNTIME_DIR", env.dir.join("rt"))
            .env("PEERMUX_CONFIG", env.dir.join("config.toml"));
        assert!(!cmd.output().unwrap().status.success());
    }
}

/// Against a real host that has peermux installed (`peermux install`):
/// `PEERMUX_TEST_HOST=user@host cargo test -- --ignored real_agent`.
#[test]
#[ignore]
fn real_agent() {
    let host = std::env::var("PEERMUX_TEST_HOST").expect("set PEERMUX_TEST_HOST");
    let state = |c: &Client, s: &str| {
        let want = format!(" {s}");
        c.wait(s, |t| {
            t.lines().last().unwrap_or("").trim_end().ends_with(&want)
        });
    };
    let env = Env::real();
    let mut c = env.attach();
    c.wait_for("[peermux] 0:");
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
        .args([
            "-o",
            &format!("ControlPath={}", control.display()),
            "-O",
            "exit",
            "--",
            &host,
        ])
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
