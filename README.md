<div align="center">
  <br />
  <img src="assets/brand-v4.svg" alt="Udeler Reborn v4 Logo" width="520" />
  <br />
  <br />
  <p>A blazing-fast, native Rust desktop platform for archiving, encrypting, and studying your Udemy courses offline.</p>
  <p>🌐 <a href="https://udeler-reborn.ddns.net/"><b>udeler-reborn.ddns.net</b></a></p>

  <p>
    <img src="https://img.shields.io/github/v/release/m3rcena/Udeler-Reborn?include_prereleases&style=for-the-badge&color=2563eb" alt="Release" />
    <img src="https://img.shields.io/github/license/m3rcena/Udeler-Reborn?style=for-the-badge&color=0891b2" alt="License" />
    <img src="https://img.shields.io/github/stars/m3rcena/Udeler-Reborn?style=for-the-badge&color=f59e0b" alt="Stars" />
  </p>

  <br />
</div>

---

## ✨ Key Features

- **🦀 Pure Rust + Slint Native Engine (No Electron Bloat)**
  - Ultra-low RAM footprint, instant startup, GPU-accelerated rendering with automatic software fallback, and pure-Rust TLS (`rustls` + native OS roots — zero OpenSSL or GTK3 dependency traps on Linux).
- **👤 Multi-Account Profiles (Up to 5 Accounts)**
  - Switch cleanly between personal Udemy and Udemy Business accounts, with optional shared pool, per-profile subfolders, or separate custom download paths per profile.
- **🎥 High-Performance Downloader (Direct MP4 + Non-DRM HLS `.m3u8`)**
  - Concurrent Tokio workers with Range resume, auto-retry backoff, token-bucket bandwidth throttling, scheduled off-peak download windows, queue reordering/prioritization, and DRM stream detection (safely skips DRM/Widevine/FairPlay manifests instead of writing corrupt `.mp4` files).
  - Non-DRM HLS (`.m3u8`) streams are fetched segment-by-segment matching your quality preference and losslessly remuxed to `.mp4` when `ffmpeg` is available (or saved directly as `.ts`).
- **🔐 Hardware-Accelerated Vault V3 (OS Keychain) & Cinema Streaming Player**
  - Optional multi-core **AES-256-GCM** encryption (`ring` AES-NI / ARMv8 Crypto, `~800 MB/s`) with a 256-bit random master key stored in your OS Keychain (Windows Credential Manager, macOS Keychain, Linux Secret Service), **HKDF-SHA256 per-file keys** with 32-byte CSPRNG salts, and `O(1)` instant byte-range seeking for `.udeler` files. _(Note: protects against offline disk copies and other OS users; does not protect against malware running as your own unlocked user account, or headless environments without an OS keychain daemon.)_
  - Built-in authenticated localhost cinema player streams plain and encrypted `.udeler` videos directly from RAM using single-use 256-bit bootstrap codes exchanged for `HttpOnly; SameSite=Strict` cookies, with custom theme-matched floating glassmorphic controls, HTTP `206` seeking, `.vtt` closed captions, speed controls (`0.5×`–`2.5×`), PiP, keyboard shortcuts, and automatic **second-by-second cross-session timestamp resume** — plus one-click **Open in External Player**.
- **📝 Native In-App Article Reader & Interactive Quiz / Coding Exercise Runner**
  - Read downloaded `.html`, `.md`, and `.txt` articles directly inside Udeler (decrypting Vault files in memory with zero temp files) with adjustable `A-`/`A+` typography.
  - Take downloaded Udemy multiple-choice quizzes and **Coding Exercises** natively offline with interactive option selection, score tracking, monospace starter & evaluation test cards, revealable reference solutions, and one-click Copy buttons.
- **💾 Multi-Drive Storage, Real-Time Library Sync & SHA-256 Library Health**
  - Register external SSDs, HDDs, or NAS folders, pick where each course installs, and migrate existing courses between drives safely with SHA-256 verification.
  - Offline Library counts, file totals, disk usage, and course badges update live in real time as downloads finish or files change on disk (in-app or externally).
  - Per-drive `.udeler-manifest.json` integrity scanner verifies SHA-256 checksums, Vault headers, and partial files across all online drives — with one-click **Auto-Repair** to re-fetch only broken lectures.
- **📚 Intelligent Course Updates & Archive Preservation**
  - Detects newly uploaded instructor lectures (`+N NEW` badge on course cards & `NEW` badge inside curriculum) and preserves downloaded lectures that the instructor later deleted from Udemy under an **Archived (Removed by Instructor)** section.
- **🔎 Full-Text Local Library & Transcript Search (`Ctrl + K`)**
  - Search across downloaded course titles, chapters, lectures, and WebVTT subtitle transcripts instantly.
- **🖥️ Native OS Integration & Discord Rich Presence**
  - Cross-platform native System Tray (Win32, macOS AppKit, Linux pure-Rust KSNI D-Bus on Wayland & X11) with live theme-matched icon, localized menu, and true Close-to-Tray.
  - Single-instance lock automatically raises your existing window (even when hidden in tray), live Linux D-Bus taskbar/window-title progress, and optional **Discord Rich Presence** matching your active accent theme (with Privacy Mode).
- **🌍 Dynamic Crowdin Localization**
  - Compile-time embedded translations with instant live switching, scalable scrollable pickers, and RTL layout awareness.

---

## 📦 Installation

