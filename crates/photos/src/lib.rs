// SPDX-License-Identifier: MIT
//! CloudKit photo database: zone discovery, queries, paging, and
//! CPLAsset/CPLMaster parsing.
//!
//! Per the icloud.com web client (Oct 2026): base is
//! `<ckdatabasews.url>/database/1/com.apple.photos.cloud/production/private`,
//! the user's library lives in zone `PrimarySync` (discovered via
//! `POST /private/changes/database`), and the "all photos" query uses
//! recordType `CPLAssetAndMasterByAssetDateWithoutHiddenOrDeleted`, which
//! returns a CPLAsset + CPLMaster pair per position — no separate lookup.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::warn;

pub mod records;

/// Base64 decode (Apple sends salts, filenames, checksums base64-encoded).
/// Shared implementation lives in nimbus-auth so it can't drift.
pub(crate) fn srp_b64_decode(s: &str) -> Option<Vec<u8>> {
    nimbus_auth::srp::base64_decode(s)
}

#[derive(Debug, Error)]
pub enum PhotosError {
    #[error("CloudKit query failed: {0}")]
    QueryFailed(String),
    #[error("continuation token rejected or expired")]
    BadContinuation,
    #[error("no private photos zone found for this account")]
    NoPhotosZone,
    #[error("session expired or invalid (HTTP {0}); run `nimbus auth login` again")]
    SessionExpired(u16),
}

/// Which asset size to download (mirrors the icloudpd tool's --size).
/// The CLI crate maps this onto a clap `ValueEnum`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AssetSize {
    #[default]
    Original,
    Medium,
    Thumb,
}

/// One page of query results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryPage {
    pub records: Vec<records::CkRecord>,
    /// Opaque CloudKit continuation marker; `None` means the query is done.
    pub continuation: Option<String>,
}

/// CloudKit zone identifier, discovered via `POST /private/changes/database`.
#[derive(Debug, Clone)]
pub struct ZoneId {
    pub zone_name: String,
    pub zone_type: String,
    pub owner_record_name: String,
}

impl Default for ZoneId {
    fn default() -> Self {
        Self {
            zone_name: "PrimarySync".into(),
            zone_type: "REGULAR_CUSTOM_ZONE".into(),
            owner_record_name: String::new(),
        }
    }
}

/// Client for the private CloudKit photo database.
#[derive(Clone)]
pub struct PhotosClient {
    http: std::sync::Arc<dyn nimbus_auth::http::Http>,
    /// Base URL, e.g. "https://p42-ckdatabasews.icloud.com:443" (or http:// for tests).
    pub ck_base: String,
    /// CloudKit container for iCloud Photos.
    pub container: String,
    pub zone: ZoneId,
    /// Pre-rendered `Cookie:` header from the auth session, if any.
    cookie_header: Option<String>,
}

/// Shared response check: maps 421/401 to SessionExpired, other non-2xx and
/// CloudKit serverErrorCode to QueryFailed/BadContinuation.
fn ensure_ok_status(status: reqwest::StatusCode, json: &serde_json::Value) -> Result<()> {
    // CloudKit reports an expired sync token as 4xx + serverErrorCode, so the
    // TOKEN check must come before the generic status mapping.
    if let Some(err) = json.get("serverErrorCode").and_then(|e| e.as_str()) {
        if err.contains("TOKEN") {
            return Err(PhotosError::BadContinuation.into());
        }
    }
    if !status.is_success() {
        if status.as_u16() == 421 || status.as_u16() == 401 {
            return Err(PhotosError::SessionExpired(status.as_u16()).into());
        }
        if let Some(err) = json.get("serverErrorCode").and_then(|e| e.as_str()) {
            return Err(PhotosError::QueryFailed(err.to_string()).into());
        }
        return Err(PhotosError::QueryFailed(format!("HTTP {status}")).into());
    }
    if let Some(err) = json.get("serverErrorCode").and_then(|e| e.as_str()) {
        return Err(PhotosError::QueryFailed(err.to_string()).into());
    }
    Ok(())
}

