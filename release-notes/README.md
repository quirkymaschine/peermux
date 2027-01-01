# Release notes

One file for each release, named after its version: `0.7.8.md`. It is the
text of the release's page on GitHub, and `scripts/release.sh 0.7.8` refuses
to go on without it.

Write what changed for the people who use Peermux: first one sentence for the
whole release, then lists under `##` headings. Say under `## Upgrading`
whether a running server has to be restarted (the server level changed) and
whether agents on remote hosts keep working (the agent protocol changed), and
under `## Not verified` what nobody tried. The part about the binaries and
the install command is added by the script.
