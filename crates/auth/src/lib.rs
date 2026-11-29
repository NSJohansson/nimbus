// SPDX-License-Identifier: MIT
//! iCloud authentication, mirroring the icloud.com web client (protocol as of
//! Oct 2026, per the nimbus-photos-sync API docs):
//!
//! `POST /signin/init` (a, accountName, protocols) → SRP challenge
//! `POST /signin/complete?isRememberMeEnabled=true` (m1, m2, c, trustTokens)
//!   → 200 trusted / 409 MFA / 401 wrong password / 403 locked
//! MFA: `PUT /verify/trusteddevice/securitycode` then `POST` the code
//! Trust: `GET /2sv/trust` → X-Apple-TwoSV-Trust-Token
//! `POST setup.icloud.com/setup/ws/1/accountLogin` (dsWebAuthToken, ...)
//!
//! The `X-Apple-Session-Token` response header is the `dsWebAuthToken`.
//! `scnt`, `X-Apple-Auth-Attributes` and `X-Apple-ID-Session-Id` headers are
//! echoed back to idmsa.apple.com on subsequent calls.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;

pub mod http;
pub mod srp;

/// idmsa.apple.com auth endpoints (Apple changes these without notice).
const SIGNIN_INIT_URL: &str = "https://idmsa.apple.com/appleauth/auth/signin/init";
const SIGNIN_COMPLETE_URL: &str =
    "https://idmsa.apple.com/appleauth/auth/signin/complete?isRememberMeEnabled=true";
const REQUEST_DEVICE_CODE_URL: &str =
    "https://idmsa.apple.com/appleauth/auth/verify/trusteddevice/securitycode";
const SUBMIT_DEVICE_CODE_URL: &str =
    "https://idmsa.apple.com/appleauth/auth/verify/trusteddevice/securitycode";
const TRUST_URL: &str = "https://idmsa.apple.com/appleauth/auth/2sv/trust";
const ACCOUNT_LOGIN_URL: &str = "https://setup.icloud.com/setup/ws/1/accountLogin";

/// Headers captured from idmsa responses and echoed back on later calls.
const ECHO_HEADERS: [&str; 3] = ["scnt", "X-Apple-Auth-Attributes", "X-Apple-ID-Session-Id"];

/// The icloud.com web client's client id (also used as the widget key).
const CLIENT_ID: &str = "d39ba9916b7251055b22c7f910e2ea796ee65e98b2ddecea8f5dde8d9d1a815d";
/// Shared by every crate that talks to Apple's web endpoints.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const CLIENT_INFO: &str = r#"{"U":"Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36","L":"en-US","Z":"GMT+01:00","V":"1.1","F":""}"#;

/// Headers every request to Apple's web endpoints carries (matches the
/// icloud.com web client). Shared by auth/photos/drive so the headers can't
/// drift between crates.
pub fn icloud_web_headers(req: http::ReqBuilder) -> http::ReqBuilder {
    req.header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Origin", "https://www.icloud.com")
        .header("User-Agent", USER_AGENT)
}

/// Static headers the web client sends to idmsa.apple.com only. `frame_id` is
/// one random UUID per login flow, used as both frame id and OAuth state.
fn apply_idmsa_headers(req: http::ReqBuilder, frame_id: &str) -> http::ReqBuilder {
    req.header("Origin", "https://idmsa.apple.com")
        .header("Referer", "https://idmsa.apple.com/")
        .header("X-Apple-Widget-Key", CLIENT_ID)
        .header("X-Apple-OAuth-Client-Id", CLIENT_ID)
        .header("X-Apple-I-FD-Client-Info", CLIENT_INFO)
        .header("X-Apple-OAuth-Response-Type", "code")
        .header("X-Apple-OAuth-Response-Mode", "web_message")
        .header("X-Apple-OAuth-Client-Type", "firstPartyAuth")
        .header("X-Apple-OAuth-Redirect-URI", "https://www.icloud.com")
        .header("X-Apple-OAuth-Require-Grant-Code", "true")
        .header("X-Apple-Offer-Security-Upgrade", "1")
        .header("X-Apple-Domain-Id", "3")
        .header("X-Apple-Frame-Id", frame_id)
        .header("X-Apple-OAuth-State", frame_id)
}

