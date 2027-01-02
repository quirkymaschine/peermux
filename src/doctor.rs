//! `peermux doctor`: how this installation is, and for what is wrong, what
//! to do about it.

use crate::proto::*;
use anyhow::Result;
use std::os::unix::fs::MetadataExt;
use tokio::net::UnixStream;

#[derive(Clone, Copy, PartialEq)]
enum Is {
    Ok,
    /// Worth knowing; nothing has to be done.
    Note,
    Wrong,
}

struct Check {
    name: &'static str,
    is: Is,
    text: String,
    /// What to do about it.
    advice: Option<String>,
}

fn check(name: &'static str, is: Is, text: String, advice: Option<String>) -> Check {
    Check { name, is, text, advice }
}

/// The server's own account of itself, if one is running and knows how to
/// give it. `Err(true)`: one is running, and is from before it did.
async fn ask(name: &str) -> Result<serde_json::Value, bool> {
    let path = crate::server::socket_path(name).map_err(|_| false)?;
    let mut s = UnixStream::connect(&path).await.map_err(|_| false)?;
    write_frame(&mut s, &C2S::Doctor { proto: PROTO_VERSION }).await.map_err(|_| true)?;
    // A server that does not know the question says nothing.
    match tokio::time::timeout(std::time::Duration::from_secs(3), read_frame::<_, S2C>(&mut s)).await {
        Ok(Ok(Some(S2C::Doctor(text)))) => serde_json::from_str(&text).map_err(|_| true),
        _ => Err(true),
    }
}

/// What a running server says of itself, as checks.
fn of_server(said: &serde_json::Value, ours_config: Option<String>, out: &mut Vec<Check>) {
    let ours = env!("CARGO_PKG_VERSION");
    let version = said["version"].as_str().unwrap_or("?");
    let level = said["level"].as_u64().unwrap_or(0);
    let (sessions, panes, clients) =
        (said["sessions"].as_u64().unwrap_or(0), said["panes"].as_u64().unwrap_or(0), said["clients"].as_u64().unwrap_or(0));
    let text =
        msg!("doctor.server", version = version, pid = said["pid"].as_u64().unwrap_or(0), sessions = sessions, panes = panes, clients = clients);
    if version != ours || level != u64::from(SERVER_LEVEL) {
        out.push(check("server", Is::Wrong, text, Some(msg!("doctor.server_other", ours = ours))));
    } else {
        out.push(check("server", Is::Ok, text, None));
    }
    // Said once: only if the server reads another file than this program.
    if let Some(e) = said["config_error"].as_str().filter(|_| said["config"].as_str().map(str::to_string) != ours_config) {
        let path = said["config"].as_str().unwrap_or("?");
        out.push(check("server-config", Is::Wrong, msg!("doctor.config_bad", path = path, reason = e), Some(msg!("doctor.config_fix"))));
    }
    if said["held"].as_bool() == Some(false) {
        out.push(check("holder", Is::Wrong, msg!("doctor.not_held"), Some(msg!("doctor.not_held_fix"))));
    }
    for link in said["links"].as_array().into_iter().flatten() {
        let route = link["route"].as_str().unwrap_or("?");
        let up = link["up"].as_bool().unwrap_or(false);
        match (link["agent"].as_bool().unwrap_or(false), up) {
            (true, true) => out.push(check("host", Is::Ok, msg!("doctor.host_agent", host = route), None)),
            (false, true) => {
                out.push(check("host", Is::Note, msg!("doctor.host_plain", host = route), Some(msg!("doctor.host_plain_fix", host = route))))
            }
            (_, false) => out.push(check("host", Is::Note, msg!("doctor.host_down", host = route), None)),
        }
    }
    for rec in said["recordings"].as_array().into_iter().flatten() {
        let text = msg!("doctor.recording", pane = rec["pane"].as_u64().unwrap_or(0), path = rec["file"].as_str().unwrap_or("?"));
        out.push(check("recording", Is::Note, text, None));
    }
}

/// What holds panes here: the holders of local panes and the agents for
/// other machines' servers, by the sockets in the folder for them.
async fn holders(dir: &std::path::Path, out: &mut Vec<Check>) {
    let mut names: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
    names.sort();
    for file in names {
        let Some(stem) = file.strip_suffix(".sock") else { continue };
        let (kind, now) = match stem.split_once('-') {
            Some(("hold", v)) => ("holder", v == HOLD_VERSION.to_string()),
            Some(("agent", v)) => ("agent", v == PROTO_VERSION.to_string()),
            _ => continue,
        };
        let alive = UnixStream::connect(dir.join(&file)).await.is_ok();
        let pid = std::fs::read_to_string(dir.join(format!("{stem}.pid"))).unwrap_or_default().trim().to_string();
        let pid = if pid.chars().all(|c| c.is_ascii_digit()) && !pid.is_empty() { pid } else { "?".to_string() };
        let what = if kind == "holder" { msg!("doctor.holder", file = &file, pid = &pid) } else { msg!("doctor.agent", file = &file, pid = &pid) };
        match (alive, now) {
            (true, true) => out.push(check(kind, Is::Ok, what, None)),
            (true, false) => out.push(check(kind, Is::Note, what, Some(msg!("doctor.holder_old")))),
            (false, _) => out.push(check(kind, Is::Note, msg!("doctor.holder_gone", file = &file), None)),
        }
    }
}

