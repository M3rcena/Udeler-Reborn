use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::process::Command;
use udeler_core::settings::CourseNote;
use udeler_core::vault::Vault;
use udeler_downloader::downloader::{
    decrypt_vault_file, decrypt_vault_to_bytes, encrypt_file_to_vault,
    resolve_ffmpeg_binary_with_override, sanitize_filename,
};

/// RAII temp file guard inside a private `0700` staging folder so decrypted Vault files
/// used during FFmpeg audio export / compression are always removed on completion or error.
struct PrivateTempFile {
    path: PathBuf,
}

impl PrivateTempFile {
    fn create_path(prefix: &str, ext: &str) -> Result<Self, String> {
        let dir = directories::BaseDirs::new()
            .map(|b| b.cache_dir().to_path_buf())
            .unwrap_or_else(std::env::temp_dir)
            .join("udeler")
            .join("exp_tmp");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let rand_id = u64::from_le_bytes(Vault::random_bytes::<8>());
        let clean_ext = ext.trim_start_matches('.');
        let filename = format!(
            "{}_{}_{}.{}",
            prefix,
            std::process::id(),
            rand_id,
            clean_ext
        );
        Ok(Self {
            path: dir.join(filename),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn is_video_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "mov" | "webm" | "ts" | "m4v"
    )
}

/// Returns `(is_encrypted_vault, inner_extension_lowercase)` if the path is a video file.
fn classify_video_file(path: &Path) -> Option<(bool, String)> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with('.') || name.ends_with(".part") || name.ends_with(".tmp") {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(".udeler") {
        let inner_ext = Path::new(stripped).extension()?.to_str()?;
        if is_video_extension(inner_ext) {
            return Some((true, inner_ext.to_string()));
        }
        return None;
    }
    let ext = Path::new(&lower).extension()?.to_str()?;
    if is_video_extension(ext) {
        Some((false, ext.to_string()))
    } else {
        None
    }
}

/// Returns `Some(is_encrypted_vault)` if the path is a `.vtt` subtitle file.
fn classify_vtt_file(path: &Path) -> Option<bool> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with('.') || name.ends_with(".part") {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".vtt.udeler") {
        Some(true)
    } else if lower.ends_with(".vtt") {
        Some(false)
    } else {
        None
    }
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with('.') && name != "Podcast Audio" {
                collect_files_recursive(&path, out);
            }
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

fn clean_display_stem(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("lecture");
    let no_udeler = raw.strip_suffix(".udeler").unwrap_or(raw);
    Path::new(no_udeler)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(no_udeler)
        .to_string()
}

/// Local Audio-Only / Podcast Export (FFmpeg -> `.m4a` AAC 128 kbps).
/// Supports both plain videos and Vault-encrypted `.udeler` videos (decrypted in a private
/// temporary file immediately deleted on drop).
pub async fn export_course_audio(
    course_dir: &Path,
    custom_ffmpeg: Option<&Path>,
) -> Result<String, String> {
    let ffmpeg = resolve_ffmpeg_binary_with_override(custom_ffmpeg).ok_or_else(|| {
        "FFmpeg was not found. Install FFmpeg or configure a Custom FFmpeg Binary path in Settings → Experimental."
            .to_string()
    })?;

    let mut all_files = Vec::new();
    collect_files_recursive(course_dir, &mut all_files);
    let videos: Vec<(PathBuf, bool, String)> = all_files
        .into_iter()
        .filter_map(|p| {
            let (enc, ext) = classify_video_file(&p)?;
            Some((p, enc, ext))
        })
        .collect();

    if videos.is_empty() {
        return Err("No downloaded video files found in this course folder.".into());
    }

    let out_dir = course_dir.join("Podcast Audio");
    fs::create_dir_all(&out_dir)
        .await
        .map_err(|e| format!("Failed to create Podcast Audio folder: {}", e))?;

    let mut exported = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    for (video_path, is_encrypted, inner_ext) in videos {
        let stem = sanitize_filename(&clean_display_stem(&video_path));
        let dest_m4a = out_dir.join(format!("{}.m4a", stem));
        if dest_m4a.exists() {
            skipped += 1;
            continue;
        }

        let tmp_input: Option<PrivateTempFile>;
        let input_path: PathBuf = if is_encrypted {
            let t = PrivateTempFile::create_path("audio_in", &inner_ext)?;
            if decrypt_vault_file(&video_path, t.path()).await.is_err() {
                failed += 1;
                continue;
            }
            let p = t.path().to_path_buf();
            tmp_input = Some(t);
            p
        } else {
            tmp_input = None;
            video_path.clone()
        };

        let part_m4a = out_dir.join(format!(".{}.m4a.part", stem));
        let ok = Command::new(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                &input_path.to_string_lossy(),
                "-vn",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                &part_m4a.to_string_lossy(),
            ])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);

        drop(tmp_input);

        if ok && part_m4a.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            if fs::rename(&part_m4a, &dest_m4a).await.is_ok() {
                exported += 1;
            } else {
                let _ = fs::remove_file(&part_m4a).await;
                failed += 1;
            }
        } else {
            let _ = fs::remove_file(&part_m4a).await;
            failed += 1;
        }
    }

    Ok(format!(
        "Podcast Audio export complete: {} exported, {} already existed, {} failed (saved to Podcast Audio/).",
        exported, skipped, failed
    ))
}

