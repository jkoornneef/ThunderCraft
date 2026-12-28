//! ArtCraft-style automation for ThunderCraft: the same photo operations
//! are reachable from the window, from a headless CLI
//! (`thundercraft --cli <command> …`, or a binary named
//! `thundercraft-cli`), from `run` / `batch` action lists, and from an
//! MCP server (`thundercraft --cli mcp`, stdio by default, optional
//! loopback Streamable-HTTP transport with `/mcp` and `/health`).
//! The GUI can also be launched with `--control` to serve the same
//! tools over a loopback JSON channel that can report the window's
//! live state (folder, selection, basket).
//!
//! Safety, following the ArtCraft guides: transforms write new files
//! by default (never silently overwrite originals), `delete` needs an
//! explicit confirmation, HTTP binds to loopback unless remote serving
//! is explicitly allowed with a bearer token, and all server logging
//! goes to stderr so stdout stays a clean protocol channel.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

static PHOTO_PLAN_REGISTRY: std::sync::OnceLock<Mutex<HashMap<String, Json>>> =
    std::sync::OnceLock::new();

fn photo_plan_registry() -> &'static Mutex<HashMap<String, Json>> {
    PHOTO_PLAN_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub const HELP_TEXT: &str = "\
ThunderCraft — photo viewer and manager

Usage:
  thundercraft [folder-or-image]            Open the window (a file path opens
                                            that image; a folder opens its view)
  thundercraft --cli <command> [options]    Headless commands (same without --cli)
  thundercraft-cli <command> [options]      Same, when the binary is named *-cli
  thundercraft --cli mcp                    Start the MCP server on stdio
  thundercraft --control [--control-port N] Open the window + loopback JSON control

Commands:
  search [--source database|folder] [--folder DIR] [--db FILE]
              [--query WORDS] [--ext jpg,png]
              [--taken-from DATE] [--taken-to DATE]
              [--modified-from DATE] [--modified-to DATE]
              [--min-size N|--size 1MB..3MB] [--max-size N]
              [--min-width PX] [--max-width PX] [--min-height PX] [--max-height PX]
              [--city NAME] [--province NAME] [--country NAME] [--place NAME]
              [--lat N --lon N --radius-km N | --min-lat N --max-lat N --min-lon N --max-lon N]
              [--has-gps|--no-gps] [--people NAME] [--blurry-min N] [--subjectless-min N]
              [--has-description|--no-description] [--orientation portrait|landscape|square]
              [--sort name|size|type|date|taken|width|height|dimensions|location]
              [--desc] [--recursive] [--limit N] [--offset N] [--json]
              Search photos (see 'Search filters' below). The default
              source is ThunderCraft's indexed database, so no
              folder is needed and nothing is re-read from disk;
              --source folder walks --folder on disk instead.
              A bare folder positional scopes a database search
              to that branch.
  list <folder> [--sort name|size|type|date|taken|height|width|dimensions|location]
              [--desc] [--recursive] [--all] [--json] [search filters as above]
              List the images (and folders) in a folder. With any
              search filter it narrows the listing the same way
              `search` does; with none it is the plain listing.
  info <file-or-folder>... [--json]
              Sizes, dimensions, dates, GPS, place names,
              description and confirmed people where the file has them.

Search filters (shared by the window's Search box, `list`,
`search`, the MCP search tool and the window's --control channel):
  Plain words match file names and descriptions; every word must
  match. Quality words: blurry, blurry:8, subjectless:8,
  has-description. Skin-tone word: deep-skin (a brown-or-deep
  measured face tone). Structured words:
    ext:jpg,png            extension(s)
    taken:2020             whole year (2020-01-01..2020-12-31)
    taken:2020-06-15       that day; taken:2020-06 that month
    taken:>=2020-01-01     operators >= > <= < = work too
    taken:2020-01-01..2020-12-31   explicit range
    modified:2024-03       modified (edited) date, same forms
    before:DATE after:DATE taken-date bounds
    min-width:1920 width:>=1920 max-height:1000
    min-size:1MB max-size:10MB size:1MB..3MB   (KB = 1024 bytes)
    city:Toronto province:Ontario country:Canada place:Toronto
    has-gps no-gps
    near:43.65,-79.38 radius:10km   (or within:10km@43.65,-79.38)
    person:Jane_Doe        confirmed face name (_ = space)
    orientation:portrait|landscape|square
  Dates also accept YYYY-MM-DDTHH:MM:SS and Unix timestamps.
  Structured parameters (--taken-from, --min-width, --city,
  --people, ...) mean the same thing and win over the words.
  Results page with --limit/--offset; 'total' counts all matches.
  rotate <files...> --degrees 90|180|270 [--out-dir DIR | --out FILE | --in-place]
  flip <files...> --axis horizontal|vertical   (mirror = flip horizontal)
  resize <files...> (--width PX | --height PX | --percent N) [as above]
  smart-resize <files-or-folder...> [--target-mb N | --target-size 1.3MB]
               [--tolerance N] [--quality N] [--max-passes N]
               [--keep-original] [--recursive] [--out-dir DIR] [--dry-run]
               Smart shrink: re-encode each JPEG at quality 85, then
               90% shrink steps (80% first when far over target)
               until it fits the target (+tolerance); flag for
               review when the re-encode would grow the file or
               max-passes (default 4) steps are not enough. Replaces
               the originals in place by default (--keep-original
               renames each to *-original.*; --out-dir DIR writes
               the shrunk copies there instead). --dry-run
               prints the table (filename, original/new size,
               original/new dimensions, action) and writes nothing.
  crop <files...> (--x PX --y PX --width PX --height PX
              | --rect x,y,width,height
              | --left F --top F --right F --bottom F   (fractions 0..1)
              | --ratio 16:9 [--width PX | --height PX]) [as above]
              Pixel boxes are clamped inside the photo; --ratio crops
              the largest centred box of that shape (16:9, 3:2, square,
              original, a number for width/height, …).
  straighten <files...> (--angle DEG | --line-angle DEG [--mode horizontal|vertical|auto]
              | --p1 x,y --p2 x,y [--mode ...] | --line x1,y1,x2,y2) [--no-crop] [as above]
              --angle is the turn applied, clockwise positive (the big
              view's Angle). --line-angle/--p1/--p2/--line describe the
              horizon (or vertical edge) line, fractions 0..1 for points.
              Empty corners are cropped away by default; --no-crop keeps
              the whole turned photo with white corners instead.
  convert <files...> --format png|jpg|bmp|gif|webp|tiff [as above]
              Transforms write NEW files by default (…_rotated.jpg etc.);
              --in-place replaces the originals, --out-dir chooses the
              folder, --dry-run only reports what would happen.
  rename <files...> (--template 'Photo_###' | --prefix TEXT) [--start N] [--dry-run]
              Template: * = original name, each run of # pads the counter,
              {n} {n:03} {name} {ext} {YYYY} {MM} {DD} {Width} {Height} also work.
  copy <files...> --to DIR [--overwrite]     Copy files into a folder.
  move <files...> --to DIR [--overwrite]     Move files into a folder.
  duplicate <files...> [--out-dir DIR]       Make “…_copy” duplicates.
  delete <files...> --yes                    Delete files (refuses without --yes).
  sync-photos --left DIR --right DIR [--mode review|mirror] [--dry-run] [--json]
              Preview photo sync. Review mode is read-only; mirror mode
              prepares a destructive plan but still requires --yes to apply.
  find-duplicates --folder DIR [--recursive] [--json]
              Find exact-byte duplicate photos. Backup copies and protected
              folders are not removal candidates.
  apply-photo-plan --plan-id ID [--yes] [--json]
              Apply a previously reviewed plan. Requires --yes.
  run <file> --cmd rotate --params '{\"degrees\":90}' [--cmd flip …] --out FILE
              Apply a chain of transforms to one file, writing --out.
  batch --actions actions.json --in DIR --out DIR
              Apply an action list to every image in a folder.
              actions.json is a list like
              [{\"cmd\":\"rotate\",\"degrees\":90},{\"cmd\":\"resize\",\"width\":1200}]
              or {\"cmd\":\"rotate\",\"params\":{\"degrees\":90}} entries.
  tools [--json]                             List the automation tools.
  status [--json]                            Version and transport summary.
  mcp [--transport stdio|http] [--bind 127.0.0.1:8787] [--allow-remote]
              Serve MCP. HTTP needs THUNDERCRAFT_MCP_BEARER_TOKEN when
              --allow-remote is used; loopback HTTP needs no token.
  version | --version                        Print the version.
  help                                       This text.

Every command accepts --json for machine-readable output.
Examples:
  thundercraft --cli list \"C:\\Photos\\Camera Roll\" --json
  thundercraft --cli search --query church --taken-from 2024 --json
  thundercraft --cli search --source folder --folder \"C:\\Photos\" --min-width 1920 --has-gps --json
  thundercraft --cli search --lat 43.65 --lon -79.38 --radius-km 10 --limit 50 --json
  thundercraft --cli rotate a.jpg b.jpg --degrees 90 --out-dir .\\fixed
  thundercraft --cli crop a.jpg --left 0.1 --top 0.1 --right 0.9 --bottom 0.9 --out-dir .\\cropped
  thundercraft --cli straighten a.jpg --angle -4 --out-dir .\\level
  thundercraft --cli batch --actions grade.json --in .\\raw --out .\\graded
  thundercraft --cli mcp
";

// ---------------------------------------------------------------------
// Minimal JSON (no new crate: builds stay offline and deterministic)
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Default for Json {
    fn default() -> Self { Json::Null }
}

pub fn jstr(s: impl Into<String>) -> Json { Json::Str(s.into()) }
pub fn jnum(v: f64) -> Json { Json::Num(v) }
pub fn jobj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
#[allow(dead_code)]
pub fn jarr_str(items: &[String]) -> Json {
    Json::Arr(items.iter().map(|s| jstr(s.clone())).collect())
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn set(&mut self, key: &str, value: Json) {
        if let Json::Obj(pairs) = self {
            if let Some(slot) = pairs.iter_mut().find(|(k, _)| k == key) {
                slot.1 = value;
                return;
            }
            pairs.push((key.to_string(), value));
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self { Json::Str(s) => Some(s), _ => None }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            Json::Str(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> { self.as_f64().map(|n| n as i64) }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            Json::Str(s) if s.eq_ignore_ascii_case("true") => Some(true),
            Json::Str(s) if s.eq_ignore_ascii_case("false") => Some(false),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&Vec<Json>> {
        match self { Json::Arr(a) => Some(a), _ => None }
    }
    pub fn is_null(&self) -> bool { matches!(self, Json::Null) }

    pub fn to_compact(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, false, 0);
        out
    }
    pub fn to_pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, true, 0);
        out
    }
    fn write(&self, out: &mut String, pretty: bool, depth: usize) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.is_finite() && (*n - n.round()).abs() < 1e-9 && n.abs() < 9.0e15 {
                    out.push_str(&(*n as i64).to_string());
                } else if n.is_finite() {
                    out.push_str(&format!("{n}"));
                } else {
                    out.push_str("null");
                }
            }
            Json::Str(s) => write_json_string(out, s),
            Json::Arr(items) => {
                if items.is_empty() { out.push_str("[]"); return; }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    if pretty { out.push('\n'); out.push_str(&"  ".repeat(depth + 1)); }
                    item.write(out, pretty, depth + 1);
                }
                if pretty { out.push('\n'); out.push_str(&"  ".repeat(depth)); }
                out.push(']');
            }
            Json::Obj(pairs) => {
                if pairs.is_empty() { out.push_str("{}"); return; }
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    if pretty { out.push('\n'); out.push_str(&"  ".repeat(depth + 1)); }
                    write_json_string(out, k);
                    out.push(':');
                    if pretty { out.push(' '); }
                    v.write(out, pretty, depth + 1);
                }
                if pretty { out.push('\n'); out.push_str(&"  ".repeat(depth)); }
                out.push('}');
            }
        }
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser { chars: Vec<char>, pos: usize }

impl JsonParser {
    fn peek(&self) -> Option<char> { self.chars.get(self.pos).copied() }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() { self.pos += 1; }
        c
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) { self.pos += 1; }
    }
    fn expect(&mut self, want: char) -> Result<(), String> {
        self.skip_ws();
        if self.bump() == Some(want) { Ok(()) } else { Err(format!("expected '{want}' at position {}", self.pos)) }
    }
    fn value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            Some('{') => {
                self.bump();
                let mut pairs = Vec::new();
                self.skip_ws();
                if self.peek() == Some('}') { self.bump(); return Ok(Json::Obj(pairs)); }
                loop {
                    self.skip_ws();
                    let key = match self.value()? {
                        Json::Str(s) => s,
                        _ => return Err("object key must be a string".to_string()),
                    };
                    self.expect(':')?;
                    let val = self.value()?;
                    pairs.push((key, val));
                    self.skip_ws();
                    match self.bump() {
                        Some(',') => continue,
                        Some('}') => break,
                        other => return Err(format!("expected ',' or '}}', found {other:?}")),
                    }
                }
                Ok(Json::Obj(pairs))
            }
            Some('[') => {
                self.bump();
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(']') { self.bump(); return Ok(Json::Arr(items)); }
                loop {
                    items.push(self.value()?);
                    self.skip_ws();
                    match self.bump() {
                        Some(',') => continue,
                        Some(']') => break,
                        other => return Err(format!("expected ',' or ']', found {other:?}")),
                    }
                }
                Ok(Json::Arr(items))
            }
            Some('"') => Ok(Json::Str(self.string()?)),
            Some('t') => { self.literal("true")?; Ok(Json::Bool(true)) }
            Some('f') => { self.literal("false")?; Ok(Json::Bool(false)) }
            Some('n') => { self.literal("null")?; Ok(Json::Null) }
            Some(c) if c == '-' || c.is_ascii_digit() => {
                let start = self.pos;
                while matches!(self.peek(), Some(c) if c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')) {
                    self.pos += 1;
                }
                let text: String = self.chars[start..self.pos].iter().collect();
                text.parse::<f64>().map(Json::Num).map_err(|_| format!("bad number '{text}'"))
            }
            other => Err(format!("unexpected character {other:?} at position {}", self.pos)),
        }
    }
    fn literal(&mut self, word: &str) -> Result<(), String> {
        for want in word.chars() {
            if self.bump() != Some(want) { return Err(format!("expected '{word}'")); }
        }
        Ok(())
    }
    fn string(&mut self) -> Result<String, String> {
        self.expect('"')?;
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err("unterminated string".to_string()),
                Some('"') => break,
                Some('\\') => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('b') => out.push('\u{08}'),
                    Some('f') => out.push('\u{0c}'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('u') => {
                        let hi = self.hex4()?;
                        if (0xD800..0xDC00).contains(&(hi as u32)) {
                            // High surrogate: expect a low-surrogate escape next.
                            if self.bump() == Some('\\') && self.bump() == Some('u') {
                                let lo = self.hex4()?;
                                let n = 0x10000 + (((hi as u32 - 0xD800) << 10) | (lo as u32).saturating_sub(0xDC00));
                                out.push(char::from_u32(n).unwrap_or('\u{fffd}'));
                            } else {
                                out.push('\u{fffd}');
                            }
                        } else {
                            out.push(char::from_u32(hi as u32).unwrap_or('\u{fffd}'));
                        }
                    }
                    other => return Err(format!("bad escape {other:?}")),
                },
                Some(c) => out.push(c),
            }
        }
        Ok(out)
    }
    fn hex4(&mut self) -> Result<u16, String> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let c = self.bump().ok_or("short \\u escape")?;
            let d = c.to_digit(16).ok_or("bad hex digit in \\u escape")? as u16;
            v = v * 16 + d;
        }
        Ok(v)
    }
}

pub fn parse_json(text: &str) -> Result<Json, String> {
    let mut p = JsonParser { chars: text.chars().collect(), pos: 0 };
    let v = p.value()?;
    p.skip_ws();
    if p.pos != p.chars.len() { return Err(format!("trailing characters at position {}", p.pos)); }
    Ok(v)
}

// ---------------------------------------------------------------------
// Core photo operations (shared by GUI-adjacent CLI, batch and MCP)
// ---------------------------------------------------------------------

fn fmt_instant(secs: u64) -> Json {
    match chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0) {
        Some(dt) => jstr(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        None => Json::Null,
    }
}

fn image_dims(path: &Path) -> (u32, u32) {
    crate::thumbnails::image_dimensions(path).unwrap_or((0, 0))
}

/// One file or folder described for `info` / `list` output.
pub fn info_for(path: &Path) -> Json {
    let meta = fs::metadata(path).ok();
    let modified = meta.as_ref().and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let is_dir = path.is_dir();
    let name = path.file_name().map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let (width, height, taken, gps, exif_meta, orientation) = if is_dir {
        (0, 0, None, None, std::collections::HashMap::new(), 0)
    } else {
        let (w, h) = image_dims(path);
        let ex = crate::read_exif_metadata(path);
        let mut meta = ex.meta.clone();
        for (k, v) in crate::read_iptc_map(path) { meta.entry(k).or_insert(v); }
        let orientation = ex.orientation;
        (w, h, ex.taken, ex.gps, meta, orientation)
    };
    let mut pairs = vec![
        ("path", jstr(path.display().to_string())),
        ("name", jstr(name)),
        ("type", jstr(if is_dir { "folder" } else if crate::is_image(path) { "image" } else { "file" })),
        ("extension", jstr(ext)),
        ("size_bytes", jnum(meta.as_ref().map(|m| m.len()).unwrap_or(0) as f64)),
        ("width", jnum(width as f64)),
        ("height", jnum(height as f64)),
        ("modified", modified.map(fmt_instant).unwrap_or(Json::Null)),
        ("taken", taken.map(fmt_instant).unwrap_or(Json::Null)),
        ("gps", match gps {
            Some((lat, lon)) => jobj(vec![("lat", jnum(lat)), ("lon", jnum(lon))]),
            None => Json::Null,
        }),
    ];
    if is_dir {
        // Description sidecars belong to their photo, not to the
        // folder's item count.
        let mut count = 0u64;
        let mut images = 0u64;
        if let Ok(rd) = fs::read_dir(path) {
            let paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            let stems: std::collections::HashSet<String> = paths
                .iter()
                .filter(|p| crate::is_image(p))
                .map(|p| crate::descriptions::sidecar_stem_key(p))
                .collect();
            for p in &paths {
                if crate::descriptions::is_description_of(p, &stems) { continue; }
                count += 1;
                if crate::is_image(p) { images += 1; }
            }
        }
        pairs.push(("entries", jnum(count as f64)));
        pairs.push(("images", jnum(images as f64)));
    } else if crate::is_image(path) {
        // Place names from the file's own EXIF/IPTC metadata only
        // (the cache's rule — never invented from GPS), plus the
        // camera basics search can filter on.
        let meta_first = |keys: &[&str]| -> String {
            keys.iter().filter_map(|k| exif_meta.get(*k)).find(|v| !v.trim().is_empty()).cloned().unwrap_or_default()
        };
        pairs.push(("city", jstr(meta_first(&["iptc:city", "exif:city"]))));
        pairs.push(("province", jstr(meta_first(&["iptc:state/province", "iptc:province", "exif:state/province", "exif:province"]))));
        pairs.push(("country", jstr(meta_first(&["iptc:country", "exif:country"]))));
        pairs.push(("iso", meta_first(&["exif:iso"]).parse::<f64>().map(jnum).unwrap_or(Json::Null)));
        pairs.push(("orientation", jnum(orientation as f64)));
        // Bulk-Photo-Descriptor sidecar: its full text, the
        // blurry/subjectless scores from its leading tags, and
        // which file it came from (nulls when there is none).
        match crate::descriptions::read_sidecar(path) {
            Some(s) => {
                pairs.push(("description", jstr(s.text.clone())));
                pairs.push(("description_clean", jstr(s.clean_text())));
                pairs.push(("description_file", jstr(s.path.display().to_string())));
                pairs.push(("blurry", s.blurry.map(|n| jnum(n as f64)).unwrap_or(Json::Null)));
                pairs.push(("subjectless", s.subjectless.map(|n| jnum(n as f64)).unwrap_or(Json::Null)));
            }
            None => {
                pairs.push(("description", Json::Null));
                pairs.push(("description_clean", Json::Null));
                pairs.push(("description_file", Json::Null));
                pairs.push(("blurry", Json::Null));
                pairs.push(("subjectless", Json::Null));
            }
        }
        // Confirmed face names (faces.rs): the read interface the
        // bulk photo description tooling can use instead of
        // duplicating names. Empty when face recognition is off
        // or nobody in this photo has been named.
        match crate::faces::FaceStore::open_at(crate::faces::FaceStore::default_path()) {
            Ok(store) => {
                let mut names: Vec<String> = Vec::new();
                for f in store.faces_for_image_path(path) {
                    if f.status == "confirmed" {
                        if let Some(pid) = f.person_id {
                            if let Some(p) = store.person(pid) {
                                if !names.contains(&p.name) { names.push(p.name); }
                            }
                        }
                    }
                }
                pairs.push(("people", Json::Arr(names.into_iter().map(jstr).collect())));
            }
            Err(_) => pairs.push(("people", Json::Null)),
        }
    }
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// Confirmed people per photo path, from the face database
/// (empty map when it cannot be opened). Opened once per search
/// instead of once per photo.
fn face_people_map(faces_db: Option<&Path>) -> HashMap<PathBuf, Vec<String>> {
    let path = faces_db.map(|p| p.to_path_buf())
        .unwrap_or_else(|| crate::faces::FaceStore::default_path());
    match crate::faces::FaceStore::open_at(path) {
        Ok(store) => store.photo_people().into_iter()
            .map(|(p, joined)| (p, joined.split(", ").filter(|s| !s.is_empty()).map(|s| s.to_string()).collect()))
            .collect(),
        Err(_) => HashMap::new(),
    }
}

/// The stored faces database path for a search, if the caller
/// named one (`faces_db`), else the default.
fn faces_db_path(params: &Json) -> Option<PathBuf> {
    param_str(params, "faces_db").or_else(|| param_str(params, "faces-db")).map(PathBuf::from)
}

/// One on-disk file as a [`crate::search::SearchRecord`] (folder
/// search and filtered `list`): dimensions/date/GPS read from the
/// file's EXIF, description + quality scores from its sidecar or
/// embedded text, place names from its EXIF/IPTC metadata.
fn record_for_path(path: &Path, people: &[String]) -> crate::search::SearchRecord {
    let meta = fs::metadata(path).ok();
    let (mut width, mut height, mut taken, mut gps) = (0i64, 0i64, 0i64, None);
    let mut exif_meta: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if path.is_file() {
        let (w, h) = image_dims(path);
        width = w as i64;
        height = h as i64;
        let ex = crate::read_exif_metadata(path);
        taken = ex.taken.unwrap_or(0) as i64;
        gps = ex.gps;
        exif_meta = ex.meta.clone();
        for (k, v) in crate::read_iptc_map(path) { exif_meta.entry(k).or_insert(v); }
    }
    let (description, blurry, subjectless) = match crate::descriptions::read_sidecar(path) {
        Some(s) => (s.text.clone(), s.blurry, s.subjectless),
        None => {
            let embedded = ["iptc:description", "exif:image description", "exif:user comment"]
                .iter().filter_map(|k| exif_meta.get(*k)).find(|v| !v.trim().is_empty())
                .cloned().unwrap_or_default();
            let parsed = crate::descriptions::parse_description(&embedded);
            (embedded, parsed.blurry, parsed.subjectless)
        }
    };
    let meta_first = |keys: &[&str]| -> String {
        keys.iter().filter_map(|k| exif_meta.get(*k)).find(|v| !v.trim().is_empty()).cloned().unwrap_or_default()
    };
    crate::search::SearchRecord {
        path: path.to_path_buf(),
        name: path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        ext: path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default(),
        folder: path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
        description,
        blurry,
        subjectless,
        taken_secs: taken,
        modified_secs: meta.as_ref().and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0),
        size_bytes: meta.as_ref().map(|m| m.len() as i64).unwrap_or(0),
        width,
        height,
        lat: gps.map(|g| g.0),
        lon: gps.map(|g| g.1),
        city: meta_first(&["iptc:city", "exif:city"]),
        province: meta_first(&["iptc:state/province", "iptc:province", "exif:state/province", "exif:province"]),
        country: meta_first(&["iptc:country", "exif:country"]),
        people: people.to_vec(),
    }
}

/// One database row as an `info`-shaped JSON object — the values
/// ThunderCraft stored when it last indexed the photo, answered
/// from the database alone (no file is opened), which is what
/// lets CoraCortex query through the CLI instead of keeping its
/// own copy of all of this.
fn cached_info_json(e: &crate::cache_db::CachedPhoto, people: &[String]) -> Json {
    let instant = |secs: i64| -> Json {
        if secs > 0 { fmt_instant(secs as u64) } else { Json::Null }
    };
    let parsed = crate::descriptions::parse_description(&e.description);
    jobj(vec![
        ("path", jstr(e.path.clone())),
        ("name", jstr(if e.filename.is_empty() {
            Path::new(&e.path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
        } else { e.filename.clone() })),
        ("type", jstr("image")),
        ("extension", jstr(e.path.rsplit('.').next().unwrap_or("").to_lowercase())),
        ("folder", jstr(e.folder.clone())),
        ("size_bytes", jnum(e.file_size as f64)),
        ("width", jnum(e.width as f64)),
        ("height", jnum(e.height as f64)),
        ("modified", instant(e.modified_secs)),
        ("taken", instant(e.taken_secs)),
        ("gps", match (e.lat, e.lon) {
            (Some(lat), Some(lon)) => jobj(vec![("lat", jnum(lat)), ("lon", jnum(lon))]),
            _ => Json::Null,
        }),
        ("lat", e.lat.map(jnum).unwrap_or(Json::Null)),
        ("lon", e.lon.map(jnum).unwrap_or(Json::Null)),
        ("city", jstr(e.city.clone())),
        ("province", jstr(e.province.clone())),
        ("country", jstr(e.country.clone())),
        ("iso", e.iso.map(|n| jnum(n as f64)).unwrap_or(Json::Null)),
        ("orientation", jnum(e.orientation as f64)),
        ("description", if e.description.trim().is_empty() { Json::Null } else { jstr(e.description.clone()) }),
        ("description_clean", if parsed.body.trim().is_empty() { Json::Null } else { jstr(parsed.body.clone()) }),
        ("description_file", if e.description_path.is_empty() { Json::Null } else { jstr(e.description_path.clone()) }),
        ("blurry", e.blurry.map(|n| jnum(n as f64)).unwrap_or(Json::Null)),
        ("subjectless", e.subjectless.map(|n| jnum(n as f64)).unwrap_or(Json::Null)),
        ("people", Json::Arr(people.iter().map(|s| jstr(s.clone())).collect())),
        ("in_database", Json::Bool(true)),
    ])
}

/// Parameter map with lower-cased, underscore keys, so CLI flags
/// (`--min-width`), MCP fields (`min_width`) and plain words all
/// land on the same names.
fn norm_param_map(params: &Json) -> HashMap<String, Json> {
    let mut out = HashMap::new();
    if let Json::Obj(pairs) = params {
        for (k, v) in pairs {
            out.insert(k.to_lowercase().replace('-', "_"), v.clone());
        }
    }
    out
}

fn np_get<'a>(m: &'a HashMap<String, Json>, aliases: &[&str]) -> Option<&'a Json> {
    aliases.iter().find_map(|a| m.get(*a))
}

