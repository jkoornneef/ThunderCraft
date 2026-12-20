//! One shared search/filter for every interface: the window's
//! Search box, the headless CLI (`search` and the `list` filters)
//! and the MCP `thundercraft_search_images` tool.
//!
//! The same words mean the same thing everywhere. Plain words are
//! description/name words (plus the quality words `blurry`,
//! `blurry:8`, `subjectless`, `has-description` and the skin-tone
//! words — those stay with [`crate::descriptions::matches_query`]
//! because that is where they were born, and the face-database
//! tone test is applied by each caller). Structured words narrow
//! by date, place, size, dimensions, extension, GPS, people and
//! orientation:
//!
//! ```text
//! church                       plain word (name or description)
//! blurry:8  has-description    quality words (existing behaviour)
//! ext:jpg,png                  file extension(s)
//! taken:2020                   year (2020-01-01 .. 2020-12-31)
//! taken:2020-06-15             that day
//! taken:>=2020-01-01 taken:<2021  range with operators
//! taken:2020-01-01..2020-12-31    explicit range (".." spans)
//! modified:2024-03             that month (modified date)
//! before:2020-01-01 after:2020-01-01   taken-date bounds
//! min-width:1920  width:>=1920  max-height:1000
//! min-size:1MB    max-size:10MB  (B/KB/MB/GB, KB = 1024 here)
//! city:Toronto  province:Ontario  country:Canada  place:Toronto
//! has-gps  no-gps
//! near:43.65,-79.38  radius:10km   (radius alone also works)
//! person:Jane_Doe  (underscores become spaces; people:<name> too)
//! orientation:portrait|landscape|square
//! ```
//!
//! Structured parameters (the CLI flags and MCP tool fields) carry
//! the same conditions without word syntax: `taken_from` /
//! `taken_to`, `modified_from` / `modified_to`, `min_size` /
//! `max_size`, `min_width` ..., `city`, `country`, `lat` + `lon` +
//! `radius_km`, `min_lat` …, `people`, `blurry_min`, …
//! (see `filter_from_params` in automation.rs). Parameters win
//! over query words for the same condition.
//!
//! [`SearchRecord`] is the light, interface-neutral view of one
//! photo that the matcher tests: the window builds it from its
//! `Photo` rows, database search from `CachedPhoto` rows, and
//! folder search from the files on disk. Sorting and pagination
//! live here too so every interface orders and pages identically.

use chrono::{Datelike, Timelike};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// The light record every search source boils down to.
#[derive(Clone, Debug, Default)]
pub struct SearchRecord {
    pub path: PathBuf,
    pub name: String,
    pub ext: String,
    pub folder: String,
    pub description: String,
    pub blurry: Option<i64>,
    pub subjectless: Option<i64>,
    /// Seconds since the epoch; 0 = unknown.
    pub taken_secs: i64,
    pub modified_secs: i64,
    pub size_bytes: i64,
    pub width: i64,
    pub height: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub city: String,
    pub province: String,
    pub country: String,
    /// Confirmed face names for this photo (empty when the face
    /// database has none, or this caller did not ask it).
    pub people: Vec<String>,
}

impl SearchRecord {
    pub fn from_cached(e: &crate::cache_db::CachedPhoto, people: Vec<String>) -> Self {
        Self {
            path: PathBuf::from(&e.path),
            name: e.filename.clone(),
            ext: e.path.rsplit('.').next().unwrap_or("").to_lowercase(),
            folder: e.folder.clone(),
            description: e.description.clone(),
            blurry: e.blurry,
            subjectless: e.subjectless,
            taken_secs: e.taken_secs,
            modified_secs: e.modified_secs,
            size_bytes: e.file_size,
            width: e.width,
            height: e.height,
            lat: e.lat,
            lon: e.lon,
            city: e.city.clone(),
            province: e.province.clone(),
            country: e.country.clone(),
            people,
        }
    }

    fn taken_or_modified(&self) -> i64 {
        if self.taken_secs > 0 { self.taken_secs } else { self.modified_secs }
    }
}