Download the latest build for your OS from [GitHub Releases](https://github.com/M3rcena/Udeler-Reborn/releases):

### Windows (`x86_64`)

- Download **`Udeler-Reborn-windows-x86_64.exe`** (standalone binary with built-in auto-updater) or **`Udeler-Reborn-windows-x86_64.zip`** (portable bundle).
- If Windows SmartScreen warns on an unsigned open-source binary, click **More info → Run anyway**.

### macOS (Apple Silicon `aarch64` & Intel `x86_64`)

- Download **`Udeler-Reborn-macos-aarch64.dmg`** (M1/M2/M3/M4 Macs) or **`Udeler-Reborn-macos-x86_64.dmg`** (Intel Macs) and drag **Udeler Reborn.app** into **Applications**.
- **Unsigned App Notice (No paid Apple Developer ID):** Because this is a free open-source project without a \$99/year Apple signing certificate, macOS Gatekeeper may show _"App is damaged"_ or _"cannot be opened because the developer cannot be verified"_ on first launch. To allow it once, run in Terminal:
  ```bash
  xattr -cr "/Applications/Udeler Reborn.app"
  ```
  Then open **Udeler Reborn** normally (or Right-Click → **Open**).

### Linux (`x86_64` — Wayland & X11)

Zero OpenSSL and zero GTK3 runtime dependencies — works across Ubuntu, Debian, Fedora, Arch, NixOS, openSUSE, SteamOS, GNOME, KDE Plasma, Hyprland, Sway, XFCE, and COSMIC:

- **Universal AppImage (Recommended — supports built-in auto-updater):**
  ```bash
  chmod +x Udeler-Reborn-linux-x86_64.AppImage
  ./Udeler-Reborn-linux-x86_64.AppImage
  ```
- **Debian / Ubuntu (`.deb`):** `sudo apt install ./Udeler-Reborn-linux-x86_64.deb`
- **Fedora / RHEL / openSUSE (`.rpm`):** `sudo dnf install ./Udeler-Reborn-linux-x86_64.rpm`
- **Portable Tarball (`.tar.gz`):** Extract and run `./udeler-reborn`

---

## 🛠️ Building from Source

### Prerequisites

- Rust toolchain (`1.80+`, via [rustup.rs](https://rustup.rs/))
- **Linux only:** `pkg-config`, `libfontconfig1-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`
- **Optional:** `ffmpeg` on `PATH` for lossless `.ts` → `.mp4` remuxing of non-DRM HLS streams

### Commands

```bash
# Run in development
cargo run --package udeler-ui

# Build optimized release binary
cargo build --release --package udeler-ui

# Run full workspace tests & strict linter
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

---

## 🌍 Translations (Crowdin Workflow)

All locales in `locales/*.json` are automatically embedded into the binary at compile time by `crates/udeler-core/build.rs`.

Maintainers can sync directly with Crowdin using the zero-dependency Node 22+ TypeScript scripts (configure `CROWDIN_PROJECT_ID` and `CROWDIN_TOKEN` in a gitignored `.env.crowdin` file):

```bash
# Upload updated EnglishUS.json source (automatically strips _meta)
node scripts/crowdin-upload-source.ts

# Pull all approved translations before a release (automatically injects _meta)
node scripts/crowdin-pull.ts
```

---

## 🗂️ Workspace Architecture

```text
Udeler-Reborn/
├── crates/
│   ├── udeler-core/         # Udemy API client, AES-256-GCM Vault, SHA-256 manifest, settings, auto-embedded i18n
│   ├── udeler-downloader/   # Async queue, direct MP4 & non-DRM HLS (.m3u8) downloader, throttle, scheduler
│   ├── udeler-auth-webview/ # Cross-platform browser-assisted Udemy login helper
│   └── udeler-ui/           # Slint UI (10 modular .slint views), native tray, single-instance, local streaming player, Discord RPC
├── locales/                 # EnglishUS.json + Crowdin community translations
├── scripts/                 # Crowdin API v2 TypeScript pull/upload scripts
├── .github/workflows/       # Cross-platform Rust CI & automated Windows/macOS/Linux release pipelines
└── CHANGELOG.md             # Version history
```

---

## 💬 Community & Support

Join our community to report issues, suggest features, or chat with other developers and users! Found a bug? Please use the [guided bug report form](https://github.com/m3rcena/Udeler-Reborn/issues/new/choose) and attach logs from **Settings → Diagnostics → Export Debug Logs**. Curious what changed recently? Check the [CHANGELOG](./CHANGELOG.md), or visit the [official website](https://udeler-reborn.ddns.net/).

<div align="center">
  <br />
  <a href="https://discord.com/invite/W5UYYTPX" target="_blank">
    <img src="https://readme-stats-mocha-one.vercel.app/api/discord?id=1447491639550410796&bg_color=141321&title_color=70a5fd&icon_color=f8d847&text_color=a9fef7" alt="M3rcena Development Discord Server" />
  </a>
  <br />
</div>

---

## 💖 Support the Project

Udeler Reborn is a free, open-source project developed and maintained in my free time. If the software helped you preserve your educational library or saved you bandwidth and disk space, consider supporting ongoing development!

<p align="left">
  <a href="https://github.com/sponsors/M3rcena">
    <img src="https://img.shields.io/badge/Sponsor_on_GitHub-EA4AAA?style=for-the-badge&logo=github-sponsors&logoColor=white" alt="GitHub Sponsors" />
  </a>
</p>

### Ways to Support

- **GitHub Sponsors:** [Become a sponsor](https://github.com/sponsors/M3rcena) to fund continuous maintenance and improvements.
- **Star the Repo:** Give the project a ⭐ on GitHub to help others discover it.
- **Community Translations:** Help localize the client into your language via our [Crowdin Hub](https://crowdin.com/project/udeler-reborn).
- **Report & Feedback:** Submit bug reports or feature suggestions through [GitHub Issues](https://github.com/M3rcena/Udeler-Reborn/issues) or chat directly on [Discord](https://discord.gg/ZgXKk6eTfC).

---

## 📄 License

This software is distributed under the terms of the **MIT License**.
