//! How peermux invokes the system ssh. All options are passed on the command
//! line; the user's ssh configuration is honoured by ssh and never touched.

use crate::config::Config;
use crate::route::Route;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Runs the remote peermux as an agent, wherever it is installed. `$@` is the
/// agent's flags. `exec` twice, so the agent is the process ssh started and
/// not the grandchild of a login shell that waits for it (dash does not
/// replace itself for a last command; bash and zsh do).
const REMOTE_AGENT: &str = r#"exec sh -c 'for p in peermux "$HOME/.local/bin/peermux" "$HOME/.cargo/bin/peermux"; do if command -v "$p" >/dev/null 2>&1; then exec "$p" agent "$@"; fi; done; exit 127' peermux"#;

#[derive(Clone)]
pub struct Ssh {
    pub command: String,
    pub runtime: PathBuf,
    pub persist: String,
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./:=@,+".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

impl Ssh {
    pub fn new(cfg: &Config, runtime: &Path) -> Self {
        Ssh { command: cfg.ssh.command.clone(), runtime: runtime.to_path_buf(), persist: cfg.ssh.control_persist.clone() }
    }

    /// Options every invocation for this route carries: its own shared
    /// connection, and, behind a bastion, a proxy that goes through the
    /// bastion's shared connection. Each hop is authenticated once and then
    /// reused by everything behind it.
    fn options(&self, r: &Route) -> Vec<String> {
        // ssh expands % in these values.
        let mut a = vec!["-o".to_string(), format!("ControlPath={}", r.control_path(&self.runtime).replace('%', "%%"))];
        if let Some(port) = r.destination().1 {
            a.extend(["-p".to_string(), port.to_string()]);
        }
        if r.0.len() > 1 {
            let parent = r.parent();
            // ssh expands % in the whole command, then a shell reads it.
            let mut proxy: Vec<String> = vec![shell_quote(&self.command.replace('%', "%%"))];
            // One more level of % expansion applies to what is embedded.
            proxy.extend(self.options(&parent).iter().map(|o| shell_quote(&o.replace('%', "%%"))));
            proxy.extend(["-o", "ControlMaster=no", "-W", "'[%h]:%p'", "--"].map(String::from));
            proxy.push(shell_quote(&parent.destination().0.replace('%', "%%")));
            a.push("-o".into());
            a.push(format!("ProxyCommand={}", proxy.join(" ")));
        }
        a
    }

    /// `ssh [options…] extra… -- destination [remote command]`
    pub fn argv(&self, r: &Route, extra: &[&str], remote: Option<&str>) -> Vec<String> {
        let mut a = vec![self.command.clone()];
        a.extend(self.options(r));
        a.extend(extra.iter().map(|s| s.to_string()));
        a.push("--".into());
        a.push(r.destination().0);
        a.extend(remote.map(str::to_string));
        a
    }

    /// Is the shared connection for this route up?
    pub fn check(&self, r: &Route) -> Vec<String> {
        self.argv(r, &["-O", "check"], None)
    }

    /// Close the shared connection.
    pub fn exit(&self, r: &Route) -> Vec<String> {
        self.argv(r, &["-O", "exit"], None)
    }

    /// Bring up the shared connection and return once authenticated. Run on a
    /// terminal unless `batch`, so ssh can ask for passwords and host keys.
    pub fn master(&self, r: &Route, batch: bool) -> Vec<String> {
        let persist = format!("ControlPersist={}", self.persist);
        let mut extra = vec!["-o", "ControlMaster=auto", "-o", &persist, "-fN"];
        if batch {
            extra.extend(["-o", "BatchMode=yes"]);
        }
        self.argv(r, &extra, None)
    }

    /// An interactive login shell over the shared connection.
    pub fn shell(&self, r: &Route) -> Vec<String> {
        self.argv(r, &["-o", "ControlMaster=no", "-tt"], None)
    }

    /// A non-interactive remote command over the shared connection.
    pub fn exec(&self, r: &Route, remote: &str) -> Vec<String> {
        self.argv(r, &["-o", "ControlMaster=no", "-o", "BatchMode=yes", "-T"], Some(remote))
    }

