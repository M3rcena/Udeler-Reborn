slint::include_modules!();

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex as TokioMutex;
use tracing::info;
use udeler_auth_webview::login::{AuthService, LoginError};
use udeler_core::api::UdemyClient;
use udeler_core::auth::AuthCredentials;
use udeler_core::i18n::I18nManager;
use udeler_core::models::UdemyCourse;
use udeler_core::settings::{AppSettings, DownloadStorageMode, SavedProfile};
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

fn spawn_avatar_loader(weak_window: slint::Weak<MainWindow>, profiles: Vec<SavedProfile>) {
    tokio::spawn(async move {
        let cache_dir = directories::BaseDirs::new()
            .map(|b| b.cache_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("udeler")
            .join("avatars");
        let _ = tokio::fs::create_dir_all(&cache_dir).await;

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();

        for prof in profiles {
            let Some(avatar_url) = prof.avatar_url else {
                continue;
            };
            if avatar_url.trim().is_empty() || avatar_url.contains("anonymous") {
                continue;
            }

            let file_path = cache_dir.join(format!("{}.jpg", prof.id));
            if !file_path.exists() {
                if let Ok(resp) = client.get(&avatar_url).send().await {
                    if let Ok(bytes) = resp.bytes().await {
                        let _ = tokio::fs::write(&file_path, bytes).await;
                    }
                }
            }

            if file_path.exists() {
                let weak = weak_window.clone();
                let prof_id = prof.id.clone();
                let target_path = file_path.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        if let Ok(loaded_img) = slint::Image::load_from_path(&target_path) {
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

fn scan_offline_chapter_lessons(chapter_dir: &std::path::Path) -> Vec<OfflineLessonItem> {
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
                "mp4" | "mkv" | "webm" | "mov" | "m4v" => "Video",
                "html" | "htm" | "md" | "txt" => "Article",
                _ => "Attachment",
            };

            let display_title = std::path::Path::new(&logical_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&logical_name)
                .to_string();

            lessons.push(OfflineLessonItem {
                title: display_title.into(),
                path: path.to_string_lossy().to_string().into(),
                file_type: file_type.into(),
                size_text: format_bytes(meta.len()).into(),
                is_encrypted,
            });
        }
    }

    lessons.sort_by_key(|a| a.title.to_lowercase());
    lessons
}

fn scan_offline_library_dir(root: &std::path::Path) -> (Vec<OfflineCourseItem>, usize, u64) {
    let mut items = Vec::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;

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
            total_files += file_count;
            total_bytes += size_bytes;
            items.push(OfflineCourseItem {
                title: name.into(),
                path: path.to_string_lossy().to_string().into(),
                file_count: file_count as i32,
                size_text: format_bytes(size_bytes).into(),
            });
        }
    }

    items.sort_by_key(|a| a.title.to_lowercase());
    (items, total_files, total_bytes)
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

fn course_has_downloaded_files(download_root: &std::path::Path, course_title: &str) -> bool {
    let clean = udeler_downloader::downloader::sanitize_filename(course_title);
    let course_dir = download_root.join(clean);
    course_dir.is_dir() && !scan_course_downloaded_lecture_ids(&course_dir).is_empty()
}

fn to_course_items(courses: &[UdemyCourse], download_root: &std::path::Path) -> Vec<CourseItem> {
    courses
        .iter()
        .map(|c| CourseItem {
            id: c.id as i32,
            title: c.title.as_str().into(),
            image_url: c.image_url.as_deref().unwrap_or("").into(),
            thumb: slint::Image::default(),
            url: c.url.as_str().into(),
            selected: false,
            is_downloaded: course_has_downloaded_files(download_root, &c.title),
        })
        .collect()
}

fn spawn_thumbnail_loader(weak_window: slint::Weak<MainWindow>, courses: Vec<UdemyCourse>) {
    tokio::spawn(async move {
        let cache_dir = directories::BaseDirs::new()
            .map(|b| b.cache_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("udeler")
            .join("thumbnails");
        let _ = tokio::fs::create_dir_all(&cache_dir).await;

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();

        for course in courses {
            let Some(img_url) = course.image_url else {
                continue;
            };
            if img_url.trim().is_empty() {
                continue;
            }
            let file_path = cache_dir.join(format!("{}.jpg", course.id));

            if !file_path.exists() {
                if let Ok(resp) = client.get(&img_url).send().await {
                    if let Ok(bytes) = resp.bytes().await {
                        let _ = tokio::fs::write(&file_path, bytes).await;
                    }
                }
            }

            if file_path.exists() {
                let weak = weak_window.clone();
                let course_id = course.id as i32;
                let target_path = file_path.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        if let Ok(loaded_img) = slint::Image::load_from_path(&target_path) {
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

                let doc = lecture_map.entry(lecture_id).or_insert_with(|| SearchDocument {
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

    scored.sort_by(|a, b| b.0.cmp(&a.0));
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

struct AppState {
    client: Option<Arc<UdemyClient>>,
    queue_manager: Option<DownloadQueueManager>,
    queue_listener: Option<tokio::task::JoinHandle<()>>,
    limiter: BandwidthLimiter,
    settings: AppSettings,
    all_courses: Vec<UdemyCourse>,
    search_index: Vec<SearchDocument>,
}

#[derive(Clone, Debug)]
struct GithubReleaseInfo {
    tag_name: String,
    name: String,
    body: String,
    html_url: String,
    download_asset_url: Option<String>,
}

fn parse_semver(s: &str) -> Vec<u32> {
    s.trim_start_matches('v')
        .split(['.', '-'])
        .filter_map(|p| p.parse::<u32>().ok())
        .collect()
}

fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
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

fn select_platform_asset(assets: &[serde_json::Value]) -> Option<(String, String)> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    for asset in assets {
        let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(url) = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        candidates.push((name.to_string(), url.to_string()));
    }

    #[cfg(target_os = "linux")]
    {
        // Prefer AppImage or standalone linux binary for self-replacement
        if let Some(found) = candidates.iter().find(|(n, _)| {
            let l = n.to_lowercase();
            l.ends_with(".appimage") || (l.contains("linux") && !l.ends_with(".deb") && !l.ends_with(".rpm") && !l.ends_with(".blockmap") && !l.ends_with(".yml") && !l.ends_with(".tar.gz") && !l.ends_with(".zip"))
        }) {
            return Some(found.clone());
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(found) = candidates.iter().find(|(n, _)| {
            let l = n.to_lowercase();
            l.ends_with(".exe") && !l.contains("setup") && !l.contains("installer")
        }) {
            return Some(found.clone());
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(found) = candidates.iter().find(|(n, _)| {
            let l = n.to_lowercase();
            l.contains("macos") && !l.ends_with(".dmg") && !l.ends_with(".zip") && !l.ends_with(".tar.gz") && !l.ends_with(".blockmap")
        }) {
            return Some(found.clone());
        }
    }

    None
}

async fn fetch_latest_github_release() -> Result<GithubReleaseInfo, String> {
    let client = reqwest::Client::builder()
        .user_agent("Udeler-Reborn")
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client
        .get("https://api.github.com/repos/M3rcena/Udeler-Reborn/releases/latest")
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }

    let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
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

    let download_asset_url = json
        .get("assets")
        .and_then(|v| v.as_array())
        .and_then(|arr| select_platform_asset(arr))
        .map(|(_, u)| u);

    Ok(GithubReleaseInfo {
        tag_name,
        name,
        body,
        html_url,
        download_asset_url,
    })
}

async fn download_and_apply_self_update<F>(
    url: &str,
    on_progress: F,
) -> Result<(), String>
where
    F: Fn(f32) + Send + Sync,
{
    use tokio::io::AsyncWriteExt;

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let parent_dir = current_exe
        .parent()
        .ok_or_else(|| "Cannot resolve executable directory".to_string())?;
    let tmp_path = parent_dir.join(".udeler_update_tmp");
    let old_path = PathBuf::from(format!("{}.old", current_exe.display()));

    let client = reqwest::Client::builder()
        .user_agent("Udeler-Reborn")
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;

    let mut resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Download failed: HTTP {}", resp.status()));
    }

    let total_bytes = resp.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| e.to_string())?;

    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;

        if total_bytes > 0 {
            on_progress((downloaded as f32) / (total_bytes as f32));
        }
    }

    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&tmp_path, perms).map_err(|e| e.to_string())?;
    }

    let _ = std::fs::remove_file(&old_path);
    std::fs::rename(&current_exe, &old_path).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&tmp_path, &current_exe) {
        let _ = std::fs::rename(&old_path, &current_exe);
        return Err(e.to_string());
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    info!("Starting Udeler Reborn v4 (Pure Rust)...");
    cleanup_old_binary();

    let vault = Arc::new(Vault::new());
    let mut settings = AppSettings::load();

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
    let startup_release: Arc<TokioMutex<Option<GithubReleaseInfo>>> =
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
            if let Ok(rel) = fetch_latest_github_release().await {
                let fetched_v = parse_semver(&rel.tag_name);
                let current_v = parse_semver(current_version);
                let has_newer = !fetched_v.is_empty() && fetched_v > current_v;

                *rel_slot.lock().await = Some(rel.clone());

                if has_newer {
                    if let Some(asset_url) = &rel.download_asset_url {
                        let w = splash_weak.clone();
                        let tag = rel.tag_name.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(s) = w.upgrade() {
                                s.set_show_progress(true);
                                s.set_status_text(
                                    format!("Downloading update {}...", tag).into(),
                                );
                            }
                        });

                        let splash_prog = splash_weak.clone();
                        if download_and_apply_self_update(asset_url, move |pct| {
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
                            if let Ok(exe) = std::env::current_exe() {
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
                    app_window.set_whats_new_title(
                        if rel.name.trim().is_empty() {
                            "What's New".into()
                        } else {
                            rel.name.clone().into()
                        },
                    );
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
                app_window.set_whats_new_title(
                    format!("Update Available ({})", rel.tag_name).into(),
                );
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
                let lang = active_lang_cb.read().unwrap();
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
    }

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
    app_window.set_setting_vault_mode(settings.vault_mode);
    app_window.set_is_dark_mode(settings.dark_mode);
    app_window.set_theme_preset(settings.theme_preset as i32);

    // Populate stored profiles for the multi-account profile selector
    let initial_profiles = settings.profiles.clone();
    app_window.set_profiles(ModelRc::new(VecModel::from(to_profile_items(
        &initial_profiles,
    ))));
    app_window.set_is_adding_account(initial_profiles.is_empty());
    spawn_avatar_loader(app_window.as_weak(), initial_profiles);

    let state = Arc::new(TokioMutex::new(AppState {
        client: None,
        queue_manager: None,
        queue_listener: None,
        limiter: limiter.clone(),
        settings: settings.clone(),
        all_courses: Vec::new(),
        search_index: Vec::new(),
    }));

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
                ui.set_theme_preset(preset_idx);
                tokio::spawn(async move {
                    let mut s = state.lock().await;
                    s.settings.theme_preset = preset_idx.max(0) as usize;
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
            *active_lang.write().unwrap() = code_str.clone();

            if let Some(ui) = weak_window.upgrade() {
                let i18n_global = ui.global::<I18n>();
                i18n_global.set_current_code(lang_code);
                if let Some(meta) = i18n.locales.iter().find(|l| l.code == code_str) {
                    i18n_global.set_current_name(meta.name.clone().into());
                }
                i18n_global.set_revision(i18n_global.get_revision() + 1);
                ui.set_show_language_menu(false);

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
                        let client = Arc::new(UdemyClient::new(creds).unwrap());
                        let mut s = state.lock().await;
                        let limiter = s.limiter.clone();
                        let max_c = s.settings.max_concurrent_downloads;
                        let (qm, _) = DownloadQueueManager::new(client.clone(), limiter, max_c);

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

                        if let Some(old) = s
                            .queue_listener
                            .replace(spawn_queue_listener(weak_window.clone(), qm))
                        {
                            old.abort();
                        }

                        if let Ok(courses) = client.fetch_subscribed_courses().await {
                            let count = courses.len();
                            s.all_courses = courses.clone();
                            let dl_root = s.settings.resolve_effective_download_path();
                            let weak_c = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(&courses_for_ui, &dl_root);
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
                        let client = Arc::new(UdemyClient::new(creds.clone()).unwrap());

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
                        if let Some(old) = s
                            .queue_listener
                            .replace(spawn_queue_listener(weak_window.clone(), qm))
                        {
                            old.abort();
                        }

                        if let Ok(courses) = client.fetch_subscribed_courses().await {
                            let count = courses.len();
                            s.all_courses = courses.clone();
                            let dl_root = s.settings.resolve_effective_download_path();
                            let weak_c = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(&courses_for_ui, &dl_root);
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
                        let client = Arc::new(UdemyClient::new(creds.clone()).unwrap());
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
                        if let Some(old) = s
                            .queue_listener
                            .replace(spawn_queue_listener(weak_window.clone(), qm))
                        {
                            old.abort();
                        }

                        if let Ok(courses) = client.fetch_subscribed_courses().await {
                            let count = courses.len();
                            s.all_courses = courses.clone();
                            let dl_root = s.settings.resolve_effective_download_path();
                            let weak_c = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_c.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(&courses_for_ui, &dl_root);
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
                            let dl_root = state.lock().await.settings.resolve_effective_download_path();
                            let weak_inner = weak_window.clone();
                            let courses_for_ui = courses.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_inner.upgrade() {
                                    ui.set_is_loading_courses(false);
                                    ui.set_selected_courses_count(0);
                                    ui.set_library_status(
                                        format!("Loaded {} courses", count).into(),
                                    );
                                    let course_items = to_course_items(&courses_for_ui, &dl_root);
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
                let (all, dl_root) = {
                    let s = state.lock().await;
                    (
                        s.all_courses.clone(),
                        s.settings.resolve_effective_download_path(),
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
                        let course_items = to_course_items(&filtered_clone, &dl_root);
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

    // Bulk course download dispatch handler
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
                    for (course_id, course_title) in course_targets {
                        queue_course_downloads(&client, &qm, &settings, course_id, &course_title)
                            .await;
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_downloads_subtab(0);
                            ui.set_active_tab(1);
                        }
                    });
                }
            });
        });
    }

    // Individual course download dispatch handler
    {
        let state = state.clone();
        let weak_window = app_window.as_weak();
        app_window.on_download_single_course(move |course_id| {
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
                    queue_course_downloads(&client, &qm, &settings, cid, &course_title).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_downloads_subtab(0);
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
                let (client_opt, qm_opt, dl_root, course_title) = {
                    let s = state.lock().await;
                    let title = s
                        .all_courses
                        .iter()
                        .find(|c| c.id == course_id as u64)
                        .map(|c| c.title.clone())
                        .unwrap_or_default();
                    (
                        s.client.clone(),
                        s.queue_manager.clone(),
                        s.settings.resolve_effective_download_path(),
                        title,
                    )
                };
                if let Some(client) = client_opt {
                    if let Ok(curriculum) = client.fetch_course_curriculum(course_id as u64).await {
                        let course_dir = dl_root
                            .join(udeler_downloader::downloader::sanitize_filename(&course_title));
                        let downloaded_ids = tokio::task::spawn_blocking(move || {
                            scan_course_downloaded_lecture_ids(&course_dir)
                        })
                        .await
                        .unwrap_or_default();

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

                        let lectures: Vec<CurriculumLecture> = curriculum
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
                                    .map(|secs| format!("{}m", (secs + 59) / 60))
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
                                }
                            })
                            .collect();

                        let weak_inner = weak_window.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_inner.upgrade() {
                                ui.set_curriculum_items(ModelRc::new(VecModel::from(lectures)));
                                ui.set_is_loading_curriculum(false);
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
        let weak_window = app_window.as_weak();
        app_window.on_close_course_content(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_show_curriculum_modal(false);
            }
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
                    queue_course_downloads(&client, &qm, &settings, cid, &course_title).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_show_curriculum_modal(false);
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
                let root_dir = {
                    let s = state.lock().await;
                    s.settings.resolve_effective_download_path()
                };
                let scanned =
                    tokio::task::spawn_blocking(move || scan_offline_library_dir(&root_dir))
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
        let weak_window = app_window.as_weak();
        app_window.on_open_offline_chapter(move |chapter_path, chapter_title| {
            let weak_window = weak_window.clone();
            let path_buf = PathBuf::from(chapter_path.as_str());
            if let Some(ui) = weak_window.upgrade() {
                ui.set_active_offline_chapter_path(chapter_path);
                ui.set_active_offline_chapter_title(chapter_title);
                ui.set_offline_player_status("".into());
            }
            tokio::spawn(async move {
                let lessons =
                    tokio::task::spawn_blocking(move || scan_offline_chapter_lessons(&path_buf))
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
        let weak_window = app_window.as_weak();
        app_window.on_open_offline_lesson(move |lesson_path, is_encrypted| {
            let path_str = lesson_path.to_string();
            if !is_encrypted {
                let _ = open::that(&path_str);
                return;
            }

            let weak_window = weak_window.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_offline_player_status("Decrypting Vault file...".into());
            }

            tokio::spawn(async move {
                let enc_path = PathBuf::from(&path_str);
                let cache_dir = directories::BaseDirs::new()
                    .map(|b| b.cache_dir().to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join("udeler")
                    .join("playback");
                let _ = tokio::fs::create_dir_all(&cache_dir).await;

                let raw_name = enc_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("lesson.mp4.udeler");
                let plain_name = raw_name.strip_suffix(".udeler").unwrap_or(raw_name);
                let dest_path = cache_dir.join(plain_name);

                let status_msg =
                    match udeler_downloader::downloader::decrypt_vault_file(&enc_path, &dest_path)
                        .await
                    {
                        Ok(()) => {
                            let _ = open::that(&dest_path);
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
                let _ = tokio::fs::remove_file(&target).await;

                let root_dir = {
                    let s = state.lock().await;
                    s.settings.resolve_effective_download_path()
                };

                let (courses, total_files, total_bytes) =
                    tokio::task::spawn_blocking(move || scan_offline_library_dir(&root_dir))
                        .await
                        .unwrap_or_else(|_| (Vec::new(), 0, 0));

                let lessons = if let Some(ch_dir) = chapter_dir {
                    tokio::task::spawn_blocking(move || scan_offline_chapter_lessons(&ch_dir))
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

                let size_text = format_bytes(total_bytes);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_offline_courses(ModelRc::new(VecModel::from(courses)));
                        ui.set_library_total_files(total_files as i32);
                        ui.set_library_total_size_text(size_text.into());
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::from(lessons)));
                        ui.set_active_offline_chapters(ModelRc::new(VecModel::from(chapters)));
                    }
                });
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
                let root_dir = {
                    let s = state.lock().await;
                    s.settings.resolve_effective_download_path()
                };
                if let Ok(mut entries) = tokio::fs::read_dir(&root_dir).await {
                    while let Ok(Some(entry)) = entries.next_entry().await {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if name.starts_with('.') {
                            continue;
                        }
                        let path = entry.path();
                        if path.is_dir() {
                            let _ = tokio::fs::remove_dir_all(&path).await;
                        } else {
                            let _ = tokio::fs::remove_file(&path).await;
                        }
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_window.upgrade() {
                        ui.set_is_deleting_all_downloads(false);
                        ui.set_show_delete_all_modal(false);
                        ui.set_offline_courses(ModelRc::new(VecModel::default()));
                        ui.set_library_total_files(0);
                        ui.set_library_total_size_text("0 B".into());
                        ui.set_active_offline_course_path("".into());
                        ui.set_active_offline_course_title("".into());
                        ui.set_active_offline_chapters(ModelRc::new(VecModel::default()));
                        ui.set_active_offline_chapter_path("".into());
                        ui.set_active_offline_chapter_title("".into());
                        ui.set_active_offline_lessons(ModelRc::new(VecModel::default()));
                    }
                });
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
                let vault_mode = ui.get_setting_vault_mode();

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
                    s.settings.schedule_start = sched_start;
                    s.settings.schedule_end = sched_end;
                    s.settings.close_to_tray = close_tray;
                    s.settings.vault_mode = vault_mode;
                    s.limiter.set_limit_kb(speed_limit_kb);
                    if let Some(qm) = &s.queue_manager {
                        qm.set_concurrency(max_concurrency).await;
                    }
                    let _ = s.settings.save();

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_window.upgrade() {
                            ui.set_has_unsaved_settings(false);
                            ui.set_settings_save_status("Settings Saved Successfully!".into());
                        }
                    });
                });
            }
        });
    }

    // Unsaved settings navigation guard handler
    {
        let weak_window = app_window.as_weak();
        app_window.on_confirm_discard_settings(move || {
            if let Some(ui) = weak_window.upgrade() {
                ui.set_show_unsaved_dialog(false);
                ui.set_has_unsaved_settings(false);
                ui.set_active_tab(ui.get_pending_tab_switch());
            }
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

    // External hyperlink dispatch handler
    {
        app_window.on_open_external_url(move |url| {
            let url_str = url.to_string();
            let _ = open::that(&url_str);
        });
    }

    // Release update check handler
    {
        let weak_window = app_window.as_weak();
        let rel_cache = startup_release.clone();
        app_window.on_check_for_updates(move || {
            let weak_window = weak_window.clone();
            let rel_cache = rel_cache.clone();
            if let Some(ui) = weak_window.upgrade() {
                ui.set_is_checking_updates(true);
                ui.set_update_status_text("Checking GitHub for updates...".into());
            }

            tokio::spawn(async move {
                let current_version = env!("CARGO_PKG_VERSION");
                let (status_text, is_available, release_url) =
                    match fetch_latest_github_release().await {
                        Ok(rel) => {
                            let fetched_v = parse_semver(&rel.tag_name);
                            let current_v = parse_semver(current_version);
                            let tag = rel.tag_name.clone();
                            let html_url = rel.html_url.clone();
                            *rel_cache.lock().await = Some(rel);

                            if !fetched_v.is_empty() && fetched_v > current_v {
                                (format!("Udeler Reborn {} is available!", tag), true, html_url)
                            } else if !fetched_v.is_empty() && current_v > fetched_v {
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
        let weak_window = app_window.as_weak();
        let rel_cache = startup_release.clone();
        app_window.on_install_update(move || {
            let weak_window = weak_window.clone();
            let rel_cache = rel_cache.clone();

            tokio::spawn(async move {
                let rel_opt = match rel_cache.lock().await.clone() {
                    Some(r) => Some(r),
                    None => fetch_latest_github_release().await.ok(),
                };

                let Some(rel) = rel_opt else {
                    return;
                };

                if let Some(asset_url) = rel.download_asset_url.clone() {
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
                    match download_and_apply_self_update(&asset_url, move |pct| {
                        let w = w_prog.clone();
                        let t = tag_prog.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = w.upgrade() {
                                ui.set_update_status_text(
                                    format!("Downloading update {} ({:.0}%)...", t, pct * 100.0)
                                        .into(),
                                );
                            }
                        });
                    })
                    .await
                    {
                        Ok(()) => {
                            let w_done = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w_done.upgrade() {
                                    ui.set_update_status_text(
                                        "Restarting Udeler Reborn...".into(),
                                    );
                                }
                            });
                            tokio::time::sleep(tokio::time::Duration::from_millis(350)).await;
                            if let Ok(exe) = std::env::current_exe() {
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
                                        format!("Auto-update failed ({}). Opening release page...", err)
                                            .into(),
                                    );
                                }
                            });
                            if !url.is_empty() {
                                let _ = open::that(&url);
                            }
                        }
                    }
                } else if !rel.html_url.is_empty() {
                    let _ = open::that(&rel.html_url);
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
                let dl_root = state.lock().await.settings.resolve_effective_download_path();
                let docs =
                    tokio::task::spawn_blocking(move || rebuild_local_search_index(&dl_root))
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

    app_window.run()?;
    Ok(())
}

fn spawn_queue_listener(
    weak_window: slint::Weak<MainWindow>,
    qm: DownloadQueueManager,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            let snapshots = qm.get_snapshots().await;

            let active_count = snapshots
                .iter()
                .filter(|s| s.status == QueueStatus::Downloading)
                .count() as i32;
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

            let mut lecture_status_map: std::collections::HashMap<i32, &'static str> =
                std::collections::HashMap::new();
            for s in &snapshots {
                let st = match &s.status {
                    QueueStatus::Pending | QueueStatus::Downloading | QueueStatus::Paused => {
                        "downloading"
                    }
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
                lecture_status_map.insert(s.lecture_id as i32, st);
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

            let weak = weak_window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_active_downloads_count(active_count);
                    ui.set_completed_downloads_count(completed_count);
                    ui.set_failed_downloads_count(failed_count);
                    ui.set_total_download_speed(total_speed_text.into());
                    ui.set_downloads(ModelRc::new(VecModel::from(rows)));

                    if ui.get_show_curriculum_modal() && !lecture_status_map.is_empty() {
                        let model = ui.get_curriculum_items();
                        for i in 0..model.row_count() {
                            if let Some(mut item) = model.row_data(i) {
                                if item.item_type != "chapter" {
                                    if let Some(&new_st) = lecture_status_map.get(&item.id) {
                                        if item.status.as_str() != new_st
                                            && item.status.as_str() != "saved"
                                        {
                                            item.status = new_st.into();
                                            model.set_row_data(i, item);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }
    })
}

async fn queue_course_downloads(
    client: &UdemyClient,
    qm: &DownloadQueueManager,
    settings: &AppSettings,
    course_id: u64,
    course_title: &str,
) {
    if let Ok(curriculum) = client.fetch_course_curriculum(course_id).await {
        let mut chapter_title = "Introduction".to_string();
        let mut requests = Vec::new();
        let effective_path = settings.resolve_effective_download_path();

        for item in curriculum {
            if item._class == "chapter" {
                chapter_title = item.title;
            } else if item._class == "lecture" || item._class == "quiz" || item._class == "practice"
            {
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
                };
                requests.push(req);
            }
        }

        qm.add_items(requests).await;
    }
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
        let effective_path = settings.resolve_effective_download_path();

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
                };
                qm.add_items(vec![req]).await;
                break;
            }
        }
    }
}
