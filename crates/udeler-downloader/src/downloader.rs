use crate::throttle::BandwidthLimiter;
use futures_util::StreamExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedSender;

use udeler_core::api::UdemyClient;
use udeler_core::models::{DownloadUrl, LectureDetailResponse};
use udeler_core::vault::Vault;

const VAULT_HEADER_V1: &str = "UDELER_VAULT_V1\n";
const VAULT_HEADER_V2: &[u8] = b"UDELER_VAULT_V2\n";
const VAULT_HEADER_V3: &[u8] = b"UDELER_VAULT_V3\n";
const VAULT_CHUNK_SIZE: usize = 1024 * 1024; // 1 MB streaming chunks
/// Maximum valid ciphertext length for a single Vault V2/V3 chunk (`VAULT_CHUNK_SIZE + 16-byte GCM tag`).
/// Enforced before allocating buffers to prevent 4 GiB OOM DoS from corrupted or crafted files.
pub const MAX_VAULT_CHUNK_CT_LEN: usize = VAULT_CHUNK_SIZE + 16;
const MAX_AUTO_RETRIES: u32 = 5;
const MAX_PLAYLIST_BYTES: usize = 10 * 1024 * 1024; // 10 MB max .m3u8 playlist
const MAX_SUBTITLE_BYTES: usize = 10 * 1024 * 1024; // 10 MB max .vtt subtitle
const MAX_ATTACHMENT_BYTES: u64 = 512 * 1024 * 1024; // 512 MB max attachment
const MAX_MEDIA_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GB max media file

/// Resolves an absolute, verified `ffmpeg` executable path (never searching relative/CWD
/// directories, preventing Windows current-directory binary hijacking).
/// Honors explicit absolute overrides via `UDELER_FFMPEG` or `FFMPEG_PATH`.
fn resolve_ffmpeg_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };

    for env_var in ["UDELER_FFMPEG", "FFMPEG_PATH"] {
        if let Ok(val) = std::env::var(env_var) {
            let p = PathBuf::from(val.trim());
            if p.is_absolute() && p.is_file() {
                return std::fs::canonicalize(&p).ok().or(Some(p));
            }
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            // Strictly skip empty or relative PATH entries (e.g. `.`) to block CWD hijacking
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = candidate.metadata() {
                        if meta.permissions().mode() & 0o111 == 0 {
                            continue;
                        }
                    }
                }
                return std::fs::canonicalize(&candidate).ok().or(Some(candidate));
            }
        }
    }

    #[cfg(unix)]
    let fallbacks = [
        "/usr/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/opt/homebrew/bin/ffmpeg",
    ];
    #[cfg(windows)]
    let fallbacks = [
        "C:\\Program Files\\ffmpeg\\bin\\ffmpeg.exe",
        "C:\\ffmpeg\\bin\\ffmpeg.exe",
    ];
    for p_str in fallbacks {
        let p = PathBuf::from(p_str);
        if p.is_file() {
            return std::fs::canonicalize(&p).ok().or(Some(p));
        }
    }
    None
}

async fn commit_part_file(
    part_path: &Path,
    plain_dest: &Path,
    vault_dest: &Path,
    vault_mode: bool,
) -> Result<PathBuf, DownloadError> {
    if vault_mode {
        encrypt_file_to_vault(part_path, vault_dest).await?;
        Ok(vault_dest.to_path_buf())
    } else {
        if fs::rename(part_path, plain_dest).await.is_err() {
            fs::copy(part_path, plain_dest).await?;
            let _ = fs::remove_file(part_path).await;
        }
        Ok(plain_dest.to_path_buf())
    }
}

/// Validates that an untrusted download URL (from API responses, HLS playlists, or redirects)
/// uses `https://`, carries no embedded userinfo, and targets a public domain name rather than
/// localhost, raw IP literals (loopback/LAN/cloud-metadata SSRF), or internal hostnames.
pub fn validate_download_url(raw_url: &str) -> Result<url::Url, DownloadError> {
    let parsed = url::Url::parse(raw_url.trim())
        .map_err(|e| DownloadError::AssetUnavailable(format!("Invalid download URL: {}", e)))?;

    if parsed.scheme() != "https" {
        return Err(DownloadError::AssetUnavailable(format!(
            "Blocked non-HTTPS download URL scheme: {}",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DownloadError::AssetUnavailable(
            "Blocked download URL containing credentials".into(),
        ));
    }

    match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            let is_blocked_host = lower.is_empty()
                || !lower.contains('.')
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
                || lower.ends_with(".lan")
                || lower.ends_with(".home.arpa");
            if is_blocked_host {
                return Err(DownloadError::AssetUnavailable(format!(
                    "Blocked private/local download host: {}",
                    domain
                )));
            }
            Ok(parsed)
        }
        Some(url::Host::Ipv4(_)) | Some(url::Host::Ipv6(_)) | None => {
            Err(DownloadError::AssetUnavailable(
                "Blocked download URL targeting a raw IP address or missing host".into(),
            ))
        }
    }
}

async fn read_bounded_bytes(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, DownloadError> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(DownloadError::AssetUnavailable(format!(
                "Response size {} exceeds limit of {} bytes",
                len, max_bytes
            )));
        }
    }
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        if out.len().saturating_add(bytes.len()) > max_bytes {
            return Err(DownloadError::AssetUnavailable(format!(
                "Response exceeded size limit of {} bytes",
                max_bytes
            )));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

#[derive(Error, Debug)]
pub enum DownloadError {
    #[error("API error: {0}")]
    Api(#[from] udeler_core::api::ApiError),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("Download canceled by user")]
    Canceled,
    #[error("Asset not found or DRM protected: {0}")]
    AssetUnavailable(String),
    #[error("Incomplete transfer: got {downloaded} of {expected} bytes")]
    Incomplete { downloaded: u64, expected: u64 },
    #[error("Vault encryption error: {0}")]
    Vault(String),
}

#[derive(Debug, Clone)]
pub struct DownloadItemRequest {
    pub course_id: u64,
    pub course_title: String,
    pub chapter_title: String,
    pub lecture_id: u64,
    pub lecture_title: String,
    pub lecture_index: u32,
    pub time_estimation: Option<u64>,
    /// Curriculum item classification (e.g., "Video", "Article", "Quiz", "Practice")
    pub item_type: String,
    pub download_path: PathBuf,
    pub video_quality: String,
    pub skip_subtitles: bool,
    pub skip_attachments: bool,
    pub vault_mode: bool,
    pub auto_retry: bool,
}

#[derive(Debug, Clone)]
pub enum DownloadProgressEvent {
    Started {
        lecture_id: u64,
        total_bytes: Option<u64>,
    },
    Progress {
        lecture_id: u64,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: f64,
        eta_secs: Option<u64>,
    },
    Completed {
        lecture_id: u64,
        file_path: PathBuf,
    },
    Failed {
        lecture_id: u64,
        error: String,
    },
    Canceled {
        lecture_id: u64,
    },
}

const MAX_FILENAME_BYTES: usize = 120;

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Hardens an untrusted course, chapter, lecture, or attachment name into a safe single path
/// component across Windows, macOS, and Linux:
/// - Strips ASCII/Unicode control characters and bidi overrides
/// - Replaces OS-illegal characters and neutralizes `..` traversal sequences
/// - Trims leading/trailing dots and whitespace (Windows silently strips trailing `.`/` `)
/// - Rejects `.`, `..`, and empty names (replaced with `"untitled"`)
/// - Prefixes Windows reserved device names (`CON`, `NUL`, `PRN`, `AUX`, `COM0`–`COM9`, `LPT0`–`LPT9`)
/// - Truncates safely on a UTF-8 char boundary (<= 120 bytes) while preserving short extensions
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
                )
        })
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            _ => c,
        })
        .collect();

    let mut cleaned = cleaned
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .to_string();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let mut out = if trimmed.is_empty() {
        "untitled".to_string()
    } else {
        trimmed.to_string()
    };

    if is_windows_reserved_name(&out) {
        out = format!("_{}", out);
    }

    if out.len() > MAX_FILENAME_BYTES {
        if let Some(dot) = out.rfind('.') {
            let ext = &out[dot..];
            if dot > 0 && ext.len() <= 16 && !ext.contains(' ') {
                let stem_budget = MAX_FILENAME_BYTES.saturating_sub(ext.len());
                let stem = truncate_utf8_bytes(&out[..dot], stem_budget)
                    .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
                let safe_stem = if stem.is_empty() { "untitled" } else { stem };
                out = format!("{}{}", safe_stem, ext);
            } else {
                out = truncate_utf8_bytes(&out, MAX_FILENAME_BYTES)
                    .trim_end_matches(|c: char| c.is_whitespace() || c == '.')
                    .to_string();
            }
        } else {
            out = truncate_utf8_bytes(&out, MAX_FILENAME_BYTES)
                .trim_end_matches(|c: char| c.is_whitespace() || c == '.')
                .to_string();
        }
        if out.is_empty() {
            out = "untitled".to_string();
        }
        if is_windows_reserved_name(&out) {
            out = format!("_{}", out);
        }
    }

    out
}

/// Final defense-in-depth containment guard verifying that `candidate`'s parent directory
/// canonicalizes inside `download_root` and that its file name is a single normal component.
pub fn ensure_within_root(download_root: &Path, candidate: &Path) -> Result<(), DownloadError> {
    use std::path::Component;

    let Some(parent) = candidate.parent() else {
        return Err(DownloadError::Vault("Invalid download target path".into()));
    };
    let Some(fname) = candidate.file_name() else {
        return Err(DownloadError::Vault("Missing target filename".into()));
    };
    let mut fname_components = Path::new(fname).components();
    match (fname_components.next(), fname_components.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => {
            return Err(DownloadError::Vault(
                "Unsafe filename component blocked".into(),
            ));
        }
    }

    let canon_root = std::fs::canonicalize(download_root)?;
    let canon_parent = std::fs::canonicalize(parent)?;
    if !canon_parent.starts_with(&canon_root) {
        return Err(DownloadError::Vault(format!(
            "Path traversal blocked: {:?} escapes download root {:?}",
            candidate, download_root
        )));
    }
    Ok(())
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("Invalid hex length".into());
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err("Invalid hex byte".into()),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        out.push((val(pair[0])? << 4) | val(pair[1])?);
    }
    Ok(out)
}

/// Reads up to `max_len` bytes into `buf` (looping over short reads until full or EOF).
fn read_full_chunk<R: std::io::Read>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> std::io::Result<usize> {
    buf.clear();
    buf.reserve(max_len + 16);
    let mut total = 0usize;
    let mut scratch = [0u8; 64 * 1024];
    while total < max_len {
        let want = (max_len - total).min(scratch.len());
        let n = reader.read(&mut scratch[..want])?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&scratch[..n]);
        total += n;
    }
    Ok(total)
}