fn np_f64(m: &HashMap<String, Json>, aliases: &[&str], label: &str) -> Result<Option<f64>, String> {
    match np_get(m, aliases) {
        None => Ok(None),
        Some(Json::Num(n)) => Ok(Some(*n)),
        Some(Json::Str(s)) => s.trim().parse::<f64>().ok().map(Some)
            .ok_or_else(|| format!("\"{}\" must be a number, got '{s}'", label)),
        Some(other) => Err(format!("\"{}\" must be a number, got {}", label, other.to_compact())),
    }
}

fn np_i64(m: &HashMap<String, Json>, aliases: &[&str], label: &str) -> Result<Option<i64>, String> {
    np_f64(m, aliases, label).map(|v| v.map(|n| n.round() as i64))
}

fn np_size(m: &HashMap<String, Json>, aliases: &[&str], label: &str) -> Result<Option<i64>, String> {
    match np_get(m, aliases) {
        None => Ok(None),
        Some(Json::Num(n)) => Ok(Some(n.round() as i64)),
        Some(Json::Str(s)) => crate::search::parse_size_bytes(s).map(Some)
            .ok_or_else(|| format!("\"{}\" must be a size like 1048576 or 1MB, got '{s}'", label)),
        Some(other) => Err(format!("\"{}\" must be a size, got {}", label, other.to_compact())),
    }
}

fn np_date(m: &HashMap<String, Json>, aliases: &[&str], label: &str, end: bool) -> Result<Option<i64>, String> {
    match np_get(m, aliases) {
        None => Ok(None),
        Some(Json::Num(n)) => Ok(Some(n.round() as i64)),
        Some(Json::Str(s)) => match crate::search::parse_date_period(s) {
            Some((start, stop)) => Ok(Some(if end { stop } else { start })),
            None => Err(format!("\"{}\" must be a date (YYYY, YYYY-MM, YYYY-MM-DD or a timestamp), got '{s}'", label)),
        },
        Some(other) => Err(format!("\"{}\" must be a date, got {}", label, other.to_compact())),
    }
}

fn np_bool(m: &HashMap<String, Json>, aliases: &[&str]) -> Option<bool> {
    np_get(m, aliases).and_then(|v| v.as_bool())
}

fn np_strings(m: &HashMap<String, Json>, aliases: &[&str]) -> Vec<String> {
    match np_get(m, aliases) {
        Some(Json::Arr(items)) => items.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect(),
        Some(Json::Str(s)) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        _ => Vec::new(),
    }
}

/// Build the shared [`crate::search::SearchFilter`] from tool
/// parameters: the `query` words first, then the structured
/// fields (which win over the words for the same condition).
pub fn filter_from_params(params: &Json) -> Result<crate::search::SearchFilter, String> {
    let m = norm_param_map(params);
    let query = np_get(&m, &["query", "q", "text", "search"])
        .and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut f = crate::search::SearchFilter::from_query(&query);
    for ext in np_strings(&m, &["extensions", "extension", "ext", "type", "types", "format", "formats", "file_type", "file_types"]) {
        let e = ext.trim().trim_start_matches('.').to_lowercase();
        if !e.is_empty() && !f.extensions.contains(&e) { f.extensions.push(e); }
    }
    if let Some(v) = np_date(&m, &["taken_from", "taken_after", "date_from", "from_date", "after", "taken_start", "start_date"], "taken_from", false)? { f.taken_from = Some(v); }
    if let Some(v) = np_date(&m, &["taken_to", "taken_before", "date_to", "to_date", "before", "taken_end", "end_date"], "taken_to", true)? { f.taken_to = Some(v); }
    if let Some(v) = np_date(&m, &["modified_from", "modified_after", "mtime_from", "mod_from", "edited_from"], "modified_from", false)? { f.modified_from = Some(v); }
    if let Some(v) = np_date(&m, &["modified_to", "modified_before", "mtime_to", "mod_to", "edited_to"], "modified_to", true)? { f.modified_to = Some(v); }
    if let Some(v) = np_size(&m, &["min_size", "min_file_size", "size_min", "min_bytes"], "min_size")? { f.min_size = Some(v); }
    if let Some(v) = np_size(&m, &["max_size", "max_file_size", "size_max", "max_bytes"], "max_size")? { f.max_size = Some(v); }
    if let Some(v) = np_i64(&m, &["min_width", "width_min"], "min_width")? { f.min_width = Some(v); }
    if let Some(v) = np_i64(&m, &["max_width", "width_max"], "max_width")? { f.max_width = Some(v); }
    if let Some(v) = np_i64(&m, &["min_height", "height_min"], "min_height")? { f.min_height = Some(v); }
    if let Some(v) = np_i64(&m, &["max_height", "height_max"], "max_height")? { f.max_height = Some(v); }
    if let Some(s) = np_get(&m, &["city"]).and_then(|v| v.as_str()) { f.city = Some(s.to_string()); }
    if let Some(s) = np_get(&m, &["province", "state"]).and_then(|v| v.as_str()) { f.province = Some(s.to_string()); }
    if let Some(s) = np_get(&m, &["country"]).and_then(|v| v.as_str()) { f.country = Some(s.to_string()); }
    if let Some(s) = np_get(&m, &["place", "location"]).and_then(|v| v.as_str()) { f.place = Some(s.to_string()); }
    if let Some(v) = np_bool(&m, &["has_gps", "with_gps", "gps"]) { f.has_gps = Some(v); }
    let lat = np_f64(&m, &["lat", "latitude", "centre_lat", "center_lat"], "lat")?;
    let lon = np_f64(&m, &["lon", "lng", "longitude", "centre_lon", "center_lon"], "lon")?;
    if lat.is_some() != lon.is_some() {
        return Err("a radius search needs both \"lat\" and \"lon\"".to_string());
    }
    if let Some(v) = lat { f.centre_lat = Some(v); }
    if let Some(v) = lon { f.centre_lon = Some(v); }
    let radius = match np_get(&m, &["radius_km", "radius", "within_km", "distance_km"]) {
        None => None,
        Some(Json::Num(n)) => Some(*n),
        Some(Json::Str(s)) => Some(crate::search::parse_distance_km(s)
            .ok_or_else(|| format!("\"radius\" must be a distance like 10km, got '{s}'"))?),
        Some(other) => return Err(format!("\"radius\" must be a distance, got {}", other.to_compact())),
    };
    if radius.is_some() && (f.centre_lat.is_none() || f.centre_lon.is_none()) {
        return Err("a radius search needs a centre: pass \"lat\" and \"lon\" (or near:lat,lon in the query)".to_string());
    }
    if let Some(v) = radius { f.radius_km = Some(v); }
    let min_lat = np_f64(&m, &["min_lat"], "min_lat")?;
    let max_lat = np_f64(&m, &["max_lat"], "max_lat")?;
    let min_lon = np_f64(&m, &["min_lon"], "min_lon")?;
    let max_lon = np_f64(&m, &["max_lon"], "max_lon")?;
    let bbox_parts = [min_lat, min_lon, max_lat, max_lon];
    if bbox_parts.iter().any(|v| v.is_some()) {
        if bbox_parts.iter().any(|v| v.is_none()) {
            return Err("a bounding box needs all of min_lat, max_lat, min_lon, max_lon".to_string());
        }
        f.bbox = Some((min_lat.unwrap(), min_lon.unwrap(), max_lat.unwrap(), max_lon.unwrap()));
    }
    for p in np_strings(&m, &["people", "person", "persons", "face", "faces"]) {
        if !p.trim().is_empty() && !f.people.iter().any(|x| x.eq_ignore_ascii_case(p.trim())) {
            f.people.push(p.trim().to_string());
        }
    }
    // Quality minimums: a number, or true for "any score".
    let quality = |aliases: &[&str], label: &str| -> Result<Option<i64>, String> {
        match np_get(&m, aliases) {
            None => Ok(None),
            Some(Json::Bool(true)) => Ok(Some(0)),
            Some(Json::Bool(false)) => Ok(None),
            Some(Json::Num(n)) => Ok(Some(n.round() as i64)),
            Some(Json::Str(s)) => s.trim().parse::<i64>().map(Some)
                .map_err(|_| format!("\"{}\" must be a score 0-10, got '{s}'", label)),
            Some(other) => Err(format!("\"{}\" must be a score, got {}", label, other.to_compact())),
        }
    };
    if let Some(v) = quality(&["blurry_min", "min_blurry", "blurry"], "blurry_min")? { f.blurry_min = Some(v); }
    if let Some(v) = quality(&["subjectless_min", "min_subjectless", "subjectless"], "subjectless_min")? { f.subjectless_min = Some(v); }
    if let Some(v) = np_bool(&m, &["has_description", "described"]) { f.has_description = Some(v); }
    if let Some(s) = np_get(&m, &["orientation"]).and_then(|v| v.as_str()) {
        let o = s.trim().to_lowercase();
        if ["portrait", "landscape", "square"].contains(&o.as_str()) {
            f.orientation = Some(o);
        } else {
            return Err(format!("\"orientation\" must be portrait, landscape or square, got '{s}'"));
        }
    }
    if let Some(s) = np_get(&m, &["folder", "path", "in", "dir", "directory"]).and_then(|v| v.as_str()) {
        let p = PathBuf::from(s);
        f.folder = Some(if p.is_file() {
            p.parent().map(|x| x.to_path_buf()).unwrap_or(p)
        } else { p });
    }
    f.recursive = np_bool(&m, &["recursive"]).unwrap_or(false);
    if let Some(s) = np_get(&m, &["sort", "order_by", "orderby"]).and_then(|v| v.as_str()) {
        f.sort = s.trim().to_lowercase();
    }
    if f.sort.trim().is_empty() { f.sort = "name".to_string(); }
    f.descending = np_bool(&m, &["descending", "desc"]).unwrap_or(f.descending);
    if let Some(v) = np_i64(&m, &["limit", "max_results", "max"], "limit")? {
        if v < 0 { return Err("\"limit\" cannot be negative".to_string()); }
        f.limit = Some(v as usize);
    }
    if let Some(v) = np_i64(&m, &["offset", "skip"], "offset")? {
        if v < 0 { return Err("\"offset\" cannot be negative".to_string()); }
        f.offset = v as usize;
    }
    Ok(f)
}

/// The skin-tone gate for a search, as in the window: when the
/// query holds a tone word, only photos whose stored face tones
/// match pass. Returns None when the query has no tone word.
fn skin_tone_gate(filter: &crate::search::SearchFilter, faces_db: Option<&Path>)
    -> Option<HashSet<PathBuf>>
{
    let bands = filter.query.split_whitespace()
        .find_map(|w| crate::faces::skin_tone_bands_for_query_word(w))?;
    let path = faces_db.map(|p| p.to_path_buf())
        .unwrap_or_else(|| crate::faces::FaceStore::default_path());
    match crate::faces::FaceStore::open_at(path) {
        Ok(store) => Some(store.paths_with_skin_tones(bands)),
        Err(_) => Some(HashSet::new()),
    }
}

fn sort_entries(entries: &mut Vec<PathBuf>, sort: &str, desc: bool, include_all: bool) {
    let key_of = |p: &PathBuf| -> (String, f64) {
        let meta = fs::metadata(p).ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0) as f64;
        let modified = meta.as_ref().and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs()).unwrap_or(0) as f64;
        match sort {
            "size" => (String::new(), size),
            "type" => (p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default(), 0.0),
            "date" | "modified" => (String::new(), modified),
            "taken" => (String::new(), crate::read_exif_metadata(p).taken.unwrap_or(modified as u64) as f64),
            "width" | "height" => {
                let (w, h) = image_dims(p);
                (String::new(), if sort == "width" { w } else { h } as f64)
            }
            _ => (p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default(), 0.0),
        }
    };
    // Folders first (like a file manager), then the requested key.
    let is_dir = |p: &PathBuf| !include_all && p.is_dir();
    entries.sort_by(|a, b| {
        let ord = is_dir(a).cmp(&is_dir(b)).reverse()
            .then_with(|| key_of(a).0.cmp(&key_of(b).0))
            .then_with(|| key_of(a).1.partial_cmp(&key_of(b).1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.file_name().map(|n| n.to_string_lossy().to_lowercase()).cmp(&b.file_name().map(|n| n.to_string_lossy().to_lowercase())));
        if desc { ord.reverse() } else { ord }
    });
}

#[allow(dead_code)]
pub fn list_folder(folder: &Path, sort: &str, desc: bool, recursive: bool, include_all: bool) -> Result<Json, String> {
    let filter = crate::search::SearchFilter {
        sort: sort.to_string(),
        descending: desc,
        recursive,
        ..Default::default()
    };
    list_folder_filtered(folder, include_all, &filter, None, false)
}

/// `list_folder` with the shared search filter applied (the
/// enhanced `list`): any filter condition, a location sort, or
/// pagination switches it to the filtered path; with none of
/// those it is exactly the old listing (folders first, same
/// fields). When `images_only` is set (folder-source search)
/// folder entries never appear. `faces_db` overrides the face
/// database used for people/skin-tone conditions.
pub fn list_folder_filtered(folder: &Path, include_all: bool, filter: &crate::search::SearchFilter,
                            faces_db: Option<&Path>, images_only: bool) -> Result<Json, String> {
    if !folder.is_dir() { return Err(format!("not a folder: {}", folder.display())); }
    let mut entries: Vec<PathBuf> = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        let paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        // A photo's description sidecar is hidden here too, even
        // with include_all: it is part of its photo's info.
        let stems: std::collections::HashSet<String> = paths
            .iter()
            .filter(|p| crate::is_image(p))
            .map(|p| crate::descriptions::sidecar_stem_key(p))
            .collect();
        for p in paths {
            if p.is_dir() {
                if !images_only { entries.push(p.clone()); }
                if filter.recursive { stack.push(p); }
            } else if !crate::descriptions::is_description_of(&p, &stems)
                && (include_all || crate::is_image(&p))
            {
                entries.push(p);
            }
        }
    }
    let sort = if filter.sort.trim().is_empty() { "name" } else { filter.sort.as_str() };
    let filtered = filter.has_filters() || filter.limit.is_some() || filter.offset > 0
        || sort.eq_ignore_ascii_case("location");
    let (page_entries, total_before, total_size) = if !filtered {
        sort_entries(&mut entries, sort, filter.descending, include_all);
        let total: u64 = entries.iter().filter(|p| p.is_file())
            .map(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0)).sum();
        let n = entries.len();
        (entries, n as u64, total)
    } else {
        let people_map = if filter.people.is_empty() { HashMap::new() } else { face_people_map(faces_db) };
        let tone_gate = skin_tone_gate(filter, faces_db);
        let mut records: Vec<crate::search::SearchRecord> = entries.iter()
            .map(|p| {
                let people = people_map.get(p).cloned().unwrap_or_default();
                record_for_path(p, &people)
            })
            .filter(|r| {
                filter.matches(r)
                    && tone_gate.as_ref().map_or(true, |paths| paths.contains(&r.path))
            })
            .collect();
        crate::search::sort_records(&mut records, sort, filter.descending);
        let total_before = records.len() as u64;
        let total_size: u64 = records.iter().filter(|r| r.path.is_file())
            .map(|r| r.size_bytes.max(0) as u64).sum();
        let start = filter.offset.min(records.len());
        let take = filter.limit.unwrap_or(usize::MAX);
        let page: Vec<PathBuf> = records.into_iter().skip(start).take(take).map(|r| r.path).collect();
        (page, total_before, total_size)
    };
    let items: Vec<Json> = page_entries.iter().map(|p| info_for(p)).collect();
    let mut pairs = vec![
        ("folder", jstr(folder.display().to_string())),
        ("count", jnum(items.len() as f64)),
        ("total_size_bytes", jnum(total_size as f64)),
        ("sort", jstr(sort.to_string())),
        ("descending", Json::Bool(filter.descending)),
        ("items", Json::Arr(items)),
    ];
    if filtered {
        pairs.push(("filtered", Json::Bool(true)));
        pairs.push(("total", jnum(total_before as f64)));
        pairs.push(("offset", jnum(filter.offset as f64)));
        pairs.push(("limit", filter.limit.map(|n| jnum(n as f64)).unwrap_or(Json::Null)));
        pairs.push(("query", jstr(filter.query.clone())));
    }
    Ok(jobj(pairs))
}

/// The dedicated search operation (`thundercraft_search_images`
/// / CLI `search`): one filter language (see
/// [`crate::search`]) over two sources.
///
/// - `"database"` (the default): ask ThunderCraft's own photo
///   cache database (`photo_cache.db`, or the `db` path / the
///   `THUNDERCRAFT_CACHE_DB` environment choice) with SQL, then
///   apply the full shared filter in Rust. No folder is needed —
///   the whole indexed library is searched; `folder` scopes the
///   query to one branch (`recursive` widens it to subfolders).
///   This is the mode CoraCortex drives through the CLI: it
///   calls `thundercraft --cli search … --json` and gets current
///   sizes, dimensions, dates, GPS, place names, descriptions,
///   quality scores and confirmed people from the database —
///   nothing to ingest or keep in sync on that side. MCP does
///   not need to be running.
/// - `"folder"`: walk one folder on disk (like `list`, images
///   only) and filter what is really there — for photos that
///   have never been indexed.
///
/// Answers are paged: `total` counts every match, `count` the
/// page returned (`limit` / `offset`).
pub fn search_images(params: &Json) -> Result<Json, String> {
    let mut filter = filter_from_params(params)?;
    let m = norm_param_map(params);
    if let Some(v) = np_bool(&m, &["recursive"]) { filter.recursive = v; }
    let source_raw = param_str(params, "source").unwrap_or("").to_lowercase();
    let source_is_folder = source_raw == "folder" || source_raw == "filesystem" || source_raw == "files" || source_raw == "disk";
    let source_is_db = source_raw.is_empty() || source_raw == "database" || source_raw == "db" || source_raw == "cache";
    if !source_is_folder && !source_is_db {
        return Err(format!("\"source\" must be \"database\" or \"folder\", got '{source_raw}'"));
    }
    let faces_db = faces_db_path(params);
    if source_is_folder {
        let folder = filter.folder.clone()
            .ok_or("folder-source search needs \"folder\" (or pass source:\"database\" to search the indexed library)")?;
        if !folder.is_dir() { return Err(format!("not a folder: {}", folder.display())); }
        // The folder walk already scopes to this folder, so the
        // record-level folder scope must not re-apply.
        let walk_filter = crate::search::SearchFilter { folder: None, ..filter.clone() };
        let listing = list_folder_filtered(&folder, false, &walk_filter, faces_db.as_deref(), true)?;
        let items = listing.get("items").cloned().unwrap_or(Json::Arr(vec![]));
        let total = listing.get("total").cloned()
            .unwrap_or_else(|| jnum(listing.get("count").and_then(|v| v.as_f64()).unwrap_or(0.0)));
        let count = items.as_arr().map(|a| a.len()).unwrap_or(0);
        return Ok(jobj(vec![
            ("tool", jstr("thundercraft_search_images")),
            ("source", jstr("folder")),
            ("folder", jstr(folder.display().to_string())),
            ("count", jnum(count as f64)),
            ("total", total),
            ("sort", jstr(filter.sort.clone())),
            ("descending", Json::Bool(filter.descending)),
            ("offset", jnum(filter.offset as f64)),
            ("limit", filter.limit.map(|n| jnum(n as f64)).unwrap_or(Json::Null)),
            ("items", items),
        ]));
    }
    // Database source.
    let db_path = param_str(params, "db").or_else(|| param_str(params, "database"))
        .or_else(|| param_str(params, "database_path")).or_else(|| param_str(params, "cache_db"))
        .map(PathBuf::from)
        .unwrap_or_else(crate::cache_db::default_db_path);
    let cache = crate::cache_db::PhotoCache::open_at(db_path.clone())?;
    let rows = cache.query_photos(&filter)?;
    let people_map = face_people_map(faces_db.as_deref());
    let tone_gate = skin_tone_gate(&filter, faces_db.as_deref());
    let mut matched: Vec<(crate::search::SearchRecord, Json)> = Vec::new();
    for e in &rows {
        let people = people_map.get(&PathBuf::from(&e.path)).cloned().unwrap_or_default();
        // The cache's own people text (usually empty today) is a
        // fallback when the face database knows nobody.
        let people = if people.is_empty() && !e.people.trim().is_empty() {
            e.people.split(", ").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
        } else { people };
        let record = crate::search::SearchRecord::from_cached(e, people.clone());
        if !filter.matches(&record) { continue; }
        if let Some(paths) = &tone_gate {
            if !paths.contains(&record.path) { continue; }
        }
        matched.push((record, cached_info_json(e, &people)));
    }
    matched.sort_by(|a, b| crate::search::compare_records(&a.0, &b.0, &filter.sort, filter.descending));
    let total = matched.len() as u64;
    let start = filter.offset.min(matched.len());
    let take = filter.limit.unwrap_or(usize::MAX);
    let mut pairs: Vec<(&str, Json)> = vec![
        ("tool", jstr("thundercraft_search_images")),
        ("source", jstr("database")),
        ("database", jstr(db_path.display().to_string())),
        ("count", jnum(0.0)), // set below once the page is cut
        ("total", jnum(total as f64)),
        ("sort", jstr(filter.sort.clone())),
        ("descending", Json::Bool(filter.descending)),
        ("offset", jnum(filter.offset as f64)),
        ("limit", filter.limit.map(|n| jnum(n as f64)).unwrap_or(Json::Null)),
    ];
    if let Some(folder) = &filter.folder {
        pairs.push(("folder", jstr(folder.display().to_string())));
    }
    let page_items: Vec<Json> = matched.into_iter().skip(start).take(take).map(|(_, j)| j).collect();
    // count = this page's size (kept in the fixed slot above).
    if let Some(slot) = pairs.iter_mut().find(|(k, _)| *k == "count") {
        slot.1 = jnum(page_items.len() as f64);
    }
    pairs.push(("items", Json::Arr(page_items)));
    Ok(jobj(pairs))
}

/// Expand user-supplied paths: files stay, folders expand to the images
/// inside them (recursively when asked). Missing paths are reported.
fn expand_inputs(raw: &[String], recursive: bool) -> (Vec<PathBuf>, Vec<String>) {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for item in raw {
        let p = PathBuf::from(item);
        if p.is_dir() {
            let mut stack = vec![p];
            while let Some(dir) = stack.pop() {
                if let Ok(rd) = fs::read_dir(&dir) {
                    let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                    names.sort();
                    for child in names {
                        if child.is_dir() {
                            if recursive { stack.push(child); }
                        } else if crate::is_image(&child) && !out.contains(&child) {
                            out.push(child);
                        }
                    }
                }
            }
        } else if p.exists() {
            if !out.contains(&p) { out.push(p); }
        } else {
            missing.push(item.clone());
        }
    }
    (out, missing)
}

fn paths_from(params: &Json) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    if let Some(arr) = params.get("paths").and_then(|v| v.as_arr()) {
        for v in arr { if let Some(s) = v.as_str() { paths.push(s.to_string()); } }
    }
    if paths.is_empty() {
        if let Some(s) = params.get("path").and_then(|v| v.as_str()) { paths.push(s.to_string()); }
    }
    if paths.is_empty() {
        if let Some(s) = params.get("folder").and_then(|v| v.as_str()) { paths.push(s.to_string()); }
    }
    paths
}

fn param_bool(params: &Json, key: &str) -> bool {
    params.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}
fn param_str<'a>(params: &'a Json, key: &str) -> Option<&'a str> {
    params.get(key).and_then(|v| v.as_str())
}

fn unique_path(mut candidate: PathBuf) -> PathBuf {
    if !candidate.exists() { return candidate; }
    let parent = candidate.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let stem = candidate.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = candidate.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
    for i in 1..10000 {
        let name = if ext.is_empty() { format!("{stem}_{i}") } else { format!("{stem}_{i}.{ext}") };
        candidate = parent.join(name);
        if !candidate.exists() { return candidate; }
    }
    candidate
}

fn output_path(src: &Path, params: &Json, suffix: &str, new_ext: Option<&str>, single_out: bool) -> PathBuf {
    if single_out {
        if let Some(out) = param_str(params, "out") { return PathBuf::from(out); }
    } else if let Some(out) = param_str(params, "out") {
        // `out` with several inputs is a folder.
        let p = PathBuf::from(out);
        if p.extension().is_none() || p.is_dir() {
            let file_name = new_ext.map(|e| {
                let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                format!("{stem}.{e}")
            }).or_else(|| src.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();
            return p.join(file_name);
        }
    }
    let in_place = param_bool(params, "in_place");
    let ext = new_ext.map(|e| e.to_string())
        .or_else(|| src.extension().map(|e| e.to_string_lossy().to_string()))
        .unwrap_or_default();
    let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let file_name = if ext.is_empty() { format!("{stem}{suffix}") } else { format!("{stem}{suffix}.{ext}") };
    if in_place && new_ext.is_none() {
        return src.to_path_buf();
    }
    if let Some(dir) = param_str(params, "out_dir") {
        let dir = PathBuf::from(dir);
        let plain = dir.join(&file_name);
        // A different folder may reuse the plain name; the same folder
        // must not silently overwrite the source.
        if dir == src.parent().unwrap_or(Path::new("")) {
            return if in_place { plain } else { unique_path(plain) };
        }
        return plain;
    }
    // Default: alongside the source, with an operation suffix.
    let plain = src.parent().map(|p| p.join(&file_name)).unwrap_or_else(|| PathBuf::from(&file_name));
    if in_place { plain } else { unique_path(plain) }
}

fn save_image(img: &image::DynamicImage, dst: &Path, format: Option<&str>) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    let fmt = format.unwrap_or("");
    let result = match fmt {
        "jpg" | "jpeg" => img.to_rgb8().save(dst),
        "png" => img.to_rgba8().save(dst),
        _ => img.save(dst),
    };
    result.map_err(|e| format!("cannot save {}: {e}", dst.display()))
}

fn result_item(source: &Path, output: Option<&Path>, error: Option<String>) -> Json {
    jobj(vec![
        ("source", jstr(source.display().to_string())),
        ("output", output.map(|p| jstr(p.display().to_string())).unwrap_or(Json::Null)),
        ("ok", Json::Bool(error.is_none())),
        ("error", error.map(jstr).unwrap_or(Json::Null)),
    ])
}

