//! `peermux install <target>`: put a peermux binary on a host, so that host's
//! panes are held by an agent and survive disconnects. Only ever run by hand.

use crate::config::{Config, runtime_dir};
use crate::route::Route;
use crate::ssh::Ssh;
use anyhow::{Context, Result};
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

/// What `uname` may say and still be used in a file name.
fn platform_word(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn norm_arch(a: &str) -> &str {
    match a {
        "aarch64" => "arm64",
        "amd64" => "x86_64",
        a => a,
    }
}

/// Where binaries for other platforms are looked for, named
/// `peermux-<uname -s>-<arch>` as `scripts/dist.sh` makes them.
fn dist_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("PEERMUX_DIST") {
        dirs.push(PathBuf::from(d));
    }
    // Next to this binary, and `dist/` beside or above it (a source checkout).
    if let Ok(exe) = std::env::current_exe() {
        for (i, dir) in exe.ancestors().skip(1).take(4).enumerate() {
            if i == 0 {
                dirs.push(dir.to_path_buf());
            }
            dirs.push(dir.join("dist"));
        }
    }
    let data =
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    if let Some(d) = data {
        dirs.push(d.join("peermux/dist"));
    }
    dirs
}

fn find_dist(dirs: &[PathBuf], os: &str, arch: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(format!("peermux-{os}-{arch}"))).find(|p| p.is_file())
}

pub async fn install(target: &str, binary: Option<PathBuf>) -> Result<()> {
    let route = Route::parse(target)?;
    if route.is_local() {
        fail!("install.needs_remote");
    }
    let cfg = Config::load()?;
    let ssh = Ssh::new(&cfg, &runtime_dir()?);
    // Interactive on purpose: ssh may need to ask for a password here.
    let persist = format!("ControlPersist={}", ssh.persist);
    let shared = ["-o", "ControlMaster=auto", "-o", persist.as_str()];
    let base = |remote: &str| ssh.argv(&route, &shared, Some(remote))[1..].to_vec();

    let out = tokio::process::Command::new(&ssh.command)
        .args(base("uname -sm"))
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .await
        .context(msg!("install.running_ssh"))?;
    if !out.status.success() {
        fail!("install.unreachable", host = route.label());
    }
    let uname = String::from_utf8_lossy(&out.stdout);
    let mut parts = uname.split_whitespace();
    let (ros, rarch) = (parts.next().unwrap_or(""), norm_arch(parts.next().unwrap_or("")));
    if !platform_word(ros) || !platform_word(rarch) {
        fail!("install.bad_platform", host = route.label(), answer = format!("{:?}", uname.trim()));
    }
    let (los, larch) = local_platform();

    let binary = match binary {
        Some(b) => b,
        None if ros == los && rarch == larch => std::env::current_exe()?,
        None => match find_dist(&dist_dirs(), ros, rarch) {
            Some(b) => b,
            None => fail!("install.no_binary", host = route.label(), remote_os = ros, remote_arch = rarch, local_os = &los, local_arch = &larch),
        },
    };
    let file = std::fs::File::open(&binary).with_context(|| msg!("io.opening", path = binary.display()))?;
    let remote = r#"set -e; mkdir -p "$HOME/.local/bin"; cat > "$HOME/.local/bin/peermux.new"; chmod 755 "$HOME/.local/bin/peermux.new"; mv "$HOME/.local/bin/peermux.new" "$HOME/.local/bin/peermux"; "$HOME/.local/bin/peermux" agent --probe"#;
    let out = tokio::process::Command::new(&ssh.command)
        .args(base(&format!("sh -c '{remote}'")))
        .stdin(Stdio::from(file))
        .stderr(Stdio::inherit())
        .output()
        .await?;
    let answer = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !answer.starts_with("peermux-agent ") {
        fail!("install.failed", host = route.label());
    }
    println!("{}", msg!("install.done", host = route.label(), agent = answer.trim(), os = ros, arch = rarch));
    println!("{}", msg!("install.done_note"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_binary_for_the_remote_platform() {
        let dir = std::env::temp_dir().join(format!("peermux-dist-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("b/peermux-Linux-x86_64"), "x").unwrap();
        std::fs::create_dir_all(dir.join("a/peermux-Linux-arm64")).unwrap(); // a directory is not a binary
        let dirs = [dir.join("a"), dir.join("b")];
        assert_eq!(find_dist(&dirs, "Linux", "x86_64"), Some(dir.join("b/peermux-Linux-x86_64")));
        assert_eq!(find_dist(&dirs, "Linux", "arm64"), None);
        assert_eq!(find_dist(&dirs, "FreeBSD", "x86_64"), None);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(norm_arch("aarch64"), "arm64");
        assert_eq!(norm_arch("amd64"), "x86_64");
        assert!(platform_word("Linux") && platform_word("x86_64"));
        for bad in ["", "x/../../y", "..", "a b", "Linux-gnu", "é"] {
            assert!(!platform_word(bad), "{bad}");
        }
    }
}
