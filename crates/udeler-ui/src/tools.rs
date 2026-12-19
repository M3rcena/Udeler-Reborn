use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;
use udeler_core::settings::AppSettings;

const MAX_DIAGNOSTIC_LINES: usize = 2000;

/// Redacts personally identifying home directory paths (replacing with `~`) and strips
/// query strings / fragments from any `http://` or `https://` URLs so diagnostic exports
/// shared on public issue trackers never leak OS usernames or signed CDN tokens.
pub fn redact_sensitive_text(input: &str) -> String {
    let mut out = input.to_string();

    if let Some(ud) = directories::UserDirs::new() {
        let home = ud.home_dir().to_string_lossy().to_string();
        if !home.is_empty() && home != "/" {
            let trimmed = home.trim_end_matches(['/', '\\']);
            if !trimmed.is_empty() {
                out = out.replace(trimmed, "~");
                let fwd = trimmed.replace('\\', "/");
                if fwd != trimmed {
                    out = out.replace(&fwd, "~");
                }
            }
        }
    }

    // Strip `?query` and `#fragment` from any HTTP/HTTPS URL embedded in the text
    let mut redacted = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(pos) = rest.find("https://").or_else(|| rest.find("http://")) {
        // Pick whichever scheme appears earliest in `rest`
        let pos = match (rest.find("https://"), rest.find("http://")) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => pos,
        };
        redacted.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let url_end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ',' | ';')
            })
            .unwrap_or(after.len());
        let token = &after[..url_end];
        if let Some(qpos) = token.find(['?', '#']) {
            redacted.push_str(&token[..qpos]);
            redacted.push_str("?[redacted]");
        } else {
            redacted.push_str(token);
        }
        rest = &after[url_end..];
    }
    redacted.push_str(rest);
    redacted
}

/// Thread-safe circular buffer capturing `tracing` logs for diagnostic export.
#[derive(Clone)]
pub struct DiagnosticLogBuffer {
    entries: Arc<Mutex<VecDeque<String>>>,
}