/// Smart Video Re-encoding / Storage Saver (FFmpeg H.265 / fallback H.264 720p CRF 28).
/// Only replaces an archived video when the re-encoded output is verified non-empty AND smaller
/// than the original. Re-encrypts into Vault V3 if the source was `.udeler`.
pub async fn compress_course_videos(
    course_dir: &Path,
    custom_ffmpeg: Option<&Path>,
) -> Result<String, String> {
    let ffmpeg = resolve_ffmpeg_binary_with_override(custom_ffmpeg).ok_or_else(|| {
        "FFmpeg was not found. Install FFmpeg or configure a Custom FFmpeg Binary path in Settings → Experimental."
            .to_string()
    })?;

    let mut all_files = Vec::new();
    collect_files_recursive(course_dir, &mut all_files);
    let videos: Vec<(PathBuf, bool, String)> = all_files
        .into_iter()
        .filter_map(|p| {
            let (enc, ext) = classify_video_file(&p)?;
            Some((p, enc, ext))
        })
        .collect();

    if videos.is_empty() {
        return Err("No downloaded video files found in this course folder.".into());
    }

    let mut compressed_count = 0usize;
    let mut skipped_count = 0usize;
    let mut total_before: u64 = 0;
    let mut total_after: u64 = 0;

    for (video_path, is_encrypted, inner_ext) in videos {
        let orig_size = match fs::metadata(&video_path).await {
            Ok(m) => m.len(),
            Err(_) => continue,
        };
        if orig_size < 1024 * 1024 {
            // Skip tiny clips (<1 MB) where re-encoding rarely saves space
            skipped_count += 1;
            continue;
        }

        let tmp_in: Option<PrivateTempFile>;
        let input_path = if is_encrypted {
            let t = PrivateTempFile::create_path("cmp_in", &inner_ext)?;
            if decrypt_vault_file(&video_path, t.path()).await.is_err() {
                skipped_count += 1;
                continue;
            }
            let p = t.path().to_path_buf();
            tmp_in = Some(t);
            p
        } else {
            tmp_in = None;
            video_path.clone()
        };

        let tmp_out = PrivateTempFile::create_path("cmp_out", "mp4")?;
        // Try HEVC (libx265) first for 40–60% savings; fall back to libx264 if libx265 isn't compiled in
        let mut ok = Command::new(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                &input_path.to_string_lossy(),
                "-vf",
                "scale='min(1280,iw)':-2",
                "-c:v",
                "libx265",
                "-crf",
                "28",
                "-preset",
                "fast",
                "-tag:v",
                "hvc1",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-movflags",
                "+faststart",
                &tmp_out.path().to_string_lossy(),
            ])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);

        if !ok {
            ok = Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-i",
                    &input_path.to_string_lossy(),
                    "-vf",
                    "scale='min(1280,iw)':-2",
                    "-c:v",
                    "libx264",
                    "-crf",
                    "27",
                    "-preset",
                    "fast",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "96k",
                    "-movflags",
                    "+faststart",
                    &tmp_out.path().to_string_lossy(),
                ])
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
        }

        drop(tmp_in);

        if !ok {
            skipped_count += 1;
            continue;
        }

        let new_plain_size = fs::metadata(tmp_out.path())
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if new_plain_size == 0 || new_plain_size >= orig_size {
            skipped_count += 1;
            continue;
        }

        if is_encrypted {
            let tmp_vault = video_path.with_extension("udeler.tmp");
            if encrypt_file_to_vault(tmp_out.path(), &tmp_vault)
                .await
                .is_ok()
            {
                let new_vault_size = fs::metadata(&tmp_vault)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(orig_size);
                if new_vault_size > 0
                    && new_vault_size < orig_size
                    && fs::rename(&tmp_vault, &video_path).await.is_ok()
                {
                    compressed_count += 1;
                    total_before += orig_size;
                    total_after += new_vault_size;
                    continue;
                }
            }
            let _ = fs::remove_file(&tmp_vault).await;
            skipped_count += 1;
        } else {
            let part_dest = video_path.with_extension("mp4.compress.tmp");
            if fs::copy(tmp_out.path(), &part_dest).await.is_ok()
                && fs::rename(&part_dest, &video_path).await.is_ok()
            {
                compressed_count += 1;
                total_before += orig_size;
                total_after += new_plain_size;
                continue;
            }
            let _ = fs::remove_file(&part_dest).await;
            skipped_count += 1;
        }
    }

    let saved = total_before.saturating_sub(total_after);
    let pct = if total_before > 0 {
        (saved as f64 / total_before as f64) * 100.0
    } else {
        0.0
    };
    Ok(format!(
        "Storage Saver finished: compressed {} videos ({} skipped), saved {:.1} MB ({:.0}%).",
        compressed_count,
        skipped_count,
        (saved as f64) / 1_048_576.0,
        pct
    ))
}

