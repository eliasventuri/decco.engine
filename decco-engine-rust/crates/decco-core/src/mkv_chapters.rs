//! Pure-Rust Matroska (MKV/WebM) chapter extractor and outro/credits detector.
//!
//! Extracts embedded `Chapters` (with `start_ms`, `end_ms`, `title`) directly from
//! a local file or HTTP Range stream without requiring `ffmpeg` or `ffprobe` —
//! enabling 100% standalone chapter & end-credits detection on Desktop, Web,
//! Android Mobile, and Android TV.

use serde::Serialize;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;
use tokio_stream::StreamExt as _;
use tracing::info;

// Standard Matroska / EBML element IDs
const ID_EBML: u32 = 0x1A45DFA3;
const ID_SEGMENT: u32 = 0x18538067;
const ID_SEEK_HEAD: u32 = 0x114D9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POSITION: u32 = 0x53AC;
const ID_INFO: u32 = 0x1549A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const ID_DURATION: u32 = 0x4489;
const ID_CHAPTERS: u32 = 0x1043A770;
const ID_EDITION_ENTRY: u32 = 0x45B9;
const ID_EDITION_FLAG_HIDDEN: u32 = 0x45BD;
const ID_EDITION_FLAG_DEFAULT: u32 = 0x45DB;
const ID_CHAPTER_ATOM: u32 = 0xB6;
const ID_CHAPTER_TIME_START: u32 = 0x91;
const ID_CHAPTER_TIME_END: u32 = 0x92;
const ID_CHAPTER_FLAG_HIDDEN: u32 = 0x98;
const ID_CHAPTER_DISPLAY: u32 = 0x80;
const ID_CHAP_STRING: u32 = 0x85;
const ID_CLUSTER: u32 = 0x1F43B675;

const DEFAULT_TIMESTAMP_SCALE_NS: u64 = 1_000_000; // 1 ms
const HEADER_SCAN_BYTES: u64 = 512 * 1024; // 512 KB for EBML + SeekHead + Info + early Chapters
const CHAPTERS_SLICE_BYTES: u64 = 256 * 1024; // 256 KB for remote Chapters / tail fallback

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MediaChapter {
    pub title: String,
    pub start_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChaptersResult {
    pub chapters: Vec<MediaChapter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outro_start_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outro_title: Option<String>,
    pub source: String,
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

fn read_float_be(slice: &[u8]) -> Option<f64> {
    match slice.len() {
        4 => Some(f32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]) as f64),
        8 => Some(f64::from_be_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ])),
        _ => None,
    }
}

#[derive(Debug, Default)]
struct HeaderScan {
    segment_data_offset: Option<u64>,
    timestamp_scale_ns: u64,
    duration_raw: Option<f64>,
    chapters: Vec<MediaChapter>,
    chapters_seek_pos: Option<u64>,
    info_seek_pos: Option<u64>,
}

fn parse_info_element(buf: &[u8]) -> (Option<u64>, Option<f64>) {
    let mut pos = 0usize;
    let mut ts_scale: Option<u64> = None;
    let mut duration: Option<f64> = None;

    while pos < buf.len() {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        pos += id_len;
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos) else {
            break;
        };
        pos += size_len;
        if is_unknown {
            break;
        }
        let end = (pos as u64).saturating_add(size).min(buf.len() as u64) as usize;
        let data = &buf[pos..end];
        match id {
            ID_TIMESTAMP_SCALE => {
                let v = read_uint_be(data);
                if v > 0 {
                    ts_scale = Some(v);
                }
            }
            ID_DURATION => {
                if let Some(d) = read_float_be(data) {
                    if d.is_finite() && d > 0.0 {
                        duration = Some(d);
                    }
                }
            }
            _ => {}
        }
        pos = end;
    }

    (ts_scale, duration)
}