impl DiagnosticLogBuffer {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::with_capacity(256))),
        }
    }

    pub fn push(&self, line: String) {
        if let Ok(mut guard) = self.entries.lock() {
            if guard.len() >= MAX_DIAGNOSTIC_LINES {
                guard.pop_front();
            }
            guard.push_back(line);
        }
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.entries
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn format_report(&self, settings: &AppSettings, course_count: usize) -> String {
        let now = chrono::Utc::now().to_rfc3339();
        let mut out = String::new();
        out.push_str("=======================================================\n");
        out.push_str("        UDELER REBORN v4 DIAGNOSTIC LOG REPORT         \n");
        out.push_str("=======================================================\n");
        out.push_str(&format!("Timestamp        : {}\n", now));
        out.push_str(&format!(
            "App Version      : v{}\n",
            env!("CARGO_PKG_VERSION")
        ));
        out.push_str(&format!(
            "Platform / Arch  : {} ({})\n",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        out.push_str(&format!("Loaded Courses   : {}\n", course_count));
        out.push_str(&format!(
            "Download Root    : {}\n",
            redact_sensitive_text(&settings.resolve_effective_download_path().to_string_lossy())
        ));
        out.push_str(&format!("Video Quality    : {}\n", settings.video_quality));
        out.push_str(&format!("Vault Mode       : {}\n", settings.vault_mode));
        out.push_str(&format!(
            "Max Concurrency  : {}\n",
            settings.max_concurrent_downloads
        ));
        out.push_str(&format!(
            "Speed Limit KB/s : {:?}\n",
            settings.speed_limit_kb
        ));
        out.push_str(&format!(
            "Schedule Enabled : {} ({} - {})\n",
            settings.schedule_enabled, settings.schedule_start, settings.schedule_end
        ));
        out.push_str(&format!("Close to Tray    : {}\n", settings.close_to_tray));
        out.push_str(&format!("Profiles Saved   : {}\n", settings.profiles.len()));
        out.push_str(&format!("Volumes Saved    : {}\n", settings.volumes.len()));
        out.push_str("\n================== DIAGNOSTIC TRACE ===================\n\n");

        let lines = self.snapshot();
        if lines.is_empty() {
            out.push_str("No diagnostic log entries recorded in this session.\n");
        } else {
            for line in lines {
                out.push_str(&redact_sensitive_text(&line));
                out.push('\n');
            }
        }
        out
    }
}

struct MessageVisitor {
    message: String,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{:?}", value);
        } else if self.message.is_empty() {
            self.message = format!("{}={:?}", field.name(), value);
        } else {
            self.message
                .push_str(&format!(" {}={:?}", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else if self.message.is_empty() {
            self.message = format!("{}={}", field.name(), value);
        } else {
            self.message
                .push_str(&format!(" {}={}", field.name(), value));
        }
    }
}

pub struct DiagnosticLayer {
    pub buffer: DiagnosticLogBuffer,
}

/// Returns true only for relevant application logs (`udeler*` crates at DEBUG/INFO/WARN/ERROR)
/// or real warnings/errors from dependencies, eliminating noisy TRACE/event-loop spam
/// (such as `calloop`, `winit`, `zbus`, `hyper`, and `rustls`).
pub fn should_log_event(meta: &tracing::Metadata<'_>) -> bool {
    let target = meta.target();
    let level = *meta.level();
    if target.starts_with("udeler") {
        level <= tracing::Level::DEBUG
    } else if target.starts_with("calloop")
        || target.starts_with("winit")
        || target.starts_with("zbus")
        || target.starts_with("smithay")
        || target.starts_with("sctk")
        || target == "log"
    {
        level <= tracing::Level::ERROR
    } else {
        level <= tracing::Level::WARN
    }
}

impl<S: Subscriber> Layer<S> for DiagnosticLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if !should_log_event(meta) {
            return;
        }
        let mut visitor = MessageVisitor {
            message: String::new(),
        };
        event.record(&mut visitor);
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let line = redact_sensitive_text(&format!(
            "[{}] [{:<5}] [{}] {}",
            ts,
            meta.level(),
            meta.target(),
            visitor.message
        ));
        self.buffer.push(line);
    }
}

/// Integrity issue detected by the Library Health Scanner.
#[derive(Debug, Clone)]
pub struct IntegrityIssue {
    pub file_name: String,
    pub course_name: String,
    pub volume_name: String,
    pub path: PathBuf,
    pub issue_reason: String,
    pub issue_tag: String,
    pub is_critical: bool,
    pub size_bytes: u64,
    pub course_id: Option<u64>,
    pub lecture_id: Option<u64>,
}

/// Real-time scan progress emitted during Library Health verification.
#[derive(Debug, Clone)]
pub struct HealthScanProgress {
    pub scanned_files: usize,
    pub total_files: usize,
    pub verified_bytes: u64,
    pub current_file: String,
}

/// Summary report returned after scanning all online storage roots.
#[derive(Debug, Clone, Default)]
pub struct HealthScanReport {
    pub total_files: usize,
    pub verified_files: usize,
    pub baseline_indexed: usize,
    pub verified_bytes: u64,
    pub drives_scanned: usize,
    pub issues: Vec<IntegrityIssue>,
}

fn extract_lecture_id_tag(file_name: &str) -> Option<u64> {
    let start = file_name.rfind("[ID_")?;
    let rest = &file_name[start + 4..];
    let end = rest.find(']')?;
    rest[..end].parse::<u64>().ok()
}

/// Verifies `.udeler` Vault header and V2/V3 chunk framing (catches truncated encrypted files,
/// trailing partial headers, and forged oversized chunk lengths).
fn verify_vault_structure(path: &Path) -> Result<(), &'static str> {
    let mut file = std::fs::File::open(path).map_err(|_| "Unreadable Vault file")?;
    let file_len = file
        .metadata()
        .map_err(|_| "Unreadable Vault metadata")?
        .len();
    let mut header = [0u8; 16];
    if file.read_exact(&mut header).is_err() {
        return Err("Corrupted or truncated Vault header");
    }
    if &header == b"UDELER_VAULT_V3\n" || &header == b"UDELER_VAULT_V2\n" {
        let mut offset: u64 = 16;
        if &header == b"UDELER_VAULT_V3\n" {
            let mut salt = [0u8; 32];
            if file.read_exact(&mut salt).is_err() {
                return Err("Truncated Vault V3 per-file salt");
            }
            offset = 48;
        }
        let max_ct = udeler_downloader::downloader::MAX_VAULT_CHUNK_CT_LEN as u64;
        let mut len_buf = [0u8; 4];
        let mut chunks = 0usize;
        while offset < file_len {
            if file_len - offset < 4 {
                return Err("Truncated Vault chunk length header");
            }
            if file.read_exact(&mut len_buf).is_err() {
                return Err("Corrupted Vault chunk frame");
            }
            let ct_len = u32::from_le_bytes(len_buf) as u64;
            if !(16..=max_ct).contains(&ct_len) {
                return Err("Corrupted Vault chunk length");
            }
            let Some(next_offset) = offset.checked_add(4 + 12 + ct_len) else {
                return Err("Vault chunk offset overflow");
            };
            if next_offset > file_len {
                return Err("Truncated Vault encrypted chunk");
            }
            use std::io::Seek;
            if file.seek(std::io::SeekFrom::Start(next_offset)).is_err() {
                return Err("Unreadable Vault payload");
            }
            offset = next_offset;
            chunks += 1;
        }
        if chunks == 0 {
            return Err("Empty Vault container");
        }
        Ok(())
    } else if &header == b"UDELER_VAULT_V1\n" {
        Ok(())
    } else {
        Err("Invalid Vault header signature")
    }
}

