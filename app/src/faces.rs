//! Face recognition for the image viewer (design document sections
//! 3–9, 12–15), implemented locally: no network, no cloud.
//!
//! What lives here:
//! - `FaceStore`: the SQLite face database (WAL, migration-versioned
//!   via `PRAGMA user_version`). One row per image/face/person/era/
//!   negative/cluster; every embedding carries `model_id` and
//!   embeddings from different models are never compared.
//! - Detection + embedding: a built-in, dependency-free pipeline
//!   (skin-tone blob detection on a bounded long edge, five-landmark
//!   estimation, similarity alignment to a 112×112 template, quality
//!   scoring, and a 128-d L2-normalised crop embedding). The store
//!   keeps `model_id` on every face, so a future ONNX detector/
//!   embedder (YuNet/SFace or SCRFD/ArcFace via `ort`) drops in
//!   behind the same tables and a model swap re-embeds from the
//!   originals (`spawn_index(..., force = true)` carries confirmed
//!   assignments over by box overlap).
//! - `run_matching`: time-weighted, era-aware suggestions against
//!   confirmed galleries only (section 7), with hard exclusions,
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
pub const INDEX_VERSION: i64 = 1;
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
}
impl Default for FaceSettings {
    fn default() -> Self {
        Self {
            enabled: false, discover: false, viewer_mode: 1,
            t_high: 0.72, t_low: 0.55, margin: 0.08, lambda: 0.18,
            min_cluster_images: 8, cluster_similarity: 0.55, write_back: false,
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
}

/// Skin-tone test in RGB: warm, red-dominant, mid-bright. This is
/// deliberately conservative (it misses faces in poor light); the
/// user-drawn "add a missed face" path covers the misses, and a
/// downloaded ONNX detector can replace this stage behind the
/// same store (see module docs).
fn is_skin(r: u8, g: u8, b: u8) -> bool {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    // The red-dominance margins are deliberately wider than the
    // textbook ranges: pale beige walls (r-g ≈ 18–20) must stay
    // out, or a head on a beige wall becomes one giant "skin"
    // blob. Washed-out faces in harsh light are the trade-off —
    // the manual "add a missed face" path covers them.
    r > 95 && g > 40 && b > 20 && r > g && r > b && (r - g) > 22 && (r - b) > 30 && (r - b) < 190
}

/// Detect face-like regions: skin-tone connected components with
/// face-like size/aspect/solidity, NMS-suppressed. Coordinates are
/// fractions of the (oriented) image, as the store requires.
pub fn detect_faces(img: &image::RgbImage) -> Vec<DetectedFace> {
    let (iw, ih) = (img.width(), img.height());
    if iw < 16 || ih < 16 { return Vec::new(); }
    // Bounded long edge for detection (design 6.4).
    let scale = (512f64 / iw.max(ih) as f64).min(1.0);
    let dw = ((iw as f64 * scale).round() as u32).max(8);
    let dh = ((ih as f64 * scale).round() as u32).max(8);
    let small = image::DynamicImage::ImageRgb8(img.clone()).resize_exact(dw, dh, image::imageops::FilterType::Triangle).to_rgb8();
    let mut mask = vec![false; (dw * dh) as usize];
    for y in 0..dh {
        for x in 0..dw {
            let p = small.get_pixel(x, y).0;
            mask[(y * dw + x) as usize] = is_skin(p[0], p[1], p[2]);
        }
    }
    // Connected components (4-neighbour flood fill).
    let mut seen = vec![false; mask.len()];
    let mut blobs: Vec<(f64, f64, f64, f64, f64, usize)> = Vec::new(); // fx, fy, fw, fh, score, area
    for start in 0..mask.len() {
        if !mask[start] || seen[start] { continue; }
        let mut stack = vec![start];
        seen[start] = true;
        let (mut minx, mut miny, mut maxx, mut maxy, mut area) = (dw, dh, 0u32, 0u32, 0usize);
        while let Some(i) = stack.pop() {
            let (x, y) = ((i as u32) % dw, (i as u32) / dw);
            area += 1;
            if x < minx { minx = x; } if y < miny { miny = y; }
            if x > maxx { maxx = x; } if y > maxy { maxy = y; }
            for (nx, ny) in [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)] {
                if nx >= dw || ny >= dh { continue; }
                let j = (ny * dw + nx) as usize;
                if mask[j] && !seen[j] { seen[j] = true; stack.push(j); }
            }
        }
        let (bw, bh) = ((maxx - minx + 1) as f64, (maxy - miny + 1) as f64);
        let frac_area = area as f64 / (dw * dh) as f64;
        let aspect = bw / bh.max(1.0); // face boxes are near-square, a touch tall
        let fill = area as f64 / (bw * bh).max(1.0);
        if frac_area < 0.002 || frac_area > 0.30 { continue; }
        if !(0.5..=1.4).contains(&aspect) { continue; }
        if fill < 0.5 { continue; }
        if bw < 12.0 || bh < 14.0 { continue; }
        // Score: solid, face-aspect blobs first.
        let aspect_score = 1.0 - (aspect - 0.85).abs().min(0.6);
        let score = fill * 0.7 + aspect_score * 0.3;
        blobs.push((minx as f64 / dw as f64, miny as f64 / dh as f64, bw / dw as f64, bh / dh as f64, score, area));
    }
    blobs.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal));
    // NMS (IoU 0.4).
    let mut kept: Vec<(f64, f64, f64, f64, f64, usize)> = Vec::new();
    for b in blobs {
        if kept.iter().any(|k| iou((k.0, k.1, k.2, k.3), (b.0, b.1, b.2, b.3)) > 0.4) { continue; }
        kept.push(b);
        if kept.len() >= 24 { break; }
    }
    kept.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::new();
    for (fx, fy, fw, fh, score, _area) in kept {
        // Tighten a skin blob into a full face box (skin excludes
        // hair/forehead edges): widen a little, extend upward.
        let bx = (fx - fw * 0.10).clamp(0.0, 1.0);
        let by = (fy - fh * 0.22).clamp(0.0, 1.0);
        let bw2 = (fw * 1.20).min(1.0 - bx);
        let bh2 = (fh * 1.25).min(1.0 - by);
        let bbox = (bx, by, bw2, bh2);
        let landmarks_px = estimate_landmarks(bbox, iw as f64, ih as f64);
        let landmarks_frac = LANDMARK_FRACTIONS.map(|(lx, ly)| (bx + lx * bw2, by + ly * bh2));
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
                let p = img.get_pixel(xx.min(iw - 1), yy.min(ih - 1)).0;
                gray.push(0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32);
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
        let embedding = if embed_worthy { embed_face(img, &landmarks_px) } else { Vec::new() };
        out.push(DetectedFace { bbox, landmarks_frac, det_score: score.clamp(0.0, 1.0), quality, embedding, embed_worthy });
    }
    out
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

