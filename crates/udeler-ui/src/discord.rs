use discord_rich_presence::{
    activity::{Activity, Assets, Button, Timestamps},
    DiscordIpc, DiscordIpcClient,
};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub const DISCORD_APP_ID: &str = "1560723113468239942";
pub const WEBSITE_BUTTON_LABEL: &str = "Get Udeler Reborn";
pub const WEBSITE_BUTTON_URL: &str = "https://udeler-reborn.ddns.net/";
pub const GITHUB_BUTTON_LABEL: &str = "View on GitHub";
pub const GITHUB_BUTTON_URL: &str = "https://github.com/M3rcena/Udeler-Reborn";
pub const UDEMY_ASSET_KEY: &str = "udemy";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresenceActivity {
    SignedOut,
    BrowsingCourses {
        course_count: usize,
    },
    ViewingCurriculum {
        course_title: String,
    },
    Downloading {
        course_title: String,
        active_count: i32,
        pending_count: i32,
        speed_text: String,
        is_paused: bool,
        waiting_schedule: bool,
    },
    BrowsingOffline {
        offline_course_count: usize,
    },
    StudyingOffline {
        course_title: String,
        lesson_title: String,
    },
    InSettings,
}

#[derive(Debug, Clone)]
enum DiscordCommand {
    UpdateConfig { enabled: bool, privacy_mode: bool },
    UpdateTheme(usize),
    UpdateBusiness(bool),
    UpdateActivity(PresenceActivity),
    Shutdown,
}

#[derive(Clone)]
pub struct DiscordPresenceHandle {
    tx: Sender<DiscordCommand>,
}

impl DiscordPresenceHandle {
    pub fn spawn(
        initial_enabled: bool,
        initial_privacy: bool,
        initial_theme_preset: usize,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<DiscordCommand>();

        std::thread::Builder::new()
            .name("udeler-discord-rpc".to_string())
            .spawn(move || {
                run_discord_worker(rx, initial_enabled, initial_privacy, initial_theme_preset);
            })
            .ok();

        Self { tx }
    }

    pub fn set_config(&self, enabled: bool, privacy_mode: bool) {
        let _ = self.tx.send(DiscordCommand::UpdateConfig {
            enabled,
            privacy_mode,
        });
    }

    pub fn set_theme(&self, theme_preset: usize) {
        let _ = self.tx.send(DiscordCommand::UpdateTheme(theme_preset));
    }

    pub fn set_business(&self, is_business: bool) {
        let _ = self.tx.send(DiscordCommand::UpdateBusiness(is_business));
    }

    pub fn set_activity(&self, activity: PresenceActivity) {
        let _ = self.tx.send(DiscordCommand::UpdateActivity(activity));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(DiscordCommand::Shutdown);
    }
}

/// Maps `Theme.preset` (0..4) to the uploaded Discord Art Asset key and tooltip label.
pub fn theme_asset(preset: usize) -> (&'static str, &'static str) {
    match preset {
        1 => ("udeler_ocean", "Udeler Reborn • Ocean Blue"),
        2 => ("udeler_emerald", "Udeler Reborn • Emerald"),
        3 => ("udeler_crimson", "Udeler Reborn • Crimson Rose"),
        4 => ("udeler_amber", "Udeler Reborn • Amber Gold"),
        _ => ("udeler_cyber", "Udeler Reborn • Cyber"),
    }
}

