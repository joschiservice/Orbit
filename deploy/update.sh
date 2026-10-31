#!/bin/sh
# Update an installed node from this checkout: build, install the binaries that changed,
# restart the services that run them.
#
#   deploy/update.sh                  # this machine
#   deploy/update.sh --pull           # git pull --ff-only first (e.g. on the VPS)
#   deploy/update.sh --host vps       # over ssh: pull + update a checkout on another node
#                                     #   (REMOTE_REPO, default ~/Orbit)
#   deploy/update.sh --link           # once: keep the binaries in $ORBIT_BIN (default
#                                     #   ~/.orbit/bin) behind symlinks in $PREFIX/bin, so
#                                     #   later updates don't need sudo
#
# Binaries go to $PREFIX/bin (default /usr/local; sudo only if that isn't writable), or
# to where a symlink there points. Files are replaced by rename, never overwritten in
# place (macOS kills a running binary whose signed pages change).
# Services restarted when their binary changed: orbit-mail (launchd dev.orbit.mail /
# systemd orbit-mail.service), then orbit-agent (dev.orbit.agent / orbit-agent.service).
# Services that aren't installed are skipped.
set -eu

PREFIX="${PREFIX:-/usr/local}"
DEST="$PREFIX/bin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ORBIT_BIN="${ORBIT_BIN:-$HOME/.orbit/bin}"
PULL=0
LINK=0
HOST=""

while [ $# -gt 0 ]; do
  case "$1" in
    --pull) PULL=1 ;;
    --link) LINK=1 ;;
    --host) HOST="${2:?--host needs a host}"; shift ;;
    -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
  esac
  shift
done

if [ -n "$HOST" ]; then
  REPO="${REMOTE_REPO:-~/Orbit}"
  # -t so sudo can ask for a password on the other side.
  exec ssh -t "$HOST" "cd $REPO && sh deploy/update.sh --pull"
fi

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }

cd "$ROOT"
if [ "$PULL" = 1 ]; then
  say "git pull"
  git pull --ff-only
fi

command -v cargo >/dev/null 2>&1 || { echo "cargo not found (https://rustup.rs)" >&2; exit 1; }
say "building release binaries"
cargo build --release -p orbit-agent -p orbit-cli -p orbit-mail

# sudo only for what this user can't write.
sudo_for() { if [ -w "$1" ] || [ "$(id -u)" = 0 ]; then echo ""; else echo sudo; fi; }

# put <src> <dest file>: copy next to it, then rename over it.
put() {
  dir="$(dirname "$2")"
  put_sudo="$(sudo_for "$dir")"
  $put_sudo mkdir -p "$dir"
  $put_sudo cp "$1" "$2.new.$$"
  $put_sudo chmod 0755 "$2.new.$$"
  $put_sudo mv -f "$2.new.$$" "$2"
}

if [ "$LINK" = 1 ]; then
  mkdir -p "$ORBIT_BIN"
  link_sudo="$(sudo_for "$DEST")"
  $link_sudo mkdir -p "$DEST"
  for bin in orbit orbit-agent orbit-mail; do
    put "target/release/$bin" "$ORBIT_BIN/$bin"
    $link_sudo ln -sfn "$ORBIT_BIN/$bin" "$DEST/$bin"
  done
  say "linked $DEST/{orbit,orbit-agent,orbit-mail} -> $ORBIT_BIN (updates no longer need sudo)"
  CHANGED=" orbit orbit-agent orbit-mail"
else
  CHANGED=""
  for bin in orbit orbit-agent orbit-mail; do
    src="target/release/$bin"
    dest="$DEST/$bin"
    if [ -L "$dest" ]; then
      dest="$(readlink "$dest")"
      case "$dest" in /*) ;; *) dest="$DEST/$dest" ;; esac
    fi
    if [ -f "$dest" ] && cmp -s "$src" "$dest"; then
      continue
    fi
    put "$src" "$dest"
    CHANGED="$CHANGED $bin"
  done
fi

if [ -z "$CHANGED" ]; then
  say "already up to date ($(git rev-parse --short HEAD))"
  exit 0
fi
say "installed:$CHANGED"

changed() { case " $CHANGED " in *" $1 "*) return 0 ;; esac; return 1; }

# restart <launchd label> <systemd unit>
restart() {
  if [ "$(uname)" = Darwin ]; then
    target="gui/$(id -u)/$1"
    if launchctl print "$target" >/dev/null 2>&1; then
      launchctl kickstart -k "$target" && say "restarted $1"
    else
      echo "    $1 is not installed here; skipped"
    fi
  elif command -v systemctl >/dev/null 2>&1; then
    if systemctl --user cat "$2" >/dev/null 2>&1; then
      systemctl --user restart "$2" && say "restarted $2 (user)"
    elif systemctl cat "$2" >/dev/null 2>&1; then
      $(sudo_for /etc/systemd/system) systemctl restart "$2" && say "restarted $2"
    else
      echo "    $2 is not installed here; skipped"
    fi
  fi
}

# Mail first: the agent pushes accounts to it when it starts.
if changed orbit-mail; then restart dev.orbit.mail orbit-mail.service; fi
if changed orbit-agent; then restart dev.orbit.agent orbit-agent.service; fi

say "updated to $(git rev-parse --short HEAD)"
