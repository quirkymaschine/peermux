//! Copying files and directories between this machine and hosts, and from
//! one host to another: `peermux cp`, and what the other ways of copying
//! are made of.
//!
//! Each end runs a small POSIX shell script: on a host over the route's
//! shared connection, as `peermux run` does, and here through `sh`. This
//! process carries the bytes from the one to the other. What arrives goes
//! under a temporary name beside where it belongs and takes its place only
//! when all of it is there, so a copy that breaks leaves nothing half done.

use crate::route::Route;
use crate::run::{WaitAuth, remote_line};
use crate::ssh::Ssh;
use anyhow::{Context, Result, anyhow};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::Instant;

/// A place a copy starts from or goes to: a path on a machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Endpoint {
    pub route: Route,
    pub path: String,
}

impl Endpoint {
    /// `path` here, `target:path` on a host. As with scp, a path here that
    /// has a colon in it is written `./a:b`.
    pub fn parse(text: &str) -> Result<Endpoint> {
        match split(text) {
            Some((target, path)) => Ok(Endpoint { route: crate::alias::resolve(target)?, path: path.to_string() }),
            None => Ok(Endpoint { route: Route::local(), path: text.to_string() }),
        }
    }

    /// As it is named to the user.
    pub fn shown(&self) -> String {
        if self.route.is_local() { self.path.clone() } else { format!("{}:{}", self.route.label(), self.path) }
    }
}

/// Where the target ends and the path begins, if `text` names a host. The
/// colon that parts them is the first one outside `[…]` that is not a
/// port's: `host:22>db:/x`, `user@host:2200:/x`, `[2001:db8::7]:2200:/x`.
fn split(text: &str) -> Option<(&str, &str)> {
    if text.starts_with(['/', '~']) || text.starts_with("./") || text.starts_with("../") || text == "." || text == ".." {
        return None;
    }
    let mut depth = 0u32;
    for (i, c) in text.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => {
                let rest = &text[i + 1..];
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                let after = &rest[digits..];
                if digits > 0 && after.starts_with(['>', '›']) {
                    continue;
                }
                let at = if digits > 0 && after.starts_with(':') { i + 1 + digits } else { i };
                return (i > 0).then(|| (&text[..at], &text[at + 1..]));
            }
            _ => {}
        }
    }
    None
}

/// A host could not be reached without the user: what to tell them.
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreachable {}

/// The copy was told to stop.
#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&msg!("cp.stopped"))
    }
}

impl std::error::Error for Stopped {}

/// Something is already where a copy would go, and it was not to be
/// replaced: what to tell the user.
#[derive(Debug)]
pub struct Exists(pub String);

impl std::fmt::Display for Exists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Exists {}

#[derive(Clone, Copy, Default)]
pub struct Opts<'a> {
    /// Directories too.
    pub recursive: bool,
    /// Replace a file that is there; copy into a directory that is there.
    pub force: bool,
    /// Who to ask when a host wants a password.
    pub wait: Option<WaitAuth<'a>>,
    /// Give up then.
    pub deadline: Option<Instant>,
    /// Give up when this is notified.
    pub cancel: Option<&'a tokio::sync::Notify>,
}

#[derive(serde::Serialize, Debug, Clone, PartialEq)]
pub struct Copied {
    pub from: String,
    pub to: String,
    pub bytes: u64,
    pub directory: bool,
}

/// How far a copy is: its name, the bytes carried, and how many there will
/// be when that is known (a directory's are not).
pub type Progress<'a> = &'a mut (dyn FnMut(&str, u64, Option<u64>) + Send);

// ---- the scripts ----------------------------------------------------------
//
// No single quotes in them: they travel inside a pair.

/// `path NAME`: the path as the shell is to use it. `~` is the home
/// directory, nothing is where the shell starts, and a leading dash is not
/// an option.
const PATH_FN: &str = r#"path() { case $1 in "~") printf "%s" "$HOME";; "~/"*) printf "%s/%s" "$HOME" "${1#??}";; "") printf .;; -*) printf "./%s" "$1";; *) printf "%s" "$1";; esac; }
"#;

/// What is at $1: `d MODE` and where it is, `f SIZE MODE`, `o` for
/// something else, `n` for nothing.
const PROBE: &str = r#"p=$(path "$1")
if [ -d "$p" ]; then
  m=$(stat -L -c "%a" "$p" 2>/dev/null) || m=$(stat -L -f "%Lp" "$p" 2>/dev/null) || m=755
  echo "d $m"
  cd "$p" && pwd -P
elif [ -f "$p" ]; then
  i=$(stat -L -c "%s %a" "$p" 2>/dev/null) || i=$(stat -L -f "%z %Lp" "$p" 2>/dev/null) || i="$(wc -c < "$p") 644"
  echo "f $i"
elif [ -e "$p" ] || [ -L "$p" ]; then echo o
else echo n
fi
"#;

/// Send $1: a file as it is, a directory ($2 = d) as a tar of what is in
/// it, but for what a copy is still writing there: a directory copied to a
/// place inside itself would otherwise never end.
const SEND: &str = r#"p=$(path "$1")
if [ "$2" = d ]; then
  command -v tar >/dev/null 2>&1 || { echo "E notar" >&2; exit 3; }
  exec tar -cf - --exclude ".peermux-??????" -C "$p" .
