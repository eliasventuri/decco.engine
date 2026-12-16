//! Pure-Rust Matroska (MKV/WebM) embedded subtitle cue extractor.
//!
//! Extracts `(start_ms, end_ms)` timing cues from embedded text subtitle tracks
//! (`S_TEXT/UTF8`, `S_TEXT/ASS`, `S_TEXT/SSA`, `S_TEXT/WEBVTT`) directly from an
//! HTTP stream without requiring `ffmpeg` or `ffprobe` — enabling 100% standalone
//! on-device Subtitle Auto-Sync on Android Mobile, Android TV, and Desktop.

use std::collections::HashMap;
use std::time::Duration;
use tokio_stream::StreamExt as _;
use tracing::{info, warn};

// Standard Matroska / EBML element IDs
const ID_EBML: u32 = 0x1A45DFA3;
const ID_SEGMENT: u32 = 0x18538067;
const ID_INFO: u32 = 0x1549A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const ID_TRACKS: u32 = 0x1654AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CODEC_ID: u32 = 0x86;
const ID_LANGUAGE: u32 = 0x22B59C;
const ID_LANGUAGE_BCP47: u32 = 0x22B59D;
const ID_FLAG_FORCED: u32 = 0x55AA;
const ID_CLUSTER: u32 = 0x1F43B675;
const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;

const TRACK_TYPE_SUBTITLE: u64 = 17;
const DEFAULT_TIMESTAMP_SCALE_NS: u64 = 1_000_000; // 1 ms
const DEFAULT_CUE_DURATION_MS: u64 = 2_000;
const HEADER_SCAN_BYTES: u64 = 2 * 1024 * 1024; // 2 MB for EBML + Info + Tracks
const SLICE_SCAN_BYTES: u64 = 5 * 1024 * 1024;  // 5 MB per Range sample (catches large 1080p/4K clusters)
const EARLY_SLICE_BYTES: u64 = 6 * 1024 * 1024; // 6 MB right after header (usually already buffered by player)
const TARGET_CUES_PER_TRACK: usize = 160;
const OPENSUBS_HASH_CHUNK: u64 = 65_536;        // 64 KB head + 64 KB tail for standard OpenSubtitles 64-bit hash

#[derive(Debug, Clone)]
pub struct MkvSubtitleTrackCues {
    pub track_number: u64,
    pub language: String,
    pub codec_id: String,
    pub is_forced: bool,
    pub cues: Vec<(u64, u64)>,
}

#[derive(Debug, Clone, Default)]
struct TrackMeta {
    track_number: u64,
    track_type: u64,
    codec_id: String,
    language: String,
    is_forced: bool,
}

fn is_text_mkv_codec(codec_id: &str) -> bool {
    let upper = codec_id.to_ascii_uppercase();
    upper.starts_with("S_TEXT/") || upper == "S_UTF8" || upper == "S_ASS" || upper == "S_SSA"
}

fn is_supported_mkv_subtitle_codec(codec_id: &str) -> bool {
    if is_text_mkv_codec(codec_id) {
        return true;
    }
    let upper = codec_id.to_ascii_uppercase();
    upper.starts_with("S_HDMV/PGS") || upper == "S_VOBSUB"
}

fn is_pgs_codec(codec_id: &str) -> bool {
    codec_id.to_ascii_uppercase().starts_with("S_HDMV/PGS")
}

/// PGS emits multiple consecutive blocks per subtitle line (composition/palette/object/end)
/// plus a clear-screen packet. Collapse bursts within 600ms into a single cue start.
fn normalize_track_cues(codec_id: &str, cues: &mut Vec<(u64, u64)>) {
    cues.sort_unstable();
    cues.dedup();
    if is_pgs_codec(codec_id) && cues.len() > 1 {
        let mut filtered: Vec<(u64, u64)> = Vec::with_capacity(cues.len());
        for &(s, e) in cues.iter() {
            if let Some(last) = filtered.last() {
                if s.saturating_sub(last.0) < 600 {
                    continue;
                }
            }
            filtered.push((s, e));
        }
        *cues = filtered;
    }
}

fn read_ebml_id(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *buf.get(pos)?;
    if first == 0 {
        return None;
    }
    let lz = first.leading_zeros() as usize;
    if lz > 3 {
        return None;
    }
    let len = lz + 1;
    if pos + len > buf.len() {
        return None;
    }
    let mut id: u32 = 0;
    for i in 0..len {
        id = (id << 8) | (buf[pos + i] as u32);
    }
    Some((id, len))
}