fn op_result(tool: &str, items: Vec<Json>, dry_run: bool, extra: Vec<(&str, Json)>) -> Json {
    let ok = items.iter().filter(|i| i.get("ok").and_then(|v| v.as_bool()) == Some(true)).count();
    let mut pairs = vec![
        ("tool", jstr(tool.to_string())),
        ("count", jnum(items.len() as f64)),
        ("succeeded", jnum(ok as f64)),
        ("failed", jnum((items.len() - ok) as f64)),
        ("dry_run", Json::Bool(dry_run)),
    ];
    pairs.extend(extra);
    pairs.push(("items", Json::Arr(items)));
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn transform_images(tool: &str, params: &Json, kind: &str) -> Result<Json, String> {
    let raw = paths_from(params);
    if raw.is_empty() { return Err(format!("{tool} needs at least one path (\"paths\" or \"folder\")")); }
    let recursive = param_bool(params, "recursive");
    let (inputs, _missing) = expand_inputs(&raw, recursive);
    let dry_run = param_bool(params, "dry_run");
    let ext_after = if kind == "convert" { Some(normalize_format(param_str(params, "format").unwrap_or("png"))?) } else { None };
    let suffix = match kind {
        "rotate" => "_rotated",
        "flip" => "_flipped",
        "resize" => "_resized",
        "crop" => "_cropped",
        "straighten" => "_straightened",
        "convert" => "",
        _ => "",
    };
    // Crop and straighten need a usable rectangle/angle description
    // even for a --dry-run report, so reject a missing one up front
    // instead of reporting a success that could never write a file.
    match kind {
        "crop" => validate_crop_params(params)?,
        "straighten" => validate_straighten_params(params)?,
        _ => {}
    }
    let mut items = Vec::new();
    let single = inputs.len() == 1;
    for src in &inputs {
        let dst = output_path(src, params, suffix, ext_after.as_deref(), single);
        if dry_run {
            items.push(result_item(src, Some(&dst), None));
            continue;
        }
        let attempt = (|| -> Result<PathBuf, String> {
            let img = crate::thumbnails::open_image(src).map_err(|e| format!("cannot open {}: {e}", src.display()))?;
            let out_img = apply_transform(&img, kind, params)?;
            save_image(&out_img, &dst, ext_after.as_deref())?;
            // The description sidecar follows the new photo file.
            crate::descriptions::copy_companions(src, &dst);
            Ok(dst.clone())
        })();
        match attempt {
            Ok(done) => items.push(result_item(src, Some(&done), None)),
            Err(e) => items.push(result_item(src, None, Some(e))),
        }
    }
    Ok(op_result(tool, items, dry_run, vec![]))
}

/// Smart-shrink settings from tool parameters: "target_mb" (number,
/// MB = 1024*1024 bytes, default 1.3), "target_bytes", or
/// "target_size" ("1.3MB"); "tolerance_percent" (alias "tolerance",
/// default 2); "quality" (default 85); "max_passes" (default 4);
/// "keep_original"; "dry_run".
fn smart_options_from_params(params: &Json) -> Result<crate::SmartOptions, String> {
    let mut opts = crate::SmartOptions::default();
    if let Some(b) = params.get("target_bytes").and_then(|v| v.as_f64()) {
        if !(b > 0.0 && b.is_finite()) { return Err("target_bytes must be positive".to_string()); }
        opts.target_bytes = b.round() as u64;
    } else if let Some(mb) = params.get("target_mb").or_else(|| params.get("target")).and_then(|v| v.as_f64()) {
        if !(mb > 0.0 && mb.is_finite()) { return Err("target_mb must be positive".to_string()); }
        opts.set_target_mb(mb);
    } else if let Some(s) = param_str(params, "target_size").or_else(|| param_str(params, "target")) {
        let parsed = crate::search::parse_size_bytes(s).filter(|n| *n > 0)
            .ok_or_else(|| format!("bad target_size '{s}' (use e.g. \"1.3MB\" or \"1300000\")"))?;
        opts.target_bytes = parsed as u64;
    }
    if let Some(t) = params.get("tolerance_percent").or_else(|| params.get("tolerance")).and_then(|v| v.as_f64()) {
        if !t.is_finite() || t < 0.0 || t > 1000.0 { return Err("tolerance_percent must be between 0 and 1000".to_string()); }
        opts.tolerance_percent = t;
    }
    if let Some(q) = params.get("quality").and_then(|v| v.as_f64()) {
        if !(q >= 1.0 && q <= 100.0) { return Err("quality must be between 1 and 100".to_string()); }
        opts.quality = q.round() as u32;
    }
    if let Some(p) = params.get("max_passes").and_then(|v| v.as_f64()) {
        if !p.is_finite() || p < 0.0 { return Err("max_passes must be 0 or more".to_string()); }
        opts.max_passes = p.round() as u32;
    }
    opts.keep_original = param_bool(params, "keep_original") || param_bool(params, "keep_orig");
    opts.dry_run = param_bool(params, "dry_run");
    Ok(opts)
}

/// The smart shrink process headlessly (window dialog = same engine):
/// re-encode each JPEG at quality 85, then 90%/80% shrink steps until
/// it fits the target, safety-braked at max_passes. Unlike the other
/// transforms this one replaces the original photo by default (that
/// is its purpose), unless "in_place": false (writes *_smart copies)
/// or an output folder/file is given; "keep_original" renames a
/// replaced original to "<stem>-original.<ext>" first. Each item
/// carries the full table row (sizes, dimensions, action).
fn smart_resize_images(params: &Json) -> Result<Json, String> {
    let raw = paths_from(params);
    if raw.is_empty() { return Err("smart_resize needs at least one path (\"paths\" or \"folder\")".to_string()); }
    let recursive = param_bool(params, "recursive");
    let (inputs, _missing) = expand_inputs(&raw, recursive);
    let opts = smart_options_from_params(params)?;
    let dry_run = opts.dry_run;
    let single = inputs.len() == 1;
    let in_place_explicit = params.get("in_place").and_then(|v| v.as_bool());
    let out_param = param_str(params, "out").map(|s| s.to_string());
    let out_dir = param_str(params, "out_dir").map(|s| s.to_string());
    let mut items: Vec<Json> = Vec::new();
    let mut written = 0usize;
    let mut already = 0usize;
    let mut needs_review = 0usize;
    for src in &inputs {
        let row = crate::smart_process_file(src, &opts);
        let dst: PathBuf = if single {
            if let Some(o) = &out_param { PathBuf::from(o) }
            else if let Some(d) = &out_dir { PathBuf::from(d).join(row.file_name()) }
            else if in_place_explicit == Some(false) { output_path(src, params, "_smart", None, false) }
            else { src.clone() }
        } else if let Some(d) = &out_dir {
            PathBuf::from(d).join(row.file_name())
        } else if let Some(o) = &out_param {
            let p = PathBuf::from(o);
            if p.extension().is_none() || p.is_dir() { p.join(row.file_name()) } else { src.clone() }
        } else if in_place_explicit == Some(false) {
            output_path(src, params, "_smart", None, false)
        } else {
            src.clone()
        };
        let mut error: Option<String> = None;
        let mut output: Option<PathBuf> = None;
        match &row.action {
            crate::SmartAction::AlreadyFits => { already += 1; output = Some(src.clone()); }
            crate::SmartAction::GrewNeedsReview | crate::SmartAction::TooManyPassesNeedsReview => { needs_review += 1; }
            crate::SmartAction::Error(_) => { needs_review += 1; }
            _ => {}
        }
        if row.action.writes() {
            if dry_run {
                output = Some(dst.clone());
            } else {
                match crate::smart_write_row(&row, &dst, opts.keep_original) {
                    Ok(done) => {
                        written += 1;
                        if done != *src { crate::descriptions::copy_companions(src, &done); }
                        output = Some(done);
                    }
                    Err(e) => { error = Some(e); needs_review += 1; }
                }
            }
        }
        if let crate::SmartAction::Error(e) = &row.action { error = Some(e.clone()); }
        let ok = error.is_none() && !matches!(row.action, crate::SmartAction::Error(_));
        let action_code = match &row.action {
            crate::SmartAction::AlreadyFits => "already_fits",
            crate::SmartAction::Reencoded => "reencoded",
            crate::SmartAction::Resized { .. } => "resized",
            crate::SmartAction::GrewNeedsReview => "grew_needs_review",
            crate::SmartAction::TooManyPassesNeedsReview => "too_many_passes_needs_review",
            crate::SmartAction::NotJpeg => "skipped_not_jpeg",
            crate::SmartAction::Error(_) => "error",
        };
        items.push(jobj(vec![
            ("source", jstr(src.display().to_string())),
            ("output", output.map(|p| jstr(p.display().to_string())).unwrap_or(Json::Null)),
            ("ok", Json::Bool(ok)),
            ("error", error.map(jstr).unwrap_or(Json::Null)),
            ("filename", jstr(row.file_name())),
            ("original_size_bytes", jnum(row.original_size as f64)),
            ("new_size_bytes", row.new_size.map(|n| jnum(n as f64)).unwrap_or(Json::Null)),
            ("original_width", jnum(row.original_dims.0 as f64)),
            ("original_height", jnum(row.original_dims.1 as f64)),
            ("new_width", jnum(row.new_dims.0 as f64)),
            ("new_height", jnum(row.new_dims.1 as f64)),
            ("action", jstr(row.action.label())),
            ("action_code", jstr(action_code.to_string())),
            ("needs_review", Json::Bool(matches!(row.action,
                crate::SmartAction::GrewNeedsReview | crate::SmartAction::TooManyPassesNeedsReview | crate::SmartAction::Error(_)))),
        ]));
    }
    Ok(op_result("thundercraft_smart_resize_images", items, dry_run, vec![
        ("target_bytes", jnum(opts.target_bytes as f64)),
        ("tolerance_percent", jnum(opts.tolerance_percent)),
        ("quality", jnum(opts.quality as f64)),
        ("max_passes", jnum(opts.max_passes as f64)),
        ("keep_original", Json::Bool(opts.keep_original)),
        ("written", jnum(written as f64)),
        ("already_fits", jnum(already as f64)),
        ("needs_review", jnum(needs_review as f64)),
    ]))
}

fn normalize_format(fmt: &str) -> Result<String, String> {
    match fmt.to_lowercase().as_str() {
        f @ ("png" | "bmp" | "gif" | "webp") => Ok(f.to_string()),
        "jpg" | "jpeg" => Ok("jpg".to_string()),
        "tif" | "tiff" => Ok("tiff".to_string()),
        other => Err(format!("unsupported format '{other}' (use png, jpg, bmp, gif, webp or tiff)")),
    }
}

fn apply_transform(img: &image::DynamicImage, kind: &str, params: &Json) -> Result<image::DynamicImage, String> {
    use image::imageops::FilterType;
    Ok(match kind {
        "rotate" => {
            let degrees = params.get("degrees").and_then(|v| v.as_f64())
                .or_else(|| params.get("angle").and_then(|v| v.as_f64()))
                .ok_or("rotate needs \"degrees\" (90, 180 or 270)")? as i64;
            let norm = ((degrees % 360) + 360) % 360;
            match norm {
                0 => img.clone(),
                90 => img.rotate90(),
                180 => img.rotate180(),
                270 => img.rotate270(),
                other => return Err(format!("degrees must be 90, 180 or 270 (got {other})")),
            }
        }
        "flip" => {
            let axis = param_str(params, "axis").unwrap_or("horizontal").to_lowercase();
            match axis.as_str() {
                "horizontal" | "h" | "mirror" | "mirrored" => img.fliph(),
                "vertical" | "v" => img.flipv(),
                other => return Err(format!("axis must be \"horizontal\" or \"vertical\" (got '{other}')")),
            }
        }
        "resize" => {
            let percent = params.get("percent").and_then(|v| v.as_f64());
            let width = params.get("width").and_then(|v| v.as_f64()).map(|v| v.round() as u32);
            let height = params.get("height").and_then(|v| v.as_f64()).map(|v| v.round() as u32);
            let (w, h) = (img.width(), img.height());
            let (nw, nh) = if let Some(p) = percent {
                if p <= 0.0 { return Err("percent must be positive".to_string()); }
                (((w as f64 * p / 100.0).round() as u32).max(1), ((h as f64 * p / 100.0).round() as u32).max(1))
            } else {
                match (width, height) {
                    (Some(nw), Some(nh)) => (nw.max(1), nh.max(1)),
                    (Some(nw), None) => (nw.max(1), ((h as f64 * nw as f64 / w.max(1) as f64).round() as u32).max(1)),
                    (None, Some(nh)) => (((w as f64 * nh as f64 / h.max(1) as f64).round() as u32).max(1), nh.max(1)),
                    (None, None) => return Err("resize needs width, height or percent".to_string()),
                }
            };
            img.resize_exact(nw, nh, FilterType::Lanczos3)
        }
        "crop" => apply_crop_params(img, params)?,
        "straighten" => {
            let corr = straighten_angle_deg(params, img.width(), img.height())?;
            crate::apply_straighten(img, corr, straighten_crop_image(params))
        }
        "convert" => img.clone(),
        other => return Err(format!("unknown transform '{other}'")),
    })
}

// ---------------------------------------------------------------------
// Crop and straighten (the big view's two tools, headlessly)
//
// Crop takes one rectangle description, in this priority order:
//   * "rect": [x, y, width, height] in pixels (an MCP array, or the
//     CLI string "x,y,width,height"; an object with x/y/width/height
//     works too),
//   * fractional "left"/"top"/"right"/"bottom" edges (0..1, the big
//     view's own fractions; omitted edges default to the photo edge),
//   * "ratio": the largest centred box of that shape ("16:9", "3:2",
//     "square", "original", a width/height number, …), optionally
//     driven by "width" or "height" in pixels,
//   * "width"+"height" in pixels with optional "x"/"y" (default 0,0).
// Pixel boxes are clamped inside the photo. The fractional form goes
// through the same `apply_crop_frac` the window's Accept uses, so the
// pixels match the GUI crop exactly.
//
// Straighten takes the turn to apply, clockwise positive exactly as
// the big view's Angle field does: "angle" (alias "degrees"), or a
// line to level — "line_angle" degrees with "mode"
// (horizontal|vertical|auto, default horizontal), or the line ends
// "p1"/"p2" (fractions 0..1, or pixels), or "line": [x1,y1,x2,y2].
// "crop_image" (alias "crop") defaults to true, like the big view's
// tick-box: empty corners are trimmed away. Both tools reuse the
// window's own straighten maths (`apply_straighten`), so an angle
// here gives the same output size as the same angle in the window.
// ---------------------------------------------------------------------

fn validate_crop_params(params: &Json) -> Result<(), String> {
    let has = params.get("rect").is_some()
        || ["left", "top", "right", "bottom"].iter().any(|k| params.get(k).is_some())
        || params.get("ratio").is_some()
        || (params.get("width").is_some() && params.get("height").is_some());
    if !has {
        return Err("crop needs a rectangle: \"width\"+\"height\" in pixels (optional \"x\"/\"y\"), or \"rect\":[x,y,width,height], or fractional \"left\"/\"top\"/\"right\"/\"bottom\" (0..1), or \"ratio\" (e.g. \"16:9\")".to_string());
    }
    Ok(())
}

fn validate_straighten_params(params: &Json) -> Result<(), String> {
    let has = params.get("angle").is_some()
        || params.get("degrees").is_some()
        || params.get("line_angle").is_some()
        || params.get("line_degrees").is_some()
        || params.get("line").is_some()
        || (params.get("p1").is_some() && params.get("p2").is_some());
    if !has {
        return Err("straighten needs \"angle\" (degrees clockwise, as in the big view), or \"line_angle\" with \"mode\", or the line ends \"p1\"/\"p2\", or \"line\":[x1,y1,x2,y2]".to_string());
    }
    // A bad mode is worth reporting before any file is touched.
    straighten_mode_param(params)?;
    Ok(())
}

fn clamp_crop_box(x: u32, y: u32, w: u32, h: u32, iw: u32, ih: u32) -> Result<(u32, u32, u32, u32), String> {
    if iw == 0 || ih == 0 { return Err("cannot crop an empty image".to_string()); }
    let x = x.min(iw - 1);
    let y = y.min(ih - 1);
    let w = w.min(iw - x);
    let h = h.min(ih - y);
    if w == 0 || h == 0 {
        return Err(format!("crop rectangle {x},{y} {w}x{h} is outside the {iw}x{ih} photo"));
    }
    Ok((x, y, w, h))
}

fn parse_ratio(value: &Json, iw: u32, ih: u32) -> Result<f32, String> {
    let bad = || format!("bad ratio {value:?} (use e.g. \"16:9\", \"3:2\", \"square\", \"original\", or a width/height number)");
    match value {
        Json::Num(n) if *n > 0.0 && n.is_finite() => Ok(*n as f32),
        Json::Str(s) => {
            let t = s.trim().to_lowercase();
            match t.as_str() {
                "square" | "1:1" | "1/1" => return Ok(1.0),
                "original" | "source" | "photo" => {
                    if iw == 0 || ih == 0 { return Err(bad()); }
                    return Ok(iw as f32 / ih as f32);
                }
                _ => {}
            }
            if let Ok(n) = t.parse::<f64>() {
                if n > 0.0 && n.is_finite() { return Ok(n as f32); }
                return Err(bad());
            }
            for sep in [':', '/'] {
                if let Some((a, b)) = t.split_once(sep) {
                    let (a, b): (f64, f64) = match (a.trim().parse(), b.trim().parse()) {
                        (Ok(a), Ok(b)) => (a, b),
                        _ => return Err(bad()),
                    };
                    if a > 0.0 && b > 0.0 { return Ok((a / b) as f32); }
                    return Err(bad());
                }
            }
            Err(bad())
        }
        _ => Err(bad()),
    }
}

fn crop_pixels_from_rect(value: &Json, iw: u32, ih: u32) -> Result<(u32, u32, u32, u32), String> {
    let nums: Result<Vec<f64>, String> = match value {
        Json::Arr(items) if items.len() == 4 => items.iter()
            .map(|v| v.as_f64().ok_or_else(|| "rect entries must be numbers".to_string()))
            .collect(),
        Json::Str(s) => {
            let parsed: Result<Vec<f64>, String> = s.split(',')
                .map(|p| p.trim().parse::<f64>().map_err(|_| format!("bad rect '{s}' (use x,y,width,height)")))
                .collect();
            match parsed {
                Ok(v) if v.len() == 4 => Ok(v),
                Ok(_) => Err(format!("bad rect '{s}' (use x,y,width,height)")),
                Err(e) => Err(e),
            }
        }
        Json::Obj(_) => {
            let get = |k: &str| value.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
            Ok(vec![
                get("x"),
                get("y"),
                get("width"),
                get("height"),
            ])
        }
        _ => Err("rect must be [x,y,width,height] in pixels".to_string()),
    };
    let v = nums?;
    let (x, y) = (v[0].floor().max(0.0) as u32, v[1].floor().max(0.0) as u32);
    let (w, h) = (v[2].round().max(0.0) as u32, v[3].round().max(0.0) as u32);
    clamp_crop_box(x, y, w, h, iw, ih)
}

fn apply_crop_params(img: &image::DynamicImage, params: &Json) -> Result<image::DynamicImage, String> {
    let (iw, ih) = (img.width(), img.height());
    if let Some(rect) = params.get("rect") {
        let (x, y, w, h) = crop_pixels_from_rect(rect, iw, ih)?;
        return Ok(img.crop_imm(x, y, w, h));
    }
    if ["left", "top", "right", "bottom"].iter().any(|k| params.get(k).is_some()) {
        let edge = |k: &str, default: f32| -> Result<f32, String> {
            match params.get(k) {
                Some(v) => v.as_f64().map(|n| n as f32)
                    .ok_or_else(|| format!("crop \"{k}\" must be a number between 0 and 1")),
                None => Ok(default),
            }
        };
        let (l, t, r, b) = (
            edge("left", 0.0)?.clamp(0.0, 1.0),
            edge("top", 0.0)?.clamp(0.0, 1.0),
            edge("right", 1.0)?.clamp(0.0, 1.0),
            edge("bottom", 1.0)?.clamp(0.0, 1.0),
        );
        if r <= l || b <= t {
            return Err(format!("crop fractions need right > left and bottom > top (got left={l}, top={t}, right={r}, bottom={b})"));
        }
        // The window's own crop: identical rounding to Accept.
        return Ok(crate::apply_crop_frac(img, [l, t, r, b]));
    }
    if let Some(ratio_value) = params.get("ratio") {
        let ratio = parse_ratio(ratio_value, iw, ih)?;
        let want_w = params.get("width").and_then(|v| v.as_f64());
        let want_h = params.get("height").and_then(|v| v.as_f64());
        let (mut w, mut h): (u32, u32) = if let Some(wp) = want_w {
            let w = (wp.round() as u32).min(iw).max(1);
            (w, ((w as f32 / ratio).round() as u32).max(1))
        } else if let Some(hp) = want_h {
            let h = (hp.round() as u32).min(ih).max(1);
            (((h as f32 * ratio).round() as u32).max(1), h)
        } else if (iw as f32 / ih.max(1) as f32) > ratio {
            // Photo wider than the ratio: height limits the fit.
            (((ih as f32 * ratio).round() as u32).max(1), ih)
        } else {
            (iw, ((iw as f32 / ratio).round() as u32).max(1))
        };
        if h > ih { h = ih; w = ((h as f32 * ratio).round() as u32).max(1); }
        if w > iw { w = iw; h = ((w as f32 / ratio).round() as u32).max(1).min(ih); }
        let (_, _, w, h) = clamp_crop_box(0, 0, w, h, iw, ih)?;
        let x = (iw - w) / 2;
        let y = (ih - h) / 2;
        return Ok(img.crop_imm(x, y, w, h));
    }
    let width = params.get("width").and_then(|v| v.as_f64());
    let height = params.get("height").and_then(|v| v.as_f64());
    let (width, height) = match (width, height) {
        (Some(w), Some(h)) => (w, h),
        _ => return Err("crop needs \"width\" and \"height\" in pixels (with optional \"x\"/\"y\"), or \"rect\", fractional edges, or \"ratio\"".to_string()),
    };
    if width <= 0.0 || height <= 0.0 {
        return Err(format!("crop width and height must be positive (got {width}x{height})"));
    }
    let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let (x, y, w, h) = clamp_crop_box(
        x.floor().max(0.0) as u32,
        y.floor().max(0.0) as u32,
        width.round().max(0.0) as u32,
        height.round().max(0.0) as u32,
        iw, ih,
    )?;
    Ok(img.crop_imm(x, y, w, h))
}

fn straighten_mode_param(params: &Json) -> Result<crate::StraightenMode, String> {
    use crate::StraightenMode;
    let s = param_str(params, "mode").unwrap_or("horizontal").trim().to_lowercase();
    match s.as_str() {
        "horizontal" | "h" | "level" | "horizon" => Ok(StraightenMode::Horizontal),
        "vertical" | "v" => Ok(StraightenMode::Vertical),
        "auto" | "automatic" => Ok(StraightenMode::Auto),
        other => Err(format!("straighten mode must be \"horizontal\", \"vertical\" or \"auto\" (got '{other}')")),
    }
}

fn straighten_crop_image(params: &Json) -> bool {
    // The big view starts with "Crop image" ticked; automation keeps
    // that default. Pass "crop_image": false (CLI: --no-crop) to keep
    // the whole turned photo with white corners instead.
    for key in ["crop_image", "crop"] {
        if let Some(b) = params.get(key).and_then(|v| v.as_bool()) {
            return b;
        }
    }
    true
}

/// One straighten-line end as photo fractions: accepts [x, y] numbers
/// or an "x,y" string; values over 1 are read as pixels.
fn parse_point(value: &Json, iw: u32, ih: u32) -> Result<[f32; 2], String> {
    let pair: (f64, f64) = match value {
        Json::Arr(items) if items.len() == 2 => (
            items[0].as_f64().ok_or("point entries must be numbers")?,
            items[1].as_f64().ok_or("point entries must be numbers")?,
        ),
        Json::Str(s) => {
            let parts: Vec<&str> = s.split(',').collect();
            if parts.len() != 2 {
                return Err(format!("bad point '{s}' (use x,y)"));
            }
            (
                parts[0].trim().parse::<f64>().map_err(|_| format!("bad point '{s}' (use x,y)"))?,
                parts[1].trim().parse::<f64>().map_err(|_| format!("bad point '{s}' (use x,y)"))?,
            )
        }
        _ => return Err("a straighten point must be [x, y] fractions 0..1 (or \"x,y\")".to_string()),
    };
    let (x, y) = (pair.0 as f32, pair.1 as f32);
    let (x, y) = if x > 1.0 || y > 1.0 {
        (x / iw.max(1) as f32, y / ih.max(1) as f32)
    } else {
        (x, y)
    };
    Ok([x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)])
}

/// The clockwise turn (degrees) a straighten request asks for. An
/// explicit "angle"/"degrees" wins (the big view's Angle); otherwise
/// the line is read through the window's own correction maths.
fn straighten_angle_deg(params: &Json, iw: u32, ih: u32) -> Result<f32, String> {
    for key in ["angle", "degrees"] {
        if let Some(v) = params.get(key) {
            let n = v.as_f64().ok_or_else(|| format!("straighten \"{key}\" must be a number of degrees"))?;
            if !n.is_finite() { return Err(format!("straighten \"{key}\" must be a finite number of degrees")); }
            return Ok(n as f32);
        }
    }
    let mode = straighten_mode_param(params)?;
    for key in ["line_angle", "line_degrees"] {
        if let Some(v) = params.get(key) {
            let n = v.as_f64().ok_or_else(|| format!("straighten \"{key}\" must be a number of degrees"))?;
            let norm = ((n as f32 % 180.0) + 180.0) % 180.0;
            return Ok(crate::straighten_correction_deg(norm, mode));
        }
    }
    if let (Some(p1), Some(p2)) = (params.get("p1"), params.get("p2")) {
        let a = parse_point(p1, iw, ih)?;
        let b = parse_point(p2, iw, ih)?;
        let psi = crate::straighten_line_deg(a, b, iw, ih);
        return Ok(crate::straighten_correction_deg(psi, mode));
    }
    if let Some(line) = params.get("line") {
        let nums: Vec<f64> = match line {
            Json::Arr(items) if items.len() == 4 => items.iter()
                .map(|v| v.as_f64().ok_or_else(|| "line entries must be numbers".to_string()))
                .collect::<Result<Vec<f64>, String>>()?,
            Json::Str(s) => {
                let parsed: Result<Vec<f64>, String> = s.split(',')
                    .map(|p| p.trim().parse::<f64>().map_err(|_| format!("bad line '{s}' (use x1,y1,x2,y2)")))
                    .collect();
                let v = parsed?;
                if v.len() != 4 { return Err(format!("bad line '{s}' (use x1,y1,x2,y2)")); }
                v
            }
            _ => return Err("straighten \"line\" must be [x1,y1,x2,y2] fractions 0..1".to_string()),
        };
        let a = parse_point(&Json::Arr(vec![jnum(nums[0]), jnum(nums[1])]), iw, ih)?;
        let b = parse_point(&Json::Arr(vec![jnum(nums[2]), jnum(nums[3])]), iw, ih)?;
        let psi = crate::straighten_line_deg(a, b, iw, ih);
        return Ok(crate::straighten_correction_deg(psi, mode));
    }
    Err("straighten needs \"angle\" (degrees clockwise), or \"line_angle\" with \"mode\", or the line ends \"p1\"/\"p2\", or \"line\":[x1,y1,x2,y2]".to_string())
}