fi
exec cat "$p"
"#;

/// Take what comes on standard input for $1, named $2 if $1 is a
/// directory. $3 is f or d, $4 is 1 to replace, $5 is 1 if $1 must be a
/// directory. Says `T` and the temporary path, `F` and the final one, then
/// reads; or `E`, a word for why not, and the path it is about.
const RECV: &str = r#"d=$(path "$1")
no() { echo "E $1"; printf "%s\n" "$final"; exit 3; }
final=$d
if [ -d "$d" ]; then final=${d%/}/$2
elif [ "$5" = 1 ]; then no notdir
fi
case $final in ?*/) final=${final%/};; esac
dir=$(dirname "$final")
[ -d "$dir" ] || no noparent
if [ "$3" = f ]; then
  [ -d "$final" ] && no isdir
  if [ -e "$final" ] || [ -L "$final" ]; then [ "$4" = 1 ] || no exists; fi
  t=$(mktemp "$dir/.peermux-XXXXXX") || no temp
  printf "T %s\nF %s\n" "$t" "$final"
  cat > "$t"
else
  command -v tar >/dev/null 2>&1 || no notar
  if [ -d "$final" ]; then [ "$4" = 1 ] || no exists
  elif [ -e "$final" ] || [ -L "$final" ]; then no isfile
  fi
  t=$(mktemp -d "$dir/.peermux-XXXXXX") || no temp
  printf "T %s\nF %s\n" "$t" "$final"
  tar -xof - -C "$t"
fi
"#;

/// All of it arrived at $1: it becomes $2. $3 is f or d, $4 its mode, $5
/// is 1 to replace. A directory merged into one that is there is not
/// written through that one's symbolic links: one left by an earlier copy
/// would otherwise say where this copy's files go.
const COMMIT: &str = r#"t=$1; final=$2
gone() { rm -rf "$t"; echo "E $1"; printf "%s\n" "$final"; exit 3; }
case ${t##*/} in .peermux-??????) ;; *) exit 4;; esac
chmod "$4" "$t" || gone temp
if [ "$3" = f ]; then
  if [ "$5" != 1 ] && { [ -e "$final" ] || [ -L "$final" ]; }; then gone exists; fi
  mv -f "$t" "$final" || gone temp
elif [ -d "$final" ]; then
  [ "$5" = 1 ] || gone exists
  f=$(cd "$final" && pwd -P) || gone temp
  l=$(cd "$t" && find . -exec sh -c "for p do [ -L \"\$0/\$p\" ] && echo L; done; :" "$f" {} +) || gone temp
  [ -z "$l" ] || gone link
  cp -R "$t"/. "$final"/ || gone temp
  rm -rf "$t"
else
  mv "$t" "$final" || gone temp
fi
"#;

/// It did not all arrive: what there is of it at $1 goes.
const ABORT: &str = r#"case ${1##*/} in .peermux-??????) rm -rf "$1";; esac
"#;

// ---- running them -----------------------------------------------------------

/// A machine to run the scripts on.
struct Site {
    route: Route,
    /// None for this machine.
    ssh: Option<Ssh>,
}

impl Site {
    async fn reach(route: &Route, wait: Option<&WaitAuth<'_>>) -> Result<Site> {
        if route.is_local() {
            return Ok(Site { route: route.clone(), ssh: None });
        }
        match crate::run::reach(route, wait).await? {
            Ok(ssh) => Ok(Site { route: route.clone(), ssh: Some(ssh) }),
            Err(why) => Err(Unreachable(why).into()),
        }
    }

    /// The machine, as it is named to the user.
    fn name(&self) -> String {
        if self.ssh.is_none() { msg!("cp.here") } else { self.route.label() }
    }

    fn command(&self, script: &str, args: &[&str]) -> Command {
        let script = format!("{PATH_FN}{script}");
        let mut words = vec!["sh".to_string(), "-c".into(), script, "peermux".into()];
        words.extend(args.iter().map(|a| a.to_string()));
        let mut cmd = match &self.ssh {
            Some(ssh) => {
                let argv = ssh.exec(&self.route, &remote_line(&words));
                let mut cmd = Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                cmd
            }
            None => {
                let mut cmd = Command::new(&words[0]);
                cmd.args(&words[1..]);
                cmd
            }
        };
        cmd.kill_on_drop(true);
        cmd
    }

    /// Run a script to its end: whether it succeeded, and what it said.
    async fn quick(&self, script: &str, args: &[&str]) -> Result<(bool, String, String)> {
        let out = self.command(script, args).stdin(Stdio::null()).output().await.context(msg!("cp.spawn"))?;
        Ok((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned()))
    }
}

/// What a script wrote to say why not, a line for the user.
fn last_line(text: &str) -> String {
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().chars().filter(|c| !c.is_control()).take(300).collect()
}

/// Keep the first of what a script says on standard error.
fn errors(child: &mut Child) -> tokio::task::JoinHandle<String> {
    let mut pipe = child.stderr.take().expect("piped");
    tokio::spawn(async move {
        let (mut kept, mut buf) = (Vec::new(), [0u8; 4096]);
        while let Ok(n) = pipe.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let room = 8192usize.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..n.min(room)]);
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}

/// What is at the start of a copy.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub directory: bool,
    /// The name it has, for when it is copied into a directory.
    pub name: String,
    /// Of a file.
    pub size: Option<u64>,
    pub mode: u32,
}