fn read_vint(buf: &[u8], pos: usize) -> Option<(u64, usize, bool)> {
    let first = *buf.get(pos)?;
    if first == 0 {
        return None;
    }
    let lz = first.leading_zeros() as usize;
    if lz > 7 {
        return None;
    }
    let len = lz + 1;
    if pos + len > buf.len() {
        return None;
    }
    let mask = if lz == 7 { 0u8 } else { (1u8 << (7 - lz)) - 1 };
    let mut val: u64 = (first & mask) as u64;
    for i in 1..len {
        val = (val << 8) | (buf[pos + i] as u64);
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    let is_unknown = val == all_ones;
    Some((val, len, is_unknown))
}

fn read_uint_be(slice: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in slice.iter().take(8) {
        v = (v << 8) | (b as u64);
    }
    v
}

/// Parses Matroska bytes in memory and extracts `(start_ms, end_ms)` cues for all
/// embedded text subtitle tracks found within the provided buffer.
pub fn extract_mkv_subtitle_cues_from_bytes(buf: &[u8]) -> Vec<MkvSubtitleTrackCues> {
    if buf.len() < 16 {
        return Vec::new();
    }
    // Verify EBML header magic (0x1A 0x45 0xDF 0xA3)
    if &buf[0..4] != &[0x1A, 0x45, 0xDF, 0xA3] {
        return Vec::new();
    }

    let mut timestamp_scale_ns: u64 = DEFAULT_TIMESTAMP_SCALE_NS;
    let mut tracks: HashMap<u64, TrackMeta> = HashMap::new();
    let mut cues_by_track: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();

    let mut pos = 0usize;
    let len = buf.len();

    while pos < len {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            len
        } else {
            data_start.saturating_add(size as usize).min(len)
        };

        match id {
            ID_EBML => {
                pos = data_end;
            }
            ID_SEGMENT => {
                // Descend into Segment children
                pos = data_start;
                parse_segment(
                    buf,
                    pos,
                    data_end,
                    &mut timestamp_scale_ns,
                    &mut tracks,
                    &mut cues_by_track,
                );
                break;
            }
            _ => {
                if data_end <= pos {
                    break;
                }
                pos = data_end;
            }
        }
    }

    let mut result: Vec<MkvSubtitleTrackCues> = tracks
        .into_values()
        .filter(|t| t.track_type == TRACK_TYPE_SUBTITLE && is_supported_mkv_subtitle_codec(&t.codec_id))
        .filter_map(|t| {
            let mut cues = cues_by_track.remove(&t.track_number)?;
            if cues.is_empty() {
                return None;
            }
            normalize_track_cues(&t.codec_id, &mut cues);
            Some(MkvSubtitleTrackCues {
                track_number: t.track_number,
                language: if t.language.is_empty() {
                    "und".to_string()
                } else {
                    t.language
                },
                codec_id: t.codec_id,
                is_forced: t.is_forced,
                cues,
            })
        })
        .collect();

    // Sort preferred reference tracks first: non-forced, text over bitmap, English, Spanish, then most cues
    result.sort_by_key(|t| {
        let lang = t.language.to_ascii_lowercase();
        let forced_penalty = if t.is_forced { 10 } else { 0 };
        let codec_rank = if is_text_mkv_codec(&t.codec_id) { 0 } else { 1 };
        let lang_rank = if lang.starts_with("en") {
            0
        } else if lang.starts_with("es") || lang.starts_with("sp") {
            1
        } else {
            2
        };
        (forced_penalty, codec_rank, lang_rank, std::cmp::Reverse(t.cues.len()))
    });

    result
}

fn parse_segment(
    buf: &[u8],
    mut pos: usize,
    end: usize,
    timestamp_scale_ns: &mut u64,
    tracks: &mut HashMap<u64, TrackMeta>,
    cues_by_track: &mut HashMap<u64, Vec<(u64, u64)>>,
) {
    while pos < end {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            end
        } else {
            data_start.saturating_add(size as usize).min(end)
        };

        match id {
            ID_INFO => {
                parse_info(buf, data_start, data_end, timestamp_scale_ns);
                pos = data_end;
            }
            ID_TRACKS => {
                parse_tracks(buf, data_start, data_end, tracks);
                pos = data_end;
            }
            ID_CLUSTER => {
                let cluster_end = parse_cluster(
                    buf,
                    data_start,
                    data_end,
                    is_unknown,
                    *timestamp_scale_ns,
                    tracks,
                    cues_by_track,
                );
                pos = if is_unknown { cluster_end } else { data_end };
                // Early exit once we have plenty of cues for alignment
                if cues_by_track.values().any(|v| v.len() >= TARGET_CUES_PER_TRACK) {
                    break;
                }
            }
            _ => {
                if data_end <= pos {
                    break;
                }
                pos = data_end;
            }
        }
    }
}