fn rename_template(template: &str, index: u64, src: &Path) -> String {
    use chrono::Datelike as _;
    let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = src.extension().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let secs = fs::metadata(src).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0);
    let mut text = template
        .replace("{name}", &stem)
        .replace("{ext}", &ext)
        .replace("{n:03}", &format!("{index:03}"))
        .replace("{n:02}", &format!("{index:02}"))
        .replace("{n}", &index.to_string())
        .replace("{YYYY}", &format!("{}", dt.as_ref().map(|d| d.year()).unwrap_or(0)))
        .replace("{MM}", &format!("{:02}", dt.as_ref().map(|d| d.month()).unwrap_or(1)))
        .replace("{DD}", &format!("{:02}", dt.as_ref().map(|d| d.day()).unwrap_or(1)))
        .replace('*', &stem);
    // Each run of '#' becomes the counter padded to the run's width.
    let mut expanded = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '#' {
            let mut width = 1usize;
            while chars.peek() == Some(&'#') { chars.next(); width += 1; }
            expanded.push_str(&format!("{index:0width$}", width = width));
        } else {
            expanded.push(c);
        }
    }
    text = expanded;
    let (w, h) = image_dims(src);
    text.replace("{Width}", &w.to_string()).replace("{Height}", &h.to_string())
}

fn rename_images(params: &Json) -> Result<Json, String> {
    let raw = paths_from(params);
    if raw.is_empty() { return Err("rename needs at least one path".to_string()); }
    let (inputs, _missing) = expand_inputs(&raw, param_bool(params, "recursive"));
    let dry_run = param_bool(params, "dry_run");
    let start = params.get("start").and_then(|v| v.as_i64()).unwrap_or(1) as u64;
    let template = param_str(params, "template").map(|s| s.to_string())
        .or_else(|| param_str(params, "prefix").map(|p| format!("{p}*")));
    let template = match template {
        Some(t) => t,
        None => return Err("rename needs \"template\" (e.g. \"Photo_###\") or \"prefix\"".to_string()),
    };
    let mut items = Vec::new();
    for (i, src) in inputs.iter().enumerate() {
        let ext = src.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
        let new_stem = rename_template(&template, start + i as u64, src);
        let new_name = if ext.is_empty() { new_stem.clone() } else { format!("{new_stem}.{ext}") };
        let dst = src.parent().map(|p| p.join(&new_name)).unwrap_or_else(|| PathBuf::from(&new_name));
        if dry_run {
            items.push(result_item(src, Some(&dst), None));
            continue;
        }
        if dst == *src {
            items.push(result_item(src, Some(&dst), None));
            continue;
        }
        if dst.exists() {
            items.push(result_item(src, None, Some(format!("destination already exists: {}", dst.display()))));
            continue;
        }
        match fs::rename(src, &dst) {
            Ok(()) => {
                crate::descriptions::move_companions(src, &dst);
                items.push(result_item(src, Some(&dst), None));
            }
            Err(e) => items.push(result_item(src, None, Some(format!("cannot rename {}: {e}", src.display())))),
        }
    }
    Ok(op_result("thundercraft_rename_images", items, dry_run, vec![]))
}

fn copy_move_duplicate(tool: &str, params: &Json, mode: &str) -> Result<Json, String> {
    let raw = paths_from(params);
    if raw.is_empty() { return Err(format!("{tool} needs at least one path")); }
    let (inputs, _missing) = expand_inputs(&raw, param_bool(params, "recursive"));
    let dry_run = param_bool(params, "dry_run");
    let overwrite = param_bool(params, "overwrite");
    let dest_dir: Option<PathBuf> = if mode == "duplicate" {
        param_str(params, "out_dir").map(PathBuf::from)
    } else {
        param_str(params, "to").or_else(|| param_str(params, "to_folder"))
            .or_else(|| param_str(params, "out_dir"))
            .map(PathBuf::from)
    };
    if mode != "duplicate" && dest_dir.is_none() {
        return Err(format!("{tool} needs \"to\" (the destination folder)"));
    }
    let mut items = Vec::new();
    for src in &inputs {
        let dir = dest_dir.clone().unwrap_or_else(|| src.parent().map(|p| p.to_path_buf()).unwrap_or_default());
        let file_name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let mut dst = dir.join(&file_name);
        if mode == "duplicate" {
            let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let ext = src.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
            dst = dir.join(format!("{stem}_copy{ext}"));
        }
        if dst.exists() && !overwrite {
            dst = unique_path(dst);
        }
        if dry_run {
            items.push(result_item(src, Some(&dst), None));
            continue;
        }
        let attempt = (|| -> Result<PathBuf, String> {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
            let done = match mode {
                "copy" => {
                    fs::copy(src, &dst).map_err(|e| format!("cannot copy {}: {e}", src.display()))?;
                    crate::descriptions::copy_companions(src, &dst);
                    dst.clone()
                }
                "move" => {
                    fs::rename(src, &dst).or_else(|_| fs::copy(src, &dst).and_then(|_| fs::remove_file(src))).map_err(|e| format!("cannot move {}: {e}", src.display()))?;
                    crate::descriptions::move_companions(src, &dst);
                    dst.clone()
                }
                _ => {
                    fs::copy(src, &dst).map_err(|e| format!("cannot duplicate {}: {e}", src.display()))?;
                    crate::descriptions::copy_companions(src, &dst);
                    dst.clone()
                }
            };
            Ok(done)
        })();
        match attempt {
            Ok(done) => items.push(result_item(src, Some(&done), None)),
            Err(e) => items.push(result_item(src, None, Some(e))),
        }
    }
    Ok(op_result(tool, items, dry_run, vec![]))
}

fn param_plan_id(params: &Json) -> Option<String> {
    param_str(params, "plan_id").map(|value| value.to_string())
}

fn stable_photo_plan_id(kind: &str, left: &str, right: &str, rows: usize) -> String {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let seed = format!("{kind}|{left}|{right}|{rows}|{nonce}");
    let mut hash = 2166136261u32;
    for byte in seed.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(16777619);
    }
    format!("{kind}-{hash:08x}")
}

fn sync_action_json(action: &crate::photo_sync::SyncAction) -> Json {
        jobj(vec![
            ("kind", jstr(match action.kind {
                crate::photo_sync::SyncActionKind::Copy => "copy",
                crate::photo_sync::SyncActionKind::Overwrite => "overwrite",
                crate::photo_sync::SyncActionKind::QuarantineDelete => "quarantine-delete",
            })),
            ("source", action.source.as_ref().map(|p| jstr(p.display().to_string())).unwrap_or(Json::Null)),
            ("destination", jstr(action.destination.display().to_string())),
            ("relative_path", jstr(action.relative_path.clone())),
            ("expected_hash", action.expected_hash.as_ref().map(|v| jstr(v.clone())).unwrap_or(Json::Null)),
            ("destination_hash", action.destination_hash.as_ref().map(|v| jstr(v.clone())).unwrap_or(Json::Null)),
        ])
    }

fn sync_item_json(item: &Option<crate::photo_library::ScanItem>) -> Json {
        match item {
            Some(item) => jobj(vec![
                ("path", jstr(item.path.display().to_string())), ("size", jnum(item.file_size as f64)),
                ("modified_nanos", jnum(item.modified_nanos as f64)), ("hash", jstr(item.file_hash.clone())),
            ]),
            None => Json::Null,
        }
}

fn sync_photos(params: &Json) -> Result<Json, String> {
    let left = param_str(params, "left").or_else(|| param_str(params, "left_folder"))
        .ok_or("sync_photos needs \"left\"")?;
    let right = param_str(params, "right").or_else(|| param_str(params, "right_folder"))
        .ok_or("sync_photos needs \"right\"")?;
    let left = PathBuf::from(left);
    let right = PathBuf::from(right);
    if left == right {
        return Err("sync roots must be different".to_string());
    }
    let cache = crate::cache_db::PhotoCache::open_default().ok();
    let left_scope = crate::photo_library::ScanScope::new(vec![left.clone()], Vec::new())?;
    let right_scope = crate::photo_library::ScanScope::new(vec![right.clone()], Vec::new())?;
    let left_scan = crate::photo_library::scan_roots(&left_scope, cache.as_ref())?;
    let right_scan = crate::photo_library::scan_roots(&right_scope, cache.as_ref())?;
    if let Some(cache) = &cache {
        let scope_key = format!("sync:{}|{}", left.display(), right.display());
        if let Ok(snapshot) = cache.create_library_snapshot(&scope_key) {
            let observations: Vec<crate::cache_db::LibraryObservation> = left_scan.items.iter()
                .chain(right_scan.items.iter())
                .map(|item| item.observation(snapshot))
                .collect();
            let _ = cache.save_library_observations(snapshot, &observations);
        }
    }
    let mode = if param_str(params, "mode").unwrap_or("review").eq_ignore_ascii_case("mirror") {
        crate::photo_sync::SyncMode::Mirror
    } else {
        crate::photo_sync::SyncMode::Review
    };
    let plan = crate::photo_sync::build_sync_plan(&left, &right, &left_scan, &right_scan, mode)?;
    let actions = crate::photo_sync::plan_sync_actions(&plan);
    let plan_id = stable_photo_plan_id("sync", &left.display().to_string(), &right.display().to_string(), plan.rows.len());

    let mut row_items = Vec::new();
    let mut action_items = Vec::new();
    for row in &plan.rows {
        let display_path = row.left_photo.as_ref().and_then(|item| item.path.strip_prefix(&left).ok())
            .or_else(|| row.right_photo.as_ref().and_then(|item| item.path.strip_prefix(&right).ok()))
            .or_else(|| row.left_sidecar.as_ref().and_then(|item| item.path.strip_prefix(&left).ok()))
            .or_else(|| row.right_sidecar.as_ref().and_then(|item| item.path.strip_prefix(&right).ok()))
            .map(|p| p.display().to_string()).unwrap_or_else(|| row.relative_path.clone());
        let mut options = Vec::new();
        for (name, decision) in [("left", crate::photo_sync::direction_for(row, crate::photo_sync::SyncSide::Left)),
            ("right", crate::photo_sync::direction_for(row, crate::photo_sync::SyncSide::Right))] {
            if let Some(decision) = decision {
                let mut single = crate::photo_sync::SyncPlan {
                    left_root: plan.left_root.clone(), right_root: plan.right_root.clone(), mode: plan.mode,
                    rows: vec![row.clone()], decisions: BTreeMap::new(),
                };
                single.decisions.insert(row.relative_path.clone(), decision);
                let actions = crate::photo_sync::plan_sync_actions(&single);
                options.push((name, Json::Arr(actions.iter().map(sync_action_json).collect())));
            }
        }
        row_items.push(jobj(vec![
            ("relative_path", jstr(row.relative_path.clone())),
            ("display_path", jstr(display_path)),
            ("status", jstr(format!("{:?}", row.status))),
            ("missing_evidence", jstr(format!("{:?}", row.missing_evidence))),
            ("left_photo", sync_item_json(&row.left_photo)), ("right_photo", sync_item_json(&row.right_photo)),
            ("left_sidecar", sync_item_json(&row.left_sidecar)), ("right_sidecar", sync_item_json(&row.right_sidecar)),
            ("options", jobj(options)),
        ]));
    }
    for (action_index, action) in actions.iter().enumerate() {
        action_items.push(jobj(vec![
            ("action_id", jstr(format!("{action_index}"))),
            ("kind", jstr(match action.kind {
                crate::photo_sync::SyncActionKind::Copy => "copy",
                crate::photo_sync::SyncActionKind::Overwrite => "overwrite",
                crate::photo_sync::SyncActionKind::QuarantineDelete => "quarantine-delete",
            })),
            ("source", action.source.as_ref().map(|path| jstr(path.display().to_string())).unwrap_or(Json::Null)),
            ("destination", jstr(action.destination.display().to_string())),
            ("relative_path", jstr(action.relative_path.clone())),
            ("expected_hash", action.expected_hash.as_ref().map(|hash| jstr(hash.clone())).unwrap_or(Json::Null)),
            ("destination_hash", action.destination_hash.as_ref().map(|hash| jstr(hash.clone())).unwrap_or(Json::Null)),
        ]));
    }

    let registry_entry = jobj(vec![
        ("kind", jstr("sync")),
        ("plan_id", jstr(plan_id.clone())),
        ("mode", jstr(if mode == crate::photo_sync::SyncMode::Mirror { "mirror" } else { "review" })),
        ("left", jstr(left.display().to_string())),
        ("right", jstr(right.display().to_string())),
        ("actions", Json::Arr(action_items.clone())),
        ("rows", Json::Arr(row_items.clone())),
    ]);
    if let Ok(mut registry) = photo_plan_registry().lock() {
        registry.insert(plan_id.clone(), registry_entry.clone());
    }
    if let Some(cache) = &cache {
        let payload = registry_entry.to_compact();
        let _ = cache.save_library_plan(
            &plan_id,
            "sync",
            &format!("sync:{}|{}", left.display(), right.display()),
            &payload,
        );
    }

    Ok(jobj(vec![
        ("tool", jstr("thundercraft_sync_photos")),
        ("plan_id", jstr(plan_id)),
        ("mode", jstr(if mode == crate::photo_sync::SyncMode::Mirror { "mirror" } else { "review" })),
        ("left", jstr(left.display().to_string())),
        ("right", jstr(right.display().to_string())),
        ("count", jnum(plan.rows.len() as f64)),
        ("scanned", jnum((left_scan.items.len() + right_scan.items.len()) as f64)),
        ("actions_count", jnum(actions.len() as f64)),
        ("rows", Json::Arr(row_items)),
        ("actions", Json::Arr(action_items)),
        ("issues", Json::Arr(left_scan.issues.iter().chain(right_scan.issues.iter())
            .map(|issue| jstr(format!("{}: {}", issue.path.display(), issue.message))).collect())),
    ]))
}

fn find_duplicates(params: &Json) -> Result<Json, String> {
    let folder = param_str(params, "folder").or_else(|| param_str(params, "path"))
        .ok_or("find_duplicates needs \"folder\"")?;
    let root = PathBuf::from(folder);
    let protected = param_str(params, "protected_folder").map(PathBuf::from).into_iter().collect();
    let scope = crate::photo_library::ScanScope::new(vec![root.clone()], protected)?;
    let cache = crate::cache_db::PhotoCache::open_default().ok();
    let scan = crate::photo_library::scan_roots_for_duplicates(&scope, cache.as_ref())?;
    if let Some(cache) = &cache {
        let scope_key = format!("duplicates:{}", root.display());
        if let Ok(snapshot) = cache.create_library_snapshot(&scope_key) {
            let observations: Vec<crate::cache_db::LibraryObservation> = scan.items.iter()
                .map(|item| item.observation(snapshot))
                .collect();
            let _ = cache.save_library_observations(snapshot, &observations);
        }
    }

    let roots = if let Some(cache) = &cache {
        cache.library_roots().unwrap_or_default()
    } else { Vec::new() };
    let links = if let Some(cache) = &cache {
        cache.backup_links().unwrap_or_default()
    } else { Vec::new() };
    let protected_folders = if let Some(cache) = &cache {
        cache.protected_library_folders().unwrap_or_default()
    } else { Vec::new() };
    let groups = crate::photo_duplicates::find_exact_duplicates(
        &scan,
        &roots,
        &links,
        &protected_folders,
    );
    let coverage_items = crate::photo_duplicates::find_backup_coverage(&scan, &roots, &links)
        .iter()
        .take(500)
        .map(|coverage| jobj(vec![
            ("source", jstr(coverage.source.display().to_string())),
            ("counterpart", coverage.counterpart.as_ref()
                .map(|path| jstr(path.display().to_string()))
                .unwrap_or(Json::Null)),
            ("status", jstr(format!("{:?}", coverage.status))),
        ]))
        .collect::<Vec<_>>();
    let plan_id = stable_photo_plan_id("duplicates", &root.display().to_string(), "", groups.len());

    let mut group_items = Vec::new();
    for group in &groups {
        let members = group.members.iter().map(|member| jobj(vec![
            ("path", jstr(member.path.display().to_string())),
            ("policy", jstr(format!("{:?}", member.policy))),
            ("sidecar", member.sidecar.as_ref()
                .map(|sidecar| jstr(sidecar.path.display().to_string()))
                .unwrap_or(Json::Null)),
        ])).collect();
        group_items.push(jobj(vec![
            ("file_hash", jstr(group.file_hash.clone())),
            ("members", Json::Arr(members)),
        ]));
    }
    let registry_entry = jobj(vec![
        ("kind", jstr("duplicates")),
        ("plan_id", jstr(plan_id.clone())),
        ("folder", jstr(root.display().to_string())),
        ("groups", Json::Arr(group_items.clone())),
    ]);
    if let Ok(mut registry) = photo_plan_registry().lock() {
        registry.insert(plan_id.clone(), registry_entry.clone());
    }
    if let Some(cache) = &cache {
        let payload = registry_entry.to_compact();
        let _ = cache.save_library_plan(
            &plan_id,
            "duplicates",
            &format!("duplicates:{}", root.display()),
            &payload,
        );
    }
    Ok(jobj(vec![
        ("tool", jstr("thundercraft_find_duplicates")),
        ("plan_id", jstr(plan_id)),
        ("folder", jstr(root.display().to_string())),
        ("count", jnum(groups.len() as f64)),
        ("groups", Json::Arr(group_items)),
        ("backup_coverage", Json::Arr(coverage_items)),
        ("issues", Json::Arr(scan.issues.iter()
            .map(|issue| jstr(format!("{}: {}", issue.path.display(), issue.message))).collect())),
    ]))
}

fn apply_photo_plan(params: &Json) -> Result<Json, String> {
    let plan_id = param_plan_id(params).ok_or("apply_photo_plan needs \"plan_id\"")?;
    let confirmed = param_bool(params, "confirm") || param_bool(params, "yes");
    if !confirmed {
        return Err("refusing to apply a photo plan without confirmation: pass \"confirm\": true".to_string());
    }
    let registry_entry = if let Some(entry) = photo_plan_registry().lock()
        .ok()
        .and_then(|registry| registry.get(&plan_id).cloned())
    {
        entry
    } else if let Some(cache) = crate::cache_db::PhotoCache::open_default().ok() {
        cache.load_library_plan(&plan_id)?
            .and_then(|(_, _, payload)| parse_json(&payload).ok())
            .ok_or_else(|| format!("photo plan is unknown or stale: {plan_id}"))?
    } else {
        return Err(format!("photo plan is unknown or stale: {plan_id}"));
    };
    let kind = registry_entry.get("kind").and_then(|value| value.as_str()).unwrap_or("");
    match kind {
        "sync" => {
            let action_values = registry_entry.get("actions").and_then(|value| value.as_arr())
                .ok_or("sync plan has no actions")?;
            let explicit = params.get("decisions").and_then(|v| match v { Json::Obj(pairs) => Some(pairs), _ => None });
            let mut selected_actions = Vec::new();
            if let Some(decisions) = explicit {
                let rows = registry_entry.get("rows").and_then(|v| v.as_arr()).ok_or("plan has no review rows")?;
                for (key, value) in decisions {
                    let direction = value.as_str().unwrap_or("");
                    if direction == "keep" || direction == "clear" { continue; }
                    let row = rows.iter().find(|r| r.get("relative_path").and_then(|v| v.as_str()) == Some(key.as_str()))
                        .ok_or_else(|| format!("unknown decision row: {key}"))?;
                    let options = row.get("options").ok_or("row has no action options")?;
                    let values = options.get(direction).and_then(|v| v.as_arr()).ok_or_else(|| format!("unknown direction: {direction}"))?;
                    selected_actions.extend(values.iter().cloned());
                }
            }
            let action_values = if explicit.is_some() { &selected_actions } else { action_values };
            let mut actions = Vec::new();
            for value in action_values {
                let action_id = value.get("action_id").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(action_ids) = params.get("action_ids").and_then(|v| v.as_arr()) {
                    let selected: HashSet<String> = action_ids.iter().filter_map(|v| v.as_str()).map(|v| v.to_string()).collect();
                    if !selected.is_empty() && !selected.contains(action_id) {
                        continue;
                    }
                }
                let kind = match value.get("kind").and_then(|v| v.as_str()).unwrap_or("") {
                    "copy" => crate::photo_sync::SyncActionKind::Copy,
                    "overwrite" => crate::photo_sync::SyncActionKind::Overwrite,
                    "quarantine-delete" => crate::photo_sync::SyncActionKind::QuarantineDelete,
                    other => return Err(format!("unknown sync action kind: {other}")),
                };
                let source = value.get("source").and_then(|v| v.as_str()).map(PathBuf::from);
                let destination = value.get("destination").and_then(|v| v.as_str())
                    .map(PathBuf::from)
                    .ok_or("sync action needs a destination")?;
                let relative_path = value.get("relative_path").and_then(|v| v.as_str())
                    .unwrap_or("").to_string();
                let expected_hash = value.get("expected_hash").and_then(|v| v.as_str()).map(|v| v.to_string());
                let destination_hash = value.get("destination_hash").and_then(|v| v.as_str()).map(|v| v.to_string());
                actions.push(crate::photo_sync::SyncAction {
                    kind,
                    source,
                    destination,
                    relative_path,
                    expected_hash,
                    destination_hash,
                });
            }
            let left = registry_entry.get("left").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let right = registry_entry.get("right").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mode = if registry_entry.get("mode").and_then(|v| v.as_str()) == Some("mirror") {
                crate::photo_sync::SyncMode::Mirror
            } else {
                crate::photo_sync::SyncMode::Review
            };
            let plan = crate::photo_sync::SyncPlan {
                left_root: PathBuf::from(left),
                right_root: PathBuf::from(right),
                mode,
                rows: Vec::new(),
                decisions: BTreeMap::new(),
            };
            let cache = crate::cache_db::PhotoCache::open_default().ok();
            let report = crate::photo_safety::apply_sync_plan(&plan, &actions, cache.as_ref(), true);
            let results: Vec<Json> = report.results.iter().map(|result| {
                let relative_path = actions.get(result.action_index)
                    .map(|action| action.relative_path.clone())
                    .unwrap_or_default();
                jobj(vec![
                    ("relative_path", jstr(relative_path)),
                    ("status", jstr(result.status.clone())),
                    ("message", jstr(result.message.clone())),
                ])
            }).collect();
            Ok(jobj(vec![
                ("tool", jstr("thundercraft_apply_photo_plan")),
                ("plan_id", jstr(plan_id)),
                ("completed", jnum(report.completed as f64)),
                ("failed", jnum(report.failed as f64)),
                ("skipped", jnum(report.skipped as f64)),
                ("results", Json::Arr(results)),
            ]))
        }
        "duplicates" => {
            let keeper = param_str(params, "keeper")
                .ok_or("duplicate plan apply needs \"keeper\"")?;
            let mut removals: Vec<PathBuf> = Vec::new();
            if let Some(array) = params.get("removals").and_then(|v| v.as_arr()) {
                removals.extend(array.iter().filter_map(|v| v.as_str()).map(PathBuf::from));
            }
            if let Some(singular) = param_str(params, "removal") {
                removals.push(PathBuf::from(singular));
            }
            if let Some(action_ids) = params.get("action_ids").and_then(|v| v.as_arr()) {
                removals.extend(action_ids.iter().filter_map(|v| v.as_str()).map(PathBuf::from));
            }
            if removals.is_empty() {
                return Err("duplicate plan apply needs explicit removal paths".to_string());
            }
            removals.sort();
            removals.dedup();

            let wanted_hash = param_str(params, "file_hash");
            let groups = registry_entry.get("groups").and_then(|v| v.as_arr())
                .ok_or("duplicate plan has no groups")?;
            let mut selected_group: Option<crate::photo_duplicates::DuplicateGroup> = None;
            for group_value in groups {
                let file_hash = group_value.get("file_hash").and_then(|v| v.as_str()).unwrap_or("");
                if wanted_hash.is_some() && wanted_hash != Some(file_hash) {
                    continue;
                }
                let mut members = Vec::new();
                if let Some(member_values) = group_value.get("members").and_then(|v| v.as_arr()) {
                    for member_value in member_values {
                        let path = member_value.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        if path.is_empty() { continue; }
                        let path = PathBuf::from(path);
                        let policy = match member_value.get("policy").and_then(|v| v.as_str()).unwrap_or("Eligible") {
                            "ProtectedBackup" => crate::photo_duplicates::DuplicatePolicy::ProtectedBackup,
                            "ProtectedFolder" => crate::photo_duplicates::DuplicatePolicy::ProtectedFolder,
                            "ProtectedBoth" => crate::photo_duplicates::DuplicatePolicy::ProtectedBoth,
                            _ => crate::photo_duplicates::DuplicatePolicy::Eligible,
                        };
                        let sidecar = member_value.get("sidecar").and_then(|v| v.as_str()).map(PathBuf::from)
                            .map(|sidecar_path| crate::photo_library::ScanItem {
                                path: sidecar_path.clone(),
                                root_path: path.parent().unwrap_or(Path::new("")).to_path_buf(),
                                root_key: crate::cache_db::norm_key(&path.display().to_string()),
                                relative_path: sidecar_path.file_name().unwrap_or_default().to_string_lossy().to_string(),
                                kind: crate::photo_library::ScanItemKind::Sidecar,
                                file_hash: String::new(),
                                file_size: 0,
                                modified_nanos: 0,
                            });
                        let fingerprint = crate::photo_library::fingerprint_file(
                            &path,
                            crate::photo_library::ScanItemKind::Photo,
                            None,
                        );
                        members.push(crate::photo_duplicates::DuplicateMember {
                            path: path.clone(),
                            root_key: crate::cache_db::norm_key(&path.display().to_string()),
                            relative_path: path.file_name().unwrap_or_default().to_string_lossy().to_string(),
                            file_hash: file_hash.to_string(),
                            file_size: fingerprint.as_ref().map(|value| value.file_size).unwrap_or(0),
                            modified_nanos: fingerprint.as_ref().map(|value| value.modified_nanos).unwrap_or(0),
                            sidecar,
                            policy,
                        });
                    }
                }
                if !members.is_empty() {
                    selected_group = Some(crate::photo_duplicates::DuplicateGroup {
                        file_hash: file_hash.to_string(),
                        members,
                    });
                    break;
                }
            }
            let group = selected_group.ok_or("duplicate plan has no matching file hash group")?;
            let mut plan = crate::photo_duplicates::plan_duplicate_removal(
                &group,
                &PathBuf::from(keeper),
                &removals,
                param_bool(params, "protected_opt_in"),
            )?;
            crate::photo_duplicates::add_explicit_sidecar_removals(&mut plan, &group)?;
            // An explicit list replaces the calculated one; when the caller
            // gives none, the calculated sidecars still go with their photo.
            if let Some(values) = params.get("sidecar_removals").and_then(|v| v.as_arr()) {
                plan.sidecar_removals = values.iter()
                    .filter_map(|value| value.as_str())
                    .map(PathBuf::from)
                    .collect();
            }
            let cache = crate::cache_db::PhotoCache::open_default().ok();
            let report = crate::photo_duplicates::apply_duplicate_removal(&plan, &group, cache.as_ref(), true);
            let results: Vec<Json> = report.results.iter().map(|result| jobj(vec![
                ("destination", jstr(result.destination.display().to_string())),
                ("status", jstr(result.status.clone())),
                ("message", jstr(result.message.clone())),
            ])).collect();
            Ok(jobj(vec![
                ("tool", jstr("thundercraft_apply_photo_plan")),
                ("plan_id", jstr(plan_id)),
                ("completed", jnum(report.completed as f64)),
                ("failed", jnum(report.failed as f64)),
                ("skipped", jnum(report.skipped as f64)),
                ("results", Json::Arr(results)),
            ]))
        }
        other => Err(format!("unknown photo plan kind: {other}")),
    }
}

