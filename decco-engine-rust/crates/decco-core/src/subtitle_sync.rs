//! On-device subtitle alignment & charset decoding engine.
//!
//! Aligns external subtitles (SRT / WebVTT / ASS) against embedded subtitle tracks
//! extracted from the active video container by computing bitset cross-correlation
//! over 250ms speech-activity bins, rejecting FPS mismatches via residual slope / IQR checks.

use std::collections::{hash_map::Entry, HashMap};
use std::ops::RangeInclusive;

pub const MAX_OFFSET_MS: i64 = 60_000;
pub const OFFSET_STEP_MS: i64 = 250;

const MAX_CUE_MS: u64 = 24 * 60 * 60 * 1000;
const MIN_ACTIVE_BINS: usize = 30;
const OFFSET_MIN_OVERLAP: i64 = 30;
const OFFSET_MIN_SCORE: f64 = 0.85;
const OFFSET_MIN_MARGIN: f64 = 0.05;
const OFFSET_PEAK_RADIUS: i64 = 750;
const CONTAIN_MIN_SCORE: f64 = 0.90;
const CONTAIN_MIN_OVERLAP: i64 = 40;
const CONTAIN_MIN_MARGIN: f64 = 0.05;
const CONTAIN_SMALL_BINS: usize = 800;
const CONTAIN_START_MEDIAN_MS: f64 = 250.0;
const CONTAIN_START_TOLERANCE_MS: f64 = 375.0;
const CONTAIN_MIN_START_RATIO: f64 = 0.8;
const CORROBORATE_MIN_SCORE: f64 = 0.85;
const CORROBORATE_MIN_OVERLAP: i64 = 1200;
const CORROBORATE_MIN_REFERENCES: usize = 2;
const CORROBORATE_MAX_OFFSET_DELTA_MS: i64 = 500;
const CONSTANT_MAX_IQR_MS: f64 = 1200.0;
const CONSTANT_MAX_SLOPE: f64 = 0.004;
const MIN_RESIDUAL_POINTS: usize = 12;
const RESIDUAL_MATCH_TOLERANCE_MS: f64 = 750.0;
const EVENT_MATCH_TOLERANCE_MS: f64 = 550.0;
const EVENT_MIN_REF_STARTS: usize = 8;
const EVENT_MIN_MATCHED: usize = 8;
const EVENT_MIN_MARGIN: f64 = 0.04;

