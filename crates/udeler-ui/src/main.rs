#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod discord;
mod experimental_tools;
mod instance;
mod platform_progress;
mod player;
mod tools;
mod tray;
mod updater;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex as TokioMutex;
use tracing::info;
use tracing_subscriber::prelude::*;
use udeler_auth_webview::login::{AuthService, LoginError};
use udeler_core::api::UdemyClient;
use udeler_core::auth::AuthCredentials;
use udeler_core::experimental::{
    ExperimentalClient, ExperimentalError, ExperimentalGate, ExperimentalProvider,
    ExperimentalStatus, FALLBACK_TERMS_TEXT, FALLBACK_TERMS_TITLE,
};
use udeler_core::i18n::I18nManager;
use udeler_core::models::UdemyCourse;
use udeler_core::settings::{
    AppSettings, CourseNote, DownloadStorageMode, SavedProfile, StorageVolume, WatchProgress,
};
use udeler_core::vault::Vault;
use udeler_downloader::downloader::DownloadItemRequest;
use udeler_downloader::queue::{DownloadQueueManager, QueueStatus};
use udeler_downloader::throttle::BandwidthLimiter;

fn compute_initials(name: &str) -> String {
    let parts: Vec<&str> = name.split_whitespace().collect();
    if parts.len() >= 2 {
        let f = parts[0].chars().next().unwrap_or('U');
        let l = parts[1].chars().next().unwrap_or('L');
        format!("{}{}", f, l).to_uppercase()
    } else {
        name.chars().take(2).collect::<String>().to_uppercase()
    }
}

fn to_profile_items(profiles: &[SavedProfile]) -> Vec<ProfileItem> {
    profiles
        .iter()
        .map(|p| ProfileItem {
            id: p.id.as_str().into(),
            name: p.name.as_str().into(),
            initials: compute_initials(&p.name).into(),
            subdomain: p.subdomain.as_deref().unwrap_or("").into(),
            is_business: p.subdomain.is_some(),
            avatar: slint::Image::default(),
            has_avatar: false,
            color_index: p.color_index as i32,
        })
        .collect()
}

const MAX_IMAGE_CACHE_BYTES: usize = 5 * 1024 * 1024; // 5 MB max avatar / thumbnail

/// Validates that a cache filename identifier contains only `[A-Za-z0-9_-]` (1..=64 chars)
/// so a tampered `settings.json` profile `id` (e.g. `../../evil`) can never escape the cache dir.
fn is_safe_cache_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Detects real image format from magic headers (JPEG, PNG, GIF, WebP) so arbitrary HTML/text/
/// executables are rejected AND the cached file always receives the exact matching extension.
fn detect_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

fn find_cached_image_path(cache_dir: &std::path::Path, stem: &str) -> Option<PathBuf> {
    for ext in ["jpg", "png", "webp", "gif"] {
        let p = cache_dir.join(format!("{}.{}", stem, ext));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn build_safe_image_client() -> reqwest::Client {
    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("Too many image redirects");
        }
        if udeler_downloader::downloader::validate_download_url(attempt.url().as_str()).is_err() {
            return attempt.error("Blocked unsafe image redirect");
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(redirect_policy)
        .build()
        .unwrap_or_default()
}

/// Fetches a remote image over validated HTTPS (blocking SSRF/HTTP), checks `Content-Type: image/*`,
/// caps size to 5 MB via chunked streaming, validates image magic bytes, and writes atomically.
async fn fetch_validated_image_to_cache(
    client: &reqwest::Client,
    url: &str,
    cache_dir: &std::path::Path,
    stem: &str,
) -> Option<PathBuf> {
    if !is_safe_cache_id(stem) {
        return None;
    }
    if udeler_downloader::downloader::validate_download_url(url).is_err() {
        return None;
    }
    let mut resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let ct_ok = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.trim().to_ascii_lowercase().starts_with("image/"));
    if !ct_ok {
        return None;
    }
    if resp
        .content_length()
        .is_some_and(|l| l > MAX_IMAGE_CACHE_BYTES as u64)
    {
        return None;
    }

    let mut data = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if data.len().saturating_add(chunk.len()) > MAX_IMAGE_CACHE_BYTES {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    let ext = detect_image_extension(&data)?;
    let dest_path = cache_dir.join(format!("{}.{}", stem, ext));

    let rand_id = u64::from_le_bytes(udeler_core::vault::Vault::random_bytes::<8>());
    let tmp_path = cache_dir.join(format!("{}.{}.{}.tmp", stem, std::process::id(), rand_id));
    if tokio::fs::write(&tmp_path, &data).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return None;
    }
    if tokio::fs::rename(&tmp_path, &dest_path).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return None;
    }
    Some(dest_path)
}

fn spawn_avatar_loader(weak_window: slint::Weak<MainWindow>, profiles: Vec<SavedProfile>) {
    tokio::spawn(async move {
        let cache_dir = directories::BaseDirs::new()
            .map(|b| b.cache_dir().to_path_buf())
            .unwrap_or_else(std::env::temp_dir)
            .join("udeler")
            .join("avatars");
        let _ = tokio::fs::create_dir_all(&cache_dir).await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700));
        }

        let client = build_safe_image_client();

        for prof in profiles {
            if !is_safe_cache_id(&prof.id) {
                continue;
            }
            let Some(avatar_url) = prof.avatar_url else {
                continue;
            };
            if avatar_url.trim().is_empty() || avatar_url.contains("anonymous") {
                continue;
            }

            let file_path = match find_cached_image_path(&cache_dir, &prof.id) {
                Some(p) => Some(p),
                None => {
                    fetch_validated_image_to_cache(&client, &avatar_url, &cache_dir, &prof.id).await
                }
            };

            if let Some(target_path) = file_path {
                let weak = weak_window.clone();
                let prof_id = prof.id.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        match slint::Image::load_from_path(&target_path) {
                            Ok(loaded_img) => {
                                let model = ui.get_profiles();
                                for i in 0..model.row_count() {
                                    if let Some(mut item) = model.row_data(i) {
                                        if item.id.as_str() == prof_id {
                                            item.avatar = loaded_img;
                                            item.has_avatar = true;
                                            model.set_row_data(i, item);
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                // Remove invalid/undecodable cached file
                                let _ = std::fs::remove_file(&target_path);
                            }
                        }
                    }
                });
            }
        }
    });
}

fn format_bytes(bytes: u64) -> String {
    const GB: f64 = 1_073_741_824.0;
    const MB: f64 = 1_048_576.0;
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn dir_stats_recursive(path: &std::path::Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.ends_with(".part") || name.ends_with(".tmp") {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                let (sub_f, sub_b) = dir_stats_recursive(&p);
                files += sub_f;
                bytes += sub_b;
            } else if let Ok(meta) = entry.metadata() {
                files += 1;
                bytes += meta.len();
            }
        }
    }
    (files, bytes)
}

fn scan_offline_course_chapters(course_dir: &std::path::Path) -> Vec<OfflineChapterItem> {
    let mut chapters = Vec::new();
    let mut root_files = 0usize;
    let mut root_bytes = 0u64;

    if let Ok(entries) = std::fs::read_dir(course_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.ends_with(".part") || name.ends_with(".tmp") {
                continue;
            }
            if path.is_dir() {
                let (file_count, size_bytes) = dir_stats_recursive(&path);
                if file_count > 0 {
                    chapters.push(OfflineChapterItem {
                        title: name.into(),
                        path: path.to_string_lossy().to_string().into(),
                        file_count: file_count as i32,
                        size_text: format_bytes(size_bytes).into(),
                    });
                }
            } else if let Ok(meta) = entry.metadata() {
                root_files += 1;
                root_bytes += meta.len();
            }
        }
    }

    chapters.sort_by_key(|a| a.title.to_lowercase());
    if root_files > 0 {
        chapters.insert(
            0,
            OfflineChapterItem {
                title: "General".into(),
                path: course_dir.to_string_lossy().to_string().into(),
                file_count: root_files as i32,
                size_text: format_bytes(root_bytes).into(),
            },
        );
    }
    chapters
}

fn to_volume_items(volumes: &[StorageVolume]) -> Vec<VolumeItem> {
    volumes
        .iter()
        .map(|v| VolumeItem {
            id: v.id.as_str().into(),
            name: v.name.as_str().into(),
            root_path: v.root_path.to_string_lossy().to_string().into(),
            is_online: v.is_online(),
        })
        .collect()
}

fn format_mmss(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

fn theme_accent_hex(preset: usize) -> &'static str {
    match preset {
        1 => "#2563eb",
        2 => "#10b981",
        3 => "#e11d48",
        4 => "#f59e0b",
        _ => "#9333ea",
    }
}

fn build_tray_labels(i18n: &I18nManager, lang: &str) -> tray::TrayLabels {
    tray::TrayLabels {
        show: i18n.translate(lang, "components.tray.show", "Show Udeler Reborn"),
        pause: i18n.translate(lang, "components.tray.pause", "Pause Downloads"),
        resume: i18n.translate(lang, "components.tray.resume", "Resume Downloads"),
        quit: i18n.translate(lang, "components.tray.quit", "Quit Udeler Reborn"),
        active_word: i18n.translate(lang, "modals.toast.active", "active"),
        queued_word: i18n.translate(lang, "modals.toast.queued", "queued"),
        paused_word: i18n.translate(lang, "components.tray.paused", "Paused"),
    }
}

fn scan_offline_chapter_lessons(
    chapter_dir: &std::path::Path,
    watch_progress: &HashMap<u64, WatchProgress>,
) -> Vec<OfflineLessonItem> {
    let mut lessons = Vec::new();

    if let Ok(entries) = std::fs::read_dir(chapter_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                continue;
            }
            let raw_name = entry.file_name().to_string_lossy().to_string();
            if raw_name.starts_with('.')
                || raw_name.ends_with(".part")
                || raw_name.ends_with(".tmp")
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };

            let is_encrypted = raw_name.ends_with(".udeler");
            let logical_name = raw_name
                .strip_suffix(".udeler")
                .unwrap_or(&raw_name)
                .to_string();
            let ext = std::path::Path::new(&logical_name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();

            // Skip raw subtitle files from the main lesson list (they belong to videos)
            if ext == "vtt" || ext == "srt" {
                continue;
            }

            let file_type = match ext.as_str() {
                "mp4" | "mkv" | "webm" | "mov" | "m4v" | "ts" => "Video",
                "html" | "htm" => {
                    let lower_name = logical_name.to_lowercase();
                    let is_quiz = lower_name.ends_with(".quiz.html")
                        || lower_name.ends_with(".quiz.htm")
                        || lower_name.contains("quiz")
                        || (!is_encrypted && {
                            use std::io::Read;
                            let mut buf = [0u8; 2048];
                            std::fs::File::open(&path)
                                .and_then(|mut f| f.read(&mut buf))
                                .map(|n| {
                                    player::is_quiz_html_head(&String::from_utf8_lossy(&buf[..n]))
                                })
                                .unwrap_or(false)
                        });
                    if is_quiz {
                        "Quiz"
                    } else {
                        "Article"
                    }
                }
                "md" | "txt" => "Article",
                _ => "Attachment",
            };

            let raw_stem = std::path::Path::new(&logical_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&logical_name);
            let display_title = raw_stem
                .strip_suffix(".quiz")
                .unwrap_or(raw_stem)
                .to_string();

            let lecture_id = tools::extract_lecture_id_tag(&raw_name).unwrap_or(0);
            let wp = if lecture_id > 0 {
                watch_progress.get(&lecture_id)
            } else {
                None
            };
            let is_watched = wp.map(|p| p.is_completed).unwrap_or(false);
            let progress = wp.map(|p| p.progress_ratio()).unwrap_or(0.0);
            let progress_text = match wp {
                Some(p) if p.duration_secs > 0 && p.position_secs > 0 => {
                    format!(
                        "{} / {}",
                        format_mmss(p.position_secs),
                        format_mmss(p.duration_secs)
                    )
                }
                Some(p) if p.is_completed => "100%".to_string(),
                _ => String::new(),
            };

            lessons.push(OfflineLessonItem {
                title: display_title.into(),
                path: path.to_string_lossy().to_string().into(),
                file_type: file_type.into(),
                size_text: format_bytes(meta.len()).into(),
                is_encrypted,
                lecture_id: lecture_id as i32,
                is_watched,
                progress,
                progress_text: progress_text.into(),
            });
        }
    }

    lessons.sort_by_key(|a| a.title.to_lowercase());
    lessons
}

fn compute_course_watch_progress(
    course_dir: &std::path::Path,
    watch_progress: &HashMap<u64, WatchProgress>,
) -> f32 {
    let ids = scan_course_downloaded_lecture_ids(course_dir);
    if ids.is_empty() {
        return 0.0;
    }
    let sum: f32 = ids
        .iter()
        .map(|id| {
            watch_progress
                .get(id)
                .map(|p| p.progress_ratio())
                .unwrap_or(0.0)
        })
        .sum();
    (sum / (ids.len() as f32)).clamp(0.0, 1.0)
}

fn scan_offline_library_all(
    roots: &[(String, PathBuf)],
    watch_progress: &HashMap<u64, WatchProgress>,
) -> (Vec<OfflineCourseItem>, usize, u64) {
    let mut items = Vec::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;

    for (vol_name, root) in roots {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let (file_count, size_bytes) = dir_stats_recursive(&path);
                if file_count == 0 {
                    continue;
                }
                let course_watch = compute_course_watch_progress(&path, watch_progress);
                total_files += file_count;
                total_bytes += size_bytes;
                items.push(OfflineCourseItem {
                    title: name.into(),
                    path: path.to_string_lossy().to_string().into(),
                    file_count: file_count as i32,
                    size_text: format_bytes(size_bytes).into(),
                    volume_name: vol_name.as_str().into(),
                    watch_progress: course_watch,
                });
            }
        }
    }

    items.sort_by_key(|a| a.title.to_lowercase());
    (items, total_files, total_bytes)
}

/// Finds downloaded lecture files belonging to `course_title` whose lecture ID is no longer
/// present in Udemy's live curriculum (orphaned/removed by instructor) so they can be archived.
fn scan_course_archived_files_across_roots(
    roots: &[(String, PathBuf)],
    course_title: &str,
    live_ids: &std::collections::HashSet<u64>,
) -> Vec<(u64, String, PathBuf, bool)> {
    let clean = udeler_downloader::downloader::sanitize_filename(course_title);
    let mut archived = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    for (_, root) in roots {
        let course_dir = root.join(&clean);
        let Ok(chapters) = std::fs::read_dir(&course_dir) else {
            continue;
        };
        for ch in chapters.flatten() {
            let ch_path = ch.path();
            if !ch_path.is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&ch_path) else {
                continue;
            };
            for file in files.flatten() {
                let p = file.path();
                if !p.is_file() {
                    continue;
                }
                let raw_name = file.file_name().to_string_lossy().to_string();
                if raw_name.starts_with('.')
                    || raw_name.ends_with(".part")
                    || raw_name.ends_with(".tmp")
                {
                    continue;
                }
                let is_enc = raw_name.ends_with(".udeler");
                let logical = raw_name.strip_suffix(".udeler").unwrap_or(&raw_name);
                if logical.ends_with(".vtt") || logical.ends_with(".srt") {
                    continue;
                }
                if let Some(lid) = tools::extract_lecture_id_tag(&raw_name) {
                    if !live_ids.contains(&lid) && seen_ids.insert(lid) {
                        let stem = std::path::Path::new(logical)
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| logical.to_string());
                        let clean_title = if let Some(idx) = stem.rfind(" [ID_") {
                            stem[..idx].trim().to_string()
                        } else {
                            stem
                        };
                        archived.push((lid, clean_title, p, is_enc));
                    }
                }
            }
        }
    }
    archived.sort_by_key(|a| a.1.to_lowercase());
    archived
}

fn scan_course_downloaded_ids_across_roots(
    roots: &[(String, PathBuf)],
    course_title: &str,
) -> std::collections::HashSet<u64> {
    let clean = udeler_downloader::downloader::sanitize_filename(course_title);
    let mut ids = std::collections::HashSet::new();
    for (_, root) in roots {
        let dir = root.join(&clean);
        if dir.is_dir() {
            ids.extend(scan_course_downloaded_lecture_ids(&dir));
        }
    }
    ids
}

fn scan_course_downloaded_lecture_ids(
    course_dir: &std::path::Path,
) -> std::collections::HashSet<u64> {
    let mut ids = std::collections::HashSet::new();
    let Ok(chapters) = std::fs::read_dir(course_dir) else {
        return ids;
    };
    for ch in chapters.flatten() {
        let ch_path = ch.path();
        if !ch_path.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&ch_path) else {
            continue;
        };
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.ends_with(".part") || name.ends_with(".tmp") {
                continue;
            }
            // Skip standalone subtitle tracks so main lecture existence reflects the lesson itself.
            let logical = name.strip_suffix(".udeler").unwrap_or(&name);
            if logical.ends_with(".vtt") || logical.ends_with(".srt") {
                continue;
            }
            if let Some(start) = name.rfind("[ID_") {
                let rest = &name[start + 4..];
                if let Some(end) = rest.find(']') {
                    if let Ok(id) = rest[..end].parse::<u64>() {
                        ids.insert(id);
                    }
                }
            }
        }
    }
    ids
}

fn course_has_downloaded_files_across_roots(
    roots: &[(String, PathBuf)],
    course_title: &str,
) -> bool {
    let clean = udeler_downloader::downloader::sanitize_filename(course_title);
    roots.iter().any(|(_, root)| {
        let course_dir = root.join(&clean);
        course_dir.is_dir() && !scan_course_downloaded_lecture_ids(&course_dir).is_empty()
    })
}

fn to_course_items(
    courses: &[UdemyCourse],
    all_roots: &[(String, PathBuf)],
    pinned_ids: &[u64],
    new_counts: &HashMap<u64, usize>,
) -> Vec<CourseItem> {
    let mut items: Vec<CourseItem> = courses
        .iter()
        .map(|c| CourseItem {
            id: c.id as i32,
            title: c.title.as_str().into(),
            image_url: c.image_url.as_deref().unwrap_or("").into(),
            thumb: slint::Image::default(),
            url: c.url.as_str().into(),
            selected: false,
            is_downloaded: course_has_downloaded_files_across_roots(all_roots, &c.title),
            is_pinned: pinned_ids.contains(&c.id),
            new_lectures_count: *new_counts.get(&c.id).unwrap_or(&0) as i32,
        })
        .collect();
    // Keep pinned courses at the top while preserving relative order
    items.sort_by_key(|c| !c.is_pinned);
    items
}

fn refresh_course_downloaded_flags(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
) {
    tokio::spawn(async move {
        let (all_courses, all_roots) = {
            let s = state.lock().await;
            (
                s.all_courses.clone(),
                tools::collect_all_storage_roots(&s.settings),
            )
        };
        let downloaded_ids: std::collections::HashSet<i32> =
            tokio::task::spawn_blocking(move || {
                all_courses
                    .iter()
                    .filter(|c| course_has_downloaded_files_across_roots(&all_roots, &c.title))
                    .map(|c| c.id as i32)
                    .collect()
            })
            .await
            .unwrap_or_default();

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak_window.upgrade() {
                let model = ui.get_courses();
                for i in 0..model.row_count() {
                    if let Some(mut c) = model.row_data(i) {
                        let is_dl = downloaded_ids.contains(&c.id);
                        if c.is_downloaded != is_dl {
                            c.is_downloaded = is_dl;
                            model.set_row_data(i, c);
                        }
                    }
                }
            }
        });
    });
}

fn spawn_thumbnail_loader(weak_window: slint::Weak<MainWindow>, courses: Vec<UdemyCourse>) {
    tokio::spawn(async move {
        let cache_dir = directories::BaseDirs::new()
            .map(|b| b.cache_dir().to_path_buf())
            .unwrap_or_else(std::env::temp_dir)
            .join("udeler")
            .join("thumbnails");
        let _ = tokio::fs::create_dir_all(&cache_dir).await;

        let client = build_safe_image_client();

        for course in courses {
            let Some(img_url) = course.image_url else {
                continue;
            };
            if img_url.trim().is_empty() {
                continue;
            }
            let stem = course.id.to_string();
            let file_path = match find_cached_image_path(&cache_dir, &stem) {
                Some(p) => Some(p),
                None => fetch_validated_image_to_cache(&client, &img_url, &cache_dir, &stem).await,
            };

            if let Some(target_path) = file_path {
                let weak = weak_window.clone();
                let course_id = course.id as i32;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        match slint::Image::load_from_path(&target_path) {
                            Ok(loaded_img) => {
                                let current_model = ui.get_courses();
                                for i in 0..current_model.row_count() {
                                    if let Some(mut item) = current_model.row_data(i) {
                                        if item.id == course_id {
                                            item.thumb = loaded_img;
                                            current_model.set_row_data(i, item);
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = std::fs::remove_file(&target_path);
                            }
                        }
                    }
                });
            }
        }
    });
}

#[derive(Clone, Debug)]
struct SearchDocument {
    course_title: String,
    chapter_title: String,
    lecture_title: String,
    lecture_id: u64,
    text: String,
    file_path: String,
    is_encrypted: bool,
}

fn clean_lecture_title_from_filename(raw_name: &str) -> String {
    let without_udeler = raw_name.strip_suffix(".udeler").unwrap_or(raw_name);
    let stem = std::path::Path::new(without_udeler)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(without_udeler);

    let without_id = if let Some(idx) = stem.rfind("[ID_") {
        stem[..idx].trim()
    } else {
        stem
    };

    // Strip leading "01 - " index prefix if present
    if let Some(pos) = without_id.find(" - ") {
        if without_id[..pos].trim().chars().all(|c| c.is_ascii_digit()) {
            return without_id[pos + 3..].trim().to_string();
        }
    }
    without_id.to_string()
}

fn strip_vtt_to_text(content: &str) -> String {
    let mut out = String::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("WEBVTT") || trimmed.contains("-->") {
            continue;
        }
        // Strip inline HTML/VTT tags like <c> or <i>
        let mut in_tag = false;
        for ch in trimmed.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => out.push(ch),
                _ => {}
            }
        }
        out.push(' ');
    }
    out.to_lowercase()
}

fn strip_html_to_text(content: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let mut prev_space = false;
    for ch in content.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            }
            '>' => in_tag = false,
            _ if !in_tag => {
                if ch.is_whitespace() {
                    if !prev_space {
                        out.push(' ');
                        prev_space = true;
                    }
                } else {
                    out.push(ch);
                    prev_space = false;
                }
            }
            _ => {}
        }
    }
    out.to_lowercase()
}

fn rebuild_local_search_index(download_root: &std::path::Path) -> Vec<SearchDocument> {
    let mut docs = Vec::new();
    let Ok(courses) = std::fs::read_dir(download_root) else {
        return docs;
    };

    for course_entry in courses.flatten() {
        let course_path = course_entry.path();
        if !course_path.is_dir() {
            continue;
        }
        let course_title = course_entry.file_name().to_string_lossy().to_string();
        if course_title.starts_with('.') {
            continue;
        }

        let Ok(chapters) = std::fs::read_dir(&course_path) else {
            continue;
        };

        for ch_entry in chapters.flatten() {
            let ch_path = ch_entry.path();
            if !ch_path.is_dir() {
                continue;
            }
            let chapter_title = ch_entry.file_name().to_string_lossy().to_string();
            if chapter_title.starts_with('.') {
                continue;
            }

            let Ok(files) = std::fs::read_dir(&ch_path) else {
                continue;
            };
            let mut lecture_map: std::collections::HashMap<u64, SearchDocument> =
                std::collections::HashMap::new();

            for file_entry in files.flatten() {
                let file_path = file_entry.path();
                if file_path.is_dir() {
                    continue;
                }
                let raw_name = file_entry.file_name().to_string_lossy().to_string();
                if raw_name.starts_with('.')
                    || raw_name.ends_with(".part")
                    || raw_name.ends_with(".tmp")
                {
                    continue;
                }

                let Some(start) = raw_name.rfind("[ID_") else {
                    continue;
                };
                let rest = &raw_name[start + 4..];
                let Some(end) = rest.find(']') else {
                    continue;
                };
                let Ok(lecture_id) = rest[..end].parse::<u64>() else {
                    continue;
                };

                let is_encrypted = raw_name.ends_with(".udeler");
                let logical_name = raw_name.strip_suffix(".udeler").unwrap_or(&raw_name);
                let file_path_str = file_path.to_string_lossy().to_string();

                let doc = lecture_map
                    .entry(lecture_id)
                    .or_insert_with(|| SearchDocument {
                        course_title: course_title.clone(),
                        chapter_title: chapter_title.clone(),
                        lecture_title: clean_lecture_title_from_filename(&raw_name),
                        lecture_id,
                        text: String::new(),
                        file_path: file_path_str.clone(),
                        is_encrypted,
                    });

                if logical_name.ends_with(".mp4")
                    || logical_name.ends_with(".mkv")
                    || logical_name.ends_with(".webm")
                    || logical_name.ends_with(".html")
                    || logical_name.ends_with(".pdf")
                {
                    doc.file_path = file_path_str;
                    doc.is_encrypted = is_encrypted;
                }

                if !is_encrypted && raw_name.ends_with(".vtt") {
                    if let Ok(content) = std::fs::read_to_string(&file_path) {
                        doc.text.push(' ');
                        doc.text.push_str(&strip_vtt_to_text(&content));
                    }
                } else if !is_encrypted && raw_name.ends_with(".html") {
                    if let Ok(content) = std::fs::read_to_string(&file_path) {
                        doc.text.push(' ');
                        doc.text.push_str(&strip_html_to_text(&content));
                    }
                }
            }

            docs.extend(lecture_map.into_values());
        }
    }

    docs
}

