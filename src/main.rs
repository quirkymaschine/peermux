#[macro_use]
mod i18n;
mod agent;
mod alias;
mod client;
mod command;
mod complete;
mod config;
mod control;
mod doctor;
mod install;
mod keys;
mod layout;
mod layouts;
mod mcp;
mod proto;
mod pty;
mod record;
mod route;
mod run;
mod server;
mod settings;
mod ssh;
mod term;
mod transfer;
mod ui;
mod util;
mod web;
mod wordlist;
mod words;

use clap::{CommandFactory, Parser, Subcommand};
use proto::SessionReq;

/// A terminal multiplexer where local shells, SSH hosts and hosts behind
/// bastions are all tabs of one local program.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Server name (its socket is <runtime dir>/<name>.sock).
    #[arg(short = 'L', default_value = "default", global = true, help_heading = "Global options")]
    name: String,
    /// Attach even though this terminal is already a peermux pane.
    #[arg(long)]
    nest: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Attach to the server, starting it if needed (the default).
    Attach {
        /// The session to attach to (default: the first).
        #[arg(short = 't', value_name = "SESSION")]
        target: Option<String>,
        /// Attach even though this terminal is already a peermux pane.
        #[arg(long)]
        nest: bool,
    },
    /// Start a new session and attach to it.
    New {
        /// Name for the session (default: the lowest free number).
        #[arg(short = 's', value_name = "NAME")]
        session: Option<String>,
        /// Attach even though this terminal is already a peermux pane.
        #[arg(long)]
        nest: bool,
    },
    /// List sessions.
    Ls {
        /// Print sessions, tabs and panes as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Open a host as a new tab.
    ///
    /// Inside a pane the target is reached from that pane's host.
    Open {
        /// A host, user@host, a bastion>host chain, +alias or local.
        target: String,
        /// Reach the target from this machine, not from the pane's host.
        #[arg(long)]
        absolute: bool,
        /// For scripts: open the tab without attaching, in a session of its
        /// own, and print the pane's id. Such a pane can be used with
        /// send-keys, capture-pane, wait-for and kill-pane.
        #[arg(long)]
        detached: bool,
        /// With --detached: the session to open the tab in (default:
        /// programs).
        #[arg(long, value_name = "NAME", requires = "detached")]
        session: Option<String>,
        /// With --detached: print the pane, session and tab as JSON.
        #[arg(long, requires = "detached")]
        json: bool,
    },
    /// Type into a pane opened with `open --detached`.
    ///
    /// Each word is a key (Enter, Tab, Escape, Up, C-c, M-x…) or text.
    SendKeys {
        /// The pane id that `open --detached` printed, such as %12.
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
        /// Treat every word as text, never as a key.
        #[arg(short = 'l')]
        literal: bool,
        /// Key names (Enter, C-c) or text to type.
        #[arg(required = true, allow_hyphen_values = true)]
        keys: Vec<String>,
    },
    /// Print what a pane opened with `open --detached` shows.
    CapturePane {
        /// The pane id that `open --detached` printed, such as %12.
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
        /// Ignored; accepted for compatibility with tmux (the text is
        /// always printed).
        #[arg(short = 'p')]
        print: bool,
        /// Also print this many lines of scrollback.
        #[arg(short = 'S', value_name = "LINES", default_value_t = 0)]
        history: u32,
        /// Print JSON that includes the cursor position, size and state.
        #[arg(long)]
        json: bool,
    },
    /// Close a pane opened with `open --detached`.
    KillPane {
        /// The pane id that `open --detached` printed, such as %12.
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
    },
    /// Name the tab a pane is in.
    ///
    /// For a pane opened with `open --detached` (any pane, with
    /// `all_panes` under `[control]`). With --reset the tab is called after
    /// its program again.
    RenameTab {
        /// The pane id, such as %12. Without it, the pane this runs in.
        #[arg(short = 't', value_name = "PANE")]
        pane: Option<String>,
        /// Take the name away: the tab is called after its program's
        /// title, or what runs in it.
        #[arg(long, conflicts_with = "to")]
        reset: bool,
        /// The tab's new name.
        #[arg(value_name = "NAME", required_unless_present = "reset")]
        to: Option<String>,
    },
    /// Wait until a pane shows text, goes quiet or changes state.
    ///
    /// For a pane opened with `open --detached`. Give exactly one of
    /// --text, --quiet and --state. Exits 0 when the condition is met, 124
    /// on timeout.
    WaitFor {
        /// The pane id that `open --detached` printed, such as %12.
        #[arg(short = 't', value_name = "PANE")]
        pane: String,
        /// Wait until the screen shows this text.
        #[arg(long)]
        text: Option<String>,
        /// Wait until nothing has been printed for this many milliseconds.
        #[arg(long, value_name = "MILLISECONDS")]
        quiet: Option<u64>,
        /// Wait until the pane is in this state: connecting, local, ssh,
        /// agent, reconnecting or dead.
        #[arg(long)]
        state: Option<String>,
        /// Give up after this many seconds.
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u64,
    },
    /// Run a command on a host and print its output.
    ///
    /// Without a terminal: `peermux run 'bastion>db' -- uptime`. It never
    /// prompts. If a host needs a password, open it in peermux first, or
    /// pass --wait-auth. Exits with the command's status; 124 on timeout,
    /// 255 if it could not connect.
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
        /// A host, user@host, a bastion>host chain, +alias or local.
        target: String,
        /// The command and its arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Copy files between this machine and hosts, or from host to host.
    ///
    /// A path on a host is written TARGET:PATH, where the target is
    /// anything a tab accepts (db, user@db:2200, 'bastion>db', +alias); a
    /// path without a host is on this machine (./a:b for a name with a
    /// colon). On a host a path that does not start with / is in the home
    /// directory. If the last path is a directory the copies go into it;
    /// otherwise it is the new name. What arrives takes its place only
    /// when all of it is there. Never asks for a password: see --wait-auth.
    /// Exits 255 if a host could not be reached.
    Cp {
        /// Copy directories, with all that is in them (needs tar on both ends).
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Replace a file that is already there; copy into a directory
        /// that is already there.
        #[arg(short = 'f', long)]
        force: bool,
        /// When a host wants a password or another answer: open it as a
        /// tab in the running peermux and wait for you to sign in there.
        #[arg(long)]
        wait_auth: bool,
        /// Print one JSON object saying what was copied.
        #[arg(long)]
        json: bool,
        /// What to copy, then where to.
        #[arg(required = true, num_args = 2.., value_name = "PATH")]
        paths: Vec<String>,
    },
    /// List the hosts and aliases you can open.
    ///
    /// The aliases you saved and the hosts of your SSH config.
    Hosts {
        /// Print the list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List, save, rename or delete aliases.
    ///
    /// An alias is a saved name for a route, used as +name. With no
    /// subcommand, lists them.
    Alias {
        /// Print the list as JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        cmd: Option<AliasCmd>,
    },
    /// Serve these commands to AI clients as an MCP server.
    ///
    /// The commands for programs (run, hosts, ls, open --detached,
    /// send-keys, capture-pane, wait-for, kill-pane) become tools of a
    /// Model Context Protocol server on standard input and output.
    Mcp,
    /// Serve peermux to a browser.
    ///
    /// The same sessions, tabs and keys. It prints its address and the
    /// passphrase to sign in with. Anyone with the passphrase can run
    /// commands as you, on this machine and on every host you can reach.
    Web {
        /// The address and port to listen on, instead of `[web] listen`
        /// (127.0.0.1:7717).
        #[arg(long, value_name = "ADDR:PORT")]
        listen: Option<String>,
        /// Print the passphrase a browser can sign in with now, and nothing
        /// else, and exit.
        #[arg(long, conflicts_with_all = ["listen", "new_passphrase", "browsers", "sign_out"])]
        passphrase: bool,
        /// With --passphrase: on a second line, how long it is still valid.
        #[arg(short, long, requires = "passphrase")]
        verbose: bool,
        /// Make a new passphrase now, sign every browser out, and exit.
        #[arg(long, conflicts_with_all = ["listen", "browsers", "sign_out"])]
        new_passphrase: bool,
        /// List the browsers signed in to the running `peermux web`, and exit.
        #[arg(long, alias = "sessions", conflicts_with_all = ["listen", "sign_out"])]
        browsers: bool,
        /// Sign a browser out, by its number in the --browsers list, or all.
        #[arg(long, value_name = "N|all", conflicts_with = "listen")]
        sign_out: Option<String>,
        /// Stop the running `peermux web`, and exit.
        #[arg(long, conflicts_with_all = ["listen", "passphrase", "new_passphrase", "browsers", "sign_out"])]
        stop: bool,
        /// Started from inside peermux: print nothing, end with the server.
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Stop the server and everything in it.
    KillServer,
    /// Start the server again, as the installed version, keeping what runs in it.
    RestartServer,
    /// Have the server and its clients read the settings again.
    ReloadConfig,
    /// Have the server take the settings from another file until it stops
    /// (without a file: from the usual one again).
    LoadConfig {
        #[arg(value_name = "FILE")]
        path: Option<std::path::PathBuf>,
    },
    /// Write down what a pane prints, until told to stop.
    ///
    /// A cast (asciicast v2) that `peermux play` shows again, or with
    /// --text the printed lines alone. What is typed is not recorded. For
    /// a pane opened with `open --detached` (or any pane, with `all_panes`
    /// under `[control]`). Prints the file.
    Record {
        /// The pane id, such as %12. Without it, the pane this runs in.
        #[arg(short = 't', value_name = "PANE")]
        pane: Option<String>,
        /// The printed text alone, a line at a time, without colours or
        /// what full-screen programs draw.
        #[arg(long)]
        text: bool,
        /// Stop the recording of that pane.
        #[arg(long, conflicts_with_all = ["text", "file"])]
        stop: bool,
        /// The file to write, which must not exist (default: a new file
        /// in the recordings folder of peermux's state directory).
        #[arg(value_name = "FILE")]
        file: Option<std::path::PathBuf>,
    },
    /// Show a recorded cast again.
    ///
    /// Nothing in the file can reach the clipboard, ask the terminal a
    /// question or change how keys and the mouse are reported.
    Play {
        /// How many times as fast as it was.
        #[arg(short = 's', long, value_name = "TIMES", default_value_t = 1.0)]
        speed: f64,
        /// Never wait longer than this many seconds between two pieces.
        #[arg(short = 'i', long, value_name = "SECONDS")]
        idle: Option<f64>,
        /// Print what it printed as text alone, at once.
        #[arg(long)]
        text: bool,
        /// A cast written by `record`.
        #[arg(value_name = "FILE")]
        file: std::path::PathBuf,
    },
    /// Open a saved layout as a new session and attach to it; without a
    /// name, list the layouts (they are saved with `save-layout NAME`
    /// inside peermux).
    Layout {
        /// The layout's name: letters, digits, - and _.
        #[arg(value_name = "NAME")]
        layout: Option<String>,
        /// Attach even though this terminal is already a peermux pane.
        #[arg(long)]
        nest: bool,
    },
    /// Say how this installation is: the program, the running server,
    /// what holds the panes, the settings and the folders; and for what
    /// is wrong, what to do about it. Exits 1 if something is.
    Doctor {
        /// Print it as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a completion script for a shell.
    ///
    /// bash: `source <(peermux completions bash)` in ~/.bashrc (with bash
    /// 3, as on a Mac, write it to a file and source that). zsh: the same
    /// line in ~/.zshrc, after compinit. fish:
    /// `peermux completions fish > ~/.config/fish/completions/peermux.fish`.
    Completions { shell: complete::Shell },
    /// Print the manual page (`peermux man > peermux.1`, then `man ./peermux.1`; or into a man1 folder).
    Man,
    /// The words a completion script asks for.
    #[command(hide = true)]
    CompleteWords { kind: complete::Words },
    /// Copy peermux to a host so its panes survive disconnects.
    Install {
        /// A host, user@host, a bastion>host chain or +alias.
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
        /// For this machine's own panes.
        #[arg(long)]
        hold: bool,
    },
}

#[derive(Subcommand)]
enum AliasCmd {
    /// List the aliases.
    Ls {
        /// Print the list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Save a route (host, bastion>host or +alias>host) under a name.
    Add {
        /// Replace an alias of that name.
        #[arg(short = 'f')]
        force: bool,
        /// The name to save it under, used later as +name.
        alias: String,
        /// A host, user@host, or a chain such as bastion>host.
        route: String,
    },
    /// Delete an alias.
    Rm {
        /// The alias to delete, without the +.
        alias: String,
    },
    /// Rename an alias.
    Mv {
        /// The alias as it is named now.
        old: String,
        /// Its new name.
        new: String,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let res = match cli.cmd.unwrap_or(Cmd::Attach { target: None, nest: false }) {
        Cmd::Attach { target, nest } => client::attach(&cli.name, cli.nest || nest, target.map_or(SessionReq::Default, SessionReq::Named)).await,
        Cmd::New { session, nest } => client::attach(&cli.name, cli.nest || nest, SessionReq::New(session)).await,
        Cmd::Ls { json: false } => client::list(&cli.name).await,
        Cmd::Ls { json: true } => control::cli_tree(&cli.name).await,
        Cmd::Open { target, detached: true, session, json, .. } => control::cli_open(&cli.name, &target, session, json).await,
        Cmd::Open { target, absolute, .. } => client::open(&cli.name, &target, absolute).await,
        Cmd::SendKeys { pane, literal, keys } => control::cli_keys(&cli.name, &pane, &keys, literal).await,
        Cmd::CapturePane { pane, history, json, .. } => control::cli_capture(&cli.name, &pane, history, json).await,
        Cmd::KillPane { pane } => control::cli_kill(&cli.name, &pane).await,
        Cmd::RenameTab { pane, reset, to } => control::cli_rename(&cli.name, pane, if reset { String::new() } else { to.unwrap_or_default() }).await,
        Cmd::WaitFor { pane, text, quiet, state, timeout } => match control::cli_wait(&cli.name, &pane, text, quiet, state, timeout).await {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e),
        },
        Cmd::Run { target, command, timeout, wait_auth, json } => match run::cli(&cli.name, &target, &command, timeout, wait_auth, json).await {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e),
        },
        Cmd::Cp { recursive, force, wait_auth, json, paths } => match transfer::cli(&cli.name, &paths, recursive, force, wait_auth, json).await {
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
        Cmd::Web { passphrase: true, verbose, .. } => web::admin(&cli.name, web::Admin::Show { until: verbose }).await,
        Cmd::Web { new_passphrase: true, .. } => web::admin(&cli.name, web::Admin::Renew).await,
        Cmd::Web { browsers: true, .. } => web::admin(&cli.name, web::Admin::Sessions).await,
        Cmd::Web { sign_out: Some(which), .. } => web::admin(&cli.name, web::Admin::SignOut(which)).await,
        Cmd::Web { stop: true, .. } => web::admin(&cli.name, web::Admin::Stop).await,
        Cmd::Web { listen, background, .. } => web::serve(&cli.name, listen, background).await,
        Cmd::KillServer => client::kill_server(&cli.name).await,
        Cmd::RestartServer => client::restart_server(&cli.name).await,
        Cmd::ReloadConfig => client::config(&cli.name, None).await,
        Cmd::LoadConfig { path } => client::config(&cli.name, Some(path.map(|p| client::full_path(&p.to_string_lossy())))).await,
        Cmd::Record { pane, text, stop, file } => {
            control::cli_record(&cli.name, pane, text, stop, file.map(|f| f.to_string_lossy().into_owned())).await
        }
        Cmd::Play { speed, idle, text, file } => record::play(&file, speed, idle, text).await,
        Cmd::Layout { layout, nest } => control::cli_layout(&cli.name, layout, cli.nest || nest).await,
        Cmd::Doctor { json } => match doctor::cli(&cli.name, json).await {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e),
        },
        Cmd::Completions { shell } => complete::script(shell, Cli::command()),
        Cmd::Man => complete::man(Cli::command()),
        Cmd::CompleteWords { kind } => {
            complete::words(&cli.name, kind).await;
            Ok(())
        }
        Cmd::Install { target, binary } => install::install(&target, binary).await,
        Cmd::Server => server::run(&cli.name).await,
        Cmd::Agent { probe: true, .. } => {
            agent::probe();
            Ok(())
        }
        Cmd::Agent { daemon: true, hold, .. } => agent::daemon(hold).await,
        Cmd::Agent { hold, .. } => agent::stdio(hold).await,
    };
    if let Err(e) = res {
        eprintln!("peermux: {e:#}");
        std::process::exit(1);
    }
}
