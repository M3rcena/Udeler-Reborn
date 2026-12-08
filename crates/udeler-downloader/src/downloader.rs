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
const VAULT_CHUNK_SIZE: usize = 1024 * 1024; // 1 MB streaming chunks
const MAX_AUTO_RETRIES: u32 = 5;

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

pub fn sanitize_filename(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            _ => c,
        })
        .collect();
    sanitized.trim().to_string()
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

/// Encrypts `src_path` into `enc_path` using the fast binary V2 streaming format
/// on a blocking thread with large buffered I/O, then removes `src_path`.
pub async fn encrypt_file_to_vault(
    src_path: &Path,
    enc_path: &Path,
) -> Result<PathBuf, DownloadError> {
    let src_owned = src_path.to_path_buf();
    let enc_owned = enc_path.to_path_buf();

    tokio::task::spawn_blocking(move || -> Result<PathBuf, DownloadError> {
        use std::io::{BufReader, BufWriter, Read, Write};

        let tmp_enc_path = PathBuf::from(format!("{}.tmp", enc_owned.display()));
        let vault = Vault::new();
        let file_salt = Vault::random_file_salt();

        let src_file = std::fs::File::open(&src_owned)?;
        let mut reader = BufReader::with_capacity(VAULT_CHUNK_SIZE, src_file);

        let dst_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_enc_path)?;
        let mut writer = BufWriter::with_capacity(VAULT_CHUNK_SIZE, dst_file);

        writer.write_all(VAULT_HEADER_V2)?;

        let mut buf = vec![0u8; VAULT_CHUNK_SIZE];
        let mut chunk_index: u64 = 0;

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let (nonce, ciphertext) = vault
                .encrypt_chunk(&buf[..n], file_salt, chunk_index)
                .map_err(DownloadError::Vault)?;
            chunk_index += 1;

            let len_bytes = (ciphertext.len() as u32).to_le_bytes();
            writer.write_all(&len_bytes)?;
            writer.write_all(&nonce)?;
            writer.write_all(&ciphertext)?;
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

/// Decrypts a `.udeler` vault file (supporting both V2 binary and legacy V1 text formats)
/// back to `dest_path`.
pub async fn decrypt_vault_file(enc_path: &Path, dest_path: &Path) -> Result<(), DownloadError> {
    let enc_owned = enc_path.to_path_buf();
    let dest_owned = dest_path.to_path_buf();

    tokio::task::spawn_blocking(move || -> Result<(), DownloadError> {
        use std::io::{BufRead, BufReader, BufWriter, Read, Write};

        let vault = Vault::new();
        let src_file = std::fs::File::open(&enc_owned)?;
        let mut reader = BufReader::with_capacity(VAULT_CHUNK_SIZE, src_file);

        let mut header_buf = [0u8; 16];
        reader.read_exact(&mut header_buf)?;

        let dst_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&dest_owned)?;
        let mut writer = BufWriter::with_capacity(VAULT_CHUNK_SIZE, dst_file);

        if header_buf == VAULT_HEADER_V2 {
            let mut len_buf = [0u8; 4];
            let mut nonce_buf = [0u8; 12];
            let mut ct_buf = Vec::new();

            loop {
                match reader.read_exact(&mut len_buf) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(DownloadError::Io(e)),
                }

                let ct_len = u32::from_le_bytes(len_buf) as usize;
                reader.read_exact(&mut nonce_buf)?;
                ct_buf.resize(ct_len, 0);
                reader.read_exact(&mut ct_buf)?;

                let plain = vault
                    .decrypt_chunk(&nonce_buf, &ct_buf)
                    .map_err(DownloadError::Vault)?;
                writer.write_all(&plain)?;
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
        let http_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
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

        let target_dir = req.download_path.join(&clean_course).join(&clean_chapter);
        fs::create_dir_all(&target_dir).await?;

        // Handle quizzes
        if req.item_type == "Quiz" {
            let file_path = target_dir.join(format!("{}.html", clean_lecture));
            let base = self.client.credentials().base_url();
            let html = format!(
                "<!DOCTYPE html><html><head><meta http-equiv=\"refresh\" content=\"0; url={}/course/{}/learn/quiz/{}\" /></head><body>Redirecting to Udemy Quiz...</body></html>",
                base, req.course_id, req.lecture_id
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

        // Retrieve and store WebVTT closed captions
        if !req.skip_subtitles {
            if let Some(captions) = &asset.captions {
                for cap in captions {
                    if let Some(url) = cap.get_url() {
                        let locale = cap
                            .locale
                            .as_deref()
                            .or(cap.title.as_deref())
                            .unwrap_or("unknown");
                        let clean_locale = sanitize_filename(locale);
                        let sub_path =
                            target_dir.join(format!("{}_{}.vtt", clean_lecture, clean_locale));
                        let enc_sub_path = PathBuf::from(format!("{}.udeler", sub_path.display()));
                        if !sub_path.exists() && !enc_sub_path.exists() {
                            if let Ok(res) = self.http_client.get(url).send().await {
                                if let Ok(text) = res.text().await {
                                    if fs::write(&sub_path, text).await.is_ok() && req.vault_mode {
                                        let _ = encrypt_file_in_place(&sub_path).await;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Retrieve and store supplementary course resources
        if !req.skip_attachments {
            if let Some(supplementary) = &details.supplementary_assets {
                for supp in supplementary {
                    if let (Some(filename), Some(dl_map)) = (&supp.filename, &supp.download_urls) {
                        if let Some(files) = &dl_map.file {
                            if let Some(file_url) = files.first().and_then(|f| f.get_url()) {
                                let supp_path = target_dir.join(sanitize_filename(filename));
                                let enc_supp_path =
                                    PathBuf::from(format!("{}.udeler", supp_path.display()));
                                if !supp_path.exists() && !enc_supp_path.exists() {
                                    if let Ok(res) = self.http_client.get(file_url).send().await {
                                        if let Ok(bytes) = res.bytes().await {
                                            if fs::write(&supp_path, bytes).await.is_ok()
                                                && req.vault_mode
                                            {
                                                let _ = encrypt_file_in_place(&supp_path).await;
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

        // Resolve optimal video stream matching requested resolution
        let (stream_url, ext) =
            Self::select_stream_url(&details, &req.video_quality).ok_or_else(|| {
                DownloadError::AssetUnavailable(
                    "No stream URL available (possibly DRM-protected)".into(),
                )
            })?;

        let final_file_path = target_dir.join(format!("{}{}", clean_lecture, ext));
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

            match self
                .download_stream_verified(
                    &stream_url,
                    &temp_file_path,
                    req.lecture_id,
                    &progress_tx,
                    &cancel_flag,
                )
                .await
            {
                Ok(_) => {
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
}
