#!/usr/bin/env bash
# Install nimbus for the current user: CLI binary, helper scripts, systemd
# user units + timer. Does NOT touch system dirs (no sudo needed) and does
# NOT log you in — run `nimbus auth login` afterwards.
#
# Usage: ./scripts/install.sh [--with-widget] [--apple-id you@icloud.com]
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="$HOME/.local/bin"
STATE_DIR="$HOME/.local/state/nimbus"
UNIT_DIR="$HOME/.config/systemd/user"
WITH_WIDGET=false
APPLE_ID=""

for arg in "$@"; do
  case "$arg" in
    --with-widget) WITH_WIDGET=true ;;
    --apple-id) shift_pending=1 ;;
    *) if [ "${shift_pending:-0}" = "1" ]; then APPLE_ID="$arg"; shift_pending=0; fi ;;
  esac
done

echo "==> Building release binary"
cargo build --release --manifest-path "$REPO_DIR/Cargo.toml"

echo "==> Installing to $BIN_DIR"
install -Dm755 "$REPO_DIR/target/release/nimbus" "$BIN_DIR/nimbus"
install -Dm755 "$REPO_DIR/scripts/nimbus-run" "$BIN_DIR/nimbus-run"
install -Dm755 "$REPO_DIR/scripts/nimbus-status" "$BIN_DIR/nimbus-status"

echo "==> Installing systemd user units"
mkdir -p "$UNIT_DIR" "$STATE_DIR"
cp "$REPO_DIR/systemd/nimbus.service" "$REPO_DIR/systemd/nimbus.timer" "$UNIT_DIR/"
if [ -n "$APPLE_ID" ]; then
  sed -i "s/^Environment=ICLOUD_APPLE_ID=.*/Environment=ICLOUD_APPLE_ID=$APPLE_ID/" \
    "$UNIT_DIR/nimbus.service"
fi
systemctl --user daemon-reload
systemctl --user enable --now nimbus.timer
echo "    timer enabled: $(systemctl --user list-timers nimbus.timer --no-legend | awk '{print $1, $2}')"

if [ "$WITH_WIDGET" = true ]; then
  echo "==> Installing Omarchy bar widget"
  PLUGIN_ID="io.github.NSJohansson.nimbus"
  mkdir -p "$HOME/.config/omarchy/plugins"
  rm -rf "$HOME/.config/omarchy/plugins/$PLUGIN_ID"
  cp -r "$REPO_DIR/omarchy-plugin" "$HOME/.config/omarchy/plugins/$PLUGIN_ID"
  if command -v omarchy-shell >/dev/null; then
    omarchy-shell shell rescanPlugins
    echo "    add {\"id\": \"$PLUGIN_ID\"} to bar.layout.right in ~/.config/omarchy/shell.json, then: omarchy restart shell"
  fi
fi

echo
echo "Done. Next step: nimbus auth login   (asks for Apple ID, password, 2FA code)"
