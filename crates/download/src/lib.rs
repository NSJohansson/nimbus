// SPDX-License-Identifier: MIT
//! Downloads: concurrency, retries, checksum verification, and the sync
//! state DB (~/.local/state/nimbus/sync.db).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Datelike;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tracing::{info, warn};

pub mod state;

pub use state::SyncDb;

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("checksum mismatch for {filename}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        filename: String,
        expected: String,
        actual: String,
    },
    /// Note: the signed download URL is deliberately NOT part of this error —
    /// it is a bearer URL and must not land in logs.
    #[error("download of {filename} failed after {attempts} attempts: {reason}")]
    Exhausted {
        filename: String,
        attempts: u32,
        reason: String,
    },
    #[error("download of {filename} returned HTTP {status} (permanent, not retried)")]
    PermanentHttp { filename: String, status: u16 },
}

/// File extensions classified as documents (used by the category toggles).
pub const DOCUMENT_EXTENSIONS: [&str; 10] = [
    "pdf", "doc", "docx", "pages", "txt", "xls", "xlsx", "ppt", "key", "numbers",
];

/// Where synced media lands.
#[derive(Debug, Clone)]
pub struct LibraryPaths {
    pub photos: PathBuf,    // ~/Pictures/iCloud
    pub videos: PathBuf,    // ~/Videos/iCloud
    pub documents: PathBuf, // ~/Documents/iCloud
}

impl LibraryPaths {
    pub fn new() -> Result<Self> {
        let home = dirs::home_dir().context("no home directory")?;
        Ok(Self {
            photos: home.join("Pictures/iCloud"),
            videos: home.join("Videos/iCloud"),
            documents: home.join("Documents/iCloud"),
        })
    }

    /// YYYY/MM folder for a capture date, per the flat-by-date layout.
    pub fn date_dir(&self, is_video: bool, date: &chrono::DateTime<chrono::Utc>) -> PathBuf {
        let base = if is_video { &self.videos } else { &self.photos };
        base.join(format!("{:04}", date.year()))
            .join(format!("{:02}", date.month()))
    }
}

/// A minimal downloadable file, decoupled from the photo-library `Asset` type
/// (Drive documents and Live Photo sidecars are not photos — they convert into
/// this instead of fabricating an `Asset`).
#[derive(Debug, Clone)]
pub struct DownloadItem {
    /// Stable record id used for dedupe (recordName / docwsid / "<id>-live").
    pub id: String,
    pub filename: String,
    pub url: String,
    pub size: u64,
    pub checksum: String,
}

impl From<&nimbus_photos::records::Asset> for DownloadItem {
    fn from(a: &nimbus_photos::records::Asset) -> Self {
        Self {
            id: a.record_name.clone(),
            filename: a.filename.clone(),
            url: a.download_url.clone(),
            size: a.size,
            checksum: a.checksum.clone(),
        }
    }
}

/// Downloader configuration.
#[derive(Clone)]
pub struct Downloader {
    http: std::sync::Arc<dyn nimbus_auth::http::Http>,
    db: Arc<SyncDb>,
    paths: LibraryPaths,
    /// Shared across all fetches — this is what actually caps parallelism.
    sem: Arc<Semaphore>,
    max_retries: u32,
}

impl Downloader {
    /// Accessors so callers don't reach into internals.
    pub fn category_enabled(&self, cat: &str) -> Result<bool> {
        self.db.category_enabled(cat)
    }
    pub fn set_baseline_done(&self) -> Result<()> {
        self.db.set_baseline_done()
    }

    pub fn new(
        http: std::sync::Arc<dyn nimbus_auth::http::Http>,
        db: SyncDb,
        paths: LibraryPaths,
    ) -> Self {
        Self::with_concurrency(http, db, paths, 6)
    }

    pub fn with_concurrency(
        http: std::sync::Arc<dyn nimbus_auth::http::Http>,
        db: SyncDb,
        paths: LibraryPaths,
        concurrency: usize,
    ) -> Self {
        Self {
            http,
            db: Arc::new(db),
            paths,
            sem: Arc::new(Semaphore::new(concurrency.max(1))),
            max_retries: 3,
        }
    }

    /// Download one asset with retries + backoff, verify the checksum, and
    /// record it in the state DB. Skips when the same record is already synced.
    pub async fn fetch(&self, asset: &nimbus_photos::records::Asset) -> Result<PathBuf> {
        let item = DownloadItem::from(asset);
        if let Some(path) = self.db.already_synced(&item)? {
            info!(file = %asset.filename, "already synced, skipping");
            return Ok(path);
        }
        let _permit = self.sem.acquire().await.map_err(|e| anyhow::anyhow!(e))?;
        let is_video = asset.media_type == nimbus_photos::records::MediaType::Video;
        let date = asset.capture_date.unwrap_or_else(chrono::Utc::now);
        let dir = self.paths.date_dir(is_video, &date);
        tokio::fs::create_dir_all(&dir).await?;
        let dest = safe_join(&dir, &asset.filename)?;
        let dest = unique_dest(dest).await;
        self.fetch_to(&item, &dest, false).await
    }

