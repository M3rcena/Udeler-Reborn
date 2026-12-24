use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub const MENU_SHOW_ID: &str = "udeler_tray_show";
pub const MENU_TOGGLE_PAUSE_ID: &str = "udeler_tray_toggle_pause";
pub const MENU_QUIT_ID: &str = "udeler_tray_quit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    TogglePause,
    QuitApp,
}

#[derive(Debug, Clone)]
pub struct TrayLabels {
    pub show: String,
    pub pause: String,
    pub resume: String,
    pub quit: String,
    pub active_word: String,
    pub queued_word: String,
    pub paused_word: String,
}

impl Default for TrayLabels {
    fn default() -> Self {
        Self {
            show: "Show Udeler Reborn".to_string(),
            pause: "Pause Downloads".to_string(),
            resume: "Resume Downloads".to_string(),
            quit: "Quit Udeler Reborn".to_string(),
            active_word: "active".to_string(),
            queued_word: "queued".to_string(),
            paused_word: "Paused".to_string(),
        }
    }
}

struct TrayHolder {
    tray: TrayIcon,
    show_item: MenuItem,
    pause_item: MenuItem,
    quit_item: MenuItem,
    is_paused: bool,
    labels: TrayLabels,
}

thread_local! {
    static TRAY_INSTANCE: RefCell<Option<TrayHolder>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub struct TrayState {
    available: Arc<AtomicBool>,
    allow_quit: Arc<AtomicBool>,
}

impl Default for TrayState {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayState {
    pub fn new() -> Self {
        Self {
            available: Arc::new(AtomicBool::new(false)),
            allow_quit: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    pub fn mark_allow_quit(&self) {
        self.allow_quit.store(true, Ordering::Relaxed);
    }

    pub fn is_quit_allowed(&self) -> bool {
        self.allow_quit.load(Ordering::Relaxed)
    }

    /// Must be called on the main UI thread once the Slint event loop is running
    /// (required on macOS AppKit & Windows Win32; uses KSNI D-Bus worker on Linux).
    pub fn init_on_main_thread<F>(
        &self,
        initial_theme_preset: usize,
        initial_labels: TrayLabels,
        on_action: F,
    ) where
        F: Fn(TrayAction) + Send + Sync + 'static,
    {
        let cb = Arc::new(on_action);

        let cb_menu = cb.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let id = event.id.0.as_str();
            if id == MENU_SHOW_ID {
                cb_menu(TrayAction::ShowWindow);
            } else if id == MENU_TOGGLE_PAUSE_ID {
                cb_menu(TrayAction::TogglePause);
            } else if id == MENU_QUIT_ID {
                cb_menu(TrayAction::QuitApp);
            }
        })));

        let cb_icon = cb;
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                cb_icon(TrayAction::ShowWindow);
            }
            _ => {}
        }));

        let show_item = MenuItem::with_id(MENU_SHOW_ID, &initial_labels.show, true, None);
        let pause_item = MenuItem::with_id(MENU_TOGGLE_PAUSE_ID, &initial_labels.pause, true, None);
        let sep = PredefinedMenuItem::separator();
        let quit_item = MenuItem::with_id(MENU_QUIT_ID, &initial_labels.quit, true, None);

        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&pause_item);
        let _ = menu.append(&sep);
        let _ = menu.append(&quit_item);

        let icon = match build_brand_icon(initial_theme_preset) {
            Ok(i) => i,
            Err(e) => {
                tracing::warn!("Failed to build system tray icon: {}", e);
                return;
            }
        };

        match TrayIconBuilder::new()
            .with_tooltip("Udeler Reborn")
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .build()
        {
            Ok(tray) => {
                tracing::info!("System tray icon initialized");
                self.available.store(true, Ordering::Relaxed);
                TRAY_INSTANCE.with(|slot| {
                    *slot.borrow_mut() = Some(TrayHolder {
                        tray,
                        show_item,
                        pause_item,
                        quit_item,
                        is_paused: false,
                        labels: initial_labels,
                    });
                });
            }
            Err(e) => {
                tracing::warn!(
                    "System tray unavailable on this desktop environment (will fall back to minimize): {}",
                    e
                );
                self.available.store(false, Ordering::Relaxed);
            }
        }
    }

    /// Updates localized tray menu item labels dynamically when language changes (call on main thread).
    pub fn update_labels_on_main_thread(labels: TrayLabels) {
        TRAY_INSTANCE.with(|slot| {
            if let Some(holder) = slot.borrow_mut().as_mut() {
                holder.show_item.set_text(&labels.show);
                holder.pause_item.set_text(if holder.is_paused {
                    &labels.resume
                } else {
                    &labels.pause
                });
                holder.quit_item.set_text(&labels.quit);
                holder.labels = labels;
            }
        });
    }

    /// Updates the tray icon colors to match the active color theme preset (call on main thread).
    pub fn update_theme_on_main_thread(theme_preset: usize) {
        if let Ok(icon) = build_brand_icon(theme_preset) {
            TRAY_INSTANCE.with(|slot| {
                if let Some(holder) = slot.borrow().as_ref() {
                    let _ = holder.tray.set_icon(Some(icon));
                }
            });
        }
    }

    /// Updates tray tooltip and Pause/Resume menu label (call on main thread).
    pub fn update_status_on_main_thread(
        active: i32,
        pending: i32,
        speed_text: &str,
        is_paused: bool,
    ) {
        TRAY_INSTANCE.with(|slot| {
            if let Some(holder) = slot.borrow_mut().as_mut() {
                if holder.is_paused != is_paused {
                    holder.is_paused = is_paused;
                    holder.pause_item.set_text(if is_paused {
                        &holder.labels.resume
                    } else {
                        &holder.labels.pause
                    });
                }
                let tip = if is_paused && (active > 0 || pending > 0) {
                    format!(
                        "Udeler Reborn — {} ({} {})",
                        holder.labels.paused_word,
                        active + pending,
                        holder.labels.queued_word
                    )
                } else if active > 0 {
                    format!(
                        "Udeler Reborn — {} {}, {} {} ({})",
                        active,
                        holder.labels.active_word,
                        pending,
                        holder.labels.queued_word,
                        speed_text
                    )
                } else if pending > 0 {
                    format!("Udeler Reborn — {} {}", pending, holder.labels.queued_word)
                } else {
                    "Udeler Reborn".to_string()
                };
                let _ = holder.tray.set_tooltip(Some(tip));
            }
        });
    }

    /// Drops the tray icon cleanly before process exit (call on main thread).
    pub fn destroy_on_main_thread() {
        TRAY_INSTANCE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

fn theme_gradient_rgb(preset: usize) -> ([u8; 3], [u8; 3]) {
    match preset {
        1 => ([0x00, 0xE5, 0xFF], [0x25, 0x63, 0xEB]), // Ocean Blue
        2 => ([0x6E, 0xE7, 0xB7], [0x05, 0x96, 0x69]), // Emerald
        3 => ([0xFD, 0xA4, 0xAF], [0xE1, 0x1D, 0x48]), // Crimson Rose
        4 => ([0xFD, 0xE0, 0x47], [0xEA, 0x58, 0x0C]), // Amber Gold
        _ => ([0x00, 0xE5, 0xFF], [0xB4, 0x00, 0xFF]), // Cyber Purple/Cyan
    }
}

/// Renders a crisp 32x32 RGBA Udeler Reborn icon (dark rounded tile + gradient 'U' emblem)
/// in pure Rust with zero external image decoding crates.
pub fn generate_brand_rgba(theme_preset: usize) -> (Vec<u8>, u32, u32) {
    const SIZE: u32 = 32;
    let (c1, c2) = theme_gradient_rgb(theme_preset);
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = (x as f32) + 0.5;
            let fy = (y as f32) + 0.5;

            // Rounded square background SDF (center 16,16, half-extent 14.5, corner radius 7.0)
            let qx = (fx - 16.0).abs() - 7.5;
            let qy = (fy - 16.0).abs() - 7.5;
            let bg_dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - 7.0;
            let bg_alpha = (0.5 - bg_dist).clamp(0.0, 1.0);

            if bg_alpha <= 0.0 {
                continue;
            }

            // Center U arc SDF: left bar x=10.5 y=8.5..18.0, right bar x=21.5 y=8.5..18.0,
            // bottom semicircle centered at (16.0, 18.0) radius 5.5, stroke radius 2.25
            let d_left = (fx - 10.5).hypot(fy - fy.clamp(8.5, 18.0));
            let d_right = (fx - 21.5).hypot(fy - fy.clamp(8.5, 18.0));
            let d_arc = if fy >= 18.0 {
                ((fx - 16.0).hypot(fy - 18.0) - 5.5).abs()
            } else {
                100.0
            };
            let u_dist = d_left.min(d_right).min(d_arc) - 2.25;
            let u_alpha = (0.5 - u_dist).clamp(0.0, 1.0);

            // Soft radial glow behind the U emblem
            let glow_r = (fx - 16.0).hypot(fy - 16.0) / 14.0;
            let glow = (1.0 - glow_r).clamp(0.0, 1.0).powi(2) * 0.28;

            // Horizontal theme gradient
            let t = ((fx - 7.0) / 18.0).clamp(0.0, 1.0);
            let gr = c1[0] as f32 + (c2[0] as f32 - c1[0] as f32) * t;
            let gg = c1[1] as f32 + (c2[1] as f32 - c1[1] as f32) * t;
            let gb = c1[2] as f32 + (c2[2] as f32 - c1[2] as f32) * t;

            // Dark obsidian background (#0b0c12) + subtle glow + crisp U foreground
            let br = 11.0 + gr * glow;
            let bg = 12.0 + gg * glow;
            let bb = 18.0 + gb * glow;

            let out_r = (br * (1.0 - u_alpha) + gr * u_alpha).clamp(0.0, 255.0) as u8;
            let out_g = (bg * (1.0 - u_alpha) + gg * u_alpha).clamp(0.0, 255.0) as u8;
            let out_b = (bb * (1.0 - u_alpha) + gb * u_alpha).clamp(0.0, 255.0) as u8;
            let out_a = (bg_alpha * 255.0).clamp(0.0, 255.0) as u8;

            let idx = ((y * SIZE + x) * 4) as usize;
            rgba[idx] = out_r;
            rgba[idx + 1] = out_g;
            rgba[idx + 2] = out_b;
            rgba[idx + 3] = out_a;
        }
    }

    (rgba, SIZE, SIZE)
}

fn build_brand_icon(theme_preset: usize) -> Result<Icon, tray_icon::BadIcon> {
    let (rgba, w, h) = generate_brand_rgba(theme_preset);
    Icon::from_rgba(rgba, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_brand_rgba_valid_and_theme_distinct() {
        let (cyber, w, h) = generate_brand_rgba(0);
        let (emerald, _, _) = generate_brand_rgba(2);
        assert_eq!(w, 32);
        assert_eq!(h, 32);
        assert_eq!(cyber.len(), (32 * 32 * 4) as usize);
        assert_ne!(
            cyber, emerald,
            "Different theme presets must tint tray icon"
        );
        assert!(build_brand_icon(0).is_ok());
    }
}
