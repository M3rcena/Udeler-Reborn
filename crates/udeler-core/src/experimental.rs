use crate::vault::constant_time_eq;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tracing::{info, warn};
use url::Url;
use zeroize::Zeroize;

/// Default Cloudflare Workers backend URL for Experimental Zone OAuth linking and online Terms
/// verification. Can be overridden at compile time or runtime with `UDELER_EXPERIMENTAL_API_URL`.
pub const DEFAULT_EXPERIMENTAL_API_URL: &str =
    "https://udeler-experimental-api.udeler-reborn.workers.dev";

/// How long an online verification remains fresh in memory before re-checking the backend.
/// Experimental features ALWAYS fail closed on app startup and whenever offline.
pub const EXPERIMENTAL_VERIFY_TTL: Duration = Duration::from_secs(15 * 60);

/// Overall timeout waiting for the user to finish browser OAuth linking.
const OAUTH_LINK_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Hard cap on the loopback HTTP callback request size (prevents slow/huge reads).
const MAX_LOOPBACK_HTTP_BYTES: usize = 8 * 1024;

pub const FALLBACK_TERMS_TITLE: &str = "Experimental Zone Terms & Liability Waiver (v1)";

pub const FALLBACK_TERMS_TEXT: &str = r#"UDELER REBORN — EXPERIMENTAL ZONE TERMS & LIABILITY WAIVER

By enabling the Experimental Zone and using any experimental or beta feature in Udeler Reborn, you explicitly acknowledge and agree to all of the following terms:

1. SOLE USER RESPONSIBILITY
Experimental features are unfinished, unverified, and provided strictly "AS IS" without warranty of any kind. You are solely responsible for every action you take using these features.

2. ACCOUNT RISK & PLATFORM TERMS OF SERVICE
Using experimental features may trigger rate limits, violate third-party platform Terms of Service (including Udemy), or result in temporary restrictions, warnings, or permanent suspension/banning of your account(s). The author and contributors of Udeler Reborn bear zero liability and cannot recover restricted or banned accounts.

3. EDUCATIONAL & RESEARCH PURPOSES ONLY
Certain experimental features are developed and provided strictly for educational, technical research, and personal learning purposes only. Using such features against live services or in ways that violate applicable laws, platform policies, or third-party rights carries a serious risk of account suspension/banning or legal action (including lawsuits or DMCA/civil claims by Udemy or other rights holders). You choose to enable and run them entirely at your own legal and personal risk, and the author and contributors of Udeler Reborn accept no responsibility or liability for any resulting claims, bans, or damages.

4. NO LIABILITY FOR DATA LOSS OR INSTABILITY
Experimental features may fail unexpectedly, corrupt local caches or downloads, or change/disappear without notice in future releases. Back up important data before enabling them.

5. ONLINE VERIFICATION & LINKED ACCOUNT REQUIREMENT
Access to the Experimental Zone requires linking a valid Discord or GitHub account and maintaining an active internet connection so Udeler Reborn can verify your recorded agreement online. Experimental features are strictly disabled when offline or if the backend cannot verify your consent.

6. RECORDED CONSENT & REVOCATION
Your provider (Discord or GitHub), account ID, username, accepted Terms version, timestamp, app version, and a salted hash of your IP address are stored in the Udeler Reborn backend as an audit record of your agreement. Access may be revoked at any time, or re-acceptance may be required if these Terms are updated."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExperimentalProvider {
    Discord,
    Github,
}

impl ExperimentalProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Github => "github",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Discord => "Discord",
            Self::Github => "GitHub",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "discord" => Some(Self::Discord),
            "github" => Some(Self::Github),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExperimentalStatus {
    pub authorized: bool,
    pub provider: String,
    pub user_id: String,
    pub username: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    pub terms_accepted: bool,
    #[serde(default)]
    pub accepted_terms_version: u32,
    #[serde(default)]
    pub accepted_at: Option<String>,
    pub required_terms_version: u32,
    pub terms_sha256: String,
    pub terms_title: String,
    pub terms_text: String,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub revoke_reason: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
}