/// Every condition a search can ask for, in one place. `None` /
/// empty always means "no condition on this".
#[derive(Clone, Debug, Default)]
pub struct SearchFilter {
    /// Plain words left after the structured words were pulled
    /// out (name/description words and the existing quality and
    /// skin-tone words — see [`crate::descriptions::matches_query`]).
    pub query: String,
    /// File extensions (lower-case, no dot); empty = any.
    pub extensions: Vec<String>,
    pub taken_from: Option<i64>,
    pub taken_to: Option<i64>,
    pub modified_from: Option<i64>,
    pub modified_to: Option<i64>,
    pub min_size: Option<i64>,
    pub max_size: Option<i64>,
    pub min_width: Option<i64>,
    pub max_width: Option<i64>,
    pub min_height: Option<i64>,
    pub max_height: Option<i64>,
    pub city: Option<String>,
    pub province: Option<String>,
    pub country: Option<String>,
    /// Any-of city/province/country text (`place:` / `location`).
    pub place: Option<String>,
    pub has_gps: Option<bool>,
    /// Radius search centre + radius in km.
    pub centre_lat: Option<f64>,
    pub centre_lon: Option<f64>,
    pub radius_km: Option<f64>,
    /// Bounding box (min_lat, min_lon, max_lat, max_lon).
    pub bbox: Option<(f64, f64, f64, f64)>,
    /// Confirmed person names; a photo matches when any of its
    /// confirmed people matches any of these (case-insensitive).
    pub people: Vec<String>,
    pub blurry_min: Option<i64>,
    pub subjectless_min: Option<i64>,
    pub has_description: Option<bool>,
    /// "portrait" / "landscape" / "square".
    pub orientation: Option<String>,
    /// Scope: only photos in (or, when `recursive`, under) this
    /// folder. Used by database search to scope a library-wide
    /// query to one branch.
    pub folder: Option<PathBuf>,
    pub recursive: bool,
    pub sort: String,
    pub descending: bool,
    pub limit: Option<usize>,
    pub offset: usize,
}

impl SearchFilter {
    /// True when anything at all would narrow the results.
    pub fn has_filters(&self) -> bool {
        !self.query.trim().is_empty()
            || !self.extensions.is_empty()
            || self.taken_from.is_some() || self.taken_to.is_some()
            || self.modified_from.is_some() || self.modified_to.is_some()
            || self.min_size.is_some() || self.max_size.is_some()
            || self.min_width.is_some() || self.max_width.is_some()
            || self.min_height.is_some() || self.max_height.is_some()
            || self.city.is_some() || self.province.is_some()
            || self.country.is_some() || self.place.is_some()
            || self.has_gps.is_some()
            || self.centre_lat.is_some() || self.bbox.is_some()
            || !self.people.is_empty()
            || self.blurry_min.is_some() || self.subjectless_min.is_some()
            || self.has_description.is_some() || self.orientation.is_some()
    }

