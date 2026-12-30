//! How peermux invokes the system ssh. All options are passed on the command
//! line; the user's ssh configuration is honoured by ssh and never touched.

use crate::config::Config;
use crate::route::Route;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Runs the remote peermux as an agent, wherever it is installed. `$@` is the
/// agent's flags.
const REMOTE_AGENT: &str = r#"sh -c 'for p in peermux "$HOME/.local/bin/peermux" "$HOME/.cargo/bin/peermux"; do if command -v "$p" >/dev/null 2>&1; then exec "$p" agent "$@"; fi; done; exit 127' peermux"#;

#[derive(Clone)]
pub struct Ssh {
    pub command: String,
    pub runtime: PathBuf,
    pub persist: String,
}

impl Ssh {
    pub fn new(cfg: &Config, runtime: &Path) -> Self {
        Ssh {
            command: cfg.ssh.command.clone(),
            runtime: runtime.to_path_buf(),
            persist: cfg.ssh.control_persist.clone(),
        }
    }

    fn argv(&self, mut args: Vec<String>) -> Vec<String> {
        args.insert(0, self.command.clone());
        args
    }

    /// Is the shared connection for this route up?
    pub fn check(&self, r: &Route) -> Vec<String> {
        self.argv(r.ssh_args(&self.runtime, &["-O", "check"]))
    }

    /// Close the shared connection.
    pub fn exit(&self, r: &Route) -> Vec<String> {
        self.argv(r.ssh_args(&self.runtime, &["-O", "exit"]))
    }

    /// Bring up the shared connection and return once authenticated. Run on a
    /// terminal unless `batch`, so ssh can ask for passwords and host keys.
    pub fn master(&self, r: &Route, batch: bool) -> Vec<String> {
        let persist = format!("ControlPersist={}", self.persist);
        let mut extra = vec!["-o", "ControlMaster=auto", "-o", &persist, "-fN"];
        if batch {
            extra.extend(["-o", "BatchMode=yes"]);
        }
        self.argv(r.ssh_args(&self.runtime, &extra))
    }

    /// An interactive login shell over the shared connection.
    pub fn shell(&self, r: &Route) -> Vec<String> {
        self.argv(r.ssh_args(&self.runtime, &["-o", "ControlMaster=no", "-tt"]))
    }

    /// A non-interactive remote command over the shared connection.
    pub fn exec(&self, r: &Route, remote: &str) -> Vec<String> {
        let mut a = r.ssh_args(
            &self.runtime,
            &["-o", "ControlMaster=no", "-o", "BatchMode=yes", "-T"],
        );
        a.push(remote.to_string());
        self.argv(a)
    }

    pub fn agent(&self, r: &Route, flag: &str) -> Vec<String> {
        self.exec(r, &format!("{REMOTE_AGENT} {flag}"))
    }
}

/// Run to completion without a terminal; None on timeout or spawn failure.
pub async fn run_quiet(argv: &[String], timeout: Duration) -> Option<(bool, String)> {
    let child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_shapes() {
        let s = Ssh {
            command: "ssh".into(),
            runtime: "/tmp/pm".into(),
            persist: "10m".into(),
        };
        let r = Route::parse("bastion>db").unwrap();
        let cp = format!("ControlPath={}", r.control_path(Path::new("/tmp/pm")));
        assert_eq!(
            s.check(&r),
            ["ssh", "-o", &cp, "-J", "bastion", "-O", "check", "--", "db"]
        );
        assert_eq!(
            s.master(&r, false),
            [
                "ssh",
                "-o",
                &cp,
                "-J",
                "bastion",
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPersist=10m",
                "-fN",
                "--",
                "db"
            ]
        );
        assert!(s.master(&r, true).contains(&"BatchMode=yes".to_string()));
        assert_eq!(
            s.shell(&r),
            [
                "ssh",
                "-o",
                &cp,
                "-J",
                "bastion",
                "-o",
                "ControlMaster=no",
                "-tt",
                "--",
                "db"
            ]
        );
        let a = s.agent(&r, "--probe");
        assert!(a.last().unwrap().ends_with("peermux --probe"));
        assert_eq!(a[a.len() - 2], "db");
    }
}
