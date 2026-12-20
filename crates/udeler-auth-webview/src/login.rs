use futures_util::{SinkExt, StreamExt};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::process::Command;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tracing::{info, warn};
use udeler_core::api::{ApiError, UdemyClient};
use udeler_core::auth::AuthCredentials;
use udeler_core::models::UserProfile;

/// Maximum time to wait for the user to finish signing in inside the login browser window.
const LOGIN_POLL_TIMEOUT: Duration = Duration::from_secs(8 * 60);

#[derive(Error, Debug)]
pub enum LoginError {
    #[error("API error: {0}")]
    Api(#[from] ApiError),
    #[error("Token is empty or invalid")]
    EmptyToken,
    #[error("Invalid Udemy Business subdomain (only letters, digits, and hyphens allowed)")]
    InvalidSubdomain,
    #[error("No supported browser (Chrome, Firefox, Edge, Brave, Arc, Chromium, Vivaldi, Opera) found. Please use 'How to find your token' for Manual Login.")]
    NoBrowserFound,
    #[error("Failed to initialize login window: {0}")]
    WindowError(String),
    #[error("Login window was closed before authentication")]
    Canceled,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedBrowser {
    Chromium(PathBuf),
    Firefox(PathBuf),
}

pub struct AuthService;

impl AuthService {
    /// Validates an access token (or raw cookie header) and fetches corresponding user profile details.
    pub async fn validate_token(
        raw_token: &str,
        subdomain: Option<String>,
    ) -> Result<(AuthCredentials, UserProfile), LoginError> {
        let creds = AuthCredentials::new(raw_token, subdomain);
        if creds.is_empty() {
            return Err(LoginError::EmptyToken);
        }
        let client = UdemyClient::new(creds.clone())?;
        let profile = client.verify_token().await?;
        Ok((creds, profile))
    }

    /// Resolves executable binary paths via the system PATH environment variable without external dependencies.
    fn find_in_path(bin_name: &str) -> Option<PathBuf> {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join(bin_name);
                if candidate.is_file() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Ok(meta) = candidate.metadata() {
                            if meta.permissions().mode() & 0o111 != 0 {
                                return Some(candidate);
                            }
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        return Some(candidate);
                    }
                }

                #[cfg(windows)]
                {
                    if candidate.extension().is_none() {
                        let pathext = std::env::var("PATHEXT")
                            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string());
                        for ext in pathext.split(';') {
                            let ext_clean = ext.trim().trim_start_matches('.');
                            if !ext_clean.is_empty() {
                                let with_ext = candidate.with_extension(ext_clean);
                                if with_ext.is_file() {
                                    return Some(with_ext);
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Classifies a browser executable path into Firefox/Gecko vs Chromium based on its filename.
    pub fn classify_browser_binary(path: &Path) -> DetectedBrowser {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        if stem.contains("firefox")
            || stem.contains("librewolf")
            || stem.contains("waterfox")
            || stem.contains("floorp")
            || stem == "zen"
            || stem.starts_with("zen-")
            || stem.starts_with("zen_")
            || stem.contains("zen_browser")
            || stem.ends_with(".zen")
        {
            DetectedBrowser::Firefox(path.to_path_buf())
        } else {
            DetectedBrowser::Chromium(path.to_path_buf())
        }
    }

    /// Resolves an explicit browser override from `UDELER_BROWSER` or `CHROME_BIN` and classifies
    /// it by binary name so Firefox overrides use the WebDriver BiDi path instead of Chromium flags.
    /// Deliberately does NOT inspect `BROWSER`, which is commonly `xdg-open`, `wslview`, or `firefox`.
    fn resolve_env_browser_override() -> Option<DetectedBrowser> {
        for env_var in ["UDELER_BROWSER", "CHROME_BIN"] {
            if let Ok(val) = std::env::var(env_var) {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let p = PathBuf::from(trimmed);
                if p.is_file() {
                    return Some(Self::classify_browser_binary(&p));
                }
                if let Some(in_path) = Self::find_in_path(trimmed) {
                    return Some(Self::classify_browser_binary(&in_path));
                }
            }
        }
        None
    }

    /// Discovers an installed Chromium-based browser on the system.
    pub fn find_chromium_binary() -> Option<PathBuf> {
        // Honor explicit browser overrides only when they resolve to a Chromium-compatible binary
        if let Some(DetectedBrowser::Chromium(p)) = Self::resolve_env_browser_override() {
            return Some(p);
        }

        // Probe standard platform-specific installation paths and default associations
        #[cfg(target_os = "linux")]
        {
            if let Some(default_bin) = Self::detect_linux_default_browser() {
                return Some(default_bin);
            }

            let candidates = [
                "google-chrome",
                "google-chrome-stable",
                "chromium",
                "chromium-browser",
                "ungoogled-chromium",
                "thorium-browser",
                "brave-browser",
                "brave",
                "microsoft-edge-stable",
                "microsoft-edge",
                "vivaldi-stable",
                "vivaldi",
                "opera",
            ];
            for bin in candidates {
                if let Some(p) = Self::find_in_path(bin) {
                    return Some(p);
                }
            }

            let system_paths = [
                "/usr/bin/google-chrome",
                "/usr/bin/google-chrome-stable",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/usr/bin/brave-browser",
                "/usr/bin/microsoft-edge-stable",
                "/usr/bin/microsoft-edge",
                "/usr/bin/vivaldi",
                "/usr/bin/opera",
                "/opt/google/chrome/google-chrome",
                "/opt/brave.com/brave/brave-browser",
                "/opt/microsoft/msedge/msedge",
                "/snap/bin/chromium",
                "/snap/bin/brave",
                "/snap/bin/google-chrome",
                "/snap/bin/microsoft-edge",
                "/var/lib/snapd/snap/bin/chromium",
                "/var/lib/flatpak/exports/bin/com.google.Chrome",
                "/var/lib/flatpak/exports/bin/org.chromium.Chromium",
                "/var/lib/flatpak/exports/bin/io.github.ungoogled_software.ungoogled_chromium",
                "/var/lib/flatpak/exports/bin/com.brave.Browser",
                "/var/lib/flatpak/exports/bin/com.microsoft.Edge",
                "/var/lib/flatpak/exports/bin/com.vivaldi.Vivaldi",
                "/var/lib/flatpak/exports/bin/com.opera.Opera",
                "/run/current-system/sw/bin/google-chrome-stable",
                "/run/current-system/sw/bin/chromium",
                "/run/current-system/sw/bin/brave",
                "/run/current-system/sw/bin/vivaldi",
            ];
            for path_str in system_paths {
                let p = PathBuf::from(path_str);
                if p.is_file() {
                    return Some(p);
                }
            }

            if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
                let user_flatpaks = [
                    home.join(".local/share/flatpak/exports/bin/com.google.Chrome"),
                    home.join(".local/share/flatpak/exports/bin/org.chromium.Chromium"),
                    home.join(".local/share/flatpak/exports/bin/io.github.ungoogled_software.ungoogled_chromium"),
                    home.join(".local/share/flatpak/exports/bin/com.brave.Browser"),
                    home.join(".local/share/flatpak/exports/bin/com.microsoft.Edge"),
                    home.join(".local/share/flatpak/exports/bin/com.vivaldi.Vivaldi"),
                    home.join(".local/share/flatpak/exports/bin/com.opera.Opera"),
                ];
                for fp in user_flatpaks {
                    if fp.is_file() {
                        return Some(fp);
                    }
                }
            }
            None
        }

        #[cfg(target_os = "windows")]
        {
            // Check fixed installation directories first before PATH to avoid launching a
            // planted binary from a user-writable PATH entry.
            let program_files =
                std::env::var("PROGRAMFILES").unwrap_or_else(|_| "C:\\Program Files".into());
            let program_files_x86 = std::env::var("PROGRAMFILES(X86)")
                .unwrap_or_else(|_| "C:\\Program Files (x86)".into());
            let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_default();

            let mut paths = vec![
                format!("{}\\Google\\Chrome\\Application\\chrome.exe", program_files),
                format!(
                    "{}\\Google\\Chrome\\Application\\chrome.exe",
                    program_files_x86
                ),
                format!(
                    "{}\\Microsoft\\Edge\\Application\\msedge.exe",
                    program_files_x86
                ),
                format!(
                    "{}\\Microsoft\\Edge\\Application\\msedge.exe",
                    program_files
                ),
                format!(
                    "{}\\BraveSoftware\\Brave-Browser\\Application\\brave.exe",
                    program_files
                ),
                format!(
                    "{}\\BraveSoftware\\Brave-Browser\\Application\\brave.exe",
                    program_files_x86
                ),
                format!("{}\\Vivaldi\\Application\\vivaldi.exe", program_files),
            ];
            if !local_app_data.is_empty() {
                paths.extend([
                    format!(
                        "{}\\Google\\Chrome\\Application\\chrome.exe",
                        local_app_data
                    ),
                    format!(
                        "{}\\BraveSoftware\\Brave-Browser\\Application\\brave.exe",
                        local_app_data
                    ),
                    format!("{}\\Vivaldi\\Application\\vivaldi.exe", local_app_data),
                    format!("{}\\Programs\\Opera\\opera.exe", local_app_data),
                ]);
            }
            if let Some(found) = paths.into_iter().map(PathBuf::from).find(|p| p.is_file()) {
                return Some(found);
            }

            let candidates = [
                "chrome.exe",
                "msedge.exe",
                "brave.exe",
                "vivaldi.exe",
                "opera.exe",
            ];
            for bin in candidates {
                if let Some(p) = Self::find_in_path(bin) {
                    return Some(p);
                }
            }
            None
        }

        #[cfg(target_os = "macos")]
        {
            let mac_apps = [
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
                "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
                "Brave Browser.app/Contents/MacOS/Brave Browser",
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Chromium.app/Contents/MacOS/Chromium",
                "Arc.app/Contents/MacOS/Arc",
                "Vivaldi.app/Contents/MacOS/Vivaldi",
                "Opera.app/Contents/MacOS/Opera",
                "Opera GX.app/Contents/MacOS/Opera",
                "Dia.app/Contents/MacOS/Dia",
                "Comet.app/Contents/MacOS/Comet",
                "Helium.app/Contents/MacOS/Helium",
            ];
            for rel in mac_apps {
                let p = PathBuf::from("/Applications").join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
            if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
                for rel in mac_apps {
                    let ua = home.join("Applications").join(rel);
                    if ua.is_file() {
                        return Some(ua);
                    }
                }
            }
            for brew_bin in [
                "/opt/homebrew/bin/chromium",
                "/usr/local/bin/chromium",
                "/opt/homebrew/bin/google-chrome",
            ] {
                let p = PathBuf::from(brew_bin);
                if p.is_file() {
                    return Some(p);
                }
            }
            Self::find_in_path("chromium")
        }
    }

    /// Detects a Firefox / Gecko browser supporting W3C WebDriver BiDi (`--remote-debugging-port`)
    /// across macOS, Linux, and Windows so users without a Chromium browser still get 1-click login.
    pub fn find_firefox_binary() -> Option<PathBuf> {
        if let Some(DetectedBrowser::Firefox(p)) = Self::resolve_env_browser_override() {
            return Some(p);
        }

        #[cfg(target_os = "macos")]
        {
            let mac_apps = [
                "Firefox.app/Contents/MacOS/firefox",
                "Firefox Developer Edition.app/Contents/MacOS/firefox",
                "Firefox Nightly.app/Contents/MacOS/firefox",
                "Zen Browser.app/Contents/MacOS/zen",
                "Zen.app/Contents/MacOS/zen",
                "LibreWolf.app/Contents/MacOS/librewolf",
                "Floorp.app/Contents/MacOS/floorp",
                "Waterfox.app/Contents/MacOS/waterfox",
            ];
            for rel in mac_apps {
                let p = PathBuf::from("/Applications").join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
            if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
                for rel in mac_apps {
                    let ua = home.join("Applications").join(rel);
                    if ua.is_file() {
                        return Some(ua);
                    }
                }
            }
            for brew_bin in ["/opt/homebrew/bin/firefox", "/usr/local/bin/firefox"] {
                let p = PathBuf::from(brew_bin);
                if p.is_file() {
                    return Some(p);
                }
            }
            Self::find_in_path("firefox")
        }

        #[cfg(target_os = "windows")]
        {
            // Check fixed installation directories first before PATH to avoid launching a
            // planted binary from a user-writable PATH entry.
            let pf = std::env::var("PROGRAMFILES").unwrap_or_else(|_| "C:\\Program Files".into());
            let pf86 = std::env::var("PROGRAMFILES(X86)")
                .unwrap_or_else(|_| "C:\\Program Files (x86)".into());
            let local_app = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let mut paths = vec![
                format!("{}\\Mozilla Firefox\\firefox.exe", pf),
                format!("{}\\Mozilla Firefox\\firefox.exe", pf86),
                format!("{}\\Firefox Developer Edition\\firefox.exe", pf),
                format!("{}\\Firefox Nightly\\firefox.exe", pf),
                format!("{}\\Zen Browser\\zen.exe", pf),
                format!("{}\\LibreWolf\\librewolf.exe", pf),
                format!("{}\\Waterfox\\waterfox.exe", pf),
            ];
            if !local_app.is_empty() {
                paths.push(format!("{}\\Mozilla Firefox\\firefox.exe", local_app));
            }
            if let Some(found) = paths.into_iter().map(PathBuf::from).find(|p| p.is_file()) {
                return Some(found);
            }

            for bin in ["firefox.exe", "zen.exe", "librewolf.exe", "waterfox.exe"] {
                if let Some(p) = Self::find_in_path(bin) {
                    return Some(p);
                }
            }
            None
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            for bin in [
                "firefox",
                "firefox-esr",
                "zen-browser",
                "librewolf",
                "floorp",
                "waterfox",
            ] {
                if let Some(p) = Self::find_in_path(bin) {
                    return Some(p);
                }
            }
            let system_paths = [
                "/usr/bin/firefox",
                "/usr/bin/firefox-esr",
                "/snap/bin/firefox",
                "/var/lib/flatpak/exports/bin/org.mozilla.firefox",
                "/var/lib/flatpak/exports/bin/io.gitlab.librewolf-community",
                "/var/lib/flatpak/exports/bin/app.zen_browser.zen",
            ];
            for path_str in system_paths {
                let p = PathBuf::from(path_str);
                if p.is_file() {
                    return Some(p);
                }
            }
            if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
                for rel in [
                    ".local/share/flatpak/exports/bin/org.mozilla.firefox",
                    ".local/share/flatpak/exports/bin/io.gitlab.librewolf-community",
                    ".local/share/flatpak/exports/bin/app.zen_browser.zen",
                ] {
                    let fp = home.join(rel);
                    if fp.is_file() {
                        return Some(fp);
                    }
                }
            }
            None
        }
    }

    /// Finds any supported login browser: honors explicit `UDELER_BROWSER` / `CHROME_BIN`
    /// overrides classified by binary name, otherwise prefers Chromium (CDP `--app` popup)
    /// and falls back seamlessly to Firefox / Gecko (W3C WebDriver BiDi).
    pub fn find_login_browser() -> Option<DetectedBrowser> {
        if let Some(overridden) = Self::resolve_env_browser_override() {
            return Some(overridden);
        }
        if let Some(c) = Self::find_chromium_binary() {
            return Some(DetectedBrowser::Chromium(c));
        }
        if let Some(f) = Self::find_firefox_binary() {
            return Some(DetectedBrowser::Firefox(f));
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn detect_linux_default_browser() -> Option<PathBuf> {
        let desktop_file = std::process::Command::new("xdg-settings")
            .args(["get", "default-web-browser"])
            .output()
            .ok()
            .and_then(|out| {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
                None
            })
            .or_else(|| {
                std::process::Command::new("xdg-mime")
                    .args(["query", "default", "x-scheme-handler/https"])
                    .output()
                    .ok()
                    .and_then(|out| {
                        if out.status.success() {
                            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !s.is_empty() {
                                return Some(s);
                            }
                        }
                        None
                    })
            });

        if let Some(entry) = desktop_file {
            let lower = entry.to_lowercase();
            let bin_name = if lower.contains("google-chrome") {
                Some("google-chrome")
            } else if lower.contains("chromium") {
                Some("chromium")
            } else if lower.contains("brave") {
                Some("brave-browser")
            } else if lower.contains("edge") {
                Some("microsoft-edge")
            } else if lower.contains("vivaldi") {
                Some("vivaldi")
            } else if lower.contains("opera") {
                Some("opera")
            } else {
                None
            };
            if let Some(bin) = bin_name {
                if let Some(p) = Self::find_in_path(bin) {
                    return Some(p);
                }
            }
        }
        None
    }

    fn find_free_port() -> Result<u16, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        Ok(listener.local_addr()?.port())
    }

    /// Returns `true` only for exact `udemy.com` or strict `*.udemy.com` cookie domains
    /// (rejects `udemy.evil.com`, `notudemy.com`, and empty domains).
    fn is_udemy_cookie_domain(domain: &str) -> bool {
        let clean = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        clean == "udemy.com" || clean.ends_with(".udemy.com")
    }

    /// Extracts the string value of a cookie from either Chromium CDP (`"value": "..."`)
    /// or W3C WebDriver BiDi (`"value": { "type": "string", "value": "..." }`).
    fn extract_cookie_value(cookie: &serde_json::Value) -> &str {
        cookie
            .get("value")
            .and_then(|v| {
                v.as_str()
                    .or_else(|| v.get("value").and_then(|inner| inner.as_str()))
            })
            .unwrap_or("")
    }

    /// Clears session cookies and asks the browser to shut down gracefully over the active
    /// CDP or WebDriver BiDi WebSocket so credentials are wiped from the temp profile before exit.
    async fn cleanup_browser_session(
        ws_stream: &mut WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        req_id: &mut u64,
        is_bidi: bool,
    ) {
        let clear_id = *req_id;
        *req_id += 1;
        let clear_cmd = if is_bidi {
            serde_json::json!({
                "id": clear_id,
                "method": "storage.deleteCookies",
                "params": {}
            })
        } else {
            serde_json::json!({
                "id": clear_id,
                "method": "Storage.clearCookies"
            })
        };

        if ws_stream
            .send(Message::Text(clear_cmd.to_string().into()))
            .await
            .is_ok()
        {
            let clear_deadline = tokio::time::Instant::now() + Duration::from_millis(600);
            while tokio::time::Instant::now() < clear_deadline {
                let rem = clear_deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                match tokio::time::timeout(rem, ws_stream.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if val.get("id").and_then(|id| id.as_u64()) == Some(clear_id) {
                                break;
                            }
                        }
                    }
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => {
                        break;
                    }
                    _ => {}
                }
            }
        }

        let close_id = *req_id;
        *req_id += 1;
        let close_cmd = if is_bidi {
            serde_json::json!({
                "id": close_id,
                "method": "browser.close",
                "params": {}
            })
        } else {
            serde_json::json!({
                "id": close_id,
                "method": "Browser.close"
            })
        };

        if ws_stream
            .send(Message::Text(close_cmd.to_string().into()))
            .await
            .is_ok()
        {
            let close_deadline = tokio::time::Instant::now() + Duration::from_millis(600);
            while tokio::time::Instant::now() < close_deadline {
                let rem = close_deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                match tokio::time::timeout(rem, ws_stream.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if val.get("id").and_then(|id| id.as_u64()) == Some(close_id) {
                                break;
                            }
                        }
                    }
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => {
                        break;
                    }
                    _ => {}
                }
            }
        }

        let _ = ws_stream.close(None).await;
    }

    /// Removes the temporary browser profile directory with retries and backoff so Windows
    /// background helper processes have time to release file handles. Logs a warning if removal fails.
    async fn remove_temp_profile_with_retries(temp_profile: tempfile::TempDir) {
        let profile_path = temp_profile.keep();
        let retry_delays_ms = [250u64, 350, 500, 750, 1000, 1500];
        let mut last_err: Option<std::io::Error> = None;

        for (attempt, delay_ms) in retry_delays_ms.iter().enumerate() {
            match tokio::fs::remove_dir_all(&profile_path).await {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < retry_delays_ms.len() {
                        tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                    }
                }
            }
        }

        if let Some(err) = last_err {
            warn!(
                "Failed to remove temporary login browser profile ({:?}) after {} attempts: {}",
                profile_path.file_name().unwrap_or_default(),
                retry_delays_ms.len(),
                err
            );
        }
    }