fn normalize_vtt_timestamp_to_srt(ts: &str) -> String {
    let clean = ts.split_whitespace().next().unwrap_or("");
    let comma = clean.replace('.', ",");
    let colon_count = comma.bytes().filter(|&b| b == b':').count();
    if colon_count == 1 {
        format!("00:{}", comma)
    } else {
        comma
    }
}

fn strip_vtt_inline_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_tag = false;
    for ch in line.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

/// 3a. Pure-Rust WebVTT (`.vtt`) to SubRip (`.srt`) converter.
pub fn convert_vtt_to_srt(vtt_content: &str) -> String {
    let normalized = vtt_content.replace("\r\n", "\n").replace('\r', "\n");
    let blocks = normalized.split("\n\n");
    let mut out = String::new();
    let mut cue_num = 1usize;

    for raw_block in blocks {
        let block = raw_block.trim();
        if block.is_empty()
            || block.starts_with("WEBVTT")
            || block.starts_with("NOTE")
            || block.starts_with("STYLE")
            || block.starts_with("REGION")
        {
            continue;
        }
        let lines: Vec<&str> = block.lines().map(str::trim).collect();
        let Some(time_idx) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        let Some((start_raw, end_raw)) = lines[time_idx].split_once("-->") else {
            continue;
        };
        let start = normalize_vtt_timestamp_to_srt(start_raw);
        let end = normalize_vtt_timestamp_to_srt(end_raw);

        let body_lines: Vec<String> = lines[time_idx + 1..]
            .iter()
            .map(|l| strip_vtt_inline_tags(l))
            .filter(|l| !l.is_empty())
            .collect();
        if body_lines.is_empty() {
            continue;
        }

        out.push_str(&format!("{}\n{} --> {}\n", cue_num, start, end));
        for bl in body_lines {
            out.push_str(&bl);
            out.push('\n');
        }
        out.push('\n');
        cue_num += 1;
    }

    out
}

/// 3a (Batch): Converts all `.vtt` / `.vtt.udeler` subtitle tracks in an offline course to `.srt`.
pub async fn batch_convert_course_vtt_to_srt(course_dir: &Path) -> Result<String, String> {
    let mut all_files = Vec::new();
    collect_files_recursive(course_dir, &mut all_files);

    let vtts: Vec<(PathBuf, bool)> = all_files
        .into_iter()
        .filter_map(|p| Some((p.clone(), classify_vtt_file(&p)?)))
        .collect();

    if vtts.is_empty() {
        return Err("No .vtt subtitle files found in this course folder.".into());
    }

    let mut converted = 0usize;
    for (vtt_path, is_encrypted) in vtts {
        let text = if is_encrypted {
            let Ok(bytes) = decrypt_vault_to_bytes(&vtt_path) else {
                continue;
            };
            String::from_utf8_lossy(&bytes).to_string()
        } else {
            match fs::read_to_string(&vtt_path).await {
                Ok(t) => t,
                Err(_) => continue,
            }
        };

        let srt = convert_vtt_to_srt(&text);
        if srt.trim().is_empty() {
            continue;
        }

        let srt_path = if is_encrypted {
            let s = vtt_path.to_string_lossy();
            let stripped = s.strip_suffix(".vtt.udeler").unwrap_or(&s);
            PathBuf::from(format!("{}.srt", stripped))
        } else {
            vtt_path.with_extension("srt")
        };

        if fs::write(&srt_path, srt).await.is_ok() {
            converted += 1;
        }
    }

    Ok(format!(
        "Converted {} subtitle file(s) from .vtt to .srt.",
        converted
    ))
}