fn parse_info(buf: &[u8], mut pos: usize, end: usize, timestamp_scale_ns: &mut u64) {
    while pos < end {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            end
        } else {
            data_start.saturating_add(size as usize).min(end)
        };
        if id == ID_TIMESTAMP_SCALE && data_end <= buf.len() && data_end > data_start {
            let v = read_uint_be(&buf[data_start..data_end]);
            if v > 0 {
                *timestamp_scale_ns = v;
            }
        }
        if data_end <= pos {
            break;
        }
        pos = data_end;
    }
}

fn parse_tracks(buf: &[u8], mut pos: usize, end: usize, tracks: &mut HashMap<u64, TrackMeta>) {
    while pos < end {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            end
        } else {
            data_start.saturating_add(size as usize).min(end)
        };
        if id == ID_TRACK_ENTRY {
            let mut meta = TrackMeta::default();
            parse_track_entry(buf, data_start, data_end, &mut meta);
            if meta.track_number > 0 {
                tracks.insert(meta.track_number, meta);
            }
        }
        if data_end <= pos {
            break;
        }
        pos = data_end;
    }
}

fn parse_track_entry(buf: &[u8], mut pos: usize, end: usize, meta: &mut TrackMeta) {
    while pos < end {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            end
        } else {
            data_start.saturating_add(size as usize).min(end)
        };
        if data_end <= buf.len() && data_end >= data_start {
            let slice = &buf[data_start..data_end];
            match id {
                ID_TRACK_NUMBER => meta.track_number = read_uint_be(slice),
                ID_TRACK_TYPE => meta.track_type = read_uint_be(slice),
                ID_CODEC_ID => {
                    meta.codec_id = String::from_utf8_lossy(slice)
                        .trim_end_matches('\0')
                        .to_string();
                }
                ID_LANGUAGE => {
                    if meta.language.is_empty() {
                        meta.language = String::from_utf8_lossy(slice)
                            .trim_end_matches('\0')
                            .to_string();
                    }
                }
                ID_LANGUAGE_BCP47 => {
                    meta.language = String::from_utf8_lossy(slice)
                        .trim_end_matches('\0')
                        .to_string();
                }
                ID_FLAG_FORCED => meta.is_forced = read_uint_be(slice) != 0,
                _ => {}
            }
        }
        if data_end <= pos {
            break;
        }
        pos = data_end;
    }
}

fn parse_cluster(
    buf: &[u8],
    mut pos: usize,
    end: usize,
    cluster_unknown_size: bool,
    timestamp_scale_ns: u64,
    tracks: &HashMap<u64, TrackMeta>,
    cues_by_track: &mut HashMap<u64, Vec<(u64, u64)>>,
) -> usize {
    let mut cluster_ts: u64 = 0;

    while pos < end {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        // If this Cluster had unknown size and we encounter another top-level Segment child, stop here
        if cluster_unknown_size && matches!(id, ID_CLUSTER | ID_TRACKS | ID_INFO | ID_SEGMENT) {
            return pos;
        }
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            end
        } else {
            data_start.saturating_add(size as usize).min(end)
        };
        if data_end > buf.len() {
            break;
        }

        match id {
            ID_CLUSTER_TIMESTAMP => {
                cluster_ts = read_uint_be(&buf[data_start..data_end]);
            }
            ID_SIMPLE_BLOCK => {
                if let Some((track_num, start_ms)) =
                    parse_block_header(&buf[data_start..data_end], cluster_ts, timestamp_scale_ns)
                {
                    if is_target_subtitle_track(tracks, track_num) {
                        cues_by_track
                            .entry(track_num)
                            .or_default()
                            .push((start_ms, start_ms + DEFAULT_CUE_DURATION_MS));
                    }
                }
            }
            ID_BLOCK_GROUP => {
                parse_block_group(
                    buf,
                    data_start,
                    data_end,
                    cluster_ts,
                    timestamp_scale_ns,
                    tracks,
                    cues_by_track,
                );
            }
            _ => {}
        }

        if data_end <= pos {
            break;
        }
        pos = data_end;
    }
    pos
}