fn query_local_search(
    docs: &[SearchDocument],
    query: &str,
) -> (
    Vec<SearchResultItem>,
    Vec<SearchResultItem>,
    Vec<SearchResultItem>,
) {
    let trimmed = query.trim().to_lowercase();
    if trimmed.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let terms: Vec<&str> = trimmed.split_whitespace().collect();
    if terms.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }

    let mut scored: Vec<(i32, SearchResultItem)> = Vec::new();

    for doc in docs {
        let mut score = 0i32;
        let mut matched_title = false;
        let mut matched_transcript = false;
        let mut first_match_byte: Option<usize> = None;

        let course_l = doc.course_title.to_lowercase();
        let chapter_l = doc.chapter_title.to_lowercase();
        let lecture_l = doc.lecture_title.to_lowercase();

        for term in &terms {
            if course_l.contains(term) {
                score += 2;
            }
            if chapter_l.contains(term) {
                score += 3;
            }
            if lecture_l.contains(term) {
                score += 10;
                matched_title = true;
            }
            if let Some(pos) = doc.text.find(term) {
                score += 5;
                matched_transcript = true;
                if first_match_byte.is_none() {
                    first_match_byte = Some(pos);
                }
            }
        }

        if score > 0 {
            let (match_type, snippet) = if matched_title {
                ("title", String::new())
            } else if matched_transcript {
                if let Some(byte_idx) = first_match_byte {
                    // Clamp slice boundaries to valid UTF-8 char boundaries
                    let mut start = byte_idx.saturating_sub(40);
                    while start > 0 && !doc.text.is_char_boundary(start) {
                        start -= 1;
                    }
                    let mut end = (byte_idx + 80).min(doc.text.len());
                    while end < doc.text.len() && !doc.text.is_char_boundary(end) {
                        end += 1;
                    }
                    let mut s = doc.text[start..end].trim().to_string();
                    if start > 0 {
                        s = format!("...{}", s);
                    }
                    if end < doc.text.len() {
                        s.push_str("...");
                    }
                    ("transcript", s)
                } else {
                    ("category", String::new())
                }
            } else {
                ("category", String::new())
            };

            scored.push((
                score,
                SearchResultItem {
                    lecture_id: doc.lecture_id as i32,
                    course_title: doc.course_title.as_str().into(),
                    chapter_title: doc.chapter_title.as_str().into(),
                    lecture_title: doc.lecture_title.as_str().into(),
                    text_snippet: snippet.into(),
                    file_path: doc.file_path.as_str().into(),
                    is_encrypted: doc.is_encrypted,
                    match_type: match_type.into(),
                },
            ));
        }
    }

    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.truncate(15);

    let mut title_matches = Vec::new();
    let mut category_matches = Vec::new();
    let mut transcript_matches = Vec::new();
    for (_, item) in scored {
        if item.match_type == "transcript" {
            transcript_matches.push(item);
        } else if item.match_type == "category" {
            category_matches.push(item);
        } else {
            title_matches.push(item);
        }
    }

    (title_matches, category_matches, transcript_matches)
}

enum PendingDriveAction {
    DownloadSingle(u64),
    DownloadBatch(Vec<u64>),
    ChangeCourseVolume(u64),
}

#[derive(Clone)]
struct ActiveQuizSession {
    quiz: player::OfflineQuiz,
    subtitle: String,
    current_index: usize,
    selections: Vec<Vec<usize>>,
    answered: Vec<bool>,
    finished: bool,
}

impl ActiveQuizSession {
    fn new(quiz: player::OfflineQuiz, subtitle: String) -> Self {
        let n = quiz.questions.len();
        Self {
            quiz,
            subtitle,
            current_index: 0,
            selections: vec![Vec::new(); n],
            answered: vec![false; n],
            finished: false,
        }
    }

    fn is_question_correct(&self, q_idx: usize) -> bool {
        let Some(q) = self.quiz.questions.get(q_idx) else {
            return false;
        };
        if !self.answered.get(q_idx).copied().unwrap_or(false) {
            return false;
        }
        // Open-ended / coding exercises (no multiple-choice options) count as reviewed once revealed
        if q.options.is_empty() {
            return true;
        }
        let expected: Vec<usize> = q
            .options
            .iter()
            .enumerate()
            .filter(|(_, o)| o.is_correct)
            .map(|(i, _)| i)
            .collect();
        let mut chosen = self.selections.get(q_idx).cloned().unwrap_or_default();
        chosen.sort_unstable();
        chosen.dedup();
        !expected.is_empty() && chosen == expected
    }

    fn score(&self) -> (usize, usize) {
        let total = self.quiz.questions.len();
        let correct = (0..total).filter(|&i| self.is_question_correct(i)).count();
        (correct, total)
    }
}

fn apply_quiz_session_to_ui(ui: &MainWindow, sess: &ActiveQuizSession) {
    let total = sess.quiz.questions.len();
    ui.set_quiz_title(sess.quiz.title.clone().into());
    ui.set_quiz_subtitle(sess.subtitle.clone().into());
    ui.set_quiz_udemy_url(sess.quiz.udemy_url.clone().unwrap_or_default().into());
    ui.set_quiz_total_questions(total as i32);
    ui.set_quiz_finished(sess.finished);

    let (score_ok, score_tot) = sess.score();
    ui.set_quiz_score_correct(score_ok as i32);
    ui.set_quiz_score_total(score_tot as i32);

    if let Some(q) = sess.quiz.questions.get(sess.current_index) {
        let chosen = sess
            .selections
            .get(sess.current_index)
            .cloned()
            .unwrap_or_default();
        let opts: Vec<QuizOptionItem> = q
            .options
            .iter()
            .enumerate()
            .map(|(idx, o)| QuizOptionItem {
                index: idx as i32,
                label: o.label.clone().into(),
                text: o.text.clone().into(),
                selected: chosen.contains(&idx),
                is_correct: o.is_correct,
                feedback: o.feedback.clone().into(),
            })
            .collect();
        ui.set_quiz_current_index(sess.current_index as i32);
        let (prompt_text, code_block) = if q.options.is_empty() {
            player::split_coding_prompt_and_code(&q.prompt)
        } else {
            (q.prompt.clone(), String::new())
        };
        let clean_expl = if q.options.is_empty() {
            player::strip_redundant_solution_heading(&q.explanation)
        } else {
            q.explanation.clone()
        };
        ui.set_quiz_question_prompt(prompt_text.into());
        ui.set_quiz_code_block(code_block.into());
        ui.set_quiz_copied_target("".into());
        ui.set_quiz_multi_select(q.multi_select);
        ui.set_quiz_options(ModelRc::new(VecModel::from(opts)));
        ui.set_quiz_answered(
            sess.answered
                .get(sess.current_index)
                .copied()
                .unwrap_or(false),
        );
        ui.set_quiz_current_correct(sess.is_question_correct(sess.current_index));
        ui.set_quiz_explanation(clean_expl.into());
    } else {
        ui.set_quiz_current_index(0);
        ui.set_quiz_question_prompt("".into());
        ui.set_quiz_code_block("".into());
        ui.set_quiz_copied_target("".into());
        ui.set_quiz_multi_select(false);
        ui.set_quiz_options(ModelRc::new(VecModel::default()));
        ui.set_quiz_answered(false);
        ui.set_quiz_current_correct(false);
        ui.set_quiz_explanation("".into());
    }
}

struct AppState {
    client: Option<Arc<UdemyClient>>,
    queue_manager: Option<DownloadQueueManager>,
    queue_listener: Option<tokio::task::JoinHandle<()>>,
    limiter: BandwidthLimiter,
    settings: AppSettings,
    all_courses: Vec<UdemyCourse>,
    search_index: Vec<SearchDocument>,
    diag_buffer: tools::DiagnosticLogBuffer,
    discord_rpc: discord::DiscordPresenceHandle,
    pending_drive_action: Option<PendingDriveAction>,
    active_quiz: Option<ActiveQuizSession>,
    experimental_gate: ExperimentalGate,
    experimental_link_cancel: Option<tokio::sync::oneshot::Sender<()>>,
    active_notes_course_title: String,
    active_notes_course_path: PathBuf,
}

/// Process-wide live mirror of `ExperimentalGate::is_unlocked(experimental_zone_enabled)`.
/// Starts `false` on every launch and is reset to `false` on any offline/revocation failure.
static EXP_ZONE_ONLINE_UNLOCKED: AtomicBool = AtomicBool::new(false);

fn sync_exp_unlocked_flag(gate: &ExperimentalGate, setting_enabled: bool) {
    EXP_ZONE_ONLINE_UNLOCKED.store(gate.is_unlocked(setting_enabled), Ordering::Relaxed);
}

fn to_course_note_items(notes: &[CourseNote]) -> Vec<CourseNoteItem> {
    notes
        .iter()
        .map(|n| CourseNoteItem {
            id: n.id.clone().into(),
            lecture_title: n.lecture_title.clone().into(),
            timestamp_label: n.timestamp_label.clone().into(),
            body: n.body.clone().into(),
        })
        .collect()
}

/// Performs a live online Experimental Zone authorization check before executing any
/// experimental feature. Fails closed when offline, unlinked, revoked, or feature-disabled.
async fn verify_experimental_feature_online(
    state: &Arc<TokioMutex<AppState>>,
    weak_window: &slint::Weak<MainWindow>,
    feature_check: impl Fn(&AppSettings) -> bool,
) -> Result<Option<PathBuf>, String> {
    let (enabled_zone, enabled_feat, token_opt, needs_recheck, custom_ffmpeg) = {
        let s = state.lock().await;
        (
            s.settings.experimental_zone_enabled,
            feature_check(&s.settings),
            s.settings.decrypt_experimental_session(Vault::shared()),
            s.experimental_gate.needs_reverification(),
            s.settings.exp_custom_ffmpeg_path.clone(),
        )
    };

    if !enabled_zone || !enabled_feat {
        return Err(
            "This Experimental feature is currently disabled in Settings → Experimental.".into(),
        );
    }

    let Some(token) = token_opt else {
        EXP_ZONE_ONLINE_UNLOCKED.store(false, Ordering::Relaxed);
        return Err(
            "Link a Discord or GitHub account in Settings → Experimental to use experimental features."
                .into(),
        );
    };

    // Always re-verify online if cache expired or not verified yet; also fail closed on error
    if needs_recheck {
        let client = ExperimentalClient::new().map_err(|e| e.to_string())?;
        match client
            .verify_status(&token, env!("CARGO_PKG_VERSION"))
            .await
        {
            Ok(status) => {
                let unlocked = {
                    let mut s = state.lock().await;
                    s.experimental_gate.record_verified(status.clone());
                    sync_exp_unlocked_flag(
                        &s.experimental_gate,
                        s.settings.experimental_zone_enabled,
                    );
                    s.experimental_gate
                        .is_unlocked(s.settings.experimental_zone_enabled)
                };
                let weak_cb = weak_window.clone();
                let st_clone = status.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_cb.upgrade() {
                        apply_experimental_status_to_ui(&ui, &st_clone, false);
                    }
                });
                if !unlocked {
                    return Err(
                        "Please review and accept the latest Experimental Zone Terms online."
                            .into(),
                    );
                }
            }
            Err(e) => {
                let msg = e.to_string();
                {
                    let mut s = state.lock().await;
                    s.experimental_gate.record_failure(msg.clone());
                    sync_exp_unlocked_flag(&s.experimental_gate, false);
                }
                let weak_cb = weak_window.clone();
                let msg_ui = msg.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_cb.upgrade() {
                        ui.set_experimental_verified_online(false);
                        ui.set_experimental_is_error(true);
                        ui.set_experimental_status_text(msg_ui.into());
                    }
                });
                return Err(msg);
            }
        }
    }

    Ok(custom_ffmpeg)
}

fn format_experimental_provider_label(raw: &str) -> &'static str {
    ExperimentalProvider::parse(raw)
        .map(ExperimentalProvider::display_name)
        .unwrap_or("")
}

fn apply_experimental_status_to_ui(
    ui: &MainWindow,
    status: &ExperimentalStatus,
    open_terms_if_needed: bool,
) {
    let is_verified = status.authorized && !status.revoked && status.terms_accepted;
    ui.set_experimental_linked(true);
    ui.set_experimental_provider(format_experimental_provider_label(&status.provider).into());
    ui.set_experimental_username(status.username.clone().into());
    ui.set_experimental_verified_online(is_verified);
    ui.set_experimental_terms_accepted(status.terms_accepted);
    ui.set_experimental_terms_version(status.required_terms_version as i32);
    ui.set_experimental_terms_title(status.terms_title.clone().into());
    ui.set_experimental_terms_text(status.terms_text.clone().into());
    ui.set_experimental_is_verifying(false);
    ui.set_experimental_is_linking(false);

    if !status.terms_accepted {
        ui.set_experimental_is_error(false);
        ui.set_experimental_status_text(
            "Please read and accept the Experimental Zone Terms to unlock.".into(),
        );
        if open_terms_if_needed {
            ui.set_show_experimental_terms_modal(true);
        }
    } else {
        ui.set_experimental_is_error(false);
        ui.set_experimental_status_text("".into());
    }
}

fn spawn_experimental_verify(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
    open_terms_if_needed: bool,
    enable_on_verified: bool,
) {
    tokio::spawn(async move {
        let token_opt = {
            let s = state.lock().await;
            s.settings.decrypt_experimental_session(Vault::shared())
        };

        let Some(session_token) = token_opt else {
            {
                let mut s = state.lock().await;
                s.experimental_gate.clear();
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_window.upgrade() {
                    ui.set_experimental_linked(false);
                    ui.set_experimental_verified_online(false);
                    ui.set_experimental_terms_accepted(false);
                    ui.set_experimental_is_verifying(false);
                    if enable_on_verified {
                        ui.set_setting_experimental_enabled(false);
                        ui.set_experimental_is_error(true);
                        ui.set_experimental_status_text(
                            "Link a Discord or GitHub account first to enable the Experimental Zone."
                                .into(),
                        );
                    }
                }
            });
            return;
        };

        let weak_spin = weak_window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak_spin.upgrade() {
                ui.set_experimental_is_verifying(true);
                ui.set_experimental_is_error(false);
            }
        });

        let verify_res = match ExperimentalClient::new() {
            Ok(client) => {
                client
                    .verify_status(&session_token, env!("CARGO_PKG_VERSION"))
                    .await
            }
            Err(e) => Err(e),
        };

        match verify_res {
            Ok(status) => {
                let is_verified = status.authorized && !status.revoked && status.terms_accepted;
                let setting_enabled = {
                    let mut s = state.lock().await;
                    s.experimental_gate.record_verified(status.clone());
                    let mut dirty = false;
                    if s.settings.experimental_provider.as_deref() != Some(status.provider.as_str())
                    {
                        s.settings.experimental_provider = Some(status.provider.clone());
                        dirty = true;
                    }
                    if s.settings.experimental_username.as_deref() != Some(status.username.as_str())
                    {
                        s.settings.experimental_username = Some(status.username.clone());
                        dirty = true;
                    }
                    if enable_on_verified && is_verified && !s.settings.experimental_zone_enabled {
                        s.settings.experimental_zone_enabled = true;
                        dirty = true;
                    }
                    if dirty {
                        let _ = s.settings.save();
                    }
                    sync_exp_unlocked_flag(
                        &s.experimental_gate,
                        s.settings.experimental_zone_enabled,
                    );
                    s.settings.experimental_zone_enabled
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        apply_experimental_status_to_ui(&ui, &status, open_terms_if_needed);
                        ui.set_setting_experimental_enabled(setting_enabled);
                    }
                });
            }
            Err(ExperimentalError::SessionExpired) => {
                {
                    let mut s = state.lock().await;
                    s.experimental_gate.clear();
                    s.settings.clear_experimental_session();
                    sync_exp_unlocked_flag(&s.experimental_gate, false);
                    let _ = s.settings.save();
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_experimental_linked(false);
                        ui.set_experimental_provider("".into());
                        ui.set_experimental_username("".into());
                        ui.set_experimental_verified_online(false);
                        ui.set_experimental_terms_accepted(false);
                        ui.set_setting_experimental_enabled(false);
                        ui.set_experimental_is_verifying(false);
                        ui.set_experimental_is_error(true);
                        ui.set_experimental_status_text(
                            "Your linked session expired. Please link your Discord or GitHub account again."
                                .into(),
                        );
                    }
                });
            }
            Err(ExperimentalError::Revoked(reason)) => {
                let msg = format!("Experimental Zone access revoked: {}", reason);
                {
                    let mut s = state.lock().await;
                    s.experimental_gate.record_failure(msg.clone());
                    s.settings.experimental_zone_enabled = false;
                    sync_exp_unlocked_flag(&s.experimental_gate, false);
                    let _ = s.settings.save();
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_experimental_verified_online(false);
                        ui.set_experimental_terms_accepted(false);
                        ui.set_setting_experimental_enabled(false);
                        ui.set_experimental_is_verifying(false);
                        ui.set_experimental_is_error(true);
                        ui.set_experimental_status_text(msg.into());
                    }
                });
            }
            Err(e) => {
                let msg = e.to_string();
                {
                    let mut s = state.lock().await;
                    s.experimental_gate.record_failure(msg.clone());
                    sync_exp_unlocked_flag(&s.experimental_gate, false);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        // Fail closed whenever offline or unreachable
                        ui.set_experimental_verified_online(false);
                        ui.set_experimental_is_verifying(false);
                        ui.set_experimental_is_error(true);
                        ui.set_experimental_status_text(msg.into());
                    }
                });
            }
        }
    });
}

fn recompute_curriculum_saved_state(ui: &MainWindow) {
    let model = ui.get_curriculum_items();
    let mut downloadable = 0i32;
    let mut saved = 0i32;
    for i in 0..model.row_count() {
        if let Some(item) = model.row_data(i) {
            if item.item_type != "chapter" && item.status.as_str() != "drm" && !item.is_archived {
                downloadable += 1;
                if item.status.as_str() == "saved" {
                    saved += 1;
                }
            }
        }
    }
    ui.set_curriculum_saved_count(saved);
    ui.set_curriculum_remaining_count((downloadable - saved).max(0));
    ui.set_curriculum_all_saved(downloadable > 0 && saved == downloadable);
}

/// RAII guard that ensures decrypted external playback staging files under
/// `~/.cache/udeler/playback` are purged on every exit path (normal exit, early return, or unwind).
struct PlaybackCacheGuard;

impl Drop for PlaybackCacheGuard {
    fn drop(&mut self) {
        tools::cleanup_playback_cache();
    }
}

/// Validates that a URL is strictly `https://` or `http://` with no embedded credentials
/// or control characters — prevents handing `file://`, `smb://`, or OS-handler URIs to `open::that`.
fn is_safe_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    matches!(parsed.scheme(), "https" | "http")
        && parsed.host_str().is_some_and(|h| !h.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

fn open_safe_http_url(raw: &str) {
    if is_safe_http_url(raw) {
        let _ = open::that(raw.trim());
    } else {
        tracing::warn!("Blocked attempt to open unsafe external URL scheme");
    }
}

/// Strict allowlist of non-executable media, image, text, and document extensions that may be
/// handed to the OS default viewer. Everything else (e.g. `.exe`, `.bat`, `.sh`, `.lnk`, `.jar`,
/// `.hta`, `.dmg`, `.pkg`) is revealed in the file manager instead of executed.
fn is_safe_openable_file_extension(path: &std::path::Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mp4"
            | "m4v"
            | "mkv"
            | "webm"
            | "mov"
            | "ts"
            | "avi"
            | "wmv"
            | "flv"
            | "ogg"
            | "mp3"
            | "wav"
            | "m4a"
            | "flac"
            | "aac"
            | "opus"
            | "pdf"
            | "txt"
            | "md"
            | "csv"
            | "json"
            | "vtt"
            | "srt"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "rtf"
            | "epub"
    )
}

fn open_local_file_safely(path: &std::path::Path) {
    if is_safe_openable_file_extension(path) {
        let _ = open::that(path);
    } else {
        tools::reveal_in_file_manager(path);
    }
}