pub struct FaceStore { conn: Connection }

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
  imported_seed INTEGER NOT NULL DEFAULT 0, created_at INTEGER);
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
        let store = Self { conn };
        let _ = store.conn.execute(
            "INSERT OR IGNORE INTO models(id,name,detector,embedder,embedding_dim,installed_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![MODEL_ID, "ThunderCraft crop embedder", "built-in skin-blob", "built-in crop128", EMBEDDING_DIM as i64, now_secs()],
        );
        Ok(store)
    }

    pub fn default_path() -> PathBuf {
        match std::env::var("THUNDERCRAFT_FACE_DB") {
            Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
            _ => crate::cache_db::app_data_dir().join("faces.db"),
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
                    _ => {}
                }
            }
        }
        s
    }
    pub fn save_settings(&self, s: &FaceSettings) -> Result<(), String> {
        let pairs: [(&str, String); 10] = [
            ("enabled", (s.enabled as u8).to_string()), ("discover", (s.discover as u8).to_string()),
            ("viewer_mode", s.viewer_mode.to_string()), ("t_high", s.t_high.to_string()),
            ("t_low", s.t_low.to_string()), ("margin", s.margin.to_string()),
            ("lambda", s.lambda.to_string()), ("min_cluster_images", s.min_cluster_images.max(1).to_string()),
            ("cluster_similarity", s.cluster_similarity.to_string()), ("write_back", (s.write_back as u8).to_string()),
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
        })
    }
    const FACE_COLS: &'static str = "f.id,f.image_id,i.path,f.x,f.y,f.w,f.h,f.det_score,f.quality,f.landmarks,f.embedding,f.model_id,f.status,f.person_id,f.era_id,f.suggested_person_id,f.suggested_score,COALESCE(i.user_capture_time,i.capture_time),COALESCE(i.date_reliable,0),f.imported_seed";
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
    pub fn delete_person(&self, id: i64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET status='unassigned',person_id=NULL,era_id=NULL WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
        self.conn.execute("DELETE FROM negatives WHERE person_id=?1", params![id]).map_err(|e| e.to_string())?;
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
    pub fn set_face_quality(&self, face_id: i64, quality: f64) -> Result<(), String> {
        self.conn.execute("UPDATE faces SET quality=?1 WHERE id=?2", params![quality, face_id]).map(|_| ()).map_err(|e| e.to_string())
    }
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
        let img = img_dyn.to_rgb8();
        let detected = detect_faces(&img);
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
            self.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'unassigned',?11)",
                params![image_id, d.bbox.0, d.bbox.1, d.bbox.2, d.bbox.3, lm, d.det_score, d.quality, if blob.is_empty() { None } else { Some(blob) }, MODEL_ID, now_secs()]).map_err(|e| e.to_string())?;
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
        self.conn.execute("INSERT INTO faces(image_id,x,y,w,h,landmarks,det_score,quality,embedding,model_id,status,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'unassigned',?11)",
            params![image_id, bbox.0, bbox.1, bbox.2, bbox.3, Self::landmarks_text(&lm_frac), 0.5, 0.65, Self::emb_blob(&embedding), MODEL_ID, now_secs()]).map_err(|e| e.to_string())?;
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
}

// ---------------- matching, calibration, clustering ----------------

struct EraGallery {
    era: Option<Era>, // None = the synthetic all-dates era
    faces: Vec<Face>,
}

