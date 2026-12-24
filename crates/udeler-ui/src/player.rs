use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

#[derive(Clone, Debug)]
pub struct SubtitleTrack {
    pub label: String,
    pub path: PathBuf,
    pub is_encrypted: bool,
}

#[derive(Clone, Debug)]
pub struct PlayerMediaSession {
    pub file_path: PathBuf,
    pub title: String,
    pub course_title: String,
    pub lecture_id: u64,
    pub is_encrypted: bool,
    pub start_secs: u64,
    pub accent_hex: String,
    pub subtitles: Vec<SubtitleTrack>,
}

pub type ProgressCallback = Arc<dyn Fn(u64, u64, u64) + Send + Sync + 'static>;

const AUTH_COOKIE_NAME: &str = "udeler_media_auth";
const BOOTSTRAP_TTL_SECS: u64 = 60;
const MAX_MEDIA_CONNECTIONS: usize = 32;
const MAX_HEADER_BYTES: usize = 16_384;
const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

const PLAYER_CSP_HEADERS: &str = "Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; media-src 'self'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'\r\nX-Frame-Options: DENY\r\n";
const MEDIA_SECURITY_HEADERS: &str = "Content-Security-Policy: default-src 'none'; media-src 'self'; sandbox\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n";

fn random_hex_token_256() -> String {
    udeler_core::vault::Vault::random_bytes::<32>()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

type BootstrapMap = Arc<RwLock<HashMap<String, (String, std::time::Instant)>>>;
type LegacyV1Cache = Arc<RwLock<Option<(PathBuf, Arc<Vec<u8>>)>>>;
type VaultIndexCache =
    Arc<RwLock<HashMap<PathBuf, Option<Arc<udeler_downloader::downloader::VaultV2Index>>>>>;

struct MediaServerContext {
    port: u16,
    sessions: Arc<RwLock<HashMap<String, PlayerMediaSession>>>,
    bootstrap_codes: BootstrapMap,
    v1_cache: LegacyV1Cache,
    v2_index_cache: VaultIndexCache,
    expected_token: String,
    on_progress: ProgressCallback,
}

#[derive(Clone)]
pub struct LocalMediaServer {
    port: u16,
    sessions: Arc<RwLock<HashMap<String, PlayerMediaSession>>>,
    bootstrap_codes: BootstrapMap,
    counter: Arc<AtomicU64>,
}

impl LocalMediaServer {
    pub async fn start(on_progress: ProgressCallback) -> Option<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
        let port = listener.local_addr().ok()?.port();

        // 256-bit cryptographically random session secret from OS CSPRNG (ring::rand::SystemRandom)
        let token = random_hex_token_256();

        let sessions: Arc<RwLock<HashMap<String, PlayerMediaSession>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let bootstrap_codes: BootstrapMap = Arc::new(RwLock::new(HashMap::new()));
        let v1_cache: LegacyV1Cache = Arc::new(RwLock::new(None));
        let v2_index_cache: VaultIndexCache = Arc::new(RwLock::new(HashMap::new()));
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_MEDIA_CONNECTIONS));
        let ctx = Arc::new(MediaServerContext {
            port,
            sessions: sessions.clone(),
            bootstrap_codes: bootstrap_codes.clone(),
            v1_cache,
            v2_index_cache,
            expected_token: token,
            on_progress,
        });

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let ctx_conn = ctx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = handle_connection(stream, ctx_conn).await;
                });
            }
        });

        Some(Self {
            port,
            sessions,
            bootstrap_codes,
            counter: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Registers a lecture file (plain or `.udeler` Vault) and returns a single-use bootstrap
    /// player URL. The first load exchanges the one-time code for an `HttpOnly` session cookie
    /// and immediately invalidates the code so it cannot be reused from process arguments (`ps`).
    pub async fn register_session(&self, session: PlayerMediaSession) -> String {
        let id = format!("s{}", self.counter.fetch_add(1, Ordering::Relaxed));
        let one_time_code = random_hex_token_256();
        self.sessions.write().await.insert(id.clone(), session);
        self.bootstrap_codes.write().await.insert(
            id.clone(),
            (one_time_code.clone(), std::time::Instant::now()),
        );
        format!(
            "http://127.0.0.1:{}/watch/{}?code={}",
            self.port, id, one_time_code
        )
    }

    /// Opens the player URL in a sleek frameless Chromium `--app=` window when available,
    /// falling back cleanly to the OS default browser.
    pub fn launch_player_window(url: &str) {
        if let Some(browser) = udeler_auth_webview::login::AuthService::find_chromium_binary() {
            let launched = std::process::Command::new(browser)
                .arg(format!("--app={}", url))
                .arg("--window-size=1180,720")
                .spawn()
                .is_ok();
            if launched {
                return;
            }
        }
        let _ = open::that(url);
    }
}

/// Discovers matching `.vtt` or `.vtt.udeler` subtitle files in the same directory as `video_path`.
pub fn find_matching_subtitles(video_path: &Path) -> Vec<SubtitleTrack> {
    let mut tracks = Vec::new();
    let Some(dir) = video_path.parent() else {
        return tracks;
    };
    let raw_name = video_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let stripped = raw_name.strip_suffix(".udeler").unwrap_or(&raw_name);
    let stem = Path::new(stripped)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if stem.is_empty() {
        return tracks;
    }

    let prefix = format!("{}_", stem);
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            let (is_enc, logical) = if let Some(s) = fname.strip_suffix(".udeler") {
                (true, s)
            } else {
                (false, fname.as_str())
            };
            if logical.ends_with(".vtt") && logical.starts_with(&prefix) {
                let locale = logical
                    .strip_prefix(&prefix)
                    .and_then(|s| s.strip_suffix(".vtt"))
                    .unwrap_or("CC")
                    .to_string();
                tracks.push(SubtitleTrack {
                    label: locale,
                    path: p,
                    is_encrypted: is_enc,
                });
            }
        }
    }
    tracks.sort_by(|a, b| a.label.cmp(&b.label));
    tracks
}