fn new_frame_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let b: [u8; 16] = rng.gen();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Errors specific to the authentication flow.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("two-factor authentication required: submit the code sent to your trusted devices")]
    TwoFactorRequired,
    #[error("two-factor code rejected by Apple")]
    TwoFactorRejected,
    #[error("wrong password (HTTP 401 from signin/complete)")]
    WrongPassword,
    #[error("account locked (HTTP 403, code -20209): visit iforgot.apple.com")]
    AccountLocked,
    #[error("session expired (HTTP 421 from accountLogin); run `auth login` again: {0}")]
    SessionExpired(String),
    #[error("stored session file is unreadable or corrupt: {0}")]
    BadSessionStore(String),
}

/// Persisted session: session token + trust token + cookies, mode 0600.
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub dsid: String,
    /// Apple ID this session belongs to; persisted so `auth refresh` works
    /// without ICLOUD_APPLE_ID (a child process can't export to your shell).
    #[serde(default)]
    pub apple_id: Option<String>,
    /// From the `X-Apple-Session-Token` header; used as `dsWebAuthToken`.
    pub session_token: String,
    /// From `X-Apple-TwoSV-Trust-Token`; sent as `trustToken` / `trustTokens`.
    pub trust_token: Option<String>,
    pub account_country: Option<String>,
    pub cookies: Vec<Cookie>,
    /// Raw `webservices` block from /accountLogin (contains ckdatabasews URL).
    pub webservices: Option<serde_json::Value>,
    /// CloudKit database base URL, e.g. "https://p42-ckdatabasews.icloud.com:443".
    pub ck_base: Option<String>,
    /// iCloud Drive services (from webservices drivews / docws).
    pub drive_base: Option<String>,
    pub doc_base: Option<String>,
    pub saved_at: chrono::DateTime<chrono::Utc>,
}

/// Redacted Debug: never print tokens or cookies into logs.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("dsid", &self.dsid)
            .field("apple_id", &self.apple_id)
            .field("session_token", &"<redacted>")
            .field(
                "trust_token",
                &self.trust_token.as_ref().map(|_| "<redacted>"),
            )
            .field("cookies", &format!("<{} cookies>", self.cookies.len()))
            .field("saved_at", &self.saved_at)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
}

/// Where the session store lives: ~/.local/state/nimbus/session.json
pub fn state_dir() -> Result<PathBuf> {
    let base = dirs::state_dir().context("could not determine state dir (~/.local/state)")?;
    Ok(base.join("nimbus"))
}

/// Create the state dir with owner-only permissions (0700) if needed.
pub fn ensure_state_dir() -> Result<PathBuf> {
    let dir = state_dir()?;
    std::fs::create_dir_all(&dir).context("creating state dir")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

pub fn session_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("session.json"))
}

/// Load the persisted session, if any.
pub fn load_session() -> Result<Option<Session>> {
    let path = session_path()?;
    if !path.exists() {
        return Ok(None);
    }
    // If a pre-existing session file is group/world-readable, tighten it now.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = set_owner_only(&path);
            }
        }
    }
    let raw =
        std::fs::read_to_string(&path).map_err(|e| AuthError::BadSessionStore(e.to_string()))?;
    let session: Session =
        serde_json::from_str(&raw).map_err(|e| AuthError::BadSessionStore(e.to_string()))?;
    Ok(Some(session))
}

/// Persist the session atomically with owner-only permissions (0600).
/// The temp file is created 0600 *before* any secret is written, so there
/// is no window where the tokens are world-readable.
pub fn save_session(session: &Session) -> Result<()> {
    let dir = ensure_state_dir()?;
    let path = session_path()?;
    let raw = serde_json::to_string_pretty(session)?;
    let tmp = dir.join(format!("session.{}.json.tmp", new_frame_id()));
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true).mode(0o600);
            let mut f = opts.open(&tmp).context("creating session tmp file")?;
            use std::io::Write as _;
            f.write_all(raw.as_bytes())
                .context("writing session file")?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, raw).context("writing session file")?;
            set_owner_only(&tmp)?;
        }
    }
    std::fs::rename(&tmp, &path).context("atomically replacing session file")?;
    set_owner_only(&path)?;
    Ok(())
}