/// Builds a collision-free temporary decrypted filename incorporating a hash of the source
/// course path + lecture ID so two courses with `01 - Intro.mp4` never overwrite each other.
fn build_unique_playback_filename(enc_path: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let raw_name = enc_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("lesson.mp4.udeler");
    let plain_name = raw_name.strip_suffix(".udeler").unwrap_or(raw_name);
    let safe_name = udeler_downloader::downloader::sanitize_filename(plain_name);

    let mut hasher = Sha256::new();
    hasher.update(enc_path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let short_hash: String = digest
        .iter()
        .take(4)
        .map(|b| format!("{:02x}", b))
        .collect();
    format!("{}_{}", short_hash, safe_name)
}

/// Deletes ONLY Udeler-owned files inside `root` (entries recorded in `.udeler-manifest.json`
/// plus files bearing Udeler markers like `[ID_<digits>]`, `.udeler`, or `.quiz.html`), pruning
/// only directories emptied by removing those Udeler files. Unrelated user data in a shared root
/// (e.g. `~/Downloads` or `~`) is NEVER deleted.
fn delete_udeler_files_in_root(root: &std::path::Path) {
    let manifest = udeler_core::manifest::IntegrityManifest::load(root);
    let mut touched_dirs: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();

    // 1. Delete every file explicitly tracked in .udeler-manifest.json (verified inside root)
    for rel in manifest.files.keys() {
        let candidate = root.join(rel);
        if candidate.is_file()
            && udeler_downloader::downloader::ensure_within_root(root, &candidate).is_ok()
        {
            if let Some(p) = candidate.parent() {
                touched_dirs.insert(p.to_path_buf());
                if let Some(gp) = p.parent() {
                    touched_dirs.insert(gp.to_path_buf());
                }
            }
            let _ = std::fs::remove_file(&candidate);
        }
    }

    // 2. Also delete any Udeler-marked files (e.g. legacy downloads predating manifest)
    fn sweep_marked(
        dir: &std::path::Path,
        touched: &mut std::collections::BTreeSet<PathBuf>,
        depth: usize,
    ) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                sweep_marked(&p, touched, depth + 1);
            } else if p.is_file() && tools::is_udeler_managed_file(&p) {
                if let Some(parent) = p.parent() {
                    touched.insert(parent.to_path_buf());
                    if let Some(gp) = parent.parent() {
                        touched.insert(gp.to_path_buf());
                    }
                }
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    sweep_marked(root, &mut touched_dirs, 0);

    // 3. Prune ONLY the directories we removed Udeler files from (deepest first; remove_dir only
    //    succeeds when empty, and never removes `root` itself)
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut sorted_dirs: Vec<PathBuf> = touched_dirs.into_iter().collect();
    sorted_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for d in sorted_dirs {
        let canon_d = std::fs::canonicalize(&d).unwrap_or_else(|_| d.clone());
        if canon_d != canon_root && canon_d.starts_with(&canon_root) {
            let _ = std::fs::remove_dir(&d);
        }
    }

    // 4. Clean Udeler's own dotfiles (.udeler-manifest.json and .blobs)
    let manifest_path = udeler_core::manifest::IntegrityManifest::manifest_path(root);
    if manifest_path.exists() {
        let _ = std::fs::remove_file(&manifest_path);
    }
    let blobs_dir = root.join(".blobs");
    if blobs_dir.is_dir() {
        let _ = std::fs::remove_dir_all(&blobs_dir);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    udeler_core::init_tls_provider();
    // Single-instance guard: if already running (e.g. hidden in tray), focus existing window & exit
    if instance::try_activate_existing() {
        return Ok(());
    }

    let diag_buffer = tools::DiagnosticLogBuffer::new();
    let app_filter = tracing_subscriber::filter::filter_fn(tools::should_log_event);
    tracing_subscriber::registry()
        .with(app_filter)
        .with(tracing_subscriber::fmt::layer())
        .with(tools::DiagnosticLayer {
            buffer: diag_buffer.clone(),
        })
        .init();
    info!("Starting Udeler Reborn v4 (Pure Rust)...");
    updater::cleanup_old_binary();
    tools::cleanup_playback_cache();
    let _playback_cache_guard = PlaybackCacheGuard;

    let mut settings = AppSettings::load();
    if settings.allow_insecure_headless_vault {
        Vault::set_allow_legacy_key_writes(true);
    }

    let vault = Arc::new(Vault::new());
    if let Some(vault_warn) = Vault::warning_message() {
        tracing::warn!("{}", vault_warn);
    }

    if settings.download_path.as_os_str().is_empty() {
        settings.download_path = AppSettings::resolve_default_download_path();
        let _ = settings.save();
    }

    // Normalize legacy language code
    if settings.language == "en-US" || settings.language.trim().is_empty() {
        settings.language = "EnglishUS".to_string();
        let _ = settings.save();
    }

    // Migrate legacy single token into profiles if profiles list is empty
    if settings.profiles.is_empty() {
        if let Some(legacy_token) = AppSettings::load_saved_token(&vault) {
            let creds = AuthCredentials::new(&legacy_token, settings.subdomain.clone());
            if !creds.is_empty() {
                if let Ok(client) = UdemyClient::new(creds.clone()) {
                    if let Ok(profile) = client.verify_token().await {
                        let display_name = profile.title.unwrap_or_else(|| "Learner".into());
                        let _ = settings.upsert_profile(
                            &vault,
                            display_name,
                            settings.subdomain.clone(),
                            profile.image_50x50,
                            &creds.token,
                        );
                        let _ = AppSettings::save_token(&vault, "");
                    }
                }
            }
        }
    }

    let current_version = env!("CARGO_PKG_VERSION");

    // Discord-style startup updater splash window
    let startup_release: Arc<TokioMutex<Option<updater::GithubReleaseInfo>>> =
        Arc::new(TokioMutex::new(None));
    let startup_update_available = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let splash = SplashWindow::new()?;
        splash.global::<Theme>().set_is_dark(settings.dark_mode);
        splash
            .global::<Theme>()
            .set_preset(settings.theme_preset as i32);
        splash.set_version_text(format!("v{}", current_version).into());
        splash.set_status_text("Checking for updates...".into());

        let splash_weak = splash.as_weak();
        let rel_slot = startup_release.clone();
        let upd_flag = startup_update_available.clone();

        tokio::spawn(async move {
            if let Ok(rel) = updater::fetch_latest_github_release(false).await {
                let has_newer = updater::is_newer_release_version(current_version, &rel.tag_name);

                *rel_slot.lock().await = Some(rel.clone());

                if has_newer {
                    if updater::resolve_release_ed25519_pubkey().is_some()
                        && rel.download_asset_url.is_some()
                        && rel.checksums_url.is_some()
                        && rel.checksums_sig_url.is_some()
                    {
                        let w = splash_weak.clone();
                        let tag = rel.tag_name.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(s) = w.upgrade() {
                                s.set_show_progress(true);
                                s.set_status_text(format!("Downloading update {}...", tag).into());
                            }
                        });

                        let splash_prog = splash_weak.clone();
                        if updater::download_and_apply_self_update(&rel, false, move |pct| {
                            let w = splash_prog.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(s) = w.upgrade() {
                                    s.set_progress(pct);
                                }
                            });
                        })
                        .await
                        .is_ok()
                        {
                            let w2 = splash_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(s) = w2.upgrade() {
                                    s.set_progress(1.0);
                                    s.set_status_text("Restarting Udeler Reborn...".into());
                                }
                            });
                            tokio::time::sleep(tokio::time::Duration::from_millis(350)).await;
                            if let Ok(exe) = updater::resolve_self_update_target() {
                                let _ = std::process::Command::new(exe).spawn();
                            }
                            std::process::exit(0);
                        }
                    }

                    upd_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }

            let w = splash_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(s) = w.upgrade() {
                    s.set_status_text("Starting Udeler Reborn...".into());
                }
            });
            tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(s) = splash_weak.upgrade() {
                    let _ = s.hide();
                }
            });
        });

        splash.run()?;
    }

    let limiter = BandwidthLimiter::new(settings.speed_limit_kb);
    let app_window = MainWindow::new()?;
    if let Some(vault_warn) = Vault::warning_message() {
        app_window.set_maintenance_status_text(vault_warn.clone().into());
        app_window.set_login_status_message(vault_warn.into());
    }

    // Check if the app was just updated (or if a manual update is pending) to show What's New
    {
        let rel_opt = startup_release.lock().await.clone();
        let update_pending = startup_update_available.load(std::sync::atomic::Ordering::Relaxed);
        let prev_ver = settings.last_seen_version.clone();

        if prev_ver.as_deref() != Some(current_version) {
            settings.last_seen_version = Some(current_version.to_string());
            let _ = settings.save();

            if prev_ver.is_some() {
                app_window.set_whats_new_version(current_version.into());
                if let Some(rel) = &rel_opt {
                    app_window.set_whats_new_title(if rel.name.trim().is_empty() {
                        "What's New".into()
                    } else {
                        rel.name.clone().into()
                    });
                    app_window.set_whats_new_body(rel.body.clone().into());
                    app_window.set_whats_new_url(rel.html_url.clone().into());
                }
                app_window.set_show_whats_new_modal(true);
            }
        } else if update_pending {
            if let Some(rel) = rel_opt {
                app_window.set_update_available(true);
                app_window.set_update_status_text(
                    format!("Udeler Reborn {} is available!", rel.tag_name).into(),
                );
                app_window.set_update_release_url(rel.html_url.clone().into());
                app_window.set_whats_new_version(rel.tag_name.trim_start_matches('v').into());
                app_window
                    .set_whats_new_title(format!("Update Available ({})", rel.tag_name).into());
                app_window.set_whats_new_body(rel.body.into());
                app_window.set_whats_new_url(rel.html_url.into());
                app_window.set_show_whats_new_modal(true);
            }
        }
    }

    // Always start maximized
    app_window.window().set_maximized(true);

    // Initialize dynamic localization from `locales/` directory
    let locales_dir = I18nManager::resolve_locales_dir();
    let i18n = Arc::new(I18nManager::load_from_dir(&locales_dir));
    let active_lang = Arc::new(RwLock::new(settings.language.clone()));

    {
        let i18n_cb = i18n.clone();
        let active_lang_cb = active_lang.clone();
        app_window
            .global::<I18n>()
            .on_translate(move |key, fallback, _rev| {
                let lang = active_lang_cb.read().unwrap_or_else(|e| e.into_inner());
                i18n_cb
                    .translate(&lang, key.as_str(), fallback.as_str())
                    .into()
            });
    }

    let locale_options: Vec<LocaleOption> = i18n
        .locales
        .iter()
        .map(|l| LocaleOption {
            code: l.code.as_str().into(),
            name: l.name.as_str().into(),
            country_code: l.country_code.to_uppercase().into(),
        })
        .collect();
    app_window
        .global::<I18n>()
        .set_locales(ModelRc::new(VecModel::from(locale_options)));
    app_window
        .global::<I18n>()
        .set_current_code(settings.language.clone().into());
    if let Some(meta) = i18n.locales.iter().find(|l| l.code == settings.language) {
        app_window
            .global::<I18n>()
            .set_current_name(meta.name.clone().into());
        app_window
            .global::<I18n>()
            .set_is_rtl(meta.dir.eq_ignore_ascii_case("rtl"));
    }

    // Keep single-instance loopback listener alive so secondary launches raise this window
    let _instance_guard = {
        let weak_inst = app_window.as_weak();
        instance::InstanceGuard::start(move || {
            let w = weak_inst.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    let _ = ui.show();
                    ui.window().set_minimized(false);
                }
            });
        })
    };

    // Populate initial settings & theme in UI
    app_window
        .set_setting_download_path(settings.download_path.to_string_lossy().to_string().into());
    app_window.set_setting_storage_mode(settings.storage_mode.to_index());
    app_window.set_setting_video_quality(settings.video_quality.clone().into());
    app_window.set_setting_max_concurrency(settings.max_concurrent_downloads as i32);
    app_window.set_setting_speed_limit_kb(settings.speed_limit_kb.unwrap_or(0) as i32);
    app_window.set_setting_skip_subtitles(settings.skip_subtitles);
    app_window.set_setting_skip_attachments(settings.skip_attachments);
    app_window.set_setting_auto_retry(settings.auto_retry);
    app_window.set_setting_schedule_enabled(settings.schedule_enabled);
    app_window.set_setting_schedule_start(settings.schedule_start.clone().into());
    app_window.set_setting_schedule_end(settings.schedule_end.clone().into());
    app_window.set_setting_close_to_tray(settings.close_to_tray);
    app_window.set_setting_discord_rpc_enabled(settings.discord_rpc_enabled);
    app_window.set_setting_discord_rpc_privacy(settings.discord_rpc_privacy);
    app_window.set_setting_vault_mode(settings.vault_mode);
    app_window.set_vault_headless_fallback(Vault::is_headless_fallback());
    app_window.set_setting_allow_insecure_vault(
        settings.allow_insecure_headless_vault || Vault::env_allows_insecure_vault(),
    );
    // Experimental Zone ALWAYS starts unverified offline until live backend check succeeds
    app_window.set_setting_experimental_enabled(settings.experimental_zone_enabled);
    app_window.set_experimental_linked(settings.experimental_session_encrypted.is_some());
    app_window.set_experimental_provider(
        settings
            .experimental_provider
            .as_deref()
            .map(format_experimental_provider_label)
            .unwrap_or("")
            .into(),
    );
    app_window.set_experimental_username(
        settings
            .experimental_username
            .clone()
            .unwrap_or_default()
            .into(),
    );
    app_window.set_experimental_verified_online(false);
    app_window.set_experimental_terms_accepted(false);
    app_window.set_experimental_terms_title(FALLBACK_TERMS_TITLE.into());
    app_window.set_experimental_terms_text(FALLBACK_TERMS_TEXT.into());
    app_window.set_setting_exp_audio_export(settings.exp_audio_export);
    app_window.set_setting_exp_video_compress(settings.exp_video_compress);
    app_window.set_setting_exp_subtitle_tools(settings.exp_subtitle_tools);
    app_window.set_setting_exp_course_notes(settings.exp_course_notes);
    app_window.set_setting_exp_compact_grid(settings.exp_compact_grid);
    app_window.set_setting_exp_beta_updates(settings.exp_beta_updates);
    app_window.set_setting_exp_custom_ffmpeg_path(
        settings
            .exp_custom_ffmpeg_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
            .into(),
    );
    app_window.set_setting_exp_filename_template(settings.exp_filename_template.clone().into());
    app_window.set_is_dark_mode(settings.dark_mode);
    app_window.set_theme_preset(settings.theme_preset as i32);
    app_window.set_storage_volumes(ModelRc::new(VecModel::from(to_volume_items(
        &settings.volumes,
    ))));
    app_window.set_default_storage_path_display(
        settings
            .resolve_effective_download_path()
            .to_string_lossy()
            .to_string()
            .into(),
    );
    let init_gc = tools::compute_gc_stats(&settings.resolve_effective_download_path());
    app_window
        .set_gc_reclaimable_text(format_bytes(init_gc.staging_bytes + init_gc.cache_bytes).into());

    // Native cross-platform system tray state & close-to-tray handler
    let tray_state = tray::TrayState::new();
    {
        let weak_close = app_window.as_weak();
        let tray_close = tray_state.clone();
        app_window.window().on_close_requested(move || {
            if tray_close.is_quit_allowed() {
                tray::TrayState::destroy_on_main_thread();
                let _ = slint::quit_event_loop();
                return slint::CloseRequestResponse::HideWindow;
            }
            if let Some(ui) = weak_close.upgrade() {
                if ui.get_setting_close_to_tray() {
                    if tray_close.is_available() {
                        // Hide window while keeping Slint event loop & downloads alive in the tray
                        return slint::CloseRequestResponse::HideWindow;
                    }
                    // Fallback on headless/minimal WMs with no tray host: keep active downloads minimized
                    if ui.get_active_downloads_count() > 0 || ui.get_pending_downloads_count() > 0 {
                        ui.window().set_minimized(true);
                        return slint::CloseRequestResponse::KeepWindowShown;
                    }
                }
            }
            tray::TrayState::destroy_on_main_thread();
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }

    // Populate stored profiles for the multi-account profile selector
    let initial_profiles = settings.profiles.clone();
    app_window.set_profiles(ModelRc::new(VecModel::from(to_profile_items(
        &initial_profiles,
    ))));
    app_window.set_is_adding_account(initial_profiles.is_empty());
    spawn_avatar_loader(app_window.as_weak(), initial_profiles);

    let discord_rpc = discord::DiscordPresenceHandle::spawn(
        settings.discord_rpc_enabled,
        settings.discord_rpc_privacy,
        settings.theme_preset,
    );

    let state = Arc::new(TokioMutex::new(AppState {
        client: None,
        queue_manager: None,
        queue_listener: None,
        limiter: limiter.clone(),
        settings: settings.clone(),
        all_courses: Vec::new(),
        search_index: Vec::new(),
        diag_buffer: diag_buffer.clone(),
        discord_rpc: discord_rpc.clone(),
        pending_drive_action: None,
        active_quiz: None,
        experimental_gate: ExperimentalGate::default(),
        experimental_link_cancel: None,
        active_notes_course_title: String::new(),
        active_notes_course_path: PathBuf::new(),
    }));

    // Perform live background verification for Experimental Zone if a Discord/GitHub account is
    // linked. If offline or unreachable, the gate stays strictly locked (`verified_online == false`).
    if settings.experimental_session_encrypted.is_some() {
        spawn_experimental_verify(state.clone(), app_window.as_weak(), false, false);
    }

    // Start local authenticated media streaming server for zero-temp Vault playback & resume
    let media_server: Option<player::LocalMediaServer> = {
        let state_prog = state.clone();
        let weak_prog = app_window.as_weak();
        player::LocalMediaServer::start(Arc::new(move |lecture_id, pos_secs, dur_secs| {
            let st = state_prog.clone();
            let weak = weak_prog.clone();
            tokio::spawn(async move {
                let (is_done, ratio, label) = {
                    let mut s = st.lock().await;
                    s.settings
                        .record_watch_timestamp(lecture_id, pos_secs, dur_secs);
                    let _ = s.settings.save();
                    let wp = s.settings.watch_progress.get(&lecture_id);
                    let done = wp.map(|p| p.is_completed).unwrap_or(false);
                    let r = wp.map(|p| p.progress_ratio()).unwrap_or(0.0);
                    let lbl = if dur_secs > 0 && pos_secs > 0 {
                        format!("{} / {}", format_mmss(pos_secs), format_mmss(dur_secs))
                    } else if done {
                        "100%".to_string()
                    } else {
                        String::new()
                    };
                    (done, r, lbl)
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        let model = ui.get_active_offline_lessons();
                        for i in 0..model.row_count() {
                            if let Some(mut row) = model.row_data(i) {
                                if row.lecture_id == lecture_id as i32 {
                                    row.is_watched = is_done;
                                    row.progress = ratio;
                                    row.progress_text = label.as_str().into();
                                    model.set_row_data(i, row);
                                }
                            }
                        }
                    }
                });
            });
        }))
        .await
    };

    // Theme mode, color palette presets, and dynamic localization event handlers
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_toggle_theme(move || {
            let state = state.clone();
            if let Some(ui) = weak_window.upgrade() {
                let new_mode = !ui.get_is_dark_mode();
                ui.set_is_dark_mode(new_mode);
                tokio::spawn(async move {
                    let mut s = state.lock().await;
                    s.settings.dark_mode = new_mode;
                    let _ = s.settings.save();
                });
            }
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_select_theme_preset(move |preset_idx| {
            let state = state.clone();
            if let Some(ui) = weak_window.upgrade() {
                let idx = preset_idx.max(0) as usize;
                ui.set_theme_preset(preset_idx);
                tray::TrayState::update_theme_on_main_thread(idx);
                tokio::spawn(async move {
                    let mut s = state.lock().await;
                    s.settings.theme_preset = idx;
                    s.discord_rpc.set_theme(idx);
                    let _ = s.settings.save();
                });
            }
        });
    }
    {
        let state = state.clone();
        let i18n = i18n.clone();
        let active_lang = active_lang.clone();
        let weak_window = app_window.as_weak();
        app_window.on_select_language(move |lang_code| {
            let state = state.clone();
            let code_str = lang_code.to_string();
            *active_lang.write().unwrap_or_else(|e| e.into_inner()) = code_str.clone();

            if let Some(ui) = weak_window.upgrade() {
                let i18n_global = ui.global::<I18n>();
                i18n_global.set_current_code(lang_code);
                if let Some(meta) = i18n.locales.iter().find(|l| l.code == code_str) {
                    i18n_global.set_current_name(meta.name.clone().into());
                    i18n_global.set_is_rtl(meta.dir.eq_ignore_ascii_case("rtl"));
                }
                i18n_global.set_revision(i18n_global.get_revision() + 1);
                ui.set_show_language_menu(false);
                tray::TrayState::update_labels_on_main_thread(build_tray_labels(&i18n, &code_str));

                tokio::spawn(async move {
                    let mut s = state.lock().await;
                    s.settings.language = code_str;
                    let _ = s.settings.save();
                });
            }
        });
    }

    // Profile selection and authentication switch handler
    {
        let state = state.clone();
        let vault = vault.clone();
        let weak_window = app_window.as_weak();
        app_window.on_select_profile(move |profile_id| {
            let state = state.clone();
            let vault = vault.clone();
            let weak_window = weak_window.clone();
            let pid = profile_id.to_string();

            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_logging_in(true);
                ui.set_login_status_message("Signing into profile...".into());
            }

            tokio::spawn(async move {
                let maybe_creds = {
                    let s = state.lock().await;
                    s.settings.decrypt_profile_token(&vault, &pid)
                };

                let Some((saved_prof, raw_token)) = maybe_creds else {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_is_logging_in(false);
                            ui.set_login_status_message(
                                "Failed to decrypt saved profile token.".into(),
                            );
                        }
                    });
                    return;
                };

                match AuthService::validate_token(&raw_token, saved_prof.subdomain.clone()).await {
                    Ok((creds, live_profile)) => {
                        let client = match UdemyClient::new(creds) {
                            Ok(c) => Arc::new(c),
                            Err(e) => {
                                let msg = format!("Failed to initialize Udemy client: {}", e);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_window.upgrade() {
                                        ui.set_is_logging_in(false);
                                        ui.set_login_status_message(msg.into());
                                    }
                                });
                                return;
                            }
                        };
                        let mut s = state.lock().await;
                        let limiter = s.limiter.clone();
                        let max_c = s.settings.max_concurrent_downloads;
                        let (qm, _) = DownloadQueueManager::new(client.clone(), limiter, max_c);
                        qm.set_schedule(
                            s.settings.schedule_enabled,
                            s.settings.schedule_start.clone(),
                            s.settings.schedule_end.clone(),
                        )
                        .await;

                        s.client = Some(client.clone());
                        s.queue_manager = Some(qm.clone());
                        s.settings.active_profile_id = Some(saved_prof.id.clone());
                        s.settings.subdomain = saved_prof.subdomain.clone();
                        let _ = s.settings.save();

                        let custom_prof_path = saved_prof
                            .custom_download_path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let user_title = live_profile.title.unwrap_or(saved_prof.name);
                        let weak_inner = weak_window.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_inner.upgrade() {
                                ui.set_is_logging_in(false);
                                ui.set_is_logged_in(true);
                                ui.set_is_loading_courses(true);
                                ui.set_selected_courses_count(0);
                                ui.set_user_name(user_title.into());
                                ui.set_setting_profile_custom_path(custom_prof_path.into());
                                ui.set_login_status_message("".into());
                            }
                        });

                        let rpc_for_q = s.discord_rpc.clone();
                        rpc_for_q.set_business(client.credentials().subdomain.is_some());
                        if let Some(old) = s.queue_listener.replace(spawn_queue_listener(
                            state.clone(),
                            weak_window.clone(),
                            qm,
                            rpc_for_q,
                        )) {
                            old.abort();
                        }

                        if let Ok(courses) = client.fetch_subscribed_courses().await {
                            let count = courses.len();
                            s.all_courses = courses.clone();
                            s.discord_rpc.set_activity(
                                discord::PresenceActivity::BrowsingCourses {
                                    course_count: count,
                                },
                            );
                            let all_roots = tools::collect_all_storage_roots(&s.settings);
                            let pinned_ids = s.settings.pinned_course_ids.clone();
                            let new_counts = s.settings.course_new_lecture_counts.clone();
                            let weak_c = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(
                                        &courses_for_ui,
                                        &all_roots,
                                        &pinned_ids,
                                        &new_counts,
                                    );
                                    ui.set_courses(ModelRc::new(VecModel::from(course_items)));
                                }
                            });
                            spawn_thumbnail_loader(weak_window.clone(), courses);
                        } else {
                            let weak_c = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                }
                            });
                        }
                    }
                    Err(e) => {
                        let err_msg = format!("Session expired for {}: {}", saved_prof.name, e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_is_logging_in(false);
                                ui.set_login_status_message(err_msg.into());
                            }
                        });
                    }
                }
            });
        });
    }

    // Profile deletion handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_delete_profile(move |profile_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let pid = profile_id.to_string();

            tokio::spawn(async move {
                let updated_profiles = {
                    let mut s = state.lock().await;
                    s.settings.remove_profile(&pid);
                    s.settings.profiles.clone()
                };
                let weak_ui = weak_window.clone();
                let profs_for_ui = updated_profiles.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_ui.upgrade() {
                        ui.set_profiles(ModelRc::new(VecModel::from(to_profile_items(
                            &profs_for_ui,
                        ))));
                        if profs_for_ui.is_empty() {
                            ui.set_is_adding_account(true);
                            ui.set_is_managing_profiles(false);
                        }
                    }
                });
                spawn_avatar_loader(weak_window, updated_profiles);
            });
        });
    }

    // Browser-assisted authentication handler
    {
        let state = state.clone();
        let vault = vault.clone();
        let weak_window = app_window.as_weak();
        app_window.on_browser_login_requested(move |subdomain| {
            let state = state.clone();
            let vault = vault.clone();
            let weak_window = weak_window.clone();
            let sub_opt = if subdomain.trim().is_empty() {
                None
            } else {
                Some(subdomain.trim().to_string())
            };

            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_auto_logging_in(true);
                ui.set_login_status_message("Waiting for sign-in in popup window...".into());
            }

            tokio::spawn(async move {
                match AuthService::spawn_login_popup(sub_opt.clone()).await {
                    Ok((extracted_token, profile)) => {
                        info!("Authenticated token received from login popup window!");
                        let creds = AuthCredentials::new(&extracted_token, sub_opt.clone());
                        let client = match UdemyClient::new(creds.clone()) {
                            Ok(c) => Arc::new(c),
                            Err(e) => {
                                let msg = format!("Failed to initialize Udemy client: {}", e);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_window.upgrade() {
                                        ui.set_is_auto_logging_in(false);
                                        ui.set_login_status_message(msg.into());
                                    }
                                });
                                return;
                            }
                        };

                        let chosen_name = profile.title.clone().unwrap_or_else(|| "Learner".into());

                        let mut s = state.lock().await;
                        if let Err(limit_err) = s.settings.upsert_profile(
                            &vault,
                            chosen_name.clone(),
                            sub_opt.clone(),
                            profile.image_50x50.clone(),
                            &creds.token,
                        ) {
                            let weak_err = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_err.upgrade() {
                                    ui.set_is_auto_logging_in(false);
                                    ui.set_login_status_message(limit_err.into());
                                }
                            });
                            return;
                        }

                        let updated_profiles = s.settings.profiles.clone();
                        let limiter = s.limiter.clone();
                        let max_c = s.settings.max_concurrent_downloads;
                        let (qm, _) = DownloadQueueManager::new(client.clone(), limiter, max_c);
                        qm.set_schedule(
                            s.settings.schedule_enabled,
                            s.settings.schedule_start.clone(),
                            s.settings.schedule_end.clone(),
                        )
                        .await;

                        s.client = Some(client.clone());
                        s.queue_manager = Some(qm.clone());

                        let weak_inner = weak_window.clone();
                        let profs_ui = updated_profiles.clone();
                        let user_title = chosen_name.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_inner.upgrade() {
                                ui.set_profiles(ModelRc::new(VecModel::from(to_profile_items(
                                    &profs_ui,
                                ))));
                                ui.set_is_auto_logging_in(false);
                                ui.set_is_adding_account(false);
                                ui.set_is_logged_in(true);
                                ui.set_is_loading_courses(true);
                                ui.set_selected_courses_count(0);
                                ui.set_user_name(user_title.into());
                                ui.set_setting_profile_custom_path("".into());
                                ui.set_login_token("".into());
                                ui.set_login_status_message("".into());
                            }
                        });

                        spawn_avatar_loader(weak_window.clone(), updated_profiles);
                        let rpc_for_q = s.discord_rpc.clone();
                        rpc_for_q.set_business(client.credentials().subdomain.is_some());
                        if let Some(old) = s.queue_listener.replace(spawn_queue_listener(
                            state.clone(),
                            weak_window.clone(),
                            qm,
                            rpc_for_q,
                        )) {
                            old.abort();
                        }

                        if let Ok(courses) = client.fetch_subscribed_courses().await {
                            let count = courses.len();
                            s.all_courses = courses.clone();
                            s.discord_rpc.set_activity(
                                discord::PresenceActivity::BrowsingCourses {
                                    course_count: count,
                                },
                            );
                            let all_roots = tools::collect_all_storage_roots(&s.settings);
                            let pinned_ids = s.settings.pinned_course_ids.clone();
                            let new_counts = s.settings.course_new_lecture_counts.clone();
                            let weak_c = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(
                                        &courses_for_ui,
                                        &all_roots,
                                        &pinned_ids,
                                        &new_counts,
                                    );
                                    ui.set_courses(ModelRc::new(VecModel::from(course_items)));
                                }
                            });
                            spawn_thumbnail_loader(weak_window.clone(), courses);
                        } else {
                            let weak_c = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                }
                            });
                        }
                    }
                    Err(LoginError::Canceled) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_is_auto_logging_in(false);
                                ui.set_login_status_message("Login window was closed.".into());
                            }
                        });
                    }
                    Err(e) => {
                        let err_msg = format!("Login error: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_is_auto_logging_in(false);
                                ui.set_login_status_message(err_msg.into());
                            }
                        });
                    }
                }
            });
        });
    }

    // Clipboard paste handler for manual access token input
    {
        let weak_window = app_window.as_weak();
        app_window.on_paste_token_requested(move || {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                if let Ok(text) = clipboard.get_text() {
                    let clean = udeler_core::auth::sanitize_token(&text);
                    if !clean.is_empty() {
                        let weak = weak_window.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_login_token(clean.into());
                            }
                        });
                    }
                }
            }
        });
    }

    // Manual token authentication handler
    {
        let state = state.clone();
        let vault = vault.clone();
        let weak_window = app_window.as_weak();
        app_window.on_login_requested(move |token, subdomain| {
            let state = state.clone();
            let vault = vault.clone();
            let weak_window = weak_window.clone();
            let token_str = token.to_string();
            let sub_opt = if subdomain.trim().is_empty() {
                None
            } else {
                Some(subdomain.trim().to_string())
            };

            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_logging_in(true);
                ui.set_login_status_message("Validating token with Udemy...".into());
            }

            tokio::spawn(async move {
                match AuthService::validate_token(&token_str, sub_opt.clone()).await {
                    Ok((creds, profile)) => {
                        let client = match UdemyClient::new(creds.clone()) {
                            Ok(c) => Arc::new(c),
                            Err(e) => {
                                let msg = format!("Failed to initialize Udemy client: {}", e);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_window.upgrade() {
                                        ui.set_is_logging_in(false);
                                        ui.set_login_status_message(msg.into());
                                    }
                                });
                                return;
                            }
                        };
                        let chosen_name = profile.title.clone().unwrap_or_else(|| "Learner".into());

                        let mut s = state.lock().await;
                        if let Err(limit_err) = s.settings.upsert_profile(
                            &vault,
                            chosen_name.clone(),
                            sub_opt.clone(),
                            profile.image_50x50.clone(),
                            &creds.token,
                        ) {
                            let weak_err = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_err.upgrade() {
                                    ui.set_is_logging_in(false);
                                    ui.set_login_status_message(limit_err.into());
                                }
                            });
                            return;
                        }

                        let updated_profiles = s.settings.profiles.clone();
                        let limiter = s.limiter.clone();
                        let max_c = s.settings.max_concurrent_downloads;
                        let (qm, _) = DownloadQueueManager::new(client.clone(), limiter, max_c);
                        qm.set_schedule(
                            s.settings.schedule_enabled,
                            s.settings.schedule_start.clone(),
                            s.settings.schedule_end.clone(),
                        )
                        .await;

                        s.client = Some(client.clone());
                        s.queue_manager = Some(qm.clone());

                        let weak_window_inner = weak_window.clone();
                        let profs_ui = updated_profiles.clone();
                        let user_title = chosen_name.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window_inner.upgrade() {
                                ui.set_profiles(ModelRc::new(VecModel::from(to_profile_items(
                                    &profs_ui,
                                ))));
                                ui.set_is_logging_in(false);
                                ui.set_is_adding_account(false);
                                ui.set_is_logged_in(true);
                                ui.set_is_loading_courses(true);
                                ui.set_selected_courses_count(0);
                                ui.set_user_name(user_title.into());
                                ui.set_setting_profile_custom_path("".into());
                                ui.set_login_token("".into());
                                ui.set_login_status_message("".into());
                            }
                        });

                        spawn_avatar_loader(weak_window.clone(), updated_profiles);
                        let rpc_for_q = s.discord_rpc.clone();
                        rpc_for_q.set_business(client.credentials().subdomain.is_some());
                        if let Some(old) = s.queue_listener.replace(spawn_queue_listener(
                            state.clone(),
                            weak_window.clone(),
                            qm,
                            rpc_for_q,
                        )) {
                            old.abort();
                        }

                        if let Ok(courses) = client.fetch_subscribed_courses().await {
                            let count = courses.len();
                            s.all_courses = courses.clone();
                            s.discord_rpc.set_activity(
                                discord::PresenceActivity::BrowsingCourses {
                                    course_count: count,
                                },
                            );
                            let all_roots = tools::collect_all_storage_roots(&s.settings);
                            let pinned_ids = s.settings.pinned_course_ids.clone();
                            let new_counts = s.settings.course_new_lecture_counts.clone();
                            let weak_c = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(
                                        &courses_for_ui,
                                        &all_roots,
                                        &pinned_ids,
                                        &new_counts,
                                    );
                                    ui.set_courses(ModelRc::new(VecModel::from(course_items)));
                                }
                            });
                            spawn_thumbnail_loader(weak_window.clone(), courses);
                        } else {
                            let weak_c = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                }
                            });
                        }
                    }
                    Err(e) => {
                        let err_msg = format!("Token error: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_is_logging_in(false);
                                ui.set_login_status_message(err_msg.into());
                            }
                        });
                    }
                }
            });
        });
    }

    // Profile logout and switch handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_logout_requested(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let has_profiles = {
                    let mut s = state.lock().await;
                    if let Some(handle) = s.queue_listener.take() {
                        handle.abort();
                    }
                    if let Some(qm) = s.queue_manager.take() {
                        qm.pause_all().await;
                    }
                    s.client = None;
                    s.all_courses.clear();
                    s.settings.active_profile_id = None;
                    s.discord_rpc.set_business(false);
                    s.discord_rpc
                        .set_activity(discord::PresenceActivity::SignedOut);
                    let _ = s.settings.save();
                    !s.settings.profiles.is_empty()
                };

                if let Some(base) = directories::BaseDirs::new() {
                    let _ =
                        tokio::fs::remove_dir_all(base.cache_dir().join("udeler").join("playback"))
                            .await;
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_is_logged_in(false);
                        ui.set_is_adding_account(!has_profiles);
                        ui.set_user_name("Guest".into());
                        ui.set_selected_courses_count(0);
                        ui.set_search_query("".into());
                        ui.set_courses(ModelRc::new(VecModel::default()));
                        ui.set_login_status_message("".into());
                        ui.set_active_downloads_count(0);
                        ui.set_completed_downloads_count(0);
                        ui.set_failed_downloads_count(0);
                        ui.set_total_download_speed("0 KB/s".into());
                        ui.set_downloads(ModelRc::new(VecModel::default()));
                        ui.set_offline_courses(ModelRc::new(VecModel::default()));
                        ui.set_library_total_files(0);
                        ui.set_library_total_size_text("0 B".into());
                        ui.set_active_offline_course_path("".into());
                        ui.set_active_offline_course_title("".into());
                        ui.set_active_offline_chapters(ModelRc::new(VecModel::default()));
                        ui.set_active_offline_chapter_path("".into());
                        ui.set_active_offline_chapter_title("".into());
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                        ui.set_offline_player_status("".into());
                        ui.set_setting_profile_custom_path("".into());
                    }
                });
            });
        });
    }

    // Course catalog refresh handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_refresh_courses(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_loading_courses(true);
                ui.set_library_status("Fetching enrolled and subscribed courses...".into());
            }

            tokio::spawn(async move {
                let client_opt = {
                    let s = state.lock().await;
                    s.client.clone()
                };
                if let Some(client) = client_opt {
                    match client.fetch_subscribed_courses().await {
                        Ok(courses) => {
                            let count = courses.len();
                            {
                                let mut s = state.lock().await;
                                s.all_courses = courses.clone();
                            }
                            let (all_roots, pinned_ids, new_counts) = {
                                let s = state.lock().await;
                                (
                                    tools::collect_all_storage_roots(&s.settings),
                                    s.settings.pinned_course_ids.clone(),
                                    s.settings.course_new_lecture_counts.clone(),
                                )
                            };
                            let weak_inner = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_inner.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(
                                        &courses_for_ui,
                                        &all_roots,
                                        &pinned_ids,
                                        &new_counts,
                                    );
                                    ui.set_courses(ModelRc::new(VecModel::from(course_items)));
                                }
                            });
                            spawn_thumbnail_loader(weak_window.clone(), courses);
                        }
                        Err(e) => {
                            let err_msg = e.to_string();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_library_status(
                                        format!("Failed to load courses: {}", err_msg).into(),
                                    );
                                }
                            });
                        }
                    }
                }
            });
        });
    }

    // Real-time library search filter
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_search_query_changed(move |query| {
            let q = query.trim().to_lowercase();
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (all, all_roots, pinned_ids, new_counts) = {
                    let s = state.lock().await;
                    (
                        s.all_courses.clone(),
                        tools::collect_all_storage_roots(&s.settings),
                        s.settings.pinned_course_ids.clone(),
                        s.settings.course_new_lecture_counts.clone(),
                    )
                };
                let filtered: Vec<UdemyCourse> = if q.is_empty() {
                    all
                } else {
                    all.into_iter()
                        .filter(|c| c.title.to_lowercase().contains(&q))
                        .collect()
                };
                let count = filtered.len();
                let weak_inner = weak_window.clone();
                let filtered_clone = filtered.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_inner.upgrade() {
                        ui.set_selected_courses_count(0);
                        ui.set_library_status(format!("Showing {} courses", count).into());
                        let course_items =
                            to_course_items(&filtered_clone, &all_roots, &pinned_ids, &new_counts);
                        ui.set_courses(ModelRc::new(VecModel::from(course_items)));
                    }
                });
                spawn_thumbnail_loader(weak_window, filtered);
            });
        });
    }

    // Course selection toggle handler
    {
        let weak_window = app_window.as_weak();
        app_window.on_toggle_course_selection(move |course_id| {
            if let Some(ui) = weak_window.upgrade() {
                let courses = ui.get_courses();
                let mut updated = Vec::new();
                let mut selected_count = 0i32;
                for i in 0..courses.row_count() {
                    if let Some(mut c) = courses.row_data(i) {
                        if c.id == course_id {
                            c.selected = !c.selected;
                        }
                        if c.selected {
                            selected_count += 1;
                        }
                        updated.push(c);
                    }
                }
                ui.set_selected_courses_count(selected_count);
                ui.set_courses(ModelRc::new(VecModel::from(updated)));
            }
        });
    }

    // Bulk course selection handler
    {
        let weak_window = app_window.as_weak();
        app_window.on_select_all_courses(move |select| {
            if let Some(ui) = weak_window.upgrade() {
                let courses = ui.get_courses();
                let mut updated = Vec::new();
                for i in 0..courses.row_count() {
                    if let Some(mut c) = courses.row_data(i) {
                        c.selected = select;
                        updated.push(c);
                    }
                }
                let count = if select { updated.len() as i32 } else { 0 };
                ui.set_selected_courses_count(count);
                ui.set_courses(ModelRc::new(VecModel::from(updated)));
            }
        });
    }

    // Bulk course download dispatch handler (prompts for drive when external volumes exist)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_download_selected_courses(move || {
            let selected_ids: Vec<u64> = if let Some(ui) = weak_window.upgrade() {
                let courses = ui.get_courses();
                let mut selected = Vec::new();
                for i in 0..courses.row_count() {
                    if let Some(c) = courses.row_data(i) {
                        if c.selected {
                            selected.push(c.id as u64);
                        }
                    }
                }
                selected
            } else {
                Vec::new()
            };

            if selected_ids.is_empty() {
                return;
            }

            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let prompt_data = {
                    let mut s = state.lock().await;
                    if !s.settings.volumes.is_empty() {
                        let count = selected_ids.len();
                        let vols = to_volume_items(&s.settings.volumes);
                        let def_path = s
                            .settings
                            .resolve_effective_download_path()
                            .to_string_lossy()
                            .to_string();
                        s.pending_drive_action =
                            Some(PendingDriveAction::DownloadBatch(selected_ids.clone()));
                        Some((count, vols, def_path))
                    } else {
                        None
                    }
                };

                if let Some((count, vols, def_path)) = prompt_data {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_storage_volumes(ModelRc::new(VecModel::from(vols)));
                            ui.set_default_storage_path_display(def_path.into());
                            ui.set_drive_picker_title("Choose Download Drive".into());
                            ui.set_drive_picker_subtitle(
                                format!("{} selected course(s)", count).into(),
                            );
                            ui.set_drive_picker_action_label("Download Selected Here".into());
                            ui.set_drive_picker_selected_id("".into());
                            ui.set_drive_picker_is_move_mode(false);
                            ui.set_show_drive_picker_modal(true);
                        }
                    });
                    return;
                }

                let (client_opt, qm_opt, settings, course_targets) = {
                    let s = state.lock().await;
                    let targets: Vec<(u64, String)> = selected_ids
                        .into_iter()
                        .map(|cid| {
                            let title = s
                                .all_courses
                                .iter()
                                .find(|c| c.id == cid)
                                .map(|c| c.title.clone())
                                .unwrap_or_else(|| format!("Course_{}", cid));
                            (cid, title)
                        })
                        .collect();
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        s.settings.clone(),
                        targets,
                    )
                };

                if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                    let mut total_queued = 0usize;
                    for (course_id, course_title) in course_targets {
                        total_queued += queue_course_downloads(
                            &client,
                            &qm,
                            &settings,
                            course_id,
                            &course_title,
                        )
                        .await;
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            if total_queued > 0 {
                                ui.set_downloads_subtab(0);
                            } else {
                                ui.set_downloads_subtab(1);
                                ui.invoke_scan_offline_library();
                            }
                            ui.set_active_tab(1);
                        }
                    });
                }
            });
        });
    }

    // Individual course download dispatch handler (prompts for drive when external volumes exist)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_download_single_course(move |course_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let cid = course_id as u64;
            tokio::spawn(async move {
                let prompt_data = {
                    let mut s = state.lock().await;
                    if !s.settings.volumes.is_empty() {
                        let title = s
                            .all_courses
                            .iter()
                            .find(|c| c.id == cid)
                            .map(|c| c.title.clone())
                            .unwrap_or_else(|| format!("Course_{}", cid));
                        let vols = to_volume_items(&s.settings.volumes);
                        let def_path = s
                            .settings
                            .resolve_effective_download_path()
                            .to_string_lossy()
                            .to_string();
                        let mapped = s
                            .settings
                            .course_volumes
                            .get(&cid)
                            .filter(|vid| {
                                s.settings
                                    .volumes
                                    .iter()
                                    .any(|v| &v.id == *vid && v.is_online())
                            })
                            .cloned()
                            .unwrap_or_default();
                        s.pending_drive_action = Some(PendingDriveAction::DownloadSingle(cid));
                        Some((title, vols, def_path, mapped))
                    } else {
                        None
                    }
                };

                if let Some((title, vols, def_path, mapped)) = prompt_data {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_storage_volumes(ModelRc::new(VecModel::from(vols)));
                            ui.set_default_storage_path_display(def_path.into());
                            ui.set_drive_picker_title("Choose Download Drive".into());
                            ui.set_drive_picker_subtitle(title.into());
                            ui.set_drive_picker_action_label("Download Here".into());
                            ui.set_drive_picker_selected_id(mapped.into());
                            ui.set_drive_picker_is_move_mode(false);
                            ui.set_show_drive_picker_modal(true);
                        }
                    });
                    return;
                }

                let (client_opt, qm_opt, settings, course_title) = {
                    let s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == cid)
                        .map(|c| c.title.clone())
                        .unwrap_or_else(|| format!("Course_{}", cid));
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        s.settings.clone(),
                        title,
                    )
                };
                if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                    let queued =
                        queue_course_downloads(&client, &qm, &settings, cid, &course_title).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            if queued > 0 {
                                ui.set_downloads_subtab(0);
                            } else {
                                ui.set_downloads_subtab(1);
                                ui.invoke_scan_offline_library();
                            }
                            ui.set_active_tab(1);
                        }
                    });
                }
            });
        });
    }

    // Course curriculum modal dialog handlers
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_open_course_content(move |course_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();

            if let Some(ui) = weak_window.upgrade() {
                ui.set_curriculum_course_id(course_id);
                ui.set_show_curriculum_modal(true);
                ui.set_is_loading_curriculum(true);
                ui.set_curriculum_all_saved(false);
                ui.set_curriculum_saved_count(0);
                ui.set_curriculum_remaining_count(0);
                ui.set_curriculum_items(ModelRc::new(VecModel::default()));

                let courses = ui.get_courses();
                for i in 0..courses.row_count() {
                    if let Some(c) = courses.row_data(i) {
                        if c.id == course_id {
                            ui.set_curriculum_course_title(c.title);
                            if c.thumb.size().width > 0 {
                                ui.set_curriculum_course_thumb(c.thumb);
                            }
                            break;
                        }
                    }
                }
            }

            tokio::spawn(async move {
                let (client_opt, qm_opt, all_roots, course_title, watched_ids, vol_id, vol_label) = {
                    let s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == course_id as u64)
                        .map(|c| c.title.clone())
                        .unwrap_or_default();
                    s.discord_rpc
                        .set_activity(discord::PresenceActivity::ViewingCurriculum {
                            course_title: title.clone(),
                        });
                    let watched: std::collections::HashSet<u64> = s
                        .settings
                        .watch_progress
                        .iter()
                        .filter(|(_, p)| p.is_completed)
                        .map(|(&id, _)| id)
                        .collect();
                    let mapped_vol_id = s
                        .settings
                        .course_volumes
                        .get(&(course_id as u64))
                        .cloned()
                        .unwrap_or_default();
                    let mapped_vol_label = if mapped_vol_id.is_empty() {
                        "Default Storage".to_string()
                    } else {
                        s.settings
                            .volumes
                            .iter()
                            .find(|v| v.id == mapped_vol_id)
                            .map(|v| v.name.clone())
                            .unwrap_or_else(|| "Default Storage".to_string())
                    };
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        tools::collect_all_storage_roots(&s.settings),
                        title,
                        watched,
                        mapped_vol_id,
                        mapped_vol_label,
                    )
                };

                {
                    let weak_v = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_v.upgrade() {
                            ui.set_curriculum_volume_id(vol_id.into());
                            ui.set_curriculum_volume_label(vol_label.into());
                            ui.set_show_course_volume_picker(false);
                            ui.set_curriculum_move_status("".into());
                        }
                    });
                }

                if let Some(client) = client_opt {
                    if let Ok(curriculum) = client.fetch_course_curriculum(course_id as u64).await {
                        let live_ids: Vec<u64> = curriculum
                            .iter()
                            .filter(|i| i._class != "chapter")
                            .map(|i| i.id)
                            .collect();
                        let live_id_set: std::collections::HashSet<u64> =
                            live_ids.iter().copied().collect();

                        let c_title_scan = course_title.clone();
                        let roots_for_scan = all_roots.clone();
                        let live_set_scan = live_id_set.clone();
                        let (downloaded_ids, archived_files) = tokio::task::spawn_blocking(move || {
                            let dl = scan_course_downloaded_ids_across_roots(
                                &roots_for_scan,
                                &c_title_scan,
                            );
                            let arch = scan_course_archived_files_across_roots(
                                &roots_for_scan,
                                &c_title_scan,
                                &live_set_scan,
                            );
                            (dl, arch)
                        })
                        .await
                        .unwrap_or_default();

                        // Detect newly added instructor lectures since last baseline sync
                        let new_lecture_ids = {
                            let mut s = state.lock().await;
                            let newly_added = s.settings.sync_course_known_lectures(
                                course_id as u64,
                                &live_ids,
                                &downloaded_ids,
                            );
                            let _ = s.settings.save();
                            newly_added
                        };
                        let new_badge_count = new_lecture_ids.len() as i32;

                        let mut queue_status_map: std::collections::HashMap<u64, &'static str> =
                            std::collections::HashMap::new();
                        if let Some(qm) = qm_opt {
                            for snap in qm.get_snapshots().await {
                                let st = match &snap.status {
                                    QueueStatus::Pending
                                    | QueueStatus::Downloading
                                    | QueueStatus::Paused => "downloading",
                                    QueueStatus::Completed => "saved",
                                    QueueStatus::Failed(err) => {
                                        if err.to_lowercase().contains("drm") {
                                            "drm"
                                        } else {
                                            "error"
                                        }
                                    }
                                    QueueStatus::Canceled => "",
                                };
                                if !st.is_empty() {
                                    queue_status_map.insert(snap.lecture_id, st);
                                }
                            }
                        }

                        let mut lectures: Vec<CurriculumLecture> = curriculum
                            .into_iter()
                            .map(|item| {
                                let item_type = item._class;
                                let asset_type = if item_type == "chapter" {
                                    String::new()
                                } else {
                                    item.asset
                                        .as_ref()
                                        .and_then(|a| a.asset_type.clone())
                                        .unwrap_or_else(|| "Video".into())
                                };
                                let duration_text = item
                                    .asset
                                    .as_ref()
                                    .and_then(|a| a.time_estimation)
                                    .map(|secs| format!("{}m", secs.div_ceil(60)))
                                    .unwrap_or_default();
                                let is_drmed = item
                                    .asset
                                    .as_ref()
                                    .and_then(|a| a.course_is_drmed)
                                    .unwrap_or(false);

                                let status = if item_type == "chapter" {
                                    ""
                                } else if downloaded_ids.contains(&item.id) {
                                    "saved"
                                } else if is_drmed {
                                    "drm"
                                } else if let Some(&q_st) = queue_status_map.get(&item.id) {
                                    q_st
                                } else {
                                    ""
                                };

                                CurriculumLecture {
                                    id: item.id as i32,
                                    index: item.object_index.unwrap_or(0) as i32,
                                    title: item.title.into(),
                                    item_type: item_type.into(),
                                    asset_type: asset_type.into(),
                                    duration_text: duration_text.into(),
                                    status: status.into(),
                                    is_watched: watched_ids.contains(&item.id),
                                    is_new: new_lecture_ids.contains(&item.id),
                                    is_archived: false,
                                    local_path: "".into(),
                                }
                            })
                            .collect();

                        // Preserve local lectures that the instructor later deleted from Udemy
                        if !archived_files.is_empty() {
                            lectures.push(CurriculumLecture {
                                id: -1,
                                index: 0,
                                title: "Archived (Removed by Instructor)".into(),
                                item_type: "chapter".into(),
                                asset_type: "".into(),
                                duration_text: "".into(),
                                status: "".into(),
                                is_watched: false,
                                is_new: false,
                                is_archived: true,
                                local_path: "".into(),
                            });
                            for (lid, clean_title, local_p, is_enc) in archived_files {
                                lectures.push(CurriculumLecture {
                                    id: lid as i32,
                                    index: 0,
                                    title: clean_title.into(),
                                    item_type: "lecture".into(),
                                    asset_type: if is_enc { "Vault" } else { "Video" }.into(),
                                    duration_text: "".into(),
                                    status: "saved".into(),
                                    is_watched: watched_ids.contains(&lid),
                                    is_new: false,
                                    is_archived: true,
                                    local_path: local_p.to_string_lossy().to_string().into(),
                                });
                            }
                        }

                        let weak_inner = weak_window.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_inner.upgrade() {
                                ui.set_curriculum_items(ModelRc::new(VecModel::from(lectures)));
                                recompute_curriculum_saved_state(&ui);
                                ui.set_is_loading_curriculum(false);
                                // Sync CourseCard "+N NEW" badge cleanly
                                let c_model = ui.get_courses();
                                for i in 0..c_model.row_count() {
                                    if let Some(mut c) = c_model.row_data(i) {
                                        if c.id == course_id {
                                            c.new_lectures_count = new_badge_count;
                                            c_model.set_row_data(i, c);
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                    } else {
                        let weak_inner = weak_window.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_inner.upgrade() {
                                ui.set_is_loading_curriculum(false);
                            }
                        });
                    }
                }
            });
        });
    }

    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_close_course_content(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_show_curriculum_modal(false);
            }
            let state = state.clone();
            tokio::spawn(async move {
                let s = state.lock().await;
                s.discord_rpc
                    .set_activity(discord::PresenceActivity::BrowsingCourses {
                        course_count: s.all_courses.len(),
                    });
            });
        });
    }

    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_download_entire_course(move |course_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let cid = course_id as u64;
            tokio::spawn(async move {
                let (client_opt, qm_opt, settings, course_title) = {
                    let s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == cid)
                        .map(|c| c.title.clone())
                        .unwrap_or_else(|| format!("Course_{}", cid));
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        s.settings.clone(),
                        title,
                    )
                };
                if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                    let queued =
                        queue_course_downloads(&client, &qm, &settings, cid, &course_title).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_show_curriculum_modal(false);
                            if queued > 0 {
                                ui.set_downloads_subtab(0);
                                ui.set_active_tab(1);
                            }
                        }
                    });
                }
            });
        });
    }

    {
        let state = state.clone();
        app_window.on_download_lecture_item(move |course_id, lecture_id| {
            let state = state.clone();
            let cid = course_id as u64;
            tokio::spawn(async move {
                let (client_opt, qm_opt, settings, course_title) = {
                    let s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == cid)
                        .map(|c| c.title.clone())
                        .unwrap_or_else(|| format!("Course_{}", cid));
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        s.settings.clone(),
                        title,
                    )
                };
                if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                    queue_single_lecture_download(
                        &client,
                        &qm,
                        &settings,
                        cid,
                        &course_title,
                        lecture_id as u64,
                    )
                    .await;
                }
            });
        });
    }

    // Download pause and resume handlers
    {
        let state = state.clone();
        app_window.on_pause_all_downloads(move || {
            let state = state.clone();
            tokio::spawn(async move {
                if let Some(qm) = state.lock().await.queue_manager.clone() {
                    qm.pause_all().await;
                }
            });
        });
    }
    {
        let state = state.clone();
        app_window.on_resume_all_downloads(move || {
            let state = state.clone();
            tokio::spawn(async move {
                if let Some(qm) = state.lock().await.queue_manager.clone() {
                    qm.resume_all().await;
                }
            });
        });
    }

    // Download cancellation handler
    {
        let state = state.clone();
        app_window.on_cancel_download(move |lecture_id| {
            let state = state.clone();
            tokio::spawn(async move {
                if let Some(qm) = state.lock().await.queue_manager.clone() {
                    qm.cancel_item(lecture_id as u64).await;
                }
            });
        });
    }

    // Clear completed and canceled download entries handler
    {
        let state = state.clone();
        app_window.on_clear_completed_downloads(move || {
            let state = state.clone();
            tokio::spawn(async move {
                if let Some(qm) = state.lock().await.queue_manager.clone() {
                    qm.clear_completed().await;
                }
            });
        });
    }

    // Offline library filesystem scanner and directory handlers
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_scan_offline_library(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_scanning_library(true);
            }
            tokio::spawn(async move {
                let (roots, watch_progress) = {
                    let s = state.lock().await;
                    (
                        tools::collect_all_storage_roots(&s.settings),
                        s.settings.watch_progress.clone(),
                    )
                };
                let scanned = tokio::task::spawn_blocking(move || {
                    scan_offline_library_all(&roots, &watch_progress)
                })
                .await
                .unwrap_or_else(|_| (Vec::new(), 0, 0));

                let (items, total_files, total_bytes) = scanned;
                let size_text = format_bytes(total_bytes);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_offline_courses(ModelRc::new(VecModel::from(items)));
                        ui.set_library_total_files(total_files as i32);
                        ui.set_library_total_size_text(size_text.into());
                        ui.set_is_scanning_library(false);
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        app_window.on_open_download_root(move || {
            let state = state.clone();
            tokio::spawn(async move {
                let root_dir = {
                    let s = state.lock().await;
                    s.settings.resolve_effective_download_path()
                };
                let _ = tokio::fs::create_dir_all(&root_dir).await;
                let _ = open::that(&root_dir);
            });
        });
    }
    // Offline library navigation, media playback, and deletion handlers
    {
        let weak_window = app_window.as_weak();
        app_window.on_open_offline_course(move |course_path, course_title| {
            let weak_window = weak_window.clone();
            let path_buf = PathBuf::from(course_path.as_str());
            if let Some(ui) = weak_window.upgrade() {
                ui.set_active_offline_course_path(course_path);
                ui.set_active_offline_course_title(course_title);
                ui.set_active_offline_chapter_path("".into());
                ui.set_active_offline_chapter_title("".into());
                ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                ui.set_offline_player_status("".into());
            }
            tokio::spawn(async move {
                let chapters =
                    tokio::task::spawn_blocking(move || scan_offline_course_chapters(&path_buf))
                        .await
                        .unwrap_or_default();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_active_offline_chapters(ModelRc::new(VecModel::from(chapters)));
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_open_offline_chapter(move |chapter_path, chapter_title| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let path_buf = PathBuf::from(chapter_path.as_str());
            if let Some(ui) = weak_window.upgrade() {
                ui.set_active_offline_chapter_path(chapter_path);
                ui.set_active_offline_chapter_title(chapter_title);
                ui.set_offline_player_status("".into());
            }
            tokio::spawn(async move {
                let watch_progress = {
                    let s = state.lock().await;
                    s.settings.watch_progress.clone()
                };
                let lessons = tokio::task::spawn_blocking(move || {
                    scan_offline_chapter_lessons(&path_buf, &watch_progress)
                })
                .await
                .unwrap_or_default();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::from(lessons)));
                    }
                });
            });
        });
    }
    {
        let weak_window = app_window.as_weak();
        app_window.on_navigate_offline_back(move || {
            if let Some(ui) = weak_window.upgrade() {
                if !ui.get_active_offline_chapter_path().is_empty() {
                    ui.set_active_offline_chapter_path("".into());
                    ui.set_active_offline_chapter_title("".into());
                    ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                } else {
                    ui.set_active_offline_course_path("".into());
                    ui.set_active_offline_course_title("".into());
                    ui.set_active_offline_chapters(ModelRc::new(VecModel::default()));
                }
                ui.set_offline_player_status("".into());
            }
        });
    }
    {
        let weak_window = app_window.as_weak();
        app_window.on_reset_offline_navigation(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_active_offline_course_path("".into());
                ui.set_active_offline_course_title("".into());
                ui.set_active_offline_chapters(ModelRc::new(VecModel::default()));
                ui.set_active_offline_chapter_path("".into());
                ui.set_active_offline_chapter_title("".into());
                ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                ui.set_offline_player_status("".into());
            }
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        let media_srv = media_server.clone();
        app_window.on_open_offline_lesson(move |lesson_path, is_encrypted| {
            let path_str = lesson_path.to_string();
            let state = state.clone();
            let weak_window = weak_window.clone();
            let media_srv = media_srv.clone();

            let course_title = weak_window
                .upgrade()
                .map(|ui| ui.get_active_offline_course_title().to_string())
                .unwrap_or_default();
            let raw_name = std::path::Path::new(&path_str)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let stripped = raw_name.strip_suffix(".udeler").unwrap_or(&raw_name);
            let logical_ext = std::path::Path::new(stripped)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let stem_raw = std::path::Path::new(stripped)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| stripped.to_string());
            let stem = stem_raw
                .strip_suffix(".quiz")
                .unwrap_or(&stem_raw)
                .to_string();
            let clean_lesson = if let Some(idx) = stem.rfind(" [ID_") {
                stem[..idx].trim().to_string()
            } else {
                stem
            };
            let is_video = matches!(
                logical_ext.as_str(),
                "mp4" | "webm" | "mov" | "m4v" | "mkv" | "ts"
            );

            // Update Discord Rich Presence with the lesson currently being studied
            {
                let st_rpc = state.clone();
                let c_title = course_title.clone();
                let l_title = clean_lesson.clone();
                tokio::spawn(async move {
                    let s = st_rpc.lock().await;
                    s.discord_rpc
                        .set_activity(discord::PresenceActivity::StudyingOffline {
                            course_title: c_title,
                            lesson_title: l_title,
                        });
                });
            }

            let lec_id = tools::extract_lecture_id_tag(&path_str).unwrap_or(0);

            // For videos: use Udeler's built-in authenticated streaming player (zero-temp Vault
            // streaming, .vtt captions, and automatic second-by-second timestamp resume!).
            if is_video {
                if let Some(srv) = media_srv {
                    let st_p = state.clone();
                    tokio::spawn(async move {
                        let (start_secs, accent_hex) = {
                            let s = st_p.lock().await;
                            let start = if lec_id > 0 {
                                s.settings
                                    .watch_progress
                                    .get(&lec_id)
                                    .map(|p| p.position_secs)
                                    .unwrap_or(0)
                            } else {
                                0
                            };
                            (start, theme_accent_hex(s.settings.theme_preset).to_string())
                        };
                        let file_path = PathBuf::from(&path_str);
                        let sub_path_clone = file_path.clone();
                        let subtitles = tokio::task::spawn_blocking(move || {
                            player::find_matching_subtitles(&sub_path_clone)
                        })
                        .await
                        .unwrap_or_default();

                        let url = srv
                            .register_session(player::PlayerMediaSession {
                                file_path,
                                title: clean_lesson,
                                course_title,
                                lecture_id: lec_id,
                                is_encrypted,
                                start_secs,
                                accent_hex,
                                subtitles,
                            })
                            .await;
                        player::LocalMediaServer::launch_player_window(&url);
                    });
                    return;
                }
            }

            // Non-video: mark watched and open Articles/Quizzes directly inside the native in-app reader
            if lec_id > 0 {
                let st_w = state.clone();
                let weak_w = weak_window.clone();
                tokio::spawn(async move {
                    {
                        let mut s = st_w.lock().await;
                        s.settings.mark_lecture_watched(lec_id, true);
                        let _ = s.settings.save();
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_w.upgrade() {
                            let model = ui.get_active_offline_lessons();
                            for i in 0..model.row_count() {
                                if let Some(mut row) = model.row_data(i) {
                                    if row.lecture_id == lec_id as i32 && !row.is_watched {
                                        row.is_watched = true;
                                        row.progress = 1.0;
                                        model.set_row_data(i, row);
                                    }
                                }
                            }
                        }
                    });
                });
            }

            let is_readable_doc = matches!(logical_ext.as_str(), "html" | "htm" | "md" | "txt");
            if is_readable_doc {
                let st_doc = state.clone();
                let weak_art = weak_window.clone();
                let title_art = clean_lesson.clone();
                let sub_art = if is_encrypted {
                    format!("{}  •  AES-256 Vault", course_title)
                } else {
                    course_title.clone()
                };
                let p_art = path_str.clone();
                tokio::spawn(async move {
                    let p_read = PathBuf::from(&p_art);
                    let raw_res = tokio::task::spawn_blocking(move || {
                        let bytes = if is_encrypted {
                            udeler_downloader::downloader::decrypt_vault_to_bytes(&p_read)
                                .map_err(|e| e.to_string())?
                        } else {
                            std::fs::read(&p_read).map_err(|e| e.to_string())?
                        };
                        Ok::<String, String>(String::from_utf8_lossy(&bytes).to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));

                    if let Ok(ref raw) = raw_res {
                        if let Some(mut quiz) = player::parse_offline_quiz_html(raw) {
                            if quiz.title.trim().is_empty() || quiz.title == "Quiz" {
                                quiz.title = title_art.clone();
                            }
                            let sess = ActiveQuizSession::new(quiz, sub_art.clone());
                            let sess_for_ui = sess.clone();
                            {
                                let mut s = st_doc.lock().await;
                                s.active_quiz = Some(sess);
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_art.upgrade() {
                                    apply_quiz_session_to_ui(&ui, &sess_for_ui);
                                    ui.set_show_quiz_modal(true);
                                }
                            });
                            return;
                        }
                    }

                    let (body_txt, ext_url) = match raw_res {
                        Ok(raw) => player::html_to_readable_text(&raw),
                        Err(e) => (format!("Could not read file: {}", e), None),
                    };

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_art.upgrade() {
                            ui.set_article_reader_title(title_art.into());
                            ui.set_article_reader_subtitle(sub_art.into());
                            ui.set_article_reader_body(body_txt.into());
                            ui.set_article_reader_url(ext_url.unwrap_or_default().into());
                            ui.set_article_reader_path(p_art.into());
                            ui.set_article_reader_encrypted(is_encrypted);
                            ui.set_show_article_reader(true);
                        }
                    });
                });
                return;
            }

            if !is_encrypted {
                open_local_file_safely(std::path::Path::new(&path_str));
                return;
            }

            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_offline_player_status("Decrypting Vault file...".into());
            }

            tokio::spawn(async move {
                let enc_path = PathBuf::from(&path_str);
                let session_dir = match tools::create_private_playback_session_dir() {
                    Ok(d) => d,
                    Err(e) => {
                        let msg = format!("Failed to create private playback directory: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_offline_player_status(msg.into());
                            }
                        });
                        return;
                    }
                };
                let dest_path = session_dir.join(build_unique_playback_filename(&enc_path));

                let status_msg =
                    match udeler_downloader::downloader::decrypt_vault_file(&enc_path, &dest_path)
                        .await
                    {
                        Ok(()) => {
                            open_local_file_safely(&dest_path);
                            String::new()
                        }
                        Err(e) => format!("Vault decryption failed: {}", e),
                    };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_offline_player_status(status_msg.into());
                    }
                });
            });
        });
    }
    {
        let weak_window = app_window.as_weak();
        app_window.on_open_offline_lesson_external(move |lesson_path, is_encrypted| {
            let path_str = lesson_path.to_string();
            if !is_encrypted {
                open_local_file_safely(std::path::Path::new(&path_str));
                return;
            }
            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_offline_player_status("Decrypting Vault file for external player...".into());
            }
            tokio::spawn(async move {
                let enc_path = PathBuf::from(&path_str);
                let session_dir = match tools::create_private_playback_session_dir() {
                    Ok(d) => d,
                    Err(e) => {
                        let msg = format!("Failed to create private playback directory: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_offline_player_status(msg.into());
                            }
                        });
                        return;
                    }
                };
                let dest_path = session_dir.join(build_unique_playback_filename(&enc_path));

                let status_msg =
                    match udeler_downloader::downloader::decrypt_vault_file(&enc_path, &dest_path)
                        .await
                    {
                        Ok(()) => {
                            open_local_file_safely(&dest_path);
                            String::new()
                        }
                        Err(e) => format!("Vault decryption failed: {}", e),
                    };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_offline_player_status(status_msg.into());
                    }
                });
            });
        });
    }
    // Interactive in-app Quiz modal callbacks
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_quiz_toggle_option(move |opt_idx| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let idx = opt_idx.max(0) as usize;
            tokio::spawn(async move {
                let mut s = state.lock().await;
                if let Some(ref mut sess) = s.active_quiz {
                    let qi = sess.current_index;
                    if !sess.answered.get(qi).copied().unwrap_or(false) {
                        let multi = sess
                            .quiz
                            .questions
                            .get(qi)
                            .map(|q| q.multi_select)
                            .unwrap_or(false);
                        if let Some(sel) = sess.selections.get_mut(qi) {
                            if multi {
                                if let Some(pos) = sel.iter().position(|&x| x == idx) {
                                    sel.remove(pos);
                                } else {
                                    sel.push(idx);
                                }
                            } else {
                                sel.clear();
                                sel.push(idx);
                            }
                        }
                    }
                }
                let snap = s.active_quiz.clone();
                drop(s);
                if let Some(sess) = snap {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            apply_quiz_session_to_ui(&ui, &sess);
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_quiz_check_answer(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let mut s = state.lock().await;
                if let Some(ref mut sess) = s.active_quiz {
                    let qi = sess.current_index;
                    if let Some(flag) = sess.answered.get_mut(qi) {
                        *flag = true;
                    }
                }
                let snap = s.active_quiz.clone();
                drop(s);
                if let Some(sess) = snap {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            apply_quiz_session_to_ui(&ui, &sess);
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_quiz_prev_question(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let mut s = state.lock().await;
                if let Some(ref mut sess) = s.active_quiz {
                    sess.finished = false;
                    sess.current_index = sess.current_index.saturating_sub(1);
                }
                let snap = s.active_quiz.clone();
                drop(s);
                if let Some(sess) = snap {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            apply_quiz_session_to_ui(&ui, &sess);
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_quiz_next_question(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let mut should_close = false;
                let mut s = state.lock().await;
                if let Some(ref mut sess) = s.active_quiz {
                    if sess.current_index + 1 >= sess.quiz.questions.len() {
                        let all_open_ended =
                            sess.quiz.questions.iter().all(|q| q.options.is_empty());
                        if all_open_ended {
                            should_close = true;
                        } else {
                            sess.finished = true;
                        }
                    } else {
                        sess.current_index += 1;
                    }
                }
                let snap = s.active_quiz.clone();
                drop(s);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        if should_close {
                            ui.set_show_quiz_modal(false);
                        } else if let Some(sess) = snap {
                            apply_quiz_session_to_ui(&ui, &sess);
                        }
                    }
                });
            });
        });
    }
    {
        let weak_window = app_window.as_weak();
        app_window.on_quiz_copy_text(move |target, text| {
            let target_s = target.to_string();
            let text_s = text.to_string();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let ok = tokio::task::spawn_blocking(move || {
                    arboard::Clipboard::new()
                        .and_then(|mut cb| cb.set_text(text_s))
                        .is_ok()
                })
                .await
                .unwrap_or(false);
                if ok {
                    let weak_set = weak_window.clone();
                    let target_for_set = target_s.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_set.upgrade() {
                            ui.set_quiz_copied_target(target_for_set.into());
                        }
                    });
                    tokio::time::sleep(tokio::time::Duration::from_millis(1500)).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            if ui.get_quiz_copied_target().as_str() == target_s {
                                ui.set_quiz_copied_target("".into());
                            }
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_quiz_retry(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let mut s = state.lock().await;
                if let Some(ref mut sess) = s.active_quiz {
                    let n = sess.quiz.questions.len();
                    sess.current_index = 0;
                    sess.selections = vec![Vec::new(); n];
                    sess.answered = vec![false; n];
                    sess.finished = false;
                }
                let snap = s.active_quiz.clone();
                drop(s);
                if let Some(sess) = snap {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            apply_quiz_session_to_ui(&ui, &sess);
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_quiz_review(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let mut s = state.lock().await;
                if let Some(ref mut sess) = s.active_quiz {
                    sess.finished = false;
                    sess.current_index = 0;
                }
                let snap = s.active_quiz.clone();
                drop(s);
                if let Some(sess) = snap {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            apply_quiz_session_to_ui(&ui, &sess);
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_delete_offline_file(move |file_path| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let target = PathBuf::from(file_path.as_str());
            let chapter_dir = target.parent().map(|p| p.to_path_buf());
            let course_dir = chapter_dir
                .as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf());

            tokio::spawn(async move {
                let (roots, watch_progress) = {
                    let s = state.lock().await;
                    (
                        tools::collect_all_storage_roots(&s.settings),
                        s.settings.watch_progress.clone(),
                    )
                };

                // Security guard: refuse to delete any path outside a registered storage root
                let Some(containing_root) = tools::find_containing_root(&target, &roots) else {
                    tracing::warn!("Blocked offline file delete outside registered storage roots");
                    return;
                };

                let _ = tokio::fs::remove_file(&target).await;

                // Prune now-empty chapter / course directories strictly inside containing_root
                if let Some(ref ch_dir) = chapter_dir {
                    if tools::is_strictly_inside_root(&containing_root, ch_dir) {
                        let _ = tokio::fs::remove_dir(ch_dir).await;
                    }
                }
                if let Some(ref c_dir) = course_dir {
                    if tools::is_strictly_inside_root(&containing_root, c_dir) {
                        let _ = tokio::fs::remove_dir(c_dir).await;
                    }
                }

                // Remove deleted file from its drive's .udeler-manifest.json
                let target_for_manifest = target.clone();
                let root_for_manifest = containing_root.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    udeler_core::manifest::remove_manifest_entry(
                        &root_for_manifest,
                        &target_for_manifest,
                    );
                })
                .await;

                let wp_for_courses = watch_progress.clone();
                let (courses, total_files, total_bytes) = tokio::task::spawn_blocking(move || {
                    scan_offline_library_all(&roots, &wp_for_courses)
                })
                .await
                .unwrap_or_else(|_| (Vec::new(), 0, 0));

                let ch_dir_str = chapter_dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let c_dir_str = course_dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();

                let lessons = if let Some(ch_dir) = chapter_dir {
                    tokio::task::spawn_blocking(move || {
                        scan_offline_chapter_lessons(&ch_dir, &watch_progress)
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    Vec::new()
                };

                let chapters = if let Some(c_dir) = course_dir {
                    tokio::task::spawn_blocking(move || scan_offline_course_chapters(&c_dir))
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                let lessons_empty = lessons.is_empty();
                let chapters_empty = chapters.is_empty();
                let size_text = format_bytes(total_bytes);
                let weak_for_refresh = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_offline_courses(ModelRc::new(VecModel::from(courses)));
                        ui.set_library_total_files(total_files as i32);
                        ui.set_library_total_size_text(size_text.into());
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::from(lessons)));
                        ui.set_active_offline_chapters(ModelRc::new(VecModel::from(chapters)));
                        if lessons_empty
                            && !ch_dir_str.is_empty()
                            && ui.get_active_offline_chapter_path().as_str() == ch_dir_str
                        {
                            ui.set_active_offline_chapter_path("".into());
                            ui.set_active_offline_chapter_title("".into());
                        }
                        if chapters_empty
                            && !c_dir_str.is_empty()
                            && ui.get_active_offline_course_path().as_str() == c_dir_str
                        {
                            ui.set_active_offline_course_path("".into());
                            ui.set_active_offline_course_title("".into());
                            ui.set_active_offline_chapter_path("".into());
                            ui.set_active_offline_chapter_title("".into());
                        }
                    }
                });
                refresh_course_downloaded_flags(state, weak_for_refresh);
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_delete_all_offline_files(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_deleting_all_downloads(true);
            }
            tokio::spawn(async move {
                let (roots, qm_opt) = {
                    let s = state.lock().await;
                    (
                        tools::collect_all_storage_roots(&s.settings),
                        s.queue_manager.clone(),
                    )
                };

                let roots_for_delete = roots.clone();
                let (remaining_courses, remaining_files, remaining_bytes) =
                    tokio::task::spawn_blocking(move || {
                        let empty_wp = HashMap::new();

                        // Safely remove ONLY Udeler-owned files (manifest entries & Udeler-marked
                        // files) so unrelated user files in a shared folder are never deleted.
                        for (_, root) in &roots_for_delete {
                            if tools::is_dangerous_storage_root(root) {
                                tracing::warn!(
                                    root = %root.display(),
                                    "Storage root is a top-level user/system folder; restricting Delete All strictly to Udeler-marked files"
                                );
                            }
                            delete_udeler_files_in_root(root);
                        }

                        scan_offline_library_all(&roots_for_delete, &empty_wp)
                    })
                    .await
                    .unwrap_or_else(|_| (Vec::new(), 0, 0));

                if let Some(qm) = qm_opt {
                    qm.clear_completed().await;
                }

                let size_text = format_bytes(remaining_bytes);
                let weak_for_refresh = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_is_deleting_all_downloads(false);
                        ui.set_show_delete_all_modal(false);
                        ui.set_offline_courses(ModelRc::new(VecModel::from(remaining_courses)));
                        ui.set_library_total_files(remaining_files as i32);
                        ui.set_library_total_size_text(size_text.into());
                        ui.set_active_offline_course_path("".into());
                        ui.set_active_offline_course_title("".into());
                        ui.set_active_offline_chapters(ModelRc::new(VecModel::default()));
                        ui.set_active_offline_chapter_path("".into());
                        ui.set_active_offline_chapter_title("".into());
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                    }
                });
                refresh_course_downloaded_flags(state, weak_for_refresh);
            });
        });
    }

    // File dialog directory selection handlers
    {
        let weak_window = app_window.as_weak();
        app_window.on_browse_download_path(move || {
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                if let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await {
                    let path_str = folder.path().to_string_lossy().to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_setting_download_path(path_str.into());
                            ui.set_has_unsaved_settings(true);
                        }
                    });
                }
            });
        });
    }
    {
        let weak_window = app_window.as_weak();
        app_window.on_browse_profile_custom_path(move || {
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                if let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await {
                    let path_str = folder.path().to_string_lossy().to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_setting_profile_custom_path(path_str.into());
                            ui.set_has_unsaved_settings(true);
                        }
                    });
                }
            });
        });
    }

    // Settings persistence handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_save_settings(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();

            if let Some(ui) = weak_window.upgrade() {
                let download_path = PathBuf::from(ui.get_setting_download_path().as_str());
                let storage_mode = DownloadStorageMode::from_index(ui.get_setting_storage_mode());
                let prof_custom_str = ui.get_setting_profile_custom_path().trim().to_string();
                let prof_custom_path = if prof_custom_str.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(prof_custom_str))
                };
                let video_quality = ui.get_setting_video_quality().to_string();
                let max_concurrency = ui.get_setting_max_concurrency().max(1) as usize;
                let speed_limit = ui.get_setting_speed_limit_kb();
                let speed_limit_kb = if speed_limit > 0 {
                    Some(speed_limit as u64)
                } else {
                    None
                };
                let skip_subs = ui.get_setting_skip_subtitles();
                let skip_attach = ui.get_setting_skip_attachments();
                let auto_retry = ui.get_setting_auto_retry();
                let sched_en = ui.get_setting_schedule_enabled();
                let sched_start = ui.get_setting_schedule_start().to_string();
                let sched_end = ui.get_setting_schedule_end().to_string();
                let close_tray = ui.get_setting_close_to_tray();
                let discord_en = ui.get_setting_discord_rpc_enabled();
                let discord_priv = ui.get_setting_discord_rpc_privacy();
                let vault_mode = ui.get_setting_vault_mode();
                let allow_insecure_vault = ui.get_setting_allow_insecure_vault();

                tokio::spawn(async move {
                    let mut s = state.lock().await;
                    s.settings.download_path = download_path;
                    s.settings.storage_mode = storage_mode;
                    s.settings.set_active_profile_custom_path(prof_custom_path);
                    s.settings.video_quality = video_quality;
                    s.settings.max_concurrent_downloads = max_concurrency;
                    s.settings.speed_limit_kb = speed_limit_kb;
                    s.settings.skip_subtitles = skip_subs;
                    s.settings.skip_attachments = skip_attach;
                    s.settings.auto_retry = auto_retry;
                    s.settings.schedule_enabled = sched_en;
                    s.settings.schedule_start = sched_start.clone();
                    s.settings.schedule_end = sched_end.clone();
                    s.settings.close_to_tray = close_tray;
                    s.settings.discord_rpc_enabled = discord_en;
                    s.settings.discord_rpc_privacy = discord_priv;
                    s.settings.vault_mode = vault_mode;
                    s.settings.allow_insecure_headless_vault = allow_insecure_vault;
                    Vault::set_allow_legacy_key_writes(allow_insecure_vault);
                    s.discord_rpc.set_config(discord_en, discord_priv);
                    s.limiter.set_limit_kb(speed_limit_kb);
                    if let Some(qm) = &s.queue_manager {
                        qm.set_concurrency(max_concurrency).await;
                        qm.set_schedule(sched_en, sched_start, sched_end).await;
                    }
                    let _ = s.settings.save();
                    let def_path_str = s
                        .settings
                        .resolve_effective_download_path()
                        .to_string_lossy()
                        .to_string();
                    let gc_stats =
                        tools::compute_gc_stats(&s.settings.resolve_effective_download_path());
                    let gc_text = format_bytes(gc_stats.staging_bytes + gc_stats.cache_bytes);

                    let weak_sync = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_has_unsaved_settings(false);
                            ui.set_default_storage_path_display(def_path_str.into());
                            ui.set_settings_save_status("Settings Saved Successfully!".into());
                            ui.set_gc_reclaimable_text(gc_text.into());
                        }
                    });
                    drop(s);
                    spawn_immediate_offline_library_sync(state, weak_sync);
                });
            }
        });
    }

    // Unsaved settings navigation guard handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_confirm_discard_settings(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let saved = state.lock().await.settings.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_setting_discord_rpc_enabled(saved.discord_rpc_enabled);
                        ui.set_setting_discord_rpc_privacy(saved.discord_rpc_privacy);
                        ui.set_setting_close_to_tray(saved.close_to_tray);
                        ui.set_setting_vault_mode(saved.vault_mode);
                        ui.set_setting_allow_insecure_vault(
                            saved.allow_insecure_headless_vault
                                || Vault::env_allows_insecure_vault(),
                        );
                        ui.set_show_unsaved_dialog(false);
                        ui.set_has_unsaved_settings(false);
                        let target = ui.get_pending_tab_switch();
                        ui.set_active_tab(target);
                        ui.invoke_active_tab_changed(target);
                    }
                });
            });
        });
    }
    {
        let weak_window = app_window.as_weak();
        app_window.on_cancel_discard_settings(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_show_unsaved_dialog(false);
            }
        });
    }

    // External hyperlink dispatch handler (strictly allows only http:// and https://)
    {
        app_window.on_open_external_url(move |url| {
            open_safe_http_url(url.as_str());
        });
    }

    // Release update check handler (honors Experimental Beta Update Channel ONLY when online-verified)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        let rel_cache = startup_release.clone();
        app_window.on_check_for_updates(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let rel_cache = rel_cache.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_checking_updates(true);
                ui.set_update_status_text("Checking GitHub for updates...".into());
            }

            tokio::spawn(async move {
                let allow_prereleases =
                    verify_experimental_feature_online(&state, &weak_window, |s| {
                        s.exp_beta_updates
                    })
                    .await
                    .is_ok();
                let current_version = env!("CARGO_PKG_VERSION");
                let (status_text, is_available, release_url) =
                    match updater::fetch_latest_github_release(allow_prereleases).await {
                        Ok(rel) => {
                            let cur_v = updater::parse_semver_version(current_version);
                            let fetched_v = updater::parse_semver_version(&rel.tag_name);
                            let tag = rel.tag_name.clone();
                            let html_url = rel.html_url.clone();
                            *rel_cache.lock().await = Some(rel);

                            if updater::is_newer_release_version_with_channel(
                                current_version,
                                &tag,
                                allow_prereleases,
                            ) {
                                let suffix = if allow_prereleases && tag.contains('-') {
                                    " (Beta channel)"
                                } else {
                                    ""
                                };
                                (
                                    format!("Udeler Reborn {}{} is available!", tag, suffix),
                                    true,
                                    html_url,
                                )
                            } else if cur_v.is_some() && fetched_v.is_some() && cur_v > fetched_v {
                                (
                                    format!(
                                        "Running pre-release v{} (latest public: {}).",
                                        current_version, tag
                                    ),
                                    false,
                                    html_url,
                                )
                            } else {
                                (
                                    format!(
                                        "Udeler Reborn v{} is the latest version available.",
                                        current_version
                                    ),
                                    false,
                                    html_url,
                                )
                            }
                        }
                        Err(e) => (format!("Update check failed: {}", e), false, String::new()),
                    };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_is_checking_updates(false);
                        ui.set_update_status_text(status_text.into());
                        ui.set_update_available(is_available);
                        ui.set_update_release_url(release_url.into());
                    }
                });
            });
        });
    }

    // Install available update handler (self-updates binary and restarts, or opens release page)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        let rel_cache = startup_release.clone();
        app_window.on_install_update(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let rel_cache = rel_cache.clone();

            tokio::spawn(async move {
                let allow_prereleases =
                    verify_experimental_feature_online(&state, &weak_window, |s| {
                        s.exp_beta_updates
                    })
                    .await
                    .is_ok();
                let rel_opt = match rel_cache.lock().await.clone() {
                    Some(r) => Some(r),
                    None => updater::fetch_latest_github_release(allow_prereleases)
                        .await
                        .ok(),
                };

                let Some(rel) = rel_opt else {
                    return;
                };

                if rel.download_asset_url.is_some() && rel.checksums_url.is_some() {
                    let w_start = weak_window.clone();
                    let tag = rel.tag_name.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w_start.upgrade() {
                            ui.set_is_checking_updates(true);
                            ui.set_update_status_text(
                                format!("Downloading update {}...", tag).into(),
                            );
                        }
                    });

                    let w_prog = weak_window.clone();
                    let tag_prog = rel.tag_name.clone();
                    match updater::download_and_apply_self_update(
                        &rel,
                        allow_prereleases,
                        move |pct| {
                            let w = w_prog.clone();
                            let t = tag_prog.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() {
                                    ui.set_update_status_text(
                                        format!(
                                            "Downloading update {} ({:.0}%)...",
                                            t,
                                            pct * 100.0
                                        )
                                        .into(),
                                    );
                                }
                            });
                        },
                    )
                    .await
                    {
                        Ok(()) => {
                            let w_done = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w_done.upgrade() {
                                    ui.set_update_status_text("Restarting Udeler Reborn...".into());
                                }
                            });
                            tokio::time::sleep(tokio::time::Duration::from_millis(350)).await;
                            if let Ok(exe) = updater::resolve_self_update_target() {
                                let _ = std::process::Command::new(exe).spawn();
                            }
                            std::process::exit(0);
                        }
                        Err(err) => {
                            let w_err = weak_window.clone();
                            let url = rel.html_url.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w_err.upgrade() {
                                    ui.set_is_checking_updates(false);
                                    ui.set_update_status_text(
                                        format!(
                                            "Auto-update failed ({}). Opening release page...",
                                            err
                                        )
                                        .into(),
                                    );
                                }
                            });
                            if !url.is_empty() {
                                open_safe_http_url(&url);
                            }
                        }
                    }
                } else if !rel.html_url.is_empty() {
                    open_safe_http_url(&rel.html_url);
                }
            });
        });
    }

    // Local Library & Transcript Search Modal handlers (Ctrl+K)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_open_local_search(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_local_search_query("".into());
                ui.set_search_title_results(ModelRc::new(VecModel::default()));
                ui.set_search_category_results(ModelRc::new(VecModel::default()));
                ui.set_search_transcript_results(ModelRc::new(VecModel::default()));
                ui.set_is_searching_local(true);
                ui.set_show_search_modal(true);
            }

            tokio::spawn(async move {
                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                let docs = tokio::task::spawn_blocking(move || {
                    let mut all_docs = Vec::new();
                    for (_, root) in &roots {
                        all_docs.extend(rebuild_local_search_index(root));
                    }
                    all_docs
                })
                .await
                .unwrap_or_default();
                state.lock().await.search_index = docs;

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_is_searching_local(false);
                        let q = ui.get_local_search_query().to_string();
                        if !q.trim().is_empty() {
                            ui.invoke_local_search_query_changed(q.into());
                        }
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_local_search_query_changed(move |query| {
            let q = query.to_string();
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (title_matches, category_matches, transcript_matches) = {
                    let s = state.lock().await;
                    query_local_search(&s.search_index, &q)
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_search_title_results(ModelRc::new(VecModel::from(title_matches)));
                        ui.set_search_category_results(ModelRc::new(VecModel::from(
                            category_matches,
                        )));
                        ui.set_search_transcript_results(ModelRc::new(VecModel::from(
                            transcript_matches,
                        )));
                    }
                });
            });
        });
    }

    // Course Pinning handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_toggle_pin_course(move |course_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (courses, all_roots, pinned_ids, new_counts) = {
                    let mut s = state.lock().await;
                    s.settings.toggle_pin_course(course_id as u64);
                    let _ = s.settings.save();
                    (
                        s.all_courses.clone(),
                        tools::collect_all_storage_roots(&s.settings),
                        s.settings.pinned_course_ids.clone(),
                        s.settings.course_new_lecture_counts.clone(),
                    )
                };
                let courses_for_thumbs = courses.clone();
                let weak_inner = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_inner.upgrade() {
                        let q = ui.get_search_query().to_string().trim().to_lowercase();
                        let filtered: Vec<UdemyCourse> = if q.is_empty() {
                            courses
                        } else {
                            courses
                                .into_iter()
                                .filter(|c| c.title.to_lowercase().contains(&q))
                                .collect()
                        };
                        let items =
                            to_course_items(&filtered, &all_roots, &pinned_ids, &new_counts);
                        ui.set_courses(ModelRc::new(VecModel::from(items)));
                    }
                });
                spawn_thumbnail_loader(weak_window, courses_for_thumbs);
            });
        });
    }

    // Queue Reordering & Prioritization handlers
    {
        let state = state.clone();
        app_window.on_move_queue_item(move |lecture_id, delta| {
            let state = state.clone();
            tokio::spawn(async move {
                if let Some(qm) = state.lock().await.queue_manager.clone() {
                    qm.move_item(lecture_id as u64, delta).await;
                }
            });
        });
    }
    {
        let state = state.clone();
        app_window.on_prioritize_queue_item(move |lecture_id| {
            let state = state.clone();
            tokio::spawn(async move {
                if let Some(qm) = state.lock().await.queue_manager.clone() {
                    qm.prioritize_item(lecture_id as u64).await;
                }
            });
        });
    }

    // Show Item in File Manager handler
    {
        app_window.on_show_in_folder(move |file_path| {
            let p = PathBuf::from(file_path.as_str());
            tools::reveal_in_file_manager(&p);
        });
    }

    // Watch Progress Toggle handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_toggle_lesson_watched(move |lecture_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let new_val = {
                    let mut s = state.lock().await;
                    let currently = s.settings.is_lecture_watched(lecture_id as u64);
                    s.settings
                        .mark_lecture_watched(lecture_id as u64, !currently);
                    let _ = s.settings.save();
                    !currently
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        let model = ui.get_active_offline_lessons();
                        for i in 0..model.row_count() {
                            if let Some(mut row) = model.row_data(i) {
                                if row.lecture_id == lecture_id {
                                    row.is_watched = new_val;
                                    model.set_row_data(i, row);
                                }
                            }
                        }
                    }
                });
            });
        });
    }

    // Library Health / SHA-256 Integrity Scanner handlers
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_run_health_scan(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_scanning_health(true);
                ui.set_health_scanned_files(0);
                ui.set_health_total_files(0);
                ui.set_health_progress(0.0);
                ui.set_health_current_file("Discovering files across online drives...".into());
                ui.set_health_verified_bytes_text("0 B".into());
                ui.set_health_baseline_indexed(0);
                ui.set_integrity_issues(ModelRc::new(VecModel::default()));
            }
            tokio::spawn(async move {
                let (roots, enrolled_courses) = {
                    let s = state.lock().await;
                    (
                        tools::collect_all_storage_roots(&s.settings),
                        s.all_courses.clone(),
                    )
                };

                let weak_prog = weak_window.clone();
                let report = tokio::task::spawn_blocking(move || {
                    let mut last_emit = std::time::Instant::now()
                        .checked_sub(std::time::Duration::from_millis(200))
                        .unwrap_or_else(std::time::Instant::now);
                    tools::scan_library_health_all_with_progress(&roots, |prog| {
                        let is_last = prog.scanned_files == prog.total_files;
                        if is_last || last_emit.elapsed() >= std::time::Duration::from_millis(80) {
                            last_emit = std::time::Instant::now();
                            let w = weak_prog.clone();
                            let pct = if prog.total_files > 0 {
                                (prog.scanned_files as f32) / (prog.total_files as f32)
                            } else {
                                1.0
                            };
                            let bytes_txt = format_bytes(prog.verified_bytes);
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() {
                                    ui.set_health_scanned_files(prog.scanned_files as i32);
                                    ui.set_health_total_files(prog.total_files as i32);
                                    ui.set_health_progress(pct);
                                    ui.set_health_current_file(prog.current_file.into());
                                    ui.set_health_verified_bytes_text(bytes_txt.into());
                                }
                            });
                        }
                    })
                })
                .await
                .unwrap_or_default();

                let ui_issues: Vec<IntegrityIssueItem> = report
                    .issues
                    .into_iter()
                    .map(|iss| {
                        let resolved_course_id = iss.course_id.or_else(|| {
                            enrolled_courses
                                .iter()
                                .find(|c| {
                                    udeler_downloader::downloader::sanitize_filename(&c.title)
                                        == iss.course_name
                                })
                                .map(|c| c.id)
                        });
                        let can_repair = resolved_course_id.is_some()
                            && iss.lecture_id.is_some()
                            && iss.issue_tag != "DRM MANIFEST";
                        IntegrityIssueItem {
                            file_name: iss.file_name.into(),
                            course_name: iss.course_name.into(),
                            volume_name: iss.volume_name.into(),
                            path: iss.path.to_string_lossy().to_string().into(),
                            issue_reason: iss.issue_reason.into(),
                            issue_tag: iss.issue_tag.into(),
                            size_text: format_bytes(iss.size_bytes).into(),
                            is_critical: iss.is_critical,
                            course_id: resolved_course_id.unwrap_or(0) as i32,
                            lecture_id: iss.lecture_id.unwrap_or(0) as i32,
                            can_repair,
                        }
                    })
                    .collect();

                let verified_bytes_txt = format_bytes(report.verified_bytes);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_integrity_issues(ModelRc::new(VecModel::from(ui_issues)));
                        ui.set_health_scanned_files(report.verified_files as i32);
                        ui.set_health_total_files(report.total_files as i32);
                        ui.set_health_progress(1.0);
                        ui.set_health_current_file("".into());
                        ui.set_health_verified_bytes_text(verified_bytes_txt.into());
                        ui.set_health_drives_count(report.drives_scanned.max(1) as i32);
                        ui.set_health_baseline_indexed(report.baseline_indexed as i32);
                        ui.set_health_has_scanned(true);
                        ui.set_is_scanning_health(false);
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_repair_integrity_issue(move |course_id, lecture_id, path_str| {
            let target = PathBuf::from(path_str.as_str());
            let cid = course_id as u64;
            let lid = lecture_id as u64;
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let _ = tokio::fs::remove_file(&target).await;
                let (client_opt, qm_opt, settings, course_title, roots) = {
                    let s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == cid)
                        .map(|c| c.title.clone())
                        .unwrap_or_else(|| format!("Course_{}", cid));
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        s.settings.clone(),
                        title,
                        tools::collect_all_storage_roots(&s.settings),
                    )
                };
                let t_manifest = target.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for (_, root) in &roots {
                        if t_manifest.starts_with(root) {
                            udeler_core::manifest::remove_manifest_entry(root, &t_manifest);
                        }
                    }
                })
                .await;

                if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                    queue_single_lecture_download(&client, &qm, &settings, cid, &course_title, lid)
                        .await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_show_health_modal(false);
                            ui.set_downloads_subtab(0);
                            ui.set_active_tab(1);
                        }
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_delete_integrity_issue(move |path_str| {
            let target = PathBuf::from(path_str.as_str());
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                // Security guard: never delete paths outside registered storage roots
                let Some(containing_root) = tools::find_containing_root(&target, &roots) else {
                    tracing::warn!("Blocked integrity delete outside registered storage roots");
                    return;
                };
                let _ = tokio::fs::remove_file(&target).await;
                let t_manifest = target.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    udeler_core::manifest::remove_manifest_entry(&containing_root, &t_manifest);
                })
                .await;
                let weak_ref = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.invoke_run_health_scan();
                        ui.invoke_scan_offline_library();
                    }
                });
                refresh_course_downloaded_flags(state, weak_ref);
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_clean_all_integrity_issues(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                let (deleted_cnt, quarantined_cnt) = tokio::task::spawn_blocking(move || {
                    let issues = tools::scan_library_health_all(&roots);
                    let mut deleted = 0usize;
                    let mut quarantined = 0usize;
                    for iss in issues {
                        let Some(containing_root) =
                            tools::find_containing_root(&iss.path, &roots)
                        else {
                            continue;
                        };
                        // Quarantine hash/size mismatches instead of permanently deleting so
                        // user-edited or re-muxed videos are never lost unexpectedly.
                        if iss.issue_tag == "HASH MISMATCH" || iss.issue_tag == "SIZE MISMATCH" {
                            if tools::quarantine_file(&containing_root, &iss.path).is_ok() {
                                quarantined += 1;
                                udeler_core::manifest::remove_manifest_entry(
                                    &containing_root,
                                    &iss.path,
                                );
                            }
                        } else if std::fs::remove_file(&iss.path).is_ok() {
                            deleted += 1;
                            udeler_core::manifest::remove_manifest_entry(
                                &containing_root,
                                &iss.path,
                            );
                        }
                    }
                    (deleted, quarantined)
                })
                .await
                .unwrap_or((0, 0));
                let weak_ref = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        if quarantined_cnt > 0 {
                            ui.set_maintenance_status_text(
                                format!(
                                    "Removed {} broken file(s); quarantined {} modified file(s) to .udeler-quarantine.",
                                    deleted_cnt, quarantined_cnt
                                )
                                .into(),
                            );
                        }
                        ui.invoke_run_health_scan();
                        ui.invoke_scan_offline_library();
                    }
                });
                refresh_course_downloaded_flags(state, weak_ref);
            });
        });
    }

    // External Storage Volumes handlers
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_register_storage_volume(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                if let Some(folder) = rfd::AsyncFileDialog::new()
                    .set_title("Select External Drive or Storage Volume Folder")
                    .pick_folder()
                    .await
                {
                    let root_path = folder.path().to_path_buf();
                    if tools::is_dangerous_storage_root(&root_path) {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_maintenance_status_text(
                                    "Please pick a dedicated subfolder (not a drive root or Home/Downloads)."
                                        .into(),
                                );
                            }
                        });
                        return;
                    }
                    let name = root_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("External Volume")
                        .to_string();
                    let vols = {
                        let mut s = state.lock().await;
                        s.settings.register_volume(name, root_path);
                        let _ = s.settings.save();
                        s.settings.volumes.clone()
                    };
                    let weak_sync = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_storage_volumes(ModelRc::new(VecModel::from(to_volume_items(
                                &vols,
                            ))));
                            ui.set_maintenance_status_text("External storage volume added.".into());
                        }
                    });
                    spawn_immediate_offline_library_sync(state, weak_sync);
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_remove_storage_volume(move |vol_id| {
            let vol_id_s = vol_id.to_string();
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let vols = {
                    let mut s = state.lock().await;
                    s.settings.remove_volume(&vol_id_s);
                    let _ = s.settings.save();
                    s.settings.volumes.clone()
                };
                let weak_sync = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_storage_volumes(ModelRc::new(VecModel::from(to_volume_items(
                            &vols,
                        ))));
                        ui.set_maintenance_status_text("External storage volume removed.".into());
                    }
                });
                spawn_immediate_offline_library_sync(state, weak_sync);
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_select_course_volume(move |course_id, volume_id| {
            let vol_id_str = volume_id.to_string();
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                apply_course_volume_change(state, weak_window, course_id as u64, vol_id_str).await;
            });
        });
    }

    // Unified Storage Drive Picker Modal handlers
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_open_course_drive_picker(move |course_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let cid = course_id as u64;
            tokio::spawn(async move {
                let (title, vols, def_path, mapped) = {
                    let mut s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == cid)
                        .map(|c| c.title.clone())
                        .unwrap_or_else(|| format!("Course_{}", cid));
                    let vols = to_volume_items(&s.settings.volumes);
                    let def_path = s
                        .settings
                        .resolve_effective_download_path()
                        .to_string_lossy()
                        .to_string();
                    let mapped = s
                        .settings
                        .course_volumes
                        .get(&cid)
                        .filter(|vid| {
                            s.settings
                                .volumes
                                .iter()
                                .any(|v| &v.id == *vid && v.is_online())
                        })
                        .cloned()
                        .unwrap_or_default();
                    s.pending_drive_action = Some(PendingDriveAction::ChangeCourseVolume(cid));
                    (title, vols, def_path, mapped)
                };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_storage_volumes(ModelRc::new(VecModel::from(vols)));
                        ui.set_default_storage_path_display(def_path.into());
                        ui.set_drive_picker_title("Course Storage Location".into());
                        ui.set_drive_picker_subtitle(title.into());
                        ui.set_drive_picker_action_label("Apply Storage Drive".into());
                        ui.set_drive_picker_selected_id(mapped.into());
                        ui.set_drive_picker_is_move_mode(true);
                        ui.set_show_drive_picker_modal(true);
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_confirm_drive_picker(move |volume_id| {
            let vol_id_str = volume_id.to_string();
            let state = state.clone();
            let weak_window = weak_window.clone();

            if let Some(ui) = weak_window.upgrade() {
                ui.set_show_drive_picker_modal(false);
            }

            tokio::spawn(async move {
                let action = {
                    let mut s = state.lock().await;
                    s.pending_drive_action.take()
                };

                let opt_vol = if vol_id_str.is_empty() {
                    None
                } else {
                    Some(vol_id_str.clone())
                };

                match action {
                    Some(PendingDriveAction::ChangeCourseVolume(cid)) => {
                        apply_course_volume_change(state, weak_window, cid, vol_id_str).await;
                    }
                    Some(PendingDriveAction::DownloadSingle(cid)) => {
                        let (client_opt, qm_opt, settings, course_title) = {
                            let mut s = state.lock().await;
                            s.settings.map_course_to_volume(cid, opt_vol);
                            let _ = s.settings.save();
                            let title = s
                                .all_courses
                                .iter()
                                .find(|c| c.id == cid)
                                .map(|c| c.title.clone())
                                .unwrap_or_else(|| format!("Course_{}", cid));
                            (
                                s.client.clone(),
                                s.queue_manager.clone(),
                                s.settings.clone(),
                                title,
                            )
                        };
                        if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                            let queued =
                                queue_course_downloads(&client, &qm, &settings, cid, &course_title)
                                    .await;
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    if queued > 0 {
                                        ui.set_downloads_subtab(0);
                                    } else {
                                        ui.set_downloads_subtab(1);
                                        ui.invoke_scan_offline_library();
                                    }
                                    ui.set_active_tab(1);
                                }
                            });
                        }
                    }
                    Some(PendingDriveAction::DownloadBatch(cids)) => {
                        let (client_opt, qm_opt, settings, course_targets) = {
                            let mut s = state.lock().await;
                            for &cid in &cids {
                                s.settings.map_course_to_volume(cid, opt_vol.clone());
                            }
                            let _ = s.settings.save();
                            let targets: Vec<(u64, String)> = cids
                                .into_iter()
                                .map(|cid| {
                                    let title = s
                                        .all_courses
                                        .iter()
                                        .find(|c| c.id == cid)
                                        .map(|c| c.title.clone())
                                        .unwrap_or_else(|| format!("Course_{}", cid));
                                    (cid, title)
                                })
                                .collect();
                            (
                                s.client.clone(),
                                s.queue_manager.clone(),
                                s.settings.clone(),
                                targets,
                            )
                        };
                        if let (Some(client), Some(qm)) = (client_opt, qm_opt) {
                            let mut total_queued = 0usize;
                            for (cid, course_title) in course_targets {
                                total_queued += queue_course_downloads(
                                    &client,
                                    &qm,
                                    &settings,
                                    cid,
                                    &course_title,
                                )
                                .await;
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.invoke_select_all_courses(false);
                                    if total_queued > 0 {
                                        ui.set_downloads_subtab(0);
                                    } else {
                                        ui.set_downloads_subtab(1);
                                        ui.invoke_scan_offline_library();
                                    }
                                    ui.set_active_tab(1);
                                }
                            });
                        }
                    }
                    None => {}
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_cancel_drive_picker(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_show_drive_picker_modal(false);
            }
            let state = state.clone();
            tokio::spawn(async move {
                state.lock().await.pending_drive_action = None;
            });
        });
    }

    // Storage Garbage Collector handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_run_garbage_collector(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let root_dir = state
                    .lock()
                    .await
                    .settings
                    .resolve_effective_download_path();
                let (removed, reclaimed, remaining) = tokio::task::spawn_blocking(move || {
                    let (rem, bytes) = tools::run_garbage_collector(&root_dir);
                    let stats = tools::compute_gc_stats(&root_dir);
                    (rem, bytes, stats.staging_bytes + stats.cache_bytes)
                })
                .await
                .unwrap_or((0, 0, 0));

                let msg = format!(
                    "Garbage collector cleaned {} file(s), reclaimed {}.",
                    removed,
                    format_bytes(reclaimed)
                );
                let rem_text = format_bytes(remaining);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_gc_reclaimable_text(rem_text.into());
                        ui.set_maintenance_status_text(msg.into());
                    }
                });
            });
        });
    }

    // Move Existing Downloads Folder handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_move_downloads_folder(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                if let Some(dest) = rfd::AsyncFileDialog::new()
                    .set_title("Select New Destination Folder for Existing Downloads")
                    .pick_folder()
                    .await
                {
                    let dst_path = dest.path().to_path_buf();
                    if tools::is_dangerous_storage_root(&dst_path) {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_maintenance_status_text(
                                    "Please choose a dedicated subfolder (not a drive root or Home/Downloads)."
                                        .into(),
                                );
                            }
                        });
                        return;
                    }
                    let src_path = state
                        .lock()
                        .await
                        .settings
                        .resolve_effective_download_path();

                    let w_busy = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w_busy.upgrade() {
                            ui.set_maintenance_status_text("Moving downloaded files...".into());
                        }
                    });

                    let dst_clone = dst_path.clone();
                    let move_res = tokio::task::spawn_blocking(move || {
                        tools::move_directory_contents(&src_path, &dst_clone)
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));

                    match move_res {
                        Ok(count) => {
                            {
                                let mut s = state.lock().await;
                                s.settings.download_path = dst_path.clone();
                                let _ = s.settings.save();
                            }
                            let dst_str = dst_path.to_string_lossy().to_string();
                            let msg = format!(
                                "Moved {} item(s) to {} and updated download path.",
                                count, dst_str
                            );
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_setting_download_path(dst_str.clone().into());
                                    ui.set_default_storage_path_display(dst_str.into());
                                    ui.set_has_unsaved_settings(false);
                                    ui.set_maintenance_status_text(msg.into());
                                }
                            });
                        }
                        Err(e) => {
                            let msg = format!("Failed to move downloads folder: {}", e);
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_maintenance_status_text(msg.into());
                                }
                            });
                        }
                    }
                }
            });
        });
    }

    // Export Debug Logs handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_export_debug_logs(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                if let Some(file_handle) = rfd::AsyncFileDialog::new()
                    .set_title("Save Udeler Reborn Diagnostic Logs")
                    .set_file_name("udeler-debug-logs.txt")
                    .add_filter("Text Files", &["txt"])
                    .save_file()
                    .await
                {
                    let report = {
                        let s = state.lock().await;
                        s.diag_buffer
                            .format_report(&s.settings, s.all_courses.len())
                    };
                    let save_path = file_handle.path().to_path_buf();
                    let status = match tokio::fs::write(&save_path, report).await {
                        Ok(()) => format!("Diagnostic logs saved to {}", save_path.display()),
                        Err(e) => format!("Failed to save diagnostic logs: {}", e),
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_maintenance_status_text(status.into());
                        }
                    });
                }
            });
        });
    }

    // Experimental Zone: Link Discord / GitHub Account via Browser OAuth
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_link_account(move |provider_str| {
            let Some(provider) = ExperimentalProvider::parse(&provider_str) else {
                return;
            };
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                {
                    let mut s = state.lock().await;
                    if let Some(prev) = s.experimental_link_cancel.take() {
                        let _ = prev.send(());
                    }
                    s.experimental_link_cancel = Some(cancel_tx);
                }

                let client = match ExperimentalClient::new() {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = e.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_experimental_is_linking(false);
                                ui.set_experimental_is_error(true);
                                ui.set_experimental_status_text(msg.into());
                            }
                        });
                        return;
                    }
                };

                let pending = match client.prepare_oauth_link(provider).await {
                    Ok(p) => p,
                    Err(e) => {
                        let msg = e.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_experimental_is_linking(false);
                                ui.set_experimental_is_error(true);
                                ui.set_experimental_status_text(msg.into());
                            }
                        });
                        return;
                    }
                };

                if let Err(e) = open::that(&pending.auth_url) {
                    let msg = format!("Failed to open browser for account linking: {}", e);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_experimental_is_linking(false);
                            ui.set_experimental_is_error(true);
                            ui.set_experimental_status_text(msg.into());
                        }
                    });
                    return;
                }

                let weak_wait = weak_window.clone();
                let provider_name = provider.display_name();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_wait.upgrade() {
                        ui.set_experimental_is_linking(true);
                        ui.set_experimental_is_error(false);
                        ui.set_experimental_status_text(
                            format!(
                                "Opened {} sign-in in your browser. Waiting for authorization...",
                                provider_name
                            )
                            .into(),
                        );
                    }
                });

                let res = client.complete_oauth_link(pending, cancel_rx).await;
                {
                    let mut s = state.lock().await;
                    s.experimental_link_cancel = None;
                }

                match res {
                    Ok(session) => {
                        let save_res = {
                            let mut s = state.lock().await;
                            match s.settings.set_experimental_session(
                                Vault::shared(),
                                &session.session_token,
                                &session.status.provider,
                                &session.status.username,
                            ) {
                                Ok(()) => {
                                    s.experimental_gate.record_verified(session.status.clone());
                                    if let Err(e) = s.settings.save() {
                                        Err(format!("Failed to persist settings: {}", e))
                                    } else {
                                        Ok(s.settings.experimental_zone_enabled)
                                    }
                                }
                                Err(e) => Err(e),
                            }
                        };

                        match save_res {
                            Ok(setting_enabled) => {
                                let status = session.status.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_window.upgrade() {
                                        apply_experimental_status_to_ui(&ui, &status, true);
                                        ui.set_setting_experimental_enabled(setting_enabled);
                                    }
                                });
                            }
                            Err(err_msg) => {
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak_window.upgrade() {
                                        ui.set_experimental_is_linking(false);
                                        ui.set_experimental_is_error(true);
                                        ui.set_experimental_status_text(err_msg.into());
                                    }
                                });
                            }
                        }
                    }
                    Err(ExperimentalError::Canceled) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_experimental_is_linking(false);
                                ui.set_experimental_is_error(false);
                                ui.set_experimental_status_text("Account linking canceled.".into());
                            }
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_experimental_is_linking(false);
                                ui.set_experimental_is_error(true);
                                ui.set_experimental_status_text(msg.into());
                            }
                        });
                    }
                }
            });
        });
    }

    // Experimental Zone: Cancel in-flight browser OAuth wait
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_cancel_link(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let mut s = state.lock().await;
                if let Some(tx) = s.experimental_link_cancel.take() {
                    let _ = tx.send(());
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_experimental_is_linking(false);
                    }
                });
            });
        });
    }

    // Experimental Zone: Manual or tab-switch online verification
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_verify_online(move || {
            spawn_experimental_verify(state.clone(), weak_window.clone(), false, false);
        });
    }

    // Experimental Zone: Open Terms & Liability Waiver modal (fetching live backend terms if needed)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_open_terms(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (is_linked, cached) = {
                    let s = state.lock().await;
                    (
                        s.settings.experimental_session_encrypted.is_some(),
                        s.experimental_gate.last_status().cloned(),
                    )
                };
                if !is_linked {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_experimental_terms_version(1);
                            ui.set_experimental_terms_title(FALLBACK_TERMS_TITLE.into());
                            ui.set_experimental_terms_text(FALLBACK_TERMS_TEXT.into());
                            ui.set_experimental_terms_accepted(false);
                            ui.set_show_experimental_terms_modal(true);
                        }
                    });
                } else if let Some(status) = cached {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_experimental_terms_version(status.required_terms_version as i32);
                            ui.set_experimental_terms_title(status.terms_title.into());
                            ui.set_experimental_terms_text(status.terms_text.into());
                            ui.set_experimental_terms_accepted(status.terms_accepted);
                            ui.set_show_experimental_terms_modal(true);
                        }
                    });
                } else {
                    spawn_experimental_verify(state, weak_window, true, false);
                }
            });
        });
    }

    // Experimental Zone: Record explicit Terms agreement on the backend
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_accept_terms(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (token_opt, cached_meta) = {
                    let s = state.lock().await;
                    let tok = s.settings.decrypt_experimental_session(Vault::shared());
                    let meta = s
                        .experimental_gate
                        .last_status()
                        .map(|st| (st.required_terms_version, st.terms_sha256.clone()));
                    (tok, meta)
                };

                let Some(session_token) = token_opt else {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_show_experimental_terms_modal(false);
                            ui.set_experimental_is_error(true);
                            ui.set_experimental_status_text(
                                "Please link a Discord or GitHub account first.".into(),
                            );
                        }
                    });
                    return;
                };

                let weak_spin = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_spin.upgrade() {
                        ui.set_experimental_is_verifying(true);
                        ui.set_experimental_is_error(false);
                    }
                });

                let client = match ExperimentalClient::new() {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = e.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_experimental_is_verifying(false);
                                ui.set_experimental_is_error(true);
                                ui.set_experimental_status_text(msg.into());
                            }
                        });
                        return;
                    }
                };

                // Ensure we have the exact live terms_version + terms_sha256 from the backend
                let (terms_version, terms_sha256) = match cached_meta {
                    Some((v, h)) if !h.is_empty() => (v, h),
                    _ => match client
                        .verify_status(&session_token, env!("CARGO_PKG_VERSION"))
                        .await
                    {
                        Ok(st) => (st.required_terms_version, st.terms_sha256),
                        Err(e) => {
                            let msg = e.to_string();
                            {
                                let mut s = state.lock().await;
                                s.experimental_gate.record_failure(msg.clone());
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_experimental_verified_online(false);
                                    ui.set_experimental_is_verifying(false);
                                    ui.set_experimental_is_error(true);
                                    ui.set_experimental_status_text(msg.into());
                                }
                            });
                            return;
                        }
                    },
                };

                match client
                    .accept_terms(
                        &session_token,
                        terms_version,
                        &terms_sha256,
                        env!("CARGO_PKG_VERSION"),
                    )
                    .await
                {
                    Ok(status) => {
                        {
                            let mut s = state.lock().await;
                            s.experimental_gate.record_verified(status.clone());
                            s.settings.experimental_zone_enabled = true;
                            sync_exp_unlocked_flag(&s.experimental_gate, true);
                            let _ = s.settings.save();
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                apply_experimental_status_to_ui(&ui, &status, false);
                                ui.set_setting_experimental_enabled(true);
                                ui.set_show_experimental_terms_modal(false);
                            }
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        {
                            let mut s = state.lock().await;
                            s.experimental_gate.record_failure(msg.clone());
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_experimental_verified_online(false);
                                ui.set_experimental_is_verifying(false);
                                ui.set_experimental_is_error(true);
                                ui.set_experimental_status_text(msg.into());
                            }
                        });
                    }
                }
            });
        });
    }

    // Experimental Zone: Unlink Discord / GitHub account & revoke session
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_unlink_account(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let prev_token = {
                    let mut s = state.lock().await;
                    let tok = s.settings.decrypt_experimental_session(Vault::shared());
                    s.experimental_gate.clear();
                    s.settings.clear_experimental_session();
                    sync_exp_unlocked_flag(&s.experimental_gate, false);
                    let _ = s.settings.save();
                    tok
                };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_experimental_linked(false);
                        ui.set_experimental_provider("".into());
                        ui.set_experimental_username("".into());
                        ui.set_experimental_verified_online(false);
                        ui.set_experimental_terms_accepted(false);
                        ui.set_setting_experimental_enabled(false);
                        ui.set_show_experimental_terms_modal(false);
                        ui.set_experimental_is_error(false);
                        ui.set_experimental_status_text(
                            "Account unlinked and Experimental Zone disabled.".into(),
                        );
                    }
                });

                if let Some(tok) = prev_token {
                    if let Ok(client) = ExperimentalClient::new() {
                        client.logout(&tok).await;
                    }
                }
            });
        });
    }

    // Experimental Zone: Master Enable/Disable Toggle (enforces live online verification)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_toggle_enabled(move |want_enabled| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            if !want_enabled {
                tokio::spawn(async move {
                    {
                        let mut s = state.lock().await;
                        s.settings.experimental_zone_enabled = false;
                        sync_exp_unlocked_flag(&s.experimental_gate, false);
                        let _ = s.settings.save();
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_setting_experimental_enabled(false);
                        }
                    });
                });
                return;
            }
            // Always verify online live before unlocking the Experimental Zone toggle
            spawn_experimental_verify(state, weak_window, true, true);
        });
    }

    // Experimental Zone: Individual Feature Toggles
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_set_feature(move |key, enabled| {
            let key_str = key.to_string();
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                {
                    let mut s = state.lock().await;
                    if !s
                        .experimental_gate
                        .is_unlocked(s.settings.experimental_zone_enabled)
                    {
                        return;
                    }
                    match key_str.as_str() {
                        "audio_export" => s.settings.exp_audio_export = enabled,
                        "video_compress" => s.settings.exp_video_compress = enabled,
                        "subtitle_tools" => s.settings.exp_subtitle_tools = enabled,
                        "course_notes" => s.settings.exp_course_notes = enabled,
                        "compact_grid" => s.settings.exp_compact_grid = enabled,
                        "beta_updates" => s.settings.exp_beta_updates = enabled,
                        _ => return,
                    }
                    let _ = s.settings.save();
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        match key_str.as_str() {
                            "audio_export" => ui.set_setting_exp_audio_export(enabled),
                            "video_compress" => ui.set_setting_exp_video_compress(enabled),
                            "subtitle_tools" => ui.set_setting_exp_subtitle_tools(enabled),
                            "course_notes" => ui.set_setting_exp_course_notes(enabled),
                            "compact_grid" => ui.set_setting_exp_compact_grid(enabled),
                            "beta_updates" => ui.set_setting_exp_beta_updates(enabled),
                            _ => {}
                        }
                    }
                });
            });
        });
    }

    // Experimental Zone: Browse / Clear Custom FFmpeg Binary
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_browse_ffmpeg(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                if let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title("Select FFmpeg Executable")
                    .pick_file()
                    .await
                {
                    let path = file.path().to_path_buf();
                    if path.is_absolute() && path.is_file() {
                        let display = path.to_string_lossy().to_string();
                        {
                            let mut s = state.lock().await;
                            s.settings.exp_custom_ffmpeg_path = Some(path);
                            let _ = s.settings.save();
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_window.upgrade() {
                                ui.set_setting_exp_custom_ffmpeg_path(display.into());
                            }
                        });
                    }
                }
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_experimental_clear_ffmpeg(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                {
                    let mut s = state.lock().await;
                    s.settings.exp_custom_ffmpeg_path = None;
                    let _ = s.settings.save();
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_setting_exp_custom_ffmpeg_path("".into());
                    }
                });
            });
        });
    }

    // Experimental Zone: Custom Filename Template
    {
        let state = state.clone();
        app_window.on_experimental_set_filename_template(move |tpl| {
            let tpl_str = tpl.to_string();
            let state = state.clone();
            tokio::spawn(async move {
                let mut s = state.lock().await;
                s.settings.exp_filename_template = tpl_str;
                let _ = s.settings.save();
            });
        });
    }

    // Experimental Offline Toolkit: 1. Podcast Audio Export (.m4a)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_export_course_audio(move |course_path_str| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let course_dir = PathBuf::from(course_path_str.as_str());
            tokio::spawn(async move {
                let custom_ffmpeg =
                    match verify_experimental_feature_online(&state, &weak_window, |s| {
                        s.exp_audio_export
                    })
                    .await
                    {
                        Ok(ff) => ff,
                        Err(e) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_offline_player_status(e.into());
                                }
                            });
                            return;
                        }
                    };

                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                if tools::find_containing_root(&course_dir, &roots).is_none() {
                    return;
                }

                let weak_busy = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_busy.upgrade() {
                        ui.set_exp_tool_busy(true);
                        ui.set_offline_player_status("Exporting Podcast Audio (.m4a)...".into());
                    }
                });

                let msg = match experimental_tools::export_course_audio(
                    &course_dir,
                    custom_ffmpeg.as_deref(),
                )
                .await
                {
                    Ok(m) => m,
                    Err(e) => format!("Audio export failed: {}", e),
                };

                let weak_done = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_done.upgrade() {
                        ui.set_exp_tool_busy(false);
                        ui.set_offline_player_status(msg.into());
                    }
                });
                spawn_immediate_offline_library_sync(state, weak_window);
            });
        });
    }

    // Experimental Offline Toolkit: 2. Smart Video Re-encoding / Storage Saver (H.265 720p)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_compress_course_videos(move |course_path_str| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let course_dir = PathBuf::from(course_path_str.as_str());
            tokio::spawn(async move {
                let custom_ffmpeg =
                    match verify_experimental_feature_online(&state, &weak_window, |s| {
                        s.exp_video_compress
                    })
                    .await
                    {
                        Ok(ff) => ff,
                        Err(e) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_offline_player_status(e.into());
                                }
                            });
                            return;
                        }
                    };

                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                if tools::find_containing_root(&course_dir, &roots).is_none() {
                    return;
                }

                let weak_busy = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_busy.upgrade() {
                        ui.set_exp_tool_busy(true);
                        ui.set_offline_player_status(
                            "Compressing course videos with FFmpeg (H.265 720p)...".into(),
                        );
                    }
                });

                let msg = match experimental_tools::compress_course_videos(
                    &course_dir,
                    custom_ffmpeg.as_deref(),
                )
                .await
                {
                    Ok(m) => m,
                    Err(e) => format!("Compression failed: {}", e),
                };

                let weak_done = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_done.upgrade() {
                        ui.set_exp_tool_busy(false);
                        ui.set_offline_player_status(msg.into());
                    }
                });
                spawn_immediate_offline_library_sync(state, weak_window);
            });
        });
    }

    // Experimental Offline Toolkit: 3a. Convert .vtt -> .srt
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_convert_course_vtt_to_srt(move |course_path_str| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let course_dir = PathBuf::from(course_path_str.as_str());
            tokio::spawn(async move {
                if let Err(e) = verify_experimental_feature_online(&state, &weak_window, |s| {
                    s.exp_subtitle_tools
                })
                .await
                {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_offline_player_status(e.into());
                        }
                    });
                    return;
                }

                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                if tools::find_containing_root(&course_dir, &roots).is_none() {
                    return;
                }

                let msg =
                    match experimental_tools::batch_convert_course_vtt_to_srt(&course_dir).await {
                        Ok(m) => m,
                        Err(e) => e,
                    };
                let weak_done = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_done.upgrade() {
                        ui.set_offline_player_status(msg.into());
                    }
                });
                spawn_immediate_offline_library_sync(state, weak_window);
            });
        });
    }

    // Experimental Offline Toolkit: 3b. Embed Soft-Subtitles into MP4/MKV
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_embed_course_subtitles(move |course_path_str| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let course_dir = PathBuf::from(course_path_str.as_str());
            tokio::spawn(async move {
                let custom_ffmpeg =
                    match verify_experimental_feature_online(&state, &weak_window, |s| {
                        s.exp_subtitle_tools
                    })
                    .await
                    {
                        Ok(ff) => ff,
                        Err(e) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_window.upgrade() {
                                    ui.set_offline_player_status(e.into());
                                }
                            });
                            return;
                        }
                    };

                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                if tools::find_containing_root(&course_dir, &roots).is_none() {
                    return;
                }

                let weak_busy = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_busy.upgrade() {
                        ui.set_exp_tool_busy(true);
                        ui.set_offline_player_status(
                            "Merging soft-subtitles into videos...".into(),
                        );
                    }
                });

                let msg = match experimental_tools::embed_subtitles_into_course_videos(
                    &course_dir,
                    custom_ffmpeg.as_deref(),
                )
                .await
                {
                    Ok(m) => m,
                    Err(e) => e,
                };

                let weak_done = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_done.upgrade() {
                        ui.set_exp_tool_busy(false);
                        ui.set_offline_player_status(msg.into());
                    }
                });
            });
        });
    }

    // Experimental Offline Toolkit: 3c. Export Searchable Course Transcript (.md)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_export_course_transcript(move |course_title, course_path_str| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let title = course_title.to_string();
            let course_dir = PathBuf::from(course_path_str.as_str());
            tokio::spawn(async move {
                if let Err(e) = verify_experimental_feature_online(&state, &weak_window, |s| {
                    s.exp_subtitle_tools
                })
                .await
                {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_offline_player_status(e.into());
                        }
                    });
                    return;
                }

                let roots = {
                    let s = state.lock().await;
                    tools::collect_all_storage_roots(&s.settings)
                };
                if tools::find_containing_root(&course_dir, &roots).is_none() {
                    return;
                }

                let msg = match experimental_tools::export_course_transcript_markdown(
                    &title,
                    &course_dir,
                )
                .await
                {
                    Ok((out_path, count)) => format!(
                        "Exported {} lecture transcript(s) to {}",
                        count,
                        out_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Transcript.md")
                    ),
                    Err(e) => e,
                };

                let weak_done = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_done.upgrade() {
                        ui.set_offline_player_status(msg.into());
                    }
                });
                spawn_immediate_offline_library_sync(state, weak_window);
            });
        });
    }

    // Experimental Offline Toolkit: 4. Course Notes & Bookmarks (Open, Add, Delete, Export Obsidian .md)
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_open_course_notes(move |course_title, course_path_str| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let title = course_title.to_string();
            let path = PathBuf::from(course_path_str.as_str());
            tokio::spawn(async move {
                if let Err(e) =
                    verify_experimental_feature_online(&state, &weak_window, |s| s.exp_course_notes)
                        .await
                {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_offline_player_status(e.into());
                        }
                    });
                    return;
                }

                let notes_vec = {
                    let mut s = state.lock().await;
                    s.active_notes_course_title = title.clone();
                    s.active_notes_course_path = path;
                    s.settings
                        .course_notes
                        .get(&title)
                        .cloned()
                        .unwrap_or_default()
                };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_course_notes_title(title.into());
                        ui.set_course_notes_items(ModelRc::new(VecModel::from(
                            to_course_note_items(&notes_vec),
                        )));
                        ui.set_course_notes_status("".into());
                        ui.set_show_course_notes_modal(true);
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_add_course_note(move |lecture, ts, body| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let lec_str = lecture.trim().to_string();
            let ts_str = ts.trim().to_string();
            let body_str = body.trim().to_string();
            if body_str.is_empty() {
                return;
            }
            tokio::spawn(async move {
                let notes_vec = {
                    let mut s = state.lock().await;
                    let title = s.active_notes_course_title.clone();
                    if title.is_empty() {
                        return;
                    }
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let rand_id = u64::from_le_bytes(Vault::random_bytes::<8>());
                    let note = CourseNote {
                        id: format!("note_{}_{}", now_unix, rand_id),
                        course_title: title.clone(),
                        lecture_title: lec_str,
                        timestamp_label: ts_str,
                        body: body_str,
                        created_at_unix: now_unix,
                    };
                    let entry = s.settings.course_notes.entry(title).or_default();
                    entry.push(note);
                    let list = entry.clone();
                    let _ = s.settings.save();
                    list
                };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_course_notes_items(ModelRc::new(VecModel::from(
                            to_course_note_items(&notes_vec),
                        )));
                        ui.set_course_notes_status("Note saved.".into());
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_delete_course_note(move |note_id| {
            let state = state.clone();
            let weak_window = weak_window.clone();
            let id_str = note_id.to_string();
            tokio::spawn(async move {
                let notes_vec = {
                    let mut s = state.lock().await;
                    let title = s.active_notes_course_title.clone();
                    if let Some(list) = s.settings.course_notes.get_mut(&title) {
                        list.retain(|n| n.id != id_str);
                        let cloned = list.clone();
                        let _ = s.settings.save();
                        cloned
                    } else {
                        Vec::new()
                    }
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_course_notes_items(ModelRc::new(VecModel::from(
                            to_course_note_items(&notes_vec),
                        )));
                    }
                });
            });
        });
    }
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_exp_export_course_notes_markdown(move || {
            let state = state.clone();
            let weak_window = weak_window.clone();
            tokio::spawn(async move {
                let (title, notes_vec) = {
                    let s = state.lock().await;
                    let t = s.active_notes_course_title.clone();
                    let n = s.settings.course_notes.get(&t).cloned().unwrap_or_default();
                    (t, n)
                };
                let default_name = format!(
                    "{} - Notes.md",
                    udeler_downloader::downloader::sanitize_filename(&title)
                );
                if let Some(file_handle) = rfd::AsyncFileDialog::new()
                    .set_title("Export Obsidian / Markdown Course Notes")
                    .set_file_name(&default_name)
                    .add_filter("Markdown", &["md"])
                    .save_file()
                    .await
                {
                    let md = experimental_tools::format_course_notes_markdown(&title, &notes_vec);
                    let status = match tokio::fs::write(file_handle.path(), md).await {
                        Ok(()) => format!("Exported notes to {}", file_handle.path().display()),
                        Err(e) => format!("Failed to export notes: {}", e),
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_course_notes_status(status.into());
                        }
                    });
                }
            });
        });
    }

    // Tab change handler for live Discord Rich Presence activity sync
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_active_tab_changed(move |tab| {
            let (is_downloading, subtab, offline_count) = weak_window
                .upgrade()
                .map(|ui| {
                    (
                        ui.get_active_downloads_count() > 0 || ui.get_pending_downloads_count() > 0,
                        ui.get_downloads_subtab(),
                        ui.get_offline_courses().row_count(),
                    )
                })
                .unwrap_or((false, 0, 0));

            if tab == 1 {
                spawn_immediate_offline_library_sync(state.clone(), weak_window.clone());
            }

            if is_downloading {
                return;
            }

            let state = state.clone();
            tokio::spawn(async move {
                let s = state.lock().await;
                let act = match tab {
                    1 if subtab == 1 => discord::PresenceActivity::BrowsingOffline {
                        offline_course_count: offline_count,
                    },
                    2 => discord::PresenceActivity::InSettings,
                    _ => discord::PresenceActivity::BrowsingCourses {
                        course_count: s.all_courses.len(),
                    },
                };
                s.discord_rpc.set_activity(act);
            });
        });
    }

    // Initialize native system tray on the main UI thread right after the event loop starts
    // (required for macOS AppKit NSStatusBar & Windows Win32, uses pure-Rust KSNI D-Bus on Linux)
    {
        let tray_init = tray_state.clone();
        let initial_preset = settings.theme_preset;
        let initial_tray_labels = build_tray_labels(&i18n, &settings.language);
        let weak_tray = app_window.as_weak();
        let state_tray = state.clone();
        let discord_tray = discord_rpc.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            let tray_for_actions = tray_init.clone();
            tray_init.init_on_main_thread(initial_preset, initial_tray_labels, move |action| {
                match action {
                    tray::TrayAction::ShowWindow => {
                        let w = weak_tray.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = w.upgrade() {
                                let _ = ui.show();
                                ui.window().set_minimized(false);
                            }
                        });
                    }
                    tray::TrayAction::TogglePause => {
                        let s = state_tray.clone();
                        tokio::spawn(async move {
                            let qm_opt = s.lock().await.queue_manager.clone();
                            if let Some(qm) = qm_opt {
                                if qm.is_paused().await {
                                    qm.resume_all().await;
                                } else {
                                    qm.pause_all().await;
                                }
                            }
                        });
                    }
                    tray::TrayAction::QuitApp => {
                        tray_for_actions.mark_allow_quit();
                        discord_tray.shutdown();
                        tools::cleanup_playback_cache();
                        let _ = slint::invoke_from_event_loop(move || {
                            tray::TrayState::destroy_on_main_thread();
                            let _ = slint::quit_event_loop();
                        });
                    }
                }
            });
        });
    }

    app_window.show()?;
    slint::run_event_loop_until_quit()?;
    tray::TrayState::destroy_on_main_thread();
    discord_rpc.shutdown();
    tools::cleanup_playback_cache();
    Ok(())
}