struct DiscoveredFile {
    volume_name: String,
    root: PathBuf,
    course_name: String,
    path: PathBuf,
    is_staging: bool,
}

fn collect_files_recursive(
    dir: &Path,
    volume_name: &str,
    root: &Path,
    course_name: &str,
    is_staging: bool,
    out: &mut Vec<DiscoveredFile>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, volume_name, root, course_name, is_staging, out);
        } else if path.is_file() {
            let fname = entry.file_name().to_string_lossy().to_string();
            // Skip manifest/metadata dotfiles
            if fname.starts_with(".udeler-manifest") {
                continue;
            }
            out.push(DiscoveredFile {
                volume_name: volume_name.to_string(),
                root: root.to_path_buf(),
                course_name: course_name.to_string(),
                path,
                is_staging,
            });
        }
    }
}

/// Scans all online storage roots with streaming SHA-256 manifest verification,
/// Vault chunk framing checks, and live progress notifications.
pub fn scan_library_health_all_with_progress<F>(
    roots: &[(String, PathBuf)],
    mut on_progress: F,
) -> HealthScanReport
where
    F: FnMut(HealthScanProgress),
{
    let mut discovered = Vec::new();
    let mut manifests: std::collections::HashMap<
        PathBuf,
        udeler_core::manifest::IntegrityManifest,
    > = std::collections::HashMap::new();
    let mut new_baselines: std::collections::HashMap<
        PathBuf,
        Vec<(String, udeler_core::manifest::ManifestEntry)>,
    > = std::collections::HashMap::new();
    let mut drives_scanned = 0usize;

    for (vol_name, root) in roots {
        if !root.is_dir() {
            continue;
        }
        drives_scanned += 1;
        manifests.insert(
            root.clone(),
            udeler_core::manifest::IntegrityManifest::load(root),
        );

        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name == ".blobs" {
                    collect_files_recursive(
                        &path,
                        vol_name,
                        root,
                        "Staging Cache (.blobs)",
                        true,
                        &mut discovered,
                    );
                } else if !name.starts_with('.') {
                    collect_files_recursive(&path, vol_name, root, &name, false, &mut discovered);
                }
            }
        }
    }

    let total_files = discovered.len();
    let mut issues = Vec::new();
    let mut verified_files = 0usize;
    let mut baseline_indexed = 0usize;
    let mut verified_bytes = 0u64;

    for (idx, item) in discovered.iter().enumerate() {
        let file_name = item
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        on_progress(HealthScanProgress {
            scanned_files: idx + 1,
            total_files,
            verified_bytes,
            current_file: format!("{} / {}", item.course_name, file_name),
        });

        let Ok(meta) = std::fs::metadata(&item.path) else {
            continue;
        };
        let size = meta.len();
        let lecture_id = extract_lecture_id_tag(&file_name);
        let rel_key = udeler_core::manifest::normalize_rel_path(&item.root, &item.path);
        let manifest_entry = rel_key
            .as_ref()
            .and_then(|k| manifests.get(&item.root).and_then(|m| m.files.get(k)));
        let course_id = manifest_entry.and_then(|e| e.course_id);
        let effective_lecture_id = manifest_entry.and_then(|e| e.lecture_id).or(lecture_id);

        // 1. Incomplete partial downloads
        if file_name.ends_with(".part") || file_name.ends_with(".tmp") {
            issues.push(IntegrityIssue {
                file_name,
                course_name: item.course_name.clone(),
                volume_name: item.volume_name.clone(),
                path: item.path.clone(),
                issue_reason: "Incomplete partial download fragment".to_string(),
                issue_tag: "INCOMPLETE".to_string(),
                is_critical: false,
                size_bytes: size,
                course_id,
                lecture_id: effective_lecture_id,
            });
            continue;
        }

        // 2. Zero-byte empty file
        if size == 0 {
            issues.push(IntegrityIssue {
                file_name,
                course_name: item.course_name.clone(),
                volume_name: item.volume_name.clone(),
                path: item.path.clone(),
                issue_reason: "Zero-byte empty file on disk".to_string(),
                issue_tag: "EMPTY FILE".to_string(),
                is_critical: true,
                size_bytes: 0,
                course_id,
                lecture_id: effective_lecture_id,
            });
            continue;
        }

        // 3. Vault container header & chunk framing verification
        if file_name.ends_with(".udeler") {
            if let Err(reason) = verify_vault_structure(&item.path) {
                issues.push(IntegrityIssue {
                    file_name,
                    course_name: item.course_name.clone(),
                    volume_name: item.volume_name.clone(),
                    path: item.path.clone(),
                    issue_reason: reason.to_string(),
                    issue_tag: "VAULT CORRUPT".to_string(),
                    is_critical: true,
                    size_bytes: size,
                    course_id,
                    lecture_id: effective_lecture_id,
                });
                continue;
            }
        }

        // 4. DRM / HLS manifest accidentally saved as .mp4
        if file_name.to_lowercase().ends_with(".mp4") && size < 24 * 1024 {
            let mut prefix = [0u8; 64];
            if let Ok(mut f) = std::fs::File::open(&item.path) {
                if let Ok(n) = f.read(&mut prefix) {
                    let head = String::from_utf8_lossy(&prefix[..n]).to_lowercase();
                    if head.contains("<mpd") || head.contains("<?xml") || head.contains("#extm3u") {
                        issues.push(IntegrityIssue {
                            file_name,
                            course_name: item.course_name.clone(),
                            volume_name: item.volume_name.clone(),
                            path: item.path.clone(),
                            issue_reason: "DRM/HLS XML manifest saved instead of MP4".to_string(),
                            issue_tag: "DRM MANIFEST".to_string(),
                            is_critical: true,
                            size_bytes: size,
                            course_id,
                            lecture_id: effective_lecture_id,
                        });
                        continue;
                    }
                }
            }
        }

        // 5. Cryptographic SHA-256 & byte-length verification against .udeler-manifest.json
        if !item.is_staging {
            if let Some(expected) = manifest_entry {
                if size != expected.size {
                    issues.push(IntegrityIssue {
                        file_name,
                        course_name: item.course_name.clone(),
                        volume_name: item.volume_name.clone(),
                        path: item.path.clone(),
                        issue_reason: format!(
                            "Expected {} bytes in manifest, found {} bytes (truncated or altered)",
                            expected.size, size
                        ),
                        issue_tag: "SIZE MISMATCH".to_string(),
                        is_critical: true,
                        size_bytes: size,
                        course_id,
                        lecture_id: effective_lecture_id,
                    });
                    continue;
                }

                match udeler_core::manifest::compute_file_sha256(&item.path) {
                    Ok((hashed_bytes, actual_sha)) => {
                        verified_bytes += hashed_bytes;
                        if actual_sha != expected.sha256 {
                            issues.push(IntegrityIssue {
                                file_name,
                                course_name: item.course_name.clone(),
                                volume_name: item.volume_name.clone(),
                                path: item.path.clone(),
                                issue_reason:
                                    "SHA-256 checksum mismatch (bit-rot or file corruption)"
                                        .to_string(),
                                issue_tag: "HASH MISMATCH".to_string(),
                                is_critical: true,
                                size_bytes: size,
                                course_id,
                                lecture_id: effective_lecture_id,
                            });
                            continue;
                        }
                        verified_files += 1;
                    }
                    Err(_) => {
                        issues.push(IntegrityIssue {
                            file_name,
                            course_name: item.course_name.clone(),
                            volume_name: item.volume_name.clone(),
                            path: item.path.clone(),
                            issue_reason: "File unreadable during SHA-256 verification".to_string(),
                            issue_tag: "READ ERROR".to_string(),
                            is_critical: true,
                            size_bytes: size,
                            course_id,
                            lecture_id: effective_lecture_id,
                        });
                        continue;
                    }
                }
            } else if let Some(rel) = rel_key {
                // Legacy file not yet in manifest: hash & baseline it so future scans detect bit-rot
                if let Ok((hashed_bytes, actual_sha)) =
                    udeler_core::manifest::compute_file_sha256(&item.path)
                {
                    verified_bytes += hashed_bytes;
                    verified_files += 1;
                    baseline_indexed += 1;
                    new_baselines.entry(item.root.clone()).or_default().push((
                        rel,
                        udeler_core::manifest::ManifestEntry {
                            course_id: None,
                            lecture_id,
                            size: hashed_bytes,
                            sha256: actual_sha,
                            is_vault: file_name.ends_with(".udeler"),
                        },
                    ));
                }
            }
        }
    }

    // Persist newly baselined files into each drive's .udeler-manifest.json
    for (root, additions) in new_baselines {
        let _ = udeler_core::manifest::merge_manifest_entries(&root, additions);
    }

    HealthScanReport {
        total_files,
        verified_files,
        baseline_indexed,
        verified_bytes,
        drives_scanned,
        issues,
    }
}