fn parse_seek_head_element(
    buf: &[u8],
    chapters_seek_pos: &mut Option<u64>,
    info_seek_pos: &mut Option<u64>,
) {
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        pos += id_len;
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos) else {
            break;
        };
        pos += size_len;
        if is_unknown {
            break;
        }
        let end = (pos as u64).saturating_add(size).min(buf.len() as u64) as usize;
        if id == ID_SEEK {
            let mut sp = pos;
            let mut seek_id: Option<u32> = None;
            let mut seek_pos: Option<u64> = None;
            while sp < end {
                let Some((cid, cid_len)) = read_ebml_id(buf, sp) else {
                    break;
                };
                sp += cid_len;
                let Some((csize, csize_len, cunk)) = read_vint(buf, sp) else {
                    break;
                };
                sp += csize_len;
                if cunk {
                    break;
                }
                let cend = (sp as u64).saturating_add(csize).min(end as u64) as usize;
                let cdata = &buf[sp..cend];
                match cid {
                    ID_SEEK_ID => {
                        if !cdata.is_empty() && cdata.len() <= 4 {
                            seek_id = Some(read_uint_be(cdata) as u32);
                        }
                    }
                    ID_SEEK_POSITION => {
                        seek_pos = Some(read_uint_be(cdata));
                    }
                    _ => {}
                }
                sp = cend;
            }
            if let (Some(sid), Some(spos)) = (seek_id, seek_pos) {
                if sid == ID_CHAPTERS && chapters_seek_pos.is_none() {
                    *chapters_seek_pos = Some(spos);
                } else if sid == ID_INFO && info_seek_pos.is_none() {
                    *info_seek_pos = Some(spos);
                }
            }
        }
        pos = end;
    }
}

fn parse_chapter_atom(buf: &[u8], out: &mut Vec<MediaChapter>) {
    let mut pos = 0usize;
    let mut start_ns: Option<u64> = None;
    let mut end_ns: Option<u64> = None;
    let mut hidden = false;
    let mut title: Option<String> = None;
    let mut nested_atoms: Vec<(usize, usize)> = Vec::new();

    while pos < buf.len() {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        pos += id_len;
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos) else {
            break;
        };
        pos += size_len;
        if is_unknown {
            break;
        }
        let end = (pos as u64).saturating_add(size).min(buf.len() as u64) as usize;
        let data = &buf[pos..end];
        match id {
            ID_CHAPTER_TIME_START => {
                start_ns = Some(read_uint_be(data));
            }
            ID_CHAPTER_TIME_END => {
                end_ns = Some(read_uint_be(data));
            }
            ID_CHAPTER_FLAG_HIDDEN => {
                hidden = read_uint_be(data) != 0;
            }
            ID_CHAPTER_DISPLAY => {
                let mut dp = pos;
                while dp < end {
                    let Some((did, did_len)) = read_ebml_id(buf, dp) else {
                        break;
                    };
                    dp += did_len;
                    let Some((dsize, dsize_len, dunk)) = read_vint(buf, dp) else {
                        break;
                    };
                    dp += dsize_len;
                    if dunk {
                        break;
                    }
                    let dend = (dp as u64).saturating_add(dsize).min(end as u64) as usize;
                    if did == ID_CHAP_STRING && title.is_none() {
                        let s = String::from_utf8_lossy(&buf[dp..dend]).trim().to_string();
                        if !s.is_empty() {
                            title = Some(s);
                        }
                    }
                    dp = dend;
                }
            }
            ID_CHAPTER_ATOM => {
                nested_atoms.push((pos, end));
            }
            _ => {}
        }
        pos = end;
    }

    if !hidden {
        if let Some(sns) = start_ns {
            let start_ms = sns / 1_000_000;
            let end_ms = end_ns.map(|ens| ens / 1_000_000).filter(|&e| e > start_ms);
            out.push(MediaChapter {
                title: title.unwrap_or_default(),
                start_ms,
                end_ms,
            });
        }
        for (ns, ne) in nested_atoms {
            parse_chapter_atom(&buf[ns..ne], out);
        }
    }
}