fn delete_images(params: &Json) -> Result<Json, String> {
    let raw = paths_from(params);
    if raw.is_empty() { return Err("delete needs at least one path".to_string()); }
    if !param_bool(params, "confirm") && !param_bool(params, "yes") {
        return Err("refusing to delete without confirmation: pass \"confirm\": true (CLI: --yes)".to_string());
    }
    let (inputs, _missing) = expand_inputs(&raw, param_bool(params, "recursive"));
    let dry_run = param_bool(params, "dry_run");
    let mut items = Vec::new();
    for src in &inputs {
        if src.is_dir() {
            items.push(result_item(src, None, Some("refusing to delete a folder".to_string())));
            continue;
        }
        if dry_run {
            items.push(result_item(src, Some(src), None));
            continue;
        }
        match fs::remove_file(src) {
            Ok(()) => {
                crate::descriptions::remove_companions(src);
                items.push(result_item(src, Some(src), None));
            }
            Err(e) => items.push(result_item(src, None, Some(format!("cannot delete {}: {e}", src.display())))),
        }
    }
    Ok(op_result("thundercraft_delete_images", items, dry_run, vec![]))
}

fn normalize_tool_name(name: &str) -> String {
    let short = name.strip_prefix("thundercraft_").unwrap_or(name);
    match short {
        "list" | "list_folder" => "thundercraft_list_folder".to_string(),
        "search" | "search_images" | "search_photos" | "query" => "thundercraft_search_images".to_string(),
        "info" | "get_info" => "thundercraft_get_info".to_string(),
        "rotate" => "thundercraft_rotate_images".to_string(),
        "flip" | "mirror" => "thundercraft_flip_images".to_string(),
        "resize" => "thundercraft_resize_images".to_string(),
        "smart-resize" | "smart_resize" | "smart-shrink" | "smart_shrink" | "shrink" => "thundercraft_smart_resize_images".to_string(),
        "convert" => "thundercraft_convert_images".to_string(),
        "crop" | "crop_images" => "thundercraft_crop_images".to_string(),
        "straighten" | "straighten_images" => "thundercraft_straighten_images".to_string(),
        "rename" => "thundercraft_rename_images".to_string(),
        "copy" => "thundercraft_copy_images".to_string(),
        "move" => "thundercraft_move_images".to_string(),
        "duplicate" => "thundercraft_duplicate_images".to_string(),
        "delete" => "thundercraft_delete_images".to_string(),
        "sync" | "sync_photos" => "thundercraft_sync_photos".to_string(),
        "duplicates" | "find_duplicates" => "thundercraft_find_duplicates".to_string(),
        "apply-photo-plan" | "apply_photo_plan" => "thundercraft_apply_photo_plan".to_string(),
        "batch" | "batch_actions" => "thundercraft_batch_actions".to_string(),
        "status" | "server_info" => "thundercraft_server_info".to_string(),
        other => format!("thundercraft_{other}"),
    }
}

/// Run one automation tool by full or short name. This is the single
/// engine behind the CLI, `run`/`batch`, the MCP server and `--control`.
pub fn execute_tool(name: &str, params: &Json) -> Result<Json, String> {
    let tool = normalize_tool_name(name);
    match tool.as_str() {
        "thundercraft_list_folder" => {
            let folder = param_str(params, "folder").or_else(|| param_str(params, "path"))
                .or_else(|| param_str(params, "in"))
                .ok_or("list_folder needs \"folder\"")?;
            // The same shared filter as `search`: with no filter
            // parameters this is the plain folder listing exactly
            // as before; query/date/place/size/people/quality
            // parameters (and limit/offset, location sort) narrow
            // it through `list_folder_filtered`.
            let mut filter = filter_from_params(params)?;
            filter.folder = None; // the walk itself is the scope
            filter.recursive = param_bool(params, "recursive");
            let faces_db = faces_db_path(params);
            list_folder_filtered(Path::new(folder), param_bool(params, "include_all"),
                &filter, faces_db.as_deref(), false)
        }
        "thundercraft_search_images" => search_images(params),
        "thundercraft_get_info" => {
            let raw = paths_from(params);
            if raw.is_empty() { return Err("get_info needs \"path\" or \"paths\"".to_string()); }
            let items: Vec<Json> = raw.iter().map(|s| info_for(Path::new(s))).collect();
            Ok(jobj(vec![
                ("tool", jstr("thundercraft_get_info")),
                ("count", jnum(items.len() as f64)),
                ("items", Json::Arr(items)),
            ]))
        }
        "thundercraft_rotate_images" => transform_images(&tool, params, "rotate"),
        "thundercraft_flip_images" => {
            let mut p = params.clone();
            if name.contains("mirror") && p.get("axis").is_none() { p.set("axis", jstr("horizontal")); }
            transform_images(&tool, &p, "flip")
        }
        "thundercraft_resize_images" => transform_images(&tool, params, "resize"),
        "thundercraft_smart_resize_images" => smart_resize_images(params),
        "thundercraft_convert_images" => transform_images(&tool, params, "convert"),
        "thundercraft_crop_images" => transform_images(&tool, params, "crop"),
        "thundercraft_straighten_images" => transform_images(&tool, params, "straighten"),
        "thundercraft_rename_images" => rename_images(params),
        "thundercraft_copy_images" => copy_move_duplicate(&tool, params, "copy"),
        "thundercraft_move_images" => copy_move_duplicate(&tool, params, "move"),
        "thundercraft_duplicate_images" => copy_move_duplicate(&tool, params, "duplicate"),
        "thundercraft_delete_images" => delete_images(params),
        "thundercraft_sync_photos" => sync_photos(params),
        "thundercraft_find_duplicates" => find_duplicates(params),
        "thundercraft_apply_photo_plan" => apply_photo_plan(params),
        "thundercraft_batch_actions" => batch_actions(params),
        "thundercraft_server_info" => Ok(server_info()),
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn batch_actions(params: &Json) -> Result<Json, String> {
    let folder = param_str(params, "folder").or_else(|| param_str(params, "in"))
        .ok_or("batch needs \"folder\" (the input folder)")?;
    // The shared search filter applies here too: a batch given
    // e.g. "query": "church taken:2020" (or min_width, city,
    // people, …) runs only on the matching images in the folder.
    let mut filter = filter_from_params(params)?;
    filter.folder = None; // the walk itself is the scope
    filter.recursive = param_bool(params, "recursive");
    let faces_db = faces_db_path(params);
    let listing = list_folder_filtered(Path::new(folder), false, &filter, faces_db.as_deref(), true)?;
    let files: Vec<String> = listing.get("items").and_then(|v| v.as_arr())
        .map(|items| items.iter().filter(|i| i.get("type").and_then(|v| v.as_str()) == Some("image"))
            .filter_map(|i| i.get("path").and_then(|v| v.as_str()).map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let actions = params.get("actions").and_then(|v| v.as_arr())
        .ok_or("batch needs \"actions\": [{\"cmd\":\"rotate\",\"params\":{…}}, …]")?
        .clone();
    let out_dir = param_str(params, "out_dir").or_else(|| param_str(params, "out")).map(|s| s.to_string());
    let in_place_everywhere = param_bool(params, "in_place");
    let mut all_items: Vec<Json> = Vec::new();
    for file in &files {
        let mut current = file.clone();
        for (idx, action) in actions.iter().enumerate() {
            let cmd = action.get("cmd").or_else(|| action.get("tool")).or_else(|| action.get("op"))
                .and_then(|v| v.as_str()).unwrap_or_default();
            if cmd.is_empty() { return Err("each batch action needs a \"cmd\"".to_string()); }
            let mut step_params = action.get("params").cloned().unwrap_or_else(|| {
                // Flat form: {"cmd":"rotate","degrees":90}.
                let mut pairs: Vec<(String, Json)> = Vec::new();
                if let Json::Obj(all) = action {
                    for (k, v) in all {
                        if k != "cmd" && k != "tool" && k != "op" && k != "params" {
                            pairs.push((k.clone(), v.clone()));
                        }
                    }
                }
                Json::Obj(pairs)
            });
            step_params.set("paths", Json::Arr(vec![jstr(current.clone())]));
            if idx == 0 {
                if let Some(dir) = &out_dir { step_params.set("out_dir", jstr(dir.clone())); }
                if in_place_everywhere { step_params.set("in_place", Json::Bool(true)); }
            } else if step_params.get("out_dir").is_none() && step_params.get("out").is_none() && !param_bool(&step_params, "in_place") {
                step_params.set("in_place", Json::Bool(true));
            }
            match execute_tool(cmd, &step_params) {
                Ok(res) => {
                    if let Some(items) = res.get("items").and_then(|v| v.as_arr()) {
                        for item in items {
                            all_items.push(item.clone());
                            if let Some(out) = item.get("output").and_then(|v| v.as_str()) {
                                if item.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                    current = out.to_string();
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    all_items.push(result_item(Path::new(&current), None, Some(format!("action '{cmd}': {e}"))));
                    break;
                }
            }
        }
    }
    Ok(op_result("thundercraft_batch_actions", all_items, false, vec![
        ("folder", jstr(folder.to_string())),
        ("actions", jnum(actions.len() as f64)),
    ]))
}

pub fn server_info() -> Json {
    jobj(vec![
        ("server", jstr("thundercraft")),
        ("title", jstr("ThunderCraft Photo Manager")),
        ("version", jstr(VERSION)),
        ("transports", Json::Arr(vec![jstr("stdio"), jstr("http"), jstr("cli")])),
        ("tools", Json::Arr(tool_defs().iter().map(|t| t.get("name").cloned().unwrap_or(Json::Null)).collect())),
        // Search: the same filter everywhere (window, CLI, MCP).
        // The CLI needs no server running — `thundercraft --cli
        // search … --json` answers from the database below, which
        // is how CoraCortex queries instead of ingesting a copy.
        ("search", jobj(vec![
            ("sources", Json::Arr(vec![jstr("database"), jstr("folder")])),
            ("database_path", jstr(crate::cache_db::default_db_path().display().to_string())),
            ("filters", Json::Arr(vec![
                jstr("query (plain words + blurry/subjectless/has-description/skin-tone words)"),
                jstr("taken_from/taken_to, modified_from/modified_to (YYYY, YYYY-MM, YYYY-MM-DD or a Unix timestamp)"),
                jstr("city, province, country, place; lat+lon+radius_km; min/max lat/lon box; has_gps"),
                jstr("min_size/max_size, min/max width/height, extensions"),
                jstr("people (confirmed face names), blurry_min, subjectless_min, has_description, orientation"),
            ])),
            ("sorts", Json::Arr(crate::search::SORT_KINDS.iter().map(|s| jstr(*s)).collect())),
            ("paging", jstr("limit + offset; the result's \"total\" counts every match")),
        ])),
    ])
}

// ---------------------------------------------------------------------
// Tool catalogue (MCP tools/list, CLI `tools`, control channel)
// ---------------------------------------------------------------------

fn schema(props: Vec<(&str, Json)>, required: &[&str]) -> Json {
    let mut pairs = vec![("type", jstr("object"))];
    pairs.push(("properties", Json::Obj(props.into_iter().map(|(k, v)| (k.to_string(), v)).collect())));
    if !required.is_empty() {
        pairs.push(("required", Json::Arr(required.iter().map(|r| jstr(*r)).collect())));
    }
    pairs.push(("additionalProperties", Json::Bool(false)));
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
fn p_str(desc: &str) -> Json { jobj(vec![("type", jstr("string")), ("description", jstr(desc))] ) }
fn p_int(desc: &str) -> Json { jobj(vec![("type", jstr("integer")), ("description", jstr(desc))] ) }
fn p_num(desc: &str) -> Json { jobj(vec![("type", jstr("number")), ("description", jstr(desc))] ) }
fn p_bool(desc: &str) -> Json { jobj(vec![("type", jstr("boolean")), ("description", jstr(desc))] ) }
fn p_paths(desc: &str) -> Json {
    jobj(vec![
        ("type", jstr("array")),
        ("items", jobj(vec![("type", jstr("string"))])),
        ("description", jstr(desc)),
    ])
}
fn p_enum(values: &[&str], desc: &str) -> Json {
    jobj(vec![
        ("type", jstr("string")),
        ("enum", Json::Arr(values.iter().map(|v| jstr(*v)).collect())),
        ("description", jstr(desc)),
    ])
}
fn p_common_out() -> Vec<(&'static str, Json)> {
    vec![
        ("out_dir", p_str("Folder for the new files (default: alongside each source, with a suffix; originals are kept)")),
        ("out", p_str("Output file (single input) or output folder (several inputs)")),
        ("in_place", p_bool("Replace the original files instead of writing new ones (default false)")),
        ("dry_run", p_bool("Report what would happen without changing any file (default false)")),
    ]
}
fn tool(name: &str, desc: &str, schema: Json, read_only: bool, destructive: bool) -> Json {
    jobj(vec![
        ("name", jstr(name)),
        ("title", jstr(name.strip_prefix("thundercraft_").unwrap_or(name).replace('_', " "))),
        ("description", jstr(desc)),
        ("inputSchema", schema),
        ("annotations", jobj(vec![
            ("readOnlyHint", Json::Bool(read_only)),
            ("destructiveHint", Json::Bool(destructive)),
            ("idempotentHint", Json::Bool(read_only)),
            ("openWorldHint", Json::Bool(false)),
        ])),
    ])
}

/// The shared search-filter fields every search surface accepts
/// (window words as parameters, CLI flags, MCP fields). `list`
/// and `search` both take all of these.
fn search_filter_props() -> Vec<(&'static str, Json)> {
    vec![
        ("query", p_str("Search words, as in the window's Search box: plain name/description words plus blurry, blurry:8, subjectless, has-description, deep-skin, ext:jpg, taken:2020, taken:>=2020-01-01, city:Toronto, person:Jane_Doe, near:43.65,-79.38, radius:10km, min-width:1920")),
        ("extensions", jobj(vec![("type", jstr("array")), ("items", jobj(vec![("type", jstr("string"))])), ("description", jstr("File extensions to keep, e.g. [\"jpg\", \"png\"] (also accepted as one string: \"extension\"/\"ext\"/\"type\""))])),
        ("taken_from", p_str("Taken on/after this date: YYYY, YYYY-MM, YYYY-MM-DD, an ISO date-time or a Unix timestamp")),
        ("taken_to", p_str("Taken on/before this date (a bare day/month/year covers the whole period)")),
        ("modified_from", p_str("Modified on/after this date (same formats as taken_from)")),
        ("modified_to", p_str("Modified on/before this date (same formats as taken_to)")),
        ("min_size", p_int("Smallest file size in bytes (a string like \"1MB\" also works on the CLI)")),
        ("max_size", p_int("Largest file size in bytes")),
        ("min_width", p_int("Smallest width in pixels")),
        ("max_width", p_int("Largest width in pixels")),
        ("min_height", p_int("Smallest height in pixels")),
        ("max_height", p_int("Largest height in pixels")),
        ("city", p_str("City name in the photo's metadata (case-insensitive substring)")),
        ("province", p_str("Province/state in the photo's metadata")),
        ("country", p_str("Country in the photo's metadata")),
        ("place", p_str("Any of city/province/country containing this text")),
        ("lat", p_num("Centre latitude for a radius search (with lon)")),
        ("lon", p_num("Centre longitude for a radius search (with lat)")),
        ("radius_km", p_num("Search radius in kilometres around lat/lon (a string like \"10km\" also works)")),
        ("min_lat", p_num("Southern edge of a GPS bounding box (needs max_lat, min_lon, max_lon)")),
        ("max_lat", p_num("Northern edge of a GPS bounding box")),
        ("min_lon", p_num("Western edge of a GPS bounding box")),
        ("max_lon", p_num("Eastern edge of a GPS bounding box")),
        ("has_gps", p_bool("true: only photos with GPS; false: only photos without")),
        ("people", jobj(vec![("type", jstr("array")), ("items", jobj(vec![("type", jstr("string"))])), ("description", jstr("Confirmed person names; a photo matches when any confirmed person matches any name (also accepted as one string: \"person\""))])),
        ("blurry_min", p_int("Only photos tagged blurry at least this score (0-10)")),
        ("subjectless_min", p_int("Only photos tagged subjectless at least this score (0-10)")),
        ("has_description", p_bool("true: only described photos; false: only undescribed")),
        ("orientation", p_enum(&["portrait", "landscape", "square"], "Photo shape")),
        ("sort", p_enum(&["name", "size", "type", "date", "taken", "width", "height", "dimensions", "location"], "Sort key (default name)")),
        ("descending", p_bool("Reverse the sort (default false)")),
        ("limit", p_int("Maximum results to return (default: all matches)")),
        ("offset", p_int("Results to skip first (default 0)")),
    ]
}

pub fn tool_defs() -> Vec<Json> {
    let mut defs: Vec<Json> = Vec::new();
    let mut common = vec![
        ("paths", p_paths("Image files, or folders whose images should be used")),
        ("path", p_str("A single image file")),
        ("folder", p_str("A folder whose images should be used")),
        ("recursive", p_bool("Also use subfolders (default false)")),
    ];
    let mut list_props = vec![
        ("folder", p_str("Folder to list")),
        ("sort", p_enum(&["name", "size", "type", "date", "taken", "width", "height", "dimensions", "location"], "Sort key (default name)")),
        ("descending", p_bool("Largest/newest first (default false)")),
        ("recursive", p_bool("Include subfolders (default false)")),
        ("include_all", p_bool("Include non-image files too (default false)")),
    ];
    list_props.extend(search_filter_props());
    defs.push(tool("thundercraft_list_folder",
        "List the images (and folders) in a folder, with size, dimensions, dates, GPS, place names, description and confirmed people where present. Sort by name, size, type, date, taken, width, height, dimensions or location. Accepts the same search filters as thundercraft_search_images (query, date ranges, place/radius, sizes, extensions, people, quality) plus limit/offset — with none of them it is the plain folder listing.",
        schema(list_props, &["folder"]), true, false));
    defs.push(tool("thundercraft_search_images",
        "Search photos with the shared filter (the window's Search words plus structured fields). Source \"database\" (default) queries ThunderCraft's indexed photo database (photo_cache.db, or \"db\") — no folder needed; \"folder\" walks one folder on disk instead. Query words: plain description/name words, blurry, blurry:8, subjectless, has-description, deep-skin, ext:jpg, taken:2020, taken:>=2020-01-01, city:Toronto, person:Jane_Doe, near:43.65,-79.38 radius:10km, min-width:1920. Structured fields: taken_from/taken_to, modified_from/modified_to, min_size/max_size, min/max width/height, city/province/country/place, lat+lon+radius_km, min/max lat/lon, has_gps, people, blurry_min, subjectless_min, has_description, orientation. Sort by name/size/type/date/taken/width/height/dimensions/location; page with limit/offset (\"total\" counts every match). This is the tool CoraCortex can drive headlessly through the CLI (thundercraft --cli search … --json) without MCP running and without keeping its own copy of the data.",
        schema({
            let mut v = vec![
                ("source", p_enum(&["database", "folder"], "Where to search (default database)")),
                ("db", p_str("Photo cache database to query (default: ThunderCraft's configured photo_cache.db)")),
                ("faces_db", p_str("Faces database for people/skin-tone filters (default: the usual faces.db)")),
                ("folder", p_str("Folder to search on disk (source folder), or the branch to scope a database search to")),
            ];
            v.extend(search_filter_props());
            v
        }, &[]), true, false));
    defs.push(tool("thundercraft_get_info",
        "Describe files or folders: size, dimensions, modified/taken dates, EXIF GPS and orientation.",
        schema(vec![
            ("path", p_str("One file or folder")),
            ("paths", p_paths("Several files or folders")),
        ], &[]), true, false));
    let mut rot = common.clone();
    rot.push(("degrees", p_enum(&["90", "180", "270"], "Rotation clockwise in degrees (or a number)")));
    defs.push(tool("thundercraft_rotate_images", "Rotate images 90, 180 or 270 degrees clockwise. Writes new files unless in_place is true.", {
        let mut v = rot.clone(); v.extend(p_common_out()); schema(v, &[])
    }, false, false));
    let mut fl = common.clone();
    fl.push(("axis", p_enum(&["horizontal", "vertical"], "horizontal mirrors the image left-right (default); vertical flips it top-bottom")));
    defs.push(tool("thundercraft_flip_images", "Mirror (horizontal) or flip (vertical) images. Writes new files unless in_place is true.", {
        let mut v = fl.clone(); v.extend(p_common_out()); schema(v, &[])
    }, false, false));
    let mut rz = common.clone();
    rz.extend(vec![
        ("width", p_int("New width in pixels (height keeps the aspect ratio when omitted)")),
        ("height", p_int("New height in pixels (width keeps the aspect ratio when omitted)")),
        ("percent", jobj(vec![("type", jstr("number")), ("description", jstr("Scale by this percentage instead"))])),
    ]);
    defs.push(tool("thundercraft_resize_images", "Resize images by width, height or percent. Writes new files unless in_place is true.", {
        let mut v = rz.clone(); v.extend(p_common_out()); schema(v, &[])
    }, false, false));
    let mut sm = common.clone();
    sm.extend(vec![
        ("target_mb", p_num("Target finished file size in MB (1 MB = 1024*1024 bytes), default 1.3; \"target_bytes\" or \"target_size\" like \"1.3MB\" also work")),
        ("target_bytes", p_int("Target finished file size in bytes (alternative to target_mb)")),
        ("target_size", p_str("Target finished file size like \"1.3MB\" (alternative to target_mb)")),
        ("tolerance_percent", p_num("Percent over the target that still counts as fitting (default 2)")),
        ("quality", p_int("JPEG quality for re-encoding (default 85)")),
        ("max_passes", p_int("Safety brake: most 90%/80% shrink passes before flagging for review (default 4)")),
        ("keep_original", p_bool("Rename each replaced original to <stem>-original.<ext> first (default false)")),
        ("out_dir", p_str("Folder for the written files (default: replace each photo in place)")),
        ("out", p_str("Output file (single input) or output folder (several inputs)")),
        ("in_place", p_bool("Default true for this tool — the photos are replaced. false writes *_smart copies instead")),
        ("dry_run", p_bool("Report the table row for each photo without changing any file (default false)")),
    ]);
    defs.push(tool("thundercraft_smart_resize_images", "Smart shrink JPEGs under a target file size: re-encode at quality 85 first; if still over, shrink dimensions in 90% steps (80% first when far over — over ~1.6x the target) until it fits (target + tolerance), flagging for review instead of writing when the re-encode would grow the file or max_passes (default 4) shrink steps are not enough. Already-fitting photos are left untouched; non-JPEGs are skipped. Replaces the originals by default (\"in_place\": false writes *_smart copies); \"keep_original\" renames each replaced original to <stem>-original.<ext>. Each item reports original/new size, dimensions and the action taken.", {
        let v = sm.clone(); schema(v, &[])
    }, false, false));
    let mut cv = common.clone();
    cv.push(("format", p_enum(&["png", "jpg", "jpeg", "bmp", "gif", "webp", "tiff"], "Output format")));
    defs.push(tool("thundercraft_convert_images", "Convert images to another file format (png, jpg, bmp, gif, webp, tiff). Writes new files unless in_place is true.", {
        let mut v = cv.clone(); v.extend(p_common_out()); schema(v, &["format"])
    }, false, false));
    let mut cr = common.clone();
    cr.extend(vec![
        ("x", p_int("Crop rectangle left edge in pixels (default 0; with width/height forms)")),
        ("y", p_int("Crop rectangle top edge in pixels (default 0; with width/height forms)")),
        ("width", p_int("Crop width in pixels (with height for a pixel box, or alone with ratio)")),
        ("height", p_int("Crop height in pixels (with width for a pixel box, or alone with ratio)")),
        ("rect", jobj(vec![
            ("type", jstr("array")),
            ("items", p_num("Pixel value")),
            ("minItems", jnum(4.0)),
            ("maxItems", jnum(4.0)),
            ("description", jstr("Pixel rectangle [x, y, width, height]; takes precedence over the other forms")),
        ])),
        ("left", p_num("Left edge as a fraction of the width, 0..1 (default 0)")),
        ("top", p_num("Top edge as a fraction of the height, 0..1 (default 0)")),
        ("right", p_num("Right edge as a fraction of the width, 0..1 (default 1)")),
        ("bottom", p_num("Bottom edge as a fraction of the height, 0..1 (default 1)")),
        ("ratio", jobj(vec![
            ("type", jstr("string")),
            ("description", jstr("Largest centred box of this shape: \"16:9\", \"3:2\", \"square\", \"original\", or a width/height number (a bare number is also accepted)")),
        ])),
    ]);
    defs.push(tool("thundercraft_crop_images", "Crop images to a rectangle: pixel width/height with optional x/y, a [x,y,width,height] rect, fractional left/top/right/bottom edges (0..1, as in the big view), or a centred ratio box. Pixel boxes are clamped inside the photo. Writes new files unless in_place is true.", {
        let mut v = cr.clone(); v.extend(p_common_out()); schema(v, &[])
    }, false, false));
    let mut st = common.clone();
    st.extend(vec![
        ("angle", p_num("Turn to apply in degrees, clockwise positive (the big view's Angle; \"degrees\" is also accepted)")),
        ("line_angle", p_num("Angle in degrees of the horizon/vertical line in the photo (clockwise from horizontal) to level with mode")),
        ("mode", p_enum(&["horizontal", "vertical", "auto"], "What the line should become: level (default), upright, or whichever it is closer to")),
        ("p1", jobj(vec![
            ("type", jstr("array")),
            ("items", p_num("Fraction 0..1 (values over 1 are read as pixels)")),
            ("description", jstr("First end of the straighten line as [x, y] fractions of the photo")),
        ])),
        ("p2", jobj(vec![
            ("type", jstr("array")),
            ("items", p_num("Fraction 0..1 (values over 1 are read as pixels)")),
            ("description", jstr("Second end of the straighten line as [x, y] fractions of the photo")),
        ])),
        ("line", jobj(vec![
            ("type", jstr("array")),
            ("items", p_num("Fraction 0..1 (values over 1 are read as pixels)")),
            ("description", jstr("Straighten line as [x1, y1, x2, y2] fractions of the photo")),
        ])),
        ("crop_image", p_bool("Trim the empty corners the turn leaves (default true, like the big view's tick-box; false keeps the whole turned photo with white corners)")),
    ]);
    defs.push(tool("thundercraft_straighten_images", "Straighten tilted photos: rotate by angle degrees clockwise (as in the big view), or level a line given by line_angle/p1/p2/line read with mode (horizontal default, vertical, auto). Empty corners are cropped away by default (crop_image). Writes new files unless in_place is true.", {
        let mut v = st.clone(); v.extend(p_common_out()); schema(v, &[])
    }, false, false));
    defs.push(tool("thundercraft_rename_images",
        "Bulk-rename files. Template: * = original name, each run of # pads the counter (Photo_### → Photo_001); {n}, {n:03}, {name}, {ext}, {YYYY}, {MM}, {DD}, {Width}, {Height} also work. Or use prefix. Use dry_run to preview.",
        schema(vec![
            ("paths", p_paths("Files to rename")),
            ("folder", p_str("Folder whose images to rename")),
            ("template", p_str("New name template, e.g. Photo_###")),
            ("prefix", p_str("Text placed before each original name")),
            ("start", p_int("First counter value (default 1)")),
            ("dry_run", p_bool("Only report the new names (default false)")),
            ("overwrite", p_bool("Unused: renames never overwrite an existing file")),
        ], &[]), false, false));
    for (name, desc, mode_note) in [
        ("thundercraft_copy_images", "Copy images into another folder (existing names get a _2, _3… suffix unless overwrite).", "copy"),
        ("thundercraft_move_images", "Move images into another folder (existing names get a _2, _3… suffix unless overwrite).", "move"),
    ] {
        let _ = mode_note;
        defs.push(tool(name, desc, schema(vec![
            ("paths", p_paths("Files to move/copy")),
            ("folder", p_str("Folder whose images to use")),
            ("path", p_str("One file")),
            ("to", p_str("Destination folder")),
            ("to_folder", p_str("Destination folder")),
            ("overwrite", p_bool("Overwrite files already there (default false)")),
            ("dry_run", p_bool("Only report what would happen (default false)")),
        ], &["to"]), false, name.contains("move")));
    }
    defs.push(tool("thundercraft_duplicate_images",
        "Duplicate images with a _copy suffix (in the same folder, or out_dir).",
        schema(vec![
            ("paths", p_paths("Files to duplicate")),
            ("folder", p_str("Folder whose images to duplicate")),
            ("out_dir", p_str("Folder for the duplicates (default: same folder)")),
            ("dry_run", p_bool("Only report what would happen (default false)")),
        ], &[]), false, false));
    defs.push(tool("thundercraft_delete_images",
        "Delete image files. Refuses unless confirm is true — this cannot be undone by ThunderCraft.",
        schema(vec![
            ("paths", p_paths("Files to delete")),
            ("folder", p_str("Folder whose images to delete")),
            ("confirm", p_bool("Must be true, or the tool refuses")),
            ("dry_run", p_bool("Only report what would be deleted (default false)")),
        ], &["confirm"]), false, true));
    defs.push(tool("thundercraft_sync_photos",
        "Create a read-only photo sync review between two folders. Default mode is review, which never mutates files. Mode \"mirror\" proposes making the right root match the left root, but apply_photo_plan still requires confirmation.",
        schema(vec![
            ("left", p_str("Left/source folder")),
            ("left_folder", p_str("Left/source folder")),
            ("right", p_str("Right/destination folder")),
            ("right_folder", p_str("Right/destination folder")),
            ("mode", p_enum(&["review", "mirror"], "Review or mirror preview")),
        ], &[]), true, false));
    defs.push(tool("thundercraft_find_duplicates",
        "Find exact-byte SHA-256 duplicate photos in a folder recursively. Backup counterparts and explicitly protected folders are marked and excluded from removal suggestions.",
        schema(vec![
            ("folder", p_str("Folder to scan")),
            ("path", p_str("Folder to scan")),
            ("recursive", p_bool("Include subfolders")),
            ("protected_folder", p_str("One explicit protected folder")),
        ], &["folder"]), true, false));
    defs.push(tool("thundercraft_apply_photo_plan",
        "Apply a previously reviewed sync or duplicate plan. Requires confirm:true and an existing plan_id. Destructive sync actions are quarantined rather than permanently deleted.",
        schema(vec![
            ("plan_id", p_str("Plan ID returned by sync_photos or find_duplicates")),
            ("confirm", p_bool("Must be true")),
            ("yes", p_bool("Alias for confirm")),
            ("action_ids", jobj(vec![("type", jstr("array")), ("items", jstr("string")), ("description", jstr("Explicit action IDs to apply"))])),
            ("keeper", p_str("Duplicate keeper path")),
            ("removal", p_str("One duplicate removal path")),
            ("removals", jobj(vec![("type", jstr("array")), ("items", jstr("string")), ("description", jstr("Explicit duplicate removal paths"))])),
            ("file_hash", p_str("Duplicate SHA-256 group for the removal")),
            ("protected_opt_in", p_bool("Explicitly allow protected duplicate removals")),
            ("sidecar_removals", jobj(vec![("type", jstr("array")), ("items", jstr("string")), ("description", jstr("Explicit same-stem sidecars to quarantine"))])),
        ], &["plan_id", "confirm"]), false, true));
    defs.push(tool("thundercraft_batch_actions",
        "Apply a list of actions to every image in a folder, writing results to out_dir (originals kept). Each action is {\"cmd\": \"rotate\", \"params\": {…}} or the flat {\"cmd\": \"rotate\", \"degrees\": 90} form; cmd may be a short name like \"rotate\" or a full tool name. The shared search filters (query, dates, sizes, people, …) may be given too: only matching images in the folder are processed.",
        schema({
            let mut v = vec![
            ("folder", p_str("Input folder")),
            ("actions", jobj(vec![
                ("type", jstr("array")),
                ("items", jobj(vec![("type", jstr("object"))])),
                ("description", jstr("Actions in order, e.g. [{\"cmd\":\"rotate\",\"degrees\":90},{\"cmd\":\"resize\",\"width\":1200}]")),
            ])),
            ("out_dir", p_str("Folder for the results (default alongside each source)")),
            ("in_place", p_bool("Change the originals (default false)")),
            ("recursive", p_bool("Include subfolders (default false)")),
            ];
            v.extend(search_filter_props());
            v
        }, &["folder", "actions"]), false, false));
    defs.push(tool("thundercraft_server_info",
        "Server name, version and transports for this ThunderCraft automation endpoint. When the window's --control channel is connected, the live window status (folder, selection, basket) is included.",
        schema(vec![], &[]), true, false));
    let _ = &mut common;
    defs
}

// ---------------------------------------------------------------------
// JSON-RPC / MCP protocol handling (shared by stdio, HTTP and control)
// ---------------------------------------------------------------------

#[derive(Default)]
pub struct ProtoState {
    pub protocol_version: String,
    pub client_info: Json,
}

const SUPPORTED_PROTOCOLS: &[&str] = &[
    "2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28",
];

fn rpc_ok(id: Json, result: Json) -> Json {
    jobj(vec![("jsonrpc", jstr("2.0")), ("id", id), ("result", result)])
}
fn rpc_err(id: Json, code: i64, message: &str) -> Json {
    jobj(vec![
        ("jsonrpc", jstr("2.0")),
        ("id", id),
        ("error", jobj(vec![("code", jnum(code as f64)), ("message", jstr(message))])),
    ])
}

fn prompts_defs() -> Json {
    Json::Arr(vec![
        jobj(vec![
            ("name", jstr("organize_folder")),
            ("title", jstr("Organize a folder")),
            ("description", jstr("Plan a safe tidy-up of a photo folder: list it first, propose renames/copies, never delete without asking.")),
            ("arguments", Json::Arr(vec![
                jobj(vec![("name", jstr("folder")), ("description", jstr("Folder to organize")), ("required", Json::Bool(false))]),
                jobj(vec![("name", jstr("goal")), ("description", jstr("What the person wants, e.g. 'sort by date'")), ("required", Json::Bool(false))]),
            ])),
        ]),
        jobj(vec![
            ("name", jstr("triage_basket")),
            ("title", jstr("Triage the basket")),
            ("description", jstr("Work through the person's basket/selected images: describe each, flag duplicates or blurry-looking sizes, then propose copy/move/convert steps for approval.")),
            ("arguments", Json::Arr(vec![
                jobj(vec![("name", jstr("folder")), ("description", jstr("Folder holding the images")), ("required", Json::Bool(false))]),
            ])),
        ]),
    ])
}

/// Handle one JSON-RPC request object. Returns None for notifications.
/// `window_status` is Some only on the GUI `--control` channel.
pub fn handle_rpc(req: &Json, state: &mut ProtoState, window_status: Option<&Json>) -> Option<Json> {
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let id = req.get("id").cloned().unwrap_or(Json::Null);
    let is_notification = req.get("id").is_none();
    let params = req.get("params").cloned().unwrap_or(Json::Null);
    if method.starts_with("notifications/") {
        return None;
    }
    let result = match method.as_str() {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("");
            let chosen = if SUPPORTED_PROTOCOLS.contains(&requested) {
                requested.to_string()
            } else {
                "2025-06-18".to_string()
            };
            state.protocol_version = chosen.clone();
            state.client_info = params.get("clientInfo").cloned().unwrap_or(Json::Null);
            jobj(vec![
                ("protocolVersion", jstr(chosen)),
                ("capabilities", jobj(vec![
                    ("tools", jobj(vec![("listChanged", Json::Bool(false))])),
                    ("resources", jobj(vec![("subscribe", Json::Bool(false)), ("listChanged", Json::Bool(false))])),
                    ("prompts", jobj(vec![("listChanged", Json::Bool(false))])),
                ])),
                ("serverInfo", jobj(vec![
                    ("name", jstr("thundercraft")),
                    ("title", jstr("ThunderCraft Photo Manager")),
                    ("version", jstr(VERSION)),
                ])),
                ("instructions", jstr("ThunderCraft manages photo folders. To find photos, start with thundercraft_search_images (it queries ThunderCraft's indexed database by default — no folder needed) or thundercraft_list_folder to browse one folder; both take the same filters (query words, date ranges, place/radius, sizes, people, quality). Transforms write new files by default; set in_place only when the person asked to replace originals. thundercraft_delete_images requires confirm:true. All paths are ordinary host file paths.")),
            ])
        }
        "ping" => jobj(vec![]),
        "tools/list" => jobj(vec![("tools", Json::Arr(tool_defs()))]),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| jobj(vec![]));
            if name.is_empty() {
                return Some(rpc_err(id, -32602, "tools/call needs a tool \"name\""));
            }
            match execute_tool(&name, &args) {
                Ok(res) => {
                    let mut res = res;
                    if name == "thundercraft_server_info" {
                        if let Some(status) = window_status {
                            res.set("window", status.clone());
                        }
                    }
                    jobj(vec![
                        ("content", Json::Arr(vec![jobj(vec![
                            ("type", jstr("text")),
                            ("text", jstr(res.to_pretty())),
                        ])])),
                        ("structuredContent", res),
                        ("isError", Json::Bool(false)),
                    ])
                }
                Err(e) => jobj(vec![
                    ("content", Json::Arr(vec![jobj(vec![
                        ("type", jstr("text")),
                        ("text", jstr(e)),
                    ])])),
                    ("isError", Json::Bool(true)),
                ]),
            }
        }
        "resources/list" => jobj(vec![("resources", Json::Arr(vec![
            jobj(vec![
                ("uri", jstr("thundercraft://tools")),
                ("name", jstr("Tool catalog")),
                ("description", jstr("Every automation tool with its input schema, as JSON.")),
                ("mimeType", jstr("application/json")),
            ]),
            jobj(vec![
                ("uri", jstr("thundercraft://help")),
                ("name", jstr("CLI and MCP help")),
                ("description", jstr("How to drive ThunderCraft from the command line or an MCP client.")),
                ("mimeType", jstr("text/plain")),
            ]),
        ]))]),
        "resources/templates/list" => jobj(vec![("resourceTemplates", Json::Arr(vec![]))]),
        "resources/read" => {
            let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            match uri {
                "thundercraft://tools" => jobj(vec![("contents", Json::Arr(vec![jobj(vec![
                    ("uri", jstr(uri)),
                    ("mimeType", jstr("application/json")),
                    ("text", jstr(Json::Arr(tool_defs()).to_pretty())),
                ])]))]),
                "thundercraft://help" => jobj(vec![("contents", Json::Arr(vec![jobj(vec![
                    ("uri", jstr(uri)),
                    ("mimeType", jstr("text/plain")),
                    ("text", jstr(HELP_TEXT)),
                ])]))]),
                other => return Some(rpc_err(id, -32602, &format!("unknown resource '{other}'"))),
            }
        }
        "prompts/list" => jobj(vec![("prompts", prompts_defs())]),
        "prompts/get" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arg = |key: &str| params.get("arguments").and_then(|a| a.get(key)).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let text = match name {
                "organize_folder" => format!(
                    "Help me organize the photo folder '{}'. Goal: {}. First call thundercraft_list_folder, then get_info on anything unclear. Propose renames, copies or conversions as a dry-run plan before changing anything, and never delete files without my explicit confirmation.",
                    arg("folder"), arg("goal")),
                "triage_basket" => format!(
                    "Look at the images in '{}' (the person's selection/basket). Call thundercraft_list_folder and thundercraft_get_info, point out likely duplicates, odd sizes and missing dates/GPS, and propose a short plan (copy, move, convert or rename) for my approval before running anything.",
                    arg("folder")),
                other => return Some(rpc_err(id, -32602, &format!("unknown prompt '{other}'"))),
            };
            jobj(vec![("messages", Json::Arr(vec![jobj(vec![
                ("role", jstr("user")),
                ("content", jobj(vec![("type", jstr("text")), ("text", jstr(text))])),
            ])]))])
        }
        "completion/complete" => jobj(vec![("completion", jobj(vec![
            ("values", Json::Arr(vec![])),
            ("total", jnum(0.0)),
            ("hasMore", Json::Bool(false)),
        ]))]),
        "logging/setLevel" => jobj(vec![]),
        "status" | "thundercraft_status" => {
            let mut info = server_info();
            if let Some(status) = window_status { info.set("window", status.clone()); }
            info.set("transport", jstr("control"));
            info
        }
        _ => {
            if is_notification { return None; }
            return Some(rpc_err(id, -32601, &format!("method not found: {method}")));
        }
    };
    if is_notification { None } else { Some(rpc_ok(id, result)) }
}

fn server_info_with_window(window_status: Option<&Json>) -> Json {
    let mut info = server_info();
    if let Some(status) = window_status { info.set("window", status.clone()); }
    info
}

// ---------------------------------------------------------------------
// MCP transports: stdio (default) and loopback-friendly HTTP
// ---------------------------------------------------------------------

pub fn run_mcp_stdio() -> i32 {
    let stdin = std::io::stdin();
    let reader = BufReader::new(stdin.lock());
    let mut stdout = std::io::stdout().lock();
    let mut state = ProtoState::default();
    for line in reader.lines() {
        let line = match line { Ok(l) => l, Err(_) => break };
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let response = match parse_json(trimmed) {
            Ok(req) => handle_one(&req, &mut state),
            Err(e) => Some(rpc_err(Json::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(resp) = response {
            let _ = writeln!(stdout, "{}", resp.to_compact());
            let _ = stdout.flush();
        }
    }
    0
}

fn handle_one(req: &Json, state: &mut ProtoState) -> Option<Json> {
    if let Some(arr) = req.as_arr() {
        let mut out: Vec<Json> = Vec::new();
        for item in arr {
            if let Some(r) = handle_rpc(item, state, None) { out.push(r); }
        }
        if out.is_empty() { None } else { Some(Json::Arr(out)) }
    } else {
        handle_rpc(req, state, None)
    }
}

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Pure HTTP request handling (also unit-tested): returns
/// (status, content_type, body, optional session id).
fn http_respond(
    request: &[u8],
    bearer: Option<&str>,
    window_status: Option<&Json>,
) -> (u16, &'static str, Vec<u8>, Option<String>) {
    let text = String::from_utf8_lossy(request);
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h, b),
        None => match text.split_once("\n\n") {
            Some((h, b)) => (h, b),
            None => (text.as_ref(), ""),
        },
    };
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_lowercase(), v.trim().to_string()));
        }
    }
    let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let json_err = |status: u16, msg: &str| {
        (status, "application/json",
         rpc_err(Json::Null, -32000, msg).to_compact().into_bytes(), None)
    };
    // Host / Origin allowlist, like the ArtCraft HTTP transport:
    // a browser or a hostile Host header does not get silently served.
    if let Some(host) = header("host") {
        let host_only = if let Some(end) = host.find(']') {
            &host[1..end]
        } else {
            host.split(':').next().unwrap_or("")
        };
        let ok_host = host_only == "localhost" || host_only == "127.0.0.1" || host_only == "::1"
            || host_only.ends_with(".localhost");
        if !ok_host && !host_only.is_empty() {
            return json_err(403, "host not allowed");
        }
    }
    if let Some(origin) = header("origin") {
        let ok_origin = origin.contains("127.0.0.1") || origin.contains("localhost") || origin.contains("[::1]");
        if !ok_origin {
            return json_err(403, "origin not allowed");
        }
    }
    if let Some(token) = bearer {
        let auth = header("authorization").unwrap_or_default();
        if auth.strip_prefix("Bearer ").unwrap_or("") != token {
            return json_err(401, "missing or wrong bearer token");
        }
    }
    let path_only = path.split('?').next().unwrap_or(path);
    match (method, path_only) {
        ("GET", "/health") => {
            let mut info = server_info_with_window(window_status);
            info.set("status", jstr("ok"));
            info.set("transport", jstr("http"));
            (200, "application/json", info.to_compact().into_bytes(), None)
        }
        ("POST", "/mcp") | ("POST", "/control") => {
            // Honor Content-Length when present (the server loop reads
            // exactly that many bytes before calling us).
            let req = match parse_json(body) {
                Ok(v) => v,
                Err(e) => return (200, "application/json",
                    rpc_err(Json::Null, -32700, &format!("parse error: {e}")).to_compact().into_bytes(), None),
            };
            let is_initialize = req.get("method").and_then(|v| v.as_str()) == Some("initialize")
                || req.as_arr().map(|a| a.iter().any(|i| i.get("method").and_then(|v| v.as_str()) == Some("initialize"))).unwrap_or(false);
            let mut state = ProtoState::default();
            let response = if let Some(arr) = req.as_arr() {
                let mut out = Vec::new();
                for item in arr {
                    if let Some(r) = handle_rpc(item, &mut state, window_status) { out.push(r); }
                }
                if out.is_empty() { None } else { Some(Json::Arr(out)) }
            } else {
                handle_rpc(&req, &mut state, window_status)
            };
            let session = if is_initialize {
                let n = SESSION_COUNTER.fetch_add(1, Ordering::SeqCst);
                let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                Some(format!("tc-{stamp:x}-{n}"))
            } else {
                None
            };
            match response {
                Some(resp) => (200, "application/json", resp.to_compact().into_bytes(), session),
                None => (202, "application/json", Vec::new(), session),
            }
        }
        ("GET", "/mcp") => (405, "application/json",
            rpc_err(Json::Null, -32000, "this server offers request/response only; there is no SSE stream").to_compact().into_bytes(), None),
        _ => json_err(404, "not found (try /health or POST /mcp)"),
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut header_end: Option<usize> = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                    }
                }
                if let Some(he) = header_end {
                    let head = String::from_utf8_lossy(&buf[..he]).to_string();
                    let mut len_want = 0usize;
                    for line in head.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                len_want = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if buf.len() >= he + len_want { break; }
                }
                if buf.len() > 64 * 1024 * 1024 { break; }
            }
            Err(_) => break,
        }
    }
    if buf.is_empty() { None } else { Some(buf) }
}