fn mode_of(word: Option<&str>) -> Option<u32> {
    u32::from_str_radix(word?, 8).ok().map(|m| m & 0o777)
}

fn base_name(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

/// What the probe said of `path`, which is shown as `shown`. The name is
/// the one the user gave, where they gave one: a host (`remote`) does not
/// get to choose what its directory is called where it is copied to, or
/// `cp -r host:work ~` could be made to write `~/.ssh`.
fn found(shown: &str, path: &str, remote: bool, said: &str) -> Result<Found> {
    let mut lines = said.lines();
    let mut words = lines.next().unwrap_or("").split_whitespace();
    let odd = || anyhow!(msg!("cp.probe", path = shown));
    let typed = base_name(path);
    let unfit = |n: &str| n.is_empty() || n == "." || n == ".." || n.chars().any(char::is_control);
    let path = shown;
    match words.next() {
        Some("d") => {
            let mode = mode_of(words.next()).ok_or_else(odd)?;
            // Only `host:`, `.`, `..` and `~` have no name of their own:
            // then it is what the directory is called where it is, and
            // from a host nothing hidden, which is asked for by name.
            let name = match base_name(lines.next().unwrap_or("")) {
                _ if !unfit(&typed) && typed != "~" => typed,
                n if n.is_empty() => "root".to_string(),
                n if unfit(&n) => return Err(odd()),
                n if remote && n.starts_with('.') => fail!("cp.hidden_name", path = path, name = n),
                n => n,
            };
            Ok(Found { directory: true, name, size: None, mode })
        }
        Some("f") => {
            let size = words.next().and_then(|w| w.parse().ok()).ok_or_else(odd)?;
            let mode = mode_of(words.next()).ok_or_else(odd)?;
            let name = typed;
            if unfit(&name) {
                return Err(odd());
            }
            Ok(Found { directory: false, name, size: Some(size), mode })
        }
        Some("o") => fail!("cp.special", path = path),
        Some("n") => fail!("cp.no_such", path = path),
        _ => Err(odd()),
    }
}

async fn probe(site: &Site, end: &Endpoint) -> Result<Found> {
    let (_, said, _) = site.quick(PROBE, &[&end.path]).await?;
    found(&end.shown(), &end.path, site.ssh.is_some(), &said)
}

/// Why a script would not: `E word` and the path it is about.
fn refusal(site: &Site, said: &str) -> Option<anyhow::Error> {
    let mut lines = said.lines().skip_while(|l| !l.starts_with("E "));
    let word = lines.next()?.strip_prefix("E ")?.trim().to_string();
    let path: String = lines.next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    let path = if site.ssh.is_some() { format!("{}:{path}", site.route.label()) } else { path };
    Some(match word.as_str() {
        "exists" => Exists(msg!("cp.exists", path = &path)).into(),
        "isdir" => err!("cp.dest_is_dir", path = &path),
        "isfile" => err!("cp.dest_is_file", path = &path),
        "notdir" => err!("cp.dest_not_dir", path = &path),
        "noparent" => err!("cp.no_parent", path = &path),
        "notar" => err!("cp.no_tar", host = site.name()),
        "link" => err!("cp.link_in_the_way", path = &path),
        _ => err!("cp.temp", path = &path),
    })
}

/// What is to arrive.
struct Arriving<'a> {
    name: &'a str,
    directory: bool,
    mode: u32,
    total: Option<u64>,
    /// The destination must be a directory: one of several goes there.
    into_dir: bool,
}

