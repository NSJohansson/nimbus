// SPDX-License-Identifier: MIT
//! iCloud Drive via the drivews/docws web services (pyiCloud flow):
//! - list folder:  POST {drivews}/retrieveItemDetailsInFolders  [{"drivewsid": ...}]
//! - download:     GET  {docws}/ws/com.apple.CloudDocs/download/by_id?document_id=<id>
//!                 → {"data_token": {"url": ...}} → GET that URL for the bytes

use anyhow::{Context, Result};
use serde::Deserialize;
use thiserror::Error;

pub const CLOUD_DOCS_ZONE: &str = "com.apple.CloudDocs";
pub const ROOT_ID: &str = "FOLDER::com.apple.CloudDocs::root";

#[derive(Debug, Error)]
pub enum DriveError {
    #[error("drive request failed: HTTP {0}")]
    Http(u16),
    #[error("drive item not found: {0}")]
    NotFound(String),
}

/// One item in a Drive folder.
#[derive(Debug, Clone, Deserialize)]
pub struct DriveItem {
    pub drivewsid: String,
    #[serde(default)]
    pub docwsid: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String, // FILE | FOLDER | APP_LIBRARY
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub extension: String,
}

/// A file queued for download, with its path relative to the Drive root.
#[derive(Debug, Clone)]
pub struct DriveFile {
    pub document_id: String,
    pub rel_path: String,
    pub size: u64,
}

pub struct DriveClient {
    http: std::sync::Arc<dyn nimbus_auth::http::Http>,
    pub drive_base: String,
    pub doc_base: String,
    cookie_header: String,
}

impl DriveClient {
    pub fn new(
        http: std::sync::Arc<dyn nimbus_auth::http::Http>,
        drive_base: String,
        doc_base: String,
        cookies: &[nimbus_auth::Cookie],
    ) -> Self {
        Self {
            http,
            drive_base,
            doc_base,
            cookie_header: nimbus_auth::cookie_header(cookies),
        }
    }

    fn apply(&self, req: nimbus_auth::http::ReqBuilder) -> nimbus_auth::http::ReqBuilder {
        nimbus_auth::icloud_web_headers(req)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.icloud.com")
            .header("Cookie", &self.cookie_header)
    }

    /// List the direct children of a folder.
    pub async fn list_folder(&self, drivewsid: &str) -> Result<Vec<DriveItem>> {
        let body = serde_json::json!([{ "drivewsid": drivewsid, "partialData": false }]);
        let resp = self
            .apply(
                self.http
                    .post(&format!("{}/retrieveItemDetailsInFolders", self.drive_base)),
            )
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            return Err(DriveError::Http(status.as_u16()).into());
        }
        let items = json[0]["items"].as_array().cloned().unwrap_or_default();
        items
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()
            .context("parsing drive items")
    }

    /// Recursively walk the Drive root, returning files with root-relative
    /// paths. App libraries and the trash are skipped.
    pub async fn walk(&self) -> Result<Vec<DriveFile>> {
        const MAX_DEPTH: usize = 32;
        let mut out = Vec::new();
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut pending: Vec<(String, String)> = vec![(ROOT_ID.to_string(), String::new())];
        while let Some((id, prefix)) = pending.pop() {
            // Guard against cyclic folder listings from the server.
            if !visited.insert(id.clone()) || prefix.matches('/').count() >= MAX_DEPTH {
                tracing::warn!(folder = %id, "skipping already-visited or too-deep folder");
                continue;
            }
            for item in self.list_folder(&id).await? {
                match item.kind.as_str() {
                    "FOLDER" => {
                        let name = nimbus_auth::sanitize_filename(&item.name);
                        let rel = if prefix.is_empty() {
                            name
                        } else {
                            format!("{}/{}", prefix, name)
                        };
                        pending.push((item.drivewsid, rel));
                    }
                    "FILE" => {
                        let mut name = nimbus_auth::sanitize_filename(&item.name);
                        if !item.extension.is_empty()
                            && !name
                                .to_lowercase()
                                .ends_with(&format!(".{}", item.extension.to_lowercase()))
                        {
                            name = format!("{}.{}", name, item.extension);
                        }
                        let rel = if prefix.is_empty() {
                            name
                        } else {
                            format!("{}/{}", prefix, name)
                        };
                        let doc_id = if item.docwsid.is_empty() {
                            item.drivewsid.clone()
                        } else {
                            item.docwsid.clone()
                        };
                        out.push(DriveFile {
                            document_id: doc_id,
                            rel_path: rel,
                            size: item.size,
                        });
                    }
                    _ => {} // APP_LIBRARY etc.
                }
            }
        }
        Ok(out)
    }

    /// Resolve a document_id to a direct download URL (data_token/package_token).
    pub async fn download_url(&self, document_id: &str) -> Result<String> {
        // docws requires the token from the X-APPLE-WEBAUTH-VALIDATE cookie.
        let token = self
            .cookie_header
            .split(';')
            .map(|c| c.trim())
            .find_map(|c| c.strip_prefix("X-APPLE-WEBAUTH-VALIDATE="))
            .and_then(|v| {
                v.trim_matches('"')
                    .split("t=")
                    .nth(1)
                    .map(|t| t.split(':').next().unwrap_or(t).to_string())
            });
        let mut query = vec![("document_id", document_id.to_string())];
        if let Some(t) = &token {
            query.push(("token", t.clone()));
        }
        let resp = self
            .apply(self.http.get(&format!(
                "{}/ws/{}/download/by_id",
                self.doc_base, CLOUD_DOCS_ZONE
            )))
            .query(&query)
            .send()
            .await
            .context("resolving download URL")?;
        let status = resp.status();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        if !status.is_success() {
            return Err(DriveError::Http(status.as_u16()).into());
        }
        json["data_token"]["url"]
            .as_str()
            .or_else(|| json["package_token"]["url"].as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| DriveError::NotFound(document_id.to_string()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_items() {
        let json = serde_json::json!([{
            "items": [
                {"drivewsid": "FILE::x::1", "name": "a.pdf", "type": "FILE", "size": 10},
                {"drivewsid": "FOLDER::x::2", "name": "Docs", "type": "FOLDER"}
            ]
        }]);
        let items: Vec<DriveItem> = json[0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| serde_json::from_value(v.clone()).unwrap())
            .collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, "FILE");
        assert_eq!(items[0].size, 10);
        assert_eq!(items[1].kind, "FOLDER");
    }
}
