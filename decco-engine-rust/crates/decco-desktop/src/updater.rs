use decco_core::config::now_ms;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};
use url::Url;

const GITHUB_RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/eliasventuri/decco.engine/releases/latest";
const MIN_INSTALLER_SIZE_BYTES: usize = 100 * 1024;

fn is_trusted_github_https_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    host == "github.com"
        || host.ends_with(".github.com")
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_github_asset_sha256(asset: &serde_json::Value) -> Option<String> {
    let digest = asset.get("digest")?.as_str()?.trim();
    let hex_part = digest
        .strip_prefix("sha256:")
        .or_else(|| digest.strip_prefix("SHA256:"))?;
    if is_valid_sha256_hex(hex_part) {
        Some(hex_part.to_ascii_lowercase())
    } else {
        None
    }
}

fn parse_sha256sums_entry(sums_content: &str, expected_filename: &str) -> Option<String> {
    let target_lower = expected_filename.trim().to_ascii_lowercase();
    for raw_line in sums_content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let fname = parts.next()?.trim_start_matches('*');
        if fname.to_ascii_lowercase() == target_lower && is_valid_sha256_hex(hash) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn verify_pe_and_sha256(bytes: &[u8], expected_sha256: &str) -> anyhow::Result<()> {
    if bytes.len() < MIN_INSTALLER_SIZE_BYTES {
        anyhow::bail!("Downloaded installer is too small ({} bytes)", bytes.len());
    }
    if bytes.len() < 2 || bytes[0] != b'M' || bytes[1] != b'Z' {
        anyhow::bail!("Downloaded file is not a valid Windows PE executable (missing MZ header)");
    }
    let actual = compute_sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
        anyhow::bail!(
            "SHA-256 mismatch: expected {}, got {}",
            expected_sha256.trim(),
            actual
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub last_updated: Option<u64>,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct UpdaterState {
    pub info_path: PathBuf,
    pub current_version: String,
    pub update_ready: Arc<RwLock<bool>>,
    pub downloaded_installer: Arc<RwLock<Option<PathBuf>>>,
}

impl UpdaterState {
    pub fn new(info_path: PathBuf) -> Self {
        let current_version = env!("CARGO_PKG_VERSION").to_string();
        let state = Self {
            info_path,
            current_version,
            update_ready: Arc::new(RwLock::new(false)),
            downloaded_installer: Arc::new(RwLock::new(None)),
        };
        state.check_version_change();
        state
    }

    pub fn load_update_info(&self) -> UpdateInfo {
        if self.info_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&self.info_path) {
                if let Ok(parsed) = serde_json::from_str::<UpdateInfo>(&raw) {
                    return parsed;
                }
            }
        }
        UpdateInfo {
            last_updated: None,
            version: self.current_version.clone(),
        }
    }

    pub fn save_update_info(&self, info: &UpdateInfo) {
        if let Ok(json_str) = serde_json::to_string_pretty(info) {
            let _ = std::fs::write(&self.info_path, json_str);
        }
    }

    /// Updates `update-info.json` timestamp when the engine version changes or on first run
    pub fn check_version_change(&self) {
        let mut info = self.load_update_info();
        if info.version != self.current_version || info.last_updated.is_none() {
            info.version = self.current_version.clone();
            info.last_updated = Some(now_ms());
            self.save_update_info(&info);
            info!(
                "[Updater] Version changed to {} or first run. Updated timestamp.",
                self.current_version
            );
        }
    }

    /// Checks GitHub Releases (`eliasventuri/decco.engine`) for a newer version
    pub async fn check_for_updates(&self) {
        info!("[Updater] Checking for update...");
        let Ok(client) = reqwest::Client::builder()
            .user_agent("Decco-Engine-Rust-Updater")
            .timeout(Duration::from_secs(20))
            .build()
        else {
            return;
        };

        let Ok(resp) = client.get(GITHUB_RELEASES_LATEST_API).send().await else {
            warn!("[Updater] Could not reach GitHub Releases API");
            return;
        };

        if !resp.status().is_success() {
            return;
        }

        let Ok(release_json) = resp.json::<serde_json::Value>().await else {
            return;
        };

        let Some(tag_name) = release_json.get("tag_name").and_then(|t| t.as_str()) else {
            return;
        };
        let remote_version = tag_name.trim_start_matches('v');

        if !is_newer_version(remote_version, &self.current_version) {
            info!(
                "[Updater] Update not available (current: v{}, remote: v{}).",
                self.current_version, remote_version
            );
            return;
        }

        info!("[Updater] Update available: {}", remote_version);

        // Find Windows installer asset (.exe), preferring decco-engine / Setup naming
        if let Some(assets) = release_json.get("assets").and_then(|a| a.as_array()) {
            let sha256sums_url = assets.iter().find_map(|asset| {
                let name = asset.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let dl_url = asset
                    .get("browser_download_url")
                    .and_then(|u| u.as_str())
                    .unwrap_or("");
                if name.eq_ignore_ascii_case("SHA256SUMS.txt")
                    && is_trusted_github_https_url(dl_url)
                {
                    Some(dl_url.to_string())
                } else {
                    None
                }
            });

            let selected = assets
                .iter()
                .filter_map(|asset| {
                    let name = asset.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let dl_url = asset
                        .get("browser_download_url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("");
                    if name.to_ascii_lowercase().ends_with(".exe")
                        && is_trusted_github_https_url(dl_url)
                    {
                        let api_digest = extract_github_asset_sha256(asset);
                        Some((name.to_string(), dl_url.to_string(), api_digest))
                    } else {
                        None
                    }
                })
                .max_by_key(|(name, _, _)| {
                    let lower = name.to_ascii_lowercase();
                    let mut score = 0u8;
                    if lower.contains("decco-engine") {
                        score += 2;
                    }
                    if lower.contains("setup") {
                        score += 1;
                    }
                    score
                });

            if let Some((asset_name, dl_url, api_digest)) = selected {
                // Fetch SHA256SUMS.txt if attached to the release
                let sums_digest = if let Some(ref sums_url) = sha256sums_url {
                    match Self::fetch_trusted_text(&client, sums_url).await {
                        Ok(txt) => parse_sha256sums_entry(&txt, &asset_name),
                        Err(e) => {
                            warn!("[Updater] Failed to fetch SHA256SUMS.txt: {}", e);
                            None
                        }
                    }
                } else {
                    None
                };

                // Require at least one SHA-256 verification source; if both exist, both must agree
                let expected_sha256 = match (sums_digest, api_digest) {
                    (Some(s), Some(a)) if s != a => {
                        warn!(
                            "[Updater] Security abort: SHA256SUMS.txt ({}) disagrees with GitHub asset digest ({})",
                            s, a
                        );
                        return;
                    }
                    (Some(s), _) => s,
                    (None, Some(a)) => a,
                    (None, None) => {
                        warn!(
                            "[Updater] Security abort: no SHA-256 digest available for {} (refusing unverified silent install)",
                            asset_name
                        );
                        return;
                    }
                };

                if let Some(parent) = self.info_path.parent() {
                    let dest = parent.join(format!("decco-engine-setup-{}.exe", remote_version));
                    match Self::download_and_verify_asset(&client, &dl_url, &dest, &expected_sha256)
                        .await
                    {
                        Ok(()) => {
                            *self.downloaded_installer.write() = Some(dest);
                            *self.update_ready.write() = true;
                            info!(
                                "[Updater] Update verified (SHA-256: {}). Launching silent installation.",
                                expected_sha256
                            );
                            self.quit_and_install();
                        }
                        Err(e) => {
                            warn!("[Updater] Update download/verification failed: {}", e);
                        }
                    }
                }
            }
        }
    }

    async fn fetch_trusted_text(client: &reqwest::Client, url: &str) -> anyhow::Result<String> {
        if !is_trusted_github_https_url(url) {
            anyhow::bail!("Untrusted URL rejected: {}", url);
        }
        let resp = client.get(url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("HTTP {}", resp.status());
        }
        if !is_trusted_github_https_url(resp.url().as_str()) {
            anyhow::bail!("Untrusted redirect target rejected: {}", resp.url());
        }
        Ok(resp.text().await?)
    }

    async fn download_and_verify_asset(
        client: &reqwest::Client,
        url: &str,
        dest: &Path,
        expected_sha256: &str,
    ) -> anyhow::Result<()> {
        if !is_trusted_github_https_url(url) {
            anyhow::bail!("Untrusted installer URL rejected");
        }
        let resp = client.get(url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Installer download failed with HTTP {}", resp.status());
        }
        if !is_trusted_github_https_url(resp.url().as_str()) {
            anyhow::bail!("Untrusted installer redirect target rejected");
        }

        let bytes = resp.bytes().await?;
        verify_pe_and_sha256(&bytes, expected_sha256)?;

        let part_path = dest.with_extension("exe.part");
        tokio::fs::write(&part_path, &bytes).await?;
        if let Err(e) = tokio::fs::rename(&part_path, dest).await {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(e.into());
        }
        Ok(())
    }

    /// Launches the downloaded NSIS installer silently (`/S`) and exits the current process
    pub fn quit_and_install(&self) {
        if let Some(installer_path) = self.downloaded_installer.read().clone() {
            if installer_path.exists() {
                info!(
                    "[Updater] Installing update from {} and restarting...",
                    installer_path.display()
                );
                let _ = std::process::Command::new(&installer_path)
                    .arg("/S")
                    .spawn();
                std::process::exit(0);
            }
        }
    }

    /// Starts the 1-hour periodic update check loop
    pub fn start_periodic_check(self: Arc<Self>) {
        tokio::spawn(async move {
            self.check_for_updates().await;
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                info!("[Updater] Periodic update check...");
                self.check_for_updates().await;
            }
        });
    }
}

/// Returns `true` iff `remote` is strictly newer than `current` using numeric `major.minor.patch` comparison.
pub fn is_newer_version(remote: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim()
            .trim_start_matches('v')
            .split(['.', '-', '+'])
            .take(3)
            .filter_map(|p| p.parse::<u64>().ok())
            .collect()
    };
    let r = parse(remote);
    let c = parse(current);
    let max_len = r.len().max(c.len());
    for i in 0..max_len {
        let rv = r.get(i).copied().unwrap_or(0);
        let cv = c.get(i).copied().unwrap_or(0);
        if rv != cv {
            return rv > cv;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_newer_version_compares_semver_numerically() {
        assert!(is_newer_version("1.1.83", "1.1.82"));
        assert!(is_newer_version("1.2.0", "1.1.99"));
        assert!(is_newer_version("v2.0.0", "1.9.9"));
        assert!(!is_newer_version("1.1.82", "1.1.82"));
        assert!(!is_newer_version("1.1.81", "1.1.82"));
        assert!(!is_newer_version("1.0.99", "1.1.0"));
    }

    #[test]
    fn trusted_github_https_url_blocks_http_and_non_github_hosts() {
        assert!(is_trusted_github_https_url(
            "https://github.com/eliasventuri/decco.engine/releases/download/v2.0.9/decco-engine-Setup-2.0.9.exe"
        ));
        assert!(is_trusted_github_https_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123/installer.exe"
        ));
        assert!(!is_trusted_github_https_url("http://github.com/a/b.exe"));
        assert!(!is_trusted_github_https_url("https://evil.com/installer.exe"));
        assert!(!is_trusted_github_https_url("https://evilgithub.com/installer.exe"));
        assert!(!is_trusted_github_https_url("https://user:pass@github.com/a.exe"));
    }

    #[test]
    fn sha256sums_parser_and_pe_verification_work() {
        let mut fake_pe = vec![0u8; MIN_INSTALLER_SIZE_BYTES + 16];
        fake_pe[0] = b'M';
        fake_pe[1] = b'Z';
        let expected = compute_sha256_hex(&fake_pe);

        let sums = format!(
            "{}  decco-engine-Setup-2.0.9.exe\n{}  decco-engine-latest.exe\n",
            expected, expected
        );
        assert_eq!(
            parse_sha256sums_entry(&sums, "decco-engine-Setup-2.0.9.exe").as_deref(),
            Some(expected.as_str())
        );
        assert!(verify_pe_and_sha256(&fake_pe, &expected).is_ok());

        // Tampered byte must fail SHA-256 check
        fake_pe[100] ^= 0xFF;
        assert!(verify_pe_and_sha256(&fake_pe, &expected).is_err());

        // Non-PE payload must fail MZ check even with matching SHA-256
        let non_pe = vec![0x41u8; MIN_INSTALLER_SIZE_BYTES + 16];
        let non_pe_hash = compute_sha256_hex(&non_pe);
        assert!(verify_pe_and_sha256(&non_pe, &non_pe_hash).is_err());
    }
}

