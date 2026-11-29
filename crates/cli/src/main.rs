// SPDX-License-Identifier: MIT
//! nimbus — sync your iCloud Photos, Videos and Drive documents into Omarchy.
//!
//! Subcommands: `sync`, `list`, `auth login`, `status`.

use std::path::Path;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "nimbus",
    version,
    about = "Sync iCloud Photos, Videos and Drive documents into ~/Pictures/iCloud, ~/Videos/iCloud and ~/Documents/iCloud"
)]
struct Cli {
    /// Apple ID (iCloud email). Falls back to $ICLOUD_APPLE_ID.
    #[arg(long, env = "ICLOUD_APPLE_ID", global = true)]
    apple_id: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Download new photos/videos (incremental, resumable).
    Sync {
        /// Only download the N most recent assets.
        #[arg(long)]
        recent: Option<u32>,
        /// original | medium | thumb
        #[arg(long, value_enum, default_value_t = Size::Original)]
        size: Size,
        #[arg(long)]
        skip_videos: bool,
        /// Show what would be downloaded without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Force a full-library listing instead of incremental changes.
        #[arg(long)]
        full: bool,
    },
    /// List assets in the iCloud library without downloading.
    List {
        #[arg(long)]
        recent: Option<u32>,
    },
    /// Authentication and session management.
    Auth {
        #[command(subcommand)]
        action: AuthCommands,
    },
    /// Show sync state: session validity, cursor, downloaded count.
    Status,
    /// Toggle which categories sync downloads (photos | videos | documents).
    Toggle {
        category: String,
    },
}

