<p align="center"><img src="web/icon.svg" width="160" height="160" alt="The Peermux logo: a prompt arrow and a cursor"></p>

<h1 align="center">Peermux</h1>

<h2 align="center">the *flattened* terminal multiplexer</h2>

I built this muxer because I want to control and copy text from my remote hosts from the same multiplexer, no matter how nested the connection gets.

https://peermux.app

## Install

```
curl -fsSL https://peermux.app/install.sh | sh
```

Supported architectures: macOS and Linux (arm64 and x86-64), and on Windows inside WSL.

## Features

- tmux-compatible keybindings
- Connect to SSH hosts straight from the program (uses ssh configs from the n-1'th host)
- **Chains**: Nested to the nth degree! The only thing stopping you is latency, realistically
- Aliases for chains
- A hints bar that shows the keys you tick in the list of keys (`prefix ?`, then `t` and Space)
- File transfer to, from and between hosts, through any chain (`peermux cp`, or `prefix U` / `prefix D` in a pane)
- Sessions that outlive the server: programs keep running across `restart-server` (an upgrade) or a crash, and the layout comes back after a reboot
- Settings changed inside peermux (`prefix e`) or in your editor (`edit-config -f`), in force when saved; `reload-config` and `load-config FILE` for a file changed elsewhere
- Tabs on the status line, on a line at the top, or in a column at the left or right (`tabs = "top"`, `"left"`, `"right"`)
- Search in what a pane printed (`prefix /`, or `/` in copy mode; `n` and `N` for the next one up and down)
- Marks on tabs you are not looking at: `+` when something was printed there, `!` for a bell
- Your own colours for the bars, lines and lists (`[theme]` in the settings)
- Completions for bash, zsh and fish (`peermux completions`), with your sessions, hosts and aliases; a manual page (`peermux man`)
- Typing into every pane of a tab at once (`sync-panes`)
- Layouts: a session's tabs, splits, hosts and directories saved under a name and opened again (`save-layout`, `load-layout`, `peermux layout`)
- Paste buffers: the last 20 copies are kept, to paste again (`prefix ]`) or choose from (`prefix =`)
- Recording what a pane prints, as a cast to play again or as plain text (`record`, `peermux play`)
- `peermux doctor`: what is running, what is wrong, and what to do about it
- Mouse support
- Web UI (with authentication)
- MCP server

Borrowing from Zellij's design cues, I hope to make Peermux's features easy to use AND easy to discover. I don't want to bog you down more than you need to reading this, so I also hope you discover how to do most of these organically within the app!

## Licence

MIT; see `LICENSE`.
