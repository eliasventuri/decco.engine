//! Pure-Rust Matroska (MKV/WebM) embedded subtitle cue extractor.
//!
//! Extracts `(start_ms, end_ms)` timing cues from embedded text subtitle tracks
//! (`S_TEXT/UTF8`, `S_TEXT/ASS`, `S_TEXT/SSA`, `S_TEXT/WEBVTT`) directly from an
//! HTTP stream without requiring `ffmpeg` or `ffprobe` — enabling 100% standalone
//! on-device Subtitle Auto-Sync on Android Mobile, Android TV, and Desktop.

use std::collections::HashMap;
use std::time::Duration;
use tokio_stream::StreamExt as _;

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
#[cfg(target_os = "android")]
const MAX_SCAN_BYTES: usize = 24 * 1024 * 1024; // Safe RAM budget for Android TV / low-RAM devices
#[cfg(not(target_os = "android"))]
const MAX_SCAN_BYTES: usize = 64 * 1024 * 1024; // Desktop cap for high-bitrate 4K MKVs
const INCREMENTAL_CHECK_STEP: usize = 8 * 1024 * 1024;
const EARLY_STOP_CUES: usize = 25;
const TARGET_CUES_PER_TRACK: usize = 160;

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
        .filter(|t| t.track_type == TRACK_TYPE_SUBTITLE && is_text_mkv_codec(&t.codec_id))
        .filter_map(|t| {
            let mut cues = cues_by_track.remove(&t.track_number)?;
            if cues.is_empty() {
                return None;
            }
            cues.sort_unstable();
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

    // Sort preferred reference tracks first: non-forced, English, Spanish, then most cues
    result.sort_by_key(|t| {
        let lang = t.language.to_ascii_lowercase();
        let forced_penalty = if t.is_forced { 10 } else { 0 };
        let lang_rank = if lang.starts_with("en") {
            0
        } else if lang.starts_with("es") || lang.starts_with("sp") {
            1
        } else {
            2
        };
        (forced_penalty, lang_rank, std::cmp::Reverse(t.cues.len()))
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
        .map(|t| t.track_type == TRACK_TYPE_SUBTITLE && is_text_mkv_codec(&t.codec_id))
        .unwrap_or(false)
}

/// Streams the initial portion of a local HTTP video proxy (`http://127.0.0.1:PORT/proxy/{hash}`)
/// and extracts embedded MKV text subtitle cues in pure Rust without spawning `ffmpeg`.
pub async fn extract_mkv_subtitle_cues_from_url(
    http_client: &reqwest::Client,
    proxy_url: &str,
    auth_token: Option<&str>,
) -> Vec<MkvSubtitleTrackCues> {
    let mut req = http_client.get(proxy_url);
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {}", tok));
    }

    let Ok(resp) = tokio::time::timeout(Duration::from_secs(6), req.send()).await else {
        return Vec::new();
    };
    let Ok(resp) = resp else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }

    let mut stream = resp.bytes_stream();
    let mut buf = Vec::with_capacity(2 * 1024 * 1024);
    let mut next_check_at = INCREMENTAL_CHECK_STEP;
    let mut early_result: Option<Vec<MkvSubtitleTrackCues>> = None;

    let _ = tokio::time::timeout(Duration::from_secs(12), async {
        while let Some(Ok(chunk)) = stream.next().await {
            if buf.is_empty() && chunk.len() >= 4 && &chunk[0..4] != &[0x1A, 0x45, 0xDF, 0xA3] {
                // Not an MKV/WebM container (e.g. MP4) — abort immediately
                buf.clear();
                break;
            }
            let remaining = MAX_SCAN_BYTES.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= next_check_at {
                let parsed = extract_mkv_subtitle_cues_from_bytes(&buf);
                if parsed.iter().any(|t| t.cues.len() >= EARLY_STOP_CUES) {
                    early_result = Some(parsed);
                    break;
                }
                next_check_at = buf.len().saturating_add(INCREMENTAL_CHECK_STEP);
            }
            if buf.len() >= MAX_SCAN_BYTES {
                break;
            }
        }
    })
    .await;

    if let Some(res) = early_result {
        return res;
    }

    if buf.len() < 64 {
        return Vec::new();
    }

    tokio::task::spawn_blocking(move || extract_mkv_subtitle_cues_from_bytes(&buf))
        .await
        .unwrap_or_default()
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
}
