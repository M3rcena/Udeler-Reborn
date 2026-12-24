use crate::vault::Vault;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// External drive or custom storage volume registered by the user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageVolume {
    pub id: String,
    pub name: String,
    pub root_path: PathBuf,
}

impl StorageVolume {
    pub fn is_online(&self) -> bool {
        self.root_path.exists()
    }
}

/// Offline watch progress for a downloaded lecture (supports exact-second resume).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WatchProgress {
    pub is_completed: bool,
    pub last_opened_unix: u64,
    #[serde(default)]
    pub position_secs: u64,
    #[serde(default)]
    pub duration_secs: u64,
}

/// Timestamped study note / bookmark attached to an offline course (Experimental Zone feature).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CourseNote {
    pub id: String,
    pub course_title: String,
    #[serde(default)]
    pub lecture_title: String,
    #[serde(default)]
    pub timestamp_label: String,
    pub body: String,
    pub created_at_unix: u64,
}

impl WatchProgress {
    pub fn progress_ratio(&self) -> f32 {
        if self.is_completed {
            1.0
        } else if self.duration_secs > 0 {
            ((self.position_secs as f32) / (self.duration_secs as f32)).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

static PROFILE_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn generate_profile_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = PROFILE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("prof_{}_{}", nanos, seq)
}

/// Controls how downloads are organized across multiple Udemy profiles
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum DownloadStorageMode {
    /// All profiles save into `<download_path>/<Course Title>`
    #[default]
    SharedPool = 0,
    /// Profiles save into `<download_path>/<Profile Name>/<Course Title>`
    OrganizedSubfolders = 1,
    /// Each profile can specify its own custom folder path
    SeparatePerProfile = 2,
}

impl DownloadStorageMode {
    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::OrganizedSubfolders,
            2 => Self::SeparatePerProfile,
            _ => Self::SharedPool,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::SharedPool => 0,
            Self::OrganizedSubfolders => 1,
            Self::SeparatePerProfile => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedProfile {
    pub id: String,
    pub name: String,
    pub subdomain: Option<String>,
    pub avatar_url: Option<String>,
    pub encrypted_token: String,
    pub color_index: usize,
    #[serde(default)]
    pub custom_download_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    pub download_path: PathBuf,
    pub storage_mode: DownloadStorageMode,
    pub video_quality: String,
    pub skip_subtitles: bool,
    pub skip_attachments: bool,
    pub auto_retry: bool,
    pub max_concurrent_downloads: usize,
    pub speed_limit_kb: Option<u64>,
    pub schedule_enabled: bool,
    pub schedule_start: String,
    pub schedule_end: String,
    pub close_to_tray: bool,
    pub discord_rpc_enabled: bool,
    pub discord_rpc_privacy: bool,
    pub vault_mode: bool,
    pub allow_insecure_headless_vault: bool,
    /// User preference for enabling Experimental Zone features. NEVER unlocks experimental
    /// features on its own — live online backend verification is always required at runtime.
    pub experimental_zone_enabled: bool,
    /// Vault-encrypted opaque session token for the Experimental Zone backend.
    pub experimental_session_encrypted: Option<String>,
    /// Linked OAuth provider name (`"discord"` or `"github"`) for UI display only.
    pub experimental_provider: Option<String>,
    /// Linked OAuth username for UI display only.
    pub experimental_username: Option<String>,
    /// Experimental: Local FFmpeg audio-only / podcast export (.m4a)
    pub exp_audio_export: bool,
    /// Experimental: Local FFmpeg H.265/720p video storage saver
    pub exp_video_compress: bool,
    /// Experimental: Offline subtitle tools (.vtt->.srt, soft-sub merge, course transcript .md)
    pub exp_subtitle_tools: bool,
    /// Experimental: Offline course notes & bookmarks with Obsidian/Markdown export
    pub exp_course_notes: bool,
    /// Experimental: Compact multi-column course grid layout
    pub exp_compact_grid: bool,
    /// Experimental: Opt in to GitHub pre-release / beta builds in the self-updater
    pub exp_beta_updates: bool,
    /// Experimental: Explicit absolute path override for the FFmpeg executable
    pub exp_custom_ffmpeg_path: Option<PathBuf>,
    /// Experimental: Custom lecture filename template (`{index}`, `{title}`, `{chapter}`, `{course}`)
    pub exp_filename_template: String,
    /// Saved study notes keyed by course title
    pub course_notes: HashMap<String, Vec<CourseNote>>,
    pub subdomain: Option<String>,
    pub language: String,
    pub dark_mode: bool,
    pub theme_preset: usize,
    pub profiles: Vec<SavedProfile>,
    pub active_profile_id: Option<String>,
    pub last_seen_version: Option<String>,
    pub pinned_course_ids: Vec<u64>,
    pub volumes: Vec<StorageVolume>,
    pub course_volumes: HashMap<u64, String>,
    pub watch_progress: HashMap<u64, WatchProgress>,
    pub course_known_lectures: HashMap<u64, Vec<u64>>,
    pub course_new_lecture_counts: HashMap<u64, usize>,
}

fn default_schedule_start() -> String {
    "01:00".to_string()
}

fn default_schedule_end() -> String {
    "06:00".to_string()
}

fn default_language() -> String {
    "EnglishUS".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            download_path: Self::resolve_default_download_path(),
            storage_mode: DownloadStorageMode::SharedPool,
            video_quality: "Auto".to_string(),
            skip_subtitles: false,
            skip_attachments: false,
            auto_retry: true,
            max_concurrent_downloads: 3,
            speed_limit_kb: None,
            schedule_enabled: false,
            schedule_start: default_schedule_start(),
            schedule_end: default_schedule_end(),
            close_to_tray: false,
            discord_rpc_enabled: false,
            discord_rpc_privacy: true,
            vault_mode: false,
            allow_insecure_headless_vault: false,
            experimental_zone_enabled: false,
            experimental_session_encrypted: None,
            experimental_provider: None,
            experimental_username: None,
            exp_audio_export: false,
            exp_video_compress: false,
            exp_subtitle_tools: false,
            exp_course_notes: false,
            exp_compact_grid: false,
            exp_beta_updates: false,
            exp_custom_ffmpeg_path: None,
            exp_filename_template: "{index} - {title}".to_string(),
            course_notes: HashMap::new(),
            subdomain: None,
            language: default_language(),
            dark_mode: true,
            theme_preset: 0,
            profiles: Vec::new(),
            active_profile_id: None,
            last_seen_version: None,
            pinned_course_ids: Vec::new(),
            volumes: Vec::new(),
            course_volumes: HashMap::new(),
            watch_progress: HashMap::new(),
            course_known_lectures: HashMap::new(),
            course_new_lecture_counts: HashMap::new(),
        }
    }
}

impl AppSettings {
    pub const MAX_PROFILES: usize = 5;

