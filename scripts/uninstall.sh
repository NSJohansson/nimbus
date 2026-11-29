#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Remove nimbus for the current user: stop/disable the timer, delete the
# systemd units, CLI binaries, helper scripts, state dir (session + sync DB)
# and the Omarchy bar widget. Synced media under ~/Pictures/iCloud,
# ~/Videos/iCloud and ~/Documents/iCloud is LEFT IN PLACE unless --purge-media
# is given. Per-user only — no sudo, nothing outside $HOME is touched.
set -euo pipefail

PURGE_MEDIA=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --purge-media) PURGE_MEDIA=true; shift ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

BIN_DIR="$HOME/.local/bin"
STATE_DIR="$HOME/.local/state/nimbus"
UNIT_DIR="$HOME/.config/systemd/user"
PLUGIN_ID="io.github.NSJohansson.nimbus"

echo "==> Stopping and disabling the timer"
systemctl --user disable --now nimbus.timer 2>/dev/null || true

echo "==> Removing systemd units"
rm -f "$UNIT_DIR/nimbus.service" "$UNIT_DIR/nimbus.timer"
systemctl --user daemon-reload
systemctl --user reset-failed 2>/dev/null || true

echo "==> Removing Omarchy bar widget"
rm -rf "$HOME/.config/omarchy/plugins/$PLUGIN_ID"
if command -v omarchy-shell >/dev/null; then
  omarchy-shell shell rescanPlugins 2>/dev/null || true
  echo "    remove {\"id\": \"$PLUGIN_ID\"} from bar.layout.right in ~/.config/omarchy/shell.json, then: omarchy restart shell"
fi

echo "==> Removing binaries and helpers"
rm -f "$BIN_DIR/nimbus" "$BIN_DIR/nimbus-run" "$BIN_DIR/nimbus-status"

echo "==> Removing state dir (session, sync DB, logs, lock)"
rm -rf "$STATE_DIR"

if [ "$PURGE_MEDIA" = true ]; then
  echo "==> Purging synced media"
  rm -rf "$HOME/Pictures/iCloud" "$HOME/Videos/iCloud" "$HOME/Documents/iCloud"
else
  echo "    synced media left in ~/Pictures/iCloud, ~/Videos/iCloud, ~/Documents/iCloud (use --purge-media to delete)"
fi

echo "Done. nimbus is fully removed."