fn parse_block_group(
    buf: &[u8],
    mut pos: usize,
    end: usize,
    cluster_ts: u64,
    timestamp_scale_ns: u64,
    tracks: &HashMap<u64, TrackMeta>,
    cues_by_track: &mut HashMap<u64, Vec<(u64, u64)>>,
) {
    let mut block_info: Option<(u64, u64)> = None;
    let mut duration_ms: Option<u64> = None;

    while pos < end {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            end
        } else {
            data_start.saturating_add(size as usize).min(end)
        };
        if data_end > buf.len() {
            break;
        }

        match id {
            ID_BLOCK => {
                block_info =
                    parse_block_header(&buf[data_start..data_end], cluster_ts, timestamp_scale_ns);
            }
            ID_BLOCK_DURATION => {
                let raw_dur = read_uint_be(&buf[data_start..data_end]);
                let ms = (raw_dur.saturating_mul(timestamp_scale_ns)) / 1_000_000;
                if ms > 0 {
                    duration_ms = Some(ms);
                }
            }
            _ => {}
        }

        if data_end <= pos {
            break;
        }
        pos = data_end;
    }

    if let Some((track_num, start_ms)) = block_info {
        if is_target_subtitle_track(tracks, track_num) {
            let dur = duration_ms.unwrap_or(DEFAULT_CUE_DURATION_MS).clamp(250, 30_000);
            cues_by_track
                .entry(track_num)
                .or_default()
                .push((start_ms, start_ms + dur));
        }
    }
}

fn parse_block_header(slice: &[u8], cluster_ts: u64, timestamp_scale_ns: u64) -> Option<(u64, u64)> {
    let (track_num, vint_len, _) = read_vint(slice, 0)?;
    if vint_len + 3 > slice.len() {
        return None;
    }
    let rel_ts = i16::from_be_bytes([slice[vint_len], slice[vint_len + 1]]) as i64;
    let abs_ticks = (cluster_ts as i64 + rel_ts).max(0) as u64;
    let start_ms = abs_ticks.saturating_mul(timestamp_scale_ns) / 1_000_000;
    Some((track_num, start_ms))
}

fn is_target_subtitle_track(tracks: &HashMap<u64, TrackMeta>, track_num: u64) -> bool {
    tracks
        .get(&track_num)
        .map(|t| t.track_type == TRACK_TYPE_SUBTITLE && is_supported_mkv_subtitle_codec(&t.codec_id))
        .unwrap_or(false)
}

/// Scans an arbitrary mid-file byte slice (e.g. from an HTTP `Range` request) for Matroska
/// `Cluster` headers (`0x1F 0x43 0xB6 0x75`) followed by `ClusterTimestamp` (`0xE7`),
/// and extracts subtitle cues from all clusters found in the slice.
fn extract_clusters_from_slice(
    buf: &[u8],
    timestamp_scale_ns: u64,
    tracks: &HashMap<u64, TrackMeta>,
    cues_by_track: &mut HashMap<u64, Vec<(u64, u64)>>,
) {
    if buf.len() < 16 {
        return;
    }
    let mut pos = 0usize;
    let len = buf.len();
    while pos + 8 < len {
        // Look for Cluster ID magic: 0x1F 0x43 0xB6 0x75
        if buf[pos] == 0x1F
            && buf[pos + 1] == 0x43
            && buf[pos + 2] == 0xB6
            && buf[pos + 3] == 0x75
        {
            if let Some((size, size_len, is_unknown)) = read_vint(buf, pos + 4) {
                let data_start = pos + 4 + size_len;
                // Validate that the first child inside this Cluster is ClusterTimestamp (0xE7)
                // or Position (0xA7) or PrevSize (0xAB) to eliminate false magic matches
                let valid_first_child = read_ebml_id(buf, data_start)
                    .map(|(cid, _)| matches!(cid, ID_CLUSTER_TIMESTAMP | 0xA7 | 0xAB))
                    .unwrap_or(false);
                if valid_first_child {
                    let data_end = if is_unknown {
                        len
                    } else {
                        data_start.saturating_add(size as usize).min(len)
                    };
                    let cluster_end = parse_cluster(
                        buf,
                        data_start,
                        data_end,
                        is_unknown,
                        timestamp_scale_ns,
                        tracks,
                        cues_by_track,
                    );
                    let next_pos = if is_unknown { cluster_end } else { data_end };
                    pos = next_pos.max(pos + 4);
                    continue;
                }
            }
        }
        pos += 1;
    }
}