    pub fn resolve_default_download_path() -> PathBuf {
        if let Some(user_dirs) = directories::UserDirs::new() {
            if let Some(download_dir) = user_dirs.download_dir() {
                return download_dir.join("Udeler");
            }
            if let Some(video_dir) = user_dirs.video_dir() {
                return video_dir.join("Udeler");
            }
            return user_dirs.home_dir().join("Udeler");
        }
        PathBuf::from("Udeler_Downloads")
    }

    /// Resolves the target download directory for the currently active profile
    /// according to `storage_mode` (SharedPool, OrganizedSubfolders, or SeparatePerProfile).
    pub fn resolve_effective_download_path(&self) -> PathBuf {
        let active_prof = self
            .active_profile_id
            .as_deref()
            .and_then(|id| self.profiles.iter().find(|p| p.id == id));

        match self.storage_mode {
            DownloadStorageMode::SharedPool => self.download_path.clone(),
            DownloadStorageMode::OrganizedSubfolders => {
                if let Some(prof) = active_prof {
                    let mut safe_name: String = prof
                        .name
                        .chars()
                        .filter(|c| !c.is_control())
                        .map(|c| match c {
                            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
                            _ => c,
                        })
                        .collect();
                    while safe_name.contains("..") {
                        safe_name = safe_name.replace("..", "_");
                    }
                    let folder = safe_name.trim_matches(|c: char| c.is_whitespace() || c == '.');
                    if !folder.is_empty() && folder != "." && folder != ".." {
                        return self.download_path.join(folder);
                    }
                }
                self.download_path.clone()
            }
            DownloadStorageMode::SeparatePerProfile => {
                if let Some(prof) = active_prof {
                    if let Some(custom) = &prof.custom_download_path {
                        if !custom.as_os_str().is_empty() {
                            return custom.clone();
                        }
                    }
                }
                self.download_path.clone()
            }
        }
    }

