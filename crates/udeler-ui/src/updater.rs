use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;

const MAX_SELF_UPDATE_BYTES: u64 = 250 * 1024 * 1024; // 250 MB hard cap
const MAX_CHECKSUMS_FILE_BYTES: usize = 256 * 1024; // 256 KB cap on SHA256SUMS.txt
const MAX_SIGNATURE_FILE_BYTES: usize = 4 * 1024; // 4 KB cap on SHA256SUMS.txt.sig

/// Embedded raw 32-byte (64-hex-char) Ed25519 release signing public key.
/// You can either paste the 64-char hex public key directly here OR pass it at build time via
/// `UDELER_RELEASE_PUBKEY_HEX` (which `.github/workflows/release.yml` derives automatically from
/// `RELEASE_SIGNING_PRIVATE_KEY_PEM`). Self-updates FAIL CLOSED whenever no key is embedded.
const RELEASE_ED25519_PUBKEY_HEX: Option<&str> =
    Some("b0ad9d34024b225e0a57a49fcc1e45e8dbacb2d556085a35d0e59ffcf81f6b5e");

pub fn resolve_release_ed25519_pubkey() -> Option<&'static str> {
    if cfg!(feature = "ms-store") {
        return None;
    }
    RELEASE_ED25519_PUBKEY_HEX
        .or(option_env!("UDELER_RELEASE_PUBKEY_HEX"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Debug)]
pub struct GithubReleaseInfo {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
    pub download_asset_name: Option<String>,
    pub download_asset_url: Option<String>,
    pub checksums_url: Option<String>,
    pub checksums_sig_url: Option<String>,
}

/// Validates that a self-update download URL is HTTPS and hosted strictly on GitHub's release domains.
pub fn validate_github_release_asset_url(raw_url: &str) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(raw_url.trim()).map_err(|e| format!("Invalid update URL: {}", e))?;
    if parsed.scheme() != "https" {
        return Err("Update URL must use HTTPS".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Update URL must not contain credentials".into());
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let allowed = host == "github.com"
        || host == "objects.githubusercontent.com"
        || host == "release-assets.githubusercontent.com";
    if !allowed {
        return Err(format!("Blocked untrusted update host: {}", host));
    }
    Ok(())
}

/// Extracts the cryptographically signed release version from the first non-empty line
/// of `SHA256SUMS.txt` (`# version=4.1.0` or `version=4.1.0`), preventing replay attacks
/// where an older validly signed release is served under a forged newer `tag_name`.
pub fn parse_signed_version(sums_text: &str) -> Option<String> {
    let first_line = sums_text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let rest = first_line
        .strip_prefix('#')
        .map(str::trim)
        .unwrap_or(first_line);
    let ver = rest.strip_prefix("version=")?.trim();
    if parse_semver_version(ver).is_some() {
        Some(ver.to_string())
    } else {
        None
    }
}

/// Verifies that the Ed25519-signed `SHA256SUMS.txt` binds a version header matching the
/// claimed release `tag_name` AND strictly newer than `current_version` (blocking rollback/downgrade
/// and forged-tag replay).
///
/// **Accepted trade-off (partial-replay / freeze window):** Because `SHA256SUMS.txt` does not carry
/// a signed freshness timestamp or expiry (e.g. TUF timestamp metadata), a network/metadata attacker
/// could still serve an older validly signed release that is strictly newer than what the user runs
/// (for example, offering signed `4.1.0` to a `4.0.0` client when `4.3.0` is current). Closing that
/// window requires a signed expiry/timestamp and periodic re-signing.
#[cfg(test)]
pub fn verify_signed_manifest_version(
    current_version: &str,
    claimed_tag: &str,
    sums_text: &str,
) -> Result<String, String> {
    verify_signed_manifest_version_with_channel(current_version, claimed_tag, sums_text, false)
}

pub fn verify_signed_manifest_version_with_channel(
    current_version: &str,
    claimed_tag: &str,
    sums_text: &str,
    allow_prereleases: bool,
) -> Result<String, String> {
    let signed_ver = parse_signed_version(sums_text).ok_or_else(|| {
        "Signed SHA256SUMS.txt is missing required `# version=<semver>` header — refusing update"
            .to_string()
    })?;
    let signed_parsed = parse_semver_version(&signed_ver)
        .ok_or_else(|| format!("Invalid signed version '{}'", signed_ver))?;
    let claimed_parsed = parse_semver_version(claimed_tag)
        .ok_or_else(|| format!("Invalid release tag '{}'", claimed_tag))?;
    if signed_parsed != claimed_parsed {
        return Err(format!(
            "Signed manifest version '{}' does not match release tag '{}' — possible replay attack",
            signed_ver, claimed_tag
        ));
    }
    if !is_newer_release_version_with_channel(current_version, &signed_ver, allow_prereleases) {
        return Err(format!(
            "Signed manifest version '{}' is not newer than current v{} — refusing rollback",
            signed_ver, current_version
        ));
    }
    Ok(signed_ver)
}

/// Parses a standard `sha256sum` manifest (`<64-hex>  <filename>`) and returns the lowercase
/// expected SHA-256 hex digest for `asset_name`. Skips comments and malformed lines cleanly.
pub fn parse_sha256sum_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(raw_hash), Some(raw_file)) = (parts.next(), parts.next()) else {
            continue;
        };
        let hash = raw_hash.to_ascii_lowercase();
        let file_part = raw_file.trim_start_matches('*').trim_start_matches("./");
        let base_name = std::path::Path::new(file_part)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(file_part);
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && (file_part == asset_name || base_name == asset_name)
        {
            return Some(hash);
        }
    }
    None
}