type OfflineLibraryFingerprint = (usize, u64, Vec<(String, String, i32, String, u32)>);

fn compute_offline_library_fingerprint(
    items: &[OfflineCourseItem],
    total_files: usize,
    total_bytes: u64,
) -> OfflineLibraryFingerprint {
    let entries = items
        .iter()
        .map(|it| {
            (
                it.title.to_string(),
                it.path.to_string(),
                it.file_count,
                it.volume_name.to_string(),
                (it.watch_progress * 1000.0).round() as u32,
            )
        })
        .collect();
    (total_files, total_bytes, entries)
}

async fn sync_offline_library_silent(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
    last_fp: Option<Arc<TokioMutex<Option<OfflineLibraryFingerprint>>>>,
    force: bool,
) {
    let (roots, watch_progress) = {
        let s = state.lock().await;
        (
            tools::collect_all_storage_roots(&s.settings),
            s.settings.watch_progress.clone(),
        )
    };

    let wp_for_scan = watch_progress.clone();
    let (items, total_files, total_bytes) =
        tokio::task::spawn_blocking(move || scan_offline_library_all(&roots, &wp_for_scan))
            .await
            .unwrap_or_else(|_| (Vec::new(), 0, 0));

    let fp = compute_offline_library_fingerprint(&items, total_files, total_bytes);
    if !force {
        if let Some(ref fp_lock) = last_fp {
            let guard = fp_lock.lock().await;
            if guard.as_ref() == Some(&fp) {
                return;
            }
        }
    }

    // Query active offline navigation & deletion guard on the UI thread only when changed
    let (tx, rx) = tokio::sync::oneshot::channel();
    let weak_probe = weak_window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let probe = weak_probe.upgrade().map(|ui| {
            (
                ui.get_is_deleting_all_downloads(),
                ui.get_active_offline_course_path().to_string(),
                ui.get_active_offline_chapter_path().to_string(),
            )
        });
        let _ = tx.send(probe);
    });

    let Some((is_deleting, active_course_path, active_chapter_path)) = rx.await.ok().flatten()
    else {
        return;
    };
    if is_deleting {
        return;
    }

    let updated_chapters = if !active_course_path.is_empty() {
        let c_path = PathBuf::from(&active_course_path);
        let chapters = tokio::task::spawn_blocking(move || scan_offline_course_chapters(&c_path))
            .await
            .unwrap_or_default();
        Some((active_course_path, chapters))
    } else {
        None
    };

    let updated_lessons = if !active_chapter_path.is_empty() {
        let ch_path = PathBuf::from(&active_chapter_path);
        let lessons = tokio::task::spawn_blocking(move || {
            scan_offline_chapter_lessons(&ch_path, &watch_progress)
        })
        .await
        .unwrap_or_default();
        Some((active_chapter_path, lessons))
    } else {
        None
    };

    if let Some(ref fp_lock) = last_fp {
        let mut guard = fp_lock.lock().await;
        *guard = Some(fp);
    }

    let size_text = format_bytes(total_bytes);
    let weak_apply = weak_window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak_apply.upgrade() {
            if ui.get_is_deleting_all_downloads() {
                return;
            }
            ui.set_offline_courses(ModelRc::new(VecModel::from(items)));
            ui.set_library_total_files(total_files as i32);
            ui.set_library_total_size_text(size_text.into());

            if let Some((expected_course, chapters)) = updated_chapters {
                if ui.get_active_offline_course_path().as_str() == expected_course {
                    let is_empty = chapters.is_empty();
                    ui.set_active_offline_chapters(ModelRc::new(VecModel::from(chapters)));
                    if is_empty {
                        ui.set_active_offline_course_path("".into());
                        ui.set_active_offline_course_title("".into());
                        ui.set_active_offline_chapter_path("".into());
                        ui.set_active_offline_chapter_title("".into());
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                    }
                }
            }

            if let Some((expected_chapter, lessons)) = updated_lessons {
                if ui.get_active_offline_chapter_path().as_str() == expected_chapter {
                    let is_empty = lessons.is_empty();
                    ui.set_active_offline_lessons(ModelRc::new(VecModel::from(lessons)));
                    if is_empty {
                        ui.set_active_offline_chapter_path("".into());
                        ui.set_active_offline_chapter_title("".into());
                    }
                }
            }
        }
    });

    refresh_course_downloaded_flags(state, weak_window);
}