pub fn run_http_server(bind: &str, bearer: Option<String>, allow_remote: bool,
                       snapshot: Option<Arc<Mutex<Json>>>) -> i32 {
    let addr: std::net::SocketAddr = match bind.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("thundercraft: bad --bind '{bind}': {e}");
            return 2;
        }
    };
    if !addr.ip().is_loopback() && !allow_remote {
        eprintln!("thundercraft: refusing to bind {addr} (not loopback). Pass --allow-remote and set THUNDERCRAFT_MCP_BEARER_TOKEN to serve remotely.");
        return 2;
    }
    if !addr.ip().is_loopback() && bearer.is_none() {
        eprintln!("thundercraft: a non-loopback bind requires THUNDERCRAFT_MCP_BEARER_TOKEN.");
        return 2;
    }
    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("thundercraft: cannot bind {addr}: {e}");
            return 2;
        }
    };
    eprintln!("thundercraft: serving http://{addr}/mcp (health at /health)");
    for conn in listener.incoming() {
        let stream = match conn { Ok(s) => s, Err(_) => continue };
        let bearer = bearer.clone();
        let snapshot = snapshot.clone();
        std::thread::spawn(move || {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
            if let Some(request) = read_http_request(&mut stream) {
                let window = snapshot.as_ref().and_then(|s| s.lock().ok().map(|g| g.clone()));
                let (status, ctype, body, session) = http_respond(&request, bearer.as_deref(), window.as_ref());
                let reason = match status { 200 => "OK", 202 => "Accepted", 401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found", 405 => "Method Not Allowed", _ => "Error" };
                let mut head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len());
                if let Some(s) = session { head.push_str(&format!("Mcp-Session-Id: {s}\r\n")); }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
    }
    0
}

// ---------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------

struct CliArgs {
    positionals: Vec<String>,
    flags: HashMap<String, String>,
    switches: HashSet<String>,
}

impl CliArgs {
    fn flag(&self, name: &str) -> Option<&str> { self.flags.get(name).map(|s| s.as_str()) }
    fn has(&self, name: &str) -> bool { self.switches.contains(name) || self.flags.contains_key(name) }
    fn json_out(&self) -> bool { self.has("json") }
}

fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    use std::collections::HashMap;
    let mut out = CliArgs { positionals: Vec::new(), flags: HashMap::new(), switches: HashSet::new() };
    let mut cmds: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(eq) = arg.strip_prefix("--") {
            if let Some((name, value)) = eq.split_once('=') {
                if name == "cmd" || name == "params" { cmds.push(format!("{name}={value}")); }
                else { out.flags.insert(name.to_string(), value.to_string()); }
                i += 1;
                continue;
            }
            match eq {
                "json" | "in-place" | "dry-run" | "yes" | "desc" | "descending" | "recursive"
                | "all" | "include-all" | "overwrite" | "allow-remote" | "confirm"
                | "no-crop" | "crop-image" | "keep-original"
                | "has-gps" | "no-gps" | "with-gps" | "without-gps"
                | "has-description" | "no-description" | "described" | "undescribed" => {
                    out.switches.insert(eq.to_string());
                }
                "cmd" | "params" => {
                    let value = args.get(i + 1).ok_or_else(|| format!("{arg} needs a value"))?;
                    cmds.push(format!("{eq}={value}"));
                    i += 1;
                }
                _ => {
                    let value = args.get(i + 1)
                        .ok_or_else(|| format!("{arg} needs a value"))?;
                    if value.starts_with("--") { return Err(format!("{arg} needs a value")); }
                    out.flags.insert(eq.to_string(), value.to_string());
                    i += 1;
                }
            }
        } else if arg == "-r" || arg == "-y" {
            out.switches.insert(if arg == "-r" { "recursive".into() } else { "yes".into() });
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(format!("unknown option '{arg}' (try: thundercraft --cli help)"));
        } else {
            out.positionals.push(arg.clone());
        }
        i += 1;
    }
    // Repeated --cmd/--params are kept in order under synthetic keys,
    // counted separately so cmd#0 pairs with params#0, cmd#1 with
    // params#1, and so on (the entries interleaved in one list).
    let mut cmd_n = 0usize;
    let mut params_n = 0usize;
    for entry in &cmds {
        if let Some((k, v)) = entry.split_once('=') {
            let n = match k {
                "cmd" => { let n = cmd_n; cmd_n += 1; n }
                "params" => { let n = params_n; params_n += 1; n }
                _ => 0,
            };
            out.flags.insert(format!("{k}#{n}"), v.to_string());
            out.switches.insert(k.to_string());
        }
    }
    out.switches.insert("__cmds".to_string());
    out.flags.insert("__cmd_count".to_string(), cmd_n.to_string());
    Ok(out)
}