    /// Checks whether the current local clock time falls inside `[schedule_start, schedule_end)`
    pub fn is_within_schedule_window(&self, current_hour: u32, current_min: u32) -> bool {
        if !self.schedule_enabled {
            return true;
        }
        let parse_hm = |s: &str| -> Option<u32> {
            let (h, m) = s.trim().split_once(':')?;
            let hh: u32 = h.parse().ok()?;
            let mm: u32 = m.parse().ok()?;
            Some(hh.min(23) * 60 + mm.min(59))
        };

        let Some(start_mins) = parse_hm(&self.schedule_start) else {
            return true;
        };
        let Some(end_mins) = parse_hm(&self.schedule_end) else {
            return true;
        };
        let now_mins = current_hour * 60 + current_min;

        if start_mins < end_mins {
            now_mins >= start_mins && now_mins < end_mins
        } else {
            now_mins >= start_mins || now_mins < end_mins
        }
    }

    pub fn is_course_pinned(&self, course_id: u64) -> bool {
        self.pinned_course_ids.contains(&course_id)
    }

    pub fn toggle_pin_course(&mut self, course_id: u64) -> bool {
        if let Some(pos) = self
            .pinned_course_ids
            .iter()
            .position(|&id| id == course_id)
        {
            self.pinned_course_ids.remove(pos);
            false
        } else {
            self.pinned_course_ids.push(course_id);
            true
        }
    }

    pub fn register_volume(&mut self, name: String, root_path: PathBuf) -> StorageVolume {
        if let Some(existing) = self.volumes.iter_mut().find(|v| v.root_path == root_path) {
            existing.name = name;
            return existing.clone();
        }
        let vol = StorageVolume {
            id: generate_profile_id().replace("prof_", "vol_"),
            name,
            root_path,
        };
        self.volumes.push(vol.clone());
        vol
    }

    pub fn remove_volume(&mut self, volume_id: &str) {
        self.volumes.retain(|v| v.id != volume_id);
        self.course_volumes.retain(|_, v_id| v_id != volume_id);
    }

    pub fn map_course_to_volume(&mut self, course_id: u64, volume_id: Option<String>) {
        match volume_id {
            Some(id) if !id.is_empty() => {
                self.course_volumes.insert(course_id, id);
            }
            _ => {
                self.course_volumes.remove(&course_id);
            }
        }
    }

    /// Resolves the download root for a specific course, respecting registered external volumes
    /// before falling back to the profile's effective download path.
    pub fn resolve_course_download_path(&self, course_id: u64) -> PathBuf {
        if let Some(vol_id) = self.course_volumes.get(&course_id) {
            if let Some(vol) = self.volumes.iter().find(|v| &v.id == vol_id) {
                return vol.root_path.clone();
            }
        }
        self.resolve_effective_download_path()
    }

    pub fn mark_lecture_watched(&mut self, lecture_id: u64, is_completed: bool) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entry = self.watch_progress.entry(lecture_id).or_default();
        entry.is_completed = is_completed;
        entry.last_opened_unix = now;
    }

    pub fn is_lecture_watched(&self, lecture_id: u64) -> bool {
        self.watch_progress
            .get(&lecture_id)
            .map(|p| p.is_completed)
            .unwrap_or(false)
    }

    pub fn load() -> Self {
        Self::load_from_path(&Self::settings_file_path())
    }

