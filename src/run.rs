//! `peermux run`: one command on a target, for scripts. It needs no server:
//! it brings up the route's shared connections itself, without ever asking
//! a question, and runs the command over them.

use crate::config::Config;
use crate::route::Route;
use crate::ssh::{Ssh, ensure_masters, shell_quote};
use anyhow::{Context, Result};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// What a script sees when the command did not finish in time, as with
/// timeout(1), and when the target could not be reached, as with ssh.
pub const EXIT_TIMEOUT: i32 = 124;
pub const EXIT_UNREACHABLE: i32 = 255;
/// How much of each output stream is kept when it is captured.
pub const CAPTURE_MAX: usize = 1 << 20;

/// The words of a command as one line for the remote shell, each word kept
/// whole.
pub fn remote_line(words: &[String]) -> String {
    words.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ")
}

#[derive(serde::Serialize, Debug, Default, PartialEq)]
pub struct Outcome {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// Output beyond the first mebibyte of a stream was dropped.
    pub truncated: bool,
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Waiting for the user: which server to ask, and for how long.
#[derive(Clone, Copy)]
pub struct WaitAuth<'a> {
    pub server: &'a str,
    pub patience: Duration,
}

/// How long `--wait-auth` waits when no time limit was given.
pub const AUTH_PATIENCE: Duration = Duration::from_secs(120);

/// Have the user sign in to `route` in a tab of the peermux they are
/// attached to, and wait until that tab is connected. Err says why not.
async fn signed_in_by_user(route: &Route, hop: &Route, wait: &WaitAuth<'_>) -> Result<(), String> {
    let opened =
        crate::control::open_for_auth(wait.server, route).await.map_err(|e| msg!("run.no_one_to_ask", hop = hop.label(), reason = e.to_string()))?;
    eprintln!("peermux: {}", msg!("run.waiting", target = route.label()));
    let begun = std::time::Instant::now();
    loop {
        match crate::control::pane_state(wait.server, opened.pane).await {
            Ok(Some(state)) if state == "ssh" || state == "agent" => return Ok(()),
            Ok(Some(state)) if state != "dead" => {}
            _ => return Err(msg!("run.not_signed_in", target = route.label())),
        }
        if begun.elapsed() >= wait.patience {
            return Err(msg!("run.sign_in_timed_out", target = route.label(), seconds = wait.patience.as_secs()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Bring up the shared connections of a route on another machine, without
/// asking anything unless `wait` says who to ask. Err holds what to tell
/// the user when a hop cannot be reached without them.
pub async fn reach(route: &Route, wait: Option<&WaitAuth<'_>>) -> Result<Result<Ssh, String>> {
    let cfg = Config::load()?;
    let ssh = Ssh::new(&cfg, &crate::config::runtime_dir()?);
    if let Err(hop) = ensure_masters(&ssh, route).await {
        let Some(wait) = wait else {
            return Ok(Err(msg!("run.unreachable", hop = hop.label())));
        };
        if let Err(why) = signed_in_by_user(route, &hop, wait).await {
            return Ok(Err(why));
        }
        // The tab made the shared connections; they are what is used now.
        if let Err(hop) = ensure_masters(&ssh, route).await {
            return Ok(Err(msg!("run.unreachable", hop = hop.label())));
        }
    }
    Ok(Ok(ssh))
}

/// The process that runs `words` on `target`, not yet started. Err holds
/// what to tell the user when the target cannot be reached without them.
pub async fn prepare(target: &str, words: &[String], wait: Option<WaitAuth<'_>>) -> Result<Result<tokio::process::Command, String>> {
    let route = crate::alias::resolve(target)?;
    let Some(first) = words.first() else { fail!("run.no_command") };
    if route.is_local() {
        let mut cmd = tokio::process::Command::new(first);
        cmd.args(&words[1..]);
        return Ok(Ok(cmd));
    }
    let ssh = match reach(&route, wait.as_ref()).await? {
        Ok(ssh) => ssh,
        Err(why) => return Ok(Err(why)),
    };
    let argv = ssh.exec(&route, &remote_line(words));
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    Ok(Ok(cmd))
}

/// End a command that ran out of time, with whatever it started: it was
/// put in a process group of its own for this.
async fn end(child: &mut tokio::process::Child, grouped: bool) {
    if let (true, Some(pid)) = (grouped, child.id()) {
        unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
    }
    let _ = child.kill().await;
}

type Kept = std::sync::Arc<std::sync::Mutex<(Vec<u8>, bool)>>;

/// Read a stream to its end into a buffer that can be looked at meanwhile,
/// keeping the first `CAPTURE_MAX` bytes.
fn keep(mut from: impl AsyncRead + Unpin + Send + 'static) -> (tokio::task::JoinHandle<()>, Kept) {
    let kept = Kept::default();
    let sink = kept.clone();
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        // Read on even when no more is kept: the command must not stall
        // on a full pipe.
        while let Ok(n) = from.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut k = sink.lock().unwrap();
            let room = CAPTURE_MAX - k.0.len();
            k.0.extend_from_slice(&buf[..n.min(room)]);
            k.1 |= n > room;
        }
    });
    (task, kept)
}

/// Run and keep what it printed.
pub async fn captured(
    target: &str,
    words: &[String],
    stdin: Option<String>,
    timeout: Option<Duration>,
    wait: Option<WaitAuth<'_>>,
) -> Result<Outcome> {
    let mut cmd = match prepare(target, words, wait).await? {
        Ok(cmd) => cmd,
        Err(why) => return Ok(Outcome { exit: EXIT_UNREACHABLE, stderr: why, ..Default::default() }),
    };
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = cmd.spawn().with_context(|| msg!("run.spawn", command = &words[0]))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = pipe.write_all(text.as_bytes()).await;
        });
    }
    let (out_task, out) = keep(child.stdout.take().expect("piped"));
    let (err_task, err) = keep(child.stderr.take().expect("piped"));
    let (exit, timed_out) = match timeout {
        Some(t) => match tokio::time::timeout(t, child.wait()).await {
            Ok(status) => (exit_code(status?), false),
            Err(_) => {
                end(&mut child, true).await;
                (EXIT_TIMEOUT, true)
            }
        },
        None => (exit_code(child.wait().await?), false),
    };
    // After a kill, something the command started may still hold the
    // pipes open: what has arrived a moment later is what there is.
    let readers = async {
        let _ = out_task.await;
        let _ = err_task.await;
    };
    if timed_out {
        let _ = tokio::time::timeout(Duration::from_millis(200), readers).await;
    } else {
        readers.await;
    }
    let take = |k: &Kept| {
        let k = k.lock().unwrap();
        (String::from_utf8_lossy(&k.0).into_owned(), k.1)
    };
    let ((stdout, cut_out), (stderr, cut_err)) = (take(&out), take(&err));
    Ok(Outcome { exit, stdout, stderr, timed_out, truncated: cut_out || cut_err })
}

