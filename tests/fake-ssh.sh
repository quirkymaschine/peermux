#!/bin/sh
# Stand-in for ssh in the tests: every host is this machine. It keeps just
# enough state in $FAKE_SSH_DIR to act like a shared connection that can be
# up or down, with a password on the first connection.
echo "$*" >> "$FAKE_SSH_DIR/log"
mode=shell
batch=no
while [ $# -gt 0 ]; do
  case "$1" in
    -o) [ "$2" = BatchMode=yes ] && batch=yes; shift 2 ;;
    -J) shift 2 ;;
    -O) mode=$2; shift 2 ;;
    -fN) mode=master; shift ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
dest=$1
shift
case $mode in
  check) [ -e "$FAKE_SSH_DIR/master.$dest" ] ;;
  exit) rm -f "$FAKE_SSH_DIR/master.$dest" ;;
  master)
    [ -e "$FAKE_SSH_DIR/down" ] && { echo "ssh: connect to host $dest: Connection refused"; exit 255; }
    if [ ! -e "$FAKE_SSH_DIR/known.$dest" ]; then
      [ $batch = yes ] && exit 255
      printf '%s password: ' "$dest"
      stty -echo; read -r pw; stty echo; echo
      [ "$pw" = secret ] || { echo "Permission denied"; exit 255; }
      touch "$FAKE_SSH_DIR/known.$dest"
    fi
    touch "$FAKE_SSH_DIR/master.$dest" ;;
  shell)
    [ -e "$FAKE_SSH_DIR/master.$dest" ] || { echo "no connection to $dest"; exit 255; }
    export FAKE_HOST="$dest"
    if [ $# -eq 0 ]; then
      echo $$ > "$FAKE_SSH_DIR/shell.$dest.pid"
      exec /bin/sh
    fi
    # A host may claim to be another kind of machine.
    if [ "$1" = "uname -sm" ] && [ -e "$FAKE_SSH_DIR/uname.$dest" ]; then
      exec cat "$FAKE_SSH_DIR/uname.$dest"
    fi
    # A remote command. Hosts without the agent do not have peermux at all.
    if [ ! -e "$FAKE_SSH_DIR/agent.$dest" ]; then
      PATH=/usr/bin:/bin HOME=/nonexistent exec sh -c "$1"
    fi
    case "$1" in *--stdio) echo $$ > "$FAKE_SSH_DIR/bridge.pid" ;; esac
    exec sh -c "$1" ;;
esac