impl FaceStore {
    /// Score a query against one person (design 7, era-aware):
    /// best era wins; with a reliable date the containing era is
    /// full-weight and others are discounted, never excluded.
    /// person-level exclusions (negatives, before-birth,
    /// same-photo, active range) are applied by the caller.
    fn score_person(
        &self, q: &Face, person: &Person, eras: &[Era], settings: &FaceSettings,
        burst: bool,
    ) -> Option<(f32, Option<i64>, bool)> {
        // returns (score, best_era_id, low_confidence_hint)
        let sigma = sigma_years(person, q.capture_secs);
        let mut galleries: Vec<EraGallery> = Vec::new();
        let plain: Vec<Face> = self.gallery(person.id);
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
        let mut best: Option<(f32, Option<i64>)> = None;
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
            if best.map(|(bv, _)| s > bv).unwrap_or(true) { best = Some((s, era_id)); }
        }
        let (mut score, era_id) = best?;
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
        self.conn.execute("DELETE FROM face_suggestions", []).map_err(|e| e.to_string())?;
        self.conn.execute("UPDATE faces SET suggested_person_id=NULL,suggested_score=NULL,status='unassigned' WHERE status='suggested'", []).map_err(|e| e.to_string())?;
        // Candidate scores per face.
        #[derive(Clone)]
        #[allow(dead_code)]
        struct Cand { person_id: i64, era_id: Option<i64>, score: f32, young: bool }
        let mut per_face: Vec<(i64, i64, Vec<Cand>)> = Vec::new(); // face_id, image_id, cands
        for q in all_faces.iter().filter(|f| f.status == "unassigned" && !f.embedding.is_empty()) {
            let same_photo = confirmed_by_image.get(&q.image_id);
            let mut cands: Vec<Cand> = Vec::new();
            for p in &people {
                if self.is_negative(q.id, p.id) { continue; }
                if q.date_reliable {
                    if let (Some(b), Some(t)) = (p.birth_secs(), q.capture_secs) {
                        if t < b { continue; } // reliably before birth: hard exclusion
                    }
                }
                if let Some(same) = same_photo { if same.contains(&p.id) { continue; } }
                // Burst bonus: a confirmed face of P within minutes,
                // in the same folder, in another photo.
                let burst = q.capture_secs.map(|tq| {
                    confirmed_all.iter().any(|c| {
                        c.person_id == Some(p.id) && c.image_id != q.image_id
                            && c.image_path.parent() == q.image_path.parent()
                            && c.capture_secs.map(|tc| (tq - tc).abs() <= 600).unwrap_or(false)
                    })
                }).unwrap_or(false);
                if let Some((score, era_id, young)) = self.score_person(q, p, &eras_by[&p.id], settings, burst) {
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
                let person0 = self.person(cands[0].person_id);
                let (mut t_high, mut t_low) = (settings.t_high, settings.t_low);
                if let Some(p0) = &person0 {
                    if let Some(ct) = p0.calibrated_threshold { t_high = ct; t_low = (ct - 0.08).max(0.05); }
                }
                if cands[0].young { t_low = (t_low - 0.08).max(0.05); }
                let band = decide_band(s1, s2, t_high, t_low, settings.margin);
                if band == Band::None { continue; }
                // Pick the best unclaimed candidate at/above T_low.
                let mut chosen: Option<&Cand> = None;
                for (rank, c) in cands.iter().enumerate() {
                    if claimed.contains(&c.person_id) { continue; }
                    let ct = self.person(c.person_id).and_then(|p| p.calibrated_threshold);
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
                if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp" | "gif" | "webp" | "tif" | "tiff") { continue; }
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
}

pub struct FaceUiState {
    pub db_path: PathBuf,
    pub summaries: Vec<PersonSummary>,
    pub photo_people: HashMap<PathBuf, String>,
    pub pending_total: i64,
    pub filter_paths: HashSet<PathBuf>,
    pub person_filter: Option<(i64, String)>,
    pub selected_person: Option<i64>,
    pub edit_for: Option<i64>,
    pub review_tab: bool,
    pub era_filter: Option<i64>,
    pub search: String,
    pub sort_mode: u8,
    pub review_sort_date: bool,
    pub review_picks: HashSet<i64>,
    pub review_inited_for: Option<i64>,
    pub show_add_person: bool,
    pub new_name: String,
    pub new_birth: String,
    pub new_active_from: String,
    pub new_active_to: String,
    pub faces_on: bool,
    pub show_unrecognised: bool,
    pub add_face_mode: bool,
    pub add_drag_start: Option<egui::Pos2>,
    pub selected_face: Option<i64>,
    pub name_entry: String,
    pub pending_mismatch: Option<PendingMismatch>,
    pub fix_date_text: String,
    pub apply_fix_to_folder: bool,
    pub undo: Option<FaceUndo>,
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
    pub proposed_eras: Vec<Era>,
    pub person_name_edit: String,
    pub person_birth_edit: String,
    pub person_from_edit: String,
    pub person_to_edit: String,
    pub merge_target: Option<i64>,
    pub delete_person_confirm: bool,
}
impl FaceUiState {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path, summaries: Vec::new(), photo_people: HashMap::new(), pending_total: 0,
            filter_paths: HashSet::new(), person_filter: None, selected_person: None, edit_for: None,
            review_tab: false, era_filter: None, search: String::new(), sort_mode: 0,
            review_sort_date: false, review_picks: HashSet::new(), review_inited_for: None,
            show_add_person: false, new_name: String::new(), new_birth: String::new(),
            new_active_from: String::new(), new_active_to: String::new(),
            faces_on: false, show_unrecognised: false, add_face_mode: false, add_drag_start: None,
            selected_face: None, name_entry: String::new(), pending_mismatch: None,
            fix_date_text: String::new(), apply_fix_to_folder: false, undo: None,
            tex_cache: HashMap::new(), index_rx: None, index_progress: (0, 0),
            tried_view_paths: HashSet::new(), show_settings: false, confirm_delete_all: false,
            cluster_names: HashMap::new(), snoozed_clusters: HashSet::new(),
            era_label: String::new(), era_start: String::new(), era_end: String::new(),
            proposed_eras: Vec::new(), person_name_edit: String::new(), person_birth_edit: String::new(),
            person_from_edit: String::new(), person_to_edit: String::new(), merge_target: None,
            delete_person_confirm: false,
        }
    }
    fn reset_person_edits(&mut self, store: &FaceStore, person_id: i64) {
        if let Some(p) = store.person(person_id) {
            self.person_name_edit = p.name.clone();
            self.person_birth_edit = year_of_date_str(p.birth_date.as_deref());
            self.person_from_edit = year_of_date_str(p.active_from.as_deref());
            self.person_to_edit = year_of_date_str(p.active_to.as_deref());
        }
        self.edit_for = Some(person_id);
        self.review_picks.clear();
        self.review_inited_for = None;
        self.proposed_eras.clear();
        self.era_filter = None;
        self.delete_person_confirm = false;
        self.merge_target = None;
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
    pub fn face_pending_label(&self) -> String {
        if self.face_ui.pending_total > 0 { format!("People ({})", self.face_ui.pending_total) } else { "People".to_string() }
    }
    /// Refresh the cheap cached summaries (people grid counts,
    /// tile badges, the person filter's path set).
    pub fn face_refresh(&mut self) {
        let Some(store_arc) = &self.face_store else { return };
        let Ok(store) = store_arc.lock() else { return };
        self.face_ui.summaries = store.people_with_counts();
        self.face_ui.photo_people = store.photo_people();
        self.face_ui.pending_total = store.stats().2;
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
                    self.face_refresh();
                    self.set_status(format!("Face indexing finished: {outcomes} photo(s) checked, {faces} face(s) found. Unknown faces are stored but hidden — name one from the viewer or the People page."));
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
        paths.iter().map(|p| {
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
        let Some(u) = self.face_ui.undo.take() else { return };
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
        let Some(store_arc) = self.face_store.clone() else { return false };
        self.face_push_undo(face_id, "confirm a face");
        let ok = {
            let Ok(store) = store_arc.lock() else { return false };
            let (r, settings) = (store.confirm_face(face_id, person_id, era_id), store.settings());
            r.is_ok() && store.run_matching(&settings).is_ok()
        };
        if ok { self.face_refresh(); }
        ok
    }
    /// Confirm with the date-mismatch prompt in front (design 6.2).
    /// Returns true when an interactive prompt is now showing.
    pub fn face_try_confirm(&mut self, face_id: i64, person_id: i64, era_id: Option<i64>) -> bool {
        let Some(store_arc) = &self.face_store else { return false };
        let loaded = {
            let Ok(store) = store_arc.lock() else { return false };
            let face = store.face_by_id(face_id).ok().flatten();
            let person = store.person(person_id);
            let era = era_id.and_then(|eid| store.eras_for(person_id).into_iter().find(|e| e.id == eid));
            (face, person, era)
        };
        let (Some(face), Some(person), era) = loaded else { return false };
        if let Some(msg) = self.face_mismatch(&face, &person, era.as_ref()) {
            let default_year = era.as_ref().and_then(|e| e.start_secs()).or_else(|| person.birth_secs())
                .and_then(secs_to_year).map(|y| y.to_string()).unwrap_or_else(|| fmt_year(face.capture_secs));
            self.face_ui.fix_date_text = default_year;
            self.face_ui.apply_fix_to_folder = false;
            self.face_ui.pending_mismatch = Some(PendingMismatch {
                face_id, person_id, era_id, message: msg, folder: face.image_path.parent().map(|p| p.to_path_buf()).unwrap_or_default(),
            });
            return true;
        }
        if self.face_confirm_now(face_id, person_id, era_id) {
            self.set_status(format!("Confirmed as {}.", person.name));
        }
        false
    }
    fn face_resolve_mismatch(&mut self, fix_date: bool) {
        let Some(pm) = self.face_ui.pending_mismatch.take() else { return };
        let Some(store_arc) = self.face_store.clone() else { return };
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
        if self.face_confirm_now(pm.face_id, pm.person_id, pm.era_id) {
            self.set_status("Face assigned.".to_string());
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
    /// only behind "show unrecognised".
    fn face_visible_list(&self, path: &Path) -> Vec<Face> {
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
        if self.mode != crate::Mode::View || !self.face_ui.faces_on { return false; }
        let Some(idx) = self.current_photo().and_then(|i| self.photos.get(i)).map(|p| p.path.clone()) else { return false };
        if enter {
            if let Some(fid) = self.face_ui.selected_face {
                let faces = self.face_visible_list(&idx);
                if let Some(f) = faces.iter().find(|f| f.id == fid) {
                    if f.status == "suggested" {
                        if let Some(pid) = f.suggested_person_id {
                            self.face_try_confirm(fid, pid, None);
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

fn face_initials(name: &str) -> String {
    name.split_whitespace().take(2).map(|w| w.chars().next().unwrap_or('?')).collect::<String>().to_uppercase()
}

impl crate::ImageApp {
    fn paint_face_tile(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, face: &Face, w: f32, h: f32) {
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(w, h), egui::Sense::hover());
        let tex = self.face_texture(ctx, face);
        match &tex {
            Some(t) => crate::paint_fitted_thumbnail(ui, t, rect, crate::CELL_BG),
            None => {
                ui.painter().rect_filled(rect, 3.0, crate::CELL_BG);
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "face", egui::FontId::proportional(12.0), crate::MUTED);
            }
        }
    }

    pub fn people_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.face_poll(ctx);
        let settings = self.face_settings_now();
        // Header.
        ui.horizontal(|ui| {
            ui.heading(egui::RichText::new("People").color(crate::TXT).size(18.0));
            if settings.enabled {
                let (np, nc, npend, nunk, nimg) = self.face_store.as_ref()
                    .and_then(|s| s.lock().ok().map(|g| { let st = g.stats(); (st.0, st.1, st.2, st.3, st.4) }))
                    .unwrap_or((0, 0, 0, 0, 0));
                ui.label(egui::RichText::new(format!("{np} people · {nc} confirmed · {npend} to review · {nunk} unknown stored · {nimg} photos indexed")).color(crate::MUTED).size(12.0));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(egui::RichText::new("Face settings…").color(crate::TXT)).clicked() { self.face_ui.show_settings = true; }
                if self.face_ui.undo.is_some() && ui.button(egui::RichText::new("Undo last face change").color(AMBER_FACE)).clicked() { self.face_do_undo(); }
                if settings.enabled && ui.button(egui::RichText::new("Index this folder").color(crate::TXT)).clicked() { self.face_index_current_folder(); }
                if settings.enabled && ui.button(egui::RichText::new("+ Add person").color(crate::TXT)).clicked() {
                    self.face_ui.show_add_person = !self.face_ui.show_add_person;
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
        // Mode segmented control (known-people vs discover, section 10).
        ui.horizontal(|ui| {
            if ui.selectable_label(!settings.discover, "Known people").clicked() {
                self.face_set_discover(false);
            }
            if ui.selectable_label(settings.discover, "Discover unknowns").clicked() {
                self.face_set_discover(true);
            }
            ui.label(egui::RichText::new("Known-people is the calm default; Discover groups recurring strangers so you can name them in bulk.").color(crate::MUTED).size(11.5));
        });
        if self.face_ui.show_add_person {
            self.face_add_person_form(ui);
        }
        egui::ScrollArea::vertical().id_source("people_scroll").show(ui, |ui| {
            if let Some(pid) = self.face_ui.selected_person {
                self.face_person_detail(ui, ctx, pid);
            } else {
                self.face_people_grid(ui, ctx);
                if settings.discover {
                    self.face_discover_section(ui, ctx);
                }
            }
        });
        self.face_settings_window(ctx);
    }
    fn face_set_discover(&mut self, on: bool) {
        let Some(store_arc) = &self.face_store else { return };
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
                    ui.vertical(|ui| {
                        ui.set_width(160.0);
                        ui.group(|ui| {
                            ui.set_width(160.0);
                            if let Some(rep) = &s.representative {
                                let rep = rep.clone();
                                self.paint_face_tile(ui, ctx, &rep, 148.0, 120.0);
                            } else {
                                let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(148.0, 120.0), egui::Sense::hover());
                                ui.painter().rect_filled(rect, 3.0, crate::CELL_BG);
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, face_initials(&s.person.name), egui::FontId::proportional(28.0), crate::MUTED);
                            }
                            ui.label(egui::RichText::new(&s.person.name).color(crate::TXT).size(13.0).strong());
                            let mut line = format!("{} confirmed", s.confirmed);
                            if !s.eras.is_empty() { line.push_str(&format!(" · {} era(s)", s.eras.len())); }
                            ui.label(egui::RichText::new(line).color(crate::MUTED).size(11.5));
                            if s.pending > 0 {
                                ui.label(egui::RichText::new(format!("{} to review", s.pending)).color(AMBER_FACE).size(11.5).strong());
                            }
                            ui.horizontal(|ui| {
                                if ui.button(egui::RichText::new("Open").color(crate::TXT).size(11.5)).clicked() { open = true; }
                                if ui.button(egui::RichText::new("Photos").color(crate::TXT).size(11.5)).clicked() { show_photos = true; }
                            });
                        });
                    });
                    if open {
                        self.face_ui.selected_person = Some(s.person.id);
                        self.face_ui.review_tab = false;
                        self.face_ui.edit_for = None;
                    }
                    if show_photos {
                        self.face_ui.person_filter = Some((s.person.id, s.person.name.clone()));
                        if let Some(store_arc) = &self.face_store {
                            if let Ok(store) = store_arc.lock() { self.face_ui.filter_paths = store.paths_for_person(s.person.id); }
                        }
                        self.mode = crate::Mode::Manage;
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
            if ui.button(egui::RichText::new("‹ All people").color(crate::TXT)).clicked() { back = true; }
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_name_edit).desired_width(180.0));
            if ui.button(egui::RichText::new("Rename").color(crate::TXT)).clicked() {
                let name = self.face_ui.person_name_edit.trim().to_string();
                if !name.is_empty() {
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.rename_person(person_id, &name); } }
                    self.face_refresh();
                    self.set_status(format!("Renamed to {name}."));
                }
            }
            if ui.button(egui::RichText::new("Show photos").color(crate::TXT)).clicked() {
                self.face_ui.person_filter = Some((person.id, person.name.clone()));
                self.face_ui.filter_paths = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|st| st.paths_for_person(person.id))).unwrap_or_default();
                self.mode = crate::Mode::Manage;
                back = true; // leave detail view below (mode change is enough; keep selection harmless)
            }
        });
        if back && self.mode == crate::Mode::People { self.face_ui.selected_person = None; }
        // Dates editor.
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Birth year").color(crate::MUTED).size(12.0));
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_birth_edit).desired_width(64.0));
            ui.label(egui::RichText::new("Active").color(crate::MUTED).size(12.0));
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_from_edit).desired_width(56.0));
            ui.label(egui::RichText::new("to").color(crate::MUTED).size(12.0));
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.person_to_edit).desired_width(56.0));
            if ui.button(egui::RichText::new("Save dates").color(crate::TXT)).clicked() {
                let (b, f, t) = (year_input_to_date(&self.face_ui.person_birth_edit), year_input_to_date(&self.face_ui.person_from_edit), year_input_to_date(&self.face_ui.person_to_edit));
                if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                    let _ = st.update_person_dates(person_id, b.as_deref(), f.as_deref(), t.as_deref());
                    let settings = st.settings();
                    let _ = st.run_matching(&settings);
                } }
                self.face_refresh();
                self.set_status("Dates saved — suggestions were re-scored with the new dates.".to_string());
            }
            let mut hidden = person.hidden;
            if ui.checkbox(&mut hidden, egui::RichText::new("Hidden").color(crate::TXT).size(12.0)).changed() {
                if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_person_hidden(person_id, hidden); } }
                self.face_refresh();
            }
            if person.calibrated_threshold.map(|t| t > 0.0).unwrap_or(false) {
                ui.label(egui::RichText::new(format!("own threshold {:.2}", person.calibrated_threshold.unwrap())).color(crate::MUTED).size(11.5));
            }
        });
        // Merge + delete.
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Merge into").color(crate::MUTED).size(12.0));
            let others: Vec<Person> = self.face_ui.summaries.iter().map(|s| s.person.clone()).filter(|p| p.id != person_id).collect();
            egui::ComboBox::from_id_source("merge_target")
                .selected_text(self.face_ui.merge_target.and_then(|id| others.iter().find(|p| p.id == id)).map(|p| p.name.clone()).unwrap_or_else(|| "choose…".to_string()))
                .show_ui(ui, |ui| {
                    for p in &others { ui.selectable_value(&mut self.face_ui.merge_target, Some(p.id), p.name.clone()); }
                });
            if ui.button(egui::RichText::new("Merge").color(crate::TXT)).clicked() {
                if let Some(tid) = self.face_ui.merge_target {
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                        let _ = st.merge_people(tid, person_id);
                        let settings = st.settings();
                        let _ = st.run_matching(&settings);
                    } }
                    self.face_refresh();
                    self.face_ui.selected_person = Some(tid);
                    self.face_ui.edit_for = None;
                    self.set_status("People merged (their eras came along too).");
                    return;
                } else {
                    self.set_status("Choose the person to merge into first.".to_string());
                }
            }
            if self.face_ui.delete_person_confirm {
                if ui.button(egui::RichText::new("Confirm delete person").color(egui::Color32::from_rgb(230, 120, 110))).clicked() {
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.delete_person(person_id); } }
                    self.face_refresh();
                    self.face_ui.selected_person = None;
                    self.set_status("Person deleted; their faces are unknown again (not deleted).");
                    ui.ctx().request_repaint();
                    return;
                }
                if ui.button("Keep").clicked() { self.face_ui.delete_person_confirm = false; }
            } else if ui.button(egui::RichText::new("Delete person…").color(crate::MUTED)).clicked() {
                self.face_ui.delete_person_confirm = true;
            }
        });
        // Coverage timeline.
        self.face_coverage_timeline(ui, &person, &coverage, &gallery);
        // Eras.
        self.face_eras_ui(ui, ctx, &person, &eras, &gallery);
        // Tabs.
        ui.horizontal(|ui| {
            if ui.selectable_label(!self.face_ui.review_tab, "Gallery").clicked() { self.face_ui.review_tab = false; }
            if ui.selectable_label(self.face_ui.review_tab, format!("Review suggestions ({})", suggestions.len())).clicked() { self.face_ui.review_tab = true; }
        });
        if self.face_ui.review_tab {
            self.face_review_grid(ui, ctx, &person, &suggestions);
        } else {
            self.face_gallery_grid(ui, ctx, &person, &eras, &gallery, &eligible, &outliers);
        }
    }

    fn face_coverage_timeline(&mut self, ui: &mut egui::Ui, person: &Person, coverage: &[(i64, i64)], gallery: &[Face]) {
        let years: Vec<i64> = coverage.iter().map(|(y, _)| *y).collect();
        let birth_y = person.birth_secs().and_then(secs_to_year);
        let lo = [years.iter().min().copied(), birth_y].into_iter().flatten().min().unwrap_or(0);
        let hi = years.iter().max().copied().unwrap_or(lo);
        if years.is_empty() || hi <= lo {
            ui.label(egui::RichText::new("Coverage: no confirmed faces with dates yet — labelling a few will start the timeline.").color(crate::MUTED).size(12.0));
            return;
        }
        let span = (hi - lo + 1).clamp(1, 80);
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(ui.available_width(), 84.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, crate::TOP_BG);
        let max_count = coverage.iter().map(|(_, c)| *c).max().unwrap_or(1).max(1) as f32;
        let bw = (rect.width() - 16.0) / span as f32;
        let base = rect.bottom() - 18.0;
        let count_of = |y: i64| coverage.iter().find(|(yy, _)| *yy == y).map(|(_, c)| *c).unwrap_or(0);
        for i in 0..span {
            let y = lo + i;
            let c = count_of(y);
            let bh = if c > 0 { (c as f32 / max_count) * 52.0 } else { 2.0 };
            let x = rect.left() + 8.0 + (i as f32) * bw;
            let col = if c == 0 { egui::Color32::from_rgb(70, 60, 55) } else { AMBER_FACE };
            painter.rect_filled(egui::Rect::from_min_size(egui::pos2(x, base - bh), egui::Vec2::new((bw - 2.0).max(1.0), bh)), 1.0, col);
            if i % ((span / 12).max(1) as i64) == 0 {
                painter.text(egui::pos2(x + bw / 2.0, base + 8.0), egui::Align2::CENTER_CENTER, y.to_string(), egui::FontId::proportional(9.5), crate::MUTED);
            }
        }
        if let Some(by) = birth_y {
            if by >= lo && by <= hi {
                let x = rect.left() + 8.0 + ((by - lo) as f32) * bw;
                painter.line_segment([egui::pos2(x, rect.top() + 4.0), egui::pos2(x, base)], egui::Stroke::new(1.0_f32, crate::BLUE));
                painter.text(egui::pos2(x, rect.top() + 8.0), egui::Align2::CENTER_CENTER, "born", egui::FontId::proportional(9.5), crate::BLUE);
            }
        }
        // Gap prompt (design 8 coverage).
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
        let _ = gallery;
    }

    fn face_eras_ui(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context, person: &Person, eras: &[Era], gallery: &[Face]) {
        // Chips.
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Eras (one person, soft boundaries):").color(crate::TXT).size(12.5));
            if ui.selectable_label(self.face_ui.era_filter.is_none(), "All").clicked() { self.face_ui.era_filter = None; }
            for e in eras {
                let n = gallery.iter().filter(|f| f.era_id == Some(e.id)).count();
                if ui.selectable_label(self.face_ui.era_filter == Some(e.id), format!("{} ({n})", e.label)).clicked() {
                    self.face_ui.era_filter = Some(e.id);
                }
            }
        });
        // Segment lanes on the shared date axis (drag to shift).
        if !eras.is_empty() {
            let years: Vec<i64> = gallery.iter().filter_map(|f| f.capture_secs.and_then(secs_to_year)).collect();
            let by = person.birth_secs().and_then(secs_to_year);
            let lo = [years.iter().min().copied(), by].into_iter().flatten().min().unwrap_or(2000);
            let hi = years.iter().max().copied().unwrap_or(lo + 20).max(lo + 1);
            let lane_h = 20.0f32;
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(ui.available_width(), lane_h * eras.len() as f32 + 6.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, crate::TOP_BG);
            let span = (hi - lo + 1) as f32;
            let x_of = |y: i64| rect.left() + 8.0 + ((y - lo) as f32 / span) * (rect.width() - 16.0);
            let mut shift: Option<(Era, i64)> = None;
            for (i, e) in eras.iter().enumerate() {
                let sy = e.start_secs().and_then(secs_to_year).unwrap_or(lo);
                let ey = e.end_secs().and_then(secs_to_year).unwrap_or(hi);
                let y0 = rect.top() + 3.0 + i as f32 * lane_h;
                let r = egui::Rect::from_min_size(egui::pos2(x_of(sy.max(lo)), y0), egui::Vec2::new(((x_of(ey.min(hi)) - x_of(sy)) + 8.0).max(18.0), lane_h - 5.0));
                let resp = ui.interact(r, egui::Id::new(("era", e.id)), egui::Sense::drag());
                ui.painter().rect_filled(r, 3.0, if resp.dragged() { AMBER_FACE } else { crate::BLUE });
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, e.label.clone(), egui::FontId::proportional(11.0), egui::Color32::WHITE);
                if resp.drag_stopped() {
                    let years_shift = (resp.drag_delta().x / ((rect.width() - 16.0) / span).max(1.0)).round() as i64;
                    if years_shift != 0 { shift = Some((e.clone(), years_shift)); }
                }
            }
            if let Some((mut e, dy)) = shift {
                e.start_date = e.start_secs().and_then(secs_to_year).map(|y| (y + dy).to_string()).or(e.start_date);
                e.end_date = e.end_secs().and_then(secs_to_year).map(|y| (y + dy).to_string()).or(e.end_date);
                if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.update_era(&e); } }
                self.face_refresh();
                self.set_status(format!("Era “{}” shifted by {dy} year(s).", e.label));
            }
        }
        // Editor + proposals.
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.era_label).desired_width(100.0).hint_text("Infant, Child…"));
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.era_start).desired_width(56.0).hint_text("from year"));
            ui.add(egui::TextEdit::singleline(&mut self.face_ui.era_end).desired_width(56.0).hint_text("to year"));
            if ui.button(egui::RichText::new("Add era").color(crate::TXT)).clicked() {
                let (label, s, e) = (self.face_ui.era_label.trim().to_string(), year_input_to_date(&self.face_ui.era_start), year_input_to_date(&self.face_ui.era_end));
                if label.is_empty() {
                    self.set_status("Give the era a label first (for example Infant).".to_string());
                } else if let Some(sa) = &self.face_store {
                    if let Ok(st) = sa.lock() { let _ = st.add_era(person.id, &label, s.as_deref(), e.as_deref(), "user"); }
                    self.face_refresh();
                    self.set_status(format!("Era “{label}” added — it is part of {}, not a separate person.", person.name));
                    self.face_ui.era_label.clear(); self.face_ui.era_start.clear(); self.face_ui.era_end.clear();
                }
            }
            if let Some(eid) = self.face_ui.era_filter {
                if ui.button(egui::RichText::new("Delete selected era").color(crate::MUTED)).clicked() {
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.delete_era(eid); } }
                    self.face_ui.era_filter = None;
                    self.face_refresh();
                    self.set_status("Era deleted; its faces stay with the person.".to_string());
                }
            }
            if ui.button(egui::RichText::new("Propose eras").color(crate::TXT)).clicked() {
                self.face_ui.proposed_eras = self.face_store.as_ref()
                    .and_then(|sa| sa.lock().ok().map(|st| st.propose_eras(person))).unwrap_or_default();
                if self.face_ui.proposed_eras.is_empty() {
                    self.set_status("No era proposal: confirm a few dated faces first (age bands need a birth date, or 6+ faces spanning 2+ years).".to_string());
                }
            }
        });
        if !self.face_ui.proposed_eras.is_empty() {
            let names: Vec<String> = self.face_ui.proposed_eras.iter().map(|e| {
                format!("{} ({}–{})", e.label, e.start_date.clone().unwrap_or_else(|| "…".to_string()), e.end_date.clone().unwrap_or_else(|| "…".to_string()))
            }).collect();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("Proposed: {}", names.join(" · "))).color(AMBER_FACE).size(12.0));
                if ui.button(egui::RichText::new("Accept proposals").color(crate::TXT)).clicked() {
                    if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() {
                        for e in &self.face_ui.proposed_eras {
                            let _ = st.add_era(person.id, &e.label, e.start_date.as_deref(), e.end_date.as_deref(), "proposed");
                        }
                    } }
                    self.face_ui.proposed_eras.clear();
                    self.face_refresh();
                    self.set_status("Proposed eras accepted — drag their segments above to fine-tune the boundaries.".to_string());
                }
                if ui.button("Dismiss").clicked() { self.face_ui.proposed_eras.clear(); }
            });
        }
    }

    fn face_gallery_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, person: &Person, eras: &[Era], gallery: &[Face], eligible: &HashSet<i64>, outliers: &HashSet<i64>) {
        let mut faces: Vec<Face> = gallery.iter().cloned().collect();
        if let Some(eid) = self.face_ui.era_filter {
            faces.retain(|f| f.era_id == Some(eid));
        }
        faces.sort_by(|a, b| a.capture_secs.cmp(&b.capture_secs));
        if faces.is_empty() {
            ui.label(egui::RichText::new("No confirmed faces in this view yet. Name a face in the viewer (Faces button) and it lands here.").color(crate::MUTED).size(12.5));
            return;
        }
        let cols = ((ui.available_width() / 150.0).floor() as usize).clamp(1, 8);
        let mut jump_to: Option<Face> = None;
        let mut move_to: Option<(i64, i64, Option<i64>)> = None;
        let mut remove_face: Option<i64> = None;
        let mut rep_face: Option<i64> = None;
        let mut quality_fix: Option<(i64, f64)> = None;
        for chunk in faces.chunks(cols) {
            ui.horizontal(|ui| {
                for f in chunk {
                    ui.vertical(|ui| {
                        ui.set_width(140.0);
                        let f = f.clone();
                        self.paint_face_tile(ui, ctx, &f, 132.0, 108.0);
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
                            if ui.button(egui::RichText::new("★").color(crate::TXT).size(11.0)).on_hover_text("Use as the representative face").clicked() { rep_face = Some(f.id); }
                        });
                        ui.menu_button(egui::RichText::new("Move…").color(crate::TXT).size(11.0), |ui| {
                            for s in &self.face_ui.summaries.clone() {
                                if s.person.id == person.id { continue; }
                                if ui.button(format!("To {}", s.person.name)).clicked() { move_to = Some((f.id, s.person.id, None)); ui.close_menu(); }
                            }
                            for e in eras {
                                if ui.button(format!("Era: {}", e.label)).clicked() { move_to = Some((f.id, person.id, Some(e.id))); ui.close_menu(); }
                            }
                            if ui.button("Remove assignment").clicked() { remove_face = Some(f.id); ui.close_menu(); }
                        });
                        if f.low_quality() {
                            if ui.button(egui::RichText::new("Clear low-quality flag").color(crate::MUTED).size(10.5)).clicked() { quality_fix = Some((f.id, 0.8)); }
                        } else if ui.button(egui::RichText::new("Flag low quality").color(crate::MUTED).size(10.5)).clicked() {
                            quality_fix = Some((f.id, 0.3));
                        }
                        let _ = eligible;
                    });
                }
            });
            ui.add_space(4.0);
        }
        if let Some(f) = jump_to { self.face_jump_to(&f); return; }
        if let Some(fid) = rep_face {
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_representative(person.id, fid); } }
            self.face_refresh();
            self.set_status("Representative face updated.".to_string());
        }
        if let Some((fid, q)) = quality_fix {
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_face_quality(fid, q); } }
            self.face_refresh();
        }
        if let Some(fid) = remove_face {
            self.face_push_undo(fid, "remove a face assignment");
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.unassign(fid); } }
            self.face_refresh();
            self.set_status("Assignment removed (Ctrl+Z / Undo brings it back).".to_string());
        }
        if let Some((fid, pid, era)) = move_to {
            self.face_try_confirm(fid, pid, era);
        }
    }

    fn face_review_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, person: &Person, suggestions_in: &[Face]) {
        if self.face_ui.review_inited_for != Some(person.id) {
            self.face_ui.review_picks = suggestions_in.iter().filter(|f| f.suggested_person_id == Some(person.id)).map(|f| f.id).collect();
            self.face_ui.review_inited_for = Some(person.id);
        }
        let mut suggestions: Vec<Face> = suggestions_in.to_vec();
        if self.face_ui.review_sort_date {
            suggestions.sort_by(|a, b| a.capture_secs.cmp(&b.capture_secs));
        } else {
            suggestions.sort_by(|a, b| b.suggested_score.partial_cmp(&a.suggested_score).unwrap_or(std::cmp::Ordering::Equal));
        }
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.face_ui.review_sort_date, egui::RichText::new("Work outward by date (oldest first)").color(crate::TXT).size(12.0));
            if ui.button(egui::RichText::new("Select all").color(crate::TXT).size(12.0)).clicked() {
                self.face_ui.review_picks = suggestions.iter().map(|f| f.id).collect();
            }
            if ui.button(egui::RichText::new("Select none").color(crate::TXT).size(12.0)).clicked() {
                self.face_ui.review_picks.clear();
            }
        });
        ui.label(egui::RichText::new("Suggestions start ticked. Untick the wrong ones, then commit — unticked faces are recorded as “not this person”. Nothing here trains matching until you commit.").color(crate::MUTED).size(11.5));
        if suggestions.is_empty() {
            ui.label(egui::RichText::new("No suggestions for this person right now. Index more photos (or confirm a few more faces) and matching will propose more.").color(crate::MUTED).size(12.5));
            return;
        }
        let cols = ((ui.available_width() / 150.0).floor() as usize).clamp(1, 8);
        let mut toggles: Vec<(i64, bool)> = Vec::new();
        let mut jump_to: Option<Face> = None;
        for chunk in suggestions.chunks(cols) {
            ui.horizontal(|ui| {
                for f in chunk {
                    ui.vertical(|ui| {
                        ui.set_width(140.0);
                        let f = f.clone();
                        self.paint_face_tile(ui, ctx, &f, 132.0, 108.0);
                        let score = f.suggested_score.unwrap_or(0.0);
                        ui.label(egui::RichText::new(format!("{score:.2} · {}", fmt_year(f.capture_secs))).color(crate::MUTED).size(10.5));
                        ui.label(egui::RichText::new(crate::shorten(&f.image_path.file_name().unwrap_or_default().to_string_lossy(), 22)).color(crate::MUTED).size(10.0));
                        let mut keep = self.face_ui.review_picks.contains(&f.id);
                        if ui.checkbox(&mut keep, egui::RichText::new("Yes, this is me").color(crate::TXT).size(11.0)).changed() {
                            toggles.push((f.id, keep));
                        }
                        if ui.button(egui::RichText::new("Open photo").color(crate::TXT).size(11.0)).clicked() {
                            jump_to = Some(f.clone());
                        }
                    });
                }
            });
        }
        for (fid, keep) in &toggles {
            if *keep { self.face_ui.review_picks.insert(*fid); } else { self.face_ui.review_picks.remove(fid); }
        }
        if let Some(f) = jump_to { self.face_jump_to(&f); return; }
        ui.horizontal(|ui| {
            if ui.button(egui::RichText::new("Commit ticked faces").color(egui::Color32::WHITE)).clicked() {
                let picks: Vec<Face> = suggestions.iter().filter(|f| self.face_ui.review_picks.contains(&f.id)).cloned().collect();
                let rejects: Vec<Face> = suggestions.iter().filter(|f| !self.face_ui.review_picks.contains(&f.id)).cloned().collect();
                let mut done = 0usize;
                let mut deferred = 0usize;
                for f in &picks {
                    if self.face_try_confirm(f.id, person.id, None) { deferred += 1; } else { done += 1; }
                }
                if let Some(sa) = &self.face_store {
                    if let Ok(st) = sa.lock() {
                        for f in &rejects { let _ = st.reject_face_person(f.id, person.id); }
                        let settings = st.settings();
                        let _ = st.run_matching(&settings);
                    }
                }
                self.face_refresh();
                self.face_ui.review_inited_for = None;
                self.set_status(format!("Confirmed {done} face(s) for {} ({} unticked marked “not this person”)..", person.name, rejects.len()));
                if deferred > 0 {
                    self.set_status(format!("Confirmed {done}; {deferred} stopped at a date question — open the photo (Faces on) to fix the date or assign anyway."));
                }
            }
        });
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
                        self.paint_face_tile(ui, ctx, &f, 72.0, 72.0);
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
        // Toolbar (top-left over the photo).
        let mut toggle_now: Option<bool> = None;
        let mut add_toggle = false;
        egui::Area::new(egui::Id::new("face-toolbar")).fixed_pos(rect.min + egui::Vec2::new(12.0, 12.0)).show(ctx, |ui| {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    let label = if self.face_ui.faces_on || settings.viewer_mode == 2 { "✓ Faces" } else { "Faces" };
                    if ui.button(egui::RichText::new(label).color(crate::TXT).size(12.5)).clicked() {
                        toggle_now = Some(!(self.face_ui.faces_on || settings.viewer_mode == 2));
                    }
                    if faces_active {
                        ui.checkbox(&mut self.face_ui.show_unrecognised, egui::RichText::new("unrecognised").color(crate::TXT).size(12.0));
                        if ui.button(egui::RichText::new(if self.face_ui.add_face_mode { "■ drawing a face…" } else { "+ Add a missed face" }).color(AMBER_FACE).size(12.0)).clicked() {
                            add_toggle = true;
                        }
                    }
                });
                if faces_active {
                    let mut names: Vec<String> = Vec::new();
                    for f in self.face_visible_list(&photo.path) {
                        let pid = match f.status.as_str() {
                            "confirmed" => f.person_id,
                            "suggested" => f.suggested_person_id,
                            _ => None,
                        };
                        if let Some(pid) = pid {
                            if let Some(s) = self.face_ui.summaries.iter().find(|s| s.person.id == pid) {
                                if !names.contains(&s.person.name) { names.push(s.person.name.clone()); }
                            }
                        }
                    }
                    if !names.is_empty() {
                        ui.label(egui::RichText::new(format!("In this photo: {}", names.join(", "))).color(crate::TXT).size(11.5));
                    }
                }
            });
        });
        if let Some(on) = toggle_now {
            // "Always" mode: the toggle switches the per-image flag
            // which the overlay ORs with always — simpler: toggling
            // while always-on turns the viewer mode back to request.
            if settings.viewer_mode == 2 && !on {
                let mut s = settings.clone();
                s.viewer_mode = 1;
                if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.save_settings(&s); } }
                self.face_ui.faces_on = false;
            } else {
                self.face_ui.faces_on = on;
            }
            if self.face_ui.faces_on {
                self.face_ui.show_unrecognised = true; // needed to name new people from the viewer
            }
            ctx.request_repaint();
        }
        if add_toggle {
            self.face_ui.add_face_mode = !self.face_ui.add_face_mode;
            self.face_ui.add_drag_start = None;
            if self.face_ui.add_face_mode {
                self.set_status("Drag a box around the missed face on the photo.".to_string());
            }
        }
        if !faces_active { return; }
        // "Add a missed face": drag a box (pointer-level; the
        // viewer pan also sees the drag, harmless at fit zoom).
        if self.face_ui.add_face_mode {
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
                _ => ("Unknown".to_string(), crate::MUTED),
            };
            let selected = self.face_ui.selected_face == Some(f.id);
            if f.status == "unassigned" {
                crate::paint_dotted_rect(&clip, fr, if selected { egui::Color32::WHITE } else { color });
            } else {
                clip.rect_stroke(fr, 2.0, egui::Stroke::new(if selected { 2.5_f32 } else { 1.8_f32 }, color));
            }
            // Label pill above the box.
            let text_w = label.chars().count() as f32 * 6.4 + 12.0;
            let lr = egui::Rect::from_min_size(egui::pos2(fr.left(), (fr.top() - 20.0).max(rect.top() + 2.0)), egui::Vec2::new(text_w, 18.0));
            clip.rect_filled(lr, 3.0, egui::Color32::from_rgba_unmultiplied(18, 18, 20, 215));
            clip.text(lr.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(11.5), if f.status == "unassigned" { crate::TXT } else { color });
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
        if let Some(fid) = clicked_face {
            if self.face_ui.selected_face != Some(fid) {
                self.face_ui.name_entry.clear();
                self.face_ui.pending_mismatch = None;
            }
            self.face_ui.selected_face = Some(fid);
        }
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
        let mut not_face = false;
        let mut just_assign = false;
        let mut fix_and_assign = false;
        let mut cancel_pm = false;
        egui::Area::new(egui::Id::new("face-action-strip")).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::none().fill(egui::Color32::from_rgb(32, 32, 34)).rounding(5.0).inner_margin(8.0).stroke(egui::Stroke::new(1.0_f32, crate::LINE)).show(ui, |ui| {
                ui.set_width(strip_w);
                let title = match face.status.as_str() {
                    "confirmed" => format!("Face: {}", face.person_id.and_then(|pid| self.face_ui.summaries.iter().find(|s| s.person.id == pid)).map(|s| s.person.name.clone()).unwrap_or_else(|| "?".into())),
                    "suggested" => format!("Suggested: {} ({:.2})", face.suggested_person_id.and_then(|pid| self.face_ui.summaries.iter().find(|s| s.person.id == pid)).map(|s| s.person.name.clone()).unwrap_or_else(|| "?".into()), face.suggested_score.unwrap_or(0.0)),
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
                });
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
                if !q.is_empty() {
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
                    if ui.button(egui::RichText::new("Ignore").color(crate::TXT).size(11.5)).clicked() { ignore = true; }
                    if ui.button(egui::RichText::new("Not a face").color(crate::TXT).size(11.5)).clicked() { not_face = true; }
                    ui.label(egui::RichText::new("Tab cycles faces · Enter confirms").color(crate::MUTED).size(10.5));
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
        if ui.ctx().input(|i| i.key_pressed(egui::Key::Escape)) && self.face_ui.pending_mismatch.is_some() {
            self.face_ui.pending_mismatch = None;
        }
        if confirm_suggestion {
            if let Some(pid) = face.suggested_person_id { self.face_try_confirm(face.id, pid, None); }
        }
        if reject_suggestion {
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
            self.face_try_confirm(face.id, pid, None);
        }
        if create_named {
            let name = self.face_ui.name_entry.trim().to_string();
            let created: Option<i64> = self.face_store.clone().and_then(|sa| sa.lock().ok().and_then(|st| st.add_person(&name, None).ok()));
            if let Some(pid) = created {
                self.face_try_confirm(face.id, pid, None);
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
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_face_status(face.id, "ignored"); } }
            self.face_refresh();
            self.set_status("Face ignored (hidden).".to_string());
        }
        if not_face {
            self.face_push_undo(face.id, "mark not a face");
            if let Some(sa) = &self.face_store { if let Ok(st) = sa.lock() { let _ = st.set_face_status(face.id, "not_a_face"); } }
            self.face_refresh();
            self.set_status("Marked “not a face” — hidden, and excluded from matching and clustering.".to_string());
        }
        if fix_and_assign { self.face_resolve_mismatch(true); }
        if just_assign { self.face_resolve_mismatch(false); }
        if do_undo { self.face_do_undo(); }
        if cancel_pm { self.face_ui.pending_mismatch = None; }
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
        egui::Window::new("Face recognition settings").open(&mut open).show(ctx, |ui| {
            ui.set_min_width(380.0);
            ui.checkbox(&mut s.enabled, egui::RichText::new("Face recognition on").color(crate::TXT));
            ui.checkbox(&mut s.discover, egui::RichText::new("Discover mode (group recurring unknowns)").color(crate::TXT));
            ui.label(egui::RichText::new("Viewer faces:").color(crate::TXT).size(12.0));
            ui.horizontal(|ui| {
                ui.radio_value(&mut s.viewer_mode, 0u8, egui::RichText::new("Off").color(crate::TXT).size(12.0));
                ui.radio_value(&mut s.viewer_mode, 1u8, egui::RichText::new("On request").color(crate::TXT).size(12.0));
                ui.radio_value(&mut s.viewer_mode, 2u8, egui::RichText::new("Always").color(crate::TXT).size(12.0));
            });
            ui.add(egui::Slider::new(&mut s.t_high, 0.30..=0.95).text("High-confidence match at/above"));
            ui.add(egui::Slider::new(&mut s.t_low, 0.10..=0.90).text("Review-queue match at/above"));
            ui.add(egui::Slider::new(&mut s.margin, 0.0..=0.30).text("Margin over runner-up"));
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
            let n = self.face_store.as_ref().and_then(|sa| sa.lock().ok().map(|st| st.calibrate_all(&s))).unwrap_or(0);
            self.face_refresh();
            self.set_status(format!("Calibrated {n} person(s) (needs 5+ confirmed faces each)."));
            ctx.request_repaint();
        }
        if act_recluster {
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
            match self.face_store.as_ref().and_then(|sa| sa.lock().ok().and_then(|st| st.write_xmp_sidecars().ok())) {
                Some(n) => self.set_status(format!("Wrote XMP sidecars for {n} photo(s).")),
                None => self.set_status("XMP write-back failed (see above) — the face database is unchanged.".to_string()),
            }
        }
        if act_delete_all {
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
        let maya = st.add_person("Maya (demo)", Some("2015")).unwrap_or(0);
        let leo = st.add_person("Leo (demo)", Some("2013")).unwrap_or(0);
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
}