    /// Download an asset to an explicit destination (used for Drive
    /// documents, which keep their folder structure instead of YYYY/MM).
    pub async fn fetch_at(&self, item: &DownloadItem, dest_dir: &Path) -> Result<PathBuf> {
        if let Some(path) = self.db.already_synced(item)? {
            return Ok(path);
        }
        let _permit = self.sem.acquire().await.map_err(|e| anyhow::anyhow!(e))?;
        tokio::fs::create_dir_all(dest_dir).await?;
        let dest = safe_join(dest_dir, &item.filename)?;
        let dest = unique_dest(dest).await;
        self.fetch_to(item, &dest, true).await
    }

    /// Shared download core: zero-byte shortcut, retry loop, size verify,
    /// rename into place, record in DB.
    async fn fetch_to(
        &self,
        asset: &DownloadItem,
        dest: &Path,
        allow_zero_byte: bool,
    ) -> Result<PathBuf> {
        // Zero-byte files (e.g. iCloud Drive placeholders) have no content object
        // on cvws — the signed URL 400s — so just create them empty. Only for
        // explicitly-sized records: a photo/sidecar with size 0 means "unknown",
        // and must still be downloaded.
        if allow_zero_byte && asset.size == 0 {
            tokio::fs::write(dest, b"").await?;
            self.db
                .mark_synced(&asset.id, asset, dest, &asset.checksum)?;
            return Ok(dest.to_path_buf());
        }
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match self.try_download(asset, dest).await {
                Ok((tmp, actual_size)) => {
                    // Apple's fileChecksum is an opaque fingerprint, so
                    // integrity is verified by byte size from the record payload.
                    if actual_size != asset.size {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        if attempt >= self.max_retries {
                            return Err(DownloadError::ChecksumMismatch {
                                filename: asset.filename.clone(),
                                expected: format!("{} bytes", asset.size),
                                actual: format!("{actual_size} bytes"),
                            }
                            .into());
                        }
                        warn!(file = %asset.filename, expected = asset.size, actual = actual_size, "size mismatch, will retry");
                        sleep_backoff(attempt).await;
                        continue;
                    }
                    // Only rename into the final destination after verification.
                    tokio::fs::rename(&tmp, dest)
                        .await
                        .with_context(|| format!("renaming into {}", dest.display()))?;
                    self.db
                        .mark_synced(&asset.id, asset, dest, &asset.checksum)?;
                    return Ok(dest.to_path_buf());
                }
                Err(ref e)
                    if matches!(
                        e.downcast_ref::<DownloadError>(),
                        Some(DownloadError::PermanentHttp { .. })
                    ) =>
                {
                    return Err(DownloadError::Exhausted {
                        filename: asset.filename.clone(),
                        attempts: attempt,
                        reason: "permanent HTTP error".to_string(),
                    }
                    .into());
                }
                Err(e) => {
                    if attempt >= self.max_retries {
                        return Err(DownloadError::Exhausted {
                            filename: asset.filename.clone(),
                            attempts: attempt,
                            reason: e.to_string(),
                        }
                        .into());
                    }
                    warn!(file = %asset.filename, attempt, "download failed, retrying");
                    sleep_backoff(attempt).await;
                }
            }
        }
    }

    /// Stream the asset to a unique `.part` temp file (0600) next to `dest`.
    /// Returns (tmp_path, bytes written); the caller verifies and renames.
    /// Large originals come over one ranged stream — Apple doesn't support
    /// multi-connection segmented download per file.
    /// Errors never contain the signed URL (bearer credential).
    async fn try_download(&self, asset: &DownloadItem, dest: &Path) -> Result<(PathBuf, u64)> {
        let resp = self
            .http
            .get(asset.url.as_str())
            .header("Accept", "*/*")
            .send()
            .await
            .context("sending download request")?;
        let status = resp.status();
        if !status.is_success() {
            // 4xx other than 408/429 is permanent — don't waste retries.
            if status.is_client_error() && status.as_u16() != 408 && status.as_u16() != 429 {
                return Err(DownloadError::PermanentHttp {
                    filename: asset.filename.clone(),
                    status: status.as_u16(),
                }
                .into());
            }
            bail!("GET -> HTTP {status}");
        }
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let tmp = dest.with_file_name(format!(
            "{}.{}.{}.part",
            dest.file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default(),
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let mut file = {
            #[cfg(unix)]
            {
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)
                    .await
            }
            #[cfg(not(unix))]
            {
                tokio::fs::File::create(&tmp).await
            }
        }
        .with_context(|| format!("creating {}", tmp.display()))?;
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt as _;
        let mut written = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("reading download body")?;
            written += chunk.len() as u64;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        Ok((tmp, written))
    }
}