pub fn parse_semver_version(raw: &str) -> Option<semver::Version> {
    let trimmed = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    semver::Version::parse(trimmed).ok()
}

/// Returns `true` strictly when `candidate` is a valid SemVer version newer than `current`.
/// Stable installations (`current.pre.is_empty()`) never treat pre-release tags (e.g.
/// `4.1.0-rc.1`, `4.1.0-beta`) as eligible automatic upgrades unless `allow_prereleases` is enabled
/// via the online-verified Experimental Zone Beta Update Channel.
pub fn is_newer_release_version(current: &str, candidate: &str) -> bool {
    is_newer_release_version_with_channel(current, candidate, false)
}

pub fn is_newer_release_version_with_channel(
    current: &str,
    candidate: &str,
    allow_prereleases: bool,
) -> bool {
    let (Some(cur), Some(cand)) = (
        parse_semver_version(current),
        parse_semver_version(candidate),
    ) else {
        return false;
    };
    if !allow_prereleases && cur.pre.is_empty() && !cand.pre.is_empty() {
        return false;
    }
    cand > cur
}

pub fn resolve_self_update_target() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        if let Some(appimage) = std::env::var_os("APPIMAGE") {
            if !appimage.is_empty() {
                return Ok(PathBuf::from(appimage));
            }
        }
    }
    std::env::current_exe().map_err(|e| e.to_string())
}

