#!/bin/sh
# Publish a Peermux release from this clone, with no one deciding anything on
# the way: every step is here, and the first that fails stops it.
#
#   scripts/release.sh 0.7.8
#   scripts/release.sh --check 0.7.8    steps 1 to 6 only; publishes nothing
#
# What it does, in order:
#   1. checks the clone (clean, at origin/next), the tools and the sign-in;
#   2. wants release-notes/<version>.md, the words for the release page;
#   3. writes the version into Cargo.toml and Cargo.lock;
#   4. runs cargo fmt --check, clippy and the tests, and the upgrade from
#      the release before (built here from its tag);
#   5. builds the four binaries with scripts/dist.sh and writes SHA256SUMS;
#   6. tries the binaries it can run here;
#   7. commits "Version <version>", pushes it to next and main;
#   8. makes the GitHub release v<version> with the binaries, marked latest;
#   9. downloads the release again and compares it with what was built.
#
# It needs a Mac (for the macOS binaries) with rustup, the four targets of
# scripts/dist.sh, git, gh (signed in, or GH_TOKEN) and docker (to try the
# Linux binary). Stopped after step 7 or 8, it can be run again with the same
# version and goes on from there: it builds again, which gives the same
# binaries, and does what is left.
#
# The website is not this script's: see scripts/release.sh in
# quirkymaschine/peermux-website.
set -eu
cd "$(dirname "$0")/.."

repo=quirkymaschine/peermux
die() { echo "release: $*" >&2; exit 1; }
step() { printf '\n== %s\n' "$*"; }
# git, signing in to GitHub the way gh does.
hub() { git -c credential.helper= -c credential.helper='!gh auth git-credential' "$@"; }

check=
if [ "${1:-}" = --check ]; then
  check=1
  shift
fi
[ $# -eq 1 ] || die "usage: scripts/release.sh [--check] VERSION (such as 0.7.8)"
version=$1
case $version in
  '' | *[!0-9A-Za-z.+-]*) die "the version should look like 0.7.8 or 0.7.8+1" ;;
esac
echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(\+[0-9A-Za-z.-]+)?$' ||
  die "the version should look like 0.7.8 or 0.7.8+1, not '$version'"
tag=v$version
notes=release-notes/$version.md
out=target/release-dist
names="peermux-Darwin-arm64 peermux-Darwin-x86_64 peermux-Linux-arm64 peermux-Linux-x86_64"

step "Checking this machine and the clone"
[ "$(uname -s)" = Darwin ] || die "the macOS binaries need a Mac"
for tool in cargo rustup git gh shasum perl docker file; do
  command -v "$tool" >/dev/null || die "$tool is not installed"
done
installed=$(rustup target list --installed)
for target in aarch64-unknown-linux-musl x86_64-unknown-linux-musl aarch64-apple-darwin x86_64-apple-darwin; do
  echo "$installed" | grep -qx "$target" || die "the Rust target $target is missing: rustup target add $target"
done
[ -n "$check" ] || gh auth status >/dev/null 2>&1 ||
  die "gh is not signed in to GitHub (gh auth login, or set GH_TOKEN)"
git config user.name >/dev/null && git config user.email >/dev/null ||
  die "git has no user.name and user.email for the version commit"
[ -z "$(git status --porcelain)" ] || die "the working tree has changes"
hub fetch -q origin
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/next)" ] || die "HEAD is not at origin/next"
git merge-base --is-ancestor origin/main HEAD || die "origin/main has commits that next has not"
# A tag that is already there is an earlier run of this release, if it is
# this very commit; anything else is a mistake.
tagged=$(hub ls-remote --tags origin "refs/tags/$tag" | cut -f1)
[ -s "$notes" ] || die "$notes is missing or empty: write the release's notes there and commit them"

current=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
if [ -n "$tagged" ] && { [ "$current" != "$version" ] || [ "$tagged" != "$(git rev-parse HEAD)" ]; }; then
  die "the tag $tag is already there, and it is not this commit"
fi
if [ "$current" = "$version" ]; then
  echo "Cargo.toml already says $version: going on from an earlier run"
else
  step "Version $current becomes $version"
  V=$version perl -0pi -e 's/(\[package\]\nname = "peermux"\nversion = )"[^"\n]*"/$1"$ENV{V}"/ or die "no version in Cargo.toml\n"' Cargo.toml
  V=$version perl -0pi -e 's/(\[\[package\]\]\nname = "peermux"\nversion = )"[^"\n]*"/$1"$ENV{V}"/ or die "no peermux in Cargo.lock\n"' Cargo.lock
  [ "$(git status --porcelain | sort | tr -d '\n')" = " M Cargo.lock M Cargo.toml" ] ||
    die "writing the version changed something other than Cargo.toml and Cargo.lock"
fi
cargo metadata --locked --no-deps --format-version 1 >/dev/null || die "Cargo.lock does not fit Cargo.toml"

