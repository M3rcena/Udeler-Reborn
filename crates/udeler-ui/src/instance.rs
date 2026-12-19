use std::fs::{self, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const PING_PREFIX: &str = "UDELER_SHOW ";
const ACK_PREFIX: &str = "UDELER_OK ";

fn default_port_file() -> PathBuf {
    udeler_core::vault::Vault::get_storage_path().join("instance.port")
}

fn os_lock_path_for(port_file: &Path) -> PathBuf {
    port_file.with_extension("lock")
}

fn generate_instance_secret() -> String {
    udeler_core::vault::Vault::random_bytes::<32>()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

fn parse_port_and_secret(raw: &str) -> Option<(u16, String)> {
    let mut parts = raw.split_whitespace();
    let port: u16 = parts.next()?.parse().ok()?;
    let secret = parts.next()?.trim().to_string();
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((port, secret))
}

/// Checks if an existing Udeler Reborn instance holds the OS exclusive lock and asks it to raise
/// its window using its per-instance 256-bit secret.
/// Returns `true` if an existing live instance authenticated and acknowledged.
pub fn try_activate_existing() -> bool {
    try_activate_at(&default_port_file())
}

fn try_activate_at(port_file: &Path) -> bool {
    let lock_path = os_lock_path_for(port_file);

    // 1. Check the OS exclusive lock FIRST: if the lock file is missing or unlocked, no live
    //    Udeler instance is running — never connect to a potentially stale port owned by another app.
    let Ok(lock_meta) = fs::symlink_metadata(&lock_path) else {
        return false;
    };
    if lock_meta.file_type().is_symlink() || !lock_meta.file_type().is_file() {
        return false;
    }
    let Ok(lock_file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return false;
    };
    match lock_file.try_lock() {
        Ok(()) => {
            // We acquired the lock -> no live instance exists (stale files left behind by a crash)
            let _ = lock_file.unlock();
            return false;
        }
        Err(TryLockError::WouldBlock) => {
            // Another live Udeler process holds the exclusive OS lock; proceed to signal it
        }
        Err(_) => return false,
    }

    // 2. Read the private `instance.port` (`<port> <secret>`), rejecting symlinks
    let Ok(meta) = fs::symlink_metadata(port_file) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(port_file) else {
        return false;
    };
    let Some((port, secret)) = parse_port_and_secret(&raw) else {
        return false;
    };

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let ping = format!("{}{}\n", PING_PREFIX, secret);
    if stream.write_all(ping.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    let expected_ack = format!("{}{}", ACK_PREFIX, secret);
    udeler_core::vault::constant_time_eq(line.trim().as_bytes(), expected_ack.as_bytes())
}

/// Holds an OS-level exclusive file lock and an authenticated loopback listener for the lifetime
/// of the app so simultaneous launches cannot race and a second launch focuses this window.
pub struct InstanceGuard {
    port_file: PathBuf,
    _lock_handle: fs::File,
    stop_flag: Arc<AtomicBool>,
    port: u16,
    secret: String,
}

impl InstanceGuard {
    pub fn start<F>(on_activate: F) -> Option<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::start_at(default_port_file(), on_activate)
    }

    fn start_at<F>(port_file: PathBuf, on_activate: F) -> Option<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Some(parent) = port_file.parent() {
            let existed = parent.exists();
            let _ = fs::create_dir_all(parent);
            #[cfg(unix)]
            if !existed {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }

        // 1. Atomically acquire an OS-level exclusive lock on `instance.lock` so two simultaneous
        //    launches can never both succeed.
        let lock_path = os_lock_path_for(&port_file);
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if meta.file_type().is_symlink() {
                return None;
            }
        }
        let mut lock_opts = fs::OpenOptions::new();
        lock_opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.mode(0o600);
        }
        let lock_handle = lock_opts.open(&lock_path).ok()?;
        if lock_handle.try_lock().is_err() {
            return None;
        }

        // 2. Bind ephemeral loopback listener and generate a per-instance 256-bit secret
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let _ = listener.set_nonblocking(true);
        let secret = generate_instance_secret();

        // 3. Refuse to overwrite a symlink; atomically write `<port> <secret>` with mode `0600`
        if let Ok(meta) = fs::symlink_metadata(&port_file) {
            if meta.file_type().is_symlink() {
                return None;
            }
        }
        let rand_suffix: u64 = u64::from_le_bytes(udeler_core::vault::Vault::random_bytes::<8>());
        let tmp_port =
            port_file.with_extension(format!("{}.{}.tmp", std::process::id(), rand_suffix));
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let payload = format!("{} {}", port, secret);
        if let Ok(mut f) = opts.open(&tmp_port) {
            if f.write_all(payload.as_bytes()).is_ok() && f.sync_all().is_ok() {
                drop(f);
                if fs::rename(&tmp_port, &port_file).is_err() {
                    let _ = fs::remove_file(&tmp_port);
                    return None;
                }
            } else {
                drop(f);
                let _ = fs::remove_file(&tmp_port);
                return None;
            }
        } else {
            return None;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_flag.clone();
        let expected_ping = format!("{}{}", PING_PREFIX, secret);
        let ack_line = format!("{}{}\n", ACK_PREFIX, secret);
        let cb = Arc::new(on_activate);

        std::thread::Builder::new()
            .name("udeler-single-instance".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // On macOS/BSD, accepted sockets inherit O_NONBLOCK from the listener;
                            // reset to blocking mode so read_line respects read_timeout.
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap_or(stream));
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_ok()
                                && udeler_core::vault::constant_time_eq(
                                    line.trim().as_bytes(),
                                    expected_ping.as_bytes(),
                                )
                            {
                                let mut inner = reader.into_inner();
                                let _ = inner.write_all(ack_line.as_bytes());
                                let _ = inner.flush();
                                cb();
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            })
            .ok()?;

        Some(Self {
            port_file,
            _lock_handle: lock_handle,
            stop_flag,
            port,
            secret,
        })
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        // Only remove port file if it is a regular file matching our own port & secret
        if let Ok(meta) = fs::symlink_metadata(&self.port_file) {
            if meta.file_type().is_file() {
                if let Ok(raw) = fs::read_to_string(&self.port_file) {
                    if let Some((p, s)) = parse_port_and_secret(&raw) {
                        if p == self.port
                            && udeler_core::vault::constant_time_eq(
                                s.as_bytes(),
                                self.secret.as_bytes(),
                            )
                        {
                            let _ = fs::remove_file(&self.port_file);
                        }
                    }
                }
            }
        }
        // OS automatically releases `_lock_handle` exclusive lock when dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_single_instance_activation_roundtrip() {
        let rand_id = u64::from_le_bytes(udeler_core::vault::Vault::random_bytes::<8>());
        let dir = std::env::temp_dir().join(format!(
            "udeler_single_instance_test_{}_{}",
            std::process::id(),
            rand_id
        ));
        let _ = fs::create_dir_all(&dir);
        let port_file = dir.join("instance.port");
        assert!(!try_activate_at(&port_file));

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let guard = InstanceGuard::start_at(port_file.clone(), move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        })
        .expect("guard should start");

        // Second simultaneous launch MUST fail to acquire the OS exclusive lock
        assert!(InstanceGuard::start_at(port_file.clone(), || {}).is_none());

        // Authenticated activation succeeds
        assert!(try_activate_at(&port_file));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        drop(guard);
        assert!(!port_file.exists());

        // Stale port file with no held OS lock MUST NOT trigger activation
        let bogus_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bogus_port = bogus_listener.local_addr().unwrap().port();
        fs::write(&port_file, format!("{} {}", bogus_port, "a".repeat(64))).unwrap();
        assert!(!try_activate_at(&port_file));

        let _ = fs::remove_dir_all(&dir);
    }
}