    /// Parse the Search-box word syntax (see the module docs).
    /// Unrecognised words stay plain words, exactly as before.
    pub fn from_query(query: &str) -> SearchFilter {
        let mut f = SearchFilter { sort: "name".to_string(), ..Default::default() };
        let mut plain: Vec<String> = Vec::new();
        for raw in query.split_whitespace() {
            // The key is case-insensitive, but the value keeps its
            // case (`person:Jane_Doe` names a person, after all).
            let word = raw.to_lowercase();
            let (key_owned, value) = match raw.split_once(':') {
                Some((k, v)) => (k.to_lowercase(), v.to_string()),
                None => (word, String::new()),
            };
            match key_owned.as_str() {
                "ext" | "type" if !value.is_empty() => {
                    for e in value.split(',') {
                        let e = e.trim().trim_start_matches('.').to_string();
                        if !e.is_empty() && !f.extensions.contains(&e) { f.extensions.push(e); }
                    }
                }
                "taken" | "date-taken" | "shot" | "date_taken" if !value.is_empty() => {
                    apply_date_value(&mut f.taken_from, &mut f.taken_to, &value);
                }
                "modified" | "mod" | "edited" if !value.is_empty() => {
                    apply_date_value(&mut f.modified_from, &mut f.modified_to, &value);
                }
                "year" if !value.is_empty() => {
                    apply_date_value(&mut f.taken_from, &mut f.taken_to, &value);
                }
                "before" if !value.is_empty() => {
                    if let Some((_, end)) = parse_date_period(&value) { f.taken_to = Some(end); }
                    else { plain.push(raw.to_string()); }
                }
                "after" if !value.is_empty() => {
                    if let Some((start, _)) = parse_date_period(&value) { f.taken_from = Some(start); }
                    else { plain.push(raw.to_string()); }
                }
                "city" if !value.is_empty() => f.city = Some(undone_value(&value)),
                "province" | "state" if !value.is_empty() => f.province = Some(undone_value(&value)),
                "country" if !value.is_empty() => f.country = Some(undone_value(&value)),
                "place" | "location" if !value.is_empty() => f.place = Some(undone_value(&value)),
                "person" | "people" | "face" if !value.is_empty() => {
                    f.people.push(undone_value(&value));
                }
                "has-gps" | "gps" | "with-gps" => f.has_gps = Some(true),
                "no-gps" | "without-gps" => f.has_gps = Some(false),
                "no-description" | "undescribed" => f.has_description = Some(false),
                "near" | "centre" | "center" if !value.is_empty() => {
                    if let Some((la, lo)) = parse_lat_lon(&value) {
                        f.centre_lat = Some(la);
                        f.centre_lon = Some(lo);
                    } else { plain.push(raw.to_string()); }
                }
                "radius" | "within" if !value.is_empty() => {
                    if let Some(at) = value.find('@') {
                        if let Some((la, lo)) = parse_lat_lon(&value[at + 1..]) {
                            f.centre_lat = Some(la);
                            f.centre_lon = Some(lo);
                        }
                    }
                    match parse_distance_km(&value.split('@').next().unwrap_or(&value)) {
                        Some(km) => f.radius_km = Some(km),
                        None => plain.push(raw.to_string()),
                    }
                }
                "bbox" if !value.is_empty() => {
                    let parts: Vec<f64> = value.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                    if parts.len() == 4 {
                        f.bbox = Some((parts[0], parts[1], parts[2], parts[3]));
                    } else { plain.push(raw.to_string()); }
                }
                "orientation" if !value.is_empty() => {
                    let v = value.to_lowercase();
                    if matches!(v.as_str(), "portrait" | "landscape" | "square") {
                        f.orientation = Some(v);
                    } else { plain.push(raw.to_string()); }
                }
                "min-width" | "width-min" if !value.is_empty() => f.min_width = merge_range_min(f.min_width, &value, 1),
                "max-width" | "width-max" if !value.is_empty() => f.max_width = merge_range_max(f.max_width, &value, 1),
                "width" if !value.is_empty() => {
                    let (mn, mx) = parse_int_range(&value, 1);
                    f.min_width = mn.or(f.min_width);
                    f.max_width = mx.or(f.max_width);
                }
                "min-height" | "height-min" if !value.is_empty() => f.min_height = merge_range_min(f.min_height, &value, 1),
                "max-height" | "height-max" if !value.is_empty() => f.max_height = merge_range_max(f.max_height, &value, 1),
                "height" if !value.is_empty() => {
                    let (mn, mx) = parse_int_range(&value, 1);
                    f.min_height = mn.or(f.min_height);
                    f.max_height = mx.or(f.max_height);
                }
                "min-size" | "size-min" if !value.is_empty() => {
                    if let Some(v) = parse_size_range(&value).0 { f.min_size = Some(v); }
                }
                "max-size" | "size-max" if !value.is_empty() => {
                    if let Some(v) = parse_size_range(&value).1 { f.max_size = Some(v); }
                }
                "size" if !value.is_empty() => {
                    let (mn, mx) = parse_size_range(&value);
                    f.min_size = mn.or(f.min_size);
                    f.max_size = mx.or(f.max_size);
                }
                _ => plain.push(raw.to_string()),
            }
        }
        // Radius with no explicit radius word defaults to 10 km
        // when a centre was given by `near:` alone? No — a centre
        // without a radius means "has GPS at that centre" is not
        // a useful default, so leave it: centre with no radius
        // matches any GPS photo (documented in the guide).
        f.query = plain.join(" ");
        f
    }

