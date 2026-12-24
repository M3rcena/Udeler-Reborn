# Security Policy

## Supported Versions

Only the active **Udeler Reborn v4 (Pure Rust + Slint)** release stream receives full security patches, dependency updates, and audits.

| Version           | Status         | Notes                                                                                 |
| ----------------- | -------------- | ------------------------------------------------------------------------------------- |
| **4.x.x**         | ✅ Supported   | Active Pure Rust + Slint codebase — full security patches and dependency updates.     |
| **3.x.x**         | ⚠️ Legacy      | Legacy Electron/TypeScript codebase — upgrade to v4 for ongoing security maintenance. |
| **2.x.x / 1.x.x** | ❌ Unsupported | End of Life (EOL).                                                                    |

---

## Security Architecture Highlights (v4)

Udeler Reborn is designed around local-first privacy and minimal attack surface:

- **Zero Telemetry & OS Keychain Master Key:** A cryptographically random 256-bit Vault master key (`ring::rand::SystemRandom`) is stored in your OS credential store (**Windows Credential Manager**, **macOS Keychain**, or **Linux Secret Service** via pure-Rust `zbus`). Access tokens are encrypted with AES-256-GCM using 96-bit CSPRNG nonces and transmitted only to Udemy's official endpoints over TLS.
- **Pure-Rust TLS with Native OS Trust:** Network requests use `reqwest` + `rustls` (`ring` crypto provider) and `rustls-platform-verifier` to validate certificates against your operating system's native root trust store.
- **Hardware-Accelerated Vault Mode (AES-256-GCM V3 + Per-File HKDF Keys & AAD):** When Vault Mode is enabled, each `.udeler` file receives a fresh 32-byte CSPRNG salt, a unique per-file 256-bit key derived via **HKDF-SHA256**, and per-chunk `(chunk_index, is_final)` AAD binding to detect dropped, reordered, or truncated chunks. Playback and in-app reading decrypt streams strictly in memory — **no plaintext temporary files** are written to disk (and optional external-player decryption stages inside a private `0700` per-session directory purged on startup and exit).
- **Threat Model Notice:** OS keychain storage protects encrypted files and tokens against offline disk theft and other local user accounts. It does **not** protect against malicious software executing as your own logged-in user (which can query an unlocked OS keychain), nor in headless environments without an OS secret service daemon (where a machine-derived fallback key is used for compatibility).
- **Authenticated Loopback Streaming & Single-Instance Lock:** The local media server binds exclusively to `127.0.0.1` on an ephemeral port, authenticates with 256-bit CSPRNG secrets compared in constant time (`subtle::ConstantTimeEq`), and swaps single-use launch codes for `HttpOnly; SameSite=Strict` session cookies so reusable tokens never appear in process arguments (`ps`). Single-instance coordination uses an OS-level exclusive file lock plus a per-instance 256-bit secret.
- **Path Traversal Protection:** All instructor-supplied course, chapter, lecture, subtitle, and attachment names are sanitized (blocking `..`, control/bidi characters, Windows reserved device names, and overly long UTF-8 paths) and validated against a canonicalized download-root containment check before writing.
- **Automatic Log Redaction:** Exported diagnostic logs automatically redact user home directory paths (`~`), strip URL query strings/signed tokens, and scrub access tokens before saving.
- **DRM & Content Integrity:** Udeler never attempts to bypass or strip DRM (Widevine/FairPlay); DRM-protected streams are detected and skipped cleanly. Downloaded files are verified via per-drive SHA-256 integrity manifests (`.udeler-manifest.json`), and hash/size mismatches are quarantined to `.udeler-quarantine` instead of silently deleted.
- **Verified Self-Updates & Release Signing:** The in-app updater enforces HTTPS + GitHub release host allowlists across all redirects, a 250 MB size cap, fail-closed Ed25519 signature verification (`SHA256SUMS.txt.sig`) against a pinned release public key, signed `# version=<semver>` anti-rollback binding inside `SHA256SUMS.txt`, and constant-time SHA-256 verification before replacing the executable. _(Accepted trade-offs: (1) because `SHA256SUMS.txt` binds the release version without a signed expiry/timestamp, an attacker controlling release metadata cannot forge a tag or downgrade a client, but could still serve an older validly signed release that is newer than what the client currently runs — e.g. signed `4.1.0` to a `4.0.0` user when `4.3.0` is current — closing that freeze window would require signed timestamp/expiry metadata; (2) as a free open-source project without paid commercial OS signing certificates, Windows SmartScreen and macOS Gatekeeper may prompt on unsigned builds — always verify downloads against the official GitHub Release `SHA256SUMS.txt` and `SHA256SUMS.txt.sig`.)_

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
