// SPDX-License-Identifier: MIT
//! CloudKit record parsing for CPLAsset / CPLMaster.
//!
//! CPLAsset references its CPLMaster via `masterRef`; the master carries the
//! file payloads (`resOriginalRes` / `resMidRes` / `resThumbRes`, each with
//! `downloadURL` + `fileChecksum` + `size`), the base64 filename, the media
//! type, the capture date, and the Live Photo video companion (`resVidCompl`).

use serde::{Deserialize, Serialize};

use crate::AssetSize;

/// A raw CloudKit record as returned by records/query or records/lookup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CkRecord {
    #[serde(rename = "recordName")]
    pub record_name: String,
    #[serde(rename = "recordType")]
    pub record_type: String,
    #[serde(default)]
    pub fields: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Image,
    Video,
    LivePhoto,
}

/// A parsed asset ready for download.
#[derive(Debug, Clone)]
pub struct Asset {
    pub record_name: String,
    pub filename: String,
    pub media_type: MediaType,
    /// Download URL from the CPLMaster file payload.
    pub download_url: String,
    /// Opaque fingerprint from the record payload (dedupe key; not a
    /// recomputable content hash — integrity is checked via `size`).
    pub checksum: String,
    pub size: u64,
    /// Capture date (itemCreationDate on the asset, assetDate on the master).
    pub capture_date: Option<chrono::DateTime<chrono::Utc>>,
    /// Live Photo video companion, if any.
    pub live_video: Option<String>,
    pub live_video_checksum: Option<String>,
    pub live_video_size: Option<u64>,
}

/// Sidecar filename for a Live Photo video, per the plan: the photo's stem
/// with a `_3.mov` suffix (IMG_0001.HEIC → IMG_0001_3.mov), placed next to it.
pub fn live_video_filename(photo_filename: &str) -> String {
    let stem = photo_filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(photo_filename);
    format!("{stem}_3.mov")
}

/// Field payload accessor: CloudKit wraps every value as {"value": ...}.
fn field<'a>(rec: &'a CkRecord, name: &str) -> Option<&'a serde_json::Value> {
    rec.fields.get(name).and_then(|f| f.get("value"))
}

fn file_payload(master: &CkRecord, size: AssetSize) -> Option<&serde_json::Value> {
    // Fall back to smaller renditions if the requested one is absent.
    let order = match size {
        AssetSize::Original => &["resOriginalRes", "resJPEGMedRes", "resJPEGThumbRes"][..],
        AssetSize::Medium => &["resJPEGMedRes", "resJPEGThumbRes"][..],
        AssetSize::Thumb => &["resJPEGThumbRes"][..],
    };
    order.iter().find_map(|f| field(master, f))
}

fn ms_timestamp(v: &serde_json::Value) -> Option<chrono::DateTime<chrono::Utc>> {
    v.as_i64()
        .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms))
}