    /// Does this record pass every condition?
    pub fn matches(&self, r: &SearchRecord) -> bool {
        // Folder scope (database search scoped to a branch).
        if let Some(folder) = &self.folder {
            let branch = crate::cache_db::path_key(folder);
            let here = crate::cache_db::norm_key(&r.folder);
            let ok = if self.recursive {
                crate::cache_db::is_same_or_under(&here, &branch)
            } else {
                here == branch
            };
            if !ok { return false; }
        }
        // Plain words (name/description words + the existing
        // blurry/subjectless/has-description/skin-tone words).
        if !self.query.trim().is_empty()
            && !crate::descriptions::matches_query(
                &r.name, &r.description, r.blurry, r.subjectless, &self.query)
        {
            return false;
        }
        if !self.extensions.is_empty() {
            let ext = r.ext.trim_start_matches('.').to_lowercase();
            if !self.extensions.iter().any(|e| e.trim_start_matches('.').eq_ignore_ascii_case(&ext)) {
                return false;
            }
        }
        if self.taken_from.is_some() || self.taken_to.is_some() {
            if r.taken_secs <= 0 { return false; }
            if let Some(v) = self.taken_from { if r.taken_secs < v { return false; } }
            if let Some(v) = self.taken_to { if r.taken_secs > v { return false; } }
        }
        if self.modified_from.is_some() || self.modified_to.is_some() {
            if r.modified_secs <= 0 { return false; }
            if let Some(v) = self.modified_from { if r.modified_secs < v { return false; } }
            if let Some(v) = self.modified_to { if r.modified_secs > v { return false; } }
        }
        if let Some(v) = self.min_size { if r.size_bytes < v { return false; } }
        if let Some(v) = self.max_size { if r.size_bytes > v { return false; } }
        if let Some(v) = self.min_width { if r.width < v { return false; } }
        if let Some(v) = self.max_width { if r.width > v { return false; } }
        if let Some(v) = self.min_height { if r.height < v { return false; } }
        if let Some(v) = self.max_height { if r.height > v { return false; } }
        if let Some(want) = &self.city {
            if !contains_ci(&r.city, want) { return false; }
        }
        if let Some(want) = &self.province {
            if !contains_ci(&r.province, want) { return false; }
        }
        if let Some(want) = &self.country {
            if !contains_ci(&r.country, want) { return false; }
        }
        if let Some(want) = &self.place {
            if !contains_ci(&r.city, want) && !contains_ci(&r.province, want) && !contains_ci(&r.country, want) {
                return false;
            }
        }
        if let Some(want) = self.has_gps {
            if (r.lat.is_some() && r.lon.is_some()) != want { return false; }
        }
        if let Some((min_lat, min_lon, max_lat, max_lon)) = self.bbox {
            match (r.lat, r.lon) {
                (Some(la), Some(lo)) => {
                    if la < min_lat.min(max_lat) || la > min_lat.max(max_lat)
                        || lo < min_lon.min(max_lon) || lo > min_lon.max(max_lon) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        if let (Some(cla), Some(clo), Some(radius)) = (self.centre_lat, self.centre_lon, self.radius_km) {
            match (r.lat, r.lon) {
                (Some(la), Some(lo)) => {
                    if distance_km(cla, clo, la, lo) > radius { return false; }
                }
                _ => return false,
            }
        }
        if !self.people.is_empty() {
            let hit = self.people.iter().any(|want| {
                let w = want.trim().to_lowercase();
                !w.is_empty() && r.people.iter().any(|p| p.trim().to_lowercase().contains(&w))
            });
            if !hit { return false; }
        }
        if let Some(min) = self.blurry_min {
            match r.blurry { Some(s) if s >= min => {}, _ => return false }
        }
        if let Some(min) = self.subjectless_min {
            match r.subjectless { Some(s) if s >= min => {}, _ => return false }
        }
        if let Some(want) = self.has_description {
            if r.description.trim().is_empty() == want && want { return false; }
            if !r.description.trim().is_empty() != want { return false; }
        }
        if let Some(o) = &self.orientation {
            let ok = match o.as_str() {
                "portrait" => r.height > r.width,
                "landscape" => r.width > r.height,
                "square" => r.width == r.height && r.width > 0,
                _ => true,
            };
            if !ok { return false; }
        }
        true
    }
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    let n = needle.trim().to_lowercase();
    !n.is_empty() && haystack.to_lowercase().contains(&n)
}

/// `person:Jane_Doe` — underscores stand in for spaces so a
/// person name fits one search word.
fn undone_value(v: &str) -> String {
    v.replace('_', " ")
}

fn merge_range_min(cur: Option<i64>, value: &str, scale: i64) -> Option<i64> {
    parse_int_range(value, scale).0.or(cur)
}
fn merge_range_max(cur: Option<i64>, value: &str, scale: i64) -> Option<i64> {
    parse_int_range(value, scale).1.or(cur)
}

/// Parse a byte size: `12345`, `1.5MB`, `200KB`, `10B`.
pub fn parse_size_bytes(text: &str) -> Option<i64> {
    let v = text.trim().to_lowercase().replace(' ', "");
    let v = v.trim_start_matches(['>', '<', '=', '+']);
    let num_end = v.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(v.len());
    if num_end == 0 { return None; }
    let n: f64 = v[..num_end].parse().ok()?;
    let scale = match &v[num_end..] {
        s if s.starts_with("gb") || s.starts_with("gib") => 1024.0 * 1024.0 * 1024.0,
        s if s.starts_with("mb") || s.starts_with("mib") => 1024.0 * 1024.0,
        s if s.starts_with("kb") || s.starts_with("kib") => 1024.0,
        s if s.is_empty() || s == "b" => 1.0,
        _ => return None,
    };
    Some((n * scale).round() as i64)
}

/// Parse an integer range: a plain value, `a..b`, or an operator
/// form (`>=5`, `>5`, `<=5`, `<5`, `=5`). `scale` multiplies plain
/// numbers (used for size suffixes); `..` sides may carry their
/// own suffix when they are sizes (handled by callers that pass
/// each side through here only for the first side — sizes use
/// [`parse_int_range`] with a pre-detected scale, which covers
/// the common `1MB..10MB` because both sides share the suffix
/// style only loosely; see `parse_size_range` for the exact one).
pub fn parse_int_range(value: &str, scale: i64) -> (Option<i64>, Option<i64>) {
    let v = value.trim();
    if let Some((a, b)) = v.split_once("..") {
        let parse_side = |s: &str| -> Option<i64> {
            let s = s.trim();
            if s.is_empty() { return None; }
            s.parse::<f64>().ok().map(|n| (n * scale as f64).round() as i64)
        };
        return (parse_side(a), parse_side(b));
    }
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = v.strip_prefix(op) {
            let n = rest.trim().parse::<f64>().ok().map(|n| (n * scale as f64).round() as i64);
            return match (op, n) {
                (">=", Some(n)) => (Some(n), None),
                (">", Some(n)) => (Some(n + scale.max(1)), None),
                ("<=", Some(n)) => (None, Some(n)),
                ("<", Some(n)) => (None, Some(n - scale.max(1))),
                ("=", Some(n)) => (Some(n), Some(n)),
                _ => (None, None),
            };
        }
    }
    match v.parse::<f64>() {
        Ok(n) => {
            let n = (n * scale as f64).round() as i64;
            (Some(n), Some(n))
        }
        Err(_) => (None, None),
    }
}

/// A size range where each side may carry its own suffix.
pub fn parse_size_range(value: &str) -> (Option<i64>, Option<i64>) {
    let v = value.trim();
    if let Some((a, b)) = v.split_once("..") {
        return (parse_size_bytes(a), parse_size_bytes(b));
    }
    if let Some(rest) = v.strip_prefix(">=") {
        return (parse_size_bytes(rest), None);
    }
    if let Some(rest) = v.strip_prefix('>') {
        return (parse_size_bytes(rest).map(|n| n + 1), None);
    }
    if let Some(rest) = v.strip_prefix("<=") {
        return (None, parse_size_bytes(rest));
    }
    if let Some(rest) = v.strip_prefix('<') {
        return (None, parse_size_bytes(rest).map(|n| n - 1));
    }
    if let Some(rest) = v.strip_prefix('=') {
        let n = parse_size_bytes(rest);
        return (n, n);
    }
    let n = parse_size_bytes(v);
    (n, n)
}

fn days_to_secs(date: chrono::NaiveDate) -> i64 {
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    date.signed_duration_since(epoch).num_days() * 86400
}

/// The (start, end) seconds a date word covers: a year covers the
/// whole year, a month the whole month, a day that day, a bare
/// number is a Unix timestamp instant. `None` when it does not
/// look like a date at all.
pub fn parse_date_period(text: &str) -> Option<(i64, i64)> {
    let v = text.trim().trim_matches('"').trim_matches('\'');
    if v.is_empty() { return None; }
    // Unix timestamp (but not a bare year).
    if v.len() >= 9 && v.chars().all(|c| c.is_ascii_digit() || c == '-') {
        if let Ok(n) = v.parse::<i64>() {
            // A negative or short number is not a timestamp here.
            if n > 100_000_000 { return Some((n, n)); }
        }
    }
    // Date-times.
    let clean = v.trim_end_matches('Z');
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M",
                "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(clean, fmt) {
            let secs = days_to_secs(dt.date()) + dt.time().num_seconds_from_midnight() as i64;
            return Some((secs, secs));
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(clean, "%Y-%m-%d") {
        let start = days_to_secs(d);
        return Some((start, start + 86399));
    }
    // Year-month ("2020-02"): chrono's %Y-%m parser wants a day,
    // so split it by hand.
    {
        let parts: Vec<&str> = clean.split('-').collect();
        if parts.len() == 2 {
            if let (Ok(y), Ok(m)) = (parts[0].parse::<i32>(), parts[1].parse::<u32>()) {
                if let Some(d) = chrono::NaiveDate::from_ymd_opt(y, m, 1) {
                    let start = days_to_secs(d);
                    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                    if let Some(next) = chrono::NaiveDate::from_ymd_opt(ny, nm, 1).map(days_to_secs) {
                        return Some((start, next - 1));
                    }
                }
            }
        }
    }
    if v.len() == 4 && v.chars().all(|c| c.is_ascii_digit()) {
        let year: i32 = v.parse().ok()?;
        let start_d = chrono::NaiveDate::from_ymd_opt(year, 1, 1)?;
        let end_d = chrono::NaiveDate::from_ymd_opt(year, 12, 31)?;
        return Some((days_to_secs(start_d), days_to_secs(end_d) + 86399));
    }
    None
}

fn apply_date_value(from: &mut Option<i64>, to: &mut Option<i64>, value: &str) {
    let v = value.trim();
    if let Some((a, b)) = v.split_once("..") {
        if !a.trim().is_empty() {
            if let Some((s, _)) = parse_date_period(a) { *from = Some(s); }
        }
        if !b.trim().is_empty() {
            if let Some((_, e)) = parse_date_period(b) { *to = Some(e); }
        }
        return;
    }
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = v.strip_prefix(op) {
            if let Some((s, e)) = parse_date_period(rest.trim()) {
                match op {
                    ">=" => *from = Some(s),
                    ">" => *from = Some(s + 1),
                    "<=" => *to = Some(e),
                    "<" => *to = Some(s - 1),
                    _ => { *from = Some(s); *to = Some(e); }
                }
            }
            return;
        }
    }
    if let Some((s, e)) = parse_date_period(v) {
        *from = Some(s);
        *to = Some(e);
    }
}

/// `43.65,-79.38` (spaces allowed).
pub fn parse_lat_lon(text: &str) -> Option<(f64, f64)> {
    let parts: Vec<&str> = text.split(',').collect();
    if parts.len() != 2 { return None; }
    let la: f64 = parts[0].trim().parse().ok()?;
    let lo: f64 = parts[1].trim().parse().ok()?;
    Some((la, lo))
}

/// `10`, `10km`, `10 km`, `5mi` (miles) → kilometres.
pub fn parse_distance_km(text: &str) -> Option<f64> {
    let v = text.trim().to_lowercase().replace(' ', "");
    let num_end = v.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(v.len());
    if num_end == 0 { return None; }
    let n: f64 = v[..num_end].parse().ok()?;
    let km = match &v[num_end..] {
        "" | "km" | "kilometer" | "kilometers" => n,
        "m" => n / 1000.0,
        "mi" | "mile" | "miles" => n * 1.609344,
        _ => return None,
    };
    Some(km)
}

/// Great-circle distance in kilometres.
pub fn distance_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6371.0088f64;
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dp = (lat2 - lat1).to_radians();
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * r * a.sqrt().asin().min(1.0)
}