pub fn cleanup_old_binary() {
    let mut targets = Vec::new();
    if let Ok(target) = resolve_self_update_target() {
        targets.push(target);
    }
    if let Ok(exe) = std::env::current_exe() {
        if !targets.contains(&exe) {
            targets.push(exe);
        }
    }
    for exe in targets {
        let old_path = exe.with_extension("old");
        if old_path.exists() {
            let _ = std::fs::remove_file(&old_path);
        }
        let old_exe_path = PathBuf::from(format!("{}.old", exe.display()));
        if old_exe_path.exists() {
            let _ = std::fs::remove_file(&old_exe_path);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn asset_matches_current_arch(lower_name: &str) -> bool {
    let is_arm64_name = lower_name.contains("aarch64") || lower_name.contains("arm64");
    let is_x64_name = lower_name.contains("x86_64")
        || lower_name.contains("amd64")
        || lower_name.contains("x64")
        || lower_name.contains("intel");

    match std::env::consts::ARCH {
        "aarch64" => is_arm64_name && !is_x64_name,
        "x86_64" => !is_arm64_name,
        _ => true,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn select_platform_asset(assets: &[serde_json::Value]) -> Option<(String, String)> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    for asset in assets {
        let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
            continue;
        };
        candidates.push((name.to_string(), url.to_string()));
    }

    #[cfg(target_os = "linux")]
    {
        let running_appimage = std::env::var_os("APPIMAGE")
            .map(|v| !v.is_empty())
            .unwrap_or(false);

        if running_appimage {
            if let Some(found) = candidates.iter().find(|(n, _)| {
                let l = n.to_lowercase();
                l.ends_with(".appimage") && asset_matches_current_arch(&l)
            }) {
                return Some(found.clone());
            }
        }

        if let Some(found) = candidates.iter().find(|(n, _)| {
            let l = n.to_lowercase();
            asset_matches_current_arch(&l)
                && (l.ends_with(".appimage")
                    || (l.contains("linux")
                        && !l.ends_with(".deb")
                        && !l.ends_with(".rpm")
                        && !l.ends_with(".blockmap")
                        && !l.ends_with(".yml")
                        && !l.ends_with(".sha256")
                        && !l.ends_with(".tar.gz")
                        && !l.ends_with(".zip")))
        }) {
            return Some(found.clone());
        }
    }

    // In-app binary self-updates apply to Windows portable `.exe` and Linux `.AppImage`.
    // macOS releases ship as `.dmg`/`.pkg`/`.zip`/`.tar.gz` bundles, and Windows setup /
    // Store APPX / Linux DEB, RPM & Snap packages update via their installers or GitHub Releases.
    #[cfg(target_os = "windows")]
    {
        if let Some(found) = candidates.iter().find(|(n, _)| {
            let l = n.to_lowercase();
            asset_matches_current_arch(&l)
                && l.ends_with(".exe")
                && !l.contains("setup")
                && !l.contains("installer")
        }) {
            return Some(found.clone());
        }
    }

    None
}

// macOS releases ship as `.dmg`/`.pkg`/`.zip`/`.tar.gz` bundles updated via GitHub Releases.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn select_platform_asset(_assets: &[serde_json::Value]) -> Option<(String, String)> {
    None
}

fn find_asset_url_by_name(assets: &[serde_json::Value], exact_name: &str) -> Option<String> {
    assets.iter().find_map(|a| {
        let n = a.get("name").and_then(|v| v.as_str())?;
        if n.eq_ignore_ascii_case(exact_name) {
            a.get("browser_download_url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        } else {
            None
        }
    })
}

async fn fetch_bounded_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch {}: {}", label, e))?;
    if !resp.status().is_success() {
        return Err(format!("Failed to fetch {}: HTTP {}", label, resp.status()));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "{} exceeded {} byte safety limit",
                label, max_bytes
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn parse_release_json(json: &serde_json::Value) -> GithubReleaseInfo {
    let tag_name = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let name = json
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(&tag_name)
        .to_string();
    let body = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let assets_arr = json.get("assets").and_then(|v| v.as_array());
    let selected = assets_arr.and_then(|arr| select_platform_asset(arr));
    let download_asset_name = selected.as_ref().map(|(n, _)| n.clone());
    let download_asset_url = selected.map(|(_, u)| u);
    let checksums_url = assets_arr.and_then(|arr| find_asset_url_by_name(arr, "SHA256SUMS.txt"));
    let checksums_sig_url =
        assets_arr.and_then(|arr| find_asset_url_by_name(arr, "SHA256SUMS.txt.sig"));

    GithubReleaseInfo {
        tag_name,
        name,
        body,
        html_url,
        download_asset_name,
        download_asset_url,
        checksums_url,
        checksums_sig_url,
    }
}

pub async fn fetch_latest_github_release(
    include_prereleases: bool,
) -> Result<GithubReleaseInfo, String> {
    let client = reqwest::Client::builder()
        .user_agent("Udeler-Reborn")
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .map_err(|e| e.to_string())?;

    if include_prereleases {
        let resp = client
            .get("https://api.github.com/repos/M3rcena/Udeler-Reborn/releases?per_page=10")
            .send()
            .await
            .map_err(|e| e.to_string())?;

        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }

        let arr: Vec<serde_json::Value> = resp.json().await.map_err(|e| e.to_string())?;
        let best = arr
            .iter()
            .filter(|r| !r.get("draft").and_then(|v| v.as_bool()).unwrap_or(false))
            .filter_map(|r| {
                let tag = r.get("tag_name").and_then(|v| v.as_str())?;
                let ver = parse_semver_version(tag)?;
                Some((ver, r))
            })
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, r)| parse_release_json(r));

        return best.ok_or_else(|| "No published GitHub releases found".to_string());
    }

    let resp = client
        .get("https://api.github.com/repos/M3rcena/Udeler-Reborn/releases/latest")
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }

    let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(parse_release_json(&json))
}