    pub fn agent(&self, r: &Route, flag: &str) -> Vec<String> {
        self.exec(r, &format!("{REMOTE_AGENT} {flag}"))
    }
}

/// Bring up the shared connection of each hop of a route, nearest first,
/// without a terminal: nothing can be asked, so a hop that wants a
/// password or a host-key answer fails. Err is the hop that could not be
/// reached.
pub async fn ensure_masters(ssh: &Ssh, route: &Route) -> Result<(), Route> {
    for hop in route.prefixes() {
        let up = run_quiet(&ssh.check(&hop), Duration::from_secs(5)).await.is_some_and(|(ok, _)| ok)
            || run_quiet(&ssh.master(&hop, true), Duration::from_secs(20)).await.is_some_and(|(ok, _)| ok);
        if !up {
            return Err(hop);
        }
    }
    Ok(())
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
    let out = tokio::time::timeout(timeout, child.wait_with_output()).await.ok()?.ok()?;
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh() -> Ssh {
        Ssh { command: "ssh".into(), runtime: "/tmp/pm".into(), persist: "10m".into() }
    }

    #[test]
    fn argv_shapes() {
        let s = ssh();
        let r = Route::parse("db").unwrap();
        let cp = format!("ControlPath={}", r.control_path(Path::new("/tmp/pm")));
        assert_eq!(s.check(&r), ["ssh", "-o", &cp, "-O", "check", "--", "db"]);
        assert_eq!(s.master(&r, false), ["ssh", "-o", &cp, "-o", "ControlMaster=auto", "-o", "ControlPersist=10m", "-fN", "--", "db"]);
        assert!(s.master(&r, true).contains(&"BatchMode=yes".to_string()));
        assert_eq!(s.shell(&r), ["ssh", "-o", &cp, "-o", "ControlMaster=no", "-tt", "--", "db"]);
        let a = s.agent(&r, "--probe");
        assert!(a.last().unwrap().ends_with("peermux --probe"));
        assert_eq!(a[a.len() - 2], "db");
        let with_port = s.shell(&Route::parse("me@h:2222").unwrap());
        assert_eq!(with_port[3..], ["-p", "2222", "-o", "ControlMaster=no", "-tt", "--", "me@h"]);
        // An IPv6 address goes as it is, never as a URI.
        assert_eq!(
            s.shell(&Route::parse("u@[fe80::1%en0]:2200").unwrap())[3..],
            ["-p", "2200", "-o", "ControlMaster=no", "-tt", "--", "u@fe80::1%en0"]
        );
    }

    #[test]
    fn a_hop_goes_through_its_parents_shared_connection() {
        let s = ssh();
        let rt = Path::new("/tmp/pm");
        let (a, ab, abc) = (Route::parse("a").unwrap(), Route::parse("a>b").unwrap(), Route::parse("a>b>c").unwrap());
        let cp = |r: &Route| format!("ControlPath={}", r.control_path(rt));
        let proxy_b = format!("ProxyCommand=ssh -o {} -o ControlMaster=no -W '[%h]:%p' -- a", cp(&a));
        assert_eq!(s.shell(&ab), ["ssh", "-o", &cp(&ab), "-o", &proxy_b, "-o", "ControlMaster=no", "-tt", "--", "b"]);
        // Two levels: the inner proxy is quoted, and its % doubled so that
        // only the innermost ssh expands them.
        let inner = format!("ProxyCommand=ssh -o {} -o ControlMaster=no -W '[%%h]:%%p' -- a", cp(&a)).replace('\'', r"'\''");
        let proxy_c = format!("ProxyCommand=ssh -o {} -o '{}' -o ControlMaster=no -W '[%h]:%p' -- b", cp(&ab), inner);
        assert_eq!(s.shell(&abc)[4], proxy_c);
        // Nothing a shell reads as a pattern, and no % for ssh to expand,
        // comes from a host's name.
        let odd = Route::parse("u@[fe80::1%en0]:2200>b").unwrap();
        assert!(s.shell(&odd)[4].ends_with("-p 2200 -o ControlMaster=no -W '[%h]:%p' -- 'u@fe80::1%%en0'"), "{}", s.shell(&odd)[4]);
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("/usr/bin/ssh"), "/usr/bin/ssh");
        assert_eq!(shell_quote("[a]"), "'[a]'");
        assert_eq!(shell_quote("50%"), "'50%'");
        assert_eq!(shell_quote(""), "''");
    }
}