step "Checks: fmt, clippy, tests"
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

# What runs under the release before goes on under this one. That release
# is built from its tag, once, beside the other build products.
step "Upgrading from the release before"
if [ -n "$tagged" ]; then from=HEAD^; else from=HEAD; fi
before=$(git describe --tags --abbrev=0 --match 'v*' "$from" 2>/dev/null || true)
if [ -n "$before" ]; then
  old=target/upgrade-from/$before
  if [ ! -x "$old/target/debug/peermux" ]; then
    rm -rf "$old"
    mkdir -p "$old"
    git archive "$before" | tar xf - -C "$old"
    (cd "$old" && env -u CARGO_TARGET_DIR cargo build --locked)
  fi
  PEERMUX_OLD=$PWD/$old/target/debug/peermux cargo test --locked --test e2e an_upgrade_keeps_what_runs -- --ignored
else
  echo "no release before this one"
fi

step "Building"
rm -rf "$out"
scripts/dist.sh "$out"
for name in $names; do
  [ -s "$out/$name" ] || die "$name was not built"
done
(cd "$out" && shasum -a 256 $names > SHA256SUMS && cat SHA256SUMS)

step "Trying the binaries"
says() { # <what it printed> <name>
  [ "$1" = "peermux $version" ] || die "$2 says '$1', not 'peermux $version'"
  echo "$2: $1"
}
says "$("$out/peermux-Darwin-arm64" --version)" peermux-Darwin-arm64
says "$(docker run --rm --platform linux/arm64 -v "$PWD/$out:/dist:ro" alpine /dist/peermux-Linux-arm64 --version)" peermux-Linux-arm64
# The other two are for a processor this machine may not have. Run them
# where that works; otherwise only look at what kind of file they are.
if arch -x86_64 /usr/bin/true 2>/dev/null; then
  says "$(arch -x86_64 "$out/peermux-Darwin-x86_64" --version)" peermux-Darwin-x86_64
else
  file "$out/peermux-Darwin-x86_64" | grep -q 'Mach-O 64-bit executable x86_64' || die "peermux-Darwin-x86_64 is not an x86-64 Mac program"
  echo "peermux-Darwin-x86_64: the right kind of file; not run (no Rosetta here)"
fi
file "$out/peermux-Linux-x86_64" | grep -q 'ELF 64-bit.*x86-64.*static' || die "peermux-Linux-x86_64 is not a static x86-64 Linux program"
echo "peermux-Linux-x86_64: the right kind of file; not run (no x86-64 Linux here)"

if [ -n "$check" ]; then
  [ "$current" = "$version" ] || git checkout -q Cargo.toml Cargo.lock
  printf '\nChecked only: %s could be released from %s. Nothing was published.\n' "$version" "$(git rev-parse --short HEAD)"
  exit 0
fi

if [ "$current" != "$version" ]; then
  step "Committing Version $version"
  git commit -qm "Version $version" Cargo.toml Cargo.lock
fi
commit=$(git rev-parse HEAD)
body=$(mktemp)
back=$(mktemp -d)
trap 'rm -rf "$body" "$back"' EXIT
if [ -n "$tagged" ]; then
  echo "The release $tag is already there: only checking it"
else
  step "Pushing $commit to next and main"
  hub push origin "$commit:refs/heads/next" "$commit:refs/heads/main"

  step "Making the release $tag"
  cat "$notes" - > "$body" <<'END'

## Binaries

Static Linux (musl) and macOS builds for arm64 and x86-64, with `SHA256SUMS`. The macOS binaries are not notarised. Install or upgrade with:

```sh
curl -fsSL https://peermux.app/install.sh | sh
```

Built by `scripts/release.sh`. `scripts/dist.sh` at this tag gives the same binaries, byte for byte, with the same Rust.
END
  (cd "$out" && gh release create "$tag" --repo "$repo" --target "$commit" --title "Peermux $version" \
    --notes-file "$body" --latest $names SHA256SUMS)
fi

step "Checking what GitHub now hands out"
[ "$(gh api "repos/$repo/releases/latest" -q .tag_name)" = "$tag" ] || die "$tag is not the latest release"
gh release download "$tag" --repo "$repo" --dir "$back"
(cd "$back" && shasum -a 256 -c SHA256SUMS)
for name in $names SHA256SUMS; do
  cmp -s "$out/$name" "$back/$name" || die "$name on GitHub is not the one built here"
done
# The installer follows releases/latest/download, which lags a little.
n=0
until curl -fsSL "https://github.com/$repo/releases/latest/download/SHA256SUMS" | cmp -s - "$out/SHA256SUMS"; do
  n=$((n + 1))
  [ "$n" -lt 30 ] || die "releases/latest/download does not lead to $tag after five minutes"
  sleep 10
done

printf '\nPeermux %s is released: https://github.com/%s/releases/tag/%s\n' "$version" "$repo" "$tag"