fn params_from_flags(cli: &CliArgs, skip: &[&str]) -> Json {
    let obj = jobj(vec![]);
    let mut obj = obj;
    let put = |obj: &mut Json, key: &str, value: Json| obj.set(key, value);
    for (key, value) in &cli.flags {
        if key.starts_with("__") || key.contains('#') || skip.contains(&key.as_str()) { continue; }
        match key.as_str() {
            "out-dir" => put(&mut obj, "out_dir", jstr(value.clone())),
            "to" => put(&mut obj, "to", jstr(value.clone())),
            "left" => put(&mut obj, "left", jstr(value.clone())),
            "left-folder" => put(&mut obj, "left_folder", jstr(value.clone())),
            "right" => put(&mut obj, "right", jstr(value.clone())),
            "right-folder" => put(&mut obj, "right_folder", jstr(value.clone())),
            "plan-id" => put(&mut obj, "plan_id", jstr(value.clone())),
            "in" => put(&mut obj, "folder", jstr(value.clone())),
            "degrees" | "angle" => put(&mut obj, "degrees", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "line-angle" | "line_angle" => put(&mut obj, "line_angle", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "crop-image" => put(&mut obj, "crop_image", Json::Bool(!matches!(value.to_lowercase().as_str(), "false" | "0" | "no"))),
            "target-mb" => put(&mut obj, "target_mb", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "target-bytes" => put(&mut obj, "target_bytes", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "target-size" => put(&mut obj, "target_size", jstr(value.clone())),
            "tolerance" => put(&mut obj, "tolerance_percent", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "max-passes" => put(&mut obj, "max_passes", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "quality" => put(&mut obj, "quality", value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone()))),
            "width" | "height" | "percent" | "start" | "x" | "y"
            | "top" | "bottom"
            // Search/list numeric flags (dates, sizes and places
            // stay strings — the shared filter parses those, so
            // "2020-06-15", "1MB" and "10km" all work as typed).
            | "lat" | "lon" | "lng" | "radius-km" | "radius_km"
            | "min-lat" | "max-lat" | "min-lon" | "max-lon"
            | "min-width" | "max-width" | "min-height" | "max-height"
            | "min-size" | "max-size" | "blurry-min" | "subjectless-min"
            | "limit" | "offset" => {
                put(&mut obj, key, value.parse::<f64>().map(jnum).unwrap_or_else(|_| jstr(value.clone())));
            }
            other => put(&mut obj, other, jstr(value.clone())),
        }
    }
    for sw in &cli.switches {
        match sw.as_str() {
            "in-place" => put(&mut obj, "in_place", Json::Bool(true)),
            "dry-run" => put(&mut obj, "dry_run", Json::Bool(true)),
            "yes" | "confirm" => put(&mut obj, "confirm", Json::Bool(true)),
            "desc" | "descending" => put(&mut obj, "descending", Json::Bool(true)),
            "recursive" => put(&mut obj, "recursive", Json::Bool(true)),
            "all" | "include-all" => put(&mut obj, "include_all", Json::Bool(true)),
            "overwrite" => put(&mut obj, "overwrite", Json::Bool(true)),
            "no-crop" => put(&mut obj, "crop_image", Json::Bool(false)),
            "keep-original" => put(&mut obj, "keep_original", Json::Bool(true)),
            "crop-image" => put(&mut obj, "crop_image", Json::Bool(true)),
            "has-gps" | "with-gps" => put(&mut obj, "has_gps", Json::Bool(true)),
            "no-gps" | "without-gps" => put(&mut obj, "has_gps", Json::Bool(false)),
            "has-description" | "described" => put(&mut obj, "has_description", Json::Bool(true)),
            "no-description" | "undescribed" => put(&mut obj, "has_description", Json::Bool(false)),
            _ => {}
        }
    }
    obj
}

fn print_result(cli: &CliArgs, result: &Json) {
    if cli.json_out() {
        println!("{}", result.to_pretty());
        return;
    }
    if let Some(items) = result.get("items").and_then(|v| v.as_arr()) {
        let tool_name = result.get("tool").and_then(|v| v.as_str()).unwrap_or("");
        if tool_name == "thundercraft_list_folder" || tool_name == "thundercraft_search_images" {
            for item in items {
                let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let size = item.get("size_bytes").and_then(|v| v.as_f64()).unwrap_or(0.0) as u64;
                let dims = match (item.get("width").and_then(|v| v.as_f64()), item.get("height").and_then(|v| v.as_f64())) {
                    (Some(w), Some(h)) if w > 0.0 && h > 0.0 => format!("  {}x{}", w as u64, h as u64),
                    _ => String::new(),
                };
                if tool_name == "thundercraft_search_images" {
                    let path = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    println!("{path}\t{name}\t{size}\t{dims}");
                } else {
                    println!("{name}\t{size}\t{dims}");
                }
            }
            if let Some(total) = result.get("total") {
                eprintln!("{} match(es), {} shown", total.to_compact(),
                    result.get("count").map(|c| c.to_compact()).unwrap_or_default());
            } else if let Some(count) = result.get("count") {
                eprintln!("{} item(s)", count.to_compact());
            }
            return;
        }
        if tool_name == "thundercraft_smart_resize_images" {
            println!("Filename\tOriginal Size\tNew Size\tOriginal Dim.\tNew Dim.\tAction Taken");
            for item in items {
                let num = |k: &str| item.get(k).and_then(|v| v.as_f64()).map(|n| n as u64);
                let dims = |wk: &str, hk: &str| match (num(wk), num(hk)) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w}x{h}"),
                    _ => "—".to_string(),
                };
                println!("{}\t{}\t{}\t{}\t{}\t{}",
                    item.get("filename").and_then(|v| v.as_str()).unwrap_or(""),
                    num("original_size_bytes").map(|n| n.to_string()).unwrap_or_default(),
                    num("new_size_bytes").map(|n| n.to_string()).unwrap_or_else(|| "—".to_string()),
                    dims("original_width", "original_height"),
                    dims("new_width", "new_height"),
                    item.get("action").and_then(|v| v.as_str()).unwrap_or(""));
            }
            return;
        }
        for item in items {
            let src = item.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let out = item.get("output").and_then(|v| v.as_str()).unwrap_or("");
            let err = item.get("error").and_then(|v| v.as_str());
            if let Some(e) = err {
                if !src.is_empty() { println!("FAILED {src}: {e}"); }
            } else if !out.is_empty() && out != src {
                println!("{src} -> {out}");
            } else if !src.is_empty() {
                println!("{src}");
            }
        }
        return;
    }
    println!("{}", result.to_pretty());
}

fn cli_error(message: &str) -> i32 {
    eprintln!("thundercraft: {message}");
    2
}

/// `thundercraft --cli search …`: positionals are forgiving —
/// a positional that is an existing folder scopes the search to
/// it (a database search branch, or the folder to walk with
/// --source folder), and any other words become the query, so
/// `search church taken:2020` and `search C:\Photos church`
/// both do the obvious thing.
fn cli_search(cli: &CliArgs) -> i32 {
    let mut params = params_from_flags(cli, &["json", "transport", "bind", "allow-remote"]);
    let mut words: Vec<String> = Vec::new();
    for (i, pos) in cli.positionals.iter().enumerate() {
        let is_folder_word = i == 0 && params.get("folder").is_none()
            && !params.get("source").and_then(|v| v.as_str()).map_or(false, |s| s.eq_ignore_ascii_case("folder"))
            && Path::new(pos).is_dir();
        if is_folder_word {
            params.set("folder", jstr(pos.clone()));
        } else if i == 0 && params.get("folder").is_none()
            && params.get("source").and_then(|v| v.as_str()).map_or(false, |s| s.eq_ignore_ascii_case("folder"))
        {
            // --source folder with no --folder yet: the first
            // positional is the folder to walk, even before it
            // is checked (a missing folder errors clearly).
            params.set("folder", jstr(pos.clone()));
        } else {
            words.push(pos.clone());
        }
    }
    if !words.is_empty() {
        let extra = words.join(" ");
        let existing = params.get("query").and_then(|v| v.as_str()).unwrap_or("").to_string();
        params.set("query", jstr(if existing.is_empty() { extra } else { format!("{existing} {extra}") }));
    }
    // --ext jpg,png arrives as one string; the filter splits it.
    match execute_tool("thundercraft_search_images", &params) {
        Ok(result) => { print_result(cli, &result); 0 }
        Err(e) => cli_error(&e),
    }
}

fn run_one_tool_cli(cli: &CliArgs, tool: &str) -> i32 {
    let mut params = params_from_flags(cli, &["json", "transport", "bind", "allow-remote"]);
    if !cli.positionals.is_empty() {
        if tool.contains("list_folder") || tool.contains("batch") {
            params.set("folder", jstr(cli.positionals[0].clone()));
        } else {
            params.set("paths", Json::Arr(cli.positionals.iter().map(|p| jstr(p.clone())).collect()));
        }
    }
    if tool.contains("delete") && !cli.has("yes") && !cli.has("confirm") && !cli.has("dry-run") {
        eprintln!("thundercraft delete: refusing without --yes (add --dry-run to preview)");
        return 2;
    }
    match execute_tool(tool, &params) {
        Ok(result) => {
            print_result(cli, &result);
            let failed = result.get("failed").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if failed > 0.0 { 1 } else { 0 }
        }
        Err(e) => cli_error(&e),
    }
}

fn cli_run_chain(cli: &CliArgs) -> i32 {
    let file = match cli.positionals.first() {
        Some(f) => f.clone(),
        None => return cli_error("run needs an input file"),
    };
    let count: usize = cli.flag("__cmd_count").and_then(|v| v.parse().ok()).unwrap_or(0);
    // Rebuild ordered (--cmd, --params) pairs from the synthetic keys.
    let mut cmds: Vec<String> = Vec::new();
    let mut params_list: Vec<Option<String>> = Vec::new();
    for idx in 0..count {
        if let Some(c) = cli.flags.get(&format!("cmd#{idx}")) { cmds.push(c.clone()); }
        if let Some(p) = cli.flags.get(&format!("params#{idx}")) { params_list.push(Some(p.clone())); }
        else if cli.flags.contains_key(&format!("cmd#{idx}")) { params_list.push(None); }
    }
    if cmds.is_empty() { return cli_error("run needs at least one --cmd (e.g. --cmd rotate --params '{\"degrees\":90}')"); }
    let out_file = cli.flag("out").map(|s| s.to_string());
    let out_dir = cli.flag("out-dir").map(|s| s.to_string());
    if out_file.is_none() && out_dir.is_none() && !cli.has("in-place") {
        return cli_error("run needs --out FILE (or --out-dir DIR / --in-place)");
    }
    let mut current = file.clone();
    let mut last: Option<Json> = None;
    for (idx, cmd) in cmds.iter().enumerate() {
        let mut step = params_list.get(idx).and_then(|p| p.as_deref())
            .map(|text| parse_json(text).unwrap_or_else(|_| jobj(vec![])))
            .unwrap_or_else(|| jobj(vec![]));
        step.set("paths", Json::Arr(vec![jstr(current.clone())]));
        if idx == 0 {
            if let Some(o) = &out_file { step.set("out", jstr(o.clone())); }
            if let Some(d) = &out_dir { step.set("out_dir", jstr(d.clone())); }
            if cli.has("in-place") { step.set("in_place", Json::Bool(true)); }
        } else if step.get("out").is_none() && step.get("out_dir").is_none() && !param_bool(&step, "in_place") {
            step.set("in_place", Json::Bool(true));
        }
        match execute_tool(cmd, &step) {
            Ok(res) => {
                if let Some(items) = res.get("items").and_then(|v| v.as_arr()) {
                    if let Some(first) = items.first() {
                        if first.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                            if let Some(out) = first.get("output").and_then(|v| v.as_str()) {
                                current = out.to_string();
                            }
                        } else {
                            eprintln!("thundercraft run: step '{}' failed: {:?}", cmd, first.get("error"));
                            return 1;
                        }
                    }
                }
                last = Some(res);
            }
            Err(e) => return cli_error(&format!("run step '{cmd}': {e}")),
        }
    }
    match last {
        Some(res) => { print_result(cli, &res); 0 }
        None => 1,
    }
}

fn cli_batch(cli: &CliArgs) -> i32 {
    let actions_path = match cli.flag("actions") {
        Some(a) => a.to_string(),
        None => return cli_error("batch needs --actions actions.json"),
    };
    let text = match fs::read_to_string(&actions_path) {
        Ok(t) => t,
        Err(e) => return cli_error(&format!("cannot read {actions_path}: {e}")),
    };
    let doc = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => return cli_error(&format!("actions file is not valid JSON: {e}")),
    };
    let actions = match doc.get("actions").cloned().or(Some(doc.clone())) {
        Some(Json::Arr(a)) => a,
        _ => return cli_error("actions.json must be a list of actions, or an object with \"actions\""),
    };
    let mut params = params_from_flags(cli, &["json", "actions"]);
    if let Some(folder) = cli.flag("in") { params.set("folder", jstr(folder.to_string())); }
    else if let Some(f) = cli.positionals.first() { params.set("folder", jstr(f.clone())); }
    else { return cli_error("batch needs --in DIR"); }
    if let Some(out) = cli.flag("out") { params.set("out_dir", jstr(out.to_string())); }
    params.set("actions", Json::Arr(actions));
    match execute_tool("thundercraft_batch_actions", &params) {
        Ok(result) => {
            print_result(cli, &result);
            let failed = result.get("failed").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if failed > 0.0 { 1 } else { 0 }
        }
        Err(e) => cli_error(&e),
    }
}

fn cli_mcp(cli: &CliArgs) -> i32 {
    let transport = cli.flag("transport").unwrap_or("stdio").to_lowercase();
    match transport.as_str() {
        "http" => {
            let bind = cli.flag("bind").unwrap_or("127.0.0.1:8787");
            let bearer = std::env::var("THUNDERCRAFT_MCP_BEARER_TOKEN").ok().filter(|s| !s.is_empty());
            run_http_server(bind, bearer, cli.has("allow-remote"), None)
        }
        "stdio" => run_mcp_stdio(),
        other => cli_error(&format!("unknown transport '{other}' (use stdio or http)")),
    }
}

/// Entry point called from `main` before the GUI starts.
/// Returns Some(exit_code) when the arguments asked for automation
/// instead of the window; None means "open the window as usual".
pub fn cli_entry(args: &[String]) -> Option<i32> {
    if args.len() <= 1 { return None; }
    let prog = args.first().map(|a| Path::new(a).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()).unwrap_or_default();
    let prog_is_cli = prog.ends_with("-cli") || prog == "thundercraft-cli";
    let first = args[1].clone();
    const SUBCOMMANDS: &[&str] = &[
        "list", "search", "info", "rotate", "flip", "mirror", "resize", "smart-resize", "smart-shrink", "convert", "crop", "straighten", "rename",
        "copy", "move", "duplicate", "delete", "batch", "run", "tools", "status",
        "sync-photos", "sync", "find-duplicates", "duplicates", "apply-photo-plan",
        "mcp", "help", "version",
    ];
    let (rest, is_cli): (Vec<String>, bool) = if prog_is_cli {
        (args[1..].to_vec(), true)
    } else if first == "--cli" || first == "cli" {
        (args[2..].to_vec(), true)
    } else if first == "--help" || first == "-h" || first == "--version" || first == "-V" {
        (args[1..].to_vec(), true)
    } else if SUBCOMMANDS.contains(&first.as_str()) {
        (args[1..].to_vec(), true)
    } else {
        return None;
    };
    if !is_cli { return None; }
    Some(run_cli(&rest))
}

fn run_cli(args: &[String]) -> i32 {
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        print!("{HELP_TEXT}");
        return 0;
    }
    if args[0] == "--version" || args[0] == "-V" || args[0] == "version" {
        println!("thundercraft {VERSION}");
        return 0;
    }
    let command = args[0].clone();
    let cli = match parse_cli_args(&args[1..]) {
        Ok(c) => c,
        Err(e) => return cli_error(&e),
    };
    match command.as_str() {
        "tools" => {
            if cli.json_out() {
                println!("{}", Json::Arr(tool_defs()).to_pretty());
            } else {
                for def in tool_defs() {
                    if let Some(name) = def.get("name").and_then(|v| v.as_str()) {
                        let desc = def.get("description").and_then(|v| v.as_str()).unwrap_or("");
                        println!("{name}\t{desc}");
                    }
                }
            }
            0
        }
        "status" => {
            let info = server_info();
            if cli.json_out() { println!("{}", info.to_pretty()); }
            else { println!("thundercraft {} — CLI, MCP (stdio/http) and --control ready", info.get("version").and_then(|v| v.as_str()).unwrap_or(VERSION)); }
            0
        }
        "mcp" => cli_mcp(&cli),
        "run" => cli_run_chain(&cli),
        "batch" => cli_batch(&cli),
        "list" => run_one_tool_cli(&cli, "thundercraft_list_folder"),
        "search" => cli_search(&cli),
        "info" => run_one_tool_cli(&cli, "thundercraft_get_info"),
        "rotate" => run_one_tool_cli(&cli, "thundercraft_rotate_images"),
        "flip" => run_one_tool_cli(&cli, "thundercraft_flip_images"),
        "mirror" => {
            let mut cli = cli;
            cli.flags.entry("axis".to_string()).or_insert_with(|| "horizontal".to_string());
            run_one_tool_cli(&cli, "thundercraft_flip_images")
        }
        "resize" => run_one_tool_cli(&cli, "thundercraft_resize_images"),
        "smart-resize" | "smart-shrink" => run_one_tool_cli(&cli, "thundercraft_smart_resize_images"),
        "convert" => run_one_tool_cli(&cli, "thundercraft_convert_images"),
        "crop" => run_one_tool_cli(&cli, "thundercraft_crop_images"),
        "straighten" => run_one_tool_cli(&cli, "thundercraft_straighten_images"),
        "rename" => run_one_tool_cli(&cli, "thundercraft_rename_images"),
        "copy" => run_one_tool_cli(&cli, "thundercraft_copy_images"),
        "move" => run_one_tool_cli(&cli, "thundercraft_move_images"),
        "duplicate" => run_one_tool_cli(&cli, "thundercraft_duplicate_images"),
        "delete" => run_one_tool_cli(&cli, "thundercraft_delete_images"),
        "sync-photos" | "sync" => run_one_tool_cli(&cli, "thundercraft_sync_photos"),
        "find-duplicates" | "duplicates" => run_one_tool_cli(&cli, "thundercraft_find_duplicates"),
        "apply-photo-plan" => {
            if !cli.has("yes") && !cli.has("confirm") {
                cli_error("apply-photo-plan requires --yes")
            } else {
                run_one_tool_cli(&cli, "thundercraft_apply_photo_plan")
            }
        }
        other => cli_error(&format!("unknown command '{other}' (try: thundercraft --cli help)")),
    }
}