fn spawn_immediate_offline_library_sync(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
) {
    tokio::spawn(async move {
        sync_offline_library_silent(state, weak_window, None, true).await;
    });
}

fn trigger_background_offline_sync(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
    last_fp: Arc<TokioMutex<Option<OfflineLibraryFingerprint>>>,
    scan_in_flight: Arc<AtomicBool>,
    rescan_needed: Arc<AtomicBool>,
) {
    if scan_in_flight.swap(true, Ordering::AcqRel) {
        rescan_needed.store(true, Ordering::Release);
        return;
    }

    tokio::spawn(async move {
        loop {
            rescan_needed.store(false, Ordering::Release);
            sync_offline_library_silent(
                state.clone(),
                weak_window.clone(),
                Some(last_fp.clone()),
                false,
            )
            .await;

            if !rescan_needed.swap(false, Ordering::AcqRel) {
                scan_in_flight.store(false, Ordering::Release);
                // Re-check once after clearing in_flight to avoid lost wakeups
                if rescan_needed.load(Ordering::Acquire)
                    && !scan_in_flight.swap(true, Ordering::AcqRel)
                {
                    continue;
                }
                break;
            }
        }
    });
}

fn spawn_queue_listener(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
    qm: DownloadQueueManager,
    discord_rpc: discord::DiscordPresenceHandle,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut seen_completed_ids: std::collections::HashSet<u64> =
            std::collections::HashSet::new();
        let mut was_downloading = false;
        let last_library_fp: Arc<TokioMutex<Option<OfflineLibraryFingerprint>>> =
            Arc::new(TokioMutex::new(None));
        let library_scan_in_flight = Arc::new(AtomicBool::new(false));
        let library_rescan_needed = Arc::new(AtomicBool::new(false));
        let mut ticks_since_library_scan: u32 = 0;

        // Populate Offline Library count immediately upon login / profile switch
        trigger_background_offline_sync(
            state.clone(),
            weak_window.clone(),
            last_library_fp.clone(),
            library_scan_in_flight.clone(),
            library_rescan_needed.clone(),
        );

        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            ticks_since_library_scan = ticks_since_library_scan.saturating_add(1);
            let snapshots = qm.get_snapshots().await;

            let active_count = snapshots
                .iter()
                .filter(|s| s.status == QueueStatus::Downloading)
                .count() as i32;
            let pending_count = snapshots
                .iter()
                .filter(|s| s.status == QueueStatus::Pending || s.status == QueueStatus::Paused)
                .count() as i32;
            let is_paused = qm.is_paused().await;
            let waiting_schedule = qm.is_waiting_for_schedule().await;
            let completed_count = qm.get_completed_count().await as i32;
            let failed_count = snapshots
                .iter()
                .filter(|s| matches!(s.status, QueueStatus::Failed(_)))
                .count() as i32;
            let total_bps: f64 = snapshots
                .iter()
                .filter(|s| {
                    s.status == QueueStatus::Downloading
                        && s.speed_bps.is_finite()
                        && s.speed_bps > 0.0
                })
                .map(|s| s.speed_bps)
                .sum();
            let total_speed_text = if active_count == 0 || total_bps <= 0.0 {
                "0 KB/s".to_string()
            } else if total_bps >= 1_048_576.0 {
                format!("{:.1} MB/s", total_bps / 1_048_576.0)
            } else {
                format!("{:.0} KB/s", total_bps / 1024.0)
            };

            // Live Discord Rich Presence updates while downloading or when queue finishes
            if active_count > 0 || pending_count > 0 || waiting_schedule {
                let current_course = snapshots
                    .iter()
                    .find(|s| s.status == QueueStatus::Downloading)
                    .or_else(|| {
                        snapshots.iter().find(|s| {
                            matches!(s.status, QueueStatus::Pending | QueueStatus::Paused)
                        })
                    })
                    .map(|s| s.course_title.clone())
                    .unwrap_or_default();
                discord_rpc.set_activity(discord::PresenceActivity::Downloading {
                    course_title: current_course,
                    active_count,
                    pending_count,
                    speed_text: total_speed_text.clone(),
                    is_paused,
                    waiting_schedule,
                });
                was_downloading = true;
            } else if was_downloading {
                was_downloading = false;
                discord_rpc
                    .set_activity(discord::PresenceActivity::BrowsingCourses { course_count: 0 });
            }

            let mut lecture_status_map: std::collections::HashMap<i32, &'static str> =
                std::collections::HashMap::new();
            let mut completed_course_titles: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut had_new_completion = false;
            for s in &snapshots {
                let st = match &s.status {
                    QueueStatus::Pending | QueueStatus::Downloading | QueueStatus::Paused => {
                        "downloading"
                    }
                    QueueStatus::Completed => {
                        completed_course_titles.insert(s.course_title.clone());
                        if seen_completed_ids.insert(s.lecture_id) {
                            had_new_completion = true;
                        }
                        "saved"
                    }
                    QueueStatus::Failed(err) => {
                        if err.to_lowercase().contains("drm") {
                            "drm"
                        } else {
                            "error"
                        }
                    }
                    QueueStatus::Canceled => "",
                };
                lecture_status_map.insert(s.lecture_id as i32, st);
            }

            if had_new_completion || ticks_since_library_scan >= 4 {
                ticks_since_library_scan = 0;
                trigger_background_offline_sync(
                    state.clone(),
                    weak_window.clone(),
                    last_library_fp.clone(),
                    library_scan_in_flight.clone(),
                    library_rescan_needed.clone(),
                );
            }

            let rows: Vec<DownloadRow> = snapshots
                .into_iter()
                .map(|s| {
                    let progress = if let Some(tot) = s.total_bytes {
                        if tot > 0 {
                            (s.downloaded_bytes as f32) / (tot as f32)
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };

                    let progress_text = if let Some(tot) = s.total_bytes {
                        format!(
                            "{:.1} MB / {:.1} MB ({:.0}%)",
                            (s.downloaded_bytes as f64) / 1_048_576.0,
                            (tot as f64) / 1_048_576.0,
                            progress * 100.0
                        )
                    } else {
                        format!("{:.1} MB", (s.downloaded_bytes as f64) / 1_048_576.0)
                    };

                    let speed_text = if s.status != QueueStatus::Downloading
                        || !s.speed_bps.is_finite()
                        || s.speed_bps <= 0.0
                    {
                        "--".to_string()
                    } else if s.speed_bps >= 1_048_576.0 {
                        format!("{:.1} MB/s", s.speed_bps / 1_048_576.0)
                    } else {
                        format!("{:.0} KB/s", s.speed_bps / 1024.0)
                    };

                    let eta_text = match s.eta_secs {
                        Some(secs) if secs >= 60 => format!("{}m {}s", secs / 60, secs % 60),
                        Some(secs) => format!("{}s", secs),
                        None => "--".to_string(),
                    };

                    let (status_text, is_active) = match s.status {
                        QueueStatus::Pending => ("Pending", true),
                        QueueStatus::Downloading => ("Downloading", true),
                        QueueStatus::Completed => ("Completed", false),
                        QueueStatus::Failed(_) => ("Failed", false),
                        QueueStatus::Canceled => ("Canceled", false),
                        QueueStatus::Paused => ("Paused", true),
                    };

                    DownloadRow {
                        lecture_id: s.lecture_id as i32,
                        course_title: s.course_title.into(),
                        lecture_title: s.lecture_title.into(),
                        status_text: status_text.into(),
                        progress,
                        progress_text: progress_text.into(),
                        speed_text: speed_text.into(),
                        eta_text: eta_text.into(),
                        is_active,
                    }
                })
                .collect();

            let avg_progress: f32 = {
                let mut sum = 0.0f32;
                let mut n = 0usize;
                for r in &rows {
                    if r.is_active {
                        sum += r.progress.clamp(0.0, 1.0);
                        n += 1;
                    }
                }
                if n > 0 {
                    sum / (n as f32)
                } else {
                    0.0
                }
            };
            platform_progress::update_taskbar_progress(active_count, pending_count, avg_progress);
            let win_title =
                platform_progress::format_window_title(active_count, pending_count, avg_progress);

            let weak = weak_window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                tray::TrayState::update_status_on_main_thread(
                    active_count,
                    pending_count,
                    &total_speed_text,
                    is_paused,
                );
                if let Some(ui) = weak.upgrade() {
                    ui.set_window_title(win_title.into());
                    ui.set_active_downloads_count(active_count);
                    ui.set_pending_downloads_count(pending_count);
                    ui.set_is_queue_paused(is_paused);
                    ui.set_is_waiting_for_schedule(waiting_schedule);
                    ui.set_completed_downloads_count(completed_count);
                    ui.set_failed_downloads_count(failed_count);
                    ui.set_total_download_speed(total_speed_text.into());
                    ui.set_downloads(ModelRc::new(VecModel::from(rows)));

                    if !completed_course_titles.is_empty() {
                        let c_model = ui.get_courses();
                        for i in 0..c_model.row_count() {
                            if let Some(mut c) = c_model.row_data(i) {
                                if !c.is_downloaded
                                    && completed_course_titles.contains(c.title.as_str())
                                {
                                    c.is_downloaded = true;
                                    c_model.set_row_data(i, c);
                                }
                            }
                        }
                    }

                    if ui.get_show_curriculum_modal() && !lecture_status_map.is_empty() {
                        let model = ui.get_curriculum_items();
                        let mut changed = false;
                        for i in 0..model.row_count() {
                            if let Some(mut item) = model.row_data(i) {
                                if item.item_type != "chapter" {
                                    if let Some(&new_st) = lecture_status_map.get(&item.id) {
                                        if item.status.as_str() != new_st
                                            && item.status.as_str() != "saved"
                                        {
                                            item.status = new_st.into();
                                            model.set_row_data(i, item);
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                        if changed {
                            recompute_curriculum_saved_state(&ui);
                        }
                    }
                }
            });
        }
    })
}

async fn apply_course_volume_change(
    state: Arc<TokioMutex<AppState>>,
    weak_window: slint::Weak<MainWindow>,
    course_id: u64,
    vol_id_str: String,
) {
    let (course_title, all_roots, new_root, new_label) = {
        let mut s = state.lock().await;
        let title = s
            .all_courses
            .iter()
            .find(|c| c.id == course_id)
            .map(|c| c.title.clone())
            .unwrap_or_default();
        let prev_roots = tools::collect_all_storage_roots(&s.settings);

        let opt_id = if vol_id_str.is_empty() {
            None
        } else {
            Some(vol_id_str.clone())
        };
        s.settings.map_course_to_volume(course_id, opt_id);
        let _ = s.settings.save();

        let resolved_new_root = s.settings.resolve_course_download_path(course_id);
        let label = if vol_id_str.is_empty() {
            "Default Storage".to_string()
        } else {
            s.settings
                .volumes
                .iter()
                .find(|v| v.id == vol_id_str)
                .map(|v| v.name.clone())
                .unwrap_or_else(|| "Default Storage".to_string())
        };
        (title, prev_roots, resolved_new_root, label)
    };

    // Never attempt to move or delete a course folder when the course title lookup failed
    let clean_course = if course_title.trim().is_empty() {
        String::new()
    } else {
        udeler_downloader::downloader::sanitize_filename(&course_title)
    };
    let dst_course_dir = new_root.join(&clean_course);

    // Find if this course already has downloaded files on any other drive (strictly inside root)
    let existing_sources: Vec<(PathBuf, PathBuf)> =
        if clean_course.is_empty() || clean_course == "." || clean_course == ".." {
            Vec::new()
        } else {
            all_roots
                .into_iter()
                .map(|(_, r)| (r.clone(), r.join(&clean_course)))
                .filter(|(root, p)| {
                    p != &dst_course_dir && p.is_dir() && tools::is_strictly_inside_root(root, p)
                })
                .collect()
        };

    let vol_id_ui = vol_id_str.clone();
    let label_ui = new_label.clone();
    let has_existing = !existing_sources.is_empty();
    {
        let weak_u = weak_window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak_u.upgrade() {
                ui.set_curriculum_volume_id(vol_id_ui.into());
                ui.set_curriculum_volume_label(label_ui.clone().into());
                ui.set_show_course_volume_picker(false);
                if has_existing {
                    ui.set_curriculum_move_status(
                        format!(
                            "Moving existing files to {} (SHA-256 verified)...",
                            label_ui
                        )
                        .into(),
                    );
                } else {
                    ui.set_curriculum_move_status(
                        format!("Course storage set to {}.", label_ui).into(),
                    );
                }
            }
        });
    }

    if has_existing {
        let dst_clone = dst_course_dir.clone();
        let new_root_manifest = new_root.clone();
        let clean_course_manifest = clean_course.clone();
        let move_res = tokio::task::spawn_blocking(move || -> Result<usize, String> {
            let mut total_moved = 0usize;
            for (src_root, src_dir) in existing_sources {
                // Final guard before move/delete: src_dir must remain strictly inside src_root
                if !tools::is_strictly_inside_root(&src_root, &src_dir) {
                    continue;
                }
                total_moved += tools::move_directory_contents(&src_dir, &dst_clone)?;
                if tools::is_strictly_inside_root(&src_root, &src_dir) {
                    let _ = std::fs::remove_dir_all(&src_dir);
                }
                udeler_core::manifest::remove_course_manifest_entries(
                    &src_root,
                    &clean_course_manifest,
                );
            }
            // Re-index moved course files into destination drive's .udeler-manifest.json
            let mut entries = Vec::new();
            fn collect_moved(
                dir: &std::path::Path,
                root: &std::path::Path,
                cid: u64,
                out: &mut Vec<(String, udeler_core::manifest::ManifestEntry)>,
            ) {
                if let Ok(rd) = std::fs::read_dir(dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            collect_moved(&p, root, cid, out);
                        } else if p.is_file() {
                            if let (Ok((sz, sha)), Some(rel)) = (
                                udeler_core::manifest::compute_file_sha256(&p),
                                udeler_core::manifest::normalize_rel_path(root, &p),
                            ) {
                                let is_vault = p
                                    .file_name()
                                    .map(|n| n.to_string_lossy().ends_with(".udeler"))
                                    .unwrap_or(false);
                                out.push((
                                    rel,
                                    udeler_core::manifest::ManifestEntry {
                                        course_id: Some(cid),
                                        lecture_id: tools::extract_lecture_id_tag(
                                            &p.to_string_lossy(),
                                        ),
                                        size: sz,
                                        sha256: sha,
                                        is_vault,
                                    },
                                ));
                            }
                        }
                    }
                }
            }
            collect_moved(&dst_clone, &new_root_manifest, course_id, &mut entries);
            let _ = udeler_core::manifest::merge_manifest_entries(&new_root_manifest, entries);
            Ok(total_moved)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        let status_msg = match move_res {
            Ok(n) => format!(
                "Moved {} item(s) safely to {} (SHA-256 verified).",
                n, new_label
            ),
            Err(e) => format!("Move failed (originals preserved): {}", e),
        };

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_curriculum_move_status(status_msg.into());
                ui.invoke_scan_offline_library();
            }
        });
    }
}

