#[macro_use]
mod i18n;
mod agent;
mod client;
mod command;
mod config;
mod install;
mod keys;
mod layout;
mod proto;
mod pty;
mod route;
mod server;
mod ssh;
mod term;
mod ui;
mod util;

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

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let res = match cli.cmd.unwrap_or(Cmd::Attach { target: None }) {
        Cmd::Attach { target } => client::attach(&cli.name, cli.nest, target.map_or(SessionReq::Default, SessionReq::Named)).await,
        Cmd::New { session } => client::attach(&cli.name, cli.nest, SessionReq::New(session)).await,
        Cmd::Ls => client::list(&cli.name).await,
        Cmd::Open { target, absolute } => client::open(&cli.name, &target, absolute).await,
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
