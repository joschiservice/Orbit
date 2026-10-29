#!/bin/sh
# Build (or take prebuilt) orbit + orbit-agent, install them, create ORBIT_HOME.
#
#   deploy/install.sh                 # build release on this machine, install to /usr/local/bin
#   PREFIX=$HOME/.local deploy/install.sh
#   BIN_DIR=./dist deploy/install.sh  # install prebuilt binaries (e.g. copied from a cross build)
#
# Linux cross build from a Mac (static musl binaries for the VPS):
#   cargo install cargo-zigbuild && brew install zig
#   rustup target add x86_64-unknown-linux-musl
#   cargo zigbuild --release --target x86_64-unknown-linux-musl -p orbit-agent -p orbit-cli -p orbit-mail
#   scp target/x86_64-unknown-linux-musl/release/orbit{,-agent,-mail} vps:/tmp/dist/
#   ssh vps 'cd /tmp && BIN_DIR=/tmp/dist sh install.sh'
# (or simply clone the repo on the VPS and run this script there).
#
# Afterwards:
#   first node:  orbit init --name mac --anchor      (add --transport static --advertise host:7443 without Tailscale)
#   other nodes: orbit join <token from `orbit enroll <name>`>
#   then:        orbit agent install                 (launchd on macOS, systemd on Linux)
set -eu

PREFIX="${PREFIX:-/usr/local}"
DEST="$PREFIX/bin"
ORBIT_HOME="${ORBIT_HOME:-$HOME/.orbit}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

if [ -z "${BIN_DIR:-}" ]; then
  command -v cargo >/dev/null 2>&1 || { echo "cargo not found (https://rustup.rs)"; exit 1; }
  (cd "$ROOT" && cargo build --release -p orbit-agent -p orbit-cli -p orbit-mail)
  BIN_DIR="$ROOT/target/release"
fi

SUDO=""
if [ ! -w "$DEST" ] && [ "$(id -u)" != "0" ]; then SUDO="sudo"; fi
$SUDO mkdir -p "$DEST"
$SUDO install -m 0755 "$BIN_DIR/orbit" "$DEST/orbit"
$SUDO install -m 0755 "$BIN_DIR/orbit-agent" "$DEST/orbit-agent"
if [ -f "$BIN_DIR/orbit-mail" ]; then $SUDO install -m 0755 "$BIN_DIR/orbit-mail" "$DEST/orbit-mail"; fi

mkdir -p "$ORBIT_HOME" "$HOME/.orbit-data"
chmod 700 "$ORBIT_HOME"

echo "installed $DEST/orbit and $DEST/orbit-agent; ORBIT_HOME=$ORBIT_HOME"
if [ ! -f "$ORBIT_HOME/agent.toml" ]; then
  echo "next: orbit init --name <node> [--anchor]   or   orbit join <token>"
fi
