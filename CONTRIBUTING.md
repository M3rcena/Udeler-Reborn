# Contributing to Udeler Reborn

Thank you for your interest in contributing to **Udeler Reborn v4**! 🎉

Udeler Reborn is a community-driven, open-source **Pure Rust + Slint** desktop application for archiving, encrypting, and studying Udemy courses offline across Windows, macOS, and Linux. Contributions of code, translations, bug reports, and documentation are always welcome.

---

## 🏗️ Workspace Architecture

Udeler Reborn v4 is organized as a Cargo workspace with 4 modular crates:

| Path                         | Responsibility                                                                                                                                                                                                                  |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/udeler-core`         | Udemy API client (`reqwest` + `rustls`), auth credentials, settings, multi-account profiles, AES-256-GCM Vault (`ring`), SHA-256 manifests, and compile-time embedded i18n (`build.rs`)                                         |
| `crates/udeler-downloader`   | Concurrent Tokio download queue, Range resume, non-DRM HLS (`.m3u8`) fetcher, bandwidth throttling, schedule windows, quiz/coding-exercise offline export, and parallel Vault V2 encryption                                     |
| `crates/udeler-auth-webview` | One-shot Chromium CDP browser login helper for Personal Udemy and Udemy Business accounts                                                                                                                                       |
| `crates/udeler-ui`           | Native Slint GPU/software GUI (`ui/*.slint`), authenticated loopback video player, in-app Article Reader & interactive Quiz/Coding Exercise runner, cross-platform system tray, single-instance lock, and Discord Rich Presence |
| `locales/`                   | JSON translation files (`EnglishUS.json` is the source locale; all files in `locales/` are auto-embedded at compile time)                                                                                                       |
| `scripts/`                   | Zero-dependency Node TypeScript helpers (`crowdin-upload-source.ts`, `crowdin-pull.ts`) for translation sync                                                                                                                    |

---

## 🌿 Branching Model

- **`v4-rust`** (and `master` upon v4 release): Active development for the Pure Rust + Slint v4 codebase.
- Create short-lived feature or bugfix branches (`feat/...`, `fix/...`, `docs/...`) off the main v4 branch and open a Pull Request against it.

---

## 🛠️ Local Development Setup

### Prerequisites

- **Rust stable toolchain** (via [rustup](https://rustup.rs/), Rust `1.92+` recommended)
- **Linux only:** standard desktop build headers (`pkg-config`, `libfontconfig1-dev` / `fontconfig-devel`, `libxkbcommon-dev`). **No OpenSSL or GTK3 headers are required** — Udeler uses pure-Rust `rustls` (`ring`), `xdg-portal` file dialogs (`rfd`), and pure-Rust KSNI D-Bus tray icons.
- **Optional (IDE):** The official [Slint extension](https://slint.dev/) for `slint-lsp` formatting and diagnostics.
- **Optional (Crowdin scripts):** Node.js 22+ (runs `.ts` natively with zero `npm install`).

### Run & Test Locally

```bash
# 1. Fork and clone your fork
git clone https://github.com/YOUR_USERNAME/Udeler-Reborn.git
cd Udeler-Reborn

# 2. Launch the desktop app in dev mode
cargo run

# 3. Run the full workspace unit test suite
cargo test --workspace
```

---

## ✅ Pre-PR Quality Checklist

Before opening a Pull Request, make sure **all** of the following checks pass with zero warnings:

```bash
# Format check
cargo fmt --all -- --check

# Lint check (warnings treated as errors)
cargo clippy --workspace --all-targets -- -D warnings

# Workspace unit tests
cargo test --workspace
```

If you modified any `.slint` files:

- Format them with `slint-lsp format -i crates/udeler-ui/ui/*.slint` and verify **0 Slint LSP diagnostics**.
- Wire all new user-facing UI strings through `I18n.t("section.key", "English Fallback")` and add the matching keys to `locales/EnglishUS.json`.
- Keep the dependency tree free of `openssl-sys`, `gtk-sys`, and `aws-lc-sys` so Windows, macOS, and Linux builds stay portable and self-contained.

---

## 🌍 Contributing Translations

Community translations are managed on **Crowdin**:

1. All new UI strings belong in `locales/EnglishUS.json`.
2. Maintainers sync source strings and approved community translations before releases using:
   ```bash
   CROWDIN_API_TOKEN=... node scripts/crowdin-upload-source.ts
   CROWDIN_API_TOKEN=... node scripts/crowdin-pull.ts
   ```
3. Every `locales/*.json` file is automatically discovered and compiled into the binary by `crates/udeler-core/build.rs` — no manual Rust registration needed.

---

## 🐛 Reporting Bugs & Suggesting Features

We track bugs and feature ideas in **GitHub Issues**. Please search existing issues before opening a new one.

### Helpful Bug Reports Include

- **OS & Architecture:** e.g. Windows 11 `x64`, macOS `arm64`, Fedora 42 Wayland `x64`.
- **App Version:** Shown in **About** (e.g. `v4.0.0`).
- **Steps to Reproduce:** Clear steps to trigger the issue.
- **Diagnostic Logs:** Use **Settings → Diagnostics → Export Debug Logs** (tokens and sensitive URLs are automatically redacted before export) and attach the snippet.

> ⚠️ **Security Vulnerabilities:** Never report security issues publicly in GitHub Issues. Please follow [SECURITY.md](SECURITY.md) to submit a Private Vulnerability Report.
