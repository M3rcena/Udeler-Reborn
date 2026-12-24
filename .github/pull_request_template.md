## Description

<!-- Briefly describe what changes were made and why. -->

## Related Issue

<!-- Link the issue here, e.g. Fixes #13 -->

Fixes #

## Type of Change

- [ ] 🐛 Bug fix (non-breaking change which fixes an issue)
- [ ] ✨ New feature (non-breaking change which adds functionality)
- [ ] 🧪 Experimental Zone feature / backend update
- [ ] 🔒 Security hardening
- [ ] ♻️ Refactor / Code hygiene
- [ ] 📦 Build / CI / Packaging / Distribution
- [ ] 🌐 Localization / i18n

## Affected Areas

- [ ] `udeler-core` (API, auth, vault, settings, i18n, experimental gate)
- [ ] `udeler-downloader` (HLS/direct downloader, queue, throttling)
- [ ] `udeler-auth-webview` (Chromium CDP / Firefox BiDi browser login)
- [ ] `udeler-ui` (Rust app logic & Slint `.slint` UI)
- [ ] `backend/experimental-api` (Cloudflare Workers + D1)
- [ ] `locales/` or `scripts/`

## Testing & Validation

- [ ] Added / updated Rust unit tests (`cargo test --workspace --locked`)
- [ ] `cargo fmt --all -- --check` passed
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` passed
- [ ] `npx prettier --check .` passed (if docs, JSON, YAML, or TS files were modified)
- [ ] Verified no new forbidden native dependencies (`openssl-sys`, `gtk-sys`, `aws-lc-sys`)
- [ ] Tested on target OS (Windows / macOS / Linux)

## Checklist

- [ ] My code follows the project's style and security guidelines (`SECURITY.md`)
- [ ] I have self-reviewed my changes
- [ ] No secrets, tokens, private keys, or personal `wrangler.toml` values are included
- [ ] No DRM circumvention or paywall bypass logic is included
