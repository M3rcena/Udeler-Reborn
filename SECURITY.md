# Security Policy

## Supported Versions

Only the active **Udeler Reborn v4 (Pure Rust + Slint)** release stream receives full security patches, dependency updates, and audits.

| Version | Status | Notes |
| --- | --- | --- |
| **4.x.x** | ✅ Supported | Active Pure Rust + Slint codebase — full security patches and dependency updates. |
| **3.x.x** | ⚠️ Legacy | Legacy Electron/TypeScript codebase — upgrade to v4 for ongoing security maintenance. |
| **2.x.x / 1.x.x** | ❌ Unsupported | End of Life (EOL). |

---

## Security Architecture Highlights (v4)

Udeler Reborn is designed around local-first privacy and minimal attack surface:

- **Zero Telemetry & Local-Only Auth:** Your Udemy access tokens are stored locally on your machine, encrypted at rest using **AES-256-GCM** (`ring`), and are only transmitted directly to Udemy's official endpoints over TLS.
- **Pure-Rust TLS with Native OS Trust:** Network requests use `reqwest` + `rustls` (`ring` crypto provider) and `rustls-platform-verifier` to validate certificates against your operating system's native root trust store.
- **Hardware-Accelerated Vault Mode (AES-256-GCM V2):** When Vault Mode is enabled, downloaded videos, subtitles, articles, quizzes, and attachments are encrypted in `.udeler` containers with random per-chunk nonces. Playback and in-app reading decrypt streams strictly in memory — **no plaintext temporary files** are written to disk.
- **Authenticated Loopback Streaming:** The local media server binds exclusively to `127.0.0.1` on an ephemeral port and enforces a cryptographically random per-session SHA-256 bearer token on every request.
- **Automatic Log Redaction:** Exported diagnostic logs automatically sanitize access tokens and sensitive headers before saving.
- **DRM & Content Integrity:** Udeler never attempts to bypass or strip DRM (Widevine/FairPlay); DRM-protected streams are detected and skipped cleanly. Downloaded files are verified via per-drive SHA-256 integrity manifests (`.udeler-manifest.json`).
- **Release Checksums:** Every official GitHub Release publishes a `SHA256SUMS.txt` file so you can verify binary integrity before running. *(Note: as a free open-source project without paid commercial signing certificates, Windows SmartScreen and macOS Gatekeeper may prompt on unsigned builds — always verify downloads against the official GitHub Release `SHA256SUMS.txt`.)*

---

## Reporting a Vulnerability

We have enabled **GitHub Private Vulnerability Reporting** on this repository so you can report security issues confidentially without exposing users before a fix is ready.

### How to Submit a Report

1. Go to the main page of this repository on GitHub.
2. Open the **Security** tab under the repository name.
3. Click **Report a vulnerability** to open the private advisory form.
4. Provide a clear description, affected version/platform, steps to reproduce, and any proof-of-concept details.
5. Click **Submit report**.

### Our Commitment

- **Prompt Triage:** Maintainers will acknowledge and review your private report promptly and coordinate directly inside the GitHub Security Advisory workspace.
- **Coordinated Patching:** Verified vulnerabilities are patched and released on the active `v4` release stream with full credit to the reporter (if desired).
- **Responsible Disclosure:** Please give us reasonable time to investigate and publish a fix before disclosing vulnerability details publicly.