fn parse_chapters_element(buf: &[u8]) -> Vec<MediaChapter> {
    let mut pos = 0usize;
    let mut default_edition: Option<Vec<MediaChapter>> = None;
    let mut first_visible_edition: Option<Vec<MediaChapter>> = None;

    while pos < buf.len() {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        pos += id_len;
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos) else {
            break;
        };
        pos += size_len;
        if is_unknown {
            break;
        }
        let end = (pos as u64).saturating_add(size).min(buf.len() as u64) as usize;
        if id == ID_EDITION_ENTRY {
            let mut ep = pos;
            let mut is_hidden = false;
            let mut is_default = false;
            let mut atoms: Vec<MediaChapter> = Vec::new();
            while ep < end {
                let Some((eid, eid_len)) = read_ebml_id(buf, ep) else {
                    break;
                };
                ep += eid_len;
                let Some((esize, esize_len, eunk)) = read_vint(buf, ep) else {
                    break;
                };
                ep += esize_len;
                if eunk {
                    break;
                }
                let eend = (ep as u64).saturating_add(esize).min(end as u64) as usize;
                match eid {
                    ID_EDITION_FLAG_HIDDEN => {
                        is_hidden = read_uint_be(&buf[ep..eend]) != 0;
                    }
                    ID_EDITION_FLAG_DEFAULT => {
                        is_default = read_uint_be(&buf[ep..eend]) != 0;
                    }
                    ID_CHAPTER_ATOM => {
                        parse_chapter_atom(&buf[ep..eend], &mut atoms);
                    }
                    _ => {}
                }
                ep = eend;
            }
            if !is_hidden && !atoms.is_empty() {
                if is_default && default_edition.is_none() {
                    default_edition = Some(atoms);
                } else if first_visible_edition.is_none() {
                    first_visible_edition = Some(atoms);
                }
            }
        }
        pos = end;
    }

    let mut chapters = default_edition.or(first_visible_edition).unwrap_or_default();
    chapters.sort_by_key(|c| c.start_ms);
    chapters
}

fn scan_mkv_header(buf: &[u8]) -> HeaderScan {
    let mut scan = HeaderScan {
        timestamp_scale_ns: DEFAULT_TIMESTAMP_SCALE_NS,
        ..Default::default()
    };

    if buf.len() < 16 || &buf[0..4] != &[0x1A, 0x45, 0xDF, 0xA3] {
        return scan;
    }

    let mut pos = 0usize;
    while pos < buf.len() {
        let Some((id, id_len)) = read_ebml_id(buf, pos) else {
            break;
        };
        pos += id_len;
        let Some((size, size_len, is_unknown)) = read_vint(buf, pos) else {
            break;
        };
        pos += size_len;

        if id == ID_EBML {
            if is_unknown {
                break;
            }
            pos = (pos as u64).saturating_add(size).min(buf.len() as u64) as usize;
            continue;
        }

        if id == ID_SEGMENT {
            scan.segment_data_offset = Some(pos as u64);
            let seg_end = if is_unknown {
                buf.len()
            } else {
                (pos as u64).saturating_add(size).min(buf.len() as u64) as usize
            };

            let mut sp = pos;
            while sp < seg_end {
                let Some((cid, cid_len)) = read_ebml_id(buf, sp) else {
                    break;
                };
                sp += cid_len;
                let Some((csize, csize_len, cunk)) = read_vint(buf, sp) else {
                    break;
                };
                sp += csize_len;

                // Stop at first media Cluster; Chapters after clusters are located via SeekHead
                if cid == ID_CLUSTER {
                    break;
                }
                if cunk {
                    break;
                }
                let cend_u64 = (sp as u64).saturating_add(csize);
                if cend_u64 > seg_end as u64 {
                    // Element extends past our header slice
                    break;
                }
                let cend = cend_u64 as usize;
                match cid {
                    ID_SEEK_HEAD => {
                        parse_seek_head_element(
                            &buf[sp..cend],
                            &mut scan.chapters_seek_pos,
                            &mut scan.info_seek_pos,
                        );
                    }
                    ID_INFO => {
                        let (ts, dur) = parse_info_element(&buf[sp..cend]);
                        if let Some(t) = ts {
                            scan.timestamp_scale_ns = t;
                        }
                        if dur.is_some() {
                            scan.duration_raw = dur;
                        }
                    }
                    ID_CHAPTERS => {
                        let parsed = parse_chapters_element(&buf[sp..cend]);
                        if !parsed.is_empty() {
                            scan.chapters = parsed;
                        }
                    }
                    _ => {}
                }
                sp = cend;
            }
            break;
        }

        if is_unknown {
            break;
        }
        pos = (pos as u64).saturating_add(size).min(buf.len() as u64) as usize;
    }

    scan
}

