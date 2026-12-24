use crate::downloader::{DownloadError, DownloadItemRequest, DownloadProgressEvent, Downloader};
use crate::throttle::BandwidthLimiter;
use chrono::Timelike;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use udeler_core::api::UdemyClient;

fn is_time_in_window(enabled: bool, start: &str, end: &str, hour: u32, minute: u32) -> bool {
    if !enabled {
        return true;
    }
    let parse_hm = |s: &str| -> Option<u32> {
        let (h, m) = s.trim().split_once(':')?;
        let hh: u32 = h.parse().ok()?;
        let mm: u32 = m.parse().ok()?;
        Some(hh.min(23) * 60 + mm.min(59))
    };
    let (Some(start_mins), Some(end_mins)) = (parse_hm(start), parse_hm(end)) else {
        return true;
    };
    let now_mins = hour * 60 + minute;
    if start_mins < end_mins {
        now_mins >= start_mins && now_mins < end_mins
    } else {
        now_mins >= start_mins || now_mins < end_mins
    }
}

fn is_now_in_schedule(enabled: bool, start: &str, end: &str) -> bool {
    if !enabled {
        return true;
    }
    let now = chrono::Local::now();
    is_time_in_window(enabled, start, end, now.hour(), now.minute())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum QueueStatus {
    Pending,
    Downloading,
    Completed,
    Failed(String),
    Canceled,
    Paused,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItemSnapshot {
    pub lecture_id: u64,
    pub course_title: String,
    pub lecture_title: String,
    pub status: QueueStatus,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: f64,
    pub eta_secs: Option<u64>,
    pub file_path: Option<PathBuf>,
}

pub struct QueueItem {
    pub request: DownloadItemRequest,
    pub status: QueueStatus,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: f64,
    pub eta_secs: Option<u64>,
    pub file_path: Option<PathBuf>,
    pub cancel_flag: Arc<AtomicBool>,
}

pub struct QueueState {
    pub items: Vec<QueueItem>,
    pub is_paused: bool,
    pub active_count: usize,
    pub completed_count: usize,
    pub max_concurrency: usize,
    pub schedule_enabled: bool,
    pub schedule_start: String,
    pub schedule_end: String,
    pub waiting_for_schedule: bool,
}

#[derive(Clone)]
pub struct DownloadQueueManager {
    state: Arc<Mutex<QueueState>>,
    #[allow(dead_code)]
    downloader: Arc<Downloader>,
    #[allow(dead_code)]
    event_tx: mpsc::UnboundedSender<DownloadProgressEvent>,
    notify_tx: mpsc::Sender<()>,
}

impl DownloadQueueManager {
    pub fn new(
        client: Arc<UdemyClient>,
        limiter: BandwidthLimiter,
        max_concurrency: usize,
    ) -> (Self, mpsc::UnboundedReceiver<DownloadProgressEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (notify_tx, mut notify_rx) = mpsc::channel(100);
        let downloader = Arc::new(Downloader::new(client, limiter));

        let state = Arc::new(Mutex::new(QueueState {
            items: Vec::new(),
            is_paused: false,
            active_count: 0,
            completed_count: 0,
            max_concurrency: max_concurrency.max(1),
            schedule_enabled: false,
            schedule_start: "01:00".to_string(),
            schedule_end: "06:00".to_string(),
            waiting_for_schedule: false,
        }));

        let manager = Self {
            state: state.clone(),
            downloader: downloader.clone(),
            event_tx: event_tx.clone(),
            notify_tx: notify_tx.clone(),
        };

        // Spawn background task scheduler loop with 15-second schedule window checks
        let state_sched = state.clone();
        let downloader_sched = downloader.clone();
        let event_tx_sched = event_tx.clone();
        let notify_tx_sched = notify_tx.clone();

        tokio::spawn(async move {
            let mut schedule_tick = tokio::time::interval(std::time::Duration::from_secs(15));
            schedule_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    msg = notify_rx.recv() => {
                        if msg.is_none() {
                            break;
                        }
                    }
                    _ = schedule_tick.tick() => {}
                }

                let mut to_spawn = Vec::new();
                {
                    let mut s = state_sched.lock().await;
                    if s.is_paused {
                        continue;
                    }
                    let allowed_now =
                        is_now_in_schedule(s.schedule_enabled, &s.schedule_start, &s.schedule_end);
                    if !allowed_now {
                        s.waiting_for_schedule = true;
                        // Pause any active downloads when leaving the schedule window
                        for item in &mut s.items {
                            if item.status == QueueStatus::Downloading {
                                item.cancel_flag.store(true, Ordering::Relaxed);
                                item.status = QueueStatus::Pending;
                                item.cancel_flag = Arc::new(AtomicBool::new(false));
                                item.speed_bps = 0.0;
                                item.eta_secs = None;
                            }
                        }
                        continue;
                    }
                    s.waiting_for_schedule = false;

                    while s.active_count < s.max_concurrency {
                        let maybe_item = s
                            .items
                            .iter_mut()
                            .find(|i| i.status == QueueStatus::Pending)
                            .map(|item| {
                                item.status = QueueStatus::Downloading;
                                item.cancel_flag = Arc::new(AtomicBool::new(false));
                                (item.request.clone(), item.cancel_flag.clone())
                            });

                        match maybe_item {
                            Some(spawn_info) => {
                                s.active_count += 1;
                                to_spawn.push(spawn_info);
                            }
                            None => break,
                        }
                    }
                }

                for (req, cancel_flag) in to_spawn {
                    let dl = downloader_sched.clone();
                    let st = state_sched.clone();
                    let ev_tx = event_tx_sched.clone();
                    let ntf_tx = notify_tx_sched.clone();

                    tokio::spawn(async move {
                        let lecture_id = req.lecture_id;
                        let (local_tx, mut local_rx) = mpsc::unbounded_channel();

                        let st_fwd = st.clone();
                        let ev_fwd = ev_tx.clone();
                        let fwd_handle = tokio::spawn(async move {
                            while let Some(evt) = local_rx.recv().await {
                                {
                                    let mut s = st_fwd.lock().await;
                                    if let Some(it) = s
                                        .items
                                        .iter_mut()
                                        .find(|i| i.request.lecture_id == lecture_id)
                                    {
                                        match &evt {
                                            DownloadProgressEvent::Started {
                                                total_bytes, ..
                                            } => {
                                                it.total_bytes = *total_bytes;
                                            }
                                            DownloadProgressEvent::Progress {
                                                downloaded_bytes,
                                                total_bytes,
                                                speed_bps,
                                                eta_secs,
                                                ..
                                            } => {
                                                it.downloaded_bytes = *downloaded_bytes;
                                                it.total_bytes = *total_bytes;
                                                it.speed_bps = *speed_bps;
                                                it.eta_secs = *eta_secs;
                                            }
                                            DownloadProgressEvent::Completed {
                                                file_path, ..
                                            } => {
                                                it.status = QueueStatus::Completed;
                                                if let Some(tot) = it.total_bytes {
                                                    it.downloaded_bytes = tot;
                                                }
                                                it.speed_bps = 0.0;
                                                it.eta_secs = Some(0);
                                                it.file_path = Some(file_path.clone());
                                            }
                                            DownloadProgressEvent::Failed { error, .. } => {
                                                it.status = QueueStatus::Failed(error.clone());
                                                it.speed_bps = 0.0;
                                                it.eta_secs = None;
                                            }
                                            DownloadProgressEvent::Canceled { .. } => {
                                                // Preserve Paused or scheduler-reset Pending state
                                                if it.status != QueueStatus::Paused
                                                    && it.status != QueueStatus::Pending
                                                {
                                                    it.status = QueueStatus::Canceled;
                                                }
                                                it.speed_bps = 0.0;
                                                it.eta_secs = None;
                                            }
                                        }
                                    }
                                }
                                let _ = ev_fwd.send(evt);
                            }
                        });

                        let result = dl.download_item(req, Some(local_tx), cancel_flag).await;

                        // Wait for final progress events to flush before updating final state
                        let _ = fwd_handle.await;

                        {
                            let mut s = st.lock().await;
                            s.active_count = s.active_count.saturating_sub(1);
                            match result {
                                Ok(_) => {
                                    // Increment completed telemetry and remove finished lecture from active queue
                                    s.completed_count += 1;
                                    s.items.retain(|i| i.request.lecture_id != lecture_id);
                                }
                                Err(DownloadError::Canceled) => {
                                    if let Some(it) = s
                                        .items
                                        .iter_mut()
                                        .find(|i| i.request.lecture_id == lecture_id)
                                    {
                                        if it.status != QueueStatus::Paused
                                            && it.status != QueueStatus::Pending
                                        {
                                            it.status = QueueStatus::Canceled;
                                        }
                                        it.speed_bps = 0.0;
                                        it.eta_secs = None;
                                    }
                                }
                                Err(e) => {
                                    if let Some(it) = s
                                        .items
                                        .iter_mut()
                                        .find(|i| i.request.lecture_id == lecture_id)
                                    {
                                        it.status = QueueStatus::Failed(e.to_string());
                                        it.speed_bps = 0.0;
                                        it.eta_secs = None;
                                    }
                                }
                            }
                        }

                        let _ = ntf_tx.send(()).await;
                    });
                }
            }
        });

        (manager, event_rx)
    }

    pub async fn set_concurrency(&self, max: usize) {
        let mut state = self.state.lock().await;
        state.max_concurrency = max.max(1);
        let _ = self.notify_tx.send(()).await;
    }

    pub async fn set_schedule(&self, enabled: bool, start: String, end: String) {
        {
            let mut state = self.state.lock().await;
            state.schedule_enabled = enabled;
            state.schedule_start = start;
            state.schedule_end = end;
        }
        let _ = self.notify_tx.send(()).await;
    }

    pub async fn is_waiting_for_schedule(&self) -> bool {
        self.state.lock().await.waiting_for_schedule
    }

    pub async fn is_paused(&self) -> bool {
        self.state.lock().await.is_paused
    }

    /// Moves a pending queue item up (`delta < 0`) or down (`delta > 0`) relative to adjacent items.
    pub async fn move_item(&self, lecture_id: u64, delta: i32) {
        let mut state = self.state.lock().await;
        let Some(idx) = state
            .items
            .iter()
            .position(|i| i.request.lecture_id == lecture_id)
        else {
            return;
        };
        if state.items[idx].status != QueueStatus::Pending {
            return;
        }
        let target = if delta < 0 {
            if idx == 0 {
                return;
            }
            idx - 1
        } else {
            if idx + 1 >= state.items.len() {
                return;
            }
            idx + 1
        };
        if state.items[target].status == QueueStatus::Pending {
            state.items.swap(idx, target);
        }
    }

    /// Moves a pending queue item to the very front of all pending items.
    pub async fn prioritize_item(&self, lecture_id: u64) {
        let mut state = self.state.lock().await;
        let Some(idx) = state
            .items
            .iter()
            .position(|i| i.request.lecture_id == lecture_id)
        else {
            return;
        };
        if state.items[idx].status != QueueStatus::Pending {
            return;
        }
        if let Some(first_pending) = state
            .items
            .iter()
            .position(|i| i.status == QueueStatus::Pending)
        {
            if idx > first_pending {
                let item = state.items.remove(idx);
                state.items.insert(first_pending, item);
            }
        }
    }

    pub async fn add_items(&self, requests: Vec<DownloadItemRequest>) {
        {
            let mut state = self.state.lock().await;
            for req in requests {
                // Remove prior Failed/Canceled entry for the same lecture so it can be re-queued
                state.items.retain(|i| {
                    !(i.request.lecture_id == req.lecture_id
                        && matches!(i.status, QueueStatus::Failed(_) | QueueStatus::Canceled))
                });

                if state
                    .items
                    .iter()
                    .any(|i| i.request.lecture_id == req.lecture_id)
                {
                    continue;
                }

                state.items.push(QueueItem {
                    request: req,
                    status: QueueStatus::Pending,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed_bps: 0.0,
                    eta_secs: None,
                    file_path: None,
                    cancel_flag: Arc::new(AtomicBool::new(false)),
                });
            }
        }
        let _ = self.notify_tx.send(()).await;
    }

    pub async fn cancel_item(&self, lecture_id: u64) {
        let mut state = self.state.lock().await;
        if let Some(item) = state
            .items
            .iter_mut()
            .find(|i| i.request.lecture_id == lecture_id)
        {
            item.cancel_flag.store(true, Ordering::Relaxed);
            item.status = QueueStatus::Canceled;
            item.speed_bps = 0.0;
            item.eta_secs = None;
        }
    }

    pub async fn clear_completed(&self) {
        let mut state = self.state.lock().await;
        state.items.retain(|item| {
            matches!(
                item.status,
                QueueStatus::Pending | QueueStatus::Downloading | QueueStatus::Paused
            )
        });
    }

    pub async fn pause_all(&self) {
        let mut state = self.state.lock().await;
        state.is_paused = true;
        for item in &mut state.items {
            if item.status == QueueStatus::Downloading {
                item.cancel_flag.store(true, Ordering::Relaxed);
                item.status = QueueStatus::Paused;
                item.speed_bps = 0.0;
                item.eta_secs = None;
            }
        }
    }

    pub async fn resume_all(&self) {
        {
            let mut state = self.state.lock().await;
            state.is_paused = false;
            for item in &mut state.items {
                if item.status == QueueStatus::Paused {
                    item.status = QueueStatus::Pending;
                    item.cancel_flag = Arc::new(AtomicBool::new(false));
                }
            }
        }
        let _ = self.notify_tx.send(()).await;
    }

    pub async fn get_completed_count(&self) -> usize {
        self.state.lock().await.completed_count
    }

    pub async fn get_snapshots(&self) -> Vec<QueueItemSnapshot> {
        let state = self.state.lock().await;
        state
            .items
            .iter()
            .map(|i| QueueItemSnapshot {
                lecture_id: i.request.lecture_id,
                course_title: i.request.course_title.clone(),
                lecture_title: i.request.lecture_title.clone(),
                status: i.status.clone(),
                downloaded_bytes: i.downloaded_bytes,
                total_bytes: i.total_bytes,
                speed_bps: i.speed_bps,
                eta_secs: i.eta_secs,
                file_path: i.file_path.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use udeler_core::auth::AuthCredentials;

    fn sample_req(id: u64) -> DownloadItemRequest {
        DownloadItemRequest {
            course_id: 1,
            course_title: "Course".into(),
            chapter_title: "Chapter".into(),
            lecture_id: id,
            lecture_title: format!("Lecture {}", id),
            lecture_index: id as u32,
            time_estimation: None,
            item_type: "Video".into(),
            download_path: PathBuf::from("/tmp/udeler_qtest"),
            video_quality: "Auto".into(),
            skip_subtitles: true,
            skip_attachments: true,
            vault_mode: false,
            auto_retry: false,
            custom_ffmpeg_path: None,
            filename_template: None,
        }
    }

    #[test]
    fn test_schedule_time_window() {
        assert!(is_time_in_window(false, "01:00", "06:00", 14, 0));
        assert!(is_time_in_window(true, "01:00", "06:00", 3, 15));
        assert!(!is_time_in_window(true, "01:00", "06:00", 14, 0));
        assert!(is_time_in_window(true, "22:00", "04:00", 23, 30));
        assert!(is_time_in_window(true, "22:00", "04:00", 2, 0));
        assert!(!is_time_in_window(true, "22:00", "04:00", 12, 0));
    }

    #[tokio::test]
    async fn test_queue_reorder_and_prioritize() {
        let client = Arc::new(UdemyClient::new(AuthCredentials::new("tok", None)).unwrap());
        let (qm, _rx) = DownloadQueueManager::new(client, BandwidthLimiter::new(None), 1);
        qm.pause_all().await;

        qm.add_items(vec![sample_req(10), sample_req(20), sample_req(30)])
            .await;

        qm.move_item(20, -1).await;
        let ids: Vec<u64> = qm
            .get_snapshots()
            .await
            .into_iter()
            .map(|s| s.lecture_id)
            .collect();
        assert_eq!(ids, vec![20, 10, 30]);

        qm.prioritize_item(30).await;
        let ids2: Vec<u64> = qm
            .get_snapshots()
            .await
            .into_iter()
            .map(|s| s.lecture_id)
            .collect();
        assert_eq!(ids2, vec![30, 20, 10]);
    }
}