fn parse_content_range_total(header_val: Option<&str>) -> Option<u64> {
    let val = header_val?;
    let (_, total_str) = val.rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

async fn fetch_range_bytes(
    http_client: &reqwest::Client,
    proxy_url: &str,
    auth_token: Option<&str>,
    start: u64,
    end: u64,
    timeout_secs: u64,
    require_ebml_magic: bool,
) -> Option<(Vec<u8>, Option<u64>)> {
    let mut req = http_client
        .get(proxy_url)
        .header("Range", format!("bytes={}-{}", start, end));
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {}", tok));
    }

    let resp = tokio::time::timeout(Duration::from_secs(timeout_secs), req.send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }

    let total_size = parse_content_range_total(
        resp.headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
    )
    .or_else(|| {
        if start == 0 {
            resp.headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
        } else {
            None
        }
    });

    let max_bytes = (end.saturating_sub(start) + 1) as usize;
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::with_capacity(max_bytes.min(4 * 1024 * 1024));

    let _ = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        while let Some(Ok(chunk)) = stream.next().await {
            if require_ebml_magic
                && start == 0
                && buf.is_empty()
                && chunk.len() >= 4
                && &chunk[0..4] != &[0x1A, 0x45, 0xDF, 0xA3]
            {
                buf.clear();
                break;
            }
            let remaining = max_bytes.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= max_bytes {
                break;
            }
        }
    })
    .await;

    if buf.is_empty() {
        None
    } else {
        Some((buf, total_size))
    }
}