/// Lightweight random-access index for a V2 `.udeler` Vault file.
/// Built in < 0.5 ms by seeking over chunk headers without decrypting any payload.
#[derive(Clone, Debug)]
pub struct VaultV2ChunkMeta {
    pub plain_offset: u64,
    pub plain_len: u32,
    pub file_offset: u64,
    pub ct_len: u32,
}

#[derive(Clone, Debug)]
pub struct VaultV2Index {
    pub total_plain_len: u64,
    pub chunks: Vec<VaultV2ChunkMeta>,
    /// Present for Vault V3 files (32-byte CSPRNG salt used for HKDF-SHA256 per-file key).
    pub v3_file_salt: Option<[u8; 32]>,
}

/// Scans only the binary frame headers of `enc_path` (Vault V2 or V3) to build an `O(1)` seek index.
/// Strictly validates `ct_len` bounds and exact file length so truncated frames, trailing garbage,
/// or forged 4 GiB chunk lengths are immediately rejected.
/// Returns `Ok(None)` for legacy V1 text-format vault files.
pub fn index_vault_v2(enc_path: &Path) -> Result<Option<VaultV2Index>, DownloadError> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(enc_path)?;
    let file_len = file.metadata()?.len();
    if file_len < 16 {
        return Err(DownloadError::Vault("Truncated vault header".into()));
    }

    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;

    let (v3_file_salt, mut file_offset) = if header == VAULT_HEADER_V3 {
        if file_len < 48 {
            return Err(DownloadError::Vault(
                "Truncated vault V3 salt header".into(),
            ));
        }
        let mut salt = [0u8; 32];
        file.read_exact(&mut salt)?;
        (Some(salt), 48u64)
    } else if header == VAULT_HEADER_V2 {
        (None, 16u64)
    } else {
        return Ok(None);
    };

    let mut chunks = Vec::new();
    let mut plain_offset: u64 = 0;
    let mut len_buf = [0u8; 4];

    while file_offset < file_len {
        if file_len - file_offset < 4 {
            return Err(DownloadError::Vault(
                "Truncated vault chunk length header at EOF".into(),
            ));
        }
        file.read_exact(&mut len_buf)?;
        let ct_len = u32::from_le_bytes(len_buf);
        if ct_len < 16 || (ct_len as usize) > MAX_VAULT_CHUNK_CT_LEN {
            return Err(DownloadError::Vault(format!(
                "Invalid vault chunk length: {} bytes",
                ct_len
            )));
        }
        let frame_bytes = 4u64
            .checked_add(12)
            .and_then(|v| v.checked_add(ct_len as u64))
            .ok_or_else(|| DownloadError::Vault("Vault frame size overflow".into()))?;
        let next_offset = file_offset
            .checked_add(frame_bytes)
            .ok_or_else(|| DownloadError::Vault("Vault file offset overflow".into()))?;
        if next_offset > file_len {
            return Err(DownloadError::Vault(
                "Truncated vault chunk frame exceeds file length".into(),
            ));
        }

        let plain_len = ct_len - 16;
        chunks.push(VaultV2ChunkMeta {
            plain_offset,
            plain_len,
            file_offset,
            ct_len,
        });
        plain_offset = plain_offset
            .checked_add(plain_len as u64)
            .ok_or_else(|| DownloadError::Vault("Vault plaintext length overflow".into()))?;
        file.seek(SeekFrom::Start(next_offset))?;
        file_offset = next_offset;
    }

    if v3_file_salt.is_some() && chunks.is_empty() {
        return Err(DownloadError::Vault("Empty Vault V3 container".into()));
    }

    Ok(Some(VaultV2Index {
        total_plain_len: plain_offset,
        chunks,
        v3_file_salt,
    }))
}

/// Decrypts ONLY the chunks overlapping plaintext byte range `[start..=end]` (supports V2 & V3)!
/// Reuses the process-wide `Vault::shared()` instance so Range requests never re-derive keys
/// or re-read `/etc/machine-id`.
pub fn read_vault_v2_range(
    enc_path: &Path,
    index: &VaultV2Index,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, DownloadError> {
    use std::io::{Read, Seek, SeekFrom};

    if index.total_plain_len == 0 || start > end || start >= index.total_plain_len {
        return Ok(Vec::new());
    }
    let clamped_end = end.min(index.total_plain_len - 1);
    let wanted_len = ((clamped_end - start) + 1) as usize;

    let first_idx = index
        .chunks
        .partition_point(|c| c.plain_offset + (c.plain_len as u64) <= start);

    let vault = Vault::shared();
    let file_key = index
        .v3_file_salt
        .as_ref()
        .map(|s| vault.derive_file_key(s));
    let total_chunks = index.chunks.len();
    let mut file = std::fs::File::open(enc_path)?;
    let mut out = Vec::with_capacity(wanted_len);
    let mut nonce_buf = [0u8; 12];
    let mut buf = Vec::new();

    for (rel_idx, chunk) in index.chunks[first_idx..].iter().enumerate() {
        if chunk.plain_offset > clamped_end {
            break;
        }
        if (chunk.ct_len as usize) < 16 || (chunk.ct_len as usize) > MAX_VAULT_CHUNK_CT_LEN {
            return Err(DownloadError::Vault(
                "Vault chunk length out of bounds".into(),
            ));
        }
        let chunk_idx = first_idx + rel_idx;
        let is_final = chunk_idx + 1 == total_chunks;
        file.seek(SeekFrom::Start(chunk.file_offset + 4))?;
        file.read_exact(&mut nonce_buf)?;
        buf.resize(chunk.ct_len as usize, 0);
        file.read_exact(&mut buf)?;
        if let Some(ref fk) = file_key {
            fk.decrypt_chunk_in_place(&nonce_buf, &mut buf, chunk_idx as u64, is_final)
                .map_err(DownloadError::Vault)?;
        } else {
            vault
                .decrypt_chunk_in_place(&nonce_buf, &mut buf)
                .map_err(DownloadError::Vault)?;
        }

        let slice_start = start.saturating_sub(chunk.plain_offset) as usize;
        let chunk_end = chunk.plain_offset + (buf.len() as u64);
        let slice_end = (clamped_end + 1).min(chunk_end) - chunk.plain_offset;
        out.extend_from_slice(&buf[slice_start..slice_end as usize]);
    }

    Ok(out)
}

/// Encrypts `src_path` into `enc_path` using the hardware-accelerated parallel V3 binary
/// streaming format (32-byte CSPRNG salt + HKDF-SHA256 per-file AES-256-GCM key + per-chunk
/// `(chunk_index, is_final)` AAD binding across CPU cores), then removes `src_path`.
pub async fn encrypt_file_to_vault(
    src_path: &Path,
    enc_path: &Path,
) -> Result<PathBuf, DownloadError> {
    let src_owned = src_path.to_path_buf();
    let enc_owned = enc_path.to_path_buf();

    tokio::task::spawn_blocking(move || -> Result<PathBuf, DownloadError> {
        use std::io::{BufReader, BufWriter, Write};

        let tmp_enc_path = PathBuf::from(format!("{}.tmp", enc_owned.display()));
        let vault = Vault::shared();
        let file_salt = Vault::random_file_salt_32();
        let file_key = vault
            .derive_file_key_for_write(&file_salt)
            .map_err(DownloadError::Vault)?;

        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);

        let src_file = std::fs::File::open(&src_owned)?;
        let mut reader = BufReader::with_capacity(4 * 1024 * 1024, src_file);

        let dst_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_enc_path)?;
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, dst_file);

        writer.write_all(VAULT_HEADER_V3)?;
        writer.write_all(&file_salt)?;

        let mut chunk_index: u64 = 0;
        let mut batch: Vec<(u64, bool, Vec<u8>)> = (0..workers)
            .map(|_| (0u64, false, Vec::with_capacity(VAULT_CHUNK_SIZE + 16)))
            .collect();
        // One-chunk lookahead so we always know with certainty which chunk is the final chunk
        // before encrypting it with `is_final = true` in AES-256-GCM AAD.
        let mut lookahead: Option<Vec<u8>> = {
            let mut first = Vec::with_capacity(VAULT_CHUNK_SIZE + 16);
            let n = read_full_chunk(&mut reader, &mut first, VAULT_CHUNK_SIZE)?;
            if n == 0 {
                // Even a 0-byte file gets one authenticated final empty chunk
                Some(Vec::new())
            } else {
                Some(first)
            }
        };

        while lookahead.is_some() {
            let mut filled = 0usize;
            while filled < workers {
                let Some(cur_buf) = lookahead.take() else {
                    break;
                };
                let mut next_buf = Vec::with_capacity(VAULT_CHUNK_SIZE + 16);
                let next_n = read_full_chunk(&mut reader, &mut next_buf, VAULT_CHUNK_SIZE)?;
                let is_final = next_n == 0;
                if !is_final {
                    lookahead = Some(next_buf);
                }

                batch[filled].0 = chunk_index;
                batch[filled].1 = is_final;
                batch[filled].2 = cur_buf;
                chunk_index += 1;
                filled += 1;

                if is_final {
                    break;
                }
            }
            if filled == 0 {
                break;
            }

            let active = &mut batch[..filled];
            let nonces: Result<Vec<[u8; 12]>, String> = std::thread::scope(|s| {
                let handles: Vec<_> = active
                    .iter_mut()
                    .map(|(idx, is_final, buf)| {
                        let idx_val = *idx;
                        let final_flag = *is_final;
                        let key_ref = &file_key;
                        s.spawn(move || key_ref.encrypt_chunk_in_place(buf, idx_val, final_flag))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| "Encryption worker thread panicked".to_string())?
                    })
                    .collect()
            });

            let nonces = nonces.map_err(DownloadError::Vault)?;
            for ((_, _, ciphertext), nonce) in active.iter().zip(nonces.iter()) {
                let len_bytes = (ciphertext.len() as u32).to_le_bytes();
                writer.write_all(&len_bytes)?;
                writer.write_all(nonce)?;
                writer.write_all(ciphertext)?;
            }
        }

        writer.flush()?;
        drop(writer);
        drop(reader);

        std::fs::rename(&tmp_enc_path, &enc_owned)?;
        let _ = std::fs::remove_file(&src_owned);
        Ok(enc_owned)
    })
    .await
    .map_err(|e| DownloadError::Vault(format!("Vault task failed: {}", e)))?
}

/// Encrypts a file on disk into `<path>.udeler` and deletes the plaintext original.
pub async fn encrypt_file_in_place(plain_path: &Path) -> Result<PathBuf, DownloadError> {
    let enc_path = PathBuf::from(format!("{}.udeler", plain_path.display()));
    encrypt_file_to_vault(plain_path, &enc_path).await
}