/// The one ordering every interface shares. `sort` is the
/// automation/window vocabulary: name, size, type, date
/// (modified), taken, width, height, dimensions, location.
/// Unknown sorts fall back to name.
pub fn compare_records(a: &SearchRecord, b: &SearchRecord, sort: &str, desc: bool) -> Ordering {
    let ord = match sort {
        "size" | "filesize" | "file_size" => a.size_bytes.cmp(&b.size_bytes)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "type" | "ext" | "extension" => a.ext.cmp(&b.ext)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "date" | "modified" | "modified_date" => a.modified_secs.cmp(&b.modified_secs)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "taken" | "date_taken" | "date-taken" | "datetaken" =>
            a.taken_or_modified().cmp(&b.taken_or_modified())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "width" => a.width.cmp(&b.width)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "height" => a.height.cmp(&b.height)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "dimensions" | "megapixels" | "mp" | "area" =>
            (a.width.max(0) * a.height.max(0)).cmp(&(b.width.max(0) * b.height.max(0)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "location" | "place" | "gps" => a.country.to_lowercase().cmp(&b.country.to_lowercase())
            .then_with(|| a.province.to_lowercase().cmp(&b.province.to_lowercase()))
            .then_with(|| a.city.to_lowercase().cmp(&b.city.to_lowercase()))
            .then_with(|| a.lat.partial_cmp(&b.lat).unwrap_or(Ordering::Equal))
            .then_with(|| a.lon.partial_cmp(&b.lon).unwrap_or(Ordering::Equal))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    };
    if desc { ord.reverse() } else { ord }
}

pub fn sort_records(records: &mut Vec<SearchRecord>, sort: &str, desc: bool) {
    records.sort_by(|a, b| compare_records(a, b, sort, desc));
}

/// The sort words the interfaces accept (for tool schemas/help).
pub const SORT_KINDS: &[&str] = &[
    "name", "size", "type", "date", "taken", "width", "height", "dimensions", "location",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn rec() -> SearchRecord {
        SearchRecord {
            path: PathBuf::from("C:\\Photos\\IMG_0001.jpg"),
            name: "IMG_0001.jpg".to_string(),
            ext: "jpg".to_string(),
            folder: "C:\\Photos".to_string(),
            description: "**Blurry Photo**-9\n\nA church interior with pews.".to_string(),
            blurry: Some(9),
            subjectless: None,
            // 2020-06-15T12:00:00Z
            taken_secs: days_to_secs(chrono::NaiveDate::from_ymd_opt(2020, 6, 15).unwrap()) + 43200,
            // 2021-01-02T00:00:00Z
            modified_secs: days_to_secs(chrono::NaiveDate::from_ymd_opt(2021, 1, 2).unwrap()),
            size_bytes: 2 * 1024 * 1024,
            width: 4000,
            height: 3000,
            lat: Some(43.6532),
            lon: Some(-79.3832),
            city: "Toronto".to_string(),
            province: "Ontario".to_string(),
            country: "Canada".to_string(),
            people: vec!["Jane Doe".to_string()],
        }
    }

    #[test]
    fn query_words_parse_into_structured_filters() {
        let f = SearchFilter::from_query("church ext:jpg,png taken:2020 city:toronto person:Jane_Doe");
        assert_eq!(f.query, "church");
        assert_eq!(f.extensions, vec!["jpg", "png"]);
        assert!(f.taken_from.is_some() && f.taken_to.is_some());
        assert_eq!(f.city.as_deref(), Some("toronto"));
        assert_eq!(f.people, vec!["Jane Doe"]);
        assert!(f.has_filters());
    }

    #[test]
    fn every_filter_kind_matches_and_rejects() {
        let r = rec();
        let yes = |q: &str| SearchFilter::from_query(q).matches(&r);
        let no = |q: &str| !SearchFilter::from_query(q).matches(&r);
        // Plain + existing quality words still work through delegation.
        assert!(yes("church"));
        assert!(yes("blurry:8"));
        assert!(yes("has-description"));
        assert!(no("snowbirds"));
        assert!(no("blurry:10"));
        assert!(no("no-description"));
        // Extensions.
        assert!(yes("ext:jpg"));
        assert!(yes("ext:png,jpg"));
        assert!(no("ext:png"));
        // Dates.
        assert!(yes("taken:2020"));
        assert!(yes("taken:2020-06"));
        assert!(yes("taken:2020-06-15"));
        assert!(no("taken:2019"));
        assert!(yes("taken:>=2020-01-01"));
        assert!(no("taken:<2020-01-01"));
        assert!(yes("taken:2020-01-01..2020-12-31"));
        assert!(yes("modified:2021-01"));
        assert!(no("modified:2020"));
        assert!(yes("after:2019-01-01"));
        assert!(yes("before:2021-01-01"));
        assert!(no("before:2020-01-01"));
        // Sizes and dimensions.
        assert!(yes("min-width:1920"));
        assert!(no("min-width:5000"));
        assert!(yes("width:>=4000"));
        assert!(yes("max-height:3000"));
        assert!(yes("min-size:1MB"));
        assert!(no("max-size:1MB"));
        assert!(yes("size:1MB..3MB"));
        // Place and GPS.
        assert!(yes("city:toronto"));
        assert!(no("city:ottawa"));
        assert!(yes("country:canada"));
        assert!(yes("place:ontario"));
        assert!(yes("has-gps"));
        assert!(no("no-gps"));
        assert!(yes("near:43.65,-79.38 radius:10km"));
        assert!(no("near:45.42,-75.69 radius:10km")); // Ottawa is far away
        assert!(yes("within:50km@43.65,-79.38"));
        assert!(yes("bbox:43,-80,44,-79"));
        assert!(no("bbox:44,-80,45,-79"));
        // People and orientation.
        assert!(yes("person:jane_doe"));
        assert!(no("person:john_smith"));
        assert!(yes("orientation:landscape"));
        assert!(no("orientation:portrait"));
    }

    #[test]
    fn date_periods_cover_year_month_day() {
        let (s, e) = parse_date_period("2020").unwrap();
        assert_eq!(s, days_to_secs(chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap()));
        assert_eq!(e, days_to_secs(chrono::NaiveDate::from_ymd_opt(2020, 12, 31).unwrap()) + 86399);
        let (s, e) = parse_date_period("2020-02").unwrap();
        assert_eq!(e - s, 29 * 86400 - 1, "leap February");
        let (s, e) = parse_date_period("2021-06-15").unwrap();
        assert_eq!(e - s, 86399);
        assert!(parse_date_period("not-a-date").is_none());
        assert!(parse_date_period("1700000000").is_some());
    }

    #[test]
    fn sizes_and_distances_parse() {
        assert_eq!(parse_size_bytes("1024"), Some(1024));
        assert_eq!(parse_size_bytes("1MB"), Some(1024 * 1024));
        assert_eq!(parse_size_bytes("1.5KB"), Some(1536));
        assert_eq!(parse_size_range("1MB..3MB"), (Some(1024 * 1024), Some(3 * 1024 * 1024)));
        assert_eq!(parse_distance_km("10km"), Some(10.0));
        assert_eq!(parse_distance_km("10"), Some(10.0));
        assert!((parse_distance_km("1mi").unwrap() - 1.609344).abs() < 1e-9);
        assert!(parse_distance_km("far").is_none());
    }

    #[test]
    fn haversine_knows_toronto_ottawa_distance() {
        let d = distance_km(43.6532, -79.3832, 45.4215, -75.6972);
        assert!(d > 300.0 && d < 400.0, "Toronto–Ottawa ≈ 350 km, got {d}");
        assert_eq!(distance_km(43.65, -79.38, 43.65, -79.38), 0.0);
    }

    #[test]
    fn sorting_covers_location_and_size() {
        let mut a = rec();
        let mut b = rec();
        b.name = "AAA.jpg".to_string();
        b.city = "Ottawa".to_string();
        b.size_bytes = 10;
        let mut v = vec![a.clone(), b.clone()];
        sort_records(&mut v, "size", false);
        assert_eq!(v[0].name, "AAA.jpg");
        sort_records(&mut v, "location", false);
        assert_eq!(v[0].city, "Ottawa", "Ottawa before Toronto alphabetically in one country/province? province differs so name order decides nothing — check both orders are deterministic");
        let _ = (&mut a, &mut b);
    }

    #[test]
    fn structured_filter_fields_match() {
        let r = rec();
        let f = SearchFilter {
            taken_from: parse_date_period("2020").map(|p| p.0),
            taken_to: parse_date_period("2020").map(|p| p.1),
            people: vec!["jane".to_string()],
            blurry_min: Some(8),
            has_description: Some(true),
            ..Default::default()
        };
        assert!(f.matches(&r));
        let f2 = SearchFilter { people: vec!["Bob".to_string()], ..Default::default() };
        assert!(!f2.matches(&r), "unknown person never matches");
    }
}