/// Scans the download library (and `.blobs` staging folder) for corrupted, empty, or partial files.
#[cfg(test)]
pub fn scan_library_health(download_root: &Path) -> Vec<IntegrityIssue> {
    let roots = vec![("Default".to_string(), download_root.to_path_buf())];
    scan_library_health_all_with_progress(&roots, |_| {}).issues
}

/// Scans all storage roots (default + online external drives) for integrity issues.
pub fn scan_library_health_all(roots: &[(String, PathBuf)]) -> Vec<IntegrityIssue> {
    scan_library_health_all_with_progress(roots, |_| {}).issues
}

/// Summary of reclaimable cache and temporary staging storage.
#[derive(Debug, Clone, Default)]
pub struct StorageGcStats {
    pub staging_bytes: u64,
    pub cache_bytes: u64,
    pub temp_files_count: usize,
}

fn dir_size_and_count(dir: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let (c, b) = dir_size_and_count(&p);
                count += c;
                bytes += b;
            } else if let Ok(m) = entry.metadata() {
                count += 1;
                bytes += m.len();
            }
        }
    }
    (count, bytes)
}

pub fn playback_cache_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.cache_dir().join("udeler").join("playback"))
}

pub fn compute_gc_stats(download_root: &Path) -> StorageGcStats {
    let mut stats = StorageGcStats::default();
    let blobs_dir = download_root.join(".blobs");
    if blobs_dir.is_dir() {
        let (c, b) = dir_size_and_count(&blobs_dir);
        stats.temp_files_count += c;
        stats.staging_bytes += b;
    }
    if let Some(cache_dir) = playback_cache_dir() {
        if cache_dir.is_dir() {
            let (c, b) = dir_size_and_count(&cache_dir);
            stats.temp_files_count += c;
            stats.cache_bytes += b;
        }
    }
    stats
}