/// Session returned after exchanging the single-use loopback OAuth code.
/// Redacts `session_token` from `Debug` output and zeroizes it on drop.
pub struct ExperimentalSession {
    pub session_token: String,
    pub status: ExperimentalStatus,
}

impl fmt::Debug for ExperimentalSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExperimentalSession")
            .field("session_token", &"<redacted>")
            .field("status", &self.status)
            .finish()
    }
}

impl Drop for ExperimentalSession {
    fn drop(&mut self) {
        self.session_token.zeroize();
    }
}

#[derive(Error, Debug)]
pub enum ExperimentalError {
    #[error("Offline or unable to reach the Experimental Zone verification server ({0}). Experimental features require an active internet connection.")]
    OfflineOrUnreachable(String),
    #[error("Your linked session has expired. Please link your Discord or GitHub account again.")]
    SessionExpired,
    #[error("Experimental Zone access revoked: {0}")]
    Revoked(String),
    #[error("Invalid Experimental API URL: {0}")]
    InvalidApiUrl(String),
    #[error("Account linking was canceled.")]
    Canceled,
    #[error("Account linking timed out after 5 minutes. Please try again.")]
    Timeout,
    #[error("Experimental backend error: {0}")]
    Protocol(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Validates the Experimental Zone backend URL:
/// - Requires `https://` for all remote hosts.
/// - Allows `http://` strictly for local development (`127.0.0.1` or `localhost`).
/// - Rejects embedded userinfo/credentials.
pub fn validate_api_base_url(raw: &str) -> Result<String, ExperimentalError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed)
        .map_err(|e| ExperimentalError::InvalidApiUrl(format!("malformed URL: {}", e)))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ExperimentalError::InvalidApiUrl(
            "URL must not contain credentials".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ExperimentalError::InvalidApiUrl("missing host".into()))?
        .to_ascii_lowercase();
    match parsed.scheme() {
        "https" => {}
        "http" if host == "127.0.0.1" || host == "localhost" => {}
        other => {
            return Err(ExperimentalError::InvalidApiUrl(format!(
                "unsupported scheme '{}' for host '{}' (HTTPS required)",
                other, host
            )));
        }
    }
    Ok(trimmed.to_string())
}

pub fn resolve_api_base_url() -> Result<String, ExperimentalError> {
    if let Ok(env_val) = std::env::var("UDELER_EXPERIMENTAL_API_URL") {
        if !env_val.trim().is_empty() {
            return validate_api_base_url(&env_val);
        }
    }
    if let Some(compile_val) = option_env!("UDELER_EXPERIMENTAL_API_URL") {
        if !compile_val.trim().is_empty() {
            return validate_api_base_url(compile_val);
        }
    }
    validate_api_base_url(DEFAULT_EXPERIMENTAL_API_URL)
}

fn generate_random_hex_32() -> Result<String, ExperimentalError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes)
        .map_err(|_| ExperimentalError::Protocol("CSPRNG failure generating OAuth state".into()))?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    Ok(out)
}

pub struct PendingOAuthLink {
    listener: TcpListener,
    app_state: String,
    pub auth_url: String,
}

#[derive(Deserialize)]
struct ExchangeResponse {
    session_token: String,
    status: ExperimentalStatus,
}

pub struct ExperimentalClient {
    api_base: String,
    http: reqwest::Client,
}

impl ExperimentalClient {
    pub fn new() -> Result<Self, ExperimentalError> {
        let base = resolve_api_base_url()?;
        Self::with_base_url(&base)
    }

