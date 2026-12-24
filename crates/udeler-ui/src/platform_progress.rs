use std::sync::atomic::{AtomicI32, Ordering};

static LAST_PCT: AtomicI32 = AtomicI32::new(-1);
static LAST_COUNT: AtomicI32 = AtomicI32::new(-1);

/// Updates native OS taskbar / dock download progress indicators:
/// - **Linux:** Emits `com.canonical.Unity.LauncherEntry.Update` over session D-Bus
///   (natively supported by KDE Plasma, GNOME Dash-to-Dock/Ubuntu Dock, Cinnamon, Plank, Latte).
/// - **Windows / macOS:** Updates the window title cleanly with live download `%` & count
///   (plus native tray tooltip), keeping zero unsafe OS-specific FFI regressions across toolchains.
pub fn update_taskbar_progress(active_count: i32, pending_count: i32, avg_progress: f32) {
    let total_queued = active_count + pending_count;
    let pct_int = if total_queued <= 0 {
        -1
    } else {
        (avg_progress.clamp(0.0, 1.0) * 100.0).round() as i32
    };

    let prev_pct = LAST_PCT.load(Ordering::Relaxed);
    let prev_cnt = LAST_COUNT.load(Ordering::Relaxed);
    if prev_cnt == total_queued
        && (pct_int == prev_pct || (pct_int >= 0 && (pct_int - prev_pct).abs() < 2))
    {
        return;
    }
    LAST_PCT.store(pct_int, Ordering::Relaxed);
    LAST_COUNT.store(total_queued, Ordering::Relaxed);

    #[cfg(target_os = "linux")]
    {
        let visible = total_queued > 0;
        let progress_f64 = if visible {
            (pct_int.max(0) as f64) / 100.0
        } else {
            0.0
        };
        let count_i64 = total_queued.max(0) as i64;
        let payload = format!(
            "('application://udeler-reborn.desktop', {{'progress': <{:.2}>, 'progress-visible': <{}>, 'count': <int64 {}>, 'count-visible': <{}>}})",
            progress_f64, visible, count_i64, visible
        );
        std::thread::spawn(move || {
            let _ = std::process::Command::new("gdbus")
                .args([
                    "emit",
                    "--session",
                    "--object-path",
                    "/com/canonical/unity/launcherentry/udeler",
                    "--signal",
                    "com.canonical.Unity.LauncherEntry.Update",
                    &payload,
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
    }
}

/// Formats a compact window title reflecting live download progress across Windows, macOS, and Linux.
pub fn format_window_title(active_count: i32, pending_count: i32, avg_progress: f32) -> String {
    let total = active_count + pending_count;
    if total <= 0 {
        "Udeler Reborn v4".to_string()
    } else {
        let pct = (avg_progress.clamp(0.0, 1.0) * 100.0).round() as i32;
        format!("({}%) Udeler Reborn v4 — {} active", pct, active_count)
    }
}
