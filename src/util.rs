use anyhow::{Context, Result};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Start this binary again as a background process in its own session, so it
/// outlives the terminal (and the ssh connection) that started it.
/// This program's file. Where it was replaced while this process ran (an
/// upgrade), Linux names the old one as deleted: the new one at that path
/// is meant.
pub fn this_exe() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe().context(msg!("util.find_binary"))?;
    Ok(match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(path) => path.into(),
        None => exe,
    })
}

pub fn spawn_detached(args: &[&str], log: Option<&Path>) -> Result<()> {
    let exe = this_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null());
    match log.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(p).ok()) {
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
    cmd.spawn().context(msg!("util.spawn"))?;
    Ok(())
}