/// `peermux run`: returns the exit status for this process.
pub async fn cli(server: &str, target: &str, words: &[String], timeout: Option<u64>, wait_auth: bool, json: bool) -> Result<i32> {
    let timeout = timeout.map(Duration::from_secs);
    let wait = wait_auth.then(|| WaitAuth { server, patience: timeout.unwrap_or(AUTH_PATIENCE) });
    if json {
        let outcome = captured(target, words, None, timeout, wait).await?;
        println!("{}", serde_json::to_string(&outcome)?);
        return Ok(outcome.exit);
    }
    let mut cmd = match prepare(target, words, wait).await? {
        Ok(cmd) => cmd,
        Err(why) => {
            eprintln!("peermux: {why}");
            return Ok(EXIT_UNREACHABLE);
        }
    };
    // A group of its own lets a time limit end everything the command
    // started. Not on a terminal: there the command must stay in the
    // foreground to read from it and to get its interrupts.
    let grouped = timeout.is_some() && !std::io::IsTerminal::is_terminal(&std::io::stdin());
    if grouped {
        cmd.process_group(0);
    }
    let mut child = cmd.kill_on_drop(true).spawn().with_context(|| msg!("run.spawn", command = &words[0]))?;
    match timeout {
        Some(t) => match tokio::time::timeout(t, child.wait()).await {
            Ok(status) => Ok(exit_code(status?)),
            Err(_) => {
                end(&mut child, grouped).await;
                eprintln!("peermux: {}", msg!("run.timed_out", seconds = t.as_secs()));
                Ok(EXIT_TIMEOUT)
            }
        },
        None => Ok(exit_code(child.wait().await?)),
    }
}

/// What can be named as a target, for programs.
pub fn targets() -> Result<serde_json::Value> {
    let aliases = crate::alias::Aliases::load(&crate::alias::path()?)?;
    Ok(serde_json::json!({ "aliases": aliases.json(), "hosts": crate::config::ssh_hosts() }))
}

/// `peermux hosts`: what can be named as a target.
pub fn hosts(json: bool) -> Result<()> {
    if json {
        println!("{}", targets()?);
        return Ok(());
    }
    let aliases = crate::alias::Aliases::load(&crate::alias::path()?)?;
    let hosts = crate::config::ssh_hosts();
    for (name, route) in &aliases.0 {
        println!("{}{name}\t{}", crate::alias::MARK, route.label());
    }
    hosts.iter().for_each(|h| println!("{h}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_stay_whole_for_the_remote_shell() {
        let line = |w: &[&str]| remote_line(&w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(line(&["ls", "-la", "/tmp"]), "ls -la /tmp");
        assert_eq!(line(&["ls", "my dir", "it's", ""]), r"ls 'my dir' 'it'\''s' ''");
        assert_eq!(line(&["sh", "-c", "a | b; $(c)"]), "sh -c 'a | b; $(c)'");
        assert_eq!(line(&["echo", "*", "~", "a\nb"]), "echo '*' '~' 'a\nb'");
    }

    #[tokio::test]
    async fn local_commands_are_captured_with_their_status() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let out = captured("local", &words(&["sh", "-c", "echo out; echo err >&2; exit 3"]), None, None, None).await.unwrap();
        assert_eq!(out, Outcome { exit: 3, stdout: "out\n".into(), stderr: "err\n".into(), timed_out: false, truncated: false });
        let out = captured("local", &words(&["cat"]), Some("fed".into()), None, None).await.unwrap();
        assert_eq!((out.exit, out.stdout.as_str()), (0, "fed"));
        let out = captured("local", &words(&["sh", "-c", "echo early; sleep 30"]), None, Some(Duration::from_millis(300)), None).await.unwrap();
        assert_eq!((out.exit, out.timed_out, out.stdout.as_str()), (EXIT_TIMEOUT, true, "early\n"));
        // More than is kept: the command still ends, and it is said.
        let out = captured("local", &words(&["sh", "-c", "head -c 1200000 /dev/zero | tr '\\0' x"]), None, None, None).await.unwrap();
        assert_eq!((out.exit, out.stdout.len(), out.truncated), (0, CAPTURE_MAX, true));
        assert!(captured("local", &[], None, None, None).await.is_err());
        assert!(captured("local", &words(&["/nonexistent/program"]), None, None, None).await.is_err());
        assert!(captured("a;b", &words(&["true"]), None, None, None).await.is_err());
    }
}