/// Downloads and applies a cryptographically verified self-update:
/// 1. Refuses downgrades and pre-release upgrades on stable builds (`semver::Version`), unless
///    `allow_prereleases` is enabled via the online-verified Experimental Zone Beta channel.
/// 2. Fails closed when no Ed25519 release public key is embedded.
/// 3. Enforces HTTPS + GitHub release host allowlist across all redirects.
/// 4. Verifies `SHA256SUMS.txt.sig` (Ed25519) before trusting any hash in `SHA256SUMS.txt`.
/// 5. Caps download size at 250 MB and verifies exact SHA-256 in constant time before replacing.
pub async fn download_and_apply_self_update<F>(
    rel: &GithubReleaseInfo,
    allow_prereleases: bool,
    on_progress: F,
) -> Result<(), String>
where
    F: Fn(f32) + Send + Sync,
{
    if !is_newer_release_version_with_channel(
        env!("CARGO_PKG_VERSION"),
        &rel.tag_name,
        allow_prereleases,
    ) {
        return Err(format!(
            "Refusing update to non-newer or pre-release version '{}' (current: v{})",
            rel.tag_name,
            env!("CARGO_PKG_VERSION")
        ));
    }

    // Fail closed: never apply a self-update without an embedded Ed25519 release signing key
    let pubkey_hex = resolve_release_ed25519_pubkey().ok_or_else(|| {
        "Self-update disabled: this binary has no embedded Ed25519 release signing key. Please download updates manually from GitHub Releases.".to_string()
    })?;

    let (asset_name, url) = match (&rel.download_asset_name, &rel.download_asset_url) {
        (Some(n), Some(u)) => (n.as_str(), u.as_str()),
        _ => return Err("Release has no matching binary asset for this platform".into()),
    };
    let checksums_url = rel.checksums_url.as_deref().ok_or_else(|| {
        "Release is missing SHA256SUMS.txt — refusing unverified update".to_string()
    })?;
    let sig_url = rel.checksums_sig_url.as_deref().ok_or_else(|| {
        "Release is missing SHA256SUMS.txt.sig — refusing unsigned update".to_string()
    })?;

    validate_github_release_asset_url(url)?;
    validate_github_release_asset_url(checksums_url)?;
    validate_github_release_asset_url(sig_url)?;

    let lower_url = url.to_lowercase();
    for ext in [".dmg", ".deb", ".rpm", ".zip", ".tar.gz", ".msi", ".pkg"] {
        if lower_url.ends_with(ext) {
            return Err(format!(
                "Package format ({}) requires manual install from release page",
                ext
            ));
        }
    }

    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if let Err(e) = validate_github_release_asset_url(attempt.url().as_str()) {
            return attempt.error(e);
        }
        attempt.follow()
    });
    let client = reqwest::Client::builder()
        .user_agent("Udeler-Reborn")
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| e.to_string())?;

    // Fetch SHA256SUMS.txt + SHA256SUMS.txt.sig and verify Ed25519 signature before touching disk
    let sums_bytes = fetch_bounded_bytes(
        &client,
        checksums_url,
        MAX_CHECKSUMS_FILE_BYTES,
        "SHA256SUMS.txt",
    )
    .await?;
    let sig_bytes = fetch_bounded_bytes(
        &client,
        sig_url,
        MAX_SIGNATURE_FILE_BYTES,
        "SHA256SUMS.txt.sig",
    )
    .await?;
    let sig_b64 = String::from_utf8_lossy(&sig_bytes);
    udeler_core::vault::verify_ed25519_signature(pubkey_hex, &sums_bytes, &sig_b64)?;

    let sums_text = String::from_utf8_lossy(&sums_bytes);
    // Verify the signed `# version=<semver>` line matches `rel.tag_name` and is newer than current
    verify_signed_manifest_version_with_channel(
        env!("CARGO_PKG_VERSION"),
        &rel.tag_name,
        &sums_text,
        allow_prereleases,
    )?;

    let expected_sha256 = parse_sha256sum_for_asset(&sums_text, asset_name).ok_or_else(|| {
        format!(
            "SHA256SUMS.txt did not contain a checksum for '{}' — refusing unverified update",
            asset_name
        )
    })?;

    let current_exe = resolve_self_update_target()?;
    let parent_dir = current_exe
        .parent()
        .ok_or_else(|| "Cannot resolve executable directory".to_string())?;
    let tmp_path = parent_dir.join(".udeler_update_tmp");
    let old_path = PathBuf::from(format!("{}.old", current_exe.display()));

    let mut file = tokio::fs::File::create(&tmp_path).await.map_err(|e| {
        format!(
            "Install location is managed by OS/package manager ({}): {}",
            parent_dir.display(),
            e
        )
    })?;

    let mut resp = client.get(url).send().await.map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })?;
    if !resp.status().is_success() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("Download failed: HTTP {}", resp.status()));
    }

    let total_bytes = resp.content_length().unwrap_or(0);
    if total_bytes > MAX_SELF_UPDATE_BYTES {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "Update binary size ({} bytes) exceeds 250 MB safety cap",
            total_bytes
        ));
    }
    let mut downloaded: u64 = 0;
    let mut hasher = Sha256::new();

    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })? {
        if downloaded.saturating_add(chunk.len() as u64) > MAX_SELF_UPDATE_BYTES {
            let _ = std::fs::remove_file(&tmp_path);
            return Err("Update download exceeded 250 MB safety cap".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            e.to_string()
        })?;
        downloaded += chunk.len() as u64;

        if total_bytes > 0 {
            on_progress((downloaded as f32) / (total_bytes as f32));
        }
    }

    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);

    // Mandatory constant-time SHA-256 verification before renaming over the live executable
    let computed_sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    if !udeler_core::vault::constant_time_eq(computed_sha256.as_bytes(), expected_sha256.as_bytes())
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("SHA-256 checksum mismatch — update binary rejected".into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&tmp_path, perms).map_err(|e| e.to_string())?;
    }

    let _ = std::fs::remove_file(&old_path);
    if let Err(e) = std::fs::rename(&current_exe, &old_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&tmp_path, &current_exe) {
        let _ = std::fs::rename(&old_path, &current_exe);
        return Err(e.to_string());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_self_update_url_and_sha256sums_validation() {
        assert!(validate_github_release_asset_url(
            "https://github.com/M3rcena/Udeler-Reborn/releases/download/v4.1.0/app.AppImage"
        )
        .is_ok());
        assert!(validate_github_release_asset_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        )
        .is_ok());
        assert!(validate_github_release_asset_url("http://github.com/a/b").is_err());
        assert!(validate_github_release_asset_url("https://evil.com/app.exe").is_err());

        let sums = format!(
            "# version=4.1.0\nstray_single_token_line\n{}  Udeler-Reborn-linux-x86_64.AppImage\n{} *./Udeler-Reborn-windows-x86_64-portable.exe\n",
            "a".repeat(64),
            "B".repeat(64)
        );
        assert_eq!(
            parse_sha256sum_for_asset(&sums, "Udeler-Reborn-linux-x86_64.AppImage"),
            Some("a".repeat(64))
        );
        assert_eq!(
            parse_sha256sum_for_asset(&sums, "Udeler-Reborn-windows-x86_64-portable.exe"),
            Some("b".repeat(64))
        );
        assert_eq!(parse_sha256sum_for_asset(&sums, "missing.exe"), None);
    }

    #[test]
    fn test_semver_release_ordering_and_prerelease_handling() {
        assert!(is_newer_release_version("4.0.0", "v4.1.0"));
        assert!(!is_newer_release_version("4.0.0", "v4.1.0-rc.1"));
        assert!(!is_newer_release_version("4.1.0", "v4.1.0-rc.1"));
        assert!(is_newer_release_version("4.1.0-rc.1", "v4.1.0"));
        assert!(!is_newer_release_version("4.1.0", "v4.0.9"));

        // Signed version binding anti-replay checks
        let valid_manifest = format!(
            "# version=4.1.0\n{}  Udeler-Reborn-linux-x86_64.AppImage\n",
            "a".repeat(64)
        );
        assert!(verify_signed_manifest_version("4.0.0", "v4.1.0", &valid_manifest).is_ok());

        // Replay attack: old validly signed v4.0.0 manifest served under forged tag v4.1.0
        let replayed_manifest = format!(
            "# version=4.0.0\n{}  Udeler-Reborn-linux-x86_64.AppImage\n",
            "a".repeat(64)
        );
        assert!(verify_signed_manifest_version("4.0.0", "v4.1.0", &replayed_manifest).is_err());

        // Missing signed version header MUST be rejected
        let unsigned_ver_manifest =
            format!("{}  Udeler-Reborn-linux-x86_64.AppImage\n", "a".repeat(64));
        assert!(verify_signed_manifest_version("4.0.0", "v4.1.0", &unsigned_ver_manifest).is_err());

        // Experimental Beta Update Channel allows opting in to newer pre-releases (still signed)
        assert!(is_newer_release_version_with_channel(
            "4.0.0",
            "v4.1.0-beta.1",
            true
        ));
        assert!(!is_newer_release_version_with_channel(
            "4.0.0",
            "v4.1.0-beta.1",
            false
        ));
        let beta_manifest = format!(
            "# version=4.1.0-beta.1\n{}  Udeler-Reborn-linux-x86_64.AppImage\n",
            "a".repeat(64)
        );
        assert!(verify_signed_manifest_version_with_channel(
            "4.0.0",
            "v4.1.0-beta.1",
            &beta_manifest,
            true
        )
        .is_ok());
        assert!(verify_signed_manifest_version_with_channel(
            "4.0.0",
            "v4.1.0-beta.1",
            &beta_manifest,
            false
        )
        .is_err());
    }
}