    /// Launches a temporary one-shot browser window for login, captures `access_token` via
    /// Chromium CDP (`Storage.getCookies`) or Firefox WebDriver BiDi (`storage.getCookies`),
    /// validates the session live, clears cookies, and closes/deletes the temporary browser profile.
    pub async fn spawn_login_popup(
        subdomain: Option<String>,
    ) -> Result<(String, UserProfile), LoginError> {
        // Offload browser discovery (which may invoke `xdg-settings`/`xdg-mime` on Linux)
        // so it never blocks a Tokio async worker thread.
        let detected = tokio::task::spawn_blocking(Self::find_login_browser)
            .await
            .map_err(|e| LoginError::WindowError(format!("Browser detection task failed: {}", e)))?
            .ok_or(LoginError::NoBrowserFound)?;
        let port = Self::find_free_port()?;

        let validated_sub = match subdomain {
            Some(raw) if !raw.trim().is_empty() => {
                let clean = udeler_core::auth::sanitize_subdomain(&raw)
                    .ok_or(LoginError::InvalidSubdomain)?;
                Some(clean)
            }
            _ => None,
        };

        let target_url = match &validated_sub {
            Some(sub) => format!("https://{}.udemy.com/", sub),
            None => "https://www.udemy.com/join/login-popup/".to_string(),
        };

        // Cryptographically random, owner-only (0700 on Unix) temporary browser profile
        let temp_profile = tempfile::Builder::new().prefix("udeler-auth-").tempdir()?;

        let (mut child, ws_endpoint, is_bidi) = match detected {
            DetectedBrowser::Chromium(browser_bin) => {
                info!(
                    "Launching one-shot Chromium login browser {:?} on 127.0.0.1:{} targeting {}",
                    browser_bin, port, target_url
                );

                let mut child = Command::new(&browser_bin)
                    .arg("--remote-debugging-address=127.0.0.1")
                    .arg(format!("--remote-debugging-port={}", port))
                    .arg(format!("--user-data-dir={}", temp_profile.path().display()))
                    .arg(format!("--app={}", target_url))
                    .arg("--window-size=560,780")
                    .arg("--no-first-run")
                    .arg("--no-default-browser-check")
                    .arg("--disable-sync")
                    .arg("--disable-extensions")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| LoginError::WindowError(e.to_string()))?;

                let http = reqwest::Client::builder()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap_or_default();

                let version_url = format!("http://127.0.0.1:{}/json/version", port);
                let expected_ws_prefix = format!("ws://127.0.0.1:{}/", port);
                let mut ws_url: Option<String> = None;

                for _ in 0..48 {
                    if let Ok(Some(_)) = child.try_wait() {
                        Self::remove_temp_profile_with_retries(temp_profile).await;
                        return Err(LoginError::Canceled);
                    }
                    if let Ok(resp) = http.get(&version_url).send().await {
                        if let Ok(json) = resp.json::<serde_json::Value>().await {
                            if let Some(u) =
                                json.get("webSocketDebuggerUrl").and_then(|v| v.as_str())
                            {
                                if u.starts_with(&expected_ws_prefix) {
                                    ws_url = Some(u.to_string());
                                    break;
                                }
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }

                let Some(ws_endpoint) = ws_url else {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    Self::remove_temp_profile_with_retries(temp_profile).await;
                    return Err(LoginError::WindowError(
                        "Timed out waiting for Chromium login browser to start remote debugging."
                            .into(),
                    ));
                };
                (child, ws_endpoint, false)
            }
            DetectedBrowser::Firefox(browser_bin) => {
                info!(
                    "Launching one-shot Firefox login browser {:?} (WebDriver BiDi) on 127.0.0.1:{} targeting {}",
                    browser_bin, port, target_url
                );

                // Suppress first-run welcome pages and default-browser prompts in the temp profile
                let _ = std::fs::write(
                    temp_profile.path().join("user.js"),
                    "user_pref(\"browser.startup.homepage_override.mstone\", \"ignore\");\n\
                     user_pref(\"datareporting.policy.firstRunURL\", \"\");\n\
                     user_pref(\"browser.shell.checkDefaultBrowser\", false);\n",
                );

                let mut child = Command::new(&browser_bin)
                    .arg("--no-remote")
                    .arg("--new-instance")
                    .arg("--profile")
                    .arg(temp_profile.path())
                    .arg("--remote-debugging-port")
                    .arg(port.to_string())
                    .arg(&target_url)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| LoginError::WindowError(e.to_string()))?;

                // Wait for Firefox WebDriver BiDi loopback TCP listener to accept connections.
                // On Windows and macOS Firefox's launcher process can re-exec and exit 0 while the
                // real browser window continues starting up, so only abort early on non-zero exit.
                let addr = format!("127.0.0.1:{}", port);
                let mut ready = false;
                for _ in 0..60 {
                    if let Ok(Some(status)) = child.try_wait() {
                        if !status.success() {
                            Self::remove_temp_profile_with_retries(temp_profile).await;
                            return Err(LoginError::Canceled);
                        }
                    }
                    if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                        ready = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }

                if !ready {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    Self::remove_temp_profile_with_retries(temp_profile).await;
                    return Err(LoginError::WindowError(
                        "Timed out waiting for Firefox WebDriver BiDi to start.".into(),
                    ));
                }

                (child, format!("ws://127.0.0.1:{}/session", port), true)
            }
        };

        info!(
            "Connected to browser {} WebSocket on 127.0.0.1:{}",
            if is_bidi { "WebDriver BiDi" } else { "CDP" },
            port
        );
        let result =
            Self::poll_browser_cookies_for_token(&ws_endpoint, &mut child, validated_sub, is_bidi)
                .await;

        // Allow graceful Browser.close / browser.close shutdown before force-killing
        if tokio::time::timeout(Duration::from_millis(800), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        Self::remove_temp_profile_with_retries(temp_profile).await;

        result
    }

    /// Polls either Chromium CDP (`Storage.getCookies`) or Firefox WebDriver BiDi
    /// (`session.new` + `storage.getCookies`) over loopback WebSocket for Udemy `access_token`.
    async fn poll_browser_cookies_for_token(
        ws_endpoint: &str,
        child: &mut tokio::process::Child,
        subdomain: Option<String>,
        is_bidi: bool,
    ) -> Result<(String, UserProfile), LoginError> {
        let (mut ws_stream, _) = connect_async(ws_endpoint).await.map_err(|e| {
            LoginError::WindowError(format!("Browser debugging WebSocket error: {}", e))
        })?;

        let mut req_id = 1u64;

        // WebDriver BiDi requires `session.new` before calling `storage.getCookies`
        if is_bidi {
            let init_cmd = serde_json::json!({
                "id": req_id,
                "method": "session.new",
                "params": { "capabilities": {} }
            });
            let init_id = req_id;
            req_id += 1;

            ws_stream
                .send(Message::Text(init_cmd.to_string().into()))
                .await
                .map_err(|_| LoginError::Canceled)?;

            let init_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let mut session_ready = false;
            while tokio::time::Instant::now() < init_deadline {
                // Note: for Firefox BiDi do NOT abort on `child.try_wait()` because the
                // launcher process on Windows/macOS may have re-execed and exited 0; rely on
                // the BiDi WebSocket closing or timing out instead.
                let rem = init_deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem.min(Duration::from_millis(500)), ws_stream.next())
                    .await
                {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if val.get("id").and_then(|id| id.as_u64()) == Some(init_id) {
                                if val.get("type").and_then(|t| t.as_str()) == Some("error") {
                                    return Err(LoginError::WindowError(
                                        "Firefox WebDriver BiDi session initialization failed."
                                            .into(),
                                    ));
                                }
                                session_ready = true;
                                break;
                            }
                        }
                    }
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                        return Err(LoginError::Canceled);
                    }
                    Err(_) => {}
                    _ => {}
                }
            }
            if !session_ready {
                return Err(LoginError::WindowError(
                    "Timed out initializing Firefox WebDriver BiDi session.".into(),
                ));
            }
        }

        let overall_deadline = tokio::time::Instant::now() + LOGIN_POLL_TIMEOUT;
        let mut seen_invalid_tokens = std::collections::HashSet::new();

        loop {
            if tokio::time::Instant::now() >= overall_deadline {
                info!(
                    "Login browser session timed out after {} seconds; closing window.",
                    LOGIN_POLL_TIMEOUT.as_secs()
                );
                Self::cleanup_browser_session(&mut ws_stream, &mut req_id, is_bidi).await;
                return Err(LoginError::Canceled);
            }

            // For Chromium we can check child exit directly; for Firefox BiDi, rely on
            // WebSocket closure / deadline because the launcher PID can re-exec and exit 0.
            if !is_bidi {
                if let Ok(Some(_)) = child.try_wait() {
                    return Err(LoginError::Canceled);
                }
            }

            let cmd = if is_bidi {
                serde_json::json!({
                    "id": req_id,
                    "method": "storage.getCookies",
                    "params": {}
                })
            } else {
                serde_json::json!({
                    "id": req_id,
                    "method": "Storage.getCookies"
                })
            };

            if ws_stream
                .send(Message::Text(cmd.to_string().into()))
                .await
                .is_err()
            {
                return Err(LoginError::Canceled);
            }

            let expected_id = req_id;
            req_id += 1;

            let deadline =
                (tokio::time::Instant::now() + Duration::from_millis(1500)).min(overall_deadline);
            while tokio::time::Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }

                match tokio::time::timeout(remaining, ws_stream.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if val.get("id").and_then(|id| id.as_u64()) == Some(expected_id) {
                                if let Some(cookies) = val
                                    .get("result")
                                    .and_then(|r| r.get("cookies"))
                                    .and_then(|c| c.as_array())
                                {
                                    for cookie in cookies {
                                        let name = cookie
                                            .get("name")
                                            .and_then(|n| n.as_str())
                                            .unwrap_or("");
                                        let domain = cookie
                                            .get("domain")
                                            .and_then(|d| d.as_str())
                                            .unwrap_or("");
                                        let raw_val = Self::extract_cookie_value(cookie);
                                        let clean_val = udeler_core::auth::sanitize_token(raw_val);

                                        if (name == "access_token" || name == "bearer_token")
                                            && Self::is_udemy_cookie_domain(domain)
                                            && clean_val.len() > 10
                                            && clean_val != "deleted"
                                            && clean_val != "null"
                                            && !seen_invalid_tokens.contains(&clean_val)
                                        {
                                            info!(
                                                "Intercepted candidate token (domain: '{}', len: {}). Validating with Udemy...",
                                                domain,
                                                clean_val.len()
                                            );

                                            match Self::validate_token(
                                                &clean_val,
                                                subdomain.clone(),
                                            )
                                            .await
                                            {
                                                Ok((creds, profile)) => {
                                                    info!(
                                                        "Token verified successfully (profile id: {})",
                                                        profile.id
                                                    );
                                                    Self::cleanup_browser_session(
                                                        &mut ws_stream,
                                                        &mut req_id,
                                                        is_bidi,
                                                    )
                                                    .await;
                                                    return Ok((creds.token.clone(), profile));
                                                }
                                                Err(e) => {
                                                    info!(
                                                        "Candidate token not yet valid ({}). User may still be completing login. Continuing...",
                                                        e
                                                    );
                                                    seen_invalid_tokens.insert(clean_val);
                                                }
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                        return Err(LoginError::Canceled);
                    }
                    Err(_) => {
                        break;
                    }
                    _ => {}
                }
            }

            let sleep_dur = overall_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(500));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_in_path() {
        #[cfg(unix)]
        {
            assert!(AuthService::find_in_path("sh").is_some());
        }
        #[cfg(windows)]
        {
            assert!(
                AuthService::find_in_path("cmd").is_some()
                    || AuthService::find_in_path("cmd.exe").is_some()
            );
        }
    }

    #[test]
    fn test_find_login_browser() {
        // Gracefully skip on headless/container environments where no browser is installed
        let Some(browser) = AuthService::find_login_browser() else {
            return;
        };
        let path = match browser {
            DetectedBrowser::Chromium(p) | DetectedBrowser::Firefox(p) => p,
        };
        assert!(
            path.is_file(),
            "Discovered browser path should exist as a file"
        );
    }

    #[test]
    fn test_classify_browser_binary() {
        for firefox_path in [
            "/usr/bin/firefox",
            "/usr/bin/firefox-esr",
            "/Applications/Firefox.app/Contents/MacOS/firefox",
            "/Applications/Zen Browser.app/Contents/MacOS/zen",
            "/var/lib/flatpak/exports/bin/app.zen_browser.zen",
            "/var/lib/flatpak/exports/bin/io.gitlab.librewolf-community",
            "C:\\Program Files\\Mozilla Firefox\\firefox.exe",
            "C:\\Program Files\\LibreWolf\\librewolf.exe",
            "C:\\Program Files\\Waterfox\\waterfox.exe",
            "/usr/bin/floorp",
        ] {
            let p = PathBuf::from(firefox_path);
            assert_eq!(
                AuthService::classify_browser_binary(&p),
                DetectedBrowser::Firefox(p.clone()),
                "Expected {:?} to classify as Firefox",
                firefox_path
            );
        }

        for chromium_path in [
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/Applications/Arc.app/Contents/MacOS/Arc",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
            "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
        ] {
            let p = PathBuf::from(chromium_path);
            assert_eq!(
                AuthService::classify_browser_binary(&p),
                DetectedBrowser::Chromium(p.clone()),
                "Expected {:?} to classify as Chromium",
                chromium_path
            );
        }
    }

    #[test]
    fn test_extract_cookie_value_cdp_and_firefox_bidi() {
        let cdp_cookie = serde_json::json!({
            "name": "access_token",
            "domain": ".udemy.com",
            "value": "cdp_token_12345"
        });
        assert_eq!(
            AuthService::extract_cookie_value(&cdp_cookie),
            "cdp_token_12345"
        );

        let bidi_cookie = serde_json::json!({
            "name": "access_token",
            "domain": ".udemy.com",
            "value": { "type": "string", "value": "bidi_token_67890" }
        });
        assert_eq!(
            AuthService::extract_cookie_value(&bidi_cookie),
            "bidi_token_67890"
        );
    }

    #[test]
    fn test_is_udemy_cookie_domain_strict() {
        assert!(AuthService::is_udemy_cookie_domain("udemy.com"));
        assert!(AuthService::is_udemy_cookie_domain(".udemy.com"));
        assert!(AuthService::is_udemy_cookie_domain("www.udemy.com"));
        assert!(AuthService::is_udemy_cookie_domain(".corp.udemy.com"));

        assert!(!AuthService::is_udemy_cookie_domain(""));
        assert!(!AuthService::is_udemy_cookie_domain("udemy.evil.com"));
        assert!(!AuthService::is_udemy_cookie_domain("notudemy.com"));
        assert!(!AuthService::is_udemy_cookie_domain("evil-udemy.com"));
    }
}