/// 3b. Losslessly embeds matching `.vtt`/`.srt` soft-subtitles into non-encrypted `.mp4`/`.mkv`
/// videos in a course folder using FFmpeg (`-c:v copy -c:a copy`).
pub async fn embed_subtitles_into_course_videos(
    course_dir: &Path,
    custom_ffmpeg: Option<&Path>,
) -> Result<String, String> {
    let ffmpeg = resolve_ffmpeg_binary_with_override(custom_ffmpeg).ok_or_else(|| {
        "FFmpeg was not found. Install FFmpeg or configure a Custom FFmpeg Binary path in Settings → Experimental."
            .to_string()
    })?;

    let mut all_files = Vec::new();
    collect_files_recursive(course_dir, &mut all_files);

    let mut merged = 0usize;
    let mut skipped = 0usize;

    for video_path in all_files.iter() {
        let Some((is_encrypted, inner_ext)) = classify_video_file(video_path) else {
            continue;
        };
        if is_encrypted || (inner_ext != "mp4" && inner_ext != "mkv") {
            skipped += 1;
            continue;
        }
        let Some(parent) = video_path.parent() else {
            continue;
        };
        let stem = clean_display_stem(video_path);

        // Find matching .vtt or .srt subtitle files in the same chapter folder
        let matching_subs: Vec<PathBuf> = std::fs::read_dir(parent)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let lower = name.to_ascii_lowercase();
                (lower.ends_with(".vtt") || lower.ends_with(".srt")) && name.starts_with(&stem)
            })
            .collect();

        if matching_subs.is_empty() {
            continue;
        }

        let sub_codec = if inner_ext == "mp4" {
            "mov_text"
        } else {
            "srt"
        };
        let tmp_out = video_path.with_extension(format!("submerge.{}", inner_ext));
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(video_path);
        for sub in &matching_subs {
            cmd.arg("-i").arg(sub);
        }
        cmd.args(["-map", "0:v", "-map", "0:a?"]);
        for idx in 0..matching_subs.len() {
            cmd.arg("-map").arg(format!("{}:0", idx + 1));
        }
        cmd.args(["-c:v", "copy", "-c:a", "copy", "-c:s", sub_codec]);
        if inner_ext == "mp4" {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.arg(&tmp_out);

        let ok = cmd.status().await.map(|s| s.success()).unwrap_or(false);
        if ok
            && tmp_out.metadata().map(|m| m.len() > 0).unwrap_or(false)
            && fs::rename(&tmp_out, video_path).await.is_ok()
        {
            merged += 1;
            continue;
        }
        let _ = fs::remove_file(&tmp_out).await;
        skipped += 1;
    }

    if merged == 0 && skipped == 0 {
        return Err("No matching video + subtitle pairs found to merge in this course.".into());
    }

    Ok(format!(
        "Embedded soft-subtitles into {} video(s) ({} skipped).",
        merged, skipped
    ))
}

/// Extracts clean, deduplicated prose lines from a WebVTT subtitle file for Markdown transcripts.
pub fn extract_clean_transcript_from_vtt(vtt_content: &str) -> String {
    let normalized = vtt_content.replace("\r\n", "\n").replace('\r', "\n");
    let mut paragraphs: Vec<String> = Vec::new();
    let mut last_line = String::new();

    for raw_block in normalized.split("\n\n") {
        let block = raw_block.trim();
        if block.is_empty()
            || block.starts_with("WEBVTT")
            || block.starts_with("NOTE")
            || block.starts_with("STYLE")
            || block.starts_with("REGION")
        {
            continue;
        }
        let lines: Vec<&str> = block.lines().map(str::trim).collect();
        let Some(time_idx) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        for raw_line in &lines[time_idx + 1..] {
            let clean = strip_vtt_inline_tags(raw_line);
            if !clean.is_empty() && clean != last_line {
                paragraphs.push(clean.clone());
                last_line = clean;
            }
        }
    }

    paragraphs.join(" ")
}