/// Every check, in the order they are said.
async fn checks(name: &str) -> Vec<Check> {
    let mut out = Vec::new();
    let exe = crate::util::this_exe().map(|p| p.display().to_string()).unwrap_or_default();
    out.push(check("program", Is::Ok, msg!("doctor.program", version = env!("CARGO_PKG_VERSION"), path = exe), None));

    // The settings, as this program would read them.
    match crate::config::usual_path() {
        None => out.push(check("config", Is::Wrong, msg!("config.nowhere"), None)),
        Some(path) if !path.exists() => out.push(check("config", Is::Ok, msg!("doctor.config_none", path = path.display()), None)),
        Some(path) => match crate::config::Config::load() {
            Ok(_) => out.push(check("config", Is::Ok, msg!("doctor.config_ok", path = path.display()), None)),
            Err(e) => {
                let text = msg!("doctor.config_bad", path = path.display(), reason = format!("{e:#}"));
                out.push(check("config", Is::Wrong, text, Some(msg!("doctor.config_fix"))));
            }
        },
    }

    // The folder of the sockets: the user's alone.
    let runtime = match crate::config::runtime_dir() {
        Ok(dir) => {
            let mode = std::fs::metadata(&dir).map(|m| m.mode() & 0o777).unwrap_or(0);
            out.push(check("runtime", Is::Ok, msg!("doctor.runtime_ok", path = dir.display(), mode = format!("{mode:o}")), None));
            Some(dir)
        }
        Err(e) => {
            out.push(check("runtime", Is::Wrong, format!("{e:#}"), Some(msg!("doctor.runtime_fix"))));
            None
        }
    };

    // What is written down for the next server.
    match crate::config::state_dir() {
        Ok(dir) => {
            let file = dir.join(format!("{name}.json"));
            match std::fs::read_to_string(&file) {
                Ok(text) if serde_json::from_str::<serde_json::Value>(&text).is_ok() => {
                    out.push(check("state", Is::Ok, msg!("doctor.state_ok", path = file.display()), None))
                }
                Ok(_) => out.push(check("state", Is::Wrong, msg!("doctor.state_bad", path = file.display()), Some(msg!("doctor.state_fix")))),
                Err(_) => out.push(check("state", Is::Ok, msg!("doctor.state_none", path = dir.display()), None)),
            }
        }
        Err(e) => out.push(check("state", Is::Wrong, format!("{e:#}"), None)),
    }

    match ask(name).await {
        Ok(said) => of_server(&said, crate::config::usual_path().map(|p| p.to_string_lossy().into_owned()), &mut out),
        Err(true) => {
            out.push(check("server", Is::Wrong, msg!("doctor.server_old"), Some(msg!("doctor.server_other", ours = env!("CARGO_PKG_VERSION")))))
        }
        Err(false) => out.push(check("server", Is::Ok, msg!("doctor.server_none"), None)),
    }
    if let Some(dir) = runtime {
        holders(&dir, &mut out).await;
    }
    out
}

/// Prints it; the exit status says whether something is wrong.
pub async fn cli(name: &str, json: bool) -> Result<i32> {
    let all = checks(name).await;
    let wrong = all.iter().filter(|c| c.is == Is::Wrong).count();
    if json {
        let list: Vec<serde_json::Value> = all
            .iter()
            .map(|c| {
                let status = match c.is {
                    Is::Ok => "ok",
                    Is::Note => "note",
                    Is::Wrong => "problem",
                };
                serde_json::json!({ "check": c.name, "status": status, "text": c.text, "advice": c.advice })
            })
            .collect();
        println!("{}", serde_json::json!({ "problems": wrong, "checks": list }));
    } else {
        for c in &all {
            let mark = match c.is {
                Is::Ok => "ok  ",
                Is::Note => "note",
                Is::Wrong => "!!  ",
            };
            println!("{mark}  {}", c.text);
            if let Some(advice) = &c.advice {
                println!("      {advice}");
            }
        }
        println!("{}", msg!("doctor.summary", count = wrong));
    }
    Ok(if wrong == 0 { 0 } else { 1 })
}
