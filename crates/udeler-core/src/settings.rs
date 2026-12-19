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
pub struct AppSettings {
    pub download_path: PathBuf,
    #[serde(default)]
    pub storage_mode: DownloadStorageMode,
    pub video_quality: String,
    pub skip_subtitles: bool,
    pub skip_attachments: bool,
    pub auto_retry: bool,
    pub max_concurrent_downloads: usize,
    pub speed_limit_kb: Option<u64>,
    #[serde(default)]
    pub schedule_enabled: bool,
    #[serde(default = "default_schedule_start")]
    pub schedule_start: String,
    #[serde(default = "default_schedule_end")]
    pub schedule_end: String,
    #[serde(default)]
    pub close_to_tray: bool,
    #[serde(default)]
    pub discord_rpc_enabled: bool,
    #[serde(default)]
    pub discord_rpc_privacy: bool,
    #[serde(default)]
    pub vault_mode: bool,
    pub subdomain: Option<String>,
    #[serde(default = "default_language")]
    pub language: String,
    pub dark_mode: bool,
    #[serde(default)]
    pub theme_preset: usize,
    #[serde(default)]
    pub profiles: Vec<SavedProfile>,
    #[serde(default)]
    pub active_profile_id: Option<String>,
    #[serde(default)]
    pub last_seen_version: Option<String>,
    #[serde(default)]
    pub pinned_course_ids: Vec<u64>,
    #[serde(default)]
    pub volumes: Vec<StorageVolume>,
    #[serde(default)]
    pub course_volumes: HashMap<u64, String>,
    #[serde(default)]
    pub watch_progress: HashMap<u64, WatchProgress>,
    #[serde(default)]
    pub course_known_lectures: HashMap<u64, Vec<u64>>,
    #[serde(default)]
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
            discord_rpc_privacy: false,
            vault_mode: false,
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
                    let safe_name: String = prof
                        .name
                        .chars()
                        .map(|c| match c {
                            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
                            _ => c,
                        })
                        .collect();
                    let folder = safe_name.trim();
                    if !folder.is_empty() {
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
        let path = Self::settings_file_path();
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(mut settings) = serde_json::from_str::<AppSettings>(&content) {
                    if settings.download_path.as_os_str().is_empty() {
                        settings.download_path = Self::resolve_default_download_path();
                    }
                    if settings.profiles.len() > Self::MAX_PROFILES {
                        settings.profiles.truncate(Self::MAX_PROFILES);
                    }
                    return settings;
                }
            }
        }
        let default_settings = Self::default();
        let _ = default_settings.save();
        default_settings
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        let path = Self::settings_file_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(path, json)
    }

    fn storage_dir() -> PathBuf {
        #[cfg(test)]
        {
            let dir = std::env::temp_dir().join(format!("udeler_core_test_{}", std::process::id()));
            let _ = fs::create_dir_all(&dir);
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
        match vault.encrypt(token.trim()) {
            Ok(encrypted) => fs::write(token_path, encrypted),
            Err(e) => Err(std::io::Error::other(e)),
        }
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
}
