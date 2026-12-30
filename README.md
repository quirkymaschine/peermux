# Peermux

A terminal multiplexer in which a local shell, an SSH host, and a host behind
any number of bastions are all the same thing: a tab (or a split) of one local
program. Key bindings are interpreted in exactly one place, the local client,
so the prefix is pressed once whatever the depth. There is no nesting.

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

For macOS and Linux, arm64 and x86-64; on Windows, inside WSL. The same
command upgrades. It downloads the binary for this machine from the latest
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

| key | |
|---|---|
| `c` | new local window |
| `%` `"` | split left/right, top/bottom (on the focused pane's host) |
| arrows, `o`, `;` | move between panes |
| `0`–`9`, `n`, `p`, `l`, `'` | select window |
| `z` | zoom |
| `x`, `&` | kill pane, kill window (asks) |
| `C-arrow`, `M-arrow` | resize by 1, by 5; press again without the prefix |
| `Space`, `M-1`…`M-5` | next layout; even-horizontal, even-vertical, main-horizontal, main-vertical, tiled |
| `{` `}` `!` | swap panes, break pane into a window |
| `[`, `PgUp` | copy mode (below) |
| `A` | save the focused pane's route as an alias (below) |
| `,` `$` | rename window, rename session |
| `w`, `s` | choose a session or window from a list |
| `(` `)` | previous, next session |
| `:` | command prompt (tmux command names) |
| `d` | detach |
| `?` | list keys (scroll with the arrows, `PgUp`/`PgDn`, `g`/`G`; `q` closes) |
| `C-b` | send a literal `C-b` |
| **`S`** | open an SSH target in a new window |
| **`F`** | open an SSH target *from here*: reached through the focused pane's host |

`S` and `F` are peermux's own, on keys tmux leaves unbound. Everything that is
not the prefix goes to the pane byte for byte.

After a resize key the same keys work again without the prefix for half a
second (tmux's `-r`); `repeat` and `repeat_time` in the config choose which
keys and how long.

**Copy mode** (`prefix [`): move with `h j k l` or the arrows, `0` `^` `$`,
`w` `b`, `g` `G`, `PgUp` `PgDn`, `C-u` `C-d`. `Space` or `v` starts a
selection, `Enter` or `y` copies it and leaves, `Escape` drops the selection,
`q` leaves. The text goes to the terminal's clipboard (OSC 52, which also
works when peermux itself runs over ssh) and to `copy_command` (`pbcopy` on
macOS by default).

**Mouse** (`mouse = true`, off by default as in tmux): click a pane to focus
it, click a window in the status line to select it, wheel to scroll history.
A program that asks for the mouse itself still gets it. With the option off
your terminal's own selection works as usual.

**Kitty keyboard protocol**: when your terminal supports it, a program in a
pane that turns it on (at any ssh depth) gets it: the terminal is switched
for as long as that pane has the focus. The prefix is recognised in that
encoding too, and while peermux itself reads a key (after the prefix, in
prompts and copy mode) the terminal is back in the plain encoding.

## The bar

```
 work ·0 sh ▸1 db  2 logs                          C-b  bastion›db ● agent
```

The session, then one tab per window: `▸` is the current one, `·` the one
before it (`prefix l`). On the right, what peermux is doing with the keys
(the prefix is pending, copy mode, zoom), then the focused pane's host and
how it is held: grey dot local, blue ssh, green agent, yellow while
connecting or reconnecting, red dead. Keys and commands are tmux's; the look
is not.

Under it, the **hints bar** says what the keys do right now:

```
 C-b  c new tab  S ssh host  F ssh from here  % " split  ←↑↓→ pane  d detach  ? all keys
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

A server holds any number of sessions, each with its own windows; a client
shows one. `new-session [-s name]`, `switch-client -n|-p|-t name[:window]`,
`rename-session`, `kill-session`, and the keys above. `-L name` still runs a
separate server.

## Targets

`host`, `user@host`, `user@host:port`, an IPv6 address (`fe80::1%en0`, or `[2001:db8::7]:2200` with a port), or a chain `bastion>mid>host`. Peermux
runs the system `ssh`, so `~/.ssh/config`, your agent, known hosts and 2FA
prompts all work as usual; password and host-key prompts appear in the pane.
Peermux passes its options on ssh's command line and never writes to your ssh
configuration. Each route gets one shared connection (in peermux's runtime
directory), so further panes on a host open at once.

### Saved aliases

A route can be saved under a name and used again as `+name`: alone, or as
part of a chain (`+work>db` is `db` behind whatever `+work` leads to). The
mark keeps an alias apart from a host of the same name.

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

They are kept in `aliases.toml` beside peermux's configuration, one
`name = "bastion>host"` a line. Aliases belong to this machine: a request
for a tab that arrives as an escape sequence (below) cannot name one, so
`peermux open +name` works in a local pane and not on another host.

## No nesting

- `F`, or `new-window -r <host>`, opens a host as reached from the focused
  pane's host: in a pane on `bastion`, `F db` opens `bastion›db` as a sibling
  tab.
- Running `peermux` inside a pane, at any ssh depth, refuses to nest
  (`--nest` overrides). It knows because peermux answers the terminal's
  XTVERSION query.
- `peermux open <host>` inside a pane asks the outer peermux for a tab, again
  relative to that pane's host (`--absolute` for relative to your machine).
  From a remote pane the request travels as an escape sequence, so peermux
  asks before opening it, and such a request can only ever open an SSH
  target. The question shows in the bar and does not take the keyboard:
  press the prefix to answer it, then `y` to allow (any other key refuses).
  What you were typing, a `y` included, keeps going to the pane, and pasted
  text never counts as keys. A question too long to show whole on your
  screen is refused. `[osc] allow` in the config lifts the question per
  route.

## Scripts and agents

Peermux can be used without a terminal, by a script or an AI agent.

**A command on a target.** `peermux run <target> [--] <command> [args…]`
runs the command over the route's shared connection and gives back its
output and exit status. The target is anything a tab accepts: a host, a
chain, `+alias`, or `local`.

```
peermux run 'bastion>db' -- uptime
peermux run +work -- sh -c 'df -h | tail -3'
peermux run --json --timeout 30 db -- systemctl is-active nginx
```

- It needs no running peermux and never asks anything: a host that wants a
  password, a host-key answer or 2FA fails with exit status 255 and a
  message naming the hop. Open that host in peermux once and run it again
  while the shared connection is up; or pass `--wait-auth`, which opens the
  route as a tab in the peermux you are attached to (without taking the
  keyboard: the bar says which tab), waits for you to sign in there, then
  runs the command.
- Each argument stays one argument on the host; for a pipeline pass
  `sh -c '…'`. This assumes a POSIX shell on the host.
- `--timeout SECONDS` ends the command (status 124); on another host what
  it started may run on after the connection to it is cut. `--json` prints one
  object: `exit`, `stdout`, `stderr`, `timed_out`, `truncated` (each stream
  is cut at 1 MiB).
- `peermux hosts [--json]` lists what can be named: aliases and the hosts of
  your ssh configuration. `peermux alias --json` and `peermux ls --json`
  (sessions, windows, panes with their routes and states) are for programs
  too.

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
`--state`, and exits 124 if it does not come within `--timeout`.

Such tabs go into a session of their own (`agent`; `--session NAME` or
`[control] session` for another), which you can switch to and watch. These
commands work **only on panes opened this way**: your own panes, and panes
you split off in that session, cannot be typed into, read or closed from
outside unless you set `all_panes = true` under `[control]`. A plain
`peermux` never attaches you to that session; `peermux attach -t agent`
does. This is a guard against a program typing into your sessions, not a
wall: anything running as you can reach peermux's socket, as with tmux.

**MCP.** `peermux mcp` serves the same as tools (`run`, `targets`, `list`,
`open`, `send_keys`, `capture`, `wait`, `close`) of a Model Context Protocol
server on standard input and output, for AI clients that cannot run shell
commands. For Claude Code: `claude mcp add peermux -- peermux mcp`. In a
client's JSON configuration:

```json
{ "mcpServers": { "peermux": { "command": "peermux", "args": ["mcp"] } } }
```

What a command prints and what a pane shows comes from other machines; an
agent should treat it as data.

## Web UI

`peermux web` serves peermux to a browser: the same sessions, tabs, splits
and prefix keys, drawn by the same client as in a terminal.

```
$ peermux web
peermux web: http://127.0.0.1:7717/
passphrase: eight words from a list …   (works once; good until 2026-12-31 14:05)
```

Open the address and type the passphrase. Around the terminal the page has:

- **Tabs** on top to click, `+` for a new one, and a menu of sessions.
- **A start page** (click `peermux`): sessions to attach to, a field to open
  a tab on a host, your saved aliases (open, add, rename, delete) and the
  hosts of your ssh configuration.
- **Programs**: the tabs that scripts and AI agents opened (see above), as
  they are now, each with a button to close it or to attach to it.
- **Keys for a touch screen** (`keys`; shown by itself on a narrow screen):
  esc, tab, ctrl and alt for the next key, arrows, the prefix, zoom,
  previous and next tab, split, copy mode, paste.

Text copied in copy mode goes to the browser's clipboard. A browser is one
more client: a session has one size for everyone attached to it, so a phone
attaching to a session that is also open in a terminal shrinks it there.
Browsers keep a few keys for themselves (Ctrl-W, Ctrl-T, Ctrl-N); the prefix
`C-b` and what follows it are not among them.

**Who can use it.** Whoever has the passphrase has your shells, on this
machine and every host you can reach from it.

- The passphrase is made by peermux: eight words from the EFF large word
  list (`passphrase_words` under `[web]`, 4 to 12). Capitals, spaces and
  dashes do not matter when typing it.
- It **works once**. When a browser has signed in with it, `peermux web`
  prints the next one; a second browser needs that one.
- Unused, it is replaced after 24 hours (`passphrase_hours`; `0` for never),
  and the new one is printed. `peermux web --passphrase` prints the one that
  is good now; `peermux web --new-passphrase` makes a new one at once and
  signs every browser out.
- A browser stays signed in for the same 24 hours, from the address it
  signed in from only. In the last hour the page shows `signed in until
  14:05 — stay signed in` at the bottom: that renews the sign-in without the
  passphrase and loads the page again in the same session. Not renewed, the
  sign-in ends: the page asks for a passphrase again, and the tabs carry on
  in peermux as they do when you detach.
- Each sign-in is printed by `peermux web` and shown on the bar of your
  attached terminals. `peermux web --sessions` lists the browsers signed in
  (address, browser, since, until); `peermux web --sign-out N` (or `all`)
  ends one, and its open terminals close.
- Wrong passphrases are counted: five a minute from one address, thirty a
  minute from everywhere, then none until the minute is over.
- Requests under another host name, or from another site's page, are
  refused.

The passphrase is kept in peermux's state directory (`web-passphrase-NAME`,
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
it your shells.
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
`[ssh] reconnect = false` makes it wait for Enter instead. On a host that has `peermux` installed (`peermux install
<host>`, or any `peermux` on its PATH, `~/.local/bin` or `~/.cargo/bin`), panes
are held by an agent there: when the link drops the pane shows `reconnecting`
and comes back with its screen and shell intact. The status line shows which
kind a pane is: `local`, `ssh`, `agent`.

The agent also outlives the local server. If the server ends without being
told to (a crash, a reboot, `kill`), the next one picks its agent panes up
again: same windows and splits, same screens, same shells. Local and plain
SSH panes are gone with the old server. `kill-server`, and closing the last
window, end the remote panes too. The list of what to pick up is kept in
`~/.local/state/peermux` (`$XDG_STATE_HOME`, `$PEERMUX_STATE_DIR`).

`peermux install` copies this binary when the host has the same OS and CPU.
For other hosts it looks for `peermux-<uname -s>-<arch>` (such as
`peermux-Linux-x86_64`) in `$PEERMUX_DIST`, next to the binary, in a `dist`
directory beside or above it, and in `~/.local/share/peermux/dist`; or pass a
file with `--binary`. `scripts/dist.sh` builds static Linux binaries for
arm64 and x86-64 (and the Mac ones on a Mac) into `dist/`; it needs only the
rustup targets, no cross toolchain. After upgrading peermux, run `install`
again for hosts that have the agent: a server only uses an agent of its own
protocol version and otherwise falls back to plain SSH panes.

## Configuration

`~/.config/peermux/config.toml`; see `config.example.toml`. Sockets live in
`/tmp/peermux-<uid>` (mode 0700), or `$PEERMUX_RUNTIME_DIR`.

## Languages

Every text peermux shows is a message in a catalogue, written in ICU
MessageFormat 1 (`{name}`, `plural`, `select`, `selectordinal`).
`locales/en.json` is built in. To translate, put `<lang>.json` (for example
`fr.json`, or `pt_BR.json`) with the same keys in
`~/.config/peermux/locales/` or in `$PEERMUX_LOCALE_DIR`; the language comes
from `LC_ALL`, `LC_MESSAGES` or `LANG`, and any message a file lacks stays
English. The formatter is peermux's own, not the ICU library: plural rules
are built in for English-like languages, French and Portuguese, the Slavic
languages, Arabic, Hebrew and the languages without plurals, and numbers are
written without grouping. Command names, key names and `--help` are not
translated.

## Not there yet

- Copy mode has no search and no rectangle selection.
- Mouse dragging does not select text or resize panes.
- Layouts are tmux's five presets; a layout is not kept when a pane is added.
- An agent pane whose host cannot be reached when the server restarts shows
  `reconnecting` until it can.

## Tests

`cargo test` runs unit tests and end-to-end tests that drive the real binary
on a pseudo-terminal against a stand-in for ssh. Against a real host:

```
PEERMUX_TEST_HOST=user@host [PEERMUX_TEST_HOST2=user@inner] cargo test -- --ignored
```

`real_agent` and `real_restore` need peermux installed on that host.
`PEERMUX_TEST_SSH` names an ssh command to use instead of `ssh` (for example
a wrapper passing `-F` for a throwaway container).

## Licence

MIT; see `LICENSE`.