/// 3c. Generates a single searchable Obsidian-ready Markdown study transcript from all
/// downloaded `.vtt` (or `.vtt.udeler`) captions in an offline course.
pub async fn export_course_transcript_markdown(
    course_title: &str,
    course_dir: &Path,
) -> Result<(PathBuf, usize), String> {
    let mut all_files = Vec::new();
    collect_files_recursive(course_dir, &mut all_files);

    let mut chapters: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut lecture_count = 0usize;

    for path in all_files {
        let Some(is_encrypted) = classify_vtt_file(&path) else {
            continue;
        };
        let text = if is_encrypted {
            let Ok(bytes) = decrypt_vault_to_bytes(&path) else {
                continue;
            };
            String::from_utf8_lossy(&bytes).to_string()
        } else {
            match fs::read_to_string(&path).await {
                Ok(t) => t,
                Err(_) => continue,
            }
        };

        let transcript = extract_clean_transcript_from_vtt(&text);
        if transcript.is_empty() {
            continue;
        }

        let chapter_name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("General")
            .to_string();
        let lecture_name = clean_display_stem(&path);

        chapters
            .entry(chapter_name)
            .or_default()
            .push((lecture_name, transcript));
        lecture_count += 1;
    }

    if lecture_count == 0 {
        return Err("No .vtt subtitle captions found in this course to build a transcript.".into());
    }

    let mut md = format!(
        "---\ntitle: \"{} — Study Transcript\"\ntags:\n  - udeler\n  - transcript\n---\n\n# {} — Study Transcript\n\n",
        course_title.replace('"', "'"),
        course_title
    );

    for (chapter, lectures) in chapters {
        md.push_str(&format!("## {}\n\n", chapter));
        for (lecture, body) in lectures {
            md.push_str(&format!("### {}\n\n{}\n\n", lecture, body));
        }
    }

    let out_name = format!("{} - Transcript.md", sanitize_filename(course_title));
    let out_path = course_dir.join(out_name);
    fs::write(&out_path, md)
        .await
        .map_err(|e| format!("Failed to write transcript Markdown: {}", e))?;

    Ok((out_path, lecture_count))
}

/// 4. Formats a course's saved study notes & bookmarks as Obsidian-ready Markdown.
pub fn format_course_notes_markdown(course_title: &str, notes: &[CourseNote]) -> String {
    let mut md = format!(
        "---\ntitle: \"{} — Study Notes\"\ntags:\n  - udeler\n  - course-notes\n---\n\n# {} — Study Notes\n\n",
        course_title.replace('"', "'"),
        course_title
    );

    if notes.is_empty() {
        md.push_str("_No notes recorded yet._\n");
        return md;
    }

    let mut grouped: BTreeMap<String, Vec<&CourseNote>> = BTreeMap::new();
    for note in notes {
        let key = if note.lecture_title.trim().is_empty() {
            "General Notes".to_string()
        } else {
            note.lecture_title.trim().to_string()
        };
        grouped.entry(key).or_default().push(note);
    }

    for (lecture, items) in grouped {
        md.push_str(&format!("## {}\n\n", lecture));
        for item in items {
            if !item.timestamp_label.trim().is_empty() {
                md.push_str(&format!(
                    "- **[{}]** {}\n",
                    item.timestamp_label.trim(),
                    item.body.trim()
                ));
            } else {
                md.push_str(&format!("- {}\n", item.body.trim()));
            }
        }
        md.push('\n');
    }

    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_convert_vtt_to_srt_and_transcript() {
        let sample_vtt = "WEBVTT\n\nNOTE Generated by Udemy\n\n00:01.500 --> 00:04.250 align:start\nHello <b>world</b>!\n\n00:01:05.000 --> 00:01:08.100\nHello world!\nSecond line here.\n";
        let srt = convert_vtt_to_srt(sample_vtt);
        assert!(srt.contains("1\n00:00:01,500 --> 00:00:04,250\nHello world!\n"));
        assert!(srt.contains("2\n00:01:05,000 --> 00:01:08,100\nHello world!\nSecond line here.\n"));

        let transcript = extract_clean_transcript_from_vtt(sample_vtt);
        assert_eq!(transcript, "Hello world! Second line here.");
    }

    #[test]
    fn test_format_course_notes_markdown_obsidian_ready() {
        let notes = vec![
            CourseNote {
                id: "n1".into(),
                course_title: "Rust Mastery".into(),
                lecture_title: "01 - Ownership".into(),
                timestamp_label: "04:15".into(),
                body: "Values have a single owner at any time.".into(),
                created_at_unix: 1_700_000_000,
            },
            CourseNote {
                id: "n2".into(),
                course_title: "Rust Mastery".into(),
                lecture_title: "".into(),
                timestamp_label: "".into(),
                body: "Review borrow checker chapter before quiz.".into(),
                created_at_unix: 1_700_000_050,
            },
        ];

        let md = format_course_notes_markdown("Rust Mastery", &notes);
        assert!(md.contains("tags:\n  - udeler\n  - course-notes"));
        assert!(md.contains("## 01 - Ownership"));
        assert!(md.contains("- **[04:15]** Values have a single owner at any time."));
        assert!(md.contains("## General Notes"));
        assert!(md.contains("- Review borrow checker chapter before quiz."));
    }
}