/// Scans an arbitrary buffer slice for a top-level `Chapters` (`0x1043A770`) EBML element.
fn find_and_parse_chapters_in_slice(buf: &[u8]) -> Vec<MediaChapter> {
    let magic = [0x10u8, 0x43, 0xA7, 0x70];
    let mut search_from = 0usize;
    while search_from + 6 <= buf.len() {
        let Some(rel) = buf[search_from..]
            .windows(4)
            .position(|w| w == magic)
        else {
            break;
        };
        let pos = search_from + rel;
        if let Some((size, size_len, is_unknown)) = read_vint(buf, pos + 4) {
            if !is_unknown && size > 0 && size <= 4 * 1024 * 1024 {
                let data_start = pos + 4 + size_len;
                let data_end = (data_start as u64)
                    .saturating_add(size)
                    .min(buf.len() as u64) as usize;
                let parsed = parse_chapters_element(&buf[data_start..data_end]);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
        search_from = pos + 4;
    }
    Vec::new()
}

fn find_and_parse_info_in_slice(buf: &[u8]) -> (Option<u64>, Option<f64>) {
    let magic = [0x15u8, 0x49, 0xA9, 0x66];
    if let Some(pos) = buf.windows(4).position(|w| w == magic) {
        if let Some((size, size_len, is_unknown)) = read_vint(buf, pos + 4) {
            if !is_unknown && size > 0 && size <= 1024 * 1024 {
                let data_start = pos + 4 + size_len;
                let data_end = (data_start as u64)
                    .saturating_add(size)
                    .min(buf.len() as u64) as usize;
                return parse_info_element(&buf[data_start..data_end]);
            }
        }
    }
    (None, None)
}

/// Normalizes a chapter title for outro/credits keyword matching.
fn normalize_title(title: &str) -> String {
    title
        .to_lowercase()
        .replace('é', "e")
        .replace('è', "e")
        .replace('ê', "e")
        .replace('ó', "o")
        .replace('ò', "o")
        .replace('í', "i")
        .replace('ì', "i")
        .replace('á', "a")
        .replace('à', "a")
        .replace('ú', "u")
        .replace('ù', "u")
        .replace('ç', "c")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns true if a chapter title explicitly represents end credits / outro / ending / next-episode preview.
pub fn is_outro_chapter_title(title: &str) -> bool {
    let norm = normalize_title(title);
    if norm.is_empty() {
        return false;
    }
    // Exclude story scenes that could falsely match
    if norm.contains("epilogue") || norm.contains("epilogo") {
        return false;
    }

    // Exact whole-title matches
    let exact_matches = [
        "ed",
        "ed1",
        "ed2",
        "ed 1",
        "ed 2",
        "end",
        "ending",
        "ending 1",
        "ending 2",
        "outro",
        "credits",
        "credit",
        "creditos",
        "end credits",
        "closing credits",
        "closing",
        "closing theme",
        "ending theme",
        "ending song",
        "end theme",
        "end titles",
        "closing titles",
        "creditos finales",
        "cierre",
        "preview",
        "next episode",
        "next time",
        "avance",
        "proximo episodio",
        "generique",
        "generique de fin",
        "episode suivant",
        "apercu",
        "titoli di coda",
        "sigla finale",
        "prossimo episodio",
        "anteprima",
    ];
    if exact_matches.contains(&norm.as_str()) {
        return true;
    }

    // Phrase containment matches
    let phrase_matches = [
        "end credits",
        "closing credits",
        "creditos finales",
        "ending theme",
        "ending song",
        "closing theme",
        "end titles",
        "closing titles",
        "next episode",
        "proximo episodio",
        "generique de fin",
        "episode suivant",
        "titoli di coda",
        "sigla finale",
        "prossimo episodio",
    ];
    if phrase_matches.iter().any(|p| norm.contains(p)) {
        return true;
    }

    // Token-level matches
    let tokens: Vec<&str> = norm.split_whitespace().collect();
    for tok in &tokens {
        if matches!(*tok, "credits" | "creditos" | "outro" | "ending" | "ed") {
            return true;
        }
    }

    false
}

/// Detects the earliest outro/credits chapter in the final portion of an episode.
/// Returns `(outro_start_ms, chapter_title)`.
pub fn detect_outro_start_ms(
    chapters: &[MediaChapter],
    duration_ms: Option<u64>,
) -> Option<(u64, String)> {
    if chapters.is_empty() {
        return None;
    }

    // Max distance from end to consider a credits/outro chapter valid (6 minutes)
    const MAX_OUTRO_FROM_END_MS: u64 = 6 * 60 * 1000;
    // Ignore chapters right at the very end (< 5s remaining)
    const MIN_REMAINING_MS: u64 = 5_000;

    let mut matches: Vec<(u64, String)> = Vec::new();
    for ch in chapters {
        if !is_outro_chapter_title(&ch.title) {
            continue;
        }
        if let Some(dur) = duration_ms {
            if dur == 0 || ch.start_ms >= dur {
                continue;
            }
            let remaining = dur.saturating_sub(ch.start_ms);
            // Must be in the final 40% of the video and within 6 minutes of the end
            if ch.start_ms < (dur * 60 / 100) {
                continue;
            }
            if remaining > MAX_OUTRO_FROM_END_MS || remaining < MIN_REMAINING_MS {
                continue;
            }
        } else {
            // Without known duration, ignore anything in the first 3 minutes
            if ch.start_ms < 3 * 60 * 1000 {
                continue;
            }
        }
        matches.push((ch.start_ms, ch.title.clone()));
    }

    // Pick the earliest matching outro/credits chapter in the final window
    // (e.g. if both "Ending" and "Preview" exist, trigger at "Ending").
    matches.sort_by_key(|(start, _)| *start);
    matches.into_iter().next()
}

fn finalize_chapters_result(
    mut chapters: Vec<MediaChapter>,
    duration_ms: Option<u64>,
    source: &str,
) -> ChaptersResult {
    chapters.sort_by_key(|c| c.start_ms);

    // Fill missing end_ms from subsequent chapter or total duration
    for i in 0..chapters.len() {
        if chapters[i].end_ms.is_none() {
            if i + 1 < chapters.len() && chapters[i + 1].start_ms > chapters[i].start_ms {
                chapters[i].end_ms = Some(chapters[i + 1].start_ms);
            } else if let Some(dur) = duration_ms {
                if dur > chapters[i].start_ms {
                    chapters[i].end_ms = Some(dur);
                }
            }
        }
    }

    let (outro_start_ms, outro_title) = match detect_outro_start_ms(&chapters, duration_ms) {
        Some((ms, title)) => (Some(ms), Some(title)),
        None => (None, None),
    };

    ChaptersResult {
        chapters,
        duration_ms,
        outro_start_ms,
        outro_title,
        source: source.to_string(),
    }
}

/// Extracts chapters directly from a complete MKV buffer in memory.
pub fn extract_mkv_chapters_from_bytes(buf: &[u8], fallback_duration_ms: Option<u64>) -> ChaptersResult {
    let mut scan = scan_mkv_header(buf);

    if scan.chapters.is_empty() {
        if let (Some(seg_off), Some(seek_pos)) = (scan.segment_data_offset, scan.chapters_seek_pos) {
            let abs = seg_off.saturating_add(seek_pos) as usize;
            if abs < buf.len() {
                scan.chapters = find_and_parse_chapters_in_slice(&buf[abs..]);
            }
        }
    }
    if scan.chapters.is_empty() {
        scan.chapters = find_and_parse_chapters_in_slice(buf);
    }

    let duration_ms = scan
        .duration_raw
        .map(|d| ((d * scan.timestamp_scale_ns as f64) / 1_000_000.0).round() as u64)
        .filter(|&ms| ms > 0)
        .or(fallback_duration_ms);

    finalize_chapters_result(scan.chapters, duration_ms, "mkv-bytes")
}

/// Extracts chapters from a local MKV file using minimal seeks (header + SeekHead target).
pub fn extract_mkv_chapters_from_file(
    path: &Path,
    fallback_duration_ms: Option<u64>,
) -> ChaptersResult {
    let Ok(mut file) = std::fs::File::open(path) else {
        return ChaptersResult {
            source: "file-open-failed".to_string(),
            ..Default::default()
        };
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len < 16 {
        return ChaptersResult {
            source: "too-small".to_string(),
            ..Default::default()
        };
    }

    let head_len = file_len.min(HEADER_SCAN_BYTES) as usize;
    let mut head_buf = vec![0u8; head_len];
    if file.read_exact(&mut head_buf).is_err() {
        return ChaptersResult {
            source: "read-failed".to_string(),
            ..Default::default()
        };
    }
    if &head_buf[0..4] != &[0x1A, 0x45, 0xDF, 0xA3] {
        return ChaptersResult {
            source: "not-mkv".to_string(),
            ..Default::default()
        };
    }

    let mut scan = scan_mkv_header(&head_buf);

    // Follow Info SeekPosition if Info was placed at the end of the file
    if scan.duration_raw.is_none() {
        if let (Some(seg_off), Some(info_pos)) = (scan.segment_data_offset, scan.info_seek_pos) {
            let abs = seg_off.saturating_add(info_pos);
            if abs < file_len && file.seek(SeekFrom::Start(abs)).is_ok() {
                let to_read = (file_len - abs).min(64 * 1024) as usize;
                let mut slice = vec![0u8; to_read];
                if file.read_exact(&mut slice).is_ok() {
                    let (ts, dur) = find_and_parse_info_in_slice(&slice);
                    if let Some(t) = ts {
                        scan.timestamp_scale_ns = t;
                    }
                    if dur.is_some() {
                        scan.duration_raw = dur;
                    }
                }
            }
        }
    }

    // Follow Chapters SeekPosition if Chapters were not in the initial 512 KB
    if scan.chapters.is_empty() {
        if let (Some(seg_off), Some(ch_pos)) = (scan.segment_data_offset, scan.chapters_seek_pos) {
            let abs = seg_off.saturating_add(ch_pos);
            if abs < file_len && file.seek(SeekFrom::Start(abs)).is_ok() {
                let to_read = (file_len - abs).min(CHAPTERS_SLICE_BYTES) as usize;
                let mut slice = vec![0u8; to_read];
                if file.read_exact(&mut slice).is_ok() {
                    scan.chapters = find_and_parse_chapters_in_slice(&slice);
                }
            }
        }
    }

    // Tail fallback if SeekHead didn't point to Chapters
    if scan.chapters.is_empty() && file_len > HEADER_SCAN_BYTES {
        let tail_start = file_len.saturating_sub(CHAPTERS_SLICE_BYTES);
        if file.seek(SeekFrom::Start(tail_start)).is_ok() {
            let to_read = (file_len - tail_start) as usize;
            let mut slice = vec![0u8; to_read];
            if file.read_exact(&mut slice).is_ok() {
                scan.chapters = find_and_parse_chapters_in_slice(&slice);
            }
        }
    }

    let duration_ms = scan
        .duration_raw
        .map(|d| ((d * scan.timestamp_scale_ns as f64) / 1_000_000.0).round() as u64)
        .filter(|&ms| ms > 0)
        .or(fallback_duration_ms);

    finalize_chapters_result(scan.chapters, duration_ms, "mkv-file")
}

fn parse_content_range_total(header_val: Option<&str>) -> Option<u64> {
    let raw = header_val?;
    let (_, total_str) = raw.split_once('/')?;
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
    let mut buf = Vec::with_capacity(max_bytes.min(512 * 1024));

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

/// Extracts MKV chapters over HTTP Range requests (e.g. `http://127.0.0.1:PORT/proxy/{hash}`).
pub async fn extract_mkv_chapters_from_url(
    http_client: &reqwest::Client,
    proxy_url: &str,
    auth_token: Option<&str>,
    fallback_duration_ms: Option<u64>,
) -> ChaptersResult {
    let Some((head_buf, total_size)) = fetch_range_bytes(
        http_client,
        proxy_url,
        auth_token,
        0,
        HEADER_SCAN_BYTES - 1,
        5,
        true,
    )
    .await
    else {
        return ChaptersResult {
            source: "not-mkv-or-unavailable".to_string(),
            ..Default::default()
        };
    };

    let mut scan = scan_mkv_header(&head_buf);

    // Follow Chapters SeekPosition if Chapters were not in the first 512 KB
    if scan.chapters.is_empty() {
        if let (Some(seg_off), Some(ch_pos)) = (scan.segment_data_offset, scan.chapters_seek_pos) {
            let abs = seg_off.saturating_add(ch_pos);
            let end = total_size
                .map(|sz| (abs + CHAPTERS_SLICE_BYTES - 1).min(sz.saturating_sub(1)))
                .unwrap_or(abs + CHAPTERS_SLICE_BYTES - 1);
            if end > abs {
                if let Some((slice, _)) = fetch_range_bytes(
                    http_client,
                    proxy_url,
                    auth_token,
                    abs,
                    end,
                    5,
                    false,
                )
                .await
                {
                    scan.chapters = find_and_parse_chapters_in_slice(&slice);
                }
            }
        }
    }

    // Tail fallback if SeekHead did not index Chapters
    if scan.chapters.is_empty() {
        if let Some(sz) = total_size {
            if sz > HEADER_SCAN_BYTES {
                let tail_start = sz.saturating_sub(CHAPTERS_SLICE_BYTES);
                if let Some((slice, _)) = fetch_range_bytes(
                    http_client,
                    proxy_url,
                    auth_token,
                    tail_start,
                    sz.saturating_sub(1),
                    4,
                    false,
                )
                .await
                {
                    scan.chapters = find_and_parse_chapters_in_slice(&slice);
                }
            }
        }
    }

    let duration_ms = scan
        .duration_raw
        .map(|d| ((d * scan.timestamp_scale_ns as f64) / 1_000_000.0).round() as u64)
        .filter(|&ms| ms > 0)
        .or(fallback_duration_ms);

    let result = finalize_chapters_result(scan.chapters, duration_ms, "mkv-http");
    if !result.chapters.is_empty() {
        info!(
            "[Chapters] Extracted {} MKV chapters (outro={:?}, title={:?})",
            result.chapters.len(),
            result.outro_start_ms,
            result.outro_title
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_ebml_id(out: &mut Vec<u8>, id: u32) {
        let bytes = id.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&bytes[start..]);
    }

    fn write_vint_size(out: &mut Vec<u8>, len: usize) {
        if len < 0x7F {
            out.push(0x80 | (len as u8));
        } else if len < 0x3FFF {
            out.push(0x40 | ((len >> 8) as u8));
            out.push((len & 0xFF) as u8);
        } else {
            out.push(0x20 | ((len >> 16) as u8));
            out.push(((len >> 8) & 0xFF) as u8);
            out.push((len & 0xFF) as u8);
        }
    }

    fn write_elem(out: &mut Vec<u8>, id: u32, payload: &[u8]) {
        write_ebml_id(out, id);
        write_vint_size(out, payload.len());
        out.extend_from_slice(payload);
    }

    fn make_chapter_atom(start_ms: u64, title: &str) -> Vec<u8> {
        let mut atom = Vec::new();
        let start_ns = start_ms * 1_000_000;
        write_elem(&mut atom, ID_CHAPTER_TIME_START, &start_ns.to_be_bytes());
        let mut display = Vec::new();
        write_elem(&mut display, ID_CHAP_STRING, title.as_bytes());
        write_elem(&mut atom, ID_CHAPTER_DISPLAY, &display);
        let mut wrapped = Vec::new();
        write_elem(&mut wrapped, ID_CHAPTER_ATOM, &atom);
        wrapped
    }

    #[test]
    fn test_extract_chapters_and_detect_outro() {
        let mut mkv = Vec::new();
        write_elem(&mut mkv, ID_EBML, &[0x42, 0x86, 0x81, 0x01]);

        let mut seg = Vec::new();
        // Info: TimestampScale = 1_000_000 (1ms), Duration = 2_700_000.0 (45 min)
        let mut info = Vec::new();
        write_elem(&mut info, ID_TIMESTAMP_SCALE, &1_000_000u32.to_be_bytes());
        write_elem(&mut info, ID_DURATION, &2_700_000.0f64.to_be_bytes());
        write_elem(&mut seg, ID_INFO, &info);

        // Chapters
        let mut edition = Vec::new();
        write_elem(&mut edition, ID_EDITION_FLAG_DEFAULT, &[1]);
        edition.extend_from_slice(&make_chapter_atom(0, "Cold Open"));
        edition.extend_from_slice(&make_chapter_atom(90_000, "Opening"));
        edition.extend_from_slice(&make_chapter_atom(180_000, "Act 1"));
        edition.extend_from_slice(&make_chapter_atom(2_580_000, "End Credits"));
        edition.extend_from_slice(&make_chapter_atom(2_660_000, "Next Episode Preview"));

        let mut chapters = Vec::new();
        write_elem(&mut chapters, ID_EDITION_ENTRY, &edition);
        write_elem(&mut seg, ID_CHAPTERS, &chapters);

        write_elem(&mut mkv, ID_SEGMENT, &seg);

        let res = extract_mkv_chapters_from_bytes(&mkv, None);
        assert_eq!(res.chapters.len(), 5);
        assert_eq!(res.duration_ms, Some(2_700_000));
        assert_eq!(res.outro_start_ms, Some(2_580_000));
        assert_eq!(res.outro_title.as_deref(), Some("End Credits"));
    }

    #[test]
    fn test_outro_title_matching() {
        assert!(is_outro_chapter_title("Credits"));
        assert!(is_outro_chapter_title("End Credits"));
        assert!(is_outro_chapter_title("Ending"));
        assert!(is_outro_chapter_title("ED"));
        assert!(is_outro_chapter_title("ED2"));
        assert!(is_outro_chapter_title("Créditos finales"));
        assert!(is_outro_chapter_title("Outro"));
        assert!(is_outro_chapter_title("Next Episode"));
        assert!(!is_outro_chapter_title("Epilogue"));
        assert!(!is_outro_chapter_title("Opening"));
        assert!(!is_outro_chapter_title("Chapter 6"));
    }
}
