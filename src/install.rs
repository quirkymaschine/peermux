//! `peermux install <target>`: put a peermux binary on a host, so that host's
//! panes are held by an agent and survive disconnects. Only ever run by hand.

use crate::config::{Config, runtime_dir};
use crate::route::Route;
use crate::ssh::Ssh;
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::process::Stdio;

fn local_platform() -> (String, String) {
    let os = match std::env::consts::OS {
        "macos" => "Darwin",
        "linux" => "Linux",
        o => o,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        a => a,
    };
    (os.to_string(), arch.to_string())
}

fn norm_arch(a: &str) -> &str {
    match a {
        "aarch64" => "arm64",
        "amd64" => "x86_64",
        a => a,
    }
}

pub async fn install(target: &str, binary: Option<PathBuf>) -> Result<()> {
    let route = Route::parse(target)?;
    if route.is_local() {
        bail!("install needs a remote target");
    }
    let cfg = Config::load()?;
    let ssh = Ssh::new(&cfg, &runtime_dir()?);
    // Interactive on purpose: ssh may need to ask for a password here.
    let base = |extra: &[&str], remote: &str| {
        let mut a = route.ssh_args(&ssh.runtime, extra);
        a.push(remote.to_string());
        a
    };
    let persist = format!("ControlPersist={}", ssh.persist);
    let shared = ["-o", "ControlMaster=auto", "-o", persist.as_str()];

    let out = tokio::process::Command::new(&ssh.command)
        .args(base(&shared, "uname -sm"))
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .await
        .context("running ssh")?;
    if !out.status.success() {
        bail!("could not reach {}", route.label());
    }
    let uname = String::from_utf8_lossy(&out.stdout);
    let mut parts = uname.split_whitespace();
    let (ros, rarch) = (
        parts.next().unwrap_or(""),
        norm_arch(parts.next().unwrap_or("")),
    );
    let (los, larch) = local_platform();

    let binary = match binary {
        Some(b) => b,
        None if ros == los && rarch == larch => std::env::current_exe()?,
        None => bail!(
            "{} is {ros} {rarch} and this binary is {los} {larch}: build peermux for that platform and pass it with --binary",
            route.label()
        ),
    };
    let file =
        std::fs::File::open(&binary).with_context(|| format!("opening {}", binary.display()))?;
    let remote = r#"set -e; mkdir -p "$HOME/.local/bin"; cat > "$HOME/.local/bin/peermux.new"; chmod 755 "$HOME/.local/bin/peermux.new"; mv "$HOME/.local/bin/peermux.new" "$HOME/.local/bin/peermux"; "$HOME/.local/bin/peermux" agent --probe"#;
    let out = tokio::process::Command::new(&ssh.command)
        .args(base(&shared, &format!("sh -c '{remote}'")))
        .stdin(Stdio::from(file))
        .stderr(Stdio::inherit())
        .output()
        .await?;
    let answer = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !answer.starts_with("peermux-agent ") {
        bail!(
            "the copy to {} failed or the binary does not run there",
            route.label()
        );
    }
    println!(
        "installed ~/.local/bin/peermux on {} ({})",
        route.label(),
        answer.trim()
    );
    println!(
        "panes opened there from now on are held by the agent; restart the peermux server to re-check hosts it already knows"
    );
    Ok(())
}