/// Returns `true` if `path` is a dangerous top-level directory (filesystem/drive root, user
/// home directory, Desktop, Documents, or Downloads) that must never be recursively wiped.
pub fn is_dangerous_storage_root(path: &Path) -> bool {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if canon.parent().is_none() {
        return true;
    }
    if let Some(ud) = directories::UserDirs::new() {
        let checks = [
            Some(ud.home_dir()),
            ud.desktop_dir(),
            ud.document_dir(),
            ud.download_dir(),
            ud.video_dir(),
            ud.picture_dir(),
        ];
        for c in checks.into_iter().flatten() {
            let c_canon = std::fs::canonicalize(c).unwrap_or_else(|_| c.to_path_buf());
            if canon == c_canon {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when `path` carries an unambiguous Udeler marker (`[ID_<digits>]`, `.udeler`,
/// or `.quiz.html`) so cleanup/deletion never removes unrelated user files in a shared folder.
pub fn is_udeler_managed_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".udeler")
        || lower.ends_with(".quiz.html")
        || extract_lecture_id_tag(name).is_some()
}

/// Removes all decrypted external playback staging files under `~/.cache/udeler/playback`.
pub fn cleanup_playback_cache() {
    if let Some(cache_dir) = playback_cache_dir() {
        if cache_dir.is_dir() {
            let _ = std::fs::remove_dir_all(&cache_dir);
        }
    }
}

/// Creates a private (`0700` on Unix), randomly named per-session directory for temporary
/// external player decryption so decrypted files never collide across courses or leak to
/// other local users.
pub fn create_private_playback_session_dir() -> std::io::Result<PathBuf> {
    let base =
        playback_cache_dir().unwrap_or_else(|| std::env::temp_dir().join("udeler_playback_cache"));
    std::fs::create_dir_all(&base)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
    }

    let rand_id = u64::from_le_bytes(udeler_core::vault::Vault::random_bytes::<8>());
    let session_dir = base.join(format!("session_{}_{:016x}", std::process::id(), rand_id));
    std::fs::create_dir_all(&session_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(session_dir)
}

/// Cleans `.blobs` partial staging files and Udeler's decrypted playback cache without
/// touching unrelated user directories inside `download_root`.
pub fn run_garbage_collector(download_root: &Path) -> (usize, u64) {
    let mut removed_files = 0usize;
    let mut reclaimed_bytes = 0u64;

    let blobs_dir = download_root.join(".blobs");
    if blobs_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&blobs_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    if std::fs::remove_file(&p).is_ok() {
                        removed_files += 1;
                        reclaimed_bytes += size;
                    }
                }
            }
        }
    }

    if let Some(cache_dir) = playback_cache_dir() {
        if cache_dir.is_dir() {
            let (c, b) = dir_size_and_count(&cache_dir);
            if std::fs::remove_dir_all(&cache_dir).is_ok() {
                removed_files += c;
                reclaimed_bytes += b;
            }
        }
    }

    (removed_files, reclaimed_bytes)
}

/// Returns the default download root plus every online registered external storage volume,
/// deduplicated by path.
pub fn collect_all_storage_roots(settings: &AppSettings) -> Vec<(String, PathBuf)> {
    let mut roots: Vec<(String, PathBuf)> = Vec::new();
    let default_root = settings.resolve_effective_download_path();
    roots.push(("Default".to_string(), default_root.clone()));

    for vol in &settings.volumes {
        if vol.is_online() && !roots.iter().any(|(_, p)| p == &vol.root_path) {
            roots.push((vol.name.clone(), vol.root_path.clone()));
        }
    }
    roots
}

/// Computes the SHA-256 digest and byte size of a file on disk.
fn sha256_file(path: &Path) -> Result<([u8; 32], u64), String> {
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut reader = BufReader::with_capacity(1024 * 1024, f);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((digest, total))
}