/// Decodes raw subtitle bytes safely:
/// 1. UTF-8 (with or without BOM) — fixes undeclared UTF-8 addons (Č, Š, Ž, á, é, ñ, etc.)
/// 2. UTF-16 LE / BE with BOM
/// 3. Fallback to Windows-1252 / ISO-8859-1 so accented characters never render as replacement glyphs.
pub fn decode_subtitle_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    // UTF-8 BOM
    if let Some(stripped) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(stripped) {
            return s.to_string();
        }
    }

    // UTF-16 LE BOM
    if let Some(stripped) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = stripped
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }

    // UTF-16 BE BOM
    if let Some(stripped) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = stripped
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }

    // Strict UTF-8 check first (preserves valid undeclared UTF-8)
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }

    // Fallback: Windows-1252 decoding
    const CP1252_HIGH: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
        '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];

    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b < 0x80 || b >= 0xA0 {
            out.push(b as char);
        } else {
            out.push(CP1252_HIGH[(b - 0x80) as usize]);
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct ReferenceTrack {
    active: Vec<i64>,
    start_bins_dilated: Vec<i64>,
    starts: Vec<f64>,
}

impl ReferenceTrack {
    /// Builds a timing reference from extracted embedded subtitle cues.
    pub fn from_cues(cues: &[(u64, u64)]) -> Option<Self> {
        let candidate = CandidateData::from_cues(cues)?;
        if candidate.activity.len() < MIN_ACTIVE_BINS && candidate.starts.len() < EVENT_MIN_REF_STARTS {
            return None;
        }
        let starts = candidate.starts.iter().map(|&s| s as f64).collect();
        let mut start_bins_dilated = Vec::with_capacity(candidate.start_bins.len() * 3);
        for &b in &candidate.start_bins {
            start_bins_dilated.push(b - 1);
            start_bins_dilated.push(b);
            start_bins_dilated.push(b + 1);
        }
        start_bins_dilated.sort_unstable();
        start_bins_dilated.dedup();

        Some(Self {
            active: candidate.activity,
            start_bins_dilated,
            starts,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AlignmentResult {
    pub offset_ms: i64,
    pub score: f64,
}

/// Parses SRT, WebVTT, or ASS/SSA subtitle text into `(start_ms, end_ms)` cue intervals.
pub fn parse_subtitle_cues(body: &str) -> Vec<(u64, u64)> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut cues = Vec::new();

    for line in body.lines() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        let parsed = if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "dialogue:") {
            parse_ass_dialogue(rest)
        } else if let Some((left, right)) = trimmed.split_once("-->") {
            parse_srt_or_vtt_timing(left, right)
        } else {
            None
        };

        if let Some((start_ms, end_ms)) = parsed {
            if end_ms > start_ms && end_ms <= MAX_CUE_MS {
                cues.push((start_ms, end_ms));
            }
        }
    }

    cues
}

/// Aligns candidate external subtitle cues against one or more embedded reference tracks.
/// Returns `Some(AlignmentResult)` with `offset_ms` (add to candidate cue timestamps to align with video).
pub fn align_cues(references: &[ReferenceTrack], cues: &[(u64, u64)]) -> Option<AlignmentResult> {
    if references.is_empty() {
        return None;
    }

    let candidate = CandidateData::from_cues(cues)?;
    let mut alignments: Vec<CandidateAlignment> = references
        .iter()
        .map(|reference| align_candidate(reference, &candidate))
        .collect();

    if !alignments.iter().any(|a| a.tier != AlignmentTier::None) {
        let mut strong: Vec<usize> = alignments
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                a.containment >= CORROBORATE_MIN_SCORE
                    && a.containment_overlap >= CORROBORATE_MIN_OVERLAP
            })
            .map(|(idx, _)| idx)
            .collect();

        if strong.len() >= CORROBORATE_MIN_REFERENCES {
            strong.sort_by(|&l, &r| alignments[r].containment.total_cmp(&alignments[l].containment));
            let best_index = strong[0];
            let best_offset = alignments[best_index].containment_offset_ms;
            let agreeing = strong
                .iter()
                .filter(|&&idx| {
                    alignments[idx].cmargin > 0.0
                        && (alignments[idx].containment_offset_ms - best_offset).abs()
                            <= CORROBORATE_MAX_OFFSET_DELTA_MS
                })
                .count();
            if agreeing >= CORROBORATE_MIN_REFERENCES {
                let best = &mut alignments[best_index];
                best.tier = AlignmentTier::Corroborated;
                best.score = best.containment;
                best.offset_ms = best.containment_offset_ms;
            }
        }
    }

    let best = alignments
        .into_iter()
        .filter(|a| a.tier != AlignmentTier::None)
        .reduce(|best, a| if a.score > best.score { a } else { best })?;

    if (-MAX_OFFSET_MS..=MAX_OFFSET_MS).contains(&best.offset_ms)
        && best.offset_ms % OFFSET_STEP_MS == 0
    {
        Some(AlignmentResult {
            offset_ms: best.offset_ms,
            score: best.score,
        })
    } else {
        None
    }
}

struct CandidateData {
    activity: Vec<i64>,
    start_bins: Vec<i64>,
    starts: Vec<i64>,
}