/// Carry `from` to `dest`. `sent` says, once `from` has ended, whether
/// that was all of it. Gives the bytes carried and where they are now.
async fn receive<R: AsyncRead + Unpin>(
    mut from: R,
    sent: impl Future<Output = Result<()>>,
    site: &Site,
    dest: &Endpoint,
    what: Arriving<'_>,
    opts: &Opts<'_>,
    progress: Progress<'_>,
) -> Result<(u64, String)> {
    let flag = |on: bool| if on { "1" } else { "0" };
    let kind = if what.directory { "d" } else { "f" };
    let mut child = site
        .command(RECV, &[&dest.path, what.name, kind, flag(opts.force), flag(what.into_dir)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(msg!("cp.spawn"))?;
    let said = errors(&mut child);
    let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
    let (mut temp, mut last) = (None, None);
    let mut head = String::new();
    // A few lines at most: more is not this script's.
    for _ in 0..16 {
        if last.is_some() {
            break;
        }
        let Some(line) = lines.next_line().await? else { break };
        match (line.strip_prefix("T "), line.strip_prefix("F ")) {
            (Some(t), _) => temp = Some(t.to_string()),
            (_, Some(f)) => last = Some(f.to_string()),
            _ => {
                head.push_str(&line);
                head.push('\n');
            }
        }
    }
    let (Some(temp), Some(last)) = (temp, last) else {
        let _ = child.wait().await;
        let errs = said.await.unwrap_or_default();
        return Err(refusal(site, &head).unwrap_or_else(|| err!("cp.failed", reason = last_line(&errs))));
    };
    let mut pipe = child.stdin.take().expect("piped");
    let carry = async {
        let (mut done, mut buf) = (0u64, vec![0u8; 64 * 1024]);
        progress(what.name, 0, what.total);
        loop {
            let n = from.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            // The other end going away shows in how it ended, below.
            if pipe.write_all(&buf[..n]).await.is_err() {
                break;
            }
            done += n as u64;
            progress(what.name, done, what.total);
        }
        let _ = pipe.shutdown().await;
        drop(pipe);
        let ended = child.wait().await?;
        if !ended.success() {
            fail!("cp.failed", reason = last_line(&said.await.unwrap_or_default()));
        }
        sent.await?;
        Ok(done)
    };
    let late = async {
        match opts.deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    let stopped = async {
        match opts.cancel {
            Some(stop) => stop.notified().await,
            None => std::future::pending().await,
        }
    };
    let carried = tokio::select! {
        done = carry => done,
        _ = late => Err(err!("cp.timed_out")),
        _ = stopped => Err(Stopped.into()),
    };
    let done = match carried {
        Ok(done) => done,
        Err(e) => {
            let _ = site.quick(ABORT, &[&temp]).await;
            return Err(e);
        }
    };
    let mode = format!("{:o}", what.mode);
    let (ok, said, errs) = site.quick(COMMIT, &[&temp, &last, kind, &mode, flag(opts.force)]).await?;
    if !ok {
        return Err(refusal(site, &said).unwrap_or_else(|| err!("cp.failed", reason = last_line(&errs))));
    }
    // The path is the other machine's word: nothing in it that is not text.
    Ok((done, last.chars().filter(|c| !c.is_control()).collect()))
}

/// The start of a copy, opened: what it is and its bytes, a file's as they
/// are and a directory's as a tar of what is in it.
pub struct Opened {
    pub found: Found,
    pub bytes: tokio::process::ChildStdout,
    pub sender: Sender,
}

/// What sends the bytes of an `Opened`.
pub struct Sender {
    child: Child,
    said: tokio::task::JoinHandle<String>,
    host: String,
}

impl Sender {
    /// After the bytes have ended: was that all of them?
    pub async fn ended(mut self) -> Result<()> {
        let ended = self.child.wait().await?;
        let said = self.said.await.unwrap_or_default();
        if ended.success() {
            return Ok(());
        }
        if said.contains("E notar") {
            fail!("cp.no_tar", host = &self.host);
        }
        fail!("cp.failed", reason = last_line(&said))
    }
}

async fn open_at(site: &Site, end: &Endpoint, recursive: bool) -> Result<Opened> {
    let found = probe(site, end).await?;
    if found.directory && !recursive {
        fail!("cp.is_dir", path = end.shown());
    }
    let kind = if found.directory { "d" } else { "f" };
    let mut child = site
        .command(SEND, &[&end.path, kind])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(msg!("cp.spawn"))?;
    let said = errors(&mut child);
    let bytes = child.stdout.take().expect("piped");
    Ok(Opened { found, bytes, sender: Sender { child, said, host: site.name() } })
}

/// Open the start of a copy, for something that takes the bytes itself.
pub async fn open(end: &Endpoint, recursive: bool, wait: Option<&WaitAuth<'_>>) -> Result<Opened> {
    open_at(&Site::reach(&end.route, wait).await?, end, recursive).await
}

/// What is at a place, if anything is.
pub async fn look(end: &Endpoint, wait: Option<&WaitAuth<'_>>) -> Result<Option<Found>> {
    let site = Site::reach(&end.route, wait).await?;
    let (_, said, _) = site.quick(PROBE, &[&end.path]).await?;
    if said.trim() == "n" {
        return Ok(None);
    }
    found(&end.shown(), &end.path, site.ssh.is_some(), &said).map(Some)
}

/// Put bytes that are at hand into the directory `dest` as a file named
/// `name`: how many, and where they are. `sent` says, once the bytes have
/// ended, whether that was all of them.
pub async fn put<R: AsyncRead + Unpin>(
    from: R,
    sent: impl Future<Output = Result<()>>,
    name: &str,
    total: Option<u64>,
    dest: &Endpoint,
    opts: &Opts<'_>,
    progress: Progress<'_>,
) -> Result<(u64, String)> {
    let site = Site::reach(&dest.route, opts.wait.as_ref()).await?;
    let what = Arriving { name, directory: false, mode: 0o644, total, into_dir: true };
    receive(from, sent, &site, dest, what, opts, progress).await
}

/// Copy each of `sources` to `dest`.
pub async fn copy(sources: &[Endpoint], dest: &Endpoint, opts: &Opts<'_>, progress: Progress<'_>) -> Result<Vec<Copied>> {
    let to = Site::reach(&dest.route, opts.wait.as_ref()).await?;
    let mut copied = Vec::new();
    for source in sources {
        let other;
        let from = if source.route == dest.route {
            &to
        } else {
            other = Site::reach(&source.route, opts.wait.as_ref()).await?;
            &other
        };
        let Opened { found, bytes, sender } = open_at(from, source, opts.recursive).await?;
        let what = Arriving { name: &found.name, directory: found.directory, mode: found.mode, total: found.size, into_dir: sources.len() > 1 };
        let (done, last) = receive(bytes, sender.ended(), &to, dest, what, opts, &mut *progress).await?;
        let last = if to.ssh.is_some() { format!("{}:{last}", to.route.label()) } else { last };
        copied.push(Copied { from: source.shown(), to: last, bytes: done, directory: found.directory });
    }
    Ok(copied)
}

/// A number of bytes, short.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut n = bytes as f64;
    let mut unit = 0;
    while n >= 1024.0 && unit < UNITS.len() - 1 {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{n:.1} {}", UNITS[unit]) }
}

/// `peermux cp`: the exit status for this process.
pub async fn cli(server: &str, paths: &[String], recursive: bool, force: bool, wait_auth: bool, json: bool) -> Result<i32> {
    let Some((dest, sources)) = paths.split_last().filter(|(_, s)| !s.is_empty()) else { fail!("cp.usage") };
    let dest = Endpoint::parse(dest)?;
    let sources = sources.iter().map(|s| Endpoint::parse(s)).collect::<Result<Vec<_>>>()?;
    let wait = wait_auth.then_some(WaitAuth { server, patience: crate::run::AUTH_PATIENCE });
    // Ctrl-C: what has arrived so far is removed before leaving.
    let stop = std::sync::Arc::new(tokio::sync::Notify::new());
    let told = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            told.notify_one();
        }
    });
    let opts = Opts { recursive, force, wait, deadline: None, cancel: Some(&stop) };
    // How far it is, on a terminal: a line that is written over.
    let show = !json && std::io::IsTerminal::is_terminal(&std::io::stderr());
    let mut drawn = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let begun = std::time::Instant::now();
    let mut progress = move |name: &str, done: u64, total: Option<u64>| {
        let all = total == Some(done);
        if !show || (!all && drawn.elapsed() < std::time::Duration::from_millis(100)) {
            return;
        }
        drawn = std::time::Instant::now();
        let rate = size((done as f64 / begun.elapsed().as_secs_f64().max(0.001)) as u64);
        let part = match total {
            Some(t) if t > 0 => format!("  {}%", done * 100 / t),
            _ => String::new(),
        };
        eprint!("\r\x1b[K{name}  {}{part}  {rate}/s", size(done));
    };
    let result = copy(&sources, &dest, &opts, &mut progress).await;
    if show {
        eprintln!();
    }
    match result {
        Ok(copied) => {
            if json {
                println!("{}", serde_json::to_string(&serde_json::json!({ "copied": copied }))?);
            }
            Ok(0)
        }
        Err(e) => {
            eprintln!("peermux: {e}");
            Ok(match () {
                _ if e.is::<Unreachable>() => crate::run::EXIT_UNREACHABLE,
                _ if e.is::<Stopped>() => 130,
                _ => 1,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    #[test]
    fn where_the_target_ends_and_the_path_begins() {
        for (text, parts) in [
            ("db:/tmp/x", Some(("db", "/tmp/x"))),
            ("db:", Some(("db", ""))),
            ("db:notes.txt", Some(("db", "notes.txt"))),
            ("user@db:2200:/tmp/x", Some(("user@db:2200", "/tmp/x"))),
            ("db:2200", Some(("db", "2200"))),
            ("[2001:db8::7]:2200:/x", Some(("[2001:db8::7]:2200", "/x"))),
            ("[2001:db8::7]:/x", Some(("[2001:db8::7]", "/x"))),
            ("bastion>db:/x", Some(("bastion>db", "/x"))),
            ("bastion:22>db:/a>b", Some(("bastion:22>db", "/a>b"))),
            ("bastion:22›db:22:x:y", Some(("bastion:22›db:22", "x:y"))),
            ("+work:report.pdf", Some(("+work", "report.pdf"))),
            ("local:/tmp/x", Some(("local", "/tmp/x"))),
            ("notes.txt", None),
            ("./a:b", None),
            ("../a:b", None),
            ("/tmp/a:b", None),
            ("~/a:b", None),
            (":x", None),
            (".", None),
            ("", None),
        ] {
            assert_eq!(split(text), parts, "{text}");
        }
        let end = Endpoint::parse("bastion>user@db:2200:/var/log").unwrap();
        assert_eq!((end.route.0.as_slice(), end.path.as_str()), (&["bastion".to_string(), "user@db:2200".to_string()][..], "/var/log"));
        assert_eq!(end.shown(), "bastion›user@db:2200:/var/log");
        let end = Endpoint::parse("local:x").unwrap();
        assert!(end.route.is_local() && end.shown() == "x");
        assert!(Endpoint::parse("bad host:x").is_err());
    }

    #[test]
    fn what_the_probe_says() {
        let found = |p: &str, said: &str| super::found(p, p, false, said);
        let f = found("a/notes.txt", "f 12 750\n").unwrap();
        assert_eq!(f, Found { directory: false, name: "notes.txt".into(), size: Some(12), mode: 0o750 });
        // wc pads, and a mode never brings more than the nine bits.
        assert_eq!(found("x", "f   7 4755\n").unwrap().mode, 0o755);
        let d = found(".", "d 700\n/home/me/work\n").unwrap();
        assert_eq!((d.directory, d.name.as_str(), d.size, d.mode), (true, "work", None, 0o700));
        assert_eq!(found("/", "d 755\n/\n").unwrap().name, "root");
        // A host does not get to name a way out of where the copy goes.
        for said in ["d 755\n/srv/..\n", "d 755\n/srv/.\n", "d 755\n/srv/a\x1b[2Jb\n"] {
            assert_eq!(found(".", said).unwrap_err().to_string(), "could not look at .", "{said:?}");
        }
        // Nor what its directory is called here, where the user said: only
        // where they did not, and then nothing hidden.
        let from = |path: &str, said: &str| super::found(&format!("db:{path}"), path, true, said);
        assert_eq!(from("work", "d 755\n/x/.ssh\n").unwrap().name, "work");
        assert_eq!(from("srv/work/", "d 755\n/x/.ssh\n").unwrap().name, "work");
        assert_eq!(from("notes.txt", "f 1 644\n").unwrap().name, "notes.txt");
        for nameless in ["", ".", "a/..", "~", "~/"] {
            assert_eq!(from(nameless, "d 755\n/home/me\n").unwrap().name, "me", "{nameless}");
            let no = from(nameless, "d 755\n/x/.ssh\n").unwrap_err().to_string();
            assert!(no.contains(".ssh") && no.contains("by its name"), "{no}");
        }
        assert_eq!(found(".", "d 755\n/home/me/.config\n").unwrap().name, ".config");
        assert!(found("a/b\x07.txt", "f 1 644\n").is_err());
        for (said, why) in [
            ("n\n", "x: no such file or directory"),
            ("o\n", "x is not a file or a directory"),
            ("", "could not look at x"),
            ("f many 644\n", "could not look at x"),
            ("d rwx\n/x\n", "could not look at x"),
        ] {
            assert_eq!(found("x", said).unwrap_err().to_string(), why, "{said:?}");
        }
        assert_eq!(
            (size(0), size(1023), size(1024), size(5 * 1024 * 1024 + 300_000)),
            ("0 B".into(), "1023 B".into(), "1.0 KiB".into(), "5.3 MiB".into())
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("peermux-cp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn here(path: &Path) -> Endpoint {
        Endpoint { route: Route::local(), path: path.to_string_lossy().into_owned() }
    }

    async fn cp(from: &[&Path], to: &Path, recursive: bool, force: bool) -> Result<Vec<Copied>> {
        let sources: Vec<Endpoint> = from.iter().map(|p| here(p)).collect();
        copy(&sources, &here(to), &Opts { recursive, force, ..Default::default() }, &mut |_, _, _| {}).await
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Nothing of a copy that is over is left lying about.
    fn tidy(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".peermux-"))
    }

    #[tokio::test]
    async fn files_are_copied_whole_or_not_at_all() {
        let dir = scratch("files");
        let src = dir.join("it's a file.txt");
        std::fs::write(&src, "one\n").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o750)).unwrap();
        // To a new name, with its mode; how far it is is said on the way.
        let mut seen = Vec::new();
        let copied =
            copy(&[here(&src)], &here(&dir.join("b.txt")), &Opts::default(), &mut |name, done, total| seen.push((name.to_string(), done, total)))
                .await
                .unwrap();
        assert_eq!(
            copied,
            [Copied { from: src.to_string_lossy().into(), to: dir.join("b.txt").to_string_lossy().into(), bytes: 4, directory: false }]
        );
        assert_eq!((std::fs::read_to_string(dir.join("b.txt")).unwrap().as_str(), mode(&dir.join("b.txt"))), ("one\n", 0o750));
        assert_eq!(seen.last(), Some(&("it's a file.txt".to_string(), 4, Some(4))));
        // Into a directory, under its own name; a slash after it is no matter.
        std::fs::create_dir(dir.join("in")).unwrap();
        cp(&[&src], &dir.join("in/"), false, false).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("in/it's a file.txt")).unwrap(), "one\n");
        // What is there is left alone, unless told to replace it.
        std::fs::write(&src, "two\n").unwrap();
        let no = cp(&[&src], &dir.join("b.txt"), false, false).await.unwrap_err().to_string();
        assert_eq!(no, format!("{} is already there: add -f to replace it", dir.join("b.txt").display()));
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "one\n");
        cp(&[&src], &dir.join("b.txt"), false, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "two\n");
        // Several go into a directory, and only into one.
        cp(&[&src, &dir.join("b.txt")], &dir.join("in"), false, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("in/b.txt")).unwrap(), "two\n");
        let no = cp(&[&src, &dir.join("b.txt")], &dir.join("c.txt"), false, false).await.unwrap_err().to_string();
        assert!(no.contains("is not a directory") && !dir.join("c.txt").exists(), "{no}");
        // What is not there, a directory without -r, a place that is not there.
        let no = cp(&[&dir.join("none")], &dir.join("x"), false, false).await.unwrap_err().to_string();
        assert!(no.ends_with("none: no such file or directory"), "{no}");
        let no = cp(&[&dir.join("in")], &dir.join("x"), false, false).await.unwrap_err().to_string();
        assert!(no.ends_with("is a directory: add -r to copy it"), "{no}");
        let no = cp(&[&src], &dir.join("no/such/x"), false, false).await.unwrap_err().to_string();
        assert!(no.ends_with("the directory it would be in is not there"), "{no}");
        // Onto itself it stays what it was.
        cp(&[&src], &dir, false, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "two\n");
        // A file does not take a directory's place, even when told to replace.
        std::fs::create_dir(dir.join("in/b2")).unwrap();
        std::fs::rename(dir.join("in/b.txt"), dir.join("b2")).unwrap();
        let no = cp(&[&dir.join("b2")], &dir.join("in"), false, true).await.unwrap_err().to_string();
        assert!(no.ends_with("is a directory: a file cannot take its place"), "{no}");
        assert!(tidy(&dir) && tidy(&dir.join("in")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Bytes that end in an error, as a connection that drops.
    struct Cut(&'static [u8]);

    impl AsyncRead for Cut {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.0.is_empty() {
                return std::task::Poll::Ready(Err(std::io::Error::other("the line dropped")));
            }
            buf.put_slice(self.0);
            self.0 = &[];
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_copy_that_breaks_leaves_nothing() {
        let dir = scratch("cut");
        let opts = Opts::default();
        let no = put(Cut(b"half of it"), async { Ok(()) }, "x.bin", Some(100), &here(&dir), &opts, &mut |_, _, _| {}).await.unwrap_err().to_string();
        assert_eq!(no, "the line dropped");
        assert!(!dir.join("x.bin").exists() && tidy(&dir));
        // The bytes ended but the sender says that was not all of them.
        let site = Site::reach(&Route::local(), None).await.unwrap();
        let what = Arriving { name: "y.bin", directory: false, mode: 0o644, total: None, into_dir: false };
        let no = receive(&b"some"[..], async { Err(anyhow!("it stopped early")) }, &site, &here(&dir), what, &opts, &mut |_, _, _| {}).await;
        assert_eq!(no.unwrap_err().to_string(), "it stopped early");
        assert!(!dir.join("y.bin").exists() && tidy(&dir));
        // Told to stop.
        let stop = tokio::sync::Notify::new();
        stop.notify_one();
        let stopping = Opts { cancel: Some(&stop), ..Default::default() };
        let (_held, never_ends) = tokio::io::duplex(64);
        let no = put(never_ends, async { Ok(()) }, "w.bin", None, &here(&dir), &stopping, &mut |_, _, _| {}).await.unwrap_err();
        assert!(no.is::<Stopped>() && !dir.join("w.bin").exists() && tidy(&dir), "{no}");
        // Out of time.
        let late = Opts { deadline: Some(Instant::now() + std::time::Duration::from_millis(200)), ..Default::default() };
        let (_keep_open, never_ends) = tokio::io::duplex(64);
        let no = put(never_ends, async { Ok(()) }, "z.bin", None, &here(&dir), &late, &mut |_, _, _| {}).await.unwrap_err().to_string();
        assert_eq!(no, "the copy took too long and was given up");
        assert!(!dir.join("z.bin").exists() && tidy(&dir));
        // Only into a directory, and what is there is looked at first.
        let no = put(&b"x"[..], async { Ok(()) }, "x.bin", None, &here(&dir.join("none")), &opts, &mut |_, _, _| {}).await.unwrap_err().to_string();
        assert!(no.contains("is not a directory") && !dir.join("none").exists(), "{no}");
        assert_eq!(look(&here(&dir.join("x.bin")), None).await.unwrap(), None);
        // And bytes at hand that do arrive.
        let (n, at) = put(&b"all of it"[..], async { Ok(()) }, "x.bin", Some(9), &here(&dir), &opts, &mut |_, _, _| {}).await.unwrap();
        assert_eq!((n, at, std::fs::read(dir.join("x.bin")).unwrap()), (9, dir.join("x.bin").to_string_lossy().into_owned(), b"all of it".to_vec()));
        assert_eq!(look(&here(&dir.join("x.bin")), None).await.unwrap().map(|f| (f.directory, f.size)), Some((false, Some(9))));
        let no = put(&b"again"[..], async { Ok(()) }, "x.bin", None, &here(&dir), &opts, &mut |_, _, _| {}).await.unwrap_err();
        assert!(no.is::<Exists>() && std::fs::read(dir.join("x.bin")).unwrap() == b"all of it", "{no}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn directories_go_with_all_that_is_in_them() {
        let dir = scratch("dirs");
        let src = dir.join("tree");
        std::fs::create_dir_all(src.join("deep/er")).unwrap();
        std::fs::write(src.join("a.txt"), "a").unwrap();
        std::fs::write(src.join("deep/er/run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(src.join("deep/er/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o750)).unwrap();
        // To a new name: the directory itself, with its mode and what is in it.
        let copied = cp(&[&src], &dir.join("copy"), true, false).await.unwrap();
        assert!(copied[0].directory && copied[0].bytes > 0 && copied[0].to == dir.join("copy").to_string_lossy());
        assert_eq!(mode(&dir.join("copy")), 0o750);
        assert_eq!((std::fs::read_to_string(dir.join("copy/a.txt")).unwrap().as_str(), mode(&dir.join("copy/deep/er/run.sh"))), ("a", 0o755));
        // Into a directory that is there: under its own name.
        std::fs::create_dir(dir.join("in")).unwrap();
        cp(&[&src], &dir.join("in"), true, false).await.unwrap();
        assert!(dir.join("in/tree/deep/er/run.sh").exists());
        // Named by where it is, not by how it was written.
        std::fs::create_dir(dir.join("named")).unwrap();
        cp(&[&src.join("deep/er/..")], &dir.join("named"), true, false).await.unwrap();
        assert!(dir.join("named/deep/er/run.sh").exists());
        // One that is there is left alone, or copied into when told to.
        std::fs::write(dir.join("copy/kept.txt"), "kept").unwrap();
        std::fs::write(src.join("a.txt"), "newer").unwrap();
        cp(&[&src], &dir.join("copy"), true, false).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("copy/tree/a.txt")).unwrap(), "newer");
        assert_eq!((std::fs::read_to_string(dir.join("copy/a.txt")).unwrap().as_str(), dir.join("copy/kept.txt").exists()), ("a", true));
        let no = cp(&[&src], &dir.join("in"), true, false).await.unwrap_err().to_string();
        assert_eq!(no, format!("{} is already there: add -f to replace it", dir.join("in/tree").display()));
        cp(&[&src], &dir.join("in"), true, true).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("in/tree/a.txt")).unwrap(), "newer");
        // Not through a symbolic link that is where a copy merges into, be
        // it at a file's place or a directory's: nothing is written.
        let kept = dir.join("kept");
        std::fs::create_dir_all(kept.join("dir")).unwrap();
        std::fs::write(kept.join("file"), "mine").unwrap();
        for (at, to) in [("a.txt", "file"), ("deep", "dir")] {
            let old = dir.join("in/tree").join(at);
            let aside = dir.join("aside");
            std::fs::rename(&old, &aside).unwrap();
            std::os::unix::fs::symlink(kept.join(to), &old).unwrap();
            std::fs::write(src.join("only-now.txt"), "x").unwrap();
            let no = cp(&[&src], &dir.join("in"), true, true).await.unwrap_err().to_string();
            assert!(no.contains("symbolic link") && no.contains(&dir.join("in/tree").display().to_string()), "{no}");
            assert_eq!(std::fs::read_to_string(kept.join("file")).unwrap(), "mine");
            assert_eq!(std::fs::read_dir(kept.join("dir")).unwrap().count(), 0);
            assert!(!dir.join("in/tree/only-now.txt").exists() && tidy(&dir.join("in")));
            std::fs::remove_file(&old).unwrap();
            std::fs::rename(&aside, &old).unwrap();
            std::fs::remove_file(src.join("only-now.txt")).unwrap();
        }
        // To a place inside itself: what is there when it starts, and an end.
        cp(&[&src], &src.join("deep/again"), true, false).await.unwrap();
        assert!(src.join("deep/again/deep/er/run.sh").exists() && !src.join("deep/again/deep/again").exists() && tidy(&src.join("deep")));
        // A directory does not take a file's place.
        let no = cp(&[&src], &dir.join("in/tree/a.txt"), true, true).await.unwrap_err().to_string();
        assert!(no.ends_with("is a file: a directory cannot take its place"), "{no}");
        assert!(tidy(&dir) && tidy(&dir.join("in")) && tidy(&dir.join("named")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A tar with one file in it, named as given: no tar would make one
    /// that reaches out of where it is unpacked.
    fn tar_of(name: &str, body: &[u8]) -> Vec<u8> {
        let mut head = [0u8; 512];
        head[..name.len()].copy_from_slice(name.as_bytes());
        head[100..108].copy_from_slice(b"0000644\0");
        head[108..116].copy_from_slice(b"0000000\0");
        head[116..124].copy_from_slice(b"0000000\0");
        head[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
        head[136..148].copy_from_slice(b"00000000000\0");
        head[148..156].copy_from_slice(b"        ");
        head[156] = b'0';
        head[257..263].copy_from_slice(b"ustar\0");
        head[263..265].copy_from_slice(b"00");
        let sum: u32 = head.iter().map(|b| *b as u32).sum();
        head[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut tar = head.to_vec();
        tar.extend_from_slice(body);
        tar.resize(tar.len().div_ceil(512) * 512 + 1024, 0);
        tar
    }

    #[tokio::test]
    async fn a_tar_from_a_host_stays_where_it_is_unpacked() {
        let dir = scratch("tar");
        std::fs::create_dir(dir.join("in")).unwrap();
        let site = Site::reach(&Route::local(), None).await.unwrap();
        let opts = Opts::default();
        let arriving = || Arriving { name: "got", directory: true, mode: 0o755, total: None, into_dir: false };
        // The tar made here is one tar reads.
        let fine = tar_of("./ok.txt", b"ok");
        receive(&fine[..], async { Ok(()) }, &site, &here(&dir.join("in")), arriving(), &opts, &mut |_, _, _| {}).await.unwrap();
        assert_eq!(std::fs::read(dir.join("in/got/ok.txt")).unwrap(), b"ok");
        // One that names a place above, or anywhere by its full path.
        let above = tar_of("../../evil.txt", b"evil");
        let full = tar_of(&dir.join("evil2.txt").to_string_lossy(), b"evil");
        for (i, tar) in [above, full].iter().enumerate() {
            let to = dir.join(format!("in/out{i}"));
            let _ = receive(&tar[..], async { Ok(()) }, &site, &here(&to), arriving(), &opts, &mut |_, _, _| {}).await;
        }
        let mut all = Vec::new();
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() { stack.push(p) } else { all.push(p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned()) }
            }
        }
        all.sort();
        // Whatever tar made of them, it is inside the directory copied to.
        assert!(all.iter().all(|p| p == "in/got/ok.txt" || p.starts_with("in/out0/") || p.starts_with("in/out1/")), "{all:?}");
        assert!(tidy(&dir.join("in")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
