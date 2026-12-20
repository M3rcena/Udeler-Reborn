use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroize;

const LEGACY_SALT: &[u8] = b"Udeler-Reborn-v4-PureRust-Vault-Salt";
#[cfg(not(test))]
const KEYRING_SERVICE: &str = "udeler-reborn";
#[cfg(not(test))]
const KEYRING_ACCOUNT: &str = "vault-master-key";
const VAULT_V3_HKDF_INFO: &[u8] = b"udeler-vault-v3-file-key";

struct Aes256KeyLen;
impl KeyType for Aes256KeyLen {
    fn len(&self) -> usize {
        32
    }
}

/// Constant-time byte-slice comparison backed by `subtle::ConstantTimeEq`.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(a.ct_eq(b))
}

/// Crash-safe atomic write to `path`:
/// - Ensures the parent directory exists (`0o700` on newly created Unix directories)
/// - Refuses to overwrite a symlink at `path`
/// - Writes to a uniquely named sibling `.tmp` file (`create_new(true)`, `0o600` on Unix)
/// - Calls `sync_all()` to flush to storage before atomically renaming over `path`
/// - Cleans up the `.tmp` file on any failure
pub fn write_file_atomic_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        let existed = parent.exists();
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Refusing to overwrite symlink",
            ));
        }
    }

    let rand_id = u64::from_le_bytes(Vault::random_bytes::<8>());
    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("udeler"),
        std::process::id(),
        rand_id
    );
    let tmp_path = path
        .parent()
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));

    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&tmp_path)?;
    if let Err(e) = file.write_all(data).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, path) {
        // On Windows, fs::rename may fail if destination exists; fall back safely
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            if fs::rename(&tmp_path, path).is_ok() {
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Verifies a raw Ed25519 signature (base64-encoded 64 bytes, as produced by
/// `openssl pkeyutl -sign -inkey key.pem -rawin -in SHA256SUMS.txt | base64 -w 0`)
/// against a 32-byte hex-encoded Ed25519 public key.
pub fn verify_ed25519_signature(
    pubkey_hex: &str,
    message: &[u8],
    sig_base64: &str,
) -> Result<(), String> {
    let hex_clean = pubkey_hex.trim();
    if hex_clean.len() != 64 || !hex_clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid embedded Ed25519 public key format".into());
    }
    let mut pubkey = [0u8; 32];
    for (i, pair) in hex_clean.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(pair).map_err(|_| "Invalid hex")?;
        pubkey[i] = u8::from_str_radix(s, 16).map_err(|_| "Invalid hex")?;
    }
    let sig_bytes = BASE64
        .decode(sig_base64.trim())
        .map_err(|e| format!("Invalid base64 signature: {}", e))?;
    if sig_bytes.len() != 64 {
        return Err("Ed25519 signature must be 64 bytes".into());
    }
    let verifier = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &pubkey);
    verifier
        .verify(message, &sig_bytes)
        .map_err(|_| "Ed25519 signature verification failed".to_string())
}

/// Describes how the active Vault master key was obtained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultKeyStatus {
    /// 256-bit CSPRNG master key stored safely in the OS Keychain / Credential Manager / Secret Service.
    KeychainBacked,
    /// No OS keychain backend is installed/running (e.g. headless Linux server or container).
    HeadlessFallback(String),
    /// Keychain is locked, access was denied, or the stored key is corrupted.
    /// Existing legacy data can still be read, but new writes are refused.
    KeychainError(String),
}

#[cfg(not(test))]
enum KeychainInitError {
    NoBackend(String),
    TransientOrCorrupt(String),
}

#[derive(Clone)]
struct CachedMasterKey {
    raw_key: [u8; 32],
    status: VaultKeyStatus,
}