#[derive(Subcommand)]
enum AuthCommands {
    /// Log in with Apple ID + password, handle 2FA, store the session.
    Login,
    /// Force a session refresh.
    Refresh,
    /// Forget the stored session.
    Logout,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Size {
    Original,
    Medium,
    Thumb,
}

impl From<Size> for nimbus_photos::AssetSize {
    fn from(s: Size) -> Self {
        match s {
            Size::Original => Self::Original,
            Size::Medium => Self::Medium,
            Size::Thumb => Self::Thumb,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "nimbus=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let apple_id = || {
        cli.apple_id
            .clone()
            .context("Apple ID required: pass --apple-id or set ICLOUD_APPLE_ID")
    };

    match cli.command {
        Commands::Auth { action } => match action {
            AuthCommands::Login => {
                // Prompt when not given via --apple-id / ICLOUD_APPLE_ID.
                let apple_id = match apple_id() {
                    Ok(id) => id,
                    Err(_) => {
                        let mut line = String::new();
                        eprint!("iCloud Apple ID: ");
                        std::io::Write::flush(&mut std::io::stdout())?;
                        std::io::stdin().read_line(&mut line)?;
                        let id = line.trim().to_string();
                        if id.is_empty() {
                            anyhow::bail!("Apple ID required");
                        }
                        id
                    }
                };
                let password = match std::env::var("ICLOUD_PASSWORD") {
                    Ok(p) => p,
                    Err(_) => rpassword::prompt_password("iCloud password: ")?,
                };
                let client = nimbus_auth::AuthClient::new(
                    http_client(std::time::Duration::from_secs(60))?,
                    apple_id.clone(),
                );
                let mut session = match client.begin_login(&password).await? {
                    nimbus_auth::LoginStep::Done(s) => s,
                    nimbus_auth::LoginStep::TwoFactorRequired(pending) => {
                        let pending = pending.request_device_code().await?;
                        println!("2FA code requested — check your trusted devices");
                        let code = rpassword::prompt_password("2FA code: ")?;
                        pending.submit_2fa(&code).await?
                    }
                };
                // Persist the Apple ID so later `auth refresh` doesn't need the env var.
                session.apple_id = Some(apple_id.clone());
                nimbus_auth::save_session(&session)?;
                // Also record it in sync.db so the status script / bar widget
                // can show the account without reading the 0600 session file.
                nimbus_download::SyncDb::open()?.set_meta("apple_id", &apple_id)?;
                println!("logged in; session stored at {:?}", nimbus_auth::session_path()?);
            }
            AuthCommands::Refresh => {
                let session = nimbus_auth::load_session()?.context("no stored session; run `auth login` first")?;
                // A subprocess can't export ICLOUD_APPLE_ID into your shell,
                // so fall back to the Apple ID stored in the session.
                let apple_id = cli
                    .apple_id
                    .clone()
                    .or_else(|| session.apple_id.clone())
                    .context("Apple ID required: pass --apple-id, set ICLOUD_APPLE_ID, or re-run `auth login`")?;
                let client = nimbus_auth::AuthClient::new(
                    http_client(std::time::Duration::from_secs(60))?,
                    apple_id,
                );
                let session = client.resume(&session).await?;
                nimbus_auth::save_session(&session)?;
                println!("session refreshed");
            }
            AuthCommands::Logout => {
                if nimbus_auth::delete_session()? {
                    println!("session removed");
                } else {
                    println!("no stored session");
                }
            }
        },
        Commands::List { recent } => {
            let session = require_session().await?;
            let client = photos_client(&session).await?;
            let records = fetch_records(&client, recent).await?;
            let assets = assets_from_records(&records, nimbus_photos::AssetSize::Original).await?;
            let shown = match recent {
                Some(n) => assets.into_iter().take(n as usize).collect(),
                None => assets,
            };
            for a in &shown {
                println!(
                    "{}\t{:?}\t{}\t{} bytes",
                    a.filename,
                    a.media_type,
                    a.capture_date
                        .map(|d| d.to_rfc3339())
                        .unwrap_or_else(|| "?".into()),
                    a.size
                );
            }
            println!("{} asset(s)", shown.len());
        }
        Commands::Sync {
            recent,
            size,
            skip_videos,
            dry_run,
            full,
        } => {
            let _lock = acquire_run_lock()?;
            let session = require_session().await?;
            let client = photos_client(&session).await?;
            let db = nimbus_download::SyncDb::open()?;

            // M4: incremental via the CloudKit sync cursor. The very first
            // sync (baseline not done yet) always does a full listing — the
            // bootstrap drain only captured the cursor, not the records.
            let cursor = db.cursor()?;
            let baseline_done = db.baseline_done()?;
            let records = if full || !baseline_done {
                let all = fetch_records(&client, recent).await?;
                if cursor.is_none() {
                    if let Ok(Some(t)) = client.bootstrap_cursor().await {
                        db.set_cursor(&t)?;
                    }
                }
                all
            } else {
                // Safety net: the changes feed can silently miss additions
                // (e.g. records consumed while a bug dropped them, or feed
                // quirks). If the index holds more assets than we have synced
                // locally, fall back to a full listing.
                let media_synced = db.count_media()?;
                let index_total = client.count_assets().await.unwrap_or(0);
                if index_total > media_synced as u64 {
                    eprintln!(
                        "index has {index_total} assets but only {media_synced} synced locally; falling back to full listing"
                    );
                    client.list_all_assets().await?
                } else {
                match &cursor {
                    Some(c) => match client.changes_since(Some(c)).await {
                        Ok((recs, token)) => {
                            if let Some(t) = token {
                                db.set_cursor(&t)?;
                            }
                            recs
                        }
                        Err(e)
                            if matches!(
                                e.downcast_ref::<nimbus_photos::PhotosError>(),
                                Some(nimbus_photos::PhotosError::BadContinuation)
                            ) =>
                        {
                            eprintln!("sync cursor expired; re-baselining with a full listing");
                            client.list_all_assets().await?
                        }
                        Err(e) => return Err(e),
                    },
                    None => client.list_all_assets().await?,
                }
                }
            };

            let mut assets = assets_from_records(&records, size.into()).await?;
            assets.retain(|a| {
                if skip_videos && a.media_type == nimbus_photos::records::MediaType::Video {
                    return false;
                }
                let cat = category_of(a);
                db.category_enabled(&cat).unwrap_or(true)
            });
            let assets = match recent {
                Some(n) => assets.into_iter().take(n as usize).collect(),
                None => assets,
            };
            println!("{} asset(s) to consider (size={:?}, dry_run={})", assets.len(), size, dry_run);
            if dry_run {
                for a in &assets {
                    println!("would download {}", a.filename);
                }
                return Ok(());
            }
            let http = http_client(std::time::Duration::from_secs(300))?;
            let paths = nimbus_download::LibraryPaths::new()?;
            nimbus_download::sweep_stale_parts(&paths).await;
            let dl = std::sync::Arc::new(nimbus_download::Downloader::new(http.clone(), db, paths.clone()));
            // Download with bounded concurrency (the Downloader's semaphore).
            use futures_util::StreamExt as _;
            eprintln!("downloading {} assets...", assets.len());
            let total = assets.len();
            // Continue on per-file errors; report the failures at the end.
            let results: Vec<_> = futures_util::stream::iter(assets.iter().enumerate().map(
                |(i, asset)| {
                    let dl = dl.clone();
                    async move {
                        match dl.fetch(asset).await {
                            Ok(path) => Ok::<_, anyhow::Error>((i, asset.filename.clone(), Some(path))),
                            Err(e) => {
                                eprintln!("FAILED {} : {e}", asset.filename);
                                Ok((i, asset.filename.clone(), None))
                            }
                        }
                    }
                },
            ))
            .buffer_unordered(8)
            .collect()
            .await;
            let mut results: Vec<_> = results.into_iter().collect::<Result<Vec<_>, _>>()?;
            results.sort_by_key(|(i, _, _)| *i);
            let mut failed = 0;
            for (i, name, path) in results {
                if i % 50 == 0 || i == total - 1 {
                    eprintln!("progress {}/{}", i + 1, total);
                }
                match path {
                    Some(p) => println!("synced {} -> {}", name, p.display()),
                    None => failed += 1,
                }
            }
            if failed > 0 {
                eprintln!("{failed} file(s) failed; they will be retried on the next run");
            }
            // Live Photo sidecars (M5): resVidCompl -> <stem>_3.mov next to photo.
            for asset in &assets {
                if asset.media_type == nimbus_photos::records::MediaType::LivePhoto {
                    if let (Some(url), Some(ck)) =
                        (&asset.live_video, &asset.live_video_checksum)
                    {
                        let sidecar = nimbus_photos::records::Asset {
                            record_name: format!("{}-live", asset.record_name),
                            filename: nimbus_photos::records::live_video_filename(
                                &asset.filename,
                            ),
                            // Image type so it lands in Pictures/ next to the photo.
                            media_type: nimbus_photos::records::MediaType::Image,
                            download_url: url.clone(),
                            checksum: ck.clone(),
                            size: asset.live_video_size.unwrap_or(0),
                            capture_date: asset.capture_date,
                            live_video: None,
                            live_video_checksum: None,
                            live_video_size: None,
                        };
                        match dl.fetch(&sidecar).await {
                            Ok(p) => println!("synced {} -> {}", sidecar.filename, p.display()),
                            Err(e) => eprintln!("live video {} failed: {e}", sidecar.filename),
                        }
                    }
                }
            }
            if full || !baseline_done {
                dl.db.set_baseline_done()?;
            }

            // ---------- iCloud Drive documents ----------
            if dl.db.category_enabled("documents")? {
                let drive_base = session.drive_base();
                let doc_base = session.doc_base();
                if let (Some(drive_base), Some(doc_base)) = (drive_base, doc_base) {
                    let drive = nimbus_drive::DriveClient::new(
                        http.clone(),
                        drive_base.clone(),
                        doc_base.clone(),
                        &session.cookies,
                    );
                    match drive.walk().await {
                        Ok(files) => {
                            eprintln!("drive: {} document(s)", files.len());
                            let docs_dir = paths.documents.clone();
                            for f in &files {
                                let url = match drive.download_url(&f.document_id).await {
                                    Ok(u) => u,
                                    Err(e) => {
                                        eprintln!("FAILED {} : {e}", f.rel_path);
                                        continue;
                                    }
                                };
                                let asset = nimbus_photos::records::Asset {
                                    record_name: f.document_id.clone(),
                                    filename: Path::new(&f.rel_path)
                                        .file_name()
                                        .map(|s| s.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| f.rel_path.clone()),
                                    media_type: nimbus_photos::records::MediaType::Image, // unused for docs
                                    download_url: url,
                                    checksum: String::new(),
                                    size: f.size,
                                    capture_date: None,
                                    live_video: None,
                                    live_video_checksum: None,
                                    live_video_size: None,
                                };
                                let rel = nimbus_auth::sanitize_rel_path(&f.rel_path);
                                let dest_dir = docs_dir.join(
                                    Path::new(&rel).parent().unwrap_or(Path::new("")),
                                );
                                match dl.fetch_at(&asset, &dest_dir).await {
                                    Ok(p) => println!("synced {} -> {}", f.rel_path, p.display()),
                                    Err(e) => eprintln!("FAILED {} : {e}", f.rel_path),
                                }
                            }
                        }
                        Err(e) => eprintln!("drive listing failed: {e}"),
                    }
                }
            }
        }
        Commands::Toggle { category } => {
            let cat = category.to_lowercase();
            if !["photos", "videos", "documents"].contains(&cat.as_str()) {
                anyhow::bail!("category must be photos, videos or documents");
            }
            let db = nimbus_download::SyncDb::open()?;
            let now = !db.category_enabled(&cat)?;
            db.set_category(&cat, now)?;
            println!("{cat}: {}", if now { "enabled" } else { "disabled" });
        }
        Commands::Status => {
            match nimbus_auth::load_session()? {
                Some(s) => println!("session: stored for dsid {}, saved {}", s.dsid, s.saved_at),
                None => println!("session: none (run `auth login`)"),
            }
            let db = nimbus_download::SyncDb::open()?;
            println!("synced records: {}", db.count()?);
            match db.cursor()? {
                Some(c) => println!("sync cursor: {c}"),
                None => println!("sync cursor: none (first run)"),
            }
        }
    }
    Ok(())
}

/// Map an asset to its sync category for the per-category toggles.
fn category_of(a: &nimbus_photos::records::Asset) -> String {
    match a.media_type {
        nimbus_photos::records::MediaType::Video => "videos".into(),
        _ => {
            let ext = a
                .filename
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_lowercase();
            const DOCS: [&str; 8] = ["pdf", "doc", "docx", "pages", "txt", "xls", "xlsx", "ppt"];
            if DOCS.contains(&ext.as_str()) {
                "documents".into()
            } else {
                // everything else (incl. RAW formats like .cr2) is photos
                "photos".into()
            }
        }
    }
}

async fn require_session() -> Result<nimbus_auth::Session> {
    nimbus_auth::load_session()?.context("no stored session; run `nimbus auth login` first")
}

/// Fetch asset records: with `recent = Some(n)`, use the count index to jump
/// straight to the last n positions instead of paging the whole library.
async fn fetch_records(
    client: &nimbus_photos::PhotosClient,
    recent: Option<u32>,
) -> Result<Vec<nimbus_photos::records::CkRecord>> {
    match recent {
        Some(n) => {
            let total = client.count_assets().await?;
            let start = total.saturating_sub(n as u64);
            let mut out = Vec::new();
            let mut cont: Option<String> = None;
            let mut pages = 0u32;
            loop {
                pages += 1;
                if pages > 10_000 {
                    anyhow::bail!("query exceeded 10000 pages; aborting");
                }
                let page = client.query_assets_from(start, cont.as_deref()).await?;
                out.extend(page.records);
                match page.continuation {
                    Some(c) if !c.is_empty() && Some(&c) != cont.as_ref() => cont = Some(c),
                    Some(_) => anyhow::bail!("server repeated the same continuation marker; aborting"),
                    None => break,
                }
            }
            Ok(out)
        }
        None => client.list_all_assets().await,
    }
}

/// One configured HTTP client for all Apple web endpoints (timeouts are
/// mandatory — requests must never hang forever).
fn http_client(timeout: std::time::Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(timeout)
        .build()?)
}

async fn photos_client(session: &nimbus_auth::Session) -> Result<nimbus_photos::PhotosClient> {
    let http = http_client(std::time::Duration::from_secs(60))?;
    let mut client = nimbus_photos::PhotosClient::new(http, session.ck_base_or_default())
        .with_cookies(nimbus_auth::cookie_header(&session.cookies));
    client.discover_zone().await?;
    Ok(client)
}

/// Exclusive run lock so a manual `sync` can't overlap the timer run (or
/// itself): two writers would corrupt the DB and race on the same .part
/// files. Stale locks (holder process dead) are reclaimed.
fn acquire_run_lock() -> Result<std::fs::File> {
    let dir = nimbus_auth::ensure_state_dir()?;
    let lock_path = dir.join("sync.lock");
    for _ in 0..50 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                let _ = write!(f, "{}", std::process::id());
                return Ok(f);
            }
            Err(_) => {
                // Lock exists — reclaim it if the holder is gone.
                if let Ok(pid) = std::fs::read_to_string(&lock_path) {
                    let alive = pid
                        .trim()
                        .parse::<u32>()
                        .map(|p| Path::new(&format!("/proc/{p}")).exists())
                        .unwrap_or(false);
                    if !alive {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                }
                anyhow::bail!("another nimbus sync is already running (lock: {})", lock_path.display());
            }
        }
    }
    anyhow::bail!("could not acquire run lock: {}", lock_path.display())
}

/// The "all photos" index query returns a CPLAsset + CPLMaster pair per
/// position; walk the records and parse each pair into a downloadable asset.
async fn assets_from_records(
    records: &[nimbus_photos::records::CkRecord],
    size: nimbus_photos::AssetSize,
) -> Result<Vec<nimbus_photos::records::Asset>> {
    // Records arrive grouped by type within a page; pair via masterRef.
    let mut masters: std::collections::HashMap<String, &nimbus_photos::records::CkRecord> =
        records
            .iter()
            .filter(|r| r.record_type == "CPLMaster")
            .map(|m| (m.record_name.clone(), m))
            .collect();
    let mut out = Vec::new();
    for r in records.iter().filter(|r| r.record_type == "CPLAsset") {
        let master_ref = r
            .fields
            .get("masterRef")
            .and_then(|f| f.get("value"))
            .and_then(|v| v.get("recordName"))
            .and_then(|n| n.as_str());
        let master = master_ref.and_then(|rn| masters.remove(rn));
        match nimbus_photos::records::parse_asset(r, master, size) {
            Some(asset) => out.push(asset),
            None => eprintln!("skipping unparseable asset record {}", r.record_name),
        }
    }
    Ok(out)
}
