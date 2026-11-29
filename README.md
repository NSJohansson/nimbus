# nimbus

A Rust CLI/daemon that syncs your iCloud content into Omarchy (Arch + Hyprland).

- Photos → `~/Pictures/iCloud/YYYY/MM/`
- Videos (+ Live Photo `.MOV` sidecars) → `~/Videos/iCloud/YYYY/MM/`
- Documents (iCloud Drive) → `~/Documents/iCloud/<folder>/`
- Incremental, resumable, idempotent runs suitable for a systemd timer
- Session reuse so you don't re-authenticate every run

![Nimbus bar widget panel](omarchy-plugin/preview.png)

Apple has no public Photos download API; this client uses the private
iCloud web/CloudKit endpoints the same way pyiCloud and icloud_photos_downloader do.

> **Warning:** use at your own risk. Automated access to iCloud via private
> endpoints may violate Apple's Terms of Service, and Apple may change or
> block these endpoints or suspend the account/device without notice.
> Not affiliated with or endorsed by Apple Inc. "iCloud" and "Apple" are
> trademarks of Apple Inc.

## Layout

```
crates/
├── auth/       # SRP-6a login, 2FA, session persistence (~/.local/state/nimbus/session.json, 0600)
├── photos/     # CloudKit photo DB queries, paging, CPLAsset/CPLMaster parsing
├── download/   # concurrent downloads, checksum verify, retries, SQLite sync state
├── drive/      # iCloud Drive listing + downloads (drivews/docws)
└── cli/        # clap CLI: sync / list / auth login / status
systemd/        # user service + timer (oneshot every 3h)
```

## Installation

### Prerequisites

- Arch Linux with Omarchy (Hyprland), or any Linux with a user systemd session
- Rust toolchain (`rustup` / `rust`), plus `sqlite3`, `jq`, `curl` on the host
- An Apple ID with iCloud Photos / iCloud Drive enabled
  (Advanced Data Protection must be off — it blocks web access)

### 1. Build and install

```sh
git clone https://github.com/NSJohansson/nimbus.git
cd nimbus
./scripts/install.sh                      # CLI + helpers + systemd timer
./scripts/install.sh --with-widget        # also install the Omarchy bar widget
./scripts/install.sh --apple-id you@icloud.com   # bake the Apple ID into the unit
```

The script builds the release binary and installs everything per-user (no
sudo): `~/.local/bin/nimbus{,-run,-status}`, the systemd user units and an
enabled `nimbus.timer`. See the manual steps below if you prefer to do it by
hand.

### 2. First login (one-time, interactive)

```sh
nimbus auth login        # you'll be asked for Apple ID, password, then the 2FA code
```

The Apple ID can also be given non-interactively via `--apple-id` or
`ICLOUD_APPLE_ID` (e.g. in the systemd unit). The session is stored at
`~/.local/state/nimbus/session.json` (mode 0600) with the Apple ID inside, and
is reused automatically — `sync` and `auth refresh` never ask for it again;
only re-login when Apple expires the session (the CLI tells you).
`ICLOUD_PASSWORD` may be set instead of the password prompt (equivalent to
storing the password in cleartext).

### 3. Install the systemd timer (done by install.sh; manual equivalent)

The service runs `~/.local/bin/nimbus-run`, which wraps `nimbus sync` and
records `~/.local/state/nimbus/last-run.json` + `last-run.log` for the bar
widget, and sends a desktop notification on failure.

```sh
install -Dm755 scripts/nimbus-run ~/.local/bin/nimbus-run
install -Dm755 scripts/nimbus-status ~/.local/bin/nimbus-status
mkdir -p ~/.config/systemd/user
cp systemd/nimbus.{service,timer} ~/.config/systemd/user/
# optional: bake your Apple ID into the unit
sed -i 's/^Environment=ICLOUD_APPLE_ID=.*/Environment=ICLOUD_APPLE_ID=you@icloud.com/' \
  ~/.config/systemd/user/nimbus.service
systemctl --user daemon-reload
systemctl --user enable --now nimbus.timer
systemctl --user list-timers nimbus.timer     # check next scheduled run
```

### 4. Omarchy bar widget (done by `install.sh --with-widget`; manual equivalent)

```sh
mkdir -p ~/.config/omarchy/plugins
cp -r omarchy-plugin ~/.config/omarchy/plugins/io.github.NSJohansson.nimbus
omarchy-shell shell rescanPlugins
# add {"id": "io.github.NSJohansson.nimbus"} to bar.layout.right in shell.json
omarchy restart shell
```

Click the cloud icon for last/next sync, error state, per-category counts,
folder shortcuts and a "Sync now" button. The widget shells out to
`nimbus-status`, `systemctl --user start nimbus.service` and `xdg-open` —
if the CLI is not installed it shows an error state instead of crashing.


## Usage

```sh
nimbus sync                          # incremental sync (all categories)
nimbus sync --recent 50 --dry-run    # preview the 50 newest assets
nimbus sync --full                   # force full-library listing
nimbus list                          # list assets without downloading
nimbus status                        # session, cursor, synced count
nimbus toggle documents              # disable/enable a category (photos|videos|documents)
nimbus auth refresh                  # re-validate the stored session
nimbus auth logout                   # delete the stored session
```

State lives in `~/.local/state/nimbus/` (`session.json` 0600, `sync.db` 0600,
`last-run.json`, `last-run.log` 0600, `sync.lock`). Synced files land in
`~/Pictures/iCloud/YYYY/MM/`, `~/Videos/iCloud/YYYY/MM/` and
`~/Documents/iCloud/<folder>/`. Delete a synced file locally and the next run
re-downloads it; delete the whole state dir to start over (requires re-login).

## Uninstall

```sh
systemctl --user disable --now nimbus.timer
rm ~/.config/systemd/user/nimbus.{service,timer}
rm -rf ~/.config/omarchy/plugins/io.github.NSJohansson.nimbus   # widget
rm ~/.local/bin/nimbus ~/.local/bin/nimbus-run ~/.local/bin/nimbus-status
rm -rf ~/.local/state/nimbus                                     # session + state
# synced media under ~/Pictures/iCloud, ~/Videos/iCloud, ~/Documents/iCloud
# is left in place — delete manually if you want it gone
```

## Milestones

- [x] M1 — Auth: login + 2FA + session refresh, hardened session store
- [x] M2 — Query: enumerate assets, `list` subcommand
- [x] M3 — Sync: full download, folder layout, hash verify, resumable state DB
- [x] M4 — Incremental: changes-only sync (CloudKit sync cursor), timer, notify-send
- [x] M5 — Live Photo `.mov` sidecars (`IMG_0001_3.mov` next to the photo)
- [ ] M5b — RAW pairs, XMP/EXIF date setting

## Pitfalls

- Apple changes these private endpoints without notice — protocol details are
  pinned behind the `nimbus-photos` crate API; add a version probe.
- Advanced Data Protection blocks web access entirely.
- iCloud China uses `icloud.com.cn` endpoints.
- Rate limiting caps concurrency at the IP level (default 6 parallel).
