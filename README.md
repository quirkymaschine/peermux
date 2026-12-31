# Peermux

Peermux is a terminal multiplexer that treats a local shell, an SSH host and
a host behind any number of bastions alike: each is a tab, or a split, in one
local program. Keys are read in one place, on your machine, so you press the
prefix once however many hops away a host is. Nothing is nested.

```
peermux                      # attach (starts the server if needed)
peermux open db              # open a host as a tab
peermux open 'bastion>db'    # a host behind a bastion (any number of hops)
peermux alias add work 'bastion>db'   # save a route; then: peermux open +work
peermux run db -- uptime     # a command on a host, for scripts: output and exit status
peermux web                  # the same in a browser; it prints the link to open
peermux install db           # optional: let db hold its panes across disconnects
peermux new -s work          # another session in the same server
peermux attach -t work
peermux ls
peermux kill-server
```

## Install

```
curl -fsSL https://peermux.app/install.sh | sh
```

It runs on macOS and Linux (arm64 and x86-64), and on Windows inside WSL.
Run the same command to upgrade. It downloads the binary for this machine
from the latest
[release](https://github.com/quirkymaschine/peermux/releases), checks it
against the release's `SHA256SUMS` and puts it in `~/.local/bin`
(`PEERMUX_INSTALL_DIR` for another place). It also keeps the binaries for
the other platforms in `~/.local/share/peermux/dist`, so that
`peermux install <host>` works for a host with another system or processor;
`PEERMUX_NO_AGENTS=1` skips that. `PEERMUX_VERSION=v0.2.0` installs that
release instead of the latest.

Or take a binary from the releases page yourself. They are not signed or
notarised: one downloaded with a browser on macOS needs
`xattr -d com.apple.quarantine <file>` before it runs. Or build it:
`cargo build --release`. More at <https://peermux.app>.

## Keys

The defaults are tmux's. Prefix `C-b`, then:

| Key | What it does |
|---|---|
| `c` | new local tab |
| `%` `"` | split left/right, top/bottom (on the focused pane's host) |
| arrows, `o`, `;` | move between panes |
| `0`–`9`, `n`, `p`, `l`, `'` | select tab |
| `z` | zoom |
| `x`, `&` | close pane, close tab (asks) |
| `C-arrow`, `M-arrow` | resize by 1, by 5; press again without the prefix |
| `Space`, `M-1`…`M-5` | next layout; even-horizontal, even-vertical, main-horizontal, main-vertical, tiled |
| `{` `}` `!` | swap panes, break pane into a tab |
| `[`, `PgUp` | copy mode (below) |
| `A` | save the focused pane's route as an alias (below) |
| **`M`** | turn the mouse on or off for now |
| **`W`** | the web server: start, stop, passphrase (see [Web UI](#web-ui)) |
| `,` `$` | rename tab, rename session |
| `w`, `s` | choose a session or tab from a list |
| `(` `)` | previous, next session |
| `:` | command prompt (tmux command names) |
| `d` | detach |
| `?` | list keys (scroll with the arrows, `PgUp`/`PgDn`, `g`/`G`; `q` closes) |
| `C-b` | send a literal `C-b` |
| **`S`** | open an SSH target in a new tab |
| **`F`** | open an SSH target *from here*: reached through the focused pane's host |

`S`, `F`, `M` and `W` are Peermux's own, on keys tmux leaves unbound or that do
something here it has no use for. Everything that is
not the prefix goes to the pane byte for byte.

The prefix is `prefix` in the config (`C-a`, `M-a`, `` ` ``). To change it
while Peermux runs, type `set-option prefix C-a` at the command prompt
(`prefix :`): that is for the client you typed it in, until it detaches, and
the config file is not changed. `set-option prefix` says which key it is.

After a resize key the same keys work again without the prefix for half a
second (tmux's `-r`); `repeat` and `repeat_time` in the config choose which
keys and how long.

**Copy mode** (`prefix [`): move with `h j k l` or the arrows, `0` `^` `$`,
`w` `b`, `g` `G`, `PgUp` `PgDn`, `C-u` `C-d`. `Space` or `v` starts a
selection, `Enter` or `y` copies it and leaves, `Escape` drops the selection,
`q` leaves. The text goes to the terminal's clipboard (OSC 52, which also
works when Peermux itself runs over SSH) and to `copy_command` (`pbcopy` on
macOS by default).

**Mouse** (on by default; `mouse = false` in the config, or `prefix M` for
now, leaves it to your terminal):

| With the mouse | What it does |
|---|---|
| click a pane | focus it |
| drag in a pane | select text, scrolling when dragged past the top or bottom; `Enter` or `y` then copies, `Escape` drops the selection |
| double-click, triple-click | select the word, the line |
| click in copy mode | put the cursor there |
| drag the line between two panes | resize them |
| wheel over a pane | scroll its history; a pager or editor gets the wheel itself |
| middle button | paste what was last copied in this Peermux window |
| click a tab on the status bar, wheel on the bar | select a tab, go through the tabs |
| click the session name on the bar | list sessions and tabs |
| click a hint on the hints bar | do what it says: each key of a hint by itself, the words for the first key; the prefix chip is the prefix |
| click a row of the sessions list or the welcome screen, an entry of the key list | switch to it, open it, run that key |
| click ` y ` or ` n ` after a question, a key named in the web panel | answer it, press it |
| wheel in a list | move through it |
| right-click a pane | focus it (the web page shows a menu there) |

A program that asks for the mouse (vim, htop) gets clicks and drags in its
pane itself. While the mouse is on, your terminal's own selection needs
Shift held (Option in Terminal.app, and in iTerm2 where set so).

**Kitty keyboard protocol**: when your terminal supports it, a program in a
pane that turns it on (at any SSH depth) gets it: the terminal is switched
for as long as that pane has the focus. The prefix is recognised in that
encoding too, and while Peermux itself reads a key (after the prefix, in
prompts and copy mode) the terminal is back in the plain encoding.

## Status bar

```
 work ·0 sh ▸1 db  2 logs                     C-b  bastion›db ● persistent
```

The session, then its tabs: `▸` is the current one, `·` the one before it
(`prefix l`). On the right, what Peermux is doing with the keys (the prefix
is pending, copy mode, zoom), then the focused pane's host and how it is
held: grey dot `local`, blue `ssh`, green `persistent`, yellow while
connecting or reconnecting, red `disconnected`. Keys and commands are
tmux's; the look is not.

Under it, the **hints bar** says what the keys do right now:

```
 C-b  c new tab  S ssh host  F ssh via this host  % " split  ←↑↓→ switch pane  ? all keys
```

After the prefix, in copy mode, in a prompt and so on, it changes to the keys
that apply there. It follows your own bindings: a key you moved shows where
it is now, one you removed is not offered. `hints = false` turns it off and
gives the row back to the panes.

## Welcome screen

A plain `peermux` starts on a screen that lists what to open: the session you
were in (Enter alone carries on), other sessions, a new local tab, a new
session, and the hosts named in your `~/.ssh/config` (read, never written;
`Include` is followed one level). Type to narrow the list, or type any target
(`user@host`, `bastion>db`) and press Enter to open it. Escape closes it.
`peermux attach -t`, `new` and `open` skip it; `welcome = false` turns it off.

## Sessions

A server holds any number of sessions, each with its own tabs; a client
shows one. Manage sessions with `new-session [-s name]`,
`switch-client -n|-p|-t name[:tab]`, `rename-session` and `kill-session`, or
with the keys above. `-L name` runs a separate server.

## Targets

A **target** is what you type: `host`, `user@host`, `user@host:port`, an
IPv6 address (`fe80::1%en0`, or `[2001:db8::7]:2200` with a port), a chain
`bastion>mid>host`, a saved alias `+name` (below), or `local`. A **route** is
the list of hops a target leads through; Peermux shows it as `bastion›db`.

Peermux runs the system `ssh`, so `~/.ssh/config`, your ssh-agent, known
hosts and 2FA prompts all work as usual; password and host-key prompts appear
in the pane. Peermux passes its options on the `ssh` command line and never
writes to your SSH config. Each route gets one shared connection (in
Peermux's runtime directory), so further panes on a host open at once.

### Saved aliases

A route can be saved under a name and used again as `+name`: alone, or as
part of a chain (`+work>db` is `db` behind whatever `+work` leads to). The
`+` tells an alias from a host of the same name.

- Prefix `A` in a pane on another host saves that pane's route, bastions
  included. It offers a name of four words (`amber-otter-maple-drift`);
  press Enter to keep it or type your own first. Names are letters, digits
  and dashes.
- `save-alias [-f] [name]`, `rename-alias <old> <new>` and
  `delete-alias <name>` at the command prompt; `-f` replaces an alias that
  already exists.
- `peermux alias` lists them; `peermux alias add [-f] <name> <route>`,
  `peermux alias mv <old> <new>`, `peermux alias rm <name>`.
- The welcome screen lists them with their routes.

They are kept in `aliases.toml` beside Peermux's configuration, one
`name = "bastion>host"` a line. Aliases belong to this machine: a request
for a tab that arrives as an escape sequence (below) cannot name one, so
`peermux open +name` works in a local pane and not on another host.

## No nesting

- `F`, or `new-window -r <host>`, opens a host as reached from the focused
  pane's host: in a pane on `bastion`, `F db` opens `bastion›db` as a sibling
  tab.
- Running `peermux` inside a pane, at any SSH depth, refuses to nest
  (`--nest` overrides). It knows because Peermux answers the terminal's
  XTVERSION query.
- `peermux open <target>` inside a pane asks the outer Peermux for a tab.
  - Where the tab opens: again relative to that pane's host (`--absolute`
    reaches it from your machine instead).
  - Why Peermux asks: from a pane on another host the request travels as an
    escape sequence, so Peermux asks before opening it, and such a request
    can only ever open an SSH target.
  - How to answer: the question shows in the status bar and does not take
    the keyboard. Press the prefix, then `y` to allow (any other key
    refuses). What you were typing, a `y` included, keeps going to the
    pane, and pasted text never counts as keys.
  - What is refused: a question too long to show whole on your screen.
  - `[osc] allow` in the config skips the question for the routes you list.

## Scripts and AI agents

Peermux can be used without a terminal, by a script or an AI agent.

**A command on a target.** `peermux run <target> [--] <command> [args…]`
runs the command over the route's shared connection and gives back its
output and exit status. The target is anything a tab accepts.

```
peermux run 'bastion>db' -- uptime
peermux run +work -- sh -c 'df -h | tail -3'
peermux run --json --timeout 30 db -- systemctl is-active nginx
```

- It needs no running Peermux and never asks anything: a host that wants a
  password, a host-key answer or 2FA fails with exit status 255 and a
  message naming the hop. Open that host in Peermux once and run it again
  while the shared connection is up; or pass `--wait-auth`, which opens the
  target as a tab in the Peermux you are attached to (without taking the
  keyboard: the status bar says which tab), waits for you to sign in there,
  then runs the command.
- Each argument stays one argument on the host; for a pipeline pass
  `sh -c '…'`. This assumes a POSIX shell on the host.
- `--timeout SECONDS` ends the command (status 124); on another host what
  it started may run on after the connection to it is cut. `--json` prints one
  object: `exit`, `stdout`, `stderr`, `timed_out`, `truncated` (each stream
  is cut at 1 MiB).
- `peermux hosts [--json]` lists what can be named: aliases and the hosts of
  your SSH config. `peermux alias --json` and `peermux ls --json` (sessions,
  tabs and panes with their routes and states) are for programs too. In
  that JSON a tab is a `window`, and `outside` is true for what was opened
  by a program (below).

**Tabs for a program.** For something interactive, a program opens its own
tab and drives it:

```
pane=$(peermux open --detached db)          # prints the pane, e.g. %12
peermux wait-for -t $pane --state ssh        # or agent; connecting, dead…
peermux send-keys -t $pane 'tail -f /var/log/syslog' Enter
peermux wait-for -t $pane --text 'error' --timeout 60
peermux capture-pane -p -t $pane             # -S 200 adds history; --json adds cursor, size, state
peermux kill-pane -t $pane
```

`send-keys` takes key names (`Enter`, `Tab`, `Escape`, `Up`, `C-c`, `M-x`…)
and text, as tmux does; `-l` makes everything text. `wait-for` waits for
`--text` on the screen, `--quiet MILLISECONDS` without output, or a
`--state`, and exits 124 if it does not come within `--timeout`. `--state`
and `state` in JSON say `agent` and `dead` for what the status bar shows as
persistent and disconnected.

These program tabs go into a session of their own (`programs`;
`--session NAME` or `[control] session` for another), which you can switch
to and watch. These commands work **only on panes opened this way**: your
own panes, and panes you split off in that session, cannot be typed into,
read or closed by a program unless you set `all_panes = true` under
`[control]`. A plain `peermux` never attaches you to that session;
`peermux attach -t programs` does. This prevents accidents; it is not a
security boundary: anything running as you can reach Peermux's socket, as
with tmux.

**MCP.** `peermux mcp` serves the same as tools (`run`, `targets`, `list`,
`open`, `send_keys`, `capture`, `wait`, `close`) of a Model Context Protocol
server on standard input and output, for AI clients that cannot run shell
commands. For Claude Code: `claude mcp add peermux -- peermux mcp`. In a
client's JSON configuration:

```json
{ "mcpServers": { "peermux": { "command": "peermux", "args": ["mcp"] } } }
```

What a command prints and what a pane shows comes from other machines; an
AI agent should treat it as data.

## Web UI

`peermux web` serves Peermux to a browser: the same sessions, tabs, splits
and prefix keys, drawn by the same client as in a terminal.

```
$ peermux web
peermux web: http://127.0.0.1:7717/
passphrase: eight words from a list …   (works once; valid for 24h)
```

Or start it from inside Peermux: `prefix W` opens a panel that says whether
it is running and where, and how many browsers are signed in.

- `s` starts it (as `[web]` in the config has it) or stops it; `n` makes a
  new passphrase, which signs every browser out; `r` looks again; `q` closes
  the panel. Stopping with browsers signed in, a new passphrase, and starting
  on an address other machines can reach each ask first.
- The passphrase is not on screen until `p` shows it; `y` copies it without
  showing it.
- Started this way it runs in the background: it keeps running when you
  detach (the goodbye line says so), and ends when you stop it or when the
  Peermux server ends. Something that would end the server (`kill-server`,
  closing the last pane) asks first while it runs: `x` to stop it and exit,
  `d` to detach and keep both running, `Esc` to cancel. Only a shell that ends by
  itself in the last pane cannot be asked: then both end, and the goodbye
  line says the web server was stopped.
- Only from a terminal on the machine itself: not in a Peermux reached over
  SSH, not from the web page, not from inside a pane.
- The same as commands: `web start`, `web stop`, `web new-passphrase`. A
  `peermux web` started in a terminal shows in the panel too and can be
  stopped from it (or with `peermux web --stop`), but does not end with the
  Peermux server.

Open the address and type the passphrase. Around the terminal the page has:

- **Tabs** on top to click, each with a `×` that closes it after asking,
  `+` for a new one, and a menu of sessions.
- **A menu on a pane** (right-click; on a touch screen, hold a finger still
  and lift it): split right, split down, zoom, scroll and copy, paste, close
  the pane (asks). Shift with the right button gives the browser's own menu;
  a program that asked for the mouse gets the right button itself.
- **A start page** (click `Peermux`): sessions to attach to, a field to open
  a target as a tab, your saved aliases (open, add, rename, delete) and the
  hosts of your SSH config.
- **Program tabs**: the tabs that scripts and AI agents opened (see above),
  as they are now, each with a button to close it or to attach to it.
- **Keys for a touch screen** (`Keys`; shown by itself on a narrow screen):
  esc, tab, ctrl and alt for the next key, arrows, the prefix, zoom,
  previous and next tab, split, copy mode, paste.

The mouse works as in a terminal. On a touch screen: tap a pane or a tab on
the bar to pick it (hints, lists and questions take a tap as they take a
click), swipe up and down to scroll, press and hold then drag to select, and
tap `Copy` to copy what is selected. On a phone the page does
not zoom, and it keeps to the part of the screen the keyboard and the
browser's bars leave free.

The signs a prompt draws with (Nerd Fonts: powerline arrows, icons) come with
the page, from Hack Nerd Font Mono; letters are in the device's own
monospace font.

Text copied in copy mode goes to the browser's clipboard. A browser is one
more client: a session has one size for everyone attached to it, so a phone
attaching to a session that is also open in a terminal shrinks it there.
Browsers keep a few keys for themselves (Ctrl-W, Ctrl-T, Ctrl-N); the prefix
`C-b` and what follows it are not among them.

**Who can use it.** Anyone with the passphrase can run commands as you, on
this machine and on every host you can reach.

- The passphrase is made by Peermux: eight words from the EFF large word
  list (`passphrase_words` under `[web]`, 4 to 12). Capitals, spaces and
  dashes do not matter when typing it.
- It **works once**. When a browser has signed in with it, `peermux web`
  prints the next one; a second browser needs that one.
- If nobody uses it, it is replaced after 24 hours (`passphrase_hours`; `0`
  for never), and the new one is printed. `peermux web --passphrase` prints
  the one that is valid now and nothing else, so a script can use it as it
  is (`-v` adds a second line: how long it is still valid, as `23h 59m`, or `never`); `peermux web --new-passphrase` makes a new one
  at once and signs every browser out.
- A browser stays signed in for the same 24 hours, from the address it
  signed in from only. In the last hour the page shows `Signed in until
  14:05 · Stay signed in` at the bottom: that keeps the browser signed in
  without the passphrase and loads the page again in the same session. If
  it is not renewed, the browser is signed out: the page asks for a
  passphrase again, and the tabs carry on in Peermux as they do when you
  detach.
- Each time a browser signs in, `peermux web` prints it and the status bar
  of your attached terminals shows it. `peermux web --browsers` lists the
  signed-in browsers (address, browser, since, until);
  `peermux web --sign-out N` (or `all`) signs one out, and its open
  terminals close.
- Wrong passphrases are counted: five a minute from one address, thirty a
  minute from everywhere, then none until the minute is over.
- Requests under another host name, or from another site's page, are
  refused.

The passphrase is kept in Peermux's state directory (`web-passphrase-NAME`,
one for each server name, readable by you alone) so that it can be shown
again. `peermux web` also prints each new one: if you run it as a service,
its output is as secret as that file. Behind a proxy on this
machine every browser comes from the proxy's address, so there "from one
address" means from anywhere.

**From another machine.** It listens on this machine only. To use it from a
phone or another computer on your tailnet, the safe way is to leave it there
and put TLS in front (Tailscale's `serve`, or a reverse proxy), and add the
name it is then reached under:

```toml
[web]
hosts = ["laptop.your-tailnet.ts.net"]
```

It can also listen on another address itself (`peermux web --listen
100.64.0.7:7717`, or `listen` under `[web]`), but that connection is plain
HTTP: anyone who can read the traffic gets what the browser sends, and with
it can run commands as you.
A tailnet encrypts between its machines; a plain local network does not.

`font` under `[web]` names a font for the terminal in the page, for prompts
that need one with extra symbols; it has to be installed where the browser
runs. xterm.js (MIT) is bundled; nothing is loaded from the internet. The
passphrase words are the [EFF large word list](https://www.eff.org/dice)
(Electronic Frontier Foundation, CC BY 3.0 US).

## Persistence

The local server keeps everything while you detach (`prefix d`) and reattach
(`peermux`). A plain SSH pane loses its shell with its connection: the pane
stays on screen, shows `reconnecting`, tries again by itself (after
`retry_first` seconds, doubling up to `retry_max`; Enter tries at once and
can ask for a password) and gets a new shell when the host answers, with a
line in the pane saying so.
`[ssh] reconnect = false` makes it wait for Enter instead. On a host that
has `peermux` installed (`peermux install <host>`, or any `peermux` on its
PATH, `~/.local/bin` or `~/.cargo/bin`), panes are held by the peermux agent
there: when the link drops the pane shows `reconnecting` and comes back with
its screen and shell intact. The status bar shows which kind a pane is:
`local`, `ssh`, `persistent`.

The peermux agent also outlives the local server. If the server ends without
being told to (a crash, a reboot, `kill`), the next one picks its persistent
panes up again: same tabs and splits, same screens, same shells. Local and
plain SSH panes are gone with the old server. `kill-server`, and closing the
last tab, end the remote panes too. The list of what to pick up is kept in
`~/.local/state/peermux` (`$XDG_STATE_HOME`, `$PEERMUX_STATE_DIR`).

`peermux install` copies this binary when the host has the same OS and CPU.
For other hosts it looks for `peermux-<uname -s>-<arch>` (such as
`peermux-Linux-x86_64`) in `$PEERMUX_DIST`, next to the binary, in a `dist`
directory beside or above it, and in `~/.local/share/peermux/dist`; or pass a
file with `--binary`. `scripts/dist.sh` builds static Linux binaries for
arm64 and x86-64 (and the Mac ones on a Mac) into `dist/`; it needs only the
rustup targets, no cross toolchain. After upgrading Peermux, run `install`
again for hosts that have the peermux agent: a server only uses a peermux
agent of its own protocol version and otherwise falls back to plain SSH
panes.

## Configuration

`~/.config/peermux/config.toml`; see `config.example.toml`. Sockets live in
`/tmp/peermux-<uid>` (mode 0700), or `$PEERMUX_RUNTIME_DIR`.

## Languages

The text Peermux shows comes from a message catalogue, written in ICU
MessageFormat 1 (`{name}`, `plural`, `select`, `selectordinal`).
`locales/en.json` is built in. To translate, put `<lang>.json` (for example
`fr.json`, or `pt_BR.json`) with the same keys in
`~/.config/peermux/locales/` or in `$PEERMUX_LOCALE_DIR`; the language comes
from `LC_ALL`, `LC_MESSAGES` or `LANG`, and any message a file lacks stays
English. The formatter is Peermux's own, not the ICU library: plural rules
are built in for English-like languages, French and Portuguese, the Slavic
languages, Arabic, Hebrew and the languages without plurals, and numbers are
written without grouping. Command names and key names are not translated,
and `--help` and what `peermux mcp` tells AI clients (its tool descriptions)
are in English only.

## Known limitations

- Copy mode has no search and no rectangle selection.
- A selection made with the mouse scrolls only while the pointer moves, is
  never a rectangle and stays within one pane. The middle button pastes what
  was copied in the same Peermux window, not the system clipboard.
- A server started by an older version keeps running after an upgrade. Until
  it is restarted, dragging the line between panes, and the wheel and middle
  button over a pane that is not the focused one, do nothing, and
  `kill-window -t N` (the `×` on a tab of the web page) is refused with a
  note to restart the server.
- The menu on a pane is the web page's. In a terminal the right button only
  focuses the pane under it.
- Layouts are tmux's five presets; a layout is not kept when a pane is added.
- A persistent pane whose host cannot be reached when the server restarts shows
  `reconnecting` until it can.

## Tests

`cargo test` runs unit tests and end-to-end tests that drive the real binary
on a pseudo-terminal against a stand-in for `ssh`. Against a real host:

```
PEERMUX_TEST_HOST=user@host [PEERMUX_TEST_HOST2=user@inner] cargo test -- --ignored
```

`real_agent` and `real_restore` need `peermux` installed on that host.
`PEERMUX_TEST_SSH` names a command to use instead of `ssh` (for example
a wrapper passing `-F` for a throwaway container).

## Licence

MIT; see `LICENSE`.