/// Decrypts a `.udeler` vault file (supporting V3 per-file HKDF + AAD, V2 binary, and legacy V1
/// text) directly into memory without writing plaintext temporary files to disk.
pub fn decrypt_vault_to_bytes(enc_path: &Path) -> Result<Vec<u8>, DownloadError> {
    use std::io::{BufRead, BufReader, Read};

    let vault = Vault::shared();
    let src_file = std::fs::File::open(enc_path)?;
    let file_len = src_file.metadata()?.len();
    let mut reader = BufReader::with_capacity(4 * 1024 * 1024, src_file);

    let mut header_buf = [0u8; 16];
    reader.read_exact(&mut header_buf)?;

    let mut out = Vec::new();
    if header_buf == VAULT_HEADER_V3 || header_buf == VAULT_HEADER_V2 {
        let (file_key, mut file_offset) = if header_buf == VAULT_HEADER_V3 {
            if file_len < 48 {
                return Err(DownloadError::Vault("Truncated vault V3 header".into()));
            }
            let mut salt = [0u8; 32];
            reader.read_exact(&mut salt)?;
            (Some(vault.derive_file_key(&salt)), 48u64)
        } else {
            (None, 16u64)
        };
        let mut len_buf = [0u8; 4];
        let mut nonce_buf = [0u8; 12];
        let mut ct_buf = Vec::new();
        let mut chunk_index: u64 = 0;

        while file_offset < file_len {
            if file_len - file_offset < 4 {
                return Err(DownloadError::Vault(
                    "Truncated vault chunk header at EOF".into(),
                ));
            }
            reader.read_exact(&mut len_buf)?;
            let ct_len = u32::from_le_bytes(len_buf) as usize;
            if !(16..=MAX_VAULT_CHUNK_CT_LEN).contains(&ct_len) {
                return Err(DownloadError::Vault(format!(
                    "Invalid vault chunk length: {} bytes",
                    ct_len
                )));
            }
            let next_offset = file_offset
                .checked_add(4 + 12 + ct_len as u64)
                .ok_or_else(|| DownloadError::Vault("Vault file offset overflow".into()))?;
            if next_offset > file_len {
                return Err(DownloadError::Vault(
                    "Truncated vault chunk exceeds file length".into(),
                ));
            }

            let is_final = next_offset == file_len;
            reader.read_exact(&mut nonce_buf)?;
            ct_buf.resize(ct_len, 0);
            reader.read_exact(&mut ct_buf)?;

            if let Some(ref fk) = file_key {
                fk.decrypt_chunk_in_place(&nonce_buf, &mut ct_buf, chunk_index, is_final)
                    .map_err(DownloadError::Vault)?;
            } else {
                vault
                    .decrypt_chunk_in_place(&nonce_buf, &mut ct_buf)
                    .map_err(DownloadError::Vault)?;
            }
            out.extend_from_slice(&ct_buf);
            file_offset = next_offset;
            chunk_index += 1;
        }
        if file_key.is_some() && chunk_index == 0 {
            return Err(DownloadError::Vault("Empty Vault V3 container".into()));
        }
    } else if header_buf == VAULT_HEADER_V1.as_bytes() {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let decrypted_hex = vault.decrypt(trimmed).map_err(DownloadError::Vault)?;
            let raw_bytes = hex_decode(&decrypted_hex).map_err(DownloadError::Vault)?;
            out.extend_from_slice(&raw_bytes);
        }
    } else {
        return Err(DownloadError::Vault("Invalid vault file header".into()));
    }

    Ok(out)
}

/// Decrypts a `.udeler` vault file (supporting parallel V3/V2 binary and legacy V1 text formats)
/// back to `dest_path`.
pub async fn decrypt_vault_file(enc_path: &Path, dest_path: &Path) -> Result<(), DownloadError> {
    let enc_owned = enc_path.to_path_buf();
    let dest_owned = dest_path.to_path_buf();

    tokio::task::spawn_blocking(move || -> Result<(), DownloadError> {
        use std::io::{BufRead, BufReader, BufWriter, Read, Write};

        let vault = Vault::shared();
        let src_file = std::fs::File::open(&enc_owned)?;
        let file_len = src_file.metadata()?.len();
        let mut reader = BufReader::with_capacity(4 * 1024 * 1024, src_file);

        let mut header_buf = [0u8; 16];
        reader.read_exact(&mut header_buf)?;

        let dst_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&dest_owned)?;
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, dst_file);

        if header_buf == VAULT_HEADER_V3 || header_buf == VAULT_HEADER_V2 {
            let (file_key, mut file_offset) = if header_buf == VAULT_HEADER_V3 {
                if file_len < 48 {
                    return Err(DownloadError::Vault("Truncated vault V3 header".into()));
                }
                let mut salt = [0u8; 32];
                reader.read_exact(&mut salt)?;
                (Some(vault.derive_file_key(&salt)), 48u64)
            } else {
                (None, 16u64)
            };
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 8);
            let mut batch: Vec<(u64, bool, [u8; 12], Vec<u8>)> = (0..workers)
                .map(|_| {
                    (
                        0u64,
                        false,
                        [0u8; 12],
                        Vec::with_capacity(VAULT_CHUNK_SIZE + 16),
                    )
                })
                .collect();
            let mut len_buf = [0u8; 4];
            let mut chunk_index: u64 = 0;

            while file_offset < file_len {
                let mut filled = 0usize;
                for slot in &mut batch {
                    if file_offset >= file_len {
                        break;
                    }
                    if file_len - file_offset < 4 {
                        return Err(DownloadError::Vault(
                            "Truncated vault chunk header at EOF".into(),
                        ));
                    }
                    reader.read_exact(&mut len_buf)?;
                    let ct_len = u32::from_le_bytes(len_buf) as usize;
                    if !(16..=MAX_VAULT_CHUNK_CT_LEN).contains(&ct_len) {
                        return Err(DownloadError::Vault(format!(
                            "Invalid vault chunk length: {} bytes",
                            ct_len
                        )));
                    }
                    let next_offset = file_offset
                        .checked_add(4 + 12 + ct_len as u64)
                        .ok_or_else(|| DownloadError::Vault("Vault file offset overflow".into()))?;
                    if next_offset > file_len {
                        return Err(DownloadError::Vault(
                            "Truncated vault chunk exceeds file length".into(),
                        ));
                    }
                    slot.0 = chunk_index;
                    slot.1 = next_offset == file_len;
                    reader.read_exact(&mut slot.2)?;
                    slot.3.resize(ct_len, 0);
                    reader.read_exact(&mut slot.3)?;
                    file_offset = next_offset;
                    chunk_index += 1;
                    filled += 1;
                }
                if filled == 0 {
                    break;
                }

                let active = &mut batch[..filled];
                let res: Result<(), String> = std::thread::scope(|s| {
                    let handles: Vec<_> = active
                        .iter_mut()
                        .map(|(idx, is_final, nonce, buf)| {
                            let idx_val = *idx;
                            let final_flag = *is_final;
                            let n = *nonce;
                            let fk_ref = file_key.as_ref();
                            s.spawn(move || {
                                if let Some(fk) = fk_ref {
                                    fk.decrypt_chunk_in_place(&n, buf, idx_val, final_flag)
                                } else {
                                    vault.decrypt_chunk_in_place(&n, buf)
                                }
                            })
                        })
                        .collect();
                    for h in handles {
                        h.join()
                            .map_err(|_| "Decryption worker thread panicked".to_string())??;
                    }
                    Ok(())
                });
                res.map_err(DownloadError::Vault)?;

                for (_, _, _, plain) in active.iter() {
                    writer.write_all(plain)?;
                }
            }
            if file_key.is_some() && chunk_index == 0 {
                return Err(DownloadError::Vault("Empty Vault V3 container".into()));
            }
        } else if header_buf == VAULT_HEADER_V1.as_bytes() {
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let decrypted_hex = vault.decrypt(trimmed).map_err(DownloadError::Vault)?;
                let raw_bytes = hex_decode(&decrypted_hex).map_err(DownloadError::Vault)?;
                writer.write_all(&raw_bytes)?;
            }
        } else {
            return Err(DownloadError::Vault("Invalid vault file header".into()));
        }

        writer.flush()?;
        Ok(())
    })
    .await
    .map_err(|e| DownloadError::Vault(format!("Vault task failed: {}", e)))?
}

pub struct Downloader {
    client: Arc<UdemyClient>,
    http_client: reqwest::Client,
    limiter: BandwidthLimiter,
}