impl CandidateData {
    fn from_cues(cues: &[(u64, u64)]) -> Option<Self> {
        let mut intervals = Vec::new();
        let mut starts = Vec::new();
        let mut start_bins = Vec::new();

        for &(start_ms, end_ms) in cues {
            if end_ms <= start_ms || end_ms > MAX_CUE_MS {
                continue;
            }
            let start_ms = start_ms as i64;
            let end_ms = end_ms as i64;
            let start_bin = start_ms / OFFSET_STEP_MS;
            let end_bin = (end_ms - 1) / OFFSET_STEP_MS;
            intervals.push((start_bin, end_bin));
            starts.push(start_ms);
            start_bins.push(start_bin);
        }

        if intervals.is_empty() {
            return None;
        }

        intervals.sort_unstable();
        let mut activity = Vec::new();
        let mut current = intervals[0];
        for &(start_bin, end_bin) in &intervals[1..] {
            if start_bin <= current.1 + 1 {
                current.1 = current.1.max(end_bin);
            } else {
                activity.extend(current.0..=current.1);
                current = (start_bin, end_bin);
            }
        }
        activity.extend(current.0..=current.1);
        starts.sort_unstable();
        start_bins.sort_unstable();
        start_bins.dedup();

        Some(Self {
            activity,
            start_bins,
            starts,
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum AlignmentTier {
    #[default]
    None,
    Jaccard,
    Containment,
    Event,
    Corroborated,
}

#[derive(Default)]
struct CandidateAlignment {
    tier: AlignmentTier,
    score: f64,
    offset_ms: i64,
    containment: f64,
    containment_offset_ms: i64,
    containment_overlap: i64,
    cmargin: f64,
}

struct BinSet {
    base_word: i64,
    words: Vec<u64>,
}

impl BinSet {
    fn from_sorted_bins(bins: &[i64]) -> Self {
        if bins.is_empty() {
            return Self {
                base_word: 0,
                words: Vec::new(),
            };
        }
        let base_word = bins[0].div_euclid(64);
        let last_word = bins[bins.len() - 1].div_euclid(64);
        let mut words = vec![0u64; (last_word - base_word + 1) as usize];
        for &bin in bins {
            let word = (bin.div_euclid(64) - base_word) as usize;
            words[word] |= 1u64 << bin.rem_euclid(64);
        }
        Self { base_word, words }
    }

    fn shifted_intersection(&self, right: &Self, delta_bins: i64) -> i64 {
        let mut count = 0i64;
        for (index, &left_word) in self.words.iter().enumerate() {
            if left_word == 0 {
                continue;
            }
            let absolute_word = self.base_word + index as i64;
            let start = absolute_word * 64 - delta_bins;
            let word_index = start.div_euclid(64) - right.base_word;
            let bit_offset = start.rem_euclid(64) as u32;
            let lo = if word_index >= 0 && (word_index as usize) < right.words.len() {
                right.words[word_index as usize]
            } else {
                0
            };
            let hi_index = word_index + 1;
            let hi = if hi_index >= 0 && (hi_index as usize) < right.words.len() {
                right.words[hi_index as usize]
            } else {
                0
            };
            let shifted = if bit_offset == 0 {
                lo
            } else {
                (lo >> bit_offset) | (hi << (64 - bit_offset))
            };
            count += (left_word & shifted).count_ones() as i64;
        }
        count
    }
}

#[derive(Clone, Copy)]
struct OffsetScore {
    offset_ms: i64,
    score: f64,
    containment: f64,
    overlap: i64,
}

#[derive(Default)]
struct EstimatedAlignment {
    offset_ms: i64,
    score: f64,
    overlap: i64,
    margin: f64,
    containment: f64,
    containment_offset_ms: i64,
    containment_overlap: i64,
    cmargin: f64,
}

fn is_better_score(candidate: OffsetScore, current: OffsetScore) -> bool {
    if candidate.score != current.score {
        candidate.score > current.score
    } else if candidate.offset_ms.abs() != current.offset_ms.abs() {
        candidate.offset_ms.abs() < current.offset_ms.abs()
    } else {
        candidate.offset_ms < current.offset_ms
    }
}

fn estimate_alignment(reference: &[i64], candidate: &[i64]) -> EstimatedAlignment {
    if reference.is_empty() || candidate.is_empty() {
        return EstimatedAlignment::default();
    }

    let ref_set = BinSet::from_sorted_bins(reference);
    let cand_set = BinSet::from_sorted_bins(candidate);
    let smaller = reference.len().min(candidate.len()) as i64;

    let score_at = |offset_ms: i64| -> OffsetScore {
        let intersection = ref_set.shifted_intersection(&cand_set, offset_ms / OFFSET_STEP_MS);
        let union = reference.len() as i64 + candidate.len() as i64 - intersection;
        OffsetScore {
            offset_ms,
            score: if union > 0 {
                intersection as f64 / union as f64
            } else {
                0.0
            },
            containment: if smaller > 0 {
                intersection as f64 / smaller as f64
            } else {
                0.0
            },
            overlap: intersection,
        }
    };

    let mut scores = HashMap::new();
    let mut best: Option<OffsetScore> = None;
    let mut best_contain: Option<OffsetScore> = None;

    // Coarse 1-second sweep
    let mut offset_ms = -MAX_OFFSET_MS;
    while offset_ms <= MAX_OFFSET_MS {
        let result = score_at(offset_ms);
        scores.insert(offset_ms, result);
        if best.map_or(true, |cur| is_better_score(result, cur)) {
            best = Some(result);
        }
        if best_contain.map_or(true, |cur| result.containment > cur.containment) {
            best_contain = Some(result);
        }
        offset_ms += 1000;
    }

    let mut best = match best {
        Some(b) => b,
        None => return EstimatedAlignment::default(),
    };
    let mut best_contain = match best_contain {
        Some(b) => b,
        None => return EstimatedAlignment::default(),
    };

    // Fine 250ms refinement around top peaks
    let centers = if best.offset_ms == best_contain.offset_ms {
        vec![best.offset_ms]
    } else {
        vec![best.offset_ms, best_contain.offset_ms]
    };

    for center in centers {
        let mut fine = (center - OFFSET_PEAK_RADIUS).max(-MAX_OFFSET_MS);
        let fine_end = (center + OFFSET_PEAK_RADIUS).min(MAX_OFFSET_MS);
        while fine <= fine_end {
            if let Entry::Vacant(entry) = scores.entry(fine) {
                let result = score_at(fine);
                entry.insert(result);
                if is_better_score(result, best) {
                    best = result;
                }
                if result.containment > best_contain.containment {
                    best_contain = result;
                }
            }
            fine += OFFSET_STEP_MS;
        }
    }

    let mut runner_up_score = 0.0f64;
    let mut runner_up_contain = 0.0f64;
    for result in scores.values() {
        if (result.offset_ms - best.offset_ms).abs() > OFFSET_PEAK_RADIUS
            && result.score > runner_up_score
        {
            runner_up_score = result.score;
        }
        if (result.offset_ms - best_contain.offset_ms).abs() > OFFSET_PEAK_RADIUS
            && result.containment > runner_up_contain
        {
            runner_up_contain = result.containment;
        }
    }

    EstimatedAlignment {
        offset_ms: best.offset_ms,
        score: best.score,
        overlap: best.overlap,
        margin: best.score - runner_up_score,
        containment: best_contain.containment,
        containment_offset_ms: best_contain.offset_ms,
        containment_overlap: best_contain.overlap,
        cmargin: best_contain.containment - runner_up_contain,
    }
}

fn align_candidate(reference: &ReferenceTrack, candidate: &CandidateData) -> CandidateAlignment {
    let alignment = estimate_alignment(&reference.active, &candidate.activity);
    let (mut tier, score, offset_ms) = if alignment.overlap >= OFFSET_MIN_OVERLAP
        && alignment.score >= OFFSET_MIN_SCORE
        && alignment.margin >= OFFSET_MIN_MARGIN
    {
        (AlignmentTier::Jaccard, alignment.score, alignment.offset_ms)
    } else if alignment.containment >= CONTAIN_MIN_SCORE
        && alignment.containment_overlap >= CONTAIN_MIN_OVERLAP
        && alignment.cmargin >= CONTAIN_MIN_MARGIN
        && small_reference_holds(&reference.active, candidate, alignment.containment_offset_ms)
    {
        (
            AlignmentTier::Containment,
            alignment.containment,
            alignment.containment_offset_ms,
        )
    } else {
        (AlignmentTier::None, alignment.score, alignment.offset_ms)
    };

    // Guard against FPS drift (e.g. 23.976 vs 25 fps) by checking slope of start-time residuals
    if tier != AlignmentTier::None && !check_constant_offset(&reference.starts, &candidate.starts, offset_ms) {
        tier = AlignmentTier::None;
    }

    // Fallback: Start-time alignment (handles cross-language duration differences & partial Range samples)
    let (tier, score, offset_ms) = if tier == AlignmentTier::None {
        if let Some((ev_score, ev_offset)) = event_verify_starts(reference, candidate) {
            (AlignmentTier::Event, ev_score, ev_offset)
        } else {
            (tier, score, offset_ms)
        }
    } else {
        (tier, score, offset_ms)
    };

    CandidateAlignment {
        tier,
        score,
        offset_ms,
        containment: alignment.containment,
        containment_offset_ms: alignment.containment_offset_ms,
        containment_overlap: alignment.containment_overlap,
        cmargin: alignment.cmargin,
    }
}

/// Aligns purely on cue start timestamps (matching Stremio's `event_verify`),
/// which succeeds reliably across different languages (e.g. English embedded vs Spanish external)
/// and on partial HTTP Range samples where cue durations differ.
fn event_verify_starts(reference: &ReferenceTrack, candidate: &CandidateData) -> Option<(f64, i64)> {
    if reference.starts.len() < EVENT_MIN_REF_STARTS || candidate.starts.len() < EVENT_MIN_MATCHED {
        return None;
    }

    let coarse = estimate_alignment(&reference.start_bins_dilated, &candidate.start_bins);
    if coarse.cmargin < EVENT_MIN_MARGIN && coarse.margin < EVENT_MIN_MARGIN {
        return None;
    }

    let shift = coarse.containment_offset_ms as f64;
    let cand_f64: Vec<f64> = candidate.starts.iter().map(|&s| s as f64).collect();
    let mut points = Vec::new();
    let mut c_idx = 0usize;

    // For each reference start, find closest shifted candidate start
    for &ref_start in &reference.starts {
        let target_cand = ref_start - shift;
        while c_idx + 1 < cand_f64.len() && cand_f64[c_idx + 1] <= target_cand {
            c_idx += 1;
        }
        let mut best_delta = (cand_f64[c_idx] + shift) - ref_start;
        if c_idx + 1 < cand_f64.len() {
            let next_delta = (cand_f64[c_idx + 1] + shift) - ref_start;
            if next_delta.abs() < best_delta.abs() {
                best_delta = next_delta;
            }
        }
        if best_delta.abs() <= EVENT_MATCH_TOLERANCE_MS {
            points.push((ref_start, best_delta));
        }
    }

    if points.len() < EVENT_MIN_MATCHED {
        return None;
    }

    let match_ratio = points.len() as f64 / reference.starts.len() as f64;
    let span = (cand_f64[cand_f64.len() - 1] - cand_f64[0]).max(1.0);
    let chance = (cand_f64.len() as f64 * 2.0 * EVENT_MATCH_TOLERANCE_MS / span).min(0.85);
    let floor = (chance + 0.18).max(0.45);
    if match_ratio < floor {
        return None;
    }

    let mut residuals: Vec<f64> = points.iter().map(|p| p.1).collect();
    residuals.sort_by(f64::total_cmp);
    let median_residual = quantile(&residuals, 0.5);
    let iqr = quantile(&residuals, 0.75) - quantile(&residuals, 0.25);
    if iqr > CONSTANT_MAX_IQR_MS {
        return None;
    }

    if let Some(slope) = robust_line_slope(&points) {
        if slope.abs() > CONSTANT_MAX_SLOPE {
            return None;
        }
    }

    let refined_raw = shift - median_residual;
    let refined_step = ((refined_raw / OFFSET_STEP_MS as f64).round() as i64) * OFFSET_STEP_MS;
    (-MAX_OFFSET_MS..=MAX_OFFSET_MS)
        .contains(&refined_step)
        .then_some((match_ratio, refined_step))
}

fn check_constant_offset(ref_starts: &[f64], cand_starts: &[i64], offset_ms: i64) -> bool {
    if ref_starts.len() < MIN_RESIDUAL_POINTS || cand_starts.len() < MIN_RESIDUAL_POINTS {
        return true;
    }

    let shift = offset_ms as f64;
    let mut points = Vec::new();
    let mut r_idx = 0usize;

    for &c_start in cand_starts {
        let start = c_start as f64;
        let target = start + shift;
        while r_idx + 1 < ref_starts.len() && ref_starts[r_idx + 1] <= target {
            r_idx += 1;
        }
        let mut best_delta = target - ref_starts[r_idx];
        if r_idx + 1 < ref_starts.len() {
            let next_delta = target - ref_starts[r_idx + 1];
            if next_delta.abs() < best_delta.abs() {
                best_delta = next_delta;
            }
        }
        if best_delta.abs() <= RESIDUAL_MATCH_TOLERANCE_MS {
            points.push((start, best_delta));
        }
    }

    if points.len() < MIN_RESIDUAL_POINTS {
        return true;
    }

    let mut residuals: Vec<f64> = points.iter().map(|p| p.1).collect();
    residuals.sort_by(f64::total_cmp);
    let iqr = quantile(&residuals, 0.75) - quantile(&residuals, 0.25);
    if iqr > CONSTANT_MAX_IQR_MS {
        return false;
    }

    if let Some(slope) = robust_line_slope(&points) {
        if slope.abs() > CONSTANT_MAX_SLOPE {
            return false;
        }
    }

    true
}

fn robust_line_slope(points: &[(f64, f64)]) -> Option<f64> {
    let mut slopes = Vec::new();
    let step = (points.len() / 120).max(1);
    let inner_step = step.max(60);
    let mut a = 0;
    while a < points.len() {
        let mut b = a + inner_step;
        while b < points.len() {
            let dx = points[b].0 - points[a].0;
            if dx > 60_000.0 {
                slopes.push((points[b].1 - points[a].1) / dx);
            }
            b += inner_step;
        }
        a += step;
    }

    if slopes.is_empty() {
        return None;
    }

    slopes.sort_by(f64::total_cmp);
    Some(quantile(&slopes, 0.5))
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let position = (sorted.len() - 1) as f64 * q;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    sorted[lower] + (sorted[upper] - sorted[lower]) * (position - lower as f64)
}

fn small_reference_holds(
    reference_active: &[i64],
    candidate: &CandidateData,
    offset_ms: i64,
) -> bool {
    if reference_active.len() >= candidate.activity.len().min(CONTAIN_SMALL_BINS) {
        return true;
    }
    let reference_starts = run_starts(reference_active);
    if reference_starts.is_empty() || candidate.starts.is_empty() {
        return false;
    }
    let candidate_starts: Vec<f64> = candidate
        .starts
        .iter()
        .map(|&s| (s + offset_ms) as f64)
        .collect();
    let distances = start_distances(&reference_starts, &candidate_starts);
    let middle = distances.len() / 2;
    let median = if distances.len() % 2 == 1 {
        distances[middle]
    } else {
        (distances[middle - 1] + distances[middle]) / 2.0
    };
    let within_tolerance = distances
        .iter()
        .filter(|&&d| d <= CONTAIN_START_TOLERANCE_MS)
        .count();

    (within_tolerance as f64) >= (reference_starts.len() as f64) * CONTAIN_MIN_START_RATIO
        && median <= CONTAIN_START_MEDIAN_MS
}

fn run_starts(bins: &[i64]) -> Vec<f64> {
    let mut starts = Vec::new();
    for (index, &bin) in bins.iter().enumerate() {
        if index == 0 || bins[index - 1] != bin - 1 {
            starts.push((bin * OFFSET_STEP_MS) as f64 + OFFSET_STEP_MS as f64 / 2.0);
        }
    }
    starts
}

fn start_distances(starts: &[f64], targets: &[f64]) -> Vec<f64> {
    let mut distances = Vec::with_capacity(starts.len());
    let mut index = 0usize;
    for &start in starts {
        while index + 1 < targets.len() && targets[index + 1] <= start {
            index += 1;
        }
        let mut distance = (start - targets[index]).abs();
        if index + 1 < targets.len() {
            distance = distance.min((targets[index + 1] - start).abs());
        }
        distances.push(distance);
    }
    distances.sort_by(f64::total_cmp);
    distances
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &input[prefix.len()..])
}

fn parse_srt_or_vtt_timing(left: &str, right: &str) -> Option<(u64, u64)> {
    let start = parse_timestamp(left.trim(), true, false)?;
    let end = parse_timestamp(right.split_whitespace().next()?, true, false)?;
    Some((start, end))
}

fn parse_ass_dialogue(rest: &str) -> Option<(u64, u64)> {
    let mut fields = rest.splitn(4, ',');
    let _layer = fields.next()?;
    let start = parse_timestamp(fields.next()?.trim(), false, true)?;
    let end = parse_timestamp(fields.next()?.trim(), false, true)?;
    Some((start, end))
}

fn parse_timestamp(token: &str, allow_short: bool, allow_centis: bool) -> Option<u64> {
    let mut parts = token.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let (hours, minutes, sec_frac) = match (parts.next(), parts.next()) {
        (None, None) if allow_short => (0, parse_digits(first, 2..=2)?, second),
        (Some(third), None) => (
            parse_digits(first, 1..=3)?,
            parse_digits(second, 2..=2)?,
            third,
        ),
        _ => return None,
    };

    let (seconds_str, frac_str) = sec_frac.split_once(['.', ','])?;
    let seconds = parse_digits(seconds_str, 2..=2)?;
    let millis = match frac_str.len() {
        3 => parse_digits(frac_str, 3..=3)?,
        2 if allow_centis => parse_digits(frac_str, 2..=2)? * 10,
        _ => return None,
    };
    (minutes < 60 && seconds < 60 && millis < 1000)
        .then_some(((hours * 60 + minutes) * 60 + seconds) * 1000 + millis)
}

fn parse_digits(value: &str, len: RangeInclusive<usize>) -> Option<u64> {
    (len.contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_align_shifted_cues() {
        let mut ref_cues = Vec::new();
        let mut cand_cues = Vec::new();
        let mut cursor = 5_000u64;
        for i in 0..80u64 {
            let dur = 1_500 + ((i * 733) % 2_400);
            let gap = 800 + ((i * 1_913) % 5_700);
            let start = cursor;
            let end = start + dur;
            ref_cues.push((start, end));
            // Candidate is 3.5s early (needs +3500ms offset to align with video)
            cand_cues.push((start - 3_500, end - 3_500));
            cursor = end + gap;
        }
        let reference = ReferenceTrack::from_cues(&ref_cues).expect("reference");
        let aligned = align_cues(&[reference], &cand_cues).expect("aligned");
        assert_eq!(aligned.offset_ms, 3_500);
        assert!(aligned.score >= 0.9);
    }

    #[test]
    fn test_rejects_fps_mismatch() {
        let mut ref_cues = Vec::new();
        let mut cand_cues = Vec::new();
        let mut cursor = 5_000u64;
        for i in 0..90u64 {
            let dur = 1_500 + ((i * 733) % 2_400);
            let gap = 1_000 + ((i * 1_913) % 5_700);
            let start = cursor;
            let end = start + dur;
            ref_cues.push((start, end));
            // 23.976 vs 25 fps (~4.27% speed drift)
            let drifted_start = ((start as f64) * (25.0 / 23.976)) as u64;
            let drifted_end = ((end as f64) * (25.0 / 23.976)) as u64;
            cand_cues.push((drifted_start, drifted_end));
            cursor = end + gap;
        }
        let reference = ReferenceTrack::from_cues(&ref_cues).expect("reference");
        assert!(align_cues(&[reference], &cand_cues).is_none());
    }

    #[test]
    fn test_decode_utf8_and_cp1252() {
        let utf8 = "Hola, ¿cómo estás? ČŠŽ".as_bytes();
        assert_eq!(decode_subtitle_bytes(utf8), "Hola, ¿cómo estás? ČŠŽ");

        // Windows-1252 bytes for "áéíóúñ"
        let cp1252 = [0xE1u8, 0xE9, 0xED, 0xF3, 0xFA, 0xF1];
        assert_eq!(decode_subtitle_bytes(&cp1252), "áéíóúñ");
    }

    #[test]
    fn test_cross_language_partial_range_event_sync() {
        // Simulate a full 120-cue Spanish external subtitle shifted early by -4250ms,
        // vs a partial 30-cue English embedded reference sampled from 3 scenes (15%, 35%, 55%)
        // with different durations (default 2000ms SimpleBlock vs real 1100-3200ms Spanish cues).
        let mut full_spanish = Vec::new();
        let mut partial_english = Vec::new();
        let mut cursor = 10_000u64;
        for i in 0..120u64 {
            let es_dur = 1_100 + ((i * 881) % 2_300);
            let gap = 1_200 + ((i * 2_111) % 6_100);
            let start = cursor;
            // Spanish external is 4.25s early (needs +4250ms offset)
            full_spanish.push((start - 4_250, start - 4_250 + es_dur));
            // Sample 10 cues each around indices 15..25, 45..55, 75..85 with fixed 2000ms SimpleBlock dur
            if (15..25).contains(&i) || (45..55).contains(&i) || (75..85).contains(&i) {
                // Slight natural ±120ms start jitter between languages
                let jitter = if i % 2 == 0 { 80 } else { 0 };
                partial_english.push((start + jitter, start + jitter + 2_000));
            }
            cursor += es_dur + gap;
        }
        let reference = ReferenceTrack::from_cues(&partial_english).expect("reference");
        let aligned = align_cues(&[reference], &full_spanish).expect("aligned via event_verify");
        assert!((aligned.offset_ms - 4_250).abs() <= 250);
    }
}