/// Extracts embedded MKV text subtitle cues directly from a local HTTP video proxy
/// (`http://127.0.0.1:PORT/proxy/{hash}`) using compact HTTP `Range` sampling:
/// 1. Reads the first 2 MB for EBML `Info` + `Tracks` (+ early clusters).
/// 2. Samples up to three 4 MB slices across the file (15%, 35%, 55%) to skip studio logos/intros
///    and collect real dialogue cues spanning the whole video while using <= 4 MB RAM at a time.
pub async fn extract_mkv_subtitle_cues_from_url(
    http_client: &reqwest::Client,
    proxy_url: &str,
    auth_token: Option<&str>,
) -> Vec<MkvSubtitleTrackCues> {
    let Some((header_buf, total_size)) = fetch_range_bytes(
        http_client,
        proxy_url,
        auth_token,
        0,
        HEADER_SCAN_BYTES - 1,
        10,
        true,
    )
    .await
    else {
        warn!("[MKV/AutoSync] Failed to fetch initial 2MB header from {}", proxy_url);
        return Vec::new();
    };

    if header_buf.len() < 16 || &header_buf[0..4] != &[0x1A, 0x45, 0xDF, 0xA3] {
        info!(
            "[MKV/AutoSync] Not a Matroska/EBML stream (first bytes={:02X?}, len={})",
            &header_buf[..header_buf.len().min(4)],
            header_buf.len()
        );
        return Vec::new();
    }

    let mut timestamp_scale_ns: u64 = DEFAULT_TIMESTAMP_SCALE_NS;
    let mut tracks: HashMap<u64, TrackMeta> = HashMap::new();
    let mut cues_by_track: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();

    // Parse EBML header + Info + Tracks + any initial clusters from first 2 MB
    let mut pos = 0usize;
    let len = header_buf.len();
    while pos < len {
        let Some((id, id_len)) = read_ebml_id(&header_buf, pos) else {
            break;
        };
        let Some((size, size_len, is_unknown)) = read_vint(&header_buf, pos + id_len) else {
            break;
        };
        let data_start = pos + id_len + size_len;
        let data_end = if is_unknown {
            len
        } else {
            data_start.saturating_add(size as usize).min(len)
        };
        match id {
            ID_EBML => pos = data_end,
            ID_SEGMENT => {
                parse_segment(
                    &header_buf,
                    data_start,
                    data_end,
                    &mut timestamp_scale_ns,
                    &mut tracks,
                    &mut cues_by_track,
                );
                break;
            }
            _ => {
                if data_end <= pos {
                    break;
                }
                pos = data_end;
            }
        }
    }
    drop(header_buf);

    // If Tracks was placed at the end of the MKV (valid in Matroska, common in some muxers), scan the tail 512 KB
    if tracks.is_empty() {
        if let Some(total) = total_size {
            if total > HEADER_SCAN_BYTES {
                let tail_len = (512 * 1024u64).min(total);
                let tail_start = total - tail_len;
                if let Some((tail_buf, _)) =
                    fetch_range_bytes(http_client, proxy_url, auth_token, tail_start, total - 1, 6, false).await
                {
                    let mut p = 0usize;
                    while p + 4 < tail_buf.len() {
                        if tail_buf[p] == 0x16
                            && tail_buf[p + 1] == 0x54
                            && tail_buf[p + 2] == 0xAE
                            && tail_buf[p + 3] == 0x6B
                        {
                            if let Some((sz, sz_len, is_unk)) = read_vint(&tail_buf, p + 4) {
                                let ds = p + 4 + sz_len;
                                let de = if is_unk {
                                    tail_buf.len()
                                } else {
                                    ds.saturating_add(sz as usize).min(tail_buf.len())
                                };
                                parse_tracks(&tail_buf, ds, de, &mut tracks);
                                if !tracks.is_empty() {
                                    break;
                                }
                            }
                        }
                        p += 1;
                    }
                }
            }
        }
    }

    let sub_tracks_found: Vec<String> = tracks
        .values()
        .filter(|t| t.track_type == TRACK_TYPE_SUBTITLE)
        .map(|t| format!("#{}({}:{})", t.track_number, t.language, t.codec_id))
        .collect();
    let has_supported_subs = tracks
        .values()
        .any(|t| t.track_type == TRACK_TYPE_SUBTITLE && is_supported_mkv_subtitle_codec(&t.codec_id));
    if !has_supported_subs {
        info!(
            "[MKV/AutoSync] No supported embedded subtitle tracks in MKV header (total tracks={}, sub tracks={:?})",
            tracks.len(),
            sub_tracks_found
        );
        return Vec::new();
    }

    // Sample 3 slices in PARALLEL so slow P2P pieces don't stall sequentially:
    // 1. Early slice (2MB..6MB): usually already buffered by sequential playback!
    // 2. 15% and 35% of the file: skip opening logos/credits and span real dialogue.
    if let Some(total) = total_size {
        if total > HEADER_SCAN_BYTES + 256 * 1024 {
            let early_start = HEADER_SCAN_BYTES;
            let early_end = (early_start + EARLY_SLICE_BYTES - 1).min(total - 1);

            let p15_start = ((total * 15) / 100).max(early_end + 1);
            let p35_start = ((total * 35) / 100).max(p15_start.saturating_add(SLICE_SCAN_BYTES));

            let f_early = fetch_range_bytes(http_client, proxy_url, auth_token, early_start, early_end, 10, false);
            let f_p15 = async {
                if p15_start < total {
                    let end = (p15_start + SLICE_SCAN_BYTES - 1).min(total - 1);
                    fetch_range_bytes(http_client, proxy_url, auth_token, p15_start, end, 10, false).await
                } else {
                    None
                }
            };
            let f_p35 = async {
                if p35_start < total {
                    let end = (p35_start + SLICE_SCAN_BYTES - 1).min(total - 1);
                    fetch_range_bytes(http_client, proxy_url, auth_token, p35_start, end, 10, false).await
                } else {
                    None
                }
            };

            let (r_early, r_p15, r_p35) = tokio::join!(f_early, f_p15, f_p35);
            for slice_opt in [r_early, r_p15, r_p35] {
                if let Some((slice_buf, _)) = slice_opt {
                    extract_clusters_from_slice(
                        &slice_buf,
                        timestamp_scale_ns,
                        &tracks,
                        &mut cues_by_track,
                    );
                }
            }

            // If still short on cues (< 12), try one fallback slice at 55%
            let max_cues = cues_by_track.values().map(|v| v.len()).max().unwrap_or(0);
            if max_cues < 12 {
                let p55_start = ((total * 55) / 100).max(HEADER_SCAN_BYTES);
                if p55_start < total {
                    let end = (p55_start + SLICE_SCAN_BYTES - 1).min(total - 1);
                    if let Some((slice_buf, _)) =
                        fetch_range_bytes(http_client, proxy_url, auth_token, p55_start, end, 7, false).await
                    {
                        extract_clusters_from_slice(
                            &slice_buf,
                            timestamp_scale_ns,
                            &tracks,
                            &mut cues_by_track,
                        );
                    }
                }
            }
        }
    }

    let mut result: Vec<MkvSubtitleTrackCues> = tracks
        .into_values()
        .filter(|t| t.track_type == TRACK_TYPE_SUBTITLE && is_supported_mkv_subtitle_codec(&t.codec_id))
        .filter_map(|t| {
            let mut cues = cues_by_track.remove(&t.track_number)?;
            if cues.is_empty() {
                return None;
            }
            normalize_track_cues(&t.codec_id, &mut cues);
            Some(MkvSubtitleTrackCues {
                track_number: t.track_number,
                language: if t.language.is_empty() {
                    "und".to_string()
                } else {
                    t.language
                },
                codec_id: t.codec_id,
                is_forced: t.is_forced,
                cues,
            })
        })
        .collect();

    result.sort_by_key(|t| {
        let lang = t.language.to_ascii_lowercase();
        let forced_penalty = if t.is_forced { 10 } else { 0 };
        let codec_rank = if is_text_mkv_codec(&t.codec_id) { 0 } else { 1 };
        let lang_rank = if lang.starts_with("en") {
            0
        } else if lang.starts_with("es") || lang.starts_with("sp") {
            1
        } else {
            2
        };
        (forced_penalty, codec_rank, lang_rank, std::cmp::Reverse(t.cues.len()))
    });

    info!(
        "[MKV/AutoSync] Extracted {} reference tracks from MKV (sub tracks={:?}, best cues={})",
        result.len(),
        sub_tracks_found,
        result.first().map(|r| r.cues.len()).unwrap_or(0)
    );

    result
}

