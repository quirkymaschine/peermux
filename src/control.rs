//! What a program that is not the attached terminal can ask of the server:
//! list everything, open a tab without attaching, and type into, read,
//! wait for and close the panes it opened.

use crate::client::connect;
use crate::proto::*;
use crate::server::socket_path;
use anyhow::Result;
use std::time::{Duration, Instant};

/// One request, one answer. `start` brings a server up if there is none.
async fn ask(name: &str, start: bool, msg: C2S) -> Result<S2C> {
    let mut s = connect(&socket_path(name)?, start.then_some(name)).await?;
    write_frame(&mut s, &msg).await?;
    // A server from before these requests existed hangs up on them.
    match read_frame::<_, S2C>(&mut s).await {
        Ok(Some(answer)) => Ok(answer),
        _ => fail!("client.old_server"),
    }
}

/// `%12`, as `open --detached` prints it, or just the number.
pub fn parse_pane(s: &str) -> Result<PaneId> {
    let digits = s.strip_prefix('%').unwrap_or(s);
    match digits.parse() {
        Ok(id) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => Ok(id),
        _ => fail!("control.bad_pane", value = s),
    }
}

pub async fn tree(name: &str) -> Result<Vec<TreeSession>> {
    match ask(name, false, C2S::Tree { proto: PROTO_VERSION }).await? {
        S2C::Tree(sessions) => Ok(sessions),
        _ => fail!("client.unexpected_answer"),
    }
}

pub async fn open_detached(name: &str, target: &str, session: Option<String>) -> Result<Opened> {
    match ask(name, true, C2S::OpenDetached { proto: PROTO_VERSION, target: target.into(), session }).await? {
        S2C::Opened(Ok(opened)) => Ok(opened),
        S2C::Opened(Err(e)) => anyhow::bail!("{e}"),
        _ => fail!("client.unexpected_answer"),
    }
}

/// Ask the server to put a route in front of the user to sign in to.
pub async fn open_for_auth(name: &str, route: &crate::route::Route) -> Result<Opened> {
    match ask(name, false, C2S::Auth { proto: PROTO_VERSION, target: route.0.join(">") }).await? {
        S2C::Opened(Ok(opened)) => Ok(opened),
        S2C::Opened(Err(e)) => anyhow::bail!("{e}"),
        _ => fail!("client.unexpected_answer"),
    }
}

/// Put a line on the bar of whoever is attached, if a server is running.
pub async fn notice(name: &str, text: String) -> Result<()> {
    ask(name, false, C2S::Notice { proto: PROTO_VERSION, text }).await.map(|_| ())
}

/// The state of a pane, whoever it belongs to; None when it is gone.
pub async fn pane_state(name: &str, pane: PaneId) -> Result<Option<String>> {
    Ok(tree(name).await?.into_iter().flat_map(|s| s.windows).flat_map(|w| w.panes).find(|p| p.id == pane).map(|p| p.state))
}

async fn control(name: &str, pane: PaneId, op: ControlOp) -> Result<ControlOut> {
    match ask(name, false, C2S::Control { proto: PROTO_VERSION, pane, op }).await? {
        S2C::Controlled(Ok(out)) => Ok(out),
        S2C::Controlled(Err(e)) => anyhow::bail!("{e}"),
        _ => fail!("client.unexpected_answer"),
    }
}

/// The bytes for the words of `send-keys`.
pub fn key_bytes(words: &[String], literal: bool) -> Vec<u8> {
    words.iter().flat_map(|w| if literal { w.as_bytes().to_vec() } else { crate::keys::send_key_bytes(w) }).collect()
}

pub async fn send_keys(name: &str, pane: PaneId, words: &[String], literal: bool) -> Result<()> {
    control(name, pane, ControlOp::Keys(key_bytes(words, literal))).await.map(|_| ())
}

pub async fn capture(name: &str, pane: PaneId, history: u32) -> Result<Captured> {
    match control(name, pane, ControlOp::Capture { history }).await? {
        ControlOut::Screen(c) => Ok(c),
        _ => fail!("client.unexpected_answer"),
    }
}

pub async fn kill(name: &str, pane: PaneId) -> Result<()> {
    control(name, pane, ControlOp::Kill).await.map(|_| ())
}

/// What `wait-for` waits for.
#[derive(Debug, PartialEq)]
pub enum Until {
    /// The screen shows this text.
    Text(String),
    /// Nothing has been printed for this long.
    Quiet(Duration),
    /// The pane is in this state.
    State(String),
}

pub const STATES: [&str; 6] = ["connecting", "local", "ssh", "agent", "reconnecting", "dead"];

impl Until {
    pub fn from(text: Option<String>, quiet_ms: Option<u64>, state: Option<String>) -> Result<Until> {
        match (text, quiet_ms, state) {
            (Some(t), None, None) if !t.is_empty() => Ok(Until::Text(t)),
            (None, Some(ms), None) => Ok(Until::Quiet(Duration::from_millis(ms))),
            (None, None, Some(s)) if STATES.contains(&s.as_str()) => Ok(Until::State(s)),
            (None, None, Some(s)) => fail!("control.bad_state", value = s),
            _ => fail!("control.wait_for_what"),
        }
    }
}