    pub fn with_base_url(base_url: &str) -> Result<Self, ExperimentalError> {
        crate::init_tls_provider();
        let validated = validate_api_base_url(base_url)?;
        // Refuse all redirects on authenticated JSON API calls so Bearer tokens never leak cross-host.
        let http = reqwest::Client::builder()
            .user_agent(format!("Udeler-Reborn/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ExperimentalError::Protocol(format!("HTTP client init failed: {}", e)))?;

        Ok(Self {
            api_base: validated,
            http,
        })
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    /// Binds an ephemeral `127.0.0.1` loopback port and builds the backend OAuth start URL
    /// for the caller to open in the system browser.
    pub async fn prepare_oauth_link(
        &self,
        provider: ExperimentalProvider,
    ) -> Result<PendingOAuthLink, ExperimentalError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app_state = generate_random_hex_32()?;

        let mut url = Url::parse(&format!("{}/v1/auth/start", self.api_base))
            .map_err(|e| ExperimentalError::InvalidApiUrl(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("provider", provider.as_str())
            .append_pair("port", &port.to_string())
            .append_pair("state", &app_state);

        Ok(PendingOAuthLink {
            listener,
            app_state,
            auth_url: url.to_string(),
        })
    }

    /// Waits for the loopback redirect from Discord/GitHub OAuth via the backend, validates the
    /// single-use exchange code + CSPRNG state, and exchanges it over HTTPS for a session token.
    pub async fn complete_oauth_link(
        &self,
        pending: PendingOAuthLink,
        cancel_rx: oneshot::Receiver<()>,
    ) -> Result<ExperimentalSession, ExperimentalError> {
        let code =
            wait_for_loopback_callback(pending.listener, &pending.app_state, cancel_rx).await?;
        self.exchange_code(&code, &pending.app_state).await
    }

    pub async fn exchange_code(
        &self,
        code: &str,
        state: &str,
    ) -> Result<ExperimentalSession, ExperimentalError> {
        let url = format!("{}/v1/auth/exchange", self.api_base);
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({
                "code": code,
                "state": state,
            }))
            .send()
            .await
            .map_err(|e| ExperimentalError::OfflineOrUnreachable(e.to_string()))?;

        if !resp.status().is_success() {
            let status_code = resp.status();
            let detail = resp.text().await.unwrap_or_default();
            return Err(ExperimentalError::Protocol(format!(
                "Code exchange failed (HTTP {}): {}",
                status_code,
                detail.chars().take(160).collect::<String>()
            )));
        }

        let parsed: ExchangeResponse = resp.json().await.map_err(|e| {
            ExperimentalError::Protocol(format!("Invalid exchange response: {}", e))
        })?;

        info!(
            "Experimental Zone account linked (provider: {}, terms_accepted: {})",
            parsed.status.provider, parsed.status.terms_accepted
        );

        Ok(ExperimentalSession {
            session_token: parsed.session_token,
            status: parsed.status,
        })
    }

    /// Live online check against `GET /v1/experimental/status`.
    /// Fails closed whenever offline, unreachable, expired, or revoked.
    pub async fn verify_status(
        &self,
        session_token: &str,
        app_version: &str,
    ) -> Result<ExperimentalStatus, ExperimentalError> {
        let url = format!("{}/v1/experimental/status", self.api_base);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(session_token.trim())
            .header("X-Udeler-Version", app_version)
            .send()
            .await
            .map_err(|e| ExperimentalError::OfflineOrUnreachable(e.to_string()))?;

        let status_code = resp.status();
        if status_code == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ExperimentalError::SessionExpired);
        }
        if status_code == reqwest::StatusCode::FORBIDDEN {
            if let Ok(parsed) = resp.json::<ExperimentalStatus>().await {
                let reason = parsed
                    .revoke_reason
                    .unwrap_or_else(|| "Account access was revoked.".into());
                return Err(ExperimentalError::Revoked(reason));
            }
            return Err(ExperimentalError::Revoked(
                "Experimental access has been revoked.".into(),
            ));
        }
        if !status_code.is_success() {
            return Err(ExperimentalError::OfflineOrUnreachable(format!(
                "HTTP {}",
                status_code
            )));
        }

        let parsed: ExperimentalStatus = resp
            .json()
            .await
            .map_err(|e| ExperimentalError::Protocol(format!("Invalid status JSON: {}", e)))?;

        if parsed.revoked {
            let reason = parsed
                .revoke_reason
                .unwrap_or_else(|| "Account access was revoked.".into());
            return Err(ExperimentalError::Revoked(reason));
        }

        Ok(parsed)
    }

    /// Records the user's explicit Terms & Liability Waiver agreement on the backend.
    pub async fn accept_terms(
        &self,
        session_token: &str,
        terms_version: u32,
        terms_sha256: &str,
        app_version: &str,
    ) -> Result<ExperimentalStatus, ExperimentalError> {
        let url = format!("{}/v1/experimental/consent", self.api_base);
        let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(session_token.trim())
            .header("X-Udeler-Version", app_version)
            .json(&serde_json::json!({
                "terms_version": terms_version,
                "terms_sha256": terms_sha256,
                "accepted": true,
                "app_version": app_version,
                "platform": platform,
            }))
            .send()
            .await
            .map_err(|e| ExperimentalError::OfflineOrUnreachable(e.to_string()))?;

        let status_code = resp.status();
        if status_code == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ExperimentalError::SessionExpired);
        }
        if status_code == reqwest::StatusCode::FORBIDDEN {
            return Err(ExperimentalError::Revoked(
                "Experimental access has been revoked.".into(),
            ));
        }
        if !status_code.is_success() {
            let detail = resp.text().await.unwrap_or_default();
            return Err(ExperimentalError::Protocol(format!(
                "Failed to record Terms agreement (HTTP {}): {}",
                status_code,
                detail.chars().take(160).collect::<String>()
            )));
        }