const MAX_PAGES: u32 = 10_000;

/// Advance a paging loop: returns true when done. Bails on a repeated token
/// (no-progress guard against an infinite loop).
fn advance(token: &mut Option<String>, more: bool, next: Option<String>) -> Result<bool> {
    match (more, next) {
        (true, Some(t)) if Some(&t) != token.as_ref() => {
            *token = Some(t);
            Ok(false)
        }
        (true, Some(_)) => bail!("server repeated the same paging token; aborting"),
        _ => Ok(true),
    }
}

impl PhotosClient {
    pub fn new(http: std::sync::Arc<dyn nimbus_auth::http::Http>, ck_base: String) -> Self {
        let ck_base = if ck_base.starts_with("http://") || ck_base.starts_with("https://") {
            ck_base
        } else {
            format!("https://{ck_base}")
        };
        Self {
            http,
            ck_base,
            container: "com.apple.photos.cloud".into(),
            zone: ZoneId::default(),
            cookie_header: None,
        }
    }

    pub fn with_cookies(mut self, cookie_header: String) -> Self {
        self.cookie_header = Some(cookie_header);
        self
    }

    pub fn with_zone(mut self, zone: ZoneId) -> Self {
        self.zone = zone;
        self
    }

    fn base(&self) -> String {
        format!(
            "{}/database/1/{}/production/private",
            self.ck_base, self.container
        )
    }

    fn records_url(&self, op: &str) -> String {
        format!("{}/records/{op}?remapEnums=True", self.base())
    }

    /// Discover zones via `POST /private/changes/database` and select the
    /// user's primary library zone (`PrimarySync`).
    pub async fn discover_zone(&mut self) -> Result<()> {
        let resp = self
            .apply_headers(self.http.post(&format!("{}/changes/database", self.base())))
            .json(&serde_json::json!({}))
            .send()
            .await?;
        let status = resp.status();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        ensure_ok_status(status, &json)?;
        let zones = json["zones"].as_array().cloned().unwrap_or_default();
        for z in zones {
            if z["deleted"].as_bool() == Some(true) {
                continue;
            }
            let id = &z["zoneID"];
            if id["zoneName"].as_str() == Some("PrimarySync") {
                self.zone = ZoneId {
                    zone_name: "PrimarySync".into(),
                    zone_type: id["zoneType"]
                        .as_str()
                        .unwrap_or("REGULAR_CUSTOM_ZONE")
                        .into(),
                    owner_record_name: id["ownerRecordName"].as_str().unwrap_or("").into(),
                };
                return Ok(());
            }
        }
        Err(PhotosError::NoPhotosZone.into())
    }

    fn zone_id_json(&self) -> serde_json::Value {
        serde_json::json!({
            "zoneName": self.zone.zone_name,
            "zoneType": self.zone.zone_type,
            "ownerRecordName": self.zone.owner_record_name,
        })
    }

    fn apply_headers(&self, req: nimbus_auth::http::ReqBuilder) -> nimbus_auth::http::ReqBuilder {
        // CloudKit rejects requests without an icloud.com Origin ("Missing
        // validate token" otherwise). Headers shared with the other crates.
        let req = nimbus_auth::icloud_web_headers(req);
        match &self.cookie_header {
            Some(c) => req.header("Cookie", c),
            None => req,
        }
    }

    /// Total number of positions in "all photos" via HyperionIndexCountLookup.
    pub async fn count_assets(&self) -> Result<u64> {
        let body = serde_json::json!({
            "zoneID": self.zone_id_json(),
            "query": {
                "recordType": "HyperionIndexCountLookup",
                "filterBy": [{
                    "fieldName": "indexCountID", "comparator": "IN",
                    "fieldValue": { "value": ["CPLAssetByAssetDateWithoutHiddenOrDeleted"], "type": "STRING_LIST" }
                }],
            },
            "resultsLimit": 10,
        });
        let resp = self
            .apply_headers(self.http.post(&self.records_url("query")))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        ensure_ok_status(status, &json)?;
        json["records"][0]["fields"]["itemCount"]["value"]
            .as_u64()
            .context("count_assets: no itemCount in response")
    }