/// One-line MCP client settings snippet for this executable, shown in
/// the window's Automation dialog and copied to the clipboard there.
pub fn mcp_client_snippet() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "thundercraft".to_string());
    let exe_json: String = exe.chars().flat_map(|c| if c == '\\' { "\\".chars().chain("\\".chars()).collect::<Vec<_>>() } else { vec![c] }).collect();
    format!(
        "{{\n  \"mcpServers\": {{\n    \"thundercraft\": {{\n      \"command\": \"{exe_json}\",\n      \"args\": [\"--cli\", \"mcp\"]\n    }}\n  }}\n}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("thundercraft-auto-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn write_png(path: &Path, w: u32, h: u32, base: u8) {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([base + (x % 7) as u8, base + (y % 5) as u8, base + 30])
        });
        image::DynamicImage::ImageRgb8(img).save(path).unwrap();
    }
    fn paths_of(res: &Json) -> Vec<String> {
        res.get("items").and_then(|v| v.as_arr()).unwrap()
            .iter().filter_map(|i| i.get("output").and_then(|v| v.as_str()).map(|s| s.to_string())).collect()
    }

    #[test]
    fn json_roundtrip_escapes_and_unicode() {
        let value = parse_json(r#"{"a":"line\n\"quoted\" \\ café 😀","n":-1.5e2,"b":true,"x":null,"arr":[1,2]}"#).unwrap();
        assert_eq!(value.get("a").and_then(|v| v.as_str()), Some("line\n\"quoted\" \\ café 😀"));
        assert_eq!(value.get("n").and_then(|v| v.as_f64()), Some(-150.0));
        let again = parse_json(&value.to_compact()).unwrap();
        assert_eq!(again, value);
        assert!(parse_json("{nope").is_err());
        assert!(parse_json(r#"{"a":1} trailing"#).is_err());
    }

    #[test]
    fn json_surrogate_pair() {
        let v = parse_json(r#""\ud83d\ude00""#).unwrap();
        assert_eq!(v.as_str(), Some("😀"));
    }

    #[test]
    fn list_folder_sorts_and_counts() {
        let dir = temp_dir("list");
        write_png(&dir.join("bigger.png"), 10, 10, 10);
        write_png(&dir.join("small.png"), 4, 4, 20);
        // Make 'bigger' actually bigger on disk is not guaranteed; sort by name instead.
        let res = execute_tool("thundercraft_list_folder",
            &jobj(vec![("folder", jstr(dir.display().to_string()))])).unwrap();
        assert_eq!(res.get("count").and_then(|v| v.as_f64()), Some(2.0));
        let items = res.get("items").and_then(|v| v.as_arr()).unwrap();
        assert_eq!(items[0].get("name").and_then(|v| v.as_str()), Some("bigger.png"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_database_folder_and_list_share_one_filter() {
        let dir = temp_dir("search");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let church = dir.join("church.png");
        let snow = sub.join("snow.png");
        write_png(&church, 40, 20, 30);
        write_png(&snow, 10, 10, 90);
        fs::write(dir.join("church.txt"), "**Blurry Photo**-9\n\nA church interior with pews.").unwrap();
        fs::write(sub.join("snow.txt"), "Snowbirds jets over the lake.").unwrap();

        // The indexed database the CLI search asks (instead of
        // re-reading files): two stored rows with everything the
        // filters test.
        let db_path = dir.join("photos.db");
        let taken_church = crate::search::parse_date_period("2020-06-15").unwrap().0 + 43200;
        let taken_snow = crate::search::parse_date_period("2024-02-01").unwrap().0;
        {
            let cache = crate::cache_db::PhotoCache::open_at(db_path.clone()).unwrap();
            let mk = |p: &Path, w: i64, h: i64, taken: i64, size: i64,
                      lat: f64, lon: f64, city: &str, desc: &str,
                      blurry: Option<i64>, people: &str| {
                crate::cache_db::CachedPhoto {
                    path: p.display().to_string(),
                    filename: p.file_name().unwrap().to_string_lossy().to_string(),
                    folder: p.parent().unwrap().display().to_string(),
                    width: w, height: h,
                    taken_secs: taken, modified_secs: taken + 3600,
                    modified_nanos: (taken + 3600) * 1_000_000_000,
                    file_size: size,
                    iso: Some(200), orientation: 1,
                    lat: Some(lat), lon: Some(lon), alt: None,
                    city: city.to_string(), province: "Ontario".to_string(),
                    country: "Canada".to_string(),
                    description: desc.to_string(),
                    description_path: String::new(), description_nanos: 0, description_size: 0,
                    blurry, subjectless: None,
                    people: people.to_string(),
                    file_hash: String::new(), meta_kv: String::new(),
                    ..Default::default()
                }
            };
            cache.put_metadata(&mk(&church, 40, 20, taken_church, 2_000_000,
                43.6532, -79.3832, "Toronto", "**Blurry Photo**-9\n\nA church interior with pews.", Some(9), "Jane Doe")).unwrap();
            cache.put_metadata(&mk(&snow, 10, 10, taken_snow, 1000,
                45.4215, -75.6972, "Ottawa", "Snowbirds jets over the lake.", None, "")).unwrap();
        }
        let names = |res: &Json| -> Vec<String> {
            res.get("items").and_then(|v| v.as_arr()).unwrap()
                .iter().filter_map(|i| i.get("name").and_then(|v| v.as_str()).map(|s| s.to_string())).collect()
        };
        let db = db_path.display().to_string();
        let search = |pairs: Vec<(&str, Json)>| execute_tool("search_images", &jobj(pairs)).unwrap();

        // Database source (the CoraCortex mode): plain words,
        // quality words and structured fields all answer from
        // the stored rows.
        let res = search(vec![("db", jstr(db.clone())), ("query", jstr("church"))]);
        assert_eq!(res.get("source").and_then(|v| v.as_str()), Some("database"));
        assert_eq!(names(&res), vec!["church.png".to_string()]);
        let item = &res.get("items").and_then(|v| v.as_arr()).unwrap()[0];
        assert_eq!(item.get("blurry").and_then(|v| v.as_f64()), Some(9.0));
        assert_eq!(item.get("city").and_then(|v| v.as_str()), Some("Toronto"));
        assert_eq!(item.get("people").and_then(|v| v.as_arr()).map(|a| a.len()), Some(1));

        let res = search(vec![("db", jstr(db.clone())), ("taken_from", jstr("2020")), ("taken_to", jstr("2020"))]);
        assert_eq!(names(&res), vec!["church.png".to_string()], "2020 date range");
        let res = search(vec![("db", jstr(db.clone())), ("city", jstr("ottawa"))]);
        assert_eq!(names(&res), vec!["snow.png".to_string()], "place filter");
        let res = search(vec![("db", jstr(db.clone())), ("lat", jnum(43.65)), ("lon", jnum(-79.38)), ("radius_km", jnum(10.0))]);
        assert_eq!(names(&res), vec!["church.png".to_string()], "radius filter");
        let res = search(vec![("db", jstr(db.clone())), ("query", jstr("person:jane"))]);
        assert_eq!(names(&res), vec!["church.png".to_string()], "people filter (query word)");
        let res = search(vec![("db", jstr(db.clone())), ("people", jarr_str(&["Jane Doe".to_string()]))]);
        assert_eq!(names(&res), vec!["church.png".to_string()], "people filter (structured)");
        let res = search(vec![("db", jstr(db.clone())), ("query", jstr("blurry:8"))]);
        assert_eq!(names(&res), vec!["church.png".to_string()], "quality word");

        // Folder scope on the database: exact folder vs recursive.
        let res = search(vec![("db", jstr(db.clone())), ("folder", jstr(dir.display().to_string()))]);
        assert_eq!(res.get("total").and_then(|v| v.as_f64()), Some(1.0), "exact folder scope");
        let res = search(vec![("db", jstr(db.clone())), ("folder", jstr(dir.display().to_string())), ("recursive", Json::Bool(true))]);
        assert_eq!(res.get("total").and_then(|v| v.as_f64()), Some(2.0), "recursive scope");

        // Sorting + paging: total counts every match.
        let res = search(vec![("db", jstr(db.clone())), ("sort", jstr("size")), ("descending", Json::Bool(true)), ("limit", jnum(1.0)), ("offset", jnum(1.0))]);
        assert_eq!(res.get("total").and_then(|v| v.as_f64()), Some(2.0));
        assert_eq!(names(&res), vec!["snow.png".to_string()], "second largest first after paging");

        // Folder source: the same filter over the files on disk.
        let res = search(vec![("source", jstr("folder")), ("folder", jstr(dir.display().to_string())),
            ("recursive", Json::Bool(true)), ("min_width", jnum(20.0))]);
        assert_eq!(res.get("source").and_then(|v| v.as_str()), Some("folder"));
        assert_eq!(names(&res), vec!["church.png".to_string()], "folder source min-width");
        let res = search(vec![("source", jstr("folder")), ("folder", jstr(dir.display().to_string())),
            ("recursive", Json::Bool(true)), ("query", jstr("snowbirds"))]);
        assert_eq!(names(&res), vec!["snow.png".to_string()], "folder source description word");

        // Bad filters are refused, not silently ignored.
        let err = execute_tool("search_images", &jobj(vec![("db", jstr(db.clone())), ("lat", jnum(43.0))]))
            .unwrap_err();
        assert!(err.contains("\"lat\" and \"lon\""), "half a centre must refuse: {err}");
        let err = execute_tool("search_images", &jobj(vec![("db", jstr(db.clone())), ("taken_from", jstr("soon"))]))
            .unwrap_err();
        assert!(err.contains("taken_from"), "bad date must refuse: {err}");

        // `list` with a filter narrows; plain `list` is unchanged.
        let plain = execute_tool("thundercraft_list_folder",
            &jobj(vec![("folder", jstr(dir.display().to_string()))])).unwrap();
        assert_eq!(plain.get("count").and_then(|v| v.as_f64()), Some(2.0), "church.png + the sub folder");
        assert!(plain.get("filtered").is_none(), "plain listing has no filtered marker");
        let narrowed = execute_tool("thundercraft_list_folder",
            &jobj(vec![("folder", jstr(dir.display().to_string())), ("query", jstr("church"))])).unwrap();
        assert_eq!(narrowed.get("filtered").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(names(&narrowed), vec!["church.png".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_and_cli_expose_search() {
        // MCP: the tool is listed with the shared filter fields,
        // and server_info advertises the search surface.
        let mut state = ProtoState::default();
        let list = parse_json(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let resp = handle_rpc(&list, &mut state, None).unwrap();
        let tools = resp.get("result").and_then(|r| r.get("tools")).and_then(|v| v.as_arr()).unwrap();
        let search_tool = tools.iter().find(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_search_images"))
            .expect("search tool listed");
        let props = search_tool.get("inputSchema").and_then(|s| s.get("properties")).unwrap();
        for key in ["source", "db", "query", "taken_from", "taken_to", "city", "radius_km",
                    "min_width", "people", "blurry_min", "limit", "offset", "sort"] {
            assert!(props.get(key).is_some(), "search schema missing {key}");
        }
        let info = server_info();
        assert!(info.get("search").is_some(), "server_info describes search");
        assert_eq!(info.get("tools").and_then(|v| v.as_arr()).map(|ts| ts.iter().any(|t| t.as_str() == Some("thundercraft_search_images"))), Some(true));

        // CLI flags land on the same parameter names, numbers as
        // numbers, dates/sizes as the strings the filter parses.
        let cli = parse_cli_args(&[
            "--query".to_string(), "church taken:2020".to_string(),
            "--taken-from".to_string(), "2019-01-01".to_string(),
            "--lat".to_string(), "43.65".to_string(), "--lon".to_string(), "-79.38".to_string(),
            "--radius-km".to_string(), "10".to_string(),
            "--min-width".to_string(), "1920".to_string(),
            "--min-size".to_string(), "1MB".to_string(),
            "--limit".to_string(), "50".to_string(),
            "--has-gps".to_string(), "--people".to_string(), "Jane Doe".to_string(),
        ]).unwrap();
        let params = params_from_flags(&cli, &[]);
        let filter = filter_from_params(&params).unwrap();
        assert_eq!(filter.query, "church");
        assert_eq!(filter.taken_from, crate::search::parse_date_period("2019-01-01").map(|p| p.0),
            "structured taken_from wins over the taken: word's own range start");
        assert_eq!(filter.centre_lat, Some(43.65));
        assert_eq!(filter.radius_km, Some(10.0));
        assert_eq!(filter.min_width, Some(1920));
        assert_eq!(filter.min_size, Some(1024 * 1024));
        assert_eq!(filter.limit, Some(50));
        assert_eq!(filter.has_gps, Some(true));
        assert_eq!(filter.people, vec!["Jane Doe".to_string()]);
    }

    #[test]
    fn rotate_flip_resize_convert_roundtrip() {
        let dir = temp_dir("ops");
        let src = dir.join("photo.png");
        write_png(&src, 40, 20, 30);
        let out_dir = dir.join("out");

        let res = execute_tool("rotate", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("degrees", jnum(90.0)),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        let rotated = paths_of(&res);
        assert_eq!(rotated.len(), 1);
        let (w, h) = image_dims(Path::new(&rotated[0]));
        assert_eq!((w, h), (20, 40), "90 degree rotation swaps dimensions");

        let res = execute_tool("mirror", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));

        let res = execute_tool("resize", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("width", jnum(10.0)),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        let resized = paths_of(&res);
        let (w, h) = image_dims(Path::new(&resized[0]));
        assert_eq!((w, h), (10, 5), "width-only resize keeps aspect");

        let res = execute_tool("convert", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("format", jstr("jpg")),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        let converted = paths_of(&res);
        assert!(converted[0].ends_with(".jpg"), "{}", converted[0]);
        assert!(crate::thumbnails::open_image(Path::new(&converted[0])).is_ok());

        // Default output keeps the original untouched.
        assert!(src.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_resize_roundtrip_dry_run_keep_original_and_flags() {
        let dir = temp_dir("smart");
        let src = dir.join("IMG_9.jpg");
        // Noisy quality-95 JPEG: far over a 60 KB target, and a
        // quality-85 re-encode is well under this size.
        let mut seed: u32 = 0x8765_4321;
        let img = image::RgbImage::from_fn(400, 300, |_, _| {
            seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5;
            image::Rgb([(seed % 251) as u8, (seed >> 8 % 251) as u8, (seed >> 16 % 251) as u8])
        });
        {
            let f = fs::File::create(&src).unwrap();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(f, 95);
            enc.encode_image(&img).unwrap();
        }
        let before = fs::read(&src).unwrap();
        let base = vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("target_bytes", jnum(60_000.0)),
            ("tolerance_percent", jnum(0.0)),
        ];

        // Dry run: full table row, file untouched.
        let mut p = base.clone();
        p.push(("dry_run", Json::Bool(true)));
        let res = execute_tool("smart-shrink", &jobj(p)).unwrap();
        assert_eq!(res.get("tool").and_then(|v| v.as_str()), Some("thundercraft_smart_resize_images"));
        assert_eq!(res.get("dry_run").and_then(|v| v.as_bool()), Some(true));
        let item = &res.get("items").and_then(|v| v.as_arr()).unwrap()[0];
        assert!(matches!(item.get("action_code").and_then(|v| v.as_str()), Some("reencoded" | "resized")), "dry-run action: {:?}", item.get("action"));
        let planned = item.get("new_size_bytes").and_then(|v| v.as_f64()).unwrap();
        assert!(planned <= 60_000.0, "planned size fits the target: {planned}");
        assert_eq!(item.get("original_width").and_then(|v| v.as_f64()), Some(400.0));
        assert_eq!(fs::read(&src).unwrap(), before, "dry run writes nothing");

        // Real run, keep-original: shrunk photo at the old name, the
        // original beside it byte-for-byte, written size == planned.
        let mut p = base.clone();
        p.push(("keep_original", Json::Bool(true)));
        let res = execute_tool("thundercraft_smart_resize_images", &jobj(p)).unwrap();
        assert_eq!(res.get("written").and_then(|v| v.as_f64()), Some(1.0));
        assert_eq!(fs::read(dir.join("IMG_9-original.jpg")).unwrap(), before);
        assert_eq!(fs::metadata(&src).unwrap().len() as f64, planned);

        // Second run: already fits, left alone, no new -original.
        let res = execute_tool("smart_resize", &jobj(base)).unwrap();
        let item = &res.get("items").and_then(|v| v.as_arr()).unwrap()[0];
        assert_eq!(item.get("action_code").and_then(|v| v.as_str()), Some("already_fits"));
        assert_eq!(res.get("already_fits").and_then(|v| v.as_f64()), Some(1.0));

        // CLI flags land on the same parameter names.
        let cli = parse_cli_args(&[
            "--target-size".to_string(), "1.3MB".to_string(),
            "--tolerance".to_string(), "5".to_string(),
            "--max-passes".to_string(), "2".to_string(),
            "--keep-original".to_string(), "--dry-run".to_string(),
        ]).unwrap();
        let params = params_from_flags(&cli, &[]);
        let opts = smart_options_from_params(&params).unwrap();
        assert_eq!(opts.target_bytes, (1.3f64 * 1024.0 * 1024.0).round() as u64);
        assert_eq!(opts.tolerance_percent, 5.0);
        assert_eq!(opts.max_passes, 2);
        assert!(opts.keep_original && opts.dry_run);

        // The tool is listed for MCP with its fields.
        let defs = tool_defs();
        let smart_tool = defs.iter().find(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_smart_resize_images"))
            .expect("smart resize tool listed");
        let props = smart_tool.get("inputSchema").and_then(|s| s.get("properties")).unwrap();
        for key in ["target_mb", "tolerance_percent", "max_passes", "keep_original", "dry_run", "recursive"] {
            assert!(props.get(key).is_some(), "smart schema missing {key}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crop_and_straighten_roundtrip() {
        let dir = temp_dir("cropstraighten");
        let src = dir.join("photo.png");
        write_png(&src, 300, 200, 40);
        let out_dir = dir.join("out");

        // Pixel box: x/y/width/height, clamped inside the photo.
        let res = execute_tool("crop", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("x", jnum(10.0)), ("y", jnum(20.0)),
            ("width", jnum(100.0)), ("height", jnum(50.0)),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));
        let one = paths_of(&res);
        assert!(one[0].ends_with("photo_cropped.png"), "{}", one[0]);
        assert_eq!(image_dims(Path::new(&one[0])), (100, 50));

        // Fractions go through the window's crop (floor/ceil edges):
        // .25.. .75 of 300 wide and .2.. .8 of 200 tall is 150x120.
        let res = execute_tool("thundercraft_crop_images", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("left", jnum(0.25)), ("top", jnum(0.2)),
            ("right", jnum(0.75)), ("bottom", jnum(0.8)),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        let two = paths_of(&res);
        assert_eq!(image_dims(Path::new(&two[0])), (150, 120), "fraction crop matches the big view");

        // Rect shorthand and a centred ratio box.
        let res = execute_tool("crop_images", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("rect", Json::Arr(vec![jnum(0.0), jnum(0.0), jnum(60.0), jnum(30.0)])),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        assert_eq!(image_dims(Path::new(&paths_of(&res)[0])), (60, 30));
        let res = execute_tool("crop", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("ratio", jstr("16:9")),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        // Largest 16:9 box in 300x200: height limits, 200*16/9 = 356 > 300
        // so width limits instead: 300 x round(300*9/16)=169.
        assert_eq!(image_dims(Path::new(&paths_of(&res)[0])), (300, 169));

        // Straighten by angle, cropped corners (the default): the big
        // view's documented sizes for 300x200 at 35 degrees.
        let res = execute_tool("straighten", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("angle", jnum(35.0)),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));
        let level = paths_of(&res);
        assert!(level[0].ends_with("photo_straightened.png"), "{}", level[0]);
        assert_eq!(image_dims(Path::new(&level[0])), (178, 118), "35 degrees cropped matches the big view");

        // Same turn with white corners kept: the bounding box.
        let res = execute_tool("straighten_images", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("angle", jnum(45.0)),
            ("crop_image", Json::Bool(false)),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        assert_eq!(image_dims(Path::new(&paths_of(&res)[0])), (354, 354));

        // Level a 35-degree line in horizontal mode: correction -35,
        // the same cropped size as angle -35.
        let res = execute_tool("thundercraft_straighten_images", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("line_angle", jnum(35.0)),
            ("mode", jstr("horizontal")),
            ("out_dir", jstr(out_dir.display().to_string())),
        ])).unwrap();
        assert_eq!(image_dims(Path::new(&paths_of(&res)[0])), (178, 118));

        // Missing descriptions refuse, and a dry run writes nothing but
        // still reports the planned output.
        assert!(execute_tool("crop", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
        ])).is_err(), "crop without a rectangle must refuse");
        assert!(execute_tool("straighten", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
        ])).is_err(), "straighten without an angle or line must refuse");
        let dry_out = dir.join("dry");
        let res = execute_tool("straighten", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("angle", jnum(10.0)),
            ("out_dir", jstr(dry_out.display().to_string())),
            ("dry_run", Json::Bool(true)),
        ])).unwrap();
        assert_eq!(res.get("dry_run").and_then(|v| v.as_bool()), Some(true));
        assert!(!dry_out.join("photo_straightened.png").exists(), "dry run must not write");

        // Originals are untouched throughout.
        assert_eq!(image_dims(&src), (300, 200));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_can_crop_and_straighten() {
        let dir = temp_dir("batchcrop");
        let input = dir.join("in");
        fs::create_dir_all(&input).unwrap();
        write_png(&input.join("one.png"), 300, 200, 5);
        write_png(&input.join("two.png"), 10, 10, 5);
        let out = dir.join("out");
        let params = jobj(vec![
            ("folder", jstr(input.display().to_string())),
            // Only wide-enough images are batched (shared filter).
            ("query", jstr("min-width:100")),
            ("out_dir", jstr(out.display().to_string())),
            ("actions", Json::Arr(vec![
                jobj(vec![("cmd", jstr("crop")), ("params", jobj(vec![
                    ("left", jnum(0.0)), ("top", jnum(0.0)),
                    ("right", jnum(1.0)), ("bottom", jnum(0.5)),
                ]))]),
                jobj(vec![("cmd", jstr("straighten")), ("angle", jnum(0.0))]),
            ])),
        ]);
        let res = execute_tool("batch", &params).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(2.0));
        let produced = out.join("one_cropped.png");
        assert!(produced.exists(), "batch crop output missing");
        assert_eq!(image_dims(&produced), (300, 100), "crop then a zero straighten keeps the cropped size");
        assert_eq!(image_dims(&input.join("one.png")), (300, 200), "original untouched");
        assert!(!out.join("two_cropped.png").exists(), "the filtered-out photo was not batched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_lists_crop_and_straighten() {
        let mut state = ProtoState::default();
        let list = parse_json(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let resp = handle_rpc(&list, &mut state, None).unwrap();
        let tools = resp.get("result").and_then(|r| r.get("tools")).and_then(|v| v.as_arr()).unwrap();
        assert!(tools.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_crop_images")));
        assert!(tools.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_straighten_images")));
        // The crop tool's schema documents the rectangle forms.
        let crop = tools.iter().find(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_crop_images")).unwrap();
        let props = crop.get("inputSchema").and_then(|s| s.get("properties")).unwrap();
        for key in ["rect", "left", "ratio", "width"] {
            assert!(props.get(key).is_some(), "crop schema missing {key}");
        }
        let straighten = tools.iter().find(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_straighten_images")).unwrap();
        let props = straighten.get("inputSchema").and_then(|s| s.get("properties")).unwrap();
        for key in ["angle", "line_angle", "mode", "crop_image"] {
            assert!(props.get(key).is_some(), "straighten schema missing {key}");
        }
    }

    #[test]
    fn cli_flags_for_crop_and_straighten() {
        let cli = parse_cli_args(&[
            "a.jpg".to_string(), "--x".to_string(), "10".to_string(),
            "--width".to_string(), "100".to_string(), "--height".to_string(), "50".to_string(),
            "--ratio".to_string(), "16:9".to_string(),
        ]).unwrap();
        let params = params_from_flags(&cli, &[]);
        assert_eq!(params.get("x").and_then(|v| v.as_f64()), Some(10.0));
        assert_eq!(params.get("width").and_then(|v| v.as_f64()), Some(100.0));
        assert_eq!(params.get("ratio").and_then(|v| v.as_str()), Some("16:9"));

        let cli = parse_cli_args(&[
            "a.jpg".to_string(), "--line-angle".to_string(), "-4".to_string(),
            "--mode".to_string(), "auto".to_string(), "--no-crop".to_string(),
        ]).unwrap();
        let params = params_from_flags(&cli, &[]);
        assert_eq!(params.get("line_angle").and_then(|v| v.as_f64()), Some(-4.0));
        assert_eq!(params.get("mode").and_then(|v| v.as_str()), Some("auto"));
        assert_eq!(params.get("crop_image").and_then(|v| v.as_bool()), Some(false));
        // `--angle -4`: -4 is the value, not a flag.
        let cli = parse_cli_args(&["a.jpg".to_string(), "--angle".to_string(), "-4".to_string()]).unwrap();
        assert_eq!(cli.flag("angle"), Some("-4"));
    }

    #[test]
    fn rename_template_and_conflicts() {
        let dir = temp_dir("rename");
        let a = dir.join("IMG_a.jpg");
        let b = dir.join("IMG_b.jpg");
        write_png(&a, 8, 8, 1);
        write_png(&b, 8, 8, 2);
        let params = jobj(vec![
            ("paths", jarr_str(&[a.display().to_string(), b.display().to_string()])),
            ("template", jstr("Photo_###")),
            ("dry_run", Json::Bool(true)),
        ]);
        let res = execute_tool("rename", &params).unwrap();
        let outs = paths_of(&res);
        assert!(outs[0].ends_with("Photo_001.jpg"), "{outs:?}");
        assert!(outs[1].ends_with("Photo_002.jpg"), "{outs:?}");
        assert!(a.exists(), "dry run must not move files");

        let mut params2 = params.clone();
        if let Json::Obj(pairs) = &mut params2 {
            pairs.retain(|(k, _)| k != "dry_run");
        }
        let res = execute_tool("rename", &params2).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(2.0));
        assert!(dir.join("Photo_001.jpg").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_move_duplicate_delete_guards() {
        let dir = temp_dir("files");
        let src = dir.join("shot.png");
        write_png(&src, 6, 6, 9);
        let dest = dir.join("dest");

        let res = execute_tool("copy", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("to", jstr(dest.display().to_string())),
        ])).unwrap();
        assert!(dest.join("shot.png").exists());
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));

        let res = execute_tool("duplicate", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
        ])).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));
        assert!(dir.join("shot_copy.png").exists());

        // Delete without confirm refuses.
        let victim = dest.join("shot.png");
        let res = execute_tool("delete", &jobj(vec![
            ("paths", jarr_str(&[victim.display().to_string()])),
        ]));
        assert!(res.is_err(), "delete without confirm must refuse");
        assert!(victim.exists());

        let res = execute_tool("move", &jobj(vec![
            ("paths", jarr_str(&[src.display().to_string()])),
            ("to", jstr(dest.display().to_string())),
            ("overwrite", Json::Bool(true)),
        ])).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));
        assert!(!src.exists());

        let res = execute_tool("delete", &jobj(vec![
            ("paths", jarr_str(&[dest.join("shot.png").display().to_string()])),
            ("confirm", Json::Bool(true)),
        ])).unwrap();
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(1.0));
        assert!(!dest.join("shot.png").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_applies_actions_to_folder() {
        let dir = temp_dir("batch");
        let input = dir.join("in");
        fs::create_dir_all(&input).unwrap();
        write_png(&input.join("one.png"), 20, 10, 5);
        write_png(&input.join("two.png"), 20, 10, 6);
        let out = dir.join("out");
        let params = jobj(vec![
            ("folder", jstr(input.display().to_string())),
            ("out_dir", jstr(out.display().to_string())),
            ("actions", Json::Arr(vec![
                jobj(vec![("cmd", jstr("rotate")), ("params", jobj(vec![("degrees", jnum(90.0))]))]),
                jobj(vec![("cmd", jstr("resize")), ("width", jnum(5.0))]),
            ])),
        ]);
        let res = execute_tool("batch", &params).unwrap();
        // Two files times two actions = four applied steps.
        assert_eq!(res.get("succeeded").and_then(|v| v.as_f64()), Some(4.0));
        let produced = out.join("one_rotated.png");
        assert!(produced.exists(), "batch first-step output missing");
        let (w, h) = image_dims(&produced);
        assert_eq!((w, h), (5, 10), "rotate then width-resize: 20x10 -> 10x20 -> 5x10");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_initialize_tools_and_call() {
        let dir = temp_dir("mcp");
        write_png(&dir.join("pic.png"), 12, 12, 3);
        let mut state = ProtoState::default();
        let init = parse_json(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","clientInfo":{{"name":"test"}}}}}}"#)).unwrap();
        let resp = handle_rpc(&init, &mut state, None).unwrap();
        assert_eq!(resp.get("result").and_then(|r| r.get("protocolVersion")).and_then(|v| v.as_str()), Some("2025-06-18"));
        assert_eq!(resp.get("result").and_then(|r| r.get("serverInfo")).and_then(|r| r.get("name")).and_then(|v| v.as_str()), Some("thundercraft"));

        let notif = parse_json(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).unwrap();
        assert!(handle_rpc(&notif, &mut state, None).is_none());

        let list = parse_json(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let resp = handle_rpc(&list, &mut state, None).unwrap();
        let tools = resp.get("result").and_then(|r| r.get("tools")).and_then(|v| v.as_arr()).unwrap();
        assert!(tools.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_rotate_images")));
        assert!(tools.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some("thundercraft_delete_images")));

        let call = parse_json(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"thundercraft_list_folder","arguments":{{"folder":"{}"}}}}}}"#,
            dir.display().to_string().replace('\\', "\\\\"))).unwrap();
        let resp = handle_rpc(&call, &mut state, None).unwrap();
        let text = resp.get("result").and_then(|r| r.get("structuredContent")).and_then(|r| r.get("count")).and_then(|v| v.as_f64());
        assert_eq!(text, Some(1.0));

        let unknown = parse_json(r#"{"jsonrpc":"2.0","id":4,"method":"nope/nope"}"#).unwrap();
        let resp = handle_rpc(&unknown, &mut state, None).unwrap();
        assert_eq!(resp.get("error").and_then(|e| e.get("code")).and_then(|v| v.as_f64()), Some(-32601.0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_health_and_auth() {
        let (status, _, body, _) = http_respond(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:8787\r\n\r\n", None, None);
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("\"server\":\"thundercraft\""));

        let (status, _, _, _) = http_respond(b"GET /health HTTP/1.1\r\nHost: evil.example\r\n\r\n", None, None);
        assert_eq!(status, 403);

        let req = b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 52\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}";
        let (status, _, body, _) = http_respond(req, Some("secret"), None);
        assert_eq!(status, 401);
        let (status, _, body2, session) = http_respond(req, None, None);
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body2).contains("thundercraft_list_folder"));
        assert!(session.is_none(), "only initialize gets a session id");
    }

    #[test]
    fn cli_run_cmd_params_pair_in_order() {
        let args: Vec<String> = ["pic.png", "--cmd", "resize", "--params", "{\"width\":320}",
            "--cmd", "convert", "--params", "{\"format\":\"jpg\"}", "--out", "done.jpg"]
            .iter().map(|s| s.to_string()).collect();
        let cli = parse_cli_args(&args).unwrap();
        assert_eq!(cli.flag("cmd#0"), Some("resize"));
        assert_eq!(cli.flag("params#0"), Some("{\"width\":320}"));
        assert_eq!(cli.flag("cmd#1"), Some("convert"));
        assert_eq!(cli.flag("params#1"), Some("{\"format\":\"jpg\"}"));
        assert_eq!(cli.flag("__cmd_count"), Some("2"));
    }

    #[test]
    fn sync_duplicate_and_apply_tools_are_exposed_and_confirmed() {
        let names: Vec<String> = tool_defs().iter()
            .filter_map(|tool| tool.get("name").and_then(|value| value.as_str()).map(|value| value.to_string()))
            .collect();
        assert!(names.iter().any(|name| name == "thundercraft_sync_photos"));
        assert!(names.iter().any(|name| name == "thundercraft_find_duplicates"));
        assert!(names.iter().any(|name| name == "thundercraft_apply_photo_plan"));

        let dir = temp_dir("apply-plan");
        let left = dir.join("left");
        let right = dir.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(left.join("a.jpg"), b"same").unwrap();
        let planned = execute_tool("thundercraft_sync_photos", &jobj(vec![
            ("left", jstr(left.display().to_string())),
            ("right", jstr(right.display().to_string())),
            ("mode", jstr("review")),
        ])).unwrap();
        let plan_id = planned.get("plan_id").and_then(|value| value.as_str()).unwrap();
        assert!(execute_tool("thundercraft_apply_photo_plan", &jobj(vec![
            ("plan_id", jstr(plan_id.to_string())),
        ])).is_err());
        let applied = execute_tool("thundercraft_apply_photo_plan", &jobj(vec![
            ("plan_id", jstr(plan_id.to_string())),
            ("confirm", Json::Bool(true)),
        ])).unwrap();
        assert_eq!(applied.get("completed").and_then(|value| value.as_f64()), Some(0.0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconciliation_stages_explicit_direction_and_keeps_other_files() {
        let dir = temp_dir("reconcile");
        let left = dir.join("left");
        let right = dir.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(left.join("A.jpg"), b"left").unwrap();
        fs::write(right.join("B.jpg"), b"right").unwrap();
        let result = execute_tool("sync_photos", &jobj(vec![
            ("left", jstr(left.display().to_string())), ("right", jstr(right.display().to_string())),
        ])).unwrap();
        let plan_id = result.get("plan_id").and_then(|v| v.as_str()).unwrap();
        let rows = result.get("rows").and_then(|v| v.as_arr()).unwrap();
        assert_eq!(rows.len(), 2);
        let a = rows.iter().find(|r| r.get("relative_path").and_then(|v| v.as_str()) == Some("a.jpg")).unwrap();
        assert_eq!(a.get("display_path").and_then(|v| v.as_str()), Some("A.jpg"));
        let actions = a.get("options").and_then(|v| v.get("right")).and_then(|v| v.as_arr()).unwrap();
        let destination = right.join("A.jpg").display().to_string();
        assert_eq!(actions[0].get("destination").and_then(|v| v.as_str()), Some(destination.as_str()));
        let applied = execute_tool("apply_photo_plan", &jobj(vec![
            ("plan_id", jstr(plan_id)), ("confirm", Json::Bool(true)),
            ("decisions", jobj(vec![("a.jpg", jstr("right"))])),
        ])).unwrap();
        assert_eq!(applied.get("completed").and_then(|v| v.as_f64()), Some(1.0));
        assert!(right.join("A.jpg").exists());
        assert!(!left.join("B.jpg").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_entry_detection_skips_gui_args() {
        assert!(cli_entry(&["thundercraft".into()]).is_none());
        assert!(cli_entry(&["thundercraft".into(), "--screenshot".into(), "x.png".into()]).is_none());
        assert!(cli_entry(&["thundercraft".into(), "C:\\Photos".into()]).is_none());
        assert!(cli_entry(&["thundercraft".into(), "--mode".into(), "map".into()]).is_none());
        assert!(cli_entry(&["thundercraft".into(), "--control".into()]).is_none());
        assert!(cli_entry(&["thundercraft".into(), "--cli".into(), "version".into()]).is_some());
        assert!(cli_entry(&["thundercraft-cli".into(), "version".into()]).is_some());
    }
}
