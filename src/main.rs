#[macro_use]
mod i18n;
mod agent;
mod alias;
mod client;
mod command;
mod config;
mod control;
mod install;
mod keys;
mod layout;
mod mcp;
mod proto;
mod pty;
mod route;
mod run;
mod server;
mod ssh;
mod term;
mod ui;
mod util;
mod web;
mod wordlist;
mod words;

use clap::{Parser, Subcommand};
use proto::SessionReq;

/// A terminal multiplexer where local shells, SSH hosts and hosts behind
/// bastions are all tabs of one local program.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Server name (its socket is <runtime dir>/<name>.sock).
    #[arg(short = 'L', default_value = "default", global = true)]
    name: String,
    /// Attach even though this terminal is already a peermux pane.
    #[arg(long, global = true)]
    nest: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Attach to the server, starting it if needed (the default).
    Attach {
        /// The session to attach to (default: the first).
        #[arg(short = 't')]
        target: Option<String>,
    },
    /// Start a new session and attach to it.
    New {
        /// Its name (default: the lowest free number).
        #[arg(short = 's', value_name = "NAME")]
        session: Option<String>,
    },
    /// List sessions.
    Ls {
        /// Everything as JSON: sessions, their windows and panes.
        #[arg(long)]
        json: bool,
    },
    /// Open a target as a new tab: `host`, `user@host:port`, `bastion>host`.
    /// Inside a pane the target is reached from that pane's host.
    Open {
        target: String,
        /// Reach the target from this machine, not from the pane's host.
        #[arg(long)]
        absolute: bool,
        /// For scripts: open the tab without attaching, in a session of its
        /// own, and print the pane's id. Such a pane can be used with
        /// send-keys, capture-pane, wait-for and kill-pane.
        #[arg(long)]
        detached: bool,
        /// With --detached: the session to open it in (default: agent).
        #[arg(long, value_name = "NAME", requires = "detached")]
        session: Option<String>,
        /// With --detached: print the pane, session and window as JSON.
        #[arg(long, requires = "detached")]
        json: bool,
    },
    /// Type into a pane that was opened with `open --detached`. Each word is
    /// a key (Enter, Tab, Escape, Up, C-c, M-x…) or text.
    SendKeys {
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
        /// Every word is text, never a key.
        #[arg(short = 'l')]
        literal: bool,
        #[arg(required = true, allow_hyphen_values = true)]
        keys: Vec<String>,
    },
    /// Print what a pane opened with `open --detached` shows.
    CapturePane {
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
        /// Accepted for tmux's sake: the text is always printed.
        #[arg(short = 'p')]
        print: bool,
        /// Also this many lines of what scrolled off the top.
        #[arg(short = 'S', value_name = "LINES", default_value_t = 0)]
        history: u32,
        /// With the cursor, the size and the pane's state, as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Close a pane opened with `open --detached`.
    KillPane {
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
    },
    /// Wait for a pane opened with `open --detached`. Exit status 0: it
    /// happened; 124: it did not in time.
    WaitFor {
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
        /// Until the screen shows this text.
        #[arg(long)]
        text: Option<String>,
        /// Until nothing has been printed for this many milliseconds.
        #[arg(long, value_name = "MILLISECONDS")]
        quiet: Option<u64>,
        /// Until the pane is in this state: connecting, local, ssh, agent,
        /// reconnecting or dead.
        #[arg(long)]
        state: Option<String>,
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u64,
    },
    /// Run a command on a target and return its output and exit status,
    /// without a terminal: `peermux run 'bastion>db' -- uptime`. Nothing is
    /// ever asked: a host that wants a password has to be opened in peermux
    /// first. Exit status 124: timed out; 255: could not connect.
    Run {
        /// Give up after this many seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// When a host wants a password or another answer: open it as a
        /// tab in the running peermux, wait for you to sign in there, then
        /// run the command.
        #[arg(long)]
        wait_auth: bool,
        /// Print one JSON object with the exit status and what was printed.
        #[arg(long)]
        json: bool,
        target: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// List what can be named as a target: aliases and the hosts of the ssh
    /// configuration.
    Hosts {
        #[arg(long)]
        json: bool,
    },
    /// Saved names for routes: `+name` then stands for the route. Without
    /// a subcommand, lists them.
    Alias {
        /// List them as JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        cmd: Option<AliasCmd>,
    },
    /// Serve the commands for programs (run, hosts, ls, open --detached,
    /// send-keys, capture-pane, wait-for, kill-pane) as tools of a Model
    /// Context Protocol server on standard input and output, for AI
    /// clients.
    Mcp,
    /// Serve peermux to a browser: the same sessions, tabs and keys. It
    /// prints its address and the passphrase to sign in with; whoever has
    /// the passphrase has your shells.
    Web {
        /// The address and port to listen on, instead of `[web] listen`
        /// (127.0.0.1:7717).
        #[arg(long, value_name = "ADDR:PORT")]
        listen: Option<String>,
        /// Print the passphrase a browser can sign in with now, and exit.
        #[arg(long, conflicts_with_all = ["listen", "new_passphrase", "sessions", "sign_out"])]
        passphrase: bool,
        /// Make a new passphrase now, end every browser's sign-in, and exit.
        #[arg(long, conflicts_with_all = ["listen", "sessions", "sign_out"])]
        new_passphrase: bool,
        /// List the browsers signed in to the running `peermux web`, and exit.
        #[arg(long, conflicts_with_all = ["listen", "sign_out"])]
        sessions: bool,
        /// End a browser's sign-in, by its number in `--sessions`, or `all`.
        #[arg(long, value_name = "N|all", conflicts_with = "listen")]
        sign_out: Option<String>,
    },
    /// Stop the server and everything in it.
    KillServer,
    /// Copy peermux to a host so its panes survive disconnects.
    Install {
        target: String,
        /// The peermux binary for that host, if it is not this one.
        #[arg(long)]
        binary: Option<std::path::PathBuf>,
    },
    /// Run the server in the foreground.
    #[command(hide = true)]
    Server,
    /// The remote side, started over ssh.
    #[command(hide = true)]
    Agent {
        #[arg(long)]
        probe: bool,
        #[arg(long)]
        stdio: bool,
        #[arg(long)]
        daemon: bool,
    },
}

#[derive(Subcommand)]
enum AliasCmd {
    /// List the aliases.
    Ls {
        /// As JSON.
        #[arg(long)]
        json: bool,
    },
    /// Save ROUTE (`host`, `bastion>host`, or with aliases in it) as ALIAS.
    Add {
        /// Replace an alias of that name.
        #[arg(short = 'f')]
        force: bool,
        alias: String,
        route: String,
    },
    /// Delete an alias.
    Rm { alias: String },
    /// Rename an alias.
    Mv { old: String, new: String },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let res = match cli.cmd.unwrap_or(Cmd::Attach { target: None }) {
        Cmd::Attach { target } => client::attach(&cli.name, cli.nest, target.map_or(SessionReq::Default, SessionReq::Named)).await,
        Cmd::New { session } => client::attach(&cli.name, cli.nest, SessionReq::New(session)).await,
        Cmd::Ls { json: false } => client::list(&cli.name).await,
        Cmd::Ls { json: true } => control::cli_tree(&cli.name).await,
        Cmd::Open { target, detached: true, session, json, .. } => control::cli_open(&cli.name, &target, session, json).await,
        Cmd::Open { target, absolute, .. } => client::open(&cli.name, &target, absolute).await,
        Cmd::SendKeys { pane, literal, keys } => control::cli_keys(&cli.name, &pane, &keys, literal).await,
        Cmd::CapturePane { pane, history, json, .. } => control::cli_capture(&cli.name, &pane, history, json).await,
        Cmd::KillPane { pane } => control::cli_kill(&cli.name, &pane).await,
        Cmd::WaitFor { pane, text, quiet, state, timeout } => match control::cli_wait(&cli.name, &pane, text, quiet, state, timeout).await {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e),
        },
        Cmd::Run { target, command, timeout, wait_auth, json } => match run::cli(&cli.name, &target, &command, timeout, wait_auth, json).await {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e),
        },
        Cmd::Hosts { json } => run::hosts(json),
        Cmd::Alias { json, cmd } => alias::cli(match cmd {
            None => alias::Cli::List { json },
            Some(AliasCmd::Ls { json: j }) => alias::Cli::List { json: json || j },
            Some(AliasCmd::Add { force, alias, route }) => alias::Cli::Add { name: alias, route, force },
            Some(AliasCmd::Rm { alias }) => alias::Cli::Remove { name: alias },
            Some(AliasCmd::Mv { old, new }) => alias::Cli::Rename { old, new },
        }),
        Cmd::Mcp => mcp::serve(&cli.name).await,
        Cmd::Web { passphrase: true, .. } => web::admin(&cli.name, web::Admin::Show).await,
        Cmd::Web { new_passphrase: true, .. } => web::admin(&cli.name, web::Admin::Renew).await,
        Cmd::Web { sessions: true, .. } => web::admin(&cli.name, web::Admin::Sessions).await,
        Cmd::Web { sign_out: Some(which), .. } => web::admin(&cli.name, web::Admin::SignOut(which)).await,
        Cmd::Web { listen, .. } => web::serve(&cli.name, listen).await,
        Cmd::KillServer => client::kill_server(&cli.name).await,
        Cmd::Install { target, binary } => install::install(&target, binary).await,
        Cmd::Server => server::run(&cli.name).await,
        Cmd::Agent { probe: true, .. } => {
            agent::probe();
            Ok(())
        }
        Cmd::Agent { daemon: true, .. } => agent::daemon().await,
        Cmd::Agent { .. } => agent::stdio().await,
    };
    if let Err(e) = res {
        eprintln!("peermux: {e:#}");
        std::process::exit(1);
    }
}
