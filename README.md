# Peermux

A terminal multiplexer in which a local shell, an SSH host, and a host behind
any number of bastions are all the same thing: a tab (or a split) of one local
program. Key bindings are interpreted in exactly one place, the local client,
so the prefix is pressed once whatever the depth. There is no nesting.

```
peermux                      # attach (starts the server if needed)
peermux open db              # open a host as a tab
peermux open 'bastion>db'    # a host behind a bastion (any number of hops)
peermux install db           # optional: let db hold its panes across disconnects
peermux kill-server
```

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
| `C-arrow`, `M-arrow` | resize by 1, by 5 |
| `{` `}` `!` | swap panes, break pane into a window |
| `[`, `PgUp` | scrollback (`k`/`j`, `PgUp`/`PgDn`, `g`/`G`, `q`) |
| `,` | rename window |
| `:` | command prompt (tmux command names) |
| `d` | detach |
| `?` | list keys |
| `C-b` | send a literal `C-b` |
| **`S`** | open an SSH target in a new window |
| **`F`** | open an SSH target *from here*: reached through the focused pane's host |

`S` and `F` are peermux's own, on keys tmux leaves unbound. Everything that is
not the prefix goes to the pane byte for byte.

## Targets

`host`, `user@host`, `user@host:port`, or a chain `bastion>mid>host`. Peermux
runs the system `ssh`, so `~/.ssh/config`, your agent, known hosts and 2FA
prompts all work as usual; password and host-key prompts appear in the pane.
Peermux passes its options on ssh's command line and never writes to your ssh
configuration. Each route gets one shared connection (in peermux's runtime
directory), so further panes on a host open at once.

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
  asks `y/n` before opening it, and such a request can only ever open an SSH
  target. `[osc] allow` in the config lifts the question per route.

## Persistence

The local server keeps everything while you detach (`prefix d`) and reattach
(`peermux`). A plain SSH pane dies with its connection (it stays on screen;
Enter reconnects). On a host that has `peermux` installed (`peermux install
<host>`, or any `peermux` on its PATH, `~/.local/bin` or `~/.cargo/bin`), panes
are held by an agent there: when the link drops the pane shows `reconnecting`
and comes back with its screen and shell intact. The status line shows which
kind a pane is: `local`, `ssh`, `agent`.

`peermux install` copies this binary when the host has the same OS and CPU;
otherwise build one for that host and pass `--binary`.

## Configuration

`~/.config/peermux/config.toml`; see `config.example.toml`. Sockets live in
`/tmp/peermux-<uid>` (mode 0700), or `$PEERMUX_RUNTIME_DIR`.

## Not there yet

- One session per server (`-L name` runs another server).
- No copy/selection in scrollback; use the terminal's own selection.
- The kitty keyboard protocol is not passed through to panes.
- No `next-layout`, `choose-tree`, or tmux's `-r` repeat for resize keys.

## Tests

`cargo test` runs unit tests and end-to-end tests that drive the real binary
on a pseudo-terminal against a stand-in for ssh. Against a real host:

```
PEERMUX_TEST_HOST=user@host [PEERMUX_TEST_HOST2=user@inner] cargo test -- --ignored real_ssh
```
