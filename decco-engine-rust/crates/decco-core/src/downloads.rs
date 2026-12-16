use crate::config::{
    find_exact_video_file, find_exact_video_file_strict, get_download_id, is_video_file, now_ms,
    EngineConfig, AUTO_RESUME_DELAY_MS, STALLED_TIMEOUT_MS, STOP_GRACE_PERIOD_MS,
};
use crate::torrent::{select_target_video_file_with_title, TorrentEngineManager};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use sysinfo::Disks;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleEntry {
    pub lang: String,
    pub label: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSettings {
    pub max_concurrent: usize,
    pub auto_pause_on_playback: bool,
}

impl Default for DownloadSettings {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            auto_pause_on_playback: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadItemMeta {
    pub id: String,
    pub hash: String,
    pub title: String,
    pub imdb_id: String,
    #[serde(default)]
    pub poster: String,
    pub season: u32,
    pub episode: u32,
    pub file_idx: Option<usize>,
    pub file_name: Option<String>,
    pub file_size: u64,
    pub download_dir: String,
    #[serde(default)]
    pub subtitles: Vec<SubtitleEntry>,
    pub status: String,
    #[serde(default)]
    pub progress: f64,
    #[serde(default)]
    pub speed: u64,
    #[serde(default)]
    pub peers: usize,
    pub eta: Option<u64>,
    #[serde(default)]
    pub is_stalled: bool,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub auto_paused_for_stream: bool,
    pub started_at: u64,
    pub completed_at: Option<u64>,
    pub queue_position: Option<u64>,
    pub duration: Option<f64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadsDatabase {
    pub downloads: HashMap<String, DownloadItemMeta>,
    #[serde(default)]
    pub settings: DownloadSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskSpaceInfo {
    pub free: u64,
    pub total: u64,
    pub used: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadsPayload {
    pub downloads: Vec<DownloadItemMeta>,
    pub settings: DownloadSettings,
    pub disk_space: Option<DiskSpaceInfo>,
    pub download_dir: String,
}

pub struct ActiveDownloadTask {
    pub meta: DownloadItemMeta,
    pub poll_handle: Option<JoinHandle<()>>,
}

pub struct DownloadsManager {
    pub config: EngineConfig,
    pub torrent_mgr: Arc<TorrentEngineManager>,
    pub db: Arc<RwLock<DownloadsDatabase>>,
    pub active_downloads: Arc<RwLock<HashMap<String, ActiveDownloadTask>>>,
    pub sse_tx: broadcast::Sender<String>,
    last_broadcast_payload: Arc<RwLock<String>>,
    auto_resume_handle: Arc<RwLock<Option<JoinHandle<()>>>>,
    disk_space_cache: Arc<RwLock<Option<(std::time::Instant, DiskSpaceInfo)>>>,
    meta_save_lock: Arc<parking_lot::Mutex<()>>,
}

impl DownloadsManager {
    pub fn new(config: EngineConfig, torrent_mgr: Arc<TorrentEngineManager>) -> Self {
        let db = Self::load_downloads_meta(&config.downloads_meta_path);
        let (sse_tx, _) = broadcast::channel(64);
        Self {
            config,
            torrent_mgr,
            db: Arc::new(RwLock::new(db)),
            active_downloads: Arc::new(RwLock::new(HashMap::new())),
            sse_tx,
            last_broadcast_payload: Arc::new(RwLock::new(String::new())),
            auto_resume_handle: Arc::new(RwLock::new(None)),
            disk_space_cache: Arc::new(RwLock::new(None)),
            meta_save_lock: Arc::new(parking_lot::Mutex::new(())),
        }
    }

    fn load_downloads_meta(path: &Path) -> DownloadsDatabase {
        if path.exists() {
            match std::fs::read_to_string(path) {
                Ok(raw) => match serde_json::from_str::<DownloadsDatabase>(&raw) {
                    Ok(parsed) => return parsed,
                    Err(e) => {
                        warn!("[Downloads] Error loading meta: {}", e);
                        let backup = path.with_extension(format!("json.corrupted.{}", now_ms()));
                        if std::fs::rename(path, &backup).is_ok() {
                            info!(
                                "[Downloads] Corrupted meta backed up to: {}",
                                backup.display()
                            );
                        }
                    }
                },
                Err(e) => warn!("[Downloads] Could not read meta file: {}", e),
            }
        }
        DownloadsDatabase::default()
    }

    /// Atomically persists `downloads-meta.json` via a temporary file rename
    pub fn save_downloads_meta(&self) {
        let snapshot = self.db.read().clone();
        let path = self.config.downloads_meta_path.clone();
        let lock = Arc::clone(&self.meta_save_lock);
        Self::write_downloads_meta_snapshot(&snapshot, &path, &lock);
    }

    fn write_downloads_meta_snapshot(
        snapshot: &DownloadsDatabase,
        path: &Path,
        lock: &parking_lot::Mutex<()>,
    ) {
        let _guard = lock.lock();
        let temp_path = path.with_extension(format!("json.tmp.{}", now_ms()));
        if let Ok(json_str) = serde_json::to_string_pretty(snapshot) {
            if std::fs::write(&temp_path, &json_str).is_ok() {
                if std::fs::rename(&temp_path, path).is_err() {
                    let _ = std::fs::write(path, &json_str);
                    let _ = std::fs::remove_file(&temp_path);
                }
            }
        }
    }

    /// Offloads metadata persistence to a blocking thread so HTTP handlers return immediately.
    pub fn save_downloads_meta_async(&self) {
        let snapshot = self.db.read().clone();
        let path = self.config.downloads_meta_path.clone();
        let lock = Arc::clone(&self.meta_save_lock);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                Self::write_downloads_meta_snapshot(&snapshot, &path, &lock);
            });
        } else {
            Self::write_downloads_meta_snapshot(&snapshot, &path, &lock);
        }
    }

    pub fn persist_download_meta(&self, download_id: &str, meta: &DownloadItemMeta) {
        {
            let mut guard = self.db.write();
            guard.downloads.insert(download_id.to_string(), meta.clone());
        }
        self.save_downloads_meta();
    }

    pub fn persist_download_meta_async(&self, download_id: &str, meta: &DownloadItemMeta) {
        {
            let mut guard = self.db.write();
            guard.downloads.insert(download_id.to_string(), meta.clone());
        }
        self.save_downloads_meta_async();
    }

    pub fn get_disk_space(&self) -> Option<DiskSpaceInfo> {
        {
            let cache_guard = self.disk_space_cache.read();
            if let Some((captured_at, ref cached)) = *cache_guard {
                if captured_at.elapsed() < Duration::from_secs(15) {
                    return Some(cached.clone());
                }
            }
        }

        let disks = Disks::new_with_refreshed_list();
        let target_dir = &self.config.completed_downloads_dir;
        let mut best_match: Option<&sysinfo::Disk> = None;
        let mut best_len = 0usize;

        for disk in disks.list() {
            let mount = disk.mount_point();
            if target_dir.starts_with(mount) {
                let len = mount.as_os_str().len();
                if len >= best_len {
                    best_len = len;
                    best_match = Some(disk);
                }
            }
        }

        let disk = best_match.or_else(|| disks.list().first())?;
        let total = disk.total_space();
        let free = disk.available_space();
        let info = DiskSpaceInfo {
            free,
            total,
            used: total.saturating_sub(free),
        };
        *self.disk_space_cache.write() = Some((std::time::Instant::now(), info.clone()));
        Some(info)
    }

    pub fn get_downloads_payload(&self) -> DownloadsPayload {
        let db_guard = self.db.read();
        let active_guard = self.active_downloads.read();
        let mut result = Vec::with_capacity(db_guard.downloads.len());

        let active_engines_guard = self.torrent_mgr.active_engines.read();
        for (download_id, entry) in &db_guard.downloads {
            if let Some(active) = active_guard.get(download_id) {
                let mut item = active.meta.clone();
                if let Some(eng) = active_engines_guard.get(&item.hash) {
                    // O(1) lookup when file_idx + file_name are already resolved; fall back to selector only once
                    let resolved_vf = if let (Some(idx), Some(ref expected_name)) =
                        (item.file_idx, &item.file_name)
                    {
                        eng.files
                            .get(idx)
                            .filter(|f| f.name == *expected_name)
                            .cloned()
                    } else if !eng.files.is_empty() {
                        let s_opt = if item.season > 0 { Some(item.season) } else { None };
                        let e_opt = if item.episode > 0 { Some(item.episode) } else { None };
                        select_target_video_file_with_title(
                            &eng.files,
                            Some(&item.title),
                            item.file_idx,
                            s_opt,
                            e_opt,
                        )
                    } else {
                        eng.video_file.clone()
                    };

                    if let Some(ref vf) = resolved_vf {
                        item.file_idx = Some(vf.index);
                        item.file_name = Some(vf.name.clone());
                        item.file_size = vf.length;
                        if item.status == "loading" {
                            item.status = "downloading".to_string();
                        }
                        if item.status == "downloading" {
                            if let Some(&file_bytes) = eng.file_progress.get(vf.index) {
                                let clamped = file_bytes.min(vf.length);
                                item.downloaded_bytes = clamped;
                                if vf.length > 0 {
                                    item.progress = (clamped as f64 / vf.length as f64).min(1.0);
                                }
                            }
                            item.peers = eng.peers;
                            if item.speed > 0 {
                                item.is_stalled = false;
                            }
                        }
                    }
                }
                if item.downloaded_bytes == 0 && item.file_size > 0 {
                    item.downloaded_bytes = (item.progress * item.file_size as f64).round() as u64;
                }
                result.push(item);
            } else {
                let mut item = entry.clone();
                let is_completed = item.status == "completed";
                // If this queued/paused episode shares an already-loaded pack engine, fill in its real file size
                if !is_completed && item.file_size == 0 {
                    if let Some(eng) = active_engines_guard.get(&item.hash) {
                        if !eng.files.is_empty() {
                            let s_opt = if item.season > 0 { Some(item.season) } else { None };
                            let e_opt = if item.episode > 0 { Some(item.episode) } else { None };
                            let vf_opt = item
                                .file_idx
                                .and_then(|idx| eng.files.get(idx).cloned())
                                .filter(|f| {
                                    s_opt.is_none()
                                        || e_opt.is_none()
                                        || item.file_name.as_deref() == Some(f.name.as_str())
                                })
                                .or_else(|| {
                                    select_target_video_file_with_title(
                                        &eng.files,
                                        Some(&item.title),
                                        item.file_idx,
                                        s_opt,
                                        e_opt,
                                    )
                                });
                            if let Some(vf) = vf_opt {
                                item.file_idx = Some(vf.index);
                                item.file_name = Some(vf.name);
                                item.file_size = vf.length;
                            }
                        }
                    }
                }
                item.progress = if is_completed { 1.0 } else { item.progress };
                item.speed = 0;
                item.peers = 0;
                item.eta = None;
                item.is_stalled = false;
                item.downloaded_bytes = if is_completed {
                    item.file_size
                } else if item.file_size > 0 && item.progress > 0.0 {
                    (item.progress * item.file_size as f64).round() as u64
                } else {
                    0
                };
                result.push(item);
            }
        }

        DownloadsPayload {
            downloads: result,
            settings: db_guard.settings.clone(),
            disk_space: self.get_disk_space(),
            download_dir: self
                .config
                .completed_downloads_dir
                .to_string_lossy()
                .to_string(),
        }
    }

    pub fn broadcast_download_events(&self) {
        if self.sse_tx.receiver_count() == 0 {
            return;
        }
        if let Ok(payload_str) = serde_json::to_string(&self.get_downloads_payload()) {
            {
                let mut last = self.last_broadcast_payload.write();
                if *last == payload_str {
                    return;
                }
                *last = payload_str.clone();
            }
            let _ = self.sse_tx.send(payload_str);
        }
    }

    /// Downloads external subtitles from `https://decco.tv/api/subtitles/external`
    /// and saves them as `<baseName>.<lang>.srt` next to the video file for VLC compatibility.
    pub async fn download_subtitles(
        imdb_id: &str,
        season: u32,
        episode: u32,
        video_file_path: &Path,
    ) -> Vec<SubtitleEntry> {
        if imdb_id.trim().is_empty() {
            return Vec::new();
        }

        let url = format!(
            "https://decco.tv/api/subtitles/external?imdbId={}&season={}&episode={}",
            imdb_id.trim(),
            season,
            episode
        );
        info!("[Downloads] Fetching subtitles from: {}", url);

        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
        else {
            return Vec::new();
        };

        let Ok(resp) = client.get(&url).send().await else {
            return Vec::new();
        };
        if !resp.status().is_success() {
            return Vec::new();
        }
        let Ok(json_val) = resp.json::<serde_json::Value>().await else {
            return Vec::new();
        };

        let subs_arr = json_val
            .get("subtitles")
            .and_then(|s| s.as_array())
            .or_else(|| json_val.as_array());

        let Some(subtitles) = subs_arr else {
            return Vec::new();
        };

        let base_name = video_file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let video_dir = video_file_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let _ = std::fs::create_dir_all(video_dir);

        let mut saved_subs = Vec::new();
        for sub in subtitles {
            let sub_url = sub
                .get("url")
                .or_else(|| sub.get("src"))
                .and_then(|v| v.as_str());
            let Some(sub_url) = sub_url else { continue };

            let lang = sub
                .get("lang")
                .or_else(|| sub.get("language"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let label = sub
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(lang);

            if let Ok(sub_res) = client.get(sub_url).send().await {
                if sub_res.status().is_success() {
                    if let Ok(content) = sub_res.text().await {
                        let srt_path = video_dir.join(format!("{}.{}.srt", base_name, lang));
                        if std::fs::write(&srt_path, content).is_ok() {
                            info!("[Downloads] Saved subtitle: {}", srt_path.display());
                            saved_subs.push(SubtitleEntry {
                                lang: lang.to_string(),
                                label: label.to_string(),
                                path: srt_path.to_string_lossy().to_string(),
                            });
                        }
                    }
                }
            }
        }

        saved_subs
    }

    /// Removes unwanted adjacent video files written by boundary pieces in multipack/season-pack torrents
    pub fn cleanup_unwanted_files(&self, download_dir: &Path, wanted_file_name: &str) {
        let mut wanted_files = HashSet::new();
        wanted_files.insert(wanted_file_name.to_string());

        let download_dir_str = download_dir.to_string_lossy().to_string();
        {
            let guard = self.db.read();
            for entry in guard.downloads.values() {
                if entry.download_dir == download_dir_str {
                    if let Some(ref fname) = entry.file_name {
                        wanted_files.insert(fname.clone());
                    }
                }
            }
        }

        fn scan_and_clean(dir: &Path, wanted: &HashSet<String>) {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        scan_and_clean(&path, wanted);
                    } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if is_video_file(name) && !wanted.contains(name) {
                            if std::fs::remove_file(&path).is_ok() {
                                info!("[Downloads] Cleaned up unwanted multipack file: {}", name);
                            }
                        }
                    }
                }
            }
        }

        scan_and_clean(download_dir, &wanted_files);
    }

    #[inline]
    fn is_active_status(status: &str) -> bool {
        status == "downloading" || status == "loading"
    }

    /// Stalled items remain alive to recover if peers appear, but do NOT occupy a concurrency slot
    /// so the queue immediately advances to the next healthy download.
    #[inline]
    fn counts_against_concurrency(meta: &DownloadItemMeta) -> bool {
        Self::is_active_status(&meta.status) && !meta.is_stalled
    }

    #[inline]
    fn queue_sort_key(d: &DownloadItemMeta) -> (u64, u64, u32, u32) {
        (
            d.queue_position.unwrap_or(u64::MAX),
            d.started_at,
            d.season,
            d.episode,
        )
    }

    fn next_queue_position(db: &DownloadsDatabase) -> u64 {
        db.downloads
            .values()
            .filter_map(|d| d.queue_position)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    /// Returns the active streaming hash if `auto_pause_on_playback` is enabled and a real-time
    /// stream is currently active (even while connecting/waiting for seeds).
    /// Automatically clears stale `active_streaming_hash` entries when a player closed without
    /// calling `/stop` (or the stream is already paused/seeding/mock) so downloads never stay
    /// stuck in `"queued"` forever.
    fn active_blocking_stream_hash(&self) -> Option<String> {
        if !self.db.read().settings.auto_pause_on_playback {
            return None;
        }
        let stream_hash = self.torrent_mgr.active_streaming_hash.read().clone()?;

        // Never mark a stream stale while at least one /proxy HTTP stream is actively open.
        if self
            .torrent_mgr
            .active_proxy_streams
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
        {
            return Some(stream_hash);
        }

        let stale_reason: Option<&'static str> = {
            let engines = self.torrent_mgr.active_engines.read();
            match engines.get(&stream_hash) {
                Some(eng)
                    if eng.is_mock || eng.status == "paused" || eng.status == "seeding" =>
                {
                    Some("stream engine is paused/seeding/local")
                }
                Some(eng) if eng.progress >= 1.0 && eng.download_speed_bytes == 0 => {
                    if self.torrent_mgr.is_stream_activity_stale(60_000) {
                        Some("completed stream has been idle for >60s")
                    } else {
                        None
                    }
                }
                _ => {
                    if self.torrent_mgr.is_stream_activity_stale(180_000) {
                        Some("stream has been idle for >180s without /stop")
                    } else {
                        None
                    }
                }
            }
        };

        if let Some(reason) = stale_reason {
            info!(
                "[Downloads] Clearing stale active stream ({}): {}; unblocking download queue.",
                &stream_hash[..stream_hash.len().min(12)],
                reason
            );
            let mut active_stream = self.torrent_mgr.active_streaming_hash.write();
            if active_stream.as_deref() == Some(stream_hash.as_str()) {
                *active_stream = None;
            }
            return None;
        }

        Some(stream_hash)
    }

    /// Starts queued downloads up to `settings.max_concurrent` (at most 1 active episode per torrent pack
    /// so each episode gets 100% of the pack's swarm bandwidth without stalling sibling episodes).
    /// Stalled downloads do not count against `max_concurrent`, so healthy queued items proceed immediately.
    pub fn pump_download_queue(self: &Arc<Self>) {
        if self.active_blocking_stream_hash().is_some() {
            return;
        }
        let queued_items = {
            let db_guard = self.db.read();
            let active_guard = self.active_downloads.read();
            let max_c = db_guard.settings.max_concurrent;
            let max_total_active = if max_c == 0 {
                usize::MAX
            } else {
                (max_c.saturating_mul(4)).max(8)
            };

            let mut active_hashes: HashSet<String> = HashSet::new();
            let mut currently_downloading = 0usize;
            for dl in active_guard.values() {
                if Self::is_active_status(&dl.meta.status) {
                    active_hashes.insert(dl.meta.hash.clone());
                    if Self::counts_against_concurrency(&dl.meta) {
                        currently_downloading += 1;
                    }
                }
            }

            if max_c > 0 && (currently_downloading >= max_c || active_guard.len() >= max_total_active) {
                return;
            }

            let available_slots = if max_c == 0 {
                999
            } else {
                max_c
                    .saturating_sub(currently_downloading)
                    .min(max_total_active.saturating_sub(active_guard.len()))
            };

            let mut queued: Vec<DownloadItemMeta> = db_guard
                .downloads
                .values()
                .filter(|d| d.status == "queued" && !active_guard.contains_key(&d.id))
                .cloned()
                .collect();

            queued.sort_by_key(Self::queue_sort_key);

            let mut selected = Vec::new();
            for item in queued {
                if selected.len() >= available_slots {
                    break;
                }
                // Only run 1 episode at a time per shared pack torrent
                if active_hashes.contains(&item.hash) {
                    continue;
                }
                active_hashes.insert(item.hash.clone());
                selected.push(item);
            }
            selected
        };

        for item in queued_items {
            info!("[Queue] Starting queued item: {} ({})", item.title, item.id);
            self.start_download(
                &item.hash,
                &item.title,
                &item.imdb_id,
                item.season,
                item.episode,
                item.file_idx,
                true,
            );
        }
    }

    /// Reconciles active downloads against the strict queue order and `settings.max_concurrent`.
    /// Used after user-initiated queue reordering or lowering `max_concurrent` so higher-priority
    /// queued items immediately preempt lower-priority active items without losing progress.
    pub fn reconcile_queue(self: &Arc<Self>) {
        if let Some(stream_hash) = self.active_blocking_stream_hash() {
            // Never promote queued downloads while a real-time stream is active.
            // If any competing downloads are still active (e.g. user just enabled auto-pause),
            // pause them immediately so playback keeps 100% bandwidth priority.
            self.pause_competing_streams_and_downloads(&stream_hash, None);
            self.save_downloads_meta_async();
            self.broadcast_download_events();
            return;
        }
        let (to_demote_ids, to_start_items) = {
            let db_guard = self.db.read();
            let active_guard = self.active_downloads.read();
            let max_c = db_guard.settings.max_concurrent;

            if max_c == 0 {
                drop(active_guard);
                drop(db_guard);
                self.pump_download_queue();
                return;
            }

            let max_total_active = (max_c.saturating_mul(4)).max(8);

            // Hashes held by stalled active items (cannot run a sibling episode on the same dead pack)
            let mut stalled_hashes: HashSet<String> = HashSet::new();
            let mut stalled_count = 0usize;
            let mut candidates: Vec<(DownloadItemMeta, bool)> = Vec::new();

            for dl in active_guard.values() {
                if Self::is_active_status(&dl.meta.status) {
                    if dl.meta.is_stalled {
                        stalled_hashes.insert(dl.meta.hash.clone());
                        stalled_count += 1;
                    } else {
                        candidates.push((dl.meta.clone(), true));
                    }
                }
            }

            for item in db_guard.downloads.values() {
                if item.status == "queued" && !active_guard.contains_key(&item.id) {
                    candidates.push((item.clone(), false));
                }
            }

            candidates.sort_by_key(|(d, _)| Self::queue_sort_key(d));

            let target_slots = max_c.min(max_total_active.saturating_sub(stalled_count));
            let mut desired_ids: HashSet<String> = HashSet::new();
            let mut chosen_hashes: HashSet<String> = stalled_hashes;
            let mut to_start: Vec<DownloadItemMeta> = Vec::new();

            for (item, is_currently_active) in &candidates {
                if desired_ids.len() >= target_slots {
                    break;
                }
                if chosen_hashes.contains(&item.hash) {
                    continue;
                }
                chosen_hashes.insert(item.hash.clone());
                desired_ids.insert(item.id.clone());
                if !is_currently_active {
                    to_start.push(item.clone());
                }
            }

            let to_demote: Vec<String> = candidates
                .into_iter()
                .filter(|(item, is_active)| *is_active && !desired_ids.contains(&item.id))
                .map(|(item, _)| item.id)
                .collect();

            (to_demote, to_start)
        };

        let mut demoted_hashes: Vec<String> = Vec::new();
        for dl_id in to_demote_ids {
            let removed = self.active_downloads.write().remove(&dl_id);
            if let Some(mut active) = removed {
                if let Some(h) = active.poll_handle.take() {
                    h.abort();
                }
                info!(
                    "[Queue] Demoting lower-priority download back to queued: {} ({})",
                    active.meta.title, dl_id
                );
                active.meta.status = "queued".to_string();
                active.meta.speed = 0;
                active.meta.eta = None;
                active.meta.is_stalled = false;
                demoted_hashes.push(active.meta.hash.clone());
                self.db.write().downloads.insert(dl_id, active.meta);
            }
        }

        for item in to_start_items {
            info!(
                "[Queue] Promoting higher-priority item to active: {} ({})",
                item.title, item.id
            );
            self.start_download(
                &item.hash,
                &item.title,
                &item.imdb_id,
                item.season,
                item.episode,
                item.file_idx,
                true,
            );
        }

        // Release/update engines AFTER starting promoted items so shared pack swarms stay warm
        for hash in demoted_hashes {
            self.release_or_update_hash_engine(&hash);
        }

        self.save_downloads_meta_async();
        self.broadcast_download_events();
    }

    /// Starts or queues a download, migrating cached streaming files if the user was already watching the stream
    pub fn start_download(
        self: &Arc<Self>,
        hash: &str,
        title: &str,
        imdb_id: &str,
        season: u32,
        episode: u32,
        file_idx: Option<usize>,
        bypass_queue: bool,
    ) -> DownloadItemMeta {
        self.start_download_with_poster(
            hash,
            title,
            imdb_id,
            "",
            season,
            episode,
            file_idx,
            bypass_queue,
        )
    }

    pub fn start_download_with_poster(
        self: &Arc<Self>,
        hash: &str,
        title: &str,
        imdb_id: &str,
        poster: &str,
        season: u32,
        episode: u32,
        file_idx: Option<usize>,
        bypass_queue: bool,
    ) -> DownloadItemMeta {
        let clean_hash = hash.trim().to_ascii_lowercase();
        let download_id = get_download_id(
            &clean_hash,
            if season > 0 { Some(season) } else { None },
            if episode > 0 { Some(episode) } else { None },
            file_idx,
        );

        if let Some(existing_active) = self.active_downloads.read().get(&download_id) {
            info!("[Downloads] Already downloading: {}", download_id);
            return existing_active.meta.clone();
        }

        let existing_download_dir = self
            .db
            .read()
            .downloads
            .get(&download_id)
            .map(|item| PathBuf::from(&item.download_dir))
            .filter(|path| path.is_dir());
        let download_dir_path = existing_download_dir.unwrap_or_else(|| {
            self.config
                .completed_downloads_dir
                .join(&clean_hash[..clean_hash.len().min(16)])
        });
        let download_dir_str = download_dir_path.to_string_lossy().to_string();

        // Concurrency, active-stream auto-pause & same-pack serialization check:
        // BitTorrent downloads pieces sequentially within a torrent, so running >1 episode of the
        // same pack simultaneously starves the second episode at 0 KB/s. Auto-queue sibling episodes
        // of the same pack so they download back-to-back at 100% speed on the shared swarm.
        // Also, when a real-time stream is active and auto-pause is enabled, hold new background
        // downloads (for other hashes) in auto-paused state until playback ends.
        if !bypass_queue {
            let blocking_stream = self
                .active_blocking_stream_hash()
                .filter(|stream_hash| stream_hash != &clean_hash);
            let (max_concurrent, currently_downloading, active_total, same_hash_busy, existing_entry, next_pos) = {
                let db_guard = self.db.read();
                let active_guard = self.active_downloads.read();
                let mut count = 0usize;
                let mut same_hash = false;
                for (k, dl) in active_guard.iter() {
                    if *k != download_id && Self::is_active_status(&dl.meta.status) {
                        if Self::counts_against_concurrency(&dl.meta) {
                            count += 1;
                        }
                        if dl.meta.hash == clean_hash {
                            same_hash = true;
                        }
                    }
                }
                (
                    db_guard.settings.max_concurrent,
                    count,
                    active_guard.len(),
                    same_hash,
                    db_guard.downloads.get(&download_id).cloned(),
                    Self::next_queue_position(&db_guard),
                )
            };

            let max_total_active = if max_concurrent == 0 {
                usize::MAX
            } else {
                (max_concurrent.saturating_mul(4)).max(8)
            };

            if blocking_stream.is_some()
                || same_hash_busy
                || (max_concurrent > 0
                    && (currently_downloading >= max_concurrent
                        || active_total >= max_total_active))
            {
                let held_for_stream = blocking_stream.is_some();
                if let Some(ref stream_hash) = blocking_stream {
                    info!(
                        "[Downloads] Active stream ({}) in progress. Holding background download \"{}\" ({}) paused until playback ends.",
                        &stream_hash[..stream_hash.len().min(12)], title, download_id
                    );
                } else if same_hash_busy {
                    info!(
                        "[Downloads] Another episode from pack {} is active. Queueing {} S{:02}E{:02} for sequential download.",
                        &clean_hash[..clean_hash.len().min(12)], title, season, episode
                    );
                } else {
                    info!(
                        "[Downloads] Concurrency limit reached ({}/{}). Queueing {}",
                        currently_downloading, max_concurrent, title
                    );
                }
                let now = now_ms();
                let resolved_poster = if !poster.trim().is_empty() {
                    poster.trim().to_string()
                } else {
                    existing_entry
                        .as_ref()
                        .map(|e| e.poster.clone())
                        .unwrap_or_default()
                };
                let preserved_pos = existing_entry
                    .as_ref()
                    .and_then(|e| e.queue_position)
                    .unwrap_or(next_pos);
                let meta = DownloadItemMeta {
                    id: download_id.clone(),
                    hash: clean_hash,
                    title: if !title.is_empty() {
                        title.to_string()
                    } else {
                        existing_entry
                            .as_ref()
                            .map(|e| e.title.clone())
                            .unwrap_or_else(|| "Unknown".to_string())
                    },
                    imdb_id: imdb_id.to_string(),
                    poster: resolved_poster,
                    season,
                    episode,
                    file_idx,
                    file_name: existing_entry.as_ref().and_then(|e| e.file_name.clone()),
                    file_size: existing_entry.as_ref().map(|e| e.file_size).unwrap_or(0),
                    download_dir: download_dir_str,
                    subtitles: existing_entry
                        .as_ref()
                        .map(|e| e.subtitles.clone())
                        .unwrap_or_default(),
                    status: if held_for_stream {
                        "paused".to_string()
                    } else {
                        "queued".to_string()
                    },
                    progress: existing_entry.as_ref().map(|e| e.progress).unwrap_or(0.0),
                    speed: 0,
                    peers: 0,
                    eta: None,
                    is_stalled: false,
                    downloaded_bytes: existing_entry
                        .as_ref()
                        .map(|e| e.downloaded_bytes)
                        .unwrap_or(0),
                    auto_paused_for_stream: held_for_stream,
                    started_at: existing_entry.as_ref().map(|e| e.started_at).unwrap_or(now),
                    completed_at: None,
                    queue_position: Some(preserved_pos),
                    duration: existing_entry.as_ref().and_then(|e| e.duration),
                    last_error: None,
                };
                self.persist_download_meta_async(&download_id, &meta);
                self.broadcast_download_events();
                return meta;
            }
        }

        // Hot upgrade: detect active streaming engine ONLY if no other active download already owns this hash
        // and the engine is currently in the streaming cache directory (not the permanent download dir).
        let other_active_uses_hash = self
            .active_downloads
            .read()
            .iter()
            .any(|(k, dl)| k != &download_id && dl.meta.hash == clean_hash);
        let was_streaming = if other_active_uses_hash {
            false
        } else {
            let guard = self.torrent_mgr.active_engines.read();
            guard
                .get(&clean_hash)
                .map(|e| !e.is_mock && e.save_dir != download_dir_path)
                .unwrap_or(false)
        };
        if was_streaming {
            info!(
                "[Downloads] Found active streaming engine for {}. Upgrading to permanent download...",
                clean_hash
            );
        }

        let (existing_meta, fallback_queue_pos) = {
            let db_guard = self.db.read();
            (
                db_guard.downloads.get(&download_id).cloned(),
                Self::next_queue_position(&db_guard),
            )
        };
        if let Some(ref existing) = existing_meta {
            if existing.status == "completed" {
                if find_exact_video_file(
                    Path::new(&existing.download_dir),
                    existing.file_name.as_deref(),
                )
                .is_some()
                {
                    info!("[Downloads] Already completed on disk: {}", download_id);
                    return existing.clone();
                }
            }
        }
        let is_already_completed = false;

        let resolved_poster = if !poster.trim().is_empty() {
            poster.trim().to_string()
        } else {
            existing_meta
                .as_ref()
                .map(|m| m.poster.clone())
                .unwrap_or_default()
        };

        let now = now_ms();
        let preserved_queue_pos = existing_meta
            .as_ref()
            .and_then(|m| m.queue_position)
            .unwrap_or(fallback_queue_pos);
        let initial_downloaded_bytes = existing_meta
            .as_ref()
            .map(|m| m.downloaded_bytes)
            .unwrap_or(0);
        let meta = DownloadItemMeta {
            id: download_id.clone(),
            hash: clean_hash.clone(),
            title: if !title.is_empty() {
                title.to_string()
            } else {
                existing_meta
                    .as_ref()
                    .map(|m| m.title.clone())
                    .unwrap_or_else(|| "Unknown".to_string())
            },
            imdb_id: imdb_id.to_string(),
            poster: resolved_poster,
            season,
            episode,
            file_idx,
            file_name: existing_meta.as_ref().and_then(|m| m.file_name.clone()),
            file_size: existing_meta.as_ref().map(|m| m.file_size).unwrap_or(0),
            download_dir: download_dir_str,
            subtitles: existing_meta
                .as_ref()
                .map(|m| m.subtitles.clone())
                .unwrap_or_default(),
            status: if is_already_completed {
                "completed".to_string()
            } else {
                "loading".to_string()
            },
            progress: if is_already_completed {
                1.0
            } else {
                existing_meta.as_ref().map(|m| m.progress).unwrap_or(0.0)
            },
            speed: 0,
            peers: 0,
            eta: None,
            is_stalled: false,
            downloaded_bytes: initial_downloaded_bytes,
            auto_paused_for_stream: false,
            started_at: existing_meta.as_ref().map(|m| m.started_at).unwrap_or(now),
            completed_at: existing_meta.as_ref().and_then(|m| m.completed_at),
            queue_position: Some(preserved_queue_pos),
            duration: existing_meta.as_ref().and_then(|m| m.duration),
            last_error: None,
        };

        // Update state and notify listeners immediately before any filesystem or torrent I/O
        self.persist_download_meta_async(&download_id, &meta);
        self.active_downloads.write().insert(
            download_id.clone(),
            ActiveDownloadTask {
                meta: meta.clone(),
                poll_handle: None,
            },
        );
        self.broadcast_download_events();

        // Background download execution & 1s progress polling loop (with continuous stall detection)
        let dl_mgr = Arc::clone(self);
        let dl_id_poll = download_id.clone();
        let hash_poll = clean_hash.clone();
        let title_poll = meta.title.clone();
        let imdb_poll = imdb_id.to_string();
        let dl_dir_poll = download_dir_path.clone();

        let poll_handle = tokio::spawn(async move {
            let migration_src_path = if was_streaming {
                dl_mgr.torrent_mgr.destroy_engine_async(&hash_poll).await
            } else {
                None
            };
            let dl_dir_setup = dl_dir_poll.clone();
            let hash_setup = hash_poll.clone();
            let cache_mgr = dl_mgr.torrent_mgr.cache.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::create_dir_all(&dl_dir_setup);
                if let Some(src_path) = migration_src_path {
                    if src_path.exists() && src_path != dl_dir_setup {
                        if let Ok(entries) = std::fs::read_dir(&src_path) {
                            for entry in entries.flatten() {
                                let src_item = entry.path();
                                if let Some(name) = src_item.file_name() {
                                    let dest_item = dl_dir_setup.join(name);
                                    let _ = std::fs::rename(&src_item, &dest_item);
                                }
                            }
                        }
                        let _ = std::fs::remove_dir_all(&src_path);
                        cache_mgr.remove_torrent(&hash_setup);
                        info!("[Downloads] Moved cached stream files to permanent download dir.");
                    }
                }
            })
            .await;

            let _ = dl_mgr
                .torrent_mgr
                .start_or_get_engine(
                    &hash_poll,
                    file_idx,
                    if season > 0 { Some(season) } else { None },
                    if episode > 0 { Some(episode) } else { None },
                    Some(dl_dir_poll.clone()),
                )
                .await;

            struct AbortOnDrop(Option<JoinHandle<()>>);
            impl Drop for AbortOnDrop {
                fn drop(&mut self) {
                    if let Some(h) = self.0.take() {
                        h.abort();
                    }
                }
            }

            let mut subs_fetched = false;
            let mut synced_file_idx: Option<usize> = None;
            let mut speed_samples: std::collections::VecDeque<(std::time::Instant, u64)> =
                std::collections::VecDeque::with_capacity(8);
            let mut concurrent_puller = AbortOnDrop(None);
            let mut last_progress_at = std::time::Instant::now();
            let mut last_downloaded_bytes = initial_downloaded_bytes;

            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;

                let stream_state = dl_mgr
                    .torrent_mgr
                    .active_engines
                    .read()
                    .get(&hash_poll)
                    .cloned();

                let Some(eng) = stream_state else {
                    let removed = dl_mgr.active_downloads.write().remove(&dl_id_poll);
                    if let Some(mut active) = removed {
                        warn!(
                            "[Downloads] Torrent engine disappeared for {} ({}), marking error and pumping queue",
                            active.meta.title, dl_id_poll
                        );
                        active.meta.status = "error".to_string();
                        active.meta.speed = 0;
                        active.meta.eta = None;
                        active.meta.is_stalled = false;
                        active.meta.last_error = Some("Torrent engine unavailable".to_string());
                        dl_mgr.persist_download_meta_async(&dl_id_poll, &active.meta);
                        dl_mgr.broadcast_download_events();
                        dl_mgr.pump_download_queue();
                    }
                    break;
                };

                // Resolve THIS episode's exact file ONCE after metadata is ready (O(1) on subsequent ticks)
                let target_vf = if let Some(idx) = synced_file_idx {
                    eng.files.get(idx).cloned()
                } else if eng.metadata_ready && !eng.files.is_empty() {
                    select_target_video_file_with_title(
                        &eng.files,
                        Some(&title_poll),
                        file_idx,
                        if season > 0 { Some(season) } else { None },
                        if episode > 0 { Some(episode) } else { None },
                    )
                } else {
                    None
                };

                if eng.metadata_ready && !subs_fetched {
                    if let Some(ref vf) = target_vf {
                        subs_fetched = true;
                        let dl_mgr_subs = Arc::clone(&dl_mgr);
                        let dl_id_subs = dl_id_poll.clone();
                        let imdb_subs = imdb_poll.clone();
                        let vf_path = vf.path.clone();
                        tokio::spawn(async move {
                            let subs = Self::download_subtitles(&imdb_subs, season, episode, &vf_path).await;
                            if !subs.is_empty() {
                                let mut guard = dl_mgr_subs.active_downloads.write();
                                if let Some(active) = guard.get_mut(&dl_id_subs) {
                                    active.meta.subtitles = subs;
                                    let meta_clone = active.meta.clone();
                                    drop(guard);
                                    dl_mgr_subs.persist_download_meta(&dl_id_subs, &meta_clone);
                                    dl_mgr_subs.broadcast_download_events();
                                }
                            }
                        });
                    }
                }

                let mut completed_now = false;
                let mut became_stalled_now = false;
                let mut completed_file_name: Option<String> = None;
                let mut updated_meta: Option<DownloadItemMeta> = None;
                let mut need_sync_files = false;
                let mut active_same_hash_snapshot = 1usize;

                {
                    let mut guard = dl_mgr.active_downloads.write();
                    let active_same_hash_count = guard
                        .values()
                        .filter(|dl| {
                            dl.meta.hash == hash_poll
                                && (dl.meta.status == "downloading" || dl.meta.status == "loading")
                        })
                        .count();
                    active_same_hash_snapshot = active_same_hash_count;

                    let Some(active) = guard.get_mut(&dl_id_poll) else {
                        break;
                    };

                    if let Some(ref vf) = target_vf {
                        active.meta.file_idx = Some(vf.index);
                        active.meta.file_name = Some(vf.name.clone());
                        active.meta.file_size = vf.length;
                        if active.meta.status == "loading" {
                            active.meta.status = "downloading".to_string();
                        }
                        if synced_file_idx != Some(vf.index) {
                            synced_file_idx = Some(vf.index);
                            need_sync_files = true;
                        }

                        // Per-file progress from librqbit `stats.file_progress[file_idx]`
                        let file_bytes = eng
                            .file_progress
                            .get(vf.index)
                            .copied()
                            .unwrap_or(0)
                            .min(vf.length);
                        let file_progress = if vf.length > 0 {
                            (file_bytes as f64 / vf.length as f64).min(1.0)
                        } else {
                            0.0
                        };

                        let now_inst = std::time::Instant::now();
                        speed_samples.push_back((now_inst, file_bytes));
                        while speed_samples.len() > 2 {
                            if let Some(&(t0, _)) = speed_samples.front() {
                                if now_inst.duration_since(t0) > Duration::from_secs(6) {
                                    speed_samples.pop_front();
                                    continue;
                                }
                            }
                            break;
                        }

                        let per_file_speed = if active_same_hash_count <= 1 {
                            eng.download_speed_bytes
                        } else if let (Some(&(t0, b0)), Some(&(t1, b1))) =
                            (speed_samples.front(), speed_samples.back())
                        {
                            let elapsed = t1.duration_since(t0).as_secs_f64();
                            if elapsed >= 0.5 {
                                (b1.saturating_sub(b0) as f64 / elapsed) as u64
                            } else {
                                eng.download_speed_bytes / (active_same_hash_count as u64).max(1)
                            }
                        } else {
                            eng.download_speed_bytes / (active_same_hash_count as u64).max(1)
                        };

                        active.meta.downloaded_bytes = file_bytes;
                        active.meta.progress = file_progress;
                        active.meta.speed = per_file_speed;
                        active.meta.peers = eng.peers;
                    } else {
                        active.meta.peers = eng.peers;
                        active.meta.speed = if active_same_hash_count <= 1 {
                            eng.download_speed_bytes
                        } else {
                            0
                        };
                    }

                    if active.meta.speed > 0 || active.meta.downloaded_bytes > last_downloaded_bytes
                    {
                        last_downloaded_bytes = active.meta.downloaded_bytes;
                        last_progress_at = std::time::Instant::now();
                        active.meta.is_stalled = false;
                    } else if !active.meta.is_stalled
                        && Self::is_active_status(&active.meta.status)
                        && last_progress_at.elapsed() >= Duration::from_millis(STALLED_TIMEOUT_MS)
                    {
                        active.meta.is_stalled = true;
                        became_stalled_now = true;
                    }

                    if active.meta.speed > 0
                        && active.meta.file_size > 0
                        && active.meta.progress < 1.0
                    {
                        let remaining = active
                            .meta
                            .file_size
                            .saturating_sub(active.meta.downloaded_bytes);
                        active.meta.eta = Some(remaining / active.meta.speed);
                    } else {
                        active.meta.eta = None;
                    }

                    if active.meta.file_size > 0
                        && active.meta.downloaded_bytes >= active.meta.file_size
                        && active.meta.status == "downloading"
                    {
                        active.meta.status = "completed".to_string();
                        active.meta.completed_at = Some(now_ms());
                        active.meta.progress = 1.0;
                        active.meta.speed = 0;
                        active.meta.eta = Some(0);
                        completed_now = true;
                        completed_file_name = active.meta.file_name.clone();
                        updated_meta = Some(active.meta.clone());
                    }
                }

                if need_sync_files {
                    let desired = dl_mgr.collect_active_file_indices(&hash_poll);
                    if !desired.is_empty() {
                        dl_mgr.torrent_mgr.sync_only_files(&hash_poll, desired).await;
                    }
                }

                // When multiple episodes of the SAME pack are actively downloading concurrently
                // (e.g. via Force Start), open a lightweight librqbit FileStream per episode so
                // librqbit's piece picker interleaves piece requests across ALL active episodes
                // simultaneously instead of starving later episodes until the first finishes.
                #[cfg(feature = "rqbit-backend")]
                if !completed_now && active_same_hash_snapshot > 1 {
                    if concurrent_puller.0.is_none() {
                        if let Some(ref vf) = target_vf {
                            if let Ok(Some(mut stream)) = tokio::time::timeout(
                                Duration::from_secs(2),
                                dl_mgr
                                    .torrent_mgr
                                    .open_stream_for_file_idx(&hash_poll, vf.index),
                            )
                            .await
                            {
                                info!(
                                    "[Downloads] Activating concurrent piece puller for {} (file_idx={})",
                                    vf.name, vf.index
                                );
                                concurrent_puller.0 = Some(tokio::spawn(async move {
                                    use tokio::io::AsyncReadExt;
                                    let mut buf = vec![0u8; 64 * 1024];
                                    loop {
                                        match stream.read(&mut buf).await {
                                            Ok(0) | Err(_) => break,
                                            Ok(_) => {}
                                        }
                                    }
                                }));
                            }
                        }
                    }
                } else if let Some(h) = concurrent_puller.0.take() {
                    h.abort();
                }

                if completed_now {
                    dl_mgr.active_downloads.write().remove(&dl_id_poll);
                    if let Some(meta_to_save) = updated_meta {
                        info!(
                            "[Downloads] COMPLETED: {} ({})",
                            meta_to_save.title,
                            meta_to_save.file_name.as_deref().unwrap_or("")
                        );
                        dl_mgr.persist_download_meta(&dl_id_poll, &meta_to_save);
                    }
                    // Update shared torrent file selection so other episodes continue uninterrupted
                    let remaining_active = dl_mgr.collect_active_file_indices(&hash_poll);
                    if !remaining_active.is_empty() {
                        dl_mgr
                            .torrent_mgr
                            .sync_only_files(&hash_poll, remaining_active)
                            .await;
                    }
                    // Only clean up unwanted files when no other incomplete download shares this season pack
                    let has_other_incomplete = dl_mgr.db.read().downloads.values().any(|d| {
                        d.hash == hash_poll
                            && d.id != dl_id_poll
                            && d.status != "completed"
                    });
                    if !has_other_incomplete {
                        if let Some(fname) = completed_file_name {
                            dl_mgr.cleanup_unwanted_files(&dl_dir_poll, &fname);
                        }
                    }
                    dl_mgr.broadcast_download_events();
                    dl_mgr.pump_download_queue();
                    break;
                } else if became_stalled_now {
                    info!(
                        "[Downloads] Item stalled (0 B/s for {}s): {} ({}). Advancing queue.",
                        STALLED_TIMEOUT_MS / 1000,
                        title_poll,
                        dl_id_poll
                    );
                    dl_mgr.broadcast_download_events();
                    dl_mgr.pump_download_queue();
                } else {
                    dl_mgr.broadcast_download_events();
                }
            }
        });

        if let Some(active) = self.active_downloads.write().get_mut(&download_id) {
            active.poll_handle = Some(poll_handle);
        }

        meta
    }

    /// Collects the union of resolved `file_idx`s for all active downloads (and active stream) sharing `clean_hash`.
    fn collect_active_file_indices(&self, clean_hash: &str) -> HashSet<usize> {
        let mut indices = HashSet::new();
        {
            let guard = self.active_downloads.read();
            for dl in guard.values() {
                if dl.meta.hash == clean_hash
                    && (dl.meta.status == "downloading" || dl.meta.status == "loading")
                {
                    if let Some(idx) = dl.meta.file_idx {
                        indices.insert(idx);
                    }
                }
            }
        }
        let is_streaming_this_hash = self
            .torrent_mgr
            .active_streaming_hash
            .read()
            .as_deref()
            == Some(clean_hash);
        if is_streaming_this_hash {
            if let Some(eng) = self.torrent_mgr.active_engines.read().get(clean_hash) {
                if let Some(ref vf) = eng.video_file {
                    indices.insert(vf.index);
                }
            }
        }
        indices
    }

    /// Either updates `librqbit` `only_files` (when other episodes/streams still share `clean_hash`)
    /// or destroys the torrent engine (when nothing else uses `clean_hash`).
    fn release_or_update_hash_engine(&self, clean_hash: &str) {
        let has_other_active = self
            .active_downloads
            .read()
            .values()
            .any(|dl| dl.meta.hash == clean_hash);
        let is_streaming_this_hash = self
            .torrent_mgr
            .active_streaming_hash
            .read()
            .as_deref()
            == Some(clean_hash);

        if has_other_active || is_streaming_this_hash {
            let remaining = self.collect_active_file_indices(clean_hash);
            if !remaining.is_empty() {
                let mgr = Arc::clone(&self.torrent_mgr);
                let hash_owned = clean_hash.to_string();
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        mgr.sync_only_files(&hash_owned, remaining).await;
                    });
                }
            }
        } else {
            self.torrent_mgr.destroy_engine(clean_hash);
        }
    }

    /// Resolves a download ID by exact ID or by matching torrent hash
    fn resolve_download_id(&self, id_or_hash: &str) -> Option<String> {
        let clean = id_or_hash.trim();
        let db_guard = self.db.read();
        if db_guard.downloads.contains_key(clean) {
            return Some(clean.to_string());
        }
        let lower = clean.to_ascii_lowercase();
        for (k, v) in &db_guard.downloads {
            if v.hash.to_ascii_lowercase() == lower {
                return Some(k.clone());
            }
        }
        None
    }

    pub fn pause_download(self: &Arc<Self>, id_or_hash: &str) -> Option<DownloadItemMeta> {
        let download_id = self.resolve_download_id(id_or_hash)?;
        let mut active_opt = self.active_downloads.write().remove(&download_id);

        if let Some(ref mut active) = active_opt {
            if let Some(h) = active.poll_handle.take() {
                h.abort();
            }
            active.meta.status = "paused".to_string();
            active.meta.speed = 0;
            active.meta.eta = None;
            active.meta.is_stalled = false;
            active.meta.auto_paused_for_stream = false;
            {
                let mut db_guard = self.db.write();
                db_guard
                    .downloads
                    .insert(download_id.clone(), active.meta.clone());
            }
            // Pump queue BEFORE releasing the engine so a queued sibling episode from the same pack
            // seamlessly takes over the already-connected torrent swarm with zero reconnect delay.
            self.pump_download_queue();
            self.release_or_update_hash_engine(&active.meta.hash);
            self.broadcast_download_events();
            self.save_downloads_meta_async();
            return Some(active.meta.clone());
        }

        let mut db_guard = self.db.write();
        if let Some(saved) = db_guard.downloads.get_mut(&download_id) {
            saved.status = "paused".to_string();
            saved.auto_paused_for_stream = false;
            let cloned = saved.clone();
            drop(db_guard);
            self.broadcast_download_events();
            self.save_downloads_meta_async();
            return Some(cloned);
        }
        None
    }

    pub fn resume_download(self: &Arc<Self>, id_or_hash: &str) -> Option<DownloadItemMeta> {
        let download_id = self.resolve_download_id(id_or_hash)?;
        let saved = self.db.read().downloads.get(&download_id).cloned()?;
        let meta = self.start_download(
            &saved.hash,
            &saved.title,
            &saved.imdb_id,
            saved.season,
            saved.episode,
            saved.file_idx,
            false,
        );
        self.broadcast_download_events();
        Some(meta)
    }

    pub fn force_start_download(self: &Arc<Self>, id_or_hash: &str) -> Option<DownloadItemMeta> {
        let download_id = self.resolve_download_id(id_or_hash)?;
        let saved = self.db.read().downloads.get(&download_id).cloned()?;
        let meta = self.start_download(
            &saved.hash,
            &saved.title,
            &saved.imdb_id,
            saved.season,
            saved.episode,
            saved.file_idx,
            true,
        );
        self.broadcast_download_events();
        Some(meta)
    }

    pub fn delete_download(self: &Arc<Self>, id_or_hash: &str) -> (String, String) {
        let download_id = self
            .resolve_download_id(id_or_hash)
            .unwrap_or_else(|| id_or_hash.to_string());

        let entry = self.db.write().downloads.remove(&download_id);
        // IMPORTANT: Drop `active_downloads` write guard BEFORE calling `pump_download_queue` / `release_or_update_hash_engine`
        // (which read `active_downloads`), otherwise parking_lot::RwLock self-deadlocks!
        let removed_active = self.active_downloads.write().remove(&download_id);
        if let Some(mut active) = removed_active {
            if let Some(h) = active.poll_handle.take() {
                h.abort();
            }
            // Start any queued sibling episode from the same pack before deciding whether to destroy the engine
            self.pump_download_queue();
            self.release_or_update_hash_engine(&active.meta.hash);
        }

        let hash_ret = entry
            .as_ref()
            .map(|e| e.hash.clone())
            .unwrap_or_else(|| id_or_hash.to_string());

        // Broadcast SSE removal and return HTTP response immediately before disk cleanup
        self.broadcast_download_events();
        self.save_downloads_meta_async();

        if let Some(item) = entry {
            let other_shares_hash = self
                .db
                .read()
                .downloads
                .values()
                .any(|d| d.hash == item.hash && d.id != item.id);

            if !other_shares_hash {
                self.torrent_mgr.destroy_engine(&item.hash);
            }

            let dl_dir = PathBuf::from(&item.download_dir);
            let file_name = item.file_name.clone();
            let subtitles = item.subtitles.clone();

            let cleanup_task = move || {
                if other_shares_hash {
                    if let Some(fname) = file_name {
                        // Retry briefly in case librqbit is releasing the file handle after update_only_files
                        for attempt in 1..=4 {
                            let target = find_exact_video_file_strict(&dl_dir, &fname)
                                .unwrap_or_else(|| dl_dir.join(&fname));
                            if !target.exists() || std::fs::remove_file(&target).is_ok() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(250 * attempt));
                        }
                    }
                    for sub in subtitles {
                        let _ = std::fs::remove_file(&sub.path);
                    }
                } else {
                    for attempt in 1..=5 {
                        if !dl_dir.exists() || std::fs::remove_dir_all(&dl_dir).is_ok() {
                            info!(
                                "[Downloads] Deleted folder on attempt {}: {}",
                                attempt,
                                dl_dir.display()
                            );
                            break;
                        }
                        std::thread::sleep(Duration::from_secs(attempt));
                    }
                }
            };

            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(cleanup_task);
            } else {
                cleanup_task();
            }
        }

        (hash_ret, download_id)
    }

    pub fn pause_all_downloads(&self) -> usize {
        let mut count = 0usize;
        let active_keys: Vec<String> = self.active_downloads.read().keys().cloned().collect();
        for dl_id in active_keys {
            if let Some(mut active) = self.active_downloads.write().remove(&dl_id) {
                if let Some(h) = active.poll_handle.take() {
                    h.abort();
                }
                self.torrent_mgr.destroy_engine(&active.meta.hash);
                active.meta.status = "paused".to_string();
                active.meta.speed = 0;
                active.meta.eta = None;
                active.meta.is_stalled = false;
                active.meta.auto_paused_for_stream = false;
                self.db.write().downloads.insert(dl_id, active.meta);
                count += 1;
            }
        }

        {
            let mut db_guard = self.db.write();
            for item in db_guard.downloads.values_mut() {
                if item.status == "queued" {
                    item.status = "paused".to_string();
                    count += 1;
                }
            }
        }

        self.save_downloads_meta();
        self.broadcast_download_events();
        count
    }

    pub fn active_download_hashes(&self) -> HashSet<String> {
        self.active_downloads
            .read()
            .values()
            .filter(|download| {
                download.meta.status == "downloading" || download.meta.status == "loading"
            })
            .map(|download| download.meta.hash.clone())
            .collect()
    }

    pub fn has_pending_downloads(&self) -> bool {
        if self.active_downloads.read().values().any(|download| {
            download.meta.status == "downloading" || download.meta.status == "loading"
        }) {
            return true;
        }
        self.db
            .read()
            .downloads
            .values()
            .any(|download| download.status == "queued")
    }

    pub fn prepare_for_shutdown(&self) {
        if let Some(handle) = self.auto_resume_handle.write().take() {
            handle.abort();
        }

        let active_keys: Vec<String> = self.active_downloads.read().keys().cloned().collect();
        for download_id in active_keys {
            let active = self.active_downloads.write().remove(&download_id);
            if let Some(mut active) = active {
                if let Some(handle) = active.poll_handle.take() {
                    handle.abort();
                }
                if active.meta.status == "downloading" || active.meta.status == "loading" {
                    active.meta.status = "queued".to_string();
                    active.meta.speed = 0;
                    active.meta.eta = None;
                    active.meta.is_stalled = false;
                }
                self.db.write().downloads.insert(download_id, active.meta);
            }
        }

        self.save_downloads_meta();
        self.broadcast_download_events();
    }

    pub fn resume_all_downloads(self: &Arc<Self>) -> usize {
        let mut count = 0usize;
        {
            let mut db_guard = self.db.write();
            let mut next_pos = Self::next_queue_position(&db_guard);
            for item in db_guard.downloads.values_mut() {
                if item.status == "paused" {
                    item.status = "queued".to_string();
                    item.auto_paused_for_stream = false;
                    if item.queue_position.is_none() {
                        item.queue_position = Some(next_pos);
                        next_pos = next_pos.saturating_add(1);
                    }
                    count += 1;
                }
            }
        }
        self.save_downloads_meta_async();
        self.pump_download_queue();
        self.broadcast_download_events();
        count
    }

    /// Persists an explicit user-defined queue order (from Web drag-and-drop) and pumps the queue
    pub fn reorder_downloads(self: &Arc<Self>, ordered_ids: &[String]) -> usize {
        let mut updated = 0usize;
        {
            let mut db_guard = self.db.write();
            let mut assigned = HashSet::new();
            let mut pos = 1u64;
            for raw in ordered_ids {
                let target_id = if db_guard.downloads.contains_key(raw) {
                    Some(raw.clone())
                } else {
                    let lower = raw.trim().to_ascii_lowercase();
                    db_guard
                        .downloads
                        .iter()
                        .find(|(k, v)| k.eq_ignore_ascii_case(&lower) || v.hash == lower)
                        .map(|(k, _)| k.clone())
                };
                if let Some(dl_id) = target_id {
                    if assigned.insert(dl_id.clone()) {
                        if let Some(entry) = db_guard.downloads.get_mut(&dl_id) {
                            entry.queue_position = Some(pos);
                            pos += 1;
                            updated += 1;
                        }
                    }
                }
            }
            // Keep any remaining items after the explicitly ordered ones
            let mut remaining: Vec<(String, (u64, u64, u32, u32))> = db_guard
                .downloads
                .iter()
                .filter(|(k, _)| !assigned.contains(*k))
                .map(|(k, v)| (k.clone(), Self::queue_sort_key(v)))
                .collect();
            remaining.sort_by_key(|(_, key)| *key);
            for (dl_id, _) in remaining {
                if let Some(entry) = db_guard.downloads.get_mut(&dl_id) {
                    entry.queue_position = Some(pos);
                    pos += 1;
                }
            }
        }

        // Mirror updated queue_position into active_downloads too
        {
            let db_guard = self.db.read();
            let mut active_guard = self.active_downloads.write();
            for (dl_id, active) in active_guard.iter_mut() {
                if let Some(saved) = db_guard.downloads.get(dl_id) {
                    active.meta.queue_position = saved.queue_position;
                }
            }
        }

        self.save_downloads_meta_async();
        self.reconcile_queue();
        updated
    }

    pub fn clear_completed_downloads(&self) -> usize {
        let mut count = 0usize;
        {
            let mut db_guard = self.db.write();
            db_guard.downloads.retain(|_, item| {
                if item.status == "completed" {
                    count += 1;
                    false
                } else {
                    true
                }
            });
        }
        self.save_downloads_meta();
        self.broadcast_download_events();
        count
    }

    pub fn update_settings(
        self: &Arc<Self>,
        max_concurrent: Option<usize>,
        auto_pause_on_playback: Option<bool>,
    ) -> DownloadSettings {
        let updated = {
            let mut db_guard = self.db.write();
            if let Some(mc) = max_concurrent {
                db_guard.settings.max_concurrent = mc;
            }
            if let Some(ap) = auto_pause_on_playback {
                db_guard.settings.auto_pause_on_playback = ap;
            }
            db_guard.settings.clone()
        };
        self.save_downloads_meta();
        self.reconcile_queue();
        updated
    }

    /// Returns all torrent hashes belonging to active or completed downloads (so cache cleanup/stream switching preserves them)
    pub fn protected_download_hashes(&self) -> HashSet<String> {
        let mut hashes: HashSet<String> = self
            .active_downloads
            .read()
            .values()
            .map(|dl| dl.meta.hash.clone())
            .collect();
        let db_guard = self.db.read();
        for item in db_guard.downloads.values() {
            if item.status == "completed" {
                hashes.insert(item.hash.clone());
            }
        }
        hashes
    }

    /// Pauses competing streams and background downloads when user starts watching `target_hash`
    pub fn pause_competing_streams_and_downloads(
        &self,
        target_hash: &str,
        target_download_id: Option<&str>,
    ) {
        let clean_target = target_hash.trim().to_ascii_lowercase();
        if let Some(handle) = self.auto_resume_handle.write().take() {
            handle.abort();
        }

        let shared_hashes = self.protected_download_hashes();

        self.torrent_mgr
            .stop_competing_streams(&clean_target, &shared_hashes);

        let auto_pause_enabled = self.db.read().settings.auto_pause_on_playback;
        if !auto_pause_enabled {
            return;
        }

        let mut paused_any = false;
        let keys: Vec<String> = self.active_downloads.read().keys().cloned().collect();
        for dl_id in keys {
            if Some(dl_id.as_str()) == target_download_id {
                continue;
            }
            let should_pause = self
                .active_downloads
                .read()
                .get(&dl_id)
                .map(|dl| {
                    // Pause ANY competing background download (including other episodes in the same season pack)
                    // so active playback ALWAYS gets 100% of bandwidth & disk I/O priority.
                    dl.meta.status == "downloading" || dl.meta.status == "loading"
                })
                .unwrap_or(false);

            if should_pause {
                // Drop `active_downloads` write guard before calling `release_or_update_hash_engine`
                let removed_active = self.active_downloads.write().remove(&dl_id);
                if let Some(mut active) = removed_active {
                    info!(
                        "[Downloads] Auto-pausing background download \"{}\" ({}) to maximize bandwidth for active playback ({})",
                        active.meta.title, dl_id, clean_target
                    );
                    if let Some(h) = active.poll_handle.take() {
                        h.abort();
                    }
                    self.release_or_update_hash_engine(&active.meta.hash);
                    active.meta.status = "paused".to_string();
                    active.meta.speed = 0;
                    active.meta.eta = None;
                    active.meta.is_stalled = false;
                    active.meta.auto_paused_for_stream = true;
                    self.persist_download_meta(&dl_id, &active.meta);
                    paused_any = true;
                }
            }
        }

        if paused_any {
            self.broadcast_download_events();
        }
    }

    /// Debounces stream stop by 6s (to survive React StrictMode remounts) and auto-resumes paused downloads
    pub fn stop_stream_and_resume_auto_paused(self: &Arc<Self>, stopped_hash: &str) {
        let normalized = stopped_hash.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return;
        }
        self.torrent_mgr.cancel_stop_grace_timeout(&normalized);

        let dl_mgr = Arc::clone(self);
        let hash_clone = normalized.clone();
        let grace_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(STOP_GRACE_PERIOD_MS)).await;
            dl_mgr
                .torrent_mgr
                .stop_grace_timers
                .write()
                .remove(&hash_clone);

            {
                let mut active_stream = dl_mgr.torrent_mgr.active_streaming_hash.write();
                if active_stream.as_deref() == Some(hash_clone.as_str()) {
                    *active_stream = None;
                }
            }

            let is_shared = dl_mgr
                .active_downloads
                .read()
                .values()
                .any(|dl| dl.meta.hash == hash_clone);

            if !is_shared {
                let kept_seeding = dl_mgr.torrent_mgr.enter_seed_only_mode(&hash_clone).await;
                if kept_seeding {
                    info!(
                        "[Engine] Stream playback exited for {} after grace period; kept active in seed-only mode",
                        hash_clone
                    );
                } else {
                    info!(
                        "[Engine] Stopped streaming engine for {} (playback exited after grace period)",
                        hash_clone
                    );
                }
            } else {
                // Keep shared pack engine alive for active downloads, but drop the stopped stream's file from only_files
                if let Some(eng) = dl_mgr.torrent_mgr.active_engines.write().get_mut(&hash_clone) {
                    eng.streaming_file_idx = None;
                }
                let remaining = dl_mgr.collect_active_file_indices(&hash_clone);
                if !remaining.is_empty() {
                    dl_mgr.torrent_mgr.sync_only_files(&hash_clone, remaining).await;
                }
            }

            let dl_mgr_resume = Arc::clone(&dl_mgr);
            let resume_task = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(AUTO_RESUME_DELAY_MS)).await;
                if dl_mgr_resume
                    .torrent_mgr
                    .active_streaming_hash
                    .read()
                    .is_some()
                {
                    return;
                }

                let mut to_resume: Vec<DownloadItemMeta> = {
                    let mut db_guard = dl_mgr_resume.db.write();
                    let mut items = Vec::new();
                    for saved in db_guard.downloads.values_mut() {
                        if saved.status == "paused" && saved.auto_paused_for_stream {
                            saved.auto_paused_for_stream = false;
                            saved.status = "queued".to_string();
                            items.push(saved.clone());
                        }
                    }
                    items
                };

                if !to_resume.is_empty() {
                    // Respect strict queue order (queue_position ASC, then started_at ASC)
                    to_resume.sort_by_key(|it| (it.queue_position.unwrap_or(u64::MAX), it.started_at));
                    info!(
                        "[Downloads] Auto-resuming {} stream-paused download(s) in queue order",
                        to_resume.len()
                    );
                    dl_mgr_resume.save_downloads_meta_async();
                }
                // Always pump queue after stream stops so both auto-resumed AND already-queued items proceed
                dl_mgr_resume.pump_download_queue();
                dl_mgr_resume.broadcast_download_events();
            });

            *dl_mgr.auto_resume_handle.write() = Some(resume_task);
        });

        self.torrent_mgr
            .stop_grace_timers
            .write()
            .insert(normalized, grace_handle);
    }

    /// Restores in-progress downloads on engine startup
    pub fn restore_downloads(self: &Arc<Self>) {
        let mut items_to_restore: Vec<DownloadItemMeta> = {
            let mut db_guard = self.db.write();
            let mut list = Vec::new();
            for saved in db_guard.downloads.values_mut() {
                if saved.status == "downloading"
                    || saved.status == "loading"
                    || saved.status == "queued"
                    || (saved.status == "paused" && saved.auto_paused_for_stream)
                {
                    saved.auto_paused_for_stream = false;
                    saved.status = "queued".to_string();
                    list.push(saved.clone());
                }
            }
            list
        };

        items_to_restore.sort_by_key(|it| (it.queue_position.unwrap_or(u64::MAX), it.started_at));

        info!(
            "[Downloads] Restoring {} active/queued downloads from saved database in queue order...",
            items_to_restore.len()
        );

        if !items_to_restore.is_empty() {
            self.save_downloads_meta_async();
            self.pump_download_queue();
        }

        self.seed_completed_downloads();
    }

    /// Re-announces completed downloads to the P2P swarm so they continue seeding after restart
    pub fn seed_completed_downloads(self: &Arc<Self>) {
        let completed_items: Vec<DownloadItemMeta> = {
            let db_guard = self.db.read();
            db_guard
                .downloads
                .values()
                .filter(|d| d.status == "completed")
                .cloned()
                .collect()
        };

        if completed_items.is_empty() {
            return;
        }

        info!(
            "[Seeding] Re-announcing {} completed downloads to P2P network...",
            completed_items.len()
        );

        let mgr = Arc::clone(&self.torrent_mgr);
        tokio::spawn(async move {
            for item in completed_items {
                let dl_dir = PathBuf::from(&item.download_dir);
                if find_exact_video_file(&dl_dir, item.file_name.as_deref()).is_none() {
                    continue;
                }
                let season = if item.season > 0 { Some(item.season) } else { None };
                let episode = if item.episode > 0 { Some(item.episode) } else { None };
                mgr.start_or_get_engine(&item.hash, item.file_idx, season, episode, Some(dl_dir))
                    .await;
            }
        });
    }

    pub fn find_completed_video_path(&self, id_or_hash: &str) -> Option<(DownloadItemMeta, PathBuf)> {
        let dl_id = self.resolve_download_id(id_or_hash)?;
        let entry = self.db.read().downloads.get(&dl_id).cloned()?;
        if entry.status != "completed" {
            return None;
        }
        let path = find_exact_video_file(
            Path::new(&entry.download_dir),
            entry.file_name.as_deref(),
        )?;
        Some((entry, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheManager;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn make_test_manager(max_concurrent: usize) -> Arc<DownloadsManager> {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("decco_dl_queue_test_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = EngineConfig::new(dir, false);
        let cache = Arc::new(CacheManager::new(config.clone()));
        let torrent_mgr = Arc::new(TorrentEngineManager::new(config.clone(), cache));
        let dl_mgr = Arc::new(DownloadsManager::new(config, torrent_mgr));
        dl_mgr.db.write().settings.max_concurrent = max_concurrent;
        dl_mgr
    }

    #[tokio::test]
    async fn stalled_item_does_not_block_next_queued_item() {
        let mgr = make_test_manager(1);

        // Start item A (takes the 1 concurrency slot)
        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "Movie A", "tt0001", 0, 0, None, false);
        assert!(mgr.active_downloads.read().contains_key(&a.id));

        // Start item B -> should be queued because max_concurrent = 1
        let b = mgr.start_download("bbbb222222222222222222222222222222222222", "Movie B", "tt0002", 0, 0, None, false);
        assert_eq!(b.status, "queued");
        assert!(!mgr.active_downloads.read().contains_key(&b.id));

        // Mark item A as stalled and pump queue
        {
            let mut active = mgr.active_downloads.write();
            let task = active.get_mut(&a.id).unwrap();
            task.meta.status = "downloading".to_string();
            task.meta.is_stalled = true;
        }
        mgr.pump_download_queue();

        // Item B must now be active even though item A is still in active_downloads (stalled)
        assert!(mgr.active_downloads.read().contains_key(&b.id));
        assert!(mgr.active_downloads.read().contains_key(&a.id));
    }

    #[tokio::test]
    async fn stalled_item_does_not_block_newly_added_download() {
        let mgr = make_test_manager(1);

        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "Movie A", "tt0001", 0, 0, None, false);
        {
            let mut active = mgr.active_downloads.write();
            let task = active.get_mut(&a.id).unwrap();
            task.meta.status = "downloading".to_string();
            task.meta.is_stalled = true;
        }

        // Adding Movie B should start immediately instead of waiting behind stalled Movie A
        let b = mgr.start_download("bbbb222222222222222222222222222222222222", "Movie B", "tt0002", 0, 0, None, false);
        assert_eq!(b.status, "loading");
        assert!(mgr.active_downloads.read().contains_key(&b.id));
    }

    #[tokio::test]
    async fn reorder_preempts_lower_priority_active_download_and_preserves_progress() {
        let mgr = make_test_manager(1);

        // Series A (2 episodes) + Series B (2 episodes)
        let a1 = mgr.start_download("aaaa111111111111111111111111111111111111", "Series A", "tt1001", 1, 1, None, false);
        let a2 = mgr.start_download("aaaa111111111111111111111111111111111111", "Series A", "tt1001", 1, 2, None, false);
        let b1 = mgr.start_download("bbbb222222222222222222222222222222222222", "Series B", "tt1002", 1, 1, None, false);
        let b2 = mgr.start_download("bbbb222222222222222222222222222222222222", "Series B", "tt1002", 1, 2, None, false);

        assert!(mgr.active_downloads.read().contains_key(&a1.id));
        assert_eq!(a2.status, "queued");
        assert_eq!(b1.status, "queued");
        assert_eq!(b2.status, "queued");

        // Simulate partial progress on a1
        {
            let mut active = mgr.active_downloads.write();
            let task = active.get_mut(&a1.id).unwrap();
            task.meta.status = "downloading".to_string();
            task.meta.progress = 0.42;
            task.meta.downloaded_bytes = 420_000;
        }

        // User drags Series B group ahead of Series A group
        mgr.reorder_downloads(&[b1.id.clone(), b2.id.clone(), a1.id.clone(), a2.id.clone()]);

        // b1 should now be active, a1 demoted to queued with progress preserved
        assert!(mgr.active_downloads.read().contains_key(&b1.id));
        assert!(!mgr.active_downloads.read().contains_key(&a1.id));
        let db = mgr.db.read();
        let a1_saved = db.downloads.get(&a1.id).unwrap();
        assert_eq!(a1_saved.status, "queued");
        assert!((a1_saved.progress - 0.42).abs() < 1e-6);
        assert_eq!(a1_saved.downloaded_bytes, 420_000);
        assert_eq!(db.downloads.get(&b1.id).unwrap().queue_position, Some(1));
        assert_eq!(db.downloads.get(&b2.id).unwrap().queue_position, Some(2));
        assert_eq!(a1_saved.queue_position, Some(3));
        assert_eq!(db.downloads.get(&a2.id).unwrap().queue_position, Some(4));
    }

    #[tokio::test]
    async fn lowering_max_concurrent_demotes_excess_active_downloads() {
        let mgr = make_test_manager(2);

        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "Movie A", "tt0001", 0, 0, None, false);
        let b = mgr.start_download("bbbb222222222222222222222222222222222222", "Movie B", "tt0002", 0, 0, None, false);

        assert!(mgr.active_downloads.read().contains_key(&a.id));
        assert!(mgr.active_downloads.read().contains_key(&b.id));

        // Lower max_concurrent to 1
        mgr.update_settings(Some(1), None);

        assert!(mgr.active_downloads.read().contains_key(&a.id));
        assert!(!mgr.active_downloads.read().contains_key(&b.id));
        assert_eq!(mgr.db.read().downloads.get(&b.id).unwrap().status, "queued");
    }

    #[tokio::test]
    async fn queue_position_is_preserved_when_item_starts() {
        let mgr = make_test_manager(1);

        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "Movie A", "tt0001", 0, 0, None, false);
        let b = mgr.start_download("bbbb222222222222222222222222222222222222", "Movie B", "tt0002", 0, 0, None, false);
        assert!(a.queue_position.is_some());
        assert!(b.queue_position.is_some());
        assert!(a.queue_position.unwrap() < b.queue_position.unwrap());

        let b_pos = b.queue_position;
        mgr.pause_download(&a.id);

        // b should have started AND kept its queue_position
        let active = mgr.active_downloads.read();
        let b_active = active.get(&b.id).expect("Movie B should have started");
        assert_eq!(b_active.meta.queue_position, b_pos);
    }

    #[tokio::test]
    async fn active_stream_blocks_queue_promotion_and_new_background_downloads() {
        let mgr = make_test_manager(1);

        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "Movie A", "tt0001", 0, 0, None, false);
        let b = mgr.start_download("bbbb222222222222222222222222222222222222", "Movie B", "tt0002", 0, 0, None, false);
        assert!(mgr.active_downloads.read().contains_key(&a.id));
        assert_eq!(b.status, "queued");

        // User starts a real-time stream (even before seeds/metadata arrive)
        let stream_hash = "cccc333333333333333333333333333333333333";
        mgr.pause_competing_streams_and_downloads(stream_hash, None);

        // Movie A must be immediately auto-paused, and Movie B must NOT be promoted
        assert!(mgr.active_downloads.read().is_empty());
        {
            let db = mgr.db.read();
            let a_saved = db.downloads.get(&a.id).unwrap();
            assert_eq!(a_saved.status, "paused");
            assert!(a_saved.auto_paused_for_stream);
            assert_eq!(db.downloads.get(&b.id).unwrap().status, "queued");
        }

        // Reordering queue or updating settings during active stream must NOT start Movie B
        mgr.reorder_downloads(&[b.id.clone(), a.id.clone()]);
        assert!(mgr.active_downloads.read().is_empty());
        mgr.update_settings(Some(2), Some(true));
        assert!(mgr.active_downloads.read().is_empty());

        // Adding a brand new background download during active stream must stay paused-for-stream
        let d = mgr.start_download("dddd444444444444444444444444444444444444", "Movie D", "tt0004", 0, 0, None, false);
        assert_eq!(d.status, "paused");
        assert!(d.auto_paused_for_stream);
        assert!(mgr.active_downloads.read().is_empty());

        // Once stream ends (active_streaming_hash cleared), pumping queue resumes queued items
        *mgr.torrent_mgr.active_streaming_hash.write() = None;
        mgr.pump_download_queue();
        assert!(mgr.active_downloads.read().contains_key(&b.id));
    }

    #[tokio::test]
    async fn stale_active_stream_is_cleared_and_resume_all_starts_queued_downloads() {
        let mgr = make_test_manager(1);

        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "East of Eden", "tt21097264", 1, 4, Some(3), false);
        let b = mgr.start_download("aaaa111111111111111111111111111111111111", "East of Eden", "tt21097264", 1, 5, Some(4), false);

        // Simulate a stream that started and auto-paused downloads, then player closed without /stop
        let stream_hash = "c504077c0a470c0ff7b5ee8577fc58cfb07d5f5b";
        mgr.pause_competing_streams_and_downloads(stream_hash, None);
        assert!(mgr.active_downloads.read().is_empty());

        // Simulate stream inactivity > 3 minutes (stale)
        mgr.torrent_mgr
            .last_stream_activity_ms
            .store(now_ms().saturating_sub(200_000), std::sync::atomic::Ordering::Relaxed);

        // User clicks Resume All -> stale stream must be cleared and S01E04 must start (S01E05 stays queued)
        mgr.resume_all_downloads();
        assert!(mgr.torrent_mgr.active_streaming_hash.read().is_none());
        assert!(mgr.active_downloads.read().contains_key(&a.id));
        assert!(!mgr.active_downloads.read().contains_key(&b.id));
    }

    #[tokio::test]
    async fn active_proxy_stream_prevents_false_stale_clearing_during_long_playback() {
        let mgr = make_test_manager(1);

        let a = mgr.start_download("aaaa111111111111111111111111111111111111", "Movie A", "tt0001", 0, 0, None, false);
        let stream_hash = "c504077c0a470c0ff7b5ee8577fc58cfb07d5f5b";
        mgr.pause_competing_streams_and_downloads(stream_hash, None);

        // Simulate > 5 minutes since initial request, BUT an active /proxy stream connection is open
        mgr.torrent_mgr
            .last_stream_activity_ms
            .store(now_ms().saturating_sub(320_000), std::sync::atomic::Ordering::Relaxed);
        mgr.torrent_mgr
            .active_proxy_streams
            .store(1, std::sync::atomic::Ordering::Relaxed);

        // Must NOT clear active_streaming_hash or start queued downloads while playing
        mgr.resume_all_downloads();
        assert_eq!(
            mgr.torrent_mgr.active_streaming_hash.read().as_deref(),
            Some(stream_hash)
        );
        assert!(!mgr.active_downloads.read().contains_key(&a.id));

        // Once the HTTP proxy stream closes (active_proxy_streams -> 0), stale stream clears & queue resumes
        mgr.torrent_mgr
            .active_proxy_streams
            .store(0, std::sync::atomic::Ordering::Relaxed);
        mgr.pump_download_queue();
        assert!(mgr.torrent_mgr.active_streaming_hash.read().is_none());
        assert!(mgr.active_downloads.read().contains_key(&a.id));
    }
}