/// Parses an HTTP `Range: bytes=start-end` header against `total_len`.
pub fn parse_byte_range(header: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.is_empty() {
        total_len - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total_len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn content_type_for_path(path: &Path) -> &'static str {
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let logical = fname.strip_suffix(".udeler").unwrap_or(&fname);
    if logical.ends_with(".mp4") || logical.ends_with(".m4v") {
        "video/mp4"
    } else if logical.ends_with(".webm") {
        "video/webm"
    } else if logical.ends_with(".mov") {
        "video/quicktime"
    } else if logical.ends_with(".ts") {
        "video/mp2t"
    } else if logical.ends_with(".vtt") {
        "text/vtt; charset=utf-8"
    } else if logical.ends_with(".html") || logical.ends_with(".htm") {
        // Never serve untrusted instructor HTML as active text/html on our local origin
        "text/plain; charset=utf-8"
    } else if logical.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}

fn decrypt_vault_to_vec(path: &Path) -> std::io::Result<Vec<u8>> {
    udeler_downloader::downloader::decrypt_vault_to_bytes(path).map_err(std::io::Error::other)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_player_html(session_id: &str, session: &PlayerMediaSession) -> String {
    let media_url = format!("/media/{}", session_id);
    let progress_url = "/api/progress".to_string();

    let mut tracks_html = String::new();
    for (i, sub) in session.subtitles.iter().enumerate() {
        let default_attr = if i == 0 { " default" } else { "" };
        tracks_html.push_str(&format!(
            "<track kind=\"subtitles\" label=\"{}\" src=\"/sub/{}/{}\"{}>\n",
            html_escape(&sub.label),
            session_id,
            i,
            default_attr
        ));
    }

    let vault_badge = if session.is_encrypted {
        "<span class=\"pill pill-vault\"><svg width=\"12\" height=\"12\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><rect x=\"3\" y=\"11\" width=\"18\" height=\"11\" rx=\"2\"/><path d=\"M7 11V7a5 5 0 0110 0v4\"/></svg> AES-256 Vault</span>"
    } else {
        ""
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>{title} — Udeler Reborn</title>
<style>
  :root {{
    --accent: {accent};
    --accent-soft: {accent}44;
    --glass: rgba(12, 14, 22, 0.72);
    --glass-border: rgba(255, 255, 255, 0.12);
    --fg: #f8fafc;
    --muted: #94a3b8;
  }}
  * {{ box-sizing: border-box; user-select: none; }}
  html, body {{ margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden; background: #05060a; color: var(--fg); font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
  #stage {{ position: relative; width: 100vw; height: 100vh; display: flex; align-items: center; justify-content: center; background: #000; }}
  #stage.idle {{ cursor: none; }}
  video {{ width: 100%; height: 100%; object-fit: contain; outline: none; background: #000; }}
  video::cue {{
    background: rgba(8, 10, 16, 0.82);
    color: #ffffff;
    font-family: Inter, system-ui, sans-serif;
    font-size: 1.05em;
    font-weight: 600;
    line-height: 1.4;
    text-shadow: 0 2px 6px rgba(0, 0, 0, 0.9);
  }}
  .chrome {{ position: absolute; left: 0; right: 0; z-index: 20; transition: opacity 220ms ease, transform 220ms ease; }}
  #stage.idle .chrome {{ opacity: 0; pointer-events: none; }}
  #stage.idle .top-bar {{ transform: translateY(-10px); }}
  #stage.idle .bottom-dock {{ transform: translateY(10px); }}

  .top-bar {{
    top: 0; padding: 18px 24px 36px;
    background: linear-gradient(180deg, rgba(5,6,10,0.88) 0%, rgba(5,6,10,0.45) 60%, transparent 100%);
    display: flex; align-items: center; justify-content: space-between; gap: 16px;
  }}
  .title-wrap {{ min-width: 0; }}
  .course-kicker {{ font-size: 11px; font-weight: 800; letter-spacing: 0.7px; text-transform: uppercase; color: var(--accent); margin-bottom: 3px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  .lesson-title {{ font-size: 16px; font-weight: 800; color: #fff; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; text-shadow: 0 2px 10px rgba(0,0,0,0.6); }}
  .top-pills {{ display: flex; align-items: center; gap: 8px; flex-shrink: 0; }}
  .pill {{ display: inline-flex; align-items: center; gap: 6px; padding: 5px 11px; border-radius: 999px; font-size: 11px; font-weight: 700; backdrop-filter: blur(12px); border: 1px solid var(--glass-border); background: var(--glass); color: #e2e8f0; }}
  .pill-vault {{ color: #34d399; border-color: rgba(16,185,129,0.4); background: rgba(16,185,129,0.16); }}
  .pill-sync {{ color: #cbd5e1; }}

  .center-flash {{
    position: absolute; top: 50%; left: 50%; transform: translate(-50%, -50%) scale(0.85);
    width: 76px; height: 76px; border-radius: 50%;
    background: rgba(12, 14, 22, 0.72); border: 1px solid rgba(255,255,255,0.18);
    backdrop-filter: blur(14px); display: flex; align-items: center; justify-content: center;
    opacity: 0; pointer-events: none; z-index: 15; transition: opacity 240ms ease, transform 240ms ease;
    color: #fff; font-size: 14px; font-weight: 800;
  }}
  .center-flash.show {{ opacity: 1; transform: translate(-50%, -50%) scale(1.04); }}

  .bottom-dock {{
    bottom: 0; padding: 40px 22px 18px;
    background: linear-gradient(0deg, rgba(5,6,10,0.92) 0%, rgba(5,6,10,0.55) 65%, transparent 100%);
  }}
  .dock-inner {{
    max-width: 1320px; margin: 0 auto;
    background: var(--glass); backdrop-filter: blur(18px);
    border: 1px solid var(--glass-border); border-radius: 16px;
    padding: 10px 14px 10px; box-shadow: 0 18px 44px rgba(0,0,0,0.55);
  }}

  .seek-wrap {{ position: relative; height: 22px; display: flex; align-items: center; cursor: pointer; margin-bottom: 6px; }}
  .seek-rail {{ position: relative; width: 100%; height: 5px; border-radius: 999px; background: rgba(255,255,255,0.18); transition: height 120ms ease; }}
  .seek-wrap:hover .seek-rail {{ height: 7px; }}
  .seek-buffered {{ position: absolute; left: 0; top: 0; bottom: 0; width: 0%; border-radius: 999px; background: rgba(255,255,255,0.32); }}
  .seek-played {{ position: absolute; left: 0; top: 0; bottom: 0; width: 0%; border-radius: 999px; background: var(--accent); box-shadow: 0 0 12px var(--accent-soft); }}
  .seek-thumb {{
    position: absolute; top: 50%; left: 0%; width: 14px; height: 14px; border-radius: 50%;
    background: #fff; border: 2.5px solid var(--accent); transform: translate(-50%, -50%) scale(0);
    transition: transform 120ms ease; box-shadow: 0 0 10px rgba(0,0,0,0.6);
  }}
  .seek-wrap:hover .seek-thumb, .seek-wrap.dragging .seek-thumb {{ transform: translate(-50%, -50%) scale(1); }}
  .seek-tip {{
    position: absolute; bottom: 24px; transform: translateX(-50%);
    padding: 3px 8px; border-radius: 6px; background: rgba(10,12,18,0.94);
    border: 1px solid var(--glass-border); font-size: 11px; font-weight: 700; color: #fff;
    pointer-events: none; opacity: 0; transition: opacity 100ms ease;
  }}
  .seek-wrap:hover .seek-tip {{ opacity: 1; }}

  .ctrl-row {{ display: flex; align-items: center; justify-content: space-between; gap: 10px; }}
  .ctrl-group {{ display: flex; align-items: center; gap: 4px; position: relative; }}
  .icon-btn {{
    height: 36px; min-width: 36px; padding: 0 8px; border-radius: 10px; border: 0;
    background: transparent; color: #f1f5f9; cursor: pointer;
    display: inline-flex; align-items: center; justify-content: center; gap: 5px;
    font-size: 12px; font-weight: 700; transition: background 140ms ease, color 140ms ease;
  }}
  .icon-btn:hover {{ background: rgba(255,255,255,0.12); color: #fff; }}
  .icon-btn.active {{ color: var(--accent); background: rgba(255,255,255,0.08); }}
  .play-btn {{ background: var(--accent); color: #fff; width: 38px; border-radius: 11px; box-shadow: 0 4px 14px var(--accent-soft); }}
  .play-btn:hover {{ background: var(--accent); filter: brightness(1.12); }}
  .time-label {{ font-size: 12px; font-weight: 700; color: #e2e8f0; font-variant-numeric: tabular-nums; padding: 0 8px; }}
  .time-label span {{ color: var(--muted); font-weight: 600; }}

  .vol-slider {{ width: 76px; accent-color: var(--accent); cursor: pointer; height: 4px; }}

  .menu-pop {{
    position: absolute; bottom: 46px; right: 0; min-width: 150px;
    background: rgba(14, 16, 26, 0.96); backdrop-filter: blur(18px);
    border: 1px solid var(--glass-border); border-radius: 12px; padding: 6px;
    box-shadow: 0 14px 36px rgba(0,0,0,0.6); display: none; flex-direction: column; gap: 2px;
  }}
  .menu-pop.open {{ display: flex; }}
  .menu-item {{
    padding: 7px 11px; border-radius: 8px; border: 0; background: transparent;
    color: #e2e8f0; font-size: 12px; font-weight: 600; text-align: left; cursor: pointer;
    display: flex; align-items: center; justify-content: space-between;
  }}
  .menu-item:hover {{ background: rgba(255,255,255,0.1); }}
  .menu-item.sel {{ background: var(--accent); color: #fff; font-weight: 700; }}
</style>
</head>
<body>
<div id="stage">
  <video id="v" autoplay preload="metadata" playsinline src="{media_url}">
    {tracks_html}
  </video>

  <div class="chrome top-bar">
    <div class="title-wrap">
      <div class="course-kicker">{course}</div>
      <div class="lesson-title">{title}</div>
    </div>
    <div class="top-pills">
      {vault_badge}
      <span id="status" class="pill pill-sync">Resume ready</span>
    </div>
  </div>

  <div id="flash" class="center-flash"></div>

  <div class="chrome bottom-dock">
    <div class="dock-inner">
      <div id="seekWrap" class="seek-wrap">
        <div class="seek-rail">
          <div id="seekBuf" class="seek-buffered"></div>
          <div id="seekPlayed" class="seek-played"></div>
          <div id="seekThumb" class="seek-thumb"></div>
        </div>
        <div id="seekTip" class="seek-tip">0:00</div>
      </div>

      <div class="ctrl-row">
        <div class="ctrl-group">
          <button id="btnPlay" class="icon-btn play-btn" title="Play / Pause (Space)"></button>
          <button id="btnBack" class="icon-btn" title="Rewind 10s (J)">-10s</button>
          <button id="btnFwd" class="icon-btn" title="Forward 10s (L)">+10s</button>
          <button id="btnMute" class="icon-btn" title="Mute (M)"></button>
          <input id="volSlider" class="vol-slider" type="range" min="0" max="1" step="0.02" value="1" title="Volume" />
          <div id="timeLabel" class="time-label">0:00 <span>/ 0:00</span></div>
        </div>

        <div class="ctrl-group">
          <button id="btnCC" class="icon-btn" title="Subtitles (C)" style="display:none;">CC</button>
          <div id="ccMenu" class="menu-pop"></div>

          <button id="btnSpeed" class="icon-btn" title="Playback Speed">1.0x</button>
          <div id="speedMenu" class="menu-pop"></div>

          <button id="btnPip" class="icon-btn" title="Picture-in-Picture">
            <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="4" width="20" height="16" rx="2"/><rect x="12" y="11" width="7" height="6" rx="1" fill="currentColor" stroke="none"/></svg>
          </button>
          <button id="btnFs" class="icon-btn" title="Fullscreen (F)">
            <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M8 3H5a2 2 0 00-2 2v3m18 0V5a2 2 0 00-2-2h-3m0 18h3a2 2 0 002-2v-3M3 16v3a2 2 0 002 2h3"/></svg>
          </button>
        </div>
      </div>
    </div>
  </div>
</div>

<script>
  const stage = document.getElementById('stage');
  const v = document.getElementById('v');
  const flash = document.getElementById('flash');
  const statusEl = document.getElementById('status');
  const seekWrap = document.getElementById('seekWrap');
  const seekBuf = document.getElementById('seekBuf');
  const seekPlayed = document.getElementById('seekPlayed');
  const seekThumb = document.getElementById('seekThumb');
  const seekTip = document.getElementById('seekTip');
  const btnPlay = document.getElementById('btnPlay');
  const btnBack = document.getElementById('btnBack');
  const btnFwd = document.getElementById('btnFwd');
  const btnMute = document.getElementById('btnMute');
  const volSlider = document.getElementById('volSlider');
  const timeLabel = document.getElementById('timeLabel');
  const btnCC = document.getElementById('btnCC');
  const ccMenu = document.getElementById('ccMenu');
  const btnSpeed = document.getElementById('btnSpeed');
  const speedMenu = document.getElementById('speedMenu');
  const btnPip = document.getElementById('btnPip');
  const btnFs = document.getElementById('btnFs');

  const PLAY_SVG = '<svg width="17" height="17" viewBox="0 0 24 24" fill="currentColor"><path d="M8 5v14l11-7z"/></svg>';
  const PAUSE_SVG = '<svg width="17" height="17" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="5" width="4" height="14" rx="1"/><rect x="14" y="5" width="4" height="14" rx="1"/></svg>';
  const VOL_SVG = '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 010 7.07"/><path d="M19.07 4.93a10 10 0 010 14.14"/></svg>';
  const MUTE_SVG = '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><line x1="23" y1="9" x2="17" y2="15"/><line x1="17" y1="9" x2="23" y2="15"/></svg>';

  const lectureId = {lecture_id};
  const startSecs = {start_secs};
  const progressUrl = "{progress_url}";
  // Strip single-use bootstrap query parameter from browser address bar & history
  if (window.location.search && window.history && window.history.replaceState) {{
    window.history.replaceState(null, '', window.location.pathname);
  }}
  let lastSent = -1;
  let idleTimer = null;
  let flashTimer = null;
  let dragging = false;

  function fmt(s) {{
    if (!isFinite(s) || s < 0) return '0:00';
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const sec = Math.floor(s % 60);
    return h > 0 ? h + ':' + String(m).padStart(2, '0') + ':' + String(sec).padStart(2, '0') : m + ':' + String(sec).padStart(2, '0');
  }}

  function showFlash(html) {{
    flash.innerHTML = html;
    flash.classList.add('show');
    clearTimeout(flashTimer);
    flashTimer = setTimeout(() => flash.classList.remove('show'), 450);
  }}

  function wakeChrome() {{
    stage.classList.remove('idle');
    clearTimeout(idleTimer);
    if (!v.paused && !ccMenu.classList.contains('open') && !speedMenu.classList.contains('open')) {{
      idleTimer = setTimeout(() => stage.classList.add('idle'), 2600);
    }}
  }}
  ['mousemove', 'mousedown', 'keydown', 'touchstart'].forEach((ev) => stage.addEventListener(ev, wakeChrome));

  function updateIcons() {{
    btnPlay.innerHTML = v.paused ? PLAY_SVG : PAUSE_SVG;
    btnMute.innerHTML = (v.muted || v.volume === 0) ? MUTE_SVG : VOL_SVG;
    if (v.paused) stage.classList.remove('idle');
  }}
  updateIcons();

  function updateProgressUI() {{
    const dur = v.duration || 0;
    const cur = v.currentTime || 0;
    const pct = dur > 0 ? Math.min(100, (cur / dur) * 100) : 0;
    seekPlayed.style.width = pct + '%';
    seekThumb.style.left = pct + '%';
    timeLabel.innerHTML = fmt(cur) + ' <span>/ ' + fmt(dur) + '</span>';
    if (v.buffered && v.buffered.length > 0 && dur > 0) {{
      const bufEnd = v.buffered.end(v.buffered.length - 1);
      seekBuf.style.width = Math.min(100, (bufEnd / dur) * 100) + '%';
    }}
  }}

  function seekToClientX(clientX) {{
    const rect = seekWrap.getBoundingClientRect();
    const frac = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    if (v.duration && isFinite(v.duration)) {{
      v.currentTime = frac * v.duration;
      updateProgressUI();
    }}
  }}

  seekWrap.addEventListener('pointerdown', (e) => {{
    dragging = true;
    seekWrap.classList.add('dragging');
    seekWrap.setPointerCapture(e.pointerId);
    seekToClientX(e.clientX);
  }});
  seekWrap.addEventListener('pointermove', (e) => {{
    const rect = seekWrap.getBoundingClientRect();
    const frac = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    seekTip.style.left = (frac * 100) + '%';
    seekTip.textContent = fmt(frac * (v.duration || 0));
    if (dragging) seekToClientX(e.clientX);
  }});
  seekWrap.addEventListener('pointerup', () => {{
    dragging = false;
    seekWrap.classList.remove('dragging');
    sendProgress(true);
  }});

  function togglePlay() {{
    if (v.paused) {{ v.play(); showFlash(PLAY_SVG); }}
    else {{ v.pause(); showFlash(PAUSE_SVG); }}
  }}
  btnPlay.addEventListener('click', togglePlay);
  v.addEventListener('click', () => {{ closeMenus(); togglePlay(); }});
  v.addEventListener('dblclick', toggleFs);
  btnBack.addEventListener('click', () => {{ v.currentTime = Math.max(0, v.currentTime - 10); showFlash('-10s'); }});
  btnFwd.addEventListener('click', () => {{ v.currentTime = Math.min(v.duration || 0, v.currentTime + 10); showFlash('+10s'); }});
  btnMute.addEventListener('click', () => {{ v.muted = !v.muted; updateIcons(); }});
  volSlider.addEventListener('input', () => {{ v.volume = parseFloat(volSlider.value); v.muted = v.volume === 0; updateIcons(); }});

  function closeMenus() {{ ccMenu.classList.remove('open'); speedMenu.classList.remove('open'); }}

  // Playback speeds
  const speeds = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5];
  function buildSpeedMenu() {{
    speedMenu.innerHTML = '';
    speeds.forEach((sp) => {{
      const b = document.createElement('button');
      b.className = 'menu-item' + (Math.abs(v.playbackRate - sp) < 0.01 ? ' sel' : '');
      b.textContent = sp.toFixed(sp % 1 === 0 ? 1 : 2).replace(/\.00$/, '.0') + 'x';
      b.onclick = () => {{ v.playbackRate = sp; btnSpeed.textContent = b.textContent; buildSpeedMenu(); closeMenus(); }};
      speedMenu.appendChild(b);
    }});
  }}
  buildSpeedMenu();
  btnSpeed.addEventListener('click', (e) => {{ e.stopPropagation(); const o = speedMenu.classList.contains('open'); closeMenus(); if (!o) speedMenu.classList.add('open'); }});

  // Subtitles menu
  function buildCCMenu() {{
    const tracks = Array.from(v.textTracks || []);
    if (tracks.length === 0) return;
    btnCC.style.display = 'inline-flex';
    const anyOn = tracks.some((t) => t.mode === 'showing');
    btnCC.classList.toggle('active', anyOn);
    ccMenu.innerHTML = '';

    const offBtn = document.createElement('button');
    offBtn.className = 'menu-item' + (!anyOn ? ' sel' : '');
    offBtn.textContent = 'Off';
    offBtn.onclick = () => {{ tracks.forEach((t) => t.mode = 'disabled'); buildCCMenu(); closeMenus(); }};
    ccMenu.appendChild(offBtn);

    tracks.forEach((t, idx) => {{
      const b = document.createElement('button');
      b.className = 'menu-item' + (t.mode === 'showing' ? ' sel' : '');
      b.textContent = t.label || ('Track ' + (idx + 1));
      b.onclick = () => {{
        tracks.forEach((x, j) => x.mode = j === idx ? 'showing' : 'disabled');
        buildCCMenu();
        closeMenus();
      }};
      ccMenu.appendChild(b);
    }});
  }}
  btnCC.addEventListener('click', (e) => {{ e.stopPropagation(); const o = ccMenu.classList.contains('open'); closeMenus(); if (!o) ccMenu.classList.add('open'); }});

  btnPip.addEventListener('click', async () => {{
    try {{
      if (document.pictureInPictureElement) await document.exitPictureInPicture();
      else if (document.pictureInPictureEnabled) await v.requestPictureInPicture();
    }} catch (_) {{}}
  }});

  function toggleFs() {{
    if (document.fullscreenElement) document.exitFullscreen();
    else stage.requestFullscreen().catch(() => {{}});
  }}
  btnFs.addEventListener('click', toggleFs);
  document.addEventListener('click', (e) => {{ if (!e.target.closest('.ctrl-group')) closeMenus(); }});

  function sendProgress(force) {{
    if (!v.duration || !isFinite(v.duration)) return;
    const pos = Math.floor(v.currentTime || 0);
    const dur = Math.floor(v.duration || 0);
    if (!force && Math.abs(pos - lastSent) < 3) return;
    lastSent = pos;
    const body = JSON.stringify({{ lecture_id: lectureId, position_secs: pos, duration_secs: dur }});
    if (navigator.sendBeacon) {{
      navigator.sendBeacon(progressUrl, new Blob([body], {{ type: 'application/json' }}));
    }} else {{
      fetch(progressUrl, {{ method: 'POST', credentials: 'same-origin', headers: {{ 'Content-Type': 'application/json' }}, body }}).catch(() => {{}});
    }}
    statusEl.textContent = 'Synced ' + fmt(pos);
  }}

  v.addEventListener('loadedmetadata', () => {{
    buildCCMenu();
    if (startSecs > 3 && v.duration && startSecs < v.duration - 5) {{
      v.currentTime = startSecs;
      statusEl.textContent = 'Resumed at ' + fmt(startSecs);
    }}
    updateProgressUI();
  }});
  v.addEventListener('play', () => {{ updateIcons(); wakeChrome(); }});
  v.addEventListener('pause', () => {{ updateIcons(); sendProgress(true); }});
  v.addEventListener('ended', () => {{ updateIcons(); sendProgress(true); }});
  v.addEventListener('timeupdate', () => {{ updateProgressUI(); sendProgress(false); }});
  v.addEventListener('progress', updateProgressUI);
  window.addEventListener('beforeunload', () => sendProgress(true));

  document.addEventListener('keydown', (e) => {{
    if (e.code === 'Space' || e.key === 'k') {{ e.preventDefault(); togglePlay(); }}
    else if (e.key === 'j') {{ v.currentTime = Math.max(0, v.currentTime - 10); showFlash('-10s'); }}
    else if (e.key === 'l') {{ v.currentTime = Math.min(v.duration || 0, v.currentTime + 10); showFlash('+10s'); }}
    else if (e.key === 'ArrowLeft') {{ v.currentTime = Math.max(0, v.currentTime - 5); showFlash('-5s'); }}
    else if (e.key === 'ArrowRight') {{ v.currentTime = Math.min(v.duration || 0, v.currentTime + 5); showFlash('+5s'); }}
    else if (e.key === 'm') {{ v.muted = !v.muted; updateIcons(); }}
    else if (e.key === 'f') {{ toggleFs(); }}
    else if (e.key === 'c') {{
      const tracks = Array.from(v.textTracks || []);
      if (tracks.length > 0) {{
        const on = tracks.some((t) => t.mode === 'showing');
        tracks.forEach((t, idx) => t.mode = (!on && idx === 0) ? 'showing' : 'disabled');
        buildCCMenu();
      }}
    }}
  }});
</script>
</body>
</html>"#,
        title = html_escape(&session.title),
        course = html_escape(&session.course_title),
        accent = session.accent_hex,
        vault_badge = vault_badge,
        media_url = media_url,
        tracks_html = tracks_html,
        lecture_id = session.lecture_id,
        start_secs = session.start_secs,
        progress_url = progress_url,
    )
}

fn decode_html_entities(s: &str) -> String {
    let mut out = s
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&rsquo;", "’")
        .replace("&lsquo;", "‘")
        .replace("&rdquo;", "”")
        .replace("&ldquo;", "“");
    // Decode numeric decimal entities like &#160; or &#8217;
    while let Some(pos) = out.find("&#") {
        let rest = &out[pos + 2..];
        let Some(semi) = rest.find(';') else {
            break;
        };
        let num_str = &rest[..semi];
        let ch_opt = if let Some(hex) = num_str
            .strip_prefix('x')
            .or_else(|| num_str.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
        } else {
            num_str.parse::<u32>().ok().and_then(char::from_u32)
        };
        if let Some(ch) = ch_opt {
            out.replace_range(pos..pos + 2 + semi + 1, &ch.to_string());
        } else {
            break;
        }
    }
    out
}

/// Converts a downloaded Udemy HTML article/quiz (or plain Markdown/text) into clean readable
/// text for the native in-app Slint reader, and extracts any external URL if it's a legacy
/// quiz redirect stub (`<meta http-equiv="refresh" ... url=...>`).
pub fn html_to_readable_text(raw: &str) -> (String, Option<String>) {
    // Detect legacy v3/early-v4 quiz redirect stubs so we NEVER silently open Udemy
    let lower = raw.to_lowercase();
    if lower.contains("http-equiv=\"refresh\"") || lower.contains("http-equiv='refresh'") {
        let mut found_url: Option<String> = None;
        if let Some(idx) = lower.find("url=") {
            let after = &raw[idx + 4..];
            let url_end = after.find(['"', '\'', '>', ' ']).unwrap_or(after.len());
            let u = after[..url_end].trim();
            if u.starts_with("http://") || u.starts_with("https://") {
                found_url = Some(u.to_string());
            }
        }
        let msg = "This quiz was saved with an older version as an online Udemy shortcut.\n\nRe-download this quiz lecture in Udeler Reborn v4 to fetch its actual questions & answers for full offline reading right inside the app, or click 'Open Link' above to take it on Udemy.";
        return (msg.to_string(), found_url);
    }

    // If it doesn't look like HTML, return plain text directly
    if !lower.contains("<html")
        && !lower.contains("<p")
        && !lower.contains("<div")
        && !lower.contains("<h1")
        && !lower.contains("<h2")
        && !lower.contains("<br")
    {
        return (raw.trim().to_string(), None);
    }

    // Strip <head>...</head>, <style>...</style>, and <script>...</script> blocks completely
    let mut cleaned = raw.to_string();
    for tag in ["head", "style", "script"] {
        loop {
            let l = cleaned.to_lowercase();
            let open_pat = format!("<{}", tag);
            let close_pat = format!("</{}>", tag);
            let Some(start) = l.find(&open_pat) else {
                break;
            };
            if let Some(rel_end) = l[start..].find(&close_pat) {
                cleaned.replace_range(start..start + rel_end + close_pat.len(), "");
            } else {
                break;
            }
        }
    }

    // Convert structural HTML tags into crisp readable formatting before stripping tags
    let mut out = String::with_capacity(cleaned.len());
    let bytes = cleaned.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel_gt) = cleaned[i..].find('>') {
                let tag_inner = cleaned[i + 1..i + rel_gt].trim().to_lowercase();
                let tag_name = tag_inner
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                let is_closing = tag_inner.starts_with('/');

                match tag_name {
                    "br" => out.push('\n'),
                    "hr" => out.push_str("\n────────────────────────────────────────\n"),
                    "p" | "div" | "section" | "article" | "blockquote" | "pre" => {
                        if is_closing {
                            out.push_str("\n\n");
                        } else if tag_name == "pre" {
                            out.push('\n');
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" => {
                        if !is_closing {
                            out.push_str("\n\n");
                        } else {
                            out.push('\n');
                        }
                    }
                    "li" if !is_closing => out.push_str("\n  • "),
                    _ => {}
                }
                i += rel_gt + 1;
                continue;
            }
        }
        let ch = cleaned[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    let decoded = decode_html_entities(&out);
    // Normalize whitespace & collapse 3+ blank lines to 2
    let mut lines: Vec<String> = Vec::new();
    let mut empty_run = 0usize;
    for raw_line in decoded.lines() {
        let trimmed = raw_line.trim_end();
        if trimmed.trim().is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            empty_run = 0;
            lines.push(trimmed.to_string());
        }
    }
    let final_text = lines.join("\n").trim().to_string();
    (final_text, None)
}

#[derive(Clone, Debug)]
pub struct OfflineQuizOption {
    pub label: String,
    pub text: String,
    pub is_correct: bool,
    pub feedback: String,
}

#[derive(Clone, Debug)]
pub struct OfflineQuizQuestion {
    pub prompt: String,
    pub multi_select: bool,
    pub options: Vec<OfflineQuizOption>,
    pub explanation: String,
}

#[derive(Clone, Debug)]
pub struct OfflineQuiz {
    pub title: String,
    pub udemy_url: Option<String>,
    pub questions: Vec<OfflineQuizQuestion>,
}

/// Fast O(1) sniff on the first ~1–2 KB of an HTML file to classify it as a Quiz
/// vs an Article in the Offline Library without parsing the entire document.
pub fn is_quiz_html_head(sample: &str) -> bool {
    let lower = sample.to_lowercase();
    lower.contains("name=\"udeler-type\" content=\"quiz\"")
        || lower.contains("id=\"udeler-quiz-data\"")
        || lower.contains("/learn/quiz/")
        || lower.contains("<h2>question 1</h2>")
}

fn clean_inline_html(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    if raw.contains('<') {
        let wrapped = format!("<div>{}</div>", raw);
        html_to_readable_text(&wrapped).0
    } else {
        decode_html_entities(raw.trim())
    }
}

fn extract_tag_text(raw: &str, open_tag: &str, close_tag: &str) -> Option<String> {
    let lower = raw.to_lowercase();
    let start = lower.find(&open_tag.to_lowercase())?;
    let after_open = start + open_tag.len();
    let end = lower[after_open..].find(&close_tag.to_lowercase())?;
    Some(raw[after_open..after_open + end].to_string())
}

/// Parses an offline Udeler quiz HTML document (either v1 embedded JSON or legacy
/// `<h2>Question N</h2>` / redirect-stub HTML) into a structured interactive `OfflineQuiz`.
/// Returns `None` if the HTML is a regular Article rather than a Quiz.
pub fn parse_offline_quiz_html(raw: &str) -> Option<OfflineQuiz> {
    // 1. Structured JSON payload embedded by Udeler v4 quiz downloader
    let marker = "id=\"udeler-quiz-data\">";
    if let Some(m_pos) = raw.find(marker) {
        let after = &raw[m_pos + marker.len()..];
        if let Some(end_pos) = after.find("</script>") {
            let json_str = after[..end_pos].replace("<\\/", "</");
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_str) {
                let title = val
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(decode_html_entities)
                    .unwrap_or_else(|| "Quiz".to_string());
                let udemy_url = val
                    .get("udemy_url")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string());

                let mut questions = Vec::new();
                if let Some(q_arr) = val.get("questions").and_then(|v| v.as_array()) {
                    for q in q_arr {
                        let prompt = clean_inline_html(
                            q.get("prompt").and_then(|v| v.as_str()).unwrap_or(""),
                        );
                        let explanation = clean_inline_html(
                            q.get("explanation").and_then(|v| v.as_str()).unwrap_or(""),
                        );
                        let mut options = Vec::new();
                        if let Some(o_arr) = q.get("options").and_then(|v| v.as_array()) {
                            for (idx, o) in o_arr.iter().enumerate() {
                                let default_label =
                                    ((b'A' + (idx as u8).min(25)) as char).to_string();
                                let label = o
                                    .get("label")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(|s| s.to_string())
                                    .unwrap_or(default_label);
                                let text = clean_inline_html(
                                    o.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                                );
                                let is_correct = o
                                    .get("is_correct")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let feedback = clean_inline_html(
                                    o.get("feedback").and_then(|v| v.as_str()).unwrap_or(""),
                                );
                                options.push(OfflineQuizOption {
                                    label,
                                    text,
                                    is_correct,
                                    feedback,
                                });
                            }
                        }
                        let correct_cnt = options.iter().filter(|o| o.is_correct).count();
                        let multi_select = q
                            .get("multi_select")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(correct_cnt > 1);
                        let is_empty_placeholder = (prompt.is_empty()
                            || prompt == "(No question text)")
                            && options.is_empty()
                            && explanation.is_empty();
                        if !is_empty_placeholder {
                            questions.push(OfflineQuizQuestion {
                                prompt,
                                multi_select,
                                options,
                                explanation,
                            });
                        }
                    }
                }

                return Some(OfflineQuiz {
                    title,
                    udemy_url,
                    questions,
                });
            }
        }
    }

    // 2. Legacy Udeler offline quiz HTML (`<h2>Question 1</h2>` ... `<ol type="A"><li>...</li></ol>`)
    if raw.contains("<h2>Question 1</h2>") {
        let title = extract_tag_text(raw, "<h1>", "</h1>")
            .or_else(|| extract_tag_text(raw, "<title>", "</title>"))
            .map(|t| clean_inline_html(&t))
            .unwrap_or_else(|| "Quiz".to_string());

        let mut questions = Vec::new();
        let mut cursor = 0usize;
        while let Some(rel_h2) = raw[cursor..].find("<h2>Question ") {
            let block_start = cursor + rel_h2;
            let Some(rel_close_h2) = raw[block_start..].find("</h2>") else {
                break;
            };
            let content_start = block_start + rel_close_h2 + 5;
            let content_end = raw[content_start..]
                .find("<h2>Question ")
                .map(|r| content_start + r)
                .unwrap_or(raw.len());
            let block = &raw[content_start..content_end];
            cursor = content_end;

            let prompt_html = block.find("<ol").map(|pos| &block[..pos]).unwrap_or(block);
            let prompt = clean_inline_html(prompt_html);

            let mut options = Vec::new();
            let mut li_cursor = 0usize;
            while let Some(rel_li) = block[li_cursor..].find("<li>") {
                let li_start = li_cursor + rel_li + 4;
                let Some(rel_end) = block[li_start..].find("</li>") else {
                    break;
                };
                let li_inner = &block[li_start..li_start + rel_end];
                li_cursor = li_start + rel_end + 5;

                let is_correct = li_inner.contains("[Correct]");
                let stripped = li_inner
                    .replace("<strong>[Correct]</strong>", "")
                    .replace("[Correct]", "");
                let label = ((b'A' + (options.len() as u8).min(25)) as char).to_string();
                options.push(OfflineQuizOption {
                    label,
                    text: clean_inline_html(&stripped),
                    is_correct,
                    feedback: String::new(),
                });
            }

            let explanation = extract_tag_text(block, "<p><strong>Explanation:</strong>", "</p>")
                .or_else(|| extract_tag_text(block, "<p><strong>Notes:</strong>", "</p>"))
                .map(|e| clean_inline_html(&e))
                .unwrap_or_default();

            let correct_cnt = options.iter().filter(|o| o.is_correct).count();
            let is_empty_placeholder =
                (prompt.is_empty() || prompt == "(No question text)") && options.is_empty();
            if !is_empty_placeholder {
                questions.push(OfflineQuizQuestion {
                    prompt,
                    multi_select: correct_cnt > 1,
                    options,
                    explanation,
                });
            }
        }

        return Some(OfflineQuiz {
            title,
            udemy_url: None,
            questions,
        });
    }

    // 3. Legacy Udemy quiz redirect stub or non-API quiz notice
    let lower = raw.to_lowercase();
    if lower.contains("/learn/quiz/")
        && (lower.contains("http-equiv=\"refresh\"")
            || lower.contains("does not expose offline assessment questions"))
    {
        let title = extract_tag_text(raw, "<h1>", "</h1>")
            .or_else(|| extract_tag_text(raw, "<title>", "</title>"))
            .map(|t| clean_inline_html(&t))
            .unwrap_or_else(|| "Quiz".to_string());
        let (_, stub_url) = html_to_readable_text(raw);
        let fallback_url = stub_url.or_else(|| {
            raw.find("https://").map(|start| {
                raw[start..]
                    .split(['"', '\'', '<', ' ', '\n', '\r'])
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
        });
        return Some(OfflineQuiz {
            title,
            udemy_url: fallback_url,
            questions: Vec::new(),
        });
    }

    None
}

/// Splits a coding exercise prompt into `(instructions, code_block)` whenever
/// `Starter Code` or `Evaluation Tests` sections are present so code can be
/// displayed in a dedicated monospace panel with a Copy button.
pub fn split_coding_prompt_and_code(prompt: &str) -> (String, String) {
    let markers = ["\nStarter Code\n", "\nEvaluation Tests\n"];
    let mut split_at: Option<usize> = None;
    for m in markers {
        if let Some(pos) = prompt.find(m) {
            split_at = Some(split_at.map_or(pos, |cur| cur.min(pos)));
        }
    }
    if let Some(pos) = split_at {
        let instr = prompt[..pos].trim().to_string();
        let code = prompt[pos..].trim().to_string();
        (instr, code)
    } else if prompt.starts_with("Starter Code\n") || prompt.starts_with("Evaluation Tests\n") {
        (String::new(), prompt.trim().to_string())
    } else {
        (prompt.trim().to_string(), String::new())
    }
}

/// Removes a redundant leading `"Reference Solution"` heading from coding exercise
/// explanations since the solution card already displays that title in its header.
pub fn strip_redundant_solution_heading(text: &str) -> String {
    let trimmed = text.trim();
    for prefix in [
        "Reference Solution\n\n",
        "Reference Solution\n",
        "Reference Solution:",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.trim().to_string();
        }
    }
    trimmed.to_string()
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n{}Connection: close\r\n\r\n",
        status,
        content_type,
        body.len(),
        extra_headers
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

fn cookie_has_valid_token(cookie_headers: &[String], expected_token: &str) -> bool {
    for hdr in cookie_headers {
        for part in hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == AUTH_COOKIE_NAME
                    && udeler_core::vault::constant_time_eq(
                        v.trim().as_bytes(),
                        expected_token.as_bytes(),
                    )
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_valid_loopback_host(host: &str, port: u16) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    lower == format!("127.0.0.1:{}", port) || lower == format!("localhost:{}", port)
}

async fn read_http_headers(stream: &mut TcpStream) -> std::io::Result<Option<(Vec<u8>, usize)>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let res = tokio::time::timeout(HEADER_READ_TIMEOUT, async {
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok::<Option<(Vec<u8>, usize)>, std::io::Error>(None);
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok(Some((buf, pos + 4)));
            }
            if buf.len() >= MAX_HEADER_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "HTTP headers exceeded 16 KB limit",
                ));
            }
        }
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Header read timed out",
        )),
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    ctx: Arc<MediaServerContext>,
) -> std::io::Result<()> {
    let port = ctx.port;
    let sessions = &ctx.sessions;
    let bootstrap_codes = &ctx.bootstrap_codes;
    let v1_cache = &ctx.v1_cache;
    let v2_index_cache = &ctx.v2_index_cache;
    let expected_token = ctx.expected_token.as_str();
    let on_progress = &ctx.on_progress;
    let Some((req_bytes, header_end)) = read_http_headers(&mut stream).await? else {
        return Ok(());
    };
    let header_str = String::from_utf8_lossy(&req_bytes[..header_end]);
    let mut lines = header_str.lines();
    let first_line = lines.next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");

    let mut host_header: Option<String> = None;
    let mut range_header: Option<String> = None;
    let mut content_length: usize = 0;
    let mut cookie_headers: Vec<String> = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("host") {
                host_header = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("range") {
                range_header = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("cookie") {
                cookie_headers.push(v.trim().to_string());
            }
        }
    }

    // Reject DNS-rebinding attempts with non-loopback Host headers
    if !host_header
        .as_deref()
        .is_some_and(|h| is_valid_loopback_host(h, port))
    {
        return write_simple_response(&mut stream, "403 Forbidden", "text/plain", "", b"Forbidden")
            .await;
    }

    let (path_only, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let has_valid_cookie = cookie_has_valid_token(&cookie_headers, expected_token);

    // `/watch/<sid>` accepts either an already-issued HttpOnly session cookie OR a single-use
    // 256-bit bootstrap `?code=...` which is immediately consumed and swapped for the cookie.
    if (method == "GET" || method == "HEAD") && path_only.starts_with("/watch/") {
        let sid = &path_only["/watch/".len()..];
        let mut extra_hdrs = String::from(PLAYER_CSP_HEADERS);
        let authorized = if has_valid_cookie {
            true
        } else if let Some(code) = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find_map(|(k, v)| (k == "code").then_some(v))
        {
            let mut map = bootstrap_codes.write().await;
            map.retain(|_, (_, ts)| ts.elapsed().as_secs() <= BOOTSTRAP_TTL_SECS);
            let matched = map.get(sid).is_some_and(|(expected_code, ts)| {
                ts.elapsed().as_secs() <= BOOTSTRAP_TTL_SECS
                    && udeler_core::vault::constant_time_eq(
                        code.as_bytes(),
                        expected_code.as_bytes(),
                    )
            });
            if matched {
                map.remove(sid);
                extra_hdrs.push_str(&format!(
                    "Set-Cookie: {}={}; HttpOnly; SameSite=Strict; Path=/\r\n",
                    AUTH_COOKIE_NAME, expected_token
                ));
            }
            matched
        } else {
            false
        };

        if !authorized {
            return write_simple_response(
                &mut stream,
                "403 Forbidden",
                "text/plain",
                "",
                b"Forbidden",
            )
            .await;
        }

        let sess = sessions.read().await.get(sid).cloned();
        let Some(session) = sess else {
            return write_simple_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Not Found",
            )
            .await;
        };
        let html = render_player_html(sid, &session);
        return write_simple_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &extra_hdrs,
            html.as_bytes(),
        )
        .await;
    }

    // Every media, subtitle, and progress endpoint strictly requires the HttpOnly session cookie
    if !has_valid_cookie {
        return write_simple_response(&mut stream, "403 Forbidden", "text/plain", "", b"Forbidden")
            .await;
    }

    if method == "POST" && path_only == "/api/progress" {
        let mut body = req_bytes[header_end..].to_vec();
        let target_len = content_length.min(4096);
        let _ = tokio::time::timeout(BODY_READ_TIMEOUT, async {
            while body.len() < target_len {
                let mut chunk = [0u8; 1024];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(m) => body.extend_from_slice(&chunk[..m]),
                }
            }
        })
        .await;
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
            let lid = v.get("lecture_id").and_then(|x| x.as_u64()).unwrap_or(0);
            let pos = v.get("position_secs").and_then(|x| x.as_u64()).unwrap_or(0);
            let dur = v.get("duration_secs").and_then(|x| x.as_u64()).unwrap_or(0);
            if lid > 0 {
                on_progress(lid, pos, dur);
            }
        }
        return write_simple_response(
            &mut stream,
            "200 OK",
            "application/json",
            "",
            b"{\"ok\":true}",
        )
        .await;
    }

    if method != "GET" && method != "HEAD" {
        return write_simple_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            "",
            b"Method Not Allowed",
        )
        .await;
    }

    if let Some(rest) = path_only.strip_prefix("/sub/") {
        let Some((sid, idx_s)) = rest.split_once('/') else {
            return write_simple_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Not Found",
            )
            .await;
        };
        let idx: usize = idx_s.parse().unwrap_or(usize::MAX);
        let track = sessions
            .read()
            .await
            .get(sid)
            .and_then(|s| s.subtitles.get(idx).cloned());
        let Some(track) = track else {
            return write_simple_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Not Found",
            )
            .await;
        };
        let path_clone = track.path.clone();
        let is_enc = track.is_encrypted;
        let bytes = tokio::task::spawn_blocking(move || {
            if is_enc {
                decrypt_vault_to_vec(&path_clone)
            } else {
                std::fs::read(&path_clone)
            }
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))?;
        return write_simple_response(
            &mut stream,
            "200 OK",
            "text/vtt; charset=utf-8",
            MEDIA_SECURITY_HEADERS,
            &bytes,
        )
        .await;
    }

    if let Some(sid) = path_only.strip_prefix("/media/") {
        let sess = sessions.read().await.get(sid).cloned();
        let Some(session) = sess else {
            return write_simple_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                "",
                b"Not Found",
            )
            .await;
        };
        let mime = content_type_for_path(&session.file_path);

        if session.is_encrypted {
            // O(1) range-seeking V2/V3 Vault streaming: cache the frame index per path and reuse
            // Vault::shared() so Range seeks never re-index the file or re-derive keys.
            let cached_idx = v2_index_cache.read().await.get(&session.file_path).cloned();
            let v2_index = match cached_idx {
                Some(entry) => entry,
                None => {
                    let p_idx = session.file_path.clone();
                    let computed = tokio::task::spawn_blocking(move || {
                        udeler_downloader::downloader::index_vault_v2(&p_idx)
                            .map_err(std::io::Error::other)
                    })
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e)))?
                    .map(Arc::new);
                    let mut guard = v2_index_cache.write().await;
                    if guard.len() >= 16 {
                        guard.clear();
                    }
                    guard.insert(session.file_path.clone(), computed.clone());
                    computed
                }
            };

            if let Some(index) = v2_index {
                let total_len = index.total_plain_len;
                const MAX_RANGE_WINDOW: u64 = 4 * 1024 * 1024;
                let (start, end, is_partial) = match range_header
                    .as_deref()
                    .and_then(|r| parse_byte_range(r, total_len))
                {
                    Some((s, e)) => (s, e.min(s.saturating_add(MAX_RANGE_WINDOW - 1)), true),
                    None if total_len > MAX_RANGE_WINDOW => (0, MAX_RANGE_WINDOW - 1, true),
                    None => (0, total_len.saturating_sub(1), false),
                };
                let slice_len = if total_len == 0 { 0 } else { (end - start) + 1 };
                let status = if is_partial {
                    "206 Partial Content"
                } else {
                    "200 OK"
                };
                let mut hdr = format!(
                    "HTTP/1.1 {}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{}Connection: close\r\n",
                    status, mime, slice_len, MEDIA_SECURITY_HEADERS
                );
                if is_partial {
                    hdr.push_str(&format!(
                        "Content-Range: bytes {}-{}/{}\r\n",
                        start, end, total_len
                    ));
                }
                hdr.push_str("\r\n");
                stream.write_all(hdr.as_bytes()).await?;
                if method != "HEAD" && slice_len > 0 {
                    let p_read = session.file_path.clone();
                    let idx_read = index.clone();
                    let plain_slice = tokio::task::spawn_blocking(move || {
                        udeler_downloader::downloader::read_vault_v2_range(
                            &p_read, &idx_read, start, end,
                        )
                        .map_err(std::io::Error::other)
                    })
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e)))?;
                    stream.write_all(&plain_slice).await?;
                }
                return stream.flush().await;
            }

            // Legacy V1 text vault fallback — cached per active file so Range requests don't re-decrypt
            let cached = {
                let guard = v1_cache.read().await;
                guard.as_ref().and_then(|(cached_path, bytes)| {
                    if cached_path == &session.file_path {
                        Some(bytes.clone())
                    } else {
                        None
                    }
                })
            };
            let plain = match cached {
                Some(b) => b,
                None => {
                    let p = session.file_path.clone();
                    let decoded = tokio::task::spawn_blocking(move || decrypt_vault_to_vec(&p))
                        .await
                        .unwrap_or_else(|e| Err(std::io::Error::other(e)))?;
                    let arc = Arc::new(decoded);
                    *v1_cache.write().await = Some((session.file_path.clone(), arc.clone()));
                    arc
                }
            };
            let total_len = plain.len() as u64;
            let (start, end, is_partial) = match range_header
                .as_deref()
                .and_then(|r| parse_byte_range(r, total_len))
            {
                Some((s, e)) => (s, e, true),
                None => (0, total_len.saturating_sub(1), false),
            };
            let slice_len = if total_len == 0 { 0 } else { (end - start) + 1 };
            let status = if is_partial {
                "206 Partial Content"
            } else {
                "200 OK"
            };
            let mut hdr = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{}Connection: close\r\n",
                status, mime, slice_len, MEDIA_SECURITY_HEADERS
            );
            if is_partial {
                hdr.push_str(&format!(
                    "Content-Range: bytes {}-{}/{}\r\n",
                    start, end, total_len
                ));
            }
            hdr.push_str("\r\n");
            stream.write_all(hdr.as_bytes()).await?;
            if method != "HEAD" && slice_len > 0 {
                stream
                    .write_all(&plain[start as usize..=(end as usize)])
                    .await?;
            }
            return stream.flush().await;
        }

        // Plain file: zero-copy chunked Range streaming directly from disk
        let mut file = tokio::fs::File::open(&session.file_path).await?;
        let total_len = file.metadata().await?.len();
        let (start, end, is_partial) = match range_header
            .as_deref()
            .and_then(|r| parse_byte_range(r, total_len))
        {
            Some((s, e)) => (s, e, true),
            None => (0, total_len.saturating_sub(1), false),
        };
        let slice_len = if total_len == 0 { 0 } else { (end - start) + 1 };
        let status = if is_partial {
            "206 Partial Content"
        } else {
            "200 OK"
        };
        let mut hdr = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n{}Connection: close\r\n",
            status, mime, slice_len, MEDIA_SECURITY_HEADERS
        );
        if is_partial {
            hdr.push_str(&format!(
                "Content-Range: bytes {}-{}/{}\r\n",
                start, end, total_len
            ));
        }
        hdr.push_str("\r\n");
        stream.write_all(hdr.as_bytes()).await?;

        if method != "HEAD" && slice_len > 0 {
            file.seek(std::io::SeekFrom::Start(start)).await?;
            let mut remaining = slice_len;
            let mut chunk = vec![0u8; 65_536];
            while remaining > 0 {
                let to_read = (remaining as usize).min(chunk.len());
                let read_n = file.read(&mut chunk[..to_read]).await?;
                if read_n == 0 {
                    break;
                }
                stream.write_all(&chunk[..read_n]).await?;
                remaining -= read_n as u64;
            }
        }
        return stream.flush().await;
    }

    write_simple_response(&mut stream, "404 Not Found", "text/plain", "", b"Not Found").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_byte_range() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-200", 1000), Some((800, 999)));
        assert_eq!(parse_byte_range("bytes=2000-2500", 1000), None);
    }

    #[test]
    fn test_find_matching_subtitles() {
        let dir = std::env::temp_dir().join("udeler_player_sub_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vid = dir.join("01 - Intro [ID_42].mp4.udeler");
        std::fs::write(&vid, b"dummy").unwrap();
        std::fs::write(dir.join("01 - Intro [ID_42]_en_US.vtt.udeler"), b"vtt").unwrap();
        std::fs::write(dir.join("01 - Intro [ID_42]_el_GR.vtt"), b"vtt").unwrap();
        std::fs::write(dir.join("02 - Other [ID_43]_en_US.vtt"), b"vtt").unwrap();

        let subs = find_matching_subtitles(&vid);
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].label, "el_GR");
        assert!(!subs[0].is_encrypted);
        assert_eq!(subs[1].label, "en_US");
        assert!(subs[1].is_encrypted);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_html_to_readable_text_and_legacy_quiz_stub() {
        let html = "<!DOCTYPE html><html><head><style>body{color:red}</style></head><body><h1>Intro</h1><p>Hello &amp; welcome!</p><ul><li>First</li><li>Second</li></ul></body></html>";
        let (txt, link) = html_to_readable_text(html);
        assert!(link.is_none());
        assert!(txt.contains("Intro"));
        assert!(txt.contains("Hello & welcome!"));
        assert!(txt.contains("• First"));
        assert!(!txt.contains("color:red"));

        let stub = "<!DOCTYPE html><html><head><meta http-equiv=\"refresh\" content=\"0; url=https://www.udemy.com/course/1/learn/quiz/9\" /></head><body>Redirecting...</body></html>";
        let (stub_txt, stub_link) = html_to_readable_text(stub);
        assert_eq!(
            stub_link.as_deref(),
            Some("https://www.udemy.com/course/1/learn/quiz/9")
        );
        assert!(stub_txt.contains("Re-download"));
    }

    #[test]
    fn test_parse_offline_quiz_json_and_legacy_html() {
        let structured = r#"<!DOCTYPE html><html><head><meta name="udeler-type" content="quiz"><title>Rust Basics</title></head><body><h1>Rust Basics</h1><script type="application/json" id="udeler-quiz-data">{"version":1,"title":"Rust Basics","udemy_url":"https://www.udemy.com/course/1/learn/quiz/99","questions":[{"prompt":"<p>What ensures memory safety?</p>","multi_select":false,"options":[{"label":"A","text":"Borrow checker","is_correct":true,"feedback":"Spot on!"},{"label":"B","text":"Garbage collector","is_correct":false,"feedback":"Rust has no GC."}],"explanation":"Rust uses ownership &amp; borrowing."}]}</script></body></html>"#;
        assert!(is_quiz_html_head(structured));
        let quiz = parse_offline_quiz_html(structured).expect("structured quiz should parse");
        assert_eq!(quiz.title, "Rust Basics");
        assert_eq!(quiz.questions.len(), 1);
        assert_eq!(quiz.questions[0].prompt, "What ensures memory safety?");
        assert_eq!(quiz.questions[0].options.len(), 2);
        assert!(quiz.questions[0].options[0].is_correct);
        assert_eq!(quiz.questions[0].options[0].feedback, "Spot on!");
        assert_eq!(
            quiz.questions[0].explanation,
            "Rust uses ownership & borrowing."
        );

        // Legacy HTML quiz generated prior to embedded JSON
        let legacy = "<!DOCTYPE html><html><head><title>Old Quiz</title></head><body><h1>Old Quiz</h1><hr/><h2>Question 1</h2><div><p>2 + 2 = ?</p></div><ol type=\"A\"><li>3</li><li><strong>[Correct]</strong> 4</li></ol><p><strong>Explanation:</strong> Basic arithmetic.</p><hr/></body></html>";
        assert!(is_quiz_html_head(legacy));
        let lq = parse_offline_quiz_html(legacy).expect("legacy quiz should parse");
        assert_eq!(lq.title, "Old Quiz");
        assert_eq!(lq.questions.len(), 1);
        assert_eq!(lq.questions[0].prompt, "2 + 2 = ?");
        assert_eq!(lq.questions[0].options.len(), 2);
        assert!(!lq.questions[0].options[0].is_correct);
        assert!(lq.questions[0].options[1].is_correct);
        assert_eq!(lq.questions[0].options[1].text, "4");
        assert_eq!(lq.questions[0].explanation, "Basic arithmetic.");

        // Regular article should return None
        let article =
            "<!DOCTYPE html><html><body><h1>Notes</h1><p>Just reading material.</p></body></html>";
        assert!(!is_quiz_html_head(article));
        assert!(parse_offline_quiz_html(article).is_none());
    }

    #[tokio::test]
    async fn test_local_media_server_one_time_code_and_httponly_cookie() {
        let tmp = std::env::temp_dir().join(format!(
            "udeler_player_auth_test_{}.mp4",
            std::process::id()
        ));
        std::fs::write(&tmp, b"FAKE_MP4_PAYLOAD").unwrap();

        let srv = LocalMediaServer::start(Arc::new(|_, _, _| {}))
            .await
            .expect("server should bind");
        let watch_url = srv
            .register_session(PlayerMediaSession {
                file_path: tmp.clone(),
                title: "Test".into(),
                course_title: "Course".into(),
                lecture_id: 1,
                is_encrypted: false,
                start_secs: 0,
                accent_hex: "#2563eb".into(),
                subtitles: Vec::new(),
            })
            .await;

        let path_and_query = watch_url
            .strip_prefix(&format!("http://127.0.0.1:{}", srv.port))
            .unwrap()
            .to_string();
        let code_len = path_and_query.split("?code=").nth(1).unwrap().len();
        assert_eq!(
            code_len, 64,
            "bootstrap code must be 256-bit (64 hex chars)"
        );

        async fn raw_get(port: u16, host: &str, target: &str, cookie: Option<&str>) -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let mut req = format!("GET {} HTTP/1.1\r\nHost: {}\r\n", target, host);
            if let Some(c) = cookie {
                req.push_str(&format!("Cookie: {}\r\n", c));
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.unwrap();
            String::from_utf8_lossy(&resp).to_string()
        }

        let valid_host = format!("127.0.0.1:{}", srv.port);

        // 0. DNS rebinding check: non-loopback Host header MUST be rejected before consuming code
        let r0 = raw_get(srv.port, "evil.example:80", &path_and_query, None).await;
        assert!(r0.starts_with("HTTP/1.1 403 Forbidden"));

        // 1. First load with one-time code succeeds and sets HttpOnly SameSite=Strict cookie + CSP
        let r1 = raw_get(srv.port, &valid_host, &path_and_query, None).await;
        assert!(r1.starts_with("HTTP/1.1 200 OK"));
        assert!(r1.contains("Content-Security-Policy:"));
        let set_cookie_line = r1
            .lines()
            .find(|l| l.starts_with("Set-Cookie: "))
            .expect("must issue Set-Cookie");
        assert!(set_cookie_line.contains("HttpOnly"));
        assert!(set_cookie_line.contains("SameSite=Strict"));
        let cookie_pair = set_cookie_line
            .strip_prefix("Set-Cookie: ")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        // 2. Replaying the one-time bootstrap code (e.g. captured from `ps`) MUST be rejected
        let r2 = raw_get(srv.port, &valid_host, &path_and_query, None).await;
        assert!(r2.starts_with("HTTP/1.1 403 Forbidden"));

        // 3. Direct /media/s1 request without cookie MUST be rejected
        let r3 = raw_get(srv.port, &valid_host, "/media/s1", None).await;
        assert!(r3.starts_with("HTTP/1.1 403 Forbidden"));

        // 4. Direct /media/s1 request WITH the HttpOnly cookie succeeds with sandboxed CSP
        let r4 = raw_get(srv.port, &valid_host, "/media/s1", Some(&cookie_pair)).await;
        assert!(r4.starts_with("HTTP/1.1 200 OK"));
        assert!(
            r4.contains("Content-Security-Policy: default-src 'none'; media-src 'self'; sandbox")
        );
        assert!(r4.ends_with("FAKE_MP4_PAYLOAD"));

        // 5. Untrusted HTML is never served as active text/html
        assert_eq!(
            content_type_for_path(Path::new("evil.html")),
            "text/plain; charset=utf-8"
        );

        let _ = std::fs::remove_file(&tmp);
    }
}
