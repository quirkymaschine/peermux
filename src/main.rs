#[macro_use]
mod i18n;
mod agent;
mod alias;
mod client;
mod command;
mod config;
mod install;
mod keys;
mod layout;
mod proto;
mod pty;
mod route;
mod run;
mod server;
mod ssh;
mod term;
mod ui;
mod util;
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
    Ls,
    /// Open a target as a new tab: `host`, `user@host:port`, `bastion>host`.
    /// Inside a pane the target is reached from that pane's host.
    Open {
        target: String,
        /// Reach the target from this machine, not from the pane's host.
        #[arg(long)]
        absolute: bool,
    },
    /// Run a command on a target and return its output and exit status,
    /// without a terminal: `peermux run 'bastion>db' -- uptime`. Nothing is
    /// ever asked: a host that wants a password has to be opened in peermux
    /// first. Exit status 124: timed out; 255: could not connect.
    Run {
        /// Give up after this many seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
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
        Cmd::Ls => client::list(&cli.name).await,
        Cmd::Open { target, absolute } => client::open(&cli.name, &target, absolute).await,
        Cmd::Run { target, command, timeout, json } => match run::cli(&target, &command, timeout, json).await {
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
