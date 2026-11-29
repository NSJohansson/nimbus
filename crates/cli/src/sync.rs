// SPDX-License-Identifier: MIT
//! The `sync` subcommand: orchestrates photo + Live sidecar + Drive downloads.

use std::path::Path;

use anyhow::Result;

use crate::http_client;

pub struct SyncOpts {
    pub recent: Option<u32>,
    pub size: nimbus_photos::AssetSize,
    pub skip_videos: bool,
    pub dry_run: bool,
    pub full: bool,
}

pub async fn run(session: &nimbus_auth::Session, opts: SyncOpts) -> Result<()> {
    let _lock = crate::acquire_run_lock()?;
    let client = photos_client(session).await?;
    let db = nimbus_download::SyncDb::open()?;

        // M4: incremental via the CloudKit sync cursor. The very first
        // sync (baseline not done yet) always does a full listing — the
        // bootstrap drain only captured the cursor, not the records.
        let cursor = db.cursor()?;
        let baseline_done = db.baseline_done()?;
let records = if opts.full || !baseline_done {
            let all = fetch_records(&client, opts.recent).await?;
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

        let mut assets = assets_from_records(&records, opts.size).await?;
        assets.retain(|a| {
            if opts.skip_videos && a.media_type == nimbus_photos::records::MediaType::Video {
                return false;
            }
            let cat = category_of(a);
            db.category_enabled(&cat).unwrap_or(true)
        });
        let assets = match opts.recent {
            Some(n) => assets.into_iter().take(n as usize).collect(),
            None => assets,
        };
        println!("{} asset(s) to consider (size={:?}, dry_run={})", assets.len(), opts.size, opts.dry_run);
        if opts.dry_run {
            for a in &assets {
                println!("would download {}", a.filename);
            }
            return Ok(());
        }
        let http = http_client(std::time::Duration::from_secs(300))?;
        let paths = nimbus_download::LibraryPaths::new()?;
        nimbus_download::sweep_stale_parts(&paths).await;
        let dl = std::sync::Arc::new(nimbus_download::Downloader::new(nimbus_auth::http::shared(http.clone()), db, paths.clone()));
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
                    let sidecar = nimbus_download::DownloadItem {
                        id: format!("{}-live", asset.record_name),
                        filename: nimbus_photos::records::live_video_filename(
                            &asset.filename,
                        ),
                        url: url.clone(),
                        size: asset.live_video_size.unwrap_or(0),
                        checksum: ck.clone(),
                    };
                    // Land next to the photo in Pictures/YYYY/MM.
                    let date = asset.capture_date.unwrap_or_else(chrono::Utc::now);
                    let dir = paths.date_dir(false, &date);
                    match dl.fetch_at(&sidecar, &dir).await {
                        Ok(p) => println!("synced {} -> {}", sidecar.filename, p.display()),
                        Err(e) => eprintln!("live video {} failed: {e}", sidecar.filename),
                    }
                }
            }
        }
        if opts.full || !baseline_done {
            dl.set_baseline_done()?;
        }

        // ---------- iCloud Drive documents ----------
        if dl.category_enabled("documents")? {
            let drive_base = session.drive_base();
            let doc_base = session.doc_base();
            if let (Some(drive_base), Some(doc_base)) = (drive_base, doc_base) {
                let drive = nimbus_drive::DriveClient::new(
                    nimbus_auth::http::shared(http.clone()),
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
                            let item = nimbus_download::DownloadItem {
                                id: f.document_id.clone(),
                                filename: Path::new(&f.rel_path)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| f.rel_path.clone()),
                                url,
                                size: f.size,
                                checksum: String::new(),
                            };
                            let rel = nimbus_auth::sanitize_rel_path(&f.rel_path);
                            let dest_dir = docs_dir.join(
                                Path::new(&rel).parent().unwrap_or(Path::new("")),
                            );
                            match dl.fetch_at(&item, &dest_dir).await {
                                Ok(p) => println!("synced {} -> {}", f.rel_path, p.display()),
                                Err(e) => eprintln!("FAILED {} : {e}", f.rel_path),
                            }
                        }
                    }
                    Err(e) => eprintln!("drive listing failed: {e}"),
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
            if nimbus_download::DOCUMENT_EXTENSIONS.contains(&ext.as_str()) {
                "documents".into()
            } else {
                "photos".into()
            }
        }
    }
}

pub(crate) async fn photos_client(session: &nimbus_auth::Session) -> Result<nimbus_photos::PhotosClient> {
    let http = http_client(std::time::Duration::from_secs(60))?;
    let mut client = nimbus_photos::PhotosClient::new(nimbus_auth::http::shared(http), session.ck_base_or_default())
        .with_cookies(nimbus_auth::cookie_header(&session.cookies));
    client.discover_zone().await?;
    Ok(client)
}

/// Fetch asset records: with `recent = Some(n)`, use the count index to jump
/// straight to the last n positions instead of paging the whole library.
pub(crate) async fn fetch_records(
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

/// The "all photos" index query returns a CPLAsset + CPLMaster pair per
/// position; walk the records and parse each pair into a downloadable asset.
pub(crate) async fn assets_from_records(
    records: &[nimbus_photos::records::CkRecord],
    size: nimbus_photos::AssetSize,
) -> Result<Vec<nimbus_photos::records::Asset>> {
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