        resp.json::<ExperimentalStatus>()
            .await
            .map_err(|e| ExperimentalError::Protocol(format!("Invalid consent response: {}", e)))
    }

    /// Best-effort server-side session revocation when the user unlinks their account.
    pub async fn logout(&self, session_token: &str) {
        let url = format!("{}/v1/auth/logout", self.api_base);
        if let Err(e) = self
            .http
            .post(&url)
            .bearer_auth(session_token.trim())
            .send()
            .await
        {
            warn!("Best-effort experimental logout request failed: {}", e);
        }
    }
}

/// Parses an incoming loopback HTTP request line and extracts `(code, state)` if and only if:
/// - Request method is `GET`
/// - Path is strictly `/callback`
/// - `state` matches `expected_state` in constant time
/// - `code` is a 64-char hex string
fn parse_loopback_callback_request(
    raw_http: &str,
    expected_state: &str,
) -> Result<Option<String>, String> {
    let first_line = raw_http.lines().next().unwrap_or("").trim();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method != "GET" {
        return Ok(None);
    }

    let parsed = Url::parse(&format!("http://127.0.0.1{}", target))
        .map_err(|_| "Malformed callback URL".to_string())?;
    if parsed.path() != "/callback" {
        return Ok(None);
    }

    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            _ => {}
        }
    }

    let Some(got_state) = state else {
        return Err("Missing state parameter".into());
    };
    if !constant_time_eq(got_state.as_bytes(), expected_state.as_bytes()) {
        return Err("OAuth state mismatch".into());
    }

    let Some(got_code) = code else {
        return Err("Missing exchange code".into());
    };
    if got_code.len() != 64 || !got_code.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid exchange code format".into());
    }

    Ok(Some(got_code))
}

