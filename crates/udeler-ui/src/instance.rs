use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const PING_CMD: &str = "UDELER_SHOW\n";
const ACK_RESP: &str = "UDELER_OK\n";

fn default_lock_file() -> PathBuf {
    udeler_core::vault::Vault::get_storage_path().join("instance.port")
}

/// Checks if an existing Udeler Reborn instance is running and asks it to raise its window.
/// Returns `true` if an existing instance acknowledged and this process should exit.
pub fn try_activate_existing() -> bool {
    try_activate_at(&default_lock_file())
}

fn try_activate_at(lock_file: &PathBuf) -> bool {
    let Ok(raw) = fs::read_to_string(lock_file) else {
        return false;
    };
    let Ok(port) = raw.trim().parse::<u16>() else {
        return false;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    if stream.write_all(PING_CMD.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).is_ok() && line.trim() == ACK_RESP.trim()
}

/// Keeps a lightweight loopback listener active for the lifetime of the app so a second
/// launch immediately focuses this window (even if hidden in the system tray).
pub struct InstanceGuard {
    lock_file: PathBuf,
    stop_flag: Arc<AtomicBool>,
    port: u16,
}

impl InstanceGuard {
    pub fn start<F>(on_activate: F) -> Option<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::start_at(default_lock_file(), on_activate)
    }

    fn start_at<F>(lock_file: PathBuf, on_activate: F) -> Option<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Some(parent) = lock_file.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let _ = listener.set_nonblocking(true);
        let _ = fs::write(&lock_file, port.to_string());

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = stop_flag.clone();
        let cb = Arc::new(on_activate);

        std::thread::Builder::new()
            .name("udeler-single-instance".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // On macOS/BSD, accepted sockets inherit O_NONBLOCK from the listener;
                            // reset to blocking mode so read_line respects read_timeout instead of
                            // immediately failing with WouldBlock.
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap_or(stream));
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_ok() && line.trim() == PING_CMD.trim()
                            {
                                let mut inner = reader.into_inner();
                                let _ = inner.write_all(ACK_RESP.as_bytes());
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
            lock_file,
            stop_flag,
            port,
        })
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        // Only remove lock file if it still points to our own port
        if let Ok(raw) = fs::read_to_string(&self.lock_file) {
            if raw.trim().parse::<u16>().ok() == Some(self.port) {
                let _ = fs::remove_file(&self.lock_file);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_single_instance_activation_roundtrip() {
        let lock = std::env::temp_dir().join("udeler_single_instance_test.port");
        let _ = fs::remove_file(&lock);
        assert!(!try_activate_at(&lock));

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let guard = InstanceGuard::start_at(lock.clone(), move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        })
        .expect("guard should start");

        assert!(try_activate_at(&lock));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        drop(guard);
        assert!(!lock.exists());
    }
}
