use anyhow::{Context, Result};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Start this binary again as a background process in its own session, so it
/// outlives the terminal (and the ssh connection) that started it.
pub fn spawn_detached(args: &[&str], log: Option<&Path>) -> Result<()> {
    let exe = std::env::current_exe().context("finding the peermux binary")?;
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null());
    match log.and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
    }) {
        Some(f) => {
            cmd.stdout(f.try_clone()?).stderr(f);
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().context("starting the background process")?;
    Ok(())
}