/// Process-wide cached master key (including keychain errors so a locked keychain never
/// triggers repeated OS unlock prompts during a session; unlock the keychain and restart).
static MASTER_KEY_CACHE: Mutex<Option<CachedMasterKey>> = Mutex::new(None);
/// Process-wide cached legacy machine key so `/etc/machine-id` is read at most once.
static LEGACY_KEY_CACHE: OnceLock<[u8; 32]> = OnceLock::new();
/// Process-wide shared Vault instance so Range requests and streaming never re-derive keys.
static SHARED_VAULT: OnceLock<Vault> = OnceLock::new();
/// Explicit opt-in gate for encrypting new data under the weak legacy fallback key in headless
/// environments without an OS keychain. Defaults to `false` (fail closed).
static ALLOW_LEGACY_KEY_WRITES: AtomicBool = AtomicBool::new(false);

/// Parses and validates a base64-encoded 32-byte master key from the OS keychain.
/// Returns `Err` on bad encoding or wrong byte length so callers NEVER overwrite an existing key.
fn parse_keychain_master_key_b64(encoded: &str) -> Result<[u8; 32], String> {
    let bytes = BASE64
        .decode(encoded.trim())
        .map_err(|e| format!("invalid base64 encoding: {}", e))?;
    if bytes.len() != 32 {
        return Err(format!(
            "unexpected key length: {} bytes (expected 32)",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Builds the 9-byte AES-256-GCM AAD binding each Vault V3 chunk to its exact stream position
/// and end-of-stream flag: `chunk_index (u64 LE) || is_final (u8)`.
/// Prevents dropping, duplicating, reordering, or truncating chunks at a chunk boundary.
#[inline]
fn v3_chunk_aad(chunk_index: u64, is_final: bool) -> [u8; 9] {
    let mut aad = [0u8; 9];
    aad[..8].copy_from_slice(&chunk_index.to_le_bytes());
    aad[8] = u8::from(is_final);
    aad
}

/// Per-file derived AES-256-GCM key (Vault V3) backed by HKDF-SHA256(master_key, file_salt_32).
/// Each `.udeler` V3 file gets its own cryptographically independent 256-bit key so chunk
/// counter nonces can never collide across files.
pub struct FileVaultKey {
    primary: LessSafeKey,
    legacy: Option<LessSafeKey>,
}

impl FileVaultKey {
    /// Encrypts `buf` in-place (appending the 16-byte GCM tag) using a deterministic per-chunk
    /// counter nonce and binding `(chunk_index, is_final)` into AES-256-GCM AAD.
    /// Returns the 12-byte nonce.
    pub fn encrypt_chunk_in_place(
        &self,
        buf: &mut Vec<u8>,
        chunk_index: u64,
        is_final: bool,
    ) -> Result<[u8; 12], String> {
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..].copy_from_slice(&chunk_index.to_le_bytes());
        let aad = v3_chunk_aad(chunk_index, is_final);

        self.primary
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(aad),
                buf,
            )
            .map_err(|_| "Encryption error".to_string())?;

        Ok(nonce_bytes)
    }

    /// Decrypts `buf` (ciphertext + 16-byte tag) in-place, verifying both the expected
    /// `(chunk_index, is_final)` AAD and the nonce counter, and truncates `buf` to plaintext length.
    pub fn decrypt_chunk_in_place(
        &self,
        nonce_bytes: &[u8; 12],
        buf: &mut Vec<u8>,
        chunk_index: u64,
        is_final: bool,
    ) -> Result<(), String> {
        if nonce_bytes[4..] != chunk_index.to_le_bytes() {
            return Err("Vault chunk index mismatch (reordered or duplicated chunk)".to_string());
        }
        let aad = v3_chunk_aad(chunk_index, is_final);

        if let Ok(plain) = self.primary.open_in_place(
            Nonce::assume_unique_for_key(*nonce_bytes),
            Aad::from(aad),
            buf,
        ) {
            let len = plain.len();
            buf.truncate(len);
            return Ok(());
        }

        if let Some(ref legacy) = self.legacy {
            let mut retry = buf.clone();
            if let Ok(plain) = legacy.open_in_place(
                Nonce::assume_unique_for_key(*nonce_bytes),
                Aad::from(aad),
                &mut retry,
            ) {
                let len = plain.len();
                retry.truncate(len);
                *buf = retry;
                return Ok(());
            }
        }

        Err("Decryption error (data may be corrupted, truncated, or reordered)".to_string())
    }
}

/// Hardware-accelerated AES-256-GCM vault backed by `ring` (AES-NI / PCLMULQDQ / AVX2 on x86_64,
/// ARMv8 Crypto / NEON on Apple Silicon & ARM64).
///
/// The 256-bit master key is generated via `ring::rand::SystemRandom` and stored in the OS
/// keychain (Windows Credential Manager, macOS Keychain, Linux Secret Service via pure-Rust
/// `zbus`). When decrypting older `token.vault` or `.udeler` V1/V2 files created before the OS
/// keychain upgrade, it transparently falls back to the legacy machine-derived key for reading
/// while always encrypting new data with the OS-keychain master key and CSPRNG nonces/salts.
pub struct Vault {
    raw_key: [u8; 32],
    legacy_raw_key: Option<[u8; 32]>,
    key: LessSafeKey,
    legacy_key: Option<LessSafeKey>,
    status: VaultKeyStatus,
}

impl Vault {
    /// Returns a process-wide cached `Vault` instance so streaming and HTTP Range requests
    /// never re-derive keys or re-read `/etc/machine-id`.
    pub fn shared() -> &'static Self {
        SHARED_VAULT.get_or_init(Self::new)
    }

    /// Creates a Vault backed by the OS-keychain master key.
    /// If the OS keychain is locked, denied, or corrupt, new encryption writes are refused rather
    /// than silently downgrading to the weak legacy key.
    pub fn new() -> Self {
        let cached = Self::load_or_init_master_key();
        Self::from_key_and_status(cached.raw_key, cached.status)
    }

    fn from_key_and_status(raw_key: [u8; 32], status: VaultKeyStatus) -> Self {
        let unbound =
            UnboundKey::new(&AES_256_GCM, &raw_key).expect("32 bytes is valid AES-256 key");
        let keychain_backed = status == VaultKeyStatus::KeychainBacked;
        let (legacy_raw_key, legacy_key) = if keychain_backed {
            let lraw = Self::derive_legacy_machine_key();
            let lunbound =
                UnboundKey::new(&AES_256_GCM, &lraw).expect("32 bytes is valid AES-256 key");
            (Some(lraw), Some(LessSafeKey::new(lunbound)))
        } else {
            (None, None)
        };
        Self {
            raw_key,
            legacy_raw_key,
            key: LessSafeKey::new(unbound),
            legacy_key,
            status,
        }
    }

    /// Returns `true` when the active master key is stored in the OS Keychain / Credential Manager.
    pub fn is_keychain_backed() -> bool {
        Self::load_or_init_master_key().status == VaultKeyStatus::KeychainBacked
    }

    /// Returns the current keychain status for diagnostics and UI warnings.
    pub fn key_status(&self) -> &VaultKeyStatus {
        &self.status
    }

    /// Returns `true` when the user opted in via `UDELER_ALLOW_INSECURE_VAULT=1` (or `true`/`yes`).
    pub fn env_allows_insecure_vault() -> bool {
        std::env::var("UDELER_ALLOW_INSECURE_VAULT")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }

    /// Returns `true` when headless fallback writes are explicitly permitted (via Settings toggle
    /// or `UDELER_ALLOW_INSECURE_VAULT=1`).
    pub fn legacy_key_writes_allowed() -> bool {
        ALLOW_LEGACY_KEY_WRITES.load(Ordering::Relaxed) || Self::env_allows_insecure_vault()
    }

    /// Returns `true` when the Vault is running in `HeadlessFallback` mode (no OS keychain daemon).
    pub fn is_headless_fallback() -> bool {
        matches!(
            Self::load_or_init_master_key().status,
            VaultKeyStatus::HeadlessFallback(_)
        )
    }

    /// Returns a user-visible warning message whenever the OS keychain is not active.
    pub fn warning_message() -> Option<String> {
        match Self::load_or_init_master_key().status {
            VaultKeyStatus::KeychainBacked => None,
            VaultKeyStatus::HeadlessFallback(reason) => {
                if Self::legacy_key_writes_allowed() {
                    Some(format!(
                        "Headless vault fallback active ({}): no OS keychain detected. Tokens and .udeler files use a weaker machine-derived key (obfuscation only, not protected against local attackers).",
                        reason
                    ))
                } else {
                    Some(format!(
                        "No OS keychain backend detected ({}). Saving logins and Vault files is disabled by default. Install gnome-keyring/KWallet, or opt in via Settings → Vault or UDELER_ALLOW_INSECURE_VAULT=1 (uses a weaker machine-derived fallback key — obfuscation only).",
                        reason
                    ))
                }
            }
            VaultKeyStatus::KeychainError(reason) => Some(format!(
                "OS keychain error ({}). Unlock or repair your keychain and restart Udeler Reborn before saving tokens or vault files.",
                reason
            )),
        }
    }

    /// Explicitly opts in/out of writing new vault data under the legacy fallback key in headless
    /// environments with no OS keychain backend. Never bypasses `KeychainError` (locked/corrupt).
    pub fn set_allow_legacy_key_writes(allow: bool) {
        ALLOW_LEGACY_KEY_WRITES.store(allow, Ordering::Relaxed);
    }

    pub fn require_secure_write_key(&self) -> Result<(), String> {
        match &self.status {
            VaultKeyStatus::KeychainBacked => Ok(()),
            VaultKeyStatus::HeadlessFallback(reason) => {
                if Self::legacy_key_writes_allowed() {
                    Ok(())
                } else {
                    Err(format!(
                        "OS keychain backend is unavailable ({}). Refusing to encrypt new data with the weak legacy fallback key. Install an OS keychain (e.g. gnome-keyring/KWallet) or opt in via Settings → Vault / UDELER_ALLOW_INSECURE_VAULT=1.",
                        reason
                    ))
                }
            }
            VaultKeyStatus::KeychainError(reason) => Err(format!(
                "OS keychain error ({}). Refusing to encrypt new data until the keychain is unlocked or repaired.",
                reason
            )),
        }
    }

    /// Fills a fixed-size array with cryptographically secure random bytes from the OS CSPRNG.
    pub fn random_bytes<const N: usize>() -> [u8; N] {
        let rng = SystemRandom::new();
        let mut buf = [0u8; N];
        rng.fill(&mut buf)
            .expect("OS CSPRNG (ring::rand::SystemRandom) failed");
        buf
    }

    fn load_or_init_master_key() -> CachedMasterKey {
        let mut guard = MASTER_KEY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            return cached.clone();
        }

        // Avoid polluting the real developer/CI keychain during `cargo test`
        #[cfg(test)]
        {
            let c = CachedMasterKey {
                raw_key: Self::random_bytes::<32>(),
                status: VaultKeyStatus::KeychainBacked,
            };
            *guard = Some(c.clone());
            c
        }

        #[cfg(not(test))]
        {
            match Self::load_or_create_keychain_master_key() {
                Ok(key) => {
                    let c = CachedMasterKey {
                        raw_key: key,
                        status: VaultKeyStatus::KeychainBacked,
                    };
                    *guard = Some(c.clone());
                    c
                }
                Err(KeychainInitError::NoBackend(reason)) => {
                    tracing::warn!(
                        error = %reason,
                        "No OS keychain backend detected; read-only legacy fallback active (new writes blocked by default)"
                    );
                    let c = CachedMasterKey {
                        raw_key: Self::derive_legacy_machine_key(),
                        status: VaultKeyStatus::HeadlessFallback(reason),
                    };
                    *guard = Some(c.clone());
                    c
                }
                Err(KeychainInitError::TransientOrCorrupt(reason)) => {
                    // Cache the failure for the current session so a locked keychain does not
                    // spam repeated OS unlock dialogs on every Vault::new() call.
                    tracing::error!(
                        error = %reason,
                        "OS keychain access failed; unlock or repair the keychain and restart Udeler Reborn"
                    );
                    let c = CachedMasterKey {
                        raw_key: Self::derive_legacy_machine_key(),
                        status: VaultKeyStatus::KeychainError(reason),
                    };
                    *guard = Some(c.clone());
                    c
                }
            }
        }
    }

    #[cfg(not(test))]
    fn load_or_create_keychain_master_key() -> Result<[u8; 32], KeychainInitError> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
            .map_err(|e| KeychainInitError::NoBackend(format!("keyring init error: {}", e)))?;

        match entry.get_password() {
            Ok(encoded) => match parse_keychain_master_key_b64(&encoded) {
                Ok(key) => return Ok(key),
                Err(reason) => {
                    // NEVER overwrite a malformed/wrong-length keychain value — back it up under a
                    // separate timestamped account and report the error so encrypted data isn't lost.
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let backup_acct = format!("{}-corrupt-{}", KEYRING_ACCOUNT, ts);
                    if let Ok(backup_entry) = keyring::Entry::new(KEYRING_SERVICE, &backup_acct) {
                        let _ = backup_entry.set_password(&encoded);
                    }
                    tracing::error!(
                        backup_account = %backup_acct,
                        reason = %reason,
                        "Stored keychain vault master key is malformed; preserved existing value and refused to regenerate"
                    );
                    return Err(KeychainInitError::TransientOrCorrupt(format!(
                        "corrupt keychain master key ({}); backed up to {}",
                        reason, backup_acct
                    )));
                }
            },
            Err(keyring::Error::NoEntry) => {}
            Err(keyring::Error::NoStorageAccess(e)) => {
                return Err(KeychainInitError::NoBackend(e.to_string()));
            }
            Err(e) => {
                return Err(KeychainInitError::TransientOrCorrupt(format!(
                    "keyring read error: {}",
                    e
                )));
            }
        }

        let new_key = Self::random_bytes::<32>();
        let encoded = BASE64.encode(new_key);
        entry.set_password(&encoded).map_err(|e| match e {
            keyring::Error::NoStorageAccess(inner) => {
                KeychainInitError::NoBackend(inner.to_string())
            }
            other => {
                KeychainInitError::TransientOrCorrupt(format!("keyring write error: {}", other))
            }
        })?;
        Ok(new_key)
    }

    /// Legacy deterministic machine-derived key — cached once per process and kept ONLY for
    /// read-only migration of pre-keychain tokens/files and headless environments.
    fn derive_legacy_machine_key() -> [u8; 32] {
        *LEGACY_KEY_CACHE.get_or_init(|| {
            let mut hasher = Sha256::new();
            hasher.update(LEGACY_SALT);

            if let Some(user_dirs) = directories::UserDirs::new() {
                hasher.update(user_dirs.home_dir().to_string_lossy().as_bytes());
            }

            if let Ok(machine_id) = fs::read_to_string("/etc/machine-id") {
                hasher.update(machine_id.trim().as_bytes());
            } else if let Ok(dbus_id) = fs::read_to_string("/var/lib/dbus/machine-id") {
                hasher.update(dbus_id.trim().as_bytes());
            }

            if let Ok(hostname) = std::env::var("HOSTNAME") {
                hasher.update(hostname.as_bytes());
            }

            let result = hasher.finalize();
            let mut key = [0u8; 32];
            key.copy_from_slice(&result);
            key
        })
    }

    fn hkdf_derive_key(master: &[u8; 32], file_salt: &[u8; 32]) -> LessSafeKey {
        let prk = Salt::new(HKDF_SHA256, file_salt).extract(master);
        let okm = prk
            .expand(&[VAULT_V3_HKDF_INFO], Aes256KeyLen)
            .expect("HKDF expand failed");
        let mut derived = [0u8; 32];
        okm.fill(&mut derived).expect("HKDF fill failed");
        let unbound =
            UnboundKey::new(&AES_256_GCM, &derived).expect("32 bytes is valid AES-256 key");
        derived.zeroize();
        LessSafeKey::new(unbound)
    }

    /// Derives a unique per-file AES-256-GCM key using HKDF-SHA256(master_key, 32-byte salt)
    /// for reading/decrypting existing `.udeler` V3 files.
    pub fn derive_file_key(&self, file_salt: &[u8; 32]) -> FileVaultKey {
        let primary = Self::hkdf_derive_key(&self.raw_key, file_salt);
        let legacy = self
            .legacy_raw_key
            .as_ref()
            .map(|lraw| Self::hkdf_derive_key(lraw, file_salt));
        FileVaultKey { primary, legacy }
    }

    /// Derives a per-file key for encrypting NEW `.udeler` V3 files, refusing to write under the
    /// legacy fallback key unless the OS keychain is active or the user explicitly opted in.
    pub fn derive_file_key_for_write(&self, file_salt: &[u8; 32]) -> Result<FileVaultKey, String> {
        self.require_secure_write_key()?;
        Ok(self.derive_file_key(file_salt))
    }

    /// Encrypts plaintext string using a 96-bit CSPRNG nonce (`ring::rand::SystemRandom`),
    /// returning base64 encoded payload (`nonce || ciphertext || tag`).
    pub fn encrypt(&self, plaintext: &str) -> Result<String, String> {
        self.require_secure_write_key()?;
        let nonce_bytes = Self::random_bytes::<12>();

        let mut in_out = Vec::with_capacity(plaintext.len() + AES_256_GCM.tag_len());
        in_out.extend_from_slice(plaintext.as_bytes());
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::empty(),
                &mut in_out,
            )
            .map_err(|_| "Encryption error".to_string())?;

        let mut combined = Vec::with_capacity(12 + in_out.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&in_out);

        Ok(BASE64.encode(combined))
    }

    /// Decrypts base64 encoded payload (`nonce || ciphertext || tag`).
    /// Transparently tries the legacy machine-derived key if decryption under the OS keychain key fails.
    pub fn decrypt(&self, encrypted_b64: &str) -> Result<String, String> {
        let combined = BASE64
            .decode(encrypted_b64.trim())
            .map_err(|e| format!("Base64 decode error: {}", e))?;

        if combined.len() < 12 + AES_256_GCM.tag_len() {
            return Err("Encrypted payload too short (missing nonce or tag)".into());
        }

        let (nonce_slice, ciphertext) = combined.split_at(12);
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes.copy_from_slice(nonce_slice);

        let mut in_out = ciphertext.to_vec();
        if let Ok(plain) = self.key.open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            &mut in_out,
        ) {
            return String::from_utf8(plain.to_vec())
                .map_err(|e| format!("UTF-8 conversion error: {}", e));
        }

        if let Some(ref legacy) = self.legacy_key {
            let mut retry = ciphertext.to_vec();
            if let Ok(plain) = legacy.open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::empty(),
                &mut retry,
            ) {
                return String::from_utf8(plain.to_vec())
                    .map_err(|e| format!("UTF-8 conversion error: {}", e));
            }
        }

        Err("Decryption error (data may be corrupted or from another machine)".to_string())
    }

    /// Generates a cryptographically random 32-byte per-file salt for Vault V3 HKDF key derivation.
    pub fn random_file_salt_32() -> [u8; 32] {
        Self::random_bytes::<32>()
    }

    /// Generates a cryptographically random 4-byte salt (legacy V2 helper, backed by CSPRNG).
    pub fn random_file_salt() -> [u8; 4] {
        Self::random_bytes::<4>()
    }

    /// Encrypts `buf` in-place (appending the 16-byte GCM authentication tag) with zero extra
    /// heap allocation when `buf` has 16 bytes of spare capacity. Returns the 12-byte nonce.
    pub fn encrypt_chunk_in_place(
        &self,
        buf: &mut Vec<u8>,
        file_salt: [u8; 4],
        chunk_index: u64,
    ) -> Result<[u8; 12], String> {
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[..4].copy_from_slice(&file_salt);
        nonce_bytes[4..].copy_from_slice(&chunk_index.to_le_bytes());

        self.key
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce_bytes), Aad::empty(), buf)
            .map_err(|_| "Encryption error".to_string())?;

        Ok(nonce_bytes)
    }

    /// Decrypts `buf` (ciphertext + 16-byte tag) in-place and truncates `buf` to plaintext length.
    /// Supports seamless fallback to legacy machine-derived keys for older V2 `.udeler` files.
    pub fn decrypt_chunk_in_place(
        &self,
        nonce_bytes: &[u8; 12],
        buf: &mut Vec<u8>,
    ) -> Result<(), String> {
        if let Ok(plain) = self.key.open_in_place(
            Nonce::assume_unique_for_key(*nonce_bytes),
            Aad::empty(),
            buf,
        ) {
            let plain_len = plain.len();
            buf.truncate(plain_len);
            return Ok(());
        }

        if let Some(ref legacy) = self.legacy_key {
            let mut retry = buf.clone();
            if let Ok(plain) = legacy.open_in_place(
                Nonce::assume_unique_for_key(*nonce_bytes),
                Aad::empty(),
                &mut retry,
            ) {
                let plain_len = plain.len();
                retry.truncate(plain_len);
                *buf = retry;
                return Ok(());
            }
        }

        Err("Decryption error (data may be corrupted or from another machine)".to_string())
    }

    /// Encrypts a raw binary chunk using AES-256-GCM without hex/base64 overhead.
    /// Returns `(nonce_12_bytes, ciphertext_with_tag)`.
    pub fn encrypt_chunk(
        &self,
        plaintext: &[u8],
        file_salt: [u8; 4],
        chunk_index: u64,
    ) -> Result<([u8; 12], Vec<u8>), String> {
        let mut buf = Vec::with_capacity(plaintext.len() + AES_256_GCM.tag_len());
        buf.extend_from_slice(plaintext);
        let nonce = self.encrypt_chunk_in_place(&mut buf, file_salt, chunk_index)?;
        Ok((nonce, buf))
    }

    /// Decrypts a raw binary chunk encrypted by `encrypt_chunk`.
    pub fn decrypt_chunk(
        &self,
        nonce_bytes: &[u8; 12],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut buf = ciphertext.to_vec();
        self.decrypt_chunk_in_place(nonce_bytes, &mut buf)?;
        Ok(buf)
    }

    /// Returns standard storage path for Udeler configuration, enforcing private `0o700`
    /// directory permissions on Unix so other local users cannot access config or vault files.
    pub fn get_storage_path() -> PathBuf {
        let dir = if let Some(proj_dirs) =
            directories::ProjectDirs::from("com", "udeler", "Udeler-Reborn")
        {
            proj_dirs.config_dir().to_path_buf()
        } else {
            PathBuf::from(".udeler")
        };
        let _ = fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        dir
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.raw_key.zeroize();
        if let Some(ref mut lraw) = self.legacy_raw_key {
            lraw.zeroize();
        }
    }
}