async fn write_loopback_html(
    stream: &mut tokio::net::TcpStream,
    status_line: &str,
    title: &str,
    body: &str,
) {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"/><title>{}</title>\
         <style>body{{margin:0;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Inter,sans-serif;\
         background:#09090b;color:#f4f4f5;display:flex;align-items:center;justify-content:center;\
         min-height:100vh;padding:24px;}}.card{{max-width:440px;width:100%;background:#141418;\
         border:1px solid #27272a;border-radius:16px;padding:28px;box-shadow:0 20px 50px rgba(0,0,0,.45);}}\
         h1{{margin:0 0 10px 0;font-size:19px;color:#fbbf24;}}p{{margin:0;font-size:14px;line-height:1.55;color:#d4d4d8;}}</style>\
         </head><body><div class=\"card\"><h1>{}</h1><p>{}</p></div></body></html>",
        title, title, body
    );
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{}",
        status_line,
        html.len(),
        html
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn wait_for_loopback_callback(
    listener: TcpListener,
    expected_state: &str,
    mut cancel_rx: oneshot::Receiver<()>,
) -> Result<String, ExperimentalError> {
    let overall_deadline = tokio::time::Instant::now() + OAUTH_LINK_TIMEOUT;

    loop {
        let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(ExperimentalError::Timeout);
        }

        let accept_res = tokio::select! {
            _ = &mut cancel_rx => {
                return Err(ExperimentalError::Canceled);
            }
            res = tokio::time::timeout(remaining, listener.accept()) => res,
        };

        let Ok(Ok((mut stream, _addr))) = accept_res else {
            return Err(ExperimentalError::Timeout);
        };

        let mut buf = vec![0u8; MAX_LOOPBACK_HTTP_BYTES];
        let read_res = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf)).await;
        let Ok(Ok(n)) = read_res else {
            continue;
        };
        if n == 0 {
            continue;
        }
        let raw_req = String::from_utf8_lossy(&buf[..n]);

        match parse_loopback_callback_request(&raw_req, expected_state) {
            Ok(Some(code)) => {
                write_loopback_html(
                    &mut stream,
                    "200 OK",
                    "Account Linked",
                    "Your account has been linked with Udeler Reborn. You can safely close this browser tab and return to the app to review the Experimental Zone Terms.",
                )
                .await;
                return Ok(code);
            }
            Ok(None) => {
                // Ignore browser auxiliary requests like /favicon.ico and keep listening
                let not_found =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(not_found.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            Err(reason) => {
                write_loopback_html(
                    &mut stream,
                    "400 Bad Request",
                    "Linking Failed",
                    "The sign-in callback could not be verified. Please close this tab and try linking again from Udeler Reborn.",
                )
                .await;
                return Err(ExperimentalError::Protocol(reason));
            }
        }
    }
}

/// Strictly in-memory runtime authority for Experimental Zone features.
/// NEVER persisted to disk — always starts locked (`verified_online == false`) on every launch
/// and fails closed whenever the device is offline or the backend revokes/updates Terms.
#[derive(Debug, Default)]
pub struct ExperimentalGate {
    verified_online: bool,
    last_verified_at: Option<Instant>,
    last_status: Option<ExperimentalStatus>,
    last_error: Option<String>,
}

impl ExperimentalGate {
    pub fn record_verified(&mut self, status: ExperimentalStatus) {
        self.verified_online = status.authorized && !status.revoked && status.terms_accepted;
        self.last_verified_at = Some(Instant::now());
        self.last_error = None;
        self.last_status = Some(status);
    }

    pub fn record_failure(&mut self, message: String) {
        self.verified_online = false;
        self.last_verified_at = None;
        self.last_error = Some(message);
    }

    pub fn clear(&mut self) {
        self.verified_online = false;
        self.last_verified_at = None;
        self.last_status = None;
        self.last_error = None;
    }