/// If `dest` already exists (a different record sanitized to the same name),
/// pick `name_2.ext`, `name_3.ext`, … so we never clobber another file.
async fn unique_dest(dest: PathBuf) -> PathBuf {
    if !dest.exists() {
        return dest;
    }
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = dest.extension().map(|e| e.to_string_lossy().into_owned());
    for i in 2..1000u32 {
        let name = match &ext {
            Some(e) => format!("{}_{}.{}", stem, i, e),
            None => format!("{}_{}", stem, i),
        };
        let cand = dest.with_file_name(name);
        if !cand.exists() {
            return cand;
        }
    }
    dest
}

/// Remove leftover `*.part` temp files older than 24h under the library roots.
pub async fn sweep_stale_parts(paths: &LibraryPaths) {
    for root in [&paths.photos, &paths.videos, &paths.documents] {
        sweep_dir(root, std::time::Duration::from_secs(24 * 3600)).await;
    }
}

fn sweep_dir<'a>(
    root: &'a Path,
    max_age: std::time::Duration,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            let mut entries = rd;
            while let Ok(Some(e)) = entries.next_entry().await {
                let path = e.path();
                if e.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                    stack.push(path);
                } else if path.extension().map(|x| x == "part").unwrap_or(false) {
                    if let Ok(meta) = e.metadata().await {
                        if let Ok(modified) = meta.modified() {
                            if modified.elapsed().unwrap_or_default() > max_age {
                                let _ = tokio::fs::remove_file(&path).await;
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Join `name` onto `dir` after sanitizing, and verify the result stays under
/// `dir` (defense against path traversal via server-controlled names).
fn safe_join(dir: &Path, name: &str) -> Result<PathBuf> {
    let clean = nimbus_auth::sanitize_filename(name);
    // Reject anything that could escape `dir` (absolute path or `..`).
    if Path::new(&clean).components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::RootDir
        )
    }) {
        bail!("unsafe filename rejected: {name:?}");
    }
    Ok(dir.join(&clean))
}

async fn sleep_backoff(attempt: u32) {
    use rand::Rng as _;
    let secs = 2u64.saturating_pow(attempt).min(30);
    // full jitter: avoids a thundering herd against Apple's rate limiter
    let jitter = rand::thread_rng().gen_range(0..=secs.max(1));
    tokio::time::sleep(Duration::from_secs(jitter)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use nimbus_photos::records::{Asset, MediaType};

    const BODY: &[u8] = b"fake-heic-bytes-for-checksum-test";

    fn serve_forever() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut sock = stream.unwrap();
                let mut buf = vec![0u8; 65536];
                let _ = std::io::Read::read(&mut sock, &mut buf);
                let payload = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    BODY.len()
                );
                let _ = std::io::Write::write_all(&mut sock, payload.as_bytes());
                let _ = std::io::Write::write_all(&mut sock, BODY);
            }
        });
        format!("http://{addr}/IMG_0001.HEIC")
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nimbus-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_asset(url: String) -> Asset {
        Asset {
            record_name: "asset-1".into(),
            filename: "IMG_0001.HEIC".into(),
            media_type: MediaType::Image,
            download_url: url,
            checksum: "fingerprint".into(),
            size: BODY.len() as u64,
            capture_date: Some(chrono::DateTime::from_timestamp_millis(1_700_000_000_000).unwrap()),
            live_video: None,
            live_video_checksum: None,
            live_video_size: None,
        }
    }

    fn test_downloader(root: &Path) -> Downloader {
        let db = SyncDb::open_path(&root.join("sync.db")).unwrap();
        let paths = LibraryPaths {
            photos: root.join("Pictures/iCloud"),
            videos: root.join("Videos/iCloud"),
            documents: root.join("Documents/iCloud"),
        };
        Downloader::with_concurrency(
            nimbus_auth::http::shared(reqwest::Client::new()),
            db,
            paths,
            2,
        )
    }

    #[tokio::test]
    async fn fetch_downloads_verifies_and_marks_synced() {
        let url = serve_forever();
        let root = temp_root("fetch");
        let dl = test_downloader(&root);

        let asset = test_asset(url);
        let path = dl.fetch(&asset).await.unwrap();
        assert!(
            path.ends_with("2023/11/IMG_0001.HEIC"),
            "{}",
            path.display()
        );
        assert_eq!(std::fs::read(&path).unwrap(), BODY);

        // Second run: dedupe hits and returns the stored path without a
        // re-download.
        let path2 = dl.fetch(&asset).await.unwrap();
        assert_eq!(path, path2);
        assert_eq!(dl.db.count().unwrap(), 1);
    }

    #[tokio::test]
    async fn fetch_rejects_size_mismatch() {
        let url = serve_forever();
        let root = temp_root("badsize");
        let mut dl = test_downloader(&root);
        dl.max_retries = 1; // keep the test fast: no backoff sleep
        let mut asset = test_asset(url);
        asset.size = 999_999; // wrong on purpose
        let err = dl.fetch(&asset).await.unwrap_err();
        assert!(err.to_string().contains("mismatch"), "{err}");
        assert_eq!(dl.db.count().unwrap(), 0);
    }
}
