use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const MANIFEST_FILENAME: &str = ".udeler-manifest.json";

static MANIFEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn manifest_mutex() -> &'static Mutex<()> {
    MANIFEST_LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestEntry {
    #[serde(default)]
    pub course_id: Option<u64>,
    #[serde(default)]
    pub lecture_id: Option<u64>,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub is_vault: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityManifest {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub files: BTreeMap<String, ManifestEntry>,
}

fn default_version() -> u32 {
    1
}

impl Default for IntegrityManifest {
    fn default() -> Self {
        Self {
            version: default_version(),
            files: BTreeMap::new(),
        }
    }
}

/// Streams a file with a 1 MB buffer and returns `(byte_length, raw_32_byte_sha256)`.
pub fn compute_file_sha256_raw(path: &Path) -> io::Result<(u64, [u8; 32])> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((total, digest))
}

/// Streams a file with a 1 MB buffer and returns `(byte_length, lowercase_hex_sha256)`.
pub fn compute_file_sha256(path: &Path) -> io::Result<(u64, String)> {
    let (total, digest) = compute_file_sha256_raw(path)?;
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{:02x}", b));
    }
    Ok((total, hex))
}

/// Converts an absolute file path inside `root` into a portable forward-slash relative key.
pub fn normalize_rel_path(root: &Path, full_path: &Path) -> Option<String> {
    let rel = full_path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        parts.push(comp.as_os_str().to_string_lossy().to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

impl IntegrityManifest {
    pub fn manifest_path(root: &Path) -> PathBuf {
        root.join(MANIFEST_FILENAME)
    }

    pub fn load(root: &Path) -> Self {
        let path = Self::manifest_path(root);
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Self>(&raw) {
                return parsed;
            }
        }
        Self::default()
    }

    /// Writes the manifest atomically via a private synced temporary file + rename.
    pub fn save(&self, root: &Path) -> io::Result<()> {
        let final_path = Self::manifest_path(root);
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        crate::vault::write_file_atomic_private(&final_path, json.as_bytes())
    }
}

/// Computes the SHA-256 of a finalized file and records it in `root/.udeler-manifest.json`.
pub fn record_downloaded_file(
    root: &Path,
    full_path: &Path,
    course_id: Option<u64>,
    lecture_id: Option<u64>,
) -> io::Result<ManifestEntry> {
    let (size, sha256) = compute_file_sha256(full_path)?;
    let is_vault = full_path
        .file_name()
        .map(|n| n.to_string_lossy().ends_with(".udeler"))
        .unwrap_or(false);
    let entry = ManifestEntry {
        course_id,
        lecture_id,
        size,
        sha256,
        is_vault,
    };

    if let Some(rel) = normalize_rel_path(root, full_path) {
        let _guard = manifest_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let mut manifest = IntegrityManifest::load(root);
        manifest.files.insert(rel, entry.clone());
        manifest.save(root)?;
    }

    Ok(entry)
}

/// Removes a deleted or moved file's entry from `root/.udeler-manifest.json`.
pub fn remove_manifest_entry(root: &Path, full_path: &Path) {
    if let Some(rel) = normalize_rel_path(root, full_path) {
        let _guard = manifest_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let mut manifest = IntegrityManifest::load(root);
        if manifest.files.remove(&rel).is_some() {
            let _ = manifest.save(root);
        }
    }
}

/// Removes all entries under a course directory prefix from `root/.udeler-manifest.json`.
pub fn remove_course_manifest_entries(root: &Path, clean_course_dir: &str) {
    let prefix = format!("{}/", clean_course_dir);
    let _guard = manifest_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let mut manifest = IntegrityManifest::load(root);
    let before = manifest.files.len();
    manifest.files.retain(|k, _| !k.starts_with(&prefix));
    if manifest.files.len() != before {
        let _ = manifest.save(root);
    }
}

/// Batch-merges entries into `root/.udeler-manifest.json` atomically.
pub fn merge_manifest_entries(
    root: &Path,
    additions: Vec<(String, ManifestEntry)>,
) -> io::Result<()> {
    if additions.is_empty() {
        return Ok(());
    }
    let _guard = manifest_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let mut manifest = IntegrityManifest::load(root);
    for (rel, entry) in additions {
        manifest.files.insert(rel, entry);
    }
    manifest.save(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_record_verify_and_remove() {
        let root = std::env::temp_dir().join("udeler_manifest_unit_test");
        let _ = fs::remove_dir_all(&root);
        let chapter = root.join("Rust Course").join("01 Intro");
        fs::create_dir_all(&chapter).unwrap();

        let video = chapter.join("01 - Welcome [ID_42].mp4");
        fs::write(&video, b"fake video bytes for sha256 verification").unwrap();

        let entry = record_downloaded_file(&root, &video, Some(100), Some(42)).unwrap();
        assert_eq!(entry.size, 40);
        assert_eq!(entry.sha256.len(), 64);
        assert!(!entry.is_vault);

        let loaded = IntegrityManifest::load(&root);
        let key = normalize_rel_path(&root, &video).unwrap();
        assert_eq!(key, "Rust Course/01 Intro/01 - Welcome [ID_42].mp4");
        assert_eq!(loaded.files.get(&key), Some(&entry));

        // Remove entry and ensure manifest updates cleanly
        remove_manifest_entry(&root, &video);
        let reloaded = IntegrityManifest::load(&root);
        assert!(!reloaded.files.contains_key(&key));

        let _ = fs::remove_dir_all(&root);
    }
}