/// Delete the persisted session file, if present.
pub fn delete_session() -> Result<bool> {
    let path = session_path()?;
    if path.exists() {
        std::fs::remove_file(&path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(unix)]
fn set_owner_only(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path) -> Result<()> {
    Ok(())
}

impl Session {
    /// CloudKit base URL, falling back to the raw webservices block for older
    /// session files, then to Apple's p00 host.
    pub fn ck_base_or_default(&self) -> String {
        self.ck_base
            .clone()
            .or_else(|| self.webservice_url("ckdatabasews"))
            .unwrap_or_else(|| "https://p00-ckdatabasews.icloud.com:443".to_string())
    }

    /// iCloud Drive listing service (drivews).
    pub fn drive_base(&self) -> Option<String> {
        self.drive_base
            .clone()
            .or_else(|| self.webservice_url("drivews"))
    }

    /// iCloud Drive download service (docws).
    pub fn doc_base(&self) -> Option<String> {
        self.doc_base
            .clone()
            .or_else(|| self.webservice_url("docws"))
    }

    fn webservice_url(&self, key: &str) -> Option<String> {
        self.webservices
            .as_ref()
            .and_then(|ws| ws[key]["url"].as_str().map(|s| s.to_string()))
    }
}

/// Render a `Cookie:` header value from the persisted cookie list.
pub fn cookie_header(cookies: &[Cookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Parse `set-cookie` headers into our persisted cookie list.
fn absorb_cookies(resp: &reqwest::Response, out: &mut Vec<Cookie>) {
    for hv in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = hv.to_str() else { continue };
        let mut name = String::new();
        let mut value = String::new();
        let mut domain = String::new();
        let mut path = "/".to_string();
        for (i, part) in raw.split(';').enumerate() {
            let part = part.trim();
            if i == 0 {
                if let Some((n, v)) = part.split_once('=') {
                    name = n.trim().to_string();
                    value = v.trim().to_string();
                }
            } else if let Some((k, v)) = part.split_once('=') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "domain" => domain = v.trim().trim_start_matches('.').to_string(),
                    "path" => path = v.trim().to_string(),
                    _ => {}
                }
            }
        }
        if name.is_empty() {
            continue;
        }
        if value.is_empty() {
            out.retain(|c| c.name != name); // empty value = delete
        } else if let Some(existing) = out.iter_mut().find(|c| c.name == name) {
            existing.value = value;
        } else {
            out.push(Cookie {
                name,
                value,
                domain,
                path,
            });
        }
    }
}

/// Echoed idmsa headers, captured from responses.
#[derive(Debug, Clone, Default)]
pub struct EchoHeaders {
    pub scnt: Option<String>,
    pub auth_attributes: Option<String>,
    pub id_session_id: Option<String>,
}

impl EchoHeaders {
    fn absorb(&mut self, resp: &reqwest::Response) {
        for name in ECHO_HEADERS {
            if let Some(v) = resp.headers().get(name).and_then(|v| v.to_str().ok()) {
                match name {
                    "scnt" => self.scnt = Some(v.to_string()),
                    "X-Apple-Auth-Attributes" => self.auth_attributes = Some(v.to_string()),
                    "X-Apple-ID-Session-Id" => self.id_session_id = Some(v.to_string()),
                    _ => {}
                }
            }
        }
    }

    fn apply(&self, req: http::ReqBuilder) -> http::ReqBuilder {
        let mut req = req;
        if let Some(v) = &self.scnt {
            req = req.header("scnt", v);
        }
        if let Some(v) = &self.auth_attributes {
            req = req.header("X-Apple-Auth-Attributes", v);
        }
        if let Some(v) = &self.id_session_id {
            req = req.header("X-Apple-ID-Session-Id", v);
        }
        req
    }
}

/// Outcome of starting a login: either a full session, or Apple wants 2FA.
pub enum LoginStep {
    Done(Session),
    TwoFactorRequired(PendingLogin),
}

/// A login paused at the 2FA step; call [`PendingLogin::submit_2fa`].
pub struct PendingLogin {
    http: std::sync::Arc<dyn http::Http>,
    cookies: Vec<Cookie>,
    echo: EchoHeaders,
    frame_id: String,
    session_token: String,
    account_country: Option<String>,
}

impl PendingLogin {
    fn idmsa_req(&self, req: http::ReqBuilder) -> http::ReqBuilder {
        self.echo
            .apply(apply_idmsa_headers(icloud_web_headers(req), &self.frame_id))
    }

    /// Ask Apple to push the 2FA code to the trusted devices (PUT, no body).
    /// Call this BEFORE prompting the user for the code.
    pub async fn request_device_code(mut self) -> Result<Self> {
        let resp = self
            .idmsa_req(self.http.put(REQUEST_DEVICE_CODE_URL))
            .header("Cookie", cookie_header(&self.cookies))
            .send()
            .await?;
        let status = resp.status();
        absorb_cookies(&resp, &mut self.cookies);
        self.echo.absorb(&resp);
        debug!(status = status.as_u16(), "request device code");
        if !(status.is_success() || status.as_u16() == 202) {
            bail!("requesting 2FA code failed: HTTP {status}");
        }
        Ok(self)
    }
}

impl PendingLogin {
    /// Submit the 2FA code, trust this device, then finish with /accountLogin.
    /// Call [`PendingLogin::request_device_code`] first so the push arrives.
    pub async fn submit_2fa(mut self, code: &str) -> Result<Session> {
        // 1. Submit the code. 204 = ok; since iOS 26.4 a valid code is 409
        //    with securityCode.valid=true or a fresh X-Apple-Session-Token.
        let resp = self
            .idmsa_req(self.http.post(SUBMIT_DEVICE_CODE_URL))
            .header("Cookie", cookie_header(&self.cookies))
            .json(&serde_json::json!({ "securityCode": { "code": code } }))
            .send()
            .await?;
        let status = resp.status();
        let session_token = resp
            .headers()
            .get("X-Apple-Session-Token")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        absorb_cookies(&resp, &mut self.cookies);
        self.echo.absorb(&resp);
        if self.account_country.is_none() {
            self.account_country = resp
                .headers()
                .get("X-Apple-ID-Account-Country")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
        }
        let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        debug!(
            status = status.as_u16(),
            token = session_token.is_some(),
            "verify securitycode"
        );
        let valid_409 = status.as_u16() == 409
            && (body["securityCode"]["valid"].as_bool() == Some(true) || session_token.is_some());
        if !(status.as_u16() == 204 || status.is_success() || valid_409) {
            return Err(AuthError::TwoFactorRejected.into());
        }
        let mut session_token = session_token.unwrap_or_else(|| self.session_token.clone());

        // 3. Trust this device (getTokens) → long-lived trust token + fresh
        //    session token.
        let resp = self
            .idmsa_req(self.http.get(TRUST_URL))
            .header("Cookie", cookie_header(&self.cookies))
            .send()
            .await?;
        let trust_token = resp
            .headers()
            .get("X-Apple-TwoSV-Trust-Token")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        debug!(
            status = resp.status().as_u16(),
            trust_token = trust_token.is_some(),
            session_token = resp.headers().get("X-Apple-Session-Token").is_some(),
            "2sv/trust"
        );
        if let Some(t) = resp
            .headers()
            .get("X-Apple-Session-Token")
            .and_then(|v| v.to_str().ok())
        {
            session_token = t.to_string();
        }
        absorb_cookies(&resp, &mut self.cookies);
        self.echo.absorb(&resp);
        if self.account_country.is_none() {
            self.account_country = resp
                .headers()
                .get("X-Apple-ID-Account-Country")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
        }

        finish_account_login(
            &self.http,
            &self.cookies,
            &session_token,
            trust_token,
            self.account_country,
        )
        .await
    }
}

/// High-level auth client.
pub struct AuthClient {
    http: std::sync::Arc<dyn http::Http>,
    pub apple_id: String,
    /// One random UUID per login flow; sent as X-Apple-Frame-Id/OAuth-State.
    frame_id: String,
}

impl AuthClient {
    /// `http` should carry timeouts — auth requests must never hang forever.
    pub fn new(http: std::sync::Arc<dyn http::Http>, apple_id: String) -> Self {
        Self {
            http,
            apple_id,
            frame_id: new_frame_id(),
        }
    }

    /// Common + idmsa static + echoed headers for an idmsa request.
    fn idmsa_req(&self, req: http::ReqBuilder, echo: &EchoHeaders) -> http::ReqBuilder {
        echo.apply(apply_idmsa_headers(icloud_web_headers(req), &self.frame_id))
    }

    /// SRP-6a login. Returns [`LoginStep::TwoFactorRequired`] when Apple asks
    /// for a code; otherwise a ready-to-use [`Session`].
    pub async fn begin_login(&self, password: &str) -> Result<LoginStep> {
        self.begin_login_with_trust(password, None).await
    }

    pub async fn begin_login_with_trust(
        &self,
        password: &str,
        trust_token: Option<&str>,
    ) -> Result<LoginStep> {
        let mut cookies: Vec<Cookie> = Vec::new();
        let mut echo = EchoHeaders::default();

        // 1. /signin/init — body needs accountName + protocols, not just "a".
        let (a, a_public) = srp::SrpState::new_a();
        let init_resp = self
            .idmsa_req(self.http.post(SIGNIN_INIT_URL), &echo)
            .json(&serde_json::json!({
                "a": srp::base64_encode(&a_public),
                "accountName": self.apple_id,
                "protocols": ["s2k", "s2k_fo"],
            }))
            .send()
            .await?;
        absorb_cookies(&init_resp, &mut cookies);
        echo.absorb(&init_resp);
        let init_json: serde_json::Value = init_resp.json().await?;
        let ch = srp::SrpChallenge {
            salt: srp::base64_decode(init_json["salt"].as_str().context("signin/init: no salt")?)
                .context("signin/init: bad salt")?,
            protocol: init_json["protocol"].as_str().unwrap_or("s2k").to_string(),
            iteration: u32::try_from(init_json["iteration"].as_u64().unwrap_or(0))
                .context("signin/init: iteration count out of range")?
                as u32,
            b: srp::base64_decode(init_json["b"].as_str().context("signin/init: no b")?)
                .context("signin/init: bad b")?,
            c: init_json["c"]
                .as_str()
                .context("signin/init: no session id")?
                .to_string(),
        };

        // 2. /signin/complete — m1/m2 plus any trust token from a prior MFA.
        let srp = srp::SrpState::complete(&a, &a_public, &self.apple_id, password, &ch)?;
        let mut body = serde_json::json!({
            "accountName": self.apple_id,
            "m1": srp.m1_b64(),
            "m2": srp.m2_b64(),
            "c": ch.c,
            "rememberMe": true,
        });
        if let Some(t) = trust_token {
            body["trustTokens"] = serde_json::json!([t]);
        }
        let complete_resp = self
            .idmsa_req(self.http.post(SIGNIN_COMPLETE_URL), &echo)
            .header("Cookie", cookie_header(&cookies))
            .json(&body)
            .send()
            .await?;
        let status = complete_resp.status();
        debug!(status = status.as_u16(), "signin/complete");
        absorb_cookies(&complete_resp, &mut cookies);
        echo.absorb(&complete_resp);
        let session_token = complete_resp
            .headers()
            .get("X-Apple-Session-Token")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let account_country = complete_resp
            .headers()
            .get("X-Apple-ID-Account-Country")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        debug!(
            session_token = session_token.is_some(),
            country = account_country.as_deref(),
            cookies = cookies.len(),
            "signin/complete headers"
        );
        let resp_body: serde_json::Value = complete_resp
            .json()
            .await
            .unwrap_or(serde_json::Value::Null);

        match status.as_u16() {
            200 => {
                // If the server echoes m2, verify it against our computed M2
                // (mutual authentication); absent m2 is tolerated.
                if let Some(m2) = resp_body["m2"].as_str() {
                    if !srp.verify_server_m2(m2) {
                        bail!("signin/complete: server M2 mismatch");
                    }
                }
                let token = session_token.context("signin/complete: no X-Apple-Session-Token")?;
                let session = finish_account_login(
                    &self.http,
                    &cookies,
                    &token,
                    trust_token.map(|s| s.to_string()),
                    account_country,
                )
                .await?;
                Ok(LoginStep::Done(session))
            }
            409 => {
                // 409 with X-Apple-EDP/PDP = escrow (ADP second proof);
                // otherwise MFA is required. The code push is requested
                // explicitly in PendingLogin::submit_2fa — don't fire it
                // here too, or the user gets duplicate MFA prompts.
                Ok(LoginStep::TwoFactorRequired(PendingLogin {
                    http: self.http.clone(),
                    cookies,
                    echo,
                    frame_id: self.frame_id.clone(),
                    session_token: session_token.unwrap_or_default(),
                    account_country,
                }))
            }
            401 => Err(AuthError::WrongPassword.into()),
            403 => {
                let locked = resp_body["serviceErrors"]
                    .as_array()
                    .map(|errs| errs.iter().any(|e| e["code"].as_i64() == Some(-20209)))
                    .unwrap_or(false);
                if locked {
                    Err(AuthError::AccountLocked.into())
                } else {
                    bail!("signin/complete: HTTP 403: {resp_body}")
                }
            }
            code => bail!("signin/complete: HTTP {code}: {resp_body}"),
        }
    }

    /// Reuse a stored session via /accountLogin; the session token is
    /// long-lived, so this usually succeeds without re-entering a password.
    pub async fn resume(&self, session: &Session) -> Result<Session> {
        finish_account_login(
            &self.http,
            &session.cookies,
            &session.session_token,
            session.trust_token.clone(),
            session.account_country.clone(),
        )
        .await
        // finish_account_login already returns SessionExpired for 421/401;
        // transport errors (DNS, timeout) propagate unchanged.
    }

    /// Backwards-compatible wrapper used by older call sites.
    pub async fn login(&self, password: &str) -> Result<Session> {
        match self.begin_login(password).await? {
            LoginStep::Done(s) => Ok(s),
            LoginStep::TwoFactorRequired(_) => Err(AuthError::TwoFactorRequired.into()),
        }
    }
}

/// POST /accountLogin and build a [`Session`] from the response.
async fn finish_account_login(
    http: &std::sync::Arc<dyn http::Http>,
    cookies: &[Cookie],
    session_token: &str,
    trust_token: Option<String>,
    account_country: Option<String>,
) -> Result<Session> {
    let mut body = serde_json::json!({
        "dsWebAuthToken": session_token,
        "extended_login": true,
    });
    if let Some(cc) = &account_country {
        body["accountCountryCode"] = serde_json::Value::String(cc.clone());
    }
    if let Some(t) = &trust_token {
        body["trustToken"] = serde_json::Value::String(t.clone());
    }
    let resp = icloud_web_headers(http.post(ACCOUNT_LOGIN_URL))
        .header("Cookie", cookie_header(cookies))
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let mut cookies = cookies.to_vec();
    absorb_cookies(&resp, &mut cookies);
    let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    debug!(
        status = status.as_u16(),
        country = account_country.as_deref(),
        cookies = cookies.len(),
        "accountLogin"
    );
    if status.as_u16() == 421 || status.as_u16() == 401 {
        return Err(AuthError::SessionExpired(format!("HTTP {status}")).into());
    }
    if !status.is_success() {
        bail!("accountLogin: HTTP {status}: {json}");
    }
    let dsid = json["dsInfo"]["dsid"]
        .as_str()
        .or_else(|| json["dsInfo"]["appleId"].as_str())
        .context("accountLogin: no dsid in response")?
        .to_string();
    let webservices = json.get("webservices").cloned();
    let ck_base = webservices
        .as_ref()
        .and_then(|ws| ws["ckdatabasews"]["url"].as_str())
        .map(|s| s.to_string());
    let drive_base = webservices
        .as_ref()
        .and_then(|ws| ws["drivews"]["url"].as_str())
        .map(|s| s.to_string());
    let doc_base = webservices
        .as_ref()
        .and_then(|ws| ws["docws"]["url"].as_str())
        .map(|s| s.to_string());
    Ok(Session {
        dsid,
        apple_id: None, // set by the caller (CLI) after login
        session_token: session_token.to_string(),
        trust_token,
        account_country,
        cookies,
        webservices,
        ck_base,
        drive_base,
        doc_base,
        saved_at: chrono::Utc::now(),
    })
}

/// Sanitize a single filename component coming from the network (iCloud
/// Drive names / CloudKit filenameEnc). Rejects path separators, `..`,
/// absolute paths, NUL and control chars; truncates to 255 bytes.
pub fn sanitize_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .collect();
    if out == "." || out == ".." {
        out = "_".to_string();
    }
    // collapse any remaining dot-runs that could act as traversal
    while out.contains("..") {
        out = out.replace("..", ".");
    }
    if out.is_empty() {
        out = "unnamed".to_string();
    }
    let mut bytes = out.into_bytes();
    bytes.truncate(255);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Sanitize a relative path, segment by segment.
pub fn sanitize_rel_path(rel: &str) -> String {
    rel.split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .map(sanitize_filename)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod sanitize_tests {
    use super::*;

    #[test]
    fn traversal_is_neutralized() {
        assert_eq!(sanitize_filename("../../.bashrc"), ".bashrc");
        assert_eq!(sanitize_filename(".."), "_");
        assert_eq!(sanitize_filename("/etc/passwd"), "etcpasswd");
        assert_eq!(sanitize_rel_path("a/../../b/c.txt"), "a/b/c.txt");
        assert_eq!(sanitize_filename("normal file.pdf"), "normal file.pdf");
    }
}