impl Default for Vault {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vault_encrypt_decrypt_and_random_nonces() {
        let vault = Vault::new();
        let secret = "my_super_secret_udemy_token_1234567890";
        let enc1 = vault.encrypt(secret).expect("encrypt 1 succeeded");
        let enc2 = vault.encrypt(secret).expect("encrypt 2 succeeded");
        assert_ne!(secret, enc1);
        // Back-to-back encryptions of identical plaintext MUST produce distinct random nonces
        assert_ne!(enc1, enc2);

        assert_eq!(vault.decrypt(&enc1).expect("decrypt 1"), secret);
        assert_eq!(vault.decrypt(&enc2).expect("decrypt 2"), secret);
    }

    #[test]
    fn test_vault_v3_per_file_hkdf_key_isolation() {
        let vault = Vault::new();
        let salt_a = Vault::random_file_salt_32();
        let salt_b = Vault::random_file_salt_32();
        assert_ne!(salt_a, salt_b);

        let key_a = vault.derive_file_key(&salt_a);
        let key_b = vault.derive_file_key(&salt_b);

        let mut buf_a = b"identical video chunk bytes".to_vec();
        let mut buf_b = b"identical video chunk bytes".to_vec();
        let nonce_a = key_a.encrypt_chunk_in_place(&mut buf_a, 0, true).unwrap();
        let nonce_b = key_b.encrypt_chunk_in_place(&mut buf_b, 0, true).unwrap();

        // Same chunk index 0 produces completely different ciphertexts under distinct HKDF file keys
        assert_ne!(buf_a, buf_b);
        // Cross-file key MUST fail authentication
        let mut wrong = buf_a.clone();
        assert!(key_b
            .decrypt_chunk_in_place(&nonce_a, &mut wrong, 0, true)
            .is_err());
        // Wrong chunk index (reordering/duplication) MUST fail authentication
        let mut reordered = buf_a.clone();
        assert!(key_a
            .decrypt_chunk_in_place(&nonce_a, &mut reordered, 1, true)
            .is_err());
        // Wrong final-chunk flag (truncation at chunk boundary) MUST fail authentication
        let mut wrong_final = buf_a.clone();
        assert!(key_a
            .decrypt_chunk_in_place(&nonce_a, &mut wrong_final, 0, false)
            .is_err());

        key_a
            .decrypt_chunk_in_place(&nonce_a, &mut buf_a, 0, true)
            .unwrap();
        key_b
            .decrypt_chunk_in_place(&nonce_b, &mut buf_b, 0, true)
            .unwrap();
        assert_eq!(buf_a, b"identical video chunk bytes");
        assert_eq!(buf_b, b"identical video chunk bytes");
    }

