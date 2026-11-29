// SPDX-License-Identifier: MIT
//! nimbus — sync your iCloud Photos, Videos and Drive documents into Omarchy.
//!
//! Subcommands: `sync`, `list`, `auth login`, `status`.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

mod sync;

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
    Toggle { category: String },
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
                    nimbus_auth::http::shared(http_client(std::time::Duration::from_secs(60))?),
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
                println!(
                    "logged in; session stored at {:?}",
                    nimbus_auth::session_path()?
                );
            }
            AuthCommands::Refresh => {
                let session = nimbus_auth::load_session()?
                    .context("no stored session; run `auth login` first")?;
                // A subprocess can't export ICLOUD_APPLE_ID into your shell,
                // so fall back to the Apple ID stored in the session.
                let apple_id = cli
                    .apple_id
                    .clone()
                    .or_else(|| session.apple_id.clone())
                    .context("Apple ID required: pass --apple-id, set ICLOUD_APPLE_ID, or re-run `auth login`")?;
                let client = nimbus_auth::AuthClient::new(
                    nimbus_auth::http::shared(http_client(std::time::Duration::from_secs(60))?),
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
            let client = sync::photos_client(&session).await?;
            let records = sync::fetch_records(&client, recent).await?;
            let assets =
                sync::assets_from_records(&records, nimbus_photos::AssetSize::Original).await?;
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
            let session = require_session().await?;
            sync::run(
                &session,
                sync::SyncOpts {
                    recent,
                    size: size.into(),
                    skip_videos,
                    dry_run,
                    full,
                },
            )
            .await?;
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

/// One configured HTTP client for all Apple web endpoints (timeouts are
/// mandatory — requests must never hang forever).
fn http_client(timeout: std::time::Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(timeout)
        .build()?)
}

/// Exclusive run lock so a manual `sync` can't overlap the timer run (or
/// itself). Stale locks (holder process dead) are reclaimed.
pub(crate) fn acquire_run_lock() -> Result<std::fs::File> {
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
                if let Ok(pid) = std::fs::read_to_string(&lock_path) {
                    let alive = pid
                        .trim()
                        .parse::<u32>()
                        .map(|p| std::path::Path::new(&format!("/proc/{p}")).exists())
                        .unwrap_or(false);
                    if !alive {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                }
                anyhow::bail!(
                    "another nimbus sync is already running (lock: {})",
                    lock_path.display()
                );
            }
        }
    }
    anyhow::bail!("could not acquire run lock: {}", lock_path.display())
}

async fn require_session() -> Result<nimbus_auth::Session> {
    nimbus_auth::load_session()?.context("no stored session; run `nimbus auth login` first")
}