/// Returns `true` when `candidate` is NOT a symlink and resolves strictly inside `root`
/// (i.e. inside `root`, and never equal to `root` itself).
pub fn is_strictly_inside_root(root: &Path, candidate: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(candidate) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let Ok(canon_cand) = std::fs::canonicalize(candidate) else {
        return false;
    };
    canon_cand != canon_root && canon_cand.starts_with(&canon_root)
}

/// Finds the registered storage root that strictly contains `candidate` (rejecting symlinks
/// and paths outside all registered storage roots).
pub fn find_containing_root(candidate: &Path, roots: &[(String, PathBuf)]) -> Option<PathBuf> {
    for (_, root) in roots {
        if is_strictly_inside_root(root, candidate) {
            return Some(root.clone());
        }
    }
    None
}

/// Safely quarantines a hash- or size-mismatched file into `<root>/.udeler-quarantine/`
/// instead of permanently deleting a video that the user may have intentionally edited or re-muxed.
pub fn quarantine_file(root: &Path, file_path: &Path) -> Result<PathBuf, String> {
    if !is_strictly_inside_root(root, file_path) {
        return Err("Refusing to quarantine file outside registered storage root".to_string());
    }
    let quarantine_dir = root.join(".udeler-quarantine");
    std::fs::create_dir_all(&quarantine_dir).map_err(|e| e.to_string())?;
    let fname = file_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "quarantined_file".to_string());
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let rand_id = u32::from_le_bytes(udeler_core::vault::Vault::random_bytes::<4>());
    let dst = quarantine_dir.join(format!("{}_{:08x}_{}", ts, rand_id, fname));
    move_file_verified(file_path, &dst)?;
    Ok(dst)
}

/// Resolves a possibly-nonexistent path by canonicalizing its deepest existing ancestor
/// and appending the remaining path components, for safe containment checks.
fn resolve_canonical_like(path: &Path) -> Result<PathBuf, String> {
    if path.exists() {
        return std::fs::canonicalize(path).map_err(|e| e.to_string());
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return Err("Path has no existing ancestor".to_string());
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Err("Path has no existing parent".to_string());
        };
        cur = parent;
    }
    let mut base = std::fs::canonicalize(cur).map_err(|e| e.to_string())?;
    for comp in tail.into_iter().rev() {
        base.push(comp);
    }
    Ok(base)
}

/// Moves a single file safely with zero corruption and zero silent overwrites:
/// 1. Refuses symlink sources and refuses to overwrite any existing destination file.
/// 2. Attempts atomic `rename` (same filesystem).
/// 3. Across drives: streams to a private `.tmp` file (`create_new`, `0o600` on Unix), flushes
///    & `sync_all()`s to disk, re-reads and verifies exact SHA-256 hash & byte length against the
///    source, re-checks `!dst.exists()`, atomically renames `.tmp` -> `dst`, and ONLY deletes
///    `src` after verification succeeds.
pub fn move_file_verified(src: &Path, dst: &Path) -> Result<(), String> {
    if src == dst {
        return Ok(());
    }
    let src_meta =
        std::fs::symlink_metadata(src).map_err(|e| format!("Source stat failed: {}", e))?;
    if src_meta.file_type().is_symlink() || !src_meta.file_type().is_file() {
        return Err("Refusing to move symlink or non-regular file".to_string());
    }
    // Never silently overwrite an existing file or symlink at `dst`
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(format!(
            "Destination already exists; refusing to overwrite: {}",
            dst.display()
        ));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    // Fast path: atomic same-filesystem rename (re-checked not to overwrite)
    if std::fs::symlink_metadata(dst).is_err() && std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }

    // Cross-drive verified copy -> sync -> SHA-256 verify -> atomic rename -> remove source
    let rand_id = u64::from_le_bytes(udeler_core::vault::Vault::random_bytes::<8>());
    let tmp_dst = PathBuf::from(format!(
        "{}.{}.{}.udeler_moving.tmp",
        dst.display(),
        std::process::id(),
        rand_id
    ));

    let src_file = std::fs::File::open(src).map_err(|e| format!("Open source failed: {}", e))?;
    let mut reader = BufReader::with_capacity(1024 * 1024, src_file);

    let mut dst_opts = std::fs::OpenOptions::new();
    dst_opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        dst_opts.mode(0o600);
    }
    let dst_file = dst_opts
        .open(&tmp_dst)
        .map_err(|e| format!("Create destination temp failed: {}", e))?;
    let mut writer = BufWriter::with_capacity(1024 * 1024, dst_file);

    let mut src_hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut src_len = 0u64;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(writer);
                let _ = std::fs::remove_file(&tmp_dst);
                return Err(format!("Read error during move: {}", e));
            }
        };
        src_hasher.update(&buf[..n]);
        src_len += n as u64;
        if let Err(e) = writer.write_all(&buf[..n]) {
            drop(writer);
            let _ = std::fs::remove_file(&tmp_dst);
            return Err(format!("Write error during move: {}", e));
        }
    }

    if let Err(e) = writer.flush() {
        drop(writer);
        let _ = std::fs::remove_file(&tmp_dst);
        return Err(format!("Flush failed: {}", e));
    }
    let inner_file = writer
        .into_inner()
        .map_err(|e| format!("Buffer flush failed: {}", e))?;
    if let Err(e) = inner_file.sync_all() {
        drop(inner_file);
        let _ = std::fs::remove_file(&tmp_dst);
        return Err(format!("Disk sync failed: {}", e));
    }
    drop(inner_file);
    drop(reader);

    let src_hash: [u8; 32] = src_hasher.finalize().into();
    let (dst_hash, dst_len) = match sha256_file(&tmp_dst) {
        Ok(res) => res,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_dst);
            return Err(format!("Post-copy verification read failed: {}", e));
        }
    };

    if src_len != dst_len || src_hash != dst_hash {
        let _ = std::fs::remove_file(&tmp_dst);
        return Err(format!(
            "Integrity mismatch during move (src {} bytes != dst {} bytes); source preserved.",
            src_len, dst_len
        ));
    }

    if std::fs::symlink_metadata(dst).is_ok() {
        let _ = std::fs::remove_file(&tmp_dst);
        return Err(format!(
            "Destination appeared during move; refusing to overwrite: {}",
            dst.display()
        ));
    }

    if let Err(e) = std::fs::rename(&tmp_dst, dst) {
        let _ = std::fs::remove_file(&tmp_dst);
        return Err(format!("Finalize rename failed: {}", e));
    }

    let _ = std::fs::remove_file(src);
    Ok(())
}