async fn queue_course_downloads(
    client: &UdemyClient,
    qm: &DownloadQueueManager,
    settings: &AppSettings,
    course_id: u64,
    course_title: &str,
) -> usize {
    if let Ok(curriculum) = client.fetch_course_curriculum(course_id).await {
        let all_roots = tools::collect_all_storage_roots(settings);
        let c_title_scan = course_title.to_string();
        let downloaded_ids = tokio::task::spawn_blocking(move || {
            scan_course_downloaded_ids_across_roots(&all_roots, &c_title_scan)
        })
        .await
        .unwrap_or_default();

        let mut chapter_title = "Introduction".to_string();
        let mut requests = Vec::new();
        let effective_path = settings.resolve_course_download_path(course_id);

        for item in curriculum {
            if item._class == "chapter" {
                chapter_title = item.title;
            } else if item._class == "lecture" || item._class == "quiz" || item._class == "practice"
            {
                let is_drmed = item
                    .asset
                    .as_ref()
                    .and_then(|a| a.course_is_drmed)
                    .unwrap_or(false);
                if downloaded_ids.contains(&item.id) || is_drmed {
                    continue;
                }

                let req = DownloadItemRequest {
                    course_id,
                    course_title: course_title.to_string(),
                    chapter_title: chapter_title.clone(),
                    lecture_id: item.id,
                    lecture_title: item.title,
                    lecture_index: item.object_index.unwrap_or(0) as u32,
                    time_estimation: item.asset.as_ref().and_then(|a| a.time_estimation),
                    item_type: if item._class == "quiz" {
                        "Quiz".into()
                    } else if item.asset.as_ref().and_then(|a| a.asset_type.as_deref())
                        == Some("Article")
                    {
                        "Article".into()
                    } else {
                        "Video".into()
                    },
                    download_path: effective_path.clone(),
                    video_quality: settings.video_quality.clone(),
                    skip_subtitles: settings.skip_subtitles,
                    skip_attachments: settings.skip_attachments,
                    vault_mode: settings.vault_mode,
                    auto_retry: settings.auto_retry,
                    custom_ffmpeg_path: if EXP_ZONE_ONLINE_UNLOCKED.load(Ordering::Relaxed) {
                        settings.exp_custom_ffmpeg_path.clone()
                    } else {
                        None
                    },
                    filename_template: if EXP_ZONE_ONLINE_UNLOCKED.load(Ordering::Relaxed) {
                        Some(settings.exp_filename_template.clone())
                    } else {
                        None
                    },
                };
                requests.push(req);
            }
        }

        let queued_count = requests.len();
        if queued_count > 0 {
            qm.add_items(requests).await;
        }
        return queued_count;
    }
    0
}