    #[test]
    fn test_vault_legacy_key_fallback_decrypt() {
        let vault = Vault::new();
        let legacy_raw = Vault::derive_legacy_machine_key();
        let legacy_key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &legacy_raw).unwrap());
        let nonce = [7u8; 12];
        let mut in_out = b"legacy_token_abc".to_vec();
        legacy_key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::empty(),
                &mut in_out,
            )
            .unwrap();
        let mut combined = nonce.to_vec();
        combined.extend_from_slice(&in_out);
        let b64 = BASE64.encode(combined);

        assert_eq!(
            vault.decrypt(&b64).expect("legacy fallback"),
            "legacy_token_abc"
        );
    }

    #[test]
    fn test_vault_nist_aes256_gcm_compatibility() {
        // Verify standard NIST SP 800-38D AES-256-GCM vector (key=0, nonce=0, empty pt)
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &[0u8; 32]).unwrap());
        let mut buf = Vec::new();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key([0u8; 12]),
            Aad::empty(),
            &mut buf,
        )
        .unwrap();
        let expected_tag: [u8; 16] = [
            0x53, 0x0f, 0x8a, 0xfb, 0xc7, 0x45, 0x36, 0xb9, 0xa9, 0x63, 0xb4, 0xf1, 0xc4, 0xcb,
            0x73, 0x8b,
        ];
        assert_eq!(buf.as_slice(), &expected_tag);
    }

    #[test]
    fn test_ed25519_release_signature_verification() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_hex: String = key_pair
            .public_key()
            .as_ref()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();

        let msg = b"a".repeat(64);
        let sig_b64 = BASE64.encode(key_pair.sign(&msg).as_ref());
        assert!(verify_ed25519_signature(&pub_hex, &msg, &sig_b64).is_ok());
        // Tampered payload MUST fail verification
        assert!(verify_ed25519_signature(&pub_hex, b"tampered", &sig_b64).is_err());
    }

    #[test]
    fn test_corrupt_keychain_value_rejected_and_legacy_writes_blocked_by_default() {
        // Malformed / wrong-length keychain values must be rejected (never silently regenerated)
        assert!(parse_keychain_master_key_b64("not!!base64").is_err());
        assert!(parse_keychain_master_key_b64(&BASE64.encode([1u8; 16])).is_err());
        assert!(parse_keychain_master_key_b64(&BASE64.encode([2u8; 32])).is_ok());

        // Vault in KeychainError or HeadlessFallback MUST refuse writes by default
        Vault::set_allow_legacy_key_writes(false);
        let err_vault = Vault::from_key_and_status(
            Vault::derive_legacy_machine_key(),
            VaultKeyStatus::KeychainError("locked".into()),
        );
        assert!(err_vault.encrypt("token").is_err());
        assert!(err_vault
            .derive_file_key_for_write(&Vault::random_file_salt_32())
            .is_err());

        let headless_vault = Vault::from_key_and_status(
            Vault::derive_legacy_machine_key(),
            VaultKeyStatus::HeadlessFallback("no secret service".into()),
        );
        assert!(headless_vault.encrypt("token").is_err());

        // Opting in allows HeadlessFallback writes, but STILL refuses KeychainError writes
        Vault::set_allow_legacy_key_writes(true);
        assert!(headless_vault.encrypt("token").is_ok());
        assert!(err_vault.encrypt("token").is_err());
        Vault::set_allow_legacy_key_writes(false);
    }
}