    pub fn load_from_path(path: &std::path::Path) -> Self {
        if path.exists() {
            match fs::read_to_string(path) {
                Ok(content) => match serde_json::from_str::<AppSettings>(&content) {
                    Ok(mut settings) => {
                        if settings.download_path.as_os_str().is_empty() {
                            settings.download_path = Self::resolve_default_download_path();
                        }
                        if settings.profiles.len() > Self::MAX_PROFILES {
                            settings.profiles.truncate(Self::MAX_PROFILES);
                        }
                        return settings;
                    }
                    Err(parse_err) => {
                        // Preserve corrupt settings file instead of silently wiping profiles/tokens
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        let backup_name = format!("settings.json.corrupt-{}", ts);
                        let backup_path = path
                            .parent()
                            .map(|p| p.join(&backup_name))
                            .unwrap_or_else(|| PathBuf::from(&backup_name));
                        let _ = fs::rename(path, &backup_path);
                        tracing::error!(
                            error = %parse_err,
                            backup = %backup_path.display(),
                            "Failed to parse settings.json; backed up corrupt file and loaded defaults"
                        );
                        return Self::default();
                    }
                },
                Err(io_err) => {
                    tracing::error!(
                        error = %io_err,
                        path = %path.display(),
                        "Failed to read settings.json; returning defaults without overwriting"
                    );
                    return Self::default();
                }
            }
        }
        let default_settings = Self::default();
        let _ = default_settings.save_to_path(path);
        default_settings
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        self.save_to_path(&Self::settings_file_path())
    }