    pub fn last_status(&self) -> Option<&ExperimentalStatus> {
        self.last_status.as_ref()
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn is_online_verified(&self) -> bool {
        if !self.verified_online {
            return false;
        }
        let Some(ts) = self.last_verified_at else {
            return false;
        };
        if ts.elapsed() > EXPERIMENTAL_VERIFY_TTL {
            return false;
        }
        self.last_status
            .as_ref()
            .is_some_and(|s| s.authorized && !s.revoked && s.terms_accepted)
    }

    /// Returns `true` ONLY when the user enabled the Experimental Zone toggle AND holds a
    /// fresh online verification confirming non-revoked Terms acceptance.
    pub fn is_unlocked(&self, user_setting_enabled: bool) -> bool {
        user_setting_enabled && self.is_online_verified()
    }

    pub fn needs_reverification(&self) -> bool {
        !self.is_online_verified()
    }

    /// Live online check helper for future experimental features to call before executing.
    /// Guarantees experimental features CANNOT run offline or after revocation.
    pub async fn verify_live_before_use(
        &mut self,
        client: &ExperimentalClient,
        session_token: &str,
        app_version: &str,
        user_setting_enabled: bool,
    ) -> Result<(), ExperimentalError> {
        if !user_setting_enabled {
            return Err(ExperimentalError::Protocol(
                "Experimental Zone is disabled in Settings.".into(),
            ));
        }
        match client.verify_status(session_token, app_version).await {
            Ok(status) => {
                let authorized = status.authorized && !status.revoked && status.terms_accepted;
                self.record_verified(status);
                if authorized {
                    Ok(())
                } else {
                    Err(ExperimentalError::Protocol(
                        "You must review and accept the latest Experimental Zone Terms online."
                            .into(),
                    ))
                }
            }
            Err(e) => {
                self.record_failure(e.to_string());
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_status(terms_accepted: bool, revoked: bool) -> ExperimentalStatus {
        ExperimentalStatus {
            authorized: terms_accepted && !revoked,
            provider: "discord".into(),
            user_id: "123456789".into(),
            username: "tester".into(),
            display_name: "Tester".into(),
            avatar_url: None,
            terms_accepted,
            accepted_terms_version: if terms_accepted { 1 } else { 0 },
            accepted_at: if terms_accepted {
                Some("2026-12-24T12:00:00Z".into())
            } else {
                None
            },
            required_terms_version: 1,
            terms_sha256: "a".repeat(64),
            terms_title: FALLBACK_TERMS_TITLE.into(),
            terms_text: FALLBACK_TERMS_TEXT.into(),
            revoked,
            revoke_reason: if revoked {
                Some("Policy violation".into())
            } else {
                None
            },
            features: Vec::new(),
        }
    }

    #[test]
    fn test_validate_api_base_url() {
        assert!(validate_api_base_url("https://experimental-api.udeler-reborn.ddns.net").is_ok());
        assert!(validate_api_base_url("http://127.0.0.1:8787").is_ok());
        assert!(validate_api_base_url("http://localhost:8787/").is_ok());
        assert!(validate_api_base_url("http://evil.example.com").is_err());
        assert!(
            validate_api_base_url("https://user:pass@experimental-api.udeler-reborn.ddns.net")
                .is_err()
        );
        assert!(validate_api_base_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn test_parse_loopback_callback_request() {
        let state = "a".repeat(64);
        let code = "b".repeat(64);

        let valid_req = format!(
            "GET /callback?code={}&state={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            code, state
        );
        assert_eq!(
            parse_loopback_callback_request(&valid_req, &state).unwrap(),
            Some(code.clone())
        );

        let favicon_req = "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(
            parse_loopback_callback_request(favicon_req, &state).unwrap(),
            None
        );

        let bad_state_req = format!(
            "GET /callback?code={}&state={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            code,
            "c".repeat(64)
        );
        assert!(parse_loopback_callback_request(&bad_state_req, &state).is_err());

        let short_code_req = format!(
            "GET /callback?code=nothex&state={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            state
        );
        assert!(parse_loopback_callback_request(&short_code_req, &state).is_err());
    }

    #[test]
    fn test_experimental_gate_fails_closed_offline_and_revoked() {
        let mut gate = ExperimentalGate::default();
        // Starts locked even if user preference is enabled
        assert!(!gate.is_unlocked(true));
        assert!(gate.needs_reverification());

        // Linked but Terms not accepted -> still locked
        gate.record_verified(sample_status(false, false));
        assert!(!gate.is_online_verified());
        assert!(!gate.is_unlocked(true));

        // Terms accepted & online -> unlocks only when user toggle is also ON
        gate.record_verified(sample_status(true, false));
        assert!(gate.is_online_verified());
        assert!(!gate.is_unlocked(false));
        assert!(gate.is_unlocked(true));

        // Offline / network failure immediately locks again
        gate.record_failure("network unreachable".into());
        assert!(!gate.is_online_verified());
        assert!(!gate.is_unlocked(true));

        // Revoked user stays locked even if terms were previously accepted
        gate.record_verified(sample_status(true, true));
        assert!(!gate.is_online_verified());
        assert!(!gate.is_unlocked(true));
    }

    #[test]
    fn test_experimental_session_debug_redacts_token() {
        let session = ExperimentalSession {
            session_token: "super_secret_session_token_value".into(),
            status: sample_status(true, false),
        };
        let dbg = format!("{:?}", session);
        assert!(!dbg.contains("super_secret_session_token_value"));
        assert!(dbg.contains("<redacted>"));
    }
}