/// Parse a CPLAsset (+ its CPLMaster, if looked up) into an [`Asset`].
/// Returns `None` when the record carries no usable download payload.
pub fn parse_asset(asset: &CkRecord, master: Option<&CkRecord>, size: AssetSize) -> Option<Asset> {
    let master = master?;
    let payload = file_payload(master, size)?;

    let filename = field(master, "filenameEnc")
        .and_then(|v| v.as_str())
        .and_then(|b64| crate::srp_b64_decode(b64))
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_else(|| asset.record_name.clone());

    // itemType lives on the CPLMaster (e.g. "public.heic", "public.movie").
    let item_type = field(master, "itemType")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let is_video = item_type.contains("movie") || item_type.contains("video");
    let has_live_video = field(master, "resVidCompl").is_some();
    let media_type = if is_video {
        MediaType::Video
    } else if has_live_video {
        MediaType::LivePhoto
    } else {
        MediaType::Image
    };

    // Capture date: assetDate on the CPLAsset, originalCreationDate on the master.
    let capture_date = field(asset, "assetDate")
        .and_then(ms_timestamp)
        .or_else(|| field(master, "originalCreationDate").and_then(ms_timestamp));

    let live = field(master, "resVidCompl");
    Some(Asset {
        record_name: asset.record_name.clone(),
        filename,
        media_type,
        download_url: payload.get("downloadURL")?.as_str()?.to_string(),
        checksum: payload
            .get("fileChecksum")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string(),
        size: payload.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
        capture_date,
        live_video: live
            .and_then(|v| v.get("downloadURL"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string()),
        live_video_checksum: live
            .and_then(|v| v.get("fileChecksum"))
            .and_then(|c| c.as_str())
            .map(|s| s.to_string()),
        live_video_size: live.and_then(|v| v.get("size")).and_then(|s| s.as_u64()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn master() -> CkRecord {
        serde_json::from_value(json!({
            "recordName": "master-1",
            "recordType": "CPLMaster",
            "fields": {
                "filenameEnc": { "value": "SU1HXzAwMDEuSEVJQw==" }, // IMG_0001.HEIC
                "itemType": { "value": "public.heic" },
                "resOriginalRes": { "value": {
                    "downloadURL": "https://cvws.icloud-content.com/orig",
                    "fileChecksum": "AaWcRn/PzFeyv1ATfFeBLOxG8mzA",
                    "size": 2048
                }},
                "resVidCompl": { "value": {
                    "downloadURL": "https://cvws.icloud-content.com/live.mov",
                    "fileChecksum": "bGl2ZS1zaGEyNTY=",
                    "size": 512
                }},
                "originalCreationDate": { "value": 1_700_000_000_000i64 }
            }
        }))
        .unwrap()
    }

    fn asset() -> CkRecord {
        serde_json::from_value(json!({
            "recordName": "asset-1",
            "recordType": "CPLAsset",
            "fields": {
                "masterRef": { "value": { "recordName": "master-1" } },
                "assetDate": { "value": 1_700_000_000_000i64 }
            }
        }))
        .unwrap()
    }

    fn video_master() -> CkRecord {
        let mut m = master();
        m.fields
            .insert("itemType".into(), json!({ "value": "public.movie" }));
        m.fields.remove("resVidCompl");
        m
    }

    #[test]
    fn parses_live_photo_image() {
        let a = parse_asset(&asset(), Some(&master()), AssetSize::Original).unwrap();
        assert_eq!(a.filename, "IMG_0001.HEIC");
        assert_eq!(a.media_type, MediaType::LivePhoto);
        assert_eq!(a.download_url, "https://cvws.icloud-content.com/orig");
        assert_eq!(a.size, 2048);
        assert_eq!(
            a.live_video.as_deref(),
            Some("https://cvws.icloud-content.com/live.mov")
        );
        assert_eq!(a.live_video_checksum.as_deref(), Some("bGl2ZS1zaGEyNTY="));
        assert_eq!(a.checksum, "AaWcRn/PzFeyv1ATfFeBLOxG8mzA");
        assert_eq!(a.live_video_size, Some(512));
        assert!(a.capture_date.is_some());
    }

    #[test]
    fn live_video_sidecar_name() {
        assert_eq!(live_video_filename("IMG_0001.HEIC"), "IMG_0001_3.mov");
        assert_eq!(live_video_filename("photo.jpeg"), "photo_3.mov");
    }

    #[test]
    fn parses_video() {
        let a = parse_asset(&asset(), Some(&video_master()), AssetSize::Original).unwrap();
        assert_eq!(a.media_type, MediaType::Video);
    }

    #[test]
    fn missing_master_returns_none() {
        assert!(parse_asset(&asset(), None, AssetSize::Original).is_none());
    }

    #[test]
    fn falls_back_to_smaller_rendition() {
        let mut m = master();
        m.fields.remove("resOriginalRes");
        m.fields.insert(
            "resJPEGMedRes".into(),
            json!({ "value": { "downloadURL": "https://x/med", "fileChecksum": "abc", "size": 10 } }),
        );
        let a = parse_asset(&asset(), Some(&m), AssetSize::Original).unwrap();
        assert_eq!(a.download_url, "https://x/med");
        assert_eq!(a.size, 10);
    }
}
