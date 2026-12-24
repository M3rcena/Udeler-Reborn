pub mod api;
pub mod auth;
pub mod experimental;
pub mod i18n;
pub mod manifest;
pub mod models;
pub mod settings;
pub mod vault;

/// Installs `ring` as the process-wide default `rustls` crypto provider (idempotent).
/// Sharing `ring` between the AES-256-GCM Vault and `reqwest` (`rustls-no-provider`) keeps
/// cross-platform Windows/macOS/Linux builds free of OpenSSL, CMake, and NASM dependencies.
#[allow(deprecated)]
pub fn init_tls_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
