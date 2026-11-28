# nimbus

A Rust CLI/daemon that syncs your iCloud content into Omarchy (Arch + Hyprland).

- Photos → `~/Pictures/iCloud/YYYY/MM/`
- Videos (+ Live Photo `.MOV` sidecars) → `~/Videos/iCloud/YYYY/MM/`
- Documents (iCloud Drive) → `~/Documents/iCloud/<folder>/`
- Incremental, resumable, idempotent runs suitable for a systemd timer
- Session reuse so you don't re-authenticate every run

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

## Usage

```sh
cargo build --release
install -Dm755 target/release/nimbus ~/.local/bin/nimbus

nimbus --apple-id you@icloud.com auth login     # enter 2FA code
nimbus sync --recent 50 --dry-run
nimbus sync
nimbus status
```

Environment: `ICLOUD_APPLE_ID`, `ICLOUD_PASSWORD`.

## Install as a user timer

```sh
mkdir -p ~/.config/systemd/user
cp systemd/nimbus.{service,timer} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now nimbus.timer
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