    /// Query one page of "all photos" starting at `start_rank`.
    /// The index recordType returns a CPLAsset + CPLMaster pair per position,
    /// so `page.records` contains both.
    pub async fn query_assets(&self, continuation: Option<&str>) -> Result<QueryPage> {
        self.query_assets_from(0, continuation).await
    }

    pub async fn query_assets_from(
        &self,
        start_rank: u64,
        continuation: Option<&str>,
    ) -> Result<QueryPage> {
        let mut body = serde_json::json!({
            "zoneID": self.zone_id_json(),
            "query": {
                "recordType": "CPLAssetAndMasterByAssetDateWithoutHiddenOrDeleted",
                "filterBy": [
                    { "fieldName": "startRank", "comparator": "EQUALS",
                      "fieldValue": { "value": start_rank, "type": "INT64" } },
                    { "fieldName": "direction", "comparator": "EQUALS",
                      "fieldValue": { "value": "ASCENDING", "type": "STRING" } },
                ],
            },
            "resultsLimit": 198,
            // Only the fields we parse — full records carry huge metadata blobs.
            "desiredKeys": [
                "recordName", "recordType", "masterRef", "assetDate",
                "filenameEnc", "itemType", "originalCreationDate",
                "resOriginalRes", "resJPEGMedRes", "resJPEGThumbRes", "resVidCompl",
            ],
        });
        if let Some(c) = continuation {
            body["continuationMarker"] = serde_json::Value::String(c.to_string());
        }
        let resp = self
            .apply_headers(self.http.post(&self.records_url("query")))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        ensure_ok_status(status, &json)?;
        let records = serde_json::from_value(
            json.get("records")
                .cloned()
                .unwrap_or(serde_json::Value::Array(vec![])),
        )
        .context("parsing records array")?;
        let continuation = json["continuationMarker"].as_str().map(|s| s.to_string());
        Ok(QueryPage {
            records,
            continuation,
        })
    }

    /// Enumerate all assets, following continuation tokens to completion.
    pub async fn list_all_assets(&self) -> Result<Vec<records::CkRecord>> {
        // Split the index into ranges of 99 positions (198 records = one
        // page) and query them in parallel, like the icloud.com web client.
        let total = self.count_assets().await?;
        const RANGE: u64 = 99;
        let starts: Vec<u64> = (0..total).step_by(RANGE as usize).collect();
        let n_ranges = starts.len();
        tracing::debug!(total, ranges = starts.len(), "parallel range listing");
        // Apple rate-limits metadata requests per IP (~2.5s each); concurrent
        // range queries get throttled hard, so keep this sequential.
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let mut handles = Vec::new();
        for start in starts {
            let sem = sem.clone();
            let client = self.clone();
            handles.push(tokio::spawn(async move {
                let _p = sem.acquire().await.map_err(|e| anyhow::anyhow!(e))?;
                // Each position = 2 records (asset + master); resultsLimit
                // counts records, so 198 records = 99 positions = one range.
                // Do NOT follow continuationMarker blindly — it drifts past
                // the range; instead re-query at the first missing position.
                let mut out = Vec::new();
                let mut got_positions = 0u64;
                let mut range_err: Option<anyhow::Error> = None;
                for attempt in 1..=3u32 {
                    match client.query_assets_from(start + got_positions, None).await {
                        Ok(page) => {
                            let n = page.records.len() as u64;
                            out.extend(page.records);
                            got_positions += n / 2;
                            if n == 0 || got_positions >= RANGE || page.continuation.is_none() {
                                range_err = None;
                                break;
                            }
                        }
                        Err(e) => {
                            range_err = Some(e);
                            if attempt < 3 {
                                tokio::time::sleep(std::time::Duration::from_secs(
                                    2 * attempt as u64,
                                ))
                                .await;
                            }
                        }
                    }
                }
                tracing::debug!(start, records = out.len(), "range done");
                match range_err {
                    Some(e) => Err(e.context(format!("range starting at {start} failed"))),
                    None => Ok(out),
                }
            }));
        }
        let mut all = Vec::new();
        let mut done = 0;
        let mut failed_ranges = 0;
        for h in handles {
            match h.await {
                Ok(Ok(recs)) => all.extend(recs),
                Ok(Err(e)) => {
                    failed_ranges += 1;
                    warn!(error = %e, "range listing failed; continuing without it");
                }
                Err(e) => {
                    failed_ranges += 1;
                    warn!(error = %e, "range task panicked; continuing without it");
                }
            }
            done += 1;
            if done % 10 == 0 {
                eprintln!("listed {done}/{n_ranges} ranges ({} records)", all.len());
            }
        }
        eprintln!(
            "listing done: {} records ({failed_ranges} range(s) failed)",
            all.len()
        );
        if failed_ranges == n_ranges && n_ranges > 0 {
            bail!("all {n_ranges} range queries failed; aborting listing");
        }
        // Ranges may overlap at the edges; dedupe by recordName.
        let mut seen = std::collections::HashSet::new();
        all.retain(|r| seen.insert(r.record_name.clone()));
        Ok(all)
    }