    /// Crash-safe atomic write: writes JSON to a private sibling `.tmp` file (`0o600` on Unix),
    /// calls `sync_all()` to flush buffers to disk, then atomically renames over `path`.
    pub fn save_to_path(&self, path: &std::path::Path) -> Result<(), std::io::Error> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        crate::vault::write_file_atomic_private(path, json.as_bytes())
    }

    fn storage_dir() -> PathBuf {
        #[cfg(test)]
        {
            let dir = std::env::temp_dir().join(format!("udeler_core_test_{}", std::process::id()));
            let _ = fs::create_dir_all(&dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            }
            dir
        }

        #[cfg(not(test))]
        {
            Vault::get_storage_path()
        }
    }

    fn settings_file_path() -> PathBuf {
        Self::storage_dir().join("settings.json")
    }

    pub fn upsert_profile(
        &mut self,
        vault: &Vault,
        name: String,
        subdomain: Option<String>,
        avatar_url: Option<String>,
        raw_token: &str,
    ) -> Result<SavedProfile, String> {
        let encrypted_token = vault.encrypt(raw_token.trim())?;
        let clean_sub = subdomain
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&name) && p.subdomain == clean_sub)
        {
            existing.encrypted_token = encrypted_token;
            if avatar_url.is_some() {
                existing.avatar_url = avatar_url;
            }
            let updated = existing.clone();
            self.active_profile_id = Some(updated.id.clone());
            self.subdomain = clean_sub;
            let _ = self.save();
            return Ok(updated);
        }

        if self.profiles.len() >= Self::MAX_PROFILES {
            return Err("Maximum of 5 accounts reached. Remove an existing profile first.".into());
        }

        let id = generate_profile_id();
        let color_index = self.profiles.len() % 5;

        let profile = SavedProfile {
            id: id.clone(),
            name,
            subdomain: clean_sub.clone(),
            avatar_url,
            encrypted_token,
            color_index,
            custom_download_path: None,
        };

        self.profiles.push(profile.clone());
        self.active_profile_id = Some(id);
        self.subdomain = clean_sub;
        let _ = self.save();
        Ok(profile)
    }

    pub fn set_active_profile_custom_path(&mut self, custom_path: Option<PathBuf>) {
        if let Some(active_id) = &self.active_profile_id {
            if let Some(prof) = self.profiles.iter_mut().find(|p| &p.id == active_id) {
                prof.custom_download_path = custom_path;
                let _ = self.save();
            }
        }
    }

    pub fn remove_profile(&mut self, profile_id: &str) {
        if let Some(pos) = self.profiles.iter().position(|p| p.id == profile_id) {
            self.profiles.remove(pos);
            if self.active_profile_id.as_deref() == Some(profile_id) {
                self.active_profile_id = None;
            }
            let _ = self.save();
        }
    }

    pub fn decrypt_profile_token(
        &self,
        vault: &Vault,
        profile_id: &str,
    ) -> Option<(SavedProfile, String)> {
        let prof = self.profiles.iter().find(|p| p.id == profile_id)?;
        let token = vault.decrypt(&prof.encrypted_token).ok()?;
        if token.trim().is_empty() {
            return None;
        }
        Some((prof.clone(), token))
    }

    /// Records exact second-by-second playback timestamp for a lecture.
    /// Automatically marks the lecture completed once playback reaches >= 90%.
    pub fn record_watch_timestamp(
        &mut self,
        lecture_id: u64,
        position_secs: u64,
        duration_secs: u64,
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entry = self.watch_progress.entry(lecture_id).or_default();
        entry.last_opened_unix = now;
        entry.position_secs = position_secs;
        if duration_secs > 0 {
            entry.duration_secs = duration_secs;
            if position_secs.saturating_mul(100) >= duration_secs.saturating_mul(90) {
                entry.is_completed = true;
            }
        }
    }

    /// Compares fetched live lecture IDs against the stored baseline for `course_id`.
    /// Returns the list of newly added lecture IDs (empty on the very first baseline fetch),
    /// and updates the stored baseline + `course_new_lecture_counts`.
    pub fn sync_course_known_lectures(
        &mut self,
        course_id: u64,
        live_ids: &[u64],
        downloaded_ids: &std::collections::HashSet<u64>,
    ) -> std::collections::HashSet<u64> {
        let mut new_ids = std::collections::HashSet::new();
        if let Some(prev) = self.course_known_lectures.get(&course_id) {
            let prev_set: std::collections::HashSet<u64> = prev.iter().copied().collect();
            for &id in live_ids {
                if !prev_set.contains(&id) && !downloaded_ids.contains(&id) {
                    new_ids.insert(id);
                }
            }
        }
        self.course_known_lectures
            .insert(course_id, live_ids.to_vec());
        if new_ids.is_empty() {
            self.course_new_lecture_counts.remove(&course_id);
        } else {
            self.course_new_lecture_counts
                .insert(course_id, new_ids.len());
        }
        new_ids
    }

    pub fn load_saved_token(vault: &Vault) -> Option<String> {
        let token_path = Self::storage_dir().join("token.vault");
        if token_path.exists() {
            if let Ok(encrypted) = fs::read_to_string(token_path) {
                if let Ok(decrypted) = vault.decrypt(&encrypted) {
                    if !decrypted.is_empty() {
                        return Some(decrypted);
                    }
                }
            }
        }
        None
    }

    pub fn save_token(vault: &Vault, token: &str) -> Result<(), std::io::Error> {
        let token_path = Self::storage_dir().join("token.vault");
        if token.trim().is_empty() {
            if token_path.exists() {
                let _ = fs::remove_file(token_path);
            }
            return Ok(());
        }
        let encrypted = vault.encrypt(token.trim()).map_err(std::io::Error::other)?;
        crate::vault::write_file_atomic_private(&token_path, encrypted.as_bytes())
    }

    /// Encrypts and stores an Experimental Zone backend session token using the OS-keychain Vault.
    pub fn set_experimental_session(
        &mut self,
        vault: &Vault,
        session_token: &str,
        provider: &str,
        username: &str,
    ) -> Result<(), String> {
        let encrypted = vault
            .encrypt(session_token.trim())
            .map_err(|e| e.to_string())?;
        self.experimental_session_encrypted = Some(encrypted);
        self.experimental_provider = Some(provider.trim().to_ascii_lowercase());
        self.experimental_username = Some(username.trim().to_string());
        Ok(())
    }

    /// Decrypts the stored Experimental Zone backend session token if present.
    pub fn decrypt_experimental_session(&self, vault: &Vault) -> Option<String> {
        let enc = self.experimental_session_encrypted.as_deref()?;
        vault.decrypt(enc).ok().filter(|tok| !tok.trim().is_empty())
    }

    /// Clears the linked Experimental Zone account and disables the experimental master switch.
    pub fn clear_experimental_session(&mut self) {
        self.experimental_zone_enabled = false;
        self.experimental_session_encrypted = None;
        self.experimental_provider = None;
        self.experimental_username = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_watch_timestamp_and_new_lecture_detection() {
        let mut settings = AppSettings::default();
        settings.record_watch_timestamp(101, 45, 100);
        let wp = settings.watch_progress.get(&101).unwrap();
        assert!(!wp.is_completed);
        assert_eq!(wp.position_secs, 45);
        assert!((wp.progress_ratio() - 0.45).abs() < 0.01);

        settings.record_watch_timestamp(101, 92, 100);
        assert!(settings.watch_progress.get(&101).unwrap().is_completed);

        let dl: std::collections::HashSet<u64> = [1, 2].into_iter().collect();
        // First baseline: 0 new lectures reported
        let first = settings.sync_course_known_lectures(55, &[1, 2, 3], &dl);
        assert!(first.is_empty());
        // Instructor uploads lecture 4 & 5
        let second = settings.sync_course_known_lectures(55, &[1, 2, 3, 4, 5], &dl);
        assert_eq!(second.len(), 2);
        assert!(second.contains(&4));
        assert!(second.contains(&5));
        assert_eq!(settings.course_new_lecture_counts.get(&55), Some(&2));
    }

    #[test]
    fn test_default_download_path() {
        let default_path = AppSettings::resolve_default_download_path();
        assert!(!default_path.as_os_str().is_empty());
        assert!(default_path.ends_with("Udeler"));
    }

    #[test]
    fn test_settings_partial_json_defaults_and_corrupt_backup() {
        let dir = std::env::temp_dir().join(format!(
            "udeler_settings_atomic_test_{}_{}",
            std::process::id(),
            u64::from_le_bytes(Vault::random_bytes::<8>())
        ));
        fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("settings.json");

        // 1. Partial JSON from an older/newer version MUST deserialize cleanly via #[serde(default)]
        fs::write(
            &settings_path,
            r#"{"video_quality":"1080p","dark_mode":false}"#,
        )
        .unwrap();
        let loaded = AppSettings::load_from_path(&settings_path);
        assert_eq!(loaded.video_quality, "1080p");
        assert!(!loaded.dark_mode);
        assert_eq!(loaded.max_concurrent_downloads, 3);
        assert_eq!(loaded.language, "EnglishUS");

        // 2. Atomic save writes valid JSON with no leftover .tmp files
        loaded.save_to_path(&settings_path).unwrap();
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(!entries.iter().any(|n| n.ends_with(".tmp")));

        // 3. Corrupt JSON MUST be backed up to settings.json.corrupt-* instead of wiped
        fs::write(&settings_path, "{ truncated json").unwrap();
        let recovered = AppSettings::load_from_path(&settings_path);
        assert_eq!(recovered.video_quality, "Auto");
        let after: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            after
                .iter()
                .any(|n| n.starts_with("settings.json.corrupt-")),
            "expected corrupt backup in {:?}",
            after
        );
        assert!(!settings_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_storage_mode_effective_paths() {
        let vault = Vault::new();
        let mut settings = AppSettings {
            download_path: PathBuf::from("/tmp/udeler_base"),
            ..Default::default()
        };
        settings.download_path = PathBuf::from("/tmp/udeler_base");

        let prof = settings
            .upsert_profile(
                &vault,
                "Work Account".into(),
                Some("acme".into()),
                None,
                "tok_123",
            )
            .expect("profile created");

        // Mode 0: SharedPool -> /tmp/udeler_base
        settings.storage_mode = DownloadStorageMode::SharedPool;
        assert_eq!(
            settings.resolve_effective_download_path(),
            PathBuf::from("/tmp/udeler_base")
        );

        // Mode 1: OrganizedSubfolders -> /tmp/udeler_base/Work Account
        settings.storage_mode = DownloadStorageMode::OrganizedSubfolders;
        assert_eq!(
            settings.resolve_effective_download_path(),
            PathBuf::from("/tmp/udeler_base/Work Account")
        );

        // Mode 2: SeparatePerProfile -> custom path if set, else fallback to base
        settings.storage_mode = DownloadStorageMode::SeparatePerProfile;
        assert_eq!(
            settings.resolve_effective_download_path(),
            PathBuf::from("/tmp/udeler_base")
        );

        settings.set_active_profile_custom_path(Some(PathBuf::from("/mnt/ssd/work_udemy")));
        assert_eq!(
            settings.resolve_effective_download_path(),
            PathBuf::from("/mnt/ssd/work_udemy")
        );

        settings.remove_profile(&prof.id);
        assert!(settings.profiles.is_empty());
    }

    #[test]
    fn test_max_five_profiles_limit() {
        let vault = Vault::new();
        let mut settings = AppSettings::default();

        for i in 1..=5 {
            let res = settings.upsert_profile(
                &vault,
                format!("User {}", i),
                None,
                None,
                &format!("token_{}", i),
            );
            assert!(res.is_ok());
        }
        assert_eq!(settings.profiles.len(), 5);

        // 6th distinct profile must be rejected
        let sixth = settings.upsert_profile(&vault, "User 6".into(), None, None, "token_6");
        assert!(sixth.is_err());

        // Updating an existing profile (User 3) must still succeed
        let update_existing =
            settings.upsert_profile(&vault, "User 3".into(), None, None, "new_token_3");
        assert!(update_existing.is_ok());
        assert_eq!(settings.profiles.len(), 5);
    }

    #[test]
    fn test_delete_single_profile_only_removes_one() {
        let vault = Vault::new();
        let mut settings = AppSettings::default();

        for i in 1..=5 {
            settings
                .upsert_profile(
                    &vault,
                    format!("User {}", i),
                    None,
                    None,
                    &format!("tok_{}", i),
                )
                .expect("should insert up to 5 profiles");
        }
        assert_eq!(settings.profiles.len(), 5);

        let unique_ids: std::collections::HashSet<&str> =
            settings.profiles.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(unique_ids.len(), 5, "all profile IDs must be unique");

        let target_id = settings.profiles[2].id.clone();
        settings.remove_profile(&target_id);
        assert_eq!(
            settings.profiles.len(),
            4,
            "deleting 1 profile must leave 4"
        );
        assert!(!settings.profiles.iter().any(|p| p.id == target_id));
    }

    #[test]
    fn test_schedule_window_evaluation() {
        let mut settings = AppSettings {
            schedule_enabled: true,
            schedule_start: "01:00".into(),
            schedule_end: "06:00".into(),
            ..Default::default()
        };

        assert!(settings.is_within_schedule_window(2, 30));
        assert!(!settings.is_within_schedule_window(14, 0));

        // Overnight wrap-around window (22:00 -> 04:00)
        settings.schedule_start = "22:00".into();
        settings.schedule_end = "04:00".into();
        assert!(settings.is_within_schedule_window(23, 15));
        assert!(settings.is_within_schedule_window(1, 45));
        assert!(!settings.is_within_schedule_window(12, 0));
    }

    #[test]
    fn test_pinning_volumes_and_watch_progress() {
        let mut settings = AppSettings {
            download_path: PathBuf::from("/tmp/default_dl"),
            ..Default::default()
        };

        assert!(!settings.is_course_pinned(42));
        assert!(settings.toggle_pin_course(42));
        assert!(settings.is_course_pinned(42));
        assert!(!settings.toggle_pin_course(42));

        let vol = settings.register_volume("External SSD".into(), PathBuf::from("/mnt/ssd/udemy"));
        settings.map_course_to_volume(99, Some(vol.id.clone()));
        assert_eq!(
            settings.resolve_course_download_path(99),
            PathBuf::from("/mnt/ssd/udemy")
        );
        assert_eq!(
            settings.resolve_course_download_path(100),
            PathBuf::from("/tmp/default_dl")
        );

        settings.remove_volume(&vol.id);
        assert_eq!(
            settings.resolve_course_download_path(99),
            PathBuf::from("/tmp/default_dl")
        );

        assert!(!settings.is_lecture_watched(777));
        settings.mark_lecture_watched(777, true);
        assert!(settings.is_lecture_watched(777));
    }

    #[cfg(unix)]
    #[test]
    fn test_private_config_dir_and_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("udeler_priv_perm_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let settings_path = dir.join("settings.json");

        let s = AppSettings::default();
        s.save_to_path(&settings_path).unwrap();

        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "config dir should be 0700");
        assert_eq!(file_mode, 0o600, "settings.json should be 0600");

        let _ = fs::remove_dir_all(&dir);
    }
}