impl Downloader {
    pub fn new(client: Arc<UdemyClient>, limiter: BandwidthLimiter) -> Self {
        // Use connect_timeout + read_timeout instead of a total request timeout
        // so large video downloads taking longer than 60 seconds are never aborted mid-stream.
        // Validate every redirect hop against HTTPS + SSRF rules.
        let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if let Err(e) = validate_download_url(attempt.url().as_str()) {
                return attempt.error(e.to_string());
            }
            attempt.follow()
        });
        let http_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .redirect(redirect_policy)
            .build()
            .unwrap_or_default();
        Self {
            client,
            http_client,
            limiter,
        }
    }

    /// Returns true when a stream URL or MIME type indicates a DRM/manifest playlist
    /// (MPEG-DASH `.mpd` or HLS `.m3u8` / encrypted segment hosts) rather than a direct video file.
    pub fn is_drm_or_manifest_stream(v: &DownloadUrl) -> bool {
        let raw_url = v.get_url().unwrap_or("").to_lowercase();
        let media_type = v.media_type.as_deref().unwrap_or("").to_lowercase();
        media_type.contains("dash+xml")
            || media_type.contains("mpegurl")
            || raw_url.contains(".mpd")
            || raw_url.contains(".m3u8")
            || raw_url.contains("dash-enc")
            || raw_url.contains("hls-enc")
    }

    /// Selects the best direct video stream URL based on quality preference,
    /// filtering out DRM-protected courses and MPEG-DASH/HLS manifests.
    pub fn select_stream_url(
        asset_response: &LectureDetailResponse,
        preferred_quality: &str,
    ) -> Option<(String, String)> {
        let asset = asset_response.asset.as_ref()?;
        if asset.course_is_drmed == Some(true) {
            return None;
        }

        let mut video_urls = Vec::new();
        if let Some(dl_urls) = &asset.download_urls {
            if let Some(videos) = &dl_urls.video {
                video_urls.extend(videos.clone());
            }
        }
        if let Some(stream_urls) = &asset.stream_urls {
            if let Some(videos) = &stream_urls.video {
                video_urls.extend(videos.clone());
            }
        }
        if let Some(media_sources) = &asset.media_sources {
            video_urls.extend(media_sources.clone());
        }

        let raw_videos: Vec<DownloadUrl> = video_urls
            .into_iter()
            .filter(|v| v.get_url().is_some())
            .collect();

        let valid_videos: Vec<DownloadUrl> = raw_videos
            .iter()
            .filter(|v| !Self::is_drm_or_manifest_stream(v))
            .cloned()
            .collect();

        // If the lecture had video entries, but every single one was a DRM/DASH/HLS manifest,
        // treat it as DRM-protected rather than falling back to non-video URLs.
        if !raw_videos.is_empty() && valid_videos.is_empty() {
            return None;
        }

        if !valid_videos.is_empty() {
            let mut sorted = valid_videos;
            sorted.sort_by(|a, b| {
                let a_res: u32 = a.label.as_deref().unwrap_or("0").parse().unwrap_or(0);
                let b_res: u32 = b.label.as_deref().unwrap_or("0").parse().unwrap_or(0);
                b_res.cmp(&a_res)
            });

            let chosen = match preferred_quality {
                "Highest" | "Auto" => sorted.first(),
                "Lowest" => sorted.last(),
                specific => sorted
                    .iter()
                    .find(|v| v.label.as_deref() == Some(specific))
                    .or_else(|| sorted.first()),
            };

            if let Some(v) = chosen {
                let ext = asset
                    .filename
                    .as_deref()
                    .and_then(|f| Path::new(f).extension().and_then(|e| e.to_str()))
                    .map(|e| format!(".{}", e))
                    .unwrap_or_else(|| ".mp4".to_string());
                return Some((v.get_url()?.to_string(), ext));
            }
        }

        if let Some(dl_urls) = &asset.download_urls {
            if let Some(files) = &dl_urls.file {
                if let Some(f) = files.first().and_then(|f| f.get_url()) {
                    return Some((f.to_string(), ".bin".to_string()));
                }
            }
            if let Some(ebooks) = &dl_urls.ebook {
                if let Some(e) = ebooks.first().and_then(|e| e.get_url()) {
                    return Some((e.to_string(), ".pdf".to_string()));
                }
            }
        }

        if let Some(ext_url) = &asset.external_url {
            return Some((ext_url.clone(), ".url".to_string()));
        }

        None
    }

    /// Returns true if the URL/MIME indicates a non-DRM HLS (`.m3u8`) playlist that can be
    /// fetched and stitched when no direct MP4 stream is offered.
    pub fn is_non_drm_hls_stream(v: &DownloadUrl) -> bool {
        let raw_url = v.get_url().unwrap_or("").to_lowercase();
        let media_type = v.media_type.as_deref().unwrap_or("").to_lowercase();
        let is_hls = media_type.contains("mpegurl") || raw_url.contains(".m3u8");
        let is_encrypted_host = raw_url.contains("hls-enc")
            || raw_url.contains("dash-enc")
            || raw_url.contains("drm-")
            || raw_url.contains("widevine");
        is_hls && !is_encrypted_host
    }

    /// Fallback selector: returns a non-DRM HLS `.m3u8` URL when a lecture offers no direct MP4.
    pub fn select_non_drm_hls_url(asset_response: &LectureDetailResponse) -> Option<String> {
        let asset = asset_response.asset.as_ref()?;
        if asset.course_is_drmed == Some(true) {
            return None;
        }
        let mut sources = Vec::new();
        if let Some(stream_urls) = &asset.stream_urls {
            if let Some(videos) = &stream_urls.video {
                sources.extend(videos.iter());
            }
        }
        if let Some(media_sources) = &asset.media_sources {
            sources.extend(media_sources.iter());
        }
        sources
            .into_iter()
            .find(|v| Self::is_non_drm_hls_stream(v))
            .and_then(|v| v.get_url().map(|s| s.to_string()))
    }

    /// Resolves a relative or absolute URI against an `.m3u8` playlist URL, enforcing HTTPS
    /// and blocking SSRF targets (loopback, private IPs, or local domains).
    fn resolve_hls_url(base_url: &str, uri: &str) -> Result<String, DownloadError> {
        let trimmed = uri.trim();
        let resolved = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            let base = url::Url::parse(base_url).map_err(|e| {
                DownloadError::AssetUnavailable(format!("Invalid HLS base URL: {}", e))
            })?;
            base.join(trimmed)
                .map(|u| u.to_string())
                .map_err(|e| DownloadError::AssetUnavailable(format!("Invalid HLS URI: {}", e)))?
        };
        let validated = validate_download_url(&resolved)?;
        Ok(validated.to_string())
    }

    /// Parses an HLS master playlist (`#EXT-X-STREAM-INF`) and returns the variant URL
    /// matching `preferred_quality`. Returns `None` if the text is already a media playlist.
    pub fn select_hls_variant_url(
        master_url: &str,
        playlist_text: &str,
        preferred_quality: &str,
    ) -> Result<Option<String>, DownloadError> {
        if !playlist_text.contains("#EXT-X-STREAM-INF") {
            return Ok(None);
        }

        let mut variants: Vec<(u32, u64, String)> = Vec::new();
        let mut pending_res: Option<(u32, u64)> = None;

        for raw_line in playlist_text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let mut height: u32 = 0;
                let mut bandwidth: u64 = 0;
                for part in attrs.split(',') {
                    let kv = part.trim();
                    if let Some(res) = kv.strip_prefix("RESOLUTION=") {
                        if let Some((_, h)) = res.split_once('x') {
                            height = h.trim().parse().unwrap_or(0);
                        }
                    } else if let Some(bw) = kv.strip_prefix("BANDWIDTH=") {
                        bandwidth = bw.trim().parse().unwrap_or(0);
                    }
                }
                pending_res = Some((height, bandwidth));
            } else if !line.starts_with('#') {
                if let Some((h, bw)) = pending_res.take() {
                    if let Ok(resolved) = Self::resolve_hls_url(master_url, line) {
                        variants.push((h, bw, resolved));
                    }
                }
            }
        }

        if variants.is_empty() {
            return Ok(None);
        }

        variants.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let target_h: Option<u32> = preferred_quality.trim_end_matches('p').parse::<u32>().ok();

        let chosen = match preferred_quality {
            "Highest" | "Auto" => variants.first(),
            "Lowest" => variants.last(),
            _ => target_h
                .and_then(|th| variants.iter().find(|v| v.0 == th))
                .or_else(|| variants.first()),
        };

        Ok(chosen.map(|v| v.2.clone()))
    }

    /// Parses an HLS media playlist into `(init_map_url, segment_urls)`.
    /// Rejects any DRM / encrypted `#EXT-X-KEY` (anything other than `METHOD=NONE`).
    pub fn parse_hls_media_playlist(
        playlist_url: &str,
        playlist_text: &str,
    ) -> Result<(Option<String>, Vec<String>), DownloadError> {
        let mut init_map: Option<String> = None;
        let mut segments = Vec::new();

        for raw_line in playlist_text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
                let upper = attrs.to_uppercase();
                if !upper.contains("METHOD=NONE") {
                    return Err(DownloadError::AssetUnavailable(
                        "HLS stream is encrypted/DRM-protected".into(),
                    ));
                }
            } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
                if let Some(start) = attrs.find("URI=\"") {
                    let rest = &attrs[start + 5..];
                    if let Some(end) = rest.find('"') {
                        let uri = &rest[..end];
                        init_map = Some(Self::resolve_hls_url(playlist_url, uri)?);
                    }
                }
            } else if !line.starts_with('#') {
                segments.push(Self::resolve_hls_url(playlist_url, line)?);
            }
        }

        if segments.is_empty() {
            return Err(DownloadError::AssetUnavailable(
                "HLS playlist contained no media segments".into(),
            ));
        }

        Ok((init_map, segments))
    }

    /// Downloads a non-DRM HLS `.m3u8` stream into `temp_file_path` (stitching segments
    /// sequentially through the bandwidth limiter and optionally remuxing via `ffmpeg` to `.mp4`).
    /// Returns the final container extension (`.mp4` or `.ts`).
    async fn download_hls_stream(
        &self,
        hls_url: &str,
        preferred_quality: &str,
        temp_file_path: &Path,
        lecture_id: u64,
        progress_tx: &Option<UnboundedSender<DownloadProgressEvent>>,
        cancel_flag: &Arc<AtomicBool>,
    ) -> Result<String, DownloadError> {
        validate_download_url(hls_url)?;
        let first_resp = self.http_client.get(hls_url).send().await?;
        if !first_resp.status().is_success() {
            return Err(DownloadError::Network(
                first_resp.error_for_status().unwrap_err(),
            ));
        }
        let first_bytes = read_bounded_bytes(first_resp, MAX_PLAYLIST_BYTES).await?;
        let first_text = String::from_utf8_lossy(&first_bytes).to_string();

        let (media_url, media_text) = if let Some(variant_url) =
            Self::select_hls_variant_url(hls_url, &first_text, preferred_quality)?
        {
            validate_download_url(&variant_url)?;
            let var_resp = self.http_client.get(&variant_url).send().await?;
            if !var_resp.status().is_success() {
                return Err(DownloadError::Network(
                    var_resp.error_for_status().unwrap_err(),
                ));
            }
            let var_bytes = read_bounded_bytes(var_resp, MAX_PLAYLIST_BYTES).await?;
            let text = String::from_utf8_lossy(&var_bytes).to_string();
            (variant_url, text)
        } else {
            (hls_url.to_string(), first_text)
        };

        let (init_map, segments) = Self::parse_hls_media_playlist(&media_url, &media_text)?;
        let is_fmp4 = init_map.is_some();

        let mut all_urls = Vec::with_capacity(segments.len() + usize::from(is_fmp4));
        if let Some(map_url) = init_map {
            all_urls.push(map_url);
        }
        all_urls.extend(segments);

        if let Some(tx) = progress_tx {
            let _ = tx.send(DownloadProgressEvent::Started {
                lecture_id,
                total_bytes: None,
            });
        }

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(temp_file_path)
            .await?;

        let mut downloaded_bytes = 0u64;
        let mut last_emit = Instant::now();
        let mut bytes_since_emit = 0u64;
        let total_segs = all_urls.len().max(1);

        for (seg_idx, seg_url) in all_urls.iter().enumerate() {
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = file.flush().await;
                let _ = fs::remove_file(temp_file_path).await;
                if let Some(tx) = progress_tx {
                    let _ = tx.send(DownloadProgressEvent::Canceled { lecture_id });
                }
                return Err(DownloadError::Canceled);
            }

            validate_download_url(seg_url)?;
            let resp = self.http_client.get(seg_url).send().await?;
            if !resp.status().is_success() {
                return Err(DownloadError::Network(resp.error_for_status().unwrap_err()));
            }
            let remaining_cap = MAX_MEDIA_BYTES.saturating_sub(downloaded_bytes);
            if remaining_cap == 0 {
                return Err(DownloadError::AssetUnavailable(
                    "HLS download exceeded maximum permitted media size".into(),
                ));
            }
            let bytes =
                read_bounded_bytes(resp, remaining_cap.min(256 * 1024 * 1024) as usize).await?;
            self.limiter.consume(bytes.len()).await;
            file.write_all(&bytes).await?;

            downloaded_bytes += bytes.len() as u64;
            bytes_since_emit += bytes.len() as u64;

            let elapsed = last_emit.elapsed();
            if elapsed >= Duration::from_millis(250) || seg_idx + 1 == total_segs {
                let secs = elapsed.as_secs_f64().max(0.001);
                let speed_bps = (bytes_since_emit as f64) / secs;
                // Estimate total size from average segment size so UI shows smooth progress %
                let est_total =
                    (downloaded_bytes as f64 * (total_segs as f64 / ((seg_idx + 1) as f64))) as u64;
                let eta_secs = if speed_bps > 1.0 && est_total > downloaded_bytes {
                    Some(((est_total - downloaded_bytes) as f64 / speed_bps) as u64)
                } else {
                    None
                };
                if let Some(tx) = progress_tx {
                    let _ = tx.send(DownloadProgressEvent::Progress {
                        lecture_id,
                        downloaded_bytes,
                        total_bytes: Some(est_total.max(downloaded_bytes)),
                        speed_bps,
                        eta_secs,
                    });
                }
                last_emit = Instant::now();
                bytes_since_emit = 0;
            }
        }

        file.flush().await?;
        drop(file);

        if is_fmp4 {
            return Ok(".mp4".to_string());
        }

        // Losslessly remux MPEG-TS -> MP4 if a verified absolute `ffmpeg` binary is available; otherwise keep `.ts`.
        let remux_path = temp_file_path.with_extension("remux.mp4");
        let ffmpeg_ok = if let Some(ffmpeg_bin) = resolve_ffmpeg_binary() {
            tokio::process::Command::new(&ffmpeg_bin)
                .args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-i",
                    &temp_file_path.to_string_lossy(),
                    "-c",
                    "copy",
                    "-movflags",
                    "+faststart",
                    &remux_path.to_string_lossy(),
                ])
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false)
        } else {
            false
        };

        if ffmpeg_ok && remux_path.exists() {
            let _ = fs::remove_file(temp_file_path).await;
            if fs::rename(&remux_path, temp_file_path).await.is_ok() {
                return Ok(".mp4".to_string());
            }
        }
        let _ = fs::remove_file(&remux_path).await;

        Ok(".ts".to_string())
    }

    async fn finalize_with_optional_vault(
        &self,
        path: PathBuf,
        vault_mode: bool,
    ) -> Result<PathBuf, DownloadError> {
        if vault_mode {
            encrypt_file_in_place(&path).await
        } else {
            Ok(path)
        }
    }

    /// Streams a URL to `temp_file_path` with Range resume and strict Content-Length verification.
    async fn download_stream_verified(
        &self,
        stream_url: &str,
        temp_file_path: &Path,
        lecture_id: u64,
        progress_tx: &Option<UnboundedSender<DownloadProgressEvent>>,
        cancel_flag: &Arc<AtomicBool>,
    ) -> Result<u64, DownloadError> {
        validate_download_url(stream_url)?;

        let mut existing_bytes = 0u64;
        if temp_file_path.exists() {
            if let Ok(meta) = fs::metadata(temp_file_path).await {
                existing_bytes = meta.len();
            }
        }

        let mut request = self.http_client.get(stream_url);
        if existing_bytes > 0 {
            request = request.header("Range", format!("bytes={}-", existing_bytes));
        }

        let response = request.send().await?;
        let status = response.status();

        // If the server returns 416 Range Not Satisfiable, the existing .part file is invalid/complete;
        // reset and download cleanly from byte 0.
        let (response, append_mode, total_bytes) =
            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                let _ = fs::remove_file(temp_file_path).await;
                existing_bytes = 0;
                let fresh = self.http_client.get(stream_url).send().await?;
                if !fresh.status().is_success() {
                    return Err(DownloadError::Network(
                        fresh.error_for_status().unwrap_err(),
                    ));
                }
                let total = fresh.content_length();
                (fresh, false, total)
            } else if status == reqwest::StatusCode::PARTIAL_CONTENT {
                let total = response.content_length().map(|l| l + existing_bytes);
                (response, true, total)
            } else if status.is_success() {
                existing_bytes = 0;
                let total = response.content_length();
                (response, false, total)
            } else {
                return Err(DownloadError::Network(
                    response.error_for_status().unwrap_err(),
                ));
            };

        if let Some(tot) = total_bytes {
            if tot > MAX_MEDIA_BYTES {
                return Err(DownloadError::AssetUnavailable(format!(
                    "Media file size {} exceeds maximum limit of {} bytes",
                    tot, MAX_MEDIA_BYTES
                )));
            }
        }

        if let Some(tx) = progress_tx {
            let _ = tx.send(DownloadProgressEvent::Started {
                lecture_id,
                total_bytes,
            });
        }

        let mut file = if append_mode {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(temp_file_path)
                .await?
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(temp_file_path)
                .await?
        };

        let mut downloaded_bytes = existing_bytes;
        let mut stream = response.bytes_stream();
        let mut last_emit = Instant::now();
        let mut bytes_since_emit = 0u64;

        while let Some(chunk_res) = stream.next().await {
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = file.flush().await;
                if let Some(tx) = progress_tx {
                    let _ = tx.send(DownloadProgressEvent::Canceled { lecture_id });
                }
                return Err(DownloadError::Canceled);
            }

            let chunk = chunk_res?;
            let chunk_len = chunk.len();
            if downloaded_bytes.saturating_add(chunk_len as u64) > MAX_MEDIA_BYTES {
                let _ = file.flush().await;
                let _ = fs::remove_file(temp_file_path).await;
                return Err(DownloadError::AssetUnavailable(
                    "Download exceeded maximum permitted media size".into(),
                ));
            }

            self.limiter.consume(chunk_len).await;

            file.write_all(&chunk).await?;
            downloaded_bytes += chunk_len as u64;
            bytes_since_emit += chunk_len as u64;

            let elapsed = last_emit.elapsed();
            if elapsed >= Duration::from_millis(250) {
                let speed_bps = (bytes_since_emit as f64) / elapsed.as_secs_f64();
                let eta_secs = total_bytes.and_then(|tot| {
                    if tot > downloaded_bytes && speed_bps > 0.0 {
                        Some(((tot - downloaded_bytes) as f64 / speed_bps) as u64)
                    } else {
                        None
                    }
                });

                if let Some(tx) = progress_tx {
                    let _ = tx.send(DownloadProgressEvent::Progress {
                        lecture_id,
                        downloaded_bytes,
                        total_bytes,
                        speed_bps,
                        eta_secs,
                    });
                }

                last_emit = Instant::now();
                bytes_since_emit = 0;
            }
        }

        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        // Strict completeness check: reject truncated transfers so retry/resume finishes the file
        if let Some(expected) = total_bytes {
            if downloaded_bytes < expected {
                return Err(DownloadError::Incomplete {
                    downloaded: downloaded_bytes,
                    expected,
                });
            }
        }

        // Emit final 100% progress event before completing
        if let Some(tx) = progress_tx {
            let _ = tx.send(DownloadProgressEvent::Progress {
                lecture_id,
                downloaded_bytes,
                total_bytes: Some(downloaded_bytes),
                speed_bps: 0.0,
                eta_secs: Some(0),
            });
        }

        Ok(downloaded_bytes)
    }

    /// Executes the download for a single lecture item
    pub async fn download_item(
        &self,
        req: DownloadItemRequest,
        progress_tx: Option<UnboundedSender<DownloadProgressEvent>>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<PathBuf, DownloadError> {
        let clean_course = sanitize_filename(&req.course_title);
        let clean_chapter = sanitize_filename(&req.chapter_title);
        let clean_lecture = format!(
            "{:02} - {} [ID_{}]",
            req.lecture_index,
            sanitize_filename(&req.lecture_title),
            req.lecture_id
        );

        fs::create_dir_all(&req.download_path).await?;
        let target_dir = req.download_path.join(&clean_course).join(&clean_chapter);
        fs::create_dir_all(&target_dir).await?;
        ensure_within_root(&req.download_path, &target_dir.join("probe"))?;

        // Handle quizzes & coding exercises: fetch real questions, instructions, starter code & solutions
        if req.item_type == "Quiz" {
            let file_path = target_dir.join(format!("{}.quiz.html", clean_lecture));
            ensure_within_root(&req.download_path, &file_path)?;
            let base = self.client.credentials().base_url();
            let quiz_url = format!(
                "{}/course/{}/learn/quiz/{}",
                base, req.course_id, req.lecture_id
            );
            let assessments = self
                .client
                .fetch_quiz_assessments(req.lecture_id)
                .await
                .unwrap_or_default();
            let quiz_meta = self
                .client
                .fetch_quiz_details(req.course_id, req.lecture_id)
                .await
                .ok();
            let quiz_meta_desc = quiz_meta
                .as_ref()
                .and_then(|m| m.get("description").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();

            let mut structured_questions: Vec<serde_json::Value> = Vec::new();
            let mut body_html = String::new();
            if assessments.is_empty() && quiz_meta_desc.is_empty() {
                body_html.push_str(&format!(
                    "<p>This interactive quiz or coding exercise does not expose offline assessment questions via Udemy's API.</p><p>Udemy link: <a href=\"{0}\">{0}</a></p>",
                    quiz_url
                ));
            } else if assessments.is_empty() {
                body_html.push_str(&format!("<div>{}</div>\n", quiz_meta_desc));
                structured_questions.push(serde_json::json!({
                    "prompt": quiz_meta_desc,
                    "multi_select": false,
                    "options": [],
                    "explanation": "",
                }));
            } else {
                for (idx, q) in assessments.iter().enumerate() {
                    let parsed_prompt_owned = q
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
                    let prompt = parsed_prompt_owned.as_ref().or_else(|| q.get("prompt"));

                    let assessment_type = q
                        .get("assessment_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("multiple-choice");

                    let is_coding = assessment_type.contains("coding")
                        || prompt
                            .and_then(|p| {
                                p.get("instructions")
                                    .or_else(|| p.get("initial_files"))
                                    .or_else(|| p.get("solution_files"))
                            })
                            .is_some();

                    let mut question_html = prompt
                        .and_then(|p| {
                            p.get("question")
                                .or_else(|| p.get("instructions"))
                                .or_else(|| p.get("description"))
                                .or_else(|| p.get("problem_statement"))
                                .or_else(|| p.get("body"))
                                .or_else(|| p.get("text"))
                                .or_else(|| p.get("title"))
                                .and_then(|v| v.as_str())
                        })
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            q.get("question_plain")
                                .or_else(|| q.get("instructions"))
                                .or_else(|| q.get("description"))
                                .or_else(|| q.get("title"))
                                .and_then(|v| v.as_str())
                        })
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| (!quiz_meta_desc.is_empty()).then_some(quiz_meta_desc))
                        .unwrap_or("")
                        .to_string();

                    if question_html.trim().is_empty() {
                        let prompt_keys: Vec<String> = prompt
                            .and_then(|p| p.as_object())
                            .map(|m| m.keys().cloned().collect())
                            .unwrap_or_default();
                        tracing::info!(
                            quiz_id = req.lecture_id,
                            assessment_type = assessment_type,
                            prompt_keys = ?prompt_keys,
                            "Quiz assessment had no recognized prompt text field"
                        );
                    }

                    let format_code_files = |arr_val: Option<&serde_json::Value>| -> String {
                        let Some(arr) = arr_val.and_then(|v| v.as_array()) else {
                            return String::new();
                        };
                        let mut block = String::new();
                        for f in arr {
                            let fname = f
                                .get("file_name")
                                .or_else(|| f.get("filename"))
                                .or_else(|| f.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("code");
                            let content = f
                                .get("content")
                                .or_else(|| f.get("code"))
                                .or_else(|| f.get("body"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !content.trim().is_empty() {
                                let escaped = content
                                    .replace('&', "&amp;")
                                    .replace('<', "&lt;")
                                    .replace('>', "&gt;");
                                block.push_str(&format!(
                                    "<p><strong>{}</strong></p><pre><code>{}</code></pre>\n",
                                    fname, escaped
                                ));
                            }
                        }
                        block
                    };

                    if is_coding {
                        if let Some(lang) = prompt
                            .and_then(|p| p.get("language"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.trim().is_empty())
                        {
                            question_html = format!(
                                "<p><strong>Language:</strong> {}</p>\n{}",
                                lang, question_html
                            );
                        }
                        let starter = format_code_files(prompt.and_then(|p| {
                            p.get("initial_files").or_else(|| p.get("starter_files"))
                        }));
                        if !starter.is_empty() {
                            question_html.push_str("\n<h3>Starter Code</h3>\n");
                            question_html.push_str(&starter);
                        }
                        let tests = format_code_files(prompt.and_then(|p| {
                            p.get("test_files").or_else(|| p.get("evaluation_files"))
                        }));
                        if !tests.is_empty() {
                            question_html.push_str("\n<h3>Evaluation Tests</h3>\n");
                            question_html.push_str(&tests);
                        }
                    }

                    let answers = prompt
                        .and_then(|p| p.get("answers"))
                        .and_then(|v| v.as_array());
                    let feedbacks = prompt
                        .and_then(|p| p.get("feedbacks"))
                        .and_then(|v| v.as_array());
                    let correct: Vec<String> = q
                        .get("correct_response")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| {
                                    x.as_str()
                                        .map(|s| s.trim().to_lowercase())
                                        .or_else(|| x.as_u64().map(|n| n.to_string()))
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let mut option_values: Vec<serde_json::Value> = Vec::new();
                    let mut correct_count = 0usize;

                    body_html.push_str(&format!("<h2>Question {}</h2>\n", idx + 1));
                    if !question_html.trim().is_empty() {
                        body_html.push_str(&format!("<div>{}</div>\n", question_html));
                    }

                    if let Some(ans_list) = answers {
                        body_html.push_str("<ol type=\"A\">\n");
                        for (a_idx, ans) in ans_list.iter().enumerate() {
                            let letter_char = (b'a' + (a_idx as u8).min(25)) as char;
                            let letter = letter_char.to_string();
                            let idx_str = a_idx.to_string();
                            let is_right = correct.contains(&letter) || correct.contains(&idx_str);
                            if is_right {
                                correct_count += 1;
                            }
                            let ans_txt = ans
                                .as_str()
                                .or_else(|| {
                                    ans.get("answer")
                                        .or_else(|| ans.get("text"))
                                        .or_else(|| ans.get("body"))
                                        .or_else(|| ans.get("title"))
                                        .and_then(|v| v.as_str())
                                })
                                .unwrap_or("");
                            let fb_txt = feedbacks
                                .and_then(|f| f.get(a_idx))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");

                            option_values.push(serde_json::json!({
                                "label": letter_char.to_ascii_uppercase().to_string(),
                                "text": ans_txt,
                                "is_correct": is_right,
                                "feedback": fb_txt,
                            }));

                            body_html.push_str(&format!("<li>{}</li>\n", ans_txt));
                        }
                        body_html.push_str("</ol>\n");
                    }

                    let mut explanation_html = prompt
                        .and_then(|p| {
                            p.get("solution_explanation")
                                .or_else(|| p.get("explanation"))
                        })
                        .or_else(|| q.get("explanation"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    if is_coding {
                        let sol_files =
                            format_code_files(prompt.and_then(|p| p.get("solution_files")));
                        if !sol_files.is_empty() {
                            if !explanation_html.trim().is_empty() {
                                explanation_html.push_str("\n<hr/>\n");
                            }
                            explanation_html.push_str("<h3>Reference Solution</h3>\n");
                            explanation_html.push_str(&sol_files);
                        }
                        if let Some(hints) = prompt
                            .and_then(|p| p.get("hints"))
                            .and_then(|v| v.as_array())
                        {
                            let hint_lines: Vec<String> = hints
                                .iter()
                                .filter_map(|h| {
                                    h.as_str()
                                        .or_else(|| {
                                            h.get("hint")
                                                .or_else(|| h.get("text"))
                                                .and_then(|v| v.as_str())
                                        })
                                        .filter(|s| !s.trim().is_empty())
                                        .map(|s| format!("<li>{}</li>", s))
                                })
                                .collect();
                            if !hint_lines.is_empty() {
                                explanation_html.push_str("<h3>Hints</h3><ul>");
                                explanation_html.push_str(&hint_lines.join(""));
                                explanation_html.push_str("</ul>");
                            }
                        }
                    } else if option_values.is_empty() && !correct.is_empty() {
                        let fitb_ans = format!(
                            "<p><strong>Expected Answer(s):</strong> {}</p>",
                            correct.join(", ")
                        );
                        explanation_html = format!("{}\n{}", fitb_ans, explanation_html);
                    }

                    // Non-spoiling collapsible answer key for browser viewing
                    let correct_labels: Vec<String> = option_values
                        .iter()
                        .filter(|o| o.get("is_correct").and_then(|v| v.as_bool()) == Some(true))
                        .filter_map(|o| o.get("label").and_then(|v| v.as_str()).map(String::from))
                        .collect();
                    if !correct_labels.is_empty() || !explanation_html.trim().is_empty() {
                        body_html.push_str("<details><summary>Show Answer / Solution</summary>");
                        if !correct_labels.is_empty() {
                            body_html.push_str(&format!(
                                "<p><strong>Correct Answer:</strong> {}</p>",
                                correct_labels.join(", ")
                            ));
                        }
                        if !explanation_html.trim().is_empty() {
                            body_html.push_str(&format!(
                                "<div><strong>Explanation / Solution:</strong> {}</div>",
                                explanation_html
                            ));
                        }
                        body_html.push_str("</details>\n");
                    }
                    body_html.push_str("<hr/>\n");

                    if !question_html.trim().is_empty()
                        || !option_values.is_empty()
                        || !explanation_html.trim().is_empty()
                    {
                        let multi_select = assessment_type == "multi-select" || correct_count > 1;
                        structured_questions.push(serde_json::json!({
                            "prompt": question_html,
                            "multi_select": multi_select,
                            "options": option_values,
                            "explanation": explanation_html,
                        }));
                    }
                }
            }

            let quiz_payload = serde_json::json!({
                "version": 1,
                "title": req.lecture_title,
                "udemy_url": quiz_url,
                "questions": structured_questions,
            });
            let safe_json = serde_json::to_string(&quiz_payload)
                .unwrap_or_else(|_| "{}".to_string())
                .replace("</", "<\\/");

            let html = format!(
                "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"><meta name=\"udeler-type\" content=\"quiz\"><title>{0}</title><style>body {{ font-family: system-ui, sans-serif; line-height: 1.6; max-width: 820px; margin: 40px auto; padding: 20px; }} img {{ max-width: 100%; }} details {{ margin: 12px 0; padding: 10px 14px; border-radius: 8px; background: #f3f4f6; }}</style></head><body><h1>{0}</h1><hr/>{1}<script type=\"application/json\" id=\"udeler-quiz-data\">{2}</script></body></html>",
                req.lecture_title, body_html, safe_json
            );
            fs::write(&file_path, html).await?;
            let out_path = self
                .finalize_with_optional_vault(file_path, req.vault_mode)
                .await?;
            record_manifest_async(
                req.download_path.clone(),
                out_path.clone(),
                req.course_id,
                req.lecture_id,
            )
            .await;
            if let Some(tx) = &progress_tx {
                let _ = tx.send(DownloadProgressEvent::Completed {
                    lecture_id: req.lecture_id,
                    file_path: out_path.clone(),
                });
            }
            return Ok(out_path);
        }

        // Fetch lecture media metadata
        let details = self
            .client
            .fetch_lecture_details(req.course_id, req.lecture_id)
            .await?;

        if cancel_flag.load(Ordering::Relaxed) {
            return Err(DownloadError::Canceled);
        }

        let asset = details
            .asset
            .as_ref()
            .ok_or_else(|| DownloadError::AssetUnavailable("Missing asset metadata".into()))?;

        let blobs_dir = req.download_path.join(".blobs");
        fs::create_dir_all(&blobs_dir).await?;

        // Retrieve and store WebVTT closed captions (bounded streaming directly to .part on disk)
        if !req.skip_subtitles {
            if let Some(captions) = &asset.captions {
                for (cap_idx, cap) in captions.iter().enumerate() {
                    if let Some(url) = cap.get_url() {
                        let locale = cap
                            .locale
                            .as_deref()
                            .or(cap.title.as_deref())
                            .unwrap_or("unknown");
                        let clean_locale = sanitize_filename(locale);
                        let sub_path =
                            target_dir.join(format!("{}_{}.vtt", clean_lecture, clean_locale));
                        if ensure_within_root(&req.download_path, &sub_path).is_err() {
                            continue;
                        }
                        let enc_sub_path = PathBuf::from(format!("{}.udeler", sub_path.display()));
                        if !sub_path.exists()
                            && !enc_sub_path.exists()
                            && validate_download_url(url).is_ok()
                        {
                            if let Ok(res) = self.http_client.get(url).send().await {
                                if res.status().is_success()
                                    && res
                                        .content_length()
                                        .is_none_or(|l| l <= MAX_SUBTITLE_BYTES as u64)
                                {
                                    let part_path = blobs_dir.join(format!(
                                        "sub_{}_{}.vtt.part",
                                        req.lecture_id, cap_idx
                                    ));
                                    if let Ok(mut out) = OpenOptions::new()
                                        .create(true)
                                        .write(true)
                                        .truncate(true)
                                        .open(&part_path)
                                        .await
                                    {
                                        let mut written = 0u64;
                                        let mut ok = true;
                                        let mut stream = res.bytes_stream();
                                        while let Some(chunk_res) = stream.next().await {
                                            match chunk_res {
                                                Ok(chunk)
                                                    if written
                                                        .saturating_add(chunk.len() as u64)
                                                        <= MAX_SUBTITLE_BYTES as u64 =>
                                                {
                                                    if out.write_all(&chunk).await.is_err() {
                                                        ok = false;
                                                        break;
                                                    }
                                                    written += chunk.len() as u64;
                                                }
                                                _ => {
                                                    ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        let flushed = ok && out.flush().await.is_ok();
                                        drop(out);
                                        if flushed {
                                            match commit_part_file(
                                                &part_path,
                                                &sub_path,
                                                &enc_sub_path,
                                                req.vault_mode,
                                            )
                                            .await
                                            {
                                                Ok(final_path) => {
                                                    let root_m = req.download_path.clone();
                                                    let cid_m = req.course_id;
                                                    let lid_m = req.lecture_id;
                                                    let _ = tokio::task::spawn_blocking(move || {
                                                        let _ = udeler_core::manifest::record_downloaded_file(
                                                            &root_m,
                                                            &final_path,
                                                            Some(cid_m),
                                                            Some(lid_m),
                                                        );
                                                    })
                                                    .await;
                                                }
                                                Err(_) => {
                                                    let _ = fs::remove_file(&part_path).await;
                                                }
                                            }
                                        } else {
                                            let _ = fs::remove_file(&part_path).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Retrieve and store supplementary course resources (bounded streaming + atomic .part staging)
        if !req.skip_attachments {
            if let Some(supplementary) = &details.supplementary_assets {
                for (supp_idx, supp) in supplementary.iter().enumerate() {
                    if let (Some(filename), Some(dl_map)) = (&supp.filename, &supp.download_urls) {
                        if let Some(files) = &dl_map.file {
                            if let Some(file_url) = files.first().and_then(|f| f.get_url()) {
                                let supp_path = target_dir.join(sanitize_filename(filename));
                                if ensure_within_root(&req.download_path, &supp_path).is_err() {
                                    continue;
                                }
                                let enc_supp_path =
                                    PathBuf::from(format!("{}.udeler", supp_path.display()));
                                if !supp_path.exists()
                                    && !enc_supp_path.exists()
                                    && validate_download_url(file_url).is_ok()
                                {
                                    if let Ok(res) = self.http_client.get(file_url).send().await {
                                        if res.status().is_success()
                                            && res
                                                .content_length()
                                                .is_none_or(|l| l <= MAX_ATTACHMENT_BYTES)
                                        {
                                            let part_path = blobs_dir.join(format!(
                                                "supp_{}_{}.part",
                                                req.lecture_id, supp_idx
                                            ));
                                            if let Ok(mut f) = OpenOptions::new()
                                                .create(true)
                                                .write(true)
                                                .truncate(true)
                                                .open(&part_path)
                                                .await
                                            {
                                                let mut written = 0u64;
                                                let mut ok = true;
                                                let mut st = res.bytes_stream();
                                                while let Some(chunk) = st.next().await {
                                                    match chunk {
                                                        Ok(b)
                                                            if written
                                                                .saturating_add(b.len() as u64)
                                                                <= MAX_ATTACHMENT_BYTES =>
                                                        {
                                                            if f.write_all(&b).await.is_err() {
                                                                ok = false;
                                                                break;
                                                            }
                                                            written += b.len() as u64;
                                                        }
                                                        _ => {
                                                            ok = false;
                                                            break;
                                                        }
                                                    }
                                                }
                                                let _ = f.flush().await;
                                                drop(f);
                                                if ok {
                                                    match commit_part_file(
                                                        &part_path,
                                                        &supp_path,
                                                        &enc_supp_path,
                                                        req.vault_mode,
                                                    )
                                                    .await
                                                    {
                                                        Ok(final_path) => {
                                                            let root_m = req.download_path.clone();
                                                            let cid_m = req.course_id;
                                                            let lid_m = req.lecture_id;
                                                            let _ = tokio::task::spawn_blocking(
                                                                move || {
                                                                    let _ = udeler_core::manifest::record_downloaded_file(
                                                                        &root_m,
                                                                        &final_path,
                                                                        Some(cid_m),
                                                                        Some(lid_m),
                                                                    );
                                                                },
                                                            )
                                                            .await;
                                                        }
                                                        Err(_) => {
                                                            let _ =
                                                                fs::remove_file(&part_path).await;
                                                        }
                                                    }
                                                } else {
                                                    let _ = fs::remove_file(&part_path).await;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Handle text articles
        if req.item_type == "Article" {
            let file_path = target_dir.join(format!("{}.html", clean_lecture));
            ensure_within_root(&req.download_path, &file_path)?;
            let body_content = asset
                .body
                .as_deref()
                .unwrap_or("<p>No text content provided.</p>");
            let html = format!(
                "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"><title>{}</title><style>body {{ font-family: system-ui, sans-serif; line-height: 1.6; max-width: 800px; margin: 40px auto; padding: 20px; }} img {{ max-width: 100%; }}</style></head><body><h1>{}</h1><hr/>{}</body></html>",
                req.lecture_title, req.lecture_title, body_content
            );
            fs::write(&file_path, html).await?;
            let out_path = self
                .finalize_with_optional_vault(file_path, req.vault_mode)
                .await?;
            record_manifest_async(
                req.download_path.clone(),
                out_path.clone(),
                req.course_id,
                req.lecture_id,
            )
            .await;
            if let Some(tx) = &progress_tx {
                let _ = tx.send(DownloadProgressEvent::Completed {
                    lecture_id: req.lecture_id,
                    file_path: out_path.clone(),
                });
            }
            return Ok(out_path);
        }

        // Resolve optimal direct video stream, or fall back to non-DRM HLS `.m3u8` if available
        let direct_stream = Self::select_stream_url(&details, &req.video_quality);
        let hls_fallback_url = if direct_stream.is_none() {
            Self::select_non_drm_hls_url(&details)
        } else {
            None
        };

        if direct_stream.is_none() && hls_fallback_url.is_none() {
            return Err(DownloadError::AssetUnavailable(
                "No stream URL available (possibly DRM-protected)".into(),
            ));
        }

        let (mut ext, is_hls_mode, stream_url) = if let Some((url, e)) = direct_stream {
            (e, false, url)
        } else {
            (
                ".mp4".to_string(),
                true,
                hls_fallback_url.unwrap_or_default(),
            )
        };

        let final_file_path = target_dir.join(format!("{}{}", clean_lecture, ext));
        ensure_within_root(&req.download_path, &final_file_path)?;
        let final_vault_path = PathBuf::from(format!("{}.udeler", final_file_path.display()));
        let expected_existing = if req.vault_mode {
            &final_vault_path
        } else {
            &final_file_path
        };

        if expected_existing.exists() {
            if let Some(tx) = &progress_tx {
                let _ = tx.send(DownloadProgressEvent::Completed {
                    lecture_id: req.lecture_id,
                    file_path: expected_existing.clone(),
                });
            }
            return Ok(expected_existing.clone());
        }

        // Initialize temporary download fragment in staging directory (.blobs)
        let blobs_dir = req.download_path.join(".blobs");
        fs::create_dir_all(&blobs_dir).await?;
        let temp_file_path = blobs_dir.join(format!("temp_{}{}.part", req.lecture_id, ext));

        let max_attempts = if req.auto_retry { MAX_AUTO_RETRIES } else { 1 };

        let mut last_err: Option<DownloadError> = None;
        for attempt in 1..=max_attempts {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(DownloadError::Canceled);
            }

            let step_res = if is_hls_mode {
                self.download_hls_stream(
                    &stream_url,
                    &req.video_quality,
                    &temp_file_path,
                    req.lecture_id,
                    &progress_tx,
                    &cancel_flag,
                )
                .await
                .map(|actual_ext| {
                    ext = actual_ext;
                })
            } else {
                self.download_stream_verified(
                    &stream_url,
                    &temp_file_path,
                    req.lecture_id,
                    &progress_tx,
                    &cancel_flag,
                )
                .await
                .map(|_| ())
            };

            match step_res {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(DownloadError::Canceled) => return Err(DownloadError::Canceled),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < max_attempts {
                        tokio::time::sleep(Duration::from_secs(attempt as u64 * 2)).await;
                    }
                }
            }
        }

        if let Some(err) = last_err {
            return Err(err);
        }

        let final_file_path = target_dir.join(format!("{}{}", clean_lecture, ext));
        ensure_within_root(&req.download_path, &final_file_path)?;
        let final_vault_path = PathBuf::from(format!("{}.udeler", final_file_path.display()));

        // Encrypt directly from staging to final .udeler path when Vault Mode is enabled,
        // avoiding an intermediate rename/copy of the plaintext file.
        let output_path = if req.vault_mode {
            encrypt_file_to_vault(&temp_file_path, &final_vault_path).await?
        } else {
            if fs::rename(&temp_file_path, &final_file_path).await.is_err() {
                fs::copy(&temp_file_path, &final_file_path).await?;
                let _ = fs::remove_file(&temp_file_path).await;
            }
            final_file_path
        };

        record_manifest_async(
            req.download_path.clone(),
            output_path.clone(),
            req.course_id,
            req.lecture_id,
        )
        .await;

        if let Some(tx) = &progress_tx {
            let _ = tx.send(DownloadProgressEvent::Completed {
                lecture_id: req.lecture_id,
                file_path: output_path.clone(),
            });
        }

        Ok(output_path)
    }
}

async fn record_manifest_async(
    download_root: PathBuf,
    file_path: PathBuf,
    course_id: u64,
    lecture_id: u64,
) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = udeler_core::manifest::record_downloaded_file(
            &download_root,
            &file_path,
            Some(course_id),
            Some(lecture_id),
        );
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_vault_file_roundtrip() {
        let dir = std::env::temp_dir().join("udeler_vault_roundtrip_test");
        let _ = fs::remove_dir_all(&dir).await;
        fs::create_dir_all(&dir).await.unwrap();

        let plain = dir.join("sample.mp4");
        let restored = dir.join("sample_restored.mp4");
        let payload: Vec<u8> = (0..600_000).map(|i| (i % 251) as u8).collect();
        fs::write(&plain, &payload).await.unwrap();

        let enc = encrypt_file_in_place(&plain).await.unwrap();
        assert!(
            !plain.exists(),
            "plaintext must be removed after encryption"
        );
        assert!(enc.exists(), "encrypted .udeler file must exist");

        let enc_bytes = fs::read(&enc).await.unwrap();
        assert_ne!(enc_bytes, payload);

        decrypt_vault_file(&enc, &restored).await.unwrap();
        let restored_bytes = fs::read(&restored).await.unwrap();
        assert_eq!(restored_bytes, payload);

        let _ = fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn test_select_stream_url_filters_drm_and_manifests() {
        let drm_manifest = LectureDetailResponse {
            asset: Some(udeler_core::models::LectureAsset {
                filename: Some("lesson.mp4".into()),
                course_is_drmed: Some(false),
                media_sources: Some(vec![
                    DownloadUrl {
                        file: None,
                        src: Some("https://dash-enc-c.udemycdn.com/video/index.mpd".into()),
                        label: Some("Auto".into()),
                        media_type: Some("application/dash+xml".into()),
                    },
                    DownloadUrl {
                        file: None,
                        src: Some("https://hls-enc-c.udemycdn.com/video/index.m3u8".into()),
                        label: Some("Auto".into()),
                        media_type: Some("application/x-mpegURL".into()),
                    },
                ]),
                ..Default::default()
            }),
            supplementary_assets: None,
        };
        assert!(
            Downloader::select_stream_url(&drm_manifest, "Auto").is_none(),
            "DRM DASH/HLS manifests must be rejected"
        );

        let mixed = LectureDetailResponse {
            asset: Some(udeler_core::models::LectureAsset {
                filename: Some("lesson.mp4".into()),
                course_is_drmed: Some(false),
                media_sources: Some(vec![
                    DownloadUrl {
                        file: None,
                        src: Some("https://dash-enc-c.udemycdn.com/video/index.mpd".into()),
                        label: Some("1080".into()),
                        media_type: Some("application/dash+xml".into()),
                    },
                    DownloadUrl {
                        file: Some("https://mp4-c.udemycdn.com/video_720.mp4".into()),
                        src: None,
                        label: Some("720".into()),
                        media_type: Some("video/mp4".into()),
                    },
                ]),
                ..Default::default()
            }),
            supplementary_assets: None,
        };
        let selected = Downloader::select_stream_url(&mixed, "Auto");
        assert_eq!(
            selected,
            Some((
                "https://mp4-c.udemycdn.com/video_720.mp4".to_string(),
                ".mp4".to_string()
            ))
        );
    }

    #[test]
    fn test_hls_master_variant_selection_and_drm_key_rejection() {
        let master = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360
low/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720
med/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080
high/index.m3u8
";
        let base = "https://hls-c.udemycdn.com/course1/master.m3u8";
        assert_eq!(
            Downloader::select_hls_variant_url(base, master, "720p").unwrap(),
            Some("https://hls-c.udemycdn.com/course1/med/index.m3u8".to_string())
        );
        assert_eq!(
            Downloader::select_hls_variant_url(base, master, "Highest").unwrap(),
            Some("https://hls-c.udemycdn.com/course1/high/index.m3u8".to_string())
        );
        assert_eq!(
            Downloader::select_hls_variant_url(base, master, "Lowest").unwrap(),
            Some("https://hls-c.udemycdn.com/course1/low/index.m3u8".to_string())
        );

        let clear_media = "\
#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:6.0,
seg001.m4s
#EXTINF:6.0,
seg002.m4s
#EXT-X-ENDLIST
";
        let (init, segs) = Downloader::parse_hls_media_playlist(
            "https://hls-c.udemycdn.com/course1/high/index.m3u8",
            clear_media,
        )
        .unwrap();
        assert_eq!(
            init,
            Some("https://hls-c.udemycdn.com/course1/high/init.mp4".to_string())
        );
        assert_eq!(segs.len(), 2);

        let drm_media = "\
#EXTM3U
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.udemy.com/key\"
#EXTINF:6.0,
seg001.ts
";
        assert!(Downloader::parse_hls_media_playlist(base, drm_media).is_err());
    }

    #[tokio::test]
    async fn test_vault_v2_parallel_roundtrip_and_range_seek() {
        let dir = std::env::temp_dir().join("udeler_vault_parallel_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 12.5 MB spanning 13 chunks (exercises multi-batch parallel encryption + partial final chunk)
        let total_len = 12 * 1024 * 1024 + 512 * 1024;
        let payload: Vec<u8> = (0..total_len).map(|i| ((i * 31) & 0xFF) as u8).collect();
        let src = dir.join("big_lesson.mp4");
        let enc = dir.join("big_lesson.mp4.udeler");
        let dec = dir.join("big_lesson_dec.mp4");
        std::fs::write(&src, &payload).unwrap();

        let t0 = Instant::now();
        encrypt_file_to_vault(&src, &enc).await.unwrap();
        let enc_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!src.exists());
        assert!(enc.exists());

        // Test O(1) chunk-range seeking across chunk boundary (chunk 2 -> chunk 4)
        let idx = index_vault_v2(&enc).unwrap().expect("V2 index");
        assert_eq!(idx.total_plain_len, total_len as u64);
        assert_eq!(idx.chunks.len(), 13);

        let range_start = (2 * VAULT_CHUNK_SIZE + 12345) as u64;
        let range_end = (4 * VAULT_CHUNK_SIZE + 54321) as u64;
        let slice = read_vault_v2_range(&enc, &idx, range_start, range_end).unwrap();
        assert_eq!(
            slice.as_slice(),
            &payload[range_start as usize..=range_end as usize]
        );

        let t1 = Instant::now();
        decrypt_vault_file(&enc, &dec).await.unwrap();
        let dec_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let restored = std::fs::read(&dec).unwrap();
        assert_eq!(restored.len(), payload.len());
        assert_eq!(restored, payload);

        println!(
            "Vault V2 parallel 12.5 MB: encrypt={:.1} ms ({:.0} MB/s), decrypt={:.1} ms ({:.0} MB/s)",
            enc_ms,
            (total_len as f64 / 1_048_576.0) / (enc_ms / 1000.0).max(0.0001),
            dec_ms,
            (total_len as f64 / 1_048_576.0) / (dec_ms / 1000.0).max(0.0001),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_vault_v3_rejects_oversized_ct_len_truncated_and_reordered_chunks() {
        let dir =
            std::env::temp_dir().join(format!("udeler_vault_tamper_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 2.5 MB -> 3 chunks (0, 1, 2)
        let payload: Vec<u8> = (0..(2 * VAULT_CHUNK_SIZE + 512 * 1024))
            .map(|i| ((i * 17) & 0xFF) as u8)
            .collect();
        let src = dir.join("lesson.mp4");
        let enc = dir.join("lesson.mp4.udeler");
        std::fs::write(&src, &payload).unwrap();
        encrypt_file_to_vault(&src, &enc).await.unwrap();
        let valid_bytes = std::fs::read(&enc).unwrap();
        let idx = index_vault_v2(&enc).unwrap().expect("V3 index");
        assert_eq!(idx.chunks.len(), 3);

        // 1. Oversized ct_len (4 GiB DoS) must be rejected immediately without allocating
        let mut bad_len = valid_bytes.clone();
        bad_len[48..52].copy_from_slice(&u32::MAX.to_le_bytes());
        let p_dos = dir.join("dos.udeler");
        std::fs::write(&p_dos, &bad_len).unwrap();
        assert!(index_vault_v2(&p_dos).is_err());
        assert!(decrypt_vault_to_bytes(&p_dos).is_err());

        // 2. Clean chunk-boundary truncation (drop final chunk 2) must fail is_final AAD check
        let chunk2_off = idx.chunks[2].file_offset as usize;
        let p_trunc = dir.join("trunc_boundary.udeler");
        std::fs::write(&p_trunc, &valid_bytes[..chunk2_off]).unwrap();
        assert!(decrypt_vault_to_bytes(&p_trunc).is_err());
        let trunc_idx = index_vault_v2(&p_trunc).unwrap().expect("index builds");
        assert!(
            read_vault_v2_range(&p_trunc, &trunc_idx, 0, trunc_idx.total_plain_len - 1).is_err()
        );

        // 3. Reordered chunks (swap chunk 0 and chunk 1) must fail chunk_index AAD check
        let c0 = idx.chunks[0].file_offset as usize;
        let c1 = idx.chunks[1].file_offset as usize;
        let c2 = idx.chunks[2].file_offset as usize;
        let mut reordered = Vec::with_capacity(valid_bytes.len());
        reordered.extend_from_slice(&valid_bytes[..c0]);
        reordered.extend_from_slice(&valid_bytes[c1..c2]);
        reordered.extend_from_slice(&valid_bytes[c0..c1]);
        reordered.extend_from_slice(&valid_bytes[c2..]);
        let p_reord = dir.join("reordered.udeler");
        std::fs::write(&p_reord, &reordered).unwrap();
        assert!(decrypt_vault_to_bytes(&p_reord).is_err());

        // 4. Stray 2 trailing bytes at EOF must be rejected by index_vault_v2
        let mut trailing = valid_bytes.clone();
        trailing.extend_from_slice(&[0xAA, 0xBB]);
        let p_trail = dir.join("trailing.udeler");
        std::fs::write(&p_trail, &trailing).unwrap();
        assert!(index_vault_v2(&p_trail).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sanitize_filename_blocks_traversal_reserved_and_long_names() {
        assert_eq!(sanitize_filename(".."), "untitled");
        assert_eq!(sanitize_filename("."), "untitled");
        assert_eq!(sanitize_filename("..."), "untitled");
        assert_eq!(sanitize_filename("   ...  "), "untitled");
        assert!(!sanitize_filename("../../etc/passwd").contains(".."));
        assert!(!sanitize_filename("../../etc/passwd").contains('/'));
        assert!(!sanitize_filename("..\\..\\windows\\system32").contains('\\'));

        // Windows reserved device names
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_filename("COM1"), "_COM1");
        assert_eq!(sanitize_filename("lpt9.pdf"), "_lpt9.pdf");

        // Control characters, NUL bytes, bidi overrides, trailing dots/spaces
        assert_eq!(
            sanitize_filename("hello\0\r\n\u{202E}world...  "),
            "helloworld"
        );

        // Multi-byte UTF-8 truncation preserves valid UTF-8 & short extension
        let long_utf8 = format!("{}.pdf", "Ελληνικά🚀".repeat(40));
        let safe_long = sanitize_filename(&long_utf8);
        assert!(safe_long.len() <= MAX_FILENAME_BYTES);
        assert!(safe_long.ends_with(".pdf"));
    }

    #[test]
    fn test_ensure_within_root_blocks_escape() {
        let base =
            std::env::temp_dir().join(format!("udeler_path_guard_test_{}", std::process::id()));
        let root = base.join("downloads");
        let outside = base.join("outside");
        let inside = root.join("course");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        assert!(ensure_within_root(&root, &inside.join("lesson.mp4")).is_ok());
        assert!(ensure_within_root(&root, &outside.join("evil.txt")).is_err());
        assert!(ensure_within_root(
            &root,
            &inside
                .join("..")
                .join("..")
                .join("outside")
                .join("evil.txt")
        )
        .is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_validate_download_url_blocks_http_and_ssrf() {
        assert!(validate_download_url("https://mp4-c.udemycdn.com/video/123.mp4").is_ok());
        assert!(validate_download_url("https://hls-c.udemycdn.com/playlist/index.m3u8").is_ok());

        // Plaintext HTTP, file://, loopback, cloud metadata, LAN, and raw IPs MUST be blocked
        for bad in [
            "http://mp4-c.udemycdn.com/video/123.mp4",
            "file:///etc/passwd",
            "https://127.0.0.1/secret",
            "https://127.0.0.1:8080/media/s1",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/internal",
            "https://[::1]/secret",
            "https://localhost/admin",
            "https://foo.localhost/admin",
            "https://router.local/config",
            "https://intranet/file",
            "https://user:pass@mp4-c.udemycdn.com/video.mp4",
        ] {
            assert!(
                validate_download_url(bad).is_err(),
                "expected URL to be rejected: {}",
                bad
            );
        }

        // HLS playlist pointing to an SSRF target MUST fail resolution
        assert!(Downloader::resolve_hls_url(
            "https://hls-c.udemycdn.com/v1/master.m3u8",
            "http://127.0.0.1:9222/json"
        )
        .is_err());
        assert!(Downloader::resolve_hls_url(
            "https://hls-c.udemycdn.com/v1/master.m3u8",
            "seg001.ts"
        )
        .is_ok());
    }
}
