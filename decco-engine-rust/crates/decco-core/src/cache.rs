use crate::config::{now_ms, EngineConfig, CACHE_MAX_AGE_MS};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedTorrentEntry {
    pub added_at: u64,
    pub last_accessed: u64,
    pub file_idx: Option<usize>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheMeta {
    pub torrents: HashMap<String, CachedTorrentEntry>,
}

pub struct CacheManager {
    config: EngineConfig,
    meta: Arc<RwLock<CacheMeta>>,
}

impl CacheManager {
    pub fn new(config: EngineConfig) -> Self {
        let meta = Self::load_from_disk(&config.cache_meta_path);
        info!(
            "[Cache] {} cached streaming torrents available on disk (7-day TTL, eligible for P2P seeding).",
            meta.torrents.len()
        );
        Self {
            config,
            meta: Arc::new(RwLock::new(meta)),
        }
    }

    fn load_from_disk(path: &PathBuf) -> CacheMeta {
        if path.exists() {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<CacheMeta>(&raw) {
                    return parsed;
                }
            }
        }
        CacheMeta::default()
    }

    pub fn save_to_disk(&self) {
        let snapshot = self.meta.read().clone();
        let path = self.config.cache_meta_path.clone();
        let tmp_path = path.with_extension("json.tmp");
        if let Ok(serialized) = serde_json::to_string_pretty(&snapshot) {
            if std::fs::write(&tmp_path, &serialized).is_ok() {
                if std::fs::rename(&tmp_path, &path).is_err() {
                    let _ = std::fs::write(&path, &serialized);
                    let _ = std::fs::remove_file(&tmp_path);
                }
            }
        }
    }

    pub fn add_torrent(
        &self,
        hash: &str,
        file_idx: Option<usize>,
        season: Option<u32>,
        episode: Option<u32>,
    ) {
        let clean_hash = hash.trim().to_ascii_lowercase();
        let now = now_ms();
        {
            let mut guard = self.meta.write();
            guard.torrents.insert(
                clean_hash.clone(),
                CachedTorrentEntry {
                    added_at: now,
                    last_accessed: now,
                    file_idx,
                    season,
                    episode,
                },
            );
        }
        self.save_to_disk();
        info!("[Cache] Added torrent {} to cache meta", clean_hash);
    }

    pub fn update_access(&self, hash: &str) {
        let clean_hash = hash.trim().to_ascii_lowercase();
        let now = now_ms();
        let mut should_persist = false;
        {
            let mut guard = self.meta.write();
            if let Some(entry) = guard.torrents.get_mut(&clean_hash) {
                // Only write to disk if more than 60s have passed since last update
                if now.saturating_sub(entry.last_accessed) > 60_000 {
                    should_persist = true;
                }
                entry.last_accessed = now;
            }
        }
        if should_persist {
            self.save_to_disk();
        }
    }

    pub fn remove_torrent(&self, hash: &str) {
        let clean_hash = hash.trim().to_ascii_lowercase();
        {
            let mut guard = self.meta.write();
            guard.torrents.remove(&clean_hash);
        }
        self.save_to_disk();
        info!("[Cache] Removed torrent {} from cache meta", clean_hash);
    }

    /// Returns non-expired cached streaming torrents ordered by most recently accessed first
    pub fn list_recent_torrents(&self, limit: usize) -> Vec<(String, CachedTorrentEntry)> {
        if limit == 0 {
            return Vec::new();
        }
        let now = now_ms();
        let guard = self.meta.read();
        let mut entries: Vec<(String, CachedTorrentEntry)> = guard
            .torrents
            .iter()
            .filter(|(_, entry)| now.saturating_sub(entry.last_accessed) <= CACHE_MAX_AGE_MS)
            .map(|(hash, entry)| (hash.clone(), entry.clone()))
            .collect();
        entries.sort_by(|a, b| b.1.last_accessed.cmp(&a.1.last_accessed));
        entries.truncate(limit);
        entries
    }

    /// Returns hashes that have expired past the 7-day TTL and removes them from metadata
    pub fn collect_expired_hashes(&self) -> Vec<String> {
        let now = now_ms();
        let mut expired = Vec::new();
        {
            let mut guard = self.meta.write();
            guard.torrents.retain(|hash, entry| {
                let age = now.saturating_sub(entry.last_accessed);
                if age > CACHE_MAX_AGE_MS {
                    info!(
                        "[Cache] Cleaned old torrent: {} (age: {}h)",
                        hash,
                        age / 3_600_000
                    );
                    expired.push(hash.clone());
                    false
                } else {
                    true
                }
            });
        }
        if !expired.is_empty() {
            self.save_to_disk();
        }
        expired
    }

    /// Cleans orphaned directories in the streaming cache folder
    pub fn clean_orphaned_files(&self, active_hashes: &HashSet<String>) {
        let meta_hashes: HashSet<String> = {
            let guard = self.meta.read();
            guard.torrents.keys().cloned().collect()
        };

        if let Ok(entries) = std::fs::read_dir(&self.config.streaming_cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let dir_name = match path.file_name().and_then(|n| n.to_str()) {
                        Some(n) => n.to_string(),
                        None => continue,
                    };
                    if dir_name == "torrent-stream" {
                        continue;
                    }
                    let prefix: String = dir_name.chars().take(20).collect();
                    let is_active = active_hashes.iter().any(|h| h.contains(&prefix));
                    let in_meta = meta_hashes.iter().any(|h| h.contains(&prefix));

                    if !is_active && !in_meta {
                        if let Err(e) = std::fs::remove_dir_all(&path) {
                            warn!("[Cache] Error deleting orphaned dir {}: {}", dir_name, e);
                        } else {
                            info!("[Cache] Deleted orphaned directory: {}", dir_name);
                        }
                    }
                }
            }
        }
    }

    /// Clears all streaming cache files without touching completed-downloads
    pub fn clear_all_streaming_cache(
        &self,
        protected_hashes: &HashSet<String>,
    ) -> anyhow::Result<()> {
        info!("[Cache] Clearing streaming cache only (downloads are NOT affected)...");
        let protected_hashes: HashSet<String> = protected_hashes
            .iter()
            .map(|hash| hash.trim().to_ascii_lowercase())
            .filter(|hash| !hash.is_empty())
            .collect();
        {
            let mut guard = self.meta.write();
            guard
                .torrents
                .retain(|hash, _| protected_hashes.contains(&hash.to_ascii_lowercase()));
        }
        self.save_to_disk();

        let protected = [
            "cache-meta.json",
            "decco-engine.log",
            "update-info.json",
            "dht.json",
        ];
        if let Ok(entries) = std::fs::read_dir(&self.config.streaming_cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if !protected.contains(&name) {
                        if path.is_dir() {
                            let normalized_name = name.to_ascii_lowercase();
                            let is_protected_hash_dir = protected_hashes.iter().any(|hash| {
                                hash.get(..16)
                                    .map(|prefix| prefix == normalized_name)
                                    .unwrap_or(false)
                            });
                            if (name == "torrent-stream" && !protected_hashes.is_empty())
                                || is_protected_hash_dir
                            {
                                continue;
                            }
                            let _ = std::fs::remove_dir_all(&path);
                        } else {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
        }
        info!("[Cache] Streaming cache cleared successfully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EngineConfig;

    #[test]
    fn clear_cache_preserves_active_hash_directories() {
        let base_dir = std::env::temp_dir().join(format!(
            "decco_cache_test_{}_{}",
            std::process::id(),
            crate::config::now_ms()
        ));
        let config = EngineConfig::new(base_dir.clone(), false);
        let active_hash = "0123456789abcdef0123456789abcdef01234567";
        let active_dir = config.streaming_cache_dir.join(&active_hash[..16]);
        let stale_dir = config.streaming_cache_dir.join("aaaaaaaaaaaaaaaa");
        let torrent_cache_dir = config.streaming_cache_dir.join("torrent-stream");
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::create_dir_all(&torrent_cache_dir).unwrap();
        std::fs::write(active_dir.join("stream.part"), b"active").unwrap();
        std::fs::write(stale_dir.join("stream.part"), b"stale").unwrap();
        std::fs::write(torrent_cache_dir.join("active.torrent"), b"torrent").unwrap();

        let manager = CacheManager::new(config);
        manager.add_torrent(active_hash, None, None, None);
        manager.add_torrent("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None, None, None);
        let protected_hashes = HashSet::from([active_hash.to_string()]);
        manager
            .clear_all_streaming_cache(&protected_hashes)
            .unwrap();

        assert!(active_dir.join("stream.part").exists());
        assert!(torrent_cache_dir.join("active.torrent").exists());
        assert!(!stale_dir.exists());
        assert!(manager.meta.read().torrents.contains_key(active_hash));
        assert!(!manager
            .meta
            .read()
            .torrents
            .contains_key("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn cache_ttl_is_one_week_and_lists_recent_torrents() {
        assert_eq!(CACHE_MAX_AGE_MS, 7 * 24 * 60 * 60 * 1000);
        let base_dir = std::env::temp_dir().join(format!(
            "decco_cache_ttl_test_{}_{}",
            std::process::id(),
            crate::config::now_ms()
        ));
        let config = EngineConfig::new(base_dir.clone(), false);
        let manager = CacheManager::new(config);

        let now = now_ms();
        {
            let mut guard = manager.meta.write();
            guard.torrents.insert(
                "recent_hash".to_string(),
                CachedTorrentEntry {
                    added_at: now - 10_000,
                    last_accessed: now - 10_000,
                    file_idx: Some(0),
                    season: None,
                    episode: None,
                },
            );
            guard.torrents.insert(
                "six_days_old".to_string(),
                CachedTorrentEntry {
                    added_at: now - 6 * 24 * 60 * 60 * 1000,
                    last_accessed: now - 6 * 24 * 60 * 60 * 1000,
                    file_idx: Some(0),
                    season: None,
                    episode: None,
                },
            );
            guard.torrents.insert(
                "eight_days_old".to_string(),
                CachedTorrentEntry {
                    added_at: now - 8 * 24 * 60 * 60 * 1000,
                    last_accessed: now - 8 * 24 * 60 * 60 * 1000,
                    file_idx: Some(0),
                    season: None,
                    episode: None,
                },
            );
        }

        let recent = manager.list_recent_torrents(10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].0, "recent_hash");
        assert_eq!(recent[1].0, "six_days_old");

        let expired = manager.collect_expired_hashes();
        assert_eq!(expired, vec!["eight_days_old".to_string()]);
        let _ = std::fs::remove_dir_all(base_dir);
    }
}