async fn queue_single_lecture_download(
    client: &UdemyClient,
    qm: &DownloadQueueManager,
    settings: &AppSettings,
    course_id: u64,
    course_title: &str,
    lecture_id: u64,
) {
    if let Ok(curriculum) = client.fetch_course_curriculum(course_id).await {
        let mut chapter_title = "Introduction".to_string();
        let effective_path = settings.resolve_course_download_path(course_id);

        for item in curriculum {
            if item._class == "chapter" {
                chapter_title = item.title;
            } else if item.id == lecture_id {
                let req = DownloadItemRequest {
                    course_id,
                    course_title: course_title.to_string(),
                    chapter_title: chapter_title.clone(),
                    lecture_id: item.id,
                    lecture_title: item.title,
                    lecture_index: item.object_index.unwrap_or(0) as u32,
                    time_estimation: item.asset.as_ref().and_then(|a| a.time_estimation),
                    item_type: if item._class == "quiz" {
                        "Quiz".into()
                    } else if item.asset.as_ref().and_then(|a| a.asset_type.as_deref())
                        == Some("Article")
                    {
                        "Article".into()
                    } else {
                        "Video".into()
                    },
                    download_path: effective_path,
                    video_quality: settings.video_quality.clone(),
                    skip_subtitles: settings.skip_subtitles,
                    skip_attachments: settings.skip_attachments,
                    vault_mode: settings.vault_mode,
                    auto_retry: settings.auto_retry,
                    custom_ffmpeg_path: if EXP_ZONE_ONLINE_UNLOCKED.load(Ordering::Relaxed) {
                        settings.exp_custom_ffmpeg_path.clone()
                    } else {
                        None
                    },
                    filename_template: if EXP_ZONE_ONLINE_UNLOCKED.load(Ordering::Relaxed) {
                        Some(settings.exp_filename_template.clone())
                    } else {
                        None
                    },
                };
                qm.add_items(vec![req]).await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_offline_library_ignores_empty_and_part_dirs_and_tracks_live_changes() {
        let tmp = std::env::temp_dir().join(format!(
            "udeler_offline_live_test_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let course_dir = tmp.join("Rust Masterclass");
        let chapter_dir = course_dir.join("01 - Intro");
        std::fs::create_dir_all(&chapter_dir).unwrap();

        let roots = vec![("Default".to_string(), tmp.clone())];
        let wp = HashMap::new();

        // Empty course folder should NOT be counted
        let (items, files, bytes) = scan_offline_library_all(&roots, &wp);
        assert_eq!(items.len(), 0);
        assert_eq!(files, 0);
        assert_eq!(bytes, 0);

        // In-progress .part file should NOT be counted
        let part_file = chapter_dir.join("01 - Welcome [ID_100].mp4.part");
        std::fs::write(&part_file, b"partial").unwrap();
        let (items, files, _) = scan_offline_library_all(&roots, &wp);
        assert_eq!(items.len(), 0);
        assert_eq!(files, 0);

        // Completed video file increments count to 1
        let final_file = chapter_dir.join("01 - Welcome [ID_100].mp4");
        std::fs::rename(&part_file, &final_file).unwrap();
        let (items, files, bytes) = scan_offline_library_all(&roots, &wp);
        assert_eq!(items.len(), 1);
        assert_eq!(files, 1);
        assert_eq!(bytes, 7);

        // Deleting the final file drops count back to 0 even if folder remains
        std::fs::remove_file(&final_file).unwrap();
        let (items, files, bytes) = scan_offline_library_all(&roots, &wp);
        assert_eq!(items.len(), 0);
        assert_eq!(files, 0);
        assert_eq!(bytes, 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_safe_url_and_file_extension_allowlists() {
        assert!(is_safe_http_url("https://www.udemy.com/course/1/"));
        assert!(is_safe_http_url("http://example.com"));
        assert!(!is_safe_http_url("file:///etc/passwd"));
        assert!(!is_safe_http_url("smb://attacker/share/payload"));
        assert!(!is_safe_http_url("javascript:alert(1)"));

        assert!(is_safe_openable_file_extension(std::path::Path::new(
            "video.mp4"
        )));
        assert!(is_safe_openable_file_extension(std::path::Path::new(
            "slides.pdf"
        )));
        assert!(!is_safe_openable_file_extension(std::path::Path::new(
            "dropper.exe"
        )));
        assert!(!is_safe_openable_file_extension(std::path::Path::new(
            "script.bat"
        )));
        assert!(!is_safe_openable_file_extension(std::path::Path::new(
            "shortcut.lnk"
        )));
        assert!(!is_safe_openable_file_extension(std::path::Path::new(
            "run.sh"
        )));
        assert!(!is_safe_openable_file_extension(std::path::Path::new(
            "exploit.hta"
        )));
        assert!(!is_safe_openable_file_extension(std::path::Path::new(
            "diagram.svg"
        )));
    }

    #[test]
    fn test_delete_udeler_files_preserves_unrelated_user_data() {
        let tmp = std::env::temp_dir().join(format!(
            "udeler_safe_delete_all_{}_{}",
            std::process::id(),
            u64::from_le_bytes(udeler_core::vault::Vault::random_bytes::<8>())
        ));
        let udeler_course = tmp.join("Rust Course").join("01 - Intro");
        let personal_dir = tmp.join("My Personal Taxes");
        std::fs::create_dir_all(&udeler_course).unwrap();
        std::fs::create_dir_all(&personal_dir).unwrap();

        let udeler_video = udeler_course.join("01 - Hello [ID_999].mp4");
        let personal_pdf = personal_dir.join("tax_return_2026.pdf");
        let root_note = tmp.join("important_notes.txt");
        std::fs::write(&udeler_video, b"video").unwrap();
        std::fs::write(&personal_pdf, b"my_taxes").unwrap();
        std::fs::write(&root_note, b"keep me").unwrap();

        delete_udeler_files_in_root(&tmp);

        assert!(!udeler_video.exists(), "Udeler video must be deleted");
        assert!(
            !tmp.join("Rust Course").exists(),
            "Emptied Udeler course folder must be pruned"
        );
        assert!(
            personal_pdf.exists(),
            "Unrelated user folder/file MUST survive"
        );
        assert!(root_note.exists(), "Unrelated root file MUST survive");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_avatar_cache_id_and_image_magic_validation() {
        assert!(is_safe_cache_id("prof_1234567890"));
        assert!(is_safe_cache_id("user-abc_42"));
        assert!(!is_safe_cache_id(""));
        assert!(!is_safe_cache_id("../escape"));
        assert!(!is_safe_cache_id("a/b"));
        assert!(!is_safe_cache_id("prof.jpg"));

        assert_eq!(
            detect_image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("jpg")
        );
        assert_eq!(
            detect_image_extension(b"\x89PNG\r\n\x1a\nrest"),
            Some("png")
        );
        assert_eq!(detect_image_extension(b"GIF89a..."), Some("gif"));
        assert_eq!(detect_image_extension(b"RIFF1234WEBPdata"), Some("webp"));
        assert_eq!(detect_image_extension(b"<html>not an image</html>"), None);
    }
}