/// Computes the standard OpenSubtitles 64-bit moviehash from the first 64 KB,
/// last 64 KB, and exact total byte size of a video file.
/// Works on ANY container (MKV, MP4, AVI, WebM) regardless of embedded subtitle tracks.
pub fn compute_opensubtitles_hash_from_chunks(
    head_64k: &[u8],
    tail_64k: &[u8],
    file_size: u64,
) -> Option<String> {
    if file_size < OPENSUBS_HASH_CHUNK * 2
        || head_64k.len() < OPENSUBS_HASH_CHUNK as usize
        || tail_64k.len() < OPENSUBS_HASH_CHUNK as usize
    {
        return None;
    }
    let mut hash: u64 = file_size;
    for chunk in head_64k[..OPENSUBS_HASH_CHUNK as usize].chunks_exact(8) {
        let val = u64::from_le_bytes(chunk.try_into().ok()?);
        hash = hash.wrapping_add(val);
    }
    for chunk in tail_64k[..OPENSUBS_HASH_CHUNK as usize].chunks_exact(8) {
        let val = u64::from_le_bytes(chunk.try_into().ok()?);
        hash = hash.wrapping_add(val);
    }
    Some(format!("{:016x}", hash))
}

/// Fetches the first 64 KB and last 64 KB of the active proxy stream in parallel
/// and returns `(opensubtitles_hash_hex, total_file_size)`.
pub async fn compute_opensubtitles_hash_from_url(
    http_client: &reqwest::Client,
    proxy_url: &str,
    auth_token: Option<&str>,
) -> Option<(String, u64)> {
    // 1. Fetch first 64 KB (already cached at playback start) to get head bytes + total file size
    let (head_buf, total_opt) = fetch_range_bytes(
        http_client,
        proxy_url,
        auth_token,
        0,
        OPENSUBS_HASH_CHUNK - 1,
        6,
        false,
    )
    .await?;
    let total_size = total_opt?;
    if total_size < OPENSUBS_HASH_CHUNK * 2 || head_buf.len() < OPENSUBS_HASH_CHUNK as usize {
        return None;
    }

    // 2. Fetch last 64 KB (usually already prioritized by MKV/MP4 moov/cues players)
    let tail_start = total_size - OPENSUBS_HASH_CHUNK;
    let (tail_buf, _) = fetch_range_bytes(
        http_client,
        proxy_url,
        auth_token,
        tail_start,
        total_size - 1,
        8,
        false,
    )
    .await?;
    if tail_buf.len() < OPENSUBS_HASH_CHUNK as usize {
        return None;
    }

    let hash_hex = compute_opensubtitles_hash_from_chunks(&head_buf, &tail_buf, total_size)?;
    info!(
        "[AutoSync/OSHash] Computed OpenSubtitles videoHash={} (size={})",
        hash_hex, total_size
    );
    Some((hash_hex, total_size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle_sync::{align_cues, ReferenceTrack};

    fn write_ebml_elem(out: &mut Vec<u8>, id: u32, payload: &[u8]) {
        // Write ID bytes (skip leading zero bytes)
        let bytes = id.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&bytes[start..]);

        // Write VINT size (1-byte or 2-byte)
        let len = payload.len();
        if len < 127 {
            out.push(0x80 | (len as u8));
        } else {
            out.push(0x40 | ((len >> 8) as u8));
            out.push((len & 0xFF) as u8);
        }
        out.extend_from_slice(payload);
    }

    #[test]
    fn test_extract_mkv_cues_and_align() {
        // Build a valid minimal MKV in memory with 1 English S_TEXT/UTF8 subtitle track and 70 cues
        let mut mkv = Vec::new();
        write_ebml_elem(&mut mkv, ID_EBML, &[0x42, 0x86, 0x81, 0x01]);

        let mut seg = Vec::new();

        // Info: TimestampScale = 1_000_000 (1ms)
        let mut info = Vec::new();
        write_ebml_elem(&mut info, ID_TIMESTAMP_SCALE, &1_000_000u32.to_be_bytes());
        write_ebml_elem(&mut seg, ID_INFO, &info);

        // Tracks: Track #3 = Subtitle S_TEXT/UTF8 eng
        let mut entry = Vec::new();
        write_ebml_elem(&mut entry, ID_TRACK_NUMBER, &[3]);
        write_ebml_elem(&mut entry, ID_TRACK_TYPE, &[17]);
        write_ebml_elem(&mut entry, ID_CODEC_ID, b"S_TEXT/UTF8");
        write_ebml_elem(&mut entry, ID_LANGUAGE, b"eng");
        let mut tracks = Vec::new();
        write_ebml_elem(&mut tracks, ID_TRACK_ENTRY, &entry);
        write_ebml_elem(&mut seg, ID_TRACKS, &tracks);

        // Clusters with 70 non-periodic cues
        let mut expected_cues = Vec::new();
        let mut cursor = 4_000u64;
        for i in 0..70u64 {
            let dur = 1_600 + ((i * 677) % 2_100);
            let gap = 900 + ((i * 1_733) % 4_800);
            let mut cluster = Vec::new();
            write_ebml_elem(&mut cluster, ID_CLUSTER_TIMESTAMP, &(cursor as u32).to_be_bytes());

            let mut bg = Vec::new();
            // Block: track #3 (VINT 0x83), rel_ts = 0, flags = 0, payload = "Hi"
            write_ebml_elem(&mut bg, ID_BLOCK, &[0x83, 0x00, 0x00, 0x00, b'H', b'i']);
            write_ebml_elem(&mut bg, ID_BLOCK_DURATION, &(dur as u16).to_be_bytes());
            write_ebml_elem(&mut cluster, ID_BLOCK_GROUP, &bg);
            write_ebml_elem(&mut seg, ID_CLUSTER, &cluster);

            expected_cues.push((cursor, cursor + dur));
            cursor += dur + gap;
        }

        // Write Segment with unknown size (0x01FFFFFFFFFFFFFF) like real streaming MKVs
        mkv.extend_from_slice(&ID_SEGMENT.to_be_bytes());
        mkv.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        mkv.extend_from_slice(&seg);

        let extracted = extract_mkv_subtitle_cues_from_bytes(&mkv);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].language, "eng");
        assert_eq!(extracted[0].cues.len(), 70);
        assert_eq!(extracted[0].cues[0], expected_cues[0]);

        // Verify end-to-end alignment with a -2750ms shifted external subtitle
        let shifted_ext: Vec<(u64, u64)> = expected_cues
            .iter()
            .map(|&(s, e)| (s - 2_750, e - 2_750))
            .collect();
        let reference = ReferenceTrack::from_cues(&extracted[0].cues).expect("reference");
        let aligned = align_cues(&[reference], &shifted_ext).expect("aligned");
        assert_eq!(aligned.offset_ms, 2_750);
    }

    #[test]
    fn test_compute_opensubtitles_hash_from_chunks() {
        let mut head = vec![0u8; 65_536];
        let mut tail = vec![0u8; 65_536];
        head[0..8].copy_from_slice(&1u64.to_le_bytes());
        tail[0..8].copy_from_slice(&2u64.to_le_bytes());
        let file_size = 1_000_000u64;
        let hash = compute_opensubtitles_hash_from_chunks(&head, &tail, file_size).expect("hash");
        assert_eq!(hash, format!("{:016x}", file_size + 3));
    }
}
