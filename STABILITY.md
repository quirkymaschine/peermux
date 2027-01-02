# What Peermux 1.x keeps

A draft. From 1.0.0 on, a later 1.x release does not break what is listed
under "Kept". What is under "Not promised" can change in any release; the
release notes say when it does.

## Kept

- **The command line.** The subcommands of `peermux` and their flags keep
  their names and meaning. New ones may be added.
- **Commands at the prompt and in key bindings.** The names and arguments of
  the commands (`split-window -h`, `save-layout NAME`, ...), including the
  tmux names they answer to.
- **The settings file.** Every key keeps its name, its meaning and the
  values it takes. A key that is no longer needed is still read, and ignored
  with a warning, not refused.
- **Files you keep.** Layouts (`layouts/NAME.toml`), aliases, and recordings
  (casts are asciicast v2; text recordings are plain text) written by one
  1.x release are read by every later one.
- **Output meant for programs.** The JSON of `peermux ls --json` and
  `peermux doctor --json`, what the control commands (`open --detached`,
  `send-keys`, `capture-pane`, `wait-for`, `record`, ...) print, and exit
  statuses: fields are added, not removed or given another meaning.
- **Upgrading in place.** After the program is replaced, `restart-server`
  brings up the new server with the sessions, tabs, splits and running
  programs of the old one. The release check runs this from the release
  before.
- **Mixed versions.** A 1.x client and a 1.x server of different versions
  either work together, or say which of the two has to be restarted. Neither
  harms what runs in the panes.
- **Agents on hosts.** An agent installed on a host keeps working with later
  1.x releases until the agent protocol changes; the release notes say so
  under "Upgrading" when it does, and `peermux install HOST` brings the
  agent up to date. Panes held by an older agent stay until they are closed.

## Not promised

- The bytes between client, server, holder and agent, and the names of the
  sockets and files in the runtime and state folders. Only Peermux itself
  reads them.
- What the screen looks like: the wording of messages and hints, colours,
  where things are drawn. Scripts should use the control commands and JSON,
  not read the screen.
- Default key bindings for things added after 1.0, and defaults of settings
  where the release notes give a reason.
- The web page's internals: its HTTP paths, the messages on its WebSocket,
  its markup.
- The keys in `locales/*.json`.
- The MCP server's tools beyond what the protocol itself negotiates.
- Rust items: Peermux is a program, not a library.

## Versions

- `1.x.y`: `y` for fixes, `x` for additions. A suffix such as `+1` is the
  same program with other words.
- The server level and the agent protocol are numbers of their own; they
  are said in the release notes, under "Upgrading", when they change.
