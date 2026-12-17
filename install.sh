#!/usr/bin/env bash
# AnyaWave installer - Linux / macOS / WSL2
#
# From a cloned repo:   ./install.sh [--dir PATH] [--service]
# One-liner:            curl -fsSL https://raw.githubusercontent.com/catlookkas24-beluga/anyawave-native/main/install.sh | bash
#
# Re-running it updates the binary and keeps your application.yml.
set -euo pipefail

REPO_URL="https://github.com/catlookkas24-beluga/anyawave-native.git"
DIR="${AW_HOME:-$HOME/anyawave}"
WANT_SERVICE=0

ok()   { printf '[ OK ] %s\n' "$*"; }
warn() { printf '[WARN] %s\n' "$*"; }
fail() { printf '[FAIL] %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --dir)     DIR="${2:?--dir needs a path}"; shift 2 ;;
    --repo)    REPO_URL="${2:?--repo needs a URL}"; shift 2 ;;
    --service) WANT_SERVICE=1; shift ;;
    -h|--help) echo "Usage: ./install.sh [--dir PATH] [--repo URL] [--service]"; exit 0 ;;
    *) fail "Unknown option: $1" ;;
  esac
done

SUDO=""
if [ "$(id -u)" -ne 0 ] && command -v sudo >/dev/null 2>&1; then SUDO="sudo"; fi

# ---------- 1. system packages ----------
missing=()
for c in git cmake pkg-config clang ffmpeg curl cc; do
  command -v "$c" >/dev/null 2>&1 || missing+=("$c")
done
pkg-config --exists opus 2>/dev/null || missing+=("libopus")

if [ "${#missing[@]}" -gt 0 ]; then
  warn "Missing: ${missing[*]}"
  if command -v apt-get >/dev/null 2>&1; then
    $SUDO apt-get update
    $SUDO apt-get install -y --no-install-recommends \
      build-essential cmake pkg-config libopus-dev libopus0 clang ffmpeg git curl ca-certificates
  elif command -v brew >/dev/null 2>&1; then
    brew install cmake pkg-config opus ffmpeg git
  else
    fail "Please install: git cmake pkg-config clang libopus(-dev) ffmpeg curl, then run again."
  fi
fi
ok "System packages ready"

# ---------- 2. Rust ----------
if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then . "$HOME/.cargo/env"; fi
if ! command -v cargo >/dev/null 2>&1; then
  warn "Rust not found - installing with rustup"
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
  . "$HOME/.cargo/env"
fi
ok "Rust: $(cargo --version)"

# ---------- 3. source code ----------
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)"
if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/Cargo.toml" ] && [ -d "$SCRIPT_DIR/crates/aw-server" ]; then
  SRC="$SCRIPT_DIR"
  ok "Using local source: $SRC"
else
  SRC="$DIR/src"
  mkdir -p "$DIR"
  if [ -d "$SRC/.git" ]; then
    git -C "$SRC" pull --ff-only
  else
    git clone --depth 1 "$REPO_URL" "$SRC"
  fi
  ok "Source ready: $SRC"
fi

# ---------- 4. build ----------
echo "[ .. ] Building aw-server (first build takes a few minutes)"
( cd "$SRC" && cargo build --release -p aw-server )
ok "Build finished"

# ---------- 5. install files ----------
mkdir -p "$DIR"
cp "$SRC/target/release/aw-server" "$DIR/aw-server.new"
chmod 755 "$DIR/aw-server.new"
mv -f "$DIR/aw-server.new" "$DIR/aw-server"
[ -f "$SRC/start.sh" ] || fail "start.sh is missing from the repo. Upload it next to install.sh."
cp "$SRC/start.sh" "$DIR/start.sh"
chmod 755 "$DIR/start.sh"
ok "Installed to $DIR"

# ---------- 6. config + first password ----------
CONF="$DIR/application.yml"
if [ ! -f "$CONF" ]; then
  [ -f "$SRC/application.yml" ] || fail "application.yml template is missing from the repo."
  cp "$SRC/application.yml" "$CONF"
  ok "Created $CONF"
fi

# makes the first password (and prints it once) when the config has none yet
"$DIR/start.sh" --init || fail "Could not create the first password."
chmod 600 "$CONF"

# ---------- 7. optional systemd service ----------
if [ "$WANT_SERVICE" -eq 1 ]; then
  if command -v systemctl >/dev/null 2>&1; then
    printf '%s\n' \
      '[Unit]' \
      'Description=AnyaWave audio server' \
      'After=network-online.target' \
      'Wants=network-online.target' \
      '' \
      '[Service]' \
      "User=$(id -un)" \
      "WorkingDirectory=$DIR" \
      "ExecStart=$DIR/start.sh" \
      'Restart=always' \
      'RestartSec=3' \
      '' \
      '[Install]' \
      'WantedBy=multi-user.target' \
      | $SUDO tee /etc/systemd/system/anyawave.service >/dev/null
    $SUDO systemctl daemon-reload
    $SUDO systemctl enable anyawave >/dev/null 2>&1
    $SUDO systemctl restart anyawave
    ok "Service 'anyawave' installed and started (logs: journalctl -u anyawave -f)"
  else
    warn "systemd not found - skipping service. Start manually: $DIR/start.sh"
  fi
elif command -v systemctl >/dev/null 2>&1 && systemctl is-active --quiet anyawave 2>/dev/null; then
  $SUDO systemctl restart anyawave && ok "Service restarted with the new build"
fi

# ---------- done ----------
echo
echo "=============================================================="
echo " AnyaWave is installed:  $DIR"
echo " Config file:            $CONF   (restart after editing)"
echo
if [ "$WANT_SERVICE" -eq 1 ]; then
  echo " Manage:  sudo systemctl restart|stop|status anyawave"
else
  echo " Start:   $DIR/start.sh"
fi
echo "=============================================================="
