# Nimbus — Omarchy bar widget

Bar widget for the [nimbus](https://github.com/NSJohansson/nimbus) CLI, which
syncs iCloud Photos, Videos and Drive documents into `~/Pictures/iCloud`,
`~/Videos/iCloud` and `~/Documents/iCloud` on a systemd timer.

![Nimbus panel](preview.png)

Click the cloud icon in the bar to open the panel: sync state (SYNCED /
SYNCING NOW / LAST SYNC FAILED), last and next scheduled sync, per-category
synced counts, folder shortcuts ([Photos] [Videos] [Documents] open the
respective folders) and a **Sync now** button.

## Prerequisite: the nimbus CLI

The widget does nothing on its own — install the CLI first:

```sh
git clone https://github.com/NSJohansson/nimbus.git && cd nimbus
./scripts/install.sh
nimbus auth login        # Apple ID, password, 2FA code (one-time)
```

If the CLI is missing, the widget shows an error state instead of crashing.

## Install

```sh
mkdir -p ~/.config/omarchy/plugins
cp -r omarchy-plugin ~/.config/omarchy/plugins/io.github.NSJohansson.nimbus
omarchy-shell shell rescanPlugins
```

Then add `{"id": "io.github.NSJohansson.nimbus"}` to `bar.layout.right` in
`~/.config/omarchy/shell.json` and run `omarchy restart shell`.

## What the widget runs

Unsandboxed, with your user permissions:

- `~/.local/bin/nimbus-status` — reads `~/.local/state/nimbus/last-run.json`
  and `sync.db` (both 0600) to render status/counts
- `systemctl --user start nimbus.service` — the **Sync now** button
- `xdg-open <folder>` — the Photos/Videos/Documents buttons

## License

MIT — see [LICENSE](LICENSE). Not affiliated with or endorsed by Apple Inc.
"iCloud" and "Apple" are trademarks of Apple Inc.