/// Truncates a string to at most `max_chars` Unicode characters (Discord enforces a 128-byte cap).
pub fn clamp_rpc_text(input: &str, max_chars: usize) -> String {
    let trimmed = input.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// Formats `(details, state)` lines for Discord Rich Presence, honoring Privacy Mode.
pub fn format_presence_lines(activity: &PresenceActivity, privacy_mode: bool) -> (String, String) {
    match activity {
        PresenceActivity::SignedOut => (
            "Launching Udeler Reborn".to_string(),
            "Preparing offline library".to_string(),
        ),
        PresenceActivity::BrowsingCourses { course_count } => (
            "Browsing Enrolled Courses".to_string(),
            if *course_count > 0 {
                format!("{} courses in library", course_count)
            } else {
                "Exploring Udemy courses".to_string()
            },
        ),
        PresenceActivity::ViewingCurriculum { course_title } => {
            if privacy_mode || course_title.trim().is_empty() {
                (
                    "Inspecting Course Curriculum".to_string(),
                    "Selecting lectures to save".to_string(),
                )
            } else {
                (
                    clamp_rpc_text(&format!("Viewing: {}", course_title), 115),
                    "Browsing course curriculum".to_string(),
                )
            }
        }
        PresenceActivity::Downloading {
            course_title,
            active_count,
            pending_count,
            speed_text,
            is_paused,
            waiting_schedule,
        } => {
            let details = if *waiting_schedule {
                "Waiting for Download Schedule".to_string()
            } else if *is_paused {
                "Downloads Paused".to_string()
            } else if privacy_mode || course_title.trim().is_empty() {
                "Downloading Udemy Courses".to_string()
            } else {
                clamp_rpc_text(&format!("Downloading: {}", course_title), 115)
            };

            let state = if *waiting_schedule {
                format!("{} lecture(s) scheduled", active_count + pending_count)
            } else if *is_paused {
                format!("{} lecture(s) queued", active_count + pending_count)
            } else if *pending_count > 0 {
                format!(
                    "{} active • {} queued • {}",
                    (*active_count).max(1),
                    pending_count,
                    speed_text
                )
            } else {
                format!("{} active • {}", (*active_count).max(1), speed_text)
            };

            (details, clamp_rpc_text(&state, 115))
        }
        PresenceActivity::BrowsingOffline {
            offline_course_count,
        } => (
            "Browsing Offline Library".to_string(),
            if *offline_course_count > 0 {
                format!("{} course(s) saved locally", offline_course_count)
            } else {
                "Managing offline courses".to_string()
            },
        ),
        PresenceActivity::StudyingOffline {
            course_title,
            lesson_title,
        } => {
            if privacy_mode {
                (
                    "Studying Offline".to_string(),
                    "Watching a saved Udemy course".to_string(),
                )
            } else {
                let d = if course_title.trim().is_empty() {
                    "Studying Offline".to_string()
                } else {
                    clamp_rpc_text(&format!("Studying: {}", course_title), 115)
                };
                let s = if lesson_title.trim().is_empty() {
                    "Offline Library".to_string()
                } else {
                    clamp_rpc_text(lesson_title, 115)
                };
                (d, s)
            }
        }
        PresenceActivity::InSettings => (
            "Configuring Udeler Reborn".to_string(),
            "Adjusting app preferences".to_string(),
        ),
    }
}

fn is_speed_only_change(prev: &PresenceActivity, next: &PresenceActivity) -> bool {
    matches!(
        (prev, next),
        (
            PresenceActivity::Downloading {
                course_title: c1,
                is_paused: p1,
                waiting_schedule: w1,
                ..
            },
            PresenceActivity::Downloading {
                course_title: c2,
                is_paused: p2,
                waiting_schedule: w2,
                ..
            }
        ) if c1 == c2 && p1 == p2 && w1 == w2
    )
}

fn run_discord_worker(
    rx: mpsc::Receiver<DiscordCommand>,
    mut enabled: bool,
    mut privacy_mode: bool,
    mut theme_preset: usize,
) {
    let mut is_business = false;
    let mut current_activity = PresenceActivity::SignedOut;
    let mut client: Option<DiscordIpcClient> = None;
    let mut connected = false;
    let mut dirty = enabled;
    let mut urgent = enabled;
    let mut last_connect_attempt = Instant::now() - Duration::from_secs(60);
    let mut last_push = Instant::now() - Duration::from_secs(60);
    let session_start_ms = chrono::Utc::now().timestamp_millis();

    loop {
        let timeout = if enabled && (!connected || dirty) {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(10)
        };

        match rx.recv_timeout(timeout) {
            Ok(cmd) => {
                // Drain any queued bursts so we always apply the latest state cleanly
                let mut cmds = vec![cmd];
                while let Ok(more) = rx.try_recv() {
                    cmds.push(more);
                }

                let mut should_exit = false;
                for c in cmds {
                    match c {
                        DiscordCommand::UpdateConfig {
                            enabled: en,
                            privacy_mode: priv_mode,
                        } => {
                            if en != enabled || priv_mode != privacy_mode {
                                enabled = en;
                                privacy_mode = priv_mode;
                                dirty = true;
                                urgent = true;
                            }
                        }
                        DiscordCommand::UpdateTheme(preset) => {
                            if preset != theme_preset {
                                theme_preset = preset;
                                dirty = true;
                                urgent = true;
                            }
                        }
                        DiscordCommand::UpdateBusiness(biz) => {
                            if biz != is_business {
                                is_business = biz;
                                dirty = true;
                                urgent = true;
                            }
                        }
                        DiscordCommand::UpdateActivity(next_act) => {
                            if next_act != current_activity {
                                let throttle_only =
                                    is_speed_only_change(&current_activity, &next_act);
                                current_activity = next_act;
                                dirty = true;
                                if !throttle_only {
                                    urgent = true;
                                }
                            }
                        }
                        DiscordCommand::Shutdown => {
                            should_exit = true;
                        }
                    }
                }

                if should_exit {
                    if let Some(mut c) = client.take() {
                        if connected {
                            let _ = c.clear_activity();
                            let _ = c.close();
                        }
                    }
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(mut c) = client.take() {
                    if connected {
                        let _ = c.clear_activity();
                        let _ = c.close();
                    }
                }
                break;
            }
        }

        // If disabled, tear down any active connection cleanly
        if !enabled {
            if let Some(mut c) = client.take() {
                if connected {
                    let _ = c.clear_activity();
                    let _ = c.close();
                }
            }
            connected = false;
            dirty = false;
            urgent = false;
            continue;
        }

        // Connect lazily with a 10-second retry backoff when Discord isn't open
        if !connected {
            if last_connect_attempt.elapsed() < Duration::from_secs(10) {
                continue;
            }
            last_connect_attempt = Instant::now();
            let mut ipc = DiscordIpcClient::new(DISCORD_APP_ID);
            if ipc.connect().is_ok() {
                tracing::info!("Connected to Discord Rich Presence IPC");
                client = Some(ipc);
                connected = true;
                dirty = true;
                urgent = true;
            } else {
                continue;
            }
        }

        // Push activity update (throttled to every 4s for live speed ticks, immediate for mode/theme changes)
        if dirty && (urgent || last_push.elapsed() >= Duration::from_secs(4)) {
            if let Some(ipc) = client.as_mut() {
                let (details, state) = format_presence_lines(&current_activity, privacy_mode);
                let (large_key, large_text) = theme_asset(theme_preset);
                let small_text = if is_business {
                    "Udemy Business"
                } else {
                    "Udemy"
                };

                let payload = Activity::new()
                    .details(&details)
                    .state(&state)
                    .timestamps(Timestamps::new().start(session_start_ms))
                    .assets(
                        Assets::new()
                            .large_image(large_key)
                            .large_text(large_text)
                            .small_image(UDEMY_ASSET_KEY)
                            .small_text(small_text),
                    )
                    .buttons(vec![
                        Button::new(WEBSITE_BUTTON_LABEL, WEBSITE_BUTTON_URL),
                        Button::new(GITHUB_BUTTON_LABEL, GITHUB_BUTTON_URL),
                    ]);

                if ipc.set_activity(payload).is_ok() {
                    dirty = false;
                    urgent = false;
                    last_push = Instant::now();
                } else {
                    // Discord likely restarted or closed; drop handle and retry on backoff
                    let _ = ipc.close();
                    client = None;
                    connected = false;
                    last_connect_attempt = Instant::now();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_theme_asset_keys() {
        assert_eq!(theme_asset(0).0, "udeler_cyber");
        assert_eq!(theme_asset(1).0, "udeler_ocean");
        assert_eq!(theme_asset(2).0, "udeler_emerald");
        assert_eq!(theme_asset(3).0, "udeler_crimson");
        assert_eq!(theme_asset(4).0, "udeler_amber");
        assert_eq!(theme_asset(99).0, "udeler_cyber");
    }

    #[test]
    fn test_clamp_rpc_text_utf8_safe() {
        let long = "🦀 ".repeat(80);
        let clamped = clamp_rpc_text(&long, 40);
        assert!(clamped.chars().count() <= 40);
        assert!(clamped.ends_with('…'));
    }

    #[test]
    fn test_privacy_mode_hides_course_and_lesson_names() {
        let act = PresenceActivity::StudyingOffline {
            course_title: "Secret Internal Course".into(),
            lesson_title: "04 - Proprietary Architecture".into(),
        };
        let (d_pub, s_pub) = format_presence_lines(&act, false);
        assert!(d_pub.contains("Secret Internal Course"));
        assert!(s_pub.contains("Proprietary Architecture"));

        let (d_priv, s_priv) = format_presence_lines(&act, true);
        assert!(!d_priv.contains("Secret"));
        assert!(!s_priv.contains("Proprietary"));
    }
}