/// Moves all files and subdirectories from `src` to `dst` using SHA-256 verified cross-drive moves.
/// Refuses symlink traversal and refuses moving a directory into itself or any of its subfolders.
pub fn move_directory_contents(src: &Path, dst: &Path) -> Result<usize, String> {
    if src == dst {
        return Ok(0);
    }
    let src_meta =
        std::fs::symlink_metadata(src).map_err(|_| "Source folder does not exist".to_string())?;
    if src_meta.file_type().is_symlink() || !src_meta.file_type().is_dir() {
        return Err("Source must be a real directory (not a symlink)".to_string());
    }

    let canon_src = std::fs::canonicalize(src).map_err(|e| e.to_string())?;
    let resolved_dst = resolve_canonical_like(dst)?;
    if resolved_dst == canon_src {
        return Ok(0);
    }
    if resolved_dst.starts_with(&canon_src) {
        return Err("Cannot move a folder into a subfolder of itself".to_string());
    }

    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;

    let mut moved_count = 0usize;
    let entries = std::fs::read_dir(src).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks during recursive directory moves
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ft.is_dir() {
            if std::fs::symlink_metadata(&to).is_err() && std::fs::rename(&from, &to).is_ok() {
                moved_count += 1;
            } else {
                moved_count += move_directory_contents(&from, &to)?;
                let _ = std::fs::remove_dir(&from);
            }
        } else if ft.is_file() {
            move_file_verified(&from, &to)?;
            moved_count += 1;
        }
    }
    Ok(moved_count)
}