/// Look at the pane until what is waited for is there: the last look, and
/// whether it was. An error if the pane is gone or not this program's.
pub async fn wait_for(name: &str, pane: PaneId, until: &Until, timeout: Duration) -> Result<(Captured, bool)> {
    let begun = Instant::now();
    let mut seen: Option<(u64, Instant)> = None;
    loop {
        let now = capture(name, pane, 0).await?;
        let met = match until {
            Until::Text(t) => now.text.contains(t.as_str()),
            Until::State(s) => now.state == *s,
            Until::Quiet(q) => match seen {
                Some((bytes, since)) if bytes == now.output_bytes => since.elapsed() >= *q,
                _ => {
                    seen = Some((now.output_bytes, Instant::now()));
                    q.is_zero()
                }
            },
        };
        if met || begun.elapsed() >= timeout {
            return Ok((now, met));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---- the commands -------------------------------------------------------

pub async fn cli_tree(name: &str) -> Result<()> {
    println!("{}", serde_json::json!({ "sessions": tree(name).await? }));
    Ok(())
}

pub async fn cli_open(name: &str, target: &str, session: Option<String>, json: bool) -> Result<()> {
    let opened = open_detached(name, target, session).await?;
    if json {
        println!("{}", serde_json::to_string(&opened)?);
    } else {
        println!("%{}", opened.pane);
    }
    Ok(())
}

pub async fn cli_keys(name: &str, pane: &str, words: &[String], literal: bool) -> Result<()> {
    send_keys(name, parse_pane(pane)?, words, literal).await
}

pub async fn cli_capture(name: &str, pane: &str, history: u32, json: bool) -> Result<()> {
    let shown = capture(name, parse_pane(pane)?, history).await?;
    if json {
        println!("{}", serde_json::to_string(&shown)?);
    } else {
        println!("{}", shown.text);
    }
    Ok(())
}

pub async fn cli_kill(name: &str, pane: &str) -> Result<()> {
    kill(name, parse_pane(pane)?).await
}

/// Name the tab a pane is in; an empty name is the tab's own again.
pub async fn rename(name: &str, pane: PaneId, to: String) -> Result<()> {
    control(name, pane, ControlOp::Rename(to)).await.map(|_| ())
}

/// `peermux rename-tab`: the pane given, or the one this runs in.
pub async fn cli_rename(name: &str, pane: Option<String>, to: String) -> Result<()> {
    let pane = match pane.or_else(|| std::env::var("PEERMUX_PANE").ok()) {
        Some(p) => parse_pane(&p).or_else(|e| p.parse::<PaneId>().map_err(|_| e))?,
        None => fail!("control.which_pane"),
    };
    rename(name, pane, to).await
}

/// `peermux record`: start writing down what a pane prints, or stop; the
/// pane given, or the one this runs in. Prints the file.
pub async fn cli_record(name: &str, pane: Option<String>, text: bool, stop: bool, file: Option<String>) -> Result<()> {
    let pane = match pane.or_else(|| std::env::var("PEERMUX_PANE").ok()) {
        Some(p) => parse_pane(&p)?,
        None => fail!("record.which_pane"),
    };
    let op = if stop { ControlOp::RecordStop } else { ControlOp::Record { text, file: file.map(|f| crate::client::full_path(&f)) } };
    match control(name, pane, op).await? {
        ControlOut::File(path) => println!("{path}"),
        _ => fail!("client.unexpected_answer"),
    }
    Ok(())
}

/// `peermux layout`: the layouts there are; or one of them opened as a
/// new session, which is then attached to.
pub async fn cli_layout(name: &str, layout: Option<String>, nest: bool) -> Result<()> {
    let Some(layout) = layout else {
        for l in crate::layouts::list() {
            println!("{l}");
        }
        return Ok(());
    };
    crate::layouts::check_name(&layout)?;
    // Not a session that nobody then looks at.
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        fail!("client.needs_terminal");
    }
    let session = match ask(name, true, C2S::Layout { proto: PROTO_VERSION, name: layout }).await? {
        S2C::OpenResult(Ok(session)) => session,
        S2C::OpenResult(Err(e)) => anyhow::bail!("{e}"),
        _ => fail!("client.unexpected_answer"),
    };
    crate::client::attach(name, nest, SessionReq::Named(session)).await
}

/// `peermux wait-for`: returns the exit status for this process.
pub async fn cli_wait(name: &str, pane: &str, text: Option<String>, quiet: Option<u64>, state: Option<String>, timeout: u64) -> Result<i32> {
    let until = Until::from(text, quiet, state)?;
    let (_, met) = wait_for(name, parse_pane(pane)?, &until, Duration::from_secs(timeout)).await?;
    if !met {
        eprintln!("peermux: {}", msg!("run.timed_out", seconds = timeout));
    }
    Ok(if met { 0 } else { crate::run::EXIT_TIMEOUT })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_ids() {
        assert_eq!(parse_pane("%12").unwrap(), 12);
        assert_eq!(parse_pane("7").unwrap(), 7);
        for bad in ["", "%", "%-1", "+3", "%1x", "x", "%%1", " 1"] {
            assert!(parse_pane(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn keys_and_text() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(key_bytes(&words(&["echo hi", "Enter"]), false), b"echo hi\r");
        assert_eq!(key_bytes(&words(&["echo hi", "Enter"]), true), b"echo hiEnter");
        assert_eq!(key_bytes(&words(&["C-c", "q"]), false), b"\x03q");
    }

    #[test]
    fn what_to_wait_for() {
        assert_eq!(Until::from(Some("x".into()), None, None).unwrap(), Until::Text("x".into()));
        assert_eq!(Until::from(None, Some(250), None).unwrap(), Until::Quiet(Duration::from_millis(250)));
        assert_eq!(Until::from(None, None, Some("ssh".into())).unwrap(), Until::State("ssh".into()));
        assert!(Until::from(None, None, Some("up".into())).is_err());
        assert!(Until::from(None, None, None).is_err());
        assert!(Until::from(Some("x".into()), Some(1), None).is_err());
        assert!(Until::from(Some(String::new()), None, None).is_err());
    }
}
