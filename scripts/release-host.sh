#!/bin/bash
# The command on the release machine (a Mac; see scripts/release.sh):
# installed there as ~/bin/peermux-release, and started from anywhere with
#
#   peermux run <that machine> -- bin/peermux-release 0.7.8
#
#   peermux-release 0.7.8           publish Peermux 0.7.8, then peermux.app
#   peermux-release --check 0.7.8   try everything, publish nothing
#   peermux-release --site 0.7.8    only make peermux.app name 0.7.8
#
# It keeps its own clones of both repositories in ~/peermux-release, brings
# them to what is on GitHub (next for peermux, main for the website), and
# runs scripts/release.sh of each. What is printed is also kept in
# ~/peermux-release/logs.
#
# ~/peermux-release/env (mode 600) holds what it signs in with:
#   GH_TOKEN=...               may write contents of both repositories
#   CLOUDFLARE_API_TOKEN=...   may deploy the Worker peermux-website
#   CLOUDFLARE_ACCOUNT_ID=...
#   RELEASE_GIT_NAME=...       who the version commits are by
#   RELEASE_GIT_EMAIL=...
set -euo pipefail

dir=$HOME/peermux-release
die() { echo "peermux-release: $*" >&2; exit 1; }

mode=all
flag=
case ${1:-} in
  --check | --site) flag=$1; mode=${1#--}; shift ;;
esac
[ $# -eq 1 ] || die "usage: peermux-release [--check | --site] VERSION"
version=$1
case $version in
  '' | *[!0-9A-Za-z.+-]*) die "the version should look like 0.7.8 or 0.7.8+1" ;;
esac

mkdir -p "$dir/logs"
if [ -z "${PEERMUX_RELEASE_LOG:-}" ]; then
  export PEERMUX_RELEASE_LOG="$dir/logs/$(date +%Y%m%d-%H%M%S)-$mode.log"
  "$0" $flag "$version" 2>&1 | tee "$PEERMUX_RELEASE_LOG"
  exit
fi

[ -f "$dir/env" ] || die "$dir/env is missing (see the head of this script)"
[ "$(stat -f %Lp "$dir/env")" = 600 ] || die "$dir/env should be mode 600"
set -a
. "$dir/env"
set +a
: "${RELEASE_GIT_NAME:?is not set in $dir/env}" "${RELEASE_GIT_EMAIL:?is not set in $dir/env}"

mkdir "$dir/lock" 2>/dev/null || die "another release is running (or $dir/lock is left over from one that was killed)"
trap 'rmdir "$dir/lock"' EXIT

hub() { git -c credential.helper= -c credential.helper='!gh auth git-credential' "$@"; }
sync() { # <repository> <branch>: a clone that is exactly that branch
  local at="$dir/$1"
  [ -d "$at/.git" ] || hub clone -q "https://github.com/quirkymaschine/$1.git" "$at"
  # The clone signs in the way gh does, for the scripts that push from it.
  git -C "$at" config --replace-all credential.helper ''
  git -C "$at" config --add credential.helper '!gh auth git-credential'
  git -C "$at" fetch -q origin
  git -C "$at" reset -q --hard
  git -C "$at" checkout -qf --detach "origin/$2"
  git -C "$at" clean -qfd
  git -C "$at" config user.name "$RELEASE_GIT_NAME"
  git -C "$at" config user.email "$RELEASE_GIT_EMAIL"
}

if [ "$mode" != site ]; then
  sync peermux next
  "$dir/peermux/scripts/release.sh" $flag "$version"
fi
if [ "$mode" != check ]; then
  sync peermux-website main
  "$dir/peermux-website/scripts/release.sh" "$version"
fi
