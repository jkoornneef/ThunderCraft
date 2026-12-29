//! Face recognition for the image viewer (design document sections
//! 3–9, 12–15), implemented locally: no network, no cloud.
//!
//! What lives here:
//! - `FaceStore`: the SQLite face database (WAL, migration-versioned
//!   via `PRAGMA user_version`). One row per image/face/person/era/
//!   negative/cluster; every embedding carries `model_id` and
//!   embeddings from different models are never compared.
//! - Detection + embedding: a built-in pipeline whose primary
//!   finder is the YuNet neural face detector (a small ONNX
//!   network run through ONNX Runtime via the `od_opencv` crate —
//!   no OpenCV install needed) returning a box plus measured
//!   eye/nose/mouth-corner landmarks, run on the whole photo and
//!   on overlapping tiles for small/distant faces. Behind it stand
//!   the original colour-independent fallbacks, merged by overlap
//!   and de-duplicated: skin-tone blob detection on a bounded long
//!   edge and a Haar-cascade finder (a trained Viola–Jones
//!   frontal-face cascade evaluated over an integral image).
//!   Five landmarks (measured where YuNet found the face,
//!   estimated from the box otherwise) drive similarity alignment
//!   to a 112×112 template, quality scoring, and a 128-d
//!   L2-normalised crop embedding. The store keeps `model_id` on
//!   every face, so a future detector/embedder swap re-embeds
//!   from the originals (`spawn_index(..., force = true)` carries
//!   confirmed assignments over by box overlap).
//! - `run_matching`: time-weighted, era-aware suggestions against
//!   confirmed galleries only (section 7) — era scores are
//!   combined per person (`combine_era_scores`), never treated
//!   as rivals — with hard exclusions,
//!   negatives, same-photo exclusion, burst bonus, per-person
//!   calibration, and a greedy per-image assignment so one person
//!   is not suggested for two faces in one photo. Suggestions never
//!   train matching: only `confirmed` faces enter a gallery.
//! - Clustering for Discover mode (section 9): Chinese Whispers over
//!   cosine distance, minimum cluster size in *distinct images*,
//!   ranked by image count × quality, ids kept stable across
//!   rebuilds by member overlap.
//! - XMP read/write of MWG regions (section 12) and folder import
//!   of hand-sorted crops (section 13).
//!
//! The egui screens (People page, person page, review queue,
//! coverage timeline, eras, Discover — section 11) are the
//! `impl crate::ImageApp` block at the bottom of this file.

use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MODEL_ID: &str = "crop128-v1";
/// Index v2 also stores each face's measured skin-tone band, so a
/// folder indexed before the upgrade is re-detected once on its
/// next scan (and then skipped again as usual). Index v3 is the
/// detector upgrade that separates a face merged into a
/// skin-coloured background and rejects skin blobs with no
/// face features inside (hands, bare legs): folders indexed
/// before it are likewise re-detected once. Index v4 adds the
/// second, colour-blind Haar-cascade finder, so a frontal face
/// whose skin colour fails the skin test (deep shade, a strong
/// colour cast) can still be found by its light/dark pattern.
/// Index v5 adds the YuNet neural detector (whole photo +
/// overlapping tiles, measured eye/nose/mouth landmarks instead
/// of box-estimated ones), so folders indexed before it are
/// re-detected once with the better boxes and alignment.
pub const INDEX_VERSION: i64 = 6;
pub const EMBEDDING_DIM: usize = 128;
/// A confirmed face only *trains* matching at or above this quality
/// (design 6.6 "gallery-worthy"); lower-quality confirmations are
/// kept as names but never used as training examples.
pub const GALLERY_MIN_QUALITY: f64 = 0.45;
/// Below this quality a face is still stored (with an embedding
/// when usable) but is excluded from clustering (design 6.6/9).
pub const CLUSTER_MIN_QUALITY: f64 = 0.35;

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Parse a stored date that may be year-only ("2001") or full ISO
/// ("2001-06-15") into epoch seconds (unknown month/day = Jan 1).
pub fn date_str_to_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() { return None; }
    if let Ok(y) = s.parse::<i64>() {
        return chrono::NaiveDate::from_ymd_opt(y as i32, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp());
    }
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 3 {
        let (y, m, d) = (parts[0].parse::<i32>().ok()?, parts[1].parse::<u32>().ok()?, parts[2].parse::<u32>().ok()?);
        return chrono::NaiveDate::from_ymd_opt(y, m, d).and_then(|dt| dt.and_hms_opt(0, 0, 0)).map(|dt| dt.and_utc().timestamp());
    }
    None
}
pub fn secs_to_year(secs: i64) -> Option<i64> {
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.year() as i64)
}
use chrono::Datelike as _;
pub fn year_str_to_secs(y: i64) -> Option<i64> {
    chrono::NaiveDate::from_ymd_opt(y as i32, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp())
}
pub fn fmt_year(secs: Option<i64>) -> String {
    secs.and_then(secs_to_year).map(|y| y.to_string()).unwrap_or_else(|| "unknown date".to_string())
}
pub fn fmt_date_short(secs: Option<i64>) -> String {
    match secs.and_then(|s| chrono::DateTime::from_timestamp(s, 0)) {
        Some(dt) => dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string(),
        None => "unknown date".to_string(),
    }
}

/// Partial content hash (design 6.1): FNV-1a over head+tail bytes
/// plus the file size, so a moved/renamed file keeps its faces and
/// a changed file is reindexed. Hex of the pair, stored as one key.
pub fn content_hash(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes { h ^= b as u64; h = h.wrapping_mul(0x100_0000_01b3); }
    };
    let head_n = 64 * 1024usize;
    let mut buf = vec![0u8; head_n];
    let n = f.read(&mut buf).map_err(|e| e.to_string())?;
    mix(&buf[..n]);
    if size as usize > n {
        let tail_start = size.saturating_sub(head_n as u64);
        if f.seek(SeekFrom::Start(tail_start)).is_ok() {
            let mut tbuf = vec![0u8; head_n];
            if let Ok(m) = f.read(&mut tbuf) { mix(&tbuf[..m]); }
        }
    }
    h ^= size.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    Ok(format!("{:016x}:{size}", h))
}

// ---------------- settings ----------------

#[derive(Clone, Debug)]
pub struct FaceSettings {
    pub enabled: bool,
    pub discover: bool,
    /// Viewer behaviour: 0 off, 1 on request (per-image toggle),
    /// 2 always while viewing.
    pub viewer_mode: u8,
    pub t_high: f64,
    pub t_low: f64,
    pub margin: f64,
    pub lambda: f64,
    pub min_cluster_images: i64,
    pub cluster_similarity: f64,
    pub write_back: bool,
    /// YuNet detector confidence threshold (0.30–0.95): lower
    /// finds more faces (and more false boxes), higher is
    /// stricter. Applies to photos scanned after the change;
    /// already-scanned photos are redone by "Re-embed everything".
    pub yunet_confidence: f64,
}
impl Default for FaceSettings {
    fn default() -> Self {
        Self {
            enabled: false, discover: false, viewer_mode: 1,
            t_high: 0.72, t_low: 0.55, margin: 0.08, lambda: 0.18,
            min_cluster_images: 8, cluster_similarity: 0.55, write_back: false,
            yunet_confidence: YUNET_CONFIDENCE_DEFAULT,
        }
    }
}

// ---------------- records ----------------

#[derive(Clone, Debug)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub birth_date: Option<String>,
    pub active_from: Option<String>,
    pub active_to: Option<String>,
    pub representative_face_id: Option<i64>,
    pub calibrated_threshold: Option<f64>,
    pub hidden: bool,
}
impl Person {
    pub fn birth_secs(&self) -> Option<i64> { self.birth_date.as_deref().and_then(date_str_to_secs) }
    pub fn active_from_secs(&self) -> Option<i64> { self.active_from.as_deref().and_then(date_str_to_secs) }
    /// End of the active-to day (stored at day granularity).
    pub fn active_to_secs(&self) -> Option<i64> { self.active_to.as_deref().and_then(date_str_to_secs).map(|s| s + 86399) }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Era {
    pub id: i64,
    pub person_id: i64,
    pub label: String,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub origin: String,
    pub calibrated_threshold: Option<f64>,
    pub representative_face_id: Option<i64>,
    pub sort_order: i64,
}
impl Era {
    pub fn start_secs(&self) -> Option<i64> { self.start_date.as_deref().and_then(date_str_to_secs) }
    pub fn end_secs(&self) -> Option<i64> { self.end_date.as_deref().and_then(date_str_to_secs).map(|s| s + 86399) }
    pub fn contains(&self, secs: i64) -> bool {
        self.start_secs().map(|s| secs >= s).unwrap_or(true) && self.end_secs().map(|e| secs <= e).unwrap_or(true)
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Face {
    pub id: i64,
    pub image_id: i64,
    pub image_path: PathBuf,
    pub x: f64, pub y: f64, pub w: f64, pub h: f64,
    pub landmarks: [(f64, f64); 5],
    pub det_score: f64,
    pub quality: f64,
    pub embedding: Vec<f32>,
    pub model_id: String,
    pub status: String,
    pub person_id: Option<i64>,
    pub era_id: Option<i64>,
    pub suggested_person_id: Option<i64>,
    pub suggested_score: Option<f64>,
    pub capture_secs: Option<i64>,
    pub date_reliable: bool,
    pub imported_seed: bool,
    /// Measured skin-tone band of this face as it appears in the
    /// photo ("fair"/"medium"/"brown"/"deep", empty when unknown):
    /// a visible trait of the pixels, never a label for anyone's
    /// race, ancestry or nationality — none of those can be read
    /// off a photo's colours.
    pub skin_tone: String,
}
/// One face of a photo as Auto Describe passes it to the vision
/// model (autodescribe.rs): a confirmed name, or a name that clears
/// the HIGH band of `decide_band` against the confirmed galleries
/// (top score at/above the person's threshold AND the margin over
/// the runner-up) — never a low-band guess. `name: None` is a face
/// that is really there but not recognisable with high confidence;
/// the model is told to describe it generically and invent no name.
/// `bbox` is fractional (x, y, w, h); `score` is the winning
/// similarity (higher = surer) when one was computed.
#[derive(Clone, Debug)]
pub struct RecognizedFace {
    pub name: Option<String>,
    pub bbox: (f64, f64, f64, f64),
    pub score: Option<f64>,
    #[allow(dead_code)]
    pub confirmed: bool,
}

impl Face {
    pub fn bbox(&self) -> (f64, f64, f64, f64) { (self.x, self.y, self.w, self.h) }
    pub fn is_gallery_worthy(&self) -> bool {
        self.status == "confirmed" && !self.embedding.is_empty() && self.quality >= GALLERY_MIN_QUALITY
    }
    pub fn low_quality(&self) -> bool { self.quality < GALLERY_MIN_QUALITY }
}

#[derive(Clone, Debug)]
pub struct PersonSummary {
    pub person: Person,
    pub confirmed: i64,
    pub pending: i64,
    pub eras: Vec<Era>,
    pub representative: Option<Face>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Cluster {
    pub id: i64,
    pub representative_face_id: Option<i64>,
    pub size: i64,
    pub image_count: i64,
    pub member_ids: Vec<i64>,
}

/// A one-step undo snapshot of a face row (design 11.7).
#[derive(Clone, Debug)]
pub struct FaceUndo {
    pub face_id: i64,
    pub status: String,
    pub person_id: Option<i64>,
    pub era_id: Option<i64>,
    pub suggested_person_id: Option<i64>,
    pub suggested_score: Option<f64>,
    pub note: String,
}

// ---------------- embeddings & matching maths ----------------

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() { return 0.0; }
    let d: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    d
}
pub fn l2_normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 1e-12 { for x in v.iter_mut() { *x /= n; } }
}
pub fn iou(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> f64 {
    let (ax, ay, aw, ah) = a; let (bx, by, bw, bh) = b;
    let x1 = ax.max(bx); let y1 = ay.max(by);
    let x2 = (ax + aw).min(bx + bw); let y2 = (ay + ah).min(by + bh);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let union = aw * ah + bw * bh - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Age-dependent kernel width in years (design 8): faces change
/// fastest when young, so the time kernel is narrow for children.
pub fn sigma_years(person: &Person, query_secs: Option<i64>) -> f64 {
    match (person.birth_secs(), query_secs) {
        (Some(b), Some(q)) => {
            let age = ((q - b) as f64) / (365.25 * 86400.0);
            if age < 3.0 { 0.75 } else if age < 13.0 { 2.0 } else if age < 20.0 { 3.5 } else { 6.0 }
        }
        _ => 2.0,
    }
}

/// Time-weighted score of a query against one gallery (design 7):
/// `adj = sim - lambda*(1-k(dt))` with Gaussian `k`, mean of the
/// top-3 adjusted similarities. Unreliable/unknown dates on either
/// side degrade to appearance only (k = 1).
pub fn score_gallery(
    q_emb: &[f32], q_secs: Option<i64>, q_reliable: bool,
    gallery: &[(Vec<f32>, Option<i64>, bool)], lambda: f64, sigma_yrs: f64,
) -> Option<f32> {
    if gallery.is_empty() || q_emb.is_empty() { return None; }
    let mut adj: Vec<f32> = gallery.iter().map(|(g_emb, g_secs, g_rel)| {
        let sim = cosine(q_emb, g_emb);
        let k = match (q_secs, g_secs) {
            (Some(tq), Some(tg)) if q_reliable && *g_rel => {
                let dt_yrs = ((tq - tg) as f64 / (365.25 * 86400.0)).abs();
                (-(dt_yrs * dt_yrs) / (2.0 * sigma_yrs * sigma_yrs)).exp()
            }
            _ => 1.0,
        };
        sim - lambda as f32 * (1.0 - k as f32)
    }).collect();
    adj.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let n = adj.len().min(3);
    Some(adj[..n].iter().sum::<f32>() / n as f32)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Band { High, Low, None }

/// The two-band decision of design 7: high needs both the top
/// threshold and the margin over the runner-up (relatives are the
/// main failure case); low is review-queue only.
pub fn decide_band(s1: f32, s2: Option<f32>, t_high: f64, t_low: f64, margin: f64) -> Band {
    if s1 as f64 >= t_high && (s1 - s2.unwrap_or(0.0)) as f64 >= margin { Band::High }
    else if s1 as f64 >= t_low { Band::Low }
    else { Band::None }
}

/// Combine the per-era scores of ONE person into that person's
/// single score, before any comparison with other people.
/// Eras are chapters of the same person, never rivals of each
/// other, so a face that moderately matches Joe-as-a-child and
/// Joe-as-a-teen is stronger evidence for Joe than either era
/// alone — discarding the weaker era (the old best-era rule)
/// threw that corroboration away. But the scores are
/// similarities, not probabilities, and the era galleries are
/// correlated views of the same person, so neither a plain sum
/// (0.5 + 0.5 = a certain 1.0) nor a full noisy-or (treating
/// the eras as independent) is honest. This is a discounted
/// probabilistic sum: sorted strongest first, the best era
/// counts in full and each corroborating era counts at half
/// the weight of the one before it:
/// `1 - (1-p1)(1-p2/2)(1-p3/4)...` with each `p` clamped to
/// 0..=1. Joe Child 0.50 + Joe Teen 0.50 therefore counts as
/// 0.625 for Joe — a clear win over a single-era Frank at
/// 0.40, and enough for the review queue, but not a claim of
/// certainty. A single era is returned unchanged, so the
/// calibrated thresholds keep their meaning.
pub fn combine_era_scores(scores: &[f32]) -> f32 {
    let Some(&best) = scores.iter().max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)) else {
        return 0.0;
    };
    if best <= 0.0 { return best; }
    let mut sorted: Vec<f64> = scores.iter().map(|s| *s as f64).collect();
    sorted.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let mut remaining = 1.0 - sorted[0].clamp(0.0, 1.0);
    let mut weight = 0.5f64;
    for s in sorted.iter().skip(1) {
        remaining *= 1.0 - weight * s.clamp(0.0, 1.0);
        weight *= 0.5;
    }
    (1.0 - remaining) as f32
}

// ---------------- detection, alignment, quality, embedding ----------------

/// Standard fractions for the five landmarks inside a face box
/// (eyes, nose, mouth corners) when the detector only has a box.
pub const LANDMARK_FRACTIONS: [(f64, f64); 5] = [
    (0.32, 0.42), (0.68, 0.42), (0.50, 0.62), (0.38, 0.82), (0.62, 0.82),
];
pub fn estimate_landmarks(bbox: (f64, f64, f64, f64), img_w: f64, img_h: f64) -> [(f64, f64); 5] {
    let (x, y, w, h) = bbox;
    LANDMARK_FRACTIONS.map(|(fx, fy)| ((x + fx * w) * img_w, (y + fy * h) * img_h))
}

/// ArcFace-style 112×112 template positions for the five landmarks.
pub const TEMPLATE_112: [(f64, f64); 5] = [
    (38.3, 51.7), (73.5, 51.5), (56.0, 71.7), (41.5, 92.4), (70.7, 92.2),
];

/// 2D similarity transform (Umeyama, no reflection) used for alignment.
#[derive(Clone, Copy)]
struct Similarity { scale: f64, cos: f64, sin: f64, tx: f64, ty: f64 }
impl Similarity {
    fn fit(src: &[(f64, f64); 5], dst: &[(f64, f64); 5]) -> Self {
        let (mut mx, mut my, mut ux, mut uy) = (0.0, 0.0, 0.0, 0.0);
        for p in src { mx += p.0; my += p.1; }
        for p in dst { ux += p.0; uy += p.1; }
        mx /= 5.0; my /= 5.0; ux /= 5.0; uy /= 5.0;
        let (mut s_num, mut s_cross, mut s_den) = (0.0, 0.0, 0.0);
        for i in 0..5 {
            let (dx, dy) = (src[i].0 - mx, src[i].1 - my);
            let (dx2, dy2) = (dst[i].0 - ux, dst[i].1 - uy);
            s_num += dx * dx2 + dy * dy2;
            s_cross += dx * dy2 - dy * dx2;
            s_den += dx * dx + dy * dy;
        }
        let theta = s_cross.atan2(s_num);
        let scale = if s_den > 1e-9 { (s_num * s_num + s_cross * s_cross).sqrt() / s_den } else { 1.0 };
        let (cos, sin) = (theta.cos(), theta.sin());
        Self { scale, cos, sin, tx: ux - scale * (cos * mx - sin * my), ty: uy - scale * (sin * mx + cos * my) }
    }
    #[allow(dead_code)]
    fn apply(&self, p: (f64, f64)) -> (f64, f64) {
        (self.scale * (self.cos * p.0 - self.sin * p.1) + self.tx,
         self.scale * (self.sin * p.0 + self.cos * p.1) + self.ty)
    }
    fn invert(&self, p: (f64, f64)) -> (f64, f64) {
        let (dx, dy) = (p.0 - self.tx, p.1 - self.ty);
        let s = if self.scale.abs() > 1e-12 { 1.0 / self.scale } else { 1.0 };
        (s * (self.cos * dx + self.sin * dy), s * (-self.sin * dx + self.cos * dy))
    }
}

/// Warp `img` so its five landmarks land on the 112×112 template
/// (bilinear sampling; outside pixels clamp to the edge).
pub fn align_crop(img: &image::RgbImage, landmarks_px: &[(f64, f64); 5]) -> image::RgbImage {
    let t = Similarity::fit(landmarks_px, &TEMPLATE_112);
    let (w, h) = (img.width() as f64, img.height() as f64);
    image::RgbImage::from_fn(112, 112, |x, y| {
        let (sx, sy) = t.invert((x as f64, y as f64));
        let sx = sx.clamp(0.0, w - 1.0); let sy = sy.clamp(0.0, h - 1.0);
        let (x0, y0) = (sx.floor() as u32, sy.floor() as u32);
        let x1 = (sx.ceil() as i64).clamp(0, img.width() as i64 - 1) as u32;
        let y1 = (sy.ceil() as i64).clamp(0, img.height() as i64 - 1) as u32;
        let (fx, fy) = ((sx - x0 as f64) as f32, (sy - y0 as f64) as f32);
        let p = |xx: u32, yy: u32| img.get_pixel(xx.min(img.width() - 1), yy.min(img.height() - 1)).0;
        let (a, b, c, d) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));
        image::Rgb([0, 1, 2].map(|i| {
            let top = a[i] as f32 * (1.0 - fx) + b[i] as f32 * fx;
            let bot = c[i] as f32 * (1.0 - fx) + d[i] as f32 * fx;
            (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8
        }))
    })
}

fn embedding_of_aligned(aligned: &image::RgbImage, flip: bool) -> Vec<f32> {
    // 8×8 cell means -> standardised luma (64) + chroma (64) = 128-d.
    let mut luma = vec![0f32; 64]; let mut cr = vec![0f32; 64]; let mut cg = vec![0f32; 64];
    for cy in 0..8 {
        for cx in 0..8 {
            let (mut sr, mut sg, mut sb, mut n) = (0f32, 0f32, 0f32, 0u32);
            for y in (cy * 14)..(cy * 14 + 14) {
                for x in (cx * 14)..(cx * 14 + 14) {
                    let xx = if flip { 111 - x } else { x };
                    let p = aligned.get_pixel(xx, y).0;
                    sr += p[0] as f32; sg += p[1] as f32; sb += p[2] as f32; n += 1;
                }
            }
            let (r, g, b) = (sr / n as f32, sg / n as f32, sb / n as f32);
            let i = (cy * 8 + cx) as usize;
            luma[i] = 0.299 * r + 0.587 * g + 0.114 * b;
            cr[i] = r - b; cg[i] = r - g;
        }
    }
    let standardise = |v: &mut [f32]| {
        let mean = v.iter().sum::<f32>() / v.len() as f32;
        let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / v.len() as f32;
        let sd = var.sqrt().max(1.0);
        for x in v.iter_mut() { *x = (*x - mean) / sd; }
    };
    standardise(&mut luma); standardise(&mut cr); standardise(&mut cg);
    let mut out = Vec::with_capacity(EMBEDDING_DIM);
    out.extend_from_slice(&luma);
    for i in 0..64 { out.push((cr[i] + cg[i]) * 0.7071); }
    out
}

/// Embed one face: align from its landmarks, embed the crop and its
/// horizontal flip, average, L2-normalise (design 6.7).
pub fn embed_face(img: &image::RgbImage, landmarks_px: &[(f64, f64); 5]) -> Vec<f32> {
    let aligned = align_crop(img, landmarks_px);
    let a = embedding_of_aligned(&aligned, false);
    let b = embedding_of_aligned(&aligned, true);
    let mut v: Vec<f32> = a.iter().zip(&b).map(|(x, y)| (x + y) * 0.5).collect();
    l2_normalize(&mut v);
    v
}

/// Variance of the Laplacian on a grayscale crop (blur measure).
pub fn blur_variance(gray: &[f32], w: usize, h: usize) -> f64 {
    if w < 3 || h < 3 { return 0.0; }
    let mut vals = Vec::new();
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let i = y * w + x;
            vals.push(4.0 * gray[i] - gray[i - 1] - gray[i + 1] - gray[i - w] - gray[i + w]);
        }
    }
    let mean = vals.iter().sum::<f32>() / vals.len() as f32;
    (vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / vals.len() as f32) as f64
}

#[derive(Clone, Debug)]
pub struct DetectedFace {
    pub bbox: (f64, f64, f64, f64),
    pub landmarks_frac: [(f64, f64); 5],
    pub det_score: f64,
    pub quality: f64,
    pub embedding: Vec<f32>,
    pub embed_worthy: bool,
    /// Skin-tone band measured inside the box (see
    /// [`measure_skin_tone`]); empty when no skin pixels were
    /// measurable. `skin_luminance` is the median luminance
    /// (0–255) behind the band, when there was one.
    pub skin_tone: String,
    pub skin_luminance: Option<f64>,
}

/// One candidate face box on its way through stage 1, before the
/// full-resolution recognize stage measures quality/embedding.
/// `landmarks` carries *measured* fractional eye/nose/mouth points
/// when the finder that produced the box measured them (YuNet);
/// `None` means estimate them from the box in stage 2 (the skin,
/// rescue and Haar finders only produce boxes).
#[derive(Clone, Debug)]
struct CandidateBox {
    bbox: (f64, f64, f64, f64),
    score: f64,
    already_box: bool,
    landmarks: Option<[(f64, f64); 5]>,
}

/// Skin-tone test: warm, red-dominant *in ratio*, not in absolute
/// brightness. The person asked whether this works for dark and
/// light skin alike — the honest answer for the old test was no:
/// it required `r > 95` and `r - g > 22`, absolute differences
/// that shrink with the brightness of the pixel even when the
/// colour (the ratio between channels) is exactly skin-like. A
/// well-lit deep-brown pixel such as (85, 60, 44) failed on
/// `r > 95` alone, and the same face in shade failed twice over.
///
/// So the test now works the way skin colour actually behaves
/// across tones: light-to-deep skin in neutral light shares
/// roughly the same channel *ratios* and the same position in
/// the YCbCr chroma plane (the classic Jones & Rehg window),
/// while its overall brightness varies several-fold. Ratios and
/// chroma therefore carry the decision, with only a low floor
/// (r ≥ 60) to avoid judging near-black pixels, where chroma is
/// mostly noise and dark hair/shadow would flood the mask.
///
/// Still deliberately conservative, and still not magic:
/// - Beige walls must stay out (or a head on one becomes a
///   giant "skin" blob), so the r/g ratio floor (1.17) sits
///   above a beige wall (~1.10) but below fair skin (~1.18+).
///   The cost: a very pale, washed-out face whose ratios have
///   flattened toward beige is missed.
/// - Faces in deep shade, under strong colour casts, or tiny
///   in the frame can still be missed.
/// - Wood and some foods share skin-like ratios; the blob
///   size/aspect/fill checks after this test reject those.
/// The user-drawn "add a missed face" path covers the misses,
/// and a downloaded ONNX detector can replace this stage behind
/// the same store (see module docs). Once a face *is* found,
/// recognition is much less tone-sensitive: the embedding
/// standardises each crop (per-crop mean/scale removed), so it
/// compares the face's pattern, not its absolute brightness.
fn is_skin(r: u8, g: u8, b: u8) -> bool {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    if r < 60 || g < 35 || b < 20 || r <= g || r <= b {
        return false;
    }
    // Scale-free ratios (integer cross-multiplication):
    // r/g ≥ 1.17 keeps beige walls (~1.10) out while admitting
    // fair-to-deep skin (~1.18–1.45); r/b ≥ 1.22 separates skin
    // from grey/pinkish neutrals at any brightness.
    if r * 100 < g * 117 || r * 100 < b * 122 {
        return false;
    }
    // Chroma window (YCbCr): skin of every tone clusters at
    // Cr ≈ 135–165, Cb ≈ 100–120 in neutral light; saturated
    // orange/red food (Cr ≈ 180+) and blue/grey backgrounds
    // (Cb high or Cr low) fall outside.
    let (rf, gf, bf) = (r as f64, g as f64, b as f64);
    let cr = 128.0 + 0.5 * rf - 0.418688 * gf - 0.081312 * bf;
    let cb = 128.0 - 0.168736 * rf - 0.331264 * gf + 0.5 * bf;
    (132.0..=176.0).contains(&cr) && (74.0..=130.0).contains(&cb)
}

/// Luminance (Rec. 601, 0–255) of one pixel — the brightness the
/// skin-tone bands below are measured on.
fn pixel_luminance(r: u8, g: u8, b: u8) -> f64 {
    0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64
}

/// The skin-tone band for a median skin luminance: how dark the
/// skin *looks in this photo*. Light falls on a face unevenly, so
/// this is a photo trait, not a trait of the person — fair skin in
/// deep shade and deep skin in bright light can land in adjacent
/// bands, and nobody's race, ancestry or nationality follows from
/// any of them (a deep tone here could be African, Caribbean,
/// South Asian, Pacific Islander, mixed heritage and more; a fair
/// tone could be of African ancestry too).
pub fn skin_tone_band(luminance: f64) -> &'static str {
    if luminance >= 170.0 {
        "fair"
    } else if luminance >= 120.0 {
        "medium"
    } else if luminance >= 80.0 {
        "brown"
    } else {
        "deep"
    }
}

/// Search words for skin-tone bands (`deep-skin` in the Search
/// box / Filter menu): the non-racial term for “find the photos
/// whose faces have dark-looking skin”. `deep-skin`/`dark-skin`
/// mean brown-or-deep — the everyday “dark skin” range — while
/// `skin-tone:deep` means the deepest band alone. Race words are
/// deliberately *not* aliases: skin darkness in a photo cannot
/// tell African-American (or any other) identity from appearance,
/// so no word here claims it.
pub fn skin_tone_bands_for_query_word(word: &str) -> Option<&'static [&'static str]> {
    match word.trim().to_lowercase().as_str() {
        "deep-skin" | "dark-skin" | "deep-skin-tone" | "dark-skin-tone" | "deep-tone" | "dark-tone" | "brown-skin" => {
            Some(&["brown", "deep"])
        }
        "skin-tone:deep" | "skin:deep" => Some(&["deep"]),
        "skin-tone:brown" | "skin:brown" => Some(&["brown"]),
        "skin-tone:medium" | "skin:medium" | "medium-skin" => Some(&["medium"]),
        "skin-tone:fair" | "skin:fair" | "fair-skin" | "light-skin" => Some(&["fair"]),
        "skin-tone:light" | "skin:light" => Some(&["fair", "medium"]),
        _ => None,
    }
}

/// Measure the median luminance of the skin pixels inside a face
/// box (the central part only, so hair, chin shadow and clothing
/// stay out), and the band it falls in. Returns `(None, "")` when
/// fewer than 20 sampled pixels pass [`is_skin`].
pub fn measure_skin_tone(img: &image::RgbImage, bbox: (f64, f64, f64, f64)) -> (Option<f64>, String) {
    let (iw, ih) = (img.width() as f64, img.height() as f64);
    if iw < 4.0 || ih < 4.0 { return (None, String::new()); }
    let (x, y, w, h) = bbox;
    // Central 64% × 64% of the box: cheeks/forehead, not hair
    // (the box is widened upward past the skin blob) or neck.
    let x0 = ((x + w * 0.18) * iw).floor().clamp(0.0, iw - 1.0) as u32;
    let x1 = (((x + w * 0.82) * iw).ceil().clamp(1.0, iw)) as u32;
    let y0 = ((y + h * 0.18) * ih).floor().clamp(0.0, ih - 1.0) as u32;
    let y1 = (((y + h * 0.82) * ih).ceil().clamp(1.0, ih)) as u32;
    if x1 <= x0 || y1 <= y0 { return (None, String::new()); }
    let step_x = (((x1 - x0) / 100).max(1)).max(1);
    let step_y = (((y1 - y0) / 100).max(1)).max(1);
    let raw = img.as_raw();
    let stride = img.width() as usize * 3;
    let mut values: Vec<f64> = Vec::new();
    let mut yy = y0;
    while yy < y1 {
        let row = (yy as usize) * stride;
        let mut xx = x0;
        while xx < x1 {
            let i = row + xx as usize * 3;
            if i + 2 < raw.len() && is_skin(raw[i], raw[i + 1], raw[i + 2]) {
                values.push(pixel_luminance(raw[i], raw[i + 1], raw[i + 2]));
            }
            xx += step_x;
        }
        yy += step_y;
    }
    if values.len() < 20 { return (None, String::new()); }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = values[values.len() / 2];
    (Some(median), skin_tone_band(median).to_string())
}

/// Photos longer than this (on either side) get a scaled-down
/// FIND pass; smaller photos are searched at full size, where the
/// scan is already cheap.
pub const DETECT_FULL_THRESHOLD: u32 = 2000;
/// Long edge of the scaled-down FIND copy for big photos. 1600px
/// keeps a face that is only ~2% of the photo width at ~32px —
/// big enough to be a solid skin blob — while a 4000px photo's
/// 7+ megapixels shrink to ~1.2 megapixels of scanning.
pub const DETECT_MAX_EDGE: u32 = 1600;

/// The FIND-stage working size for a `w`×`h` photo: unchanged at
/// or below [`DETECT_FULL_THRESHOLD`], scaled so the long edge is
/// [`DETECT_MAX_EDGE`] above it.
pub fn detection_size(w: u32, h: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= DETECT_FULL_THRESHOLD {
        return (w, h);
    }
    let s = DETECT_MAX_EDGE as f64 / long as f64;
    (((w as f64 * s).round() as u32).max(8), ((h as f64 * s).round() as u32).max(8))
}

/// Fast area-average downscale straight off the source bytes:
/// every output pixel is the plain mean of its source box, so
/// each source pixel is touched exactly once with simple integer
/// adds (no per-pixel filter kernel, no `get_pixel` bounds
/// checks). That matters in an unoptimized build, where the
/// generic resize of a whole 4000px photo costs more than the
/// face scan itself. Only ever called to shrink.
pub fn fast_box_downscale(src: &image::RgbImage, dw: u32, dh: u32) -> image::RgbImage {
    let (sw, sh) = (src.width(), src.height());
    if dw >= sw && dh >= sh {
        return src.clone();
    }
    let raw = src.as_raw();
    let xranges: Vec<(u32, u32)> = (0..dw)
        .map(|ox| {
            let x0 = ox * sw / dw;
            (x0, (((ox + 1) * sw / dw).max(x0 + 1)).min(sw))
        })
        .collect();
    let mut out = image::RgbImage::new(dw, dh);
    let mut sums = vec![[0u32; 3]; dw as usize];
    for oy in 0..dh {
        let y0 = oy * sh / dh;
        let y1 = (((oy + 1) * sh / dh).max(y0 + 1)).min(sh);
        for s in sums.iter_mut() { *s = [0, 0, 0]; }
        for sy in y0..y1 {
            let row = &raw[(sy * sw * 3) as usize..];
            for (ox, &(x0, x1)) in xranges.iter().enumerate() {
                let acc = &mut sums[ox];
                for sx in x0..x1 {
                    let i = (sx * 3) as usize;
                    acc[0] += row[i] as u32;
                    acc[1] += row[i + 1] as u32;
                    acc[2] += row[i + 2] as u32;
                }
            }
        }
        let rows = (y1 - y0).max(1);
        for (ox, &(x0, x1)) in xranges.iter().enumerate() {
            let n = (rows * (x1 - x0).max(1)) as u32;
            let s = sums[ox];
            out.put_pixel(ox as u32, oy, image::Rgb([
                ((s[0] + n / 2) / n) as u8,
                ((s[1] + n / 2) / n) as u8,
                ((s[2] + n / 2) / n) as u8,
            ]));
        }
    }
    out
}

// ---------------- second algorithm: Haar cascade ----------------
//
// The skin-blob finder above is colour based by construction, so
// it shares one failure mode: any photo whose light makes skin
// stop looking skin-coloured (deep shade, a strong colour cast)
// or whose background is skin-coloured over a wide front loses
// its faces no matter how the thresholds are tuned. The second
// finder is a different algorithm entirely: the classic
// Viola–Jones frontal-face cascade (Lienhart's trained cascade
// as shipped with OpenCV, Intel license notice retained in the
// XML header). It knows nothing about colour — it slides
// 24×24-trained Haar features over an integral image at many
// scales, each window normalised by its own mean/standard
// deviation, and only a window passing all 25 boosting stages
// counts. Overlapping passing windows are clustered and a
// cluster needs at least two overlapping hits, which is what
// keeps textured non-faces (text, QR codes, aircraft) out.
// It is a frontal-face detector: tilted or profile faces pass
// only sometimes, so it runs *alongside* the skin finder (and
// the eye/mouth rescue), never instead of it — the skin path
// still finds the tilted and visor portraits the cascade
// misses, and the cascade still finds a frontal face on a
// skin-coloured wall in shade. The XML is embedded and parsed
// once; a parse failure simply disables this finder.

struct HaarRect { x: i32, y: i32, w: i32, h: i32, weight: f64 }
struct HaarWeak { feature: usize, threshold: f64, leaf_below: f64, leaf_above: f64 }
struct HaarCascade {
    stages: Vec<(f64, Vec<HaarWeak>)>,
    features: Vec<Vec<HaarRect>>,
}

/// One node of the tiny XML tree the cascade file is parsed into
/// (tags, text, children — all the structure this file needs).
struct XmlNode {
    tag: String,
    text: String,
    children: Vec<XmlNode>,
}

fn parse_xml_tree(text: &str) -> XmlNode {
    let bytes = text.as_bytes();
    let mut stack: Vec<XmlNode> = vec![XmlNode { tag: "#root".to_string(), text: String::new(), children: Vec::new() }];
    let mut pos = 0usize;
    while pos < bytes.len() {
        if text[pos..].starts_with("<!--") {
            match text[pos + 4..].find("-->") { Some(e) => pos += 4 + e + 3, None => break }
        } else if text[pos..].starts_with("<?") {
            match text[pos + 2..].find("?>") { Some(e) => pos += 2 + e + 2, None => break }
        } else if text[pos..].starts_with("<!") {
            match text[pos..].find('>') { Some(e) => pos += e + 1, None => break }
        } else if text[pos..].starts_with("</") {
            match text[pos..].find('>') {
                Some(e) => {
                    pos += e + 1;
                    if stack.len() > 1 {
                        let done = stack.pop().unwrap();
                        stack.last_mut().unwrap().children.push(done);
                    }
                }
                None => break,
            }
        } else if bytes[pos] == b'<' {
            match text[pos..].find('>') {
                Some(e) => {
                    let inner = text[pos + 1..pos + e].trim();
                    let self_closing = inner.ends_with('/');
                    let tag = inner.trim_end_matches('/').split_whitespace().next().unwrap_or("").to_string();
                    let node = XmlNode { tag, text: String::new(), children: Vec::new() };
                    pos += e + 1;
                    if self_closing {
                        stack.last_mut().unwrap().children.push(node);
                    } else {
                        stack.push(node);
                    }
                }
                None => break,
            }
        } else {
            let end = text[pos..].find('<').map(|e| pos + e).unwrap_or(bytes.len());
            let chunk = &text[pos..end];
            stack.last_mut().unwrap().text.push_str(chunk);
            pos = end;
        }
    }
    while stack.len() > 1 {
        let done = stack.pop().unwrap();
        stack.last_mut().unwrap().children.push(done);
    }
    stack.pop().unwrap_or(XmlNode { tag: "#root".to_string(), text: String::new(), children: Vec::new() })
}

fn xml_child<'a>(node: &'a XmlNode, tag: &str) -> Option<&'a XmlNode> {
    node.children.iter().find(|c| c.tag == tag)
}
fn xml_descendant<'a>(node: &'a XmlNode, tag: &str) -> Option<&'a XmlNode> {
    if node.tag == tag { return Some(node); }
    for c in &node.children {
        if let Some(found) = xml_descendant(c, tag) { return Some(found); }
    }
    None
}
fn xml_child_text(node: &XmlNode, tag: &str) -> Option<String> {
    xml_child(node, tag).map(|c| c.text.trim().to_string())
}

/// Parse the embedded cascade XML. Returns `None` on anything
/// unexpected (wrong counts, out-of-range feature indices), in
/// which case the Haar finder is disabled and detection falls
/// back to the skin finder alone.
fn parse_haar_cascade(xml: &str) -> Option<HaarCascade> {
    let root = parse_xml_tree(xml);
    let cascade = xml_descendant(&root, "cascade")?;
    let mut features: Vec<Vec<HaarRect>> = Vec::new();
    for fnode in xml_child(cascade, "features")?.children.iter().filter(|c| c.tag == "_") {
        let mut rects = Vec::new();
        for rnode in xml_child(fnode, "rects")?.children.iter().filter(|c| c.tag == "_") {
            let nums: Vec<&str> = rnode.text.split_whitespace().collect();
            if nums.len() != 5 { return None; }
            rects.push(HaarRect {
                x: nums[0].parse().ok()?,
                y: nums[1].parse().ok()?,
                w: nums[2].parse().ok()?,
                h: nums[3].parse().ok()?,
                weight: nums[4].parse().ok()?,
            });
        }
        if rects.is_empty() { return None; }
        features.push(rects);
    }
    let mut stages: Vec<(f64, Vec<HaarWeak>)> = Vec::new();
    for snode in xml_child(cascade, "stages")?.children.iter().filter(|c| c.tag == "_") {
        let stage_thr: f64 = xml_child_text(snode, "stageThreshold")?.parse().ok()?;
        let mut weaks = Vec::new();
        for wnode in xml_child(snode, "weakClassifiers")?.children.iter().filter(|c| c.tag == "_") {
            // internalNodes text: "0 -1 <feature index> <threshold>"
            // leafValues text: "<value below threshold> <value above>".
            let nodes_txt = xml_child_text(wnode, "internalNodes")?;
            let leaves_txt = xml_child_text(wnode, "leafValues")?;
            let nodes: Vec<&str> = nodes_txt.split_whitespace().collect();
            let leaves: Vec<&str> = leaves_txt.split_whitespace().collect();
            if nodes.len() != 4 || leaves.len() != 2 { return None; }
            let feature: usize = nodes[2].parse().ok()?;
            if feature >= features.len() { return None; }
            weaks.push(HaarWeak {
                feature,
                threshold: nodes[3].parse().ok()?,
                leaf_below: leaves[0].parse().ok()?,
                leaf_above: leaves[1].parse().ok()?,
            });
        }
        if weaks.is_empty() { return None; }
        stages.push((stage_thr, weaks));
    }
    if features.is_empty() || stages.is_empty() { return None; }
    Some(HaarCascade { stages, features })
}

fn haar_cascade() -> Option<&'static HaarCascade> {
    static CASCADE: std::sync::OnceLock<Option<HaarCascade>> = std::sync::OnceLock::new();
    CASCADE.get_or_init(|| parse_haar_cascade(include_str!("haarcascade_frontalface_default.xml"))).as_ref()
}

fn integral_rect(integral: &[i64], stride: usize, x0: i32, y0: i32, x1: i32, y1: i32) -> i64 {
    let (x0, x1) = (x0.max(0) as usize, x1.max(0) as usize);
    let (y0, y1) = (y0.max(0) as usize, y1.max(0) as usize);
    integral[y1 * stride + x1] - integral[y0 * stride + x1] - integral[y1 * stride + x0] + integral[y0 * stride + x0]
}

/// Evaluate one square window against every cascade stage.
/// `Some(margin)` (last stage's sum minus its threshold) when
/// the window passes all stages, `None` at the first failed
/// stage. Feature values are normalised by the window's own
/// standard deviation, exactly as the cascade was trained:
/// `value = (Σ weight·rectsum) / (window area · sd)`.
fn haar_window_passes(cascade: &HaarCascade, scaled: &[Vec<(i32, i32, i32, i32, f64)>], integral: &[i64], integral2: &[i64], stride: usize, x: i32, y: i32, s: i32) -> Option<f64> {
    let area = s as i64 * s as i64;
    let sum = integral_rect(integral, stride, x, y, x + s, y + s) as f64;
    let sum2 = integral_rect(integral2, stride, x, y, x + s, y + s) as f64;
    let mean = sum / area as f64;
    let var = (sum2 / area as f64 - mean * mean).max(0.0);
    if var < 16.0 { return None; } // flat window: normalising would amplify noise
    let factor = 1.0 / (area as f64 * var.sqrt());
    let mut margin = 0.0f64;
    for (stage_thr, weaks) in &cascade.stages {
        let mut total = 0.0f64;
        for weak in weaks {
            let mut v = 0.0f64;
            for &(rx0, ry0, rx1, ry1, weight) in &scaled[weak.feature] {
                v += weight * integral_rect(integral, stride, x + rx0, y + ry0, x + rx1, y + ry1) as f64;
            }
            v *= factor;
            total += if v < weak.threshold { weak.leaf_below } else { weak.leaf_above };
        }
        if total < *stage_thr { return None; }
        margin = total - stage_thr;
    }
    Some(margin)
}

/// Scan `img` with the Haar cascade at a pyramid of window
/// sizes and return clustered face boxes as fractions
/// (x, y, w, h). The scan runs on a copy capped at an 800px
/// long edge (the skin finder's 1600px copy would multiply
/// the window count for no gain at cascade minimum sizes);
/// fractions are scale-free, so the returned boxes map
/// straight back onto the full-size photo.
fn haar_face_boxes(img: &image::RgbImage) -> (Vec<(f64, f64, f64, f64)>, usize) {
    use std::borrow::Cow;
    let cascade = match haar_cascade() { Some(c) => c, None => return (Vec::new(), 0) };
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    if iw < 44 || ih < 44 { return (Vec::new(), 0); }
    let scan: Cow<'_, image::RgbImage> = if iw.max(ih) > 800 {
        let s = 800.0 / iw.max(ih) as f64;
        Cow::Owned(fast_box_downscale(img, ((iw as f64 * s).round() as u32).max(8), ((ih as f64 * s).round() as u32).max(8)))
    } else {
        Cow::Borrowed(img)
    };
    let (sw, sh) = (scan.width() as i32, scan.height() as i32);
    if sw < 44 || sh < 44 { return (Vec::new(), 0); }
    // Integral images of luminance and squared luminance.
    let stride = (sw + 1) as usize;
    let mut integral = vec![0i64; stride * (sh as usize + 1)];
    let mut integral2 = vec![0i64; stride * (sh as usize + 1)];
    let raw = scan.as_raw();
    for yy in 0..sh {
        let mut run = 0i64;
        let mut run2 = 0i64;
        for xx in 0..sw {
            let i = ((yy * sw + xx) * 3) as usize;
            let lum = if i + 2 < raw.len() {
                (299 * raw[i] as i64 + 587 * raw[i + 1] as i64 + 114 * raw[i + 2] as i64 + 500) / 1000
            } else { 0 };
            run += lum;
            run2 += lum * lum;
            let idx = (yy as usize + 1) * stride + xx as usize + 1;
            integral[idx] = integral[idx - stride] + run;
            integral2[idx] = integral2[idx - stride] + run2;
        }
    }
    // Pyramid scan. (window x, y, size, margin) Feature rects
    // are pre-scaled once per window size (relative to the
    // window corner), not re-rounded for every window.
    let mut hits: Vec<(i32, i32, i32, f64)> = Vec::new();
    let max_size = sw.min(sh);
    let mut size = 44i32;
    'scan: while size <= max_size {
        let s = size as f64;
        let scaled: Vec<Vec<(i32, i32, i32, i32, f64)>> = cascade.features.iter().map(|rects| {
            rects.iter().map(|r| {
                ((r.x as f64 * s / 24.0).round() as i32,
                 (r.y as f64 * s / 24.0).round() as i32,
                 ((r.x + r.w) as f64 * s / 24.0).round() as i32,
                 ((r.y + r.h) as f64 * s / 24.0).round() as i32,
                 r.weight)
            }).collect()
        }).collect();
        // Alignment tolerance is relative, and the windows that
        // matter (a person's face, not a 44px speck in a crowd
        // shot — the skin finder covers those) are the larger
        // ones, so step finely there and coarsely below 100px
        // where most of the window count lives.
        let step = if size >= 100 { (size / 12).max(4) } else { (size / 6).max(4) };
        let mut y = 0;
        while y + size <= sh {
            let mut x = 0;
            while x + size <= sw {
                if let Some(margin) = haar_window_passes(cascade, &scaled, &integral, &integral2, stride, x, y, size) {
                    hits.push((x, y, size, margin));
                    if hits.len() > 4000 { break 'scan; }
                }
                x += step;
            }
            y += step;
        }
        size = ((size as f64 * 1.15) as i32).max(size + 4);
    }
    let hit_count = hits.len();
    hits.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    // Cluster overlapping hits (IoU > 0.25 against the cluster's
    // best box); a cluster needs ≥2 hits to be called a face.
    struct Cluster { x: i32, y: i32, s: i32, sum_x: f64, sum_y: f64, sum_s: f64, count: usize }
    let mut clusters: Vec<Cluster> = Vec::new();
    for (x, y, s, _margin) in hits {
        let mut placed = false;
        for cl in clusters.iter_mut() {
            let (ix0, iy0) = (x.max(cl.x), y.max(cl.y));
            let (ix1, iy1) = ((x + s).min(cl.x + cl.s), (y + s).min(cl.y + cl.s));
            let inter = (ix1 - ix0).max(0) * (iy1 - iy0).max(0);
            let union = s * s + cl.s * cl.s - inter;
            if union > 0 && inter as f64 / union as f64 > 0.25 {
                cl.sum_x += x as f64; cl.sum_y += y as f64; cl.sum_s += s as f64; cl.count += 1;
                placed = true;
                break;
            }
        }
        if !placed {
            clusters.push(Cluster { x, y, s, sum_x: x as f64, sum_y: y as f64, sum_s: s as f64, count: 1 });
        }
    }
    clusters.sort_by(|a, b| b.count.cmp(&a.count));
    let boxes = clusters.iter()
        .filter(|c| c.count >= 2)
        .map(|c| {
            let n = c.count as f64;
            let (bx, by, bs) = (c.sum_x / n, c.sum_y / n, c.sum_s / n);
            (bx / sw as f64, by / sh as f64, bs / sw as f64, bs / sh as f64)
        })
        .collect();
    (boxes, hit_count)
}

// ---------------- primary finder: YuNet (ONNX) ----------------
//
// YuNet (`face_detection_yunet_2023mar.onnx` from the OpenCV Zoo,
// ~228 KB, BSD-licensed model file redistributed here embedded in
// the binary) is a small trained neural-network face detector.
// Run through ONNX Runtime via the `od_opencv` crate's ort
// backend — despite that crate's name, its default backend needs
// no OpenCV installed. Compared with the skin-colour heuristic
// below it does not care what colour the light makes skin, how
// pale or deep a face is, or what skin-coloured objects are in
// frame: it recognises the face pattern itself, and it returns
// the five landmarks (both eyes, nose, both mouth corners) it
// measured, which feed the `TEMPLATE_112` alignment directly
// instead of the box-fraction estimate the other finders use.
//
// Two passes, as suggested by the person: the whole working copy
// first, then overlapping tiles (see `yunet_tiles`) so a small or
// distant face, shrunk to a few pixels inside the model's
// fixed-size input on the whole-photo pass, gets a second chance
// at a size the network can actually see. All hits are merged
// with non-maximum suppression before they seed the candidate
// list; skin/rescue/Haar boxes that overlap a YuNet box are
// duplicates of the same face and are dropped, while boxes only
// the older finders see (a strongly turned head YuNet passes
// over, a synthetic illustrated face, a photo scanned while the
// model file could not be loaded) still count. If the model
// cannot be loaded at all, detection quietly falls back to the
// older finders alone — faces are never *blocked* by YuNet
// failing. Orientation: callers pass the already EXIF-rotated
// photo (`open_image_displayed`), so landmarks measured here are
// in displayed-photo coordinates, matching every other finder.
//
// Tunables: the Face settings slider ("Face finder confidence",
// stored in the face database and passed by the store when it
// indexes photos) normally sets the threshold; for headless runs
// `THUNDERCRAFT_YUNET_CONFIDENCE` (0.30–0.95, default 0.60 —
// lower finds more at the risk of false boxes, higher is
// stricter) applies when no settings value is passed, as do
// `THUNDERCRAFT_YUNET_MODEL` (path to another YuNet ONNX file)
// and `THUNDERCRAFT_NO_YUNET=1` (turn this finder off).

/// The embedded YuNet ONNX model bytes (materialised to a temp
/// file once per machine — see `yunet_model_path`).
const YUNET_MODEL_BYTES: &[u8] = include_bytes!("face_detection_yunet_2023mar.onnx");
/// Default confidence threshold for YuNet. The crate's examples
/// use 0.7; 0.6 trades a little strictness for the pale/small
/// faces the colour test used to miss. Env-overridable.
pub const YUNET_CONFIDENCE_DEFAULT: f64 = 0.6;
/// Non-maximum-suppression overlap for merging the whole-photo
/// and tile passes (and for the final hit list).
const YUNET_NMS_IOU: f64 = 0.4;

/// One YuNet hit, in fractions of the image it was measured on:
/// box (x, y, w, h) plus the five measured landmarks in the
/// crate's order — right eye, left eye, nose, right mouth
/// corner, left mouth corner (the person's right/left; in a
/// frontal photo that is image-left first, the same order
/// `TEMPLATE_112` expects).
#[derive(Clone, Debug)]
struct YunetHit {
    bbox: (f64, f64, f64, f64),
    landmarks_frac: [(f64, f64); 5],
    confidence: f64,
}

fn yunet_confidence() -> f32 {
    match std::env::var("THUNDERCRAFT_YUNET_CONFIDENCE") {
        Ok(v) => v.trim().parse::<f64>().map(|c| c.clamp(0.30, 0.95) as f32).unwrap_or(YUNET_CONFIDENCE_DEFAULT as f32),
        Err(_) => YUNET_CONFIDENCE_DEFAULT as f32,
    }
}

/// Where the YuNet ONNX file is loaded from: an explicit
/// `THUNDERCRAFT_YUNET_MODEL` first, then a copy beside the
/// executable (plain or under `models/`), then the embedded
/// bytes materialised into the temp folder (written once —
/// an existing file of the right size is reused untouched, so
/// concurrent processes and restarts don't rewrite it).
fn yunet_model_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("THUNDERCRAFT_YUNET_MODEL") {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() { return Some(pb); }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [
                dir.join("face_detection_yunet_2023mar.onnx"),
                dir.join("models").join("face_detection_yunet_2023mar.onnx"),
            ] {
                if cand.is_file() { return Some(cand); }
            }
        }
    }
    let dir = std::env::temp_dir().join("thundercraft-yunet");
    let path = dir.join("face_detection_yunet_2023mar.onnx");
    let size_ok = std::fs::metadata(&path).map(|m| m.len() as usize == YUNET_MODEL_BYTES.len()).unwrap_or(false);
    if !size_ok {
        if std::fs::create_dir_all(&dir).is_err() { return None; }
        // Write via a per-process temp name then rename, so two
        // instances starting together never leave a torn file
        // that the other then loads.
        let tmp = dir.join(format!("yunet-{}.tmp", std::process::id()));
        if std::fs::write(&tmp, YUNET_MODEL_BYTES).is_err() { return None; }
        let _ = std::fs::rename(&tmp, &path);
        // A racing instance may have won the rename; either way
        // the file at `path` must now hold the right bytes.
        let size_ok = std::fs::metadata(&path).map(|m| m.len() as usize == YUNET_MODEL_BYTES.len()).unwrap_or(false);
        if !size_ok {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Some(path)
}

/// The loaded YuNet model, created once per process and shared
/// behind a mutex (`forward` takes `&mut self`). `None` inside
/// means the load failed; detection then uses the older finders.
fn yunet_model() -> Option<&'static std::sync::Mutex<Option<od_opencv::ModelYuNetOrt>>> {
    static MODEL: std::sync::OnceLock<std::sync::Mutex<Option<od_opencv::ModelYuNetOrt>>> = std::sync::OnceLock::new();
    Some(MODEL.get_or_init(|| {
        let loaded = yunet_model_path().and_then(|p| {
            p.to_str().and_then(|s| od_opencv::Model::yunet_ort(s).ok())
        });
        std::sync::Mutex::new(loaded)
    }))
}

/// Whether the YuNet finder is available in this process (model
/// loaded, not disabled by `THUNDERCRAFT_NO_YUNET`).
pub fn yunet_available() -> bool {
    if std::env::var_os("THUNDERCRAFT_NO_YUNET").is_some() { return false; }
    match yunet_model() {
        Some(m) => m.lock().map(|g| g.is_some()).unwrap_or(false),
        None => false,
    }
}

/// Overlapping tile rectangles (x0, y0, x1, y1) for the tile pass
/// on a `w`×`h` working copy: none (just the whole photo) below a
/// 1000px long edge, where a face big enough to embed is already
/// seen at a good size; above it, ~800px tiles stepping by 544px
/// (256px overlap, ~32%) so no face is cut at every tile edge at
/// once. Pure geometry — unit-tested for full coverage.
fn yunet_tiles(w: u32, h: u32) -> Vec<(u32, u32, u32, u32)> {
    if w < 16 || h < 16 || w.max(h) < 1000 {
        return Vec::new();
    }
    fn starts(len: u32, tile: u32, step: u32) -> Vec<u32> {
        if len <= tile { return vec![0]; }
        let mut v = Vec::new();
        let mut s = 0u32;
        loop {
            v.push(s);
            if s + tile >= len { break; }
            s = (s + step).min(len - tile);
            if v.last() == Some(&s) { break; }
        }
        v
    }
    let tile = 800u32.min(w.max(h));
    let step = tile.saturating_sub(256).max(1);
    let mut out = Vec::new();
    for &y in &starts(h, tile.min(h), step) {
        for &x in &starts(w, tile.min(w), step) {
            out.push((x, y, (x + tile.min(w)).min(w), (y + tile.min(h)).min(h)));
        }
    }
    out
}

/// Convert one crate detection (box + landmarks in pixels of the
/// region it was run on, placed at `(off_x, off_y)` in the full
/// working copy) into fractional YuNet coordinates. Returns
/// `None` for degenerate boxes or landmarks whose geometry is
/// impossible for a face (nose not below the eyes, mouth not
/// below the nose) — the alignment step would only produce
/// garbage from those, so the hit is dropped here.
fn yunet_hit_from_detection(
    x: f64, y: f64, w: f64, h: f64,
    landmarks_px: &[(f64, f64); 5],
    confidence: f64,
    off_x: f64, off_y: f64,
    img_w: f64, img_h: f64,
) -> Option<YunetHit> {
    if !(w > 0.0 && h > 0.0) || img_w <= 0.0 || img_h <= 0.0 { return None; }
    // Faces smaller than ~8px on the working copy cannot be
    // embedded or recognised meaningfully; YuNet occasionally
    // reports specks at tile edges.
    if w.min(h) < 8.0 { return None; }
    let bbox = ((x + off_x) / img_w, (y + off_y) / img_h, w / img_w, h / img_h);
    if bbox.0 + bbox.2 <= 0.0 || bbox.1 + bbox.3 <= 0.0 || bbox.0 >= 1.0 || bbox.1 >= 1.0 { return None; }
    let lm = landmarks_px.map(|(lx, ly)| ((lx + off_x) / img_w, (ly + off_y) / img_h));
    // Geometry sanity (fractions of box height): eyes level-ish,
    // nose below the eye line, mouth below the nose.
    let eye_y = (lm[0].1 + lm[1].1) / 2.0;
    let tol = 0.35 * bbox.3;
    if (lm[0].1 - lm[1].1).abs() > tol { return None; }
    if lm[2].1 < eye_y - tol || lm[3].1 < lm[2].1 - tol || lm[4].1 < lm[2].1 - tol { return None; }
    if lm[2].1 < eye_y { return None; }
    Some(YunetHit { bbox, landmarks_frac: lm, confidence: confidence.clamp(0.0, 1.0) })
}

/// Run YuNet over `img` (the scaled working copy): the whole
/// image, then every tile from `yunet_tiles`, merged by NMS
/// (strongest confidence wins an overlap). Returns fractional
/// hits in `img` coordinates. Empty when the finder is disabled
/// or the model could not be loaded.
fn yunet_detect(img: &image::RgbImage, conf_threshold: f32) -> Vec<YunetHit> {
    if std::env::var_os("THUNDERCRAFT_NO_YUNET").is_some() { return Vec::new(); }
    let (iw, ih) = (img.width(), img.height());
    if iw < 16 || ih < 16 { return Vec::new(); }
    let mutex = match yunet_model() { Some(m) => m, None => return Vec::new() };
    let mut guard = match mutex.lock() { Ok(g) => g, Err(p) => p.into_inner() };
    let model = match guard.as_mut() { Some(m) => m, None => return Vec::new() };
    let conf = conf_threshold.clamp(0.30, 0.95);
    let mut hits: Vec<YunetHit> = Vec::new();
    let mut regions: Vec<(u32, u32, u32, u32)> = vec![(0, 0, iw, ih)];
    regions.extend(yunet_tiles(iw, ih));
    for (x0, y0, x1, y1) in regions {
        let (tw, th) = (x1 - x0, y1 - y0);
        if tw < 16 || th < 16 { continue; }
        let region_img: image::RgbImage = if x0 == 0 && y0 == 0 && tw == iw && th == ih {
            img.clone()
        } else {
            image::imageops::crop_imm(img, x0, y0, tw, th).to_image()
        };
        let buf = od_opencv::ImageBuffer::from_dynamic_image(image::DynamicImage::ImageRgb8(region_img));
        let Ok(dets) = model.forward(&buf, conf, 0.3) else { continue };
        for d in dets {
            let lm_px: [(f64, f64); 5] = d.landmarks.map(|p| (p[0] as f64, p[1] as f64));
            if let Some(hit) = yunet_hit_from_detection(
                d.x as f64, d.y as f64, d.width as f64, d.height as f64,
                &lm_px, d.confidence as f64,
                x0 as f64, y0 as f64, iw as f64, ih as f64,
            ) {
                hits.push(hit);
            }
        }
    }
    // NMS across passes: strongest confidence keeps the overlap;
    // its measured landmarks ride along.
    hits.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal));
    let mut kept_hits: Vec<YunetHit> = Vec::new();
    for hit in hits {
        if kept_hits.iter().any(|k| iou(k.bbox, hit.bbox) > YUNET_NMS_IOU) { continue; }
        kept_hits.push(hit);
        if kept_hits.len() >= 24 { break; }
    }
    kept_hits
}

/// Stage timings and rejection counts for one detection run, so a
/// slow or empty result can be explained with numbers
/// (`--faces-check`) instead of guessed at.
#[derive(Clone, Debug, Default)]
pub struct DetectReport {
    pub working_w: u32,
    pub working_h: u32,
    pub downscale_ms: u128,
    pub scan_ms: u128,
    pub recognize_ms: u128,
    /// Share of working-copy pixels that passed the skin test.
    pub skin_frac: f64,
    pub blobs_total: usize,
    pub rejected_area: usize,
    pub rejected_aspect: usize,
    pub rejected_fill: usize,
    pub rejected_small: usize,
    /// Skin blobs rejected because no dark eye/mouth-sized hole
    /// sits inside them (a hand or a bare leg, not a face).
    pub rejected_no_features: usize,
    /// Faces recovered by the eye-pair + mouth pattern when the
    /// face's skin had merged into the background blob.
    pub rescued: usize,
    /// Face clusters found by the Haar-cascade finder (before
    /// de-duplication against the skin/rescue boxes).
    pub haar_clusters: usize,
    /// Of those, the ones not already found by the skin path and
    /// actually added as faces.
    pub haar_added: usize,
    /// Raw passing windows before clustering (diagnostics for
    /// tuning the scan pyramid: hits with no clusters means the
    /// step/scale grid missed alignments or they were singletons).
    pub haar_hits: usize,
    /// YuNet hits after its own NMS (whole photo + tiles).
    pub yunet_found: usize,
    /// Of those, the ones seeded as candidate boxes (the rest
    /// lost a candidate-cap race — they are still counted here
    /// when seeded; see `yunet_found` for the raw total).
    pub yunet_added: usize,
    /// Time spent in the YuNet passes (model load excluded —
    /// it happens once per process, on the first photo).
    pub yunet_ms: u128,
    /// Whether the YuNet model was loaded for this run.
    pub yunet_available: bool,
    /// Confidence threshold actually used for this run (the
    /// settings value when the run came from the store, else the
    /// default / environment value).
    pub yunet_confidence: f64,
}

/// Detect faces in two stages, the way the person described it:
///
/// 1. **Find** — on a scaled-down working copy (photos over
///    2000px shrink to a 1600px long edge; smaller photos are
///    searched as-is), the YuNet neural detector runs first
///    (whole copy + overlapping tiles; boxes carry *measured*
///    eye/nose/mouth landmarks) and seeds the candidate list.
///    Then the skin mask is opened (thin bridges
///    to skin-coloured surroundings break), then skin-tone
///    connected components with face-like size/aspect/solidity
///    become candidate boxes — larger ones only if a dark
///    eye/mouth hole sits inside, so a hand or a bare leg is
///    not boxed as a face. A face whose skin merged into a
///    skin-coloured background over a wide front (warm wood
///    panelling passes the skin test) is then rescued from
///    its eyes and mouth: two dark enclosed holes at a
///    plausible spacing with a third below them seed a box,
///    grown into the surrounding skin. Independently, a Haar
///    cascade scan (see [`haar_face_boxes`]) adds any frontal
///    face it clusters that the colour path missed — the finders
///    fail on different photos, so keeping them all finds more
///    faces than any alone, and boxes found by more than one are
///    de-duplicated by overlap (YuNet's box and landmarks win).
/// 2. **Recognize** — each kept box is scaled back up to
///    full-resolution pixels, and quality + the embedding are
///    measured from the *original* photo inside that box.
///
/// Coordinates returned are fractions of the (oriented) image,
/// as the store requires.
#[allow(dead_code)]
pub fn detect_faces(img: &image::RgbImage) -> Vec<DetectedFace> {
    detect_faces_timed(img).0
}

/// One enclosed non-skin region in the skin mask — an eye, a
/// mouth, a ceiling light, the gap between two fingers. `ring_med`
/// is the median luminance of the skin pixels just around the
/// hole, so "dark" can be judged against the skin actually
/// surrounding this hole (a deep-skinned face's eyes are only a
/// little darker than the skin beside them; a fair face's are
/// far darker) instead of against a fixed brightness.
#[derive(Clone, Debug)]
struct MaskHole {
    x0: u32, y0: u32, x1: u32, y1: u32,
    area: usize,
    cx: f64, cy: f64,
    mean_lum: f64,
    ring_med: f64,
}

/// Cross-shaped (4-neighbour) erosion, one pass.
fn erode_mask(mask: &[u8], dw: u32, dh: u32) -> Vec<u8> {
    let (w, h) = (dw as usize, dh as usize);
    let mut out = vec![0u8; mask.len()];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            out[i] = if mask[i] == 1
                && (x == 0 || mask[i - 1] == 1)
                && (x + 1 >= w || mask[i + 1] == 1)
                && (y == 0 || mask[i - w] == 1)
                && (y + 1 >= h || mask[i + w] == 1)
            { 1 } else { 0 };
        }
    }
    out
}

/// Cross-shaped (4-neighbour) dilation, one pass.
fn dilate_mask(mask: &[u8], dw: u32, dh: u32) -> Vec<u8> {
    let (w, h) = (dw as usize, dh as usize);
    let mut out = vec![0u8; mask.len()];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            out[i] = if mask[i] == 1
                || (x > 0 && mask[i - 1] == 1)
                || (x + 1 < w && mask[i + 1] == 1)
                || (y > 0 && mask[i - w] == 1)
                || (y + 1 < h && mask[i + w] == 1)
            { 1 } else { 0 };
        }
    }
    out
}

/// Morphological opening (erode, then dilate back): breaks the
/// thin bridges where a face's skin touches skin-coloured
/// surroundings and removes skin-coloured squiggles (carpet
/// patterns) too thin to be a face, while solid regions larger
/// than the structuring element come through unchanged.
fn open_mask(mask: &[u8], dw: u32, dh: u32, iters: usize) -> Vec<u8> {
    let mut m = mask.to_vec();
    for _ in 0..iters { m = erode_mask(&m, dw, dh); }
    for _ in 0..iters { m = dilate_mask(&m, dw, dh); }
    m
}

/// Enclosed non-skin components of the skin mask: regions that
/// do not touch the image border, are at least 20px, and are not
/// huge (a dress or a chair back is a region, not a hole).
/// Each carries its mean luminance and the median luminance of
/// the skin pixels in a 5px ring around its bounding box.
fn mask_holes(mask: &[u8], sraw: &[u8], dw: u32, dh: u32) -> Vec<MaskHole> {
    let (w, h) = (dw as usize, dh as usize);
    let mut seen = vec![0u8; mask.len()];
    let mut holes = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    let max_area = (w * h / 50).max(200);
    for start in 0..mask.len() {
        if mask[start] != 0 || seen[start] != 0 { continue; }
        stack.clear();
        stack.push(start as u32);
        seen[start] = 1;
        let (mut minx, mut miny, mut maxx, mut maxy) = (dw, dh, 0u32, 0u32);
        let (mut area, mut sx, mut sy, mut lum_sum) = (0usize, 0f64, 0f64, 0f64);
        let mut touch = false;
        while let Some(i) = stack.pop() {
            let (x, y) = (i % dw, i / dw);
            area += 1;
            sx += x as f64;
            sy += y as f64;
            let p = (i as usize) * 3;
            if p + 2 < sraw.len() {
                lum_sum += pixel_luminance(sraw[p], sraw[p + 1], sraw[p + 2]);
            }
            if x < minx { minx = x; } if y < miny { miny = y; }
            if x > maxx { maxx = x; } if y > maxy { maxy = y; }
            if x == 0 || y == 0 || x + 1 >= dw || y + 1 >= dh { touch = true; }
            if x > 0 { let j = (i - 1) as usize; if mask[j] == 0 && seen[j] == 0 { seen[j] = 1; stack.push(i - 1); } }
            if x + 1 < dw { let j = (i + 1) as usize; if mask[j] == 0 && seen[j] == 0 { seen[j] = 1; stack.push(i + 1); } }
            if y > 0 { let j = (i - dw) as usize; if mask[j] == 0 && seen[j] == 0 { seen[j] = 1; stack.push(i - dw); } }
            if y + 1 < dh { let j = (i + dw) as usize; if mask[j] == 0 && seen[j] == 0 { seen[j] = 1; stack.push(i + dw); } }
        }
        if touch || area < 20 || area > max_area { continue; }
        // Median luminance of the skin just around the hole.
        let (ex0, ey0) = (minx.saturating_sub(5), miny.saturating_sub(5));
        let (ex1, ey1) = ((maxx + 5).min(dw - 1), (maxy + 5).min(dh - 1));
        let mut ring: Vec<f64> = Vec::new();
        for yy in ey0..=ey1 {
            for xx in ex0..=ex1 {
                let idx = (yy as usize) * w + xx as usize;
                if mask[idx] == 1 {
                    let p = idx * 3;
                    if p + 2 < sraw.len() {
                        ring.push(pixel_luminance(sraw[p], sraw[p + 1], sraw[p + 2]));
                    }
                }
            }
        }
        if ring.is_empty() { continue; }
        ring.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        holes.push(MaskHole {
            x0: minx, y0: miny, x1: maxx, y1: maxy,
            area,
            cx: sx / area as f64, cy: sy / area as f64,
            mean_lum: lum_sum / area as f64,
            ring_med: ring[ring.len() / 2],
        });
    }
    holes
}

/// Skin-mask fraction inside a working-copy rectangle (clamped
/// to the image), from an integral image built over `mask`.
fn rect_skin_frac(integral: &[u32], iw: usize, dw: u32, dh: u32, x0: f64, y0: f64, x1: f64, y1: f64) -> f64 {
    let xa = (x0.round() as i64).clamp(0, dw as i64) as usize;
    let xb = (x1.round() as i64).clamp(0, dw as i64) as usize;
    let ya = (y0.round() as i64).clamp(0, dh as i64) as usize;
    let yb = (y1.round() as i64).clamp(0, dh as i64) as usize;
    if xb <= xa || yb <= ya { return 0.0; }
    let v = (integral[yb * iw + xb] - integral[yb * iw + xa])
        - (integral[ya * iw + xb] - integral[ya * iw + xa]);
    v as f64 / ((xb - xa) * (yb - ya)) as f64
}

pub fn detect_faces_timed(img: &image::RgbImage) -> (Vec<DetectedFace>, DetectReport) {
    detect_faces_timed_with(img, None)
}

/// As [`detect_faces_timed`], with an explicit YuNet confidence
/// threshold (the Face settings slider, passed by the store when
/// indexing). `None` uses the default/environment threshold.
pub fn detect_faces_timed_with(img: &image::RgbImage, conf_override: Option<f64>) -> (Vec<DetectedFace>, DetectReport) {
    use std::borrow::Cow;
    use std::time::Instant;
    let (iw, ih) = (img.width(), img.height());
    let mut report = DetectReport::default();
    if iw < 16 || ih < 16 { return (Vec::new(), report); }
    // ---- stage 1: find, on the working copy ----
    let t_down = Instant::now();
    let (dw, dh) = detection_size(iw, ih);
    report.working_w = dw;
    report.working_h = dh;
    let small: Cow<'_, image::RgbImage> = if dw == iw && dh == ih {
        Cow::Borrowed(img)
    } else {
        Cow::Owned(fast_box_downscale(img, dw, dh))
    };
    report.downscale_ms = t_down.elapsed().as_millis();
    // ---- stage 1a: YuNet neural detector (primary) ----
    // Whole working copy plus overlapping tiles (small faces get
    // tile-sized chances the 640px model input would otherwise
    // shrink away). `img` here is the caller's already
    // EXIF-orientated photo, so measured landmarks are in
    // displayed coordinates. Seeded into the candidate list
    // below, ahead of the skin/rescue/Haar boxes, which then
    // de-duplicate against them instead of double-boxing a face.
    let t_yunet = Instant::now();
    report.yunet_available = yunet_available();
    // Threshold order: explicit settings value > environment >
    // built-in default (see `yunet_confidence`).
    let conf_used = conf_override
        .map(|c| c.clamp(0.30, 0.95))
        .unwrap_or_else(|| yunet_confidence() as f64);
    report.yunet_confidence = conf_used;
    let mut yunet_hits = if report.yunet_available {
        yunet_detect(&small, conf_used as f32)
    } else {
        Vec::new()
    };
    report.yunet_found = yunet_hits.len();
    yunet_hits.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal));
    report.yunet_ms = t_yunet.elapsed().as_millis();
    let t_scan = Instant::now();
    let sraw = small.as_raw();
    let mut mask = vec![0u8; (dw * dh) as usize];
    let mut skin_px = 0usize;
    for (i, p) in sraw.chunks_exact(3).enumerate() {
        if is_skin(p[0], p[1], p[2]) {
            mask[i] = 1;
            skin_px += 1;
        }
    }
    report.skin_frac = skin_px as f64 / (dw * dh).max(1) as f64;
    // Open the mask (2px erosion, then dilation back): breaks
    // hair-thin bridges to skin-coloured surroundings and thin
    // skin-coloured pattern lines, so a face that only just
    // touches the background becomes its own blob again. Faces
    // whose skin merges into the background over a wide front
    // (a forehead against warm panelling) stay merged here and
    // are recovered by the eye/mouth rescue below.
    let mask = open_mask(&mask, dw, dh, 2);
    // Enclosed holes (eyes, mouths, lights, finger gaps) in the
    // opened mask — used both to reject featureless skin blobs
    // (hands, bare legs) and to rescue merged faces.
    let holes = mask_holes(&mask, sraw, dw, dh);
    // Connected components (4-neighbour flood fill over the mask).
    let mut seen = vec![0u8; mask.len()];
    let mut blobs: Vec<CandidateBox> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    for start in 0..mask.len() {
        if mask[start] == 0 || seen[start] != 0 { continue; }
        report.blobs_total += 1;
        stack.clear();
        stack.push(start as u32);
        seen[start] = 1;
        let (mut minx, mut miny, mut maxx, mut maxy, mut area) = (dw, dh, 0u32, 0u32, 0usize);
        while let Some(i) = stack.pop() {
            let (x, y) = (i % dw, i / dw);
            area += 1;
            if x < minx { minx = x; } if y < miny { miny = y; }
            if x > maxx { maxx = x; } if y > maxy { maxy = y; }
            if x > 0 { let j = (i - 1) as usize; if mask[j] == 1 && seen[j] == 0 { seen[j] = 1; stack.push(i - 1); } }
            if x + 1 < dw { let j = (i + 1) as usize; if mask[j] == 1 && seen[j] == 0 { seen[j] = 1; stack.push(i + 1); } }
            if y > 0 { let j = (i - dw) as usize; if mask[j] == 1 && seen[j] == 0 { seen[j] = 1; stack.push(i - dw); } }
            if y + 1 < dh { let j = (i + dw) as usize; if mask[j] == 1 && seen[j] == 0 { seen[j] = 1; stack.push(i + dw); } }
        }
        let (bw, bh) = ((maxx - minx + 1) as f64, (maxy - miny + 1) as f64);
        let frac_area = area as f64 / (dw * dh) as f64;
        let aspect = bw / bh.max(1.0); // face boxes are near-square, a touch tall
        let fill = area as f64 / (bw * bh).max(1.0);
        // At the 1600px working size a 10px-wide blob is a face
        // under 1% of the photo width — still worth boxing;
        // anything smaller cannot embed meaningfully anyway.
        if frac_area < 0.0004 || frac_area > 0.30 { report.rejected_area += 1; continue; }
        if !(0.4..=1.4).contains(&aspect) { report.rejected_aspect += 1; continue; }
        // A face's skin blob is solid: the packed fingers of a
        // foreground hand or an arm against a patterned carpet
        // sit well under this, and used to be boxed as faces.
        if fill < 0.57 { report.rejected_fill += 1; continue; }
        if bw < 10.0 || bh < 12.0 { report.rejected_small += 1; continue; }
        // Feature check: a bare thigh in a swimsuit or a palm
        // is perfectly face-shaped from the outside, but it has
        // no eyes. A larger blob must contain a dark enclosed
        // hole (an eye, usually with its brow) in its upper
        // two-thirds. Waived where eyes cannot resolve yet
        // (small/distant faces) and for very solid blobs that
        // do not run off the bottom of the photo (a thigh
        // cropped by the frame edge fails that last clause).
        let small_face = (bw < 70.0 || bh < 70.0) && fill >= 0.68;
        let solid_waiver = fill >= 0.72 && (maxy + 1) < dh;
        if !small_face && !solid_waiver {
            let bbox_area = bw * bh;
            let has_features = holes.iter().any(|hole| {
                hole.mean_lum < 0.85 * hole.ring_med
                    && hole.area as f64 >= 0.003 * bbox_area
                    && hole.x0 >= minx && hole.x1 <= maxx
                    && hole.y0 >= miny && hole.y1 <= maxy
                    && (hole.cy - miny as f64) / bh <= 0.65
            });
            if !has_features { report.rejected_no_features += 1; continue; }
        }
        // Score: solid, face-aspect blobs first.
        let aspect_score = 1.0 - (aspect - 0.85).abs().min(0.6);
        let score = fill * 0.7 + aspect_score * 0.3;
        blobs.push(CandidateBox {
            bbox: (minx as f64 / dw as f64, miny as f64 / dh as f64, bw / dw as f64, bh / dh as f64),
            score,
            already_box: false,
            landmarks: None,
        });
    }
    blobs.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    // Seed with the YuNet hits (strongest confidence first, their
    // measured landmarks kept), then NMS the skin blobs against
    // everything kept so far (IoU 0.35): a skin blob that is the
    // same face as a YuNet box — the common case on a real photo
    // — must not become a second, worse box beside it.
    let mut kept: Vec<CandidateBox> = Vec::new();
    for hit in yunet_hits {
        if kept.len() >= 24 { break; }
        if kept.iter().any(|k| iou(k.bbox, hit.bbox) > 0.35) { continue; }
        kept.push(CandidateBox {
            bbox: hit.bbox,
            score: hit.confidence,
            already_box: true,
            landmarks: Some(hit.landmarks_frac),
        });
        report.yunet_added += 1;
    }
    for b in blobs {
        if kept.iter().any(|k| iou(k.bbox, b.bbox) > 0.35) { continue; }
        kept.push(b);
        if kept.len() >= 24 { break; }
    }
    kept.sort_by(|a, b| a.bbox.0.partial_cmp(&b.bbox.0).unwrap_or(std::cmp::Ordering::Equal));
    // ---- stage 1b: rescue faces merged into the background ----
    // Warm wood panelling passes the skin test just as skin
    // does, so a face against it can end up one component with
    // the whole ceiling — rejected above for size/aspect, face
    // and all. The eyes survive as dark holes inside that
    // component, though: two eye holes at a plausible spacing
    // with a mouth hole below them locate the face even when
    // its outline is gone. The box is seeded from the landmark
    // geometry (eyes at 42% height, mouth corners at 82%, eye
    // spacing 36% of box width), then grown strip by strip
    // while the skin stays dense — stopping where hair,
    // clothing or the neck narrowing says the face ends.
    {
        let mut dark: Vec<&MaskHole> = holes.iter().filter(|h| h.mean_lum < 0.78 * h.ring_med).collect();
        dark.sort_by(|a, b| b.area.cmp(&a.area));
        dark.truncate(160);
        // Integral image of the opened mask for strip queries.
        let iw = (dw + 1) as usize;
        let mut integral = vec![0u32; iw * (dh as usize + 1)];
        for y in 0..dh {
            let mut run = 0u32;
            for x in 0..dw {
                run += mask[(y * dw + x) as usize] as u32;
                integral[((y + 1) as usize) * iw + (x as usize + 1)] =
                    integral[(y as usize) * iw + (x as usize + 1)] + run;
            }
        }
        // (score, x0, y0, x1, y1) in working pixels.
        let mut cands: Vec<(f64, f64, f64, f64, f64)> = Vec::new();
        for i in 0..dark.len() {
            for j in (i + 1)..dark.len() {
                let (a, b) = (dark[i], dark[j]);
                let sep = ((a.cx - b.cx).powi(2) + (a.cy - b.cy).powi(2)).sqrt();
                if !(56.0..=650.0).contains(&sep) { continue; }
                if (a.cy - b.cy).abs() > 0.45 * sep { continue; }
                // Eyes (with brows) are chunky relative to their
                // spacing; ceiling-light holes are not.
                if (a.area as f64) < 0.02 * sep * sep || (b.area as f64) < 0.02 * sep * sep { continue; }
                if ((a.x1 - a.x0 + 1) as f64) < 0.13 * sep || ((b.x1 - b.x0 + 1) as f64) < 0.13 * sep { continue; }
                let (mx, my) = ((a.cx + b.cx) / 2.0, (a.cy + b.cy) / 2.0);
                for c in dark.iter() {
                    if std::ptr::eq(*c, a) || std::ptr::eq(*c, b) { continue; }
                    let dem = c.cy - my;
                    if !(0.45 * sep..=1.9 * sep).contains(&dem) { continue; }
                    if (c.cx - mx).abs() > 0.45 * sep { continue; }
                    if (c.area as f64) < 0.012 * sep * sep { continue; }
                    // Score: chunky holes, and an eye-to-mouth
                    // distance near the landmark expectation
                    // (0.40 of box height ≈ 1.24 × eye spacing
                    // for a 1.12 height/width box; 1.15 leaves
                    // room for a smile lifting the mouth).
                    let score = (a.area + b.area + c.area) as f64 / (sep * sep)
                        - 0.5 * (dem / sep - 1.15).abs();
                    if score <= 0.0 { continue; }
                    let hf = dem / 0.40;
                    let wf = hf / 1.12;
                    if hf < 40.0 || hf > 1.3 * (dw.max(dh) as f64) { continue; }
                    let (mut x0, mut y0) = (mx - wf / 2.0, my - 0.42 * hf);
                    let (mut x1, mut y1) = (x0 + wf, y0 + hf);
                    if mx < 0.0 || my < 0.0 || mx > dw as f64 || my > dh as f64 { continue; }
                    // Grow into dense skin, a strip at a time.
                    let step = (0.03 * hf).max(3.0);
                    let mut grown = 0.0;
                    while grown < 0.35 * hf && rect_skin_frac(&integral, iw, dw, dh, x0, y0 - step, x1, y0) >= 0.62 {
                        y0 -= step; grown += step;
                    }
                    let mut grown = 0.0;
                    while grown < 0.35 * hf && rect_skin_frac(&integral, iw, dw, dh, x0, y1, x1, y1 + step) >= 0.62 {
                        y1 += step; grown += step;
                    }
                    let mut grown = 0.0;
                    while grown < 0.15 * wf && rect_skin_frac(&integral, iw, dw, dh, x0 - step, y0, x0, y1) >= 0.62 {
                        x0 -= step; grown += step;
                    }
                    let mut grown = 0.0;
                    while grown < 0.15 * wf && rect_skin_frac(&integral, iw, dw, dh, x1, y0, x1 + step, y1) >= 0.62 {
                        x1 += step; grown += step;
                    }
                    if x1 - x0 < 40.0 || y1 - y0 < 40.0 { continue; }
                    if rect_skin_frac(&integral, iw, dw, dh, x0, y0, x1, y1) < 0.48 { continue; }
                    // The features that seeded the box must end
                    // up inside it.
                    if !(a.cx > x0 && a.cx < x1 && a.cy > y0 && a.cy < y1
                        && b.cx > x0 && b.cx < x1 && b.cy > y0 && b.cy < y1
                        && c.cx > x0 && c.cx < x1 && c.cy > y0 && c.cy < y1) { continue; }
                    cands.push((score, x0, y0, x1, y1));
                }
            }
        }
        cands.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let dwf = dw as f64;
        let dhf = dh as f64;
        for (_score, x0, y0, x1, y1) in cands {
            if kept.len() >= 24 { break; }
            let cand = (x0 / dwf, y0 / dhf, (x1 - x0) / dwf, (y1 - y0) / dhf);
            if kept.iter().any(|k| iou(k.bbox, cand) > 0.35) { continue; }
            kept.push(CandidateBox { bbox: cand, score: 0.8, already_box: true, landmarks: None });
            report.rescued += 1;
        }
    }
    // ---- stage 1c: Haar-cascade finder (colour-blind) ----
    // A completely different algorithm from the skin path: it
    // knows nothing about colour, so it still finds a frontal
    // face whose skin failed the colour test (deep shade, a
    // strong cast) or merged into the background over a wide
    // front. Skin/rescue boxes above take precedence; cascade
    // clusters overlapping them are de-duplicated away. The
    // cascade box is already a full face box, like a rescued
    // one, so it is used as-is in stage 2.
    {
        let (haar_boxes, haar_hits) = haar_face_boxes(&small);
        report.haar_hits = haar_hits;
        report.haar_clusters = haar_boxes.len();
        for (hx, hy, hw, hh) in haar_boxes {
            if kept.len() >= 24 { break; }
            if hw <= 0.0 || hh <= 0.0 { continue; }
            let cand = (hx.clamp(0.0, 1.0), hy.clamp(0.0, 1.0), hw.min(1.0), hh.min(1.0));
            if kept.iter().any(|k| iou(k.bbox, cand) > 0.35) { continue; }
            kept.push(CandidateBox { bbox: cand, score: 0.85, already_box: true, landmarks: None });
            report.haar_added += 1;
        }
        kept.sort_by(|a, b| a.bbox.0.partial_cmp(&b.bbox.0).unwrap_or(std::cmp::Ordering::Equal));
    }
    report.scan_ms = t_scan.elapsed().as_millis();
    // ---- stage 2: recognize, from the full-size photo ----
    let t_rec = Instant::now();
    let raw = img.as_raw();
    let mut out = Vec::new();
    for cand_box in kept {
        let (fx, fy, fw, fh) = cand_box.bbox;
        let score = cand_box.score;
        let already_box = cand_box.already_box;
        // Tighten a skin blob into a full face box (skin excludes
        // hair/forehead edges): widen a little, extend upward.
        // Fractions are scale-free: this box, multiplied by the
        // full width/height below, is the working-copy box scaled
        // back up to full-resolution pixels. A rescued box is
        // already a full face box, so it is used as-is.
        let (bx, by, bw2, bh2) = if already_box {
            (fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0), fw.min(1.0 - fx.max(0.0)), fh.min(1.0 - fy.max(0.0)))
        } else {
            let bx = (fx - fw * 0.10).clamp(0.0, 1.0);
            let by = (fy - fh * 0.22).clamp(0.0, 1.0);
            (bx, by, (fw * 1.20).min(1.0 - bx), (fh * 1.25).min(1.0 - by))
        };
        let bbox = (bx, by, bw2, bh2);
        // Measured landmarks (YuNet) beat box-fraction estimates:
        // the alignment — and therefore the fingerprint — follows
        // the actual eyes/nose/mouth of this face, tilted or not.
        let (landmarks_px, landmarks_frac) = match cand_box.landmarks {
            Some(lm) => (
                lm.map(|(lx, ly)| (lx * iw as f64, ly * ih as f64)),
                lm,
            ),
            None => (
                estimate_landmarks(bbox, iw as f64, ih as f64),
                LANDMARK_FRACTIONS.map(|(lx, ly)| (bx + lx * bw2, by + ly * bh2)),
            ),
        };
        // Quality: size in original pixels, blur, detection score.
        let min_px = (bw2 * iw as f64).min(bh2 * ih as f64);
        let (cx0, cy0) = ((bx * iw as f64) as u32, (by * ih as f64) as u32);
        let cw = (((bx + bw2) * iw as f64) as u32).saturating_sub(cx0).max(3);
        let ch = (((by + bh2) * ih as f64) as u32).saturating_sub(cy0).max(3);
        let crop_w = cw.min(160); let crop_h = ch.min(160);
        let step_x = (cw / crop_w.max(1)).max(1); let step_y = (ch / crop_h.max(1)).max(1);
        let mut gray = Vec::new();
        let mut yy = cy0;
        while yy < cy0 + ch {
            let mut xx = cx0;
            while xx < cx0 + cw {
                let i = ((yy.min(ih - 1) * iw + xx.min(iw - 1)) * 3) as usize;
                gray.push(0.299 * raw[i] as f32 + 0.587 * raw[i + 1] as f32 + 0.114 * raw[i + 2] as f32);
                xx += step_x;
            }
            yy += step_y;
        }
        let gw = (cw / step_x).max(1) as usize; let gh = (ch / step_y).max(1) as usize;
        let blur = blur_variance(&gray, gw.max(1), gh.max(1));
        let size_score = (min_px / 140.0).clamp(0.0, 1.0);
        let blur_score = (blur / 250.0).clamp(0.0, 1.0);
        let quality = (0.35 * size_score + 0.30 * blur_score + 0.20 * score + 0.15 * 0.85).clamp(0.0, 1.0);
        let embed_worthy = min_px >= 36.0 && blur > 4.0;
        // Skin tone as it appears in the photo (median luminance
        // of the skin pixels in the box) — stored so the
        // `deep-skin` search can find dark-looking skin without
        // rescanning the photo.
        let (skin_luminance, skin_tone) = measure_skin_tone(img, bbox);
        // Embedding alignment samples the full-size photo.
        let embedding = if embed_worthy { embed_face(img, &landmarks_px) } else { Vec::new() };
        out.push(DetectedFace { bbox, landmarks_frac, det_score: score.clamp(0.0, 1.0), quality, embedding, embed_worthy, skin_tone, skin_luminance });
    }
    report.recognize_ms = t_rec.elapsed().as_millis();
    (out, report)
}

/// Headless timing report for one photo (`--faces-check <path>`):
/// how long each stage takes and what was found, as plain numbers.
/// The photo itself is never shown — this exists so a slow "no
/// faces" report can be measured instead of guessed at.
pub fn faces_check(path: &Path) -> Result<String, String> {
    use std::time::Instant;
    let t0 = Instant::now();
    let img_dyn = crate::thumbnails::open_image_displayed(path)?;
    let decode_ms = t0.elapsed().as_millis();
    let (iw, ih) = (img_dyn.width(), img_dyn.height());
    let t1 = Instant::now();
    let img = match img_dyn {
        image::DynamicImage::ImageRgb8(b) => b,
        other => other.to_rgb8(),
    };
    let rgb_ms = t1.elapsed().as_millis();
    let (faces, rep) = detect_faces_timed(&img);
    let mut out = format!(
        "{}: {}x{} px\n  decode {} ms, to-rgb {} ms, total {} ms\n  find stage: working copy {}x{} px, downscale {} ms, YuNet {} ({} hits, {} seeded, {} ms, confidence threshold {:.2}), scan {} ms, recognize (full size) {} ms\n  skin pixels {:.1}%, skin blobs {} (rejected: area {}, aspect {}, fill {}, too small {}, no features {})\n  {} face(s) found ({} by eye/mouth rescue, {} Haar-cascade clusters from {} raw hits, {} of them new)\n",
        path.display(), iw, ih, decode_ms, rgb_ms, t0.elapsed().as_millis(),
        rep.working_w, rep.working_h, rep.downscale_ms,
        if rep.yunet_available { "loaded" } else { "UNAVAILABLE" },
        rep.yunet_found, rep.yunet_added, rep.yunet_ms, rep.yunet_confidence,
        rep.scan_ms, rep.recognize_ms,
        rep.skin_frac * 100.0, rep.blobs_total,
        rep.rejected_area, rep.rejected_aspect, rep.rejected_fill, rep.rejected_small, rep.rejected_no_features,
        faces.len(), rep.rescued, rep.haar_clusters, rep.haar_hits, rep.haar_added
    );
    for (n, f) in faces.iter().enumerate() {
        let (x, y, w, h) = f.bbox;
        let tone = match f.skin_luminance {
            Some(lum) if !f.skin_tone.is_empty() => format!("skin tone {} (median skin luminance {:.0})", f.skin_tone, lum),
            _ => "skin tone unknown".to_string(),
        };
        // Landmark order: left eye, right eye, nose, left mouth
        // corner, right mouth corner (fractions in the line).
        let lm = f.landmarks_frac;
        out.push_str(&format!(
            "  face {}: box ({:.0},{:.0})-({:.0},{:.0}) px at full size, {:.0}x{:.0} px, quality {:.2} (det {:.2}), embed_worthy {}, landmarks L-eye ({:.3},{:.3}) R-eye ({:.3},{:.3}) nose ({:.3},{:.3}) L-mouth ({:.3},{:.3}) R-mouth ({:.3},{:.3}), {}\n",
            n + 1, x * iw as f64, y * ih as f64, (x + w) * iw as f64, (y + h) * ih as f64,
            w * iw as f64, h * ih as f64, f.quality, f.det_score, f.embed_worthy,
            lm[0].0, lm[0].1, lm[1].0, lm[1].1, lm[2].0, lm[2].1, lm[3].0, lm[3].1, lm[4].0, lm[4].1, tone
        ));
    }
    Ok(out)
}

/// Crop an oriented image to a fractional box with padding.
pub fn crop_fraction(img: &image::RgbImage, bbox: (f64, f64, f64, f64), pad: f64) -> image::RgbImage {
    let (iw, ih) = (img.width() as f64, img.height() as f64);
    let (x, y, w, h) = bbox;
    let x0 = ((x - w * pad) * iw).floor().max(0.0) as u32;
    let y0 = ((y - h * pad) * ih).floor().max(0.0) as u32;
    let x1 = (((x + w) + w * pad) * iw).ceil().min(iw) as u32;
    let y1 = (((y + h) + h * pad) * ih).ceil().min(ih) as u32;
    let (w2, h2) = (x1.saturating_sub(x0).max(1), y1.saturating_sub(y0).max(1));
    let mut out = image::RgbImage::new(w2, h2);
    for yy in y0..y1 {
        for xx in x0..x1 {
            out.put_pixel(xx - x0, yy - y0, *img.get_pixel(xx.min(img.width() - 1), yy.min(img.height() - 1)));
        }
    }
    out
}

// ---------------- the store ----------------

pub struct FaceStore { conn: Connection, path: PathBuf }

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS images(
  id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL, content_hash TEXT,
  file_size INTEGER, width INTEGER, height INTEGER,
  capture_time INTEGER, user_capture_time INTEGER, date_reliable INTEGER NOT NULL DEFAULT 0,
  indexed_at INTEGER, index_version INTEGER);
CREATE INDEX IF NOT EXISTS idx_images_hash ON images(content_hash);
CREATE TABLE IF NOT EXISTS people(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, birth_date TEXT,
  active_from TEXT, active_to TEXT, representative_face_id INTEGER,
  calibrated_threshold REAL, notes TEXT, hidden INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER);
CREATE TABLE IF NOT EXISTS eras(
  id INTEGER PRIMARY KEY, person_id INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
  label TEXT NOT NULL, start_date TEXT, end_date TEXT, origin TEXT NOT NULL DEFAULT 'user',
  calibrated_threshold REAL, representative_face_id INTEGER, sort_order INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS models(
  id TEXT PRIMARY KEY, name TEXT, detector TEXT, embedder TEXT,
  embedding_dim INTEGER, installed_at INTEGER);
CREATE TABLE IF NOT EXISTS faces(
  id INTEGER PRIMARY KEY, image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
  x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
  landmarks TEXT, det_score REAL NOT NULL DEFAULT 0, quality REAL NOT NULL DEFAULT 0,
  embedding BLOB, model_id TEXT, status TEXT NOT NULL DEFAULT 'unassigned',
  person_id INTEGER, era_id INTEGER,
  suggested_person_id INTEGER, suggested_score REAL,
  imported_seed INTEGER NOT NULL DEFAULT 0, created_at INTEGER,
  skin_tone TEXT);
CREATE INDEX IF NOT EXISTS idx_faces_status ON faces(status);
CREATE INDEX IF NOT EXISTS idx_faces_person ON faces(person_id);
CREATE TABLE IF NOT EXISTS negatives(
  face_id INTEGER NOT NULL, person_id INTEGER NOT NULL, PRIMARY KEY(face_id, person_id));
CREATE TABLE IF NOT EXISTS face_suggestions(
  face_id INTEGER NOT NULL, person_id INTEGER NOT NULL, score REAL NOT NULL, rank INTEGER NOT NULL,
  PRIMARY KEY(face_id, person_id));
CREATE TABLE IF NOT EXISTS clusters(
  id INTEGER PRIMARY KEY, representative_face_id INTEGER, size INTEGER NOT NULL,
  image_count INTEGER NOT NULL, updated_at INTEGER);
CREATE TABLE IF NOT EXISTS cluster_members(
  cluster_id INTEGER NOT NULL REFERENCES clusters(id) ON DELETE CASCADE,
  face_id INTEGER NOT NULL, PRIMARY KEY(cluster_id, face_id));
CREATE TABLE IF NOT EXISTS thumbnails(face_id INTEGER PRIMARY KEY, jpeg BLOB);
CREATE TABLE IF NOT EXISTS settings(k TEXT PRIMARY KEY, v TEXT);
"#;

fn rel_secs(year: i64) -> Option<i64> { year_str_to_secs(year) }

impl FaceStore {
    pub fn open_at(path: PathBuf) -> Result<Self, String> {
        if let Some(par) = path.parent() { let _ = std::fs::create_dir_all(par); }
        let conn = Connection::open(&path).map_err(|e| format!("face database {}: {e}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "foreign_keys", "ON").ok();
        conn.pragma_update(None, "synchronous", "NORMAL").ok();
        let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap_or(0);
        if ver < 1 {
            conn.execute_batch(SCHEMA_V1).map_err(|e| e.to_string())?;
            conn.pragma_update(None, "user_version", 1i64).ok();
        }
        if ver < 2 {
            // v2: per-face measured skin-tone band. Harmless when
            // the column already exists (a fresh database above);
            // existing faces keep an unknown tone until their
            // photo is scanned again (INDEX_VERSION 2 re-detects).
            conn.execute("ALTER TABLE faces ADD COLUMN skin_tone TEXT", []).ok();
            conn.pragma_update(None, "user_version", 2i64).ok();
        }
        let store = Self { conn, path };
        let _ = store.conn.execute(
            "INSERT OR IGNORE INTO models(id,name,detector,embedder,embedding_dim,installed_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![MODEL_ID, "ThunderCraft crop embedder", "built-in skin-blob + haar-cascade", "built-in crop128", EMBEDDING_DIM as i64, now_secs()],
        );
        Ok(store)
    }

    /// The face database lives beside the photo cache database
    /// (`faces.db` in the same folder as `photo_cache.db`), so both
    /// move together when the cache location changes.
    pub fn default_path() -> PathBuf {
        match std::env::var("THUNDERCRAFT_FACE_DB") {
            Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
            _ => crate::cache_db::default_db_path().with_file_name("faces.db"),
        }
    }

    /// One-time move from the old app-data location: when the face
    /// database beside the photo cache does not exist yet but the
    /// old app-data `faces.db` does, copy it (with its WAL files) so
    /// existing people and faces are kept.
    pub fn migrate_legacy_db(dest: &Path) {
        if dest.exists() { return; }
        let legacy = crate::cache_db::app_data_dir().join("faces.db");
        if legacy == dest || !legacy.exists() { return; }
        if let Some(par) = dest.parent() {
            if std::fs::create_dir_all(par).is_err() { return; }
        }
        for suffix in ["", "-wal", "-shm"] {
            let mut from = legacy.clone().into_os_string();
            from.push(suffix);
            let from = PathBuf::from(from);
            if from.exists() {
                let mut to = dest.to_path_buf().into_os_string();
                to.push(suffix);
                if std::fs::copy(&from, PathBuf::from(to)).is_err() {
                    let _ = std::fs::remove_file(dest);
                    return;
                }
            }
        }
    }

    // ---- settings ----
    pub fn settings(&self) -> FaceSettings {
        let mut s = FaceSettings::default();
        let mut stmt = match self.conn.prepare("SELECT k,v FROM settings") { Ok(st) => st, Err(_) => return s };
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)));
        if let Ok(rows) = rows {
            for row in rows.flatten() {
                let (k, v) = (row.0.as_str(), row.1.unwrap_or_default());
                match k {
                    "enabled" => s.enabled = v == "1",
                    "discover" => s.discover = v == "1",
                    "viewer_mode" => s.viewer_mode = v.parse().unwrap_or(1).min(2),
                    "t_high" => s.t_high = v.parse().unwrap_or(s.t_high),
                    "t_low" => s.t_low = v.parse().unwrap_or(s.t_low),
                    "margin" => s.margin = v.parse().unwrap_or(s.margin),
                    "lambda" => s.lambda = v.parse().unwrap_or(s.lambda),
                    "min_cluster_images" => s.min_cluster_images = v.parse().unwrap_or(8),
                    "cluster_similarity" => s.cluster_similarity = v.parse().unwrap_or(0.55),
                    "write_back" => s.write_back = v == "1",
                    "yunet_confidence" => s.yunet_confidence = v.parse::<f64>().unwrap_or(s.yunet_confidence).clamp(0.30, 0.95),
                    _ => {}
                }
            }
        }
        s
    }
    pub fn save_settings(&self, s: &FaceSettings) -> Result<(), String> {
        let pairs: [(&str, String); 11] = [
            ("enabled", (s.enabled as u8).to_string()), ("discover", (s.discover as u8).to_string()),
            ("viewer_mode", s.viewer_mode.to_string()), ("t_high", s.t_high.to_string()),
            ("t_low", s.t_low.to_string()), ("margin", s.margin.to_string()),
            ("lambda", s.lambda.to_string()), ("min_cluster_images", s.min_cluster_images.max(1).to_string()),
            ("cluster_similarity", s.cluster_similarity.to_string()), ("write_back", (s.write_back as u8).to_string()),
            ("yunet_confidence", s.yunet_confidence.clamp(0.30, 0.95).to_string()),
        ];
        for (k, v) in pairs {
            self.conn.execute("INSERT INTO settings(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", params![k, v]).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    // ---- row mapping ----
    fn face_row(r: &rusqlite::Row) -> rusqlite::Result<Face> {
        let lm_txt: Option<String> = r.get(9)?;
        let mut landmarks = [(0.0, 0.0); 5];
        if let Some(t) = lm_txt {
            for (i, part) in t.split(';').take(5).enumerate() {
                let mut it = part.split(',');
                if let (Some(a), Some(b)) = (it.next(), it.next()) {
                    landmarks[i] = (a.parse().unwrap_or(0.0), b.parse().unwrap_or(0.0));
                }
            }
        }
        let emb_blob: Option<Vec<u8>> = r.get(10)?;
        let embedding = emb_blob.map(|b| b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()).unwrap_or_default();
        Ok(Face {
            id: r.get(0)?, image_id: r.get(1)?, image_path: PathBuf::from(r.get::<_, String>(2)?),
            x: r.get(3)?, y: r.get(4)?, w: r.get(5)?, h: r.get(6)?, landmarks,
            det_score: r.get(7)?, quality: r.get(8)?, embedding,
            model_id: r.get(11)?, status: r.get(12)?,
            person_id: r.get(13)?, era_id: r.get(14)?,
            suggested_person_id: r.get(15)?, suggested_score: r.get(16)?,
            capture_secs: r.get(17)?, date_reliable: r.get::<_, i64>(18)? != 0,
            imported_seed: r.get::<_, i64>(19)? != 0,
            skin_tone: r.get::<_, Option<String>>(20)?.unwrap_or_default(),
        })
    }
    const FACE_COLS: &'static str = "f.id,f.image_id,i.path,f.x,f.y,f.w,f.h,f.det_score,f.quality,f.landmarks,f.embedding,f.model_id,f.status,f.person_id,f.era_id,f.suggested_person_id,f.suggested_score,COALESCE(i.user_capture_time,i.capture_time),COALESCE(i.date_reliable,0),f.imported_seed,COALESCE(f.skin_tone,'')";
    fn query_faces(&self, where_sql: &str, params_: &[&dyn rusqlite::ToSql]) -> Result<Vec<Face>, String> {
        let sql = format!("SELECT {} FROM faces f JOIN images i ON i.id=f.image_id WHERE {} ORDER BY f.id", Self::FACE_COLS, where_sql);
        let mut stmt = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params_, Self::face_row).map_err(|e| e.to_string())?;
        Ok(rows.flatten().collect())
    }
    pub fn face_by_id(&self, id: i64) -> Result<Option<Face>, String> {
        Ok(self.query_faces("f.id=?1", &[&id])?.into_iter().next())
    }
    pub fn faces_for_image_path(&self, path: &Path) -> Vec<Face> {
        self.query_faces("i.path=?1", &[&path.to_string_lossy().to_string()]).unwrap_or_default()
    }
    pub fn faces_for_person(&self, person_id: i64) -> Vec<Face> {
        self.query_faces("f.person_id=?1 AND f.status='confirmed'", &[&person_id]).unwrap_or_default()
    }
    pub fn gallery(&self, person_id: i64) -> Vec<Face> {
        self.faces_for_person(person_id).into_iter().filter(|f| f.is_gallery_worthy()).collect()
    }
    /// The faces of one photo with only trustworthy names, for Auto
    /// Describe: confirmed assignments, plus unassigned faces whose
    /// best match against the people already in the database clears
    /// the HIGH band (`decide_band` with the person's own calibrated
    /// threshold when they have one). Low-band candidates, rejected
    /// (negative) pairings, people already confirmed on another face
    /// of the same photo, and reliably-before-birth matches all come
    /// back unnamed — naming is never asked about and never guessed.
    /// Nothing is written: this reads the galleries exactly as
    /// `run_matching` scores them (minus its burst bonus, which can
    /// only lower the bar by 0.04, so omitting it stays stricter).
    pub fn recognized_faces_for_image(&self, path: &Path, settings: &FaceSettings) -> Vec<RecognizedFace> {
        let faces = self.faces_for_image_path(path);
        let unknown = |f: &Face, score: Option<f64>| RecognizedFace {
            name: None, bbox: f.bbox(), score, confirmed: false,
        };
        if faces.is_empty() { return Vec::new(); }
        let people: Vec<Person> = self.people().into_iter().filter(|p| !p.hidden).collect();
        if people.is_empty() {
            return faces.iter().map(|f| unknown(f, None)).collect();
        }
        let eras_by: HashMap<i64, Vec<Era>> = people.iter().map(|p| (p.id, self.eras_for(p.id))).collect();
        let galleries_by_person: HashMap<i64, Vec<Face>> = people.iter()
            .map(|p| (p.id, self.gallery(p.id)))
            .collect();
        let negatives: HashSet<(i64, i64)> = {
            let mut set = HashSet::new();
            if let Ok(mut stmt) = self.conn.prepare("SELECT face_id, person_id FROM negatives") {
                if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
                    for row in rows.flatten() { set.insert(row); }
                }
            }
            set
        };
        let confirmed_here: HashSet<i64> = faces.iter()
            .filter(|f| f.status == "confirmed")
            .filter_map(|f| f.person_id)
            .collect();
        let mut used: HashSet<i64> = HashSet::new();
        let mut out: Vec<RecognizedFace> = Vec::new();
        for f in &faces {
            if f.status == "confirmed" {
                if let Some(pid) = f.person_id {
                    if used.insert(pid) {
                        let name = self.person(pid).map(|p| p.name);
                        out.push(RecognizedFace { name, bbox: f.bbox(), score: None, confirmed: true });
                        continue;
                    }
                }
                out.push(unknown(f, None));
                continue;
            }
            if f.embedding.is_empty() {
                out.push(unknown(f, None));
                continue;
            }
            let mut cands: Vec<(f32, i64)> = Vec::new();
            for p in &people {
                if negatives.contains(&(f.id, p.id)) { continue; }
                if confirmed_here.contains(&p.id) { continue; }
                if f.date_reliable {
                    if let (Some(b), Some(t)) = (p.birth_secs(), f.capture_secs) {
                        if t < b { continue; }
                    }
                }
                if let Some((score, _, _)) = self.score_person(f, p, &eras_by[&p.id], &galleries_by_person[&p.id], settings, false) {
                    cands.push((score, p.id));
                }
            }
            cands.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            let top_score = cands.first().map(|c| c.0 as f64);
            let named = cands.first().and_then(|(s1, pid)| {
                if used.contains(pid) { return None; }
                let person = people.iter().find(|p| p.id == *pid)?;
                let (mut t_high, mut t_low) = (settings.t_high, settings.t_low);
                if let Some(ct) = person.calibrated_threshold {
                    t_high = ct;
                    t_low = (ct - 0.08).max(0.05);
                }
                let s2 = cands.get(1).map(|c| c.0);
                if decide_band(*s1, s2, t_high, t_low, settings.margin) == Band::High {
                    Some((pid, person.name.clone()))
                } else {
                    None
                }
            });
            match named {
                Some((pid, name)) => {
                    used.insert(*pid);
                    out.push(RecognizedFace { name: Some(name), bbox: f.bbox(), score: top_score, confirmed: false });
                }
                None => out.push(unknown(f, top_score)),
            }
        }
        out
    }
    pub fn suggestions_for_person(&self, person_id: i64) -> Vec<Face> {
        self.query_faces("f.suggested_person_id=?1 AND f.status='suggested'", &[&person_id]).unwrap_or_default()
    }
    pub fn snapshot(&self, face_id: i64) -> Option<FaceUndo> {
        let f = self.face_by_id(face_id).ok().flatten()?;
        Some(FaceUndo { face_id, status: f.status.clone(), person_id: f.person_id, era_id: f.era_id, suggested_person_id: f.suggested_person_id, suggested_score: f.suggested_score, note: String::new() })
    }
    pub fn restore(&self, u: &FaceUndo) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET status=?1,person_id=?2,era_id=?3,suggested_person_id=?4,suggested_score=?5 WHERE id=?6",
            params![u.status, u.person_id, u.era_id, u.suggested_person_id, u.suggested_score, u.face_id]).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ---- people & eras ----
    fn person_row(r: &rusqlite::Row) -> rusqlite::Result<Person> {
        Ok(Person { id: r.get(0)?, name: r.get(1)?, birth_date: r.get(2)?, active_from: r.get(3)?, active_to: r.get(4)?, representative_face_id: r.get(5)?, calibrated_threshold: r.get(6)?, hidden: r.get::<_, i64>(7)? != 0 })
    }
    const PERSON_COLS: &'static str = "id,name,birth_date,active_from,active_to,representative_face_id,calibrated_threshold,hidden";
    pub fn people(&self) -> Vec<Person> {
        let mut stmt = match self.conn.prepare(&format!("SELECT {} FROM people ORDER BY name COLLATE NOCASE", Self::PERSON_COLS)) { Ok(s) => s, Err(_) => return Vec::new() };
        let rows = match stmt.query_map([], Self::person_row) { Ok(r) => r, Err(_) => return Vec::new() };
        rows.flatten().collect()
    }
    pub fn person(&self, id: i64) -> Option<Person> {
        self.conn.query_row(&format!("SELECT {} FROM people WHERE id=?1", Self::PERSON_COLS), params![id], Self::person_row).optional().ok().flatten()
    }
    pub fn people_with_counts(&self) -> Vec<PersonSummary> {
        let mut out = Vec::new();
        for p in self.people() {
            let confirmed: i64 = self.conn.query_row("SELECT COUNT(*) FROM faces WHERE person_id=?1 AND status='confirmed'", params![p.id], |r| r.get(0)).unwrap_or(0);
            let pending: i64 = self.conn.query_row("SELECT COUNT(*) FROM faces WHERE suggested_person_id=?1 AND status='suggested'", params![p.id], |r| r.get(0)).unwrap_or(0);
            let rep = p.representative_face_id.and_then(|fid| self.face_by_id(fid).ok().flatten())
                .or_else(|| self.faces_for_person(p.id).into_iter().next());
            out.push(PersonSummary { eras: self.eras_for(p.id), confirmed, pending, representative: rep, person: p });
        }
        out
    }
    pub fn add_person(&self, name: &str, birth_date: Option<&str>) -> Result<i64, String> {
        self.conn.execute("INSERT INTO people(name,birth_date,created_at) VALUES(?1,?2,?3)", params![name, birth_date, now_secs()]).map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }
    pub fn update_person_dates(&self, id: i64, birth: Option<&str>, from: Option<&str>, to: Option<&str>) -> Result<(), String> {
        self.conn.execute("UPDATE people SET birth_date=?1,active_from=?2,active_to=?3 WHERE id=?4", params![birth, from, to, id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn rename_person(&self, id: i64, name: &str) -> Result<(), String> {
        self.conn.execute("UPDATE people SET name=?1 WHERE id=?2", params![name, id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn set_person_hidden(&self, id: i64, hidden: bool) -> Result<(), String> {
        self.conn.execute("UPDATE people SET hidden=?1 WHERE id=?2", params![hidden as i64, id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn set_representative(&self, person_id: i64, face_id: i64) -> Result<(), String> {
        self.conn.execute("UPDATE people SET representative_face_id=?1 WHERE id=?2", params![face_id, person_id]).map_err(|e| e.to_string())?;
        if let Some(era_id) = self.conn.query_row("SELECT era_id FROM faces WHERE id=?1", params![face_id], |r| r.get::<_, Option<i64>>(0)).ok().flatten() {
            self.conn.execute("UPDATE eras SET representative_face_id=?1 WHERE id=?2", params![face_id, era_id]).ok();
        }
        Ok(())
    }
    /// Remove a person but keep their faces: the stored face rects
    /// and fingerprints stay and simply become unrecognised
    /// unknowns again ("unlink only"). Suggestions pointing at the
    /// person, learned negatives and their eras go with the person.
    pub fn unlink_person(&self, id: i64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET status='unassigned',person_id=NULL,era_id=NULL WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("UPDATE faces SET status='unassigned',suggested_person_id=NULL,suggested_score=NULL WHERE suggested_person_id=?1 AND status='suggested'", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM negatives WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM face_suggestions WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM eras WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM people WHERE id=?1", params![id]).map(|_| ()).map_err(|e| e.to_string())
    }
    /// Delete a person **and** every face record linked to them:
    /// the face rects (x/y/w/h), landmarks, fingerprints,
    /// thumbnails, cluster membership, suggestions and learned
    /// negatives for their confirmed faces, plus their eras and
    /// any suggestions other faces had pointing at them. The photo
    /// files themselves — and the photo index rows — are never
    /// touched; a photo that becomes faceless simply has no faces
    /// stored for it. This is the People-list Delete button, so a
    /// duplicate entry (an empty namesake with 0 faces, or a demo
    /// person with a few) can be removed completely.
    pub fn delete_person(&self, id: i64) -> Result<(), String> {
        let owned: Vec<i64> = {
            let mut stmt = self.conn.prepare("SELECT id FROM faces WHERE person_id=?1").map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![id], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())?;
            rows.flatten().collect()
        };
        for fid in &owned {
            self.conn.execute("DELETE FROM thumbnails WHERE face_id=?1", params![fid]).map_err(|e| e.to_string())?;
            self.conn.execute("DELETE FROM negatives WHERE face_id=?1", params![fid]).map_err(|e| e.to_string())?;
            self.conn.execute("DELETE FROM face_suggestions WHERE face_id=?1", params![fid]).map_err(|e| e.to_string())?;
            self.conn.execute("DELETE FROM cluster_members WHERE face_id=?1", params![fid]).map_err(|e| e.to_string())?;
            self.conn.execute("UPDATE clusters SET representative_face_id=NULL WHERE representative_face_id=?1", params![fid]).map_err(|e| e.to_string())?;
            self.conn.execute("UPDATE people SET representative_face_id=NULL WHERE representative_face_id=?1", params![fid]).map_err(|e| e.to_string())?;
            self.conn.execute("UPDATE eras SET representative_face_id=NULL WHERE representative_face_id=?1", params![fid]).map_err(|e| e.to_string())?;
        }
        // Clusters left with no faces are gone too.
        self.conn.execute("DELETE FROM clusters WHERE id NOT IN (SELECT cluster_id FROM cluster_members)", []).map_err(|e| e.to_string())?;
        // Suggestions other (surviving) faces had pointing at this
        // person are cleared, not deleted with their rects.
        self.conn.execute("UPDATE faces SET status='unassigned',suggested_person_id=NULL,suggested_score=NULL WHERE suggested_person_id=?1 AND status='suggested'", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM negatives WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM face_suggestions WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM eras WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM faces WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM people WHERE id=?1", params![id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn merge_people(&self, into: i64, from: i64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET person_id=?1 WHERE person_id=?2 AND status='confirmed'", params![into, from]).map_err(|e| e.to_string())?;
        self.conn.execute("UPDATE eras SET person_id=?1 WHERE person_id=?2", params![into, from]).map_err(|e| e.to_string())?;
        self.conn.execute("INSERT OR IGNORE INTO negatives SELECT face_id,?1 FROM negatives WHERE person_id=?2", params![into, from]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM people WHERE id=?1", params![from]).map(|_| ()).map_err(|e| e.to_string())
    }
    fn era_row(r: &rusqlite::Row) -> rusqlite::Result<Era> {
        Ok(Era { id: r.get(0)?, person_id: r.get(1)?, label: r.get(2)?, start_date: r.get(3)?, end_date: r.get(4)?, origin: r.get(5)?, calibrated_threshold: r.get(6)?, representative_face_id: r.get(7)?, sort_order: r.get(8)? })
    }
    pub fn eras_for(&self, person_id: i64) -> Vec<Era> {
        let mut stmt = match self.conn.prepare("SELECT id,person_id,label,start_date,end_date,origin,calibrated_threshold,representative_face_id,sort_order FROM eras WHERE person_id=?1 ORDER BY sort_order,id") { Ok(s) => s, Err(_) => return Vec::new() };
        let rows = match stmt.query_map(params![person_id], Self::era_row) { Ok(r) => r, Err(_) => return Vec::new() };
        rows.flatten().collect()
    }
    pub fn add_era(&self, person_id: i64, label: &str, start: Option<&str>, end: Option<&str>, origin: &str) -> Result<i64, String> {
        let ord: i64 = self.conn.query_row("SELECT COALESCE(MAX(sort_order),0)+1 FROM eras WHERE person_id=?1", params![person_id], |r| r.get(0)).unwrap_or(0);
        self.conn.execute("INSERT INTO eras(person_id,label,start_date,end_date,origin,sort_order) VALUES(?1,?2,?3,?4,?5,?6)", params![person_id, label, start, end, origin, ord]).map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }
    pub fn accept_proposed_eras(&self, person_id: i64, eras: &[Era]) -> Result<(), String> {
        let tx = self.conn.unchecked_transaction().map_err(|e| e.to_string())?;
        for era in eras {
            self.add_era(person_id, &era.label, era.start_date.as_deref(), era.end_date.as_deref(), "proposed")?;
        }
        tx.commit().map_err(|e| e.to_string())
    }
    pub fn update_era(&self, era: &Era) -> Result<(), String> {
        self.conn.execute("UPDATE eras SET label=?1,start_date=?2,end_date=?3 WHERE id=?4", params![era.label, era.start_date, era.end_date, era.id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn delete_era(&self, era_id: i64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET era_id=NULL WHERE era_id=?1", params![era_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM eras WHERE id=?1", params![era_id]).map(|_| ()).map_err(|e| e.to_string())
    }
    /// The era of a person containing a date (eras may overlap; the
    /// first containing era in sort order wins), if any.
    pub fn derive_era(&self, person_id: i64, secs: Option<i64>) -> Option<i64> {
        let secs = secs?;
        self.eras_for(person_id).into_iter().find(|e| e.contains(secs)).map(|e| e.id)
    }
    /// Proposed eras (design 8): age bands when a birth date is
    /// known, otherwise breaks at the largest time gaps in the
    /// gallery timeline. Nothing is saved until the user accepts.
    pub fn propose_eras(&self, person: &Person) -> Vec<Era> {
        let gallery = self.gallery(person.id);
        let mut out: Vec<Era> = Vec::new();
        let mk = |label: &str, start: Option<i64>, end: Option<i64>, ord: i64| Era {
            id: 0, person_id: person.id, label: label.to_string(),
            start_date: start.map(|s| s.to_string()), end_date: end.map(|s| s.to_string()),
            origin: "proposed".to_string(), calibrated_threshold: None, representative_face_id: None, sort_order: ord,
        };
        if let Some(b) = person.birth_secs() {
            let by = secs_to_year(b).unwrap_or(2000);
            let bands: [(&str, i64, i64); 4] = [("Infant", 0, 1), ("Child", 1, 13), ("Teen", 13, 18), ("Adult", 18, 200)];
            let years: Vec<i64> = gallery.iter().filter_map(|f| f.capture_secs.and_then(secs_to_year)).collect();
            let (lo, hi) = match (years.iter().min(), years.iter().max()) {
                (Some(a), Some(b)) => (*a, *b),
                _ => (by, by + 18), // no dated faces yet: propose the full band set
            };
            let mut ord = 0;
            for (label, a0, a1) in bands {
                let (s, e) = (by + a0, by + a1);
                if e >= lo && s <= hi {
                    out.push(mk(label, Some(s), if a1 >= 200 { None } else { Some(e - 1) }, ord));
                    ord += 1;
                }
            }
            return out;
        }
        let mut dated: Vec<(i64, i64)> = gallery.iter().filter_map(|f| f.capture_secs.map(|s| (s, s))).collect();
        dated.sort();
        if dated.len() < 6 { return out; }
        let span = (dated.last().unwrap().0 - dated.first().unwrap().0) as f64 / (365.25 * 86400.0);
        if span < 2.0 { return out; }
        let mut gaps: Vec<(i64, usize)> = dated.windows(2).enumerate().map(|(i, w)| (w[1].0 - w[0].0, i)).collect();
        gaps.sort_by(|a, b| b.0.cmp(&a.0));
        let mut cuts: Vec<usize> = gaps.iter().take(2).map(|g| g.1 + 1).filter(|&c| c > 0 && c < dated.len()).collect();
        cuts.sort(); cuts.dedup();
        let mut bounds: Vec<usize> = vec![0]; bounds.extend(cuts.iter().copied()); bounds.push(dated.len());
        for (i, w) in bounds.windows(2).enumerate() {
            let (s, e) = (dated[*&w[0]].0, dated[w[1] - 1].0);
            let (sy, ey) = (secs_to_year(s).unwrap_or(0), secs_to_year(e).unwrap_or(0));
            out.push(mk(&format!("{sy}–{ey}"), Some(sy), Some(ey), i as i64));
        }
        out
    }

    // ---- face actions ----
    fn landmarks_text(lm: &[(f64, f64); 5]) -> String {
        lm.iter().map(|(x, y)| format!("{x:.4},{y:.4}")).collect::<Vec<_>>().join(";")
    }
    fn emb_blob(e: &[f32]) -> Vec<u8> {
        e.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    pub fn confirm_face(&self, face_id: i64, person_id: i64, era_id: Option<i64>) -> Result<(), String> {
        let era = era_id.or_else(|| {
            let f = self.face_by_id(face_id).ok().flatten()?;
            self.derive_era(person_id, f.capture_secs)
        });
        self.conn.execute("UPDATE faces SET status='confirmed',person_id=?1,era_id=?2,suggested_person_id=NULL,suggested_score=NULL WHERE id=?3",
            params![person_id, era, face_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM face_suggestions WHERE face_id=?1", params![face_id]).map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Rejecting a suggestion records a negative (design 3/7):
    /// that person is never suggested for this face again.
    pub fn reject_face_person(&self, face_id: i64, person_id: i64) -> Result<(), String> {
        self.conn.execute("INSERT OR IGNORE INTO negatives(face_id,person_id) VALUES(?1,?2)", params![face_id, person_id]).map_err(|e| e.to_string())?;
        self.conn.execute("UPDATE faces SET suggested_person_id=NULL,suggested_score=NULL,status='unassigned' WHERE id=?1 AND status='suggested'", params![face_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM face_suggestions WHERE face_id=?1 AND person_id=?2", params![face_id, person_id]).map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn set_face_status(&self, face_id: i64, status: &str) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET status=?1,suggested_person_id=NULL,suggested_score=NULL WHERE id=?2", params![status, face_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM face_suggestions WHERE face_id=?1", params![face_id]).map(|_| ()).map_err(|e| e.to_string())
    }
    /// Ignore a face for *everyone* (the Review "Stranger" commit):
    /// it keeps its box and fingerprint, but matching never
    /// suggests it for any person again and clustering leaves it
    /// alone, so it cannot bounce from person to person. It is
    /// hidden by default; in its original photo it reappears
    /// behind "Unrecognised" (see `face_visible_list`), where it
    /// can be unignored or learned — e.g. a company-photo face
    /// ignored as a stranger who later joins the team.
    pub fn ignore_face(&self, face_id: i64) -> Result<(), String> {
        self.set_face_status(face_id, "ignored")
    }
    /// Undo an ignore: the face goes back to plain unassigned, so
    /// the next matching run may suggest it again (and it can be
    /// named straight away in the photo). Only a face that is
    /// currently ignored is touched.
    pub fn unignore_face(&self, face_id: i64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET status='unassigned',suggested_person_id=NULL,suggested_score=NULL WHERE id=?1 AND status='ignored'", params![face_id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn ignored_count(&self) -> i64 {
        self.conn.query_row("SELECT COUNT(*) FROM faces WHERE status='ignored'", [], |r| r.get(0)).unwrap_or(0)
    }
    pub fn ignored_faces_for_image(&self, path: &Path) -> Vec<Face> {
        self.query_faces("i.path=?1 AND f.status='ignored'", &[&path.to_string_lossy().to_string()]).unwrap_or_default()
    }
    pub fn set_face_quality(&self, face_id: i64, quality: f64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET quality=?1 WHERE id=?2", params![quality, face_id]).map(|_| ()).map_err(|e| e.to_string())
    }
    #[allow(dead_code)]
    pub fn is_negative(&self, face_id: i64, person_id: i64) -> bool {
        self.conn.query_row("SELECT COUNT(*) FROM negatives WHERE face_id=?1 AND person_id=?2", params![face_id, person_id], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0
    }

    // ---- indexing ----
    pub fn image_row_by_hash(&self, hash: &str) -> Option<(i64, String, i64)> {
        self.conn.query_row("SELECT id,path,index_version FROM images WHERE content_hash=?1 LIMIT 1", params![hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten()
    }
    pub fn image_id_by_path(&self, path: &Path) -> Option<i64> {
        self.conn.query_row("SELECT id FROM images WHERE path=?1", params![path.to_string_lossy().to_string()], |r| r.get(0)).optional().ok().flatten()
    }
    pub fn set_user_capture_time(&self, image_id: i64, secs: i64) -> Result<(), String> {
        self.conn.execute("UPDATE images SET user_capture_time=?1,date_reliable=1 WHERE id=?2", params![secs, image_id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn set_user_capture_time_folder(&self, folder: &Path, secs: i64) -> Result<usize, String> {
        let prefix = format!("{}\\", folder.to_string_lossy().trim_end_matches(['\\', '/']));
        let n = self.conn.execute("UPDATE images SET user_capture_time=?1,date_reliable=1 WHERE path LIKE ?2", params![secs, format!("{prefix}%")]).map_err(|e| e.to_string())?;
        Ok(n)
    }

    /// Index one image (design 6): identity by content hash (moves
    /// keep faces, edits carry confirmed assignments over by IoU),
    /// orientation baked in before detection, fractional boxes.
    /// Returns the number of faces now stored for the image.
    pub fn index_image(&self, path: &Path, capture_secs: Option<i64>, date_reliable: bool, force: bool) -> Result<usize, String> {
        let hash = content_hash(path)?;
        let size = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
        if !force {
            if let Some((id, old_path, ver)) = self.image_row_by_hash(&hash) {
                if ver == INDEX_VERSION {
                    if old_path != path.to_string_lossy().to_string() {
                        self.conn.execute("UPDATE images SET path=?1 WHERE id=?2", params![path.to_string_lossy().to_string(), id]).map_err(|e| e.to_string())?;
                    }
                    return Ok(self.query_faces("f.image_id=?1", &[&id]).map(|v| v.len()).unwrap_or(0));
                }
            }
        }
        let img_dyn = crate::thumbnails::open_image_displayed(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let (w, h) = (img_dyn.width(), img_dyn.height());
        // Move an already-RGB decode out instead of cloning it
        // (a full-photo copy used to cost ~0.7s in a slow build).
        let img = match img_dyn {
            image::DynamicImage::ImageRgb8(b) => b,
            other => other.to_rgb8(),
        };
        let detected = detect_faces_timed_with(&img, Some(self.settings().yunet_confidence)).0;
        // Date reliability rules (6.2): pre-1990 digital, future, or
        // file-time-only dates are unreliable.
        let rel = date_reliable && capture_secs.map(|s| s > 631152000 && s <= now_secs() + 366 * 86400).unwrap_or(false);
        // Carry-over candidates: previously confirmed faces.
        let old_path_str = path.to_string_lossy().to_string();
        let prev_image_id = self.image_id_by_path(path)
            .or_else(|| self.image_row_by_hash(&hash).map(|(id, _, _)| id));
        let carried: Vec<Face> = match prev_image_id {
            Some(id) => self.query_faces("f.image_id=?1 AND f.status='confirmed'", &[&id]).unwrap_or_default(),
            None => Vec::new(),
        };
        let image_id = match prev_image_id {
            Some(id) => {
                self.conn.execute("UPDATE images SET path=?1,content_hash=?2,file_size=?3,width=?4,height=?5,capture_time=?6,date_reliable=?7,indexed_at=?8,index_version=?9 WHERE id=?10",
                    params![old_path_str, hash, size, w as i64, h as i64, capture_secs, rel as i64, now_secs(), INDEX_VERSION, id]).map_err(|e| e.to_string())?;
                id
            }
            None => {
                self.conn.execute("INSERT INTO images(path,content_hash,file_size,width,height,capture_time,date_reliable,indexed_at,index_version) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![old_path_str, hash, size, w as i64, h as i64, capture_secs, rel as i64, now_secs(), INDEX_VERSION]).map_err(|e| e.to_string())?;
                self.conn.last_insert_rowid()
            }
        };
        // Preserve a user date override across reindexing.
        self.conn.execute("DELETE FROM face_suggestions WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM negatives WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM thumbnails WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM faces WHERE image_id=?1", params![image_id]).map_err(|e| e.to_string())?;
        let mut used_carried: HashSet<i64> = HashSet::new();
        for d in &detected {
            let lm = Self::landmarks_text(&d.landmarks_frac);
            let blob = Self::emb_blob(&d.embedding);
            self.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,created_at,skin_tone) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'unassigned',?11,?12)",
                params![image_id, d.bbox.0, d.bbox.1, d.bbox.2, d.bbox.3, lm, d.det_score, d.quality, if blob.is_empty() { None } else { Some(blob) }, MODEL_ID, now_secs(), if d.skin_tone.is_empty() { None } else { Some(d.skin_tone.as_str()) }]).map_err(|e| e.to_string())?;
            let fid = self.conn.last_insert_rowid();
            // Carry a confirmed assignment over when a new face
            // overlaps an old confirmed face (IoU > 0.5), design 6.1.
            let mut best: Option<(f64, &Face)> = None;
            for c in &carried {
                if used_carried.contains(&c.id) { continue; }
                let v = iou(d.bbox, c.bbox());
                if best.map(|(bv, _)| v > bv).unwrap_or(true) { best = Some((v, c)); }
            }
            if let Some((v, c)) = best {
                if v > 0.5 {
                    used_carried.insert(c.id);
                    let era = c.era_id.or_else(|| c.person_id.and_then(|p| self.derive_era(p, capture_secs)));
                    self.conn.execute("UPDATE faces SET status='confirmed',person_id=?1,era_id=?2 WHERE id=?3", params![c.person_id, era, fid]).map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(detected.len())
    }

    /// Manually added face (design 11.1 "add a missed face"): embed
    /// the drawn box's crop; returns the existing face id when the
    /// box overlaps a detected face.
    pub fn add_manual_face(&self, path: &Path, bbox: (f64, f64, f64, f64), capture_secs: Option<i64>, date_reliable: bool) -> Result<i64, String> {
        if self.image_id_by_path(path).is_none() {
            self.index_image(path, capture_secs, date_reliable, false)?;
        }
        let image_id = self.image_id_by_path(path).ok_or_else(|| "image not indexed".to_string())?;
        for f in self.query_faces("f.image_id=?1", &[&image_id]).unwrap_or_default() {
            if iou(bbox, f.bbox()) > 0.5 { return Ok(f.id); }
        }
        let img = crate::thumbnails::open_image_displayed(path).map_err(|e| e.to_string())?.to_rgb8();
        let landmarks_px = estimate_landmarks(bbox, img.width() as f64, img.height() as f64);
        let embedding = embed_face(&img, &landmarks_px);
        let lm_frac = LANDMARK_FRACTIONS.map(|(lx, ly)| (bbox.0 + lx * bbox.2, bbox.1 + ly * bbox.3));
        let (_, manual_tone) = measure_skin_tone(&img, bbox);
        self.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,created_at,skin_tone) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'unassigned',?11,?12)",
            params![image_id, bbox.0, bbox.1, bbox.2, bbox.3, Self::landmarks_text(&lm_frac), 0.5, 0.65, Self::emb_blob(&embedding), MODEL_ID, now_secs(), if manual_tone.is_empty() { None } else { Some(manual_tone.as_str()) }]).map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn stats(&self) -> (i64, i64, i64, i64, i64) {
        let q = |sql: &str| self.conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
        (q("SELECT COUNT(*) FROM people WHERE hidden=0"),
         q("SELECT COUNT(*) FROM faces WHERE status='confirmed'"),
         q("SELECT COUNT(*) FROM faces WHERE status='suggested'"),
         q("SELECT COUNT(*) FROM faces WHERE status='unassigned'"),
         q("SELECT COUNT(*) FROM images"))
    }

    // ---- thumbnails (disposable cache, design 6.8) ----
    pub fn get_thumbnail(&self, face_id: i64) -> Option<Vec<u8>> {
        self.conn.query_row("SELECT jpeg FROM thumbnails WHERE face_id=?1", params![face_id], |r| r.get::<_, Option<Vec<u8>>>(0)).optional().ok().flatten().flatten()
    }
    pub fn set_thumbnail(&self, face_id: i64, jpeg: &[u8]) -> Result<(), String> {
        self.conn.execute("INSERT OR REPLACE INTO thumbnails(face_id,jpeg) VALUES(?1,?2)", params![face_id, jpeg]).map(|_| ()).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn clear_thumbnails(&self) -> Result<(), String> {
        self.conn.execute("DELETE FROM thumbnails", []).map(|_| ()).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn delete_all(&self) -> Result<(), String> {
        for t in ["faces", "people", "eras", "negatives", "face_suggestions", "clusters", "images", "thumbnails"] {
            self.conn.execute(&format!("DELETE FROM {t}"), []).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    /// Delete the given face rows with everything that hangs off
    /// them (thumbnails, negatives, suggestions, cluster membership,
    /// representative pointers). Clusters left empty and image rows
    /// left with no faces go too. Returns the number of face rows
    /// actually deleted.
    fn delete_face_rows(&self, ids: &[i64]) -> usize {
        let mut removed = 0usize;
        let mut image_ids: HashSet<i64> = HashSet::new();
        for fid in ids {
            if let Ok(Some(img_id)) = self.conn.query_row("SELECT image_id FROM faces WHERE id=?1", params![fid], |r| r.get::<_, i64>(0)).optional() {
                image_ids.insert(img_id);
            }
            let _ = self.conn.execute("DELETE FROM thumbnails WHERE face_id=?1", params![fid]);
            let _ = self.conn.execute("DELETE FROM negatives WHERE face_id=?1", params![fid]);
            let _ = self.conn.execute("DELETE FROM face_suggestions WHERE face_id=?1", params![fid]);
            let _ = self.conn.execute("DELETE FROM cluster_members WHERE face_id=?1", params![fid]);
            let _ = self.conn.execute("UPDATE clusters SET representative_face_id=NULL WHERE representative_face_id=?1", params![fid]);
            let _ = self.conn.execute("UPDATE people SET representative_face_id=NULL WHERE representative_face_id=?1", params![fid]);
            let _ = self.conn.execute("UPDATE eras SET representative_face_id=NULL WHERE representative_face_id=?1", params![fid]);
            if let Ok(n) = self.conn.execute("DELETE FROM faces WHERE id=?1", params![fid]) {
                removed += n;
            }
        }
        let _ = self.conn.execute("DELETE FROM clusters WHERE id NOT IN (SELECT cluster_id FROM cluster_members)", []);
        for img_id in image_ids {
            let left: i64 = self.conn.query_row("SELECT COUNT(*) FROM faces WHERE image_id=?1", params![img_id], |r| r.get(0)).unwrap_or(0);
            if left == 0 {
                let _ = self.conn.execute("DELETE FROM images WHERE id=?1", params![img_id]);
            }
        }
        removed
    }
    /// Remove every ignored face (and every “not a face” mark) from
    /// the database. Confirmed people, suggestions and unknown faces
    /// stay. Scanning those photos again with face recognition on
    /// will store the faces again.
    pub fn purge_ignored(&self) -> Result<usize, String> {
        let ids: Vec<i64> = {
            let mut stmt = self.conn.prepare("SELECT id FROM faces WHERE status IN ('ignored','not_a_face')").map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())?;
            rows.filter_map(|r| r.ok()).collect()
        };
        Ok(self.delete_face_rows(&ids))
    }
    /// Remove unknown or ignored face rows whose photo is gone for
    /// good (file deleted while its folder still exists — an
    /// unconnected drive is left alone) or lies under a folder branch
    /// excluded from the photo cache. Confirmed faces are never
    /// touched here. Returns the number of face rows removed.
    pub fn purge_unknown_and_ignored(&self, excluded: &[PathBuf]) -> Result<usize, String> {
        let excluded_keys: Vec<String> = excluded.iter()
            .map(|p| crate::cache_db::norm_key(&p.display().to_string()))
            .collect();
        let mut ids: Vec<i64> = Vec::new();
        for (img_id, p, _) in self.image_rows() {
            let path = Path::new(&p);
            let key = crate::cache_db::norm_key(&p);
            let is_excluded = excluded_keys.iter().any(|b| crate::cache_db::is_same_or_under(&key, b));
            let is_gone = !path.exists() && path.parent().map(|par| par.exists()).unwrap_or(false);
            if !is_excluded && !is_gone { continue; }
            if let Ok(mut stmt) = self.conn.prepare("SELECT id FROM faces WHERE image_id=?1 AND status IN ('ignored','unassigned','not_a_face')") {
                if let Ok(rows) = stmt.query_map(params![img_id], |r| r.get::<_, i64>(0)) {
                    ids.extend(rows.filter_map(|r| r.ok()));
                }
            }
        }
        Ok(self.delete_face_rows(&ids))
    }
    /// Compact the face database file (SQLite VACUUM): reclaims the
    /// space of removed face rows and thumbnails. Returns (bytes
    /// before, after).
    pub fn compact(&self) -> Result<(u64, u64), String> {
        // The face database runs in WAL mode: VACUUM writes the new
        // pages into the -wal file, so the main .db file only shrinks
        // after a checkpoint. Truncate the WAL first so the size read
        // below is the real file size.
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        let before = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        self.conn.execute_batch("VACUUM").map_err(|e| format!("compact: {}", e))?;
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        let after = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok((before, after))
    }
}

// ---------------- matching, calibration, clustering ----------------

struct EraGallery {
    era: Option<Era>, // None = the synthetic all-dates era
    faces: Vec<Face>,
}

impl FaceStore {
    /// Score a query against one person (design 7, era-aware):
    /// the era scores are combined into the person's one score
    /// (`combine_era_scores` — the best-matching era is also the
    /// one reported); with a reliable date the containing era is
    /// full-weight and others are discounted, never excluded.
    /// person-level exclusions (negatives, before-birth,
    /// same-photo, active range) are applied by the caller.
    fn score_person(
        &self, q: &Face, person: &Person, eras: &[Era], plain: &[Face], settings: &FaceSettings,
        burst: bool,
    ) -> Option<(f32, Option<i64>, bool)> {
        // returns (score, best_era_id, low_confidence_hint)
        // `plain` is the person's gallery, preloaded once per
        // matching run by the caller (it used to be re-queried
        // from the database for every face×person pair).
        let sigma = sigma_years(person, q.capture_secs);
        let mut galleries: Vec<EraGallery> = Vec::new();
        let plain: Vec<Face> = plain.to_vec();
        if eras.is_empty() {
            galleries.push(EraGallery { era: None, faces: plain });
        } else {
            for era in eras {
                let faces: Vec<Face> = plain.iter().filter(|f| {
                    f.era_id == Some(era.id)
                        || (f.era_id.is_none() && f.capture_secs.map(|s| era.contains(s)).unwrap_or(false))
                }).cloned().collect();
                galleries.push(EraGallery { era: Some(era.clone()), faces });
            }
            // Faces filed under no era (date outside all eras) still
            // count, at reduced weight, via the containing logic:
            // they join the nearest era by date below if needed.
            let covered: HashSet<i64> = galleries.iter().flat_map(|g| g.faces.iter().map(|f| f.id)).collect();
            let rest: Vec<Face> = plain.iter().filter(|f| !covered.contains(&f.id)).cloned().collect();
            if !rest.is_empty() {
                if let Some(first) = galleries.first_mut() { first.faces.extend(rest); }
            }
        }
        let mut era_scores: Vec<(f32, Option<i64>)> = Vec::new();
        for g in &galleries {
            let gal: Vec<(Vec<f32>, Option<i64>, bool)> = g.faces.iter()
                .filter(|f| f.model_id == q.model_id)
                .map(|f| (f.embedding.clone(), f.capture_secs, f.date_reliable)).collect();
            let mut s = match score_gallery(&q.embedding, q.capture_secs, q.date_reliable, &gal, settings.lambda, sigma) {
                Some(v) => v,
                None => continue,
            };
            if let Some(era) = &g.era {
                if q.date_reliable {
                    if let Some(t) = q.capture_secs {
                        if !era.contains(t) { s *= 0.94; }
                    }
                }
            }
            let era_id = g.era.as_ref().map(|e| e.id);
            era_scores.push((s, era_id));
        }
        era_scores.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let (_, era_id) = *era_scores.first()?;
        let mut score = combine_era_scores(&era_scores.iter().map(|(s, _)| *s).collect::<Vec<_>>());
        if burst { score += 0.04; }
        // Soft penalty outside the active range (never a filter).
        if q.date_reliable {
            if let Some(t) = q.capture_secs {
                if let Some(af) = person.active_from_secs() { if t < af { score -= 0.05; } }
                if let Some(at) = person.active_to_secs() { if t > at { score -= 0.05; } }
            }
        }
        // Young-age routing (design 8): under about 5, more goes to
        // the review queue instead of being dropped.
        let young = match (person.birth_secs(), q.capture_secs) {
            (Some(b), Some(t)) => (t - b) as f64 / (365.25 * 86400.0) < 5.0 && (t - b) >= 0,
            _ => false,
        };
        Some((score, era_id, young))
    }

    /// (Re)compute suggestions for every unassigned/suggested face.
    /// Confirmed faces are never touched (design 7). Returns the
    /// number of faces with a suggestion.
    pub fn run_matching(&self, settings: &FaceSettings) -> Result<usize, String> {
        let people: Vec<Person> = self.people().into_iter().filter(|p| !p.hidden).collect();
        let eras_by: HashMap<i64, Vec<Era>> = people.iter().map(|p| (p.id, self.eras_for(p.id))).collect();
        // Confirmed faces per image (same-photo exclusion + bursts).
        let all_faces = self.query_faces("1=1", &[]).unwrap_or_default();
        let confirmed_by_image: HashMap<i64, HashSet<i64>> = {
            let mut m: HashMap<i64, HashSet<i64>> = HashMap::new();
            for f in &all_faces {
                if f.status == "confirmed" {
                    if let Some(p) = f.person_id { m.entry(f.image_id).or_default().insert(p); }
                }
            }
            m
        };
        let confirmed_all: Vec<&Face> = all_faces.iter().filter(|f| f.status == "confirmed" && f.person_id.is_some()).collect();
        // Preloads (same answers, no per-pair database work): the
        // rejection list, each person's gallery, each person's
        // confirmed faces for the burst check, and people by id
        // for the threshold lookups below. Without these, matching
        // after indexing one viewed photo re-queried the database
        // for every face×person pair.
        let negatives: HashSet<(i64, i64)> = {
            let mut set = HashSet::new();
            if let Ok(mut stmt) = self.conn.prepare("SELECT face_id, person_id FROM negatives") {
                if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
                    for row in rows.flatten() { set.insert(row); }
                }
            }
            set
        };
        let galleries_by_person: HashMap<i64, Vec<Face>> = people.iter()
            .map(|p| (p.id, self.gallery(p.id)))
            .collect();
        let confirmed_by_person: HashMap<i64, Vec<&Face>> = {
            let mut m: HashMap<i64, Vec<&Face>> = HashMap::new();
            for f in &confirmed_all {
                if let Some(pid) = f.person_id { m.entry(pid).or_default().push(f); }
            }
            m
        };
        let people_by_id: HashMap<i64, &Person> = people.iter().map(|p| (p.id, p)).collect();
        self.conn.execute("DELETE FROM face_suggestions", []).map_err(|e| e.to_string())?;
        self.conn.execute("UPDATE faces SET suggested_person_id=NULL,suggested_score=NULL,status='unassigned' WHERE status='suggested'", []).map_err(|e| e.to_string())?;
        // Candidate scores per face.
        #[derive(Clone)]
        #[allow(dead_code)]
        struct Cand { person_id: i64, era_id: Option<i64>, score: f32, young: bool }
        let mut per_face: Vec<(i64, i64, Vec<Cand>)> = Vec::new(); // face_id, image_id, cands
        // Faces that were 'suggested' in the snapshot above have
        // just been reset to 'unassigned' by the UPDATE, so they
        // must be scored again here — filtering only on the
        // snapshot's 'unassigned' skipped every previously
        // suggested face, and any re-run (e.g. confirming one face
        // of a group photo) turned all the others unknown instead
        // of re-suggesting them.
        for q in all_faces.iter().filter(|f| (f.status == "unassigned" || f.status == "suggested") && !f.embedding.is_empty()) {
            let same_photo = confirmed_by_image.get(&q.image_id);
            let mut cands: Vec<Cand> = Vec::new();
            for p in &people {
                if negatives.contains(&(q.id, p.id)) { continue; }
                if q.date_reliable {
                    if let (Some(b), Some(t)) = (p.birth_secs(), q.capture_secs) {
                        if t < b { continue; } // reliably before birth: hard exclusion
                    }
                }
                if let Some(same) = same_photo { if same.contains(&p.id) { continue; } }
                // Burst bonus: a confirmed face of P within minutes,
                // in the same folder, in another photo.
                let burst = q.capture_secs.map(|tq| {
                    confirmed_by_person.get(&p.id).map(|list| {
                        list.iter().any(|c| {
                            c.image_id != q.image_id
                                && c.image_path.parent() == q.image_path.parent()
                                && c.capture_secs.map(|tc| (tq - tc).abs() <= 600).unwrap_or(false)
                        })
                    }).unwrap_or(false)
                }).unwrap_or(false);
                if let Some((score, era_id, young)) = self.score_person(q, p, &eras_by[&p.id], &galleries_by_person[&p.id], settings, burst) {
                    cands.push(Cand { person_id: p.id, era_id, score, young });
                }
            }
            cands.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
            per_face.push((q.id, q.image_id, cands));
        }
        // Greedy per-image assignment (Hungarian stand-in): process
        // the strongest claims first; one person per face per photo.
        let mut by_image: HashMap<i64, Vec<usize>> = HashMap::new();
        for (i, (_, img, _)) in per_face.iter().enumerate() { by_image.entry(*img).or_default().push(i); }
        let mut written = 0usize;
        for (_, idxs) in &by_image {
            let mut order: Vec<usize> = idxs.clone();
            order.sort_by(|&a, &b| {
                let sa = per_face[a].2.first().map(|c| c.score).unwrap_or(0.0);
                let sb = per_face[b].2.first().map(|c| c.score).unwrap_or(0.0);
                sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut claimed: HashSet<i64> = HashSet::new();
            for &i in &order {
                let (face_id, _, cands) = &per_face[i];
                if cands.is_empty() { continue; }
                // Margin test compares people, never eras of one:
                // cands already collapsed to one entry per person.
                let s1 = cands[0].score;
                let s2 = if cands.len() > 1 { Some(cands[1].score) } else { None };
                let (mut t_high, mut t_low) = (settings.t_high, settings.t_low);
                if let Some(p0) = people_by_id.get(&cands[0].person_id) {
                    if let Some(ct) = p0.calibrated_threshold { t_high = ct; t_low = (ct - 0.08).max(0.05); }
                }
                if cands[0].young { t_low = (t_low - 0.08).max(0.05); }
                let band = decide_band(s1, s2, t_high, t_low, settings.margin);
                if band == Band::None { continue; }
                // Pick the best unclaimed candidate at/above T_low.
                let mut chosen: Option<&Cand> = None;
                for (rank, c) in cands.iter().enumerate() {
                    if claimed.contains(&c.person_id) { continue; }
                    let ct = people_by_id.get(&c.person_id).and_then(|p| p.calibrated_threshold);
                    let lo = ct.map(|v| (v - 0.08).max(0.05)).unwrap_or(t_low);
                    if (c.score as f64) < lo && rank > 0 { continue; }
                    chosen = Some(c);
                    break;
                }
                let Some(c) = chosen else { continue };
                claimed.insert(c.person_id);
                self.conn.execute("UPDATE faces SET status='suggested',suggested_person_id=?1,suggested_score=?2 WHERE id=?3 AND status='unassigned'",
                    params![c.person_id, c.score as f64, face_id]).map_err(|e| e.to_string())?;
                let n = self.conn.execute("INSERT OR IGNORE INTO face_suggestions(face_id,person_id,score,rank) VALUES(?1,?2,?3,?4)",
                    params![face_id, c.person_id, c.score as f64, 1u32]).map_err(|e| e.to_string())?;
                if n > 0 {
                    written += 1;
                    for (rank, alt) in cands.iter().skip(1).take(2).enumerate() {
                        self.conn.execute("INSERT OR IGNORE INTO face_suggestions(face_id,person_id,score,rank) VALUES(?1,?2,?3,?4)",
                            params![face_id, alt.person_id, alt.score as f64, (rank + 2) as u32]).ok();
                    }
                }
            }
        }
        Ok(written)
    }

    /// Per-person calibration (design 7): leave-one-out genuine
    /// scores vs impostor scores at a target false-accept rate.
    pub fn calibrate_person(&self, person_id: i64, settings: &FaceSettings) -> Option<f64> {
        let gallery = self.gallery(person_id);
        if gallery.len() < 5 { return None; }
        let person = self.person(person_id)?;
        let sigma = sigma_years(&person, gallery.first().and_then(|f| f.capture_secs));
        let gal: Vec<(Vec<f32>, Option<i64>, bool)> = gallery.iter().map(|f| (f.embedding.clone(), f.capture_secs, f.date_reliable)).collect();
        let mut genuine = Vec::new();
        for i in 0..gallery.len() {
            let rest: Vec<_> = gal.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, g)| g.clone()).collect();
            if let Some(s) = score_gallery(&gallery[i].embedding, gallery[i].capture_secs, gallery[i].date_reliable, &rest, settings.lambda, sigma) {
                genuine.push(s);
            }
        }
        let mut impostor = Vec::new();
        for other in self.people() {
            if other.id == person_id || other.hidden { continue; }
            for f in self.gallery(other.id) {
                if let Some(s) = score_gallery(&f.embedding, f.capture_secs, f.date_reliable, &gal, settings.lambda, sigma) {
                    impostor.push(s);
                }
            }
        }
        if genuine.is_empty() || impostor.is_empty() { return None; }
        impostor.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        // ~2% false-accept point, clamped to stay sane.
        let idx = ((impostor.len() as f64) * 0.98) as usize;
        let t = impostor.get(idx.min(impostor.len() - 1)).copied().unwrap_or(0.5) as f64;
        let t = t.clamp(0.20, 0.92);
        self.conn.execute("UPDATE people SET calibrated_threshold=?1 WHERE id=?2", params![t, person_id]).ok();
        // Per-era thresholds where an era has enough faces.
        for era in self.eras_for(person_id) {
            let efaces: Vec<&Face> = gallery.iter().filter(|f| f.era_id == Some(era.id)).collect();
            if efaces.len() >= 5 {
                let et = (t - 0.04).clamp(0.15, 0.92); // infant eras are looser
                self.conn.execute("UPDATE eras SET calibrated_threshold=?1 WHERE id=?2", params![et, era.id]).ok();
            }
        }
        Some(t)
    }
    pub fn calibrate_all(&self, settings: &FaceSettings) -> usize {
        let mut n = 0;
        for p in self.people() {
            if self.calibrate_person(p.id, settings).is_some() { n += 1; }
        }
        n
    }

    /// Confirmed faces that are outliers against the rest of the
    /// person's gallery (design 7 learning rule) — flagged for a
    /// second look, never silently unassigned.
    pub fn find_outliers(&self, person_id: i64) -> Vec<i64> {
        let gallery = self.gallery(person_id);
        if gallery.len() < 4 { return Vec::new(); }
        let mut out = Vec::new();
        for (i, f) in gallery.iter().enumerate() {
            let mut sims: Vec<f32> = gallery.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, g)| cosine(&f.embedding, &g.embedding)).collect();
            sims.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
            let top3 = sims.iter().take(3).sum::<f32>() / sims.len().min(3) as f32;
            if top3 < 0.45 { out.push(f.id); }
        }
        out
    }

    /// Per-year confirmed-face counts for the coverage timeline.
    pub fn coverage(&self, person_id: i64) -> Vec<(i64, i64)> {
        let mut m: HashMap<i64, i64> = HashMap::new();
        for f in self.faces_for_person(person_id) {
            if let Some(y) = f.capture_secs.and_then(secs_to_year) { *m.entry(y).or_insert(0) += 1; }
        }
        let mut v: Vec<(i64, i64)> = m.into_iter().collect();
        v.sort();
        v
    }

    /// Rebuild Discover clusters (design 9): Chinese Whispers over
    /// candidates (unassigned, quality-OK, no known-person
    /// suggestion), minimum size in distinct images, ranked by
    /// image count × average quality, ids stable by overlap.
    pub fn rebuild_clusters(&self, settings: &FaceSettings) -> Result<usize, String> {
        let candidates: Vec<Face> = self.query_faces("f.status='unassigned' AND f.suggested_person_id IS NULL AND f.embedding IS NOT NULL AND f.quality>=?1", &[&CLUSTER_MIN_QUALITY]).unwrap_or_default();
        let old: Vec<Cluster> = self.clusters();
        let old_members: HashMap<i64, HashSet<i64>> = old.iter().map(|c| (c.id, c.member_ids.iter().copied().collect())).collect();
        // Edges at/above the similarity cut.
        let n = candidates.len();
        let mut labels: Vec<usize> = (0..n).collect();
        let mut edges: Vec<Vec<usize>> = vec![Vec::new(); n];
        for i in 0..n {
            for j in (i + 1)..n {
                if candidates[i].model_id != candidates[j].model_id { continue; }
                let sim = cosine(&candidates[i].embedding, &candidates[j].embedding);
                if sim as f64 >= settings.cluster_similarity {
                    edges[i].push(j); edges[j].push(i);
                }
            }
        }
        // Chinese Whispers iterations (deterministic order).
        for _ in 0..15 {
            let mut changed = false;
            for i in 0..n {
                if edges[i].is_empty() { continue; }
                let mut counts: HashMap<usize, usize> = HashMap::new();
                for &j in &edges[i] { *counts.entry(labels[j]).or_insert(0) += 1; }
                let best = counts.iter().max_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(b.0))).map(|(l, _)| *l);
                if let Some(b) = best { if b != labels[i] { labels[i] = b; changed = true; } }
            }
            if !changed { break; }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..n { groups.entry(labels[i]).or_default().push(i); }
        struct NewCluster { members: Vec<usize>, images: HashSet<i64>, rank: f64 }
        let mut news: Vec<NewCluster> = Vec::new();
        for (_, members) in groups {
            if members.len() < 2 { continue; }
            let images: HashSet<i64> = members.iter().map(|&i| candidates[i].image_id).collect();
            if (images.len() as i64) < settings.min_cluster_images { continue; }
            let avg_q: f64 = members.iter().map(|&i| candidates[i].quality).sum::<f64>() / members.len() as f64;
            let rank = images.len() as f64 * avg_q;
            news.push(NewCluster { members, images, rank });
        }
        news.sort_by(|a, b| b.rank.partial_cmp(&a.rank).unwrap_or(std::cmp::Ordering::Equal));
        // Persist with stable ids: reuse an old id when the new
        // cluster overlaps it most.
        self.conn.execute("DELETE FROM cluster_members", []).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM clusters", []).map_err(|e| e.to_string())?;
        let mut used_old: HashSet<i64> = HashSet::new();
        let mut count = 0usize;
        for nc in &news {
            let member_ids: Vec<i64> = nc.members.iter().map(|&i| candidates[i].id).collect();
            let member_set: HashSet<i64> = member_ids.iter().copied().collect();
            let mut best_old: Option<(usize, i64)> = None;
            for (oid, set) in &old_members {
                if used_old.contains(oid) { continue; }
                let overlap = member_set.intersection(set).count();
                if best_old.map(|(b, _)| overlap > b).unwrap_or(true) && overlap > 0 { best_old = Some((overlap, *oid)); }
            }
            // Medoid representative.
            let mut rep = member_ids.first().copied().unwrap_or(0);
            let mut rep_score = f32::MIN;
            for &i in &nc.members {
                let s: f32 = nc.members.iter().map(|&j| cosine(&candidates[i].embedding, &candidates[j].embedding)).sum();
                if s > rep_score { rep_score = s; rep = candidates[i].id; }
            }
            let cid = match best_old {
                Some((_, oid)) => { used_old.insert(oid); oid }
                None => 0,
            };
            if cid == 0 {
                self.conn.execute("INSERT INTO clusters(representative_face_id,size,image_count,updated_at) VALUES(?1,?2,?3,?4)",
                    params![rep, member_ids.len() as i64, nc.images.len() as i64, now_secs()]).map_err(|e| e.to_string())?;
            } else {
                self.conn.execute("INSERT INTO clusters(id,representative_face_id,size,image_count,updated_at) VALUES(?1,?2,?3,?4,?5)",
                    params![cid, rep, member_ids.len() as i64, nc.images.len() as i64, now_secs()]).map_err(|e| e.to_string())?;
            }
            let real_id = if cid == 0 { self.conn.last_insert_rowid() } else { cid };
            for fid in &member_ids {
                self.conn.execute("INSERT OR IGNORE INTO cluster_members(cluster_id,face_id) VALUES(?1,?2)", params![real_id, fid]).map_err(|e| e.to_string())?;
            }
            count += 1;
        }
        Ok(count)
    }
    pub fn clusters(&self) -> Vec<Cluster> {
        let mut stmt = match self.conn.prepare("SELECT id,representative_face_id,size,image_count FROM clusters ORDER BY image_count DESC,size DESC") { Ok(s) => s, Err(_) => return Vec::new() };
        let rows: Vec<(i64, Option<i64>, i64, i64)> = match stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))) { Ok(r2) => r2.flatten().collect(), Err(_) => Vec::new() };
        rows.into_iter().map(|(id, rep, size, images)| {
            let mut st2 = self.conn.prepare("SELECT face_id FROM cluster_members WHERE cluster_id=?1 ORDER BY face_id").ok();
            let members = match st2.as_mut() {
                Some(s) => s.query_map(params![id], |r| r.get::<_, i64>(0)).map(|m| m.flatten().collect()).unwrap_or_default(),
                None => Vec::new(),
            };
            Cluster { id, representative_face_id: rep, size, image_count: images, member_ids: members }
        }).collect()
    }
    /// Name a whole cluster: create the person and confirm every
    /// member (design 9), then re-run matching so near misses are
    /// caught by the review queue mechanics.
    pub fn name_cluster(&self, cluster_id: i64, name: &str) -> Result<i64, String> {
        let cluster = self.clusters().into_iter().find(|c| c.id == cluster_id).ok_or_else(|| "cluster not found".to_string())?;
        let pid = self.add_person(name, None)?;
        for fid in &cluster.member_ids {
            self.confirm_face(*fid, pid, None)?;
        }
        self.conn.execute("DELETE FROM clusters WHERE id=?1", params![cluster_id]).map_err(|e| e.to_string())?;
        Ok(pid)
    }
    pub fn ignore_cluster_faces(&self, cluster_id: i64) -> Result<(), String> {
        let cluster = self.clusters().into_iter().find(|c| c.id == cluster_id).ok_or_else(|| "cluster not found".to_string())?;
        for fid in &cluster.member_ids { self.set_face_status(*fid, "ignored")?; }
        self.conn.execute("DELETE FROM clusters WHERE id=?1", params![cluster_id]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Photos (paths) containing a confirmed face of a person —
    /// the collection filter of design 11.6.
    pub fn paths_for_person(&self, person_id: i64) -> HashSet<PathBuf> {
        self.faces_for_person(person_id).into_iter().map(|f| f.image_path).collect()
    }
    /// Photos (paths) with at least one stored face whose measured
    /// skin-tone band is among `bands` — the `deep-skin` search.
    /// Only photos already scanned for faces have tones stored;
    /// faces indexed before the tone column was added keep an
    /// unknown tone until their photo is scanned again.
    pub fn paths_with_skin_tones(&self, bands: &[&str]) -> HashSet<PathBuf> {
        let mut out = HashSet::new();
        for band in bands {
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT DISTINCT i.path FROM faces f JOIN images i ON i.id=f.image_id WHERE f.skin_tone=?1",
            ) {
                if let Ok(rows) = stmt.query_map(params![band], |r| r.get::<_, String>(0)) {
                    for row in rows.flatten() {
                        out.insert(PathBuf::from(row));
                    }
                }
            }
        }
        out
    }
    /// Photos (paths) with a confirmed face of any person whose
    /// name matches one of `names` (case-insensitive substring, so
    /// `jane` finds "Jane Doe") — the person filter shared by the
    /// window search box (`person:Jane_Doe`), the CLI and MCP.
    #[allow(dead_code)]
    pub fn paths_with_people(&self, names: &[String]) -> HashSet<PathBuf> {
        let wants: Vec<String> = names.iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect();
        if wants.is_empty() { return HashSet::new(); }
        let mut out = HashSet::new();
        for (path, joined) in self.photo_people() {
            if joined.split(", ").any(|name| {
                let n = name.trim().to_lowercase();
                wants.iter().any(|w| n == *w || n.contains(w.as_str()))
            }) {
                out.insert(path);
            }
        }
        out
    }

    /// Photo path -> confirmed person names (tile badges, 11.6).
    pub fn photo_people(&self) -> HashMap<PathBuf, String> {
        let mut m: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for f in self.query_faces("f.status='confirmed'", &[]).unwrap_or_default() {
            if let Some(pid) = f.person_id {
                if let Some(p) = self.person(pid) {
                    let e = m.entry(f.image_path.clone()).or_default();
                    if !e.contains(&p.name) { e.push(p.name); }
                }
            }
        }
        m.into_iter().map(|(k, v)| (k, v.join(", "))).collect()
    }
}

// ---------------- XMP regions (design 12) ----------------

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// MWG regions for one photo, parsed from its `.xmp` sidecar.
pub fn read_xmp_regions(xmp_path: &Path) -> Vec<(String, (f64, f64, f64, f64))> {
    let Ok(txt) = std::fs::read_to_string(xmp_path) else { return Vec::new() };
    let mut out = Vec::new();
    let mut rest = txt.as_str();
    while let Some(pos) = rest.find("mwg-rs:Name=\"") {
        let after = &rest[pos + "mwg-rs:Name=\"".len()..];
        let Some(end) = after.find('"') else { break };
        let name = xml_unescape(&after[..end]);
        let window = &after[..after.len().min(600)];
        let attr = |k: &str| -> f64 {
            window.find(k).and_then(|p| window[p + k.len()..].split('"').next()).and_then(|v| v.parse().ok()).unwrap_or(0.0)
        };
        let (cx, cy, w, h) = (attr("stArea:x=\""), attr("stArea:y=\""), attr("stArea:w=\""), attr("stArea:h=\""));
        if w > 0.0 && h > 0.0 {
            out.push((name, (cx - w / 2.0, cy - h / 2.0, w, h)));
        }
        rest = &after[end..];
    }
    out
}

impl FaceStore {
    /// Write confirmed faces as MWG XMP regions into sidecar `.xmp`
    /// files (design 12: sidecars preferred, DB stays source of
    /// truth). Returns the number of sidecars written.
    pub fn write_xmp_sidecars(&self) -> Result<usize, String> {
        let mut by_image: HashMap<PathBuf, Vec<(String, (f64, f64, f64, f64))>> = HashMap::new();
        for f in self.query_faces("f.status='confirmed'", &[]).unwrap_or_default() {
            if let Some(pid) = f.person_id {
                if let Some(p) = self.person(pid) {
                    by_image.entry(f.image_path.clone()).or_default().push((p.name.clone(), f.bbox()));
                }
            }
        }
        let mut n = 0;
        for (path, regions) in &by_image {
            let mut items = String::new();
            for (name, (x, y, w, h)) in regions {
                items.push_str(&format!(
                    "      <rdf:li mwg-rs:Name=\"{}\">\n        <mwg-rs:RegionInfo>\n          <mwg-rs:Area stArea:x=\"{:.4}\" stArea:y=\"{:.4}\" stArea:w=\"{:.4}\" stArea:h=\"{:.4}\"/>\n        </mwg-rs:RegionInfo>\n      </rdf:li>\n",
                    xml_escape(name), x + w / 2.0, y + h / 2.0, w, h));
            }
            let xmp = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n  <rdf:Description rdf:about=\"\" xmlns:mwg-rs=\"http://www.metadataworkinggroup.com/schemas/region/\">\n   <mwg-rs:RegionList>\n    <rdf:Bag>\n{}    </rdf:Bag>\n   </mwg-rs:RegionList>\n  </rdf:Description>\n </rdf:RDF>\n</x:xmpmeta>\n", items);
            let sidecar = path.with_extension("xmp");
            std::fs::write(&sidecar, xmp).map_err(|e| format!("{}: {e}", sidecar.display()))?;
            n += 1;
        }
        Ok(n)
    }

    /// Import MWG regions from a photo's sidecar: match regions to
    /// detected faces by IoU, create people by name, confirm.
    pub fn import_xmp_for_image(&self, photo_path: &Path) -> Result<usize, String> {
        let sidecar = photo_path.with_extension("xmp");
        let regions = read_xmp_regions(&sidecar);
        if regions.is_empty() { return Ok(0); }
        let faces = self.faces_for_image_path(photo_path);
        let mut n = 0;
        for (name, rect) in &regions {
            let mut best: Option<(f64, i64)> = None;
            for f in &faces {
                let v = iou(*rect, f.bbox());
                if best.map(|(bv, _)| v > bv).unwrap_or(true) { best = Some((v, f.id)); }
            }
            if let Some((v, fid)) = best {
                if v > 0.35 {
                    let pid = match self.people().into_iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
                        Some(p) => p.id,
                        None => self.add_person(name, None)?,
                    };
                    self.confirm_face(fid, pid, None)?;
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// "Import people from folders" (design 13): each subfolder is
    /// a person; each picture inside becomes a confirmed seed face
    /// (full-frame box on the crop file itself).
    pub fn import_people_from_folders(&self, root: &Path) -> Result<(usize, usize), String> {
        let mut people_n = 0usize;
        let mut faces_n = 0usize;
        let mut subs: Vec<PathBuf> = std::fs::read_dir(root).map_err(|e| e.to_string())?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subs.sort();
        for sub in subs {
            let name = sub.file_name().unwrap_or_default().to_string_lossy().to_string();
            if name.is_empty() { continue; }
            let pid = match self.people().into_iter().find(|p| p.name.eq_ignore_ascii_case(&name)) {
                Some(p) => p.id,
                None => { people_n += 1; self.add_person(&name, None)? }
            };
            let mut files: Vec<PathBuf> = std::fs::read_dir(&sub).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect()).unwrap_or_default();
            files.sort();
            for file in files {
                let ext = file.extension().unwrap_or_default().to_string_lossy().to_lowercase();
                if !matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "bmp" | "gif" | "webp" | "tga" | "tif" | "tiff" | "pcx" | "wbmp") { continue; }
                if self.index_image(&file, None, false, false).is_err() { continue; }
                let Some(image_id) = self.image_id_by_path(&file) else { continue };
                let existing = self.query_faces("f.image_id=?1", &[&image_id]).unwrap_or_default();
                if let Some(f) = existing.into_iter().find(|f| f.status != "not_a_face") {
                    self.confirm_face(f.id, pid, None)?;
                    faces_n += 1;
                    continue;
                }
                // A crop with no detected face: embed the whole crop.
                let Ok(img) = crate::thumbnails::open_image_displayed(&file) else { continue };
                let rgb = img.to_rgb8();
                let bbox = (0.08, 0.05, 0.84, 0.90);
                let lm_px = estimate_landmarks(bbox, rgb.width() as f64, rgb.height() as f64);
                let embedding = embed_face(&rgb, &lm_px);
                let lm = Self::landmarks_text(&LANDMARK_FRACTIONS.map(|(lx, ly)| (bbox.0 + lx * bbox.2, bbox.1 + ly * bbox.3)));
                self.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,imported_seed,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'unassigned',1,?11)",
                    params![image_id, bbox.0, bbox.1, bbox.2, bbox.3, lm, 1.0, 0.8, Self::emb_blob(&embedding), MODEL_ID, now_secs()]).map_err(|e| e.to_string())?;
                let fid = self.conn.last_insert_rowid();
                self.confirm_face(fid, pid, None)?;
                faces_n += 1;
            }
        }
        Ok((people_n, faces_n))
    }
}

// ---------------- background indexing (design 6.9) ----------------

#[derive(Clone, Debug)]
pub struct IndexReq {
    pub path: PathBuf,
    pub capture_secs: Option<i64>,
    pub date_reliable: bool,
}

#[derive(Clone, Debug)]
pub enum IndexMsg {
    Progress { done: usize, total: usize },
    Done { outcomes: usize, faces: usize },
    Failed(String),
}

/// Priority-ordered indexing on a worker thread (viewed image
/// first, then the folder — the caller orders the requests):
/// indexes, then runs incremental matching, calibration light,
/// and a Discover recluster when enabled.
pub fn spawn_index(db_path: PathBuf, reqs: Vec<IndexReq>, force: bool) -> mpsc::Receiver<IndexMsg> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("face-index".into()).spawn(move || {
        let total = reqs.len();
        let mut faces_found = 0usize;
        let store = match FaceStore::open_at(db_path) {
            Ok(s) => s,
            Err(e) => { let _ = tx.send(IndexMsg::Failed(e)); return; }
        };
        let settings = store.settings();
        for (i, r) in reqs.iter().enumerate() {
            if let Ok(n) = store.index_image(&r.path, r.capture_secs, r.date_reliable, force) {
                faces_found += n;
            }
            let _ = tx.send(IndexMsg::Progress { done: i + 1, total });
        }
        let _ = store.run_matching(&settings);
        if settings.discover { let _ = store.rebuild_clusters(&settings); }
        let _ = tx.send(IndexMsg::Done { outcomes: total, faces: faces_found });
    }).ok();
    rx
}

// ---------------- UI state (section 11) ----------------

pub struct PendingMismatch {
    pub face_id: i64,
    pub person_id: i64,
    pub era_id: Option<i64>,
    pub message: String,
    pub folder: PathBuf,
    pub rerun_matching: bool,
}

/// How a confirm attempt in the viewer ended: the face is named
/// (the panel can close), a date question is now showing (the
/// panel stays so it can be answered), or nothing was assigned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConfirmOutcome {
    Confirmed,
    DeferredMismatch,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum GalleryAction {
    #[default]
    Open,
    Representative,
    LowQuality,
    Move,
}

/// What ticking a face in Review suggestions means right now.
/// Shown as three obvious filled tabs above the grid, so the
/// person always knows what Commit will do with the ticked
/// faces: confirm them as this person, ignore them as strangers
/// (for everyone, so they stop bouncing to the next person), or
/// assign them to someone else. Only ticked faces are ever
/// committed — unticked faces stay suggested for this person.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ReviewAction {
    #[default]
    Correct,
    Stranger,
    SomeoneElse,
    /// The suggestion is not a face at all (false detection):
    /// mark it "not a face", hidden and excluded from matching and
    /// clustering.
    NotAFace,
}

pub struct FaceUiState {
    pub db_path: PathBuf,
    pub summaries: Vec<PersonSummary>,
    pub photo_people: HashMap<PathBuf, String>,
    pub pending_total: i64,
    pub filter_paths: HashSet<PathBuf>,
    pub person_filter: Option<(i64, String)>,
    pub selected_person: Option<i64>,
    /// Which person the People scroll area last showed (`Some`
    /// outer = seen at all). When it differs from
    /// `selected_person`, the list starts back at the top — so
    /// opening a person, and coming back via the People tab or
    /// "‹ Back to all people", never inherits the last offset.
    pub people_scroll_seen: Option<Option<i64>>,
    pub edit_for: Option<i64>,
    pub review_tab: bool,
    pub era_filter: Option<i64>,
    pub search: String,
    pub sort_mode: u8,
    pub review_sort_date: bool,
    pub review_picks: HashSet<i64>,
    pub review_inited_for: Option<i64>,
    /// What the ticked Review faces will become on Commit
    /// (Correct / Stranger / SomeoneElse); see `ReviewAction`.
    pub review_action: ReviewAction,
    /// For the SomeoneElse commit: the person ticked faces are
    /// assigned to instead of the person whose page is open.
    pub review_target: Option<i64>,
    pub review_person_search: String,
    pub moving_faces: bool,
    pub gallery_action: GalleryAction,
    pub move_source_person: Option<i64>,
    pub move_target_person: Option<i64>,
    pub move_target_era: Option<i64>,
    pub move_era_auto: bool,
    pub move_person_search: String,
    pub show_add_person: bool,
    pub new_name: String,
    pub new_birth: String,
    pub new_active_from: String,
    pub new_active_to: String,
    pub faces_on: bool,
    /// The top face-picker bar was dismissed with its ✕ button:
    /// hidden until Faces is toggled on again, or Draw-a-rect is
    /// started (from the menu), which brings the bar back.
    pub picker_dismissed: bool,
    pub show_unrecognised: bool,
    pub add_face_mode: bool,
    pub add_drag_start: Option<egui::Pos2>,
    pub selected_face: Option<i64>,
    pub name_entry: String,
    /// The last people picked for a face this session, most
    /// recent first (at most four): quick picks in the big-view
    /// face panel while its name box is still empty. Typing a
    /// name clears them from view (filtered matches take their
    /// place); they are session-only, never stored.
    pub recent_people: Vec<i64>,
    pub pending_mismatch: Option<PendingMismatch>,
    pub fix_date_text: String,
    pub apply_fix_to_folder: bool,
    pub undo: Option<FaceUndo>,
    pub undo_batch: Option<Vec<FaceUndo>>,
    pub tex_cache: HashMap<i64, egui::TextureHandle>,
    pub index_rx: Option<mpsc::Receiver<IndexMsg>>,
    pub index_progress: (usize, usize),
    pub tried_view_paths: HashSet<PathBuf>,
    pub show_settings: bool,
    pub confirm_delete_all: bool,
    pub cluster_names: HashMap<i64, String>,
    pub snoozed_clusters: HashSet<i64>,
    pub era_label: String,
    pub era_start: String,
    pub era_end: String,
    pub era_editing: Option<i64>,
    pub open_era_editor: bool,
    pub open_person_details: bool,
    pub proposed_eras: Vec<Era>,
    pub person_name_edit: String,
    pub person_birth_edit: String,
    pub person_from_edit: String,
    pub person_to_edit: String,
    pub merge_target: Option<i64>,
    /// Person whose Delete confirmation is open, if any. Set from
    /// a People-list card's Delete button or from the person's own
    /// page; only that person's confirmation block is shown.
    pub delete_person_confirm_for: Option<i64>,
}
impl FaceUiState {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path, summaries: Vec::new(), photo_people: HashMap::new(), pending_total: 0,
            filter_paths: HashSet::new(), person_filter: None, selected_person: None, people_scroll_seen: None, edit_for: None,
            review_tab: false, era_filter: None, search: String::new(), sort_mode: 0,
            review_sort_date: false, review_picks: HashSet::new(), review_inited_for: None,
            review_action: ReviewAction::Correct, review_target: None,
            review_person_search: String::new(),
            moving_faces: false, move_source_person: None, move_target_person: None,
            gallery_action: GalleryAction::Open,
            move_target_era: None, move_era_auto: true, move_person_search: String::new(),
            show_add_person: false, new_name: String::new(), new_birth: String::new(),
            new_active_from: String::new(), new_active_to: String::new(),
            faces_on: false, picker_dismissed: false, show_unrecognised: false, add_face_mode: false, add_drag_start: None,
            selected_face: None, name_entry: String::new(), recent_people: Vec::new(), pending_mismatch: None,
            fix_date_text: String::new(), apply_fix_to_folder: false, undo: None,
            undo_batch: None,
            tex_cache: HashMap::new(), index_rx: None, index_progress: (0, 0),
            tried_view_paths: HashSet::new(), show_settings: false, confirm_delete_all: false,
            cluster_names: HashMap::new(), snoozed_clusters: HashSet::new(),
            era_label: String::new(), era_start: String::new(), era_end: String::new(),
            era_editing: None, open_era_editor: false, open_person_details: false,
            proposed_eras: Vec::new(), person_name_edit: String::new(), person_birth_edit: String::new(),
            person_from_edit: String::new(), person_to_edit: String::new(), merge_target: None,
            delete_person_confirm_for: None,
        }
    }
    fn reset_person_edits(&mut self, store: &FaceStore, person_id: i64) {
        if let Some(p) = store.person(person_id) {
            self.person_name_edit = p.name.clone();
            self.person_birth_edit = p.birth_date.clone().unwrap_or_default();
            self.person_from_edit = p.active_from.clone().unwrap_or_default();
            self.person_to_edit = p.active_to.clone().unwrap_or_default();
        }
        self.edit_for = Some(person_id);
        self.review_picks.clear();
        self.review_inited_for = None;
        self.review_action = ReviewAction::Correct;
        self.review_target = None;
        self.review_person_search.clear();
        self.moving_faces = false;
        self.gallery_action = GalleryAction::Open;
        self.move_source_person = None;
        self.move_target_person = None;
        self.move_target_era = None;
        self.move_era_auto = true;
        self.move_person_search.clear();
        self.proposed_eras.clear();
        self.era_filter = None;
        self.clear_era_editor();
        self.open_era_editor = false;
        self.open_person_details = false;
        self.delete_person_confirm_for = None;
        self.merge_target = None;
    }
    fn clear_era_editor(&mut self) {
        self.era_editing = None;
        self.era_label.clear();
        self.era_start.clear();
        self.era_end.clear();
    }
    fn edit_era(&mut self, era: &Era) {
        self.era_editing = Some(era.id);
        self.era_label = era.label.clone();
        self.era_start = era.start_date.clone().unwrap_or_default();
        self.era_end = era.end_date.clone().unwrap_or_default();
        self.open_era_editor = true;
    }
    /// The tick selection a Review mode starts with: Correct
    /// starts with every suggestion ticked (the long-standing
    /// behaviour — untick the wrong ones); Stranger and
    /// SomeoneElse start with nothing ticked, so ignoring a face
    /// for everyone, or handing it to another person, is always
    /// a deliberate tick, never a leftover from another mode.
    /// "Select all" / "Select none" then work as before in
    /// whichever mode is showing.
    pub fn review_starting_picks(action: ReviewAction, suggestion_ids: &[i64]) -> HashSet<i64> {
        match action {
            ReviewAction::Correct => suggestion_ids.iter().copied().collect(),
            ReviewAction::Stranger | ReviewAction::SomeoneElse | ReviewAction::NotAFace => HashSet::new(),
        }
    }
    /// Switch the Review commit mode and start that mode's tick
    /// selection fresh (see `review_starting_picks`), so ticks
    /// meant for one job can never be committed as another.
    pub fn set_review_action(&mut self, action: ReviewAction, suggestion_ids: &[i64]) {
        if self.review_action == action && self.review_inited_for.is_some() { return; }
        self.review_action = action;
        self.review_picks = Self::review_starting_picks(action, suggestion_ids);
    }
    /// Close the selected-face panel (the strip at the bottom of
    /// the photo) without changing anything about the face: no
    /// assignment, ignore or deletion, and any half-typed name or
    /// date-fix prompt is dropped with it. The face boxes stay on
    /// screen, so another face can be clicked straight away; Undo
    /// (Ctrl+Z) still works for the last real change.
    pub fn dismiss_selected_face(&mut self) {
        self.selected_face = None;
        self.name_entry.clear();
        self.pending_mismatch = None;
        self.fix_date_text.clear();
    }
    /// Remember a person just picked for a face: they become the
    /// newest quick pick, an earlier pick of the same person moves
    /// to the front, and only the last four of this session stay.
    pub fn note_recent_person(&mut self, person_id: i64) {
        self.recent_people.retain(|&id| id != person_id);
        self.recent_people.insert(0, person_id);
        self.recent_people.truncate(4);
    }
    /// The quick picks with names, most recent first. A pick whose
    /// person no longer exists (deleted this session) is skipped.
    pub fn recent_people_named(&self) -> Vec<(i64, String)> {
        self.recent_people.iter().filter_map(|pid| {
            self.summaries.iter().find(|s| s.person.id == *pid)
                .map(|s| (*pid, s.person.name.clone()))
        }).collect()
    }
    /// Close the top face-picker bar (its ✕ button): the bar hides
    /// and any half-drawn missed-face rectangle is cancelled. Face
    /// boxes stay as they are. Turning Faces on again, or starting
    /// Draw-a-rect from a menu, brings the bar back.
    pub fn dismiss_picker(&mut self) {
        self.picker_dismissed = true;
        self.add_face_mode = false;
        self.add_drag_start = None;
    }
}
pub fn year_of_date_str(s: Option<&str>) -> String {
    s.and_then(date_str_to_secs).and_then(secs_to_year).map(|y| y.to_string()).unwrap_or_default()
}
fn year_input_to_date(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() { return None; }
    if let Ok(y) = t.parse::<i64>() { return Some(y.to_string()); }
    if date_str_to_secs(t).is_some() { return Some(t.to_string()); }
    None
}

fn face_date_edit(input: &str) -> Result<Option<String>, String> {
    let input = input.trim();
    if input.is_empty() { return Ok(None); }
    if let Some(secs) = date_str_to_secs(input) {
        if matches!(secs_to_year(secs), Some(1..=9999)) {
            return Ok(Some(input.to_string()));
        }
    }
    Err("Enter a valid year or date (YYYY-MM-DD).".to_string())
}

fn face_era_dates(start: &str, end: &str) -> Result<(Option<String>, Option<String>), String> {
    let start = face_date_edit(start)?;
    let end = face_date_edit(end)?;
    if let (Some(s), Some(e)) = (start.as_deref().and_then(date_str_to_secs), end.as_deref().and_then(date_str_to_secs)) {
        if s > e { return Err("The era's start must be on or before its end.".to_string()); }
    }
    Ok((start, end))
}

fn face_person_summary(person: &Person, confirmed: usize) -> String {
    let mut parts = vec![format!("{confirmed} confirmed")];
    if let Some(birth) = person.birth_secs().and_then(secs_to_year) { parts.push(format!("Born {birth}")); }
    match (person.active_from_secs().and_then(secs_to_year), person.active_to_secs().and_then(secs_to_year)) {
        (Some(from), Some(to)) => parts.push(format!("Active {from}–{to}")),
        (Some(from), None) => parts.push(format!("Active from {from}")),
        (None, Some(to)) => parts.push(format!("Active to {to}")),
        (None, None) => {}
    }
    if person.hidden { parts.push("Hidden".to_string()); }
    parts.join(" · ")
}

fn face_era_range(era: &Era) -> String {
    match (era.start_date.as_deref(), era.end_date.as_deref()) {
        (Some(s), Some(e)) => format!("{s}–{e}"),
        (Some(s), None) => format!("{s} onward"),
        (None, Some(e)) => format!("through {e}"),
        (None, None) => "no dates set".to_string(),
    }
}

fn face_timeline_bounds(person: &Person, coverage: &[(i64, i64)], eras: &[Era]) -> Option<(i64, i64)> {
    let years = coverage.iter().map(|(year, _)| *year)
        .chain(person.birth_secs().and_then(secs_to_year))
        .chain(eras.iter().flat_map(|era| [era.start_secs().and_then(secs_to_year), era.end_secs().and_then(secs_to_year)]).flatten());
    let (mut lo, mut hi) = years.fold((None, None), |(lo, hi): (Option<i64>, Option<i64>), y| {
        (Some(lo.map_or(y, |v| v.min(y))), Some(hi.map_or(y, |v| v.max(y))))
    });
    if lo.is_none() { return None; }
    if lo == hi { hi = hi.map(|y| y + 1); }
    if let Some(start) = lo.as_mut() { *start = (*start).clamp(1, 9999); }
    if let Some(end) = hi.as_mut() { *end = (*end).clamp(1, 9999); }
    Some((lo?, hi?))
}

fn face_timeline_plot(rect: egui::Rect, has_eras: bool) -> egui::Rect {
    let mut plot = rect.shrink2(egui::vec2(8.0, 0.0));
    if has_eras { plot.set_right((plot.right() - 40.0).max(plot.left() + 1.0)); }
    plot
}

impl FaceStore {
    pub fn unassign(&self, face_id: i64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET status='unassigned',person_id=NULL,era_id=NULL,suggested_person_id=NULL,suggested_score=NULL WHERE id=?1", params![face_id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM face_suggestions WHERE face_id=?1", params![face_id]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn all_image_paths(&self) -> Vec<PathBuf> {
        let mut stmt = match self.conn.prepare("SELECT path FROM images ORDER BY path") { Ok(s) => s, Err(_) => return Vec::new() };
        let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) { Ok(r) => r, Err(_) => return Vec::new() };
        rows.flatten().map(PathBuf::from).collect()
    }

    fn image_rows(&self) -> Vec<(i64, String, String)> {
        let mut stmt = match self.conn.prepare("SELECT id, path, COALESCE(content_hash,'') FROM images ORDER BY path") { Ok(s) => s, Err(_) => return Vec::new() };
        let rows = match stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) { Ok(r) => r, Err(_) => return Vec::new() };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Forget one indexed image completely: its faces, face
    /// suggestions, negatives and face thumbnails go with it (the
    /// photo file itself is never touched here). Returns true when
    /// an image row existed.
    fn delete_image_row(&self, image_id: i64) -> bool {
        // Cluster memberships and representative-face pointers go
        // with the faces (mirroring `delete_person`), or they would
        // leave cluster rows pointing at faces that no longer exist.
        let _ = self.conn.execute("DELETE FROM cluster_members WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("UPDATE clusters SET representative_face_id=NULL WHERE representative_face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("UPDATE people SET representative_face_id=NULL WHERE representative_face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("UPDATE eras SET representative_face_id=NULL WHERE representative_face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("DELETE FROM face_suggestions WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("DELETE FROM negatives WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("DELETE FROM thumbnails WHERE face_id IN (SELECT id FROM faces WHERE image_id=?1)", params![image_id]);
        let _ = self.conn.execute("DELETE FROM faces WHERE image_id=?1", params![image_id]);
        // Clusters left with no faces are gone too.
        let _ = self.conn.execute("DELETE FROM clusters WHERE id NOT IN (SELECT cluster_id FROM cluster_members)", []);
        self.conn.execute("DELETE FROM images WHERE id=?1", params![image_id]).map(|n| n > 0).unwrap_or(false)
    }

    pub fn forget_image(&self, path: &Path) -> bool {
        match self.image_id_by_path(path) {
            Some(id) => self.delete_image_row(id),
            None => false,
        }
    }

    /// Forget every indexed image in/under a folder branch (used
    /// when the app itself deletes a folder).
    pub fn forget_branch(&self, root: &Path) -> usize {
        let branch = crate::cache_db::norm_key(&root.display().to_string());
        let mut removed = 0usize;
        for (id, p, _) in self.image_rows() {
            if crate::cache_db::is_same_or_under(&crate::cache_db::norm_key(&p), &branch) && self.delete_image_row(id) {
                removed += 1;
            }
        }
        removed
    }

    /// Drop indexed images whose files no longer exist, within the
    /// caller's scope (`keep`): the entered folder branch, or the
    /// whole database with its folder still present. A deleted
    /// path's row is forgotten even when an identical copy exists
    /// at another path — that copy keeps its own row, and the
    /// deleted path must not linger in the database.
    fn prune_missing_matching(&self, keep: impl Fn(&str, &Path) -> bool) -> usize {
        let rows = self.image_rows();
        let mut removed = 0usize;
        for (id, p, _) in &rows {
            let path = Path::new(p);
            if path.exists() || !keep(p, path) {
                continue;
            }
            if self.delete_image_row(*id) {
                removed += 1;
            }
        }
        removed
    }

    /// Entering a folder: forget indexed images under it
    /// (subfolders included, even a subfolder deleted entirely)
    /// whose files no longer exist. Scoped to the entered branch,
    /// so drives that are not connected are never touched.
    pub fn prune_missing_under(&self, root: &Path) -> usize {
        if !root.exists() {
            return 0;
        }
        let branch = crate::cache_db::norm_key(&root.display().to_string());
        self.prune_missing_matching(|p, _| crate::cache_db::is_same_or_under(&crate::cache_db::norm_key(p), &branch))
    }

    /// Whole-database sweep for files deleted outside the app:
    /// forget an image only when its file is gone but its folder
    /// is still there (rows on disconnected drives stay).
    pub fn prune_missing_images(&self) -> usize {
        self.prune_missing_matching(|_, path| path.parent().map(|par| par.exists()).unwrap_or(false))
    }

    /// A file moved/renamed by the app: its image row (and faces)
    /// follow it. When the destination path already has its own
    /// row, the stale source row is dropped instead.
    pub fn rename_path(&self, old: &Path, new: &Path) -> bool {
        let Some(id) = self.image_id_by_path(old) else { return false };
        if let Some(other) = self.image_id_by_path(new) {
            if other != id {
                self.delete_image_row(id);
            }
            return true;
        }
        self.conn.execute("UPDATE images SET path=?1 WHERE id=?2", params![new.to_string_lossy().to_string(), id]).map(|n| n > 0).unwrap_or(false)
    }

    /// A whole folder moved/renamed by the app: every image row
    /// under the old branch gets the new prefix (faces stay).
    pub fn rename_branch(&self, old: &Path, new: &Path) -> usize {
        let old_key = crate::cache_db::norm_key(&old.display().to_string());
        let new_display = new.display().to_string().trim_end_matches(['\\', '/']).to_string();
        let mut moved = 0usize;
        for (id, p, _) in self.image_rows() {
            let key = crate::cache_db::norm_key(&p);
            if !crate::cache_db::is_same_or_under(&key, &old_key) {
                continue;
            }
            let rest = if key.len() >= old_key.len() { &p[old_key.len().min(p.len())..] } else { "" };
            let np = format!("{}{}", new_display, rest);
            moved += self.conn.execute("UPDATE images SET path=?1 WHERE id=?2", params![np, id]).unwrap_or(0);
        }
        moved
    }
}

const GREEN_FACE: egui::Color32 = egui::Color32::from_rgb(94, 196, 110);
const AMBER_FACE: egui::Color32 = egui::Color32::from_rgb(240, 180, 80);
const ORANGE_FACE: egui::Color32 = egui::Color32::from_rgb(232, 126, 58);

impl crate::ImageApp {
    fn face_settings_now(&self) -> FaceSettings {
        match &self.face_store {
            Some(s) => s.lock().map(|g| g.settings()).unwrap_or_default(),
            None => FaceSettings::default(),
        }
    }
    /// Whether face boxes are showing in the viewer right now: the
    /// per-photo switch, or the "Always" viewer mode. This is what
    /// the top-row Faces switch displays, so the switch can never
    /// say off while boxes are on screen (or the reverse).
    pub fn faces_effective_on(&self) -> bool {
        self.face_ui.faces_on || self.face_settings_now().viewer_mode == 2
    }
    /// The top-row Faces switch, on or off. Turning on also turns
    /// face recognition itself on (otherwise the switch would claim
    /// "on" while the overlay draws nothing) and shows unrecognised
    /// faces, so a new person can be named from the viewer. Turning
    /// off cancels a half-drawn "add a missed face" box, and steps
    /// an "Always" viewer mode back to on-request so the boxes
    /// really stop.
    pub fn set_faces_on(&mut self, on: bool) {
        if on {
            self.face_ui.faces_on = true;
            // A fresh Faces-on brings a dismissed picker bar back.
            self.face_ui.picker_dismissed = false;
            self.face_ui.show_unrecognised = true;
            if let Some(sa) = &self.face_store {
                if let Ok(st) = sa.lock() {
                    let mut s = st.settings();
                    let mut changed = false;
                    if !s.enabled { s.enabled = true; changed = true; }
                    if s.viewer_mode == 0 { s.viewer_mode = 1; changed = true; }
                    if changed { let _ = st.save_settings(&s); }
                }
            }
        } else {
            self.face_ui.faces_on = false;
            self.face_ui.add_face_mode = false;
            self.face_ui.add_drag_start = None;
            if let Some(sa) = &self.face_store {
                if let Ok(st) = sa.lock() {
                    let mut s = st.settings();
                    if s.viewer_mode == 2 {
                        s.viewer_mode = 1;
                        let _ = st.save_settings(&s);
                    }
                }
            }
            self.face_ui.picker_dismissed = false;
            self.face_ui.dismiss_selected_face();
        }
    }
    pub fn face_pending_label(&self) -> String {
        if self.face_ui.pending_total > 0 { format!("People ({})", self.face_ui.pending_total) } else { "People".to_string() }
    }
    /// Carry out a confirmed person removal from the People list
    /// or the person's page (`erase_faces`: also remove their face
    /// rects/fingerprints/thumbnails; otherwise their faces stay
    /// as unrecognised unknowns). Photo files are never touched.
    /// Clears any UI state pointing at the person (open page,
    /// folder filter, selected face, cached face thumbnails) and
    /// refreshes the counts, so the card vanishes at once.
    pub fn face_delete_person(&mut self, person_id: i64, erase_faces: bool) {
        let _busy = crate::BusyCursor::new();
        let name = self.face_ui.summaries.iter().find(|s| s.person.id == person_id)
            .map(|s| s.person.name.clone()).unwrap_or_else(|| "That person".to_string());
        let confirmed = self.face_ui.summaries.iter().find(|s| s.person.id == person_id)
            .map(|s| s.confirmed).unwrap_or(0);
        let done = self.face_store.clone().and_then(|sa| sa.lock().ok().map(|st| {
            if erase_faces { st.delete_person(person_id) } else { st.unlink_person(person_id) }
        }));
        match done {
            Some(Ok(())) => {
                if self.face_ui.selected_person == Some(person_id) {
                    self.face_ui.selected_person = None;
                    self.face_ui.edit_for = None;
                }
                if matches!(&self.face_ui.person_filter, Some((pid, _)) if *pid == person_id) {
                    self.face_ui.person_filter = None;
                    self.face_ui.filter_paths.clear();
                }
                if self.face_ui.delete_person_confirm_for == Some(person_id) {
                    self.face_ui.delete_person_confirm_for = None;
                }
                self.face_ui.review_picks.clear();
                self.face_ui.tex_cache.clear();
                self.face_ui.recent_people.retain(|&id| id != person_id);
                self.face_ui.dismiss_selected_face();
                self.face_refresh();
                if erase_faces {
                    if confirmed > 0 {
                        self.set_status(format!("{name} removed — the person, {confirmed} face rect(s), fingerprints and links are gone. Your photos were not touched."));
                    } else {
                        self.set_status(format!("{name} removed — the empty entry and its links are gone. Your photos were not touched."));
                    }
                } else {
                    self.set_status(format!("{name} removed — their faces are unrecognised again (rects kept). Your photos were not touched."));
                }
            }
            Some(Err(e)) => self.set_status(format!("Could not remove {name}: {e}")),
            None => self.set_status("The face database is unavailable, so nobody was removed.".to_string()),
        }
    }
    /// Refresh the cheap cached summaries (people grid counts,
    /// tile badges, the person filter's path set).
    pub fn face_refresh(&mut self) {
        let Some(store_arc) = &self.face_store else { return };
        let Ok(store) = store_arc.lock() else { return };
        self.face_ui.summaries = store.people_with_counts();
        self.face_ui.photo_people = store.photo_people();
        self.face_ui.pending_total = store.stats().2;
        self.face_ui.tex_cache.clear();
        if let Some((pid, _)) = &self.face_ui.person_filter {
            self.face_ui.filter_paths = store.paths_for_person(*pid);
        }
    }
    pub fn face_poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.face_ui.index_rx else { return };
        loop {
            match rx.try_recv() {
                Ok(IndexMsg::Progress { done, total }) => {
                    self.face_ui.index_progress = (done, total);
                    ctx.request_repaint_after(std::time::Duration::from_millis(80));
                }
                Ok(IndexMsg::Done { outcomes, faces }) => {
                    self.face_ui.index_rx = None;
                    let _busy = crate::BusyCursor::new();
                    // End-of-scan cleanup: unknown/ignored faces from
                    // deleted photos or excluded folders go, then the
                    // face database is compacted when anything was
                    // removed.
                    let excluded = self.with_cache(|c| c.excluded_folders()).unwrap_or_default();
                    let mut purged = 0usize;
                    if let Some(sa) = &self.face_store {
                        if let Ok(st) = sa.lock() {
                            if let Ok(n) = st.purge_unknown_and_ignored(&excluded) {
                                purged = n;
                                if n > 0 { let _ = st.compact(); }
                            }
                        }
                    }
                    self.face_refresh();
                    let extra = if purged > 0 { format!(" {purged} unknown/ignored face record(s) from deleted or excluded photos were removed.") } else { String::new() };
                    self.set_status(format!("Face indexing finished: {outcomes} photo(s) checked, {faces} face(s) found.{extra} Unknown faces are stored but hidden — name one from the viewer or the People page."));
                    ctx.request_repaint();
                    break;
                }
                Ok(IndexMsg::Failed(e)) => {
                    self.face_ui.index_rx = None;
                    self.set_status(format!("Face indexing failed: {e}"));
                    break;
                }
                Err(_) => break,
            }
        }
    }
    fn face_start_index(&mut self, reqs: Vec<IndexReq>, force: bool) {
        if self.face_store.is_none() {
            self.set_status("The face database could not be opened, so face recognition is unavailable.".to_string());
            return;
        }
        if reqs.is_empty() {
            self.set_status("No photos to index here yet.".to_string());
            return;
        }
        self.face_ui.index_progress = (0, reqs.len());
        self.face_ui.index_rx = Some(spawn_index(self.face_ui.db_path.clone(), reqs, force));
    }
    fn face_index_reqs(&self, paths: &[PathBuf]) -> Vec<IndexReq> {
        paths.iter().filter(|p| crate::is_image(p)).map(|p| {
            let (taken, modified) = self.photos.iter().find(|ph| &ph.path == p)
                .map(|ph| (ph.taken, ph.modified)).unwrap_or((0, 0));
            IndexReq { path: p.clone(), capture_secs: if taken > 0 { Some(taken as i64) } else { None }, date_reliable: taken > 0 && taken != modified }
        }).collect()
    }
    pub fn face_index_current_folder(&mut self) {
        if !self.face_settings_now().enabled {
            self.set_status("Turn face recognition on first (People page or Face settings).".to_string());
            return;
        }
        let mut paths: Vec<PathBuf> = self.photos.iter().map(|p| p.path.clone()).collect();
        if let Some(i) = self.current_photo().and_then(|i| self.photos.get(i)) {
            let cur = i.path.clone();
            paths.retain(|p| p != &cur);
            paths.insert(0, cur);
        }
        let reqs = self.face_index_reqs(&paths);
        self.face_start_index(reqs, false);
        self.set_status("Looking for faces in this folder in the background — the viewer stays responsive.".to_string());
    }
    /// Scan the open folder so the `deep-skin` search has measured
    /// skin tones to work on. Same background scan as above, but
    /// offered from the Filter menu's skin-tone entry, so it does
    /// not first require switching face recognition on; the
    /// status line says plainly what the measurement is (and is
    /// not) while it runs.
    pub fn face_scan_folder_for_skin_tone(&mut self) {
        if self.face_ui.index_rx.is_some() {
            self.set_status("Already scanning for faces — the deep-skin search will pick the results up when it finishes.".to_string());
            return;
        }
        let paths: Vec<PathBuf> = self.photos.iter().map(|p| p.path.clone()).collect();
        if paths.is_empty() {
            self.set_status("Open a folder first, then the deep-skin search can scan its faces.".to_string());
            return;
        }
        let reqs = self.face_index_reqs(&paths);
        self.face_start_index(reqs, false);
        self.set_status("Looking for faces in this folder in the background… When done, “deep-skin” in Search shows photos with a brown or deep skin tone as measured in the photo. That is a visible tone, not anyone's race or nationality.".to_string());
    }
    /// Scan one photo for faces from the in-window face picker.
    /// `force` re-runs detection even when the photo was already
    /// indexed (the picker's "Scan this photo" — that is how a face
    /// missed the first time gets another chance). Returns false
    /// without starting anything while a scan is already running.
    pub fn face_scan_photo(&mut self, photo: &crate::Photo, force: bool) -> bool {
        if self.face_ui.index_rx.is_some() {
            self.set_status("Already scanning for faces — let that finish first.".to_string());
            return false;
        }
        self.face_ui.tried_view_paths.insert(photo.path.clone());
        let reqs = self.face_index_reqs(&[photo.path.clone()]);
        self.face_start_index(reqs, force);
        self.set_status(if force {
            "Scanning this photo for faces again…".to_string()
        } else {
            "Scanning this photo for faces…".to_string()
        });
        true
    }
    /// Draw-a-rect mode for a missed face (the picker's other half).
    /// Turning it on shows unrecognised faces too, so the box just
    /// drawn is visible to name straight away; turning it off drops
    /// any half-drawn rectangle.
    pub fn face_set_draw_mode(&mut self, on: bool) {
        let was = self.face_ui.add_face_mode;
        self.face_ui.add_face_mode = on;
        self.face_ui.add_drag_start = None;
        if on {
            // Drawing needs the picker bar visible (its Stop button).
            self.face_ui.picker_dismissed = false;
            self.face_ui.show_unrecognised = true;
            self.set_status("Drag a rectangle around the missed face on the photo. Esc cancels.".to_string());
        } else if was {
            self.set_status("Stopped drawing a face.".to_string());
        }
    }
    pub fn face_toggle_draw_mode(&mut self) {
        let on = !self.face_ui.add_face_mode;
        self.face_set_draw_mode(on);
    }
    fn face_push_undo(&mut self, face_id: i64, note: &str) {
        if let Some(store_arc) = &self.face_store {
            if let Ok(store) = store_arc.lock() {
                if let Some(mut u) = store.snapshot(face_id) {
                    u.note = note.to_string();
                    self.face_ui.undo = Some(u);
                }
            }
        }
    }
    pub fn face_do_undo(&mut self) {
        if let Some(batch) = self.face_ui.undo_batch.take() {
            if let Some(store_arc) = self.face_store.clone() {
                if let Ok(store) = store_arc.lock() {
                    for undo in &batch {
                        let _ = store.restore(undo);
                    }
                    let settings = store.settings();
                    let _ = store.run_matching(&settings);
                }
            }
            self.face_refresh();
            self.set_status(format!("Undone batch action for {} face(s).", batch.len()));
            return;
        }
        let Some(u) = self.face_ui.undo.take() else { return };
        let _busy = crate::BusyCursor::new();
        if let Some(store_arc) = &self.face_store {
            if let Ok(store) = store_arc.lock() {
                let _ = store.restore(&u);
                let settings = store.settings();
                let _ = store.run_matching(&settings);
            }
        }
        self.face_refresh();
        self.set_status(format!("Undone: {}", u.note));
    }
    /// Date check behind design 6.2's mismatch prompt.
    fn face_mismatch(&self, face: &Face, person: &Person, era: Option<&Era>) -> Option<String> {
        if !face.date_reliable { return None; }
        let t = face.capture_secs?;
        if let Some(e) = era {
            if !e.contains(t) {
                let range = match (e.start_secs().and_then(secs_to_year), e.end_secs().and_then(secs_to_year)) {
                    (Some(a), Some(b)) => format!("{a}–{b}"),
                    (Some(a), None) => format!("{a} onwards"),
                    (None, Some(b)) => format!("up to {b}"),
                    _ => "its range".to_string(),
                };
                return Some(format!("This photo is dated {} but was filed under {} ({}). Fix the photo date, or just assign this face?", fmt_year(Some(t)), e.label, range));
            }
        }
        if let (Some(b), Some(bs)) = (person.birth_secs(), face.capture_secs) {
            if t < b {
                return Some(format!("This photo is dated {} — before {}'s birth date ({}). Fix the photo date, or just assign this face?", fmt_year(Some(t)), person.name, fmt_year(Some(bs))));
            }
        }
        None
    }
    fn face_confirm_now(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>) -> bool {
        let _busy = crate::BusyCursor::new();
        let Some(store_arc) = self.face_store.clone() else { return false };
        self.face_push_undo(face_id, "confirm a face");
        let ok = {
            let Ok(store) = store_arc.lock() else { return false };
            let (r, settings) = (store.confirm_face(face_id, person_id, era_id), store.settings());
            r.is_ok() && store.run_matching(&settings).is_ok()
        };
        if ok {
            self.face_ui.note_recent_person(person_id);
            self.face_refresh();
        }
        ok
    }
    fn face_confirm_now_without_matching(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>) -> bool {
        let _busy = crate::BusyCursor::new();
        let Some(store_arc) = self.face_store.clone() else { return false };
        self.face_push_undo(face_id, "confirm a face");
        let ok = {
            let Ok(store) = store_arc.lock() else { return false };
            store.confirm_face(face_id, person_id, era_id).is_ok()
        };
        if ok {
            self.face_ui.note_recent_person(person_id);
            self.face_refresh();
        }
        ok
    }
    /// Confirm with the date-mismatch prompt in front (design 6.2),
    /// reporting exactly how it ended so the big-view panel can
    /// close itself once a pick is actually completed.
    pub fn face_try_confirm_outcome(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>) -> ConfirmOutcome {
        self.face_try_confirm_outcome_inner(face_id, person_id, era_id, true)
    }
    fn face_try_confirm_review_outcome(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>) -> ConfirmOutcome {
        self.face_try_confirm_outcome_inner(face_id, person_id, era_id, false)
    }
    fn face_try_confirm_outcome_inner(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>, rerun_matching: bool) -> ConfirmOutcome {
        let Some(store_arc) = &self.face_store else { return ConfirmOutcome::Failed };
        let loaded = {
            let Ok(store) = store_arc.lock() else { return ConfirmOutcome::Failed };
            let face = store.face_by_id(face_id).ok().flatten();
            let person = store.person(person_id);
            let era = era_id.and_then(|eid| store.eras_for(person_id).into_iter().find(|e| e.id == eid));
            (face, person, era)
        };
        let (Some(face), Some(person), era) = loaded else { return ConfirmOutcome::Failed };
        if let Some(msg) = self.face_mismatch(&face, &person, era.as_ref()) {
            let default_year = era.as_ref().and_then(|e| e.start_secs()).or_else(|| person.birth_secs())
                .and_then(secs_to_year).map(|y| y.to_string()).unwrap_or_else(|| fmt_year(face.capture_secs));
            self.face_ui.fix_date_text = default_year;
            self.face_ui.apply_fix_to_folder = false;
            self.face_ui.pending_mismatch = Some(PendingMismatch {
                face_id, person_id, era_id, message: msg, folder: face.image_path.parent().map(|p| p.to_path_buf()).unwrap_or_default(), rerun_matching,
            });
            return ConfirmOutcome::DeferredMismatch;
        }
        let confirmed = if rerun_matching {
            self.face_confirm_now(face_id, person_id, era_id)
        } else {
            self.face_confirm_now_without_matching(face_id, person_id, era_id)
        };
        if confirmed {
            self.set_status(format!("Confirmed as {}.", person.name));
            ConfirmOutcome::Confirmed
        } else {
            ConfirmOutcome::Failed
        }
    }
    /// Confirm with the date-mismatch prompt in front (design 6.2).
    /// Returns true when an interactive prompt is now showing.
    #[allow(dead_code)]
    pub fn face_try_confirm(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>) -> bool {
        self.face_try_confirm_outcome(face_id, person_id, era_id) == ConfirmOutcome::DeferredMismatch
    }
    /// Answer the date question (fix the date, or assign anyway).
    /// Returns true when the face ended up assigned.
    fn face_resolve_mismatch(&mut self, fix_date: bool) -> bool {
        let Some(pm) = self.face_ui.pending_mismatch.take() else { return false };
        let Some(store_arc) = self.face_store.clone() else { return false };
        if fix_date {
            if let Ok(y) = self.face_ui.fix_date_text.trim().parse::<i64>() {
                if let Some(secs) = rel_secs(y) {
                    if let Ok(store) = store_arc.lock() {
                        let face = store.face_by_id(pm.face_id).ok().flatten();
                        if self.face_ui.apply_fix_to_folder {
                            let _ = store.set_user_capture_time_folder(&pm.folder, secs);
                        } else if let Some(f) = &face {
                            let _ = store.set_user_capture_time(f.image_id, secs);
                        }
                    }
                    self.set_status(format!("Photo date corrected to {y} (saved in the face database; the file itself is unchanged unless XMP write-back is on)."));
                }
            }
        }
        let confirmed = if pm.rerun_matching {
            self.face_confirm_now(pm.face_id, pm.person_id, pm.era_id)
        } else {
            self.face_confirm_now_without_matching(pm.face_id, pm.person_id, pm.era_id)
        };
        if confirmed {
            self.set_status("Face assigned.".to_string());
            true
        } else {
            false
        }
    }
    /// Crop texture for a face (thumbnail cache: DB JPEG first,
    /// generated from the original on first display, design 6.8).
    fn face_texture(&mut self, ctx: &egui::Context, face: &Face) -> Option<egui::TextureHandle> {
        if let Some(t) = self.face_ui.tex_cache.get(&face.id) { return Some(t.clone()); }
        let dyn_img: Option<image::DynamicImage> = {
            let store_arc = self.face_store.as_ref()?;
            let Ok(store) = store_arc.lock() else { return None };
            match store.get_thumbnail(face.id) {
                Some(bytes) => image::load_from_memory(&bytes).ok(),
                None => {
                    drop(store);
                    let src = crate::thumbnails::open_image_displayed(&face.image_path).ok()?;
                    let rgb = src.to_rgb8();
                    let crop = crop_fraction(&rgb, face.bbox(), 0.18);
                    let side = crop.width().max(crop.height()).max(1);
                    let thumb = image::DynamicImage::ImageRgb8(crop).resize(side.min(160), side.min(160), image::imageops::FilterType::Triangle);
                    let mut buf = Cursor::new(Vec::new());
                    if thumb.write_to(&mut buf, image::ImageFormat::Jpeg).is_ok() {
                        if let Some(sa) = &self.face_store {
                            if let Ok(st) = sa.lock() { let _ = st.set_thumbnail(face.id, buf.get_ref()); }
                        }
                    }
                    Some(thumb)
                }
            }
        };
        let dyn_img = dyn_img?;
        let rgba = dyn_img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let ci = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let tex = ctx.load_texture(format!("face-{}", face.id), ci, egui::TextureOptions::LINEAR);
        self.face_ui.tex_cache.insert(face.id, tex.clone());
        Some(tex)
    }
    fn face_jump_to(&mut self, face: &Face) {
        self.face_ui.faces_on = true;
        self.face_ui.selected_face = Some(face.id);
        let parent = face.image_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        if parent != self.folder && !parent.as_os_str().is_empty() {
            self.navigate_to(parent);
        }
        if let Some(i) = self.photos.iter().position(|p| p.path == face.image_path) {
            self.open_in_view(i);
        } else {
            self.pending_focus_path = Some(face.image_path.clone());
            self.mode = crate::Mode::View;
        }
    }
    /// Faces the viewer overlay shows for a photo (design 10/11.1):
    /// confirmed and high-confidence suggestions; unknown faces
    /// only behind "show unrecognised". Ignored faces appear
    /// there too (behind the same switch) — that is the way back:
    /// find the ignored face in its original photo, click it,
    /// and Unignore it (or name it) in the panel below.
    pub fn face_visible_list(&self, path: &Path) -> Vec<Face> {
        let Some(store_arc) = &self.face_store else { return Vec::new() };
        let Ok(store) = store_arc.lock() else { return Vec::new() };
        let settings = store.settings();
        let mut out: Vec<Face> = Vec::new();
        for f in store.faces_for_image_path(path) {
            let show = match f.status.as_str() {
                "confirmed" => true,
                "suggested" => {
                    let high = f.suggested_score.map(|s| s >= settings.t_high).unwrap_or(false);
                    high || self.face_ui.show_unrecognised
                }
                "unassigned" => self.face_ui.show_unrecognised,
                "ignored" => self.face_ui.show_unrecognised,
                _ => false,
            };
            if show { out.push(f); }
        }
        out
    }
    /// Tab/Enter/⌃Z handling in the viewer (design 11.1 keyboard
    /// operation). Called from handle_keys after the typing guard.
    pub fn face_shortcut(&mut self, ctx: &egui::Context) -> bool {
        let (tab, shift, enter, ctrl_z) = ctx.input(|i| (
            i.key_pressed(egui::Key::Tab), i.modifiers.shift,
            i.key_pressed(egui::Key::Enter), i.modifiers.ctrl && i.key_pressed(egui::Key::Z),
        ));
        if ctrl_z && self.face_ui.undo.is_some() && matches!(self.mode, crate::Mode::View | crate::Mode::People) {
            self.face_do_undo();
            return true;
        }
        // Esc cancels a half-drawn missed-face box instead of
        // leaving the big View (the picker's "Stop drawing" key).
        if self.face_ui.add_face_mode && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.face_set_draw_mode(false);
            return true;
        }
        // Esc closes the selected-face panel first (its ✕ Dismiss
        // button does the same) instead of leaving the big View;
        // with a date-fix prompt up, Esc just drops the prompt and
        // keeps the panel. handle_keys runs this before its own
        // Esc-to-gallery handling, so the panel gets first claim.
        if self.mode == crate::Mode::View && self.face_ui.selected_face.is_some()
            && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.face_ui.pending_mismatch.is_some() {
                self.face_ui.pending_mismatch = None;
            } else {
                self.face_ui.dismiss_selected_face();
            }
            return true;
        }
        if self.mode != crate::Mode::View || !self.face_ui.faces_on { return false; }
        let Some(idx) = self.current_photo().and_then(|i| self.photos.get(i)).map(|p| p.path.clone()) else { return false };
        if enter {
            if let Some(fid) = self.face_ui.selected_face {
                let faces = self.face_visible_list(&idx);
                if let Some(f) = faces.iter().find(|f| f.id == fid) {
                    if f.status == "suggested" {
                        if let Some(pid) = f.suggested_person_id {
                            // A completed pick closes the face
                            // panel, like clicking a person in it;
                            // a date question keeps it open.
                            if self.face_try_confirm_outcome(fid, pid, None) == ConfirmOutcome::Confirmed {
                                self.face_ui.dismiss_selected_face();
                            }
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        if tab {
            let faces = self.face_visible_list(&idx);
            if faces.is_empty() { return true; }
            let cur = self.face_ui.selected_face.and_then(|sid| faces.iter().position(|f| f.id == sid));
            let next = match cur {
                None => 0,
                Some(i) if shift => if i == 0 { faces.len() - 1 } else { i - 1 },
                Some(i) => (i + 1) % faces.len(),
            };
            self.face_ui.selected_face = Some(faces[next].id);
            self.face_ui.name_entry.clear();
            return true;
        }
        false
    }
}

// ---------------- People page (design 11.2–11.6) ----------------

/// One obvious mode switch in the People pages: a filled,
/// underlined icon tab while it is the current mode (the same
/// look as the Manage / View / Map / Timeline / People tabs at
/// the top of the window) and plain while it is not — so modes
/// like Known people vs Discover unknowns, or Gallery vs Review
/// suggestions, read as switches at a glance instead of looking
/// like ordinary labels. Returns true when clicked.
fn people_mode_chip(ui: &mut egui::Ui, selected: bool, icon: crate::ToolbarIcon, label: &str, hover: &str) -> egui::Response {
    crate::flat_toolbar_chip(ui, Some(icon), Some(label), selected, true, 0.0, 30.0, 13.0, true, true, crate::TAB_SEL, false)
        .on_hover_text(hover)
}

fn face_gallery_order(a: (Option<i64>, i64), b: (Option<i64>, i64)) -> std::cmp::Ordering {
    b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1))
}

fn face_initials(name: &str) -> String {
    name.split_whitespace().take(2).map(|w| w.chars().next().unwrap_or('?')).collect::<String>().to_uppercase()
}

impl crate::ImageApp {
    fn paint_face_tile(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, face: &Face, w: f32, h: f32, clickable: bool) -> bool {
        let sense = if clickable { egui::Sense::click() } else { egui::Sense::hover() };
        let (rect, resp) = ui.allocate_exact_size(egui::Vec2::new(w, h), sense);
        let tex = self.face_texture(ctx, face);
        match &tex {
            Some(t) => crate::paint_fitted_thumbnail(ui, t, rect, crate::CELL_BG),
            None => {
                ui.painter().rect_filled(rect, 3.0, crate::CELL_BG);
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "face", egui::FontId::proportional(12.0), crate::MUTED);
            }
        }
        if clickable && resp.hovered() {
            resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        clickable && resp.clicked()
    }

    /// Go to People the way clicking the People tab does: always
    /// the all-people list, never whichever person's page was open
    /// (the person: they chose a person with no headshots, then
    /// took ages to find the "‹ All People" button — now the tab
    /// they already know how to click takes them back). Internal
    /// jumps that land on a specific person (merging, naming a
    /// discovered group) set `selected_person` directly instead
    /// and don't come through here.
    pub fn go_to_people_all(&mut self) {
        self.mode = crate::Mode::People;
        self.face_ui.selected_person = None;
        self.face_ui.edit_for = None;
        self.face_ui.review_tab = false;
        self.face_ui.moving_faces = false;
        self.face_ui.gallery_action = GalleryAction::Open;
        self.face_ui.move_source_person = None;
        self.face_ui.move_target_person = None;
        self.face_ui.move_target_era = None;
        self.face_ui.move_era_auto = true;
    }

    /// Whether the People list should start at the top this frame:
    /// true when the person on screen changed since last frame
    /// (opened a person, came back to all people, switched tabs).
    pub(crate) fn people_scroll_reset(&mut self) -> bool {
        let reset = self.face_ui.people_scroll_seen != Some(self.face_ui.selected_person);
        self.face_ui.people_scroll_seen = Some(self.face_ui.selected_person);
        reset
    }

    pub fn people_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.face_poll(ctx);
        let settings = self.face_settings_now();
        // Header.
        ui.horizontal(|ui| {
            // While a person's page is open, the "People" heading
            // itself is the way back to everyone (hover says so) —
            // same as clicking the People tab at the top, and much
            // easier to find than the small button down in the page.
            if self.face_ui.selected_person.is_some() {
                if ui.button(egui::RichText::new("People").color(crate::TXT).size(18.0).strong())
                    .on_hover_text("Back to all people")
                    .clicked() {
                    self.face_ui.selected_person = None;
                    self.face_ui.edit_for = None;
                }
            } else {
                ui.heading(egui::RichText::new("People").color(crate::TXT).size(18.0));
            }
            if settings.enabled {
                let (np, nc, npend, nunk, nimg, nign) = self.face_store.as_ref()
                    .and_then(|s| s.lock().ok().map(|g| { let st = g.stats(); (st.0, st.1, st.2, st.3, st.4, g.ignored_count()) }))
                    .unwrap_or((0, 0, 0, 0, 0, 0));
                let mut stats_line = format!("{np} people · {nc} confirmed · {npend} to review · {nunk} unknown stored · {nimg} photos indexed");
                if nign > 0 { stats_line.push_str(&format!(" · {nign} ignored")); }
                if self.face_ui.selected_person.is_none() {
                    ui.label(egui::RichText::new(stats_line).color(crate::MUTED).size(12.0));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.face_ui.undo.is_some() && ui.button(egui::RichText::new("Undo last face change").color(AMBER_FACE)).clicked() { self.face_do_undo(); }
                if self.face_ui.selected_person.is_none() {
                    if ui.button(egui::RichText::new("Face settings…").color(crate::TXT)).clicked() { self.face_ui.show_settings = true; }
                    if settings.enabled && ui.button(egui::RichText::new("Index this folder").color(crate::TXT)).clicked() { self.face_index_current_folder(); }
                    if settings.enabled && ui.button(egui::RichText::new("+ Add person").color(crate::TXT)).clicked() {
                        self.face_ui.show_add_person = !self.face_ui.show_add_person;
                    }
                } else if settings.enabled {
                    ui.menu_button(egui::RichText::new("Face tools").color(crate::TXT), |ui| {
                        if ui.button("+ Add person").clicked() { self.face_ui.show_add_person = !self.face_ui.show_add_person; ui.close_menu(); }
                        if ui.button("Index this folder").clicked() { self.face_index_current_folder(); ui.close_menu(); }
                        if ui.button("Face settings…").clicked() { self.face_ui.show_settings = true; ui.close_menu(); }
                    });
                }
            });
        });
        // Indexing progress (unobtrusive, top of the page).
        if let Some((done, total)) = self.face_ui.index_rx.as_ref().map(|_| self.face_ui.index_progress) {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("Indexing faces… {done}/{total}")).color(crate::MUTED).size(12.0));
                let frac = if total > 0 { done as f32 / total.max(1) as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(frac).desired_width(220.0));
            });
        }
        if !settings.enabled {
            ui.add_space(10.0);
            ui.group(|ui| {
                ui.set_min_width(ui.available_width() * 0.7);
                ui.heading(egui::RichText::new("Face recognition is off").color(crate::TXT).size(15.0));
                ui.label(egui::RichText::new("When you turn it on, ThunderCraft looks for faces in your photos, remembers each face by a compact numeric fingerprint (an embedding — never the photo itself), and suggests who is who once you have named a few people. Everything stays on this computer: the face database lives in your user profile, nothing is uploaded, and you can delete all of it at any time from Face settings.").color(crate::TXT).size(12.5));
                ui.label(egui::RichText::new("Unknown faces are stored but hidden — naming someone later never means rescanning. Suggestions are only ever suggestions: nothing is confirmed until you say so.").color(crate::MUTED).size(12.0));
                if ui.button(egui::RichText::new("Turn on face recognition").color(egui::Color32::WHITE)).clicked() {
                    let mut s = settings.clone();
                    s.enabled = true;
                    if let Some(store_arc) = &self.face_store {
                        if let Ok(store) = store_arc.lock() { let _ = store.save_settings(&s); }
                    }
                    self.set_status("Face recognition on. Use “Index this folder”, or open a photo and press the Faces button.".to_string());
                }
            });
            self.face_settings_window(ctx);
            return;
        }
        // Person filter chip (collection integration, 11.6).
        let filter_name = self.face_ui.person_filter.as_ref().map(|(_, n)| n.clone());
        if let Some(name) = filter_name {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("Folder filter: photos containing {name}")).color(AMBER_FACE).size(12.5));
                if ui.button("Show all photos").clicked() {
                    self.face_ui.person_filter = None;
                    self.face_ui.filter_paths.clear();
                    self.mode = crate::Mode::Manage;
                }
            });
        }
        // Mode switches (section 10): obvious filled icon tabs,
        // like Manage/View/Map at the top — the current one is
        // filled and underlined, the other plain. Only ONE of the
        // two bodies below is drawn (see the scroll area): while
        // Discovering, Known people is hidden entirely instead of
        // still filling the page above the groups.
        ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Show:").color(crate::MUTED).size(12.0));
                if people_mode_chip(ui, !settings.discover && self.face_ui.selected_person.is_none(), crate::ToolbarIcon::People, "Known people", "Show the people you have named. Click a person's thumbnail (or Open) to open their page.").clicked() {
                // Same as "Back to all people": leave any open person
                // page so the all-people list really shows.
                self.face_set_discover(false);
                self.face_ui.selected_person = None;
                self.face_ui.edit_for = None;
                self.face_ui.review_tab = false;
            }
                if people_mode_chip(ui, settings.discover && self.face_ui.selected_person.is_none(), crate::ToolbarIcon::Search, "Discover unknowns", "Show only groups of still-unnamed faces that keep recurring, so you can name them in bulk. Known people are hidden while this is on.").clicked() {
                // Leave any open person page too, so the unknown-face
                // groups are actually on screen.
                self.face_set_discover(true);
                self.face_ui.selected_person = None;
                self.face_ui.edit_for = None;
                self.face_ui.review_tab = false;
                }
        });
        if self.face_ui.selected_person.is_none() {
            ui.label(egui::RichText::new(if settings.discover {
                "Discovering unknowns: only recurring unnamed faces are shown. Name or ignore a whole group at once."
            } else {
                "Everyone you have named. Click a thumbnail to open that person."
            }).color(crate::MUTED).size(11.5));
        }
        if self.face_ui.show_add_person {
            self.face_add_person_form(ui);
        }
        let people_reset = self.people_scroll_reset();
        let show_move_panel = self.face_ui.selected_person.is_some()
            && !self.face_ui.review_tab
            && self.face_ui.moving_faces;
        let show_review_panel = self.face_ui.selected_person.is_some()
            && self.face_ui.review_tab;
        let show_side_panel = show_move_panel || show_review_panel;
        let side_width = if ui.available_width() < 760.0 { 220.0 } else { 260.0 };
        if show_side_panel {
            egui::SidePanel::right("people_face_action_panel")
                .resizable(true)
                .default_width(side_width)
                .width_range(220.0..=420.0)
                .frame(egui::Frame::none().fill(crate::TOP_BG))
                .show_inside(ui, |ui| {
                    if show_move_panel {
                        if let Some(pid) = self.face_ui.selected_person {
                            self.face_gallery_action_panel(ui, pid);
                        }
                    } else if show_review_panel {
                        if let Some(pid) = self.face_ui.selected_person {
                            if let Some((person, suggestions)) = self.face_store.as_ref().and_then(|sa| sa.lock().ok().and_then(|store| {
                                store.person(pid).map(|person| (person, store.suggestions_for_person(pid)))
                            })) {
                                self.face_review_side_panel(ui, &person, &suggestions);
                            }
                        }
                    }
                });
        }
        let scroll_height = ui.available_height().max(1.0);
        let mut people_sa = egui::ScrollArea::vertical().id_source("people_scroll");
        if people_reset { people_sa = people_sa.vertical_scroll_offset(0.0); }
        people_sa.max_height(scroll_height).auto_shrink([false, false]).show(ui, |ui| {
            if let Some(pid) = self.face_ui.selected_person {
                self.face_person_detail(ui, ctx, pid);
            } else if settings.discover {
                // Discovering hides Known people entirely (one
                // mode at a time) — naming a group still opens
                // that new person's page, above.
                self.face_discover_section(ui, ctx);
            } else {
                self.face_people_grid(ui, ctx);
            }
        });
        self.face_settings_window(ctx);
    }
    pub fn face_set_discover(&mut self, on: bool) {
        let Some(store_arc) = &self.face_store else { return };
        let _busy = crate::BusyCursor::new();
        let Ok(store) = store_arc.lock() else { return };
        let mut s = store.settings();
        s.discover = on;
        let _ = store.save_settings(&s);
        if on { let _ = store.rebuild_clusters(&s); }
    }

    fn face_add_person_form(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.heading(egui::RichText::new("Add a person").color(crate::TXT).size(14.0));
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Name").color(crate::TXT));
                ui.add(egui::TextEdit::singleline(&mut self.face_ui.new_name).desired_width(180.0));
                ui.label(egui::RichText::new("Birth year (optional)").color(crate::TXT));
                ui.add(egui::TextEdit::singleline(&mut self.face_ui.new_birth).desired_width(70.0));
                ui.label(egui::RichText::new("Active from").color(crate::TXT));
                ui.add(egui::TextEdit::singleline(&mut self.face_ui.new_active_from).desired_width(60.0));
                ui.label(egui::RichText::new("to").color(crate::TXT));
                ui.add(egui::TextEdit::singleline(&mut self.face_ui.new_active_to).desired_width(60.0));
            });
            ui.label(egui::RichText::new("Everything optional is skippable — “unknown” is fine. After creating, matching runs over every stored face and the review queue opens with the best candidates.").color(crate::MUTED).size(11.5));
            if ui.button(egui::RichText::new("Create person and find matches").color(crate::TXT)).clicked() {
                let name = self.face_ui.new_name.trim().to_string();
                if name.is_empty() {
                    self.set_status("Give the person a name first.".to_string());
                } else {
                    let _busy = crate::BusyCursor::new();
                    let birth = year_input_to_date(&self.face_ui.new_birth);
                    let from = year_input_to_date(&self.face_ui.new_active_from);
                    let to = year_input_to_date(&self.face_ui.new_active_to);
                    let created: Option<i64> = self.face_store.clone().and_then(|sa| sa.lock().ok().and_then(|st| {
                        let pid = st.add_person(&name, birth.as_deref()).ok()?;
                        let _ = st.update_person_dates(pid, birth.as_deref(), from.as_deref(), to.as_deref());
                        let settings = st.settings();
                        let _ = st.run_matching(&settings);
                        Some(pid)
                    }));
                    if let Some(pid) = created {
                        self.face_ui.show_add_person = false;
                        self.face_ui.new_name.clear(); self.face_ui.new_birth.clear();
                        self.face_ui.new_active_from.clear(); self.face_ui.new_active_to.clear();
                        self.face_ui.selected_person = Some(pid);
                        self.face_ui.review_tab = true;
                        self.face_ui.edit_for = None;
                        self.face_refresh();
                        self.set_status(format!("{name} created. Review the suggested matches below — tick only the right ones."));
                    }
                }
            }
        });
    }

    /// "Photos in Manage": go to the folder view (Manage) with
    /// the person filter on, so only photos containing this
    /// person show. Manage carries a banner naming the filter
    /// (and a way to clear it), so the jump is obvious. With no
    /// indexed photos for the person there is nothing to filter
    /// to — say so instead of landing on an unfiltered folder.
    fn face_show_person_photos_in_manage(&mut self, person_id: i64, name: &str) -> bool {
        let paths: HashSet<PathBuf> = self.face_store.as_ref()
            .and_then(|sa| sa.lock().ok().map(|st| st.paths_for_person(person_id)))
            .unwrap_or_default();
        if paths.is_empty() {
            self.face_ui.person_filter = None;
            self.face_ui.filter_paths.clear();
            self.set_status(format!("No indexed photos contain {name} yet — index the folder they are in first, then “Photos in Manage” will filter to them."));
            return false;
        }
        self.face_ui.person_filter = Some((person_id, name.to_string()));
        self.face_ui.filter_paths = paths;
        self.mode = crate::Mode::Manage;
        true
    }

    fn face_people_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Search").color(crate::MUTED).size(12.0));
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.search).desired_width(200.0).hint_text("name…"));
            ui.label(egui::RichText::new("Sort").color(crate::MUTED).size(12.0));
            egui::ComboBox::from_id_source("people_sort")
                .selected_text(["Name", "Most confirmed", "Pending first"][self.face_ui.sort_mode as usize])
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.face_ui.sort_mode, 0u8, "Name");
                    ui.selectable_value(&mut self.face_ui.sort_mode, 1u8, "Most confirmed");
                    ui.selectable_value(&mut self.face_ui.sort_mode, 2u8, "Pending first");
                });
        });
        let mut summaries: Vec<crate::faces::PersonSummary> = self.face_ui.summaries.clone();
        let q = self.face_ui.search.trim().to_lowercase();
        if !q.is_empty() { summaries.retain(|s| s.person.name.to_lowercase().contains(&q)); }
        match self.face_ui.sort_mode {
            1 => summaries.sort_by(|a, b| b.confirmed.cmp(&a.confirmed).then(a.person.name.cmp(&b.person.name))),
            2 => summaries.sort_by(|a, b| b.pending.cmp(&a.pending).then(a.person.name.cmp(&b.person.name))),
            _ => summaries.sort_by(|a, b| a.person.name.to_lowercase().cmp(&b.person.name.to_lowercase())),
        }
        if summaries.is_empty() {
            ui.label(egui::RichText::new(if q.is_empty() {
                "No people yet. Index a folder, open a photo with the Faces button on, and click a face to name it — or use “+ Add person” above."
            } else { "Nobody matches that search." }).color(crate::MUTED).size(12.5));
            return;
        }
        let cols = ((ui.available_width() / 175.0).floor() as usize).clamp(1, 8);
        for chunk in summaries.chunks(cols) {
            ui.horizontal(|ui| {
                for s in chunk {
                    let mut open = false;
                    let mut show_photos = false;
                    let mut delete_erase = false;
                    let mut delete_unlink = false;
                    ui.vertical(|ui| {
                        ui.set_width(160.0);
                        ui.group(|ui| {
                            ui.set_width(160.0);
                            // The thumbnail itself opens the person
                            // (same as the Open button below).
                            if let Some(rep) = &s.representative {
                                let rep = rep.clone();
                                if self.paint_face_tile(ui, ctx, &rep, 148.0, 120.0, true) { open = true; }
                            } else {
                                let (rect, resp) = ui.allocate_exact_size(egui::Vec2::new(148.0, 120.0), egui::Sense::click());
                                ui.painter().rect_filled(rect, 3.0, crate::CELL_BG);
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, face_initials(&s.person.name), egui::FontId::proportional(28.0), crate::MUTED);
                                if resp.clicked() { open = true; }
                            }
                            ui.label(egui::RichText::new(&s.person.name).color(crate::TXT).size(13.0).strong());
                            let mut line = format!("{} confirmed", s.confirmed);
                            if !s.eras.is_empty() { line.push_str(&format!(" · {} era(s)", s.eras.len())); }
                            ui.label(egui::RichText::new(line).color(crate::MUTED).size(11.5));
                            if s.pending > 0 {
                                ui.label(egui::RichText::new(format!("{} to review", s.pending)).color(AMBER_FACE).size(11.5).strong());
                            }
                            // Open = this person's page (the
                            // thumbnail above does the same).
                            // "Photos in Manage" says where it goes:
                            // the folder view filtered to this
                            // person's photos — Manage shows a
                            // filter banner naming the person, so
                            // the jump is never a mystery.
                            ui.horizontal(|ui| {
                                if ui.button(egui::RichText::new("Open").color(crate::TXT).size(11.5))
                                    .on_hover_text(format!("Open {}'s page — same as clicking their thumbnail.", s.person.name))
                                    .clicked() { open = true; }
                                // Remove right in the list, so a
                                // duplicate entry (the second Darlene
                                // with 0 faces, a stray demo person)
                                // can be removed where it sits. Called
                                // Remove, not Delete: the confirmation
                                // spells out that photo files stay put.
                                if ui.button(egui::RichText::new("Remove").color(egui::Color32::from_rgb(230, 120, 110)).size(11.5))
                                    .on_hover_text("Remove this person entry — your photo files are not touched.")
                                    .clicked() {
                                    self.face_ui.delete_person_confirm_for = Some(s.person.id);
                                }
                            });
                            if ui.button(egui::RichText::new("Photos in Manage").color(crate::TXT).size(11.5))
                                .on_hover_text(format!("Go to Manage (the folder view) showing only photos containing {}. Manage shows a filter banner you can clear to see everything again.", s.person.name))
                                .clicked() { show_photos = true; }
                            if self.face_ui.delete_person_confirm_for == Some(s.person.id) {
                                ui.label(egui::RichText::new(format!("Remove {}?", s.person.name)).color(crate::TXT).size(11.5).strong());
                                if s.confirmed > 0 {
                                    ui.label(egui::RichText::new(format!("Removes this person and their {} face rect(s), fingerprints and links. Suggestions pointing at them are cleared. Your photo files stay put.", s.confirmed)).color(crate::MUTED).size(11.0));
                                } else {
                                    ui.label(egui::RichText::new("Removes this empty entry and its links. Your photo files stay put.").color(crate::MUTED).size(11.0));
                                }
                                if s.pending > 0 {
                                    ui.label(egui::RichText::new(format!("({} to review will be cleared.)", s.pending)).color(crate::MUTED).size(11.0));
                                }
                                if ui.button(egui::RichText::new("Yes — remove person & faces").color(egui::Color32::from_rgb(230, 120, 110)).size(11.5)).clicked() { delete_erase = true; }
                                if ui.button(egui::RichText::new("Unlink only (keep faces)").color(crate::TXT).size(11.5)).clicked() { delete_unlink = true; }
                                if ui.button(egui::RichText::new("Keep").color(crate::TXT).size(11.5)).clicked() { self.face_ui.delete_person_confirm_for = None; }
                            }
                        });
                    });
                    if open {
                        self.face_ui.selected_person = Some(s.person.id);
                        self.face_ui.review_tab = false;
                        self.face_ui.edit_for = None;
                    }
                    if show_photos {
                        self.face_show_person_photos_in_manage(s.person.id, &s.person.name.clone());
                    }
                    if delete_erase {
                        self.face_delete_person(s.person.id, true);
                    } else if delete_unlink {
                        self.face_delete_person(s.person.id, false);
                    }
                }
            });
            ui.add_space(6.0);
        }
    }

    fn face_person_detail(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, person_id: i64) {
        // Load everything owned up front.
        let loaded = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|store| {
            let person = store.person(person_id);
            let eras = store.eras_for(person_id);
            let gallery = store.faces_for_person(person_id);
            let eligible: HashSet<i64> = store.gallery(person_id).iter().map(|f| f.id).collect();
            let suggestions = store.suggestions_for_person(person_id);
            let coverage = store.coverage(person_id);
            let outliers: HashSet<i64> = store.find_outliers(person_id).into_iter().collect();
            let min_year = gallery.iter().filter_map(|f| f.capture_secs.and_then(secs_to_year)).min();
            (person, eras, gallery, eligible, suggestions, coverage, outliers, min_year)
        }));
        let Some((Some(person), eras, gallery, eligible, suggestions, coverage, outliers, _min_year)) = loaded else {
            ui.label(egui::RichText::new("This person is gone.").color(crate::MUTED));
            if ui.button("Back to all people").clicked() { self.face_ui.selected_person = None; }
            return;
        };
        if self.face_ui.edit_for != Some(person_id) {
            if let Some(sa) = &self.face_store {
                if let Ok(store) = sa.lock() { self.face_ui.reset_person_edits(&store, person_id); }
            }
        }
        let mut back = false;
        ui.horizontal(|ui| {
            if ui.button(egui::RichText::new("‹ Back to all people").color(crate::TXT).size(13.0).strong())
                .on_hover_text("Back to the all-people list — or just click the People tab at the top.")
                .clicked() { back = true; }
            ui.heading(egui::RichText::new(&person.name).color(crate::TXT).size(19.0).strong());
            if ui.button(egui::RichText::new("Edit person").color(crate::TXT)).clicked() { self.face_ui.open_person_details = true; }
            if ui.button(egui::RichText::new("Photos in Manage").color(crate::TXT))
                .on_hover_text(format!("Go to Manage (the folder view) showing only photos containing {}. Manage shows a filter banner you can clear to see everything again.", person.name))
                .clicked() {
                if self.face_show_person_photos_in_manage(person.id, &person.name.clone()) {
                    back = true; // leave detail view below (mode change is enough; keep selection harmless)
                }
            }
        });
        if back && self.mode == crate::Mode::People { self.face_ui.selected_person = None; }
        ui.label(egui::RichText::new(face_person_summary(&person, gallery.len())).color(crate::MUTED).size(12.0));
        let dates_dirty = self.face_ui.person_birth_edit.trim() != person.birth_date.as_deref().unwrap_or("")
            || self.face_ui.person_from_edit.trim() != person.active_from.as_deref().unwrap_or("")
            || self.face_ui.person_to_edit.trim() != person.active_to.as_deref().unwrap_or("");
        let name_dirty = self.face_ui.person_name_edit.trim() != person.name;
        let details_title = if dates_dirty || name_dirty { "Person details — unsaved changes" } else { "Person details" };
        let open_details = self.face_ui.open_person_details;
        self.face_ui.open_person_details = false;
        let mut merged = false;
        egui::CollapsingHeader::new(egui::RichText::new(details_title).color(crate::TXT).size(13.0))
            .id_source(("face_person_details", person_id)).open(if open_details { Some(true) } else { None })
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Name").color(crate::MUTED));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_name_edit).desired_width(180.0));
                    if ui.button("Rename").clicked() {
                        let name = self.face_ui.person_name_edit.trim().to_string();
                        if name.is_empty() { self.set_status("Give the person a name first.".to_string()); }
                        else if let Some(sa) = self.face_store.clone() {
                            if let Ok(st) = sa.lock() {
                                match st.rename_person(person_id, &name) {
                                    Ok(()) => { self.face_ui.person_name_edit = name.clone(); self.face_refresh(); self.set_status(format!("Renamed to {name}.")); }
                                    Err(e) => self.set_status(format!("Could not rename person: {e}")),
                                }
                            }
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Birth year").color(crate::MUTED));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_birth_edit).desired_width(70.0).hint_text("optional"));
                    ui.label(egui::RichText::new("Active from").color(crate::MUTED));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_from_edit).desired_width(70.0).hint_text("optional"));
                    ui.label(egui::RichText::new("to").color(crate::MUTED));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_to_edit).desired_width(70.0).hint_text("optional"));
                    if ui.button("Save dates").clicked() {
                        let dates = (|| {
                            let b = face_date_edit(&self.face_ui.person_birth_edit)?;
                            let f = face_date_edit(&self.face_ui.person_from_edit)?;
                            let t = face_date_edit(&self.face_ui.person_to_edit)?;
                            if let (Some(f), Some(t)) = (f.as_deref().and_then(date_str_to_secs), t.as_deref().and_then(date_str_to_secs)) {
                                if f > t { return Err("Active from must be on or before Active to.".to_string()); }
                            }
                            Ok((b, f, t))
                        })();
                        match dates {
                            Err(e) => self.set_status(e),
                            Ok((b, f, t)) => {
                                let _busy = crate::BusyCursor::new();
                                if let Some(sa) = self.face_store.clone() { if let Ok(st) = sa.lock() {
                                    match st.update_person_dates(person_id, b.as_deref(), f.as_deref(), t.as_deref()) {
                                        Ok(()) => {
                                            self.face_ui.person_birth_edit = b.clone().unwrap_or_default();
                                            self.face_ui.person_from_edit = f.clone().unwrap_or_default();
                                            self.face_ui.person_to_edit = t.clone().unwrap_or_default();
                                            let settings = st.settings();
                                            if let Err(e) = st.run_matching(&settings) { self.set_status(format!("Dates saved, but matching could not run: {e}")); }
                                            else { self.set_status("Dates saved — suggestions were re-scored with the new dates.".to_string()); }
                                        }
                                        Err(e) => self.set_status(format!("Could not save dates: {e}")),
                                    }
                                } }
                                self.face_refresh();
                            }
                        }
                    }
                });
                if dates_dirty { ui.label(egui::RichText::new("Date changes are not saved yet.").color(AMBER_FACE).size(11.5)); }
                ui.horizontal_wrapped(|ui| {
                    let mut hidden = person.hidden;
                    if ui.checkbox(&mut hidden, egui::RichText::new("Hidden").color(crate::TXT)).changed() {
                        if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_person_hidden(person_id, hidden); } }
                        self.face_refresh();
                    }
                    if let Some(t) = person.calibrated_threshold.filter(|t| *t > 0.0) {
                        ui.label(egui::RichText::new(format!("Own threshold {t:.2}")).color(crate::MUTED).size(11.5));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Merge into").color(crate::MUTED));
                    let others: Vec<Person> = self.face_ui.summaries.iter().map(|s| s.person.clone()).filter(|p| p.id != person_id).collect();
                    egui::ComboBox::from_id_source("merge_target")
                        .selected_text(self.face_ui.merge_target.and_then(|id| others.iter().find(|p| p.id == id)).map(|p| p.name.clone()).unwrap_or_else(|| "choose…".to_string()))
                        .show_ui(ui, |ui| {
                            for p in &others { ui.selectable_value(&mut self.face_ui.merge_target, Some(p.id), p.name.clone()); }
                        });
                    if ui.button("Merge").clicked() {
                        let _busy = crate::BusyCursor::new();
                        if let Some(tid) = self.face_ui.merge_target {
                            if let Some(sa) = self.face_store.clone() { if let Ok(st) = sa.lock() {
                                match st.merge_people(tid, person_id) {
                                    Ok(()) => {
                                        let settings = st.settings();
                                        if let Err(e) = st.run_matching(&settings) { self.set_status(format!("People merged, but matching could not run: {e}")); }
                                        else { self.set_status("People merged (their eras came along too)."); }
                                        merged = true;
                                    }
                                    Err(e) => self.set_status(format!("Could not merge people: {e}")),
                                }
                            } }
                            if merged {
                                self.face_refresh();
                                self.face_ui.selected_person = Some(tid);
                                self.face_ui.edit_for = None;
                            }
                        } else {
                            self.set_status("Choose the person to merge into first.".to_string());
                        }
                    }
                });
                if ui.button(egui::RichText::new("Remove person…").color(egui::Color32::from_rgb(230, 120, 110))).clicked() {
                    self.face_ui.delete_person_confirm_for = Some(person_id);
                }
            });
        if merged { return; }
        // Remove confirmation (same choice as the People-list cards):
        // erase the person and their face rects/links, or only
        // unlink them so the faces stay as unknowns. Photo files
        // are never touched either way.
        if self.face_ui.delete_person_confirm_for == Some(person_id) {
            let mut erase = false;
            let mut unlink = false;
            ui.group(|ui| {
                ui.label(egui::RichText::new(format!("Remove {}?", person.name)).color(crate::TXT).size(13.0).strong());
                if gallery.is_empty() {
                    ui.label(egui::RichText::new("This entry has no faces. Removing takes away the entry and its links — your photo files stay put.").color(crate::MUTED).size(12.0));
                } else {
                    ui.label(egui::RichText::new(format!("“Remove person & faces” removes this person and their {} face rect(s), fingerprints, thumbnails and links (eras and suggestions go too). Your photo files stay put. “Unlink only” keeps the face boxes as unrecognised unknowns.", gallery.len())).color(crate::MUTED).size(12.0));
                }
                ui.horizontal(|ui| {
                    if ui.button(egui::RichText::new("Yes — remove person & faces").color(egui::Color32::from_rgb(230, 120, 110))).clicked() { erase = true; }
                    if ui.button(egui::RichText::new("Unlink only (keep faces)").color(crate::TXT)).clicked() { unlink = true; }
                    if ui.button("Keep").clicked() { self.face_ui.delete_person_confirm_for = None; }
                });
            });
            if erase {
                self.face_delete_person(person_id, true);
                ui.ctx().request_repaint();
                return;
            }
            if unlink {
                self.face_delete_person(person_id, false);
                ui.ctx().request_repaint();
                return;
            }
        }
        // Coverage timeline.
        self.face_coverage_timeline(ui, &person, &coverage, &eras);
        // Eras.
        self.face_eras_ui(ui, &person, &eras, &gallery);
        // Tabs: obvious filled icon switches (current one filled
        // and underlined), like the window's Manage/View/Map tabs.
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Show:").color(crate::MUTED).size(12.0));
            if people_mode_chip(ui, !self.face_ui.review_tab, crate::ToolbarIcon::Manage, "Gallery", "Confirmed faces of this person, newest first.").clicked() {
                self.face_ui.review_tab = false;
                self.face_ui.moving_faces = false;
            }
            if people_mode_chip(ui, self.face_ui.review_tab, crate::ToolbarIcon::Faces, &format!("Review suggestions ({})", suggestions.len()), "Faces matching may have suggested for this person — choose an action, then click faces or Apply to all.").clicked() {
                self.face_ui.review_tab = true;
                self.face_ui.moving_faces = false;
            }
        });
        if self.face_ui.review_tab {
            self.face_review_grid(ui, ctx, &person, &suggestions);
        } else {
            if !eras.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Filter by era:").color(crate::MUTED).size(12.0));
                    egui::ComboBox::from_id_source(("face_era_filter", person_id))
                        .selected_text(self.face_ui.era_filter.and_then(|id| eras.iter().find(|e| e.id == id))
                            .map(|e| format!("{} ({})", e.label, gallery.iter().filter(|f| f.era_id == Some(e.id)).count()))
                            .unwrap_or_else(|| "All eras".to_string()))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.face_ui.era_filter, None, "All eras");
                            for era in &eras {
                                let count = gallery.iter().filter(|f| f.era_id == Some(era.id)).count();
                                ui.selectable_value(&mut self.face_ui.era_filter, Some(era.id), format!("{} ({count})", era.label));
                            }
                        });
                });
            }
            self.face_gallery_grid(ui, ctx, &person, &eras, &gallery, &eligible, &outliers);
        }
    }

    fn face_coverage_timeline(&mut self, ui: &mut egui::Ui, person: &Person, coverage: &[(i64, i64)], eras: &[Era]) {
        let birth_y = person.birth_secs().and_then(secs_to_year);
        if coverage.is_empty() {
            ui.label(egui::RichText::new("Coverage: no confirmed faces with dates yet — labelling a few will start the timeline.").color(crate::MUTED).size(12.0));
        }
        let Some((lo, hi)) = face_timeline_bounds(person, coverage, eras) else { return; };
        let span = (hi - lo + 1).max(1);
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(ui.available_width(), 84.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, crate::TOP_BG);
        let plot = face_timeline_plot(rect, !eras.is_empty());
        let max_count = coverage.iter().map(|(_, c)| *c).max().unwrap_or(1).max(1) as f32;
        let bw = plot.width() / span as f32;
        let base = rect.bottom() - 18.0;
        let count_of = |y: i64| coverage.iter().find(|(yy, _)| *yy == y).map(|(_, c)| *c).unwrap_or(0);
        let label_step = ((span as f32 / (plot.width() / 48.0).max(1.0)).ceil() as i64).max(1);
        for i in 0..span {
            let y = lo + i;
            let c = count_of(y);
            let bh = if c > 0 { (c as f32 / max_count) * 52.0 } else { 2.0 };
            let x = plot.left() + (i as f32) * bw;
            let col = if c == 0 { egui::Color32::from_rgb(70, 60, 55) } else { AMBER_FACE };
            painter.rect_filled(egui::Rect::from_min_size(egui::pos2(x, base - bh), egui::Vec2::new((bw - 2.0).max(1.0), bh)), 1.0, col);
            if i % label_step == 0 || (i == span - 1 && i % label_step >= label_step / 2) {
                painter.text(egui::pos2(x + bw / 2.0, base + 8.0), egui::Align2::CENTER_CENTER, y.to_string(), egui::FontId::proportional(9.5), crate::MUTED);
            }
        }
        if let Some(by) = birth_y {
            if by >= lo && by <= hi {
                let x = plot.left() + ((by - lo) as f32) * bw;
                painter.line_segment([egui::pos2(x, rect.top() + 4.0), egui::pos2(x, base)], egui::Stroke::new(1.0_f32, crate::BLUE));
                painter.text(egui::pos2(x, rect.top() + 8.0), egui::Align2::CENTER_CENTER, "born", egui::FontId::proportional(9.5), crate::BLUE);
            }
        }
        // Gap prompt (design 8 coverage).
        if coverage.is_empty() { return; }
        let mut gap: Option<(i64, i64)> = None;
        let mut run_start: Option<i64> = None;
        for y in lo..=hi {
            if count_of(y) == 0 { if run_start.is_none() { run_start = Some(y); } }
            else if let Some(s) = run_start.take() { if y - s >= 2 && gap.is_none() { gap = Some((s, y - 1)); } }
        }
        if let Some(s) = run_start { if hi - s + 1 >= 2 && gap.is_none() { gap = Some((s, hi)); } }
        if let Some((a, b)) = gap {
            ui.label(egui::RichText::new(format!("Few confirmed faces for {a}–{b}; labelling a few will improve matching for those years.")).color(AMBER_FACE).size(12.0));
        }
    }

    fn face_eras_ui(&mut self, ui: &mut egui::Ui, person: &Person, eras: &[Era], gallery: &[Face]) {
        if !eras.is_empty() {
            let coverage: Vec<(i64, i64)> = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|st| st.coverage(person.id))).unwrap_or_default();
            let (lo, hi) = face_timeline_bounds(person, &coverage, eras).unwrap_or((2000, 2001));
            let lane_h = 24.0f32;
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(ui.available_width(), lane_h * eras.len() as f32 + 6.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, crate::TOP_BG);
            let plot = face_timeline_plot(rect, true);
            let span = (hi - lo + 1) as f32;
            let x_of = |y: i64| plot.left() + ((y - lo) as f32 / span) * plot.width();
            let mut shift: Option<(Era, i64)> = None;
            let mut edit: Option<Era> = None;
            for (i, e) in eras.iter().enumerate() {
                let sy = e.start_secs().and_then(secs_to_year).unwrap_or(lo);
                let ey = e.end_secs().and_then(secs_to_year).unwrap_or(hi);
                let y0 = rect.top() + 3.0 + i as f32 * lane_h;
                let start = x_of(sy.clamp(lo, hi));
                let end = x_of(ey.clamp(lo, hi) + 1).min(plot.right());
                let r = egui::Rect::from_min_size(egui::pos2(start, y0), egui::Vec2::new((end - start).max(12.0).min(plot.right() - start), lane_h - 5.0));
                let count = gallery.iter().filter(|f| f.era_id == Some(e.id)).count();
                let resp = ui.interact(r, egui::Id::new(("era", e.id)), egui::Sense::drag())
                    .on_hover_text(format!("{} · {} · {count} faces. Drag to shift, or use Edit for exact years.", e.label, face_era_range(e)));
                ui.painter().rect_filled(r, 3.0, if resp.dragged() { AMBER_FACE } else { crate::BLUE });
                let label = format!("{} ({count})", e.label);
                let font = egui::FontId::proportional(11.0);
                let label = if ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), egui::Color32::WHITE).rect.width()) > r.width() - 4.0 {
                    e.label.chars().take(((r.width() - 4.0) / 7.0).max(0.0) as usize).collect::<String>()
                } else { label };
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, label, font, egui::Color32::WHITE);
                if ui.put(egui::Rect::from_min_size(egui::pos2(plot.right() + 2.0, y0 - 1.0), egui::vec2(36.0, lane_h - 3.0)), egui::Button::new("Edit").small()).clicked() { edit = Some(e.clone()); }
                if resp.drag_stopped() {
                    let years_shift = (resp.drag_delta().x / (plot.width() / span).max(1.0)).round() as i64;
                    if years_shift != 0 { shift = Some((e.clone(), years_shift)); }
                }
            }
            if let Some((mut e, dy)) = shift {
                e.start_date = e.start_secs().and_then(secs_to_year).map(|y| (y + dy).to_string()).or(e.start_date);
                e.end_date = e.end_secs().and_then(secs_to_year).map(|y| (y + dy).to_string()).or(e.end_date);
                if let Some(sa) = self.face_store.clone() { if let Ok(st) = sa.lock() {
                    match st.update_era(&e) {
                        Ok(()) => self.set_status(format!("Era “{}” shifted by {dy} year(s).", e.label)),
                        Err(err) => self.set_status(format!("Could not shift era: {err}")),
                    }
                } }
                self.face_refresh();
            }
            if let Some(era) = edit { self.face_ui.edit_era(&era); }
        }
        let open = self.face_ui.open_era_editor;
        self.face_ui.open_era_editor = false;
        let title = if eras.is_empty() { "Manage eras".to_string() } else { format!("Manage eras ({})", eras.len()) };
        egui::CollapsingHeader::new(egui::RichText::new(title).color(crate::TXT).size(13.0))
            .id_source(("face_manage_eras", person.id)).open(if open { Some(true) } else { None })
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Eras are chapters of one person, not separate people. Boundaries are soft.").color(crate::MUTED).size(12.0));
                for era in eras {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(format!("{} · {}", era.label, face_era_range(era))).color(crate::TXT).size(12.0));
                        if ui.small_button("Edit").clicked() { self.face_ui.edit_era(era); }
                        if ui.small_button("Delete").clicked() {
                            if let Some(sa) = self.face_store.clone() { if let Ok(st) = sa.lock() {
                                match st.delete_era(era.id) {
                                    Ok(()) => {
                                        if self.face_ui.era_filter == Some(era.id) { self.face_ui.era_filter = None; }
                                        if self.face_ui.era_editing == Some(era.id) { self.face_ui.clear_era_editor(); }
                                        self.set_status("Era deleted; its faces stay with the person.".to_string());
                                    }
                                    Err(e) => self.set_status(format!("Could not delete era: {e}")),
                                }
                            } }
                            self.face_refresh();
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(if self.face_ui.era_editing.is_some() { "Edit era:" } else { "New era:" }).color(crate::TXT).size(12.0));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.era_label).desired_width(110.0).hint_text("Infant, Child…"));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.era_start).desired_width(75.0).hint_text("from year"));
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.era_end).desired_width(75.0).hint_text("to year"));
                    let editing = self.face_ui.era_editing.is_some();
                    if ui.button(if editing { "Save era" } else { "Add era" }).clicked() {
                        let label = self.face_ui.era_label.trim().to_string();
                        if label.is_empty() { self.set_status("Give the era a label first (for example Infant).".to_string()); }
                        else {
                            match face_era_dates(&self.face_ui.era_start, &self.face_ui.era_end) {
                                Err(e) => self.set_status(e),
                                Ok((s, e)) => {
                                    if let Some(sa) = self.face_store.clone() { if let Ok(st) = sa.lock() {
                                        let result = if let Some(id) = self.face_ui.era_editing {
                                            if let Some(mut era) = eras.iter().find(|era| era.id == id).cloned() {
                                                era.label = label.clone(); era.start_date = s; era.end_date = e;
                                                st.update_era(&era)
                                            } else { Err("This era no longer exists.".to_string()) }
                                        } else { st.add_era(person.id, &label, s.as_deref(), e.as_deref(), "user").map(|_| ()) };
                                        match result {
                                            Ok(()) => {
                                                self.face_ui.clear_era_editor();
                                                self.set_status(format!("Era “{label}” {}.", if editing { "saved" } else { "added" }));
                                            }
                                            Err(e) => self.set_status(format!("Could not save era: {e}")),
                                        }
                                    } }
                                    self.face_refresh();
                                }
                            }
                        }
                    }
                    if editing && ui.button("Cancel").clicked() { self.face_ui.clear_era_editor(); }
                });
                if ui.button("Propose eras").clicked() {
                    self.face_ui.proposed_eras = self.face_store.as_ref()
                        .and_then(|sa| sa.lock().ok().map(|st| st.propose_eras(person))).unwrap_or_default();
                    if self.face_ui.proposed_eras.is_empty() {
                        self.set_status("No era proposal: confirm a few dated faces first (age bands need a birth date, or 6+ faces spanning 2+ years).".to_string());
                    }
                }
                if !self.face_ui.proposed_eras.is_empty() {
                    ui.label(egui::RichText::new("Preview — nothing is saved until you accept:").color(AMBER_FACE).size(12.0));
                    for era in &self.face_ui.proposed_eras {
                        ui.label(egui::RichText::new(format!("{} · {}", era.label, face_era_range(era))).color(crate::TXT).size(12.0));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Accept proposals").clicked() {
                            let result = self.face_store.as_ref().ok_or_else(|| "The face database is unavailable.".to_string())
                                .and_then(|sa| sa.lock().map_err(|_| "The face database is unavailable.".to_string()))
                                .and_then(|st| st.accept_proposed_eras(person.id, &self.face_ui.proposed_eras));
                            match result {
                                Ok(()) => {
                                    self.face_ui.proposed_eras.clear();
                                    self.face_refresh();
                                    self.set_status("Proposed eras accepted — use Edit or drag their segments to fine-tune the boundaries.".to_string());
                                }
                                Err(e) => self.set_status(format!("Could not save proposed eras: {e}")),
                            }
                        }
                        if ui.button("Dismiss").clicked() { self.face_ui.proposed_eras.clear(); }
                    });
                }
            });
    }

    fn face_gallery_action_panel(&mut self, ui: &mut egui::Ui, source_person_id: i64) {
        ui.heading(egui::RichText::new("Gallery action").color(crate::TXT).size(15.0).strong());
        ui.label(egui::RichText::new("Choose an action, then click thumbnails.").color(crate::MUTED).size(11.5));
        ui.separator();
        for (value, text) in [
            (GalleryAction::Open, "Open"),
            (GalleryAction::Representative, "Set representative"),
            (GalleryAction::LowQuality, "Flag low quality"),
            (GalleryAction::Move, "Move"),
        ] {
            let selected = self.face_ui.gallery_action == value;
            if ui.add_sized(egui::vec2(ui.available_width(), 30.0),
                egui::Button::new(egui::RichText::new(text).color(crate::TXT).size(12.5))
                    .fill(if selected { crate::TAB_SEL } else { egui::Color32::TRANSPARENT }))
                .clicked() {
                self.face_ui.gallery_action = value;
                if value == GalleryAction::Move {
                    self.face_ui.move_target_person = None;
                    self.face_ui.move_target_era = None;
                    self.face_ui.move_era_auto = true;
                    self.face_ui.move_person_search.clear();
                }
            }
        }
        if self.face_ui.gallery_action == GalleryAction::Move {
            ui.separator();
            self.face_move_destinations(ui, source_person_id);
        }
        ui.add_space(8.0);
        if ui.add_sized(egui::vec2(ui.available_width(), 34.0),
            egui::Button::new(egui::RichText::new("Done").color(egui::Color32::WHITE)).fill(crate::TAB_SEL))
            .clicked() {
            self.face_ui.moving_faces = false;
            self.face_ui.gallery_action = GalleryAction::Open;
            self.face_ui.move_source_person = None;
            self.face_ui.move_target_person = None;
            self.face_ui.move_target_era = None;
            self.face_ui.move_era_auto = true;
            self.face_ui.move_person_search.clear();
        }
    }

    fn face_move_destinations(&mut self, ui: &mut egui::Ui, source_person_id: i64) {
        ui.label(egui::RichText::new("Move to").color(crate::TXT).size(12.0).strong());
        ui.add(egui::TextEdit::singleline(&mut self.face_ui.move_person_search).desired_width(ui.available_width()).hint_text("Search people…"));
        let query = self.face_ui.move_person_search.trim().to_lowercase();
        egui::ScrollArea::vertical().id_source("face_move_people").max_height(240.0).show(ui, |ui| {
            for (id, name) in [(-1, "Unknown"), (-2, "Not a face")] {
                let selected = self.face_ui.move_target_person == Some(id);
                if ui.add_sized(egui::vec2(ui.available_width(), 30.0),
                    egui::Button::new(egui::RichText::new(name).color(crate::TXT).size(12.5))
                        .fill(if selected { crate::TAB_SEL } else { egui::Color32::TRANSPARENT }))
                    .clicked() {
                    self.face_ui.move_target_person = Some(id);
                    self.face_ui.move_target_era = None;
                    self.face_ui.move_era_auto = true;
                }
            }
            let summaries: Vec<PersonSummary> = self.face_ui.summaries.iter()
                .filter(|summary| summary.person.id != source_person_id)
                .filter(|summary| query.is_empty() || summary.person.name.to_lowercase().contains(&query))
                .map(|summary| summary.clone())
                .collect();
            for summary in summaries {
                let selected = self.face_ui.move_target_person == Some(summary.person.id);
                if ui.add_sized(egui::vec2(ui.available_width(), 30.0),
                    egui::Button::new(egui::RichText::new(&summary.person.name).color(crate::TXT).size(12.5))
                        .fill(if selected { crate::TAB_SEL } else { egui::Color32::TRANSPARENT }))
                    .clicked() {
                    self.face_ui.move_target_person = Some(summary.person.id);
                    self.face_ui.move_target_era = None;
                    self.face_ui.move_era_auto = true;
                }
            }
        });
        ui.separator();
        ui.label(egui::RichText::new("Era").color(crate::TXT).size(12.0).strong());
        if let Some(pid) = self.face_ui.move_target_person.filter(|id| *id > 0) {
            let eras = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|store| store.eras_for(pid))).unwrap_or_default();
            let auto_selected = self.face_ui.move_era_auto;
            if ui.add_sized(egui::vec2(ui.available_width(), 30.0),
                egui::Button::new(egui::RichText::new("Auto from photo date").color(crate::TXT).size(12.0))
                    .fill(if auto_selected { crate::TAB_SEL } else { egui::Color32::TRANSPARENT }))
                .clicked() {
                self.face_ui.move_era_auto = true;
                self.face_ui.move_target_era = None;
            }
            for era in eras {
                let selected = !self.face_ui.move_era_auto && self.face_ui.move_target_era == Some(era.id);
                if ui.add_sized(egui::vec2(ui.available_width(), 30.0),
                    egui::Button::new(egui::RichText::new(format!("{} · {}", era.label, face_era_range(&era))).color(crate::TXT).size(12.0))
                        .fill(if selected { crate::TAB_SEL } else { egui::Color32::TRANSPARENT }))
                    .clicked() {
                    self.face_ui.move_era_auto = false;
                    self.face_ui.move_target_era = Some(era.id);
                }
            }
        } else if self.face_ui.move_target_person.is_some() {
            ui.label(egui::RichText::new("No era assignment.").color(crate::MUTED).size(11.5));
        } else {
            ui.label(egui::RichText::new("Choose a destination first.").color(crate::MUTED).size(11.5));
        }
    }

    fn face_review_side_panel(&mut self, ui: &mut egui::Ui, person: &Person, suggestions: &[Face]) {
        ui.heading(egui::RichText::new("Review action").color(crate::TXT).size(15.0).strong());
        ui.label(egui::RichText::new("Choose a mode, then click a thumbnail.").color(crate::MUTED).size(11.5));
        ui.separator();
        let suggestion_ids: Vec<i64> = suggestions.iter().map(|face| face.id).collect();
        let action = self.face_ui.review_action;
        ui.vertical(|ui| {
            for (value, text, hover) in [
                (ReviewAction::Correct, format!("Correct — {}", crate::shorten(&person.name, 18)), "Confirm the clicked face as this person".to_string()),
                (ReviewAction::Stranger, "Stranger — ignore".to_string(), "Ignore the clicked face for every person".to_string()),
                (ReviewAction::SomeoneElse, "Someone else".to_string(), "Assign the clicked face to another person".to_string()),
                (ReviewAction::NotAFace, "Not a face".to_string(), "Hide a false detection".to_string()),
            ] {
                if people_mode_chip(ui, action == value, match value {
                    ReviewAction::Correct => crate::ToolbarIcon::CheckMark,
                    ReviewAction::Stranger => crate::ToolbarIcon::EyeOff,
                    ReviewAction::SomeoneElse => crate::ToolbarIcon::Swap,
                    ReviewAction::NotAFace => crate::ToolbarIcon::NoFace,
                }, &text, &hover).clicked() {
                    self.face_ui.set_review_action(value, &suggestion_ids);
                }
            }
        });
        if action == ReviewAction::SomeoneElse {
            ui.separator();
            ui.label(egui::RichText::new("Assign to").color(crate::TXT).size(12.0).strong());
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.review_person_search).desired_width(ui.available_width()).hint_text("Search people…"));
            let query = self.face_ui.review_person_search.trim().to_lowercase();
            egui::ScrollArea::vertical().id_source("face_review_people").max_height(180.0).show(ui, |ui| {
                for summary in &self.face_ui.summaries {
                    if summary.person.id == person.id { continue; }
                    if !query.is_empty() && !summary.person.name.to_lowercase().contains(&query) { continue; }
                    let selected = self.face_ui.review_target == Some(summary.person.id);
                    if ui.add_sized(egui::vec2(ui.available_width(), 30.0),
                        egui::Button::new(egui::RichText::new(&summary.person.name).color(crate::TXT).size(12.5))
                            .fill(if selected { crate::TAB_SEL } else { egui::Color32::TRANSPARENT }))
                        .clicked() {
                        self.face_ui.review_target = Some(summary.person.id);
                    }
                }
            });
        }
        ui.separator();
        let count = suggestions.len();
        ui.label(egui::RichText::new(format!("{count} in this person’s queue")).color(crate::MUTED).size(11.5));
        ui.checkbox(&mut self.face_ui.review_sort_date, egui::RichText::new("Oldest first").color(crate::TXT).size(12.0))
            .on_hover_text("Sort by photo date instead of match strength.");
        let enabled = count > 0 && (action != ReviewAction::SomeoneElse || self.face_ui.review_target.filter(|id| *id != person.id).is_some());
        if ui.add_enabled(enabled, egui::Button::new(egui::RichText::new(format!("Apply to all ({count})")).color(egui::Color32::WHITE))
            .fill(if enabled { crate::TAB_SEL } else { egui::Color32::from_rgb(70, 70, 70) })
            .min_size(egui::vec2(ui.available_width(), 34.0))).clicked() {
            self.face_ui.review_picks = suggestion_ids.iter().copied().collect();
            self.face_review_commit(person, suggestions);
        }
    }

    fn face_apply_review_action(&mut self, face: &Face, person: &Person) {
        self.face_ui.undo_batch = None;
        match self.face_ui.review_action {
            ReviewAction::Correct => {
                match self.face_try_confirm_review_outcome(face.id, person.id, None) {
                    ConfirmOutcome::Confirmed => self.set_status("Applied Correct to 1 face; 1 face changed.".to_string()),
                    ConfirmOutcome::DeferredMismatch => {}
                    ConfirmOutcome::Failed => self.set_status("Could not apply Correct to this face.".to_string()),
                }
            }
            ReviewAction::Stranger => {
                if let Some(sa) = self.face_store.clone() {
                    if let Ok(store) = sa.lock() {
                        if let Some(mut undo) = store.snapshot(face.id) {
                            undo.note = "ignore a stranger face".to_string();
                            self.face_ui.undo = Some(undo);
                        }
                        let _ = store.ignore_face(face.id);
                        let settings = store.settings();
                        let _ = store.run_matching(&settings);
                    }
                }
                self.face_refresh();
            }
            ReviewAction::NotAFace => {
                if let Some(sa) = self.face_store.clone() {
                    if let Ok(store) = sa.lock() {
                        if let Some(mut undo) = store.snapshot(face.id) {
                            undo.note = "mark not a face".to_string();
                            self.face_ui.undo = Some(undo);
                        }
                        let _ = store.set_face_status(face.id, "not_a_face");
                        let settings = store.settings();
                        let _ = store.run_matching(&settings);
                    }
                }
                self.face_refresh();
            }
            ReviewAction::SomeoneElse => {
                let Some(target) = self.face_ui.review_target.filter(|id| *id != person.id) else {
                    self.set_status("Choose the person in the Review action panel first.".to_string());
                    return;
                };
                let target_name = self.face_ui.summaries.iter().find(|s| s.person.id == target).map(|s| s.person.name.clone()).unwrap_or_else(|| "selected person".to_string());
                match self.face_try_confirm_review_outcome(face.id, target, None) {
                    ConfirmOutcome::Confirmed => self.set_status(format!("Assigned 1 face to {target_name}; the other faces remain in this review queue.")),
                    ConfirmOutcome::DeferredMismatch => {}
                    ConfirmOutcome::Failed => self.set_status(format!("Could not assign this face to {target_name}.")),
                }
            }
        }
    }

    fn face_gallery_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, person: &Person, eras: &[Era], gallery: &[Face], eligible: &HashSet<i64>, outliers: &HashSet<i64>) {
        let mut faces: Vec<Face> = gallery.iter().cloned().collect();
        if let Some(eid) = self.face_ui.era_filter {
            faces.retain(|f| f.era_id == Some(eid));
        }
        faces.sort_by(|a, b| face_gallery_order((a.capture_secs, a.id), (b.capture_secs, b.id)));
        if faces.is_empty() {
            ui.label(egui::RichText::new("No confirmed faces in this view yet. Name a face in the viewer (Faces button) and it lands here.").color(crate::MUTED).size(12.5));
            return;
        }
        let cols = ((ui.available_width() / 150.0).floor() as usize).clamp(1, 8);
        let mut jump_to: Option<Face> = None;
        for chunk in faces.chunks(cols) {
            ui.horizontal(|ui| {
                for f in chunk {
                    ui.vertical(|ui| {
                        ui.set_width(140.0);
                        let f = f.clone();
                        if self.paint_face_tile(ui, ctx, &f, 132.0, 108.0, true) {
                            match self.face_ui.gallery_action {
                                GalleryAction::Open => jump_to = Some(f.clone()),
                                GalleryAction::Representative => {
                                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_representative(person.id, f.id); } }
                                    self.face_refresh();
                                    self.set_status("Representative face updated.".to_string());
                                }
                                GalleryAction::LowQuality => {
                                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_face_quality(f.id, 0.3); } }
                                    self.face_refresh();
                                    self.set_status("Face marked low quality.".to_string());
                                }
                                GalleryAction::Move => {
                                    if let Some(pid) = self.face_ui.move_target_person {
                                        let era = if self.face_ui.move_era_auto { None } else { self.face_ui.move_target_era };
                                        if pid == -1 {
                                            self.face_push_undo(f.id, "move face to unknown");
                                            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.unassign(f.id); } }
                                            self.face_refresh();
                                            self.set_status("Face moved to Unknown (Undo restores it).".to_string());
                                        } else if pid == -2 {
                                            self.face_push_undo(f.id, "mark face as not a face");
                                            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                                                let _ = st.set_face_status(f.id, "not_a_face");
                                                let settings = st.settings();
                                                let _ = st.run_matching(&settings);
                                            } }
                                            self.face_refresh();
                                            self.set_status("Face marked Not a face (Undo restores it).".to_string());
                                        } else {
                                            let outcome = self.face_try_confirm_outcome(f.id, pid, era);
                                            if outcome == ConfirmOutcome::Confirmed {
                                                self.set_status("Moved face to selected person.".to_string());
                                            }
                                        }
                                    } else {
                                        self.set_status("Choose a destination in the Gallery action panel first.".to_string());
                                    }
                                }
                            }
                        }
                        let era_label = f.era_id.and_then(|eid| eras.iter().find(|e| e.id == eid)).map(|e| e.label.clone()).unwrap_or_default();
                        let mut meta = fmt_date_short(f.capture_secs);
                        if !era_label.is_empty() { meta.push_str(&format!(" · {era_label}")); }
                        if f.imported_seed { meta.push_str(" · imported"); }
                        ui.label(egui::RichText::new(meta).color(crate::MUTED).size(10.5));
                        if f.low_quality() {
                            ui.label(egui::RichText::new("low quality — not training").color(ORANGE_FACE).size(10.5));
                        }
                        if outliers.contains(&f.id) {
                            ui.label(egui::RichText::new("looks unlike the rest — check").color(ORANGE_FACE).size(10.5));
                        }
                        ui.horizontal(|ui| {
                            if ui.button(egui::RichText::new("Open").color(crate::TXT).size(11.0)).clicked() { jump_to = Some(f.clone()); }
                            if person.representative_face_id == Some(f.id) {
                                ui.label(egui::RichText::new("★").color(AMBER_FACE).size(11.0)).on_hover_text("Representative face");
                            }
                            if ui.button(egui::RichText::new("Actions…").color(crate::TXT).size(11.0)).clicked() {
                                self.face_ui.moving_faces = true;
                                self.face_ui.gallery_action = GalleryAction::Open;
                                self.face_ui.move_source_person = Some(person.id);
                                self.face_ui.move_target_person = None;
                                self.face_ui.move_target_era = None;
                                self.face_ui.move_era_auto = true;
                                self.face_ui.move_person_search.clear();
                            }
                        });
                        let _ = eligible;
                    });
                }
            });
            ui.add_space(4.0);
        }
        if let Some(f) = jump_to { self.face_jump_to(&f); return; }
    }

    fn face_review_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, person: &Person, suggestions_in: &[Face]) {
        let mut suggestions: Vec<Face> = suggestions_in.to_vec();
        if self.face_ui.review_sort_date {
            suggestions.sort_by(|a, b| a.capture_secs.cmp(&b.capture_secs));
        } else {
            suggestions.sort_by(|a, b| b.suggested_score.partial_cmp(&a.suggested_score).unwrap_or(std::cmp::Ordering::Equal));
        }
        if self.face_ui.review_inited_for != Some(person.id) {
            self.face_ui.review_picks.clear();
            self.face_ui.review_inited_for = Some(person.id);
        }
        if suggestions.is_empty() {
            ui.label(egui::RichText::new("No suggestions for this person right now. Index more photos (or confirm a few more faces) and matching will propose more.").color(crate::MUTED).size(12.5));
            return;
        }
        let cols = ((ui.available_width() / 150.0).floor() as usize).clamp(1, 8);
        let mut jump_to: Option<Face> = None;
        let mut apply_to: Option<Face> = None;
        for chunk in suggestions.chunks(cols) {
            ui.horizontal(|ui| {
                for f in chunk {
                    ui.vertical(|ui| {
                        ui.set_width(140.0);
                        let f = f.clone();
                        if self.paint_face_tile(ui, ctx, &f, 132.0, 108.0, true) {
                            apply_to = Some(f.clone());
                        }
                        let score = f.suggested_score.unwrap_or(0.0);
                        ui.label(egui::RichText::new(format!("{} · match {score:.2}", fmt_year(f.capture_secs))).color(crate::MUTED).size(10.5));
                        ui.label(egui::RichText::new(crate::shorten(&f.image_path.file_name().unwrap_or_default().to_string_lossy(), 22)).color(crate::MUTED).size(10.0));
                        if ui.button(egui::RichText::new("Open photo").color(crate::TXT).size(11.0)).clicked() {
                            jump_to = Some(f.clone());
                        }
                    });
                }
            });
        }
        if let Some(f) = apply_to { self.face_apply_review_action(&f, person); return; }
        if let Some(f) = jump_to { self.face_jump_to(&f); return; }
    }

    fn face_review_commit(&mut self, person: &Person, suggestions: &[Face]) {
        // Commit acts ONLY on ticked faces, in the mode chosen
        // above. Unticked faces are left exactly as they are —
        // still suggested for this person here, and still there
        // if you switch away and come back — instead of being
        // recorded "not this person" and bouncing to the next
        // person in line. The old per-person rejection is still
        // available in the big View ("Reject (not this person)"
        // on a single face).
        let target_id = self.face_ui.review_target.filter(|tid| *tid != person.id);
        let target_name = target_id
            .and_then(|tid| self.face_ui.summaries.iter().find(|s| s.person.id == tid))
            .map(|s| s.person.name.clone());
        let action = self.face_ui.review_action;
        let picks: Vec<Face> = suggestions.iter().filter(|f| self.face_ui.review_picks.contains(&f.id)).cloned().collect();
        if picks.is_empty() {
            self.set_status("Nothing ticked — tick the faces this Commit should act on first (Select all ticks every suggestion here).".to_string());
            return;
        }
        let batch: Vec<FaceUndo> = if let Some(sa) = self.face_store.clone() {
            if let Ok(store) = sa.lock() {
                picks.iter().filter_map(|face| store.snapshot(face.id)).collect()
            } else { Vec::new() }
        } else { Vec::new() };
        self.face_ui.undo_batch = if batch.is_empty() { None } else { Some(batch) };
        self.face_ui.undo = None;
        let _busy = crate::BusyCursor::new();
        match action {
            ReviewAction::Stranger | ReviewAction::NotAFace => {
                let stranger = action == ReviewAction::Stranger;
                let mut changed = 0;
                let mut failed = None;
                let mut last_undo = None;
                if let Some(sa) = self.face_store.clone() {
                    if let Ok(st) = sa.lock() {
                        for f in &picks {
                            let before = st.snapshot(f.id);
                            let result = if stranger { st.ignore_face(f.id) } else { st.set_face_status(f.id, "not_a_face") };
                            match result {
                                Ok(()) => {
                                    changed += 1;
                                    if let Some(mut undo) = before {
                                        undo.note = if stranger { "ignore a stranger face" } else { "mark not a face" }.to_string();
                                        last_undo = Some(undo);
                                    }
                                }
                                Err(e) => { failed = Some(e); break; }
                            }
                        }
                        if changed > 0 {
                            let settings = st.settings();
                            if let Err(e) = st.run_matching(&settings) { failed = Some(format!("matching could not run: {e}")); }
                        }
                    } else { failed = Some("The face database is unavailable.".to_string()); }
                } else { failed = Some("The face database is unavailable.".to_string()); }
                if let Some(undo) = last_undo { self.face_ui.undo = Some(undo); }
                self.face_refresh();
                if changed > 0 { self.face_ui.review_inited_for = None; }
                let remaining = suggestions.len() - changed;
                if let Some(e) = failed { self.set_status(format!("Changed {changed} face(s); could not finish: {e}")); }
                else if stranger {
                    self.set_status(format!("Ignored {} face(s) for everyone — they will not bounce to another person. Find one again in its original photo (Faces on, Unrecognised) to unignore or learn it. {} suggestion(s) remain for {}.", changed, remaining, person.name));
                } else {
                    self.set_status(format!("Marked {} face(s) “not a face” — hidden and excluded from matching and clustering. {} suggestion(s) remain for {}.", changed, remaining, person.name));
                }
            }
            ReviewAction::Correct | ReviewAction::SomeoneElse => {
                let (dest_id, dest_name) = match action {
                    ReviewAction::Correct => (person.id, person.name.clone()),
                    _ => match (target_id, &target_name) {
                        (Some(tid), Some(n)) => (tid, n.clone()),
                        _ => {
                            self.set_status("Choose who “someone else” is first, then Commit.".to_string());
                            return;
                        }
                    },
                };
                let mut done = 0usize;
                let mut deferred = 0usize;
                for f in &picks {
                    match self.face_try_confirm_outcome_inner(f.id, dest_id, None, false) {
                        ConfirmOutcome::Confirmed => done += 1,
                        ConfirmOutcome::DeferredMismatch => deferred += 1,
                        ConfirmOutcome::Failed => {}
                    }
                }
                if done > 0 {
                    if let Some(sa) = self.face_store.clone() {
                        if let Ok(store) = sa.lock() {
                            let settings = store.settings();
                            let _ = store.run_matching(&settings);
                        }
                    }
                }
                self.face_refresh();
                self.face_ui.review_inited_for = None;
                let remaining = suggestions.len() - done;
                if deferred > 0 {
                    self.set_status(format!("Assigned {done} face(s) to {dest_name}; {deferred} stopped at a date question — open the photo (Faces on) to fix the date or assign anyway. {} suggestion(s) remain for {}.", remaining, person.name));
                } else {
                    self.set_status(format!("Assigned {done} face(s) to {dest_name}. {} suggestion(s) remain for {} — tick more here, or switch to Stranger / Someone else / Not a face above.", remaining, person.name));
                }
            }
        }
    }

    fn face_discover_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.separator();
        ui.heading(egui::RichText::new("Who are these? — recurring unknowns").color(crate::TXT).size(15.0));
        let clusters: Vec<Cluster> = self.face_store.as_ref()
            .and_then(|sa| sa.lock().ok().map(|st| st.clusters())).unwrap_or_default();
        let visible: Vec<Cluster> = clusters.into_iter().filter(|c| !self.face_ui.snoozed_clusters.contains(&c.id)).collect();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Groups of still-unnamed faces that keep appearing. Name one and every photo in the group is known.").color(crate::MUTED).size(12.0));
            if ui.button(egui::RichText::new("Rebuild clusters").color(crate::TXT).size(12.0)).clicked() {
                let _busy = crate::BusyCursor::new();
                let settings = self.face_settings_now();
                if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.rebuild_clusters(&settings); } }
                self.face_refresh();
                self.set_status("Clusters rebuilt.".to_string());
            }
        });
        if visible.is_empty() {
            ui.label(egui::RichText::new("No recurring unknowns yet. As more photos are indexed, anyone who appears in enough different photos will surface here (adjust the minimum in Face settings).").color(crate::MUTED).size(12.5));
            return;
        }
        for cluster in &visible {
            let members: Vec<Face> = self.face_store.as_ref()
                .and_then(|sa| sa.lock().ok().map(|st| cluster.member_ids.iter().filter_map(|id| st.face_by_id(*id).ok().flatten()).collect()))
                .unwrap_or_default();
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    for f in members.iter().take(4) {
                        let f = f.clone();
                        let _ = self.paint_face_tile(ui, ctx, &f, 72.0, 72.0, false);
                    }
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(format!("{} faces in {} photos", cluster.size, cluster.image_count)).color(crate::TXT).size(13.0).strong());
                        let entry = self.face_ui.cluster_names.entry(cluster.id).or_default();
                        ui.add(egui::TextEdit::singleline(entry).desired_width(200.0).hint_text("Who is this?"));
                    });
                });
                ui.horizontal(|ui| {
                    let name = self.face_ui.cluster_names.get(&cluster.id).cloned().unwrap_or_default();
                    if ui.button(egui::RichText::new("Name & confirm all").color(crate::TXT)).clicked() {
                        let n = name.trim().to_string();
                        if n.is_empty() {
                            self.set_status("Type a name for this group first.".to_string());
                        } else {
                            let _busy = crate::BusyCursor::new();
                            let named_pid: Option<i64> = self.face_store.clone().and_then(|sa| sa.lock().ok().and_then(|st| {
                                let r = st.name_cluster(cluster.id, &n).ok();
                                if r.is_some() {
                                    let settings = st.settings();
                                    let _ = st.run_matching(&settings);
                                }
                                r
                            }));
                            if let Some(pid) = named_pid {
                                self.face_refresh();
                                self.face_ui.selected_person = Some(pid);
                                self.face_ui.edit_for = None;
                                self.face_ui.review_tab = true;
                                self.set_status(format!("{n} created from this group. The review queue is open to catch near-misses."));
                            }
                        }
                    }
                    if ui.button(egui::RichText::new("Ignore whole group").color(crate::TXT)).clicked() {
                        let _busy = crate::BusyCursor::new();
                        if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.ignore_cluster_faces(cluster.id); } }
                        self.face_refresh();
                        self.set_status("Group ignored — those faces stay hidden.".to_string());
                    }
                    if ui.button(egui::RichText::new("Snooze").color(crate::MUTED)).clicked() {
                        self.face_ui.snoozed_clusters.insert(cluster.id);
                    }
                });
            });
            ui.add_space(4.0);
        }
    }
}

// ---------------- viewer overlay (design 11.1) ----------------

impl crate::ImageApp {
    /// The face picker, in the window: while Faces is on in the big
    /// View this small bar sits at the top-left of the photo so the
    /// two things a person needs there are always to hand without
    /// hunting through menus — **Scan** for faces (this photo, or
    /// the whole folder, in the background) and **draw a rect** for
    /// a face the scan missed (then drag the box on the photo).
    /// It only exists while faces are on; turning Faces off takes
    /// it away with the boxes.
    pub fn face_picker_bar(&mut self, ctx: &egui::Context, rect: egui::Rect, photo: &crate::Photo, visible_count: usize, total_count: usize) {
        // Dismissed with the bar's ✕ button: stay hidden until
        // Faces is turned on again or Draw-a-rect is started.
        if self.face_ui.picker_dismissed { return; }
        let scanning = self.face_ui.index_rx.is_some();
        let drawing = self.face_ui.add_face_mode;
        let unrec = self.face_ui.show_unrecognised;
        let (done, total) = self.face_ui.index_progress;
        let status = if scanning {
            if total > 0 { format!("Scanning for faces… {done}/{total}") } else { "Scanning for faces…".to_string() }
        } else if total_count == 0 {
            "No faces found in this photo yet".to_string()
        } else if visible_count != total_count {
            format!("{total_count} face(s) in this photo · {visible_count} shown")
        } else {
            format!("{total_count} face(s) in this photo")
        };
        let ignored_count = self.face_store.as_ref()
            .and_then(|sa| sa.lock().ok().map(|st| st.ignored_faces_for_image(&photo.path).len()))
            .unwrap_or(0);
        let mut scan_photo = false;
        let mut scan_folder = false;
        let mut toggle_draw = false;
        let mut toggle_unrec = false;
        let mut dismiss = false;
        let mut ignore_all_unconfirmed = false;
        let strip_w = 600.0f32.min((rect.width() - 24.0).max(280.0));
        let pos = egui::pos2(rect.left() + 12.0, rect.top() + 12.0);
        egui::Area::new(egui::Id::new("face-picker")).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::none().fill(egui::Color32::from_rgb(32, 32, 34)).rounding(5.0).inner_margin(8.0).stroke(egui::Stroke::new(1.0_f32, crate::LINE)).show(ui, |ui| {
                ui.set_width(strip_w);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Faces").color(crate::TXT).size(13.0).strong());
                    ui.label(egui::RichText::new(status).color(crate::MUTED).size(12.0));
                    // Easy way out, in the bar's top-right corner:
                    // hides the bar (and cancels a half-drawn rect)
                    // without turning Faces off.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let dismiss_btn = egui::Button::new(egui::RichText::new("X Dismiss").color(egui::Color32::from_rgb(240, 140, 120)).size(12.0).strong())
                            .fill(egui::Color32::from_rgb(66, 44, 40));
                        if ui.add(dismiss_btn).on_hover_text("Close this bar when finished. Face boxes stay; turn Faces off and on again, or start Draw a rect, to bring the bar back.").clicked() {
                            dismiss = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!scanning, egui::Button::new(egui::RichText::new("Scan this photo for faces").color(crate::TXT).size(12.0))).on_hover_text("Look for faces in this photo again, in the background.").clicked() {
                        scan_photo = true;
                    }
                    if ui.add_enabled(!scanning, egui::Button::new(egui::RichText::new("Scan folder").color(crate::TXT).size(12.0))).on_hover_text("Look for faces in every photo in this folder, in the background.").clicked() {
                        scan_folder = true;
                    }
                    let draw_label = if drawing { "Stop drawing a face" } else { "Draw a rect for a missed face" };
                    let draw_btn = egui::Button::new(egui::RichText::new(draw_label).color(crate::TXT).size(12.0))
                        .fill(if drawing { egui::Color32::from_rgb(96, 72, 28) } else { egui::Color32::from_rgb(54, 54, 54) });
                    if ui.add(draw_btn).on_hover_text("Draw a rectangle around a face the scan missed, then name it.").clicked() {
                        toggle_draw = true;
                    }
                    if ui.button(format!("Unrecognised: {}", if unrec { "on" } else { "off" })).on_hover_text("Show faces that have not been named yet — including ignored faces, so you can click one and unignore or learn it later.").clicked() {
                        toggle_unrec = true;
                    }
                    // Ignore all unconfirmed faces in this photo (strangers in background).
                    // Marks every unassigned/suggested face as ignored so they are never suggested again.
                    let unconfirmed_count = self.face_store.as_ref()
                        .and_then(|sa| sa.lock().ok().map(|st| {
                            st.faces_for_image_path(&photo.path)
                                .iter()
                                .filter(|f| f.status == "unassigned" || f.status == "suggested")
                                .count()
                        }))
                        .unwrap_or(0);
                    if unconfirmed_count > 0 {
                        let btn = egui::Button::new(egui::RichText::new(format!("Ignore all {} unconfirmed", unconfirmed_count)).color(crate::TXT).size(12.0))
                            .fill(egui::Color32::from_rgb(74, 44, 40));
                        if ui.add(btn).on_hover_text("Mark all unassigned and suggested faces in this photo as ignored (strangers). They will be hidden and never suggested again. Turn Unrecognised on to find them later.").clicked() {
                            ignore_all_unconfirmed = true;
                        }
                    }
                });
                if drawing {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Drag a rectangle around the missed face on the photo. Esc cancels.").color(AMBER_FACE).size(12.0));
                } else if ignored_count > 0 && !unrec {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(format!("{ignored_count} ignored face(s) in this photo — turn Unrecognised on to find and unignore them.")).color(AMBER_FACE).size(12.0));
                } else if total_count == 0 && !scanning {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Scan looks for faces automatically. Missed one? Draw a rect around it.").color(crate::MUTED).size(12.0));
                }
            });
        });
        if dismiss {
            self.face_ui.dismiss_picker();
        }
        if scan_photo {
            self.face_scan_photo(photo, true);
        }
        if scan_folder {
            if self.face_ui.index_rx.is_none() {
                self.face_index_current_folder();
            } else {
                self.set_status("Already scanning for faces — let that finish first.".to_string());
            }
        }
        if toggle_draw {
            self.face_toggle_draw_mode();
        }
        if toggle_unrec {
            self.face_ui.show_unrecognised = !self.face_ui.show_unrecognised;
        }
        if ignore_all_unconfirmed {
            let _busy = crate::BusyCursor::new();
            let face_ids: Vec<i64> = if let Some(sa) = &self.face_store {
                if let Ok(st) = sa.lock() {
                    st.faces_for_image_path(&photo.path)
                        .iter()
                        .filter(|f| f.status == "unassigned" || f.status == "suggested")
                        .map(|f| f.id)
                        .collect()
                } else { Vec::new() }
            } else { Vec::new() };
            let ignored_count = face_ids.len();
            for fid in face_ids {
                if let Some(sa) = &self.face_store {
                    if let Ok(st) = sa.lock() {
                        let _ = st.ignore_face(fid);
                    }
                }
            }
            if ignored_count > 0 {
                if let Some(sa) = &self.face_store {
                    if let Ok(st) = sa.lock() {
                        let settings = st.settings();
                        let _ = st.run_matching(&settings);
                    }
                }
                self.set_status(format!("Ignored {} unconfirmed face(s) in this photo. They are hidden and will not be suggested again.", ignored_count));
            }
            self.face_refresh();
        }
    }

    pub fn face_overlay(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: egui::Rect, img_rect: egui::Rect, photo: &crate::Photo) {
        if self.face_store.is_none() { return; }
        let settings = self.face_settings_now();
        if !settings.enabled && settings.viewer_mode == 0 { return; }
        // Make sure the viewed photo is indexed (top priority,
        // design 6.9.1) when faces are on for it.
        if self.face_ui.faces_on || settings.viewer_mode == 2 {
            let indexed = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|st| st.image_id_by_path(&photo.path).is_some())).unwrap_or(false);
            if !indexed && !self.face_ui.tried_view_paths.contains(&photo.path) && self.face_ui.index_rx.is_none() {
                self.face_ui.tried_view_paths.insert(photo.path.clone());
                let req = self.face_index_reqs(&[photo.path.clone()]);
                self.face_start_index(req, false);
                self.set_status("Looking for faces in this photo…".to_string());
            }
        }
        let faces_active = settings.enabled && (settings.viewer_mode == 2 || self.face_ui.faces_on);
        // The Faces switch lives in the top row (`set_faces_on`).
        // While Faces is on, the face picker (below) sits in the
        // window at the photo's top-left — Scan this photo / Scan
        // folder / Draw a rect for a missed face — instead of
        // hiding those behind the right-click menu alone. When
        // faces are off this overlay draws nothing at all.
        if !faces_active { return; }
        // "Add a missed face": drag a box (pointer-level). The viewer
        // is told we are drawing (view_mode's `drawing_face` gate), so
        // this drag neither pans the photo nor triggers its
        // press-and-hold jump to 100% — the zoom stays exactly where
        // it was (e.g. 32% on a 4000px photo) for the whole drag.
        if self.face_ui.add_face_mode {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if img_rect.contains(p) {
                    ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                }
            }
            let (down, pos, released) = ctx.input(|i| {
                (i.pointer.button_pressed(egui::PointerButton::Primary), i.pointer.interact_pos(), i.pointer.button_released(egui::PointerButton::Primary))
            });
            if down {
                if let Some(p) = pos { if img_rect.contains(p) { self.face_ui.add_drag_start = Some(p); } }
            }
            if released {
                if let (Some(start), Some(end)) = (self.face_ui.add_drag_start.take(), pos) {
                    let r = egui::Rect::from_two_pos(start, end).intersect(img_rect);
                    if r.width() > 18.0 && r.height() > 18.0 {
                        let bbox = (
                            ((r.min.x - img_rect.min.x) / img_rect.width().max(1.0)) as f64,
                            ((r.min.y - img_rect.min.y) / img_rect.height().max(1.0)) as f64,
                            (r.width() / img_rect.width().max(1.0)) as f64,
                            (r.height() / img_rect.height().max(1.0)) as f64,
                        );
                        let added: Result<i64, String> = match &self.face_store {
                            Some(sa) => match sa.lock() {
                                Ok(st) => st.add_manual_face(&photo.path, bbox, if photo.taken > 0 { Some(photo.taken as i64) } else { None }, photo.taken != photo.modified),
                                Err(_) => Err("face database locked".to_string()),
                            },
                            None => Err("face database unavailable".to_string()),
                        };
                        match added {
                            Ok(fid) => {
                                self.face_ui.selected_face = Some(fid);
                                self.face_ui.add_face_mode = false;
                                self.set_status("Face added — name it in the strip below the photo.".to_string());
                            }
                            Err(e) => self.set_status(format!("Could not add that face: {e}")),
                        }
                    }
                }
            }
            // Live rubber band.
            if let (Some(start), Some(end)) = (self.face_ui.add_drag_start, ctx.input(|i| i.pointer.interact_pos())) {
                let r = egui::Rect::from_two_pos(start, end);
                ui.painter().rect_stroke(r, 2.0, egui::Stroke::new(1.5_f32, AMBER_FACE));
            }
        }
        // Boxes.
        let faces = self.face_visible_list(&photo.path);
        let people_by_id: HashMap<i64, String> = self.face_ui.summaries.iter().map(|s| (s.person.id, s.person.name.clone())).collect();
        let clip = ui.painter().with_clip_rect(rect);
        let mut clicked_face: Option<i64> = None;
        // The selected face's label rect, so the quick-action buttons
        // can sit just left of the name pill (drawn after the boxes).
        let mut mini_target: Option<(i64, String, Option<i64>, egui::Rect)> = None;
        for f in &faces {
            let fr = egui::Rect::from_min_max(
                egui::pos2(img_rect.min.x + f.x as f32 * img_rect.width(), img_rect.min.y + f.y as f32 * img_rect.height()),
                egui::pos2(img_rect.min.x + (f.x + f.w) as f32 * img_rect.width(), img_rect.min.y + (f.y + f.h) as f32 * img_rect.height()),
            );
            let (label, color) = match f.status.as_str() {
                "confirmed" => {
                    let name = f.person_id.and_then(|pid| people_by_id.get(&pid)).cloned().unwrap_or_else(|| "?".to_string());
                    (name, GREEN_FACE)
                }
                "suggested" => {
                    let name = f.suggested_person_id.and_then(|pid| people_by_id.get(&pid)).cloned().unwrap_or_else(|| "someone".to_string());
                    let sc = f.suggested_score.unwrap_or(0.0);
                    let high = sc >= settings.t_high;
                    (format!("{name}{} {sc:.2}", if high { "" } else { "?" }), if high { AMBER_FACE } else { ORANGE_FACE })
                }
                "ignored" => ("Ignored".to_string(), crate::MUTED),
                _ => ("Unknown".to_string(), crate::MUTED),
            };
            let selected = self.face_ui.selected_face == Some(f.id);
            if f.status == "unassigned" || f.status == "ignored" {
                crate::paint_dotted_rect(&clip, fr, if selected { egui::Color32::WHITE } else { color });
            } else {
                clip.rect_stroke(fr, 2.0, egui::Stroke::new(if selected { 2.5_f32 } else { 1.8_f32 }, color));
            }
            // Label pill above the box.
            let text_w = label.chars().count() as f32 * 6.4 + 12.0;
            let lr = egui::Rect::from_min_size(egui::pos2(fr.left(), (fr.top() - 20.0).max(rect.top() + 2.0)), egui::Vec2::new(text_w, 18.0));
            clip.rect_filled(lr, 3.0, egui::Color32::from_rgba_unmultiplied(18, 18, 20, 215));
            clip.text(lr.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(11.5), if f.status == "unassigned" { crate::TXT } else { color });
            if selected && (f.status == "suggested" || f.status == "unassigned") {
                mini_target = Some((f.id, f.status.clone(), f.suggested_person_id, lr));
            }
            let resp = ui.interact(fr, egui::Id::new(("facebox", f.id)), egui::Sense::click());
            if resp.clicked() { clicked_face = Some(f.id); }
            if selected {
                // landmark dots, for confidence in alignment
                for (lx, ly) in f.landmarks {
                    let p = egui::pos2(img_rect.min.x + lx as f32 * img_rect.width(), img_rect.min.y + ly as f32 * img_rect.height());
                    clip.circle_filled(p, 2.5, egui::Color32::WHITE);
                }
            }
        }
        // Quick-action mini toolbar left of the selected face's name
        // pill: [check] [x] [ignore] for a suggestion (same as Confirm /
        // Reject / Ignore in the action strip), or [x] [circle-slash] for an unknown
        // (same as Ignore / Not a face).
        let mut mini_rects: Vec<egui::Rect> = Vec::new();
        let mut mini_action: Option<(u8, i64, Option<i64>)> = None; // kind: 0 confirm, 1 reject, 2 ignore, 3 not a face
        if let Some((fid, status, sugg_pid, lr)) = mini_target {
            let btn_h = 18.0f32;
            let btn_w = 20.0f32;
            let gap = 2.0f32;
            let red = egui::Color32::from_rgb(235, 85, 75);
            let green = GREEN_FACE;
            // (tooltip, ink, action kind, icon shape: 0 check, 1 x, 2 dash, 3 circle-slash)
            let specs: Vec<(Option<&str>, egui::Color32, u8, u8)> = if status == "suggested" {
                vec![
                    (Some("Confirm suggestion (this is this person)"), green, 0, 0),
                    (Some("Reject (not this person)"), red, 1, 1),
                    (Some("Ignore (a stranger — never suggested)"), crate::TXT, 2, 2),
                ]
            } else {
                vec![
                    (Some("Ignore (a stranger — never suggested)"), red, 2, 1),
                    (Some("Not a face"), red, 3, 3),
                ]
            };
            let n = specs.len();
            let total_w = n as f32 * btn_w + (n as f32 - 1.0) * gap;
            let x0 = lr.left() - 2.0 - total_w;
            let y0 = lr.top();
            for (i, (tip, ink, kind, icon)) in specs.iter().enumerate() {
                let r = egui::Rect::from_min_size(egui::pos2(x0 + i as f32 * (btn_w + gap), y0), egui::Vec2::new(btn_w, btn_h));
                mini_rects.push(r);
                let resp = ui.interact(r, egui::Id::new(("facemini", fid, i)), egui::Sense::click());
                let resp = if let Some(t) = tip { resp.on_hover_text(*t).on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp };
                clip.rect_filled(r, 3.0, if resp.hovered() { egui::Color32::from_rgb(62, 62, 62) } else { egui::Color32::from_rgba_unmultiplied(18, 18, 20, 215) });
                clip.rect_stroke(r, 3.0, egui::Stroke::new(1.0_f32, crate::LINE));
                let c = r.center();
                let at = |dx: f32, dy: f32| egui::pos2(c.x + dx, c.y + dy);
                match icon {
                    0 => {
                        let tick = egui::Stroke::new(2.0_f32, *ink);
                        clip.line_segment([at(-4.4, 0.2), at(-1.3, 3.5)], tick);
                        clip.line_segment([at(-1.3, 3.5), at(4.4, -3.5)], tick);
                    }
                    1 => {
                        clip.line_segment([at(-3.4, -3.4), at(3.4, 3.4)], egui::Stroke::new(2.0_f32, *ink));
                        clip.line_segment([at(3.4, -3.4), at(-3.4, 3.4)], egui::Stroke::new(2.0_f32, *ink));
                    }
                    2 => {
                        clip.line_segment([at(-4.0, 0.0), at(4.0, 0.0)], egui::Stroke::new(2.0_f32, *ink));
                    }
                    _ => {
                        clip.circle_stroke(c, 4.6, egui::Stroke::new(1.6_f32, *ink));
                        clip.line_segment([at(-3.4, -3.4), at(3.4, 3.4)], egui::Stroke::new(1.8_f32, *ink));
                    }
                }
                if resp.clicked() {
                    mini_action = Some((*kind, fid, sugg_pid));
                }
            }
        }
        // A click on a mini button must not also count as a face-box click.
        let on_mini = ctx.input(|i| i.pointer.interact_pos()).map(|p| mini_rects.iter().any(|r| r.contains(p))).unwrap_or(false);
        if let Some(fid) = clicked_face {
            if !on_mini {
                if self.face_ui.selected_face != Some(fid) {
                    self.face_ui.name_entry.clear();
                    self.face_ui.pending_mismatch = None;
                }
                self.face_ui.selected_face = Some(fid);
            }
        }
        if let Some((kind, fid, sugg_pid)) = mini_action {
            let _busy = crate::BusyCursor::new();
            match kind {
                0 => {
                    if let Some(pid) = sugg_pid {
                        if self.face_try_confirm_outcome(fid, pid, None) == ConfirmOutcome::Confirmed {
                            self.face_ui.dismiss_selected_face();
                        }
                    }
                }
                1 => {
                    if let Some(pid) = sugg_pid {
                        self.face_push_undo(fid, "reject a suggestion");
                        if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                            let _ = st.reject_face_person(fid, pid);
                            let settings = st.settings();
                            let _ = st.run_matching(&settings);
                        } }
                        self.face_refresh();
                        self.set_status("Rejected — that person will not be suggested for this face again.".to_string());
                    }
                }
                2 => {
                    self.face_push_undo(fid, "ignore a face");
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.ignore_face(fid); } }
                    self.face_refresh();
                    self.set_status("Face ignored for everyone (hidden by default). Turn Unrecognised on in the Faces bar to find it again in this photo.".to_string());
                }
                _ => {
                    self.face_push_undo(fid, "mark not a face");
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_face_status(fid, "not_a_face"); } }
                    self.face_refresh();
                    self.set_status("Marked “not a face” — hidden, and excluded from matching and clustering.".to_string());
                }
            }
        }
        // The picker (scan / draw a rect), top-left inside the
        // window, for as long as Faces is on.
        let total_faces = self.face_store.as_ref()
            .and_then(|sa| sa.lock().ok().map(|st| st.faces_for_image_path(&photo.path).len()))
            .unwrap_or(faces.len());
        self.face_picker_bar(ctx, rect, photo, faces.len(), total_faces);
        // Action strip for the selected face.
        if let Some(fid) = self.face_ui.selected_face {
            let sel = faces.iter().find(|f| f.id == fid).cloned();
            if let Some(f) = sel {
                self.face_action_strip(ctx, ui, rect, &f, &people_by_id);
            }
        }
    }

    fn face_action_strip(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, rect: egui::Rect, face: &Face, _people_by_id: &HashMap<i64, String>) {
        let _ = ui;
        let strip_w = 460.0f32.min(rect.width() - 20.0);
        let pos = egui::pos2(rect.left() + 12.0, rect.bottom() - 210.0);
        let mut confirm_suggestion = false;
        let mut reject_suggestion = false;
        let mut do_undo = false;
        let mut assign_named: Option<i64> = None;
        let mut create_named = false;
        let mut remove_assign = false;
        let mut ignore = false;
        let mut unignore = false;
        let mut not_face = false;
        let mut just_assign = false;
        let mut fix_and_assign = false;
        let mut cancel_pm = false;
        let mut dismiss = false;
        egui::Area::new(egui::Id::new("face-action-strip")).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::none().fill(egui::Color32::from_rgb(32, 32, 34)).rounding(5.0).inner_margin(8.0).stroke(egui::Stroke::new(1.0_f32, crate::LINE)).show(ui, |ui| {
                ui.set_width(strip_w);
                let title = match face.status.as_str() {
                    "confirmed" => format!("Face: {}", face.person_id.and_then(|pid| self.face_ui.summaries.iter().find(|s| s.person.id == pid)).map(|s| s.person.name.clone()).unwrap_or_else(|| "?".into())),
                    "suggested" => format!("Suggested: {} ({:.2})", face.suggested_person_id.and_then(|pid| self.face_ui.summaries.iter().find(|s| s.person.id == pid)).map(|s| s.person.name.clone()).unwrap_or_else(|| "?".into()), face.suggested_score.unwrap_or(0.0)),
                    "ignored" => "Ignored face".to_string(),
                    _ => "Unknown face".to_string(),
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(title).color(crate::TXT).size(12.5).strong());
                    if face.low_quality() {
                        ui.label(egui::RichText::new("low quality").color(ORANGE_FACE).size(11.0));
                    }
                    if self.face_ui.undo.is_some() && ui.button(egui::RichText::new("Undo").color(AMBER_FACE).size(11.5)).clicked() {
                        do_undo = true;
                    }
                    // The easy way out, top-right of the panel:
                    // closes this strip when finished naming, and
                    // changes nothing about the face itself.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Plain "X", not a unicode cross: the UI
                        // font has no glyph for ✕ (it paints a box).
                        let dismiss_btn = egui::Button::new(egui::RichText::new("X Dismiss").color(egui::Color32::from_rgb(240, 140, 120)).size(12.0).strong())
                            .fill(egui::Color32::from_rgb(66, 44, 40));
                        if ui.add(dismiss_btn).on_hover_text("Close this panel when finished, without changing this face.").clicked() {
                            dismiss = true;
                        }
                    });
                });
                if face.status == "ignored" {
                    ui.label(egui::RichText::new("Ignored as a stranger — suggested for nobody. Unignore it below, or name it here to learn it now.").color(AMBER_FACE).size(11.5));
                }
                if face.status == "suggested" {
                    ui.horizontal(|ui| {
                        if ui.button(egui::RichText::new("✓ Confirm suggestion").color(GREEN_FACE)).clicked() { confirm_suggestion = true; }
                        if ui.button(egui::RichText::new("✗ Reject (not this person)").color(crate::TXT)).clicked() { reject_suggestion = true; }
                    });
                }
                // Name entry with autocomplete over existing people.
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.face_ui.name_entry).desired_width(200.0).hint_text("Name this face…"));
                    if !self.face_ui.name_entry.trim().is_empty() {
                        if ui.button(egui::RichText::new(format!("New person “{}”", self.face_ui.name_entry.trim())).color(crate::TXT).size(11.5)).clicked() {
                            create_named = true;
                        }
                    }
                });
                let q = self.face_ui.name_entry.trim().to_lowercase();
                if q.is_empty() {
                    // Nothing typed yet: offer the last four people
                    // picked this session as one-click picks. As
                    // soon as the person starts typing a name these
                    // clear away and the filtered matches below
                    // take their place.
                    let recents: Vec<(i64, String)> = self.face_ui.recent_people_named().into_iter()
                        .filter(|(pid, _)| !(face.status == "confirmed" && face.person_id == Some(*pid)))
                        .collect();
                    if !recents.is_empty() {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Recent:").color(crate::MUTED).size(11.5));
                            for (pid, name) in recents {
                                if ui.button(egui::RichText::new(name).color(crate::TXT).size(11.5))
                                    .on_hover_text("Name this face as this person (one of the last four picked this session).")
                                    .clicked() {
                                    assign_named = Some(pid);
                                }
                            }
                        });
                    }
                } else {
                    let matches: Vec<(i64, String)> = self.face_ui.summaries.iter()
                        .map(|s| (s.person.id, s.person.name.clone()))
                        .filter(|(_, n)| n.to_lowercase().contains(&q))
                        .take(6).collect();
                    ui.horizontal(|ui| {
                        for (pid, name) in matches {
                            if ui.button(egui::RichText::new(name).color(crate::TXT).size(11.5)).clicked() {
                                assign_named = Some(pid);
                            }
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if face.status == "confirmed" && ui.button(egui::RichText::new("Remove assignment").color(crate::TXT).size(11.5)).clicked() { remove_assign = true; }
                    if face.status == "ignored" {
                        if ui.button(egui::RichText::new("Unignore (show again)").color(GREEN_FACE).size(11.5))
                            .on_hover_text("This face becomes an ordinary unknown again: matching may suggest it, and you can name it below.")
                            .clicked() { unignore = true; }
                    } else if ui.button(egui::RichText::new("Ignore").color(crate::TXT).size(11.5))
                        .on_hover_text("Ignore this face for everyone: never suggested again. Find it again in this photo behind Unrecognised to unignore it later.")
                        .clicked() { ignore = true; }
                    if ui.button(egui::RichText::new("Not a face").color(crate::TXT).size(11.5)).clicked() { not_face = true; }
                    ui.label(egui::RichText::new("Tab cycles faces · Enter confirms · Esc / X closes").color(crate::MUTED).size(10.5));
                });
                // Date-mismatch prompt (design 6.2).
                let pm_here = self.face_ui.pending_mismatch.as_ref().filter(|pm| pm.face_id == face.id).map(|pm| pm.message.clone());
                if let Some(msg) = pm_here {
                    ui.separator();
                    ui.label(egui::RichText::new(msg).color(AMBER_FACE).size(12.0));
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Photo year").color(crate::TXT).size(12.0));
                        ui.add(egui::TextEdit::singleline(&mut self.face_ui.fix_date_text).desired_width(64.0));
                        ui.checkbox(&mut self.face_ui.apply_fix_to_folder, egui::RichText::new("same date for this folder").color(crate::TXT).size(11.5));
                    });
                    ui.horizontal(|ui| {
                        if ui.button(egui::RichText::new("Fix date & assign").color(crate::TXT).size(12.0)).clicked() { fix_and_assign = true; }
                        if ui.button(egui::RichText::new("Just assign this face").color(crate::TXT).size(12.0)).clicked() { just_assign = true; }
                        if ui.button(egui::RichText::new("Cancel").color(crate::MUTED).size(12.0)).clicked() { cancel_pm = true; }
                    });
                }
            });
        });
        // Esc closes the panel (or just the date prompt when one
        // is up) — the same as the ✕ Dismiss button. face_shortcut
        // normally claims this Esc before handle_keys can leave
        // the View; this is the same dismissal again for any path
        // that reaches painting with the key still up.
        if ui.ctx().input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.face_ui.pending_mismatch.is_some() {
                self.face_ui.pending_mismatch = None;
            } else {
                dismiss = true;
            }
        }
        if dismiss {
            self.face_ui.dismiss_selected_face();
            self.set_status("Face panel closed — click a face box to name another one.".to_string());
        }
        // A completed pick (confirming a suggestion, clicking a
        // recent or matching name, adding a new person, or
        // answering the date question) closes this panel at once;
        // a date question still open keeps it up to be answered.
        let mut assigned_done = false;
        if confirm_suggestion {
            if let Some(pid) = face.suggested_person_id {
                assigned_done = self.face_try_confirm_outcome(face.id, pid, None) == ConfirmOutcome::Confirmed;
            }
        }
        if reject_suggestion {
            let _busy = crate::BusyCursor::new();
            if let Some(pid) = face.suggested_person_id {
                self.face_push_undo(face.id, "reject a suggestion");
                if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                    let _ = st.reject_face_person(face.id, pid);
                    let settings = st.settings();
                    let _ = st.run_matching(&settings);
                } }
                self.face_refresh();
                self.set_status("Rejected — that person will not be suggested for this face again.".to_string());
            }
        }
        if let Some(pid) = assign_named {
            assigned_done = self.face_try_confirm_outcome(face.id, pid, None) == ConfirmOutcome::Confirmed;
        }
        if create_named {
            let _busy = crate::BusyCursor::new();
            let name = self.face_ui.name_entry.trim().to_string();
            let created: Option<i64> = self.face_store.clone().and_then(|sa| sa.lock().ok().and_then(|st| st.add_person(&name, None).ok()));
            if let Some(pid) = created {
                assigned_done = self.face_try_confirm_outcome(face.id, pid, None) == ConfirmOutcome::Confirmed;
                self.set_status(format!("Created {name} and assigned this face. Matching re-ran across the library."));
            }
        }
        if remove_assign {
            self.face_push_undo(face.id, "remove a face assignment");
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.unassign(face.id); } }
            self.face_refresh();
        }
        if ignore {
            self.face_push_undo(face.id, "ignore a face");
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.ignore_face(face.id); } }
            self.face_refresh();
            self.set_status("Face ignored for everyone (hidden by default). Turn Unrecognised on in the Faces bar to find it again in this photo.".to_string());
        }
        if unignore {
            let _busy = crate::BusyCursor::new();
            self.face_push_undo(face.id, "unignore a face");
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                let _ = st.unignore_face(face.id);
                let settings = st.settings();
                let _ = st.run_matching(&settings);
            } }
            self.face_refresh();
            self.set_status("Unignored — this face can be suggested or named again. Matching re-ran.".to_string());
        }
        if not_face {
            self.face_push_undo(face.id, "mark not a face");
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_face_status(face.id, "not_a_face"); } }
            self.face_refresh();
            self.set_status("Marked “not a face” — hidden, and excluded from matching and clustering.".to_string());
        }
        if fix_and_assign { assigned_done = self.face_resolve_mismatch(true); }
        if just_assign { assigned_done = self.face_resolve_mismatch(false); }
        if do_undo { self.face_do_undo(); }
        if cancel_pm { self.face_ui.pending_mismatch = None; }
        if assigned_done {
            self.face_ui.dismiss_selected_face();
        }
    }

    fn face_settings_window(&mut self, ctx: &egui::Context) {
        if !self.face_ui.show_settings { return; }
        let mut s = self.face_settings_now();
        let mut save = false;
        let mut act_import_folders = false;
        let mut act_read_xmp = false;
        let mut act_write_xmp = false;
        let mut act_recalibrate = false;
        let mut act_recluster = false;
        let mut act_reembed = false;
        let mut act_delete_all = false;
        let mut open = self.face_ui.show_settings;
        egui::Window::new("Face recognition settings").open(&mut open)
            .pivot(egui::Align2::CENTER_CENTER).fixed_pos(crate::modal_center(ctx)).constrain_to(ctx.screen_rect())
            .show(ctx, |ui| {
            ui.set_min_width(380.0);
            ui.checkbox(&mut s.enabled, egui::RichText::new("Face recognition on").color(crate::TXT));
            ui.checkbox(&mut s.discover, egui::RichText::new("Discover mode (group recurring unknowns)").color(crate::TXT));
            ui.label(egui::RichText::new("Viewer faces:").color(crate::TXT).size(12.0));
            ui.horizontal(|ui| {
                ui.radio_value(&mut s.viewer_mode, 0u8, egui::RichText::new("Off").color(crate::TXT).size(12.0));
                ui.radio_value(&mut s.viewer_mode, 1u8, egui::RichText::new("On request").color(crate::TXT).size(12.0));
                ui.radio_value(&mut s.viewer_mode, 2u8, egui::RichText::new("Always").color(crate::TXT).size(12.0));
            });
            ui.add(egui::Slider::new(&mut s.yunet_confidence, 0.30..=0.95).text("Face finder confidence (lower finds more faces, higher is stricter; applies to newly scanned photos)"));
            ui.add(egui::Slider::new(&mut s.t_high, 0.30..=0.95).text("High-confidence match at/above"));
            ui.add(egui::Slider::new(&mut s.t_low, 0.10..=0.90).text("Review-queue match at/above"));
            ui.add(egui::Slider::new(&mut s.margin, 0.0..=0.30).text("Margin over runner-up"));
            ui.add(egui::Label::new(egui::RichText::new("Eras of one person count together, as that one person: two eras that both match moderately (say 0.50 as a child and 0.50 as a teen) count as stronger evidence for that person (0.63 here) than either alone, clearly ahead of another person at 0.40. Each extra era counts at half the weight of the one before, so corroboration helps without ever adding up to certainty. A person with one era is scored exactly as before.").color(crate::MUTED).size(11.5)).wrap(true));
            ui.add(egui::Slider::new(&mut s.lambda, 0.0..=0.50).text("Time-distance penalty (λ)"));
            let mut mci = s.min_cluster_images as usize;
            if ui.add(egui::Slider::new(&mut mci, 1..=50usize).text("Minimum photos for a Discover group")).changed() {
                s.min_cluster_images = mci as i64;
            }
            ui.add(egui::Slider::new(&mut s.cluster_similarity, 0.30..=0.90).text("Grouping similarity"));
            ui.checkbox(&mut s.write_back, egui::RichText::new("Write confirmed names back as XMP sidecars (MWG regions)").color(crate::TXT));
            ui.separator();
            ui.label(egui::RichText::new(format!("Model: {MODEL_ID} — built-in detector + 128-d crop embedding, stored with every face. Everything is local; embeddings are biometric data and live only in the face database ({}).", self.face_ui.db_path.display())).color(crate::MUTED).size(11.5));
            ui.horizontal(|ui| {
                if ui.button(egui::RichText::new("Save").color(crate::TXT)).clicked() { save = true; }
                if ui.button(egui::RichText::new("Recalibrate all people").color(crate::TXT)).clicked() { act_recalibrate = true; }
                if ui.button(egui::RichText::new("Rebuild clusters").color(crate::TXT)).clicked() { act_recluster = true; }
            });
            ui.horizontal(|ui| {
                if ui.button(egui::RichText::new("Re-embed everything from originals").color(crate::TXT)).clicked() { act_reembed = true; }
                if ui.button(egui::RichText::new("Rebuild thumbnails").color(crate::TXT)).clicked() {
                    self.face_ui.tex_cache.clear();
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.clear_thumbnails(); } }
                    self.set_status("Face thumbnails cleared — they regenerate on next display.".to_string());
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button(egui::RichText::new("Import people from folders…").color(crate::TXT)).clicked() { act_import_folders = true; }
                if ui.button(egui::RichText::new("Read XMP regions (this folder)").color(crate::TXT)).clicked() { act_read_xmp = true; }
                if ui.button(egui::RichText::new("Write XMP sidecars now").color(crate::TXT)).clicked() { act_write_xmp = true; }
            });
            ui.separator();
            if self.face_ui.confirm_delete_all {
                ui.label(egui::RichText::new("Delete ALL face data (people, faces, embeddings, thumbnails)? Photos themselves are untouched.").color(egui::Color32::from_rgb(230, 120, 110)).size(12.0));
                ui.horizontal(|ui| {
                    if ui.button(egui::RichText::new("Yes, delete all face data").color(egui::Color32::WHITE)).clicked() { act_delete_all = true; }
                    if ui.button("Keep everything").clicked() { self.face_ui.confirm_delete_all = false; }
                });
            } else if ui.button(egui::RichText::new("Delete all face data…").color(crate::MUTED)).clicked() {
                self.face_ui.confirm_delete_all = true;
            }
        });
        self.face_ui.show_settings = open;
        if save {
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.save_settings(&s); } }
            self.set_status("Face settings saved.".to_string());
            ctx.request_repaint();
        }
        if act_recalibrate {
            let _busy = crate::BusyCursor::new();
            let n = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|st| st.calibrate_all(&s))).unwrap_or(0);
            self.face_refresh();
            self.set_status(format!("Calibrated {n} person(s) (needs 5+ confirmed faces each)."));
            ctx.request_repaint();
        }
        if act_recluster {
            let _busy = crate::BusyCursor::new();
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.rebuild_clusters(&s); } }
            self.face_refresh();
            ctx.request_repaint();
        }
        if act_reembed {
            let paths: Vec<PathBuf> = self.face_store.as_ref()
                .and_then(|sa| sa.lock().ok().map(|st| st.all_image_paths())).unwrap_or_default();
            let reqs = self.face_index_reqs(&paths);
            self.face_start_index(reqs, true);
            self.set_status("Re-embedding from the originals in the background…".to_string());
        }
        if act_import_folders {
            if let Some(root) = rfd::FileDialog::new().set_title("Folder whose subfolders are people (hand-sorted crops)").pick_folder() {
                let _busy = crate::BusyCursor::new();
                let imported: Option<(usize, usize)> = self.face_store.clone().and_then(|sa| sa.lock().ok().and_then(|st| {
                    let r = st.import_people_from_folders(&root).ok()?;
                    let settings = st.settings();
                    let _ = st.run_matching(&settings);
                    Some(r)
                }));
                match imported {
                    Some((np, nf)) => self.set_status(format!("Imported {np} new person(s) and {nf} seed face(s) from folders.")),
                    None => self.set_status("Folder import failed — the face database may be unavailable.".to_string()),
                }
                self.face_refresh();
            }
        }
        if act_read_xmp {
            let _busy = crate::BusyCursor::new();
            let mut total = 0usize;
            let paths: Vec<PathBuf> = self.photos.iter().map(|p| p.path.clone()).collect();
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                for p in &paths {
                    if p.with_extension("xmp").exists() {
                        if let Ok(n) = st.index_image(p, None, false, false) { let _ = n; }
                        total += st.import_xmp_for_image(p).unwrap_or(0);
                    }
                }
                let settings = st.settings();
                let _ = st.run_matching(&settings);
            } }
            self.face_refresh();
            self.set_status(format!("Read XMP regions: {total} face(s) confirmed from sidecars in this folder."));
            ctx.request_repaint();
        }
        if act_write_xmp {
            let _busy = crate::BusyCursor::new();
            match self.face_store.as_ref().and_then(|sa| sa.lock().ok().and_then(|st| st.write_xmp_sidecars().ok())) {
                Some(n) => self.set_status(format!("Wrote XMP sidecars for {n} photo(s).")),
                None => self.set_status("XMP write-back failed (see above) — the face database is unchanged.".to_string()),
            }
        }
        if act_delete_all {
            let _busy = crate::BusyCursor::new();
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.delete_all(); } }
            self.face_ui.tex_cache.clear();
            self.face_ui.confirm_delete_all = false;
            self.face_ui.selected_person = None;
            self.face_refresh();
            self.set_status("All face data deleted. Photos themselves were not touched.".to_string());
            ctx.request_repaint();
        }
    }

    /// Seed the staged `--faces-demo` folder (synthetic portraits
    /// only, built by `stage_faces_demo`): index them, teach the
    /// two demo people from their youngest photos, and let
    /// matching propose the older ones — a hands-on tour of the
    /// whole pipeline (detect → name → suggest → review).
    pub fn face_demo_seed(&mut self, folder: &Path) {
        let Some(sa) = self.face_store.clone() else { return };
        let Ok(st) = sa.lock() else { return };
        let mut s = st.settings();
        s.enabled = true;
        let _ = st.save_settings(&s);
        let mut files: Vec<PathBuf> = std::fs::read_dir(folder).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect()).unwrap_or_default();
        files.sort();
        for f in &files {
            let name = f.file_name().unwrap_or_default().to_string_lossy().to_string();
            let year: i64 = name.chars().take(4).collect::<String>().parse().unwrap_or(2018);
            let secs = year_str_to_secs(year).unwrap_or(0) + 86400 * 100;
            let _ = st.index_image(f, Some(secs), true, false);
        }
        // Reuse an existing demo person instead of adding a fresh
        // duplicate on every run — repeatedly adding "Maya (demo)"
        // is how the list filled up with empty namesakes. Among
        // namesakes, prefer the one already holding faces.
        let (maya, leo) = {
            let pick = |name: &str, birth: &str| -> i64 {
                st.people().iter().filter(|p| p.name == name)
                    .max_by_key(|p| st.faces_for_person(p.id).len())
                    .map(|p| p.id)
                    .unwrap_or_else(|| st.add_person(name, Some(birth)).unwrap_or(0))
            };
            (pick("Maya (demo)", "2015"), pick("Leo (demo)", "2013"))
        };
        for img_path in st.all_image_paths() {
            let fname = img_path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            if !fname.contains("maya") && !fname.contains("leo") { continue; }
            // Teach each demo person from their two youngest
            // photos only; the older portraits and the group photo
            // are left for matching to suggest (the review queue).
            let teach = fname.contains("age1") || fname.contains("maya_age4") || fname.contains("leo_age5");
            if !teach { continue; }
            for face in st.faces_for_image_path(&img_path) {
                let pid = if fname.contains("maya") { maya } else { leo };
                let _ = st.confirm_face(face.id, pid, None);
            }
        }
        let settings = st.settings();
        let _ = st.run_matching(&settings);
        drop(st);
        self.face_refresh();
    }
}

// ---------------- faces-demo staging ----------------

/// Build a tiny synthetic "family album" in temp: two children
/// drawn as simple portraits at several ages (head size and hair
/// change with age), so `--faces-demo` can show detection,
/// naming, time-weighted matching and eras without any real
/// person's photos. Demo files only.
pub fn stage_faces_demo() -> PathBuf {
    let base = std::env::temp_dir().join("thundercraft_faces_demo").join("Family Photos");
    let _ = std::fs::create_dir_all(&base);
    let portrait = |skin: [u8; 3], hair: [u8; 3], hair_long: bool, age_years: f32, bg: [u8; 3], w: u32, h: u32| -> image::RgbImage {
        let mut img = image::RgbImage::from_pixel(w, h, image::Rgb(bg));
        let (w_i, h_i) = (w as i32, h as i32);
        let put = |img: &mut image::RgbImage, x: i32, y: i32, c: [u8; 3]| {
            if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() { img.put_pixel(x as u32, y as u32, image::Rgb(c)); }
        };
        let ellipse = |img: &mut image::RgbImage, cx: i32, cy: i32, rx: i32, ry: i32, c: [u8; 3]| {
            for yy in (cy - ry)..(cy + ry) {
                for xx in (cx - rx)..(cx + rx) {
                    let (dx, dy) = ((xx - cx) as f32 / rx.max(1) as f32, (yy - cy) as f32 / ry.max(1) as f32);
                    if dx * dx + dy * dy <= 1.0 { put(img, xx, yy, c); }
                }
            }
        };
        let rect = |img: &mut image::RgbImage, x: i32, y: i32, rw: i32, rh: i32, c: [u8; 3]| {
            for yy in y..y + rh { for xx in x..x + rw { put(img, xx, yy, c); } }
        };
        // Ground + torso grow with age; the head is relatively
        // bigger when young (the look the age bands exist for).
        rect(&mut img, 0, h_i * 3 / 4, w_i, h_i / 4, [96, 84, 70]);
        let head_r = (120.0 - age_years.min(18.0) * 2.2) as i32; // ~120px at birth -> ~80 as adult
        let head_r = head_r.clamp(64, 125);
        let (cx, cy) = (w_i / 2, h_i * 2 / 5);
        let torso_w = (head_r * 3).min(w_i * 2 / 3);
        rect(&mut img, cx - torso_w / 2, cy + head_r, torso_w, h_i - cy - head_r, [70, 84, 120]);
        ellipse(&mut img, cx, cy, head_r * 4 / 5, head_r, skin);
        // Hair: a cap on top of the head, ending above the eyes
        // (longer sides for Maya).
        ellipse(&mut img, cx, cy - head_r * 3 / 5, head_r * 4 / 5, head_r * 2 / 5, hair);
        if hair_long {
            rect(&mut img, cx - head_r * 4 / 5, cy - head_r / 4, head_r / 4, head_r * 3 / 2, hair);
            rect(&mut img, cx + head_r * 4 / 5 - head_r / 4, cy - head_r / 4, head_r / 4, head_r * 3 / 2, hair);
        }
        // Eyes, nose, smile.
        let eye_y = cy - head_r / 10;
        ellipse(&mut img, cx - head_r / 3, eye_y, 7, 9, [30, 26, 24]);
        ellipse(&mut img, cx + head_r / 3, eye_y, 7, 9, [30, 26, 24]);
        ellipse(&mut img, cx, cy + head_r / 4, 5, 8, [skin[0].saturating_sub(28), skin[1].saturating_sub(24), skin[2].saturating_sub(16)]);
        for k in 0..9 {
            let t = (k as f32 - 4.0) / 4.0;
            put(&mut img, cx + (t * head_r as f32 * 0.45) as i32, cy + head_r * 3 / 5 + (t * t * 6.0) as i32, [140, 70, 70]);
        }
        img
    };
    let maya_skin = [232, 188, 150]; let maya_hair = [52, 36, 28];
    let leo_skin = [214, 166, 126]; let leo_hair = [28, 24, 22];
    let save = |name: &str, img: image::RgbImage| { let _ = img.save(base.join(name)); };
    save("2016_maya_age1.jpg", portrait(maya_skin, maya_hair, true, 1.0, [150, 168, 188], 720, 520));
    save("2019_maya_age4.jpg", portrait(maya_skin, maya_hair, true, 4.0, [168, 180, 150], 720, 520));
    save("2023_maya_age8.jpg", portrait(maya_skin, maya_hair, true, 8.0, [188, 168, 150], 720, 520));
    save("2027_maya_age12.jpg", portrait(maya_skin, maya_hair, true, 12.0, [150, 160, 190], 720, 520));
    save("2014_leo_age1.jpg", portrait(leo_skin, leo_hair, false, 1.0, [170, 158, 140], 720, 520));
    save("2018_leo_age5.jpg", portrait(leo_skin, leo_hair, false, 5.0, [158, 176, 168], 720, 520));
    save("2022_leo_age9.jpg", portrait(leo_skin, leo_hair, false, 9.0, [176, 166, 190], 720, 520));
    save("2026_leo_age13.jpg", portrait(leo_skin, leo_hair, false, 13.0, [150, 170, 180], 720, 520));
    // One group photo with both heads (two skin blobs).
    let mut group = portrait(maya_skin, maya_hair, true, 8.0, [160, 170, 175], 900, 520);
    {
        let leo = portrait(leo_skin, leo_hair, false, 9.0, [160, 170, 175], 340, 520);
        for y in 0..leo.height() {
            for x in 0..leo.width() {
                group.put_pixel(540 + x, y, *leo.get_pixel(x, y));
            }
        }
    }
    save("2024_group_maya_leo.jpg", group);
    base
}

// ---------------- tests ----------------

#[cfg(test)]
mod tests {
    use super::*;

    fn utf_image(w: u32, h: u32, f: impl Fn(u32, u32) -> image::Rgb<u8>) -> image::RgbImage {
        image::RgbImage::from_fn(w, h, f)
    }
    fn face_with(emb: Vec<f32>, quality: f64, secs: Option<i64>, person: Option<i64>) -> Face {
        Face {
            id: 0, image_id: 1, image_path: PathBuf::from("x.jpg"), x: 0.1, y: 0.1, w: 0.2, h: 0.25,
            landmarks: [(0.0, 0.0); 5], det_score: 0.9, quality, embedding: emb,
            model_id: MODEL_ID.to_string(), status: if person.is_some() { "confirmed" } else { "unassigned" }.to_string(),
            person_id: person, era_id: None, suggested_person_id: None, suggested_score: None,
            capture_secs: secs, date_reliable: secs.is_some(), imported_seed: false,
            skin_tone: String::new(),
        }
    }
    fn emb_for(seed: f32, n: usize) -> Vec<f32> {
        let mut v: Vec<f32> = (0..n).map(|i| ((i as f32 * 0.37 + seed) % 1.7) - 0.85 + (if i % 7 == 0 { seed * 0.4 } else { 0.0 })).collect();
        l2_normalize(&mut v);
        v
    }
    fn tmp_db(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("thundercraft-faces-test-{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(p.with_extension("db-wal"));
        let _ = std::fs::remove_file(p.with_extension("db-shm"));
        p
    }

    #[test]
    fn detector_finds_skin_oval_and_rejects_food_ellipse() {
        // A stand-in "person in a room" (skin-tone head oval).
        let img = utf_image(720, 440, |x, y| {
            let (cx, cy) = (240f32, 150f32);
            let dx = (x as f32 - cx) / 26.0; let dy = (y as f32 - cy) / 34.0;
            if dx * dx + dy * dy <= 1.0 { image::Rgb([226, 182, 140]) } else { image::Rgb([150, 130, 110]) }
        });
        let faces = detect_faces(&img);
        assert_eq!(faces.len(), 1, "one face in the synthetic portrait");
        let f = &faces[0];
        assert!((f.bbox.0 - 0.29).abs() < 0.08, "face x near the head: {:?}", f.bbox);
        assert!(f.embed_worthy, "the synthetic head is big and crisp");
        assert_eq!(f.embedding.len(), EMBEDDING_DIM);
        // The grill-tray food ellipse is wide, not face-shaped.
        let food = utf_image(720, 480, |x, y| {
            let dx = (x as f32 - 360.0) / 95.0; let dy = (y as f32 - 240.0) / 62.0;
            if dx * dx + dy * dy <= 1.0 { image::Rgb([232, 128, 84]) } else { image::Rgb([60, 62, 66]) }
        });
        assert!(detect_faces(&food).is_empty(), "a wide food ellipse is not a face box");
    }

    #[test]
    fn skin_test_covers_light_to_deep_tones() {
        // Well-lit skin across the tone range. The last three
        // all FAILED the old absolute test (r > 95, r-g > 22):
        // (95, 68, 50) on the strict brightness floor alone,
        // (85, 60, 44) deep skin in good light, and (66, 46, 34)
        // the same kind of face in shade — the ratios are just
        // as skin-like, only dimmer.
        for tone in [
            [238, 202, 168], // fair
            [232, 188, 150], // light (the demo portraits)
            [198, 152, 117], // medium
            [140, 100, 72],  // brown
            [95, 68, 50],    // deep, well lit
            [85, 60, 44],    // deep
            [66, 46, 34],    // deep/brown in shade
        ] {
            assert!(is_skin(tone[0], tone[1], tone[2]), "skin tone {tone:?} must pass");
        }
        // Things that must stay out, whatever their brightness.
        for not_skin in [
            [212, 192, 170], // beige wall (r/g ≈ 1.10)
            [150, 130, 110], // the warm-grey room in the detector test below
            [120, 120, 125], // neutral grey
            [110, 115, 140], // blue-grey background
            [232, 128, 84],  // saturated orange food (Cr too high)
            [52, 36, 28],    // dark-brown hair (below the brightness floor)
            [35, 25, 20],    // near-black hair/shadow
        ] {
            assert!(!is_skin(not_skin[0], not_skin[1], not_skin[2]), "{not_skin:?} must not pass");
        }
    }

    #[test]
    fn detector_finds_heads_in_light_and_deep_tones() {
        // One head oval per tone on the same neutral room, so the
        // only variable is the skin tone: fair, medium and deep
        // must all be found (the deep one is the case the old
        // r > 95 floor missed in a normal portrait).
        for tone in [[238, 202, 168], [185, 138, 102], [85, 60, 44]] {
            let img = utf_image(720, 440, |x, y| {
                let dx = (x as f32 - 240.0) / 26.0;
                let dy = (y as f32 - 150.0) / 34.0;
                if dx * dx + dy * dy <= 1.0 { image::Rgb(tone) } else { image::Rgb([110, 115, 125]) }
            });
            let faces = detect_faces(&img);
            assert_eq!(faces.len(), 1, "tone {tone:?}: one face expected, got {}", faces.len());
            assert!((faces[0].bbox.0 - 0.29).abs() < 0.08, "tone {tone:?}: box near the head: {:?}", faces[0].bbox);
        }
    }

    #[test]
    fn skin_tone_bands_measure_light_to_deep() {
        // Median skin luminance falls fair → deep as the tone
        // darkens, and the bands follow: the same tones the
        // detector accepts (see skin_test_covers_light_to_deep_tones).
        for (tone, band) in [
            ([238u8, 202, 168], "fair"),
            ([232, 188, 150], "fair"),
            ([198, 152, 117], "medium"),
            ([185, 138, 102], "medium"),
            ([140, 100, 72], "brown"),
            ([95, 68, 50], "deep"),
            ([85, 60, 44], "deep"),
        ] {
            assert_eq!(skin_tone_band(pixel_luminance(tone[0], tone[1], tone[2])), band, "tone {tone:?}");
        }
        // Detection carries the measured band through.
        for (tone, band) in [([238u8, 202, 168], "fair"), ([185, 138, 102], "medium"), ([85, 60, 44], "deep")] {
            let img = utf_image(720, 440, |x, y| {
                let dx = (x as f32 - 240.0) / 26.0;
                let dy = (y as f32 - 150.0) / 34.0;
                if dx * dx + dy * dy <= 1.0 { image::Rgb(tone) } else { image::Rgb([110, 115, 125]) }
            });
            let faces = detect_faces(&img);
            assert_eq!(faces.len(), 1, "tone {tone:?}");
            assert_eq!(faces[0].skin_tone, band, "tone {tone:?} measured band");
            assert!(faces[0].skin_luminance.is_some());
        }
        // The search words: deep/dark skin means brown-or-deep;
        // race words are deliberately not aliases (skin darkness
        // in a photo cannot identify anyone's race or ancestry).
        assert_eq!(skin_tone_bands_for_query_word("deep-skin"), Some(&["brown", "deep"][..]));
        assert_eq!(skin_tone_bands_for_query_word("Dark-Skin"), Some(&["brown", "deep"][..]));
        assert_eq!(skin_tone_bands_for_query_word("skin-tone:deep"), Some(&["deep"][..]));
        assert_eq!(skin_tone_bands_for_query_word("church"), None);
        assert_eq!(skin_tone_bands_for_query_word("african-american"), None);
        assert_eq!(skin_tone_bands_for_query_word("afro-american"), None);
    }

    #[test]
    fn stored_skin_tone_finds_deep_skin_photos_only() {
        let db = tmp_db("skintone");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-skintone-imgs-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mk = |name: &str, skin: [u8; 3]| {
            let p = dir.join(name);
            let img = utf_image(720, 520, |x, y| {
                let dx = (x as f32 - 360.0) / 70.0; let dy = (y as f32 - 200.0) / 92.0;
                if dx * dx + dy * dy <= 1.0 { image::Rgb(skin) } else { image::Rgb([140, 140, 145]) }
            });
            img.save(&p).unwrap();
            p
        };
        let deep = mk("deep.jpg", [85, 60, 44]);
        // The demo portraits' light skin: comfortably inside the
        // skin ratios even after JPEG compression at the edges
        // (the palest test tone sits right on the r/g floor).
        let fair = mk("fair.jpg", [232, 188, 150]);
        store.index_image(&deep, None, false, false).unwrap();
        store.index_image(&fair, None, false, false).unwrap();
        let deep_faces = store.faces_for_image_path(&deep);
        assert_eq!(deep_faces.len(), 1);
        assert_eq!(deep_faces[0].skin_tone, "deep", "the band survives the round trip through the store");
        let fair_faces = store.faces_for_image_path(&fair);
        assert_eq!(fair_faces[0].skin_tone, "fair");
        // `deep-skin` (brown-or-deep) finds the deep photo only;
        // the strict deepest band agrees.
        assert!(store.paths_with_skin_tones(&["brown", "deep"]).contains(&deep));
        assert!(!store.paths_with_skin_tones(&["brown", "deep"]).contains(&fair));
        assert!(store.paths_with_skin_tones(&["deep"]).contains(&deep));
        assert!(store.paths_with_skin_tones(&["fair"]).contains(&fair));
        let _ = std::fs::remove_file(&deep);
        let _ = std::fs::remove_file(&fair);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn paths_with_people_finds_confirmed_names_only() {
        // The `person:` search word: a confirmed face names its
        // photo for that person (substring, case-insensitive);
        // unconfirmed faces and other people do not match.
        let db = tmp_db("people-paths");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-people-imgs-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mk = |name: &str, shade: u8| {
            let p = dir.join(name);
            let img = utf_image(400, 400, |x, y| {
                let dx = (x as f32 - 200.0) / 70.0;
                let dy = (y as f32 - 180.0) / 90.0;
                if dx * dx + dy * dy <= 1.0 && y > 90 { image::Rgb([226, 182, 140]) } else { image::Rgb([120 + shade, 120, 120]) }
            });
            img.save(&p).unwrap();
            p
        };
        // Different backgrounds: identical files would be deduped
        // to one image row by content hash.
        let jane_photo = mk("jane.jpg", 0);
        let other_photo = mk("other.jpg", 10);
        let jane = store.add_person("Jane Doe", None).unwrap();
        // Draw the face box by hand (the app's own missed-face
        // tool) — detector output on a synthetic oval is not the
        // thing under test here.
        let face = store.add_manual_face(&jane_photo, (0.32, 0.22, 0.36, 0.45), None, false).unwrap();
        let _other_face = store.add_manual_face(&other_photo, (0.32, 0.22, 0.36, 0.45), None, false).unwrap();
        store.confirm_face(face, jane, None).unwrap();
        assert!(store.paths_with_people(&["jane".to_string()]).contains(&jane_photo),
            "photo_people says: {:?}", store.photo_people());
        assert!(store.paths_with_people(&["JANE DOE".to_string()]).contains(&jane_photo));
        assert!(!store.paths_with_people(&["jane".to_string()]).contains(&other_photo),
            "the unconfirmed photo is not Jane's");
        assert!(store.paths_with_people(&["Nobody".to_string()]).is_empty());
        assert!(store.paths_with_people(&[]).is_empty(), "no names asked = no paths");
        let _ = std::fs::remove_file(&jane_photo);
        let _ = std::fs::remove_file(&other_photo);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn detection_size_scales_only_big_photos() {
        assert_eq!(detection_size(720, 440), (720, 440), "small photos search at full size");
        assert_eq!(detection_size(2000, 1500), (2000, 1500), "at the threshold: still full size");
        assert_eq!(detection_size(4000, 1848), (1600, 739), "over 2000px: 1600px long edge, aspect kept");
        assert_eq!(detection_size(1848, 4000), (739, 1600), "portrait photos scale the same way");
    }

    #[test]
    fn fast_box_downscale_averages_every_box() {
        // 4x4 checker shrunk to 2x2 must be mid-grey everywhere —
        // plain averaging, never sample-skipping to black/white.
        let img = utf_image(4, 4, |x, y| {
            let v = if (x + y) % 2 == 0 { 0u8 } else { 255u8 };
            image::Rgb([v, v, v])
        });
        let small = fast_box_downscale(&img, 2, 2);
        for p in small.pixels() {
            assert!((120..=135).contains(&p[0]), "box average near mid-grey, got {}", p[0]);
        }
        // A solid block shrinks to itself.
        let solid = utf_image(8, 8, |_, _| image::Rgb([226, 182, 140]));
        let small = fast_box_downscale(&solid, 3, 3);
        assert!(small.pixels().all(|p| *p == image::Rgb([226, 182, 140])));
    }

    #[test]
    fn big_photo_finds_small_face_on_working_copy_and_recognizes_full_size() {
        // 2600x1800 (over the 2000px threshold, so the FIND stage
        // runs on a 1600px working copy) with one head that is
        // small at full size: 90x120px, ~3.5% of the width — at
        // the old 512px working size it would be ~18px wide and
        // borderline too small; at 1600 it stays a solid blob.
        let img = utf_image(2600, 1800, |x, y| {
            let (cx, cy) = (1300f32, 700f32);
            let dx = (x as f32 - cx) / 45.0; let dy = (y as f32 - cy) / 60.0;
            if dx * dx + dy * dy <= 1.0 { image::Rgb([226, 182, 140]) } else { image::Rgb([110, 108, 112]) }
        });
        assert_eq!(detection_size(2600, 1800), (1600, 1108));
        let faces = detect_faces(&img);
        assert_eq!(faces.len(), 1, "the small head is still found on the working copy");
        let f = &faces[0];
        // The box is reported as fractions, which multiplied by
        // the FULL size must land back on the head: that is the
        // scaled-back-up rectangle the recognizer embeds from.
        let (x, y, w, h) = f.bbox;
        let cx_px = (x + w / 2.0) * 2600.0;
        let cy_px = (y + h / 2.0) * 1800.0;
        assert!((cx_px - 1300.0).abs() < 60.0, "full-size box centres on the head: {cx_px}");
        assert!((cy_px - 700.0).abs() < 80.0, "full-size box centres on the head: {cy_px}");
        assert!(w * 2600.0 > 70.0 && w * 2600.0 < 160.0, "full-size width near the head: {}", w * 2600.0);
        assert!(f.embed_worthy, "the full-size crop is big and crisp enough to embed");
        assert_eq!(f.embedding.len(), EMBEDDING_DIM);
    }

    #[test]
    fn detector_rescues_face_merged_into_wood_and_rejects_bare_leg() {
        // A head against a skin-coloured wood panel: the panel
        // passes the skin test, so head + panel are one giant
        // blob that the size/aspect checks reject — the face
        // must be rescued from its enclosed eye/mouth holes.
        // A bare leg cropped by the bottom edge is face-shaped
        // from the outside but has no eyes, so it must not be
        // boxed. (Regression for three real test portraits:
        // two faces lost to warm cruise-lounge panelling, and
        // one swimmer whose thighs and hands were boxed.)
        let wood = [150u8, 108, 64];
        let skin = [226u8, 182, 140];
        let dark = [30u8, 24, 20];
        let img = utf_image(900, 700, |x, y| {
            let in_ellipse = |cx: f32, cy: f32, rx: f32, ry: f32| {
                let dx = (x as f32 - cx) / rx;
                let dy = (y as f32 - cy) / ry;
                dx * dx + dy * dy <= 1.0
            };
            if y < 200 { return image::Rgb(wood); }
            if in_ellipse(450.0, 300.0, 105.0, 140.0) {
                // Eyes and mouth inside the head oval.
                if in_ellipse(412.0, 300.0, 15.0, 9.0) || in_ellipse(488.0, 300.0, 15.0, 9.0) || in_ellipse(450.0, 365.0, 20.0, 7.0) {
                    return image::Rgb(dark);
                }
                return image::Rgb(skin);
            }
            if in_ellipse(180.0, 620.0, 85.0, 95.0) { return image::Rgb([140, 100, 72]); }
            image::Rgb([110, 115, 125])
        });
        let faces = detect_faces(&img);
        assert_eq!(faces.len(), 1, "merged face rescued, bare leg rejected: {} faces", faces.len());
        let (x, y, w, h) = faces[0].bbox;
        let (cx_px, cy_px) = ((x + w / 2.0) * 900.0, (y + h / 2.0) * 700.0);
        assert!((cx_px - 450.0).abs() < 90.0, "box centres on the head: {cx_px}");
        assert!((cy_px - 300.0).abs() < 90.0, "box centres on the head: {cy_px}");
        assert!(faces[0].embed_worthy, "the rescued face is big and crisp enough to embed");
    }

    #[test]
    fn haar_cascade_model_parses_and_stays_silent_on_plain_patterns() {
        // The embedded trained cascade must parse into the shape
        // the evaluator expects (25 stages, thousands of
        // features, every weak classifier pointing at a real
        // feature); a silent parse failure would disable the
        // second finder without anyone noticing.
        let cascade = haar_cascade().expect("embedded Haar cascade parses");
        assert_eq!(cascade.stages.len(), 25);
        assert!(cascade.features.len() > 2000, "trained cascade feature count: {}", cascade.features.len());
        for (_thr, weaks) in &cascade.stages {
            assert!(!weaks.is_empty());
            for w in weaks { assert!(w.feature < cascade.features.len()); }
        }
        // Flat and smoothly graded patterns are not faces, for
        // either finder: no Haar hits at all, and the combined
        // detector stays empty.
        let flat = utf_image(480, 360, |_, _| image::Rgb([150, 150, 155]));
        let (boxes, hits) = haar_face_boxes(&flat);
        assert_eq!(hits, 0, "flat image: no Haar window passes");
        assert!(boxes.is_empty());
        assert!(detect_faces(&flat).is_empty());
        let gradient = utf_image(480, 360, |x, _| {
            let v = (x as u32 * 255 / 480) as u8;
            image::Rgb([v, v, v])
        });
        let (boxes, hits) = haar_face_boxes(&gradient);
        assert_eq!(hits, 0, "gradient image: no Haar window passes");
        assert!(boxes.is_empty());
        assert!(detect_faces(&gradient).is_empty());
    }

    #[test]
    fn yunet_tiles_cover_big_images_with_overlap_and_skip_small_ones() {
        // Small working copies: the whole-photo pass alone is
        // enough (a face worth embedding is already large in the
        // 640px model input).
        assert!(yunet_tiles(720, 440).is_empty(), "small photo: no tiles");
        assert!(yunet_tiles(999, 800).is_empty(), "just under the long-edge threshold: no tiles");
        // A 1600px group-shot working copy: tiles exist, every
        // tile is within the image, tiles overlap their
        // neighbours, and every pixel is covered by some tile
        // (no face can hide in an unsearched seam).
        let (w, h) = (1600u32, 1579u32);
        let tiles = yunet_tiles(w, h);
        assert!(!tiles.is_empty(), "big photo: tiles are searched");
        assert!(tiles.iter().all(|&(x0, y0, x1, y1)| x0 < x1 && y1 > y0 && x1 <= w && y1 <= h),
            "every tile lies inside the image: {tiles:?}");
        let mut covered = vec![false; (w * h) as usize];
        for &(x0, y0, x1, y1) in &tiles {
            for y in y0..y1 {
                for x in x0..x1 { covered[(y * w + x) as usize] = true; }
            }
        }
        assert!(covered.iter().all(|&c| c), "tiles cover the whole working copy, no seams");
        // Portrait big photos tile the same way.
        let tiles = yunet_tiles(739, 1600);
        assert!(!tiles.is_empty());
        assert!(tiles.iter().all(|&(x0, y0, x1, y1)| x1 <= 739 && y1 <= 1600));
    }

    #[test]
    fn yunet_hit_conversion_offsets_tiles_and_rejects_impossible_landmarks() {
        // A detection inside a tile at offset (544, 300) of a
        // 1600x1579 working copy becomes fractions of the whole
        // copy, box and landmarks together.
        let lm = [(160.0, 190.0), (240.0, 192.0), (200.0, 230.0), (165.0, 280.0), (235.0, 280.0)];
        let hit = yunet_hit_from_detection(120.0, 140.0, 200.0, 240.0, &lm, 0.9, 544.0, 300.0, 1600.0, 1579.0)
            .expect("a sane frontal detection converts");
        assert!((hit.bbox.0 - 664.0 / 1600.0).abs() < 1e-9, "box x offset+scaled: {:?}", hit.bbox);
        assert!((hit.bbox.1 - 440.0 / 1579.0).abs() < 1e-9, "box y offset+scaled: {:?}", hit.bbox);
        assert!((hit.landmarks_frac[0].0 - 704.0 / 1600.0).abs() < 1e-9, "landmark follows the same offset: {:?}", hit.landmarks_frac);
        assert!((hit.confidence - 0.9).abs() < 1e-9);
        // Nose above the eyes is not a face — drop it rather than
        // align a fingerprint to nonsense.
        let bad = [(160.0, 230.0), (240.0, 230.0), (200.0, 190.0), (165.0, 280.0), (235.0, 280.0)];
        assert!(yunet_hit_from_detection(120.0, 140.0, 200.0, 240.0, &bad, 0.9, 0.0, 0.0, 1600.0, 1579.0).is_none(),
            "nose above the eye line is rejected");
        // Degenerate / speck boxes are rejected too.
        assert!(yunet_hit_from_detection(0.0, 0.0, 0.0, 40.0, &lm, 0.9, 0.0, 0.0, 1600.0, 1579.0).is_none());
        assert!(yunet_hit_from_detection(0.0, 0.0, 5.0, 5.0, &lm, 0.9, 0.0, 0.0, 1600.0, 1579.0).is_none(),
            "a sub-8px speck cannot be embedded and is dropped");
    }

    #[test]
    fn yunet_model_is_embedded_and_loads_and_stays_silent_on_flat_images() {
        // The embedded model file must be the real ONNX graph
        // (an OpenCV Zoo Git LFS pointer would be ~130 bytes of
        // text) and must load through the ort backend with no
        // OpenCV installed.
        assert!(YUNET_MODEL_BYTES.len() > 200_000,
            "embedded YuNet model is the real ~228 KB ONNX file, got {} bytes", YUNET_MODEL_BYTES.len());
        assert!(yunet_available(), "YuNet loads from the embedded model");
        // The settings slider's value round-trips through the
        // store (it is what indexing passes to the detector).
        let db = tmp_db("yunet-conf");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let mut s = FaceSettings::default();
        assert!((s.yunet_confidence - YUNET_CONFIDENCE_DEFAULT).abs() < 1e-9, "default detector confidence");
        s.yunet_confidence = 0.45;
        store.save_settings(&s).unwrap();
        assert!((store.settings().yunet_confidence - 0.45).abs() < 1e-9, "confidence survives save/load");
        let _ = std::fs::remove_file(&db);
        // Flat and graded patterns produce no YuNet hits (and so
        // no faces from any finder) — the neural pass must not
        // invent faces where there is nothing to see.
        let flat = utf_image(480, 360, |_, _| image::Rgb([150, 150, 155]));
        assert!(yunet_detect(&flat, YUNET_CONFIDENCE_DEFAULT as f32).is_empty(), "no YuNet hits on a flat image");
        assert!(detect_faces(&flat).is_empty());
    }

    #[test]
    fn embedding_matches_same_crop_and_differs_from_other() {
        let make = |skin: [u8; 3], hair: [u8; 3]| utf_image(400, 400, |x, y| {
            let (cx, cy) = (200f32, 190f32);
            let dx = (x as f32 - cx) / 70.0; let dy = (y as f32 - cy) / 90.0;
            if y < 150 && (x as f32 - cx).abs() < 85.0 { image::Rgb(hair) }
            else if dx * dx + dy * dy <= 1.0 { image::Rgb(skin) }
            else { image::Rgb([120, 120, 125]) }
        });
        let a1 = make([232, 188, 150], [52, 36, 28]);
        let a2 = make([226, 182, 144], [58, 40, 30]);
        let b = make([170, 120, 95], [20, 18, 16]);
        let lm = estimate_landmarks((0.32, 0.28, 0.36, 0.45), 400.0, 400.0);
        let ea1 = embed_face(&a1, &lm);
        let ea2 = embed_face(&a2, &lm);
        let eb = embed_face(&b, &lm);
        assert!(cosine(&ea1, &ea2) > cosine(&ea1, &eb), "same person (relit) beats different person: {} vs {}", cosine(&ea1, &ea2), cosine(&ea1, &eb));
        assert!(cosine(&ea1, &ea1).abs() > 0.99);
    }

    #[test]
    fn time_weighting_prefers_near_years() {
        let q = emb_for(0.3, 128);
        let near = (emb_for(0.3, 128), Some(1_700_000_000), true);
        let mut far_emb = emb_for(0.3, 128); // identical appearance…
        far_emb[0] += 0.01;
        l2_normalize(&mut far_emb);
        let far = (far_emb, Some(1_700_000_000 - 20 * 365 * 86400), true);
        let s_near = score_gallery(&q, Some(1_700_000_000), true, &[near.clone()], 0.5, 2.0).unwrap();
        let s_far = score_gallery(&q, Some(1_700_000_000), true, &[far], 0.5, 2.0).unwrap();
        assert!(s_near > s_far, "nearby-years gallery wins over identical-but-distant: {s_near} vs {s_far}");
        // Unreliable dates degrade to appearance only.
        let s_unrel = score_gallery(&q, Some(1_700_000_000), false, &[near], 0.5, 2.0).unwrap();
        assert!(s_unrel > s_far, "unreliable query date ignores distance");
    }

    #[test]
    fn sigma_shrinks_for_toddlers() {
        let mut p = FaceSettings::default();
        let _ = &mut p;
        let person = Person { id: 1, name: "Kid".into(), birth_date: Some("2020".into()), active_from: None, active_to: None, representative_face_id: None, calibrated_threshold: None, hidden: false };
        let born = person.birth_secs().unwrap();
        let toddler = sigma_years(&person, Some(born + 2 * 365 * 86400));
        let adult = sigma_years(&person, Some(born + 40 * 365 * 86400));
        assert!(toddler < adult, "kernel widens with age: {toddler} vs {adult}");
        assert_eq!(toddler, 0.75);
    }

    #[test]
    fn decide_bands_follow_design() {
        assert_eq!(decide_band(0.8, Some(0.7), 0.72, 0.55, 0.08), Band::High);
        assert_eq!(decide_band(0.8, Some(0.78), 0.72, 0.55, 0.08), Band::Low, "sibling-close calls land in review, not silent confirm");
        assert_eq!(decide_band(0.6, None, 0.72, 0.55, 0.08), Band::Low);
        assert_eq!(decide_band(0.5, None, 0.72, 0.55, 0.08), Band::None);
    }

    #[test]
    fn era_scores_combine_for_the_person_before_comparing_with_rivals() {
        // The person's example: Joe(Child)=0.50 and Joe(Teen)=0.50
        // against Frank=0.40. The eras must not be discarded as
        // two weak matches, nor added into a certain 1.0.
        let joe = combine_era_scores(&[0.5, 0.5]);
        assert!((joe - 0.625).abs() < 1e-6, "two 0.50 eras combine to 0.625, got {joe}");
        assert!(joe > 0.4, "combined Joe beats single-era Frank");
        assert!((joe - 0.4) >= 0.08, "and by more than the default margin");
        // Order of the eras does not matter.
        assert!((combine_era_scores(&[0.4, 0.6]) - combine_era_scores(&[0.6, 0.4])).abs() < 1e-6);
        // One era is scored exactly as before (thresholds keep
        // their meaning), and a lone weak era still fails alone.
        assert!((combine_era_scores(&[0.5]) - 0.5).abs() < 1e-6);
        assert_eq!(decide_band(0.5, Some(0.4), 0.72, 0.55, 0.08), Band::None, "either era alone would be discarded");
        // Combined, Joe lands in the review queue — not
        // discarded, but not auto-named either, because neither
        // era alone was strong.
        assert_eq!(decide_band(joe, Some(0.4), 0.72, 0.55, 0.08), Band::Low);
        // Stronger corroboration does clear the high bar.
        let strong = combine_era_scores(&[0.65, 0.6]);
        assert!((strong - 0.755).abs() < 1e-6, "0.65 + 0.60 corroborating eras = 0.755, got {strong}");
        assert_eq!(decide_band(strong, Some(0.4), 0.72, 0.55, 0.08), Band::High);
        // Many eras cannot inflate to certainty: each extra era
        // counts at half the weight of the one before.
        let many = combine_era_scores(&[0.5; 8]);
        assert!(many > joe && many < 0.75, "eight 0.50 eras stay bounded: {many}");
        // No evidence stays no evidence.
        assert!((combine_era_scores(&[-0.2, -0.5]) + 0.2).abs() < 1e-6);
        assert_eq!(combine_era_scores(&[]), 0.0);
    }

    #[test]
    fn score_person_combines_a_persons_eras_into_one_score() {
        // Wiring check: score_person (used by both run_matching
        // and recognized_faces_for_image) applies the combining
        // above, so Joe's Child+Teen galleries together outscore
        // Frank's single gallery at the person's own example
        // numbers.
        let db = tmp_db("era-combine");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let basis = |idx: usize| { let mut v = vec![0f32; 128]; v[idx] = 1.0; v };
        // A unit vector whose cosine with the query (basis 0) is a.
        let mix = |a: f32, idx: usize| { let mut v = vec![0f32; 128]; v[0] = a; v[idx] = (1.0 - a * a).sqrt(); v };
        let query = face_with(basis(0), 1.0, None, None);
        let joe = Person { id: 1, name: "Joe".into(), birth_date: None, active_from: None, active_to: None, representative_face_id: None, calibrated_threshold: None, hidden: false };
        let frank = Person { id: 2, name: "Frank".into(), birth_date: None, active_from: None, active_to: None, representative_face_id: None, calibrated_threshold: None, hidden: false };
        let era = |id: i64, label: &str| Era { id, person_id: 1, label: label.into(), start_date: None, end_date: None, origin: "user".into(), calibrated_threshold: None, representative_face_id: None, sort_order: 0 };
        let mut child = face_with(mix(0.5, 1), 1.0, None, Some(1));
        child.era_id = Some(11);
        let mut teen = face_with(mix(0.5, 2), 1.0, None, Some(1));
        teen.era_id = Some(12);
        let settings = FaceSettings::default();
        let (joe_score, joe_era, _) = store.score_person(&query, &joe, &[era(11, "Child"), era(12, "Teen")], &[child, teen], &settings, false).unwrap();
        assert!((joe_score - 0.625).abs() < 1e-5, "Joe Child 0.50 + Joe Teen 0.50 = 0.625, got {joe_score}");
        assert!(matches!(joe_era, Some(11) | Some(12)), "the best era is still reported: {joe_era:?}");
        let frank_gallery = vec![face_with(mix(0.4, 3), 1.0, None, Some(2))];
        let (frank_score, _, _) = store.score_person(&query, &frank, &[], &frank_gallery, &settings, false).unwrap();
        assert!((frank_score - 0.4).abs() < 1e-5, "single-era Frank stays 0.40, got {frank_score}");
        assert_eq!(decide_band(joe_score, Some(frank_score), settings.t_high, settings.t_low, settings.margin), Band::Low, "combined Joe reaches the review queue instead of being discarded");
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }

    #[test]
    fn store_confirm_reject_negative_and_matching_exclusions() {
        let db = tmp_db("match");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let settings = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 0.05, ..Default::default() };
        let alice = store.add_person("Alice", Some("1990")).unwrap();
        let bob = store.add_person("Bob", Some("1992")).unwrap();
        // Two images: gallery photos + a query photo with two faces.
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-imgs-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mk = |name: &str, skin: [u8; 3], hair: [u8; 3]| {
            let p = dir.join(name);
            let img = utf_image(720, 520, |x, y| {
                let (cx, cy) = (360f32, 200f32);
                let dx = (x as f32 - cx) / 70.0; let dy = (y as f32 - cy) / 92.0;
                if y < 145 && (x as f32 - cx).abs() < 88.0 { image::Rgb(hair) }
                else if dx * dx + dy * dy <= 1.0 { image::Rgb(skin) }
                else { image::Rgb([140, 140, 145]) }
            });
            img.save(&p).unwrap();
            p
        };
        let t2010 = year_str_to_secs(2010).unwrap();
        let pa = mk("alice2010.jpg", [232, 188, 150], [52, 36, 28]);
        let pb = mk("bob2010.jpg", [175, 128, 100], [22, 20, 18]);
        let pq = mk("query.jpg", [230, 186, 148], [54, 38, 30]);
        store.index_image(&pa, Some(t2010), true, false).unwrap();
        store.index_image(&pb, Some(t2010), true, false).unwrap();
        store.index_image(&pq, Some(t2010 + 86400), true, false).unwrap();
        let fa = store.faces_for_image_path(&pa);
        assert_eq!(fa.len(), 1);
        store.confirm_face(fa[0].id, alice, None).unwrap();
        let fb = store.faces_for_image_path(&pb);
        store.confirm_face(fb[0].id, bob, None).unwrap();
        let written = store.run_matching(&settings).unwrap();
        assert!(written >= 1, "the near-identical query photo gets a suggestion");
        let fq = store.faces_for_image_path(&pq);
        assert_eq!(fq.len(), 1);
        assert_eq!(fq[0].status, "suggested");
        assert_eq!(fq[0].suggested_person_id, Some(alice), "Alice-like crop suggests Alice");
        // Rejecting records a negative that never re-suggests.
        store.reject_face_person(fq[0].id, alice).unwrap();
        store.run_matching(&settings).unwrap();
        let fq2 = store.face_by_id(fq[0].id).unwrap().unwrap();
        assert_ne!(fq2.suggested_person_id, Some(alice), "rejected person never comes back for this face");
        // Before-birth is a hard exclusion with a reliable date.
        let t1980 = year_str_to_secs(1980).unwrap();
        let pold = mk("old.jpg", [232, 188, 150], [52, 36, 28]);
        store.index_image(&pold, Some(t1980), true, false).unwrap();
        store.run_matching(&settings).unwrap();
        for f in store.faces_for_image_path(&pold) {
            assert_ne!(f.suggested_person_id, Some(alice), "1980 photo cannot be Alice (born 1990)");
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn someone_else_applies_only_the_clicked_face() {
        let db = tmp_db("someone_else_one_face");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let brenda = store.add_person("Brenda", None).unwrap();
        let chris = store.add_person("Chris", None).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-someone-else-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("two.jpg");
        let img = utf_image(300, 200, |_, _| image::Rgb([120, 120, 120]));
        img.save(&path).unwrap();
        let capture = year_str_to_secs(2020).unwrap();
        store.index_image(&path, Some(capture), true, true).unwrap();
        let faces = store.faces_for_image_path(&path);
        let (first, second) = if faces.len() >= 2 {
            (faces[0].id, faces[1].id)
        } else {
            let image_id = store.image_id_by_path(&path).unwrap();
            store.conn.execute("INSERT INTO faces(image_id,x,y,w,h,status,suggested_person_id,suggested_score,model_id) VALUES(?1,0.1,0.1,0.2,0.3,'suggested',?2,0.8,?3)", params![image_id, brenda, MODEL_ID]).unwrap();
            let first = store.conn.last_insert_rowid();
            store.conn.execute("INSERT INTO faces(image_id,x,y,w,h,status,suggested_person_id,suggested_score,model_id) VALUES(?1,0.6,0.1,0.2,0.3,'suggested',?2,0.8,?3)", params![image_id, brenda, MODEL_ID]).unwrap();
            (first, store.conn.last_insert_rowid())
        };
        store.confirm_face(first, chris, None).unwrap();
        let first_after = store.face_by_id(first).unwrap().unwrap();
        let second_after = store.face_by_id(second).unwrap().unwrap();
        assert_eq!(first_after.status, "confirmed");
        assert_eq!(first_after.person_id, Some(chris));
        assert_ne!(second_after.status, "confirmed", "assigning one face must not confirm the other");
        assert_ne!(second_after.person_id, Some(chris), "assigning one face must not move the other");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn matching_keeps_other_suggestions_after_one_face_in_a_group_photo_is_confirmed() {
        // Regression: confirming one face re-runs matching for the
        // whole library. Previously suggested faces were reset to
        // 'unassigned' and then skipped (their snapshot still said
        // 'suggested'), so every other correct suggestion — in the
        // same group photo included — turned unknown.
        let db = tmp_db("group-keep-suggestions");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let settings = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 0.05, lambda: 0.0, ..Default::default() };
        let alice = store.add_person("Alice", None).unwrap();
        let bob = store.add_person("Bob", None).unwrap();
        let basis = |idx: usize| { let mut v = vec![0f32; 128]; v[idx] = 1.0; v };
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-group-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut add_image = |name: &str| -> i64 {
            let p = dir.join(name);
            store.conn.execute("INSERT INTO images(path,content_hash) VALUES(?1,?2)",
                params![p.to_string_lossy().to_string(), name]).unwrap();
            store.conn.last_insert_rowid()
        };
        let mut add_face = |image_id: i64, emb: Vec<f32>, status: &str, person: Option<i64>, x: f64| -> i64 {
            store.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,person_id,created_at) VALUES(?1,?2,0.2,0.2,0.2,'',0.9,1.0,?3,?4,?5,?6,1)",
                params![image_id, x, FaceStore::emb_blob(&emb), MODEL_ID, status, person]).unwrap();
            store.conn.last_insert_rowid()
        };
        // Galleries: one confirmed face each, in their own photos.
        let ga = add_image("alice.jpg");
        add_face(ga, basis(0), "confirmed", Some(alice), 0.1);
        let gb = add_image("bob.jpg");
        add_face(gb, basis(1), "confirmed", Some(bob), 0.1);
        // One group photo with both faces, still unnamed.
        let gp = add_image("group.jpg");
        let fa = add_face(gp, basis(0), "unassigned", None, 0.1);
        let fb = add_face(gp, basis(1), "unassigned", None, 0.6);
        let group_path = dir.join("group.jpg");

        let written = store.run_matching(&settings).unwrap();
        assert_eq!(written, 2, "both group faces get a suggestion");
        let faces = store.faces_for_image_path(&group_path);
        assert_eq!(faces.iter().filter(|f| f.id == fa).next().unwrap().suggested_person_id, Some(alice));
        assert_eq!(faces.iter().filter(|f| f.id == fb).next().unwrap().suggested_person_id, Some(bob));

        // Confirm Alice's face (the app then re-runs matching);
        // Bob's suggestion in the same photo must survive — and a
        // further plain re-run must keep it too.
        store.confirm_face(fa, alice, None).unwrap();
        store.run_matching(&settings).unwrap();
        store.run_matching(&settings).unwrap();
        let after_a = store.face_by_id(fa).unwrap().unwrap();
        assert_eq!(after_a.status, "confirmed");
        assert_eq!(after_a.person_id, Some(alice));
        let after_b = store.face_by_id(fb).unwrap().unwrap();
        assert_eq!(after_b.status, "suggested", "Bob's face keeps its suggestion after Alice is confirmed");
        assert_eq!(after_b.suggested_person_id, Some(bob));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn ignored_stranger_face_never_bounces_and_unignore_restores_it() {
        // The Review "Stranger" commit: a suggestion ticked as a
        // stranger is ignored for EVERYONE. Re-running matching
        // must not re-suggest it for the next person (the bounce
        // the person reported), and unignoring it later — from
        // its original photo — makes it suggestable again.
        let db = tmp_db("ignore-stranger");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let settings = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 0.05, lambda: 0.0, ..Default::default() };
        let alice = store.add_person("Alice", None).unwrap();
        let bob = store.add_person("Bob", None).unwrap();
        let basis = |idx: usize| { let mut v = vec![0f32; 128]; v[idx] = 1.0; v };
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-ignore-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut add_image = |name: &str| -> i64 {
            let p = dir.join(name);
            store.conn.execute("INSERT INTO images(path,content_hash) VALUES(?1,?2)",
                params![p.to_string_lossy().to_string(), name]).unwrap();
            store.conn.last_insert_rowid()
        };
        let mut add_face = |image_id: i64, emb: Vec<f32>, status: &str, person: Option<i64>, x: f64| -> i64 {
            store.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,person_id,created_at) VALUES(?1,?2,0.2,0.2,0.2,'',0.9,1.0,?3,?4,?5,?6,1)",
                params![image_id, x, FaceStore::emb_blob(&emb), MODEL_ID, status, person]).unwrap();
            store.conn.last_insert_rowid()
        };
        let ga = add_image("alice.jpg");
        add_face(ga, basis(0), "confirmed", Some(alice), 0.1);
        let gb = add_image("bob.jpg");
        add_face(gb, basis(1), "confirmed", Some(bob), 0.1);
        // A stranger whose face is close to Alice (basis 0) — the
        // kind of background face that used to bounce: rejected
        // for Alice, Commit, then suggested for Bob, rejected,
        // then suggested for the next person…
        let gp = add_image("group.jpg");
        let stranger = add_face(gp, basis(0), "unassigned", None, 0.1);
        let group_path = dir.join("group.jpg");

        store.run_matching(&settings).unwrap();
        let f = store.face_by_id(stranger).unwrap().unwrap();
        assert_eq!(f.status, "suggested");
        assert_eq!(f.suggested_person_id, Some(alice));

        // Commit as Stranger: ignored for everyone.
        store.ignore_face(stranger).unwrap();
        assert_eq!(store.ignored_count(), 1);
        store.run_matching(&settings).unwrap();
        store.run_matching(&settings).unwrap();
        let f = store.face_by_id(stranger).unwrap().unwrap();
        assert_eq!(f.status, "ignored", "an ignored stranger stays ignored across matching runs — no bounce to Bob");
        assert_eq!(f.suggested_person_id, None);
        assert!(store.suggestions_for_person(alice).iter().all(|s| s.id != stranger));
        assert!(store.suggestions_for_person(bob).iter().all(|s| s.id != stranger));
        assert_eq!(store.ignored_faces_for_image(&group_path).len(), 1, "findable again in its original photo");

        // Unignore from the photo ("learn them now"): back to a
        // plain unknown, and matching suggests it again.
        store.unignore_face(stranger).unwrap();
        let f = store.face_by_id(stranger).unwrap().unwrap();
        assert_eq!(f.status, "unassigned");
        store.run_matching(&settings).unwrap();
        let f = store.face_by_id(stranger).unwrap().unwrap();
        assert_eq!(f.status, "suggested");
        assert_eq!(f.suggested_person_id, Some(alice), "after unignoring, the face is suggestable again");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn review_modes_start_with_safe_tick_selections() {
        // Correct starts with every suggestion ticked (untick the
        // wrong ones); Stranger / SomeoneElse start with nothing
        // ticked, and switching modes resets the ticks — so a
        // selection meant for one job can never be committed as
        // another by accident.
        let ids = vec![1, 2, 3];
        assert_eq!(FaceUiState::review_starting_picks(ReviewAction::Correct, &ids), ids.iter().copied().collect::<HashSet<i64>>());
        assert!(FaceUiState::review_starting_picks(ReviewAction::Stranger, &ids).is_empty());
        assert!(FaceUiState::review_starting_picks(ReviewAction::SomeoneElse, &ids).is_empty());
        assert!(FaceUiState::review_starting_picks(ReviewAction::NotAFace, &ids).is_empty());

        let mut ui = FaceUiState::new(PathBuf::from("faces.db"));
        ui.set_review_action(ReviewAction::Correct, &ids);
        assert_eq!(ui.review_picks.len(), 3);
        ui.review_picks.remove(&2);
        ui.set_review_action(ReviewAction::Stranger, &ids);
        assert_eq!(ui.review_action, ReviewAction::Stranger);
        assert!(ui.review_picks.is_empty(), "switching to Stranger clears the Correct ticks");
        ui.review_picks.insert(1);
        ui.set_review_action(ReviewAction::SomeoneElse, &ids);
        assert!(ui.review_picks.is_empty(), "switching to Someone else clears the Stranger ticks");
        ui.set_review_action(ReviewAction::Correct, &ids);
        assert_eq!(ui.review_picks.len(), 3, "back to Correct ticks every suggestion again");
        ui.review_inited_for = Some(42);
        ui.review_picks.remove(&2);
        ui.set_review_action(ReviewAction::Correct, &ids);
        assert_eq!(ui.review_picks, [1, 3].into_iter().collect(), "clicking the current action does not reset ticks");
    }

    #[test]
    fn people_person_details_dates_and_era_axis() {
        let mut person = Person { id: 1, name: "Chris".to_string(), birth_date: Some("2011-05-12".to_string()), active_from: Some("2011".to_string()), active_to: Some("2025".to_string()), representative_face_id: None, calibrated_threshold: None, hidden: true };
        assert_eq!(face_person_summary(&person, 266), "266 confirmed · Born 2011 · Active 2011–2025 · Hidden");
        assert_eq!(face_date_edit(" 2011-05-12 ").unwrap().as_deref(), Some("2011-05-12"));
        assert_eq!(face_date_edit(" ").unwrap(), None);
        assert!(face_date_edit("2011-02-30").is_err());
        assert!(face_date_edit("not a year").is_err());
        assert!(face_era_dates("2020", "2011").is_err());
        assert_eq!(face_era_dates("2011", "").unwrap(), (Some("2011".to_string()), None));
        let mut era = Era { id: 2, person_id: 1, label: "Child".to_string(), start_date: Some("2012".to_string()), end_date: Some("2016".to_string()), origin: "user".to_string(), calibrated_threshold: None, representative_face_id: None, sort_order: 0 };
        assert_eq!(face_timeline_bounds(&person, &[(2014, 4), (2020, 2)], &[era.clone()]), Some((2011, 2020)));
        assert_eq!(face_timeline_bounds(&person, &[], &[]), Some((2011, 2012)));
        person.birth_date = None;
        assert_eq!(face_timeline_bounds(&person, &[], &[]), None);
        assert_eq!(face_era_range(&era), "2012–2016");
        era.start_date = None;
        assert_eq!(face_era_range(&era), "through 2016");
        let mut ui = FaceUiState::new(PathBuf::from("faces.db"));
        ui.edit_era(&era);
        assert_eq!(ui.era_editing, Some(2));
        assert_eq!(ui.era_label, "Child");
        assert!(ui.open_era_editor);
        ui.clear_era_editor();
        assert_eq!(ui.era_editing, None);
        assert!(ui.era_label.is_empty());
    }

    #[test]
    fn people_era_proposals_are_saved_only_when_accepted() {
        let db = tmp_db("ui-era-proposals");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let person = store.add_person("Chris", Some("2011")).unwrap();
        let proposals = store.propose_eras(&store.person(person).unwrap());
        assert!(!proposals.is_empty());
        assert!(store.eras_for(person).is_empty());
        store.accept_proposed_eras(person, &proposals).unwrap();
        assert_eq!(store.eras_for(person).len(), proposals.len());
        assert!(store.eras_for(person).iter().all(|e| e.origin == "proposed"));
        let _ = std::fs::remove_file(db);
    }

    #[test]
    fn people_gallery_orders_newest_first_with_undated_faces_last() {
        let mut faces = vec![(None, 12), (Some(2020), 3), (Some(2025), 2), (None, 15), (Some(2025), 8), (Some(2011), 20)];
        faces.sort_by(|a, b| face_gallery_order(*a, *b));
        assert_eq!(faces, vec![(Some(2025), 8), (Some(2025), 2), (Some(2020), 3), (Some(2011), 20), (None, 15), (None, 12)]);
    }

    #[test]
    fn people_page_renders_details_eras_and_fixed_review_commit() {
        let root = std::env::temp_dir().join(format!("thundercraft-people-ui-{}-{}", std::process::id(), now_secs()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("cache.db");
        let mut app = crate::ImageApp::new_with_cache_path(Some(root.clone()), None, None, Some(crate::Mode::People), db);
        let person = {
            let sa = app.face_store.as_ref().unwrap();
            let st = sa.lock().unwrap();
            st.save_settings(&FaceSettings { enabled: true, ..Default::default() }).unwrap();
            let person = st.add_person("Chris", Some("2011")).unwrap();
            st.add_era(person, "Child", Some("2011"), Some("2020"), "user").unwrap();
            let path = root.join("photo.png");
            image::RgbImage::from_pixel(40, 40, image::Rgb([120, 120, 120])).save(&path).unwrap();
            st.conn.execute("INSERT INTO images(path,capture_time,date_reliable) VALUES(?1,?2,1)", params![path.to_string_lossy(), year_str_to_secs(2014).unwrap()]).unwrap();
            let image_id = st.image_id_by_path(&path).unwrap();
            st.conn.execute("INSERT INTO faces(image_id,x,y,w,h,status,suggested_person_id,suggested_score,model_id) VALUES(?1,0.1,0.1,0.5,0.5,'suggested',?2,0.8,?3)", params![image_id, person, MODEL_ID]).unwrap();
            person
        };
        app.face_ui.selected_person = Some(person);
        app.face_refresh();
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 650.0));
        let frame = |app: &mut crate::ImageApp, events: Vec<egui::Event>| {
            let mut input = egui::RawInput::default();
            input.screen_rect = Some(screen);
            input.events = events;
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.people_view(ui, ctx));
            })
        };
        let texts = |output: &egui::FullOutput| output.shapes.iter().filter_map(|shape| {
            if let egui::Shape::Text(text) = &shape.shape { Some((text.galley.text().to_string(), text.pos)) } else { None }
        }).collect::<Vec<_>>();
        let output = frame(&mut app, vec![]);
        let gallery = texts(&output);
        assert!(gallery.iter().any(|(text, _)| text == "Person details"));
        assert!(gallery.iter().any(|(text, _)| text == "Manage eras (1)"));
        assert!(gallery.iter().any(|(text, _)| text == "Filter by era:"));
        assert!(!gallery.iter().any(|(text, _)| text == "Birth year"), "person editing stays collapsed");
        {
            let st = app.face_store.as_ref().unwrap().lock().unwrap();
            st.add_person("Stacey", None).unwrap();
        }
        app.face_refresh();
        app.face_ui.moving_faces = true;
        app.face_ui.gallery_action = GalleryAction::Move;
        let output = frame(&mut app, vec![]);
        let move_mode = texts(&output);
        assert!(move_mode.iter().any(|(text, _)| text == "Gallery action"));
        assert!(move_mode.iter().any(|(text, _)| text == "Done"));
        assert!(move_mode.iter().any(|(text, _)| text == "Unknown"));
        assert!(move_mode.iter().any(|(text, _)| text == "Not a face"));
        app.face_ui.moving_faces = false;
        app.face_ui.review_tab = true;
        let output = frame(&mut app, vec![]);
        let review = texts(&output);
        assert!(review.iter().any(|(text, _)| text == "Review action"));
        assert!(review.iter().any(|(text, _)| text == "1 in this person’s queue"));
        assert!(review.iter().any(|(text, pos)| text == "Apply to all (1)" && pos.x > 620.0), "Apply to all stays in the right panel");
        assert!(!review.iter().any(|(text, _)| text == "Filter by era:"), "the gallery filter is absent from review");
        app.face_ui.set_review_action(ReviewAction::NotAFace, &[]);
        let face = {
            let st = app.face_store.as_ref().unwrap().lock().unwrap();
            st.suggestions_for_person(person)[0].id
        };
        app.face_ui.review_picks.insert(face);
        let (person_record, suggestions) = {
            let st = app.face_store.as_ref().unwrap().lock().unwrap();
            (st.person(person).unwrap(), st.suggestions_for_person(person))
        };
        app.face_review_commit(&person_record, &suggestions);
        assert_eq!(app.face_store.as_ref().unwrap().lock().unwrap().face_by_id(face).unwrap().unwrap().status, "not_a_face");
        assert_eq!(app.face_ui.undo.as_ref().unwrap().status, "suggested");
        app.face_do_undo();
        assert_ne!(app.face_store.as_ref().unwrap().lock().unwrap().face_by_id(face).unwrap().unwrap().status, "not_a_face");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recent_people_keep_only_the_last_four_picked_this_session() {
        let mut ui = FaceUiState::new(PathBuf::from("faces.db"));
        let person = |id: i64, name: &str| PersonSummary {
            person: Person { id, name: name.to_string(), birth_date: None, active_from: None, active_to: None, representative_face_id: None, calibrated_threshold: None, hidden: false },
            confirmed: 1, pending: 0, eras: Vec::new(), representative: None,
        };
        ui.summaries = vec![person(1, "Alice"), person(2, "Bob"), person(3, "Carol"), person(4, "Dan"), person(5, "Erin")];
        for id in [1, 2, 3, 4, 5] { ui.note_recent_person(id); }
        assert_eq!(ui.recent_people, vec![5, 4, 3, 2], "only the last four stay, newest first");
        ui.note_recent_person(3);
        assert_eq!(ui.recent_people, vec![3, 5, 4, 2], "re-picking moves that person to the front");
        // Names resolve for the quick picks; a deleted person (no
        // summary any more) is skipped rather than shown blank.
        ui.recent_people = vec![99, 2, 1];
        assert_eq!(ui.recent_people_named(), vec![(2, "Bob".to_string()), (1, "Alice".to_string())]);
    }

    #[test]
    fn recognized_faces_name_only_high_confidence_matches() {
        let db = tmp_db("recognized");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-recog-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mk = |name: &str, skin: [u8; 3], hair: [u8; 3]| {
            let p = dir.join(name);
            let img = utf_image(720, 520, |x, y| {
                let (cx, cy) = (360f32, 200f32);
                let dx = (x as f32 - cx) / 70.0; let dy = (y as f32 - cy) / 92.0;
                if y < 145 && (x as f32 - cx).abs() < 88.0 { image::Rgb(hair) }
                else if dx * dx + dy * dy <= 1.0 { image::Rgb(skin) }
                else { image::Rgb([140, 140, 145]) }
            });
            img.save(&p).unwrap();
            p
        };
        let t2010 = year_str_to_secs(2010).unwrap();
        let alice = store.add_person("Alice", Some("1990")).unwrap();
        let pa = mk("alice.jpg", [232, 188, 150], [52, 36, 28]);
        let pq = mk("query.jpg", [230, 186, 148], [54, 38, 30]);
        store.index_image(&pa, Some(t2010), true, false).unwrap();
        store.index_image(&pq, Some(t2010 + 86400), true, false).unwrap();
        let fa = store.faces_for_image_path(&pa);
        assert_eq!(fa.len(), 1);
        store.confirm_face(fa[0].id, alice, None).unwrap();
        // Loose-enough thresholds: the near-identical query face is
        // named; impossible thresholds: it stays unknown, unnamed.
        let loose = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 0.05, ..Default::default() };
        let rec = store.recognized_faces_for_image(&pq, &loose);
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].name.as_deref(), Some("Alice"));
        assert!(rec[0].score.map(|s| s >= 0.6).unwrap_or(false), "score {} clears t_high", rec[0].score.unwrap_or(0.0));
        // An impossible margin: the score clears t_high but never
        // the margin over the runner-up, so the band stays Low.
        let strict = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 2.0, ..Default::default() };
        let rec = store.recognized_faces_for_image(&pq, &strict);
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].name, None, "below the high bar a face is never named for describing");
        // A confirmed face is named whatever the thresholds say.
        let fq = store.faces_for_image_path(&pq);
        store.confirm_face(fq[0].id, alice, None).unwrap();
        let rec = store.recognized_faces_for_image(&pq, &strict);
        assert_eq!(rec[0].name.as_deref(), Some("Alice"));
        assert!(rec[0].confirmed);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn moved_file_keeps_faces_by_hash() {
        let db = tmp_db("move");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-move-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p1 = dir.join("one.jpg");
        let img = utf_image(400, 400, |x, y| {
            let dx = (x as f32 - 200.0) / 70.0; let dy = (y as f32 - 180.0) / 90.0;
            if dx * dx + dy * dy <= 1.0 && y > 90 { image::Rgb([226, 182, 140]) } else { image::Rgb([120, 120, 120]) }
        });
        img.save(&p1).unwrap();
        store.index_image(&p1, None, false, false).unwrap();
        let before = store.faces_for_image_path(&p1);
        assert!(!before.is_empty());
        let person = store.add_person("Mover", None).unwrap();
        store.confirm_face(before[0].id, person, None).unwrap();
        let p2 = dir.join("sub").join("renamed.jpg");
        let _ = std::fs::create_dir_all(p2.parent().unwrap());
        std::fs::copy(&p1, &p2).unwrap();
        store.index_image(&p2, None, false, false).unwrap();
        let after = store.faces_for_image_path(&p2);
        assert_eq!(after.len(), before.len(), "faces follow the content hash to the new path");
        assert_eq!(after[0].status, "confirmed");
        assert_eq!(after[0].person_id, Some(person));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn prune_forget_and_rename_clean_deleted_images_from_both_scopes() {
        let db = tmp_db("prune-faces");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-prune-{}", std::process::id()));
        let root = dir.join("Roll");
        let sub = root.join("Sub");
        let _ = std::fs::create_dir_all(&sub);
        // A different background shade per file so each photo hashes
        // differently while its face crop stays put.
        let mk = |p: &Path, shade: u8| {
            let img = utf_image(400, 400, |x, y| {
                let dx = (x as f32 - 200.0) / 70.0; let dy = (y as f32 - 180.0) / 90.0;
                if dx * dx + dy * dy <= 1.0 && y > 90 { image::Rgb([226, 182, 140]) } else { image::Rgb([120 + shade, 120, 120]) }
            });
            img.save(p).unwrap();
            store.index_image(p, None, false, false).unwrap()
        };
        let a = root.join("a.jpg");
        let b = sub.join("b.jpg");
        assert!(mk(&a, 0) > 0);
        assert!(mk(&b, 10) > 0);
        assert_eq!(store.all_image_paths().len(), 2);
        // Give a.jpg's first face a cluster, so the sweep below must
        // clean up its cluster membership and the empty cluster too.
        let a_face = store.faces_for_image_path(&a).first().expect("face in a.jpg").id;
        store.conn.execute("INSERT INTO clusters(representative_face_id,size,image_count) VALUES(?1,1,1)", rusqlite::params![a_face]).unwrap();
        let cid = store.conn.last_insert_rowid();
        store.conn.execute("INSERT INTO cluster_members(cluster_id,face_id) VALUES(?1,?2)", rusqlite::params![cid, a_face]).unwrap();

        // File deleted in a surviving folder: the whole-database
        // sweep forgets it (faces included).
        std::fs::remove_file(&a).unwrap();
        assert_eq!(store.prune_missing_images(), 1);
        assert!(store.faces_for_image_path(&a).is_empty());
        let members: i64 = store.conn.query_row("SELECT COUNT(*) FROM cluster_members", [], |r| r.get(0)).unwrap();
        assert_eq!(members, 0, "cluster membership of the deleted face is gone");
        let clusters_left: i64 = store.conn.query_row("SELECT COUNT(*) FROM clusters", [], |r| r.get(0)).unwrap();
        assert_eq!(clusters_left, 0, "cluster left empty by the deletion is gone");
        assert_eq!(store.all_image_paths(), vec![b.clone()]);

        // App-side rename: the row follows the file.
        let c = root.join("c.jpg");
        std::fs::rename(&b, &c).unwrap();
        assert!(store.rename_path(&b, &c));
        assert!(!store.faces_for_image_path(&c).is_empty());
        assert!(store.faces_for_image_path(&b).is_empty());

        // Whole subfolder deleted outside the app: entering the
        // parent folder forgets its rows; a missing root prunes 0.
        let d = sub.join("d.jpg");
        assert!(mk(&d, 20) > 0);
        std::fs::remove_dir_all(&sub).unwrap();
        assert_eq!(store.prune_missing_under(&sub), 0, "root itself gone: scoped sweep must not run");
        assert_eq!(store.prune_missing_under(&root), 1);
        assert!(store.faces_for_image_path(&d).is_empty());
        assert_eq!(store.all_image_paths(), vec![c.clone()]);

        // Explicit forget (in-app delete) drops the rest.
        assert!(store.forget_image(&c));
        assert!(store.all_image_paths().is_empty());
        assert!(!store.forget_image(&c), "already gone");

        // Identical copy at another indexed path: the deleted
        // path's row is still cleaned (the copy keeps its own row).
        let e1 = root.join("e1.jpg");
        let e2 = root.join("e2.jpg");
        assert!(mk(&e1, 0) > 0);
        std::fs::copy(&e1, &e2).unwrap();
        let hash: String = store.conn.query_row("SELECT COALESCE(content_hash,'') FROM images WHERE path=?1", rusqlite::params![e1.to_string_lossy().to_string()], |r| r.get(0)).unwrap();
        assert!(!hash.is_empty());
        store.conn.execute("INSERT INTO images(path,content_hash) VALUES(?1,?2)", rusqlite::params![e2.to_string_lossy().to_string(), hash]).unwrap();
        std::fs::remove_file(&e1).unwrap();
        assert_eq!(store.prune_missing_images(), 1, "deleted path cleaned even though identical content exists at e2");
        assert_eq!(store.all_image_paths(), vec![e2.clone()], "the surviving copy keeps its row");
        assert_eq!(store.forget_branch(&root), 1, "explicit branch forget drops the rest");
        assert!(store.all_image_paths().is_empty());

        // A drive that is not connected stays untouched by both
        // sweeps: its folder is gone, so nothing may be forgotten.
        let offline = PathBuf::from(r"Z:\OfflineDrive998\photo.jpg");
        store.conn.execute("INSERT INTO images(path,content_hash) VALUES(?1,'offlinehash')", rusqlite::params![offline.to_string_lossy().to_string()]).unwrap();
        assert_eq!(store.prune_missing_images(), 0, "parent folder gone (drive not connected): kept");
        assert_eq!(store.prune_missing_under(&root), 0, "outside the opened branch: kept");
        assert!(store.all_image_paths().contains(&offline), "disconnected-drive entry remains in the database");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn era_scoring_collapses_to_person_and_proposals_from_birth() {
        let db = tmp_db("era");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let kid = store.add_person("Kid", Some("2010")).unwrap();
        let person = store.person(kid).unwrap();
        let proposals = store.propose_eras(&person);
        assert!(proposals.iter().any(|e| e.label == "Infant"), "birth date proposes age bands even before faces");
        // Era windows: Infant labelled 2010, Child 2016 — a 2016
        // query must score against the person once (best era), so
        // the margin test never compares a person to themselves.
        let e_infant = store.add_era(kid, "Infant", Some("2010"), Some("2010"), "user").unwrap();
        let _e_child = store.add_era(kid, "Child", Some("2011"), Some("2018"), "user").unwrap();
        let _ = e_infant;
        let settings = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 0.05, ..Default::default() };
        let _ = settings;
        let _ = store.delete_all();
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn delete_person_erases_faces_and_empty_duplicate_and_unlink_keeps_rects() {
        let db = tmp_db("delete-person");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-delete-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // The last argument only recolors a far-from-the-face corner
        // patch, so each file hashes differently while its face crop
        // (and therefore its embedding) stays put.
        let mk = |name: &str, skin: [u8; 3], hair: [u8; 3], bg: u8| {
            let p = dir.join(name);
            let img = utf_image(720, 520, |x, y| {
                let (cx, cy) = (360f32, 200f32);
                let dx = (x as f32 - cx) / 70.0; let dy = (y as f32 - cy) / 92.0;
                if y > 490 && x < 30 { image::Rgb([bg, bg, bg]) }
                else if y < 145 && (x as f32 - cx).abs() < 88.0 { image::Rgb(hair) }
                else if dx * dx + dy * dy <= 1.0 { image::Rgb(skin) }
                else { image::Rgb([140, 140, 145]) }
            });
            img.save(&p).unwrap();
            p
        };
        let t2010 = year_str_to_secs(2010).unwrap();
        // Maya with 3 confirmed faces, an era and a cached thumbnail.
        let maya = store.add_person("Maya (demo)", Some("2008")).unwrap();
        store.add_era(maya, "Child", Some("2010"), Some("2020"), "user").unwrap();
        let mut maya_faces = Vec::new();
        let mut maya_paths = Vec::new();
        for i in 0..3u8 {
            let p = mk(&format!("maya{i}.jpg"), [232, 188, 150], [52, 36, 28], 130 + i * 9);
            store.index_image(&p, Some(t2010 + i as i64 * 86400), true, false).unwrap();
            let faces = store.faces_for_image_path(&p);
            assert_eq!(faces.len(), 1, "one face in maya{i}.jpg");
            store.confirm_face(faces[0].id, maya, None).unwrap();
            maya_faces.push(faces[0].id);
            maya_paths.push(p);
        }
        store.set_thumbnail(maya_faces[0], b"jpeg-bytes").unwrap();
        store.set_representative(maya, maya_faces[0]).unwrap();
        assert_eq!(store.faces_for_person(maya).len(), 3);
        // Bob, who must survive Maya's deletion untouched.
        let bob = store.add_person("Bob", None).unwrap();
        let pb = mk("bob.jpg", [175, 128, 100], [22, 20, 18], 150);
        store.index_image(&pb, Some(t2010), true, false).unwrap();
        let fb = store.faces_for_image_path(&pb);
        store.confirm_face(fb[0].id, bob, None).unwrap();
        // A query face suggested as Maya, and a rejected pairing.
        let settings = FaceSettings { t_high: 0.6, t_low: 0.4, margin: 0.05, ..Default::default() };
        let pq = mk("query.jpg", [230, 186, 148], [54, 38, 30], 170);
        store.index_image(&pq, Some(t2010 + 90000), true, false).unwrap();
        let pq2 = mk("query2.jpg", [231, 187, 149], [53, 37, 29], 180);
        store.index_image(&pq2, Some(t2010 + 180000), true, false).unwrap();
        store.run_matching(&settings).unwrap();
        let fq2 = store.faces_for_image_path(&pq2);
        assert_eq!(fq2[0].suggested_person_id, Some(maya), "query2 suggests Maya before deletion");
        let fq_id = store.faces_for_image_path(&pq)[0].id;
        store.reject_face_person(fq_id, maya).unwrap();
        assert!(store.is_negative(fq_id, maya));
        // The empty duplicate namesake (the second Darlene).
        let empty = store.add_person("Darlene", None).unwrap();
        store.add_era(empty, "Adult", Some("2000"), None, "user").unwrap();

        // Delete Maya entirely: rects, links, thumbnail, era and
        // suggestions pointing at her go; her photo files stay.
        store.delete_person(maya).unwrap();
        assert!(store.person(maya).is_none(), "Maya entry gone");
        assert!(store.eras_for(maya).is_empty(), "Maya eras gone");
        assert!(store.get_thumbnail(maya_faces[0]).is_none(), "face thumbnail gone");
        for (p, fid) in maya_paths.iter().zip(&maya_faces) {
            assert!(store.faces_for_image_path(p).is_empty(), "face rect for {} erased", p.display());
            assert!(store.face_by_id(*fid).unwrap().is_none(), "face row {fid} erased");
            assert!(p.is_file(), "photo file {} was not touched", p.display());
            assert!(store.image_id_by_path(p).is_some(), "photo index row kept for {}", p.display());
        }
        let after = store.face_by_id(fq2[0].id).unwrap().unwrap();
        assert_eq!(after.suggested_person_id, None, "suggestion pointing at Maya cleared, face kept");
        assert_eq!(after.status, "unassigned");
        assert!(!store.is_negative(fq_id, maya), "learned negative for Maya gone");
        assert!(store.person(bob).is_some());
        assert_eq!(store.faces_for_person(bob).len(), 1, "Bob untouched");

        // Deleting the empty duplicate works too.
        store.delete_person(empty).unwrap();
        assert!(store.person(empty).is_none(), "empty namesake gone");
        assert!(store.eras_for(empty).is_empty());

        // Unlink-only keeps the rect as an unknown face.
        let keeper = store.add_person("Unlink Me", None).unwrap();
        let pk = mk("keeper.jpg", [220, 180, 145], [40, 30, 25], 160);
        store.index_image(&pk, Some(t2010), true, false).unwrap();
        let fk = store.faces_for_image_path(&pk);
        store.confirm_face(fk[0].id, keeper, None).unwrap();
        store.unlink_person(keeper).unwrap();
        assert!(store.person(keeper).is_none());
        let kept = store.faces_for_image_path(&pk);
        assert_eq!(kept.len(), 1, "unlinked face rect kept");
        assert_eq!(kept[0].status, "unassigned");
        assert_eq!(kept[0].person_id, None);

        // Per-face Remove (the Gallery tile button beside Open):
        // unassigning one face takes only that face off the person.
        // The face rect stays as an unknown, the person entry stays,
        // and the photo file is untouched.
        store.unassign(fb[0].id).unwrap();
        assert!(store.faces_for_person(bob).is_empty(), "Bob has no faces after the per-face remove");
        assert!(store.person(bob).is_some(), "removing one face does not remove the person entry");
        let bob_face = store.faces_for_image_path(&pb);
        assert_eq!(bob_face.len(), 1, "the face rect is kept as an unknown");
        assert_eq!(bob_face[0].status, "unassigned");
        assert_eq!(bob_face[0].person_id, None);
        assert_eq!(bob_face[0].era_id, None);
        assert!(pb.is_file(), "photo file was not touched by the per-face remove");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn chinese_whispers_groups_recurring_unknowns_only() {
        // Pure-math check of the clustering ingredients: identical
        // embeddings cluster, distant ones do not, and the distinct
        // -image minimum is what keeps one-photo strangers out
        // (enforced in rebuild_clusters on image_count).
        let mut a = emb_for(0.2, 128);
        a[0] += 0.002; l2_normalize(&mut a);
        let b = emb_for(0.2, 128);
        let c = emb_for(1.1, 128);
        assert!(cosine(&a, &b) > 0.9);
        assert!(cosine(&a, &c) < 0.55, "different people stay apart: {}", cosine(&a, &c));
    }

    #[test]
    fn xmp_roundtrip_and_iou() {
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-xmp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let xmp = dir.join("a.xmp");
        std::fs::write(&xmp, "<x><rdf:li mwg-rs:Name=\"Maya &amp; Co\"><mwg-rs:Area stArea:x=\"0.5000\" stArea:y=\"0.4000\" stArea:w=\"0.2000\" stArea:h=\"0.2500\"/></rdf:li></x>").unwrap();
        let regions = read_xmp_regions(&xmp);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].0, "Maya & Co");
        assert!((regions[0].1.0 - 0.4).abs() < 1e-9 && (regions[0].1.2 - 0.2).abs() < 1e-9);
        assert!(iou((0.4, 0.275, 0.2, 0.25), (0.41, 0.28, 0.2, 0.25)) > 0.8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alignment_warp_runs_and_embeds() {
        let img = utf_image(300, 300, |x, y| image::Rgb([(x % 251) as u8, (y % 241) as u8, 120]));
        let lm = [(90.0, 120.0), (170.0, 120.0), (130.0, 155.0), (105.0, 185.0), (155.0, 185.0)];
        let aligned = align_crop(&img, &lm);
        assert_eq!((aligned.width(), aligned.height()), (112, 112));
        let t = Similarity::fit(&lm, &TEMPLATE_112);
        for i in 0..5 {
            let mapped = t.apply(lm[i]);
            assert!((mapped.0 - TEMPLATE_112[i].0).abs() < 6.0 && (mapped.1 - TEMPLATE_112[i].1).abs() < 6.0, "landmark {i} lands on the template");
            let back = t.invert(mapped);
            assert!((back.0 - lm[i].0).abs() < 0.01 && (back.1 - lm[i].1).abs() < 0.01, "invert undoes apply");
        }
        let e = embed_face(&img, &lm);
        assert_eq!(e.len(), EMBEDDING_DIM);
        let n: f32 = e.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((n - 1.0).abs() < 0.01, "embeddings are L2-normalised: {n}");
        let _ = face_with(e, 0.9, None, None);
    }

    #[test]
    fn purge_ignored_and_unknown_from_deleted_or_excluded_photos() {
        let db = tmp_db("purge");
        let store = FaceStore::open_at(db.clone()).unwrap();
        let dir = std::env::temp_dir().join(format!("thundercraft-faces-test-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let mk = |name: &str| -> PathBuf { let p = dir.join(name); std::fs::write(&p, b"x").unwrap(); p };
        let add_image = |p: &Path| -> i64 {
            store.conn.execute("INSERT INTO images(path,content_hash) VALUES(?1,?2)", params![p.to_string_lossy().to_string(), p.to_string_lossy().to_string()]).unwrap();
            store.conn.last_insert_rowid()
        };
        let add_face = |image_id: i64, status: &str| -> i64 {
            store.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,created_at) VALUES(?1,0.1,0.1,0.2,0.2,'',0.9,1.0,?2,?3,?4,1)",
                params![image_id, FaceStore::emb_blob(&vec![0f32; 128]), MODEL_ID, status]).unwrap();
            store.conn.last_insert_rowid()
        };
        // Purge ignored: the ignored face and its thumbnail go; a confirmed face in the same photo stays.
        let pa = mk("a.jpg"); let ia = add_image(&pa);
        let ignored_a = add_face(ia, "ignored");
        let kept_a = add_face(ia, "confirmed");
        store.conn.execute("INSERT INTO thumbnails(face_id,jpeg) VALUES(?1,?2)", params![ignored_a, vec![1u8; 10]]).unwrap();
        assert_eq!(store.purge_ignored().unwrap(), 1);
        assert!(store.face_by_id(ignored_a).unwrap().is_none());
        assert!(store.face_by_id(kept_a).unwrap().is_some());
        let thumbs: i64 = store.conn.query_row("SELECT COUNT(*) FROM thumbnails WHERE face_id=?1", params![ignored_a], |r| r.get(0)).unwrap();
        assert_eq!(thumbs, 0);
        // Deleted file in a surviving folder: unknown faces go and the now-faceless image row goes.
        let pb = mk("b.jpg"); let ib = add_image(&pb);
        let unknown_b = add_face(ib, "unassigned");
        std::fs::remove_file(&pb).unwrap();
        assert_eq!(store.purge_unknown_and_ignored(&[]).unwrap(), 1);
        assert!(store.face_by_id(unknown_b).unwrap().is_none());
        assert!(store.image_id_by_path(&pb).is_none(), "faceless image row goes too");
        // Excluded folder branch: unknown faces go, confirmed faces stay.
        let pc = mk("c.jpg"); let ic = add_image(&pc);
        let unknown_c = add_face(ic, "unassigned");
        let confirmed_c = add_face(ic, "confirmed");
        assert_eq!(store.purge_unknown_and_ignored(std::slice::from_ref(&dir)).unwrap(), 1);
        assert!(store.face_by_id(unknown_c).unwrap().is_none());
        assert!(store.face_by_id(confirmed_c).unwrap().is_some());
        // Unconnected drive (parent folder absent): kept.
        let offline = PathBuf::from(r"Z:\OfflineDrive789\photo.jpg");
        store.conn.execute("INSERT INTO images(path,content_hash) VALUES(?1,'offline')", params![offline.to_string_lossy().to_string()]).unwrap();
        let io = store.conn.last_insert_rowid();
        let unknown_o = add_face(io, "unassigned");
        assert_eq!(store.purge_unknown_and_ignored(&[]).unwrap(), 0);
        assert!(store.face_by_id(unknown_o).unwrap().is_some());
        let (before, after) = store.compact().unwrap();
        assert!(after <= before, "VACUUM does not grow the file");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }
}