/// Reveals a downloaded file in the native OS file manager.
pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // Pass `/select,` and the explicitly quoted path via `raw_arg` so paths containing
        // commas, spaces, or special shell characters are never misparsed by explorer.exe.
        let safe_path = path.to_string_lossy().replace('"', "");
        let _ = std::process::Command::new("explorer")
            .raw_arg("/select,")
            .raw_arg(format!("\"{}\"", safe_path))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // Try freedesktop FileManager1 ShowItems over D-Bus so Nautilus, Dolphin, Nemo,
        // Thunar, and PCManFM highlight the exact file on both Wayland and X11.
        if path.is_file() {
            if let Ok(canon) = std::fs::canonicalize(path) {
                let encoded: String = canon
                    .to_string_lossy()
                    .bytes()
                    .map(|b| match b {
                        b'A'..=b'Z'
                        | b'a'..=b'z'
                        | b'0'..=b'9'
                        | b'-'
                        | b'_'
                        | b'.'
                        | b'~'
                        | b'/' => (b as char).to_string(),
                        _ => format!("%{:02X}", b),
                    })
                    .collect();
                let file_uri = format!("file://{}", encoded);
                let dbus_ok = std::process::Command::new("dbus-send")
                    .args([
                        "--session",
                        "--dest=org.freedesktop.FileManager1",
                        "--type=method_call",
                        "/org/freedesktop/FileManager1",
                        "org.freedesktop.FileManager1.ShowItems",
                        &format!("array:string:{}", file_uri),
                        "string:",
                    ])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if dbus_ok {
                    return;
                }
            }
        }
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let _ = open::that(target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_library_health_scanner_and_gc() {
        let dir = std::env::temp_dir().join("udeler_health_gc_test");
        let _ = std::fs::remove_dir_all(&dir);
        let course_dir = dir.join("Rust Course").join("Chapter 1");
        let blobs_dir = dir.join(".blobs");
        std::fs::create_dir_all(&course_dir).unwrap();
        std::fs::create_dir_all(&blobs_dir).unwrap();

        // Valid mp4 (non-XML)
        std::fs::write(course_dir.join("01 - Valid [ID_1].mp4"), vec![0u8; 32_000]).unwrap();
        // Zero-byte file
        std::fs::write(course_dir.join("02 - Empty [ID_2].mp4"), b"").unwrap();
        // Corrupted vault file
        std::fs::write(
            course_dir.join("03 - BadVault [ID_3].mp4.udeler"),
            b"BADHEADER",
        )
        .unwrap();
        // DRM XML manifest saved as .mp4
        std::fs::write(
            course_dir.join("04 - Manifest [ID_4].mp4"),
            b"<?xml version=\"1.0\"?><MPD></MPD>",
        )
        .unwrap();
        // Orphaned .part in .blobs
        std::fs::write(blobs_dir.join("temp_99.mp4.part"), b"partialdata").unwrap();

        let issues = scan_library_health(&dir);
        assert_eq!(issues.len(), 4);

        // Verify SHA-256 bit-rot detection: valid file was baselined on first scan; corrupt 1 byte
        let valid_path = course_dir.join("01 - Valid [ID_1].mp4");
        let mut tampered = std::fs::read(&valid_path).unwrap();
        tampered[100] ^= 0xFF;
        std::fs::write(&valid_path, &tampered).unwrap();

        let issues_after_rot = scan_library_health(&dir);
        assert_eq!(issues_after_rot.len(), 5);
        assert!(issues_after_rot
            .iter()
            .any(|i| i.issue_tag == "HASH MISMATCH"));

        let (removed, bytes) = run_garbage_collector(&dir);
        assert!(removed >= 1);
        assert!(bytes >= 11);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_move_directory_contents() {
        let src = std::env::temp_dir().join("udeler_move_src_test");
        let dst = std::env::temp_dir().join("udeler_move_dst_test");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
        std::fs::create_dir_all(src.join("CourseA")).unwrap();
        std::fs::write(src.join("CourseA").join("lesson.mp4"), b"hello").unwrap();

        let moved = move_directory_contents(&src, &dst).unwrap();
        assert!(moved >= 1);
        assert!(dst.join("CourseA").join("lesson.mp4").exists());

        // Verify SHA-256 move_file_verified directly
        let f_src = dir_temp_file("udeler_sha_src.bin");
        let f_dst = dir_temp_file("udeler_sha_dst.bin");
        let payload: Vec<u8> = (0..128_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&f_src, &payload).unwrap();
        move_file_verified(&f_src, &f_dst).unwrap();
        assert!(!f_src.exists());
        assert_eq!(std::fs::read(&f_dst).unwrap(), payload);
        let _ = std::fs::remove_file(&f_dst);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    fn dir_temp_file(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn test_move_safety_no_overwrite_and_no_subfolder_recursion() {
        let base =
            std::env::temp_dir().join(format!("udeler_move_safety_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let a = src.join("a.mp4");
        let b = src.join("b.mp4");
        std::fs::write(&a, b"alpha").unwrap();
        std::fs::write(&b, b"beta").unwrap();

        // move_file_verified MUST refuse to overwrite existing destination
        assert!(move_file_verified(&a, &b).is_err());
        assert_eq!(std::fs::read(&a).unwrap(), b"alpha");
        assert_eq!(std::fs::read(&b).unwrap(), b"beta");

        // move_directory_contents MUST refuse moving into a subfolder of itself
        let nested = src.join("nested_sub");
        assert!(move_directory_contents(&src, &nested).is_err());

        // Quarantine moves file safely inside .udeler-quarantine and rejects outside-root paths
        let q = quarantine_file(&base, &a).unwrap();
        assert!(q.exists());
        assert!(!a.exists());
        assert!(q.starts_with(base.join(".udeler-quarantine")));
        assert!(!is_strictly_inside_root(&base, &base));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_redact_sensitive_text_masks_home_dir_and_url_queries() {
        let raw =
            "Fetching https://mp4-c.udemycdn.com/vid.mp4?Expires=999&Signature=SECRET_SIG done";
        let out = redact_sensitive_text(raw);
        assert!(!out.contains("SECRET_SIG"));
        assert!(out.contains("https://mp4-c.udemycdn.com/vid.mp4?[redacted]"));

        if let Some(ud) = directories::UserDirs::new() {
            let home_sample = format!(
                "Download Root: {}/Downloads/Udeler",
                ud.home_dir().display()
            );
            let redacted = redact_sensitive_text(&home_sample);
            assert!(redacted.contains("~/Downloads/Udeler"));
        }
    }
}