    /// Incremental sync via `/records/changes`: POST the stored `syncToken`,
    /// follow `moreComing` pages, and return the changed records (deletions
    /// filtered out) plus the new token to persist.
    ///
    /// With `cursor == None` this returns the full baseline change set plus
    /// the initial token. For cursor bootstrap prefer [`Self::bootstrap_cursor`],
    /// which takes the token from the first page without draining the feed.
    /// Bootstrap the sync cursor: drain the `records/changes` feed once
    /// (without a token) and return the FINAL syncToken. CloudKit only emits
    /// the definitive token after the last `moreComing` page, so this is a
    /// one-time full pass; afterwards `changes_since` is incremental.
    /// One `records/changes` page. Returns (records, moreComing, syncToken).
    /// Bails if the server repeats the same token with moreComing=true
    /// (no-progress guard against an infinite paging loop).
    async fn changes_page(
        &self,
        token: Option<&str>,
    ) -> Result<(Vec<records::CkRecord>, bool, Option<String>)> {
        let mut body = serde_json::json!({
            "zoneID": self.zone_id_json(),
            "resultsLimit": 200,
        });
        if let Some(t) = token {
            body["syncToken"] = serde_json::Value::String(t.to_string());
        }
        let resp = self
            .apply_headers(self.http.post(&self.records_url("changes")))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        ensure_ok_status(status, &json)?;
        let mut out = Vec::new();
        if let Some(recs) = json["records"].as_array() {
            for r in recs {
                // Deleted records arrive as {"recordName": ..., "deleted": true}.
                if r.get("deleted").and_then(|d| d.as_bool()).unwrap_or(false) {
                    continue;
                }
                // Keep both CPLAsset and CPLMaster: pairing happens in the
                // caller via masterRef, and dropping masters here would make
                // every changed asset unparseable (new uploads silently lost).
                if !matches!(
                    r["recordType"].as_str(),
                    Some("CPLAsset") | Some("CPLMaster")
                ) {
                    continue;
                }
                if let Ok(rec) = serde_json::from_value::<records::CkRecord>(r.clone()) {
                    out.push(rec);
                }
            }
        }
        let more = json["moreComing"].as_bool().unwrap_or(false);
        let next = json["syncToken"].as_str().map(|s| s.to_string());
        Ok((out, more, next))
    }

    pub async fn bootstrap_cursor(&self) -> Result<Option<String>> {
        let mut token: Option<String> = None;
        let mut pages = 0u32;
        loop {
            pages += 1;
            if pages > MAX_PAGES {
                bail!("changes feed exceeded {MAX_PAGES} pages; aborting");
            }
            let (recs, more, next) = self.changes_page(token.as_deref()).await?;
            tracing::debug!(records = recs.len(), more, "bootstrap changes page");
            if advance(&mut token, more, next.clone())? {
                return Ok(next.or(token));
            }
        }
    }

    pub async fn changes_since(
        &self,
        cursor: Option<&str>,
    ) -> Result<(Vec<records::CkRecord>, Option<String>)> {
        let mut out = Vec::new();
        let mut token = cursor.map(|s| s.to_string());
        let mut pages = 0u32;
        loop {
            pages += 1;
            if pages > MAX_PAGES {
                bail!("changes feed exceeded {MAX_PAGES} pages; aborting");
            }
            let (recs, more, next) = self.changes_page(token.as_deref()).await?;
            out.extend(recs);
            tracing::debug!(records = out.len(), more, "changes page");
            if advance(&mut token, more, next.clone())? {
                return Ok((out, next));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve one canned HTTP response on a loopback port; returns the base URL.
    async fn serve_once(body: serde_json::Value) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            serde_json::to_string(&body).unwrap().len(),
            serde_json::to_string(&body).unwrap()
        );
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(payload.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    fn client(base: String) -> PhotosClient {
        PhotosClient::new(nimbus_auth::http::shared(reqwest::Client::new()), base)
    }

    #[tokio::test]
    async fn query_parses_records_and_continuation() {
        let base = serve_once(serde_json::json!({
            "records": [{
                "recordName": "asset-1",
                "recordType": "CPLAsset",
                "fields": { "itemType": { "value": "public.image" } }
            }],
            "continuationMarker": "tok-2"
        }))
        .await;
        let page = client(base).query_assets(None).await.unwrap();
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].record_name, "asset-1");
        assert_eq!(page.continuation.as_deref(), Some("tok-2"));
    }

    /// Serve a sequence of canned responses on loopback; returns the base URL.
    async fn serve_seq(bodies: Vec<serde_json::Value>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for body in bodies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let payload = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    serde_json::to_string(&body).unwrap().len(),
                    serde_json::to_string(&body).unwrap()
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, payload.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn list_all_uses_count_then_range_query() {
        // count_assets call, then one range page with no continuation.
        let base = serve_seq(vec![
            serde_json::json!({ "records": [{ "recordName": "c", "recordType": "HyperionIndexCountLookup",
                "fields": { "itemCount": { "value": 1, "type": "INT64" } } }] }),
            serde_json::json!({ "records": [
                { "recordName": "m", "recordType": "CPLMaster", "fields": {} },
                { "recordName": "a", "recordType": "CPLAsset", "fields": {} }
            ] }),
        ])
        .await;
        let all = client(base).list_all_assets().await.unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn changes_since_filters_deletions_and_collects_token() {
        let base = serve_once(serde_json::json!({
            "records": [
                { "recordName": "a", "recordType": "CPLAsset", "fields": {} },
                { "recordName": "gone", "deleted": true },
                { "recordName": "m", "recordType": "CPLMaster", "fields": {} }
            ],
            "syncToken": "tok-new"
        }))
        .await;
        let (recs, token) = client(base).changes_since(Some("tok-old")).await.unwrap();
        // CPLAsset + CPLMaster both kept so the caller can pair them.
        assert_eq!(recs.len(), 2);
        assert!(recs
            .iter()
            .any(|r| r.record_name == "a" && r.record_type == "CPLAsset"));
        assert!(recs
            .iter()
            .any(|r| r.record_name == "m" && r.record_type == "CPLMaster"));
        assert_eq!(token.as_deref(), Some("tok-new"));
    }

    #[tokio::test]
    async fn changes_since_bad_token_maps_to_bad_continuation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let body = r#"{"serverErrorCode":"SYNC_TOKEN_EXPIRED"}"#;
            let payload = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, payload.as_bytes()).await;
        });
        let err = client(format!("http://{addr}"))
            .changes_since(Some("stale"))
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<PhotosError>(),
            Some(PhotosError::BadContinuation)
        ));
    }

    #[tokio::test]
    async fn query_failure_maps_to_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"serverErrorCode":"AUTHENTICATION_FAILED"}"#;
            let payload = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(payload.as_bytes()).await;
        });
        let err = client(format!("http://{addr}"))
            .query_assets(None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"));
    }
}
