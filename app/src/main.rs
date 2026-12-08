mod automation;
mod cache_db;
mod descriptions;
mod faces;
mod thumbnails;

use eframe::{egui, NativeOptions};
use egui::{Align2, Color32, Context, FontId, Pos2, RichText, Sense, Stroke, TextureHandle, Vec2, ViewportBuilder};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

// ---------- palette (matched to the reference pictures) ----------
const TOP_BG: Color32 = Color32::from_rgb(37, 37, 37);
const PANEL_BG: Color32 = Color32::from_rgb(37, 37, 37);
const BAR_BG: Color32 = Color32::from_rgb(37, 37, 37);
const CELL_BG: Color32 = Color32::from_rgb(57, 57, 57);
const CELL_BG_HI: Color32 = Color32::from_rgb(68, 68, 68);
const LINE: Color32 = Color32::from_rgb(18, 18, 18);
const CELL_LINE: Color32 = Color32::from_rgb(24, 24, 24);
const TXT: Color32 = Color32::from_rgb(210, 210, 210);
const MUTED: Color32 = Color32::from_rgb(155, 155, 155);
const TAB_SEL: Color32 = Color32::from_rgb(109, 109, 109);
const BLUE: Color32 = Color32::from_rgb(74, 138, 196);
const ORANGE: Color32 = Color32::from_rgb(232, 126, 58);
const YELLOW_TOP: Color32 = Color32::from_rgb(250, 226, 138);
const YELLOW_BOT: Color32 = Color32::from_rgb(232, 197, 92);
const BADGE: Color32 = Color32::from_rgb(122, 116, 52);

/// The largest rect with the image's own aspect ratio that fits inside
/// `space`, centred in it. A portrait photo in a wide tile gets a tall,
/// narrow rect (empty background either side); a wide photo in a wide
/// tile gets empty background above and below — never a stretched photo.
fn fitted_rect(space: egui::Rect, natural: Vec2) -> egui::Rect {
    if natural.x <= 0.0 || natural.y <= 0.0 || space.width() <= 0.0 || space.height() <= 0.0 {
        return space;
    }
    let scale = (space.width() / natural.x).min(space.height() / natural.y);
    egui::Rect::from_center_size(space.center(), natural * scale)
}

/// Zoom that fits an image inside `space`, as the single-image View does:
/// shrink to fit when the photo is larger than the window, but NEVER
/// enlarge it past 100% (1.0). A small photo therefore sits at its true
/// pixel size with empty background around it instead of being stretched
/// up to fill the window. (Attachments picture-19/20: the fitted portrait
/// photo reads 45%, the press-and-hold view reads a true 100%.)
fn fitted_zoom(space_size: Vec2, natural: Vec2) -> f32 {
    if natural.x <= 0.0 || natural.y <= 0.0 || space_size.x <= 0.0 || space_size.y <= 0.0 {
        return 1.0;
    }
    (space_size.x / natural.x).min(space_size.y / natural.y).min(1.0).max(0.01)
}

/// The scale shown in the status bar: the ABSOLUTE display zoom as a
/// percentage of the photo's own pixels (fitted 45% reads "45%", an
/// actual-pixels view reads "100%") — not a percentage relative to the
/// fit, which always read 100% however the window was sized.
fn view_percent(zoom: f32) -> i32 {
    (zoom * 100.0).round() as i32
}

/// How the single-image View is sized (the Zoom submenu in the person's
/// picture-21). FitImage/FullSize/FitWidth/FitHeight persist across
/// photos when stepping (the new photo is sized the same way); Custom
/// is an explicit percentage (Num +/-, Zoom To..., or a carried-over
/// Zoom Lock percentage) and resets to FitImage on the next photo
/// unless Zoom Lock is on.
#[derive(Clone, Copy, PartialEq, Debug)]
enum ZoomMode { FitImage, FullSize, FitWidth, FitHeight, Custom }

/// Fit Width (Alt+Right): the photo spans the full width of the window
/// (may exceed 100% for a narrow photo, so a tall photo can be read by
/// panning up/down). Fit Height (Alt+Down) is the same for the height.
/// Deliberately NOT capped at 100% like Fit Image: filling one axis is
/// the point of these two (an estimate — the pictures do not prove it).
fn fit_width_zoom(viewport: Vec2, natural: Vec2) -> f32 {
    if natural.x <= 0.0 || viewport.x <= 0.0 { return 1.0; }
    (viewport.x / natural.x).clamp(0.02, 20.0)
}
fn fit_height_zoom(viewport: Vec2, natural: Vec2) -> f32 {
    if natural.y <= 0.0 || viewport.y <= 0.0 { return 1.0; }
    (viewport.y / natural.y).clamp(0.02, 20.0)
}

/// Num +/- zoom steps through these exact percentages (the person:
/// "Zoom + / - seems to be in %, 7, 10, 15, 20, 30, 50, 70, 100, 150,
/// 200, 300, 500, 700, 1000, 2000%" — and below 7%: "5%, 3%, 2% 1%").
/// Each press moves to the next rung above (or below) whatever
/// percentage is on screen now — a fitted view between rungs (say 45%)
/// zooms in to 50% and out to 30%; sitting exactly on a rung (100%)
/// moves to the next one (150% / 70%), and at 7% zooming out goes to
/// 5%, then 3%, 2% and finally 1%. The ends stay put (2000% in, 1%
/// out). A not-yet-known current zoom (0.0) is treated as 100%, so the
/// first press goes to 150% / 70%.
const ZOOM_LADDER_PCT: [f32; 19] = [1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 15.0, 20.0, 30.0, 50.0, 70.0, 100.0, 150.0, 200.0, 300.0, 500.0, 700.0, 1000.0, 2000.0];

fn zoom_step_in(current: f32) -> f32 {
    let base = if current > 0.0 { current } else { 1.0 };
    let pct = base * 100.0;
    ZOOM_LADDER_PCT.iter().find(|&&p| p > pct + 0.5)
        .map(|&p| p / 100.0)
        .unwrap_or(*ZOOM_LADDER_PCT.last().unwrap() / 100.0)
}
fn zoom_step_out(current: f32) -> f32 {
    let base = if current > 0.0 { current } else { 1.0 };
    let pct = base * 100.0;
    ZOOM_LADDER_PCT.iter().rev().find(|&&p| p < pct - 0.5)
        .map(|&p| p / 100.0)
        .unwrap_or(base)
}

/// Mouse-wheel scrolling in View means next/previous photo (the person:
/// "mouse scroll wheel is next/previous image"), NOT zoom. One wheel
/// notch accumulates to about 50 units of egui scroll delta (the same
/// threshold the map zoom uses), so trackpad trickles do not skip
/// photos. Returns (steps, remaining accumulator): positive steps move
/// forward (wheel down/towards = next photo, delta negative in egui),
/// negative steps move back (wheel up/away = previous photo).
fn wheel_step(acc: f32, delta: f32) -> (isize, f32) {
    let mut acc = acc + delta;
    let mut steps: isize = 0;
    while acc <= -50.0 { steps += 1; acc += 50.0; }
    while acc >= 50.0 { steps -= 1; acc -= 50.0; }
    (steps, acc)
}

/// Pan offset for a press-and-hold at 100% that keeps the image point
/// under the cursor under the cursor: the point's offset from the image
/// centre (in image pixels at the old zoom) becomes its offset at 1:1.
fn hold_pan_for_point(rect_center: egui::Pos2, old_center: egui::Pos2, old_zoom: f32, point: egui::Pos2) -> Vec2 {
    let image_offset = (point - old_center) / old_zoom.max(0.01);
    let new_center = point - image_offset;
    new_center - rect_center
}

/// Clamp a pan offset (image centre relative to the viewport centre):
/// an axis where the image is no larger than the viewport stays centred;
/// an axis where it overflows stops at its edges, so the photo can be
/// panned to either edge but never dragged off into the background.
fn clamp_pan(pan: Vec2, viewport: Vec2, display: Vec2) -> Vec2 {
    let clamp_axis = |p: f32, view: f32, disp: f32| -> f32 {
        if disp <= view { 0.0 } else { p.clamp(-(disp - view) / 2.0, (disp - view) / 2.0) }
    };
    Vec2::new(
        clamp_axis(pan.x, viewport.x, display.x),
        clamp_axis(pan.y, viewport.y, display.y),
    )
}

/// Paint a thumbnail at its correct ratio inside `space`: the whole box is
/// first filled with `bg` (the empty area the photo does not cover), then
/// the photo is centred in it at its own aspect ratio. (egui's
/// `Image::paint_at` would stretch the photo to fill the box exactly,
/// which is what made portrait photos look squashed wide before.)
fn paint_fitted_thumbnail(ui: &egui::Ui, handle: &TextureHandle, space: egui::Rect, bg: Color32) {
    ui.painter().rect_filled(space, 2.0, bg);
    let fitted = fitted_rect(space, handle.size_vec2());
    let clipped = ui.painter().with_clip_rect(space);
    clipped.add(egui::Shape::image(
        handle.id(),
        fitted,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    ));
}

/// Paint a dotted border around `rect` (short dashes along the
/// perimeter), as on the current basket picture in the reference
/// pictures. egui strokes are solid, so the dashes are drawn one by
/// one.
fn paint_dotted_rect(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let r = rect.shrink(1.5);
    let stroke = egui::Stroke::new(1.5_f32, color);
    let dash = 4.0_f32;
    let step = 7.0_f32;
    let corners = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()];
    for i in 0..4 {
        let start = corners[i];
        let end = corners[(i + 1) % 4];
        let dir = end - start;
        let len = dir.length();
        if len <= 0.0 { continue; }
        let unit = dir / len;
        let mut t = 0.0_f32;
        while t < len {
            let a = start + unit * t;
            let b = start + unit * (t + dash).min(len);
            painter.line_segment([a, b], stroke);
            t += step;
        }
    }
}

// ---------- OpenStreetMap slippy-map maths ----------
// The standard Web-Mercator tiling used by openstreetmap.org:
// world pixel x = (lon+180)/360 * 256 * 2^z
// world pixel y = (1 - ln(tan(lat) + sec(lat)) / PI) / 2 * 256 * 2^z
// Tile (tx, ty) at zoom z is the 256px square whose top-left world
// pixel is (tx*256, ty*256), served from
// https://tile.openstreetmap.org/z/x/y.png . Using exactly this (and
// the same projection for photo pins) is what puts a pin on the same
// road it is on at openstreetmap.org. No person's real coordinates
// are baked into this file: tests use a generic downtown point, and
// the built-in sample photos cluster around a neutral city centre.
const TILE_PX: f64 = 256.0;
const MAX_MERCATOR_LAT: f64 = 85.05112878;

fn world_xy(lat: f64, lon: f64, zoom: i32) -> (f64, f64) {
    let n = (1i64 << zoom.max(0).min(30)) as f64;
    let lat = lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let lon = lon.clamp(-180.0, 180.0);
    let x = (lon + 180.0) / 360.0 * n * TILE_PX;
    let lat_rad = lat.to_radians();
    let y = (1.0 - ((lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI)) / 2.0 * n * TILE_PX;
    (x, y)
}

fn latlon_from_world(x: f64, y: f64, zoom: i32) -> (f64, f64) {
    let n = (1i64 << zoom.max(0).min(30)) as f64;
    let lon = x / (n * TILE_PX) * 360.0 - 180.0;
    // Exact inverse of the forward formula: lat = atan(sinh(PI*(1-2y/world))).
    let m = std::f64::consts::PI * (1.0 - 2.0 * y / (n * TILE_PX));
    let lat = m.sinh().atan().to_degrees();
    (lat, lon)
}

/// Position in the (shortened) visible list to show after deleting the
/// photo that was at `pos_before`: the next photo slides into the same
/// place, deleting the last visible photo lands on the new last one,
/// and an empty list has nowhere to land.
fn index_after_delete(pos_before: Option<usize>, visible_len: usize) -> Option<usize> {
    if visible_len == 0 { return None; }
    Some(pos_before.unwrap_or(0).min(visible_len - 1))
}

fn latlon_to_tile(lat: f64, lon: f64, zoom: i32) -> (i64, i64) {
    let (x, y) = world_xy(lat, lon, zoom);
    let max = (1i64 << zoom.max(0).min(30)) - 1;
    (((x / TILE_PX).floor() as i64).clamp(0, max), ((y / TILE_PX).floor() as i64).clamp(0, max))
}

fn osm_tile_url(zoom: i32, tx: i64, ty: i64) -> String {
    format!("https://tile.openstreetmap.org/{}/{}/{}.png", zoom, tx, ty)
}

fn tile_cache_path(zoom: i32, tx: i64, ty: i64) -> PathBuf {
    env::temp_dir().join("craft_photo_map_tiles").join(zoom.to_string()).join(format!("{}_{}.png", tx, ty))
}

fn fetch_osm_tile_bytes(key: (i32, i64, i64)) -> Result<Vec<u8>, String> {
    let (zoom, tx, ty) = key;
    let cache = tile_cache_path(zoom, tx, ty);
    if let Ok(bytes) = fs::read(&cache) {
        if !bytes.is_empty() { return Ok(bytes); }
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout_read(std::time::Duration::from_secs(8))
        .timeout_write(std::time::Duration::from_secs(5))
        .build();
    let resp = agent.get(&osm_tile_url(zoom, tx, ty))
        .set("User-Agent", "CraftAnythingPhotoManager/0.1 (personal photo map; tile.openstreetmap.org)")
        .call()
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    resp.into_reader().read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if let Some(par) = cache.parent() { let _ = fs::create_dir_all(par); }
    let _ = fs::write(&cache, &bytes);
    Ok(bytes)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode { Manage, View, Map, Timeline, People }

#[derive(Clone, Copy, PartialEq)]
enum SortKind { Name, Size, Type, DateTaken, Modified, Dimensions }
impl SortKind {
    fn label(self) -> &'static str {
        match self { SortKind::Name => "Filename", SortKind::Size => "Size (KB)", SortKind::Type => "Image Type",
            SortKind::DateTaken => "Date Taken", SortKind::Modified => "Modified Date", SortKind::Dimensions => "Image Dimensions" }
    }
    fn all() -> [SortKind; 6] { [SortKind::Name, SortKind::Size, SortKind::Type, SortKind::DateTaken, SortKind::Modified, SortKind::Dimensions] }
}

// ---------- Windows default image viewer ----------
// "Assign File Open default": register this program (the current
// exe) as the opening app for the common picture extensions, the
// way handing a photo file to the program opens it straight in
// View. Writes only under HKCU (no admin rights): a ThunderCraft
// ProgId whose open command is "<exe>" "%1", and each extension
// class pointing at it. Modern Windows keeps its own protected
// UserChoice per extension, so after registering the status line
// tells the person to pick ThunderCraft once in Settings > Default
// apps if Windows still opens another app — the ProgId makes it
// appear there as a choice.
const DEFAULT_VIEWER_EXTS: [&str; 8] = ["jpg", "jpeg", "png", "bmp", "gif", "webp", "tif", "tiff"];
const DEFAULT_VIEWER_PROGID: &str = "ThunderCraftPhoto";

/// The `reg add …` argument lists that register `exe` as the
/// picture-opening app. Pure (no registry touched) so it is
/// testable and can be printed with `--default-viewer-commands`.
fn default_viewer_reg_commands(exe: &Path) -> Vec<Vec<String>> {
    let exe_txt = exe.display().to_string().replace('"', "");
    let mut cmds: Vec<Vec<String>> = Vec::new();
    let mut add = |key: &str, value: String| {
        cmds.push(vec!["add".to_string(), key.to_string(), "/ve".to_string(), "/t".to_string(),
            "REG_SZ".to_string(), "/d".to_string(), value, "/f".to_string()]);
    };
    let prog = format!(r"HKCU\Software\Classes\{DEFAULT_VIEWER_PROGID}");
    add(&prog, "ThunderCraft Photo".to_string());
    add(&format!(r"{prog}\DefaultIcon"), format!(r#""{exe_txt}",0"#));
    add(&format!(r"{prog}\shell\open\command"), format!(r#""{exe_txt}" "%1""#));
    for ext in DEFAULT_VIEWER_EXTS {
        add(&format!(r"HKCU\Software\Classes\.{ext}"), DEFAULT_VIEWER_PROGID.to_string());
    }
    cmds
}

/// Register this exe as the default picture opener (Windows).
/// Returns the status message to show the person.
#[cfg(target_os = "windows")]
fn register_default_viewer() -> Result<String, String> {
    let exe = env::current_exe().map_err(|e| format!("Could not find this program's own file: {e}"))?;
    for args in default_viewer_reg_commands(&exe) {
        let st = std::process::Command::new("reg").args(&args).status()
            .map_err(|e| format!("Could not run the Windows registry tool: {e}"))?;
        if !st.success() {
            return Err(format!("Windows refused one registration step ({} …). Nothing else was changed after that step.", args.get(1).map(|s| s.as_str()).unwrap_or("reg add")));
        }
    }
    Ok("ThunderCraft is now registered to open JPG, PNG, BMP, GIF and WEBP pictures. If Windows still opens another app for a picture, choose ThunderCraft once in Windows Settings > Default apps. If you move this program, run this again from its new home.".to_string())
}
#[cfg(not(target_os = "windows"))]
fn register_default_viewer() -> Result<String, String> {
    Err("Making this the default picture viewer is a Windows setting, so it is only offered on Windows.".to_string())
}

// ---------- Batch Rename (attachments picture-27..29) ----------
// Three tabs: Template, Search and Replace, Advanced Options. In the
// Template, `*` inserts the original file name and each run of `#`
// characters is replaced by an enumerator (numbers zero-padded to the
// run's width, or letters). Search and Replace is applied after the
// Template, then the File name case choice. The Preview pane shows the
// exact resulting names before anything is renamed.
#[derive(Clone, Copy, PartialEq, Debug)]
enum RenameTab { Template, SearchReplace, Advanced }

#[derive(Clone, PartialEq, Debug)]
struct RenameSettings {
    use_template: bool,
    template: String,
    use_letters: bool,
    start_fixed: bool,
    fixed_start: i64,
    auto_start: i64,
    use_search: bool,
    search: String,
    replace: String,
    case_sensitive: bool,
    /// 0 No change, 1 name lower, 2 extension lower, 3 both lower,
    /// 4 name upper, 5 extension upper, 6 both upper.
    case_idx: usize,
    resolve_conflicts: bool,
}
impl Default for RenameSettings {
    fn default() -> Self {
        Self { use_template: true, template: "*_##".to_string(), use_letters: false,
            start_fixed: true, fixed_start: 1, auto_start: 1, use_search: false,
            search: String::new(), replace: String::new(), case_sensitive: false,
            case_idx: 0, resolve_conflicts: false }
    }
}
const RENAME_CASE_LABELS: [&str; 7] = [
    "No change",
    "Change file name to lowercase",
    "Change extension to lowercase",
    "Change file name & extension to lowercase",
    "Change file name to UPPERCASE",
    "Change extension to UPPERCASE",
    "Change file name & extension to UPPERCASE",
];

// ---------- Batch Resize Options (attachments picture-30) ----------
// The light "Options" box over Batch Resize Images: where the resized
// files go, what happens when the destination already exists, whether
// last-modified dates / EXIF+IPTC metadata are
// preserved, whether a finished run closes itself, and whether the
// settings are saved as the defaults for next time. The JPEG encoder
// quality lives behind "JPEG Compression Options...".
#[derive(Clone, PartialEq, Debug)]
struct ResizeOptions {
    /// 0 = remove/replace originals, 1 = renamed copies in the source
    /// folder, 2 = copies in `dest_folder`.
    mode: u8,
    dest_folder: String,
    /// 0 = Ask, 1 = Replace existing, 2 = Skip existing,
    /// 3 = Rename automatically (unique _1, _2… names).
    overwrite: u8,
    preserve_modified: bool,
    preserve_metadata: bool,
    auto_close: bool,
    save_defaults: bool,
    /// "" = keep each file's own format; otherwise a Convert File
    /// Format code ("JPG", "PNG", …) the resized files are saved as.
    output_format: String,
    // Format options for the resized files (the Options box's
    // "file format options" button). JPEG quality reaches the
    // encoder; the rest are kept with the settings like Convert.
    jpeg_quality: u32,
    jpeg_progressive: bool,
    jpeg_optimize: bool,
    jpeg_sampling: u8,
    jpeg_thumb_mode: u8,
    jpeg_dcf: bool,
    jpeg_save_defaults: bool,
    png_interlaced: bool,
    png_save_default: bool,
}
impl Default for ResizeOptions {
    fn default() -> Self {
        Self {
            mode: 0,
            dest_folder: dirs::picture_dir().map(|p| p.display().to_string()).unwrap_or_default(),
            overwrite: 0,
            preserve_modified: false,
            preserve_metadata: true,
            auto_close: false,
            save_defaults: true,
            output_format: String::new(),
            jpeg_quality: 90,
            jpeg_progressive: false,
            jpeg_optimize: true,
            jpeg_sampling: 0,
            jpeg_thumb_mode: 0,
            jpeg_dcf: false,
            jpeg_save_defaults: false,
            png_interlaced: false,
            png_save_default: false,
        }
    }
}
impl ResizeOptions {
    /// The format the resized files will have ("JPG", "PNG", …):
    /// the chosen output format, or — when keeping the original
    /// format — the first target file's format.
    fn effective_format_code(&self, targets: &[PathBuf]) -> String {
        if !self.output_format.is_empty() { return self.output_format.clone(); }
        if let Some(p) = targets.first() {
            return format_code_for_ext(&p.extension().unwrap_or_default().to_string_lossy());
        }
        "JPG".to_string()
    }
    /// Convert-style settings built from the resize format options,
    /// for saving a resized picture in a chosen format.
    fn as_convert_settings(&self) -> ConvertSettings {
        ConvertSettings {
            format_idx: convert_format_idx(&self.output_format),
            jpeg_quality: self.jpeg_quality,
            jpeg_progressive: self.jpeg_progressive,
            jpeg_optimize: self.jpeg_optimize,
            jpeg_sampling: self.jpeg_sampling,
            jpeg_thumb_mode: self.jpeg_thumb_mode,
            jpeg_dcf: self.jpeg_dcf,
            jpeg_save_defaults: self.jpeg_save_defaults,
            png_interlaced: self.png_interlaced,
            png_save_default: self.png_save_default,
            ..ConvertSettings::default()
        }
    }
}
/// Upper-case Convert-format code for a file extension ("JPG" for
/// jpg/jpeg, "TIFF" for tif/tiff, …; "JPG" for anything unknown).
fn format_code_for_ext(ext: &str) -> String {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "JPG".to_string(),
        "png" => "PNG".to_string(),
        "bmp" => "BMP".to_string(),
        "gif" => "GIF".to_string(),
        "tif" | "tiff" => "TIFF".to_string(),
        "tga" => "TGA".to_string(),
        "webp" => "WEBP".to_string(),
        "pcx" => "PCX".to_string(),
        "wbmp" => "WBMP".to_string(),
        _ => "JPG".to_string(),
    }
}

// ---------- Batch Resize Images choices (attachments picture-48..53) ----------
// The light dialog: Percentage of original / Size in pixels /
// Actual/Print size, with Apply-to / Resize (reduce/enlarge) /
// Units rows, "Preserve original aspect ratio" and "Fit within".
#[derive(Clone, Copy, PartialEq, Debug)]
struct ResizeSpec {
    /// 0 = Percentage of original, 1 = Size in pixels,
    /// 2 = Actual/Print size.
    mode: u8,
    percentage: f64,
    /// Percentage "Apply to": 0 = Width only, 1 = Height only,
    /// 2 = Width and height.
    percent_apply: usize,
    pixel_width: u32,
    pixel_height: u32,
    /// Pixel "Resize": 0 = Enlarge only, 1 = Reduce only,
    /// 2 = Enlarge or reduce.
    resize_kind: usize,
    preserve_aspect: bool,
    /// "Fit within": 0 = Width only, 1 = Height only,
    /// 2 = Width and height, 3 = Width or height (largest image).
    fit_within: usize,
    /// Print "Units": 0 = inches, 1 = cm, 2 = mm.
    print_unit: usize,
    print_width: f64,
    print_height: f64,
    /// Print resolution in dots per inch.
    print_dpi: u32,
    /// Actual pixel size of the first target photo (0×0 = unknown).
    /// When `preserve_aspect` is on, this shape is what the Width and
    /// Height fields must keep: editing the width updates the height
    /// to `width × ref_height / ref_width` (and vice versa), so a
    /// 755×535 photo never opens as a 720×720 square. For a batch the
    /// first photo's shape links the fields; each photo is still
    /// fitted preserving its own shape at resize time.
    ref_width: u32,
    ref_height: u32,
}
impl ResizeSpec {
    fn ref_dims(&self) -> Option<(u32, u32)> {
        if self.ref_width > 0 && self.ref_height > 0 { Some((self.ref_width, self.ref_height)) } else { None }
    }
    /// The `w`×`h` the fields had before an edit, as a ratio fallback
    /// when the first target's own size is unknown: linking then
    /// keeps the pair's previous shape instead of the square default.
    fn link_ratio(&self, before_w: f64, before_h: f64) -> Option<(f64, f64)> {
        if let Some((rw, rh)) = self.ref_dims() { return Some((rw as f64, rh as f64)); }
        if before_w > 0.0 && before_h > 0.0 && before_w.is_finite() && before_h.is_finite() { return Some((before_w, before_h)); }
        None
    }
    /// Width was edited (from `before_w`×`before_h`): with aspect
    /// preserved, the height must follow the width.
    fn pixel_width_edited(&mut self, before_w: u32, before_h: u32) {
        if !self.preserve_aspect { return; }
        if let Some((rw, rh)) = self.link_ratio(before_w as f64, before_h as f64) {
            self.pixel_height = linked_height(self.pixel_width, rw, rh);
        }
    }
    /// Height was edited: with aspect preserved, the width must
    /// follow the height.
    fn pixel_height_edited(&mut self, before_w: u32, before_h: u32) {
        if !self.preserve_aspect { return; }
        if let Some((rw, rh)) = self.link_ratio(before_w as f64, before_h as f64) {
            self.pixel_width = linked_width(self.pixel_height, rw, rh);
        }
    }
    fn print_width_edited(&mut self, before_w: f64, before_h: f64) {
        if !self.preserve_aspect { return; }
        if let Some((rw, rh)) = self.link_ratio(before_w, before_h) {
            self.print_height = linked_height_f64(self.print_width, rw, rh);
        }
    }
    fn print_height_edited(&mut self, before_w: f64, before_h: f64) {
        if !self.preserve_aspect { return; }
        if let Some((rw, rh)) = self.link_ratio(before_w, before_h) {
            self.print_width = linked_width_f64(self.print_height, rw, rh);
        }
    }
    /// Reshape both field pairs to the reference photo's ratio,
    /// fitted inside the pair's current box (720×720 therefore opens
    /// as 720×510 for a 755×535 photo, and 510×720 for a 535×755
    /// portrait). No-op when aspect is not preserved or the
    /// reference size is unknown.
    fn sync_pairs_to_ref(&mut self) {
        if !self.preserve_aspect { return; }
        let Some((rw, rh)) = self.ref_dims() else { return };
        let (w, h) = fitted_pair(rw, rh, self.pixel_width.max(1), self.pixel_height.max(1));
        self.pixel_width = w;
        self.pixel_height = h;
        let (pw, ph) = fitted_pair_f64(rw as f64, rh as f64, self.print_width.max(0.0), self.print_height.max(0.0));
        if pw > 0.0 && ph > 0.0 { self.print_width = pw; self.print_height = ph; }
    }
}
/// Height that keeps the `rw`:`rh` shape for a given width (>= 1px).
fn linked_height(width: u32, rw: f64, rh: f64) -> u32 {
    if rw <= 0.0 || rh <= 0.0 { return width.max(1); }
    ((width as f64 * rh / rw).round() as u32).max(1)
}
/// Width that keeps the `rw`:`rh` shape for a given height (>= 1px).
fn linked_width(height: u32, rw: f64, rh: f64) -> u32 {
    if rw <= 0.0 || rh <= 0.0 { return height.max(1); }
    ((height as f64 * rw / rh).round() as u32).max(1)
}
fn linked_height_f64(width: f64, rw: f64, rh: f64) -> f64 {
    if rw <= 0.0 || rh <= 0.0 || !width.is_finite() { return width.max(0.0); }
    (width * rh / rw).max(0.0)
}
fn linked_width_f64(height: f64, rw: f64, rh: f64) -> f64 {
    if rw <= 0.0 || rh <= 0.0 || !height.is_finite() { return height.max(0.0); }
    (height * rw / rh).max(0.0)
}
/// The reference shape fitted inside a pixel box — the pair the
/// dialog should show when opened with aspect preserved.
fn fitted_pair(rw: u32, rh: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if rw == 0 || rh == 0 || box_w == 0 || box_h == 0 { return (box_w.max(1), box_h.max(1)); }
    let scale = (box_w as f64 / rw as f64).min(box_h as f64 / rh as f64);
    (((rw as f64 * scale).round() as u32).max(1), ((rh as f64 * scale).round() as u32).max(1))
}
fn fitted_pair_f64(rw: f64, rh: f64, box_w: f64, box_h: f64) -> (f64, f64) {
    if rw <= 0.0 || rh <= 0.0 || box_w <= 0.0 || box_h <= 0.0 { return (box_w, box_h); }
    let scale = (box_w / rw).min(box_h / rh);
    (rw * scale, rh * scale)
}
impl Default for ResizeSpec {
    fn default() -> Self {
        // The pictured defaults: 80%, 720×720 px reduce-only,
        // 6×4 inches at 300 dpi, aspect preserved, fit within
        // width and height.
        Self {
            mode: 0,
            percentage: 80.0,
            percent_apply: 2,
            pixel_width: 720,
            pixel_height: 720,
            resize_kind: 1,
            preserve_aspect: true,
            fit_within: 2,
            print_unit: 0,
            print_width: 6.0,
            print_height: 4.0,
            print_dpi: 300,
            ref_width: 0,
            ref_height: 0,
        }
    }
}
const RESIZE_APPLY_LABELS: [&str; 3] = ["Width only", "Height only", "Width and height"];
const RESIZE_KIND_LABELS: [&str; 3] = ["Enlarge only", "Reduce only", "Enlarge or reduce"];
const RESIZE_FIT_LABELS: [&str; 4] = ["Width only", "Height only", "Width and height", "Width or height (largest image)"];
const RESIZE_UNIT_LABELS: [&str; 3] = ["inches", "cm", "mm"];
/// A print size in the chosen units turned into pixels at the
/// chosen resolution (inches × dpi; cm/mm via 25.4 mm per inch).
fn print_size_px(value: f64, unit: usize, dpi: u32) -> f64 {
    let inches = match unit { 1 => value / 2.54, 2 => value / 25.4, _ => value };
    (inches * dpi.max(1) as f64).max(1.0)
}
/// Fit an original of `ow`×`oh` into the target box/fit choice,
/// keeping proportion when `preserve` is set. "Width or height
/// (largest image)" fits the image's larger side to its target
/// side; "Width and height" fits within both sides.
fn fit_size(ow: u32, oh: u32, tw: u32, th: u32, fit_within: usize, preserve: bool) -> (u32, u32) {
    let (owf, ohf) = (ow.max(1) as f64, oh.max(1) as f64);
    let (twf, thf) = (tw.max(1) as f64, th.max(1) as f64);
    if preserve {
        let scale = match fit_within {
            0 => twf / owf,
            1 => thf / ohf,
            3 => if ow >= oh { twf / owf } else { thf / ohf },
            _ => (twf / owf).min(thf / ohf),
        };
        (((owf * scale).round() as u32).max(1), ((ohf * scale).round() as u32).max(1))
    } else {
        match fit_within {
            0 => (tw, oh),
            1 => (ow, th),
            3 => if ow >= oh { (tw, oh) } else { (ow, th) },
            _ => (tw, th),
        }
    }
}
/// The size one picture becomes under `spec`, or None when the
/// reduce-only / enlarge-only choice leaves it alone (skipped).
fn resize_target_size(spec: &ResizeSpec, ow: u32, oh: u32) -> Option<(u32, u32)> {
    if ow == 0 || oh == 0 { return None; }
    let (nw, nh) = match spec.mode {
        0 => {
            // Percentage of original, applied to width/height/both.
            let pct = if spec.percentage.is_finite() { (spec.percentage / 100.0).max(0.0) } else { 0.0 };
            if pct <= 0.0 { return None; }
            match spec.percent_apply {
                0 => (((ow as f64 * pct).round() as u32).max(1), oh),
                1 => (ow, ((oh as f64 * pct).round() as u32).max(1)),
                _ => (((ow as f64 * pct).round() as u32).max(1), ((oh as f64 * pct).round() as u32).max(1)),
            }
        }
        2 => {
            // Actual/Print size: the printed box in pixels, fitted
            // like the pixel mode below.
            let tw = print_size_px(spec.print_width, spec.print_unit, spec.print_dpi).round() as u32;
            let th = print_size_px(spec.print_height, spec.print_unit, spec.print_dpi).round() as u32;
            fit_size(ow, oh, tw.max(1), th.max(1), spec.fit_within, spec.preserve_aspect)
        }
        _ => {
            let (nw, nh) = fit_size(ow, oh, spec.pixel_width.max(1), spec.pixel_height.max(1), spec.fit_within, spec.preserve_aspect);
            // Resize: reduce only / enlarge only / either. The
            // geometric-mean scale says which way the picture goes.
            let scale = (((nw as f64 / ow as f64) * (nh as f64 / oh as f64)).sqrt());
            match spec.resize_kind {
                0 if scale < 1.0 => return None, // enlarge only
                1 if scale > 1.0 => return None, // reduce only
                _ => {}
            }
            (nw, nh)
        }
    };
    if nw == 0 || nh == 0 { None } else { Some((nw, nh)) }
}
/// Plain-words size summary for the result line.
fn resize_spec_summary(spec: &ResizeSpec) -> String {
    match spec.mode {
        0 => format!("to {}% of original ({})", spec.percentage, RESIZE_APPLY_LABELS[spec.percent_apply.min(2)]),
        2 => format!("to fit within {} × {} {} at {} dpi ({})",
            spec.print_width, spec.print_height, RESIZE_UNIT_LABELS[spec.print_unit.min(2)],
            spec.print_dpi, RESIZE_FIT_LABELS[spec.fit_within.min(3)]),
        _ => format!("to fit within {} × {} px, {} ({})",
            spec.pixel_width, spec.pixel_height, RESIZE_KIND_LABELS[spec.resize_kind.min(2)],
            RESIZE_FIT_LABELS[spec.fit_within.min(3)]),
    }
}
const RESIZE_OVERWRITE_LABELS: [&str; 4] = ["Ask", "Replace existing", "Skip existing", "Rename automatically"];
fn resize_options_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("thundercraft").join("resize_options.txt"))
}
fn load_resize_options() -> ResizeOptions {
    let mut o = ResizeOptions::default();
    let Some(p) = resize_options_path() else { return o };
    let Ok(txt) = fs::read_to_string(&p) else { return o };
    for line in txt.lines() {
        let mut kv = line.splitn(2, '=');
        let (k, v) = (kv.next().unwrap_or(""), kv.next().unwrap_or(""));
        match k {
            "mode" => o.mode = v.trim().parse().unwrap_or(0),
            "dest_folder" => o.dest_folder = v.to_string(),
            "overwrite" => o.overwrite = v.trim().parse().unwrap_or(0),
            "preserve_modified" => o.preserve_modified = v.trim() == "1",
            "preserve_metadata" => o.preserve_metadata = v.trim() != "0",
            "auto_close" => o.auto_close = v.trim() == "1",
            "save_defaults" => o.save_defaults = v.trim() != "0",
            "output_format" => {
                let code = v.trim().to_uppercase();
                if CONVERT_FORMATS.iter().any(|f| f.code == code) { o.output_format = code; }
            }
            "jpeg_quality" => o.jpeg_quality = v.trim().parse().unwrap_or(90).clamp(1, 100),
            "jpeg_progressive" => o.jpeg_progressive = v.trim() == "1",
            "jpeg_optimize" => o.jpeg_optimize = v.trim() != "0",
            "jpeg_sampling" => o.jpeg_sampling = v.trim().parse().unwrap_or(0).min(1),
            "jpeg_thumb_mode" => o.jpeg_thumb_mode = v.trim().parse().unwrap_or(0).min(2),
            "jpeg_dcf" => o.jpeg_dcf = v.trim() == "1",
            "jpeg_save_defaults" => o.jpeg_save_defaults = v.trim() == "1",
            "png_interlaced" => o.png_interlaced = v.trim() == "1",
            "png_save_default" => o.png_save_default = v.trim() == "1",
            _ => {}
        }
    }
    o
}
fn save_resize_options(o: &ResizeOptions) {
    let Some(p) = resize_options_path() else { return };
    if let Some(par) = p.parent() { let _ = fs::create_dir_all(par); }
    let txt = format!(
        "mode={}\ndest_folder={}\noverwrite={}\npreserve_modified={}\npreserve_metadata={}\nauto_close={}\nsave_defaults={}\noutput_format={}\njpeg_quality={}\njpeg_progressive={}\njpeg_optimize={}\njpeg_sampling={}\njpeg_thumb_mode={}\njpeg_dcf={}\njpeg_save_defaults={}\npng_interlaced={}\npng_save_default={}\n",
        o.mode, o.dest_folder, o.overwrite.min(3),
        o.preserve_modified as u8, o.preserve_metadata as u8,
        o.auto_close as u8, o.save_defaults as u8, o.output_format,
        o.jpeg_quality.clamp(1, 100), o.jpeg_progressive as u8,
        o.jpeg_optimize as u8, o.jpeg_sampling.min(1), o.jpeg_thumb_mode.min(2),
        o.jpeg_dcf as u8, o.jpeg_save_defaults as u8,
        o.png_interlaced as u8, o.png_save_default as u8,
    );
    let _ = fs::write(&p, txt);
}

// ---------- Settings (Tools > Settings...) ----------
// The app's own small settings screen. For now it holds the
// blurry/subjectless "nudges": the badges the description tags put
// on picture tiles, in the Preview pane, on the hover text and in
// the big View's caption strip. Turning a nudge off hides only the
// badge — the scores stay stored, the description text stays, and
// searching for `blurry` / `subjectless` still works. Saved beside
// the other per-user settings (settings.txt), like Resize/Convert.
#[derive(Clone, Copy, PartialEq, Debug)]
struct AppSettings {
    show_blurry_nudges: bool,
    show_subjectless_nudges: bool,
}
impl Default for AppSettings {
    fn default() -> Self {
        AppSettings { show_blurry_nudges: true, show_subjectless_nudges: true }
    }
}
fn app_settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("thundercraft").join("settings.txt"))
}
fn parse_app_settings(txt: &str) -> AppSettings {
    let mut o = AppSettings::default();
    for line in txt.lines() {
        let mut kv = line.splitn(2, '=');
        match (kv.next().unwrap_or(""), kv.next().unwrap_or("")) {
            ("show_blurry_nudges", v) => o.show_blurry_nudges = v.trim() != "0",
            ("show_subjectless_nudges", v) => o.show_subjectless_nudges = v.trim() != "0",
            _ => {}
        }
    }
    o
}
fn load_app_settings() -> AppSettings {
    let Some(p) = app_settings_path() else { return AppSettings::default() };
    let Ok(txt) = fs::read_to_string(&p) else { return AppSettings::default() };
    parse_app_settings(&txt)
}
fn save_app_settings(o: &AppSettings) {
    let Some(p) = app_settings_path() else { return };
    if let Some(par) = p.parent() { let _ = fs::create_dir_all(par); }
    let txt = format!(
        "show_blurry_nudges={}\nshow_subjectless_nudges={}\n",
        o.show_blurry_nudges as u8, o.show_subjectless_nudges as u8,
    );
    let _ = fs::write(&p, txt);
}

// ---------- Convert File Format (attachments picture-43..47) ----------
// The dark dialog in picture-45: a Preset row ("Last Used Settings"),
// Output File Format with a Settings button, Output Location (same as
// source folder, or a specific folder with an optional created
// subfolder), and File Options (overwrite choice plus preserve /
// remove-originals ticks). The format list is picture-44's dropdown,
// verbatim. JPG opens the JPEG Options box (picture-46: quality 90,
// progressive / optimise / sampling / thumbnail choices), PNG the PNG
// Options box (picture-47: interlaced).
#[derive(Clone, Copy, PartialEq, Debug)]
struct ConvertFormat {
    code: &'static str,
    label: &'static str,
    ext: &'static str,
}
const CONVERT_FORMATS: &[ConvertFormat] = &[
    ConvertFormat { code: "BMP", label: "BMP - Windows Bitmap", ext: "bmp" },
    ConvertFormat { code: "GIF", label: "GIF - CompuServe GIF", ext: "gif" },
    ConvertFormat { code: "JPG", label: "JPG - JPEG", ext: "jpg" },
    ConvertFormat { code: "PCX", label: "PCX - PCX", ext: "pcx" },
    ConvertFormat { code: "PNG", label: "PNG - Portable Network Graphics", ext: "png" },
    ConvertFormat { code: "TGA", label: "TGA - Targa", ext: "tga" },
    ConvertFormat { code: "TIFF", label: "TIFF - Tagged Image File Format", ext: "tif" },
    ConvertFormat { code: "WBMP", label: "WBMP - Wireless BMP", ext: "wbmp" },
    ConvertFormat { code: "WEBP", label: "WEBP - Google WebP Image", ext: "webp" },
];
fn convert_format(idx: usize) -> ConvertFormat {
    CONVERT_FORMATS[idx.min(CONVERT_FORMATS.len() - 1)]
}
fn convert_format_idx(code: &str) -> usize {
    CONVERT_FORMATS.iter().position(|f| f.code.eq_ignore_ascii_case(code)).unwrap_or(2)
}
/// Every format in the list above can be written here.
fn convert_format_supported(code: &str) -> bool {
    CONVERT_FORMATS.iter().any(|f| f.code.eq_ignore_ascii_case(code))
}
const CONVERT_OVERWRITE_LABELS: [&str; 4] = ["Ask", "Replace existing", "Skip existing", "Rename automatically"];

#[derive(Clone, PartialEq, Debug)]
struct ConvertSettings {
    format_idx: usize,
    /// 0 = same folder as each source file, 1 = the specific folder.
    dest_mode: u8,
    dest_folder: String,
    create_subfolder: bool,
    subfolder_name: String,
    /// 0 Ask, 1 Replace existing, 2 Skip existing, 3 Rename automatically.
    overwrite: u8,
    preserve_modified: bool,
    remove_originals: bool,
    preserve_metadata: bool,
    // JPEG Options (picture-46). Only the quality reaches the encoder
    // this version uses; the rest are kept as pictured and saved.
    jpeg_quality: u32,
    jpeg_progressive: bool,
    jpeg_optimize: bool,
    /// 0 = 2:1 Horizontal (ticked in the picture), 1 = 2:1 Vertical.
    jpeg_sampling: u8,
    /// 0 = only update existing, 1 = always add/update, 2 = never.
    jpeg_thumb_mode: u8,
    jpeg_dcf: bool,
    jpeg_save_defaults: bool,
    // PNG Options (picture-47).
    png_interlaced: bool,
    png_save_default: bool,
}
impl Default for ConvertSettings {
    fn default() -> Self {
        // Pictured defaults (picture-45/46): JPG - JPEG, same folder,
        // Ask, and the first three preserve/remove ticks on.
        Self {
            format_idx: 2,
            dest_mode: 0,
            dest_folder: dirs::picture_dir().map(|p| p.display().to_string()).unwrap_or_default(),
            create_subfolder: false,
            subfolder_name: String::new(),
            overwrite: 0,
            preserve_modified: true,
            remove_originals: true,
            preserve_metadata: true,
            jpeg_quality: 90,
            jpeg_progressive: false,
            jpeg_optimize: true,
            jpeg_sampling: 0,
            jpeg_thumb_mode: 0,
            jpeg_dcf: false,
            jpeg_save_defaults: false,
            png_interlaced: false,
            png_save_default: false,
        }
    }
}
fn convert_settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("thundercraft").join("convert_options.txt"))
}
fn load_convert_settings() -> ConvertSettings {
    let mut o = ConvertSettings::default();
    let Some(p) = convert_settings_path() else { return o };
    let Ok(txt) = fs::read_to_string(&p) else { return o };
    for line in txt.lines() {
        let mut kv = line.splitn(2, '=');
        let (k, v) = (kv.next().unwrap_or(""), kv.next().unwrap_or(""));
        match k {
            "format" => o.format_idx = convert_format_idx(v.trim()),
            "format_idx" => {
                // Numbers saved before the format list changed refer
                // to the old ordering; map them onto the current
                // list so the same choice is restored.
                let old_idx: usize = v.trim().parse().unwrap_or(2);
                o.format_idx = match old_idx { 0 => 0, 1 => 1, 3 => 2, 4 => 3, 5 => 4, 7 => 5, 8 => 6, 9 => 7, 10 => 8, _ => 2 };
            }
            "dest_mode" => o.dest_mode = v.trim().parse().unwrap_or(0).min(1),
            "dest_folder" => o.dest_folder = v.to_string(),
            "create_subfolder" => o.create_subfolder = v.trim() == "1",
            "subfolder_name" => o.subfolder_name = v.to_string(),
            "overwrite" => o.overwrite = v.trim().parse().unwrap_or(0).min(3),
            "preserve_modified" => o.preserve_modified = v.trim() != "0",
            "remove_originals" => o.remove_originals = v.trim() != "0",
            "preserve_metadata" => o.preserve_metadata = v.trim() != "0",
            "jpeg_quality" => o.jpeg_quality = v.trim().parse().unwrap_or(90).clamp(1, 100),
            "jpeg_progressive" => o.jpeg_progressive = v.trim() == "1",
            "jpeg_optimize" => o.jpeg_optimize = v.trim() != "0",
            "jpeg_sampling" => o.jpeg_sampling = v.trim().parse().unwrap_or(0).min(1),
            "jpeg_thumb_mode" => o.jpeg_thumb_mode = v.trim().parse().unwrap_or(0).min(2),
            "jpeg_dcf" => o.jpeg_dcf = v.trim() == "1",
            "png_interlaced" => o.png_interlaced = v.trim() == "1",
            _ => {}
        }
    }
    o
}
fn save_convert_settings(o: &ConvertSettings) {
    let Some(p) = convert_settings_path() else { return };
    if let Some(par) = p.parent() { let _ = fs::create_dir_all(par); }
    let txt = format!(
        "format={}\ndest_mode={}\ndest_folder={}\ncreate_subfolder={}\nsubfolder_name={}\noverwrite={}\npreserve_modified={}\nremove_originals={}\npreserve_metadata={}\njpeg_quality={}\njpeg_progressive={}\njpeg_optimize={}\njpeg_sampling={}\njpeg_thumb_mode={}\njpeg_dcf={}\npng_interlaced={}\n",
        convert_format(o.format_idx).code, o.dest_mode.min(1), o.dest_folder,
        o.create_subfolder as u8, o.subfolder_name, o.overwrite.min(3),
        o.preserve_modified as u8, o.remove_originals as u8, o.preserve_metadata as u8,
        o.jpeg_quality.clamp(1, 100), o.jpeg_progressive as u8,
        o.jpeg_optimize as u8, o.jpeg_sampling.min(1), o.jpeg_thumb_mode.min(2),
        o.jpeg_dcf as u8, o.png_interlaced as u8,
    );
    let _ = fs::write(&p, txt);
}
/// Where one converted file goes (picture-45's Output Location): the
/// source folder or the specific folder, plus the created subfolder
/// when ticked ("Converted" when the name box is left empty).
fn convert_dest_for(src: &Path, s: &ConvertSettings) -> PathBuf {
    let fmt = convert_format(s.format_idx);
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    let mut dir = if s.dest_mode == 1 && !s.dest_folder.trim().is_empty() {
        PathBuf::from(s.dest_folder.trim())
    } else {
        src.parent().map(|p| p.to_path_buf()).unwrap_or_default()
    };
    if s.create_subfolder {
        let sub = sanitize_rename_stem(s.subfolder_name.trim());
        dir = dir.join(if sub.is_empty() { "Converted" } else { &sub });
    }
    dir.join(format!("{}.{}", stem, fmt.ext))
}
/// The picture as it should go into a PNG file: a fully opaque
/// alpha channel carries no information, so RGBA becomes RGB (and
/// LA becomes L) — the same RGB PNG a JPEG conversion produces.
/// Any transparent pixel keeps the alpha untouched.
fn png_source_image(img: &image::DynamicImage) -> std::borrow::Cow<'_, image::DynamicImage> {
    use std::borrow::Cow;
    match img {
        image::DynamicImage::ImageRgba8(buf) if buf.pixels().all(|p| p[3] == 255) => {
            Cow::Owned(image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(
                buf.width(), buf.height(),
                |x, y| { let p = buf.get_pixel(x, y); image::Rgb([p[0], p[1], p[2]]) },
            )))
        }
        image::DynamicImage::ImageLumaA8(buf) if buf.pixels().all(|p| p[1] == 255) => {
            Cow::Owned(image::DynamicImage::ImageLuma8(image::GrayImage::from_fn(
                buf.width(), buf.height(),
                |x, y| image::Luma([buf.get_pixel(x, y)[0]]),
            )))
        }
        _ => match img.color() {
            image::ColorType::L8 | image::ColorType::L16
            | image::ColorType::La8 | image::ColorType::La16
            | image::ColorType::Rgb8 | image::ColorType::Rgb16
            | image::ColorType::Rgba8 | image::ColorType::Rgba16 => Cow::Borrowed(img),
            // No other DynamicImage colour reaches a PNG save from a
            // decoded photo; fall back to 8-bit RGBA rather than fail.
            _ => Cow::Owned(image::DynamicImage::ImageRgba8(img.to_rgba8())),
        },
    }
}
/// Save a PNG with BEST compression and the adaptive filter — never
/// the `image` crate's defaults. Those defaults are Fast
/// compression (the crate's CompressionType::default() is Fast),
/// which is why this app's JPG→PNG conversion of the person's
/// charger photo came out at 11,901,639 bytes where ACDSee's same
/// 1848×4000 RGB picture is 9,020,951 bytes: same pixels, weaker
/// deflate. Re-encoding that photo Best+Adaptive gives 8,590,414
/// bytes — smaller than ACDSee's file, still lossless. It costs a
/// few seconds on a full-size photo; conversions already run as
/// progress jobs, so that time is shown, not hidden.
fn save_png_best(img: &image::DynamicImage, dst: &Path) -> bool {
    save_png_best_progress(img, dst, &|_, _| {})
}
/// The old whole-frame Best save, through the `image` crate. Kept for
/// the colour types the streaming writer below does not take
/// directly (16-bit PNGs need the big-endian byte swap the `image`
/// encoder does internally).
fn save_png_best_whole(img: &image::DynamicImage, dst: &Path) -> bool {
    use image::ImageEncoder as _;
    let Ok(file) = fs::File::create(dst) else { return false };
    let src = png_source_image(img);
    let enc = image::codecs::png::PngEncoder::new_with_quality(
        file,
        image::codecs::png::CompressionType::Best,
        image::codecs::png::FilterType::Adaptive,
    );
    enc.write_image(src.as_bytes(), src.width(), src.height(), src.color()).is_ok()
}
/// Save a Best PNG feeding the encoder ONE SCANLINE at a time, so
/// `progress(done_lines, total_lines)` can report real "line X of N"
/// progress while the (seconds-long, on a full-size photo) Best
/// deflate runs. The `image` crate's PNG encoder has no progress
/// callback at all — `write_image` takes the whole pixel buffer in
/// one call — but the `png` crate underneath it is streaming: its
/// `StreamWriter` filters and compresses each row as it is written,
/// so writing row by row is genuine progress, not a guess. Settings
/// are exactly the ones the `image` encoder used above (Best
/// compression; the png crate's Sub filter with its adaptive mode,
/// which is what `image`'s FilterType::Adaptive maps to), so the
/// pixels and compression level are unchanged. `progress` is called
/// only when the whole-percent changes (at most ~100 times a file).
/// 8-bit colour types take this path; anything else falls back to
/// the whole-frame writer and reports nothing.
fn save_png_best_progress(img: &image::DynamicImage, dst: &Path, progress: &dyn Fn(u32, u32)) -> bool {
    use std::io::Write as _;
    let src = png_source_image(img);
    let (ct, bits) = match src.color() {
        image::ColorType::L8 => (png::ColorType::Grayscale, png::BitDepth::Eight),
        image::ColorType::La8 => (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight),
        image::ColorType::Rgb8 => (png::ColorType::Rgb, png::BitDepth::Eight),
        image::ColorType::Rgba8 => (png::ColorType::Rgba, png::BitDepth::Eight),
        _ => return save_png_best_whole(img, dst),
    };
    let (w, h) = (src.width(), src.height());
    if w == 0 || h == 0 { return save_png_best_whole(img, dst); }
    let row_len = w as usize * src.color().bytes_per_pixel() as usize;
    let data = src.as_bytes();
    if data.len() != row_len * h as usize { return save_png_best_whole(img, dst); }
    let Ok(file) = fs::File::create(dst) else { return false };
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(ct);
    enc.set_depth(bits);
    enc.set_compression(png::Compression::Best);
    enc.set_filter(png::FilterType::Sub);
    enc.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    let Ok(writer) = enc.write_header() else { return false };
    // A wide IDAT buffer (64 KiB) keeps chunk overhead negligible,
    // close to the whole-frame writer's single IDAT.
    let Ok(mut stream) = writer.into_stream_writer_with_size(64 * 1024) else { return false };
    let mut last_pct: u32 = 0;
    for row in 0..h {
        let start = row as usize * row_len;
        if stream.write_all(&data[start..start + row_len]).is_err() { return false; }
        let done = row + 1;
        let pct = ((done as u64 * 100) / h as u64) as u32;
        if pct > last_pct {
            last_pct = pct;
            progress(done, h);
        }
    }
    stream.finish().is_ok()
}
/// A view of a picture handed to the `image` crate's JPEG encoder
/// purely so real encode progress can be reported. That encoder
/// has no progress callback — `encode_image` takes the whole
/// picture in one call — but it does promise to walk the picture
/// in 8×8 blocks from the top, fetching each block's pixels
/// before running its DCT/Huffman step, so the first pixel
/// fetched from a new block row means every block row above it
/// has been encoded. Reporting that as "line X of N" (throttled
/// to whole percents, like the PNG writer) is therefore genuine
/// progress, not a guess. The pixels returned are exactly the
/// ones the encoder would have read from the `DynamicImage`
/// directly (`Rgba<u8>`, the same pixel type `DynamicImage`'s
/// own view uses), so the JPEG bytes written are unchanged.
struct JpegProgressView<'a> {
    inner: &'a image::DynamicImage,
    width: u32,
    height: u32,
    progress: &'a dyn Fn(u32, u32),
    /// Block row (8 lines) most recently entered, and the whole
    /// percent last reported; `Cell`s because `get_pixel` only
    /// takes `&self`.
    block_row: std::cell::Cell<u32>,
    last_pct: std::cell::Cell<u32>,
}
#[allow(deprecated)]
impl image::GenericImageView for JpegProgressView<'_> {
    type Pixel = image::Rgba<u8>;
    fn dimensions(&self) -> (u32, u32) { (self.width, self.height) }
    fn bounds(&self) -> (u32, u32, u32, u32) { (0, 0, self.width, self.height) }
    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        if self.width == 0 || self.height == 0 { return image::Rgba([0, 0, 0, 0]); }
        let (cx, cy) = (x.min(self.width - 1), y.min(self.height - 1));
        let row = cy / 8;
        if row > self.block_row.get() {
            self.block_row.set(row);
            let done = (row * 8).min(self.height);
            let pct = ((done as u64 * 100) / self.height as u64) as u32;
            if pct > self.last_pct.get() {
                self.last_pct.set(pct);
                (self.progress)(done, self.height);
            }
        }
        image::GenericImageView::get_pixel(self.inner, cx, cy)
    }
}
/// Save a JPEG (at `jpeg_quality`, exactly as `save_dynamic_image`
/// always encoded it) reporting real "line X of N" progress while
/// the encoder works through its 8×8 block rows — see
/// `JpegProgressView`. A picture shorter than one block row
/// reports only the final line once the encode has finished;
/// such a picture encodes almost instantly anyway.
fn save_jpeg_progress(img: &image::DynamicImage, dst: &Path, jpeg_quality: u32, progress: &dyn Fn(u32, u32)) -> bool {
    let Ok(file) = fs::File::create(dst) else { return false };
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(file, jpeg_quality.clamp(1, 100) as u8);
    let view = JpegProgressView {
        inner: img,
        width: img.width(),
        height: img.height(),
        progress,
        block_row: std::cell::Cell::new(0),
        last_pct: std::cell::Cell::new(0),
    };
    if enc.encode_image(&view).is_err() { return false; }
    if view.height > 0 && view.last_pct.get() < 100 { progress(view.height, view.height); }
    true
}
/// Save a picture back over its own file (rotate / flip in place):
/// PNGs get the best-compression writer above; every other format
/// keeps the behaviour it always had.
fn save_image_over(img: &image::DynamicImage, dst: &Path) -> bool {
    let ext = dst.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    if ext == "png" { save_png_best(img, dst) } else { img.save(dst).is_ok() }
}
/// Encode one converted picture. JPEG honours the JPEG Options
/// quality; PNG uses best compression (see save_png_best); PCX and
/// WBMP use the small codecs in thumbnails.rs; the rest go through
/// the `image` crate's encoders.
fn save_converted_image(img: &image::DynamicImage, dst: &Path, s: &ConvertSettings) -> bool {
    save_converted_image_progress(img, dst, s, &|_, _| {})
}
/// As `save_converted_image`, reporting real per-line progress
/// (`on_row(done_lines, total_lines)`) while the picture is
/// written: PNG scanlines one at a time (see
/// `save_png_best_progress`) and JPEG 8×8 block rows (see
/// `save_jpeg_progress`). The other encoders report nothing:
/// the `image` crate exposes no progress callback for them (their
/// `encode`/`write_image` calls take the whole picture at once), so
/// their bars rely on the step checkpoints and the slow creep.
fn save_converted_image_progress(img: &image::DynamicImage, dst: &Path, s: &ConvertSettings, on_row: &dyn Fn(u32, u32)) -> bool {
    let fmt = convert_format(s.format_idx);
    if let Some(par) = dst.parent() { let _ = fs::create_dir_all(par); }
    match fmt.code {
        "JPG" => {
            let rgb = image::DynamicImage::ImageRgb8(img.to_rgb8());
            save_jpeg_progress(&rgb, dst, s.jpeg_quality, on_row)
        }
        "PCX" => match thumbnails::encode_pcx(img) {
            Some(bytes) => fs::write(dst, bytes).is_ok(),
            None => false,
        },
        "WBMP" => match thumbnails::encode_wbmp(img) {
            Some(bytes) => fs::write(dst, bytes).is_ok(),
            None => false,
        },
        "PNG" => save_png_best_progress(img, dst, on_row),
        _ => {
            let image_format = match fmt.code {
                "BMP" => image::ImageFormat::Bmp,
                "GIF" => image::ImageFormat::Gif,
                "TGA" => image::ImageFormat::Tga,
                "TIFF" => image::ImageFormat::Tiff,
                "WEBP" => image::ImageFormat::WebP,
                _ => return false,
            };
            img.save_with_format(dst, image_format).is_ok()
        }
    }
}

// ---------- Metadata properties (attachments picture-31..41) ----------
// The "Choose Properties" tree, grouped as in the person's pictures:
// ACDSee Metadata, EXIF (Camera Info / GPS / Image /
// Miscellaneous), File Properties, Image Attributes and IPTC (Contact
// / Content / Copyright / Image / Status), plus Multimedia Attributes.
// A chosen property is inserted into the Batch Rename Template as
// `<Group:Property>` — the person's picture-41 template is
// `<Image Attributes:Height> by <Image Attributes:Width>`, which
// previews `1080 by 1631.JPG` for DSC_0015.JPG.
type MetaCatalog = (&'static str, &'static [&'static str]);
const METADATA_CATALOG: &[(&str, &str, &[MetaCatalog])] = &[
    ("ACDSee Metadata", "ACDSee Metadata", &[
        ("ACDSee Metadata", &["Caption", "Categories", "Keywords", "Label", "Rating"]),
    ]),
    ("EXIF", "EXIF", &[
        ("Camera Info", &["Body Serial Number", "Camera Owner Name", "Contrast", "Exposure Bias Value", "Exposure Program", "Flash", "Flash Bias", "F-Number", "Focal Length", "Focal Length in 35mm Film", "ISO", "ISO Speed", "ISO Speed Latitude yyy", "ISO Speed Latitude zzz", "Lens Make", "Lens Model", "Lens Serial Number", "Lens Specification", "Make", "Metering Mode", "Model", "Recommended Exposure Index", "Saturation", "Scene Capture Type", "Sensitivity Type", "Sharpness", "Shutter Speed", "Standard Output Sensitivity", "Subject Distance", "Subject Distance Range", "White Balance", "White Balance Details"]),
        ("GPS", &["Altitude", "Altitude Reference", "GPS Area Information", "GPS Date Stamp", "GPS Degree of Precision", "GPS Destination Bearing", "GPS Destination Bearing Reference", "GPS Destination Distance", "GPS Destination Distance Reference", "GPS Destination Latitude", "GPS Destination Latitude Reference", "GPS Destination Longitude", "GPS Destination Longitude Reference", "GPS Differential", "GPS Direction Movement", "GPS Direction Movement Reference", "GPS Horizontal Positioning Error", "GPS Image Direction", "GPS Image Direction Reference", "GPS Map Datum", "GPS Measurement Mode", "GPS Processing Method", "GPS Satellites", "GPS Speed", "GPS Speed Reference", "GPS Status", "GPS Timestamp", "Latitude", "Latitude Reference", "Longitude", "Longitude Reference"]),
        ("Image", &["Artist", "Copyright", "Date/Time", "Date/Time Digitized", "Date/Time Original", "File Caption", "File Comment", "File Keywords", "File Page Number", "Image Description", "Orientation", "Software", "User Comment"]),
        // Maker Notes entries removed at the person's request
        // ("We can removed the Maker Notes - *").
        ("Miscellaneous", &["Document Name", "Host Computer", "Image Id", "Tile Length", "Tile Width"]),
    ]),
    ("File Properties", "File Properties", &[
        ("File Properties", &["Accessed Date", "Created Date", "File Location", "File Type", "Filename", "Filename (w/o extension)", "Has Associated Audio", "Hidden", "Modified Date", "Read-Only", "Size", "Size (KB)"]),
    ]),
    ("Image Attributes", "Image Attributes", &[
        ("Image Attributes", &["BPP", "Height", "Image Dimensions", "Image Flags", "Image Orientation", "Image Properties", "Image Type", "Number of Pages", "Uncompressed Size", "Width"]),
    ]),
    ("IPTC", "IPTC", &[
        ("Contact", &["Address", "City", "Country", "Creator", "Email(s)", "Job Title", "Phone(s)", "Postal Code", "State/Province", "Web URL(s)"]),
        ("Content", &["Category", "Description", "Description Writer", "Headline", "IPTC Subject Code", "Keywords", "Supplemental Categories", "Title"]),
        ("Copyright", &["Copyright Notice"]),
        ("Image", &["City", "Country Code", "Date Created", "Intellectual Genre", "IPTC Scene Code", "Location", "State/Province"]),
        ("Status", &["Credit", "Source", "Special Instructions"]),
    ]),
    ("Multimedia Attributes", "Multimedia Attributes", &[
        ("Multimedia Attributes", &["Audio Sample Rate", "Duration", "Frame Rate", "Video Height", "Video Width"]),
    ]),
];
/// The token groups a `<Group:Property>` template token may use.
fn is_metadata_token_group(group: &str) -> bool {
    METADATA_CATALOG.iter().any(|(_, tok, _)| tok.eq_ignore_ascii_case(group))
}
/// Chosen properties ("Group|Property" keys) in catalog order, as
/// (token group, property) pairs, so OK inserts them deterministically.
fn chosen_property_order(chosen: &HashSet<String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (_, tok, subs) in METADATA_CATALOG {
        for (_, props) in *subs {
            for p in *props {
                let key = format!("{}|{}", tok, p);
                if chosen.contains(&key) { out.push((tok.to_string(), p.to_string())); }
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
struct RenameTargetInfo {
    path: PathBuf,
    stem: String,
    ext: String,
    is_dir: bool,
    taken: u64,
    width: u32,
    height: u32,
    /// Metadata found in the file itself, keyed "group:property"
    /// lower-cased (EXIF/IPTC values read from the JPEG; see
    /// `read_photo_metadata_map`). File/Image properties are computed
    /// in `metadata_value` instead of stored here.
    meta: HashMap<String, String>,
    bpp: u32,
    file_size: u64,
    created: u64,
    accessed: u64,
    modified_secs: u64,
    read_only: bool,
}
fn secs_of(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok().and_then(|x| x.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}
fn fmt_dt_compact(secs: u64) -> String {
    if secs == 0 { return String::new(); }
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y%m%d_%H%M%S").to_string())
        .unwrap_or_default()
}
impl RenameTargetInfo {
    /// Cheap, disk-light basics only: one `fs::metadata` stat. This is
    /// what the Batch Rename wizard's FIRST paint uses, and it must
    /// stay cheap — the old version also read each file's EXIF + IPTC
    /// headers and, worst of all, fully decoded every photo with
    /// `image::open` just to learn its bits-per-pixel. With a folder
    /// of large photos selected that blocked the UI thread for
    /// seconds before the dialog could even appear ("Batch rename …
    /// takes several seconds before the dialog shows"). EXIF/IPTC
    /// values and dimensions come from the app's cached Photo rows
    /// when available (`rename_target_infos_mode`), or from
    /// header-only reads on a later frame for uncached targets; BPP
    /// falls back to 24 in `metadata_value` when the width is known.
    fn from_path(path: &Path) -> Self {
        let md = fs::metadata(path).ok();
        let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or_else(|| path.is_dir());
        let (stem, ext) = if is_dir {
            (path.file_name().unwrap_or_default().to_string_lossy().to_string(), String::new())
        } else {
            (path.file_stem().unwrap_or_default().to_string_lossy().to_string(),
             path.extension().unwrap_or_default().to_string_lossy().to_string())
        };
        let created = md.as_ref().map(|m| secs_of(m.created())).unwrap_or(0);
        let accessed = md.as_ref().map(|m| secs_of(m.accessed())).unwrap_or(0);
        let modified_secs = md.as_ref().map(|m| secs_of(m.modified())).unwrap_or(0);
        Self {
            path: path.to_path_buf(), stem, ext, is_dir, taken: modified_secs, width: 0, height: 0,
            meta: HashMap::new(), bpp: 0,
            file_size: md.as_ref().map(|m| m.len()).unwrap_or(0),
            created, accessed, modified_secs,
            read_only: md.as_ref().map(|m| m.permissions().readonly()).unwrap_or(false),
        }
    }
    fn date_part(&self, fmt: &str) -> String {
        chrono::DateTime::from_timestamp(self.taken as i64, 0)
            .map(|dt| dt.with_timezone(&chrono::Local).format(fmt).to_string())
            .unwrap_or_default()
    }
    /// One metadata value for a `<Group:Property>` template token:
    /// EXIF/IPTC values stored from the file win, then the File
    /// Properties and Image Attributes computed here, then a few
    /// EXIF fallbacks. Missing values are empty (the token simply
    /// disappears from the new name, as in the person's example).
    fn metadata_value(&self, group: &str, prop: &str) -> String {
        let key = format!("{}:{}", group, prop).to_lowercase();
        if let Some(v) = self.meta.get(&key) {
            if !v.trim().is_empty() { return v.clone(); }
        }
        let g = group.to_lowercase();
        if g == "file properties" {
            return match prop {
                "Accessed Date" => fmt_dt_compact(self.accessed),
                "Created Date" => fmt_dt_compact(self.created),
                "File Location" => self.path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
                "File Type" => self.ext.to_uppercase(),
                "Filename" => self.path.file_name().unwrap_or_default().to_string_lossy().to_string(),
                "Filename (w/o extension)" => self.stem.clone(),
                "Has Associated Audio" => "No".to_string(),
                "Hidden" => if self.stem.starts_with('.') { "Yes".to_string() } else { "No".to_string() },
                "Modified Date" => fmt_dt_compact(self.modified_secs),
                "Read-Only" => if self.read_only { "Yes".to_string() } else { "No".to_string() },
                "Size" => self.file_size.to_string(),
                "Size (KB)" => ((self.file_size + 512) / 1024).to_string(),
                _ => String::new(),
            };
        }
        if g == "image attributes" {
            return match prop {
                "BPP" => if self.bpp > 0 { self.bpp.to_string() } else if self.width > 0 { "24".to_string() } else { String::new() },
                "Height" => if self.height > 0 { self.height.to_string() } else { String::new() },
                "Width" => if self.width > 0 { self.width.to_string() } else { String::new() },
                "Image Dimensions" => if self.width > 0 && self.height > 0 { format!("{}x{}", self.width, self.height) } else { String::new() },
                "Image Orientation" => if self.height > self.width { "Portrait".to_string() } else if self.width > self.height { "Landscape".to_string() } else if self.width > 0 { "Square".to_string() } else { String::new() },
                "Image Type" => self.ext.to_uppercase(),
                "Number of Pages" => if self.is_dir { String::new() } else { "1".to_string() },
                "Uncompressed Size" => {
                    let bpp = if self.bpp > 0 { self.bpp as u64 } else { 24 };
                    let v = self.width as u64 * self.height as u64 * bpp / 8;
                    if v > 0 { v.to_string() } else { String::new() }
                }
                _ => String::new(),
            };
        }
        if g == "exif" {
            return match prop {
                "Date/Time" => fmt_dt_compact(self.taken),
                "Date/Time Original" => fmt_dt_compact(self.taken),
                "ISO" | "ISO Speed" => String::new(),
                _ => String::new(),
            };
        }
        String::new()
    }
}

/// The start number "Auto detect" picks for the first file: the digit
/// run in its name whose width matches the template's `#` run (in the
/// person's picture the template `image_994af##f` auto-detects 97 from
/// `image_994af97f.jpg`), otherwise the last digit run, otherwise 1.
fn auto_detect_start(stem: &str, hash_len: usize) -> i64 {
    let mut runs: Vec<i64> = Vec::new();
    let mut cur = String::new();
    for c in stem.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_digit() { cur.push(c); }
        else if !cur.is_empty() {
            if let Ok(n) = cur.parse::<i64>() { runs.push(n); }
            cur.clear();
        }
    }
    if hash_len > 0 {
        // find by width: re-scan keeping widths
        let mut widths: Vec<(usize, i64)> = Vec::new();
        let mut cur = String::new();
        for c in stem.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_digit() { cur.push(c); }
            else if !cur.is_empty() {
                widths.push((cur.len(), cur.parse::<i64>().unwrap_or(1)));
                cur.clear();
            }
        }
        if let Some(&(_, n)) = widths.iter().find(|&&(w, _)| w == hash_len) { return n; }
    }
    runs.last().copied().unwrap_or(1)
}
fn first_hash_run_len(template: &str) -> usize {
    let mut best = 0usize; let mut cur = 0usize;
    for c in template.chars() {
        if c == '#' { cur += 1; best = best.max(cur); } else { cur = 0; }
    }
    best
}
/// 1 -> "A", 26 -> "Z", 27 -> "AA" (1-based, like the numeric start).
fn letters_for(mut n: i64) -> String {
    if n < 1 { n = 1; }
    let mut s = String::new();
    while n > 0 {
        let r = ((n - 1) % 26) as u8;
        s.push((b'A' + r) as char);
        n = (n - 1) / 26;
    }
    s.chars().rev().collect()
}
fn enumerator_text(value: i64, run_len: usize, use_letters: bool) -> String {
    if use_letters {
        let letters = letters_for(value);
        if letters.len() < run_len {
            format!("{}{}", "A".repeat(run_len - letters.len()), letters)
        } else { letters }
    } else if run_len > 1 {
        format!("{:0width$}", value, width = run_len)
    } else {
        value.to_string()
    }
}
fn sanitize_rename_stem(s: &str) -> String {
    let cleaned: String = s.chars().map(|c| {
        if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c }
    }).collect();
    cleaned.trim().trim_end_matches(['.', ' ']).to_string()
}
fn apply_search_replace(input: &str, search: &str, replace: &str, case_sensitive: bool) -> String {
    if search.is_empty() { return input.to_string(); }
    if case_sensitive { return input.replace(search, replace); }
    // case-insensitive: replace every case-varied occurrence
    let hay = input.to_lowercase();
    let needle = search.to_lowercase();
    let mut out = String::new();
    let mut pos = 0usize;
    while pos < input.len() {
        if let Some(at) = hay[pos..].find(&needle) {
            let start = pos + at;
            out.push_str(&input[pos..start]);
            out.push_str(replace);
            pos = start + needle.len();
            if pos > input.len() { break; }
        } else {
            out.push_str(&input[pos..]);
            break;
        }
    }
    out
}
fn apply_rename_case(stem: &str, ext: &str, case_idx: usize) -> (String, String) {
    match case_idx {
        1 => (stem.to_lowercase(), ext.to_string()),
        2 => (stem.to_string(), ext.to_lowercase()),
        3 => (stem.to_lowercase(), ext.to_lowercase()),
        4 => (stem.to_uppercase(), ext.to_string()),
        5 => (stem.to_string(), ext.to_uppercase()),
        6 => (stem.to_uppercase(), ext.to_uppercase()),
        _ => (stem.to_string(), ext.to_string()),
    }
}

/// Expand one template for one file. `*` = original stem, `#` runs =
/// the enumerator, `<Group:Property>` metadata tokens (the person's
/// picture-41 form, e.g. `<Image Attributes:Height>`), plus
/// `{YYYY}`/`{MM}`/`{DD}`/`{DateTaken}`/`{Width}`/`{Height}` tokens and
/// the older `{name}`, `{n}`, `{n:03}`, `{ext}` tokens from the
/// previous bulk-rename dialog.
fn expand_rename_template(template: &str, info: &RenameTargetInfo, enum_value: i64, use_letters: bool) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => { out.push_str(&info.stem); i += 1; }
            '<' => {
                let mut j = i + 1;
                while j < chars.len() && chars[j] != '>' { j += 1; }
                if j < chars.len() && j > i + 1 {
                    let inner: String = chars[i + 1..j].iter().collect();
                    if let Some(colon) = inner.find(':') {
                        let (group, prop) = (inner[..colon].trim(), inner[colon + 1..].trim());
                        if is_metadata_token_group(group) {
                            out.push_str(&info.metadata_value(group, prop));
                            i = j + 1;
                            continue;
                        }
                    }
                }
                out.push('<'); i += 1;
            }
            '#' => {
                let mut j = i;
                while j < chars.len() && chars[j] == '#' { j += 1; }
                out.push_str(&enumerator_text(enum_value, j - i, use_letters));
                i = j;
            }
            '{' => {
                let mut j = i + 1;
                while j < chars.len() && chars[j] != '}' { j += 1; }
                if j < chars.len() {
                    let tok: String = chars[i + 1..j].iter().collect();
                    let replacement: Option<String> = match tok.as_str() {
                        "name" => Some(info.stem.clone()),
                        "ext" => Some(info.ext.clone()),
                        "n" => Some(enum_value.to_string()),
                        "n:03" => Some(format!("{:03}", enum_value)),
                        "YYYY" => Some(info.date_part("%Y")),
                        "MM" => Some(info.date_part("%m")),
                        "DD" => Some(info.date_part("%d")),
                        "DateTaken" => Some(info.date_part("%Y%m%d")),
                        "Width" => Some(info.width.to_string()),
                        "Height" => Some(info.height.to_string()),
                        _ => None,
                    };
                    match replacement {
                        Some(r) => { out.push_str(&r); i = j + 1; continue; }
                        None => { out.push('{'); i += 1; }
                    }
                } else { out.push('{'); i += 1; }
            }
            c => { out.push(c); i += 1; }
        }
    }
    out
}

/// The full new file name (with extension) for every target, in order.
/// Internal duplicates in the same folder are made unique with _1, _2
/// when `resolve_conflicts` is set; otherwise they are left as-is and
/// the caller flags the conflict.
fn batch_rename_names(infos: &[RenameTargetInfo], settings: &RenameSettings) -> Vec<String> {
    let start = if settings.start_fixed { settings.fixed_start } else { settings.auto_start };
    let mut names: Vec<String> = Vec::new();
    for (i, info) in infos.iter().enumerate() {
        let enum_value = start + i as i64;
        let mut stem = if settings.use_template {
            expand_rename_template(&settings.template, info, enum_value, settings.use_letters)
        } else {
            info.stem.clone()
        };
        if settings.use_search {
            stem = apply_search_replace(&stem, &settings.search, &settings.replace, settings.case_sensitive);
        }
        // A template that types its own extension ("Photo_##.png")
        // supplies the extension; otherwise the original is kept.
        let mut ext = info.ext.clone();
        if settings.use_template {
            if let Some(dot) = stem.rfind('.') {
                let tail = &stem[dot + 1..];
                if dot > 0 && !tail.is_empty() && tail.len() <= 8 && tail.chars().all(|c| c.is_alphanumeric()) {
                    ext = tail.to_string();
                    stem = stem[..dot].to_string();
                }
            }
        }
        let (stem2, ext2) = apply_rename_case(&stem, &ext, settings.case_idx);
        let clean_stem = sanitize_rename_stem(&stem2);
        let clean_stem = if clean_stem.is_empty() { info.stem.clone() } else { clean_stem };
        let full = if info.is_dir || ext2.is_empty() { clean_stem } else { format!("{}.{}", clean_stem, ext2) };
        names.push(full);
    }
    if settings.resolve_conflicts {
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        for (idx, info) in infos.iter().enumerate() {
            let parent = info.path.parent().map(|p| p.display().to_string().to_lowercase()).unwrap_or_default();
            let key = (parent, names[idx].to_lowercase());
            let count = seen.entry(key).or_insert(0);
            if *count > 0 {
                let n = *count;
                let full = &names[idx];
                names[idx] = if info.is_dir {
                    format!("{}_{}", full, n)
                } else if let Some(dot) = full.rfind('.') {
                    format!("{}_{}.{}", &full[..dot], n, &full[dot + 1..])
                } else { format!("{}_{}", full, n) };
            }
            *count += 1;
        }
    }
    names
}

#[derive(Clone, Default)]
struct Photo {
    path: PathBuf,
    name: String,
    modified: u64,
    taken: u64,
    size: u64,
    width: u32,
    height: u32,
    ext: String,
    /// EXIF orientation 1-8 (the camera's intended rotation); also
    /// stored in the cache database.
    orientation: u16,
    gps: Option<(f64, f64)>,
    /// EXIF + IPTC values read from the file ("group:property"
    /// lower-cased keys), for the Properties window and for Batch
    /// Rename metadata tokens.
    meta: HashMap<String, String>,
    /// Full description text: the Bulk-Photo-Descriptor sidecar
    /// (`<stem>.txt` beside the photo) when there is one, else the
    /// photo's embedded IPTC/EXIF description. Tags included.
    description: String,
    /// Quality scores from the description's leading tags
    /// (descriptions.rs): None = not tagged / not known.
    blurry: Option<i64>,
    subjectless: Option<i64>,
}

/// True for the built-in stand-in sample photos (screenshot/first-run
/// set under %TEMP%\craft_photo_sample). Their GPS is invented around
/// a neutral downtown point — never anybody's real location — and a
/// cache row written by an older build must never override it (the
/// map screenshot must not show a real home area).
fn is_sample_path(path: &Path) -> bool {
    path.to_string_lossy().contains("craft_photo_sample")
}

/// The generic demo pin position for a sample photo: a tight cluster
/// around downtown Toronto (43.6532, -79.3832), a busy public centre,
/// derived from the file name so each sample keeps its own pin.
fn sample_gps_for(name: &str) -> (f64, f64) {
    let h = name.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64));
    (43.6532 + ((h % 200) as f64 - 100.0) * 0.00008,
     -79.3832 + (((h % 200) / 7) as f64 - 14.0) * 0.0004)
}

/// The clean (tag-stripped) description to show the person.
fn clean_description(photo: &Photo) -> String {
    descriptions::parse_description(&photo.description).body
}

impl Photo {
    fn from_path(path: PathBuf) -> Option<Self> {
        let meta = fs::metadata(&path).ok()?;
        let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let name = path.file_name()?.to_string_lossy().to_string();
        let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        let ex = read_exif_metadata(&path);
        let mut photo_meta = ex.meta.clone();
        for (k, v) in read_iptc_map(&path) { photo_meta.entry(k).or_insert(v); }
        let mut dims = image::io::Reader::open(&path).ok()
            .and_then(|r| r.into_dimensions().ok())
            .unwrap_or((0, 0));
        if dims == (0, 0) {
            // PCX/WBMP (and anything else the header reader misses):
            // fall back to a real decode just for the dimensions.
            if let Ok(img) = thumbnails::open_image(&path) { dims = (img.width(), img.height()); }
        }
        // Displayed dimensions: orientations 5-8 swap width and height,
        // so a phone photo stored landscape is reported (and shown) portrait.
        let dims = if (5..=8).contains(&ex.orientation) { (dims.1, dims.0) } else { dims };
        let in_sample = is_sample_path(&path);
        let h = name.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64));
        let taken = ex.taken.unwrap_or(if in_sample {
            modified.saturating_sub((h % 30 + 1) * 86400 + (h % 12) * 3600)
        } else { modified });
        // Sample photos always get the generic demo cluster, even if
        // a stray EXIF/cache value says otherwise; real photos keep
        // their own EXIF GPS.
        let gps = if in_sample { Some(sample_gps_for(&name)) } else { ex.gps };
        // Description: the descriptor's sidecar text file beside
        // the photo wins when there is one (its tags fill the
        // blurry/subjectless scores); otherwise the embedded
        // IPTC/EXIF description, parsed for tags the same way.
        let sidecar = descriptions::read_sidecar(&path);
        let (description, blurry, subjectless) = match &sidecar {
            Some(s) => (s.text.clone(), s.blurry, s.subjectless),
            None => {
                let embedded = ["iptc:description", "exif:image description", "exif:user comment"]
                    .iter()
                    .filter_map(|k| photo_meta.get(*k))
                    .find(|v| !v.trim().is_empty())
                    .cloned()
                    .unwrap_or_default();
                let parsed = descriptions::parse_description(&embedded);
                (embedded, parsed.blurry, parsed.subjectless)
            }
        };
        Some(Self { path, name, modified, taken, size: meta.len(), width: dims.0, height: dims.1, ext, orientation: if (1..=8).contains(&ex.orientation) { ex.orientation } else { 1 }, gps, meta: photo_meta, description, blurry, subjectless })
    }
    /// Build the listing entry from a fresh cache row — the fast
    /// path when a folder is re-entered: no EXIF/IPTC reads and no
    /// header decode, just the stored values (the stored meta map
    /// keeps Properties and rename tokens working as before).
    fn from_cached(e: &cache_db::CachedPhoto) -> Option<Self> {
        let path = PathBuf::from(&e.path);
        let name = if e.filename.is_empty() {
            path.file_name()?.to_string_lossy().to_string()
        } else {
            e.filename.clone()
        };
        let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        let modified = e.modified_secs.max(0) as u64;
        let taken = if e.taken_secs > 0 { e.taken_secs as u64 } else { modified };
        // Sample photos: ignore any cached coordinates entirely
        // (an older build's cache could hold a real location) and
        // always show the generic demo cluster.
        let gps = if is_sample_path(&path) {
            Some(sample_gps_for(&name))
        } else {
            match (e.lat, e.lon) { (Some(a), Some(o)) => Some((a, o)), _ => None }
        };
        Some(Self {
            path,
            name,
            modified,
            taken,
            size: e.file_size.max(0) as u64,
            width: e.width.max(0) as u32,
            height: e.height.max(0) as u32,
            ext,
            orientation: if (1..=8).contains(&e.orientation) { e.orientation as u16 } else { 1 },
            gps,
            meta: cache_db::meta_kv_decode(&e.meta_kv),
            description: e.description.clone(),
            blurry: e.blurry,
            subjectless: e.subjectless,
        })
    }
    fn type_label(&self) -> String { self.ext.to_uppercase() }
    fn folder(&self) -> PathBuf { self.path.parent().map(|p| p.to_path_buf()).unwrap_or_default() }
}

// ---------- background folder loading ----------
// Opening a folder used to run entirely on the UI thread: for every
// photo it read EXIF/IPTC/headers, hashed the whole file to check
// the cache, hashed it again to write new cache rows, wrote the
// database row, and scanned every subfolder for preview pictures —
// all before egui could draw a single frame of the new folder.
// With a few dozen multi-MB photos (or a slow/network folder) that
// is the seconds-long freeze and locked window the person saw
// after double-clicking a folder. Now the UI thread only starts
// the load and clears the old listing; a worker thread sends back
// a cheap listing first (names, sizes, dates from the directory
// entry, plus stamp-fresh cache rows — no file opens), then folder
// preview pictures, then each photo's full details as it reads
// them, so the new folder appears and stays responsive while the
// details catch up. A generation counter (shared atomic) lets the
// worker abandon a load the user has already navigated away from.
enum FolderLoadMsg {
    /// First thing sent: every folder and photo path in the folder,
    /// with cheap (or stamp-fresh cached) details only.
    Listing {
        generation: u64,
        folders: Vec<PathBuf>,
        previews: HashMap<PathBuf, Vec<PathBuf>>,
        photos: Vec<Photo>,
    },
    /// Subfolder preview pictures, scanned after the listing.
    Previews {
        generation: u64,
        previews: HashMap<PathBuf, Vec<PathBuf>>,
    },
    /// One photo's full details (EXIF/dimensions/hash-verified),
    /// replacing its cheap listing entry in place.
    Enriched { generation: u64, photo: Photo },
    /// Enrichment progress, for the Loading indicator.
    Progress { generation: u64, done: usize, total: usize },
    Done { generation: u64 },
}

/// Refresh a photo's description fields from the sidecar beside
/// it (or, when the sidecar is gone, from its embedded IPTC/EXIF
/// description). Used when a cached row's photo is unchanged but
/// its .txt was edited, added or deleted.
fn apply_sidecar_to_photo(photo: &mut Photo) {
    match descriptions::read_sidecar(&photo.path) {
        Some(s) => {
            photo.description = s.text;
            photo.blurry = s.blurry;
            photo.subjectless = s.subjectless;
        }
        None => {
            let embedded = ["iptc:description", "exif:image description", "exif:user comment"]
                .iter()
                .filter_map(|k| photo.meta.get(*k))
                .find(|v| !v.trim().is_empty())
                .cloned()
                .unwrap_or_default();
            let parsed = descriptions::parse_description(&embedded);
            photo.description = embedded;
            photo.blurry = parsed.blurry;
            photo.subjectless = parsed.subjectless;
        }
    }
}

/// A listing entry built from the directory entry alone (name, size,
/// modified date) — no file is opened. Dimensions/taken/GPS/meta are
/// filled in by the enrichment message for this path.
fn cheap_photo(path: PathBuf, size: u64, modified: u64) -> Photo {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    // The sidecar is a small text file: read it already for the
    // cheap listing, so description search and the quality badges
    // are right from the first paint, before enrichment arrives.
    let sidecar = descriptions::read_sidecar(&path);
    Photo {
        path,
        name,
        modified,
        taken: modified,
        size,
        width: 0,
        height: 0,
        ext,
        orientation: 1,
        gps: None,
        meta: HashMap::new(),
        description: sidecar.as_ref().map(|s| s.text.clone()).unwrap_or_default(),
        blurry: sidecar.as_ref().and_then(|s| s.blurry),
        subjectless: sidecar.as_ref().and_then(|s| s.subjectless),
    }
}

/// Store one freshly read photo in the cache (worker-thread version
/// of `ImageApp::cache_put_photo`). The full-file hash inside
/// `cached_entry_for_photo` is computed with no cache lock held.
fn cache_put_photo_to(cache: &Option<Arc<Mutex<cache_db::PhotoCache>>>, photo: &Photo) {
    let Some(c) = cache else { return };
    {
        let Ok(g) = c.lock() else { return };
        if g.is_excluded(&photo.path) { return; }
    }
    let entry = cached_entry_for_photo(photo);
    if let Ok(g) = c.lock() {
        let _ = g.put_metadata(&entry);
    }
}

fn run_folder_load(
    folder: PathBuf,
    generation: u64,
    counter: Arc<AtomicU64>,
    cache: Option<Arc<Mutex<cache_db::PhotoCache>>>,
    tx: mpsc::Sender<FolderLoadMsg>,
) {
    let superseded = || counter.load(Ordering::SeqCst) != generation;
    // This PC is the drives page (see the old synchronous loader).
    if is_this_pc(&folder) {
        let folders: Vec<PathBuf> = system_drives().into_iter().map(|d| d.root).collect();
        let previews: HashMap<PathBuf, Vec<PathBuf>> =
            folders.iter().map(|f| (f.clone(), Vec::new())).collect();
        let _ = tx.send(FolderLoadMsg::Listing { generation, folders, previews, photos: Vec::new() });
        let _ = tx.send(FolderLoadMsg::Done { generation });
        return;
    }
    // Root scan: names/types/sizes/dates from the directory listing.
    // Description sidecars (`<stem>.txt` beside a photo) are NOT
    // collected as items — they belong to their photo and are
    // hidden from the listing (descriptions::is_description_of);
    // like every other non-image file they simply never become a
    // tile, so a folder's item count counts photos + folders only.
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut image_entries: Vec<(PathBuf, u64, u64)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&folder) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or_else(|_| path.is_dir());
            if is_dir {
                folders.push(path);
            } else if is_image(&path) {
                let md = entry.metadata().ok();
                let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
                let modified = md
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                image_entries.push((path, size, modified));
            }
        }
    }
    if superseded() { return; }
    // Cheap listing: stamp-fresh cache rows where available (one
    // short database look + one stat per photo, never a full-file
    // hash), directory-entry details everywhere else.
    let mut photos: Vec<Photo> = Vec::with_capacity(image_entries.len());
    let mut cached_entries: HashMap<PathBuf, cache_db::CachedPhoto> = HashMap::new();
    for (path, size, modified) in &image_entries {
        let cached = cache.as_ref().and_then(|c| {
            let g = c.lock().ok()?;
            if g.is_excluded(path) {
                None
            } else {
                g.get(path).filter(|e| e.is_stamp_fresh_for(path))
            }
        });
        match cached {
            Some(e) => {
                cached_entries.insert(path.clone(), e.clone());
                match Photo::from_cached(&e) {
                    Some(mut p) => {
                        // Photo unchanged but its sidecar may have
                        // been edited/added/deleted: trust the .txt
                        // on disk over the stored description.
                        if !e.description_is_current_for(path) {
                            apply_sidecar_to_photo(&mut p);
                        }
                        photos.push(p)
                    }
                    None => photos.push(cheap_photo(path.clone(), *size, *modified)),
                }
            }
            None => photos.push(cheap_photo(path.clone(), *size, *modified)),
        }
    }
    let previews: HashMap<PathBuf, Vec<PathBuf>> =
        folders.iter().map(|f| (f.clone(), Vec::new())).collect();
    if tx
        .send(FolderLoadMsg::Listing { generation, folders: folders.clone(), previews, photos })
        .is_err()
    {
        return;
    }
    if superseded() { return; }
    // Folder-tile preview pictures (names only, no decoding here —
    // the thumbnail workers decode them as small previews).
    {
        let mut previews: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for folder_path in &folders {
            let mut imgs: Vec<PathBuf> = Vec::new();
            if let Ok(sub) = fs::read_dir(folder_path) {
                for e in sub.flatten() {
                    let p = e.path();
                    if is_image(&p) && imgs.len() < 4 {
                        imgs.push(p);
                    }
                }
            }
            imgs.sort();
            previews.insert(folder_path.clone(), imgs);
        }
        let _ = tx.send(FolderLoadMsg::Previews { generation, previews });
    }
    if superseded() { return; }
    // Cache maintenance on entry, off the UI thread: rows for files
    // that no longer exist in this folder are removed.
    if let Some(c) = &cache {
        if let Ok(g) = c.lock() {
            let present: HashSet<PathBuf> = image_entries.iter().map(|(p, _, _)| p.clone()).collect();
            g.prune_missing_in_folder(&folder, &present);
        }
    }
    // Enrichment: full details per photo, and the full-file hash
    // check for stamp-fresh cache rows (an edit that preserved the
    // size/date stamps only shows up here). Matches are silent —
    // the listing entry is already correct.
    let total = image_entries.len();
    for (idx, (path, _, _)) in image_entries.iter().enumerate() {
        if superseded() { return; }
        let image_changed = match cached_entries.get(path) {
            Some(e) => {
                // A sample photo whose cached row holds anything but
                // the generic demo position counts as changed, so the
                // enrichment below re-reads it and the cache row is
                // overwritten with the cleared generic coordinates.
                let sample_gps_stale = is_sample_path(path) && {
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let want = sample_gps_for(&name);
                    match (e.lat, e.lon) {
                        (Some(a), Some(o)) => (a - want.0).abs() > 1e-9 || (o - want.1).abs() > 1e-9,
                        _ => true,
                    }
                };
                sample_gps_stale
                    || e.file_hash.len() != 64
                    || cache_db::file_hash_hex(path).map(|h| h != e.file_hash).unwrap_or(true)
            }
            None => true,
        };
        // The photo itself is unchanged but its description
        // sidecar was edited, added or deleted: refresh just the
        // description fields (thumbnail stays), off the UI thread.
        let desc_stale = match cached_entries.get(path) {
            Some(e) => !image_changed && !e.description_is_current_for(path),
            None => false,
        };
        if desc_stale {
            if let Some(e) = cached_entries.get(path) {
                if let Some(mut photo) = Photo::from_cached(e) {
                    apply_sidecar_to_photo(&mut photo);
                    if let Some(c) = &cache {
                        if let Ok(g) = c.lock() {
                            let fresh = descriptions::read_sidecar(path);
                            let (dpath, dnanos, dsize) = match &fresh {
                                Some(s) => (s.path.display().to_string(), s.modified_nanos, s.size),
                                None => (String::new(), 0, 0),
                            };
                            let _ = g.update_description(
                                path,
                                &dpath,
                                dnanos,
                                dsize,
                                &photo.description,
                                photo.blurry,
                                photo.subjectless,
                            );
                        }
                    }
                    if tx.send(FolderLoadMsg::Enriched { generation, photo }).is_err() {
                        return;
                    }
                }
            }
        } else if image_changed {
            if let Some(photo) = Photo::from_path(path.clone()) {
                cache_put_photo_to(&cache, &photo);
                if tx.send(FolderLoadMsg::Enriched { generation, photo }).is_err() {
                    return;
                }
            }
        }
        let _ = tx.send(FolderLoadMsg::Progress { generation, done: idx + 1, total });
    }
    let _ = tx.send(FolderLoadMsg::Done { generation });
}

/// The cache row for a freshly read photo: the person's basic
/// metadata list (dimensions, taken/edited dates, ISO, GPS +
/// altitude, city/province/country, EXIF orientation, text
/// description, full-file SHA-256 hash, name/path). The
/// description and the blurry / subjectless scores come from the
/// Bulk-Photo-Descriptor sidecar beside the photo when there is
/// one (see descriptions.rs); the people field stays unknown for
/// a later face pass.
///
/// City/province/country come from the file's own EXIF/IPTC
/// metadata only (including the IPTC place fields modern photos
/// carry in XMP) — never worked out from the GPS coordinates
/// (those are stored as-is and used only to place the photo on
/// the map). A photo whose file carries no such metadata simply
/// has those fields empty.
fn cached_entry_for_photo(photo: &Photo) -> cache_db::CachedPhoto {
    let meta_get = |key: &str| photo.meta.get(key).cloned().unwrap_or_default();
    let meta_first = |keys: &[&str]| -> String {
        keys.iter()
            .filter_map(|k| photo.meta.get(*k))
            .find(|v| !v.trim().is_empty())
            .cloned()
            .unwrap_or_default()
    };
    let (nanos, size) = cache_db::fs_stamp(&photo.path)
        .unwrap_or(((photo.modified * 1_000_000_000) as i64, photo.size as i64));
    // Description + quality scores: the sidecar text file beside
    // the photo is authoritative when there is one (stored with
    // its stamp, so a later edit/delete of the .txt refreshes the
    // row); otherwise the photo's own description (already the
    // sidecar-or-embedded choice from Photo::from_path, with the
    // embedded IPTC/EXIF fields as the fallback).
    let sidecar = descriptions::read_sidecar(&photo.path);
    let (description, blurry, subjectless, description_path, description_nanos, description_size) =
        match &sidecar {
            Some(s) => (
                s.text.clone(),
                s.blurry,
                s.subjectless,
                s.path.display().to_string(),
                s.modified_nanos,
                s.size,
            ),
            None => {
                let embedded = if !photo.description.is_empty() {
                    photo.description.clone()
                } else {
                    let d = meta_get("iptc:description");
                    if !d.is_empty() {
                        d
                    } else {
                        let d = meta_get("exif:image description");
                        if !d.is_empty() { d } else { meta_get("exif:user comment") }
                    }
                };
                let parsed = descriptions::parse_description(&embedded);
                (embedded, parsed.blurry.or(photo.blurry), parsed.subjectless.or(photo.subjectless), String::new(), 0, 0)
            }
        };
    cache_db::CachedPhoto {
        path: photo.path.display().to_string(),
        filename: photo.name.clone(),
        folder: photo.path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
        width: photo.width as i64,
        height: photo.height as i64,
        taken_secs: photo.taken as i64,
        modified_secs: (nanos / 1_000_000_000).max(0),
        modified_nanos: nanos,
        file_size: size,
        iso: meta_get("exif:iso").parse::<i64>().ok(),
        orientation: photo.orientation as i64,
        lat: photo.gps.map(|g| g.0),
        lon: photo.gps.map(|g| g.1),
        alt: meta_get("exif:altitude").parse::<f64>().ok(),
        // EXIF/IPTC only (see the doc comment above): IPTC place
        // fields first, then the same fields under EXIF if a file
        // carries them there. No GPS reverse lookup, ever.
        city: meta_first(&["iptc:city", "exif:city"]),
        province: meta_first(&["iptc:state/province", "iptc:province", "exif:state/province", "exif:province"]),
        country: meta_first(&["iptc:country", "exif:country"]),
        description,
        description_path,
        description_nanos,
        description_size,
        blurry,
        subjectless,
        people: String::new(),
        file_hash: cache_db::file_hash_hex(&photo.path).unwrap_or_default(),
        meta_kv: cache_db::meta_kv_encode(&photo.meta),
    }
}

#[derive(Clone, Default)]
struct ExifData {
    gps: Option<(f64, f64)>,
    taken: Option<u64>,
    orientation: u16,
    /// EXIF values by "exif:property" lower-cased key (Camera Info /
    /// GPS / Image groups from the Choose Properties tree).
    meta: HashMap<String, String>,
}

fn meta_put(map: &mut HashMap<String, String>, group: &str, prop: &str, value: impl Into<String>) {
    let v = value.into();
    let v = v.trim().trim_matches('\0').trim();
    if !v.is_empty() {
        map.insert(format!("{}:{}", group, prop).to_lowercase(), v.to_string());
    }
}
fn fmt_num(v: f64) -> String {
    if !v.is_finite() { return String::new(); }
    if (v - v.round()).abs() < 0.00005 { format!("{}", v.round() as i64) }
    else {
        let s = format!("{:.4}", v);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}
fn fmt_shutter(v: f64) -> String {
    if v > 0.0 && v < 1.0 {
        let inv = 1.0 / v;
        if (inv - inv.round()).abs() < 0.01 && inv.round() >= 1.0 {
            return format!("1/{}", inv.round() as i64);
        }
    }
    fmt_num(v)
}
fn exif_dt_compact(s: &str) -> String {
    let s = s.trim().trim_matches('\0').trim();
    if let Ok(nd) = chrono::NaiveDateTime::parse_from_str(s, "%Y:%m:%d %H:%M:%S") {
        return nd.format("%Y%m%d_%H%M%S").to_string();
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y:%m:%d") {
        return d.format("%Y%m%d").to_string();
    }
    s.to_string()
}
fn orientation_label(o: u16) -> String {
    match o {
        1 => "Horizontal (normal)".to_string(),
        2 => "Mirror horizontal".to_string(),
        3 => "Rotate 180".to_string(),
        4 => "Mirror vertical".to_string(),
        5 => "Mirror horizontal and rotate 270 CW".to_string(),
        6 => "Rotate 90 CW".to_string(),
        7 => "Mirror horizontal and rotate 90 CW".to_string(),
        8 => "Rotate 270 CW".to_string(),
        _ => o.to_string(),
    }
}
fn enum_label(table: &[(u16, &str)], v: u16) -> String {
    table.iter().find(|(n, _)| *n == v).map(|(_, s)| s.to_string()).unwrap_or_else(|| v.to_string())
}
fn decode_ascii_trim(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim_matches(|c: char| c == '\0' || c == ' ').trim().to_string()
}
fn decode_utf16le(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units).trim_matches('\0').trim().to_string()
}

fn read_exif_metadata(path: &Path) -> ExifData {
    let mut buf = vec![0u8; 262144];
    let n = fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    buf.truncate(n);
    let empty = ExifData { gps: None, taken: None, orientation: 1, meta: HashMap::new() };
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 { return empty; }
    let mut i = 2usize;
    while i + 4 <= buf.len() {
        if buf[i] != 0xFF { break; }
        let marker = buf[i + 1];
        if marker == 0xDA || marker == 0xD9 { break; }
        let seglen = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
        if seglen < 2 { break; }
        if marker == 0xE1 && i + 4 + 6 <= buf.len() && &buf[i + 4..i + 10] == b"Exif\0\0" {
            return parse_tiff(&buf[i + 10..i + 2 + seglen]);
        }
        i += 2 + seglen;
    }
    empty
}

fn parse_tiff(t: &[u8]) -> ExifData {
    let mut out = ExifData { gps: None, taken: None, orientation: 1, meta: HashMap::new() };
    if t.len() < 8 { return out; }
    let le = match &t[0..2] { b"II" => true, b"MM" => false, _ => return out };
    let u16v = |b: &[u8]| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) };
    let u32v = |b: &[u8]| if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) };
    if u16v(&t[2..4]) != 42 { return out; }
    let type_size = |ty: u16| -> usize { match ty { 1 | 2 | 6 | 7 => 1, 3 | 8 => 2, 4 | 9 | 11 => 4, 5 | 10 | 12 => 8, _ => 1 } };
    // returns raw value bytes for a tag in the IFD at `off`
    let tag_val = |off: usize, want: u16| -> Option<Vec<u8>> {
        if off + 2 > t.len() { return None; }
        let count = u16v(&t[off..off + 2]) as usize;
        for k in 0..count {
            let e = off + 2 + k * 12;
            if e + 12 > t.len() { return None; }
            let tag = u16v(&t[e..e + 2]);
            if tag != want { continue; }
            let ty = u16v(&t[e + 2..e + 4]);
            let cnt = u32v(&t[e + 4..e + 8]) as usize;
            let total = type_size(ty) * cnt;
            if total <= 4 { return Some(t[e + 8..e + 8 + total].to_vec()); }
            let vo = u32v(&t[e + 8..e + 12]) as usize;
            if vo + total > t.len() { return None; }
            return Some(t[vo..vo + total].to_vec());
        }
        None
    };
    let ifd0 = u32v(&t[4..8]) as usize;
    let parse_dt = |s: &[u8]| -> Option<u64> {
        let s = std::str::from_utf8(s).ok()?.trim_matches(|c: char| c == '\0' || c == ' ').to_string();
        let nd = chrono::NaiveDateTime::parse_from_str(&s, "%Y:%m:%d %H:%M:%S").ok()?;
        Some(nd.and_utc().timestamp().max(0) as u64)
    };
    let mut exif_off: Option<usize> = None;
    // Orientation tag 0x0112 (SHORT, count 1): 5-8 mean the displayed
    // photo is portrait even though the stored pixels are landscape.
    if let Some(v) = tag_val(ifd0, 0x0112) {
        if v.len() >= 2 {
            let o = if le { u16::from_le_bytes([v[0], v[1]]) } else { u16::from_be_bytes([v[0], v[1]]) };
            if (1..=8).contains(&o) { out.orientation = o; }
        }
    }
    if let Some(v) = tag_val(ifd0, 0x0132) { out.taken = parse_dt(&v); }
    if let Some(v) = tag_val(ifd0, 0x8769) { if v.len() >= 4 { exif_off = Some(u32v(&v[..4]) as usize); } }
    if let Some(off) = exif_off {
        if let Some(v) = tag_val(off, 0x9003) { if let Some(ts) = parse_dt(&v) { out.taken = Some(ts); } }
    }
    if let Some(v) = tag_val(ifd0, 0x8825) {
        if v.len() >= 4 {
            let g = u32v(&v[..4]) as usize;
            let latref = tag_val(g, 1).and_then(|x| x.first().map(|c| *c));
            let lonref = tag_val(g, 3).and_then(|x| x.first().map(|c| *c));
            let rationals = |bytes: &[u8]| -> Vec<f64> {
                bytes.chunks_exact(8).map(|c| {
                    let n = u32v(&c[0..4]) as f64; let d = u32v(&c[4..8]) as f64;
                    if d == 0.0 { 0.0 } else { n / d }
                }).collect()
            };
            if let (Some(latb), Some(lonb)) = (tag_val(g, 2), tag_val(g, 4)) {
                let la = rationals(&latb); let lo = rationals(&lonb);
                if la.len() >= 3 && lo.len() >= 3 {
                    let mut lat = la[0] + la[1] / 60.0 + la[2] / 3600.0;
                    let mut lon = lo[0] + lo[1] / 60.0 + lo[2] / 3600.0;
                    if latref == Some(b'S') { lat = -lat; }
                    if lonref == Some(b'W') { lon = -lon; }
                    out.gps = Some((lat, lon));
                }
            }
        }
    }
    // ---- metadata map for Choose Properties / template tokens ----
    {
        let get_str = |off: usize, tag: u16| -> Option<String> {
            tag_val(off, tag).map(|v| decode_ascii_trim(&v)).filter(|s| !s.is_empty())
        };
        let get_short = |off: usize, tag: u16| -> Option<u16> {
            tag_val(off, tag).and_then(|v| if v.len() >= 2 { Some(u16v(&v[0..2])) } else { v.first().map(|b| *b as u16) })
        };
        let get_rat = |off: usize, tag: u16| -> Option<f64> {
            tag_val(off, tag).and_then(|v| {
                if v.len() < 8 { return None; }
                let n = u32v(&v[0..4]) as f64; let d = u32v(&v[4..8]) as f64;
                if d == 0.0 { None } else { Some(n / d) }
            })
        };
        let get_srat = |off: usize, tag: u16| -> Option<f64> {
            tag_val(off, tag).and_then(|v| {
                if v.len() < 8 { return None; }
                let n = u32v(&v[0..4]) as i32 as f64; let d = u32v(&v[4..8]) as i32 as f64;
                if d == 0.0 { None } else { Some(n / d) }
            })
        };
        let get_rats = |off: usize, tag: u16| -> Option<Vec<f64>> {
            tag_val(off, tag).map(|v| v.chunks_exact(8).map(|c| {
                let n = u32v(&c[0..4]) as f64; let d = u32v(&c[4..8]) as f64;
                if d == 0.0 { 0.0 } else { n / d }
            }).collect())
        };
        // IFD0 / Image subgroup
        if out.orientation >= 1 { meta_put(&mut out.meta, "EXIF", "Orientation", orientation_label(out.orientation)); }
        for (tag, prop) in [(0x010Eu16, "Image Description"), (0x010F, "Make"), (0x0110, "Model"), (0x0131, "Software"), (0x013B, "Artist"), (0x8298, "Copyright")] {
            if let Some(s) = get_str(ifd0, tag) { meta_put(&mut out.meta, "EXIF", prop, s); }
        }
        for (tag, prop) in [(0x0132u16, "Date/Time")] {
            if let Some(s) = get_str(ifd0, tag) { meta_put(&mut out.meta, "EXIF", prop, exif_dt_compact(&s)); }
        }
        if let Some(v) = tag_val(ifd0, 0x9286) { /* User Comment lives in ExifIFD usually; IFD0 check is harmless */ let _ = v; }
        if let Some(v) = tag_val(ifd0, 0x9C9E) { let s = decode_utf16le(&v); if !s.is_empty() { meta_put(&mut out.meta, "EXIF", "File Comment", s); } }
        if let Some(v) = tag_val(ifd0, 0x9C9F) { let s = decode_utf16le(&v); if !s.is_empty() { meta_put(&mut out.meta, "EXIF", "File Keywords", s); } }
        if let Some(s) = get_short(ifd0, 0x010A) { meta_put(&mut out.meta, "EXIF", "File Page Number", s.to_string()); }
        if let Some(s) = get_str(ifd0, 0x010E) { let _ = s; }
        // ExifIFD / Camera Info + Image dates
        if let Some(xoff) = exif_off {
            for (tag, prop) in [(0x9003u16, "Date/Time Original"), (0x9004, "Date/Time Digitized")] {
                if let Some(s) = get_str(xoff, tag) { meta_put(&mut out.meta, "EXIF", prop, exif_dt_compact(&s)); }
            }
            for (tag, prop) in [(0xA430u16, "Camera Owner Name"), (0xA431, "Body Serial Number"), (0xA433, "Lens Make"), (0xA434, "Lens Model"), (0xA435, "Lens Serial Number")] {
                if let Some(s) = get_str(xoff, tag) { meta_put(&mut out.meta, "EXIF", prop, s); }
            }
            if let Some(v) = get_rat(xoff, 0x829A) { meta_put(&mut out.meta, "EXIF", "Shutter Speed", fmt_shutter(v)); }
            if let Some(v) = get_rat(xoff, 0x829D) { meta_put(&mut out.meta, "EXIF", "F-Number", fmt_num(v)); }
            if let Some(v) = get_rat(xoff, 0x920A) { meta_put(&mut out.meta, "EXIF", "Focal Length", fmt_num(v)); }
            if let Some(v) = get_srat(xoff, 0x9204) { meta_put(&mut out.meta, "EXIF", "Exposure Bias Value", fmt_num(v)); }
            if let Some(v) = get_rat(xoff, 0x9206) { meta_put(&mut out.meta, "EXIF", "Subject Distance", fmt_num(v)); }
            if let Some(v) = get_short(xoff, 0x8827) { meta_put(&mut out.meta, "EXIF", "ISO", v.to_string()); meta_put(&mut out.meta, "EXIF", "ISO Speed", v.to_string()); }
            if let Some(v) = get_short(xoff, 0x8833) { meta_put(&mut out.meta, "EXIF", "Recommended Exposure Index", v.to_string()); }
            if let Some(v) = get_short(xoff, 0x8820) { meta_put(&mut out.meta, "EXIF", "Standard Output Sensitivity", v.to_string()); }
            if let Some(v) = get_short(xoff, 0x8824) { meta_put(&mut out.meta, "EXIF", "ISO Speed Latitude yyy", v.to_string()); }
            if let Some(v) = get_short(xoff, 0x8825) { meta_put(&mut out.meta, "EXIF", "ISO Speed Latitude zzz", v.to_string()); }
            if let Some(v) = get_short(xoff, 0xA405) { meta_put(&mut out.meta, "EXIF", "Focal Length in 35mm Film", v.to_string()); }
            if let Some(v) = get_short(xoff, 0x8822) { meta_put(&mut out.meta, "EXIF", "Exposure Program", enum_label(&[(0, "Not defined"), (1, "Manual"), (2, "Normal program"), (3, "Aperture priority"), (4, "Shutter priority"), (5, "Creative program"), (6, "Action program"), (7, "Portrait mode"), (8, "Landscape mode")], v)); }
            if let Some(v) = get_short(xoff, 0x9207) { meta_put(&mut out.meta, "EXIF", "Metering Mode", enum_label(&[(0, "Unknown"), (1, "Average"), (2, "Center-weighted average"), (3, "Spot"), (4, "Multi-spot"), (5, "Pattern"), (6, "Partial"), (255, "Other")], v)); }
            if let Some(v) = get_short(xoff, 0x9209) { meta_put(&mut out.meta, "EXIF", "Flash", if v & 1 == 1 { "Fired" } else { "Did not fire" }); }
            if let Some(v) = get_short(xoff, 0xA403) { meta_put(&mut out.meta, "EXIF", "White Balance", enum_label(&[(0, "Auto white balance"), (1, "Manual white balance")], v)); }
            if let Some(v) = get_short(xoff, 0xA406) { meta_put(&mut out.meta, "EXIF", "Contrast", enum_label(&[(0, "Normal"), (1, "Soft"), (2, "Hard")], v)); }
            if let Some(v) = get_short(xoff, 0xA407) { meta_put(&mut out.meta, "EXIF", "Saturation", enum_label(&[(0, "Normal"), (1, "Low saturation"), (2, "High saturation")], v)); }
            if let Some(v) = get_short(xoff, 0xA408) { meta_put(&mut out.meta, "EXIF", "Sharpness", enum_label(&[(0, "Normal"), (1, "Soft"), (2, "Hard")], v)); }
            if let Some(v) = get_short(xoff, 0xA217) { meta_put(&mut out.meta, "EXIF", "Scene Capture Type", enum_label(&[(0, "Standard"), (1, "Landscape"), (2, "Portrait"), (3, "Night scene")], v)); }
            if let Some(v) = get_short(xoff, 0x8830) { meta_put(&mut out.meta, "EXIF", "Sensitivity Type", enum_label(&[(0, "Unknown"), (1, "Standard output sensitivity"), (2, "Recommended exposure index"), (3, "ISO speed"), (4, "Standard output sensitivity and recommended exposure index"), (5, "Standard output sensitivity and ISO speed"), (6, "Recommended exposure index and ISO speed"), (7, "Standard output sensitivity, recommended exposure index and ISO speed")], v)); }
            if let Some(v) = get_short(xoff, 0xA215) { meta_put(&mut out.meta, "EXIF", "Subject Distance Range", enum_label(&[(0, "Unknown"), (1, "Macro"), (2, "Close view"), (3, "Distant view")], v)); }
            if let Some(vals) = get_rats(xoff, 0xA432) {
                let s = if vals.len() >= 3 {
                    format!("{}-{}mm f/{}", fmt_num(vals[0]), fmt_num(vals[1]), fmt_num(vals[2]))
                } else { vals.iter().map(|v| fmt_num(*v)).collect::<Vec<_>>().join("-") };
                meta_put(&mut out.meta, "EXIF", "Lens Specification", s);
            }
            if let Some(v) = tag_val(xoff, 0x9286) {
                let body: &[u8] = if v.len() > 8 { &v[8..] } else { &v[..] };
                let s = decode_ascii_trim(body);
                if !s.is_empty() { meta_put(&mut out.meta, "EXIF", "User Comment", s); }
            }
        }
        // GPS IFD (re-read pointer; `g` above is scoped inside its block)
        if let Some(v) = tag_val(ifd0, 0x8825) {
            if v.len() >= 4 {
                let g = u32v(&v[..4]) as usize;
                if let Some((la, lo)) = out.gps {
                    meta_put(&mut out.meta, "EXIF", "Latitude", format!("{:.5}", la));
                    meta_put(&mut out.meta, "EXIF", "Longitude", format!("{:.5}", lo));
                }
                for (tag, prop) in [(1u16, "Latitude Reference"), (3, "Longitude Reference"), (8, "GPS Satellites"), (9, "GPS Status"), (10, "GPS Measurement Mode"), (12, "GPS Speed Reference"), (14, "GPS Direction Movement Reference"), (16, "GPS Image Direction Reference"), (18, "GPS Map Datum"), (19, "GPS Destination Latitude Reference"), (21, "GPS Destination Longitude Reference"), (23, "GPS Destination Bearing Reference"), (25, "GPS Destination Distance Reference"), (28, "GPS Area Information")] {
                    if let Some(s) = get_str(g, tag) { meta_put(&mut out.meta, "EXIF", prop, s); }
                }
                if let Some(s) = get_str(g, 29) { meta_put(&mut out.meta, "EXIF", "GPS Date Stamp", exif_dt_compact(&s)); }
                if let Some(s) = get_str(g, 27) { meta_put(&mut out.meta, "EXIF", "GPS Processing Method", s); }
                for (tag, prop) in [(6u16, "Altitude"), (11, "GPS Degree of Precision"), (13, "GPS Speed"), (15, "GPS Direction Movement"), (17, "GPS Image Direction"), (24, "GPS Destination Bearing"), (26, "GPS Destination Distance"), (31, "GPS Horizontal Positioning Error")] {
                    if let Some(r) = get_rat(g, tag) { meta_put(&mut out.meta, "EXIF", prop, fmt_num(r)); }
                }
                if let Some(d) = get_short(g, 5) { meta_put(&mut out.meta, "EXIF", "Altitude Reference", d.to_string()); }
                if let Some(d) = get_short(g, 30) { meta_put(&mut out.meta, "EXIF", "GPS Differential", d.to_string()); }
                if let Some(ts) = get_rats(g, 7) {
                    if ts.len() >= 3 { meta_put(&mut out.meta, "EXIF", "GPS Timestamp", format!("{:02}{:02}{:02}", ts[0] as i64, ts[1] as i64, ts[2] as i64)); }
                }
                for (tag, prop) in [(20u16, "GPS Destination Latitude"), (22, "GPS Destination Longitude")] {
                    if let Some(rr) = get_rats(g, tag) {
                        if rr.len() >= 3 {
                            let dec = rr[0] + rr[1] / 60.0 + rr[2] / 3600.0;
                            meta_put(&mut out.meta, "EXIF", prop, format!("{:.5}", dec));
                        }
                    }
                }
            }
        }
        // GPS lat/lon alone (when the full decimal tags above were the
        // only source) also fill Latitude/Longitude plainly.
        if let Some((la, lo)) = out.gps {
            meta_put(&mut out.meta, "EXIF", "Latitude", format!("{:.5}", la));
            meta_put(&mut out.meta, "EXIF", "Longitude", format!("{:.5}", lo));
        }
    }
    out
}

/// XML-unescape a small XMP text fragment (`&amp;`, `&lt;`, numeric
/// character references, ...), used for the XMP place fields below.
fn xml_unescape(s: &str) -> String {
    if !s.contains('&') { return s.to_string(); }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let Some(semi) = tail.find(';') else { out.push('&'); rest = tail; continue };
        let entity = &tail[..semi];
        let decoded: Option<String> = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" => Some("'".to_string()),
            _ => {
                let num = entity.strip_prefix("#x").and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse::<u32>().ok()));
                num.and_then(char::from_u32).map(|c| c.to_string())
            }
        };
        match decoded {
            Some(d) => { out.push_str(&d); rest = &tail[semi + 1..]; }
            None => { out.push('&'); rest = tail; }
        }
    }
    out.push_str(rest);
    out
}

/// One XMP place value for a property suffix such as `:City`: handles
/// the attribute form (`photoshop:City="Toronto"`, either quote kind)
/// and the element form (`<photoshop:City>Toronto</photoshop:City>`,
/// including a start tag carrying attributes). The delimiter right
/// after the suffix means `:Country` never matches `:CountryCode`,
/// and closing tags (which yield empty text) are skipped over.
fn xmp_place_value(text: &str, suffix: &str) -> Option<String> {
    for form in 0..3 {
        let needle = match form {
            0 => format!("{}=\"", suffix),
            1 => format!("{}='", suffix),
            _ => format!("{}>", suffix),
        };
        let mut from = 0usize;
        while let Some(at) = text[from..].find(&needle) {
            let start = from + at + needle.len();
            let end = match form {
                0 => text[start..].find('"'),
                1 => text[start..].find('\''),
                _ => text[start..].find('<'),
            };
            if let Some(rel) = end {
                let v = xml_unescape(text[start..start + rel].trim());
                if !v.is_empty() { return Some(v); }
            }
            from = from + at + needle.len();
        }
        // Element form with attributes: <ns:City rdf:...="...">value<
        if form == 2 {
            let needle = format!("{} ", suffix);
            let mut from = 0usize;
            while let Some(at) = text[from..].find(&needle) {
                let after = from + at + needle.len();
                if let Some(gt) = text[after..].find('>') {
                    let start = after + gt + 1;
                    if let Some(rel) = text[start..].find('<') {
                        let v = xml_unescape(text[start..start + rel].trim());
                        if !v.is_empty() { return Some(v); }
                    }
                }
                from = after;
            }
        }
    }
    None
}

/// Place names carried in a photo's own XMP/IPTC metadata — the
/// person's rule for the cache's city/province/country columns:
/// filled from the file's EXIF/IPTC/XMP metadata only, never worked
/// out from the GPS coordinates (no online reverse-geocoding).
/// Matches any namespace (`photoshop:City`, `Iptc4xmpExt:City`, ...)
/// and stores them under the same `iptc:*` keys the Photoshop APP13
/// IPTC reader uses, so the cache entry builder sees one set of keys.
fn parse_xmp_places(text: &str, out: &mut HashMap<String, String>) {
    let first = |suffixes: &[&str]| suffixes.iter().find_map(|s| xmp_place_value(text, s));
    if let Some(v) = first(&[":City"]) {
        out.entry("iptc:city".to_string()).or_insert(v);
    }
    if let Some(v) = first(&[":ProvinceState", ":State"]) {
        out.entry("iptc:state/province".to_string()).or_insert(v);
    }
    if let Some(v) = first(&[":Country"]) {
        out.entry("iptc:country".to_string()).or_insert(v);
    }
    if let Some(v) = first(&[":CountryCode"]) {
        out.entry("iptc:country code".to_string()).or_insert(v);
    }
}

/// IPTC (IPTC-NAA record 2) from a JPEG's Photoshop APP13 segment:
/// resource id 0x0404 holds the IPTC datasets (Creator, Headline,
/// Keywords, Description, City, …). Keys are "iptc:property"
/// lower-cased, matching the IPTC groups in the Choose Properties tree.
fn read_iptc_map(path: &Path) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    // XMP place fields, collected separately so a real IPTC dataset
    // (Photoshop APP13) always wins over the XMP copy of the same
    // place name; the two are merged at the end of this function.
    let mut xmp_places: HashMap<String, String> = HashMap::new();
    let mut buf = vec![0u8; 1048576];
    let n = fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    buf.truncate(n);
    if buf.len() >= 8 && &buf[..8] == b"\x89PNG\r\n\x1a\n" {
        // PNG: an uncompressed XMP packet (iTXt "XML:com.adobe.xmp")
        // sits in the clear near the start of the file, so the same
        // place-name scan applies. (A zlib-compressed iTXt packet
        // cannot be read without an inflate codec — none is linked.)
        parse_xmp_places(&String::from_utf8_lossy(&buf), &mut xmp_places);
        for (k, v) in xmp_places { out.entry(k).or_insert(v); }
        return out;
    }
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 { return out; }
    let mut i = 2usize;
    while i + 4 <= buf.len() {
        if buf[i] != 0xFF { break; }
        let marker = buf[i + 1];
        if marker == 0xDA || marker == 0xD9 { break; }
        let seglen = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
        if seglen < 2 || i + 2 + seglen > buf.len() + 2 { break; }
        let seg_end = (i + 2 + seglen).min(buf.len());
        if marker == 0xE1 && i + 4 + 29 <= seg_end && &buf[i + 4..i + 33] == b"http://ns.adobe.com/xap/1.0/\0" {
            // XMP packet: same APP1 segment walk, place fields only.
            let xmp = String::from_utf8_lossy(&buf[i + 33..seg_end]);
            parse_xmp_places(&xmp, &mut xmp_places);
        }
        if marker == 0xEE && i + 4 + 14 <= seg_end && &buf[i + 4..i + 18] == b"Photoshop\0\0" {
            let data = &buf[i + 18..seg_end];
            let mut p = 0usize;
            while p + 4 + 2 + 4 <= data.len() {
                if &data[p..p + 4] != b"8BIM" && &data[p..p + 4] != b"PHUT" { break; }
                p += 4;
                if p + 2 > data.len() { break; }
                let rid = u16::from_be_bytes([data[p], data[p + 1]]); p += 2;
                if p >= data.len() { break; }
                let name_len = data[p] as usize;
                p += 1 + name_len;
                if (1 + name_len) % 2 == 1 { p += 1; }
                if p + 4 > data.len() { break; }
                let size = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as usize; p += 4;
                let block_end = (p + size).min(data.len());
                if rid == 0x0404 {
                    parse_iptc_nna(&data[p..block_end], &mut out);
                }
                p = block_end + (size % 2);
            }
            // No break: an XMP APP1 segment may follow the APP13.
        }
        i += 2 + seglen;
    }
    for (k, v) in xmp_places { out.entry(k).or_insert(v); }
    out
}
fn parse_iptc_nna(data: &[u8], out: &mut HashMap<String, String>) {
    let mut i = 0usize;
    while i + 5 <= data.len() {
        if data[i] != 0x1C {
            match data[i..].iter().position(|&b| b == 0x1C) { Some(at) => i += at, None => break }
            continue;
        }
        let record = data[i + 1];
        let dataset = data[i + 2];
        let len = u16::from_be_bytes([data[i + 3], data[i + 4]]) as usize;
        let start = i + 5;
        let end = (start + len).min(data.len());
        if record == 2 {
            let raw = &data[start..end];
            let text = String::from_utf8_lossy(raw).trim().trim_matches('\0').trim().to_string();
            let prop: Option<&str> = match dataset {
                5 => Some("Title"),
                15 => Some("Category"),
                20 => Some("Supplemental Categories"),
                25 => Some("Keywords"),
                40 => Some("Special Instructions"),
                55 => Some("Date Created"),
                80 => Some("Creator"),
                85 => Some("Job Title"),
                90 => Some("City"),
                92 => Some("Location"),
                95 => Some("State/Province"),
                100 => Some("Country"),
                101 => Some("Country Code"),
                105 => Some("Headline"),
                110 => Some("Credit"),
                115 => Some("Source"),
                116 => Some("Copyright Notice"),
                120 => Some("Description"),
                122 => Some("Description Writer"),
                _ => None,
            };
            if let Some(prop) = prop {
                if !text.is_empty() {
                    // Keywords (and repeated datasets) join with ", ".
                    let key = format!("IPTC:{}", prop).to_lowercase();
                    match out.get_mut(&key) {
                        Some(existing) => { existing.push_str(", "); existing.push_str(&text); }
                        None => { out.insert(key, text); }
                    }
                }
            }
        }
        i = end.max(i + 5);
    }
}

/// How long the progress box stays on screen at 100% after an
/// operation finishes, so even a one-small-photo rotate is seen to
/// come up, run, and then dismiss itself (the person's ask).
const OP_HOLD_MS: u128 = 900;

/// Checkpoints of one file's conversion, as fractions of that FILE
/// (the second, current-file bar). The steps between them are real
/// work on the convert worker — opening/decoding the photo, writing
/// the new format, then the finishing touches (metadata, date,
/// removing the original) — so a file moves through these values
/// instead of jumping straight from 0% to 100% (the person's ask:
/// "converting 3 files shows 0% 33% 66% 100%.. maybe a second
/// sub-progress.. for the current image being converted? .. more
/// granular updates than 0%, then 100%").
///
/// The weights follow where the TIME goes on a large picture, which
/// the old values (10/35/45/85/95) did not: decoding a full-size
/// JPG takes a few hundred milliseconds, while the Best PNG encode
/// that follows it takes seconds — the encode is most of the job.
/// So OPENED now sits at 12% (not 35%) and WRITING starts the long
/// stretch at 18%, leaving the whole writing span up to WRITTEN
/// (88%) to the encode itself. That span is mostly REAL progress
/// now: a PNG conversion reports the encoder's actual scanlines
/// ("Writing PNG — line X of N", see `save_png_best_progress`)
/// and a JPG conversion reports the JPEG encoder's completed
/// 8-line block rows ("Writing JPG — line X of N", see
/// `save_jpeg_progress`), both mapped across it. Formats whose
/// encoders report nothing (`image` crate encoders take the whole
/// picture in one call — no % or line callback) still move through
/// WRITING → WRITTEN on the checkpoints alone, with the bar
/// creeping slowly between them (see `creep_toward`).
const FILE_STAGE_OPENING: f32 = 0.04;
const FILE_STAGE_OPENED: f32 = 0.12;
const FILE_STAGE_WRITING: f32 = 0.18;
const FILE_STAGE_WRITTEN: f32 = 0.88;
const FILE_STAGE_FINISHING: f32 = 0.95;
const FILE_STAGE_POINTS: [f32; 5] = [FILE_STAGE_OPENING, FILE_STAGE_OPENED, FILE_STAGE_WRITING, FILE_STAGE_WRITTEN, FILE_STAGE_FINISHING];

/// How far a stalled-at-a-checkpoint bar creeps towards the next
/// checkpoint after `elapsed` with no new report: an easing curve
/// that starts SLOWLY and settles, never reaching the next
/// checkpoint (the real report replaces it when the step lands).
/// At 0s it is exactly `start`; it is monotonic and bounded by
/// `target`; a backwards or huge interval stays inside [start,
/// target]. Pure, so it is unit-testable without clocks.
///
/// The pace matters on a seconds-long encode with no reports of
/// its own (a WebP, say): the old curve (0.9s time constant, 92%
/// of the gap) covered ~62% of the gap within the first second
/// and then sat parked at ~92% of it while the encode ground on —
/// the bar looked nearly done, then stuck. This one (3s time
/// constant, capped at 80% of the gap) covers only ~23% of the
/// gap in the first second and ~65% by five seconds, still
/// visibly moving throughout, and leaves a clear final step when
/// the real WRITTEN report lands. PNG and JPG writes mostly
/// bypass the creep entirely: their per-line reports re-stamp
/// the checkpoint every percent of lines.
fn creep_toward(start: f32, target: f32, elapsed: Duration) -> f32 {
    let start = start.clamp(0.0, 1.0);
    let target = target.clamp(start, 1.0);
    if target <= start { return start; }
    let secs = elapsed.as_secs_f32();
    if !(secs > 0.0) { return start; }
    let eased = 1.0 - (-secs / 3.0).exp();
    start + (target - start) * (eased * 0.80).min(0.80)
}

/// State of the self-dismissing progress box shown for every long
/// operation (rotate, flip, resize, convert, duplicate, delete,
/// copy/move to folder, paste, batch rename). Two bars:
/// `done`/`total` count whole files for the batch bar (rename
/// counts its two phases), and `file_frac`/`file_stage` track the
/// current file for the second bar (see FILE_STAGE_*). `current`
/// is the file being worked on, and once `finished` the box holds
/// at 100% for `OP_HOLD_MS` and then disappears on its own.
struct OpProgress {
    title: String,
    current: String,
    done: usize,
    total: usize,
    finished: bool,
    finished_at: Option<Instant>,
    final_msg: String,
    /// Fraction of the CURRENT file done (0..=1), at the last
    /// checkpoint the job reported.
    file_frac: f32,
    /// What the job is doing to the current file ("Writing JPG",
    /// "Opening photo", …); empty when no step is running.
    file_stage: String,
    /// When the last checkpoint arrived, for the gentle creep
    /// during a long step. Only the background convert worker
    /// sets this (its reports arrive between paints); UI-thread
    /// jobs leave it `None` so their bar stays exactly at the
    /// checkpoint instead of creeping while paused at a clash.
    file_stage_at: Option<Instant>,
}
impl OpProgress {
    fn new(title: String, current: String, total: usize) -> Self {
        Self { title, current, done: 0, total: total.max(1), finished: false, finished_at: None, final_msg: String::new(), file_frac: 0.0, file_stage: String::new(), file_stage_at: None }
    }
    /// Record a current-file checkpoint from the background
    /// convert worker: stamp it `now` so the displayed bar can
    /// creep gently while the next step (usually the write) runs.
    fn set_file_progress_live(&mut self, frac: f32, stage: &str, now: Instant) {
        let frac = frac.clamp(0.0, 1.0);
        // Never step backwards within one file: the creep may have
        // carried the displayed bar a hair past this fresh report
        // (e.g. the next percent-of-rows report after a slow
        // creep), and the bar must not tick back when it lands.
        // A report of exactly 0 is a new file starting, which does
        // reset the bar.
        self.file_frac = if frac == 0.0 { 0.0 } else { frac.max(self.display_file_fraction(now)) };
        self.file_stage = stage.to_string();
        self.file_stage_at = Some(now);
    }
    /// Record a current-file checkpoint from a UI-thread job
    /// step: exact, no creep (see `file_stage_at`).
    fn set_file_progress(&mut self, frac: f32, stage: &str) {
        self.file_frac = frac.clamp(0.0, 1.0);
        self.file_stage = stage.to_string();
        self.file_stage_at = None;
    }
    /// The current file's fraction to DISPLAY at `now`: the last
    /// checkpoint, creeping gently towards the next one only
    /// while a live (worker) step is still running.
    fn display_file_fraction(&self, now: Instant) -> f32 {
        if self.finished { return 1.0; }
        let base = self.file_frac.clamp(0.0, 1.0);
        let Some(at) = self.file_stage_at else { return base };
        let next = FILE_STAGE_POINTS.iter().copied().find(|&p| p > base + 0.001).unwrap_or(1.0);
        creep_toward(base, next, now.saturating_duration_since(at))
    }
    fn file_percent_at(&self, now: Instant) -> String {
        format!("{}%", (self.display_file_fraction(now) * 100.0).round() as i32)
    }
    /// Batch fraction at `now`: whole files done plus the part of
    /// the current file already done, so converting 3 files reads
    /// as a smooth climb (…17%, 33%+, 50%…) instead of only
    /// landing on 0/33/66/100 between files. The "X of Y file(s)"
    /// line next to it still gives the exact file count.
    fn overall_fraction_at(&self, now: Instant) -> f32 {
        if self.finished { return 1.0; }
        let done = (self.done as f32).min(self.total.max(1) as f32);
        ((done + self.display_file_fraction(now)) / self.total.max(1) as f32).clamp(0.0, 1.0)
    }
    fn fraction(&self) -> f32 { self.overall_fraction_at(Instant::now()) }
    fn percent_text(&self) -> String { format!("{}%", (self.fraction() * 100.0).round() as i32) }
    fn percent_at(&self, now: Instant) -> String { format!("{}%", (self.overall_fraction_at(now) * 100.0).round() as i32) }
}

/// Size for the op-progress box: the last measured size when it
/// is a sane small-dialog size, else the estimate for this
/// state. The finished estimate grows a little per wrapped
/// line of the result message but is capped, so no measurement
/// or message can make the Copy/Move/etc box tall again
/// (picture-66 measured 787px at a 1280x1000 window).
fn op_progress_box_size(last_w: f32, last_h: f32, last_finished: bool, finished: bool, final_msg: &str) -> (f32, f32) {
    // Two bars now (batch + current file), about 40px taller than
    // the old one-bar box; still a small centred dialog.
    let est_h = if finished {
        let lines = ((final_msg.chars().count() as f32 / 48.0).ceil()).max(1.0);
        (158.0 + 15.0 + lines * 17.0).min(230.0)
    } else { 158.0 };
    let box_w = if (320.0..=440.0).contains(&last_w) { last_w } else { 368.0 };
    let box_h = if last_finished == finished && (80.0..=260.0).contains(&last_h) { last_h } else { est_h };
    (box_w, box_h)
}
fn op_file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string())
}

/// Messages from the background convert worker (see
/// `convert_worker_main`). Conversions used to run inside
/// `step_op_job` on the UI thread: encoding one large photo blocked
/// the whole window for its full 1-2 seconds, so the progress box
/// built in the launching frame was never actually seen below 0% —
/// the person saw the image finish converting before the progress
/// dialog showed anything ("Probably convert happens on UI
/// thread?"). The worker below does the decode+encode off the UI
/// thread and reports back here; the UI thread only paints.
enum ConvertEvent {
    /// `done` files are dealt with (made or skipped); the worker is
    /// now on `current`, part-way through it: `file_frac` is the
    /// current file's fraction at its last step checkpoint and
    /// `stage` names that step ("Opening photo", "Writing PNG", …),
    /// so the second progress bar moves inside one file instead of
    /// the batch bar only jumping between files.
    Progress { done: usize, current: String, file_frac: f32, stage: String },
    Finished { made: Vec<PathBuf>, removed: Vec<(PathBuf, PathBuf)>, skipped: usize },
}

/// Outcome of converting one planned file on the worker thread.
enum ConvertOne {
    /// Written to this destination; the pair is (source, destination)
    /// when the original was removed as asked.
    Made(PathBuf, Option<(PathBuf, PathBuf)>),
    Skipped,
}

/// Convert one file exactly as the old UI-thread job step did:
/// honour the clash choice, decode the DISPLAYED photo (EXIF baked
/// in — a JPEG→PNG conversion has nowhere to carry an orientation
/// tag, so raw pixels would come out sideways), encode, then the
/// preserve-metadata / preserve-date / remove-original follow-ups.
/// `report(frac, stage)` is called at each real step boundary
/// (see FILE_STAGE_*) so the progress box's current-file bar moves
/// through the file in small steps while this runs on the worker.
/// Inside the encode, a PNG write reports its real scanline
/// progress and a JPG write its completed 8-line block rows,
/// across the WRITING → WRITTEN span ("Writing PNG — line X of
/// N", "Writing JPG — line X of N"); every other format's encode
/// is one whole-picture encoder call with no progress of its own,
/// during which the box creeps slowly from WRITING towards
/// WRITTEN.
fn convert_one_file(src: &Path, planned: &Path, settings: &ConvertSettings, overwrite: u8, report: &dyn Fn(f32, &str)) -> ConvertOne {
    report(0.01, "Checking destination");
    let mut dst = planned.to_path_buf();
    if dst.exists() && dst != src {
        if overwrite == 2 { report(FILE_STAGE_FINISHING, "Skipping existing file"); return ConvertOne::Skipped; }
        if overwrite == 3 { dst = unique_dest(&dst); }
    }
    if dst == src && overwrite == 2 { report(FILE_STAGE_FINISHING, "Skipping existing file"); return ConvertOne::Skipped; }
    let orig_mtime = fs::metadata(src).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let segs = if settings.preserve_metadata { segments_with_orientation_reset(&jpeg_app_segments(src)) } else { Vec::new() };
    report(FILE_STAGE_OPENING, "Opening photo");
    let Ok(img) = thumbnails::open_image_displayed(src) else { report(FILE_STAGE_FINISHING, "Skipping unreadable photo"); return ConvertOne::Skipped };
    report(FILE_STAGE_OPENED, "Photo opened");
    let fmt = convert_format(settings.format_idx);
    report(FILE_STAGE_WRITING, &format!("Writing {}", fmt.code));
    // Real mid-encode progress: the PNG writer feeds its
    // scanlines one at a time (`save_png_best_progress`) and the
    // JPG encoder works through 8×8 block rows
    // (`save_jpeg_progress`), both mapped across the whole
    // WRITING → WRITTEN span so the bar spends the encode moving
    // steadily instead of sitting at one checkpoint. Other
    // formats never call this.
    let code = fmt.code;
    let on_row = |done_lines: u32, total_lines: u32| {
        let enc = if total_lines > 0 { done_lines as f32 / total_lines as f32 } else { 0.0 };
        report(
            FILE_STAGE_WRITING + enc * (FILE_STAGE_WRITTEN - FILE_STAGE_WRITING),
            &format!("Writing {code} — line {done_lines} of {total_lines}"),
        );
    };
    if !save_converted_image_progress(&img, &dst, settings, &on_row) { report(FILE_STAGE_FINISHING, &format!("Could not write {}", fmt.code)); return ConvertOne::Skipped; }
    report(FILE_STAGE_WRITTEN, "Written");
    if settings.preserve_metadata { insert_jpeg_segments(&dst, &segs); }
    if settings.preserve_modified { preserve_mtime(&dst, orig_mtime); }
    let removed_pair = if settings.remove_originals && dst != src && fs::remove_file(src).is_ok() {
        Some((src.to_path_buf(), dst.clone()))
    } else { None };
    // The description sidecar follows the converted photo to its
    // new name/folder (or stays put when the stem is unchanged).
    if removed_pair.is_some() {
        descriptions::move_companions(src, &dst);
    } else {
        descriptions::copy_companions(src, &dst);
    }
    report(FILE_STAGE_FINISHING, "Finishing");
    ConvertOne::Made(dst, removed_pair)
}

/// The convert worker thread: wait until the UI has painted its
/// first frame with the progress box up (the start signal is sent
/// at the end of that frame — see `step_op_job_after_paint`), then
/// convert the plan file by file, reporting progress after the
/// gate and once per file. A dropped start channel (window gone)
/// stops it before any file is touched.
fn convert_worker_main(plan: Vec<(PathBuf, PathBuf)>, settings: ConvertSettings, overwrite: u8, start_rx: mpsc::Receiver<()>, tx: mpsc::Sender<ConvertEvent>) {
    if start_rx.recv().is_err() { return; }
    let mut made: Vec<PathBuf> = Vec::new();
    let mut removed: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut skipped = 0usize;
    for (i, (src, planned)) in plan.iter().enumerate() {
        let current = op_file_name(src);
        let _ = tx.send(ConvertEvent::Progress { done: i, current: current.clone(), file_frac: 0.0, stage: "Opening photo".to_string() });
        let tx_step = tx.clone();
        let current_step = current.clone();
        let report = move |frac: f32, stage: &str| {
            let _ = tx_step.send(ConvertEvent::Progress { done: i, current: current_step.clone(), file_frac: frac, stage: stage.to_string() });
        };
        match convert_one_file(src, planned, &settings, overwrite, &report) {
            ConvertOne::Made(dst, removed_pair) => {
                made.push(dst);
                if let Some(pair) = removed_pair { removed.push(pair); }
            }
            ConvertOne::Skipped => { skipped += 1; }
        }
    }
    let _ = tx.send(ConvertEvent::Finished { made, removed, skipped });
}

/// What the person chose for one name clash (a file/folder with the
/// same name already in the destination): overwrite it, or leave
/// theirs and skip this item.
#[derive(Clone, Copy, PartialEq, Debug)]
enum ConflictChoice { Replace, Skip }

/// Where one copied/moved item will land: `Auto` = the usual
/// naming (plain name, made unique with _1… if needed,
/// Explorer's "- Copy" beside its own original), `Force(p)` =
/// destination `p` even though it exists (the person chose
/// Replace, or Rename-to), `Skip` = leave this item out. A
/// clash answer is written into the running job's plan for its
/// file as the job reaches it.
#[derive(Clone, PartialEq, Debug)]
enum PlannedDest { Auto, Force(PathBuf), Skip }

/// The kind of file transfer paused on a name-clash answer, so
/// the same prompt can serve a Paste, a Copy To Folder, or a
/// Move To Folder job as the progress reaches each clash.
#[derive(Clone, PartialEq, Debug)]
enum FileTransfer {
    Paste { cut: bool, label: String },
    CopyTo,
    MoveTo,
}
impl FileTransfer {
    fn is_move(&self) -> bool {
        match self {
            FileTransfer::Paste { cut, .. } => *cut,
            FileTransfer::MoveTo => true,
            FileTransfer::CopyTo => false,
        }
    }
    fn title(&self) -> String {
        match self {
            FileTransfer::Paste { label, .. } => label.clone(),
            FileTransfer::CopyTo => "Copy to folder".to_string(),
            FileTransfer::MoveTo => "Move to folder".to_string(),
        }
    }
}

/// How the Confirm File Replace dialog previews the two files
/// (the wrench menu in the person's second picture):
/// No Images / Show Thumbnails / Show Full Images.
#[derive(Clone, Copy, PartialEq, Debug)]
enum ConflictPreviewMode { NoImages, Thumbnails, FullImages }

/// One side's facts as the Confirm File Replace pane shows them:
/// the folder path heading, then "N bytes, date  time", the
/// dimension/format line and the file name (pictures 64/65).
#[derive(Clone, Debug, Default, PartialEq)]
struct ConflictFileInfo {
    folder: String,
    name: String,
    bytes: u64,
    modified: u64,
    width: u32,
    height: u32,
    /// Lower-case format label as shown ("jpeg" for a .jpg file).
    format: String,
    is_dir: bool,
    exists: bool,
}
impl ConflictFileInfo {
    /// The "2,659,176 bytes, 12/3/2026 9:52:55 PM" line.
    fn line1(&self) -> String {
        if self.is_dir {
            "Folder".to_string()
        } else if self.exists {
            format!("{} bytes, {}", fmt_commas(self.bytes), fmt_conflict_date(self.modified))
        } else {
            "—".to_string()
        }
    }
    /// The "1848x4000x24b jpeg" line. A folder and a non-image file
    /// have no picture dimensions, so this line is blank and the pane
    /// shows only the bytes/date line and the name (the person's
    /// ResizeError.stg picture) — it does not fall back to naming the
    /// file's format.
    fn line2(&self) -> String {
        if self.is_dir || self.width == 0 || self.height == 0 {
            String::new()
        } else {
            let bpp = if matches!(self.format.as_str(), "png" | "webp") { 32 } else { 24 };
            format!("{}x{}x{}b {}", self.width, self.height, bpp, self.format)
        }
    }
}

/// Whether the two panes describe the same kind of file with the
/// same size and dimensions.
fn conflict_properties_identical(dst: &ConflictFileInfo, src: &ConflictFileInfo) -> bool {
    dst.exists && src.exists && dst.is_dir == src.is_dir && dst.bytes == src.bytes
        && dst.width == src.width && dst.height == src.height && dst.format == src.format
}

/// Whether a pane describes an actual picture (both sides of a
/// clash carry the same name, so they are pictures together or
/// not at all).
fn conflict_is_image(info: &ConflictFileInfo) -> bool {
    !info.is_dir && info.width > 0 && info.height > 0
}

/// The sentence line in the middle of the dialog, built the way
/// the person's pictures word it:
/// - identical pictures: "The destination and source image
///   properties are identical."
/// - identical other files: "The destination and source file
///   properties are the same." (ResizeError.stg picture)
/// - differing files: one sentence per difference, in the
///   pictured order — size, then date, then picture dimensions,
///   then the metadata line: "Source file is larger.
///   Destination file is newer. The source image has larger
///   dimensions. The metadata tag 3 is different."
/// The metadata sentence accompanies a picture-size/format
/// difference in that picture; exactly which tag ACDSee counts
/// as "tag 3" is not provable from outside, so it is kept with
/// the dimension/format difference it was pictured with. A
/// folder clash (no size/dimension lines to compare) falls back
/// to the plain "different" sentence.
fn conflict_difference_message(dst: &ConflictFileInfo, src: &ConflictFileInfo) -> String {
    let both_images = conflict_is_image(dst) && conflict_is_image(src);
    if conflict_properties_identical(dst, src) {
        return if both_images {
            "The destination and source image properties are identical.".to_string()
        } else {
            "The destination and source file properties are the same.".to_string()
        };
    }
    let mut parts: Vec<String> = Vec::new();
    if !dst.is_dir && !src.is_dir {
        if src.bytes > dst.bytes {
            parts.push("Source file is larger.".to_string());
        } else if dst.bytes > src.bytes {
            parts.push("Destination file is larger.".to_string());
        }
        if dst.modified > 0 && src.modified > 0 && dst.modified != src.modified {
            if dst.modified > src.modified {
                parts.push("Destination file is newer.".to_string());
            } else {
                parts.push("Source file is newer.".to_string());
            }
        }
    }
    if both_images {
        let dims_differ = dst.width != src.width || dst.height != src.height;
        if dims_differ {
            if src.width >= dst.width && src.height >= dst.height {
                parts.push("The source image has larger dimensions.".to_string());
            } else if dst.width >= src.width && dst.height >= src.height {
                parts.push("The destination image has larger dimensions.".to_string());
            } else {
                parts.push("The image dimensions are different.".to_string());
            }
        }
        if dims_differ || dst.format != src.format {
            parts.push("The metadata tag 3 is different.".to_string());
        }
    }
    if parts.is_empty() {
        if both_images {
            "The destination and source image properties are different.".to_string()
        } else {
            "The destination and source file properties are different.".to_string()
        }
    } else {
        parts.join(" ")
    }
}

/// Thousands separators, as in "2,659,176 bytes".
fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

/// Date/time as the original pane shows it, with no leading
/// zeroes: "12/3/2026 9:52:55 PM".
fn fmt_conflict_date(ts: u64) -> String {
    match chrono::DateTime::from_timestamp(ts as i64, 0) {
        Some(dt) => dt.with_timezone(&chrono::Local).format("%-m/%-d/%Y %-I:%M:%S %p").to_string(),
        None => "—".to_string(),
    }
}

/// Facts about one file/folder for a conflict pane, read once
/// when the question is shown (not every frame).
fn conflict_file_info(path: &Path) -> ConflictFileInfo {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let folder = path.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let Some(md) = fs::metadata(path).ok() else {
        return ConflictFileInfo { folder, name, exists: false, ..Default::default() };
    };
    let is_dir = md.is_dir();
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let format = match ext.as_str() {
        "jpg" => "jpeg".to_string(),
        "tif" => "tiff".to_string(),
        _ => ext.clone(),
    };
    let (width, height) = if is_dir {
        (0, 0)
    } else {
        let mut dims = image::io::Reader::open(path).ok()
            .and_then(|r| r.into_dimensions().ok())
            .unwrap_or((0, 0));
        if dims == (0, 0) {
            if let Ok(img) = thumbnails::open_image(path) { dims = (img.width(), img.height()); }
        }
        // Displayed dimensions (EXIF orientation 5-8 swap w/h),
        // as the photo tiles/Properties already report them.
        if (5..=8).contains(&thumbnails::exif_orientation(path).unwrap_or(1)) {
            (dims.1, dims.0)
        } else { dims }
    };
    ConflictFileInfo {
        folder,
        name,
        bytes: if is_dir { 0 } else { md.len() },
        modified: secs_of(md.modified()),
        width,
        height,
        format: if is_dir { String::new() } else { format },
        is_dir,
        exists: true,
    }
}

/// The dialog's suggested new name for the incoming file, as in
/// the person's pictures ("20261203_215108.jpg" →
/// "20261203_215109.jpg"; "ResizeError.stg" →
/// "ResizeError_2.stg"): the number at the end of the stem is
/// stepped up by one (keeping its width); a name with no
/// trailing number gains "_2".
fn conflict_rename_suggestion(name: &str) -> String {
    let (stem, ext) = if name.contains('.') && !name.starts_with('.') {
        match name.rfind('.') {
            Some(d) => (&name[..d], &name[d + 1..]),
            None => (name, ""),
        }
    } else { (name, "") };
    let digits_at = stem.char_indices().rev().take_while(|(_, c)| c.is_ascii_digit()).last().map(|(i, _)| i);
    let new_stem = match digits_at {
        Some(start) => {
            let (head, tail) = stem.split_at(start);
            match tail.parse::<u64>() {
                Ok(n) => format!("{}{:0width$}", head, n + 1, width = tail.len()),
                Err(_) => format!("{tail}1"),
            }
        }
        None => format!("{}_2", stem),
    };
    if ext.is_empty() { new_stem } else { format!("{}.{}", new_stem, ext) }
}

/// Shorten a long folder path for a pane heading by trimming
/// whole middle folders, so the one-line heading stays one
/// line without cutting a folder name in half.
fn shorten_path_middle(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars { return s.to_string(); }
    let chars: Vec<char> = s.chars().collect();
    let head_chars = max_chars / 2;
    let tail_chars = max_chars - head_chars - 1;
    // Head: up to the last path separator within the head
    // budget (the separator itself is dropped).
    let head_end = chars[..head_chars.min(chars.len())].iter().rposition(|c| *c == '\\' || *c == '/')
        .filter(|&i| i > 0)
        .unwrap_or(head_chars.min(chars.len()));
    // Tail: from the first separator at or after the tail
    // budget's start (the separator itself is dropped).
    let tail_start_min = chars.len().saturating_sub(tail_chars);
    let tail_start = chars[tail_start_min..].iter().position(|c| *c == '\\' || *c == '/')
        .map(|o| tail_start_min + o + 1)
        .unwrap_or(tail_start_min);
    let first: String = chars[..head_end].iter().collect();
    let last: String = chars[tail_start.min(chars.len())..].iter().collect();
    if first.is_empty() || last.is_empty() {
        let head = max_chars / 2;
        let tail = max_chars - head - 1;
        let f: String = s.chars().take(head).collect();
        let l: String = s.chars().skip(s.chars().count().saturating_sub(tail)).collect();
        return format!("{}…{}", f, l);
    }
    format!("{}…{}", first, last)
}

/// A paste/copy/move paused MID-PROGRESS — the job has already
/// copied/moved every file before this one — because the file it
/// reached next would land on a plain destination name that
/// already exists there. The Confirm File Replace dialog shows
/// once for this clash; answering it (Replace / Skip / Rename)
/// lets the same job resume from `current_index`, and the next
/// clash the job reaches pauses it again with a fresh dialog.
/// "Apply to all" is remembered on the app
/// (`paste_conflict_policy`) and answers those later clashes
/// without showing the dialog again.
///
/// `transfer`/`targets`/`dest_folder` are the paused job's own
/// lists, kept here so the dialog can show the two files (and so
/// a hand-staged question with no running job — the screenshot
/// demos — still renders).
///
/// The remaining fields are the Confirm File Replace dialog's
/// own state (picture-64/65): which preview size it shows, the
/// preview zoom/pan, whether the two panes scroll in unison,
/// the Rename-to text, and the two panes' facts. `info` is
/// refreshed by `init_view` whenever a new clash is shown.
#[derive(Clone, Debug)]
struct PasteConflictPending {
    transfer: FileTransfer,
    targets: Vec<PathBuf>,
    dest_folder: PathBuf,
    current_index: usize,
    apply_all: bool,
    preview_mode: ConflictPreviewMode,
    scroll_unison: bool,
    options_open: bool,
    zoom: f32,
    pan_dest: Vec2,
    pan_src: Vec2,
    rename_text: String,
    replace_focused: bool,
    info: Option<(ConflictFileInfo, ConflictFileInfo)>,
}
impl PasteConflictPending {
    /// The (target index, source path, plain destination) the
    /// dialog is asking about now.
    fn current(&self) -> Option<(usize, PathBuf, PathBuf)> {
        let src = self.targets.get(self.current_index)?.clone();
        let dst = self.dest_folder.join(src.file_name()?);
        Some((self.current_index, src, dst))
    }
    /// The two panes' facts for the clash being shown now
    /// (destination first — the dialog's left/“Replace file:”
    /// pane — then the source, “With file:”). None when every
    /// clash has been answered.
    fn current_infos(&self) -> Option<(ConflictFileInfo, ConflictFileInfo)> {
        let (_, src, dst) = self.current()?;
        // init_view refreshes the cached pair whenever a new
        // clash is shown; the fresh read here is only a fallback
        // for a pending question built without it.
        Some(self.info.clone().unwrap_or_else(|| (conflict_file_info(&dst), conflict_file_info(&src))))
    }
    /// (Re)read the panes' facts and the Rename-to suggestion
    /// for the clash being shown, and reset its preview zoom/pan
    /// and Replace-button focus. The chosen preview size and
    /// Scroll-in-Unison setting carry over to the next clash.
    fn init_view(&mut self) {
        self.options_open = false;
        self.zoom = 1.0;
        self.pan_dest = Vec2::ZERO;
        self.pan_src = Vec2::ZERO;
        self.replace_focused = false;
        if let Some((_, src, dst)) = self.current() {
            let src_info = conflict_file_info(&src);
            let dst_info = conflict_file_info(&dst);
            self.rename_text = conflict_rename_suggestion(&src_info.name);
            self.info = Some((dst_info, src_info));
        } else {
            self.info = None;
            self.rename_text.clear();
        }
    }
}

/// True when copying/moving `src` into `dest_folder` under its
/// plain name would land on a DIFFERENT existing file/folder —
/// the case the original app asks Replace/Skip/Cancel about.
/// Copying a file into its own folder (plain name = the source
/// itself) is not a clash: it gets Explorer's "- Copy" name, and
/// moving a file onto itself is a no-op.
fn is_name_conflict(src: &Path, dest_folder: &Path) -> bool {
    let Some(name) = src.file_name() else { return false };
    let dst = dest_folder.join(name);
    dst != src && dst.exists()
}

/// A long file operation, processed a few files per frame by
/// `step_op_job` so the progress box can repaint between files (and
/// the window stays responsive on a many-file batch) instead of one
/// blocking loop. Each variant carries everything its finish step
/// needs straight from the old synchronous loops.
enum OpJob {
    Rotate { queue: Vec<PathBuf>, targets: Vec<PathBuf>, idx: usize, right: bool },
    Flip { queue: Vec<PathBuf>, targets: Vec<PathBuf>, idx: usize, horizontal: bool },
    Resize { plan: Vec<(PathBuf, PathBuf)>, targets: Vec<PathBuf>, spec: ResizeSpec, opts: ResizeOptions, overwrite: u8, idx: usize, done: Vec<PathBuf>, removed: Vec<PathBuf>, skipped: usize },
    // Convert is deliberately NOT an OpJob: it runs on its own
    // background worker (convert_worker_main) so the progress box
    // paints while a large encode would otherwise freeze the UI
    // thread for its whole duration.
    Duplicate { targets: Vec<PathBuf>, idx: usize, made: Vec<PathBuf> },
    Delete { targets: Vec<PathBuf>, idx: usize, deleted: Vec<(PathBuf, bool)>, landing: Option<Option<usize>> },
    CopyTo { targets: Vec<PathBuf>, dest: PathBuf, idx: usize, n: usize, plan: Vec<PlannedDest>, skipped: usize },
    MoveTo { targets: Vec<PathBuf>, dest: PathBuf, idx: usize, n: usize, moved: Vec<(PathBuf, PathBuf)>, plan: Vec<PlannedDest>, skipped: usize },
    Paste { sources: Vec<PathBuf>, dest_folder: PathBuf, cut: bool, idx: usize, n: usize, label: String, plan: Vec<PlannedDest>, skipped: usize },
    Rename { uniq: Vec<PathBuf>, plan: Vec<Option<PathBuf>>, temps: Vec<Option<PathBuf>>, finals: Vec<PathBuf>, phase: u8, idx: usize, renamed: usize, skipped: usize, from_wizard: bool },
}
impl OpJob {
    fn is_done(&self) -> bool {
        match self {
            OpJob::Rotate { queue, idx, .. } => *idx >= queue.len(),
            OpJob::Flip { queue, idx, .. } => *idx >= queue.len(),
            OpJob::Resize { plan, idx, .. } => *idx >= plan.len(),
            OpJob::Duplicate { targets, idx, .. } => *idx >= targets.len(),
            OpJob::Delete { targets, idx, .. } => *idx >= targets.len(),
            OpJob::CopyTo { targets, idx, .. } => *idx >= targets.len(),
            OpJob::MoveTo { targets, idx, .. } => *idx >= targets.len(),
            OpJob::Paste { sources, idx, .. } => *idx >= sources.len(),
            OpJob::Rename { uniq, phase, idx, .. } => *phase == 2 && *idx >= uniq.len(),
        }
    }
    fn step_total(&self) -> usize {
        match self {
            OpJob::Rotate { queue, .. } => queue.len(),
            OpJob::Flip { queue, .. } => queue.len(),
            OpJob::Resize { plan, .. } => plan.len(),
            OpJob::Duplicate { targets, .. } => targets.len(),
            OpJob::Delete { targets, .. } => targets.len(),
            OpJob::CopyTo { targets, .. } => targets.len(),
            OpJob::MoveTo { targets, .. } => targets.len(),
            OpJob::Paste { sources, .. } => sources.len(),
            OpJob::Rename { uniq, .. } => uniq.len() * 2,
        }
    }
    fn step_done(&self) -> usize {
        match self {
            OpJob::Rotate { idx, .. } => *idx,
            OpJob::Flip { idx, .. } => *idx,
            OpJob::Resize { idx, .. } => *idx,
            OpJob::Duplicate { idx, .. } => *idx,
            OpJob::Delete { idx, .. } => *idx,
            OpJob::CopyTo { idx, .. } => *idx,
            OpJob::MoveTo { idx, .. } => *idx,
            OpJob::Paste { idx, .. } => *idx,
            OpJob::Rename { uniq, phase, idx, .. } => if *phase == 2 { uniq.len() + *idx } else { *idx },
        }
    }
    /// Name of the file at the current step (or the last one when
    /// finished), for the progress box's "working on …" line.
    fn current_name(&self) -> String {
        let at = |v: &[PathBuf], idx: usize| -> String {
            if v.is_empty() { String::new() }
            else { op_file_name(&v[idx.min(v.len() - 1)]) }
        };
        match self {
            OpJob::Rotate { queue, idx, .. } => at(queue, *idx),
            OpJob::Flip { queue, idx, .. } => at(queue, *idx),
            OpJob::Resize { plan, idx, .. } => if plan.is_empty() { String::new() } else { op_file_name(&plan[(*idx).min(plan.len() - 1)].0) },
            OpJob::Duplicate { targets, idx, .. } => at(targets, *idx),
            OpJob::Delete { targets, idx, .. } => at(targets, *idx),
            OpJob::CopyTo { targets, idx, .. } => at(targets, *idx),
            OpJob::MoveTo { targets, idx, .. } => at(targets, *idx),
            OpJob::Paste { sources, idx, .. } => at(sources, *idx),
            OpJob::Rename { uniq, idx, .. } => at(uniq, *idx),
        }
    }
    /// If this is a copy/move/paste job whose NEXT file (at its
    /// current index, still unplanned) would land on an existing
    /// plain destination name, the (index, source, destination
    /// folder) it is about to clash on. Checked as the job
    /// reaches each file — not all up front — so the Confirm
    /// File Replace dialog shows once per clash, in progress
    /// order, and a name created by an earlier file of this same
    /// job is a clash too. None for every other job, and for a
    /// next file that is fine (or already answered: Force/Skip).
    fn transfer_conflict_ahead(&self) -> Option<(usize, PathBuf, PathBuf)> {
        let (at, src, dest_folder, planned) = match self {
            OpJob::CopyTo { targets, dest, idx, plan, .. } => (*idx, targets.get(*idx)?, dest, plan.get(*idx)),
            OpJob::MoveTo { targets, dest, idx, plan, .. } => (*idx, targets.get(*idx)?, dest, plan.get(*idx)),
            OpJob::Paste { sources, dest_folder, idx, plan, .. } => (*idx, sources.get(*idx)?, dest_folder, plan.get(*idx)),
            _ => return None,
        };
        if !matches!(planned, None | Some(PlannedDest::Auto)) { return None; }
        if is_name_conflict(src, dest_folder) {
            Some((at, src.clone(), dest_folder.clone()))
        } else {
            None
        }
    }
    /// Mutable access to a transfer job's per-file plan (the
    /// running job the conflict dialog writes its answers into).
    fn transfer_plan_mut(&mut self) -> Option<&mut Vec<PlannedDest>> {
        match self {
            OpJob::CopyTo { plan, .. } => Some(plan),
            OpJob::MoveTo { plan, .. } => Some(plan),
            OpJob::Paste { plan, .. } => Some(plan),
            _ => None,
        }
    }
    /// How many items a transfer job has dealt with so far (for
    /// the cancelled-transfer message in `finish_op_job`'s stead).
    fn transfer_done_count(&self) -> usize {
        match self {
            OpJob::CopyTo { n, .. } | OpJob::MoveTo { n, .. } | OpJob::Paste { n, .. } => *n,
            _ => 0,
        }
    }
}

struct ImageApp {
    folder: PathBuf,
    folders: Vec<PathBuf>,
    folder_previews: HashMap<PathBuf, Vec<PathBuf>>,
    photos: Vec<Photo>,
    selected: Vec<usize>,
    // Folders selected in the file list by a single click (double-click
    // opens instead). When non-empty, file actions (Delete, Move, Copy,
    // Rename...) act on these folders rather than on photos.
    selected_folders: Vec<PathBuf>,
    focused: Option<usize>,
    last_clicked: Option<usize>,
    basket: Vec<PathBuf>,
    // Automation dialog (Tools menu) and the --control channel's
    // live window snapshot (folder / selection / basket), published
    // each frame for the loopback JSON control server to report.
    show_automation: bool,
    // Settings screen (Tools > Settings...) and its saved choices:
    // whether the blurry/subjectless nudges (badges) are shown.
    show_settings: bool,
    settings: AppSettings,
    control_snapshot: Option<Arc<Mutex<automation::Json>>>,
    mode: Mode,
    sort_by: SortKind,
    sort_desc: bool,
    group_by: String,
    filter: String,
    ext_filter: String,
    cell_w: f32,
    status_msg: String,
    // view mode
    view_zoom: Option<f32>,
    view_zoom_mode: ZoomMode,
    // Zoom Lock (Ctrl+Num /): keep the same percentage on the next photo
    // instead of re-fitting. Pan Lock (L): keep the same pan offset on
    // the next photo instead of re-centring. (Confirmed by the person:
    // "Zoom Lock keeps same % on next photo. Pan Lock keeps same offset.")
    zoom_lock: bool,
    pan_lock: bool,
    // Absolute display zoom of the last painted View frame (used as the
    // Num +/- base and the Zoom Lock carry-over percentage).
    view_effective_zoom: f32,
    view_wheel_acc: f32,
    view_pan: Vec2,
    // Last absolute display scale shown in View, copied into the bottom
    // status bar (the bottom bar is drawn before the centre panel each
    // frame, so it reads the previous frame's value). 0 = not in View yet.
    view_scale_pct: i32,
    view_load_times: HashMap<PathBuf, f64>,
    // Press-and-hold at actual pixels (1:1): while the mouse button is
    // held (past a short delay, so a click/double-click still works as a
    // click), the photo is shown at 100% anchored on the cursor and drags
    // pan it; releasing restores `view_hold_saved` exactly.
    view_press_since: Option<Instant>,
    view_hold_saved: Option<(Option<f32>, Vec2, ZoomMode)>,
    view_hold_pan: Vec2,
    slideshow: bool,
    slideshow_last: Instant,
    view_cache: HashMap<PathBuf, TextureHandle>,
    // map / timeline — real OpenStreetMap slippy tiles: integer tile
    // zoom, the lat/lon shown at the map centre (None = fit the folder's
    // GPS points the first time the map is shown), tile textures keyed
    // by (zoom, x, y) and a channel background tile downloads report on.
    map_tile_zoom: i32,
    map_center_ll: Option<(f64, f64)>,
    map_pan: Vec2,
    map_tiles: HashMap<(i32, i64, i64), TextureHandle>,
    tile_in_flight: HashSet<(i32, i64, i64)>,
    tile_failed: HashSet<(i32, i64, i64)>,
    tile_tx: std::sync::mpsc::Sender<((i32, i64, i64), Result<Vec<u8>, String>)>,
    tile_rx: std::sync::mpsc::Receiver<((i32, i64, i64), Result<Vec<u8>, String>)>,
    map_needed_tiles: HashSet<(i32, i64, i64)>,
    map_wheel_acc: f32,
    tl_play: bool,
    tl_index: usize,
    tl_last: Instant,
    // dialogs
    show_resize: bool,
    show_convert: bool,
    show_bulk_rename: bool,
    show_rename: bool,
    show_props: bool,
    show_delete: bool,
    show_zoom_to: bool,
    zoom_to_text: String,
    zoom_to_focus: bool,
    rename_text: String,
    rename_confirm_requested: bool,
    rename_needs_focus: bool,
    bulk_pattern: String,
    // Batch Rename wizard (attachments picture-27..29): the three-tab
    // state, the targets captured when the wizard was opened (so the
    // preview and the rename always act on the same single/many
    // selected files, or on the basket when opened from there), and
    // the Enter-to-start / extension-warning one-shot flags.
    rn_tab: RenameTab,
    rn_settings: RenameSettings,
    rn_targets: Vec<PathBuf>,
    rn_auto_close: bool,
    rn_save_defaults: bool,
    rn_warn_ext: bool,
    rn_ext_confirmed: bool,
    rn_start_requested: bool,
    rn_prev_settings: RenameSettings,
    rn_help_open: bool,
    /// Screenshot staging only (--batch-rename-case): keep the File
    /// name case dropdown open so it can be photographed/checkered.
    rn_case_force_open: bool,
    /// Cached EXIF/IPTC reads for the wizard's targets, recomputed only
    /// when the target list changes (reading every file each frame
    /// would make the Preview stutter).
    rn_info_cache: Vec<RenameTargetInfo>,
    rn_info_cache_for: Vec<PathBuf>,
    /// Whether `rn_info_cache` has had its on-disk header enrichment
    /// (EXIF/IPTC/dimensions for targets that are not cached photos).
    /// The wizard first paints with cheap in-memory infos and enriches
    /// on the next frame, so opening it never waits on disk reads —
    /// let alone full photo decodes — before the dialog appears.
    rn_info_enriched: bool,
    /// Memoised Preview conflict flags, keyed by the exact target list
    /// + new names + resolve setting they were computed for. Without
    /// this, every frame stat'ed (`exists()`) every destination name.
    rn_conflict_targets: Vec<PathBuf>,
    rn_conflict_names: Vec<String>,
    rn_conflicts: Vec<bool>,
    rn_conflicts_resolve: bool,
    /// Character index of the Template cursor last frame, so Insert
    /// Metadata lands "at the cursor position" as labelled.
    rn_template_cursor: Option<usize>,
    /// Choose Properties dialog (dark tree, pictures 31-40) and the
    /// properties ticked in it ("Group|Property" keys).
    show_choose_props: bool,
    chosen_props: HashSet<String>,
    props_expanded: HashSet<String>,
    /// Batch Resize Images Options box (picture-30) + JPEG options.
    resize_options: ResizeOptions,
    resize_options_before: ResizeOptions,
    show_resize_options: bool,
    show_jpeg_options: bool,
    jpeg_quality_before: u32,
    /// Snapshot taken when a resize format-options box opens, so
    /// its Cancel restores the resize format choices.
    resize_format_before: ResizeOptions,
    show_resize_png_options: bool,
    show_resize_format_generic: bool,
    /// The pictured resize choices (percent / pixels / print) and
    /// the files captured when Resize was opened — one viewed
    /// photo for a single resize, the multi-selection for a batch.
    resize_spec: ResizeSpec,
    resize_targets: Vec<PathBuf>,
    resize_help_open: bool,
    resize_done_msg: String,
    /// Set when Overwrite=Ask meets an existing destination: the
    /// (targets, spec) waiting for the Yes/No overwrite question.
    resize_pending: Option<(Vec<PathBuf>, ResizeSpec, usize)>,
    /// Convert File Format dialog (attachments 43-47): the settings
    /// shown in it, the files it will act on (captured when opened,
    /// from the selection or from the basket), the JPEG/PNG Options
    /// sub-dialogs with their Cancel snapshot, the result line kept
    /// visible after a run, and the Overwrite=Ask question waiting.
    convert: ConvertSettings,
    convert_before: ConvertSettings,
    convert_targets: Vec<PathBuf>,
    show_convert_jpeg: bool,
    show_convert_png: bool,
    show_convert_generic: bool,
    convert_help_open: bool,
    convert_done_msg: String,
    convert_pending: Option<(Vec<PathBuf>, ConvertSettings, usize)>,
    /// A paste/copy/move paused mid-progress at a name clash
    /// (see PasteConflictPending): the running job in `op_job`
    /// has already done every file before the clashing one and
    /// is not stepped while this is Some, so the Confirm File
    /// Replace dialog shows once per clash as the files
    /// move/copy.
    paste_conflict: Option<PasteConflictPending>,
    /// The answer chosen with "Apply to all" ticked, remembered
    /// for the rest of the current transfer: later clashes the
    /// job reaches are answered with it instead of showing the
    /// dialog again. Cleared when a transfer starts, finishes
    /// or is cancelled.
    paste_conflict_policy: Option<ConflictChoice>,
    /// The Confirm File Replace dialog's preview-size choice and
    /// Scroll-in-Unison setting, carried from one clash's dialog
    /// to the next (each clash gets a fresh dialog, but the
    /// person's menu choices stick).
    conflict_preview_mode: ConflictPreviewMode,
    conflict_scroll_unison: bool,
    basket_open: bool,
    walkthrough_open: bool,
    walkthrough_step: usize,
    fullscreen: bool,
    // clipboard (files) — the internal copy/cut list. Ctrl+C/Ctrl+X
    // also write the same paths to the Windows file clipboard
    // (CF_HDROP) so Explorer and this app can paste each other's
    // files, and Ctrl+V reads that clipboard first when it holds
    // files (see write_clipboard_files / paste_into below).
    clip_paths: Vec<PathBuf>,
    clip_cut: bool,
    /// Last frame's "Ctrl+letter is down" state for C, V, X (in
    /// that order) — the Windows polling backstop in handle_keys.
    /// egui-winit turns a real Ctrl+C/X/V press into an
    /// Event::Copy/Cut/Paste and delivers no Key event at all
    /// (and for paste, no event whatsoever when the clipboard
    /// holds files but no text), so the key presses are also
    /// polled directly; the edge (down now, up last frame) is
    /// what counts as one press.
    clip_key_prev: [bool; 3],
    // Drag-and-drop state (Explorer-style): the paths being dragged
    // with the primary button, every folder a drop could land on
    // this frame (folder tiles, tree rows, breadcrumb chips, the
    // gallery's blank area) as (rect, folder), a right-button drag
    // in progress (paths, press point), and the Copy here / Move
    // here / Cancel choice menu opened by releasing a right-drag.
    dragging_paths: Option<Vec<PathBuf>>,
    drop_targets: Vec<(egui::Rect, PathBuf)>,
    right_drag: Option<(Vec<PathBuf>, egui::Pos2)>,
    drop_menu: Option<(Vec<PathBuf>, PathBuf, egui::Pos2)>,
    drop_menu_rect: Option<egui::Rect>,
    /// Screenshot staging only (--blank-menu): draw the blank-space
    /// menu open so it can be photographed.
    blank_menu_demo: bool,
    /// Screenshot staging only (--drag-copy-demo / --drag-move-demo):
    /// Some(true) stages a Ctrl-drag that would copy, Some(false) a
    /// plain drag that would move, photographed over a folder tile so
    /// the Copy/Move cursor and its [+] badge can be checked. The OS
    /// cursor itself never appears in a screenshot, so the badge is
    /// painted at the staged pointer (see draw_drag_ghost).
    drag_demo_copy: Option<bool>,
    // history
    back_stack: Vec<PathBuf>,
    fwd_stack: Vec<PathBuf>,
    // screenshot
    screenshot_path: Option<PathBuf>,
    frames: u32,
    screenshot_requested: bool,
    // Background folder loading (see run_folder_load): messages from
    // the loader thread, the generation they belong to, and what to
    // select once the listing lands (a reload after an edit, the
    // photo a typed/file path asked for, or where the big View lands
    // after a delete). `folder_load_counter` is shared with the
    // worker so it can abandon a superseded load.
    folder_load_tx: mpsc::Sender<FolderLoadMsg>,
    folder_load_rx: mpsc::Receiver<FolderLoadMsg>,
    folder_load_gen: u64,
    folder_load_counter: Arc<AtomicU64>,
    folder_loading: bool,
    folder_load_total: usize,
    folder_load_done: usize,
    pending_select_paths: Option<Vec<PathBuf>>,
    pending_focus_path: Option<PathBuf>,
    pending_delete_landing: Option<Option<usize>>,
    // A folder opening requested from inside the thumbnail grid
    // (double-clicking a folder tile, or its "Open Folder" menu).
    // Opening it at once clears/replaces `photos` while the rest of
    // that grid row is still being drawn with old indices — the
    // silent-shutdown crash on double-clicking a folder such as
    // "Office Parking". The request is held here and applied by
    // `apply_pending_navigation` once the grid frame is finished.
    pending_navigation: Option<PathBuf>,
    thumbnails: thumbnails::Thumbnails,
    // On-screen thumbnail boxes in points (the largest regular-tile
    // picture box, including the left Preview pane, and one folder-tile
    // slot), measured in `gallery` each frame. Refined/folder
    // thumbnails are made at this size in physical pixels and averaged
    // down on the CPU — see thumbnails.rs — so the sharp version never
    // gets worse than the quick one when the GPU shrinks it.
    display_box_pts: (f32, f32),
    folder_box_pts: (f32, f32),
    visible_thumbnails: Vec<PathBuf>,
    // Pictures shown only inside folder tiles (4 per folder, each under
    // a quarter of a regular tile). These are tracked separately from
    // `visible_thumbnails`: they get a small final preview and are
    // never queued for the hi-res refined pass (see thumbnails.rs).
    visible_folder_thumbnails: Vec<PathBuf>,
    // folder tree (left pane): which nodes are expanded, and which
    // folder the tree was last synced to (so a manual collapse of an
    // ancestor of the current folder is not undone on the next frame)
    tree_expanded: HashSet<PathBuf>,
    tree_synced_for: Option<PathBuf>,
    tree_children_cache: HashMap<(PathBuf, bool), Vec<PathBuf>>,
    // Breadcrumb address bar (Windows 11 Explorer style, attachments
    // picture-22..26): `crumb_open` is the segment whose › dropdown is
    // showing its subfolders (or the drives, for This PC);
    // `crumb_panel_rect`/`crumb_anchor_rect` are last frame's panel and
    // chevron rects, for positioning and click-away closing. When
    // `path_editing` is on (clicked the empty space right of the last
    // chip), the chips are replaced by an editable whole-path text
    // field holding `path_edit_text`.
    crumb_open: Option<PathBuf>,
    crumb_panel_rect: Option<egui::Rect>,
    crumb_anchor_rect: Option<egui::Rect>,
    path_editing: bool,
    path_edit_text: String,
    path_edit_select_all: bool,
    path_edit_lost_pending: bool,
    // ---- photo cache database (cache_db.rs) ----
    photo_cache: Option<Arc<Mutex<cache_db::PhotoCache>>>,
    cache_error: Option<String>,
    show_cache_maintenance: bool,
    cache_maint_msg: String,
    cache_tree_expanded: HashSet<PathBuf>,
    cache_confirm_branch: Option<PathBuf>,
    cache_confirm_all: bool,
    // Long-operation jobs + their progress box (see OpJob/OpProgress):
    // a running job advances a few files per frame in update();
    // `rename_finals` is where a finished batch rename leaves the new
    // paths for the wizard/tests.
    op_job: Option<OpJob>,
    op_progress: Option<OpProgress>,
    /// Background convert worker (see convert_worker_main): its
    /// events, the start gate released after the first painted
    /// frame, its thread handle, and the (targets, settings) its
    /// finish step needs. While `convert_rx` is Some a conversion
    /// is running off the UI thread and other jobs wait.
    convert_rx: Option<mpsc::Receiver<ConvertEvent>>,
    convert_start_tx: Option<mpsc::Sender<()>>,
    convert_handle: Option<std::thread::JoinHandle<()>>,
    convert_running: Option<(Vec<PathBuf>, ConvertSettings)>,
    /// True from the moment a job starts until the UI has been
    /// painted once with its progress box up (and any menu that
    /// launched it dismissed). `step_op_job_after_paint` refuses to
    /// touch a file while this is set, so the menu is gone and the
    /// box is centred on screen BEFORE the first file is processed —
    /// previously the first file was decoded at the top of the next
    /// frame, freezing the still-painted menu and the not-yet-settled
    /// popup until the second file began.
    op_job_fresh: bool,
    /// Last measured height of the progress box (and whether it was
    /// measured in the finished state), so the box can be centred
    /// from its first frame instead of an egui Window's stored-rect
    /// guess, which left it off-centre.
    op_progress_last_w: f32,
    op_progress_last_h: f32,
    op_progress_last_finished: bool,
    rename_finals: Vec<PathBuf>,
    // ---- face recognition (faces.rs) ----
    face_store: Option<Arc<Mutex<faces::FaceStore>>>,
    face_ui: faces::FaceUiState,
}

/// Whole APP1 (EXIF), APP2 (ICC) and APP13 (Photoshop/IPTC) JPEG
/// segments of a file, marker bytes included — copied back into a
/// resized JPEG when "Preserve metadata" is ticked in the Options box.
fn jpeg_app_segments(path: &Path) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1048576];
    let n = fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    buf.truncate(n);
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 { return out; }
    let mut i = 2usize;
    while i + 4 <= buf.len() {
        if buf[i] != 0xFF { break; }
        let marker = buf[i + 1];
        if marker == 0xDA || marker == 0xD9 { break; }
        let seglen = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
        if seglen < 2 { break; }
        let end = (i + 2 + seglen).min(buf.len());
        if matches!(marker, 0xE1 | 0xE2 | 0xEE) && end > i {
            out.push(buf[i..end].to_vec());
        }
        i += 2 + seglen;
    }
    out
}
fn insert_jpeg_segments(dst: &Path, segs: &[Vec<u8>]) {
    if segs.is_empty() { return; }
    let Ok(mut bytes) = fs::read(dst) else { return };
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 { return; }
    let mut rebuilt: Vec<u8> = Vec::with_capacity(bytes.len() + segs.iter().map(|s| s.len()).sum::<usize>());
    rebuilt.extend_from_slice(&bytes[0..2]);
    for s in segs {
        if !bytes.windows(s.len()).any(|w| w == s.as_slice()) { rebuilt.extend_from_slice(s); }
    }
    rebuilt.extend_from_slice(&bytes[2..]);
    bytes = rebuilt;
    let _ = fs::write(dst, bytes);
}
/// Copy of `segs` with the EXIF orientation tag (0x0112 in IFD0)
/// reset to 1. Resize/Convert now decode the DISPLAYED pixels (EXIF
/// baked in, see `thumbnails::open_image_displayed`), so a preserved
/// EXIF segment carrying the old orientation (say 6) would turn the
/// saved file a second time. Resetting the tag keeps the rest of the
/// preserved metadata (camera, GPS, IPTC) while the pixels stand as
/// saved. Segments without an EXIF APP1, or without the tag, pass
/// through unchanged.
fn segments_with_orientation_reset(segs: &[Vec<u8>]) -> Vec<Vec<u8>> {
    segs.iter().map(|seg| {
        let mut seg = seg.clone();
        // APP1 segment: FF E1, length, "Exif\0\0", then the TIFF block.
        if seg.len() < 20 || seg[0] != 0xFF || seg[1] != 0xE1 || &seg[4..10] != b"Exif\0\0" { return seg; }
        let base = 10usize;
        let le = match &seg[base..base + 2] { b"II" => true, b"MM" => false, _ => return seg };
        let u16v = |s: &[u8], o: usize| -> Option<u16> {
            let b = s.get(o..o + 2)?;
            Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
        };
        let u32v = |s: &[u8], o: usize| -> Option<u32> {
            let b = s.get(o..o + 4)?;
            Some(if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
        };
        let Some(ifd0) = u32v(&seg, base + 4).map(|v| v as usize) else { return seg };
        let Some(count) = u16v(&seg, base + ifd0).map(|v| v as usize) else { return seg };
        for k in 0..count {
            let e = base + ifd0 + 2 + k * 12;
            if u16v(&seg, e) != Some(0x0112) { continue; }
            // SHORT, count 1: the value sits in the entry's first two
            // value bytes (in the TIFF byte order).
            let v = if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() };
            if e + 8 + 2 <= seg.len() { seg[e + 8..e + 10].copy_from_slice(&v); }
            break;
        }
        seg
    }).collect()
}
fn save_dynamic_image(img: &image::DynamicImage, dst: &Path, jpeg_quality: u32) -> bool {
    let ext = dst.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    if ext == "png" {
        // Best compression, not the image crate's Fast default —
        // see save_png_best (11.4 MB vs 8.6 MB on the same photo).
        return save_png_best(img, dst);
    }
    if ext == "jpg" || ext == "jpeg" {
        // Same encoder and quality as always; the progress-reporting
        // view changes nothing about the bytes written.
        return save_jpeg_progress(img, dst, jpeg_quality, &|_, _| {});
    }
    img.save(dst).is_ok()
}
/// Best-effort "preserve last-modified date" (std cannot set mtimes):
/// on Windows, PowerShell sets LastWriteTime from the original time.
fn preserve_mtime(path: &Path, secs: u64) {
    if secs == 0 { return; }
    #[cfg(target_os = "windows")]
    {
        let when = chrono::DateTime::from_timestamp(secs as i64, 0)
            .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        if when.is_empty() { return; }
        let p = path.display().to_string().replace('\'', "''");
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-Command"])
            .arg(format!("(Get-Item -LiteralPath '{}').LastWriteTime = [DateTime]::Parse('{}')", p, when))
            .status();
    }
    #[cfg(not(target_os = "windows"))]
    { let _ = (path, secs); }
}

impl ImageApp {
    fn new(folder: Option<PathBuf>, initial_file: Option<PathBuf>, screenshot_path: Option<PathBuf>, initial_mode: Option<Mode>) -> Self {
        Self::new_inner(folder, initial_file, screenshot_path, initial_mode, None)
    }

    /// `new` with an explicit cache database file (tests use a
    /// throwaway database so they never touch the real one).
    fn new_with_cache_path(folder: Option<PathBuf>, initial_file: Option<PathBuf>, screenshot_path: Option<PathBuf>, initial_mode: Option<Mode>, cache_db_path: PathBuf) -> Self {
        Self::new_inner(folder, initial_file, screenshot_path, initial_mode, Some(cache_db_path))
    }

    /// Publish the window's live state (folder, mode, selection,
    /// basket) for the `--control` loopback JSON channel. A no-op
    /// unless --control was given, so normal launching is untouched.
    fn publish_control_snapshot(&mut self) {
        let Some(slot) = &self.control_snapshot else { return; };
        let mode_name = match self.mode {
            Mode::Manage => "Manage", Mode::View => "View",
            Mode::Map => "Map", Mode::Timeline => "Timeline", Mode::People => "People",
        };
        let sort_name = match self.sort_by {
            SortKind::Name => "Name", SortKind::Size => "Size", SortKind::Type => "Type",
            SortKind::DateTaken => "DateTaken", SortKind::Modified => "Modified",
            SortKind::Dimensions => "Dimensions",
        };
        let selected: Vec<String> = self.selected.iter()
            .filter_map(|&i| self.photos.get(i))
            .map(|p| p.path.display().to_string()).collect();
        let basket: Vec<String> = self.basket.iter().map(|p| p.display().to_string()).collect();
        let focused = self.focused.and_then(|i| self.photos.get(i))
            .map(|p| p.path.display().to_string());
        let snapshot = automation::jobj(vec![
            ("folder", automation::jstr(self.folder.display().to_string())),
            ("mode", automation::jstr(mode_name)),
            ("sort", automation::jstr(sort_name)),
            ("photo_count", automation::jnum(self.photos.len() as f64)),
            ("selected", automation::Json::Arr(selected.iter().map(|s| automation::jstr(s.clone())).collect())),
            ("selected_count", automation::jnum(selected.len() as f64)),
            ("focused", focused.map(automation::jstr).unwrap_or(automation::Json::Null)),
            ("basket", automation::Json::Arr(basket.iter().map(|s| automation::jstr(s.clone())).collect())),
            ("basket_count", automation::jnum(basket.len() as f64)),
        ]);
        if let Ok(mut guard) = slot.lock() {
            if *guard != snapshot { *guard = snapshot; }
        }
    }

    fn new_inner(folder: Option<PathBuf>, initial_file: Option<PathBuf>, screenshot_path: Option<PathBuf>, initial_mode: Option<Mode>, cache_db_path: Option<PathBuf>) -> Self {
        let screenshot = screenshot_path.is_some();
        let folder = match folder {
            Some(f) => f,
            None => {
                if screenshot { sample_folder() }
                else { dirs::picture_dir().unwrap_or_else(|| env::current_dir().unwrap_or_default()) }
            }
        };
        let (tile_tx, tile_rx) = std::sync::mpsc::channel();
        let (folder_load_tx, folder_load_rx) = mpsc::channel::<FolderLoadMsg>();
        // The photo cache database (SQLite). A failure here only
        // costs speed: the app keeps working uncached.
        let opened = match &cache_db_path {
            Some(p) => cache_db::PhotoCache::open_at(p.clone()),
            None => cache_db::PhotoCache::open_default(),
        };
        let (photo_cache, cache_error): (Option<Arc<Mutex<cache_db::PhotoCache>>>, Option<String>) = match opened {
            Ok(c) => (Some(Arc::new(Mutex::new(c))), None),
            Err(e) => (None, Some(e)),
        };
        // The face database lives beside the photo cache (same
        // app-data folder, `faces.db`); tests point it at their
        // throwaway cache folder so they never touch the real one.
        let face_db_path = match &cache_db_path {
            Some(p) => p.with_file_name("faces.db"),
            None => faces::FaceStore::default_path(),
        };
        let face_store = faces::FaceStore::open_at(face_db_path.clone()).ok().map(|s| Arc::new(Mutex::new(s)));
        let face_ui = faces::FaceUiState::new(face_db_path.clone());
        let mut app = Self {
            folder: folder.clone(), folders: Vec::new(), folder_previews: HashMap::new(),
            photos: Vec::new(), selected: Vec::new(), selected_folders: Vec::new(), focused: None, last_clicked: None,
            basket: Vec::new(), show_automation: false,
        show_settings: false, settings: load_app_settings(),
        control_snapshot: None,
            mode: if initial_file.is_some() { Mode::View } else { initial_mode.unwrap_or(Mode::Manage) },
            sort_by: SortKind::Name, sort_desc: false, group_by: "None".to_string(),
            filter: String::new(), ext_filter: String::new(), cell_w: 215.0,
            status_msg: String::new(), view_zoom: None, view_zoom_mode: ZoomMode::FitImage,
            zoom_lock: false, pan_lock: false, view_effective_zoom: 0.0, view_wheel_acc: 0.0,
            view_pan: Vec2::ZERO,
            view_scale_pct: 0, view_load_times: HashMap::new(),
            view_press_since: None, view_hold_saved: None, view_hold_pan: Vec2::ZERO,
            slideshow: false, slideshow_last: Instant::now(), view_cache: HashMap::new(),
            map_tile_zoom: 15, map_center_ll: None, map_pan: Vec2::ZERO,
            map_tiles: HashMap::new(), tile_in_flight: HashSet::new(), tile_failed: HashSet::new(),
            tile_tx, tile_rx, map_needed_tiles: HashSet::new(), map_wheel_acc: 0.0,
            tl_play: false, tl_index: 0, tl_last: Instant::now(),
            show_resize: false, show_convert: false, show_bulk_rename: false, show_rename: false,
            show_props: false, show_delete: false,
            show_zoom_to: false, zoom_to_text: "100".to_string(), zoom_to_focus: false,
            rename_text: String::new(), rename_confirm_requested: false, rename_needs_focus: true,
            bulk_pattern: "Photo_{n:03}".to_string(),
            rn_tab: RenameTab::Template, rn_settings: RenameSettings::default(),
            rn_targets: Vec::new(), rn_auto_close: true, rn_save_defaults: true,
            rn_warn_ext: true, rn_ext_confirmed: false, rn_start_requested: false,
            rn_prev_settings: RenameSettings::default(), rn_help_open: false, rn_case_force_open: false,
            rn_info_cache: Vec::new(), rn_info_cache_for: Vec::new(), rn_info_enriched: false,
            rn_conflict_targets: Vec::new(), rn_conflict_names: Vec::new(), rn_conflicts: Vec::new(), rn_conflicts_resolve: false,
            rn_template_cursor: None,
            show_choose_props: false, chosen_props: HashSet::new(),
            props_expanded: ["EXIF".to_string(), "EXIF|Camera Info".to_string(), "EXIF|GPS".to_string(), "EXIF|Image".to_string(), "File Properties".to_string(), "Image Attributes".to_string(), "IPTC".to_string(), "IPTC|Contact".to_string(), "IPTC|Content".to_string()].into_iter().collect(),
            resize_options: load_resize_options(),
            resize_options_before: ResizeOptions::default(),
            show_resize_options: false, show_jpeg_options: false, jpeg_quality_before: 85,
            resize_format_before: ResizeOptions::default(),
            show_resize_png_options: false, show_resize_format_generic: false,
            resize_spec: ResizeSpec::default(), resize_targets: Vec::new(),
            resize_help_open: false, resize_done_msg: String::new(), resize_pending: None,
            convert: load_convert_settings(), convert_before: ConvertSettings::default(),
            convert_targets: Vec::new(), show_convert_jpeg: false, show_convert_png: false,
            show_convert_generic: false, convert_help_open: false, convert_done_msg: String::new(),
            convert_pending: None, paste_conflict: None, paste_conflict_policy: None,
            conflict_preview_mode: ConflictPreviewMode::Thumbnails, conflict_scroll_unison: true,
            basket_open: true, walkthrough_open: false,
            walkthrough_step: 0, fullscreen: false, clip_paths: Vec::new(), clip_cut: false, clip_key_prev: [false; 3],
            dragging_paths: None, drop_targets: Vec::new(), right_drag: None,
            drop_menu: None, drop_menu_rect: None, blank_menu_demo: false, drag_demo_copy: None,
            back_stack: Vec::new(), fwd_stack: Vec::new(),
            screenshot_path, frames: 0, screenshot_requested: false,
            folder_load_tx, folder_load_rx, folder_load_gen: 0,
            folder_load_counter: Arc::new(AtomicU64::new(0)),
            folder_loading: false, folder_load_total: 0, folder_load_done: 0,
            pending_select_paths: None, pending_focus_path: None, pending_delete_landing: None,
            pending_navigation: None,
            thumbnails: thumbnails::Thumbnails::new(), display_box_pts: (236.0, 134.0), folder_box_pts: (96.0, 64.0), visible_thumbnails: Vec::new(), visible_folder_thumbnails: Vec::new(),
            tree_expanded: HashSet::new(), tree_synced_for: None,
            tree_children_cache: HashMap::new(),
            crumb_open: None, crumb_panel_rect: None, crumb_anchor_rect: None,
            path_editing: false, path_edit_text: String::new(),
            path_edit_select_all: false, path_edit_lost_pending: false,
            photo_cache, cache_error,
            show_cache_maintenance: false, cache_maint_msg: String::new(),
            cache_tree_expanded: HashSet::new(), cache_confirm_branch: None, cache_confirm_all: false,
            op_job: None, op_progress: None,
            convert_rx: None, convert_start_tx: None, convert_handle: None, convert_running: None,
            op_job_fresh: false,
            op_progress_last_w: 368.0, op_progress_last_h: 118.0, op_progress_last_finished: false,
            rename_finals: Vec::new(),
            face_store, face_ui,
        };
        // Share the cache with the thumbnail workers (see
        // `install_thumbnail_cache`).
        app.install_thumbnail_cache();
        app.face_refresh();
        app.load_folder();
        if let Some(f) = &initial_file {
            if app.folder_loading {
                // Interactive start on a single file: the listing is
                // still on its way — select the photo when it lands.
                app.pending_focus_path = Some(f.clone());
            } else if let Some(i) = app.photos.iter().position(|p| &p.path == f) {
                app.selected = vec![i]; app.focused = Some(i); app.last_clicked = Some(i);
            }
        }
        if screenshot && initial_file.is_none() {
            if !app.photos.is_empty() {
                let first = 0usize;
                app.selected = vec![first];
                app.focused = Some(first); app.last_clicked = Some(first);
                let mut b: Vec<PathBuf> = Vec::new();
                if app.photos.len() > 3 { b.push(app.photos[3].path.clone()); }
                b.push(app.photos[first].path.clone());
                app.basket = b;
            }
        }
        app
    }

    /// Open `self.folder`: start the background load and return at
    /// once, so the window never freezes on a folder switch (the
    /// person's "switching folder takes seconds… UI is locked").
    /// The listing lands via `poll_folder_load` over the next
    /// frames, with photo details filling in behind it.
    ///
    /// Screenshot runs and unit tests drain the load synchronously
    /// instead: a staged screenshot needs the finished folder in
    /// hand before the first frame, and tests assert on the loaded
    /// folder/cache immediately. Interactive use never drains.
    fn load_folder(&mut self) {
        self.start_folder_load();
        if self.screenshot_path.is_some() || cfg!(test) {
            self.drain_folder_load();
        }
    }

    fn start_folder_load(&mut self) {
        // Opening any folder closes the breadcrumb dropdown and the
        // editable path box — they belong to the bar, not the folder.
        self.crumb_open = None;
        self.crumb_panel_rect = None;
        self.path_editing = false;
        self.path_edit_lost_pending = false;
        self.thumbnails.reset();
        self.tree_children_cache.clear();
        self.view_cache.clear();
        self.visible_thumbnails.clear();
        self.visible_folder_thumbnails.clear();
        // A new folder gets a freshly fitted map centre/zoom next time
        // the map is shown; downloaded tiles stay cached.
        self.map_center_ll = None;
        self.map_pan = Vec2::ZERO;
        self.photos.clear(); self.folders.clear(); self.folder_previews.clear();
        self.selected.clear(); self.selected_folders.clear(); self.focused = None; self.last_clicked = None;
        // Selections a caller wants restored after this load are set
        // *after* load_folder returns (see reload_keep_selection /
        // confirm_delete); anything pending from a previous folder
        // belongs to that folder and is dropped here.
        self.pending_select_paths = None;
        self.pending_focus_path = None;
        self.pending_delete_landing = None;
        self.pending_navigation = None;
        self.folder_load_total = 0;
        self.folder_load_done = 0;
        self.folder_loading = true;
        let generation = self.folder_load_counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.folder_load_gen = generation;
        let tx = self.folder_load_tx.clone();
        let counter = self.folder_load_counter.clone();
        let cache = self.photo_cache.clone();
        let folder = self.folder.clone();
        let spawned = std::thread::Builder::new()
            .name("folder-load".into())
            .spawn(move || run_folder_load(folder, generation, counter, cache, tx));
        if spawned.is_err() {
            // No worker: report an empty, finished load rather than
            // spinning forever in the Loading state.
            self.folder_loading = false;
            self.set_status("Could not start the background folder loader".to_string());
        }
    }

    /// Apply the background loader's messages received so far.
    /// Returns true when anything was processed. Called every frame
    /// from `update`, and by `drain_folder_load` in tests/screenshots.
    fn poll_folder_load(&mut self) -> bool {
        let mut any = false;
        loop {
            match self.folder_load_rx.try_recv() {
                Ok(msg) => {
                    any = true;
                    let gen = match &msg {
                        FolderLoadMsg::Listing { generation, .. }
                        | FolderLoadMsg::Previews { generation, .. }
                        | FolderLoadMsg::Enriched { generation, .. }
                        | FolderLoadMsg::Progress { generation, .. }
                        | FolderLoadMsg::Done { generation } => *generation,
                    };
                    if gen != self.folder_load_gen {
                        continue; // superseded by a newer navigation
                    }
                    match msg {
                        FolderLoadMsg::Listing { folders, previews, photos, .. } => {
                            self.folders = folders;
                            self.folder_previews = previews;
                            self.photos = photos;
                            self.folder_load_total = self.photos.len();
                            self.folder_load_done = 0;
                            self.folders.sort_by(|a, b| {
                                a.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
                                    .cmp(&b.file_name().unwrap_or_default().to_string_lossy().to_lowercase())
                            });
                            self.sort_photos(true);
                            self.apply_pending_after_listing();
                        }
                        FolderLoadMsg::Previews { previews, .. } => {
                            for (f, imgs) in previews {
                                self.folder_previews.insert(f, imgs);
                            }
                        }
                        FolderLoadMsg::Enriched { photo, .. } => {
                            if let Some(i) = self.photos.iter().position(|p| p.path == photo.path) {
                                let old = self.photos[i].clone();
                                let changed = old.width != photo.width
                                    || old.height != photo.height
                                    || old.taken != photo.taken
                                    || old.gps != photo.gps
                                    || old.orientation != photo.orientation
                                    || old.meta != photo.meta;
                                self.photos[i] = photo;
                                // A stamp-fresh cache entry whose content
                                // turned out changed (hash mismatch on the
                                // worker): its displayed thumbnail may be
                                // the old picture — make the workers redo it.
                                if changed && old.width > 0 {
                                    self.thumbnails.invalidate(&old.path);
                                }
                            }
                        }
                        FolderLoadMsg::Progress { done, total, .. } => {
                            self.folder_load_done = done;
                            self.folder_load_total = total;
                        }
                        FolderLoadMsg::Done { .. } => {
                            self.folder_loading = false;
                            self.folder_load_done = self.folder_load_total;
                            // Full details are in now: take the final
                            // sort order (taken/dimensions sorts may
                            // move photos vs the cheap listing).
                            // sort_photos remaps the selection by path.
                            self.sort_photos(true);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.folder_loading = false;
                    break;
                }
            }
        }
        any
    }

    fn drain_folder_load(&mut self) {
        while self.folder_loading {
            if !self.poll_folder_load() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// Selections requested while this folder was loading, applied
    /// the moment its listing lands.
    fn apply_pending_after_listing(&mut self) {
        if let Some(paths) = self.pending_select_paths.take() {
            let sel: Vec<usize> = self
                .photos
                .iter()
                .enumerate()
                .filter(|(_, p)| paths.contains(&p.path))
                .map(|(i, _)| i)
                .collect();
            self.selected = sel.clone();
            self.focused = sel.first().copied();
            self.last_clicked = sel.first().copied();
            self.selected_folders =
                paths.iter().filter(|p| self.folders.contains(p)).cloned().collect();
        }
        if let Some(path) = self.pending_focus_path.take() {
            if let Some(i) = self.photos.iter().position(|p| p.path == path) {
                self.open_in_view(i);
            }
        }
        if let Some(pos_before) = self.pending_delete_landing.take() {
            self.land_after_delete(pos_before);
        }
    }

    /// Land on the photo after a delete (next photo at the same
    /// place in the visible list, or the new last one, or back to
    /// the folder view when none remain) — the synchronous landing
    /// `confirm_delete` has always done, factored out so the
    /// background-load path can do it when the listing lands.
    fn land_after_delete(&mut self, pos_before: Option<usize>) {
        let vis = self.visible_indices();
        match index_after_delete(pos_before, vis.len()) {
            Some(pos) => {
                let idx = vis[pos];
                self.selected = vec![idx];
                self.focused = Some(idx);
                self.last_clicked = Some(idx);
                if self.zoom_lock && self.view_effective_zoom > 0.0 {
                    self.view_zoom_mode = ZoomMode::Custom;
                    self.view_zoom = Some(self.view_effective_zoom);
                } else if self.view_zoom_mode == ZoomMode::Custom {
                    self.view_zoom_mode = ZoomMode::FitImage;
                    self.view_zoom = None;
                }
                if !self.pan_lock { self.view_pan = Vec2::ZERO; }
                self.view_press_since = None;
                self.view_hold_saved = None;
                self.view_hold_pan = Vec2::ZERO;
            }
            None => { self.mode = Mode::Manage; }
        }
    }

    fn sort_photos(&mut self, keep_history: bool) {
        let _ = keep_history;
        let desc = self.sort_desc;
        // Remember which photo each selection index refers to, by path:
        // reordering the list must keep the same photos selected/focused
        // (and the big View on the same photo), only at their new places.
        // Without this, viewing C (index 2 of A,B,C,D) and sorting
        // backward silently left the index pointing at B.
        let before: Vec<PathBuf> = self.photos.iter().map(|p| p.path.clone()).collect();
        self.photos.sort_by(|a, b| {
            let ord = match self.sort_by {
                SortKind::Size => a.size.cmp(&b.size),
                SortKind::Type => a.ext.cmp(&b.ext).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                SortKind::DateTaken => a.taken.cmp(&b.taken),
                SortKind::Modified => a.modified.cmp(&b.modified),
                SortKind::Dimensions => (a.width as u64 * a.height as u64).cmp(&(b.width as u64 * b.height as u64)),
                SortKind::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if desc { ord.reverse() } else { ord }
        });
        if before.len() == self.photos.len() && !before.iter().eq(self.photos.iter().map(|p| &p.path)) {
            let new_index: HashMap<PathBuf, usize> = self.photos.iter().enumerate()
                .map(|(i, p)| (p.path.clone(), i)).collect();
            let remap = |old: usize| -> Option<usize> {
                before.get(old).and_then(|path| new_index.get(path).copied())
            };
            self.selected = self.selected.iter().filter_map(|&i| remap(i)).collect();
            self.focused = self.focused.and_then(remap);
            self.last_clicked = self.last_clicked.and_then(remap);
        }
    }

    /// Ask to open `path` once the current grid frame is finished.
    /// Used by the folder tiles: they run in the middle of drawing
    /// a grid row, and navigating there and then would clear the
    /// photo list under the tiles still to come in that row.
    fn request_navigation(&mut self, path: PathBuf) {
        self.pending_navigation = Some(path);
    }

    /// Apply a deferred folder opening (see `request_navigation`).
    /// Called at the end of `gallery`, after every tile of the
    /// frame has been drawn.
    fn apply_pending_navigation(&mut self) {
        if let Some(p) = self.pending_navigation.take() {
            self.navigate_to(p);
        }
    }

    fn navigate_to(&mut self, path: PathBuf) {
        if path == self.folder { return; }
        self.back_stack.push(self.folder.clone());
        self.fwd_stack.clear();
        self.folder = path;
        self.mode = Mode::Manage;
        self.load_folder();
    }
    fn go_back(&mut self) {
        if let Some(p) = self.back_stack.pop() {
            self.fwd_stack.push(self.folder.clone());
            self.folder = p; self.mode = Mode::Manage; self.load_folder();
        }
    }
    fn go_forward(&mut self) {
        if let Some(p) = self.fwd_stack.pop() {
            self.back_stack.push(self.folder.clone());
            self.folder = p; self.mode = Mode::Manage; self.load_folder();
        }
    }
    fn go_up(&mut self) {
        if is_this_pc(&self.folder) { return; }
        // Up from a drive root ("C:\") goes to This PC, whose children
        // the drives are — a drive root has no parent folder.
        if is_drive_root(&self.folder) { self.navigate_to(this_pc_path()); return; }
        if let Some(p) = self.folder.parent().map(|x| x.to_path_buf()) { self.navigate_to(p); }
    }

    /// Clicking the empty space right of the last breadcrumb chip (the
    /// person: "if you click to the right of the last chip, you get an
    /// editable path text that can be typed, copied, pasted") swaps the
    /// chips for a text field holding the whole path, fully selected
    /// so typing or pasting replaces it — like picture-25.
    fn enter_path_edit(&mut self) {
        self.path_edit_text = if is_this_pc(&self.folder) {
            "This PC".to_string()
        } else {
            self.folder.display().to_string()
        };
        self.path_editing = true;
        self.path_edit_select_all = true;
        self.path_edit_lost_pending = false;
        self.crumb_open = None;
    }

    fn cancel_path_edit(&mut self) {
        self.path_editing = false;
        self.path_edit_lost_pending = false;
        self.set_status("Path edit cancelled".to_string());
    }

    /// Enter (or clicking away) in the path box: open the typed folder;
    /// a typed photo file opens in the big View (registered as the
    /// default viewer, so a file path behaves like opening the file).
    /// A path that does not exist keeps the box open for fixing when
    /// `stay_on_error` (Enter), and simply reverts on click-away.
    fn commit_path_edit(&mut self, stay_on_error: bool) {
        let target = parse_path_text(&self.path_edit_text, &self.folder.clone());
        if target.as_os_str().is_empty() || target.display().to_string().trim().is_empty() {
            self.path_editing = false;
            self.path_edit_lost_pending = false;
            return;
        }
        if is_this_pc(&target) {
            self.navigate_to(target);
            return;
        }
        if target.is_dir() {
            self.navigate_to(target);
            return;
        }
        if target.is_file() && is_image(&target) {
            let parent = target.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| self.folder.clone());
            let file = target.clone();
            self.navigate_to(parent);
            if let Some(i) = self.photos.iter().position(|p| p.path == file) {
                self.open_in_view(i);
            } else if self.folder_loading {
                // The folder is still loading in the background:
                // open the typed photo as soon as its listing lands.
                self.pending_focus_path = Some(file);
                self.mode = Mode::View;
            }
            return;
        }
        self.set_status(format!("No folder at “{}”", target.display()));
        if stay_on_error {
            self.path_editing = true;
            self.path_edit_select_all = true;
        } else {
            self.path_editing = false;
        }
        self.path_edit_lost_pending = false;
    }

    fn visible_indices(&self) -> Vec<usize> {
        self.photos.iter().enumerate().filter(|(_, p)| {
            // Search: file name, the description text (sidecar or
            // embedded), and the quality words — `blurry`,
            // `blurry:8`, `subjectless`, `has-description` (see
            // descriptions::matches_query).
            descriptions::matches_query(&p.name, &p.description, p.blurry, p.subjectless, &self.filter)
                && (self.ext_filter.is_empty() || p.ext == self.ext_filter)
                // Face filter (design 11.6): only photos containing
                // the chosen person, set from the People page.
                && (self.face_ui.filter_paths.is_empty() || self.face_ui.filter_paths.contains(&p.path))
        }).map(|(i, _)| i).collect()
    }
    fn visible_folders(&self) -> Vec<PathBuf> {
        self.folders.iter().filter(|p| {
            self.filter.is_empty() || p.file_name().unwrap_or_default().to_string_lossy().to_lowercase().contains(&self.filter.to_lowercase())
        }).cloned().collect()
    }

    fn current_photo(&self) -> Option<usize> {
        self.focused.or_else(|| self.selected.first().copied()).or_else(|| self.photos.first().map(|_| 0))
    }
    /// Which photo the bottom bar describes. As in the person's
    /// picture-55 (Resize at 720x720, bottom bar showing the
    /// selected image's actual dimensions): an explicitly focused/
    /// selected photo keeps its size segment in the bar even when a
    /// folder is also selected, and the "Selected Folder ..." note
    /// follows as the status message. A selected folder only takes
    /// the bar over when no photo is explicitly selected (the
    /// folder-tile case in the gallery pictures).
    fn status_photo_index(&self) -> Option<usize> {
        if let Some(i) = self.focused.or_else(|| self.selected.first().copied()) {
            if self.photos.get(i).is_some() { return Some(i); }
        }
        // The last photo clicked is remembered even after a folder is
        // clicked (select_folder clears the photo *selection* so file
        // actions act on the folder, but not this memory): picture-55
        // shows that photo's actual dimensions in the bar with the
        // Selected Folder note after them. Without this fallback the
        // bar fell back to the folder segment the moment a folder was
        // clicked, and the resize fix only ever showed in the staged
        // screenshot — "nothing has changed" in the real app.
        if let Some(i) = self.last_clicked {
            if self.photos.get(i).is_some() { return Some(i); }
        }
        if !self.selected_folders.is_empty() && self.mode != Mode::View { return None; }
        self.current_photo().filter(|&i| self.photos.get(i).is_some())
    }
    fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected.iter().filter_map(|i| self.photos.get(*i).map(|p| p.path.clone())).collect()
    }
    fn target_paths(&self) -> Vec<PathBuf> {
        // A folder selected with a single click in the file list takes
        // priority: Delete/Move/Copy/Rename then act on the folder.
        if !self.selected_folders.is_empty() { return self.selected_folders.clone(); }
        let s = self.selected_paths();
        if !s.is_empty() { return s; }
        if let Some(i) = self.focused.or(self.last_clicked) {
            if let Some(p) = self.photos.get(i) { return vec![p.path.clone()]; }
        }
        self.basket.clone()
    }
    // Image-file targets only (for rotate/flip/resize/convert/basket).
    fn image_target_paths(&self) -> Vec<PathBuf> {
        self.target_paths().into_iter().filter(|p| p.is_file()).collect()
    }
    /// The files Batch Rename acts on when opened from the gallery,
    /// the Batch menu, a photo/folder menu or the big View: the
    /// selected folders, else the selected photos (one or many — the
    /// person's "for the single file or multi files selected"), else
    /// the focused photo, else the basket, else the current photo.
    /// Opened from the basket strip, `open_batch_rename_basket` uses
    /// the basket instead.
    fn bulk_rename_targets(&self) -> Vec<PathBuf> {
        if !self.selected_folders.is_empty() { return self.selected_folders.clone(); }
        let sel = self.selected_paths();
        if !sel.is_empty() { return sel; }
        if let Some(i) = self.focused.or(self.last_clicked) {
            if let Some(p) = self.photos.get(i) { return vec![p.path.clone()]; }
        }
        if !self.basket.is_empty() { return self.basket.clone(); }
        self.current_photo().and_then(|i| self.photos.get(i)).map(|p| vec![p.path.clone()]).unwrap_or_default()
    }
    fn rename_target_infos(&self, targets: &[PathBuf]) -> Vec<RenameTargetInfo> {
        self.rename_target_infos_mode(targets, true)
    }
    /// Cheap infos for the wizard's first paint: cached Photo rows
    /// only, no disk reads at all for uncached targets.
    fn rename_target_infos_cheap(&self, targets: &[PathBuf]) -> Vec<RenameTargetInfo> {
        self.rename_target_infos_mode(targets, false)
    }
    fn rename_target_infos_mode(&self, targets: &[PathBuf], enrich_from_disk: bool) -> Vec<RenameTargetInfo> {
        let by_path: HashMap<&PathBuf, &Photo> = self.photos.iter().map(|ph| (&ph.path, ph)).collect();
        targets.iter().map(|p| {
            let mut info = RenameTargetInfo::from_path(p);
            if let Some(ph) = by_path.get(p) {
                info.taken = ph.taken;
                info.width = ph.width;
                info.height = ph.height;
                for (k, v) in &ph.meta { info.meta.entry(k.clone()).or_insert_with(|| v.clone()); }
                if let Some((la, lo)) = ph.gps {
                    info.meta.entry("exif:latitude".to_string()).or_insert_with(|| format!("{:.5}", la));
                    info.meta.entry("exif:longitude".to_string()).or_insert_with(|| format!("{:.5}", lo));
                }
            } else if enrich_from_disk && !info.is_dir {
                // Not a cached photo (e.g. a basket picture from
                // another folder): header-only reads on this later
                // frame — EXIF/IPTC segments and the image header
                // for dimensions. Never a full decode: that is what
                // made the dialog take seconds to appear.
                let exif = read_exif_metadata(p);
                if let Some(t) = exif.taken { info.taken = t; }
                info.meta = exif.meta;
                for (k, v) in read_iptc_map(p) { info.meta.entry(k).or_insert(v); }
                if let Some((w, h)) = image::io::Reader::open(p).ok()
                    .and_then(|r| r.into_dimensions().ok())
                {
                    if (5..=8).contains(&exif.orientation) { info.width = h; info.height = w; }
                    else { info.width = w; info.height = h; }
                }
            }
            info
        }).collect()
    }
    /// The one Rename entry point (F2 and every Rename menu item):
    /// more than one target opens the Batch Rename wizard, exactly
    /// one opens the single-file rename — the person's rule: "If
    /// more than 1 file is selected, use Batch Rename, not single
    /// rename." In the big View the selection is always the one
    /// photo on screen, so View keeps the single rename.
    fn open_rename(&mut self) {
        let targets = self.bulk_rename_targets();
        if targets.len() > 1 {
            self.open_batch_rename_on(targets);
        } else {
            self.rename_text = self.rename_seed();
            self.rename_needs_focus = true;
            self.show_rename = true;
        }
    }
    /// Open the Batch Rename wizard on the current selection (single
    /// file in View included): capture the targets now so the preview
    /// and the rename act on exactly those files.
    fn open_batch_rename(&mut self) {
        let targets = self.bulk_rename_targets();
        self.open_batch_rename_on(targets);
    }
    fn open_batch_rename_basket(&mut self) {
        let targets = self.basket_target_paths();
        self.open_batch_rename_on(targets);
    }
    fn open_batch_rename_on(&mut self, targets: Vec<PathBuf>) {
        // De-duplicate, keep order; drop protected roots.
        let mut uniq: Vec<PathBuf> = Vec::new();
        for t in targets {
            if !is_protected_root(&t) && !uniq.contains(&t) { uniq.push(t); }
        }
        if let Some(first) = uniq.first() {
            let stem = if first.is_dir() {
                first.file_name().unwrap_or_default().to_string_lossy().to_string()
            } else { first.file_stem().unwrap_or_default().to_string_lossy().to_string() };
            self.rn_settings.auto_start = auto_detect_start(&stem, first_hash_run_len(&self.rn_settings.template));
        }
        self.rn_targets = uniq;
        self.rn_info_cache.clear();
        self.rn_info_cache_for.clear();
        self.rn_info_enriched = false;
        self.rn_conflict_targets.clear();
        self.rn_conflict_names.clear();
        self.rn_conflicts.clear();
        // The wizard closes itself when the rename finishes (the
        // person's ask); unticking "Automatically close wizard when
        // finished" in Advanced Options before Start opts out.
        self.rn_auto_close = true;
        self.rn_ext_confirmed = false;
        self.rn_start_requested = false;
        self.rn_prev_settings = self.rn_settings.clone();
        self.show_bulk_rename = true;
    }
    fn batch_rename_preview(&self, targets: &[PathBuf]) -> Vec<String> {
        let infos = self.rename_target_infos(targets);
        batch_rename_names(&infos, &self.rn_settings)
    }
    fn rename_seed(&self) -> String {
        match self.target_paths().first() {
            Some(p) if p.is_dir() => p.file_name().unwrap_or_default().to_string_lossy().to_string(),
            Some(p) => p.file_stem().unwrap_or_default().to_string_lossy().to_string(),
            None => String::new(),
        }
    }
    fn clear_photo_selection(&mut self) {
        // Used when a folder is clicked: the photo selection highlight
        // goes away so Delete/Move/Rename act on the folder, but
        // `last_clicked` is deliberately kept — it is the photo the
        // bottom bar still describes (picture-55) and the photo Resize
        // opens on, and the shift-click anchor. load_folder (opening a
        // new folder) still clears it, where the index would be stale.
        self.selected.clear(); self.focused = None;
    }
    // Select a folder in the file list (single click). Photo selection is
    // cleared so there is never any doubt what Delete/Rename will act on.
    fn select_folder(&mut self, path: &Path, ui: &egui::Ui) {
        let mods = ui.input(|i| i.modifiers);
        self.clear_photo_selection();
        if mods.ctrl || mods.command {
            if self.selected_folders.contains(&path.to_path_buf()) {
                self.selected_folders.retain(|p| p != path);
            } else {
                self.selected_folders.push(path.to_path_buf());
            }
        } else {
            self.selected_folders = vec![path.to_path_buf()];
        }
        if let Some(f) = self.selected_folders.first() {
            self.set_status(format!("Selected Folder \"{}\" — Delete, Move… and Rename act on this folder. Double-click to open it.", display_name_for_path(f)));
        }
    }
    fn basket_target_paths(&self) -> Vec<PathBuf> {
        if !self.basket.is_empty() { self.basket.clone() } else { self.target_paths() }
    }

    fn add_to_basket(&mut self, paths: &[PathBuf]) {
        // Adding a picture always shows the basket strip (even if it
        // had been closed with its ×), so the added picture is seen.
        // Removing pictures never closes the strip: at launch, after
        // adding and after removing the last picture it is the same
        // fixed "Basket" pane, blank when empty.
        if !paths.is_empty() { self.basket_open = true; }
        for p in paths { if !self.basket.contains(p) { self.basket.push(p.clone()); } }
        self.status_msg = format!("Added {} image(s) to the basket ({} total)", paths.len(), self.basket.len());
    }
    fn add_selected_to_basket(&mut self) {
        // The basket holds images only; a selected folder is not added.
        let mut t: Vec<PathBuf> = self.target_paths().into_iter().filter(|p| p.is_file()).collect();
        if t.is_empty() && self.selected_folders.is_empty() { t = self.current_photo().and_then(|i| self.photos.get(i)).map(|p| vec![p.path.clone()]).unwrap_or_default(); }
        if t.is_empty() {
            if !self.selected_folders.is_empty() { self.set_status("The basket holds images — select a photo first (the selected folder was left as it is).".to_string()); }
            return;
        }
        self.add_to_basket(&t);
    }
    fn remove_from_basket(&mut self, paths: &[PathBuf]) {
        self.basket.retain(|p| !paths.contains(p));
        self.status_msg = "Removed from basket".to_string();
    }
    fn remove_selected_from_basket(&mut self) {
        let t = self.target_paths();
        self.remove_from_basket(&t);
    }

    fn open_in_explorer(path: &Path) {
        #[cfg(target_os = "windows")] let _ = Command::new("explorer").arg(path).spawn();
        #[cfg(target_os = "macos")] let _ = Command::new("open").arg(path).spawn();
        #[cfg(target_os = "linux")] let _ = Command::new("xdg-open").arg(path).spawn();
    }
    fn open_containing(&self) { Self::open_in_explorer(&self.folder); }

    fn set_status(&mut self, m: impl Into<String>) { self.status_msg = m.into(); }

    // ---- photo cache helpers (all no-ops when the cache failed to open) ----
    fn with_cache<R>(&self, f: impl FnOnce(&cache_db::PhotoCache) -> R) -> Option<R> {
        let c = self.photo_cache.as_ref()?;
        let guard = c.lock().ok()?;
        Some(f(&guard))
    }
    fn cache_is_excluded(&self, path: &Path) -> bool {
        self.with_cache(|c| c.is_excluded(path)).unwrap_or(false)
    }
    /// Store a freshly read photo's metadata (clears any stale
    /// thumbnail; the workers store the new one when rendered).
    /// Excluded branches are never cached.
    fn cache_put_photo(&self, photo: &Photo) {
        cache_put_photo_to(&self.photo_cache, photo);
    }
    fn cache_remove_path(&self, path: &Path) {
        let _ = self.with_cache(|c| {
            c.remove(path);
        });
    }
    fn cache_clear_branch(&self, folder: &Path) -> usize {
        self.with_cache(|c| c.clear_branch(folder)).unwrap_or(0)
    }
    fn cache_rename_path(&self, old: &Path, new: &Path) {
        // `old` usually no longer exists by now (it moved), so the
        // destination decides file-vs-branch.
        if new.is_dir() {
            let _ = self.with_cache(|c| {
                c.rename_branch(old, new);
            });
        } else {
            let _ = self.with_cache(|c| {
                c.rename_path(old, new);
            });
        }
    }
    fn cache_duplicate_entry(&self, src: &Path, dst: &Path) {
        if src.is_file() {
            let _ = self.with_cache(|c| {
                c.duplicate_entry(src, dst);
            });
        }
    }
    /// Right-click → Exclude from Cache (folder tree and folder
    /// tiles): forgets the exclusion's whole branch in the database.
    fn exclude_folder_from_cache(&mut self, folder: &Path) {
        let name = display_name_for_path(folder);
        let removed = match &self.photo_cache {
            Some(c) => match c.lock() {
                Ok(mut guard) => guard.exclude_folder(folder).unwrap_or(0),
                Err(_) => 0,
            },
            None => 0,
        };
        self.set_status(format!(
            "Excluded “{}” from the cache — {} cached photo(s) removed. Right-click the folder → Include in Cache to undo.",
            name, removed
        ));
    }
    fn include_folder_in_cache(&mut self, folder: &Path) {
        let name = display_name_for_path(folder);
        match &self.photo_cache {
            Some(c) => {
                if let Ok(mut guard) = c.lock() {
                    guard.include_folder(folder);
                }
            }
            None => {}
        }
        self.set_status(format!("“{}” is cached again — its photos will be cached as you browse them.", name));
    }
    /// The Exclude/Include entry shared by both folder menus.
    fn cache_exclude_menu_item(&mut self, ui: &mut egui::Ui, folder: &Path) {
        if self.cache_is_excluded(folder) {
            if ui.button("Include in Cache").clicked() {
                self.include_folder_in_cache(folder);
                ui.close_menu();
            }
        } else if ui.button("Exclude from Cache").clicked() {
            self.exclude_folder_from_cache(folder);
            ui.close_menu();
        }
    }

    /// Share the current cache database with the thumbnail
    /// workers: they look up a fresh stored thumbnail before
    /// decoding (fresh = stamps still match — the full SHA-256
    /// check runs on the background folder loader, which
    /// invalidates the thumbnail if the content changed — and
    /// the stored thumb covers the size being
    /// rendered), and hand each new refined thumbnail back (on
    /// the UI thread) to be stored. Excluded branches neither
    /// read nor write. Re-run whenever the database is switched.
    fn install_thumbnail_cache(&mut self) {
        let Some(cache) = &self.photo_cache else { return };
        let lookup_cache = cache.clone();
        let lookup: thumbnails::CacheLookup = Arc::new(move |path: &Path| {
            // Stamp-only freshness, checked with NO cache lock held:
            // the old code held the lock while hashing the whole
            // photo to verify the SHA-256, which stalled every
            // other cache user (folder listing included) behind
            // full-file reads. Full-hash verification happens on
            // the background folder loader, which invalidates this
            // thumbnail if the content changed under the stamps.
            let entry = {
                let c = lookup_cache.lock().ok()?;
                if c.is_excluded(path) {
                    return None;
                }
                c.get(path)?
            };
            if !entry.is_stamp_fresh_for(path) {
                return None;
            }
            let c = lookup_cache.lock().ok()?;
            c.thumbnail_jpeg(path)
        });
        let store_cache = cache.clone();
        let store: thumbnails::CacheStore = Arc::new(move |path: PathBuf, jpeg: Vec<u8>| {
            if let Ok(c) = store_cache.lock() {
                if !c.is_excluded(&path) {
                    let _ = c.put_thumbnail(&path, &jpeg);
                }
            }
        });
        self.thumbnails.set_cache(lookup, store);
    }

    /// Switch the app to a different cache database file (Cache
    /// Maintenance → Change Database Location… / Use Default…):
    /// the current database is copied over when the destination
    /// does not exist yet (an existing database there is used
    /// as-is), the choice is remembered for the next start, and
    /// the thumbnail workers are re-pointed at the new database.
    /// `remember_as_default` forgets any saved choice instead,
    /// so the app follows its built-in default (app data now,
    /// portable later).
    fn switch_cache_database(&mut self, dest: PathBuf, remember_as_default: bool) -> Result<String, String> {
        let current = self.with_cache(|c| c.path().to_path_buf());
        if let Some(cur) = &current {
            if cur == &dest {
                return Ok(format!("Already using the database at {}", dest.display()));
            }
        }
        if let Some(par) = dest.parent() {
            fs::create_dir_all(par).map_err(|e| format!("database folder {}: {}", par.display(), e))?;
        }
        let mut copied = false;
        if !dest.exists() {
            if let Some(cur) = &current {
                if cur.exists() {
                    // Hold the old database's lock while copying so
                    // thumbnail workers cannot write mid-copy.
                    let copied_file = match &self.photo_cache {
                        Some(c) => match c.lock() {
                            Ok(g) => fs::copy(g.path(), &dest).map(|_| ()).map_err(|e| format!("copy database to {}: {}", dest.display(), e)),
                            Err(_) => Err("database lock poisoned".to_string()),
                        },
                        None => Err("no current database to copy".to_string()),
                    };
                    copied_file?;
                    copied = true;
                }
            }
        }
        // Open the destination before remembering anything, so a
        // bad path never becomes the saved choice.
        let opened = cache_db::PhotoCache::open_at(dest.clone())?;
        if remember_as_default {
            cache_db::set_configured_database_path(None)?;
        } else {
            cache_db::set_configured_database_path(Some(&dest))?;
        }
        self.photo_cache = Some(Arc::new(Mutex::new(opened)));
        self.cache_error = None;
        self.install_thumbnail_cache();
        // In-flight thumbnail results belonged to the old
        // database/folder state; drop them and let tiles rebuild.
        self.thumbnails.reset();
        Ok(format!(
            "Now using the cache database at {}{}{}. Cached photos{} as you browse.",
            dest.display(),
            if remember_as_default { " (the default location)" } else { "" },
            if copied { " — the previous database was copied there" } else if dest.exists() { " — the database already there is now in use" } else { "" },
            if copied || dest.exists() { " stay" } else { " will be rebuilt" }
        ))
    }

    // ---- file operations (selected, or basket when nothing is selected) ----
    fn reload_keep_selection(&mut self, before: Vec<PathBuf>) {
        self.load_folder();
        if self.folder_loading {
            // Background load: restore the selection by path when
            // the listing lands (folder_loading is false again
            // after a synchronous screenshot/test drain).
            self.pending_select_paths = Some(before);
            return;
        }
        let mut sel = Vec::new();
        for (i, p) in self.photos.iter().enumerate() { if before.contains(&p.path) { sel.push(i); } }
        self.selected = sel.clone();
        self.focused = sel.first().copied();
        self.last_clicked = sel.first().copied();
        // Folder selections (single-click) survive reloads too, e.g. after
        // renaming or duplicating a folder in this list.
        self.selected_folders = before.iter().filter(|p| self.folders.contains(p)).cloned().collect();
    }
    // Copy a file or a whole folder tree. Returns true on success.
    fn copy_recursive(src: &Path, dst: &Path) -> bool {
        if src.is_dir() {
            if fs::create_dir_all(dst).is_err() { return false; }
            let mut ok = true;
            if let Ok(entries) = fs::read_dir(src) {
                for e in entries.flatten() {
                    if !Self::copy_recursive(&e.path(), &dst.join(e.file_name())) { ok = false; }
                }
            }
            ok
        } else {
            // A photo's description sidecar copies with it, under
            // the destination stem (a folder copy carries its
            // .txt files along as ordinary entries anyway).
            fs::copy(src, dst).map(|_| {
                descriptions::copy_companions(src, dst);
            }).is_ok()
        }
    }
    fn move_path(src: &Path, dst: &Path) -> bool {
        let is_file = !src.is_dir();
        if fs::rename(src, dst).is_ok() {
            if is_file { descriptions::move_companions(src, dst); }
            return true;
        }
        // Different drive etc.: copy then remove the original.
        if Self::copy_recursive(src, dst) {
            if src.is_dir() { let _ = fs::remove_dir_all(src); } else { let _ = fs::remove_file(src); }
            if is_file { descriptions::move_companions(src, dst); }
            true
        } else { false }
    }
    // ---- long-operation jobs (progress box) ----
    // Every bulk file operation runs as an OpJob: started here with
    // its progress box, advanced a few files per frame by
    // `step_op_job` (called from update), and finished by
    // `finish_op_job`, which does the cache/basket/reload/status
    // work the old one-shot loops did at their end. The box therefore
    // comes up as soon as the operation starts, shows the current
    // file and percent between files, and dismisses itself shortly
    // after completion (see op_progress_window).
    fn start_op_job(&mut self, job: OpJob, title: &str) -> bool {
        if self.op_job.is_some() || self.convert_rx.is_some() {
            let running = self.op_progress.as_ref().map(|p| p.title.clone()).unwrap_or_else(|| "the current operation".to_string());
            self.set_status(format!("Please wait for {} to finish first", running));
            return false;
        }
        let total = job.step_total().max(1);
        let current = job.current_name();
        self.op_progress = Some(OpProgress::new(title.to_string(), current, total));
        self.op_job = Some(job);
        // Not processed until the UI has painted once with this box
        // up (see step_op_job_after_paint).
        self.op_job_fresh = true;
        true
    }
    /// Start a conversion on the background worker with its
    /// progress box up. The worker waits for the start gate, which
    /// `step_op_job_after_paint` releases at the end of the first
    /// frame drawn with the box up — so the box is on screen
    /// BEFORE the first file is encoded, and keeps repainting
    /// while the worker encodes (the UI thread never blocks on
    /// the encode itself).
    fn start_convert_worker(&mut self, plan: Vec<(PathBuf, PathBuf)>, uniq: Vec<PathBuf>, settings: ConvertSettings, overwrite: u8) -> bool {
        if self.op_job.is_some() || self.convert_rx.is_some() {
            let running = self.op_progress.as_ref().map(|p| p.title.clone()).unwrap_or_else(|| "the current operation".to_string());
            self.set_status(format!("Please wait for {} to finish first", running));
            return false;
        }
        let total = plan.len().max(1);
        let current = plan.first().map(|(s, _)| op_file_name(s)).unwrap_or_default();
        self.op_progress = Some(OpProgress::new("Convert file format".to_string(), current, total));
        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (tx, rx) = mpsc::channel::<ConvertEvent>();
        let worker_settings = settings.clone();
        let handle = std::thread::spawn(move || convert_worker_main(plan, worker_settings, overwrite, start_rx, tx));
        self.convert_rx = Some(rx);
        self.convert_start_tx = Some(start_tx);
        self.convert_handle = Some(handle);
        self.convert_running = Some((uniq, settings));
        // Not released until the UI has painted once with this box
        // up (see step_op_job_after_paint).
        self.op_job_fresh = true;
        true
    }
    /// Release the convert worker through its start gate (once).
    fn release_convert_worker(&mut self) {
        if let Some(tx) = self.convert_start_tx.take() { let _ = tx.send(()); }
    }
    /// Fold one worker event into the progress box / finish step.
    /// True when the conversion is over (its fields are cleaned up).
    fn apply_convert_event(&mut self, ev: ConvertEvent) -> bool {
        match ev {
            ConvertEvent::Progress { done, current, file_frac, stage } => {
                if let Some(p) = &mut self.op_progress {
                    p.done = done;
                    p.current = current;
                    // Live stamp: the box creeps gently from this
                    // checkpoint while the worker's next step runs.
                    p.set_file_progress_live(file_frac, &stage, Instant::now());
                }
                false
            }
            ConvertEvent::Finished { made, removed, skipped } => {
                if let Some(h) = self.convert_handle.take() { let _ = h.join(); }
                if let Some((uniq, settings)) = self.convert_running.take() {
                    self.finish_convert_job(uniq, settings, made, removed, skipped);
                }
                true
            }
        }
    }
    /// The worker channel closed without a Finished (it stopped
    /// unexpectedly): clean up and say so instead of spinning.
    fn convert_worker_lost(&mut self) {
        self.convert_start_tx = None;
        self.convert_running = None;
        if let Some(h) = self.convert_handle.take() { let _ = h.join(); }
        let msg = "Convert stopped — the conversion worker ended unexpectedly".to_string();
        self.set_status(msg.clone());
        self.op_mark_finished(msg);
    }
    /// Poll the convert worker without blocking (called once per
    /// frame from update, like the folder loader).
    fn poll_convert_worker(&mut self) {
        let Some(rx) = self.convert_rx.take() else { return };
        let mut finished = false;
        loop {
            match rx.try_recv() {
                Ok(ev) => {
                    if self.apply_convert_event(ev) { finished = true; break; }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.convert_worker_lost();
                    finished = true;
                    break;
                }
            }
        }
        if !finished { self.convert_rx = Some(rx); }
    }
    /// Run the convert worker to completion now, blocking on its
    /// events (tests; the UI polls instead so it can repaint).
    fn drain_convert_worker(&mut self) {
        self.release_convert_worker();
        let Some(rx) = self.convert_rx.take() else { return };
        loop {
            match rx.recv() {
                Ok(ev) => {
                    if self.apply_convert_event(ev) { break; }
                }
                Err(_) => { self.convert_worker_lost(); break; }
            }
        }
    }
    /// Advance the running job — only ever called at the END of
    /// `update`, after everything (menus included) has been drawn,
    /// and never on the very first frame after the job started: that
    /// frame paints the launching menu being dismissed and the
    /// progress box centred, and only the NEXT frame (whose paint
    /// the person then watches while files process) may touch a
    /// file. This is what makes the menu disappear and the popup sit
    /// centred right away instead of after the first file.
    fn step_op_job_after_paint(&mut self) {
        if self.op_job_fresh {
            self.op_job_fresh = false;
            // A convert worker waits on this gate: its first frame
            // with the progress box up has now been drawn, so the
            // encode may start while the box is on screen.
            self.release_convert_worker();
            return;
        }
        self.step_op_job();
    }
    /// Advance the running job by up to ~10ms of work (always at
    /// least one file), refreshing the progress box between files.
    /// A copy/move/paste job pauses here — before touching the
    /// clashing file, with every earlier file already done and
    /// the progress box showing how far it got — when it reaches
    /// a name clash, and the Confirm File Replace dialog shows
    /// for that one clash. Answering it clears `paste_conflict`
    /// and the next step resumes this same job; an "Apply to
    /// all" answer is kept in `paste_conflict_policy` and
    /// settles later clashes without a dialog.
    fn step_op_job(&mut self) {
        if self.op_job.is_none() || self.paste_conflict.is_some() { return; }
        let mut job = self.op_job.take().unwrap();
        let started = Instant::now();
        loop {
            if job.is_done() { break; }
            if let Some((at, src, dest_folder)) = job.transfer_conflict_ahead() {
                match self.paste_conflict_policy {
                    Some(choice) => {
                        // "Apply to all" from an earlier clash in
                        // this same transfer: answer this one the
                        // same way and keep going, no dialog.
                        let planned = match choice {
                            ConflictChoice::Replace => PlannedDest::Force(dest_folder.join(src.file_name().unwrap_or_default())),
                            ConflictChoice::Skip => PlannedDest::Skip,
                        };
                        if let Some(plan) = job.transfer_plan_mut() {
                            if let Some(slot) = plan.get_mut(at) { *slot = planned; }
                        }
                    }
                    None => {
                        // Pause BEFORE this file: keep the job
                        // (restored below) and ask about this one
                        // clash. The progress box already reflects
                        // the files done so far.
                        self.pause_transfer_for_conflict(&job, at);
                        break;
                    }
                }
            }
            self.op_step_one(&mut job);
            if let Some(p) = &mut self.op_progress {
                p.done = job.step_done();
                p.total = job.step_total().max(1);
                p.current = job.current_name();
                // The file just stepped is counted in `done`; the
                // current-file bar resets for the NEXT file (its
                // step checkpoints run inside the next
                // `op_step_one`). A finished job keeps its last
                // checkpoint until `finish_op_job` marks it done.
                if !job.is_done() {
                    p.set_file_progress(0.0, "");
                }
            }
            if started.elapsed() > Duration::from_millis(10) { break; }
        }
        if self.paste_conflict.is_some() {
            // Paused at a clash: the job stays put in `op_job`
            // (its index still points at the clashing file) and
            // is not stepped again until the dialog is answered.
            if let Some(p) = &mut self.op_progress {
                p.done = job.step_done();
                p.total = job.step_total().max(1);
                p.current = job.current_name();
                // Paused BEFORE the clashing file: its bar is 0%.
                p.set_file_progress(0.0, "");
            }
            self.op_job = Some(job);
        } else if job.is_done() {
            self.finish_op_job(job);
        } else {
            self.op_job = Some(job);
        }
    }
    /// Run the current job to completion now (tests; the UI never
    /// drains — it steps per frame so the progress box can paint).
    /// Stops as soon as the job pauses at a name clash with the
    /// Confirm File Replace dialog up: the caller answers it
    /// (`answer_paste_conflict` / `paste_conflict_rename_current`
    /// / `cancel_paste_conflict`) and drains again to resume.
    fn drain_op_job(&mut self) {
        self.op_job_fresh = false;
        self.drain_convert_worker();
        while self.op_job.is_some() && self.paste_conflict.is_none() { self.step_op_job(); }
    }
    fn op_mark_finished(&mut self, msg: String) {
        if let Some(p) = &mut self.op_progress {
            p.finished = true;
            p.finished_at = Some(Instant::now());
            p.done = p.total;
            p.file_frac = 1.0;
            p.file_stage = "Done".to_string();
            p.file_stage_at = None;
            p.final_msg = msg;
        }
    }
    /// Current-file checkpoints for UI-thread job steps (rotate,
    /// flip, resize, …): recorded on the progress box so the
    /// second bar has the same step labels as convert's. These
    /// jobs run at the end of a frame, so the box repaints with
    /// the next file's 0% (set in `step_op_job`) rather than
    /// mid-file — the granular mid-file movement is the convert
    /// worker's, which reports between paints.
    fn op_set_file_progress(&mut self, frac: f32, stage: &str) {
        if let Some(p) = &mut self.op_progress {
            p.set_file_progress(frac, stage);
        }
    }
    /// One file (or one rename phase step) of the running job — the
    /// per-file body of the old synchronous loops.
    fn op_step_one(&mut self, job: &mut OpJob) {
        match job {
            OpJob::Rotate { queue, idx, right, .. } => {
                let path = queue[*idx].clone(); *idx += 1;
                // Start from the photo AS DISPLAYED (EXIF orientation
                // baked in): the turn the person asked for is from
                // what they see. Raw stored pixels would give the
                // reported nonsense on a sideways-stored photo —
                // Rotate Right reproducing the shown picture (it
                // rotated the storage onto the displayed angle) and
                // Rotate Left showing a 180° turn. The saved file is
                // written from the displayed pixels, so it needs no
                // orientation tag of its own.
                self.op_set_file_progress(FILE_STAGE_OPENING, "Opening photo");
                if let Ok(img) = thumbnails::open_image_displayed(&path) {
                    self.op_set_file_progress(FILE_STAGE_OPENED, "Photo opened");
                    let rotated = if *right { img.rotate90() } else { img.rotate270() };
                    self.op_set_file_progress(0.60, "Turning photo");
                    self.op_set_file_progress(0.70, "Writing photo");
                    let _ = save_image_over(&rotated, &path);
                    // The file changed in place: its cache row (and
                    // thumbnail) must be rebuilt on the reload.
                    self.cache_remove_path(&path);
                    self.op_set_file_progress(FILE_STAGE_FINISHING, "Finishing");
                }
            }
            OpJob::Flip { queue, idx, horizontal, .. } => {
                let path = queue[*idx].clone(); *idx += 1;
                // As with Rotate: mirror the displayed photo, not
                // the raw stored pixels (their EXIF mirror/turn
                // would otherwise be mirrored a second time).
                self.op_set_file_progress(FILE_STAGE_OPENING, "Opening photo");
                if let Ok(img) = thumbnails::open_image_displayed(&path) {
                    self.op_set_file_progress(FILE_STAGE_OPENED, "Photo opened");
                    let flipped = if *horizontal { img.fliph() } else { img.flipv() };
                    self.op_set_file_progress(0.60, "Mirroring photo");
                    self.op_set_file_progress(0.70, "Writing photo");
                    let _ = save_image_over(&flipped, &path);
                    self.cache_remove_path(&path);
                    self.op_set_file_progress(FILE_STAGE_FINISHING, "Finishing");
                }
            }
            OpJob::Resize { plan, targets, spec, opts, overwrite, idx, done, removed, skipped } => {
                let (src, dst) = plan[*idx].clone(); *idx += 1;
                if *overwrite == 2 && dst != src && dst.exists() && !targets.contains(&dst) { *skipped += 1; return; }
                let orig_mtime = fs::metadata(&src).and_then(|m| m.modified()).ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
                let segs = if opts.preserve_metadata { segments_with_orientation_reset(&jpeg_app_segments(&src)) } else { Vec::new() };
                // Resize the DISPLAYED photo (EXIF baked in): the
                // dialog's sizes describe what the person sees (a
                // sideways-stored photo's portrait shape), and a
                // format change drops the orientation tag, so raw
                // pixels would save sideways. The preserved segments
                // had their orientation reset to 1 above for the same
                // reason.
                self.op_set_file_progress(FILE_STAGE_OPENING, "Opening photo");
                let Ok(img) = thumbnails::open_image_displayed(&src) else { *skipped += 1; return };
                self.op_set_file_progress(FILE_STAGE_OPENED, "Photo opened");
                let (w, h) = (img.width(), img.height());
                let Some((nw, nh)) = resize_target_size(spec, w, h) else { *skipped += 1; return };
                self.op_set_file_progress(0.55, "Resizing photo");
                let resized = img.resize(nw, nh, image::imageops::FilterType::Lanczos3);
                if let Some(par) = dst.parent() { let _ = fs::create_dir_all(par); }
                self.op_set_file_progress(0.70, "Writing photo");
                if Self::save_resized_image(&resized, &dst, opts) {
                    self.op_set_file_progress(FILE_STAGE_WRITTEN, "Written");
                    done.push(dst.clone());
                    if opts.preserve_metadata { insert_jpeg_segments(&dst, &segs); }
                    if opts.preserve_modified { preserve_mtime(&dst, orig_mtime); }
                    // "Remove/replace original files" with a changed
                    // format: the new-format file replaces the original.
                    let mut orig_removed = false;
                    if opts.mode == 0 && dst != src && fs::remove_file(&src).is_ok() {
                        removed.push(src.clone());
                        orig_removed = true;
                    }
                    // The description sidecar follows the resized
                    // photo to its new name/folder (no-op when the
                    // stem is unchanged, e.g. an in-place resize).
                    if orig_removed {
                        descriptions::move_companions(&src, &dst);
                    } else {
                        descriptions::copy_companions(&src, &dst);
                    }
                    self.op_set_file_progress(FILE_STAGE_FINISHING, "Finishing");
                } else { *skipped += 1; }
            }
            OpJob::Duplicate { targets, idx, made } => {
                let src = targets[*idx].clone(); *idx += 1;
                if src.is_dir() {
                    if let Some(name) = src.file_name() {
                        let dst = unique_dest(&src.with_file_name(format!("{}_copy", name.to_string_lossy())));
                        if Self::copy_recursive(&src, &dst) { made.push(dst); }
                    }
                } else if let (Some(stem), Some(ext)) = (src.file_stem(), src.extension()) {
                    let dst = unique_dest(&src.with_file_name(format!("{}_copy.{}", stem.to_string_lossy(), ext.to_string_lossy())));
                    if fs::copy(&src, &dst).is_ok() {
                        descriptions::copy_companions(&src, &dst);
                        self.cache_duplicate_entry(&src, &dst);
                        made.push(dst);
                    }
                } else if let Some(name) = src.file_name() {
                    let dst = unique_dest(&src.with_file_name(format!("{}_copy", name.to_string_lossy())));
                    if fs::copy(&src, &dst).is_ok() {
                        descriptions::copy_companions(&src, &dst);
                        self.cache_duplicate_entry(&src, &dst);
                        made.push(dst);
                    }
                }
            }
            OpJob::Delete { targets, idx, deleted, .. } => {
                let p = targets[*idx].clone(); *idx += 1;
                let was_dir = p.is_dir();
                let ok = if was_dir { fs::remove_dir_all(&p).is_ok() } else { fs::remove_file(&p).is_ok() };
                // A deleted photo takes its description sidecar
                // with it (a folder delete removes its contents,
                // sidecars included, already).
                if ok && !was_dir { descriptions::remove_companions(&p); }
                if ok { deleted.push((p, was_dir)); }
            }
            OpJob::CopyTo { targets, dest, idx, n, plan, skipped } => {
                let at = *idx; *idx += 1;
                let src = targets[at].clone();
                // A clashing name the person answered Skip for is
                // left alone; Replace copies onto the existing
                // file/folder (fs::copy overwrites a file, a folder
                // copy merges into it); Auto keeps the old naming.
                match plan.get(at).cloned().unwrap_or(PlannedDest::Auto) {
                    PlannedDest::Skip => { *skipped += 1; }
                    PlannedDest::Force(d) => {
                        if Self::copy_recursive(&src, &d) {
                            *n += 1;
                            self.cache_duplicate_entry(&src, &d);
                        }
                    }
                    PlannedDest::Auto => {
                        if src.file_name().is_some() {
                            let d = copy_dest_for(&src, &dest);
                            if Self::copy_recursive(&src, &d) {
                                *n += 1;
                                self.cache_duplicate_entry(&src, &d);
                            }
                        }
                    }
                }
            }
            OpJob::MoveTo { targets, dest, idx, n, moved, plan, skipped } => {
                let at = *idx; *idx += 1;
                let src = targets[at].clone();
                match plan.get(at).cloned().unwrap_or(PlannedDest::Auto) {
                    PlannedDest::Skip => { *skipped += 1; }
                    PlannedDest::Force(d) => {
                        // Guard: never move a folder into itself.
                        if !(src.is_dir() && d.starts_with(&src)) && Self::move_path(&src, &d) {
                            *n += 1; moved.push((src.clone(), d));
                        }
                    }
                    PlannedDest::Auto => {
                        if let Some(name) = src.file_name() {
                            // Guard: never move a folder into itself, and
                            // moving a file onto itself in its own folder
                            // (chosen as the destination) is a no-op.
                            if src.is_dir() && dest.starts_with(&src) { return; }
                            if dest.join(&name) == src { return; }
                            let d = unique_dest(&dest.join(name));
                            if Self::move_path(&src, &d) { *n += 1; moved.push((src.clone(), d)); }
                        }
                    }
                }
            }
            OpJob::Paste { sources, dest_folder, cut, idx, n, plan, skipped, .. } => {
                let at = *idx; *idx += 1;
                let src = sources[at].clone();
                if is_protected_root(&src) { return; }
                match plan.get(at).cloned().unwrap_or(PlannedDest::Auto) {
                    PlannedDest::Skip => { *skipped += 1; }
                    PlannedDest::Force(d) => {
                        if src.is_dir() && dest_folder.starts_with(&src) { return; }
                        let ok = if *cut { Self::move_path(&src, &d) } else { Self::copy_recursive(&src, &d) };
                        if ok {
                            *n += 1;
                            if *cut { self.cache_rename_path(&src, &d); } else { self.cache_duplicate_entry(&src, &d); }
                        }
                    }
                    PlannedDest::Auto => {
                        if let Some(name) = src.file_name() {
                            if src.is_dir() && dest_folder.starts_with(&src) { return; }
                            // Moving a file onto itself (cut + paste into its
                            // own folder, or a plain drag back home) is a
                            // no-op, as in Explorer; copying it there makes
                            // the Explorer "… - Copy" duplicate instead.
                            if *cut && dest_folder.join(&name) == src { return; }
                            let d = if *cut { unique_dest(&dest_folder.join(name)) } else { copy_dest_for(&src, &dest_folder) };
                            let ok = if *cut { Self::move_path(&src, &d) } else { Self::copy_recursive(&src, &d) };
                            if ok {
                                *n += 1;
                                if *cut {
                                    self.cache_rename_path(&src, &d);
                                } else {
                                    self.cache_duplicate_entry(&src, &d);
                                }
                            }
                        }
                    }
                }
            }
            OpJob::Rename { uniq, plan, temps, finals, phase, idx, renamed, .. } => {
                let i = *idx; *idx += 1;
                if *phase == 1 {
                    // Phase 1: every planned file moves to a temp name,
                    // so swapping names cannot collide.
                    if let Some(dst) = &plan[i] {
                        if dst != &uniq[i] {
                            let tmp = uniq[i].with_file_name(format!(".__rename_tmp_{}_{}__", std::process::id(), i));
                            // The description sidecar travels to the
                            // temp name too, so a name swap in phase 2
                            // can never land one photo's text on
                            // another photo.
                            let moved = fs::rename(&uniq[i], &tmp).is_ok();
                            if moved {
                                descriptions::move_companions(&uniq[i], &tmp);
                                temps[i] = Some(tmp);
                            }
                        }
                    }
                    if *idx >= uniq.len() { *phase = 2; *idx = 0; }
                } else {
                    // Phase 2: temp names become the new names.
                    match &plan[i] {
                        Some(dst) if dst != &uniq[i] => {
                            if let Some(tmp) = &temps[i] {
                                let tmp_path = tmp.clone();
                                if fs::rename(tmp, dst).is_ok() {
                                    descriptions::move_companions(&tmp_path, dst);
                                    finals[i] = dst.clone();
                                    *renamed += 1;
                                } else {
                                    let _ = fs::rename(tmp, &uniq[i]);
                                    descriptions::move_companions(&tmp_path, &uniq[i]);
                                    finals[i] = uniq[i].clone();
                                }
                            } else {
                                finals[i] = uniq[i].clone();
                            }
                        }
                        _ => { finals[i] = uniq[i].clone(); }
                    }
                }
            }
        }
    }
    /// The end-of-operation work of the old synchronous loops:
    /// cache/basket follow-ups, the result status line, the folder
    /// reload, and dialog auto-close — plus marking the progress box
    /// finished (it then dismisses itself).
    fn finish_op_job(&mut self, job: OpJob) {
        match job {
            OpJob::Rotate { targets, right, .. } => {
                let msg = format!("{} — {} image(s)", if right { "Rotated right" } else { "Rotated left" }, targets.len());
                self.set_status(msg.clone());
                self.reload_keep_selection(targets);
                self.op_mark_finished(msg);
            }
            OpJob::Flip { targets, horizontal, .. } => {
                let msg = format!("{} — {} image(s)", if horizontal { "Flipped horizontally (mirrored)" } else { "Flipped vertically" }, targets.len());
                self.set_status(msg.clone());
                self.reload_keep_selection(targets);
                self.op_mark_finished(msg);
            }
            OpJob::Resize { plan, targets, spec, opts, done, removed, skipped, .. } => {
                // Keep the basket pointing at replaced files, drop removed ones.
                for (src, dst) in plan.iter() {
                    if removed.contains(src) {
                        for b in self.basket.iter_mut() { if b == src { *b = dst.clone(); } }
                    }
                }
                self.basket.retain(|p| p.exists());
                // Cache follows the resize: replaced originals are gone,
                // resized files are rebuilt (metadata + thumbnail) on reload.
                for (src, dst) in &plan {
                    if removed.contains(src) {
                        self.cache_remove_path(src);
                    } else if done.contains(dst) {
                        self.cache_remove_path(dst);
                    }
                }
                let mode_word = match opts.mode { 1 => "renamed copies made", 2 => "copies placed in the chosen folder", _ => "originals replaced" };
                let fmt_word = if opts.output_format.is_empty() { String::new() } else { format!(" as {}", convert_format(convert_format_idx(&opts.output_format)).label) };
                let mut msg = format!("Resized {} image(s) {}{} — {}", done.len(), resize_spec_summary(&spec), fmt_word, mode_word);
                if skipped > 0 { msg.push_str(&format!("; {} skipped", skipped)); }
                self.resize_done_msg = msg.clone();
                self.set_status(msg.clone());
                // Keep the surviving originals and the new files selected
                // (in replace mode they are the resized files).
                let mut keep: Vec<PathBuf> = targets.into_iter().filter(|p| p.exists()).collect();
                for p in &done { if !keep.contains(p) { keep.push(p.clone()); } }
                self.reload_keep_selection(keep);
                // While the background reload is still listing, photos is
                // empty and there is no current photo to judge yet — the
                // restored selection lands on the resized file instead.
                if self.mode == Mode::View && !self.folder_loading {
                    let cur_gone = self.current_photo().and_then(|i| self.photos.get(i)).map(|p| !p.path.exists()).unwrap_or(true);
                    if cur_gone || self.photos.is_empty() { self.mode = Mode::Manage; }
                }
                if opts.auto_close && self.resize_pending.is_none() && skipped == 0 {
                    self.show_resize = false;
                    self.show_resize_options = false;
                }
                self.op_mark_finished(msg);
            }
            OpJob::Duplicate { made, .. } => {
                let msg = format!("Duplicated {} item(s)", made.len());
                self.set_status(msg.clone());
                let mut sel = self.selected_paths(); sel.extend(made.iter().cloned());
                sel.extend(self.selected_folders.iter().cloned());
                sel.extend(made);
                self.reload_keep_selection(sel);
                self.op_mark_finished(msg);
            }
            OpJob::Delete { targets, deleted, landing, .. } => {
                self.basket.retain(|p| !targets.contains(p));
                // Cache: deleted photos (and whole deleted branches) go.
                for (p, was_dir) in &deleted {
                    if *was_dir {
                        self.cache_clear_branch(p);
                    } else {
                        self.cache_remove_path(p);
                    }
                }
                let msg = format!("Deleted {} item(s)", deleted.len());
                self.set_status(msg.clone());
                self.load_folder();
                if let Some(pos_before) = landing {
                    if self.folder_loading {
                        // Background reload: land on the next photo when
                        // the new listing arrives.
                        self.pending_delete_landing = Some(pos_before);
                    } else {
                        self.land_after_delete(pos_before);
                    }
                }
                self.op_mark_finished(msg);
            }
            OpJob::CopyTo { dest, n, skipped, .. } => {
                self.paste_conflict_policy = None;
                let mut msg = format!("Copied {} item(s) to {}", n, dest.display());
                if skipped > 0 { msg.push_str(&format!("; {} skipped — a file with that name is already there", skipped)); }
                self.set_status(msg.clone());
                self.op_mark_finished(msg);
            }
            OpJob::MoveTo { dest, n, moved, skipped, .. } => {
                self.paste_conflict_policy = None;
                // Cache rows follow the moved files/folders.
                for (src, dst) in &moved {
                    self.cache_rename_path(src, dst);
                }
                let moved_srcs: Vec<PathBuf> = moved.iter().map(|(s, _)| s.clone()).collect();
                self.basket.retain(|p| !moved_srcs.contains(p));
                let mut msg = format!("Moved {} item(s) to {}", n, dest.display());
                if skipped > 0 { msg.push_str(&format!("; {} skipped — a file with that name is already there", skipped)); }
                self.set_status(msg.clone());
                self.load_folder();
                self.op_mark_finished(msg);
            }
            OpJob::Paste { cut, n, label, skipped, .. } => {
                self.paste_conflict_policy = None;
                let mut msg = match label.as_str() {
                    "Move" => format!("Moved {} item(s)", n),
                    "Copy" => format!("Copied {} item(s)", n),
                    _ => format!("Pasted {} item(s)", n),
                };
                if skipped > 0 { msg.push_str(&format!("; {} skipped — a file with that name is already there", skipped)); }
                self.set_status(msg.clone());
                if cut {
                    self.clip_paths.clear(); self.clip_cut = false;
                    // The cut files have moved: take them off the
                    // Windows clipboard too, as Explorer does, so a
                    // second paste cannot resurrect stale paths.
                    if n > 0 { clear_clipboard_files(); }
                }
                self.load_folder();
                self.op_mark_finished(msg);
            }
            OpJob::Rename { uniq, finals, renamed, skipped, from_wizard, .. } => {
                // Cache rows follow the renames (files and folder branches).
                for (old, new) in uniq.iter().zip(finals.iter()) {
                    if old != new {
                        self.cache_rename_path(old, new);
                    }
                }
                // Keep the basket pointing at the renamed files.
                for (old, new) in uniq.iter().zip(finals.iter()) {
                    if let Some(b) = self.basket.iter_mut().find(|p| *p == old) { *b = new.clone(); }
                }
                let msg = if skipped > 0 {
                    format!("Renamed {} item(s); {} skipped — the new name already exists (tick “Automatically resolve naming conflicts” to add _1, _2…)", renamed, skipped)
                } else {
                    format!("Renamed {} item(s)", renamed)
                };
                self.set_status(msg.clone());
                self.rename_finals = finals.clone();
                self.reload_keep_selection(finals.clone());
                if from_wizard {
                    // The wizard closes as soon as the rename has
                    // finished (the person's ask), unless "Automatically
                    // close wizard when finished" was unticked in
                    // Advanced Options — then it stays open on the
                    // new names.
                    self.rn_targets = finals;
                    self.rn_ext_confirmed = false;
                    self.rn_info_cache.clear();
                    self.rn_info_cache_for.clear();
                    self.rn_info_enriched = false;
                    self.rn_conflict_targets.clear();
                    self.rn_conflict_names.clear();
                    self.rn_conflicts.clear();
                    if self.rn_auto_close { self.show_bulk_rename = false; }
                }
                self.op_mark_finished(msg);
            }
        }
    }
    /// The convert worker's finish step (on the UI thread, from
    /// its Finished event): cache/basket follow-ups, the result
    /// status line, the folder reload — and the Convert File
    /// Format dialog closes, as the person asked ("after image
    /// convert, dialog should close"). The result stays readable
    /// in the status bar and in the progress box's final line,
    /// which then dismisses itself.
    fn finish_convert_job(&mut self, uniq: Vec<PathBuf>, settings: ConvertSettings, made: Vec<PathBuf>, removed: Vec<(PathBuf, PathBuf)>, skipped: usize) {
        let fmt = convert_format(settings.format_idx);
        // Keep the basket pointing at the converted files.
        for (src, dst) in &removed {
            for b in self.basket.iter_mut() {
                if b == src { *b = dst.clone(); }
            }
        }
        self.basket.retain(|p| p.exists());
        // Cache follows the conversion: removed originals drop out,
        // converted files are rebuilt on reload.
        for (src, _dst) in &removed {
            self.cache_remove_path(src);
        }
        for dst in &made {
            if !removed.iter().any(|(_, d)| d == dst) {
                self.cache_remove_path(dst);
            }
        }
        let mut msg = format!("Converted {} image(s) to {}", made.len(), fmt.label);
        if skipped > 0 { msg.push_str(&format!("; {} skipped", skipped)); }
        if !removed.is_empty() { msg.push_str(&format!("; {} original(s) removed", removed.len())); }
        self.convert_done_msg = msg.clone();
        self.set_status(msg.clone());
        // What was converted becomes the Last Used preset.
        save_convert_settings(&settings);
        // Refresh the folder (removed originals leave the list, new
        // files in this folder join it) keeping the selection on
        // surviving originals and on the new files.
        let mut keep = self.selected_paths();
        for p in &uniq { if !keep.contains(p) && p.exists() { keep.push(p.clone()); } }
        keep.extend(made.iter().cloned());
        self.reload_keep_selection(keep);
        if self.mode == Mode::View && !self.folder_loading {
            let cur_gone = self.current_photo().and_then(|i| self.photos.get(i)).map(|p| !p.path.exists()).unwrap_or(true);
            if cur_gone || self.photos.is_empty() { self.mode = Mode::Manage; }
        }
        // The person's ask: after the convert, the dialog closes
        // (its JPEG/PNG/advanced sub-dialogs with it).
        self.show_convert = false;
        self.show_convert_jpeg = false;
        self.show_convert_png = false;
        self.show_convert_generic = false;
        self.op_mark_finished(msg);
    }
    /// Draw the progress box (called at the end of dialogs() so it
    /// sits on top): current file, the batch percent bar and count,
    /// and the current-file sub-progress bar (inside the one file
    /// being worked on) while the job runs; the result line at
    /// 100% briefly, then it dismisses itself. A Close button
    /// dismisses it sooner if wanted.
    fn op_progress_window(&mut self, ctx: &Context) {
        // While a Confirm File Replace dialog is up for a clash
        // the paused transfer reached, the dialog has the centre
        // of the window to itself (the progress box sits behind
        // it, still counting the files done so far, and comes
        // back into view as soon as the dialog is answered and
        // the copy/move resumes).
        if self.paste_conflict.is_some() { return; }
        let Some(p) = &self.op_progress else { return };
        if p.finished && p.finished_at.map(|t| t.elapsed().as_millis() >= OP_HOLD_MS).unwrap_or(false) {
            self.op_progress = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(16));
        let (title, current, frac, pct, done, total, finished, final_msg, file_frac, file_pct, file_stage) = {
            let p = self.op_progress.as_ref().unwrap();
            // One `now` for both bars so the batch percent and the
            // current-file percent on this frame agree exactly.
            let now = Instant::now();
            (p.title.clone(), p.current.clone(), p.overall_fraction_at(now), p.percent_at(now), p.done, p.total, p.finished, p.final_msg.clone(), p.display_file_fraction(now), p.file_percent_at(now), p.file_stage.clone())
        };
        // Centred by hand, every frame, from the screen centre and
        // the box's own (last measured, else estimated) size — NOT
        // an egui Window anchored centre. The anchored window kept
        // the position it computed on its first frame, before its
        // size was known, and sat off-centre (right and high) until
        // its rect was recomputed a file or two later — the
        // person's "not centred until the 2nd image". A fixed-pos
        // Area at centre-minus-half-our-size is exact on the first
        // frame that matters (the job is not stepped until after a
        // paint, see step_op_job_after_paint) and re-measures itself
        // each frame for the running/finished heights.
        // Compact sizes only (picture-66: "Copy, move, etc dialog
        // is really tall"). The finished box's Close row used a
        // right_to_left/Centre layout that took the full remaining
        // height of the Area, the measured 787px then fed back as
        // next frame's box height, and the box filled the window
        // with Close stranded halfway down. The helper clamps any
        // wild measurement back to a small progress box.
        let (box_w, box_h) = op_progress_box_size(
            self.op_progress_last_w, self.op_progress_last_h,
            self.op_progress_last_finished, finished, &final_msg,
        );
        let rect = egui::Rect::from_center_size(ctx.screen_rect().center(), Vec2::new(box_w, box_h));
        let mut close = false;
        let inner = egui::Area::new(egui::Id::new("op_progress_box"))
            .fixed_pos(rect.min)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::window(&ctx.style()).show(ui, |ui| {
                    ui.set_width(340.0);
                    // Never taller than the (already clamped) box:
                    // an unbounded inner height is what let the
                    // finished Close row stretch the frame.
                    ui.set_max_height((box_h - 16.0).max(80.0));
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(title.clone()).color(TXT).size(13.5).strong());
                    });
                    ui.add_space(4.0);
                    if finished {
                        ui.label(RichText::new(&final_msg).color(TXT).size(13.0));
                    } else {
                        ui.label(RichText::new(format!("Working on {}", shorten(&current, 46))).color(TXT).size(13.0));
                    }
                    ui.add_space(6.0);
                    // Batch bar: whole files, plus the current
                    // file part-way (see overall_fraction_at), so
                    // it climbs smoothly instead of only landing
                    // on file boundaries.
                    ui.add(egui::ProgressBar::new(frac).show_percentage().desired_width(320.0));
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("Batch: {} of {} file(s) — {} complete", done, total, pct)).color(MUTED).size(12.0));
                    ui.add_space(4.0);
                    // Current-file sub-progress: inside the one
                    // file being worked on, moving through its
                    // step checkpoints (opening → writing → …)
                    // instead of jumping 0% → 100% per file.
                    ui.add(egui::ProgressBar::new(file_frac).show_percentage().desired_width(320.0));
                    ui.add_space(4.0);
                    let stage_label = if file_stage.trim().is_empty() {
                        if finished { "Current file — done".to_string() } else { "Current file".to_string() }
                    } else { file_stage.trim().to_string() };
                    ui.label(RichText::new(format!("Current file: {} — {}", stage_label, file_pct)).color(MUTED).size(12.0));
                    if finished {
                        ui.add_space(6.0);
                        // Align::Min (top), NOT Center: in a
                        // right_to_left layout Centre is the cross
                        // axis and centres the button in all the
                        // remaining height — the stranded mid-box
                        // Close of picture-66.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            if ui.button("Close").clicked() { close = true; }
                        });
                    }
                });
            });
        // Store only a sane measurement; a wild one (the 787px
        // of picture-66, or 0 before the first layout) falls
        // back to this frame's clamped box size so the feedback
        // loop can never grow the box again.
        let mw = inner.response.rect.width();
        let mh = inner.response.rect.height();
        self.op_progress_last_w = if (320.0..=440.0).contains(&mw) { mw } else { box_w };
        self.op_progress_last_h = if (80.0..=260.0).contains(&mh) { mh } else { box_h };
        self.op_progress_last_finished = finished;
        if close { self.op_progress = None; }
    }

    fn rotate_selected(&mut self, right: bool) {
        let targets = self.image_target_paths(); if targets.is_empty() { self.set_status("Select an image to rotate".to_string()); return; }
        let title = if right { "Rotate right" } else { "Rotate left" };
        self.start_op_job(OpJob::Rotate { queue: targets.clone(), targets, idx: 0, right }, title);
    }
    fn flip_selected(&mut self, horizontal: bool) {
        let targets = self.image_target_paths(); if targets.is_empty() { self.set_status("Select an image to flip / mirror".to_string()); return; }
        let title = if horizontal { "Flip horizontally" } else { "Flip vertically" };
        self.start_op_job(OpJob::Flip { queue: targets.clone(), targets, idx: 0, horizontal }, title);
    }
    /// Open Resize on the pictured targets: the viewed/selected
    /// photo for a single resize, the multi-selection for a batch
    /// (the basket when nothing is selected). The targets are
    /// captured now, so the dialog acts on those files.
    fn open_resize(&mut self) {
        let mut targets = self.image_target_paths();
        if targets.is_empty() {
            // No photo selection (e.g. a folder was clicked after the
            // photo — picture-55): resize the last photo looked at,
            // not simply the first photo in the folder.
            let fallback = self.status_photo_index().or_else(|| self.current_photo());
            if let Some(i) = fallback {
                if let Some(p) = self.photos.get(i) { targets = vec![p.path.clone()]; }
            }
        }
        // The first target's own shape links Width/Height while
        // "Preserve original aspect ratio" is on: a 755×535 photo must
        // open at 720×510 (its shape inside the 720×720 box), never as
        // a square, and later edits of one side move the other.
        let ref_dims = targets.first().and_then(|p| self.dims_for_path(p));
        self.resize_targets = targets;
        match ref_dims {
            Some((w, h)) => { self.resize_spec.ref_width = w; self.resize_spec.ref_height = h; }
            None => { self.resize_spec.ref_width = 0; self.resize_spec.ref_height = 0; }
        }
        self.resize_spec.sync_pairs_to_ref();
        self.resize_done_msg.clear();
        self.resize_help_open = false;
        self.show_resize = true;
    }
    /// A photo's displayed pixel size: from the folder listing when
    /// it is there, else from the file header (EXIF orientations 5-8
    /// swap width and height, as the listing already accounts for).
    fn dims_for_path(&self, path: &Path) -> Option<(u32, u32)> {
        if let Some(p) = self.photos.iter().find(|p| p.path == path) {
            if p.width > 0 && p.height > 0 { return Some((p.width, p.height)); }
        }
        let dims = image::io::Reader::open(path).ok()?.into_dimensions().ok()?;
        if dims.0 == 0 || dims.1 == 0 { return None; }
        match thumbnails::exif_orientation(path) {
            Some(5..=8) => Some((dims.1, dims.0)),
            _ => Some(dims),
        }
    }
    /// Where one resized file goes, per the Options box (picture-54):
    /// 0 remove/replace the original, 1 renamed copies in the source
    /// folder, 2 copies in the chosen destination folder — in the
    /// chosen output format when one is set, else the source format.
    fn resize_dest_for(&self, src: &Path, opts: &ResizeOptions) -> PathBuf {
        let ext = if opts.output_format.is_empty() {
            src.extension().unwrap_or_default().to_string_lossy().to_string()
        } else {
            convert_format(convert_format_idx(&opts.output_format)).ext.to_string()
        };
        match opts.mode {
            1 => {
                let stem = src.file_stem().unwrap_or_default().to_string_lossy();
                let name = if ext.is_empty() { format!("{}_resized", stem) } else { format!("{}_resized.{}", stem, ext) };
                src.with_file_name(name)
            }
            2 => {
                let stem = src.file_stem().unwrap_or_default().to_string_lossy();
                let name = if ext.is_empty() { stem.to_string() } else { format!("{}.{}", stem, ext) };
                let dir = if opts.dest_folder.trim().is_empty() { src.parent().map(|p| p.to_path_buf()).unwrap_or_default() } else { PathBuf::from(opts.dest_folder.trim()) };
                dir.join(name)
            }
            _ => {
                if ext.is_empty() { src.to_path_buf() } else { src.with_extension(&ext) }
            }
        }
    }
    /// Save one resized picture: in the chosen output format (with
    /// its format options, like Convert File Format) or, when
    /// keeping the original format, by destination extension.
    fn save_resized_image(img: &image::DynamicImage, dst: &Path, opts: &ResizeOptions) -> bool {
        if opts.output_format.is_empty() {
            save_dynamic_image(img, dst, opts.jpeg_quality)
        } else {
            save_converted_image(img, dst, &opts.as_convert_settings())
        }
    }
    /// Resize engine behind the dialog: percent / pixel / print
    /// sizes under `spec`, the Options folder/format choices, and
    /// the reduce-only / enlarge-only skip rule inside
    /// `resize_target_size`. `force_overwrite` is set by the Ask
    /// confirmation (1 = replace them all, 2 = skip the existing).
    fn do_resize(&mut self, targets: Vec<PathBuf>, spec: ResizeSpec, force_overwrite: Option<u8>) {
        let targets: Vec<PathBuf> = targets.into_iter().filter(|p| p.is_file()).collect();
        if targets.is_empty() {
            self.resize_done_msg = "Select an image to resize first".to_string();
            self.set_status(self.resize_done_msg.clone());
            return;
        }
        let opts = self.resize_options.clone();
        let overwrite = force_overwrite.unwrap_or(opts.overwrite.min(3));
        let mut plan: Vec<(PathBuf, PathBuf)> = targets.iter().map(|s| (s.clone(), self.resize_dest_for(s, &opts))).collect();
        // Overwrite existing = Ask: stop and ask before touching anything.
        // Replacing a file in place is not a clash; a changed-format
        // destination that already exists is.
        let conflicts = plan.iter().filter(|(s, d)| d != s && d.exists()).count();
        if overwrite == 0 && conflicts > 0 {
            self.resize_pending = Some((targets, spec, conflicts));
            self.set_status(format!("{} destination file(s) already exist — choose Replace, Skip or Cancel", conflicts));
            return;
        }
        if overwrite == 3 {
            for (_, d) in plan.iter_mut() {
                // unique_dest only for files pre-existing outside the plan targets
                if d.exists() && !targets.contains(d) { *d = unique_dest(d); }
            }
        }
        // Run as a job so the progress box shows while the (possibly
        // many) files are resized one by one, then dismisses itself.
        let _ = self.start_op_job(OpJob::Resize { plan, targets, spec, opts, overwrite, idx: 0, done: Vec::new(), removed: Vec::new(), skipped: 0 }, "Resize images");
    }
    /// Open the Convert File Format dialog on the current selection
    /// (or, with `from_basket`, on the whole basket — the basket
    /// strip's own Convert entries, picture-7's basket menu).
    fn open_convert(&mut self, from_basket: bool) {
        let mut targets: Vec<PathBuf> = Vec::new();
        let src = if from_basket { self.basket_target_paths() } else { self.image_target_paths() };
        for p in src {
            if p.is_file() && !targets.contains(&p) { targets.push(p); }
        }
        self.convert_targets = targets;
        self.convert_done_msg.clear();
        self.convert_help_open = false;
        self.show_convert_jpeg = false;
        self.show_convert_png = false;
        self.show_convert_generic = false;
        self.show_convert = true;
    }
    /// The Convert File Format engine behind the dialog (and the
    /// "Last Used Settings" menu entries): converts `targets` per
    /// `settings`, honouring output location, created subfolder,
    /// overwrite choice, and the preserve/remove ticks. With
    /// Overwrite = Ask and a clash, nothing is touched yet and the
    /// Replace/Skip question is left pending (`force_overwrite`
    /// answers it: 1 replace, 2 skip).
    fn do_convert(&mut self, targets: Vec<PathBuf>, settings: ConvertSettings, force_overwrite: Option<u8>) {
        let mut uniq: Vec<PathBuf> = Vec::new();
        for p in targets {
            if p.is_file() && !uniq.contains(&p) { uniq.push(p); }
        }
        let fmt = convert_format(settings.format_idx);
        if uniq.is_empty() {
            self.convert_done_msg = "Select an image to convert first".to_string();
            self.set_status(self.convert_done_msg.clone());
            return;
        }
        if !convert_format_supported(fmt.code) {
            let msg = format!("Conversion to {} is not supported in this version — {} image(s) skipped", fmt.label, uniq.len());
            self.convert_done_msg = msg.clone();
            self.set_status(msg);
            return;
        }
        let overwrite = force_overwrite.unwrap_or(settings.overwrite.min(3));
        let plan: Vec<(PathBuf, PathBuf)> = uniq.iter().map(|s| (s.clone(), convert_dest_for(s, &settings))).collect();
        // Converting a file onto itself (same folder, same format)
        // counts as a clash too: Ask must confirm the re-encode.
        let conflicts = plan.iter().filter(|(s, d)| d.exists()).count();
        if overwrite == 0 && conflicts > 0 {
            self.convert_pending = Some((uniq, settings, conflicts));
            self.set_status(format!("{} destination file(s) already exist — choose Replace, Skip or Cancel", conflicts));
            return;
        }
        // Run on the background worker so the progress box shows
        // (and keeps repainting) while the files are converted one
        // by one — encoding a large photo no longer freezes the
        // window on the UI thread until it is already done.
        let _ = self.start_convert_worker(plan, uniq, settings, overwrite);
    }
    fn duplicate_paths(&mut self, targets: Vec<PathBuf>) {
        let targets: Vec<PathBuf> = targets.into_iter().filter(|p| !is_protected_root(p)).collect();
        if targets.is_empty() { return; }
        let _ = self.start_op_job(OpJob::Duplicate { targets, idx: 0, made: Vec::new() }, "Duplicate");
    }
    fn delete_paths(&mut self, targets: Vec<PathBuf>) {
        self.start_delete(targets, None);
    }
    /// Start a delete job; `landing` is Some(place) only when the
    /// delete was confirmed in the big View (the next photo then
    /// takes the deleted one's place when the job finishes).
    fn start_delete(&mut self, targets: Vec<PathBuf>, landing: Option<Option<usize>>) {
        // This PC and drive roots can never be deleted.
        let targets: Vec<PathBuf> = targets.into_iter().filter(|p| !is_protected_root(p)).collect();
        if targets.is_empty() { return; }
        let _ = self.start_op_job(OpJob::Delete { targets, idx: 0, deleted: Vec::new(), landing }, "Delete");
    }
    // Confirm the Delete dialog (its Delete button, or Enter while it is
    // open). Enter/Esc handling lives in handle_keys — the dialog only
    // ever opens on Del or from a menu. In the big View the deleted photo
    // cannot stay on screen: land on the next photo at the same place in
    // the list, or back in the folder view when no photos remain.
    fn confirm_delete(&mut self) {
        let targets = self.target_paths();
        let was_view = self.mode == Mode::View;
        let cur = self.current_photo();
        let vis_before = self.visible_indices();
        let pos_before = cur.and_then(|c| vis_before.iter().position(|&x| x == c));
        self.show_delete = false;
        // In the big View the deleted photo cannot stay on screen:
        // the job's finish step lands on the next photo at the same
        // place (or back in the folder view when none remain).
        let landing = if was_view { Some(pos_before) } else { None };
        self.start_delete(targets, landing);
    }
    // Cancel the Delete dialog (its Cancel button, or Esc while it is
    // open): nothing is deleted and the current view — including the big
    // single-photo View — stays exactly where it was.
    fn cancel_delete(&mut self) {
        self.show_delete = false;
        self.set_status("Delete cancelled".to_string());
    }
    /// Start a copy/move of `targets` into `dest_folder`. The
    /// job starts copying/moving right away, file by file; when
    /// it reaches a file whose plain destination name is already
    /// taken, `step_op_job` pauses it there and the Confirm File
    /// Replace dialog shows for that one clash (see
    /// `pause_transfer_for_conflict`) — once per clash, as the
    /// files move/copy progress, as in the original app.
    fn begin_file_transfer(&mut self, transfer: FileTransfer, targets: Vec<PathBuf>, dest_folder: PathBuf) -> bool {
        if self.paste_conflict.is_some() {
            self.set_status("Please answer the file-clash question first".to_string());
            return false;
        }
        self.paste_conflict_policy = None;
        let plan = vec![PlannedDest::Auto; targets.len()];
        self.start_file_transfer_job(transfer, targets, dest_folder, plan)
    }
    /// Pause the running transfer job at the clash on its file
    /// `at` and put up the Confirm File Replace dialog for that
    /// one file. The job itself stays in `op_job`, untouched and
    /// unstepped while the dialog is up; the dialog's preview
    /// choices carry over from the previous clash's dialog.
    fn pause_transfer_for_conflict(&mut self, job: &OpJob, at: usize) {
        let (transfer, targets, dest_folder) = match job {
            OpJob::CopyTo { targets, dest, .. } => (FileTransfer::CopyTo, targets.clone(), dest.clone()),
            OpJob::MoveTo { targets, dest, .. } => (FileTransfer::MoveTo, targets.clone(), dest.clone()),
            OpJob::Paste { sources, dest_folder, cut, label, .. } => {
                (FileTransfer::Paste { cut: *cut, label: label.clone() }, sources.clone(), dest_folder.clone())
            }
            _ => return,
        };
        let mut pending = PasteConflictPending {
            transfer,
            targets,
            dest_folder,
            current_index: at,
            apply_all: false,
            preview_mode: self.conflict_preview_mode,
            scroll_unison: self.conflict_scroll_unison,
            options_open: false,
            zoom: 1.0,
            pan_dest: Vec2::ZERO,
            pan_src: Vec2::ZERO,
            rename_text: String::new(),
            replace_focused: false,
            info: None,
        };
        pending.init_view();
        if let Some((_, src, _)) = pending.current() {
            self.set_status(format!("{} already exists in the destination — choose Replace or Skip for this file, or Cancel the rest", op_file_name(&src)));
        }
        self.paste_conflict = Some(pending);
    }
    /// Remember the dialog's menu choices (preview size, Scroll
    /// in Unison) from the pending clash being answered, so the
    /// next clash's dialog (a fresh one, when the job pauses
    /// again) opens the way the person left this one.
    fn remember_conflict_dialog_choices(&mut self, pending: &PasteConflictPending) {
        self.conflict_preview_mode = pending.preview_mode;
        self.conflict_scroll_unison = pending.scroll_unison;
    }
    /// Actually start the transfer job with its per-item plan.
    fn start_file_transfer_job(&mut self, transfer: FileTransfer, targets: Vec<PathBuf>, dest_folder: PathBuf, plan: Vec<PlannedDest>) -> bool {
        let title = transfer.title();
        match transfer {
            FileTransfer::Paste { cut, label } => {
                self.start_op_job(OpJob::Paste { sources: targets, dest_folder, cut, idx: 0, n: 0, label, plan, skipped: 0 }, &title)
            }
            FileTransfer::CopyTo => {
                self.start_op_job(OpJob::CopyTo { targets, dest: dest_folder, idx: 0, n: 0, plan, skipped: 0 }, &title)
            }
            FileTransfer::MoveTo => {
                self.start_op_job(OpJob::MoveTo { targets, dest: dest_folder, idx: 0, n: 0, moved: Vec::new(), plan, skipped: 0 }, &title)
            }
        }
    }
    /// Answer the current name-clash question: Replace overwrites
    /// the file/folder already there, Skip leaves this item out.
    /// The answer is written into the paused job's plan for this
    /// file, the dialog closes, and the job resumes from there —
    /// reaching the next clash pauses it again with a fresh
    /// dialog. With "Apply to all" ticked the same answer is
    /// also remembered (`paste_conflict_policy`) and settles
    /// every later clash of this transfer without a dialog.
    fn answer_paste_conflict(&mut self, choice: ConflictChoice) {
        let Some(pending) = self.paste_conflict.clone() else { return };
        let Some((i, src, _dst)) = pending.current() else {
            self.paste_conflict = None;
            return;
        };
        self.remember_conflict_dialog_choices(&pending);
        if pending.apply_all {
            self.paste_conflict_policy = Some(choice);
        }
        let planned = match choice {
            ConflictChoice::Replace => PlannedDest::Force(pending.dest_folder.join(src.file_name().unwrap_or_default())),
            ConflictChoice::Skip => PlannedDest::Skip,
        };
        self.paste_conflict = None;
        match self.op_job.as_mut() {
            Some(job) => {
                // The paused job: record the answer in its plan
                // and let stepping resume it from this file.
                if let Some(plan) = job.transfer_plan_mut() {
                    if let Some(slot) = plan.get_mut(i) { *slot = planned; }
                }
            }
            None => {
                // A hand-staged question with no running job (the
                // screenshot demos): start the transfer with this
                // answer already in its plan.
                let mut plan = vec![PlannedDest::Auto; pending.targets.len()];
                if let Some(slot) = plan.get_mut(i) { *slot = planned; }
                self.start_file_transfer_job(pending.transfer, pending.targets, pending.dest_folder, plan);
            }
        }
    }
    /// The dialog's Rename button (“Rename … to:”): bring the
    /// incoming file in under the typed name instead of the
    /// clashing plain name, so both files are kept. The typed
    /// name is a plain file name (no folder parts); if that
    /// name is also taken at the destination, a free variant
    /// is used rather than overwriting a third file. The
    /// source file itself is not renamed — for a move it
    /// simply lands under the new name. Returns false —
    /// keeping the dialog open — for an unusable name.
    fn paste_conflict_rename_current(&mut self, new_name: &str) -> bool {
        let Some(mut pending) = self.paste_conflict.clone() else { return false };
        let Some((i, _src, dst)) = pending.current() else { return false };
        let new_name = new_name.trim();
        let bad_chars = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        if new_name.is_empty() || new_name == "." || new_name == ".."
            || new_name.chars().any(|c| bad_chars.contains(&c) || c.is_control()) {
            self.set_status("Type a plain file name for the renamed copy (no folder, and none of < > : \" / \\ | ? *)".to_string());
            return false;
        }
        let wanted = pending.dest_folder.join(new_name);
        let dest = if wanted == dst || !wanted.exists() {
            wanted
        } else {
            unique_dest(&wanted)
        };
        self.remember_conflict_dialog_choices(&pending);
        self.paste_conflict = None;
        match self.op_job.as_mut() {
            Some(job) => {
                if let Some(plan) = job.transfer_plan_mut() {
                    if let Some(slot) = plan.get_mut(i) { *slot = PlannedDest::Force(dest.clone()); }
                }
            }
            None => {
                let mut plan = vec![PlannedDest::Auto; pending.targets.len()];
                if let Some(slot) = plan.get_mut(i) { *slot = PlannedDest::Force(dest.clone()); }
                self.start_file_transfer_job(pending.transfer, pending.targets, pending.dest_folder, plan);
            }
        }
        self.set_status(format!("Incoming file will be brought in as “{}”", dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
        true
    }
    /// Cancel the rest of the paused transfer: the files already
    /// copied/moved before this clash stay done (the job is
    /// finished now, with its counts so far — cache, clipboard
    /// and folder reload follow-ups included); the clashing
    /// file and everything after it are not done.
    fn cancel_paste_conflict(&mut self) {
        let Some(pending) = self.paste_conflict.take() else { return };
        self.remember_conflict_dialog_choices(&pending);
        self.paste_conflict_policy = None;
        match self.op_job.take() {
            Some(job) => {
                let done = job.transfer_done_count();
                let verb = if pending.transfer.is_move() { "moved" } else { "copied" };
                self.finish_op_job(job);
                let msg = format!("Cancelled — {} {} item(s); the rest were not done", verb, done);
                self.set_status(msg.clone());
                if let Some(p) = &mut self.op_progress {
                    p.final_msg = msg;
                    p.finished = true;
                    p.finished_at = Some(Instant::now());
                }
            }
            None => {
                self.set_status("Cancelled — nothing was copied, moved or replaced".to_string());
            }
        }
    }
    fn copy_to_folder(&mut self, targets: Vec<PathBuf>) {
        let targets: Vec<PathBuf> = targets.into_iter().filter(|p| !is_protected_root(p)).collect();
        if targets.is_empty() { return; }
        if let Some(dest) = rfd::FileDialog::new().set_title("Copy to folder").pick_folder() {
            self.begin_file_transfer(FileTransfer::CopyTo, targets, dest);
        }
    }
    fn move_to_folder(&mut self, targets: Vec<PathBuf>) {
        let targets: Vec<PathBuf> = targets.into_iter().filter(|p| !is_protected_root(p)).collect();
        if targets.is_empty() { return; }
        if let Some(dest) = rfd::FileDialog::new().set_title("Move to folder").pick_folder() {
            self.begin_file_transfer(FileTransfer::MoveTo, targets, dest);
        }
    }
    /// Ctrl+C / Ctrl+X and the Copy/Cut menu items: remember the
    /// paths here AND put them on the Windows file clipboard
    /// (CF_HDROP, with the Preferred DropEffect copy/move), so
    /// Ctrl+V works in this app, in Explorer, and the other way
    /// round — exactly as the person asked ("should work as
    /// Windows Explorer works").
    fn set_file_clipboard(&mut self, paths: Vec<PathBuf>, cut: bool) {
        let paths: Vec<PathBuf> = paths.into_iter().filter(|p| !is_protected_root(p)).collect();
        if paths.is_empty() {
            self.set_status("Select a photo or folder first".to_string());
            return;
        }
        write_clipboard_files(&paths, cut);
        let first = paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        self.set_status(format!(
            "{} {} item(s){} — Ctrl+V in a folder to {}",
            if cut { "Cut" } else { "Copied" },
            paths.len(),
            if paths.len() == 1 && !first.is_empty() { format!(" (“{}”)", first) } else { String::new() },
            if cut { "move them there" } else { "copy them there" }
        ));
        self.clip_paths = paths;
        self.clip_cut = cut;
    }
    /// Start the copy/move job behind Paste and drag-and-drop.
    /// `label` is "Paste", "Copy" or "Move" (what the progress box
    /// and the finish message call it). The destination is captured
    /// now, so navigating away cannot retarget the job mid-flight.
    fn start_paste_job(&mut self, sources: Vec<PathBuf>, dest_folder: PathBuf, cut: bool, label: &str) -> bool {
        let sources: Vec<PathBuf> = sources.into_iter().filter(|p| !is_protected_root(p) && p.exists()).collect();
        if sources.is_empty() { return false; }
        // Guard: a folder can never be copied/moved into itself.
        let sources: Vec<PathBuf> = sources.into_iter().filter(|p| !(p.is_dir() && dest_folder.starts_with(p))).collect();
        if sources.is_empty() {
            self.set_status("A folder can't be pasted into itself".to_string());
            return false;
        }
        // A cut pasted back into the folder its files already live
        // in does nothing in Explorer — say so instead of silently
        // "pasting" zero items.
        if cut && sources.iter().all(|p| p.parent() == Some(dest_folder.as_path())) {
            self.set_status("Those item(s) are already in this folder".to_string());
            return false;
        }
        self.begin_file_transfer(FileTransfer::Paste { cut, label: label.to_string() }, sources, dest_folder)
    }
    /// Ctrl+V / Paste menu: paste into the open folder, or into
    /// `dest` when a folder's own menu (folder tile, tree row)
    /// asked. Files on the Windows clipboard (copied in Explorer,
    /// or by this app) win; the internal list is the fallback for
    /// when something else replaced the clipboard text meanwhile.
    fn paste_clipboard(&mut self) { self.paste_into(None); }
    fn paste_into(&mut self, dest: Option<PathBuf>) {
        let dest_folder = dest.unwrap_or_else(|| self.folder.clone());
        if is_this_pc(&dest_folder) || dest_folder.as_os_str().is_empty() {
            self.set_status("Open a real folder first, then paste".to_string());
            return;
        }
        let (sources, cut) = match read_clipboard_files() {
            Some((paths, cut)) if !paths.is_empty() => (paths, cut),
            _ if !self.clip_paths.is_empty() => (self.clip_paths.clone(), self.clip_cut),
            _ => {
                self.set_status("Nothing to paste yet — select a photo or folder and press Ctrl+C (in this app or in Explorer)".to_string());
                return;
            }
        };
        let label = if cut { "Move" } else { "Paste" };
        self.start_paste_job(sources, dest_folder, cut, label);
    }
    /// A drag released over a folder (tile, tree row, breadcrumb or
    /// the gallery's blank area): Ctrl = copy, Shift = move, no
    /// modifier = Explorer's rule (same drive moves, another drive
    /// copies). Dropping back on the same folder with no modifier
    /// (a move onto itself) does nothing; Ctrl+drop there copies.
    fn drop_paths(&mut self, sources: Vec<PathBuf>, dest: PathBuf, ctrl: bool, shift: bool) {
        if is_this_pc(&dest) || is_protected_root(&dest) { return; }
        let cut = matches!(drop_kind(&sources, &dest, ctrl, shift), DropKind::Move);
        let label = if cut { "Move" } else { "Copy" };
        self.start_paste_job(sources, dest, cut, label);
    }
    /// Blank-space menu entry point (right-click on empty gallery
    /// space): Paste here, New Folder, Select All, Refresh.
    fn blank_gallery_menu(&mut self, ui: &mut egui::Ui) {
        let has_clip = !self.clip_paths.is_empty()
            || matches!(read_clipboard_files(), Some((p, _)) if !p.is_empty());
        if ui.add_enabled(has_clip, egui::Button::new("Paste    Ctrl+V")).clicked() { self.paste_clipboard(); ui.close_menu(); }
        if ui.button("New Folder").clicked() { self.create_new_folder(); ui.close_menu(); }
        ui.separator();
        if ui.button("Select All    Ctrl+A").clicked() { self.select_all(); ui.close_menu(); }
        if ui.button("Refresh").clicked() { self.load_folder(); ui.close_menu(); }
    }
    fn select_all(&mut self) {
        self.selected_folders = self.folders.clone();
        self.selected = self.photos.iter().enumerate().map(|(i, _)| i).collect();
        self.focused = self.selected.first().copied();
        self.last_clicked = self.focused;
        self.set_status(format!("Selected {} item(s)", self.folders.len() + self.photos.len()));
    }
    /// New Folder in the open folder (the blank-space menu, as in
    /// Explorer): create it, select it, and open Rename on it so
    /// its name can be typed straight away.
    fn create_new_folder(&mut self) {
        if is_this_pc(&self.folder) || self.folder.as_os_str().is_empty() {
            self.set_status("Open a real folder first, then make a new folder inside it".to_string());
            return;
        }
        let mut name = "New folder".to_string();
        let mut n = 1;
        while self.folder.join(&name).exists() {
            n += 1;
            name = format!("New folder ({})", n);
        }
        let path = self.folder.join(&name);
        match fs::create_dir(&path) {
            Ok(()) => {
                self.reload_keep_selection(vec![path.clone()]);
                self.selected_folders = vec![path];
                self.rename_text = name;
                self.rename_needs_focus = true;
                self.show_rename = true;
            }
            Err(e) => self.set_status(format!("Could not create the folder: {}", e)),
        }
    }
    /// Compatibility wrapper for the old `{name}`/`{n:03}` pattern
    /// dialog: translate the pattern into Template tokens and run the
    /// full Batch Rename engine.
    fn bulk_rename_execute(&mut self, targets: Vec<PathBuf>, pattern: &str) {
        let template = pattern
            .replace("{n:03}", "###")
            .replace("{name}", "*")
            .replace("{n}", "#")
            .replace("{ext}", "");
        let mut settings = RenameSettings::default();
        settings.template = template;
        let _ = self.execute_batch_rename(targets, &settings);
    }

    /// Start renaming `targets` to the names the wizard previewed,
    /// as a progress job. Two-phase (via temp names) so names can
    /// swap without colliding; a name that already exists outside
    /// this rename set is skipped unless "Automatically resolve
    /// naming conflicts" is set, in which case _1, _2… is appended.
    /// When the job finishes, `rename_finals` holds the new paths in
    /// the same order (skipped files keep their old path), and a
    /// wizard left open previews those renamed files.
    fn execute_batch_rename(&mut self, targets: Vec<PathBuf>, settings: &RenameSettings) -> Vec<PathBuf> {
        let mut uniq: Vec<PathBuf> = Vec::new();
        for t in targets {
            if !is_protected_root(&t) && !uniq.contains(&t) { uniq.push(t); }
        }
        if uniq.is_empty() { return Vec::new(); }
        let infos = self.rename_target_infos(&uniq);
        let names = batch_rename_names(&infos, settings);
        // Plan destinations; skip unchanged names and (unless resolving)
        // names that belong to a file outside this rename set.
        let mut plan: Vec<Option<PathBuf>> = Vec::new();
        let mut skipped = 0usize;
        for (i, src) in uniq.iter().enumerate() {
            let parent = src.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let mut dst = parent.join(&names[i]);
            if dst == *src {
                plan.push(Some(src.clone()));
                continue;
            }
            if dst.exists() && !uniq.contains(&dst) {
                if settings.resolve_conflicts {
                    dst = unique_dest(&dst);
                } else {
                    skipped += 1;
                    plan.push(None);
                    continue;
                }
            }
            plan.push(Some(dst));
        }
        // Run the two phases as a job (phase 1: every planned file
        // moves to a temp name, phase 2: temp names become the new
        // names) so the progress box shows while many files rename.
        // The new paths land in `rename_finals` when the job finishes
        // (tests and the wizard read them from there).
        let from_wizard = self.show_bulk_rename;
        let _ = self.start_op_job(OpJob::Rename {
            temps: vec![None; uniq.len()],
            finals: uniq.clone(),
            plan, uniq, phase: 1, idx: 0, renamed: 0, skipped, from_wizard,
        }, "Batch rename");
        Vec::new()
    }
    fn rename_single_execute(&mut self, new_stem: &str) {
        let new_stem = new_stem.trim().trim_matches('.');
        if new_stem.is_empty() { return; }
        let targets = self.target_paths();
        if let Some(src) = targets.first() {
            if is_protected_root(src) {
                self.set_status("This PC and drives can't be renamed — open the drive and rename a folder inside it".to_string());
                return;
            }
            // Folders have no extension to preserve: the text is the whole name.
            let dst = if src.is_dir() {
                unique_dest(&src.with_file_name(new_stem.to_string()))
            } else {
                let ext = src.extension().unwrap_or_default().to_string_lossy().to_string();
                unique_dest(&src.with_file_name(if ext.is_empty() { new_stem.to_string() } else { format!("{}.{}", new_stem, ext) }))
            };
            let was_folder = src.is_dir();
            if fs::rename(src, &dst).is_ok() {
                if !was_folder { descriptions::move_companions(src, &dst); }
                self.cache_rename_path(src, &dst);
                self.set_status(format!("Renamed {} to {}", if was_folder { "folder" } else { "image" }, dst.file_name().unwrap_or_default().to_string_lossy()));
                // Keep the basket pointing at a renamed photo.
                for b in self.basket.iter_mut() { if *b == *src { *b = dst.clone(); } }
            }
            self.reload_keep_selection(vec![dst]);
        }
    }

    fn view_texture(&mut self, ctx: &Context, path: &Path) -> Option<TextureHandle> {
        if let Some(h) = self.view_cache.get(path) { return Some(h.clone()); }
        let started = Instant::now();
        let img = thumbnails::open_image(path).ok()?;
        // Same upright orientation as the thumbnails, so View shows the
        // photo the same way up (and the same shape) as its thumbnail.
        let img = thumbnails::apply_exif_orientation(img, thumbnails::exif_orientation(path).unwrap_or(1));
        // Keep the photo at its TRUE pixel size: the single-image view
        // fits it by shrinking only (never enlarging past 100%), and a
        // press-and-hold must show actual pixels at 1:1. Pre-shrinking
        // the texture to a bounding box (as before) made every one of
        // those percentages a fiction — a 704x1520 portrait became a
        // ~556x1200 texture, so "100%" was never the photo's own pixels.
        let img = img.to_rgba8();
        self.view_load_times.insert(path.to_path_buf(), started.elapsed().as_secs_f64());
        let size = [img.width() as usize, img.height() as usize];
        let ci = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
        let h = ctx.load_texture(format!("view-{}", path.display()), ci, egui::TextureOptions::LINEAR);
        self.view_cache.insert(path.to_path_buf(), h.clone());
        Some(h)
    }

    fn open_in_view(&mut self, idx: usize) {
        if self.photos.get(idx).is_none() { return; }
        self.selected_folders.clear();
        self.selected = vec![idx]; self.focused = Some(idx); self.last_clicked = Some(idx);
        self.mode = Mode::View;
        // Zoom Lock carries its percentage into the opened photo too;
        // otherwise a fresh single-image view starts fitted.
        if self.zoom_lock && self.view_effective_zoom > 0.0 {
            self.view_zoom_mode = ZoomMode::Custom;
            self.view_zoom = Some(self.view_effective_zoom);
        } else {
            self.view_zoom_mode = ZoomMode::FitImage;
            self.view_zoom = None;
        }
        if !self.pan_lock { self.view_pan = Vec2::ZERO; }
        self.view_wheel_acc = 0.0;
        self.view_press_since = None; self.view_hold_saved = None; self.view_hold_pan = Vec2::ZERO;
    }
    fn step_photo(&mut self, delta: isize) {
        let vis = self.visible_indices();
        if vis.is_empty() { return; }
        let cur = self.current_photo().unwrap_or(vis[0]);
        let pos = vis.iter().position(|x| *x == cur).unwrap_or(0) as isize;
        // At the ends of the list there is no wrap-around (the person
        // confirmed): Previous on the first photo stays on the first,
        // Next on the last photo stays on the last.
        let np = (pos + delta).clamp(0, vis.len() as isize - 1) as usize;
        let idx = vis[np];
        self.selected_folders.clear();
        self.selected = vec![idx]; self.focused = Some(idx); self.last_clicked = Some(idx);
        // Stepping to another photo: Fit Image / Full Size / Fit Width /
        // Fit Height stay in force (recomputed for the new photo in
        // view_mode); a one-off Custom zoom returns to Fit Image —
        // unless Zoom Lock is on, which keeps the exact percentage.
        // Pan Lock likewise keeps the pan spot; otherwise re-centre.
        // (The press-and-hold state was for the previous photo.)
        if self.zoom_lock && self.view_effective_zoom > 0.0 {
            self.view_zoom_mode = ZoomMode::Custom;
            self.view_zoom = Some(self.view_effective_zoom);
        } else if self.view_zoom_mode == ZoomMode::Custom {
            self.view_zoom_mode = ZoomMode::FitImage;
            self.view_zoom = None;
        }
        if !self.pan_lock { self.view_pan = Vec2::ZERO; }
        self.view_press_since = None; self.view_hold_saved = None; self.view_hold_pan = Vec2::ZERO;
    }

    /// The blurry/subjectless badges to actually show for a photo,
    /// honouring Tools > Settings... (the switches only hide the
    /// nudge — scores, description text and quality-word search
    /// are untouched).
    fn visible_quality_badges(&self, photo: &Photo) -> Vec<(String, bool)> {
        descriptions::visible_quality_badges(
            photo.blurry,
            photo.subjectless,
            self.settings.show_blurry_nudges,
            self.settings.show_subjectless_nudges,
        )
    }

    // ======================= chrome =======================
    fn top_bar(&mut self, ctx: &Context) {
        egui::TopBottomPanel::top("topbar").frame(egui::Frame::none().fill(TOP_BG)).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                ui.menu_button(RichText::new("File").color(TXT).size(12.5), |ui| {
                    if ui.button("Open Folder...    Ctrl+O").clicked() { if let Some(p) = rfd::FileDialog::new().pick_folder() { self.navigate_to(p); } ui.close_menu(); }
                    if ui.button("Open Image...").clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("Images", &["jpg", "jpeg", "png", "bmp", "gif", "webp"]).pick_file() {
                            if let Some(par) = p.parent().map(|x| x.to_path_buf()) {
                                if par != self.folder { self.folder = par; self.load_folder(); }
                                if let Some(i) = self.photos.iter().position(|x| x.path == p) { self.open_in_view(i); }
                                else if self.folder_loading { self.pending_focus_path = Some(p.clone()); }
                            }
                        } ui.close_menu();
                    }
                    if ui.button("Open Containing Folder").clicked() { self.open_containing(); ui.close_menu(); }
                    if ui.button("Set as Default Image Viewer...").clicked() {
                        match register_default_viewer() {
                            Ok(m) => self.set_status(m),
                            Err(m) => self.set_status(m),
                        }
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Exit").clicked() { ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
                });
                ui.menu_button(RichText::new("Edit").color(TXT).size(12.5), |ui| {
                    if ui.button("Add to Image Basket    Ctrl+B").clicked() { self.add_selected_to_basket(); ui.close_menu(); }
                    if ui.button("Remove from Image Basket    Alt+X").clicked() { self.remove_selected_from_basket(); ui.close_menu(); }
                    ui.separator();
                    if ui.button("Copy    Ctrl+C").clicked() { let t = self.target_paths(); self.set_file_clipboard(t, false); ui.close_menu(); }
                    if ui.button("Cut    Ctrl+X").clicked() { let t = self.target_paths(); self.set_file_clipboard(t, true); ui.close_menu(); }
                    if ui.button("Paste    Ctrl+V").clicked() { self.paste_clipboard(); ui.close_menu(); }
                    ui.separator();
                    if ui.button("Duplicate").clicked() { let t = self.target_paths(); self.duplicate_paths(t); ui.close_menu(); }
                    if ui.button("Delete    Delete").clicked() { self.show_delete = true; ui.close_menu(); }
                    if ui.button("Rename    F2").clicked() { self.open_rename(); ui.close_menu(); }
                    if ui.button("Batch Rename...").clicked() { self.open_batch_rename(); ui.close_menu(); }
                });
                ui.menu_button(RichText::new("View").color(TXT).size(12.5), |ui| {
                    if ui.button("Manage (folder view)").clicked() { self.mode = Mode::Manage; ui.close_menu(); }
                    if ui.button("View Image    Enter").clicked() { if let Some(i) = self.current_photo() { self.open_in_view(i); } ui.close_menu(); }
                    if ui.button("Map").clicked() { self.mode = Mode::Map; ui.close_menu(); }
                    if ui.button("Timeline").clicked() { self.mode = Mode::Timeline; ui.close_menu(); }
                    if ui.button(if self.face_pending_label().starts_with("People") && self.face_ui.pending_total > 0 { "People (face recognition)" } else { "People (face recognition)" }).clicked() { self.mode = Mode::People; ui.close_menu(); }
                    if ui.button(if self.face_ui.faces_on { "Faces overlay: on" } else { "Faces overlay: off" }).clicked() { self.face_ui.faces_on = !self.face_ui.faces_on; ui.close_menu(); }
                    ui.separator();
                    if ui.button(if self.fullscreen { "Exit Full Screen" } else { "Full Screen    F" }).clicked() { self.fullscreen = !self.fullscreen; ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen)); ui.close_menu(); }
                    if ui.button("Fit to Window    Num *").clicked() { self.view_zoom_mode = ZoomMode::FitImage; self.view_zoom = None; self.view_pan = Vec2::ZERO; ui.close_menu(); }
                });
                ui.menu_button(RichText::new("Panes").color(TXT).size(12.5), |ui| {
                    if ui.button(if self.basket_open { "Hide Basket" } else { "Show Basket" }).clicked() { self.basket_open = !self.basket_open; ui.close_menu(); }
                    if ui.button("Walkthrough...").clicked() { self.walkthrough_open = true; self.walkthrough_step = 0; ui.close_menu(); }
                });
                ui.menu_button(RichText::new("Tools").color(TXT).size(12.5), |ui| {
                    if ui.button("Rotate Right    Ctrl+J").clicked() { self.rotate_selected(true); ui.close_menu(); }
                    if ui.button("Rotate Left").clicked() { self.rotate_selected(false); ui.close_menu(); }
                    if ui.button("Flip Horizontally").clicked() { self.flip_selected(true); ui.close_menu(); }
                    if ui.button("Flip Vertically").clicked() { self.flip_selected(false); ui.close_menu(); }
                    if ui.button("Resize...").clicked() { self.open_resize(); ui.close_menu(); }
                    if ui.button("Convert File Format...").clicked() { self.open_convert(false); ui.close_menu(); }
                    ui.separator();
                    if ui.button("Cache Maintenance...").clicked() { self.show_cache_maintenance = true; self.cache_maint_msg.clear(); ui.close_menu(); }
                    if ui.button("Face Recognition — People...").clicked() { self.mode = Mode::People; ui.close_menu(); }
                    if ui.button("Automation: CLI and MCP...").clicked() { self.show_automation = true; ui.close_menu(); }
                    ui.separator();
                    if ui.button("Settings...").clicked() { self.show_settings = true; ui.close_menu(); }
                });
                ui.menu_button(RichText::new("Process").color(TXT).size(12.5), |ui| {
                    if ui.button("Batch Convert...").clicked() { self.open_convert(true); ui.close_menu(); }
                    if ui.button("Batch Rotate / Flip").clicked() { let t = self.target_paths(); let _ = t; self.rotate_selected(true); ui.close_menu(); }
                    if ui.button("Properties...    Alt+Enter").clicked() { self.show_props = true; ui.close_menu(); }
                });
                ui.menu_button(RichText::new("Help").color(TXT).size(12.5), |ui| {
                    if ui.button("Walkthrough").clicked() { self.walkthrough_open = true; self.walkthrough_step = 0; ui.close_menu(); }
                    ui.label(RichText::new("ThunderCraft — a simple photo viewer").color(MUTED));
                });
                // centered title
                let title = match self.mode {
                    Mode::View => self.current_photo().and_then(|i| self.photos.get(i)).map(|p| format!("{} - ThunderCraft", p.name)).unwrap_or_else(|| "ThunderCraft".to_string()),
                    _ => format!("{} - ThunderCraft", self.folder.file_name().unwrap_or_default().to_string_lossy()),
                };
                ui.allocate_ui_with_layout(Vec2::new(ui.available_width() * 0.42, 18.0), egui::Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                    ui.label(RichText::new(title).color(Color32::from_rgb(170, 170, 170)).size(12.5));
                });
                ui.label(RichText::new("?").color(MUTED));
            });
            { let r = ui.max_rect(); ui.painter().line_segment([egui::pos2(r.left(), r.bottom()), egui::pos2(r.right(), r.bottom())], Stroke::new(1.0_f32, LINE)); }
        });
    }

    fn tab_row(&mut self, ctx: &Context) {
        egui::TopBottomPanel::top("tabbar").frame(egui::Frame::none().fill(BAR_BG)).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(3.0, 0.0);
                ui.menu_button(RichText::new("Workspaces").color(TXT).size(12.5), |ui| {
                    if ui.button("Manage workspace").clicked() { self.mode = Mode::Manage; ui.close_menu(); }
                });
                if ui.button(RichText::new("Import").color(TXT)).clicked() { if let Some(p) = rfd::FileDialog::new().pick_folder() { self.navigate_to(p); } }
                ui.menu_button(RichText::new("Batch").color(TXT), |ui| {
                    if ui.button("Convert File Format...").clicked() { self.open_convert(false); ui.close_menu(); }
                    if ui.button("Rotate / Flip  Ctrl+J").clicked() { self.rotate_selected(true); ui.close_menu(); }
                    if ui.button("Resize...  Ctrl+R").clicked() { self.open_resize(); ui.close_menu(); }
                    if ui.button("Rename...").clicked() { self.open_batch_rename(); ui.close_menu(); }
                });
                if ui.button(RichText::new("Create").color(TXT)).clicked() { let t = self.target_paths(); self.duplicate_paths(t); }
                if ui.button(RichText::new("Slideshow").color(TXT)).clicked() {
                    if let Some(i) = self.current_photo() { self.open_in_view(i); }
                    self.slideshow = true; self.slideshow_last = Instant::now();
                }
                if ui.button(RichText::new("Send").color(TXT)).clicked() { self.copy_to_folder(self.target_paths()); }
                ui.label(RichText::new("»").color(MUTED));
                // center tabs
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    // spacer handled by allocate below
                });
                let avail = ui.available_width();
                let people_label = self.face_pending_label();
                let tabs: [(Mode, &str); 5] = [
                    (Mode::Manage, "Manage"), (Mode::View, "View"),
                    (Mode::Map, "Map"), (Mode::Timeline, "Timeline"), (Mode::People, "People"),
                ];
                let total_w = 612.0f32;
                ui.add_space((avail - total_w).max(8.0));
                for (m, label) in tabs {
                    let label_owned;
                    let label: &str = if m == Mode::People { label_owned = people_label.clone(); &label_owned } else { label };
                    let sel = self.mode == m && !(m == Mode::View && self.photos.is_empty());
                    let fill = if sel { TAB_SEL } else { BAR_BG };
                    let btn = egui::Button::new(RichText::new(label).color(if sel { Color32::WHITE } else { TXT }).size(14.5).strong())
                        .fill(fill).min_size(Vec2::new(120.0, 26.0));
                    if ui.add(btn).clicked() {
                        self.mode = m;
                        if m == Mode::View { self.view_zoom_mode = ZoomMode::FitImage; self.view_zoom = None; }
                    }
                }
                ui.add_space(6.0);
                ui.label(RichText::new("»").color(MUTED).size(14.0));
                let _ = total_w;
            });
            ui.add_space(2.0);
            { let r = ui.max_rect(); ui.painter().line_segment([egui::pos2(r.left(), r.bottom()), egui::pos2(r.right(), r.bottom())], Stroke::new(1.0_f32, LINE)); }
        });
    }

    // ---------- folder tree helpers ----------
    fn sample_roll_for_current(&self) -> Option<PathBuf> {
        // Screenshot/demo photos live in a %TEMP% stand-in tree ending in
        // Pictures\Camera Roll. Grafting that Camera Roll under the real
        // Pictures node keeps the pictured tree shape without writing into
        // the person's real Pictures folder.
        let comps: Vec<String> = self.folder.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
        if !comps.iter().any(|c| c == "craft_photo_sample") { return None; }
        let mut cur = PathBuf::new();
        for c in self.folder.components() {
            cur.push(c.as_os_str());
            if c.as_os_str().to_string_lossy() == "Camera Roll" { return Some(cur); }
        }
        let cand = self.folder.join("Camera Roll");
        if cand.is_dir() { Some(cand) } else { None }
    }

    /// The familiar shell folders listed under "Libraries" (the home
    /// folder): Documents, Downloads, Music, Pictures, Videos.
    /// Downloads is listed here as a shortcut/link to the real
    /// Downloads folder (like the other shell folders), not as a
    /// duplicate of anything else under home — `tree_children` keeps
    /// only folders that exist and de-duplicates, so it appears once
    /// and only when present. One list feeds the tree rows, the
    /// tree-expansion sync and `shell_covered`, so all three agree
    /// that Downloads belongs under Libraries.
    fn library_shell_dirs() -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for p in [dirs::document_dir(), dirs::download_dir(), dirs::audio_dir(), dirs::picture_dir(), dirs::video_dir()].into_iter().flatten() {
            if !out.contains(&p) { out.push(p); }
        }
        out
    }

    fn tree_children(&mut self, path: &Path, is_libraries: bool) -> Vec<PathBuf> {
        let key = (path.to_path_buf(), is_libraries);
        if let Some(v) = self.tree_children_cache.get(&key) { return v.clone(); }
        let mut out: Vec<PathBuf> = Vec::new();
        if is_libraries {
            // "Libraries" stands for the user's home folder; like the
            // reference, show its familiar shell folders rather than
            // every folder under home (AppData etc.).
            for p in Self::library_shell_dirs() {
                let _ = p;
                if p.exists() && !out.contains(&p) { out.push(p); }
            }
        } else if let Ok(rd) = fs::read_dir(path) {
            for e in rd.flatten() {
                let p = e.path();
                if !p.is_dir() { continue; }
                let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                if name.starts_with('.') || name == "System Volume Information" || name == "$Recycle.Bin" { continue; }
                out.push(p);
            }
        }
        // Sample graft: replace a real "Camera Roll" child of Pictures
        // with the stand-in one, so the highlighted node is the folder
        // that is actually open (and its subfolders line up too).
        let is_pictures_root = dirs::picture_dir().map(|pp| pp == path).unwrap_or(false);
        if is_pictures_root && !is_libraries {
            if let Some(roll) = self.sample_roll_for_current() {
                out.retain(|p| p.file_name().unwrap_or_default().to_string_lossy() != "Camera Roll");
                out.push(roll);
            }
        }
        out.sort_by(|a, b| a.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
            .cmp(&b.file_name().unwrap_or_default().to_string_lossy().to_lowercase()));
        // Libraries keeps the pictured (alphabetical) order (Documents, Downloads, Music, Pictures, Videos)
        if !is_libraries { /* sorted above */ }
        self.tree_children_cache.insert(key, out.clone());
        out
    }

    fn sync_tree_to_current(&mut self) {
        // Expand the tree down to the open folder and let its row be
        // the highlighted one, in the tree's own terms:
        //
        // The person (attachments/picture-57.jpg): open Office Parking
        // under Pictures\Camera Roll — by double-clicking its folder
        // tile, by tree drilldown, by a breadcrumb (chip or ›
        // dropdown), or by typing the path — and the tree must follow:
        // Libraries → Pictures → Camera Roll all expanded, Office
        // Parking highlighted. The old sync only expanded Pictures
        // itself for shell folders, so Camera Roll stayed collapsed
        // and the open folder was not even a tree row.
        //
        // `left_pane` calls this once per folder change (gated by
        // `tree_synced_for`), whichever entry point changed
        // `self.folder` — navigate_to, go_back/go_forward, the
        // deferred grid-tile navigation, breadcrumb clicks and
        // path-text commits all land here — so collapsing a node by
        // hand afterwards still sticks until the folder changes again.
        let target = self.folder.clone();
        let sample_roll = self.sample_roll_for_current();
        let library_bases: Vec<PathBuf> = Self::library_shell_dirs();
        let expansions = Self::tree_expansions_for(
            &target,
            dirs::home_dir().as_deref(),
            dirs::desktop_dir().as_deref(),
            dirs::picture_dir().as_deref(),
            &library_bases,
            sample_roll.as_deref(),
        );
        self.tree_expanded.extend(expansions);
        self.tree_synced_for = Some(target);
    }

    /// Which tree nodes to expand so `target` is a visible,
    /// highlighted row: This PC and its drive always, the open
    /// folder itself, and every folder between the tree root that
    /// holds it and the folder — in tree terms. For a shell folder
    /// that is Libraries (home) → the shell folder → every folder
    /// in between (Pictures\Camera Roll for
    /// Pictures\Camera Roll\Office Parking — the step the old sync
    /// missed); for the grafted sample set it is Libraries →
    /// Pictures → the stand-in Camera Roll → down; everywhere else
    /// it is the real ancestor chain under This PC. Pure (the
    /// shell/sample paths are passed in) so the Pictures case can
    /// be unit-tested without touching the real Pictures folder.
    fn tree_expansions_for(
        target: &Path,
        home: Option<&Path>,
        desktop: Option<&Path>,
        picture: Option<&Path>,
        library_bases: &[PathBuf],
        sample_roll: Option<&Path>,
    ) -> HashSet<PathBuf> {
        let mut expanded: HashSet<PathBuf> = HashSet::new();
        // This PC is always expanded so the drives are listed (the
        // person's tree tweak), and the drive the open folder lives on
        // expands with it.
        expanded.insert(this_pc_path());
        if let Some(root) = drive_root_of(target) { expanded.insert(root); }
        if is_this_pc(target) { return expanded; }
        // The open folder itself is expanded too, so its subfolders
        // are listed under the highlighted row (as Camera Roll's are
        // in reference/picture-1.png).
        expanded.insert(target.to_path_buf());
        // Expand every node from `base` down to the target's parent.
        fn expand_from(expanded: &mut HashSet<PathBuf>, base: &Path, target: &Path) {
            let mut cur = target.parent().map(|p| p.to_path_buf());
            while let Some(p) = cur {
                if !p.starts_with(base) { break; }
                let at_base = p == base;
                expanded.insert(p.clone());
                if at_base { break; }
                cur = p.parent().map(|x| x.to_path_buf());
            }
        }
        if let Some(roll) = sample_roll {
            // The sample set grafted under the real Pictures node
            // (see tree_children): expand Libraries -> Pictures ->
            // the stand-in Camera Roll -> down to the open folder.
            // The whole real ancestor chain under %TEMP% is left
            // alone, as before.
            if let Some(home) = home { expanded.insert(home.to_path_buf()); }
            if let Some(pics) = picture { expanded.insert(pics.to_path_buf()); }
            expanded.insert(roll.to_path_buf());
            expand_from(&mut expanded, roll, target);
        } else if let Some(base) = desktop.filter(|b| target.starts_with(b)) {
            // Desktop is a tree root of its own: expand it and every
            // folder between it and the open folder.
            expand_from(&mut expanded, base, target);
        } else if let Some(base) = library_bases.iter().find(|b| target.starts_with(b.as_path())) {
            // A shell folder under Libraries (Documents / Downloads /
            // Music / Pictures / Videos): expand Libraries, that shell
            // folder, and EVERY folder between it and the open
            // folder.
            if let Some(home) = home { expanded.insert(home.to_path_buf()); }
            expand_from(&mut expanded, base, target);
        } else if home.map(|h| target == h).unwrap_or(false) {
            // Libraries itself: already expanded above as the
            // target, so its shell folders are listed.
        } else {
            // Everywhere else (a folder reached by drive, typed path
            // or This PC tree, or another plain subfolder of home):
            // expand the real ancestor chain so the tree opens down
            // to the folder itself.
            let mut cur = target.parent().map(|p| p.to_path_buf());
            while let Some(p) = cur {
                expanded.insert(p.clone());
                cur = p.parent().map(|x| x.to_path_buf());
            }
        }
        expanded
    }

    /// Covered by the Desktop/Libraries shell roots (the original
    /// tree): Desktop and its subfolders, a shell folder under
    /// Libraries (Documents, Downloads, Music, Pictures, Videos and
    /// their subfolders), Libraries itself, or this folder is the
    /// home folder. The sample set grafted under Pictures counts too.
    fn shell_covered(&self, target: &Path) -> bool {
        if self.sample_roll_for_current().is_some() { return true; }
        let mut bases = vec![dirs::desktop_dir()].into_iter().flatten().collect::<Vec<_>>();
        bases.extend(Self::library_shell_dirs());
        for base in bases {
            if target == base || target.starts_with(&base) { return true; }
        }
        if let Some(home) = dirs::home_dir() { if target == home { return true; } }
        false
    }

    fn tree_covered(&self, target: &Path) -> bool {
        // Covered = a tree row exists for it: shell-covered above, or
        // anywhere under This PC's drives (the drive and its folders
        // are tree rows now, so no extra fallback root is needed), or
        // This PC itself.
        if self.shell_covered(target) { return true; }
        is_this_pc(target) || drive_root_of(target).is_some()
    }

    /// Tree children as (label, path, icon) rows: the drives under
    /// This PC (with drive/computer icons), the usual subfolders
    /// anywhere else. One helper feeds both the row builder and the
    /// per-row expander, so This PC and the drives get working [+]
    /// boxes like every other node.
    fn tree_child_rows(&mut self, path: &Path, is_libraries: bool) -> Vec<(String, PathBuf, &'static str)> {
        if is_this_pc(path) {
            return system_drives().into_iter()
                .map(|d| (d.label, d.root, if d.cd { "cd" } else { "drv" }))
                .collect();
        }
        let icon_for = |label: &str| -> &'static str {
            match label {
                "Desktop" => "mon", "Documents" => "doc", "Downloads" => "dl", "Music" => "mus",
                "Pictures" => "pic", "Videos" => "vid",
                "Libraries" => "lib", _ => "fld",
            }
        };
        self.tree_children(path, is_libraries).into_iter().map(|c| {
            let label = display_name_for_path(&c);
            let icon = if is_drive_root(&c) {
                if drive_info_for(&c).map(|d| d.cd).unwrap_or(false) { "cd" } else { "drv" }
            } else {
                icon_for(&c.file_name().unwrap_or_default().to_string_lossy())
            };
            (label, c, icon)
        }).collect()
    }

    fn left_pane(&mut self, ctx: &Context) {
        if self.mode == Mode::View { return; }
        egui::SidePanel::left("folders").exact_width(252.0).frame(egui::Frame::none().fill(PANEL_BG)).show(ctx, |ui| {
            ui.set_width(252.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                for (label, active) in [("Folders", true), ("Catalog", false), ("Calendar", false)] {
                    let fill = if active { Color32::from_rgb(58, 58, 58) } else { Color32::TRANSPARENT };
                    let b = egui::Button::new(RichText::new(label).color(if active { Color32::WHITE } else { MUTED }).size(12.5)).fill(fill);
                    ui.add(b);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { ui.label(RichText::new("x").color(MUTED)); });
            });
            { let r = ui.max_rect(); ui.painter().line_segment([egui::pos2(r.left(), r.top() + 24.0), egui::pos2(r.right(), r.top() + 24.0)], Stroke::new(1.0_f32, LINE)); }
            // tree: expandable rows. Sync to the open folder whenever it
            // changes (e.g. a subfolder preview was opened in the grid),
            // but not on every frame, so collapsing a node by hand sticks.
            let just_synced = self.tree_synced_for.as_ref() != Some(&self.folder);
            if just_synced { self.sync_tree_to_current(); }
            #[derive(Clone)]
            struct TreeRow { label: String, path: PathBuf, depth: usize, icon: &'static str }
            let icon_for = |label: &str| -> &'static str {
                match label {
                    "Desktop" => "mon", "Documents" => "doc", "Downloads" => "dl", "Music" => "mus",
                    "Pictures" => "pic", "Videos" => "vid",
                    "Libraries" => "lib", _ => "fld",
                }
            };
            let build_rows = |app: &mut ImageApp| -> Vec<TreeRow> {
                let mut rows: Vec<TreeRow> = Vec::new();
                // Roots: Desktop, Libraries, then This PC listing the
                // drives (the person's tweak — Mobile Sync and Cloud
                // Drives are gone). This PC is a virtual root whose
                // children are the real drives.
                let mut roots: Vec<(String, PathBuf, &'static str)> = Vec::new();
                if let Some(p) = dirs::desktop_dir() { if p.exists() { roots.push(("Desktop".to_string(), p, icon_for("Desktop"))); } }
                if let Some(p) = dirs::home_dir() { if p.exists() { roots.push(("Libraries".to_string(), p, icon_for("Libraries"))); } }
                roots.push(("This PC".to_string(), this_pc_path(), "pc"));
                if !app.tree_covered(&app.folder.clone()) {
                    if let Some(top) = app.folder.ancestors().last() {
                        let top = top.to_path_buf();
                        let label = display_name_for_path(&top);
                        if top.exists() && !roots.iter().any(|(_, p, _)| p == &top) {
                            roots.push((label, top, "drv"));
                        }
                    }
                }
                let mut stack: Vec<TreeRow> = roots.into_iter().rev()
                    .map(|(label, path, icon)| TreeRow { icon, label, path, depth: 0 }).collect();
                while let Some(row) = stack.pop() {
                    let kids: Vec<(String, PathBuf, &'static str)> = if app.tree_expanded.contains(&row.path) {
                        app.tree_child_rows(&row.path, row.label == "Libraries")
                    } else { Vec::new() };
                    let this = row.clone();
                    rows.push(row);
                    for (clabel, child, cicon) in kids.into_iter().rev() {
                        stack.push(TreeRow { depth: this.depth + 1, icon: cicon, label: clabel, path: child });
                    }
                }
                rows
            };
            let tree = build_rows(self);
            let any_exact = tree.iter().any(|r| r.path == self.folder);
            let mut nav: Option<PathBuf> = None;
            egui::ScrollArea::vertical().id_source("tree_scroll").max_height(ui.available_height() - 185.0).show(ui, |ui| {
                for row in &tree {
                    let path = row.path.clone();
                    let label = row.label.clone();
                    let is_libraries = label == "Libraries";
                    let kids = self.tree_child_rows(&path, is_libraries);
                    let has_children = !kids.is_empty();
                    let expanded = self.tree_expanded.contains(&path);
                    let exact = path == self.folder;
                    let fallback = !any_exact && !exact
                        && path.file_name().zip(self.folder.file_name()).map(|(a, b)| a == b).unwrap_or(false)
                        && path.parent().and_then(|p| p.file_name()).zip(self.folder.parent().and_then(|p| p.file_name())).map(|(a, b)| a == b).unwrap_or(false);
                    let cur = exact || fallback;
                    let indent = 4.0 + (row.depth as f32) * 14.0;
                    let row_top = ui.cursor().min.y;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                        if cur {
                            let r = egui::Rect::from_min_size(egui::pos2(2.0, row_top), Vec2::new(ui.available_width() + 2.0, 20.0));
                            ui.painter().rect_filled(r, 2.0, Color32::from_rgb(82, 82, 82));
                        }
                        ui.add_space(indent);
                        // [] expander box on the left of the node
                        let (box_rect, box_resp) = ui.allocate_exact_size(Vec2::new(16.0, 20.0), Sense::click());
                        if has_children {
                            let b = egui::Rect::from_center_size(box_rect.center(), Vec2::splat(12.0));
                            ui.painter().rect_filled(b, 1.5, Color32::from_rgb(52, 52, 52));
                            ui.painter().rect_stroke(b, 1.5, Stroke::new(1.0_f32, Color32::from_rgb(150, 150, 150)));
                            ui.painter().text(b.center(), Align2::CENTER_CENTER, if expanded { "-" } else { "+" },
                                FontId::proportional(12.0), Color32::from_rgb(215, 215, 215));
                            box_resp.clone().on_hover_text(if expanded { "Collapse folder" } else { "Expand folder" });
                            if box_resp.clicked() {
                                if expanded { self.tree_expanded.remove(&path); } else { self.tree_expanded.insert(path.clone()); }
                            }
                        }
                        let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(16.0, 20.0), Sense::hover());
                        match row.icon {
                            "mon" => {
                                let scr = egui::Rect::from_center_size(icon_rect.center() + Vec2::new(0.0, -1.0), Vec2::new(13.0, 9.0));
                                ui.painter().rect_filled(scr, 1.0, Color32::from_rgb(70, 60, 170));
                                ui.painter().rect_stroke(scr, 1.0, Stroke::new(1.0_f32, Color32::from_rgb(160, 160, 200)));
                                ui.painter().line_segment([icon_rect.center() + Vec2::new(0.0, 3.5), icon_rect.center() + Vec2::new(0.0, 6.5)], Stroke::new(1.5_f32, Color32::from_rgb(150, 150, 150)));
                                ui.painter().line_segment([icon_rect.center() + Vec2::new(-4.0, 6.5), icon_rect.center() + Vec2::new(4.0, 6.5)], Stroke::new(1.5_f32, Color32::from_rgb(150, 150, 150)));
                            }
                            "mus" => { ui.painter().text(icon_rect.center(), Align2::CENTER_CENTER, "♪", FontId::proportional(12.5), Color32::from_rgb(244, 114, 182)); }
                            "pic" => {
                                let scr = egui::Rect::from_center_size(icon_rect.center(), Vec2::new(13.0, 10.0));
                                ui.painter().rect_filled(scr, 1.0, Color32::from_rgb(90, 120, 170));
                                ui.painter().rect_stroke(scr, 1.0, Stroke::new(1.0_f32, Color32::from_rgb(200, 200, 200)));
                                let base = scr.bottom() - 1.5;
                                ui.painter().line_segment([egui::pos2(scr.left() + 1.0, base), egui::pos2(scr.left() + 5.0, scr.top() + 3.5)], Stroke::new(1.5_f32, Color32::from_rgb(240, 240, 240)));
                                ui.painter().line_segment([egui::pos2(scr.left() + 5.0, scr.top() + 3.5), egui::pos2(scr.right() - 1.0, base)], Stroke::new(1.5_f32, Color32::from_rgb(240, 240, 240)));
                                ui.painter().circle_filled(egui::pos2(scr.right() - 3.0, scr.top() + 2.5), 1.6, Color32::from_rgb(250, 220, 120));
                            }
                            "vid" => { ui.painter().text(icon_rect.center(), Align2::CENTER_CENTER, "▶", FontId::proportional(11.0), Color32::from_rgb(192, 132, 252)); }
                            "doc" => {
                                let page = egui::Rect::from_center_size(icon_rect.center(), Vec2::new(9.0, 12.0));
                                ui.painter().rect_filled(page, 1.0, Color32::from_rgb(235, 235, 235));
                                ui.painter().rect_stroke(page, 1.0, Stroke::new(1.0_f32, Color32::from_rgb(170, 170, 170)));
                                for i in 0..3 {
                                    let y = page.top() + 3.5 + i as f32 * 3.0;
                                    ui.painter().line_segment([egui::pos2(page.left() + 2.0, y), egui::pos2(page.right() - 2.0 - (i as f32) * 1.5, y)], Stroke::new(1.0_f32, Color32::from_rgb(110, 110, 110)));
                                }
                            }
                            "lib" => {
                                let f = egui::Rect::from_center_size(icon_rect.center(), Vec2::new(13.0, 10.0));
                                ui.painter().rect_filled(egui::Rect::from_min_size(f.min, Vec2::new(7.0, 3.0)), 1.0, YELLOW_BOT);
                                ui.painter().rect_filled(f, 1.5, YELLOW_BOT);
                            }
                            "pc" => {
                                // This PC: a little computer (monitor + stand).
                                let scr = egui::Rect::from_center_size(icon_rect.center() + Vec2::new(0.0, -2.0), Vec2::new(14.0, 10.0));
                                ui.painter().rect_filled(scr, 1.5, Color32::from_rgb(56, 120, 190));
                                ui.painter().rect_stroke(scr, 1.5, Stroke::new(1.0_f32, Color32::from_rgb(190, 215, 240)));
                                ui.painter().line_segment([icon_rect.center() + Vec2::new(0.0, 3.0), icon_rect.center() + Vec2::new(0.0, 6.0)], Stroke::new(1.5_f32, Color32::from_rgb(180, 180, 180)));
                                ui.painter().line_segment([icon_rect.center() + Vec2::new(-5.0, 6.0), icon_rect.center() + Vec2::new(5.0, 6.0)], Stroke::new(1.5_f32, Color32::from_rgb(180, 180, 180)));
                            }
                            "drv" => {
                                // Hard drive: a silver-grey box with a dark stripe and a green light.
                                let f = egui::Rect::from_center_size(icon_rect.center(), Vec2::new(14.0, 10.0));
                                ui.painter().rect_filled(f, 2.0, Color32::from_rgb(172, 176, 182));
                                ui.painter().rect_stroke(f, 2.0, Stroke::new(1.0_f32, Color32::from_rgb(210, 214, 220)));
                                let stripe = egui::Rect::from_min_max(egui::pos2(f.left() + 1.5, f.center().y - 0.75), egui::pos2(f.right() - 4.5, f.center().y + 0.75));
                                ui.painter().rect_filled(stripe, 0.5, Color32::from_rgb(74, 78, 86));
                                ui.painter().circle_filled(egui::pos2(f.right() - 2.5, f.center().y), 1.4, Color32::from_rgb(90, 210, 120));
                            }
                            "cd" => {
                                // CD/DVD drive: a disc half showing above a tray slot.
                                let c = icon_rect.center() + Vec2::new(0.0, -2.0);
                                ui.painter().circle_filled(c, 5.5, Color32::from_rgb(196, 204, 214));
                                ui.painter().circle_stroke(c, 5.5, Stroke::new(1.0_f32, Color32::from_rgb(230, 236, 242)));
                                ui.painter().circle_filled(c, 1.8, Color32::from_rgb(90, 96, 104));
                                let tray = egui::Rect::from_min_max(egui::pos2(icon_rect.center().x - 7.0, icon_rect.center().y + 3.0), egui::pos2(icon_rect.center().x + 7.0, icon_rect.center().y + 6.5));
                                ui.painter().rect_filled(tray, 1.0, Color32::from_rgb(150, 154, 162));
                            }
                            "dl" => {
                                // Downloads: a yellow folder with a blue
                                // down-arrow, like the familiar shell icon.
                                let f = egui::Rect::from_center_size(icon_rect.center(), Vec2::new(13.0, 10.0));
                                ui.painter().rect_filled(egui::Rect::from_min_size(f.min, Vec2::new(7.0, 3.0)), 1.0, YELLOW_BOT);
                                ui.painter().rect_filled(f, 1.5, YELLOW_BOT);
                                ui.painter().rect_filled(egui::Rect::from_min_max(f.min, egui::pos2(f.right(), f.top() + 4.0)), 1.0, YELLOW_TOP);
                                let c = icon_rect.center();
                                let blue = Color32::from_rgb(40, 110, 200);
                                ui.painter().line_segment([egui::pos2(c.x, c.y - 4.0), egui::pos2(c.x, c.y + 2.5)], Stroke::new(2.0_f32, blue));
                                ui.painter().line_segment([egui::pos2(c.x - 3.0, c.y + 0.5), egui::pos2(c.x, c.y + 3.5)], Stroke::new(2.0_f32, blue));
                                ui.painter().line_segment([egui::pos2(c.x + 3.0, c.y + 0.5), egui::pos2(c.x, c.y + 3.5)], Stroke::new(2.0_f32, blue));
                            }
                            _ => {
                                let f = egui::Rect::from_center_size(icon_rect.center(), Vec2::new(13.0, 10.0));
                                ui.painter().rect_filled(egui::Rect::from_min_size(f.min, Vec2::new(7.0, 3.0)), 1.0, YELLOW_BOT);
                                ui.painter().rect_filled(f, 1.5, YELLOW_BOT);
                                ui.painter().rect_filled(egui::Rect::from_min_max(f.min, egui::pos2(f.right(), f.top() + 4.0)), 1.0, YELLOW_TOP);
                            }
                        }
                        let b = egui::Button::new(RichText::new(label.clone()).color(if cur { Color32::WHITE } else { TXT }).size(12.5)).fill(Color32::TRANSPARENT);
                        let resp = ui.add(b);
                        if resp.clicked() { nav = Some(path.clone()); }
                        // A tree folder is a drop target: drag a
                        // photo/folder onto it to copy/move it there.
                        if !is_this_pc(&path) {
                            self.handle_drop_target(ui, &resp, path.clone());
                        }
                        let p2 = path.clone();
                        let lab2 = label.clone();
                        resp.context_menu(|ui| {
                            if ui.button("Open Folder").clicked() { nav = Some(p2.clone()); ui.close_menu(); }
                            let has_clip_t = !self.clip_paths.is_empty()
                                || matches!(read_clipboard_files(), Some((p, _)) if !p.is_empty());
                            if ui.add_enabled(has_clip_t, egui::Button::new("Paste")).clicked() { self.paste_into(Some(p2.clone())); ui.close_menu(); }
                            if has_children && ui.button(if expanded { "Collapse" } else { "Expand" }).clicked() {
                                if expanded { self.tree_expanded.remove(&p2); } else { self.tree_expanded.insert(p2.clone()); }
                                ui.close_menu();
                            }
                            ui.separator();
                            self.cache_exclude_menu_item(ui, &p2);
                            ui.label(RichText::new(lab2).color(MUTED).size(11.0));
                        });
                        if cur && just_synced {
                            let abs = egui::Rect::from_min_size(egui::pos2(0.0, row_top), Vec2::new(252.0, 20.0));
                            ui.scroll_to_rect(abs, Some(egui::Align::Center));
                        }
                    });
                }
                // (Mobile Sync and Cloud Drives were here — removed at
                // the person's request; This PC with the drives is a
                // tree root above instead.)
            });
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new("Preview").color(TXT).size(12.5).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { ui.label(RichText::new("x  ⌖").color(MUTED)); });
            });
            // A folder selected by a single click previews its first photo
            // (or a yellow folder tile when it holds no images yet).
            if let Some(f) = self.selected_folders.first().cloned() {
                let fname = display_name_for_path(&f);
                ui.label(RichText::new(format!("Folder: {}", fname)).color(TXT).size(12.0).strong());
                let first_img = self.folder_previews.get(&f).and_then(|v| v.first().cloned());
                match first_img {
                    Some(img) if first_img.is_some() => {
                        // Fixed preview box: photo at its own ratio, centred,
                        // with the empty remainder filled in the cell colour.
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(236.0, 134.0), Sense::hover());
                        if let Some(h) = self.thumbnails.texture(&img).cloned() {
                            paint_fitted_thumbnail(ui, &h, rect, CELL_BG);
                        } else {
                            ui.painter().rect_filled(rect, 2.0, CELL_BG);
                            ui.painter().text(rect.center(), Align2::CENTER_CENTER, "Loading preview...", FontId::proportional(12.0), MUTED);
                        }
                    }
                    _ => {
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(236.0, 134.0), Sense::hover());
                        let painter = ui.painter();
                        painter.rect_filled(rect.shrink(22.0).translate(Vec2::new(22.0, 14.0)), 3.0, YELLOW_BOT);
                        painter.rect_filled(rect.shrink(22.0).translate(Vec2::new(22.0, 14.0)).intersect(egui::Rect::from_min_max(rect.min + Vec2::new(22.0, 14.0), rect.min + Vec2::new(236.0, 52.0))), 2.0, YELLOW_TOP);
                        painter.text(rect.center(), Align2::CENTER_CENTER, "📁", FontId::proportional(30.0), Color32::from_rgb(120, 90, 20));
                    }
                }
                ui.label(RichText::new("Double-click to open · Delete / Move… / Rename act on this folder").color(MUTED).size(11.0));
            }
            let prev = if self.selected_folders.is_empty() { self.current_photo().and_then(|i| self.photos.get(i).cloned()) } else { None };
            match prev {
                Some(p) => {
                    // Give the description text under the picture
                    // room instead of running past the panel foot.
                    let has_desc = !p.description.trim().is_empty() || !self.visible_quality_badges(&p).is_empty();
                    let preview_h = if has_desc { 104.0 } else { 134.0 };
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(236.0, preview_h), Sense::hover());
                    if let Some(h) = self.thumbnails.texture(&p.path).cloned() {
                        paint_fitted_thumbnail(ui, &h, rect, CELL_BG);
                    } else {
                        ui.painter().rect_filled(rect, 2.0, CELL_BG);
                        ui.painter().text(rect.center(), Align2::CENTER_CENTER, "Loading preview...", FontId::proportional(12.0), MUTED);
                    }
                    // The photo's description (Bulk-Photo-Descriptor
                    // sidecar when there is one), with its quality
                    // badges above the words.
                    let badges = self.visible_quality_badges(&p);
                    if !badges.is_empty() {
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(badges.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("  ·  "))
                                .color(Color32::from_rgb(232, 170, 120))
                                .size(11.5)
                                .strong(),
                        );
                    }
                    let body = clean_description(&p);
                    if !body.trim().is_empty() {
                        let mut snippet: String = body.chars().take(105).collect();
                        if body.chars().count() > 105 {
                            snippet.push('…');
                        }
                        let label = ui.label(RichText::new(snippet).color(TXT).size(11.5));
                        label.on_hover_text(body);
                    }
                }
                None => {
                    if self.selected_folders.is_empty() {
                        ui.add_space(30.0);
                        ui.label(RichText::new("Nothing selected").color(MUTED).size(12.0));
                        ui.add_space(30.0);
                    }
                }
            }
            if let Some(n) = nav { self.navigate_to(n); }
        });
    }

    fn bottom_bar(&mut self, ctx: &Context, show_basket: bool) {
        egui::TopBottomPanel::bottom("bottombar").frame(egui::Frame::none().fill(PANEL_BG)).show(ctx, |ui| {
            if show_basket && self.basket_open {
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    // As in the reference pictures the basket header is
                    // just its label; the bulk actions live in the menu
                    // at the right (and on each basket picture's
                    // right-click menu below).
                    // Just "Basket" in every state, as pictured: no
                    // count that appears at launch and changes as
                    // pictures are added and removed.
                    let basket_label = ui.label(RichText::new("Basket").color(TXT).size(12.5));
                    basket_label.clone().on_hover_text("Image Basket — right-click a basket picture for Move, Copy, Rename and Convert");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(RichText::new("×").color(MUTED).size(13.0)).clicked() { self.basket_open = false; }
                        ui.menu_button(RichText::new("☰").color(MUTED).size(13.0), |ui| {
                            if ui.button("Add selection to Basket    Ctrl+B").clicked() { self.add_selected_to_basket(); ui.close_menu(); }
                            if ui.button("Remove selection from Basket    Alt+X").clicked() { self.remove_selected_from_basket(); ui.close_menu(); }
                            if ui.button("Clear Basket...").clicked() { self.basket.clear(); ui.close_menu(); }
                            ui.separator();
                            if ui.button("Move Basket Pictures...").clicked() { let t = self.basket_target_paths(); self.move_to_folder(t); ui.close_menu(); }
                            if ui.button("Copy Basket Pictures...").clicked() { let t = self.basket_target_paths(); self.copy_to_folder(t); ui.close_menu(); }
                            if ui.button("Rename / Convert Basket Pictures...").clicked() { self.open_batch_rename_basket(); ui.close_menu(); }
                            if ui.button("Convert Basket Pictures...").clicked() { self.open_convert(true); ui.close_menu(); }
                        });
                    });
                });
                egui::ScrollArea::horizontal().id_source("basket_scroll").max_height(144.0).show(ui, |ui| {
                    // Fixed strip height in every state, at the
                    // pictured pane height (thumbnails at the top
                    // with blank space below them): empty at launch,
                    // full after adding, and empty again after
                    // removing the last picture all occupy exactly
                    // the same pane, so it never grows or shrinks
                    // when pictures come and go.
                    ui.set_min_height(144.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                        let basket = self.basket.clone();
                        for path in &basket {
                            let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
                            ui.vertical(|ui| {
                                ui.set_width(128.0);
                                // The pictured current basket picture
                                // carries a dotted border; other basket
                                // pictures look the same in every state
                                // (no grey fill/border that comes and
                                // goes with the grid selection).
                                let is_current = self.current_photo()
                                    .and_then(|i| self.photos.get(i))
                                    .map(|p| &p.path == path)
                                    .unwrap_or(false);
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(124.0, 72.0), click_sense());
                                let painter = ui.painter();
                                let basket_bg = CELL_BG;
                                painter.rect_filled(rect, 3.0, basket_bg);
                                if is_current { paint_dotted_rect(painter, rect, Color32::from_rgb(205, 205, 205)); }
                                if let Some(h) = self.thumbnails.texture(path).cloned() {
                                    paint_fitted_thumbnail(ui, &h, rect.shrink(2.0), basket_bg);
                                } else {
                                    painter.text(rect.center(), Align2::CENTER_CENTER, ext_of(&name), FontId::proportional(11.0), MUTED);
                                }
                                let _ = resp.clone().on_hover_text(name.clone());
                                if resp.double_clicked() {
                                    if let Some(i) = self.photos.iter().position(|p| &p.path == path) { self.open_in_view(i); }
                                } else if resp.clicked() {
                                    release_keyboard_focus(ui.ctx());
                                    if let Some(i) = self.photos.iter().position(|p| &p.path == path) {
                                        self.selected_folders.clear();
                                        self.selected = vec![i]; self.focused = Some(i); self.last_clicked = Some(i);
                                    }
                                }
                                let path_c = path.clone();
                                resp.context_menu(|ui| {
                                    if ui.button("Open in View").clicked() {
                                        if let Some(i) = self.photos.iter().position(|p| &p.path == &path_c) { self.open_in_view(i); }
                                        ui.close_menu();
                                    }
                                    if ui.button("Remove from Basket    Alt+X").clicked() { self.basket.retain(|p| p != &path_c); ui.close_menu(); }
                                    ui.separator();
                                    if ui.button("Move Basket Pictures...").clicked() { let t = self.basket_target_paths(); self.move_to_folder(t); ui.close_menu(); }
                                    if ui.button("Copy Basket Pictures...").clicked() { let t = self.basket_target_paths(); self.copy_to_folder(t); ui.close_menu(); }
                                    if ui.button("Bulk Rename...").clicked() { self.open_batch_rename_basket(); ui.close_menu(); }
                                    if ui.button("Convert File Format...").clicked() { self.open_convert(true); ui.close_menu(); }
                                });
                            });
                        }
                        if basket.is_empty() {
                            // Blank pane at the same fixed height:
                            // the same empty pane as at launch and
                            // after removing the last picture (the
                            // pictured populated pane likewise has
                            // blank space below its thumbnails). No
                            // help sentence that comes and goes - the
                            // hint is only on hover.
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(124.0, 72.0), egui::Sense::hover());
                            let _ = resp.on_hover_text("Basket is empty — select images and press Ctrl+B");
                            ui.painter().rect_filled(rect, 3.0, PANEL_BG);
                        }
                    });
                });
                ui.separator();
            }
            // status bar
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let total_items = self.folders.len() + self.photos.len();
                let total_size: u64 = self.photos.iter().map(|p| p.size).sum();
                if self.mode == Mode::View {
                    // As in the person's View pictures: the bar starts
                    // with this photo's position, e.g. "209/384".
                    let vis = self.visible_indices();
                    let pos = self.current_photo().and_then(|c| vis.iter().position(|x| *x == c)).map(|x| x + 1).unwrap_or(0);
                    ui.label(RichText::new(format!("{}/{}", pos, vis.len())).color(TXT).size(12.0));
                } else {
                    ui.label(RichText::new(format!("Total {} items  ({})", total_items, fmt_size(total_size))).color(TXT).size(12.0));
                }
                ui.label(RichText::new("|").color(MUTED));
                // Picture-55: this bar segment is the selected
                // image's actual dimensions even while a folder is
                // selected (that note follows as the status message
                // below); the folder segment only shows when no
                // photo is explicitly selected.
                let status_idx = self.status_photo_index();
                if let Some(f) = if status_idx.is_none() && self.mode != Mode::View { self.selected_folders.first() } else { None } {
                    let fname = display_name_for_path(f);
                    let modified = fs::metadata(f).and_then(|m| m.modified()).ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| fmt_date(d.as_secs())).unwrap_or_else(|| "—".to_string());
                    ui.label(RichText::new(format!(" 📁 {} ", fname)).color(TXT).size(12.0));
                    ui.label(RichText::new("|").color(MUTED));
                    ui.label(RichText::new(format!("Folder · Modified Date: {}", modified)).color(TXT).size(12.0));
                    ui.label(RichText::new("|").color(MUTED));
                    ui.label(RichText::new("selected — double-click to open").color(MUTED).size(12.0));
                } else if let Some(i) = status_idx {
                    if let Some(p) = self.photos.get(i) {
                        let dims = photo_dims_label(p);
                        ui.label(RichText::new(format!(" {}  {} ", p.type_label(), p.name)).color(TXT).size(12.0));
                        ui.label(RichText::new("|").color(MUTED));
                        if self.mode == Mode::View {
                            // The View status bar from the person's
                            // pictures: size | dimensions + format |
                            // scale % | Loaded in ...
                            ui.label(RichText::new(fmt_size(p.size)).color(TXT).size(12.0));
                            ui.label(RichText::new("|").color(MUTED));
                            let format_name = if p.ext == "jpg" { "jpeg" } else { &p.ext };
                            ui.label(RichText::new(format!("{} {}", dims, format_name)).color(TXT).size(12.0));
                            if self.view_scale_pct > 0 {
                                ui.label(RichText::new("|").color(MUTED));
                                ui.label(RichText::new(format!("{}%", self.view_scale_pct)).color(TXT).size(12.0));
                            }
                            if let Some(secs) = self.view_load_times.get(&p.path) {
                                ui.label(RichText::new("|").color(MUTED));
                                ui.label(RichText::new(format!("Loaded in {:.2} s", secs)).color(TXT).size(12.0));
                            }
                        } else {
                            ui.label(RichText::new(format!("{}, Date Taken: {}", fmt_size(p.size), fmt_date(p.taken))).color(TXT).size(12.0));
                            ui.label(RichText::new("|").color(MUTED));
                            ui.label(RichText::new(dims).color(TXT).size(12.0));
                        }
                    }
                } else if let Some(f) = self.folders.first() {
                    let _ = f;
                    ui.label(RichText::new("Select an image").color(MUTED).size(12.0));
                }
                if !self.status_msg.is_empty() {
                    ui.label(RichText::new("|").color(MUTED));
                    ui.label(RichText::new(self.status_msg.clone()).color(Color32::from_rgb(150, 200, 150)).size(12.0));
                }
                if self.folder_loading {
                    ui.label(RichText::new("|").color(MUTED));
                    ui.spinner();
                    let text = if self.folder_load_total > 0 {
                        format!("Loading folder… {}/{} photo details", self.folder_load_done, self.folder_load_total)
                    } else {
                        "Loading folder…".to_string()
                    };
                    ui.label(RichText::new(text).color(Color32::from_rgb(150, 200, 150)).size(12.0));
                }
                // Two-pass thumbnail loading, made visible: pass 1 shows a
                // fast low-resolution preview in every visible tile; only
                // once all of those are on screen does pass 2 replace them
                // with hi-res thumbnails (counted here as they land).
                {
                    let vis = &self.visible_thumbnails;
                    if !vis.is_empty() && self.mode == Mode::Manage {
                        let quick_n = vis.iter().filter(|p| self.thumbnails.has_quick(p)).count();
                        let refined_n = vis.iter().filter(|p| self.thumbnails.is_refined(p)).count();
                        if refined_n < vis.len() {
                            ui.label(RichText::new("|").color(MUTED));
                            let phase = if quick_n < vis.len() {
                                format!("Previews: {}/{} quick", quick_n, vis.len())
                            } else {
                                format!("Previews: {}/{} hi-res", refined_n, vis.len())
                            };
                            ui.label(RichText::new(phase).color(MUTED).size(12.0));
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let n = match self.mode {
                        // The reference status bar ends after the photo
                        // details; counts live in the Basket header.
                        Mode::Manage => String::new(),
                        // In View the position already leads the bar
                        // (left), with the scale beside it — as pictured.
                        Mode::View => String::new(),
                        Mode::Map => "Map — selected (blue), basket (orange), folder (grey)".to_string(),
                        Mode::Timeline => "Timeline — chronological order".to_string(),
                        Mode::People => if self.face_ui.pending_total > 0 { format!("People — {} suggestion(s) to review", self.face_ui.pending_total) } else { "People — face recognition (local)".to_string() },
                    };
                    ui.label(RichText::new(n).color(MUTED).size(12.0));
                });
            });
            ui.add_space(3.0);
        });
    }

    fn breadcrumb_bar(&mut self, ui: &mut egui::Ui) {
        // Breadcrumb segment dropdown (the › popup under a chip):
        // Escape, or a click that landed outside both the panel and
        // its chevron (last frame's rects), closes it before the chips
        // are drawn — so the chevron click that opens it is not
        // mistaken for an outside click.
        if self.crumb_open.is_some() {
            let (esc, click_pos) = ui.input(|i| {
                let down = i.pointer.button_pressed(egui::PointerButton::Primary);
                (i.key_pressed(egui::Key::Escape), if down { i.pointer.interact_pos() } else { None })
            });
            if esc { self.crumb_open = None; }
            if let Some(pos) = click_pos {
                let in_anchor = self.crumb_anchor_rect.map(|r| r.contains(pos)).unwrap_or(false);
                let in_panel = self.crumb_panel_rect.map(|r| r.contains(pos)).unwrap_or(false);
                if !in_anchor && !in_panel { self.crumb_open = None; }
            }
        }
        let mut nav: Option<PathBuf> = None;
        let mut anchor_rect: Option<egui::Rect> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(3.0, 0.0);
            // nav buttons
            let b_enabled = !self.back_stack.is_empty();
            if ui.add_enabled(b_enabled, egui::Button::new(RichText::new("‹").color(TXT).size(15.0))).clicked() { self.go_back(); }
            let f_enabled = !self.fwd_stack.is_empty();
            if ui.add_enabled(f_enabled, egui::Button::new(RichText::new("›").color(TXT).size(15.0))).clicked() { self.go_forward(); }
            if ui.button(RichText::new("↑").color(TXT)).clicked() { self.go_up(); }
            ui.separator();
            if self.path_editing {
                // Editable whole-path text (attachments picture-25/26):
                // a white field with black text, the path selected.
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(20.0, 22.0), Sense::hover());
                paint_mini_folder(ui.painter(), icon_rect.center());
                let reserve = 205.0; // refresh button + search box
                let w = (ui.available_width() - reserve).max(120.0);
                let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(rect, 2.0, Color32::WHITE);
                painter.rect_stroke(rect, 2.0, Stroke::new(1.0_f32, Color32::from_rgb(0, 95, 184)));
                let resp = ui.put(rect, egui::TextEdit::singleline(&mut self.path_edit_text)
                    .frame(false)
                    .font(FontId::proportional(13.0))
                    .text_color(Color32::BLACK)
                    .desired_width((w - 10.0).max(80.0))
                    .clip_text(true));
                if self.path_edit_select_all {
                    resp.request_focus();
                    let mut state = egui::widgets::text_edit::TextEditState::load(ui.ctx(), resp.id).unwrap_or_default();
                    let n = self.path_edit_text.chars().count();
                    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0), egui::text::CCursor::new(n))));
                    state.store(ui.ctx(), resp.id);
                    self.path_edit_select_all = false;
                }
                let resp_state = resp.clone();
                {
                    let ctx = ui.ctx().clone();
                    let edit_id = resp.id;
                    let resp2 = resp.clone();
                    let text = &mut self.path_edit_text;
                    resp.context_menu(|ui| {
                        let sel_range = |ctx: &Context| -> Option<(usize, usize)> {
                            let state = egui::widgets::text_edit::TextEditState::load(ctx, edit_id)?;
                            let r = state.cursor.char_range()?;
                            let (a, b) = (r.primary.index.min(r.secondary.index), r.primary.index.max(r.secondary.index));
                            if a == b { None } else { Some((a, b)) }
                        };
                        let set_cursor = |ctx: &Context, at: usize| {
                            if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(ctx, edit_id) {
                                state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(at), egui::text::CCursor::new(at))));
                                state.store(ctx, edit_id);
                            }
                            resp2.request_focus();
                        };
                        let range = sel_range(&ctx);
                        let has_sel = range.is_some();
                        if ui.button("Undo").clicked() {
                            if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(&ctx, edit_id) {
                                let cur = state.cursor.char_range()
                                    .unwrap_or_else(|| egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(0)));
                                let mut undoer = state.undoer();
                                if let Some((r, t)) = undoer.undo(&(cur, text.clone())).cloned() {
                                    *text = t;
                                    state.cursor.set_char_range(Some(r));
                                    state.store(&ctx, edit_id);
                                }
                            }
                            resp2.request_focus();
                            ui.close_menu();
                        }
                        if ui.add_enabled(has_sel, egui::Button::new("Cut")).clicked() {
                            if let Some((a, b)) = range {
                                let chosen: String = text.chars().skip(a).take(b - a).collect();
                                ctx.copy_text(chosen);
                                replace_char_range(text, a, b, "");
                                set_cursor(&ctx, a);
                            }
                            ui.close_menu();
                        }
                        if ui.add_enabled(has_sel, egui::Button::new("Copy")).clicked() {
                            if let Some((a, b)) = range {
                                let chosen: String = text.chars().skip(a).take(b - a).collect();
                                ctx.copy_text(chosen);
                            }
                            resp2.request_focus();
                            ui.close_menu();
                        }
                        if ui.button("Paste").clicked() {
                            // Clipboard text first; files copied in
                            // Explorer/this app paste as their first
                            // path (handy for opening their folder).
                            let clip_from_files = read_clipboard_files()
                                .and_then(|(p, _)| p.first().map(|f| f.display().to_string()));
                            if let Some(clip) = read_clipboard_text().or(clip_from_files) {
                                let clip1 = clip.lines().next().unwrap_or("").trim().to_string();
                                let (a, b) = range.unwrap_or_else(|| {
                                    let at = egui::widgets::text_edit::TextEditState::load(&ctx, edit_id)
                                        .and_then(|s| s.cursor.char_range())
                                        .map(|r| r.primary.index)
                                        .unwrap_or_else(|| text.chars().count());
                                (at, at)
                                });
                                let after = a + clip1.chars().count();
                                replace_char_range(text, a, b, &clip1);
                                set_cursor(&ctx, after);
                            }
                            ui.close_menu();
                        }
                        if ui.add_enabled(has_sel, egui::Button::new("Delete")).clicked() {
                            if let Some((a, b)) = range {
                                replace_char_range(text, a, b, "");
                                set_cursor(&ctx, a);
                            }
                            ui.close_menu();
                        }
                        if ui.button("Select All").clicked() {
                            if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(&ctx, edit_id) {
                                let n = text.chars().count();
                                state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(0), egui::text::CCursor::new(n))));
                                state.store(&ctx, edit_id);
                            }
                            resp2.request_focus();
                            ui.close_menu();
                        }
                    });
                }
                let enter_pressed = resp_state.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let esc_pressed = (resp_state.has_focus() || self.path_edit_lost_pending)
                    && ui.input(|i| i.key_pressed(egui::Key::Escape));
                if enter_pressed {
                    self.commit_path_edit(true);
                } else if esc_pressed {
                    self.cancel_path_edit();
                } else if resp_state.lost_focus() {
                    // Focus went elsewhere (click-away, or a menu
                    // button): decide next frame, once any menu click
                    // has had its chance to take focus back.
                    self.path_edit_lost_pending = true;
                } else if self.path_edit_lost_pending && !resp_state.has_focus() {
                    self.commit_path_edit(false);
                } else if self.path_edit_lost_pending && resp_state.has_focus() {
                    self.path_edit_lost_pending = false;
                }
            } else {
                // Breadcrumb chips (Windows 11 style): each folder is a
                // chip; clicking the chip opens that folder, and the
                // › chevron after it drops down its subfolders (the
                // drives for This PC) — attachments picture-23/24.
                let comps = breadcrumb_parts(&self.folder);
                for (label, path) in comps {
                    let seg_path = path.clone();
                    let btn = ui.button(RichText::new(label.clone()).color(TXT).size(12.5));
                    if btn.hovered() {
                        // Highlighted blue while hovered, as pictured.
                        let p = ui.painter();
                        p.rect_filled(btn.rect, 3.0, Color32::from_rgba_unmultiplied(0, 102, 204, 170));
                        p.text(btn.rect.center(), Align2::CENTER_CENTER, label.clone(), FontId::proportional(12.5), Color32::WHITE);
                    }
                    btn.clone().on_hover_text(format!("Open {}", display_name_for_path(&seg_path)));
                    if btn.clicked() { nav = Some(seg_path.clone()); }
                    // A breadcrumb chip is a drop target too:
                    // dragging a photo onto a folder in the path
                    // copies/moves it into that folder.
                    if !is_this_pc(&seg_path) {
                        self.handle_drop_target(ui, &btn, seg_path.clone());
                    }
                    let is_open = self.crumb_open.as_ref() == Some(&seg_path);
                    let chev = ui.add(egui::Button::new(RichText::new("›").color(if is_open { Color32::WHITE } else { MUTED }).size(13.0))
                        .small()
                        .fill(if is_open { Color32::from_rgb(0, 102, 204) } else { Color32::TRANSPARENT }));
                    chev.clone().on_hover_text("Show subfolders");
                    if is_open { anchor_rect = Some(chev.rect); }
                    if chev.clicked() {
                        if is_open { self.crumb_open = None; } else { self.crumb_open = Some(seg_path.clone()); }
                    }
                }
                // The empty space right of the last chip: clicking it
                // switches to the editable path text.
                let reserve = 205.0; // refresh button + search box
                let empty_w = (ui.available_width() - reserve).max(36.0);
                let (_rect, resp) = ui.allocate_exact_size(Vec2::new(empty_w, 22.0), click_sense());
                resp.clone().on_hover_text("Click to type or paste a folder path");
                if resp.clicked() { self.enter_path_edit(); }
            }
            if ui.button(RichText::new("↻").color(MUTED)).clicked() { self.load_folder(); }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.filter).desired_width(165.0).hint_text("Search"))
                    .on_hover_text("Search file names and descriptions. Quality words: blurry, blurry:8, subjectless, subjectless:8, has-description");
            });
        });
        if let Some(p) = nav { self.navigate_to(p); }
        if let Some(a) = anchor_rect { self.crumb_anchor_rect = Some(a); }
        self.render_crumb_dropdown(ui);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(10.0, 0.0);
            if ui.button(RichText::new("⌂").color(TXT)).clicked() {
                if let Some(h) = dirs::home_dir() { self.navigate_to(h); }
            }
            // Filter menu
            ui.menu_button(RichText::new(format!("Filter{}", if self.ext_filter.is_empty() { String::new() } else { format!(": {}", self.ext_filter.to_uppercase()) })).color(TXT), |ui| {
                if ui.selectable_label(self.ext_filter.is_empty(), "All images").clicked() { self.ext_filter.clear(); ui.close_menu(); }
                for e in ["jpg", "png", "bmp", "gif", "webp"] {
                    if ui.selectable_label(self.ext_filter == e, e.to_uppercase()).clicked() { self.ext_filter = e.to_string(); ui.close_menu(); }
                }
                ui.separator();
                // Quality filters from the description tags: they
                // simply put the word in the Search box (see
                // descriptions::matches_query).
                for (label, word) in [
                    ("Blurry (any score)", "blurry"),
                    ("Blurry 8+", "blurry:8"),
                    ("Subjectless (any score)", "subjectless"),
                    ("Subjectless 8+", "subjectless:8"),
                    ("Has a description", "has-description"),
                ] {
                    if ui.selectable_label(self.filter == word, label).clicked() { self.filter = word.to_string(); ui.close_menu(); }
                }
                if ui.selectable_label(self.filter.is_empty(), "Clear search").clicked() { self.filter.clear(); ui.close_menu(); }
            });
            // Group menu
            ui.menu_button(RichText::new(format!("Group{}", if self.group_by == "None" { String::new() } else { format!(": {}", self.group_by) })).color(TXT), |ui| {
                for g in ["None", "Image Type", "Date Taken", "File Size"] {
                    if ui.selectable_label(self.group_by == g, g).clicked() { self.group_by = g.to_string(); ui.close_menu(); }
                }
            });
            // Sort menu
            ui.menu_button(RichText::new(format!("Sort: {}", self.sort_by.label())).color(TXT), |ui| {
                for s in SortKind::all() {
                    if ui.selectable_label(self.sort_by == s, s.label()).clicked() { self.sort_by = s; self.sort_photos(false); ui.close_menu(); }
                }
                ui.separator();
                let mut desc = self.sort_desc;
                if ui.checkbox(&mut desc, "Sort Backward").changed() { self.sort_desc = desc; self.sort_photos(false); }
                if ui.button(if self.sort_desc { "Sort Forward" } else { "Sort Backward" }).clicked() { self.sort_desc = !self.sort_desc; self.sort_photos(false); ui.close_menu(); }
            });
            ui.menu_button(RichText::new("View").color(TXT), |ui| {
                if ui.button("Thumbnails: Small").clicked() { self.cell_w = 150.0; ui.close_menu(); }
                if ui.button("Thumbnails: Medium").clicked() { self.cell_w = 215.0; ui.close_menu(); }
                if ui.button("Thumbnails: Large").clicked() { self.cell_w = 300.0; ui.close_menu(); }
                if ui.button("Map").clicked() { self.mode = Mode::Map; ui.close_menu(); }
                if ui.button("Timeline").clicked() { self.mode = Mode::Timeline; ui.close_menu(); }
                if ui.button("View Image").clicked() { if let Some(i) = self.current_photo() { self.open_in_view(i); } ui.close_menu(); }
            });
            ui.menu_button(RichText::new("Select").color(TXT), |ui| {
                if ui.button("Select All").clicked() { self.selected = self.visible_indices(); ui.close_menu(); }
                if ui.button("Select None").clicked() { self.selected.clear(); ui.close_menu(); }
                if ui.button("Invert Selection").clicked() {
                    let vis = self.visible_indices();
                    self.selected = vis.into_iter().filter(|i| !self.selected.contains(i)).collect();
                    ui.close_menu();
                }
                if ui.button("Add Selection to Basket  Ctrl+B").clicked() { self.add_selected_to_basket(); ui.close_menu(); }
                if ui.button("Show Basket on Map").clicked() { self.mode = Mode::Map; ui.close_menu(); }
            });
        });
        ui.separator();
    }

    /// The › dropdown panel under a breadcrumb chip (picture-24):
    /// a dark list of that folder's immediate subfolders — the drives
    /// for This PC — each with a little folder/drive icon. Clicking
    /// one opens it; Escape, the chevron again, or a click elsewhere
    /// closes the panel (handled in `breadcrumb_bar`).
    fn render_crumb_dropdown(&mut self, ui: &mut egui::Ui) {
        let Some(open_path) = self.crumb_open.clone() else { return };
        let Some(anchor) = self.crumb_anchor_rect else { return };
        let children = crumb_children(&open_path);
        let is_drives = is_this_pc(&open_path);
        let mut nav: Option<PathBuf> = None;
        let resp = egui::Area::new(egui::Id::new("crumb_dropdown"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor.min + Vec2::new(0.0, anchor.height() + 2.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgb(43, 43, 43))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(95, 95, 95)))
                    .shadow(egui::epaint::Shadow::default())
                    .inner_margin(egui::Margin::symmetric(4.0, 4.0))
                    .show(ui, |ui| {
                        ui.set_min_width(234.0);
                        egui::ScrollArea::vertical().id_source("crumb_scroll").max_height(300.0).show(ui, |ui| {
                            if children.is_empty() {
                                ui.label(RichText::new("(no subfolders)").color(MUTED).size(12.5));
                            }
                            for (label, child) in &children {
                                let (rect, rresp) = ui.allocate_exact_size(Vec2::new(230.0, 24.0), Sense::click());
                                let p = ui.painter();
                                if rresp.hovered() {
                                    p.rect_filled(rect, 2.0, Color32::from_rgb(72, 72, 72));
                                }
                                let icon_c = egui::pos2(rect.left() + 13.0, rect.center().y);
                                if is_drives {
                                    let cd = drive_info_for(child).map(|d| d.cd).unwrap_or(false);
                                    paint_mini_drive(p, icon_c, cd);
                                } else {
                                    paint_mini_folder(p, icon_c);
                                }
                                p.text(egui::pos2(rect.left() + 27.0, rect.center().y), Align2::LEFT_CENTER,
                                    shorten(label, 36), FontId::proportional(12.5),
                                    if rresp.hovered() { Color32::WHITE } else { TXT });
                                if rresp.clicked() { nav = Some(child.clone()); }
                            }
                        });
                    });
            });
        self.crumb_panel_rect = Some(resp.response.rect);
        if let Some(p) = nav {
            self.crumb_open = None;
            self.navigate_to(p);
        }
    }

    // ======================= gallery =======================
    fn folder_tile(&mut self, ui: &mut egui::Ui, path: PathBuf, w: f32, h: f32) -> egui::Response {
        // This tile is on screen, so its 4 preview pictures are reported
        // as *folder* previews (their own track in the loader): each is
        // under a quarter of a regular tile, so they get a small final
        // preview and are never queued for hi-res refinement, and they
        // do not hold up the hi-res pass (or the screenshot) for the
        // regular tiles around them.
        if let Some(imgs) = self.folder_previews.get(&path).cloned() {
            for im in imgs {
                if !self.visible_folder_thumbnails.contains(&im) { self.visible_folder_thumbnails.push(im); }
            }
        }
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), drag_sense());
        let painter = ui.painter();
        let folder_selected = self.selected_folders.contains(&path);
        painter.rect_filled(rect, 4.0, if folder_selected || resp.hovered() { CELL_BG_HI } else { CELL_BG });
        if folder_selected {
            painter.rect_stroke(rect.shrink(1.5), 3.0, Stroke::new(1.5_f32, Color32::from_rgb(175, 175, 175)));
        }
        // yellow folder body
        let inner = rect.shrink(14.0);
        let tab_h = 10.0;
        let body = egui::Rect::from_min_max(egui::pos2(inner.left(), inner.top() + tab_h * 0.4),
            egui::pos2(inner.right(), inner.bottom()));
        painter.rect_filled(egui::Rect::from_min_max(inner.min, egui::pos2(inner.left() + body.width() * 0.38, inner.top() + tab_h)), 3.0, YELLOW_BOT);
        painter.rect_filled(body, 3.0, YELLOW_BOT);
        // light top highlight
        painter.rect_filled(egui::Rect::from_min_max(body.min, egui::pos2(body.right(), body.top() + body.height() * 0.32)), 2.0, YELLOW_TOP);
        // collage previews
        let previews = self.folder_previews.get(&path).cloned().unwrap_or_default();
        if !previews.is_empty() {
            let cols = 2usize; let rows = 2usize;
            let cw = (body.width() - 36.0) / cols as f32;
            let ch = (body.height() - 32.0) / rows as f32;
            for (k, p) in previews.iter().take(4).enumerate() {
                let cx = body.left() + 13.0 + (k % cols) as f32 * (cw + 7.0);
                let cy = body.top() + 12.0 + (k / cols) as f32 * (ch + 7.0);
                let r = egui::Rect::from_min_size(egui::pos2(cx, cy), Vec2::new(cw, ch));
                painter.rect_filled(r, 1.0, Color32::from_rgb(235, 235, 235));
                if let Some(handle) = self.thumbnails.texture(p).cloned() {
                    // Correct ratio inside the little folder-picture slot,
                    // empty remainder filled with the slot's pale background.
                    paint_fitted_thumbnail(ui, &handle, r.shrink(1.0), Color32::from_rgb(235, 235, 235));
                }
            }
        }
        if folder_selected {
            let c = egui::pos2(rect.right() - 12.0, rect.bottom() - 12.0);
            painter.rect_filled(egui::Rect::from_center_size(c, Vec2::splat(13.0)), 2.0, Color32::from_rgb(150, 150, 150));
            painter.text(c, Align2::CENTER_CENTER, "✓", FontId::proportional(11.0), Color32::WHITE);
        }
        resp
    }

    fn photo_tile(&mut self, ui: &mut egui::Ui, idx: usize, w: f32, h: f32) -> egui::Response {
        // A folder switch (or a mid-row reload from a tile menu)
        // earlier in this same frame may already have replaced the
        // photo list, leaving this row's remaining indices stale.
        // Draw a blank tile for the rest of the frame instead of
        // indexing past the end — that panic was the app closing
        // silently on a folder double-click.
        let Some(photo) = self.photos.get(idx).cloned() else {
            return ui.allocate_exact_size(Vec2::new(w, h), Sense::hover()).1;
        };
        // Only tiles actually rendered this frame (the virtualized grid
        // renders just the rows on screen) count as visible for the
        // two-pass loader: their quick previews form pass 1, and their
        // hi-res replacements (pass 2) come once every visible quick
        // preview has been shown, before off-screen pictures sharpen.
        if !self.visible_thumbnails.contains(&photo.path) {
            self.visible_thumbnails.push(photo.path.clone());
        }
        let selected = self.selected.contains(&idx);
        let focused = self.focused == Some(idx);
        // Click-and-drag (not focusable): a click selects/opens as
        // before, and dragging the tile starts an Explorer-style
        // drag (see handle_tile_click / handle_drop_target).
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), drag_sense());
        let painter = ui.painter();
        let cell_bg = if resp.hovered() { CELL_BG_HI } else { CELL_BG };
        painter.rect_filled(rect, 3.0, cell_bg);
        if selected || focused {
            painter.rect_stroke(rect.shrink(1.5), 3.0, Stroke::new(1.5_f32, Color32::from_rgb(175, 175, 175)));
        }
        // Thumbnail at its correct ratio, centred in the upper area of the
        // tile: portrait photos sit tall and narrow with the cell colour
        // showing either side, wide photos show it above and below
        // (as in the ACDSee picture), instead of being stretched to fill.
        let thumb_h = h * 0.68;
        let t_rect = egui::Rect::from_min_max(rect.min + Vec2::new(6.0, 5.0), egui::pos2(rect.right() - 6.0, rect.top() + 5.0 + thumb_h));
        if let Some(handle) = self.thumbnails.texture(&photo.path).cloned() {
            paint_fitted_thumbnail(ui, &handle, t_rect, cell_bg);
        } else if let Some(err) = self.thumbnails.error(&photo.path) {
            painter.rect_filled(t_rect, 2.0, Color32::from_rgb(70, 60, 60));
            painter.text(t_rect.center(), Align2::CENTER_CENTER, format!("⚠ {}", photo.ext.to_uppercase()), FontId::proportional(12.0), Color32::from_rgb(230, 180, 180));
            resp.clone().on_hover_text(format!("Preview unavailable: {}", err));
        } else {
            painter.rect_filled(t_rect, 2.0, Color32::from_rgb(58, 58, 58));
            painter.text(t_rect.center(), Align2::CENTER_CENTER, photo.ext.to_uppercase(), FontId::proportional(14.0), MUTED);
        }
        // JPG badge top-right
        let badge = format!("{}", photo.type_label());
        let bw = 30.0; let bh = 15.0;
        let b_rect = egui::Rect::from_min_size(egui::pos2(rect.right() - bw - 3.0, rect.top() + 3.0), Vec2::new(bw, bh));
        painter.rect_filled(b_rect, 2.0, BADGE);
        painter.text(b_rect.center(), Align2::CENTER_CENTER, badge, FontId::proportional(10.0), Color32::WHITE);
        // Quality badges top-left, from the description tags:
        // "Blurry 9" / "Subjectless 7" (Bulk-Photo-Descriptor).
        {
            let mut by = rect.top() + 3.0;
            for (label, is_blurry) in self.visible_quality_badges(&photo) {
                let bw2 = (label.chars().count() as f32 * 6.2 + 12.0).min(rect.width() - 44.0).max(34.0);
                let r = egui::Rect::from_min_size(egui::pos2(rect.left() + 3.0, by), Vec2::new(bw2, bh));
                let bg = if is_blurry {
                    Color32::from_rgb(168, 64, 40)
                } else {
                    Color32::from_rgb(92, 82, 142)
                };
                painter.rect_filled(r, 2.0, bg);
                painter.text(r.center(), Align2::CENTER_CENTER, label, FontId::proportional(10.0), Color32::WHITE);
                by += bh + 3.0;
            }
        }
        // Person badge (face recognition, design 11.6): names of
        // confirmed people in this photo, when the feature is on.
        if let Some(names) = self.face_ui.photo_people.get(&photo.path) {
            if !names.is_empty() {
                let bw2 = (names.chars().count() as f32 * 6.0 + 14.0).min(rect.width() - 20.0).max(40.0);
                let r = egui::Rect::from_min_size(egui::pos2(rect.left() + 3.0, rect.bottom() - 42.0), Vec2::new(bw2, bh));
                painter.rect_filled(r, 2.0, Color32::from_rgb(52, 96, 62));
                painter.text(r.center(), Align2::CENTER_CENTER, shorten(names, 34), FontId::proportional(10.0), Color32::WHITE);
            }
        }
        // No basket badge on grid tiles: in the reference pictures a
        // basket picture's grid tile looks like every other tile -
        // basket membership is shown only in the basket strip, so
        // adding/removing a picture does not change its tile.
        // GPS pin bottom-left of thumb
        if photo.gps.is_some() {
            let c = egui::pos2(rect.left() + 11.0, rect.bottom() - 30.0);
            painter.circle_filled(c, 5.0, Color32::from_rgb(170, 170, 170));
            painter.line_segment([c + Vec2::new(-3.0, 3.0), c + Vec2::new(0.0, 9.0)], Stroke::new(2.0_f32, Color32::from_rgb(170, 170, 170)));
            painter.line_segment([c + Vec2::new(3.0, 3.0), c + Vec2::new(0.0, 9.0)], Stroke::new(2.0_f32, Color32::from_rgb(170, 170, 170)));
        }
        // filename
        painter.text(egui::pos2(rect.center().x, rect.bottom() - 9.0), Align2::CENTER_CENTER,
            shorten(&photo.name, 30), FontId::proportional(11.5),
            if selected { Color32::WHITE } else { TXT });
        // selected checkbox bottom-right (as in reference)
        if selected {
            let c = egui::pos2(rect.right() - 12.0, rect.bottom() - 12.0);
            painter.rect_filled(egui::Rect::from_center_size(c, Vec2::splat(13.0)), 2.0, Color32::from_rgb(150, 150, 150));
            painter.text(c, Align2::CENTER_CENTER, "✓", FontId::proportional(11.0), Color32::WHITE);
        }
        // Hovering a described photo shows its description (the
        // Preview pane and the big View carry it too).
        if !photo.description.trim().is_empty() {
            let body = clean_description(&photo);
            let badges = self.visible_quality_badges(&photo);
            let head = if badges.is_empty() {
                photo.name.clone()
            } else {
                format!(
                    "{}  —  {}",
                    photo.name,
                    badges.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join(" · ")
                )
            };
            let snippet: String = body.chars().take(300).collect();
            resp.clone().on_hover_text(format!("{}\n\n{}", head, snippet));
        }
        resp
    }

    /// The slim strip at the foot of the Manage grid (Rotate …,
    /// Slideshow ……… Grid / List / Thumbnail size), pictured pinned
    /// at the bottom of the grid area in the reference pictures,
    /// directly above the Basket pane. It is ONE row of constant
    /// height in every gallery state: the caller reserves its
    /// height first (see gallery()), so the grid's blank space is
    /// always ABOVE this strip and never piles up below it. (The
    /// person's attachments 61-63 showed the strip apparently
    /// "getting taller": the grid scroll area shrank to its
    /// contents, the strip floated up under the last row, and the
    /// leftover central space collected underneath the buttons,
    /// growing as the folder emptier got.)
    fn gallery_bottom_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button(RichText::new("⟲ Rotate Left").color(TXT).size(12.0)).clicked() { self.rotate_selected(false); }
            if ui.button(RichText::new("⟳ Rotate Right").color(TXT).size(12.0)).clicked() { self.rotate_selected(true); }
            if ui.button(RichText::new("Flip Horizontal").color(TXT).size(12.0)).clicked() { self.flip_selected(true); }
            if ui.button(RichText::new("Flip Vertical").color(TXT).size(12.0)).clicked() { self.flip_selected(false); }
            if ui.button(RichText::new("Resize...").color(TXT).size(12.0)).clicked() { self.open_resize(); }
            if ui.button(RichText::new("Slideshow").color(TXT).size(12.0)).clicked() {
                if let Some(i) = self.current_photo() { self.open_in_view(i); }
                self.slideshow = true; self.slideshow_last = Instant::now();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new("Thumbnail size").color(MUTED).size(12.0));
                ui.add_sized([150.0, 18.0], egui::Slider::new(&mut self.cell_w, 130.0f32..=320.0f32).show_value(false));
                if ui.button(RichText::new("List").color(MUTED).size(12.0)).clicked() { self.cell_w = 150.0; }
                if ui.button(RichText::new("Grid").color(MUTED).size(12.0)).clicked() { self.cell_w = 215.0; }
            });
        });
    }

    fn gallery(&mut self, ui: &mut egui::Ui) {
        self.breadcrumb_bar(ui);
        // Reserve the bottom strip's fixed height up front: the
        // grid area above gets everything else, in the flat grid,
        // the grouped view and an empty folder alike, so the
        // toolbar sits at the foot of the window in the same
        // place (directly above the Basket pane) no matter how
        // few pictures the folder holds.
        let toolbar_h: f32 = 44.0;
        let content_h = (ui.available_height() - toolbar_h).max(140.0);
        let folders = self.visible_folders();
        let indices = self.visible_indices();
        let avail = ui.available_width().max(200.0);
        let cols = ((avail / (self.cell_w + 6.0)).floor() as usize).clamp(1, 8);
        let cell_w = (avail - (cols as f32 - 1.0) * 4.0 - 8.0) / cols as f32;
        let thumb_h = cell_w * 0.66 + 30.0;
        // Measure this frame's thumbnail boxes for the loader: the
        // regular picture area in a tile (at least the 236x134 left
        // Preview pane, which shows the focused picture at that size),
        // and one little slot inside a folder tile. Refined/folder
        // thumbnails are made at these sizes (physical px) so their
        // final version is averaged down on the CPU to display size
        // instead of being shrunk by the GPU sampling/skipping pixels.
        self.display_box_pts = ((cell_w - 12.0).max(236.0), (thumb_h * 0.68).max(134.0));
        self.folder_box_pts = (((cell_w - 64.0) / 2.0).max(32.0), ((thumb_h - 64.0) / 2.0).max(24.0));
        self.visible_thumbnails.clear();
        self.visible_folder_thumbnails.clear();
        // Basket strip and the focused picture (Preview pane) are on
        // screen too, so they join the visible tiles in both passes. The tiles
        // themselves add their paths as they render (see photo_tile),
        // which for the virtualized grid is only the rows on screen.
        for p in self.basket.clone() {
            if !self.visible_thumbnails.contains(&p) { self.visible_thumbnails.push(p); }
        }
        if let Some(i) = self.current_photo() {
            if let Some(p) = self.photos.get(i).map(|p| p.path.clone()) {
                if !self.visible_thumbnails.contains(&p) { self.visible_thumbnails.push(p); }
            }
        }
        // The selected folder's first picture is on screen in the left
        // Preview pane too — as a folder preview (small/final), not as a
        // regular tile, so it joins the folder track only.
        if let Some(f) = self.selected_folders.first().cloned() {
            if let Some(p) = self.folder_previews.get(&f).and_then(|v| v.first().cloned()) {
                if !self.visible_folder_thumbnails.contains(&p) { self.visible_folder_thumbnails.push(p); }
            }
        }

        if self.group_by != "None" {
            // Blank space behind the grouped tiles: right-click
            // menu (Paste/New Folder) + drop-into-this-folder.
            let blank = self.gallery_blank_response(ui, avail, content_h);
            self.gallery_grouped(ui, &folders, &indices, cols, cell_w, thumb_h, content_h);
            self.finish_blank_drop(ui, &blank);
            self.gallery_bottom_toolbar(ui);
            // Same deferred folder opening as the flat grid below.
            self.apply_pending_navigation();
            return;
        }
        // flat virtualized grid: folders first, then photos, in rows
        #[derive(Clone)]
        enum Item { Folder(PathBuf), Photo(usize) }
        let mut items: Vec<Item> = Vec::new();
        for f in &folders { items.push(Item::Folder(f.clone())); }
        for &i in &indices { items.push(Item::Photo(i)); }
        if items.is_empty() {
            // A wholly blank folder still gets the blank-space
            // right-click menu (Paste / New Folder).
            let blank = self.gallery_blank_response(ui, avail, content_h);
            let c = blank.rect.center();
            ui.painter().text(c - Vec2::new(0.0, 12.0), Align2::CENTER_CENTER, "No images here yet.", FontId::proportional(15.0), MUTED);
            ui.painter().text(c + Vec2::new(0.0, 12.0), Align2::CENTER_CENTER, "Open a folder or drag in photos — or use File → Open Folder...", FontId::proportional(15.0), MUTED);
            ui.allocate_space(Vec2::new(avail, content_h));
            self.gallery_bottom_toolbar(ui);
            return;
        }
        let rows = (items.len() + cols - 1) / cols;
        let scroll_h = content_h;
        // Blank space behind the grid (drawn first, tiles on top):
        // its right-click menu and its drop-into-this-folder role.
        let blank = self.gallery_blank_response(ui, avail, scroll_h);
        // auto_shrink OFF: a short folder's grid keeps the full
        // reserved height (blank space inside the scroll area,
        // above the toolbar) instead of shrinking to its rows and
        // leaving the leftover space outside — below the toolbar.
        egui::ScrollArea::vertical().id_source("gallery_scroll").max_height(scroll_h).auto_shrink([false, false]).show_rows(ui, thumb_h + 4.0, rows, |ui, row_range| {
            for r in row_range {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 0.0);
                    for c in 0..cols {
                        let k = r * cols + c;
                        if k >= items.len() { ui.allocate_space(Vec2::new(cell_w, thumb_h)); continue; }
                        match items[k].clone() {
                            Item::Folder(path) => {
                                let resp = self.folder_tile(ui, path.clone(), cell_w, thumb_h);
                                let name = display_name_for_path(&path);
                                // filename under folder is drawn in tile strip below via label in same cell:
                                // (tile already includes it visually through painter? draw here)
                                ui.painter().text(egui::pos2(resp.rect.center().x, resp.rect.bottom() - 9.0), Align2::CENTER_CENTER, shorten(&name, 30), FontId::proportional(11.5), TXT);
                                // Single click selects the folder; double-click opens it.
                                self.handle_folder_click(ui, resp, path.clone());
                            }
                            Item::Photo(idx) => {
                                let resp = self.photo_tile(ui, idx, cell_w, thumb_h);
                                self.handle_tile_click(ui, resp, idx);
                            }
                        }
                    }
                });
            }
        });
        self.finish_blank_drop(ui, &blank);
        // The bottom mini toolbar, pinned: the scroll area above
        // took exactly content_h (auto_shrink off), so this strip
        // always lands at the foot of the Manage window, directly
        // above the Basket pane, at its one fixed height.
        self.gallery_bottom_toolbar(ui);
        // A folder double-clicked in the grid above opens only now
        // that every tile of this frame is drawn (see
        // request_navigation): switching earlier crashed the app.
        self.apply_pending_navigation();
    }

    /// A folder a drag can land on (folder tile, tree row,
    /// breadcrumb chip): register it for right-drag hit-testing,
    /// outline it while a drag hovers, and on release start the
    /// copy/move (Ctrl copies, Shift moves, plain = Explorer's
    /// same-drive rule).
    fn handle_drop_target(&mut self, ui: &egui::Ui, resp: &egui::Response, dest: PathBuf) {
        self.drop_targets.push((resp.rect, dest.clone()));
        if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
            let mods = ui.input(|i| i.modifiers);
            let paths = payload.paths.clone();
            self.dragging_paths = None;
            self.drop_paths(paths, dest, mods.ctrl, mods.shift);
        } else if resp.dnd_hover_payload::<DragPayload>().is_some() {
            let p = ui.painter();
            p.rect_stroke(resp.rect.expand(2.0), 4.0, Stroke::new(2.5_f32, Color32::from_rgb(90, 170, 255)));
        }
    }

    /// The gallery's blank space, laid down BEFORE the tiles draw
    /// (tiles are on top and win their clicks): right-clicking
    /// empty space here opens the blank menu (Paste, New Folder…),
    /// and it is also the "drop into this folder" target for drags
    /// released over the open folder's background. Registered
    /// first, so folder tiles registered after it win a right-drag
    /// release (see drop_dest_at).
    fn gallery_blank_response(&mut self, ui: &mut egui::Ui, w: f32, h: f32) -> egui::Response {
        let rect = egui::Rect::from_min_size(ui.cursor().min, Vec2::new(w, h));
        // A child ui over the same rect: allocate_ui_at_rect would
        // advance the parent cursor past the blank and push the
        // grid down (seen in the first screenshot check); child_ui
        // leaves the parent layout exactly where it was, so the
        // scroll area draws its tiles on top of this layer.
        let mut child = ui.child_ui(rect, egui::Layout::top_down(egui::Align::Min));
        let resp = child.allocate_exact_size(Vec2::new(w, h), click_sense()).1;
        if resp.clicked() {
            release_keyboard_focus(ui.ctx());
        }
        if !is_this_pc(&self.folder) {
            self.drop_targets.push((rect, self.folder.clone()));
        }
        resp.clone().context_menu(|ui| self.blank_gallery_menu(ui));
        if self.blank_menu_demo {
            // Screenshot staging (--blank-menu): the same menu,
            // drawn open over the gallery.
            let pos = rect.min + Vec2::new(340.0, 110.0);
            egui::Area::new(egui::Id::new("blank_menu_demo")).fixed_pos(pos).show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| self.blank_gallery_menu(ui));
            });
        }
        resp
    }

    /// After the tiles have drawn: if a drag payload is STILL
    /// hovering the blank area on the release frame, no folder
    /// tile/tree/chip took it, so it lands in the open folder
    /// (Ctrl+drop here copies in place, a plain drop back home
    /// does nothing — both Explorer's rules).
    fn finish_blank_drop(&mut self, ui: &egui::Ui, blank: &egui::Response) {
        let Some(payload) = blank.dnd_hover_payload::<DragPayload>() else { return };
        if ui.input(|i| i.pointer.any_released()) {
            let mods = ui.input(|i| i.modifiers);
            let paths = payload.paths.clone();
            let dest = self.folder.clone();
            self.dragging_paths = None;
            self.drop_paths(paths, dest, mods.ctrl, mods.shift);
        } else if blank.contains_pointer() {
            ui.painter().rect_stroke(blank.rect.expand(1.0), 3.0, Stroke::new(2.0_f32, Color32::from_rgb(90, 170, 255)));
        }
    }

    /// Start tracking a right-button drag from this tile (Explorer
    /// asks Copy here / Move here / Cancel on release, over a
    /// folder). `selected` is the tile's path set after making
    /// sure the tile itself is the selection, as Explorer selects
    /// on mouse-down before a drag. A right-click in place never
    /// becomes a drag: update() only offers the choice menu when
    /// the pointer moved (right_drag_dest).
    fn begin_right_drag(&mut self, ui: &egui::Ui, resp: &egui::Response, paths: Vec<PathBuf>) {
        if self.right_drag.is_some() { return; }
        let pressed = ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Secondary));
        if pressed && resp.contains_pointer() {
            if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                self.right_drag = Some((paths, pos));
            }
        }
    }

    /// The release half of a right-button drag: on release over a
    /// folder (after a real move) open Explorer's Copy here /
    /// Move here / Cancel choice at the pointer; a right-click in
    /// place, a release over nowhere, or Esc leaves things be.
    fn finish_right_drag(&mut self, ctx: &Context) {
        let Some((paths, press)) = self.right_drag.clone() else { return };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.right_drag = None;
            return;
        }
        if ctx.input(|i| i.pointer.secondary_down()) { return; }
        self.right_drag = None;
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            if let Some(dest) = right_drag_dest(&self.drop_targets, press, pos) {
                self.drop_menu = Some((paths, dest, pos));
            }
        }
    }

    /// The Copy here / Move here / Cancel menu a right-drag
    /// release opens (Explorer's right-drag menu). Clicking away
    /// or Esc cancels.
    fn drop_choice_menu(&mut self, ctx: &Context) {
        let Some((paths, dest, pos)) = self.drop_menu.clone() else {
            self.drop_menu_rect = None;
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.drop_menu = None;
            self.drop_menu_rect = None;
            return;
        }
        if let Some(r) = self.drop_menu_rect {
            let outside = ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary))
                && ctx.input(|i| i.pointer.hover_pos()).map(|p| !r.contains(p)).unwrap_or(false);
            if outside {
                self.drop_menu = None;
                self.drop_menu_rect = None;
                return;
            }
        }
        let mut action: Option<Option<bool>> = None; // Some(Some(copy)) / Some(None)=Cancel
        let resp = egui::Area::new(egui::Id::new("drop_choice_menu"))
            .fixed_pos(pos + Vec2::new(4.0, 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(130.0);
                    if ui.button("Copy here").clicked() { action = Some(Some(true)); }
                    if ui.button("Move here").clicked() { action = Some(Some(false)); }
                    if ui.button("Cancel").clicked() { action = Some(None); }
                });
            });
        self.drop_menu_rect = Some(resp.response.rect);
        if let Some(choice) = action {
            self.drop_menu = None;
            self.drop_menu_rect = None;
            if let Some(copy) = choice {
                self.start_paste_job(paths, dest, !copy, if copy { "Copy" } else { "Move" });
            }
        }
    }

    /// The drag cursor and its label, following the pointer while
    /// files are dragged (primary or right-button): how many items,
    /// and — live, from the same rule a release would use — whether
    /// dropping here would Copy or Move, or cannot drop here. The
    /// system cursor is set to Copy / Move / NoDrop accordingly and
    /// Explorer's little document is painted at the pointer tip with
    /// a [+] badge in its corner for a copy only (a move shows the
    /// plain document, no plus), because the [+] is part of the
    /// cursor picture, not a separate cursor icon egui can select.
    fn draw_drag_ghost(&mut self, ctx: &Context) {
        let demo = self.drag_demo_copy;
        let (paths, primary) = if demo.is_some() {
            let Some(p) = &self.dragging_paths else { return };
            (p.clone(), true)
        } else if let Some(p) = &self.dragging_paths {
            (p.clone(), true)
        } else if let Some((p, press)) = &self.right_drag {
            let moved = ctx.input(|i| i.pointer.hover_pos()).map(|pos| (pos - *press).length() >= 6.0).unwrap_or(false);
            if !moved { return; }
            (p.clone(), false)
        } else { return };
        if paths.is_empty() { return; }
        // Pointer, destination folder and modifiers: staged for the
        // --drag-copy-demo / --drag-move-demo screenshots (pointer at
        // the centre of the first subfolder tile, Ctrl held or not),
        // read from the real pointer otherwise. `dest` is this
        // frame's drop target under the pointer, and Ctrl/Shift are
        // the same modifiers a release reads, so the cursor flips
        // the moment they (or the destination drive) change.
        let (pos, dest, ctrl, shift, demo_rect) = if let Some(copy) = demo {
            let chosen = self.folders.first().cloned().unwrap_or_else(|| self.folder.clone());
            let found = self.drop_targets.iter().rev().find(|(_, d)| *d == chosen);
            match found {
                Some((rect, d)) => (rect.center(), Some(d.clone()), copy, false, Some(*rect)),
                None => (ctx.input(|i| i.screen_rect.center()), Some(chosen), copy, false, None),
            }
        } else {
            let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else { return };
            let mods = ctx.input(|i| i.modifiers);
            (pos, drop_dest_at(&self.drop_targets, pos), mods.ctrl, mods.shift, None)
        };
        let kind = drag_cursor_kind(&paths, dest.as_deref(), ctrl, shift, primary);
        // Called last in the frame, so this wins over any hover
        // cursor a tile set earlier: the real OS cursor now differs
        // for copy (Copy icon), move (Move icon) and cannot-drop.
        ctx.set_cursor_icon(kind.cursor_icon());
        let dest_name = dest.as_ref().map(|d| shorten(&display_name_for_path(d), 20));
        let action = match kind {
            DragCursorKind::Copy => dest_name.clone().map(|n| format!("Copy to {}", n)).unwrap_or_else(|| "Copy".to_string()),
            DragCursorKind::Move => dest_name.clone().map(|n| format!("Move to {}", n)).unwrap_or_else(|| "Move".to_string()),
            DragCursorKind::Choose => "release over a folder".to_string(),
            DragCursorKind::NoDrop => "release over a folder".to_string(),
        };
        let first = paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let label = if paths.len() == 1 {
            format!("{} — {}", shorten(&first, 22), action)
        } else {
            format!("{} items — {}", paths.len(), action)
        };
        let w = (label.chars().count() as f32 * 6.2 + 20.0).clamp(120.0, 280.0);
        let mut rect = egui::Rect::from_min_size(pos + Vec2::new(44.0, 50.0), Vec2::new(w, 24.0));
        // Keep the label on screen near the window's right/bottom edge.
        let screen = ctx.input(|i| i.screen_rect);
        if rect.max.x > screen.max.x { rect = rect.translate(Vec2::new(screen.max.x - rect.max.x - 4.0, 0.0)); }
        if rect.max.y > screen.max.y { rect = rect.translate(Vec2::new(0.0, (screen.max.y - rect.max.y - 4.0).max(screen.min.y - rect.min.y))); }
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drag_ghost")));
        if let Some(r) = demo_rect {
            // Staged shots only: outline the target folder as a real
            // hovered drop does, so the photograph reads as a drag
            // over that folder (there is no real pointer to hover it).
            painter.rect_stroke(r.expand(2.0), 4.0, Stroke::new(2.5_f32, Color32::from_rgb(90, 170, 255)));
        }
        paint_drag_cursor(&painter, pos, kind);
        painter.rect_filled(rect, 4.0, Color32::from_rgba_unmultiplied(35, 35, 35, 235));
        painter.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)));
        painter.text(rect.center(), Align2::CENTER_CENTER, label, FontId::proportional(12.0), TXT);
    }

    // File-list folder behaviour (the rule the person asked for):
    //   single click = select the folder (file actions then act on it)
    //   double click = open it.  Right click = folder actions menu.
    fn handle_folder_click(&mut self, ui: &egui::Ui, resp: egui::Response, path: PathBuf) {
        let name = display_name_for_path(&path);
        resp.clone().on_hover_text("Click once to select this folder — Delete, Move… and Rename will act on it.\nDouble-click to open it.");
        if resp.double_clicked() {
            // Do NOT navigate here: this tile is mid-row, and the
            // switch clears `photos` under the tiles after it in
            // the same row. `gallery` applies it after the frame.
            self.request_navigation(path.clone());
            return;
        }
        // Dragging this folder tile: Explorer selects on
        // mouse-down, before the drag — and a Ctrl held down to
        // mean "copy" must not toggle that selection off, so set
        // it directly instead of via select_folder.
        if resp.drag_started() {
            release_keyboard_focus(ui.ctx());
            if !self.selected_folders.contains(&path) {
                self.clear_photo_selection();
                self.selected_folders = vec![path.clone()];
            }
            let paths = self.selected_folders.clone();
            resp.dnd_set_drag_payload(DragPayload { paths: paths.clone() });
            self.dragging_paths = Some(paths);
        }
        if ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Secondary)) && resp.contains_pointer() {
            if !self.selected_folders.contains(&path) {
                self.clear_photo_selection();
                self.selected_folders = vec![path.clone()];
            }
            let paths = self.selected_folders.clone();
            self.begin_right_drag(ui, &resp, paths);
        }
        // A folder tile is a drop target: releasing a drag over it
        // copies/moves into this folder.
        self.handle_drop_target(ui, &resp, path.clone());
        if resp.secondary_clicked() && !self.selected_folders.contains(&path) {
            self.clear_photo_selection();
            self.selected_folders = vec![path.clone()];
        }
        if resp.clicked() {
            release_keyboard_focus(ui.ctx());
            self.select_folder(&path, ui);
        }
        resp.context_menu(|ui| {
            if !self.selected_folders.contains(&path) {
                self.clear_photo_selection();
                self.selected_folders = vec![path.clone()];
            }
            ui.label(RichText::new(name.clone()).strong().color(TXT));
            ui.label(RichText::new(path.display().to_string()).color(MUTED).size(11.0));
            ui.separator();
            if ui.button("Open Folder    Enter").clicked() { self.request_navigation(path.clone()); ui.close_menu(); }
            ui.separator();
            if ui.button("Cut    Ctrl+X").clicked() { self.set_file_clipboard(vec![path.clone()], true); ui.close_menu(); }
            if ui.button("Copy    Ctrl+C").clicked() { self.set_file_clipboard(vec![path.clone()], false); ui.close_menu(); }
            if ui.button("Paste    Ctrl+V").clicked() { self.paste_into(Some(path.clone())); ui.close_menu(); }
            if ui.button("Duplicate").clicked() { self.duplicate_paths(vec![path.clone()]); ui.close_menu(); }
            ui.separator();
            if ui.button("Rename    F2").clicked() { self.open_rename(); ui.close_menu(); }
            if ui.button("Batch Rename...").clicked() { self.open_batch_rename(); ui.close_menu(); }
            if ui.button("Delete    Delete").clicked() { self.show_delete = true; ui.close_menu(); }
            ui.separator();
            if ui.button("Copy to Folder...    Alt+C").clicked() { let t = self.target_paths(); self.copy_to_folder(t); ui.close_menu(); }
            if ui.button("Move to Folder...    Alt+M").clicked() { let t = self.target_paths(); self.move_to_folder(t); ui.close_menu(); }
            if ui.button("Properties...    Alt+Enter").clicked() { self.show_props = true; ui.close_menu(); }
            ui.separator();
            self.cache_exclude_menu_item(ui, &path);
        });
    }

    fn handle_tile_click(&mut self, ui: &egui::Ui, resp: egui::Response, idx: usize) {
        // Stale tile from before a same-frame folder switch/reload
        // (see photo_tile): nothing to select or open from it.
        if self.photos.get(idx).is_none() { return; }
        if resp.double_clicked() {
            self.open_in_view(idx);
            return;
        }
        // Dragging this photo: Explorer selects it on mouse-down
        // (an unselected tile becomes the single selection, a
        // selected tile drags the whole selection), then the
        // payload carries those paths to a folder tile, a tree
        // folder, a breadcrumb or this folder's blank space.
        if resp.drag_started() {
            release_keyboard_focus(ui.ctx());
            if !self.selected.contains(&idx) {
                self.selected_folders.clear();
                self.selected = vec![idx];
                self.focused = Some(idx);
                self.last_clicked = Some(idx);
            }
            let paths = self.selected_paths();
            resp.dnd_set_drag_payload(DragPayload { paths: paths.clone() });
            self.dragging_paths = Some(paths);
        }
        if ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Secondary)) && resp.contains_pointer() {
            if !self.selected.contains(&idx) {
                self.selected_folders.clear();
                self.selected = vec![idx];
                self.focused = Some(idx);
                self.last_clicked = Some(idx);
            }
            let paths = self.selected_paths();
            self.begin_right_drag(ui, &resp, paths);
        }
        if resp.secondary_clicked() && !self.selected.contains(&idx) {
            self.selected_folders.clear();
            self.selected = vec![idx];
        }
        if resp.clicked() {
            // The tile takes the keyboard with it: a text box that
            // still holds focus (the search field, say) must not
            // keep swallowing Ctrl+C/Ctrl+V as "typing" now that
            // the person is working with this thumbnail.
            release_keyboard_focus(ui.ctx());
            self.selected_folders.clear();
            let mods = ui.input(|i| i.modifiers);
            if mods.shift {
                let anchor = self.last_clicked.unwrap_or(idx).min(idx);
                let end = self.last_clicked.unwrap_or(idx).max(idx);
                if !mods.ctrl { self.selected.clear(); }
                for i in anchor..=end { if !self.selected.contains(&i) { self.selected.push(i); } }
            } else if mods.ctrl || mods.command {
                if self.selected.contains(&idx) { self.selected.retain(|x| *x != idx); } else { self.selected.push(idx); }
            } else {
                self.selected = vec![idx];
            }
            self.focused = Some(idx);
            self.last_clicked = Some(idx);
        }
        resp.context_menu(|ui| {
            if !self.selected.contains(&idx) { self.selected_folders.clear(); self.selected = vec![idx]; self.focused = Some(idx); }
            let name = self.photos.get(idx).map(|p| p.name.clone()).unwrap_or_default();
            ui.label(RichText::new(name).strong().color(TXT));
            if ui.button("View Image    Enter").clicked() { self.open_in_view(idx); ui.close_menu(); }
            ui.separator();
            if ui.button("Add to Image Basket    Ctrl+B").clicked() { self.add_selected_to_basket(); ui.close_menu(); }
            if ui.button("Remove from Image Basket    Alt+X").clicked() { self.remove_selected_from_basket(); ui.close_menu(); }
            ui.separator();
            if ui.button("Rotate Right").clicked() { self.rotate_selected(true); ui.close_menu(); }
            if ui.button("Rotate Left").clicked() { self.rotate_selected(false); ui.close_menu(); }
            if ui.button("Flip Horizontally").clicked() { self.flip_selected(true); ui.close_menu(); }
            if ui.button("Flip Vertically").clicked() { self.flip_selected(false); ui.close_menu(); }
            if ui.button("Resize...").clicked() { self.open_resize(); ui.close_menu(); }
            ui.menu_button("Convert File Format", |ui| {
                // Pictured submenu (attachment 43): Convert... opens
                // the dialog; Last Used Settings converts straight
                // away with the settings it was last used with.
                if ui.button("Convert...    Ctrl+Alt+F").clicked() { self.open_convert(false); ui.close_menu(); }
                if ui.button("Last Used Settings").clicked() { let t = self.image_target_paths(); let s = self.convert.clone(); self.do_convert(t, s, None); ui.close_menu(); }
            });
            ui.separator();
            if ui.button("Cut    Ctrl+X").clicked() { let t = self.target_paths(); self.set_file_clipboard(t, true); ui.close_menu(); }
            if ui.button("Copy    Ctrl+C").clicked() { let t = self.target_paths(); self.set_file_clipboard(t, false); ui.close_menu(); }
            if ui.button("Paste    Ctrl+V").clicked() { self.paste_clipboard(); ui.close_menu(); }
            if ui.button("Duplicate").clicked() { let t = self.target_paths(); self.duplicate_paths(t); ui.close_menu(); }
            if ui.button("Rename    F2").clicked() { self.open_rename(); ui.close_menu(); }
            if ui.button("Batch Rename...").clicked() { self.open_batch_rename(); ui.close_menu(); }
            if ui.button("Delete    Delete").clicked() { self.show_delete = true; ui.close_menu(); }
            ui.separator();
            if ui.button("Copy to Folder...    Alt+C").clicked() { let t = self.target_paths(); self.copy_to_folder(t); ui.close_menu(); }
            if ui.button("Move to Folder...    Alt+M").clicked() { let t = self.target_paths(); self.move_to_folder(t); ui.close_menu(); }
            if ui.button("Open Containing Folder").clicked() { self.open_containing(); ui.close_menu(); }
            if ui.button("Properties...    Alt+Enter").clicked() { self.show_props = true; ui.close_menu(); }
            if ui.button("Show on Map").clicked() { self.mode = Mode::Map; ui.close_menu(); }
        });
    }

    fn group_key(&self, p: &Photo) -> String {
        match self.group_by.as_str() {
            "Image Type" => p.type_label(),
            "Date Taken" => fmt_date_day(p.taken),
            "File Size" => if p.size < 1024 * 1024 { "Under 1 MB".to_string() } else if p.size < 5 * 1024 * 1024 { "1–5 MB".to_string() } else { "Over 5 MB".to_string() },
            _ => p.type_label(),
        }
    }
    fn gallery_grouped(&mut self, ui: &mut egui::Ui, folders: &[PathBuf], indices: &[usize], cols: usize, cell_w: f32, thumb_h: f32, max_h: f32) {
        // auto_shrink OFF + capped at the reserved content height,
        // like the flat grid: a short grouped folder keeps its
        // blank space inside the scroll area (above the bottom
        // toolbar pinned by gallery()) instead of shrinking up
        // under its last group.
        egui::ScrollArea::vertical().id_source("gallery_grouped").max_height(max_h).auto_shrink([false, false]).show(ui, |ui| {
            if !folders.is_empty() {
                ui.label(RichText::new("Folders").color(TXT).strong());
                let mut fs = folders.to_vec();
                for chunk in fs.chunks_mut(cols) {
                    ui.horizontal(|ui| {
                        for path in chunk.iter().cloned().collect::<Vec<_>>() {
                            let resp = self.folder_tile(ui, path.clone(), cell_w, thumb_h);
                            let name = display_name_for_path(&path);
                            ui.painter().text(egui::pos2(resp.rect.center().x, resp.rect.bottom() - 9.0), Align2::CENTER_CENTER, shorten(&name, 30), FontId::proportional(11.5), TXT);
                            // Single click selects the folder; double-click opens it.
                            self.handle_folder_click(ui, resp, path.clone());
                        }
                    });
                }
                ui.add_space(8.0);
            }
            let mut last_key = String::new();
            let mut col = 0usize;
            let mut row_open = false;
            for &idx in indices {
                // Stale after a same-frame switch/reload: skip the
                // rest of this frame's tiles rather than panic.
                let Some(photo) = self.photos.get(idx) else { continue };
                let key = self.group_key(photo);
                if key != last_key {
                    if row_open { ui.end_row(); row_open = false; col = 0; }
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("{}  ({})", key, self.group_by)).color(TXT).strong().size(13.0));
                    ui.separator();
                    last_key = key;
                }
                if col == 0 { ui.horizontal(|ui| { ui.spacing_mut().item_spacing = egui::vec2(4.0, 0.0); }); row_open = true; }
                // render tile inline (horizontal scope is awkward; use allocate in current ui)
                let resp = self.photo_tile(ui, idx, cell_w, thumb_h);
                self.handle_tile_click(ui, resp, idx);
                col += 1;
                if col >= cols { col = 0; row_open = false; }
            }
            if indices.is_empty() && folders.is_empty() {
                ui.label(RichText::new("No images here yet.").color(MUTED));
            }
        });
    }

    // ======================= view mode =======================
    fn view_mode(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        // A stale focus/selection index (e.g. the list was replaced
        // by a folder switch) must not panic the big view either:
        // fall back to a valid photo, or the empty message.
        let idx = match self.current_photo().and_then(|i| self.photos.get(i).map(|_| i))
            .or_else(|| if self.photos.is_empty() { None } else { Some(0) }) { Some(i) => i, None => {
            ui.centered_and_justified(|ui| ui.label(RichText::new("No image to show").color(MUTED).size(16.0)));
            return;
        }};
        let photo = self.photos[idx].clone();
        // background
        let avail = ui.available_size();
        let (rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, Color32::from_rgb(17, 17, 17));
        // Effective zoom for this frame: press-and-hold shows actual
        // pixels (1.0) whatever the resting zoom; otherwise an explicit
        // wheel zoom, or fit-to-window (shrink only, never past 100%).
        let mut effective_zoom: Option<f32> = None;
        let mut face_img_rect: Option<egui::Rect> = None;
        if let Some(h) = self.view_texture(ctx, &photo.path) {
            let natural = h.size_vec2();
            let fit = fitted_zoom(rect.size(), natural);
            let holding = self.view_hold_saved.is_some();
            // Zoom modes (the person's Zoom menu): Fit Image shrinks to
            // fit (never past 100%); Full Size is actual pixels; Fit
            // Width / Fit Height fill one axis; Custom is the explicit
            // percentage (Num +/-, Zoom To..., Zoom Lock carry-over).
            let zoom = if holding { 1.0 } else {
                match self.view_zoom_mode {
                    ZoomMode::FitImage => fit,
                    ZoomMode::FullSize => 1.0,
                    ZoomMode::FitWidth => fit_width_zoom(rect.size(), natural),
                    ZoomMode::FitHeight => fit_height_zoom(rect.size(), natural),
                    ZoomMode::Custom => self.view_zoom.unwrap_or(fit),
                }
            };
            if !holding { self.view_effective_zoom = zoom; }
            effective_zoom = Some(zoom);
            let size = natural * zoom;
            let pan = clamp_pan(if holding { self.view_hold_pan } else { self.view_pan }, rect.size(), size);
            if holding { self.view_hold_pan = pan; } else { self.view_pan = pan; }
            let center = rect.center() + pan;
            let img_rect = egui::Rect::from_center_size(center, size);
            // paint the full image rect, clipped to the viewport (no distortion)
            let clip_painter = ui.painter().with_clip_rect(rect);
            clip_painter.add(egui::Shape::image(h.id(), img_rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)), Color32::WHITE));
            // Remembered for the face overlay drawn at the end of
            // view_mode (after the caption strip), when the view's
            // own painter borrow has ended.
            face_img_rect = Some(img_rect);
            // nav hint arrows
            if ui.available_width() > 300.0 {
                painter.text(egui::pos2(rect.left() + 20.0, rect.center().y), Align2::CENTER_CENTER, "‹", FontId::proportional(34.0), MUTED);
                painter.text(egui::pos2(rect.right() - 20.0, rect.center().y), Align2::CENTER_CENTER, "›", FontId::proportional(34.0), MUTED);
            }
            // The scale lives in the bottom status bar (as in the
            // person's pictures), not floating over the photo. The
            // bottom bar is drawn before this panel, so it picks this
            // up next frame — imperceptible, and exact once settled.
            self.view_scale_pct = view_percent(zoom);
            if holding {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if resp.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::ZoomIn);
            }

            // Press-and-hold to 100%: after a short hold (so a plain
            // click, and double-click back to the folder, still behave
            // as clicks), jump to actual pixels anchored on the point
            // under the cursor. Releasing returns to the saved view.
            let pointer_down = resp.is_pointer_button_down_on();
            if pointer_down && self.view_hold_saved.is_none() {
                match self.view_press_since {
                    None => { self.view_press_since = Some(Instant::now()); }
                    Some(since) if since.elapsed() >= Duration::from_millis(150) => {
                        if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                            self.view_hold_saved = Some((self.view_zoom, self.view_pan, self.view_zoom_mode));
                            self.view_hold_pan = clamp_pan(
                                hold_pan_for_point(rect.center(), center, zoom, pos),
                                rect.size(), natural);
                            ctx.request_repaint();
                        }
                    }
                    _ => {}
                }
            }
            if !pointer_down {
                self.view_press_since = None;
                if let Some((saved_zoom, saved_pan, saved_mode)) = self.view_hold_saved.take() {
                    self.view_zoom = saved_zoom; self.view_pan = saved_pan; self.view_zoom_mode = saved_mode;
                }
            }
        } else {
            painter.text(rect.center(), Align2::CENTER_CENTER, "Could not load this image", FontId::proportional(16.0), MUTED);
            self.view_scale_pct = 0;
        }
        // Description caption strip along the bottom of the big
        // view: the quality badges, then the photo's description
        // (Bulk-Photo-Descriptor sidecar when there is one) wrapped
        // to three lines. It stays out of the way of the ‹ › hints.
        {
            let badges = self.visible_quality_badges(&photo);
            let body_flat: String = clean_description(&photo)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if (!badges.is_empty() || !body_flat.is_empty()) && rect.width() > 320.0 {
                let max_chars = ((rect.width() - 48.0) / 6.3) as usize;
                let mut caption_lines: Vec<String> = Vec::new();
                if !body_flat.is_empty() && max_chars > 0 {
                    let mut cur = String::new();
                    for word in body_flat.split(' ') {
                        if !cur.is_empty() && cur.chars().count() + 1 + word.chars().count() > max_chars {
                            caption_lines.push(cur.clone());
                            cur.clear();
                        }
                        if !cur.is_empty() {
                            cur.push(' ');
                        }
                        cur.push_str(word);
                    }
                    if !cur.is_empty() {
                        caption_lines.push(cur);
                    }
                    caption_lines.truncate(3);
                    let shown: usize = caption_lines.iter().map(|l| l.chars().count()).sum::<usize>() + caption_lines.len();
                    if body_flat.chars().count() > shown {
                        if let Some(last) = caption_lines.last_mut() {
                            if last.chars().count() > 3 {
                                last.pop();
                                last.push('…');
                            }
                        }
                    }
                }
                let strip_h = 10.0
                    + if badges.is_empty() { 0.0 } else { 17.0 }
                    + caption_lines.len() as f32 * 15.0
                    + 4.0;
                let strip = egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 10.0, rect.bottom() - strip_h - 10.0),
                    egui::pos2(rect.right() - 10.0, rect.bottom() - 10.0),
                );
                painter.rect_filled(strip, 4.0, Color32::from_rgba_unmultiplied(18, 18, 20, 205));
                let mut y = strip.top() + 8.0;
                if !badges.is_empty() {
                    painter.text(
                        egui::pos2(strip.left() + 12.0, y + 7.0),
                        Align2::LEFT_CENTER,
                        badges.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("   ·   "),
                        FontId::proportional(12.5),
                        Color32::from_rgb(240, 180, 110),
                    );
                    y += 17.0;
                }
                for line in &caption_lines {
                    painter.text(
                        egui::pos2(strip.left() + 12.0, y + 7.0),
                        Align2::LEFT_CENTER,
                        line.clone(),
                        FontId::proportional(12.0),
                        TXT,
                    );
                    y += 15.0;
                }
            }
        }
        // Dragging pans: the temporary 100% hold view first (its pan is
        // discarded on release), otherwise an explicit wheel zoom.
        if resp.dragged() {
            if self.view_hold_saved.is_some() { self.view_hold_pan += resp.drag_delta(); }
            else if self.view_zoom.is_some() { self.view_pan += resp.drag_delta(); }
        }
        if resp.double_clicked() {
            self.view_press_since = None; self.view_hold_saved = None; self.view_hold_pan = Vec2::ZERO;
            self.mode = Mode::Manage;
        }
        // Mouse wheel = next/previous photo (the person's rule), never
        // zoom: wheel down/towards moves forward, wheel up/away back.
        // Zooming is the Num-pad keys and the Zoom menu. A half-finished
        // wheel gesture is forgotten when the pointer leaves the photo.
        let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
        if resp.hovered() && scroll.abs() > 0.01 && self.view_hold_saved.is_none() {
            let (steps, remaining) = wheel_step(self.view_wheel_acc, scroll);
            self.view_wheel_acc = remaining;
            if steps != 0 {
                let dir = if steps > 0 { 1isize } else { -1isize };
                for _ in 0..steps.unsigned_abs() { self.step_photo(dir); }
            }
        } else if !resp.hovered() {
            self.view_wheel_acc = 0.0;
        }
        let _ = effective_zoom;
        // right-click menu
        resp.context_menu(|ui| {
            // `zoom`/`natural` live inside the texture block above, so
            // the menu reads the last painted frame's values instead.
            let cur_zoom = self.view_effective_zoom;
            let nat = Vec2::new(photo.width as f32, photo.height as f32);
            let vp = rect.size();
            if ui.button("Full Screen    F").clicked() { self.fullscreen = !self.fullscreen; ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen)); ui.close_menu(); }
            // The Zoom submenu, exactly as pictured (picture-21): the
            // current sizing mode carries the tick.
            ui.menu_button("Zoom", |ui| {
                let tick = |on: bool| -> &'static str { if on { "✓ " } else { "  " } };
                if ui.button("Zoom In    Num +").clicked() { self.view_zoom_mode = ZoomMode::Custom; self.view_zoom = Some(zoom_step_in(cur_zoom)); ui.close_menu(); }
                if ui.button("Zoom Out    Num -").clicked() { self.view_zoom_mode = ZoomMode::Custom; self.view_zoom = Some(zoom_step_out(cur_zoom)); ui.close_menu(); }
                ui.separator();
                if ui.button(format!("{}Full Size    /", tick(self.view_zoom_mode == ZoomMode::FullSize))).clicked() { self.view_zoom_mode = ZoomMode::FullSize; self.view_zoom = Some(1.0); ui.close_menu(); }
                if ui.button(format!("{}Fit Image    Num *", tick(self.view_zoom_mode == ZoomMode::FitImage))).clicked() { self.view_zoom_mode = ZoomMode::FitImage; self.view_zoom = None; self.view_pan = Vec2::ZERO; ui.close_menu(); }
                if ui.button(format!("{}Fit Width    Alt+Right", tick(self.view_zoom_mode == ZoomMode::FitWidth))).clicked() { self.view_zoom_mode = ZoomMode::FitWidth; self.view_zoom = Some(fit_width_zoom(vp, nat)); ui.close_menu(); }
                if ui.button(format!("{}Fit Height    Alt+Down", tick(self.view_zoom_mode == ZoomMode::FitHeight))).clicked() { self.view_zoom_mode = ZoomMode::FitHeight; self.view_zoom = Some(fit_height_zoom(vp, nat)); ui.close_menu(); }
                if ui.button(format!("{}Zoom Lock    Ctrl+Num /", tick(self.zoom_lock))).clicked() { self.zoom_lock = !self.zoom_lock; self.set_status(if self.zoom_lock { "Zoom Lock on — the next photo keeps this %" } else { "Zoom Lock off" }.to_string()); ui.close_menu(); }
                ui.separator();
                if ui.button("Zoom To...    Z").clicked() { self.zoom_to_text = view_percent(cur_zoom).to_string(); self.zoom_to_focus = true; self.show_zoom_to = true; ui.close_menu(); }
                if ui.button(format!("{}Pan Lock    L", tick(self.pan_lock))).clicked() { self.pan_lock = !self.pan_lock; self.set_status(if self.pan_lock { "Pan Lock on — the next photo keeps this pan offset" } else { "Pan Lock off" }.to_string()); ui.close_menu(); }
            });
            ui.separator();
            if ui.button("Previous Image").clicked() { self.step_photo(-1); ui.close_menu(); }
            if ui.button("Next Image").clicked() { self.step_photo(1); ui.close_menu(); }
            if ui.button(if self.slideshow { "Stop Slideshow" } else { "Slideshow" }).clicked() { self.slideshow = !self.slideshow; self.slideshow_last = Instant::now(); ui.close_menu(); }
            ui.separator();
            if ui.button(if self.face_ui.faces_on { "✓ Faces (on)" } else { "Faces" }).clicked() { self.face_ui.faces_on = !self.face_ui.faces_on; if self.face_ui.faces_on { self.face_ui.show_unrecognised = true; } ui.close_menu(); }
            if ui.button("People (face recognition)...").clicked() { self.mode = Mode::People; ui.close_menu(); }
            ui.separator();
            if ui.button("Add to Image Basket    Ctrl+B").clicked() { self.add_selected_to_basket(); ui.close_menu(); }
            if ui.button("Remove from Image Basket    Alt+X").clicked() { self.remove_selected_from_basket(); ui.close_menu(); }
            ui.separator();
            if ui.button("Rotate Right").clicked() { self.rotate_selected(true); ui.close_menu(); }
            if ui.button("Flip Horizontally").clicked() { self.flip_selected(true); ui.close_menu(); }
            if ui.button("Resize...").clicked() { self.open_resize(); ui.close_menu(); }
            ui.menu_button("Convert File Format", |ui| {
                if ui.button("Convert...    Ctrl+Alt+F").clicked() { self.open_convert(false); ui.close_menu(); }
                if ui.button("Last Used Settings").clicked() { let t = self.image_target_paths(); let s = self.convert.clone(); self.do_convert(t, s, None); ui.close_menu(); }
            });
            ui.separator();
            if ui.button("Copy    Ctrl+C").clicked() { let t = self.target_paths(); self.set_file_clipboard(t, false); ui.close_menu(); }
            if ui.button("Paste    Ctrl+V").clicked() { self.paste_clipboard(); ui.close_menu(); }
            if ui.button("Duplicate").clicked() { let t = self.target_paths(); self.duplicate_paths(t); ui.close_menu(); }
            if ui.button("Delete").clicked() { self.show_delete = true; ui.close_menu(); }
            if ui.button("Rename    F2").clicked() { self.open_rename(); ui.close_menu(); }
            if ui.button("Batch Rename...").clicked() { self.open_batch_rename(); ui.close_menu(); }
            ui.separator();
            if ui.button("Back to Folder View    Enter/Esc").clicked() { self.mode = Mode::Manage; ui.close_menu(); }
            if ui.button("Open Containing Folder").clicked() { self.open_containing(); ui.close_menu(); }
            if ui.button("Properties...").clicked() { self.show_props = true; ui.close_menu(); }
        });
        // No in-view button strip: as in the person's pictures the
        // photo fills the window down to the bottom status bar (which
        // carries position, format, size, dimensions, date, scale and
        // load time). Prev/Next are the ‹ › hints, arrow keys and the
        // right-click menu; Enter/Esc or double-click returns to the
        // folder view.
        if let Some(ir) = face_img_rect {
            // Face boxes over the photo (faces.rs, design 11.1):
            // confirmed / suggested / unknown styling, click a box
            // to name or confirm it in the strip below-left.
            self.face_overlay(ui, ctx, rect, ir, &photo);
        }
        if self.slideshow && self.slideshow_last.elapsed().as_secs() >= 3 {
            self.slideshow_last = Instant::now();
            self.step_photo(1);
        }
    }

    // ======================= map =======================
    fn map_items(&self) -> Vec<(usize, MapKind)> {
        let mut out: Vec<(usize, MapKind)> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        for p in &self.basket {
            if let Some(i) = self.photos.iter().position(|x| &x.path == p) {
                if seen.insert(i) { out.push((i, MapKind::Basket)); }
            }
        }
        for &i in &self.selected {
            if let Some(pos) = out.iter().position(|(j, _)| *j == i) { out[pos].1 = MapKind::Selected; }
            else if seen.insert(i) { out.push((i, MapKind::Selected)); }
        }
        for (i, _) in self.photos.iter().enumerate() {
            if seen.insert(i) { out.push((i, MapKind::Folder)); }
        }
        out
    }
    fn map_center(&self) -> (f64, f64) {
        // Fallback centre (average of GPS points) used before a fit has
        // run; the map itself fits to `map_center_ll` + `map_tile_zoom`.
        let mut la = 0.0f64; let mut lo = 0.0f64; let mut n = 0u32;
        for p in &self.photos { if let Some((a, o)) = p.gps { la += a; lo += o; n += 1; } }
        if n > 0 { (la / n as f64, lo / n as f64) } else { (43.65, -79.38) }
    }
    /// Fit centre + integer tile zoom so every GPS point in the folder
    /// is on screen (a single point opens at zoom 15, the street level
    /// openstreetmap.org shows for a searched coordinate).
    fn fit_map(&mut self, size: Vec2) {
        self.map_pan = Vec2::ZERO;
        let pts: Vec<(f64, f64)> = self.photos.iter().filter_map(|p| p.gps).collect();
        if pts.is_empty() {
            self.map_center_ll = Some((43.65, -79.38));
            self.map_tile_zoom = 12;
            return;
        }
        if pts.len() == 1 {
            self.map_center_ll = Some(pts[0]);
            self.map_tile_zoom = 15;
            return;
        }
        let mut chosen = 3i32;
        for z in (3..=18i32).rev() {
            let mut minx = f64::MAX; let mut maxx = f64::MIN;
            let mut miny = f64::MAX; let mut maxy = f64::MIN;
            for &(lat, lon) in &pts {
                let (x, y) = world_xy(lat, lon, z);
                minx = minx.min(x); maxx = maxx.max(x);
                miny = miny.min(y); maxy = maxy.max(y);
            }
            if maxx - minx <= ((size.x * 0.82).max(220.0) as f64) && maxy - miny <= ((size.y * 0.78).max(200.0) as f64) {
                chosen = z;
                break;
            }
        }
        let mut minx = f64::MAX; let mut maxx = f64::MIN;
        let mut miny = f64::MAX; let mut maxy = f64::MIN;
        for &(lat, lon) in &pts {
            let (x, y) = world_xy(lat, lon, chosen);
            minx = minx.min(x); maxx = maxx.max(x);
            miny = miny.min(y); maxy = maxy.max(y);
        }
        self.map_tile_zoom = chosen;
        self.map_center_ll = Some(latlon_from_world((minx + maxx) / 2.0, (miny + maxy) / 2.0, chosen));
    }
    fn poll_tiles(&mut self, ctx: &Context) {
        let mut got = false;
        while let Ok((key, res)) = self.tile_rx.try_recv() {
            got = true;
            self.tile_in_flight.remove(&key);
            match res {
                Ok(bytes) => {
                    if let Ok(img) = ::image::load_from_memory(&bytes) {
                        let rgba = img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        let ci = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                        let tex = ctx.load_texture(format!("osm-{}-{}-{}", key.0, key.1, key.2), ci, egui::TextureOptions::LINEAR);
                        self.map_tiles.insert(key, tex);
                        self.tile_failed.remove(&key);
                    } else {
                        self.tile_failed.insert(key);
                    }
                }
                Err(_) => { self.tile_failed.insert(key); }
            }
        }
        if got { ctx.request_repaint(); }
    }
    fn request_tile(&mut self, key: (i32, i64, i64)) {
        if self.map_tiles.contains_key(&key) || self.tile_in_flight.contains(&key) || self.tile_failed.contains(&key) { return; }
        self.tile_in_flight.insert(key);
        let tx = self.tile_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((key, fetch_osm_tile_bytes(key)));
        });
    }
    fn photo_xy(&self, idx: usize, rect: egui::Rect) -> egui::Pos2 {
        let p = &self.photos[idx];
        let (clat, clon) = self.map_center_ll.unwrap_or_else(|| self.map_center());
        // Project the photo's exact GPS with the same Web-Mercator maths
        // as the tiles, so the pin sits on the same spot as on
        // openstreetmap.org. Photos without GPS get a deterministic
        // small offset around the centre (labelled approximate in the UI).
        let (lat, lon) = match p.gps {
            Some((a, o)) => (a, o),
            None => {
                let h = p.name.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64));
                (clat + ((h % 1000) as f64 / 1000.0 - 0.5) * 0.03, clon + ((h % 97) as f64 / 97.0 - 0.5) * 0.03)
            }
        };
        let zoom = self.map_tile_zoom;
        let (wx, wy) = world_xy(lat, lon, zoom);
        let (cx, cy) = world_xy(clat, clon, zoom);
        egui::pos2(
            rect.center().x + self.map_pan.x + (wx - cx) as f32,
            rect.center().y + self.map_pan.y + (wy - cy) as f32,
        )
    }

    fn map_view(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll_tiles(&ctx);
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Map").color(TXT).size(18.0));
            ui.label(RichText::new("Drag to pan · scroll to zoom · click a pin, Enter to view").color(MUTED).size(12.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(RichText::new("-").color(TXT)).clicked() { self.map_tile_zoom = (self.map_tile_zoom - 1).clamp(3, 19); self.tile_failed.clear(); }
                ui.label(RichText::new(format!("Zoom {}", self.map_tile_zoom)).color(TXT));
                if ui.button(RichText::new("+").color(TXT)).clicked() { self.map_tile_zoom = (self.map_tile_zoom + 1).clamp(3, 19); self.tile_failed.clear(); }
                if ui.button(RichText::new("Fit").color(TXT)).clicked() { self.map_center_ll = None; self.map_pan = Vec2::ZERO; self.tile_failed.clear(); }
            });
        });
        // legend
        ui.horizontal(|ui| {
            for (c, l) in [(BLUE, "Selected"), (ORANGE, "Basket"), (Color32::from_rgb(140, 140, 140), "This folder")] {
                ui.painter().circle_filled(ui.cursor().min, 6.0, c);
                ui.add_space(14.0);
                ui.label(RichText::new(l).color(TXT).size(12.0));
                ui.add_space(10.0);
            }
            ui.label(RichText::new("Real OpenStreetMap tiles — pins with GPS sit exactly where the photo was taken; pins without GPS are approximate").color(MUTED).size(11.5));
        });
        let avail = ui.available_size();
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail.x, (avail.y - 38.0).max(200.0)), Sense::click_and_drag());
        if self.map_center_ll.is_none() {
            let size = rect.size();
            self.fit_map(size);
        }
        if resp.dragged() { self.map_pan += resp.drag_delta(); }
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if resp.hovered() && scroll.abs() > 0.01 {
            self.map_wheel_acc += scroll;
            while self.map_wheel_acc > 50.0 {
                self.map_tile_zoom = (self.map_tile_zoom + 1).clamp(3, 19);
                self.map_wheel_acc -= 50.0;
            }
            while self.map_wheel_acc < -50.0 {
                self.map_tile_zoom = (self.map_tile_zoom - 1).clamp(3, 19);
                self.map_wheel_acc += 50.0;
            }
            if scroll.abs() > 0.01 { ctx.request_repaint(); }
        }
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 6.0, Color32::from_rgb(242, 239, 233));
        // Real OpenStreetMap tiles for this zoom/centre. The tiles that
        // cover the screen are (re)computed from the centre lat/lon with
        // the slippy-map formula, fetched in the background (and cached
        // on disk), and drawn clipped to the map rect. Nothing here is
        // invented: tile (x, y, z) is exactly the tile openstreetmap.org
        // shows for that part of the world at that zoom.
        let (clat, clon) = self.map_center_ll.unwrap_or_else(|| self.map_center());
        let zoom = self.map_tile_zoom;
        let (ccx, ccy) = world_xy(clat, clon, zoom);
        let left_world = ccx - (rect.width() / 2.0) as f64 - self.map_pan.x as f64;
        let top_world = ccy - (rect.height() / 2.0) as f64 - self.map_pan.y as f64;
        let max_tile = (1i64 << zoom.max(0).min(30)) - 1;
        let tx0 = ((left_world / TILE_PX).floor() as i64).clamp(0, max_tile);
        let ty0 = ((top_world / TILE_PX).floor() as i64).clamp(0, max_tile);
        let tx1 = (((left_world + rect.width() as f64) / TILE_PX).floor() as i64).clamp(0, max_tile);
        let ty1 = (((top_world + rect.height() as f64) / TILE_PX).floor() as i64).clamp(0, max_tile);
        let mut needed: HashSet<(i32, i64, i64)> = HashSet::new();
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                needed.insert((zoom, tx, ty));
            }
        }
        self.map_needed_tiles = needed.clone();
        for key in needed.iter().copied().collect::<Vec<_>>() {
            self.request_tile(key);
        }
        let clipped = painter.with_clip_rect(rect);
        let mut loaded_needed = 0usize;
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let key = (zoom, tx, ty);
                if let Some(tex) = self.map_tiles.get(&key) {
                    loaded_needed += 1;
                    let tile_min = egui::pos2(
                        rect.center().x + self.map_pan.x + (tx as f64 * TILE_PX - ccx) as f32,
                        rect.center().y + self.map_pan.y + (ty as f64 * TILE_PX - ccy) as f32,
                    );
                    let tile_rect = egui::Rect::from_min_size(tile_min, Vec2::new(TILE_PX as f32, TILE_PX as f32));
                    clipped.add(egui::Shape::image(
                        tex.id(),
                        tile_rect,
                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    ));
                }
            }
        }
        let failed_needed = needed.iter().filter(|k| self.tile_failed.contains(*k)).count();
        if loaded_needed == 0 && failed_needed > 0 {
            painter.text(rect.center(), Align2::CENTER_CENTER,
                "Map tiles could not be loaded - check the internet connection.\nGPS pins below still show each photo's exact location.",
                FontId::proportional(14.0), Color32::from_rgb(90, 85, 70));
        } else if loaded_needed < needed.len() && failed_needed == 0 {
            painter.text(egui::pos2(rect.center().x, rect.top() + 18.0), Align2::CENTER_CENTER,
                "Loading OpenStreetMap tiles...", FontId::proportional(12.0), Color32::from_rgb(90, 85, 70));
        }
        // Zoom only — deliberately no centre coordinates on screen:
        // a screenshot of the map must never give away where the
        // photos were taken. (The pins still sit at their GPS.)
        let centre_txt = format!("Zoom {}", zoom);
        let centre_pos = egui::pos2(rect.left() + 8.0, rect.top() + 8.0);
        painter.rect_filled(egui::Rect::from_min_size(centre_pos, Vec2::new(64.0, 20.0)), 3.0, Color32::from_rgba_unmultiplied(255, 255, 255, 210));
        painter.text(centre_pos + Vec2::new(6.0, 10.0), Align2::LEFT_CENTER, centre_txt, FontId::proportional(11.0), Color32::from_rgb(50, 50, 45));
        // OSM attribution (required when using tile.openstreetmap.org)
        let attr = "\u{00a9} OpenStreetMap contributors";
        let attr_pos = egui::pos2(rect.right() - 192.0, rect.bottom() - 22.0);
        painter.rect_filled(egui::Rect::from_min_size(attr_pos, Vec2::new(186.0, 18.0)), 3.0, Color32::from_rgba_unmultiplied(255, 255, 255, 205));
        painter.text(attr_pos + Vec2::new(6.0, 9.0), Align2::LEFT_CENTER, attr, FontId::proportional(10.0), Color32::from_rgb(90, 90, 80));

        let items = self.map_items();
        let mut clicked_idx: Option<usize> = None;
        let mut hover_idx: Option<usize> = None;
        if let Some(mpos) = resp.hover_pos() {
            let mut best = f32::MAX;
            for (idx, _k) in &items {
                let p = self.photo_xy(*idx, rect);
                if rect.contains(p) {
                    let d = (p - mpos).length();
                    if d < 22.0 && d < best { best = d; hover_idx = Some(*idx); }
                }
            }
        }
        // draw pins sorted: folder first, basket, selected on top
        let mut ordered = items.clone();
        ordered.sort_by_key(|(_, k)| match k { MapKind::Folder => 0, MapKind::Basket => 1, MapKind::Selected => 2 });
        for (n, (idx_ref, kind)) in ordered.iter().enumerate() {
            let idx = *idx_ref;
            let p = self.photo_xysmoothed_fix(idx, rect);
            if !rect.contains(p) { continue; }
            let (col, r) = match kind {
                MapKind::Selected => (BLUE, 15.0),
                MapKind::Basket => (ORANGE, 13.0),
                MapKind::Folder => (Color32::from_rgb(140, 140, 140), 10.0),
            };
            let is_hover = hover_idx == Some(idx);
            let rr = if is_hover { r + 3.0 } else { r };
            painter.circle_filled(p + Vec2::new(0.0, 3.0), rr, Color32::from_rgba_unmultiplied(0, 0, 0, 60));
            painter.circle_filled(p, rr, col);
            painter.circle_stroke(p, rr, Stroke::new(2.0_f32, Color32::WHITE));
            painter.text(p, Align2::CENTER_CENTER, format!("{}", n + 1), FontId::proportional(11.0), Color32::WHITE);
            if is_hover {
                let name = &self.photos[idx].name;
                // No coordinates in the tooltip either — just whether
                // the pin is exact or approximate.
                let gps_txt = match self.photos[idx].gps {
                    Some(_) => "\n(GPS in photo)".to_string(),
                    None => "\n(no GPS in photo - approximate pin)".to_string(),
                };
                let txt = format!("{}{}", name, gps_txt);
                // White backing so the label stays readable over real tiles.
                let galley = painter.layout_no_wrap(txt, FontId::proportional(12.0), Color32::from_rgb(40, 40, 40));
                let sz = galley.size();
                let bg = egui::Rect::from_center_size(p + Vec2::new(0.0, -rr - sz.y / 2.0 - 8.0), Vec2::new(sz.x + 16.0, sz.y + 10.0));
                painter.rect_filled(bg, 4.0, Color32::from_rgba_unmultiplied(255, 255, 255, 238));
                painter.rect_stroke(bg, 4.0, Stroke::new(1.0_f32, Color32::from_rgb(160, 160, 160)));
                painter.galley(bg.min + Vec2::new(8.0, 5.0), galley, Color32::from_rgb(40, 40, 40));
            }
        }
        if resp.clicked() {
            if let Some(i) = hover_idx { clicked_idx = Some(i); }
        }
        ui.painter().line_segment([egui::pos2(rect.left(), rect.bottom()), egui::pos2(rect.right(), rect.bottom())], Stroke::new(1.0_f32, LINE));
        if let Some(i) = clicked_idx {
            self.selected_folders.clear();
            self.selected = vec![i]; self.focused = Some(i); self.last_clicked = Some(i);
            self.set_status(format!("Showing {} — double-click a pin or press Enter to view", self.photos[i].name));
            // single click selects; keep on map. Double-click opens view handled below via time check not needed:
        }
        if resp.double_clicked() {
            if let Some(i) = hover_idx { self.open_in_view(i); }
        }
        // side list under map summary
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} photos plotted · {} selected · {} in basket · OpenStreetMap zoom {} · {} tiles loaded", items.len(), self.selected.len(), self.basket.len(), self.map_tile_zoom, self.map_tiles.len())).color(MUTED).size(12.0));
            if ui.button(RichText::new("Open selected in View").color(TXT).size(12.0)).clicked() {
                if let Some(i) = self.current_photo() { self.open_in_view(i); }
            }
            if ui.button(RichText::new("Add basket to timeline").color(TXT).size(12.0)).clicked() { self.mode = Mode::Timeline; }
        });
    }
    fn photo_xy_fix(&self, idx: usize, rect: egui::Rect) -> egui::Pos2 { self.photo_xy(idx, rect) }
    fn photo_xysmoothed_fix(&self, idx: usize, rect: egui::Rect) -> egui::Pos2 { self.photo_xy(idx, rect) }

    // ======================= timeline =======================
    fn timeline_items(&self) -> Vec<usize> {
        let mut idxs: Vec<usize> = Vec::new();
        let mut seen = HashSet::new();
        for &i in &self.selected { if seen.insert(i) { idxs.push(i); } }
        for p in &self.basket { if let Some(i) = self.photos.iter().position(|x| &x.path == p) { if seen.insert(i) { idxs.push(i); } } }
        if idxs.len() < 3 { idxs = (0..self.photos.len()).collect(); }
        idxs.sort_by_key(|i| self.photos[*i].taken);
        idxs
    }
    fn timeline_view(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Time progression").color(TXT).size(18.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(RichText::new(if self.tl_play { "Pause" } else { "Play" }).color(TXT)).clicked() {
                    self.tl_play = !self.tl_play; self.tl_last = Instant::now();
                }
            });
        });
        let items = self.timeline_items();
        if items.is_empty() {
            ui.centered_and_justified(|ui| ui.label(RichText::new("No photos in this folder yet.").color(MUTED).size(15.0)));
            return;
        }
        if self.tl_index >= items.len() { self.tl_index = items.len() - 1; }
        // step controls (the line itself is draggable)
        ui.horizontal(|ui| {
            if ui.button(RichText::new("‹ Prev").color(TXT).size(12.0)).clicked() { self.tl_index = self.tl_index.saturating_sub(1); }
            ui.label(RichText::new(format!("{} / {}", self.tl_index + 1, items.len())).color(TXT).size(12.5));
            if ui.button(RichText::new("Next ›").color(TXT).size(12.0)).clicked() { self.tl_index = (self.tl_index + 1).min(items.len() - 1); }
            ui.label(RichText::new("— drag on the timeline below, click a thumbnail to select, double-click to view").color(MUTED).size(11.5));
        });
        let avail = ui.available_size();
        let area_h = (avail.y - 70.0).max(220.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail.x, area_h), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 6.0, Color32::from_rgb(40, 40, 40));
        // year ticks along bottom axis
        let mid_y = rect.center().y;
        let left = rect.left() + 66.0; let right = rect.right() - 66.0;
        painter.line_segment([egui::pos2(left, mid_y), egui::pos2(right, mid_y)], Stroke::new(3.0_f32, BLUE));
        // date tick labels (first/middle/last)
        for (tt, lbl) in [(0.0f32, fmt_date_day(self.photos[items[0]].taken)), (0.5, fmt_date_day(self.photos[items[items.len() / 2]].taken)), (1.0, fmt_date_day(self.photos[items[items.len() - 1]].taken))] {
            let x = left + tt * (right - left);
            painter.line_segment([egui::pos2(x, mid_y - 7.0), egui::pos2(x, mid_y + 7.0)], Stroke::new(2.0_f32, Color32::WHITE));
            painter.text(egui::pos2(x, rect.bottom() - 14.0), Align2::CENTER_CENTER, lbl, FontId::proportional(11.0), MUTED);
        }
        // playhead
        let frac = if items.len() > 1 { self.tl_index as f32 / (items.len() - 1) as f32 } else { 0.0 };
        let px = left + frac * (right - left);
        painter.line_segment([egui::pos2(px, rect.top() + 18.0), egui::pos2(px, rect.bottom() - 30.0)], Stroke::new(2.0_f32, ORANGE));
        let shown = items.iter().enumerate().collect::<Vec<_>>();
        // choose at most 14 evenly spaced thumbs if many
        let step = if shown.len() > 14 { (shown.len() as f32 / 14.0).ceil() as usize } else { 1 };
        let mut clicked: Option<usize> = None;
        for &(n, idx_ref) in shown.iter() {
            let idx = *idx_ref;
            if n % step != 0 && idx != items[self.tl_index] { continue; }
            let f = if items.len() > 1 { n as f32 / (items.len() - 1) as f32 } else { 0.0 };
            let x = left + f * (right - left);
            let above = n % 2 == 0;
            let ty = if above { mid_y - 118.0 } else { mid_y + 18.0 };
            let thumb_rect = egui::Rect::from_min_size(egui::pos2(x - 52.0, ty), Vec2::new(104.0, 68.0));
            let is_cur = idx == items[self.tl_index];
            let tl_bg = if is_cur { Color32::from_rgb(74, 74, 74) } else { CELL_BG };
            painter.rect_filled(thumb_rect, 4.0, tl_bg);
            if is_cur { painter.rect_stroke(thumb_rect.shrink(1.0), 4.0, Stroke::new(2.0_f32, ORANGE)); }
            if let Some(h) = self.thumbnails.texture(&self.photos[idx].path).cloned() {
                paint_fitted_thumbnail(ui, &h, thumb_rect.shrink(3.0), tl_bg);
            } else {
                painter.text(thumb_rect.center(), Align2::CENTER_CENTER, self.photos[idx].type_label(), FontId::proportional(12.0), MUTED);
            }
            // connector
            let cy = if above { thumb_rect.bottom() } else { thumb_rect.top() };
            painter.line_segment([egui::pos2(x, cy), egui::pos2(x, mid_y)], Stroke::new(1.5_f32, MUTED));
            painter.circle_filled(egui::pos2(x, mid_y), if is_cur { 9.0 } else { 6.0 }, if is_cur { ORANGE } else { BLUE });
            painter.circle_stroke(egui::pos2(x, mid_y), if is_cur { 9.0 } else { 6.0 }, Stroke::new(1.5_f32, Color32::WHITE));
            // date + name
            let ty2 = if above { ty - 24.0 } else { thumb_rect.bottom() + 22.0 };
            painter.text(egui::pos2(x, ty2), Align2::CENTER_CENTER, fmt_date_day(self.photos[idx].taken), FontId::proportional(11.0), if is_cur { Color32::WHITE } else { TXT });
            if let Some(mpos) = resp.hover_pos() {
                if thumb_rect.contains(mpos) || (egui::pos2(x, mid_y) - mpos).length() < 16.0 {
                    painter.text(egui::pos2(x, ty2 + 15.0), Align2::CENTER_CENTER, shorten(&self.photos[idx].name, 24), FontId::proportional(11.0), MUTED);
                }
            }
            let _ = is_cur;
            // click detection deferred
            if resp.clicked() {
                if let Some(mpos) = resp.hover_pos() {
                    if thumb_rect.contains(mpos) || (egui::pos2(x, mid_y) - mpos).length() < 18.0 {
                        clicked = Some(idx);
                        self.tl_index = n;
                    }
                }
            }
        }
        if resp.clicked() || resp.double_clicked() {
            if let Some(i) = clicked {
                self.selected_folders.clear();
                self.selected = vec![i]; self.focused = Some(i); self.last_clicked = Some(i);
                if resp.double_clicked() { self.open_in_view(i); }
            }
        }
        if resp.dragged() {
            if let Some(mpos) = resp.interact_pointer_pos() {
                let f = ((mpos.x - left) / (right - left).max(1.0)).clamp(0.0, 1.0);
                self.tl_index = (f * (items.len() - 1) as f32).round() as usize;
            }
        }
        // current photo details strip
        let cur = items[self.tl_index];
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} — {}", self.photos[cur].name, fmt_date(self.photos[cur].taken))).color(TXT).size(12.5));
            if ui.button(RichText::new("Open in View").color(TXT).size(12.0)).clicked() { self.open_in_view(cur); }
            if ui.button(RichText::new("‹ Prev").color(TXT).size(12.0)).clicked() { self.tl_index = self.tl_index.saturating_sub(1); }
            if ui.button(RichText::new("Next ›").color(TXT).size(12.0)).clicked() { self.tl_index = (self.tl_index + 1).min(items.len() - 1); }
            if ui.button(RichText::new("Show on Map").color(TXT).size(12.0)).clicked() { self.mode = Mode::Map; }
        });
        if self.tl_play && self.tl_last.elapsed().as_secs() >= 2 {
            self.tl_last = Instant::now();
            self.tl_index = if self.tl_index + 1 >= items.len() { 0 } else { self.tl_index + 1 };
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    // ======================= dialogs =======================
    /// Clamp a conflict-preview pan for the given zoom, so a
    /// zoomed picture can be dragged to either edge but never
    /// off into the grey background.
    fn conflict_pan_clamped(space: egui::Rect, natural: Vec2, zoom: f32, pan: Vec2) -> Vec2 {
        let fitted = fitted_rect(space, natural);
        clamp_pan(pan, space.size(), fitted.size() * zoom.max(0.05))
    }
    /// Paint one Confirm File Replace preview: the grey-filled
    /// pane of picture-64 with the picture fitted (or zoomed
    /// and panned) inside it, or a plain label when there is
    /// no picture to show (No Images, a folder, a non-image).
    fn paint_conflict_preview(
        painter: &egui::Painter,
        rect: egui::Rect,
        handle: Option<&TextureHandle>,
        mode: ConflictPreviewMode,
        zoom: f32,
        pan: Vec2,
        placeholder: &str,
    ) {
        painter.rect_filled(rect, 0.0, Color32::from_rgb(163, 163, 163));
        match (mode, handle) {
            (ConflictPreviewMode::NoImages, _) | (_, None) => {
                if mode != ConflictPreviewMode::NoImages || !placeholder.is_empty() {
                    // No Images leaves the pane empty; anything
                    // else without a picture (folder, document…)
                    // is named in the middle of its pane.
                    if mode != ConflictPreviewMode::NoImages {
                        painter.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            placeholder,
                            FontId::proportional(13.0),
                            Color32::from_rgb(60, 60, 60),
                        );
                    }
                }
            }
            (_, Some(handle)) => {
                let fitted = fitted_rect(rect, handle.size_vec2());
                let size = fitted.size() * zoom.max(0.05);
                let pan = Self::conflict_pan_clamped(rect, handle.size_vec2(), zoom, pan);
                let disp = egui::Rect::from_center_size(rect.center() + pan, size);
                let clipped = painter.with_clip_rect(rect);
                clipped.add(egui::Shape::image(
                    handle.id(),
                    disp,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                ));
            }
        }
    }
    /// Draw one of the middle column's magnifier buttons
    /// (picture-64): kind 0 = zoom out (−), 1 = zoom in (+),
    /// 2 = the slashed magnifier (back to fitting the pane).
    fn paint_conflict_magnifier(painter: &egui::Painter, rect: egui::Rect, kind: u8) {
        let c = rect.center() + Vec2::new(-2.0, -2.0);
        let ink = Color32::from_rgb(40, 40, 40);
        let stroke = Stroke::new(2.0_f32, ink);
        painter.circle_stroke(c, 7.5, stroke);
        painter.line_segment([c + Vec2::new(5.0, 5.0), c + Vec2::new(11.0, 11.0)], Stroke::new(2.4_f32, ink));
        match kind {
            0 => {
                painter.line_segment([c + Vec2::new(-3.5, 0.0), c + Vec2::new(3.5, 0.0)], stroke);
            }
            1 => {
                painter.line_segment([c + Vec2::new(-3.5, 0.0), c + Vec2::new(3.5, 0.0)], stroke);
                painter.line_segment([c + Vec2::new(0.0, -3.5), c + Vec2::new(0.0, 3.5)], stroke);
            }
            _ => {
                painter.line_segment([c + Vec2::new(-5.0, 5.0), c + Vec2::new(5.0, -5.0)], stroke);
            }
        }
    }
    /// The pieces of the middle column's wrench icon: a thick
    /// open-ended jaw (annulus-sector quads, since egui only
    /// fills convex polygons) plus a broad handle polygon.
    /// Three things keep it from reading as a magnifying glass
    /// (the old stroked ring, and a 90°-mouth thin-ring redraw,
    /// both did — a round ring on a SE handle along its own axis
    /// IS a magnifier silhouette):
    /// - the jaw ring is thick (outer 7.2, hole 3.0) with a
    ///   small centre hole, not a thin-outline ring;
    /// - the mouth opens upward (centred at -100°), NOT along
    ///   the handle axis, so the head is asymmetric about the
    ///   handle like a real spanner and its two jaw tips sit
    ///   at the top of the head;
    /// - the handle is a broad flat bar (6.6px wide at the
    ///   head), not a magnifier's thin rod.
    fn wrench_icon_pieces(rect: egui::Rect) -> (Vec<Vec<Pos2>>, Vec<Pos2>) {
        let c = rect.center();
        // Shaft axis (NW head -> SE tail) and its perpendicular.
        let u = Vec2::new(1.0, 1.0).normalized();
        let v = Vec2::new(1.0, -1.0).normalized();
        let head = c - u * 5.5;
        let (r_out, r_in) = (7.2_f32, 3.0_f32);
        // Mouth centred upward (-100°), 56° wide, between two
        // jaw tips at the top of the head.
        let open_angle = (-100.0_f32).to_radians();
        let half_open = 28.0_f32.to_radians();
        let start = open_angle + half_open;
        let sweep = std::f32::consts::TAU - 2.0 * half_open;
        let steps = 20usize;
        let mut jaw: Vec<Vec<Pos2>> = Vec::new();
        for i in 0..steps {
            let a0 = start + sweep * (i as f32 / steps as f32);
            let a1 = start + sweep * ((i + 1) as f32 / steps as f32);
            let pt = |a: f32, r: f32| head + Vec2::new(a.cos() * r, a.sin() * r);
            jaw.push(vec![pt(a0, r_out), pt(a1, r_out), pt(a1, r_in), pt(a0, r_in)]);
        }
        // Handle: from inside the jaw ring (joining it without
        // filling the centre hole), tapering slightly to a
        // softly pointed tail.
        let near = head + u * 3.5;
        let tail = c + u * 10.0;
        let shaft = vec![
            near + v * 3.3,
            tail + v * 2.5,
            tail + u * 1.6,
            tail - v * 2.5,
            near - v * 3.3,
        ];
        (jaw, shaft)
    }
    /// Draw the middle column's blue wrench (picture-64/65),
    /// opening the No Images / Thumbnails / Full Images menu.
    fn paint_conflict_wrench(painter: &egui::Painter, rect: egui::Rect) {
        let blue = Color32::from_rgb(64, 128, 190);
        let (jaw, shaft) = Self::wrench_icon_pieces(rect);
        for quad in &jaw {
            painter.add(egui::Shape::convex_polygon(quad.clone(), blue, Stroke::NONE));
        }
        painter.add(egui::Shape::convex_polygon(shaft, blue, Stroke::NONE));
    }
    /// The Confirm File Replace dialog (the person's picture-64,
    /// with the wrench menu of picture-65) for a paste, copy or
    /// move whose plain destination name is already taken.
    /// Left is the file that would be replaced (“Replace
    /// file:”), right the incoming one (“With file:”); the
    /// orange arrow points from the incoming file to the one
    /// it would replace. The dialog shows once for each clash,
    /// as the copy/move progress reaches it: answering resumes
    /// the same job, which pauses again at the next clash.
    /// “Apply to all” makes Replace/Skip cover every remaining
    /// clash of that transfer without showing it again. Esc
    /// (in handle_keys) and the title-bar ✕ are Cancel.
    fn paste_conflict_window(&mut self, ctx: &Context) {
        let Some(pending) = self.paste_conflict.clone() else { return };
        let Some((_idx, src, dst)) = pending.current() else { return };
        let Some((dst_info, src_info)) = pending.current_infos() else { return };
        let mut apply_all = pending.apply_all;
        let mut preview_mode = pending.preview_mode;
        let mut scroll_unison = pending.scroll_unison;
        let mut options_open = pending.options_open;
        let mut zoom = pending.zoom;
        let mut pan_dest = pending.pan_dest;
        let mut pan_src = pending.pan_src;
        let mut rename_text = pending.rename_text.clone();
        let mut replace_focused = pending.replace_focused;
        let mut act_replace = false;
        let mut act_skip = false;
        let mut act_cancel = false;
        let mut act_rename = false;
        let mut act_help = false;
        // Preview pictures: thumbnails by default (the menu's
        // selected item in picture-65), full pictures on
        // request, nothing in No Images. A destination picture
        // that is not already a thumbnail in this folder falls
        // back to loading the picture itself.
        let (dst_handle, src_handle) = match preview_mode {
            ConflictPreviewMode::NoImages => (None, None),
            ConflictPreviewMode::Thumbnails => (
                self.thumbnails.texture(&dst).cloned().or_else(|| self.view_texture(ctx, &dst)),
                self.thumbnails.texture(&src).cloned().or_else(|| self.view_texture(ctx, &src)),
            ),
            ConflictPreviewMode::FullImages => (
                self.view_texture(ctx, &dst),
                self.view_texture(ctx, &src),
            ),
        };
        let dst_placeholder = if dst_info.is_dir { "Folder".to_string() }
            else if dst_info.format.is_empty() { shorten(&dst_info.name, 24) }
            else { dst_info.format.to_uppercase() };
        let src_placeholder = if src_info.is_dir { "Folder".to_string() }
            else if src_info.format.is_empty() { shorten(&src_info.name, 24) }
            else { src_info.format.to_uppercase() };
        // The differing property lines are highlighted in the
        // panes (the red bytes/date bar and the cyan dimensions
        // bar in the person's pictures); identical lines stay
        // plain. A folder's "Folder" line is never highlighted.
        let line1_differs = !dst_info.is_dir && !src_info.is_dir
            && (dst_info.bytes != src_info.bytes || dst_info.modified != src_info.modified);
        let line2_differs = dst_info.width != src_info.width || dst_info.height != src_info.height
            || dst_info.format != src_info.format;
        // A pane only gets the fixed-height grey preview when
        // there is a picture to show (or the No Images choice
        // asks for the empty grey pane); a non-image file or a
        // folder has no preview area at all, as in the person's
        // ResizeError.stg picture.
        let show_dst_preview = dst_handle.is_some() || preview_mode == ConflictPreviewMode::NoImages;
        let show_src_preview = src_handle.is_some() || preview_mode == ConflictPreviewMode::NoImages;
        // The zoom/wrench column belongs to picture previews: a
        // clash with no picture on either side (the
        // ResizeError.stg picture) shows only the orange arrow
        // between the panes, no magnifier buttons.
        let show_zoom_column = dst_handle.is_some() || src_handle.is_some()
            || preview_mode == ConflictPreviewMode::NoImages;
        let ink = Color32::from_rgb(24, 24, 24);
        // Wide enough for the full middle sentence ("Source file
        // is larger. Destination file is newer. …") on one line,
        // as pictured.
        let pane_w = 288.0_f32;
        let preview_h = 232.0_f32;
        let frame = egui::Frame::window(&ctx.style())
            .fill(Color32::from_rgb(240, 240, 240))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120)))
            .inner_margin(egui::Margin::same(0.0));
        egui::Window::new("Confirm File Replace")
            .frame(frame)
            .title_bar(false).collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                *ui.visuals_mut() = egui::Visuals::light();
                // Title bar: blue, with the ✕ at the right.
                egui::Frame::none().fill(Color32::from_rgb(0, 115, 207))
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0)).show(ui, |ui| {
                    ui.set_width(pane_w * 2.0 + 64.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Confirm File Replace").color(Color32::WHITE).size(14.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let close_btn = egui::Button::new("")
                                .fill(Color32::from_rgb(0, 115, 207))
                                .stroke(Stroke::NONE)
                                .min_size(Vec2::new(30.0, 24.0));
                            let resp = ui.add(close_btn);
                            // The ✕ drawn by hand (the font has
                            // no ✕ glyph, as with the ✓ below).
                            let r = resp.rect.shrink(8.0);
                            let x_stroke = Stroke::new(1.6_f32, Color32::WHITE);
                            ui.painter().line_segment([r.left_top(), r.right_bottom()], x_stroke);
                            ui.painter().line_segment([r.right_top(), r.left_bottom()], x_stroke);
                            if resp.clicked() { act_cancel = true; }
                        });
                    });
                });
                egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                    .inner_margin(egui::Margin::same(14.0)).show(ui, |ui| {
                    ui.set_width(pane_w * 2.0 + 56.0);
                    // The two panes, with the zoom/wrench column
                    // and the orange arrow between them.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        // Left: the file that would be replaced.
                        ui.vertical(|ui| {
                            ui.set_width(pane_w);
                            ui.label(RichText::new("Replace file:").color(ink).size(13.0));
                            egui::Frame::none().fill(Color32::WHITE)
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(110, 110, 110)))
                                .inner_margin(egui::Margin::same(4.0)).show(ui, |ui| {
                                ui.set_width(pane_w - 8.0);
                                let (r, _) = ui.allocate_exact_size(Vec2::new(pane_w - 8.0, 16.0), egui::Sense::hover());
                                ui.painter().text(r.center(), Align2::CENTER_CENTER, shorten_path_middle(&dst_info.folder, 52), FontId::proportional(10.5), ink);
                                if show_dst_preview {
                                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(pane_w - 8.0, preview_h), egui::Sense::drag());
                                    let natural = dst_handle.as_ref().map(|h| h.size_vec2()).unwrap_or(Vec2::new(1.0, 1.0));
                                    pan_dest = Self::conflict_pan_clamped(rect, natural, zoom, pan_dest);
                                    Self::paint_conflict_preview(ui.painter(), rect, dst_handle.as_ref(), preview_mode, zoom, pan_dest, &dst_placeholder);
                                    if resp.dragged() {
                                        let delta = resp.drag_delta();
                                        if scroll_unison { pan_dest += delta; pan_src += delta; } else { pan_dest += delta; }
                                    }
                                } else {
                                    ui.add_space(24.0);
                                }
                                ui.add_space(2.0);
                                egui::Frame::none().fill(Color32::WHITE)
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(150, 150, 150)))
                                    .inner_margin(egui::Margin::same(4.0)).show(ui, |ui| {
                                    ui.set_width(pane_w - 16.0);
                                    for (i, line) in [dst_info.line1(), dst_info.line2(), dst_info.name.clone()].into_iter().enumerate() {
                                        if line.is_empty() { continue; }
                                        let (r, _) = ui.allocate_exact_size(Vec2::new(pane_w - 16.0, 16.0), egui::Sense::hover());
                                        let bar = match i {
                                            0 if line1_differs => Some(Color32::from_rgb(255, 0, 0)),
                                            1 if line2_differs => Some(Color32::from_rgb(0, 255, 255)),
                                            _ => None,
                                        };
                                        if let Some(bar) = bar { ui.painter().rect_filled(r, 0.0, bar); }
                                        ui.painter().text(r.center(), Align2::CENTER_CENTER, line, FontId::proportional(12.0), ink);
                                    }
                                });
                            });
                        });
                        // Middle: zoom out / in / fit, the wrench,
                        // then the orange arrow.
                        ui.vertical(|ui| {
                            ui.set_width(40.0);
                            ui.add_space(40.0);
                            ui.spacing_mut().item_spacing.y = 8.0;
                            if show_zoom_column {
                            let mut wrench_rect: Option<egui::Rect> = None;
                            for kind in [0u8, 1, 2] {
                                let btn = egui::Button::new("").min_size(Vec2::new(34.0, 34.0)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(130, 130, 130)));
                                let resp = ui.add(btn);
                                let resp = resp.on_hover_text(match kind { 0 => "Zoom previews out", 1 => "Zoom previews in", _ => "Fit previews to their panes" });
                                Self::paint_conflict_magnifier(ui.painter(), resp.rect, kind);
                                if resp.clicked() {
                                    match kind {
                                        // Zoom out may go below the fit size
                                        // (the person's GIF shows the
                                        // previews smaller than their
                                        // panes); zoom in may exceed the
                                        // pane, where dragging pans.
                                        0 => { zoom = (zoom / 1.25).max(0.05); }
                                        1 => { zoom = (zoom * 1.25).min(8.0); }
                                        // The slashed magnifier resets
                                        // the previews to fit the window.
                                        _ => { zoom = 1.0; pan_dest = Vec2::ZERO; pan_src = Vec2::ZERO; }
                                    }
                                }
                            }
                            {
                                let btn = egui::Button::new("").min_size(Vec2::new(34.0, 34.0)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(130, 130, 130)));
                                let resp = ui.add(btn);
                                let resp = resp.on_hover_text("View options (wrench)");
                                Self::paint_conflict_wrench(ui.painter(), resp.rect);
                                wrench_rect = Some(resp.rect);
                                if resp.clicked() { options_open = !options_open; }
                            }
                            // The wrench menu (picture-65).
                            if options_open {
                                if let Some(wr) = wrench_rect {
                                    let menu_pos = egui::pos2(wr.right() + 6.0, wr.top() - 4.0);
                                    let area_resp = egui::Area::new(egui::Id::new("conflict_view_options"))
                                        .fixed_pos(menu_pos)
                                        .order(egui::Order::Foreground)
                                        .show(ctx, |ui| {
                                            egui::Frame::none().fill(Color32::WHITE)
                                                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120)))
                                                .inner_margin(egui::Margin::same(4.0))
                                                .show(ui, |ui| {
                                                    ui.set_width(168.0);
                                                    let item = |ui: &mut egui::Ui, selected: bool, label: &str| {
                                                        let text = if selected { format!("• {}", label) } else { format!("  {}", label) };
                                                        ui.selectable_label(false, RichText::new(text).color(ink).size(12.5))
                                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    };
                                                    if item(ui, preview_mode == ConflictPreviewMode::NoImages, "No Images").clicked() {
                                                        preview_mode = ConflictPreviewMode::NoImages; options_open = false;
                                                    }
                                                    if item(ui, preview_mode == ConflictPreviewMode::Thumbnails, "Show Thumbnails").clicked() {
                                                        preview_mode = ConflictPreviewMode::Thumbnails; options_open = false;
                                                    }
                                                    if item(ui, preview_mode == ConflictPreviewMode::FullImages, "Show Full Images").clicked() {
                                                        preview_mode = ConflictPreviewMode::FullImages; options_open = false;
                                                    }
                                                    ui.separator();
                                                    // Scroll in Unison, with its ✓ drawn by
                                                    // hand (the font has no ✓ glyph — it
                                                    // showed as an empty box, the opposite
                                                    // of the tick picture-65 shows).
                                                    let (row, row_resp) = ui.allocate_exact_size(Vec2::new(162.0, 18.0), egui::Sense::click());
                                                    if row_resp.hovered() {
                                                        ui.painter().rect_filled(row, 0.0, Color32::from_rgb(230, 240, 250));
                                                    }
                                                    if scroll_unison {
                                                        let c = egui::pos2(row.left() + 8.0, row.center().y);
                                                        let tick = Stroke::new(1.8_f32, ink);
                                                        ui.painter().line_segment([c + Vec2::new(-4.0, 0.0), c + Vec2::new(-1.0, 3.5)], tick);
                                                        ui.painter().line_segment([c + Vec2::new(-1.0, 3.5), c + Vec2::new(5.0, -4.5)], tick);
                                                    }
                                                    ui.painter().text(
                                                        egui::pos2(row.left() + 20.0, row.center().y),
                                                        Align2::LEFT_CENTER,
                                                        "Scroll in Unison",
                                                        FontId::proportional(12.5),
                                                        ink,
                                                    );
                                                    if row_resp.clicked() {
                                                        scroll_unison = !scroll_unison; options_open = false;
                                                    }
                                                });
                                        });
                                    // Clicking away from the menu and
                                    // the wrench closes it again.
                                    let click = ctx.input(|i| i.pointer.any_click());
                                    if click && !area_resp.response.hovered() {
                                        let over_wrench = wrench_rect.map(|r| ctx.input(|i| i.pointer.hover_pos().map(|p| r.contains(p)).unwrap_or(false))).unwrap_or(false);
                                        if !over_wrench { options_open = false; }
                                    }
                                }
                            }
                            } // end show_zoom_column
                            ui.add_space(14.0);
                            // Orange arrow, incoming → replaced.
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(44.0, 34.0), egui::Sense::hover());
                            let cy = rect.center().y;
                            let tip = egui::pos2(rect.left() + 3.0, cy);
                            let shaft_top = cy - 7.0;
                            let shaft_bot = cy + 7.0;
                            let head_x = rect.left() + 19.0;
                            let points = vec![
                                tip,
                                egui::pos2(head_x, shaft_top - 7.0),
                                egui::pos2(head_x, shaft_top),
                                egui::pos2(rect.right() - 2.0, shaft_top),
                                egui::pos2(rect.right() - 2.0, shaft_bot),
                                egui::pos2(head_x, shaft_bot),
                                egui::pos2(head_x, shaft_bot + 7.0),
                            ];
                            ui.painter().add(egui::Shape::convex_polygon(
                                points,
                                Color32::from_rgb(242, 140, 0),
                                Stroke::new(1.0_f32, Color32::from_rgb(90, 50, 0)),
                            ));
                        });
                        // Right: the incoming file.
                        ui.vertical(|ui| {
                            ui.set_width(pane_w);
                            ui.label(RichText::new("With file:").color(ink).size(13.0));
                            egui::Frame::none().fill(Color32::WHITE)
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(110, 110, 110)))
                                .inner_margin(egui::Margin::same(4.0)).show(ui, |ui| {
                                ui.set_width(pane_w - 8.0);
                                let (r, _) = ui.allocate_exact_size(Vec2::new(pane_w - 8.0, 16.0), egui::Sense::hover());
                                ui.painter().text(r.center(), Align2::CENTER_CENTER, shorten_path_middle(&src_info.folder, 52), FontId::proportional(10.5), ink);
                                if show_src_preview {
                                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(pane_w - 8.0, preview_h), egui::Sense::drag());
                                    let natural = src_handle.as_ref().map(|h| h.size_vec2()).unwrap_or(Vec2::new(1.0, 1.0));
                                    pan_src = Self::conflict_pan_clamped(rect, natural, zoom, pan_src);
                                    Self::paint_conflict_preview(ui.painter(), rect, src_handle.as_ref(), preview_mode, zoom, pan_src, &src_placeholder);
                                    if resp.dragged() {
                                        let delta = resp.drag_delta();
                                        if scroll_unison { pan_src += delta; pan_dest += delta; } else { pan_src += delta; }
                                    }
                                } else {
                                    ui.add_space(24.0);
                                }
                                ui.add_space(2.0);
                                egui::Frame::none().fill(Color32::WHITE)
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(150, 150, 150)))
                                    .inner_margin(egui::Margin::same(4.0)).show(ui, |ui| {
                                    ui.set_width(pane_w - 16.0);
                                    for (i, line) in [src_info.line1(), src_info.line2(), src_info.name.clone()].into_iter().enumerate() {
                                        if line.is_empty() { continue; }
                                        let (r, _) = ui.allocate_exact_size(Vec2::new(pane_w - 16.0, 16.0), egui::Sense::hover());
                                        let bar = match i {
                                            0 if line1_differs => Some(Color32::from_rgb(255, 0, 0)),
                                            1 if line2_differs => Some(Color32::from_rgb(0, 255, 255)),
                                            _ => None,
                                        };
                                        if let Some(bar) = bar { ui.painter().rect_filled(r, 0.0, bar); }
                                        ui.painter().text(r.center(), Align2::CENTER_CENTER, line, FontId::proportional(12.0), ink);
                                    }
                                });
                            });
                        });
                    });
                    // No Delete buttons (the person asked for the
                    // two pictured ones to be removed — they are
                    // not useful there). Under the incoming file
                    // only: Rename, which brings that file in
                    // under the typed name beside the file
                    // already at the destination.
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.vertical(|ui| {
                            ui.set_width(pane_w);
                        });
                        ui.vertical(|ui| { ui.set_width(40.0); });
                        ui.vertical(|ui| {
                            ui.set_width(pane_w);
                            ui.horizontal(|ui| {
                                if ui.add(egui::Button::new(RichText::new("Rename").color(ink).size(12.5)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120))).min_size(Vec2::new(74.0, 27.0))).clicked() { act_rename = true; }
                                ui.label(RichText::new("to:").color(ink).size(12.5));
                                let te = ui.add(egui::TextEdit::singleline(&mut rename_text).desired_width(152.0));
                                if te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) { act_rename = true; }
                            });
                        });
                    });
                    ui.add_space(10.0);
                    let msg = conflict_difference_message(&dst_info, &src_info);
                    let (r, _) = ui.allocate_exact_size(Vec2::new(pane_w * 2.0 + 56.0, 18.0), egui::Sense::hover());
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, msg, FontId::proportional(12.5), ink);
                    ui.add_space(10.0);
                    // Apply to all at the left; Replace / Skip /
                    // Cancel / Help at the right, in that order.
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut apply_all, RichText::new("Apply to all").color(ink).size(12.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui.add(egui::Button::new(RichText::new("Help").color(ink).size(12.5)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120))).min_size(Vec2::new(74.0, 28.0))).clicked() { act_help = true; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120))).min_size(Vec2::new(74.0, 28.0))).clicked() { act_cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("Skip").color(ink).size(12.5)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120))).min_size(Vec2::new(74.0, 28.0))).clicked() { act_skip = true; }
                            let resp = ui.add(egui::Button::new(RichText::new("Replace").color(ink).size(12.5)).fill(Color32::from_rgb(252, 252, 252)).stroke(Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 120))).min_size(Vec2::new(84.0, 28.0)));
                            if !replace_focused {
                                resp.request_focus();
                                replace_focused = true;
                            }
                            if resp.clicked() { act_replace = true; }
                        });
                    });
                });
            });
        // Keep the dialog's own state with the pending question,
        // then act on any button pressed this frame.
        if let Some(p) = &mut self.paste_conflict {
            p.apply_all = apply_all;
            p.preview_mode = preview_mode;
            p.scroll_unison = scroll_unison;
            p.options_open = options_open;
            p.zoom = zoom;
            p.pan_dest = pan_dest;
            p.pan_src = pan_src;
            p.rename_text = rename_text;
            p.replace_focused = replace_focused;
        }
        if act_rename {
            let name = self.paste_conflict.as_ref().map(|p| p.rename_text.clone()).unwrap_or_default();
            self.paste_conflict_rename_current(&name);
        } else if act_help {
            self.set_status("Confirm File Replace: Replace overwrites the file already there with the incoming file. Skip leaves it and moves on. Rename brings the incoming file in under the name typed beside it, leaving the existing file in place. The slashed magnifier fits both previews to their panes again; drag a preview to pan it when zoomed in.".to_string());
        } else if act_replace {
            self.answer_paste_conflict(ConflictChoice::Replace);
        } else if act_skip {
            self.answer_paste_conflict(ConflictChoice::Skip);
        } else if act_cancel {
            self.cancel_paste_conflict();
        }
    }

    fn dialogs(&mut self, ctx: &Context) {
        if self.show_settings {
            // Settings: the blurry/subjectless nudges. Each tick
            // saves at once (remembered in settings.txt), so the
            // badges change everywhere as soon as it is unticked.
            let mut close_settings = false;
            let mut changed = false;
            egui::Window::new("Settings")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.set_min_width(430.0);
                    ui.label(RichText::new("Photo quality nudges").strong().color(TXT));
                    ui.add_space(2.0);
                    ui.label(RichText::new("A photo whose description starts with a Blurry or Subjectless tag gets a small badge on its picture, in the Preview pane, and in the big view. Turn a badge off here if you would rather not be nudged.").color(MUTED));
                    ui.add_space(4.0);
                    if ui.checkbox(&mut self.settings.show_blurry_nudges, "Show Blurry badges").changed() { changed = true; }
                    if ui.checkbox(&mut self.settings.show_subjectless_nudges, "Show Subjectless badges").changed() { changed = true; }
                    ui.add_space(4.0);
                    ui.label(RichText::new("Hiding a badge hides only the nudge: the description text, the scores, and searching for “blurry” or “subjectless” still work.").size(11.5).color(MUTED));
                    ui.separator();
                    if ui.button("Close").clicked() { close_settings = true; }
                });
            if changed { save_app_settings(&self.settings); }
            if close_settings { self.show_settings = false; }
        }
        if self.show_automation {
            // Automation (ArtCraft-style CLI + MCP): the same jobs as
            // the menus, for scripts and AI helpers. Plain guide plus
            // a copyable MCP client snippet; nothing here changes files.
            let folder_now = self.folder.display().to_string();
            let counts = format!(
                "This window: {} photo(s) in the folder · {} selected · {} in the basket",
                self.photos.len(), self.selected.len(), self.basket.len());
            let mut close_auto = false;
            egui::Window::new("Automation \u{2014} CLI and MCP")
                .collapsible(false)
                .resizable(true)
                .show(ctx, |ui| {
                    ui.set_min_width(540.0);
                    ui.label(RichText::new("The same photo jobs work three ways: here in the window, from the command line, and through MCP for AI helpers.").color(TXT));
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("Folder: {folder_now}")).size(11.0).color(MUTED));
                    ui.label(RichText::new(counts).color(TXT));
                    ui.separator();
                    ui.label(RichText::new("Command line examples").strong().color(TXT));
                    for line in [
                        "thundercraft --cli list \"C:\\Photos\" --json",
                        "thundercraft --cli rotate a.jpg --degrees 90 --out-dir .\\fixed",
                        "thundercraft --cli batch --actions grade.json --in .\\raw --out .\\graded",
                        "thundercraft --cli mcp",
                    ] {
                        ui.label(RichText::new(line).monospace().color(Color32::from_rgb(170, 210, 170)));
                    }
                    ui.label(RichText::new("Transforms write new files by default; add --in-place to replace originals. Delete needs --yes.").size(11.0).color(MUTED));
                    ui.separator();
                    ui.label(RichText::new("For an MCP client (Claude, Cursor, Windsurf, …), add settings like these:").color(TXT));
                    ui.label(RichText::new(automation::mcp_client_snippet()).monospace().size(11.0).color(MUTED));
                    if ui.button("Copy MCP settings").clicked() {
                        ctx.copy_text(automation::mcp_client_snippet());
                    }
                    ui.label(RichText::new("Optional HTTP server instead of stdio:  thundercraft --cli mcp --transport http --bind 127.0.0.1:8787").size(11.0).color(MUTED));
                    ui.label(RichText::new("Live window channel: relaunch with --control to let helpers read this window's folder, selection and basket.").size(11.0).color(MUTED));
                    ui.add_space(4.0);
                    if ui.button("Close").clicked() { close_auto = true; }
                });
            if close_auto { self.show_automation = false; }
        }
        if self.show_cache_maintenance {
            // Cache Maintenance: the database's branch tree (clear a
            // branch such as a whole drive), excluded folders,
            // compacting the file, and opening its folder. Snapshot
            // first so the window never holds the database lock.
            let snapshot = self.with_cache(|c| {
                (c.stats(), c.folder_counts(), c.excluded_folders(), c.path().to_path_buf())
            });
            let mut close_maint = false;
            egui::Window::new("Cache Maintenance")
                .collapsible(false)
                .resizable(true)
                .show(ctx, |ui| {
                    ui.set_min_width(520.0);
                    match &snapshot {
                        None => {
                            ui.label(RichText::new(format!(
                                "The cache database could not be opened{} — the app is running uncached.",
                                self.cache_error.as_ref().map(|e| format!(" ({})", e)).unwrap_or_default()
                            )).color(TXT));
                        }
                        Some((stats, counts, excluded, db_path)) => {
                            ui.label(RichText::new(format!(
                                "{} photo(s) cached · thumbnails {} · database file {}",
                                stats.photos,
                                fmt_size(stats.thumb_bytes.max(0) as u64),
                                fmt_size(stats.db_bytes)
                            )).strong().color(TXT));
                            ui.label(RichText::new(format!("Database: {}", db_path.display())).size(11.0).color(MUTED));
                            ui.label(RichText::new("Format: SQLite (a single photo_cache.db file) — one row per photo holding its cached thumbnail picture plus its details (name, folder, size, dates taken/edited, camera settings, GPS place, description and a file fingerprint); the remaining EXIF/IPTC details are kept as key/value text in the same file.").size(11.0).color(MUTED));
                            if !self.cache_maint_msg.is_empty() {
                                ui.label(RichText::new(&self.cache_maint_msg).color(Color32::from_rgb(140, 210, 140)).size(12.0));
                            }
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui.button("Open DB Folder in Explorer").clicked() {
                                    if let Some(par) = db_path.parent() {
                                        Self::open_in_explorer(par);
                                    }
                                }
                                if ui.button("Compact Database").clicked() {
                                    let res = self.photo_cache.as_ref().and_then(|c| c.lock().ok().map(|g| g.compact()));
                                    self.cache_maint_msg = match res {
                                        Some(Ok((before, after))) => format!(
                                            "Compacted the database file: {} → {} ({} reclaimed).",
                                            fmt_size(before), fmt_size(after), fmt_size(before.saturating_sub(after))
                                        ),
                                        Some(Err(e)) => format!("Compact failed: {}", e),
                                        None => "The cache is not available.".to_string(),
                                    };
                                }
                                if self.cache_confirm_all {
                                    ui.label(RichText::new("Remove ALL cached photos?").strong().color(TXT));
                                    if ui.button("Remove All").clicked() {
                                        let n = self.with_cache(|c| c.clear_all()).unwrap_or(0);
                                        self.cache_confirm_all = false;
                                        self.cache_maint_msg = format!("Cleared the whole cache ({} photo(s) removed).", n);
                                        self.cache_confirm_branch = None;
                                    }
                                    if ui.button("Cancel").clicked() {
                                        self.cache_confirm_all = false;
                                    }
                                } else if ui.button("Clear All Cache...").clicked() {
                                    self.cache_confirm_all = true;
                                }
                            });
                            // Database location: defaults to the
                            // app-data folder, changeable here (the
                            // choice is remembered for the next
                            // start), with a reset back to the
                            // default. Portable mode later only
                            // changes what that default is.
                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                if ui.button("Change Database Location...").clicked() {
                                    if let Some(folder) = rfd::FileDialog::new()
                                        .set_title("Choose a folder for the photo cache database (photo_cache.db will live there)")
                                        .pick_folder()
                                    {
                                        let dest = folder.join("photo_cache.db");
                                        self.cache_maint_msg = match self.switch_cache_database(dest, false) {
                                            Ok(m) => m,
                                            Err(e) => format!("Could not move the database: {}", e),
                                        };
                                    }
                                }
                                let default_label = if cache_db::portable_db_path().is_some() {
                                    "Use Portable Folder (Default)"
                                } else {
                                    "Use App Data Folder (Default)"
                                };
                                if ui.button(default_label).clicked() {
                                    let dest = match cache_db::portable_db_path() {
                                        Some(p) => p,
                                        None => cache_db::app_data_dir().join("photo_cache.db"),
                                    };
                                    self.cache_maint_msg = match self.switch_cache_database(dest, true) {
                                        Ok(m) => m,
                                        Err(e) => format!("Could not move the database: {}", e),
                                    };
                                }
                            });
                            if std::env::var("THUNDERCRAFT_CACHE_DB").map(|v| !v.trim().is_empty()).unwrap_or(false) {
                                ui.label(RichText::new("Note: the THUNDERCRAFT_CACHE_DB environment variable is set, so it overrides the location at startup.").size(11.0).color(MUTED));
                            } else if cache_db::portable_db_path().is_some() {
                                ui.label(RichText::new("Portable mode is on (marker file beside the program), so the database defaults to the thundercraft folder beside the program; choosing a folder here moves it there (copying the current database) and remembers the choice.").size(11.0).color(MUTED));
                            } else {
                                ui.label(RichText::new("The database defaults to your app-data folder; choosing a folder here moves it there (copying the current database) and remembers the choice — the location stays changeable, so a portable copy with the database beside the program can be supported later.").size(11.0).color(MUTED));
                            }
                            ui.label(RichText::new("Thumbnails are cached at the size they are rendered at in the thumbnail view, for every image in the folder you open (off-screen ones included); if the view later grows, a too-small cached thumbnail is re-rendered from the original photo at the new size.").size(11.0).color(MUTED));
                            ui.separator();
                            ui.label(RichText::new("Excluded from cache").strong().color(TXT));
                            if excluded.is_empty() {
                                ui.label(RichText::new("Nothing excluded — right-click any folder, then Exclude from Cache, to leave a branch out.").size(12.0).color(MUTED));
                            } else {
                                for f in excluded {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(f.display().to_string()).color(TXT).size(12.0));
                                        if ui.button("Include").clicked() {
                                            self.include_folder_in_cache(f);
                                            self.cache_maint_msg = format!("“{}” will be cached again as you browse it.", display_name_for_path(f));
                                        }
                                    });
                                }
                            }
                            ui.separator();
                            ui.label(RichText::new("Cached folders").strong().color(TXT));
                            ui.label(RichText::new("Clear removes the cached photos under a branch — the photos themselves are never touched.").size(11.0).color(MUTED));
                            let roots = cache_db::build_branch_tree(counts);
                            egui::ScrollArea::vertical().id_source("cache_tree_scroll").max_height(230.0).show(ui, |ui| {
                                let mut stack: Vec<(&cache_db::BranchNode, usize)> =
                                    roots.iter().rev().map(|n| (n, 0usize)).collect();
                                while let Some((node, depth)) = stack.pop() {
                                    // Roots always show their children, and a
                                    // single-child chain (C:\Users\user\…\Camera
                                    // Roll with no photos in between) stays
                                    // open so the branch holding the photos is
                                    // visible without clicking every level.
                                    let expanded = depth == 0
                                        || (node.children.len() == 1 && node.direct == 0)
                                        || self.cache_tree_expanded.contains(&node.folder);
                                    let confirming = self.cache_confirm_branch.as_ref() == Some(&node.folder);
                                    ui.horizontal(|ui| {
                                        ui.add_space(depth as f32 * 18.0);
                                        let can_toggle = depth > 0
                                            && !node.children.is_empty()
                                            && !(node.children.len() == 1 && node.direct == 0);
                                        if !can_toggle {
                                            ui.label(RichText::new("    ").color(MUTED));
                                        } else {
                                            let arrow = if expanded { "▾" } else { "▸" };
                                            if ui.button(RichText::new(arrow).color(TXT).size(12.0)).clicked() {
                                                if self.cache_tree_expanded.contains(&node.folder) {
                                                    self.cache_tree_expanded.remove(&node.folder);
                                                } else {
                                                    self.cache_tree_expanded.insert(node.folder.clone());
                                                }
                                            }
                                        }
                                        ui.label(RichText::new(node.folder.display().to_string()).color(TXT).size(12.5));
                                        let count_txt = if node.direct < node.total {
                                            format!("{} photo(s) ({} here)", node.total, node.direct)
                                        } else {
                                            format!("{} photo(s)", node.total)
                                        };
                                        ui.label(RichText::new(count_txt).size(11.5).color(MUTED));
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.button(RichText::new("Clear...").color(TXT).size(11.5)).clicked() {
                                                self.cache_confirm_branch = Some(node.folder.clone());
                                            }
                                        });
                                    });
                                    if confirming {
                                        ui.horizontal(|ui| {
                                            ui.add_space((depth as f32 * 18.0) + 24.0);
                                            ui.label(RichText::new(format!(
                                                "Remove {} cached photo(s) under {}?",
                                                node.total,
                                                node.folder.display()
                                            )).color(TXT).size(12.0));
                                            if ui.button("Clear").clicked() {
                                                let n = self.cache_clear_branch(&node.folder);
                                                self.cache_confirm_branch = None;
                                                self.cache_maint_msg = format!(
                                                    "Cleared {} cached photo(s) under {}.",
                                                    n,
                                                    node.folder.display()
                                                );
                                            }
                                            if ui.button("Cancel").clicked() {
                                                self.cache_confirm_branch = None;
                                            }
                                        });
                                    }
                                    if expanded {
                                        for child in node.children.iter().rev() {
                                            stack.push((child, depth + 1));
                                        }
                                    }
                                }
                                if roots.is_empty() {
                                    ui.label(RichText::new("The cache is empty — browse a folder and its photos are remembered here.").color(MUTED));
                                }
                            });
                        }
                    }
                    ui.separator();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            close_maint = true;
                        }
                    });
                });
            if close_maint {
                self.show_cache_maintenance = false;
            }
        }
        if self.show_resize {
            // Resize Images (attachments picture-48..53): one viewed
            // photo, or a batch of selected/basket photos, resized by
            // percentage / pixel size / actual print size. The blue
            // title bar reads "Batch Resize Images" for a batch and
            // "Resize Image" for a single photo. An Options... button
            // (bottom left) opens the overwrite/folder/format options;
            // Start Resize / Cancel / Help sit at the bottom right.
            // The dialog stays open after a run unless "Auto-close …
            // if all operations succeed" is ticked in Options.
            let mut apply = false;
            let mut cancel = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let ink_muted = Color32::from_rgb(80, 80, 80);
            let title = if self.resize_targets.len() == 1 { "Resize Image" } else { "Batch Resize Images" };
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            // Fixed height per mode (like Convert): without it the
            // frame body stretches the window far below the buttons.
            let resize_h = (match self.resize_spec.mode { 0 => 405.0, 2 => 485.0, _ => 455.0 })
                + if self.resize_done_msg.is_empty() { 0.0 } else { 26.0 }
                + if self.resize_help_open { 78.0 } else { 0.0 };
            egui::Window::new("Batch Resize Images Resize")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(500.0, resize_h))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(title).color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(460.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(title).color(ink).size(13.0).strong());
                            ui.label(RichText::new("    Choose the settings for the resize operation.").color(ink).size(12.0));
                        });
                        ui.separator();
                        ui.add_space(4.0);
                        // Mode radios (picture-48).
                        let modes = ["Percentage of original", "Size in pixels", "Actual/Print size"];
                        for (i, label) in modes.iter().enumerate() {
                            let r = ui.add(egui::RadioButton::new(self.resize_spec.mode as usize == i, RichText::new(*label).color(ink).size(12.5)));
                            if r.clicked() { self.resize_spec.mode = i as u8; }
                        }
                        ui.add_space(8.0);
                        match self.resize_spec.mode {
                            0 => {
                                // Percentage of original (picture-48/53).
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Percentage:").color(ink).size(12.5));
                                    ui.add(egui::DragValue::new(&mut self.resize_spec.percentage).clamp_range(0.0..=1000.0).speed(1.0));
                                    ui.label(RichText::new("%").color(ink).size(12.5));
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Apply to:").color(ink).size(12.5));
                                    egui::ComboBox::from_id_source("resize_percent_apply")
                                        .selected_text(RichText::new(RESIZE_APPLY_LABELS[self.resize_spec.percent_apply.min(2)]).color(ink).size(12.5))
                                        .width(230.0)
                                        .show_ui(ui, |ui| {
                                            egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                                for (i, label) in RESIZE_APPLY_LABELS.iter().enumerate() {
                                                    if ui.selectable_label(self.resize_spec.percent_apply == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                        self.resize_spec.percent_apply = i;
                                                    }
                                                }
                                            });
                                        });
                                });
                            }
                            2 => {
                                // Actual/Print size (picture-51/52).
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Units:").color(ink).size(12.5));
                                    egui::ComboBox::from_id_source("resize_print_units")
                                        .selected_text(RichText::new(RESIZE_UNIT_LABELS[self.resize_spec.print_unit.min(2)]).color(ink).size(12.5))
                                        .width(150.0)
                                        .show_ui(ui, |ui| {
                                            egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                                for (i, label) in RESIZE_UNIT_LABELS.iter().enumerate() {
                                                    if ui.selectable_label(self.resize_spec.print_unit == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                        self.resize_spec.print_unit = i;
                                                    }
                                                }
                                            });
                                        });
                                });
                                // Linked pair: with aspect preserved, editing
                                // one side updates the other (the person's
                                // exact complaint about the pixels fields).
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Width:").color(ink).size(12.5));
                                    let (bw, bh) = (self.resize_spec.print_width, self.resize_spec.print_height);
                                    ui.add(egui::DragValue::new(&mut self.resize_spec.print_width).clamp_range(0.0..=10000.0).speed(0.05));
                                    if self.resize_spec.print_width != bw { self.resize_spec.print_width_edited(bw, bh); }
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Height:").color(ink).size(12.5));
                                    let (bw, bh) = (self.resize_spec.print_width, self.resize_spec.print_height);
                                    ui.add(egui::DragValue::new(&mut self.resize_spec.print_height).clamp_range(0.0..=10000.0).speed(0.05));
                                    if self.resize_spec.print_height != bh { self.resize_spec.print_height_edited(bw, bh); }
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Resolution:").color(ink).size(12.5));
                                    ui.add(egui::DragValue::new(&mut self.resize_spec.print_dpi).clamp_range(1..=2400));
                                    ui.label(RichText::new("dots per inch").color(ink).size(12.5));
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    let was_preserving = self.resize_spec.preserve_aspect;
                                    ui.checkbox(&mut self.resize_spec.preserve_aspect, RichText::new("Preserve original aspect ratio").color(ink).size(12.5));
                                    // Turning preservation on snaps both pairs
                                    // back to the photo's own shape at once.
                                    if !was_preserving && self.resize_spec.preserve_aspect { self.resize_spec.sync_pairs_to_ref(); }
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Fit within:").color(ink).size(12.5));
                                    egui::ComboBox::from_id_source("resize_print_fit")
                                        .selected_text(RichText::new(RESIZE_FIT_LABELS[self.resize_spec.fit_within.min(3)]).color(ink).size(12.5))
                                        .width(230.0)
                                        .show_ui(ui, |ui| {
                                            egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                                for (i, label) in RESIZE_FIT_LABELS.iter().enumerate() {
                                                    if ui.selectable_label(self.resize_spec.fit_within == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                        self.resize_spec.fit_within = i;
                                                    }
                                                }
                                            });
                                        });
                                });
                            }
                            _ => {
                                // Size in pixels (picture-49/50).
                                // Linked pair (the person's complaint): with
                                // "Preserve original aspect ratio" on, changing
                                // the width updates the height and changing
                                // the height updates the width, in the first
                                // target photo's own shape — the fields can
                                // never sit at a square 720×720 over a
                                // 755×535 photo.
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Width:").color(ink).size(12.5));
                                    let (bw, bh) = (self.resize_spec.pixel_width, self.resize_spec.pixel_height);
                                    ui.add(egui::DragValue::new(&mut self.resize_spec.pixel_width).clamp_range(1..=100000));
                                    if self.resize_spec.pixel_width != bw { self.resize_spec.pixel_width_edited(bw, bh); }
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Height:").color(ink).size(12.5));
                                    let (bw, bh) = (self.resize_spec.pixel_width, self.resize_spec.pixel_height);
                                    ui.add(egui::DragValue::new(&mut self.resize_spec.pixel_height).clamp_range(1..=100000));
                                    if self.resize_spec.pixel_height != bh { self.resize_spec.pixel_height_edited(bw, bh); }
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Resize:").color(ink).size(12.5));
                                    egui::ComboBox::from_id_source("resize_pixel_kind")
                                        .selected_text(RichText::new(RESIZE_KIND_LABELS[self.resize_spec.resize_kind.min(2)]).color(ink).size(12.5))
                                        .width(230.0)
                                        .show_ui(ui, |ui| {
                                            egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                                for (i, label) in RESIZE_KIND_LABELS.iter().enumerate() {
                                                    if ui.selectable_label(self.resize_spec.resize_kind == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                        self.resize_spec.resize_kind = i;
                                                    }
                                                }
                                            });
                                        });
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    let was_preserving = self.resize_spec.preserve_aspect;
                                    ui.checkbox(&mut self.resize_spec.preserve_aspect, RichText::new("Preserve original aspect ratio").color(ink).size(12.5));
                                    // Turning preservation on snaps both pairs
                                    // back to the photo's own shape at once.
                                    if !was_preserving && self.resize_spec.preserve_aspect { self.resize_spec.sync_pairs_to_ref(); }
                                });
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(RichText::new("Fit within:").color(ink).size(12.5));
                                    egui::ComboBox::from_id_source("resize_pixel_fit")
                                        .selected_text(RichText::new(RESIZE_FIT_LABELS[self.resize_spec.fit_within.min(3)]).color(ink).size(12.5))
                                        .width(230.0)
                                        .show_ui(ui, |ui| {
                                            egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                                for (i, label) in RESIZE_FIT_LABELS.iter().enumerate() {
                                                    if ui.selectable_label(self.resize_spec.fit_within == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                        self.resize_spec.fit_within = i;
                                                    }
                                                }
                                            });
                                        });
                                });
                            }
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new(match self.resize_options.mode {
                            1 => "Options: renamed copies in the source folder",
                            2 => "Options: copies in the folder chosen in Options",
                            _ => "Options: original files are replaced",
                        }).color(ink_muted).size(12.0));
                        ui.label(RichText::new(format!("Overwrite existing: {} · Saved as: {}", RESIZE_OVERWRITE_LABELS[self.resize_options.overwrite.min(3) as usize],
                            if self.resize_options.output_format.is_empty() { "original format".to_string() } else { convert_format(convert_format_idx(&self.resize_options.output_format)).label.to_string() })).color(ink_muted).size(12.0));
                        if ui.button(RichText::new("Options...").color(ink).size(12.5)).clicked() {
                            self.resize_options_before = self.resize_options.clone();
                            self.show_resize_options = true;
                        }
                        if !self.resize_done_msg.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new(self.resize_done_msg.clone()).color(ink).size(12.0));
                        }
                        if self.resize_help_open {
                            ui.add_space(4.0);
                            ui.label(RichText::new("By percentage, by pixel size, or by actual/print size (converted to pixels at the resolution). With “Preserve original aspect ratio”, changing Width updates Height and changing Height updates Width. “Reduce only” and “Enlarge only” leave pictures that would go the other way alone. Use Options... to choose where the resized files go, what happens on an overwrite, the format they are saved in, and its format options.").color(ink).size(12.0));
                        }
                        ui.separator();
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Help").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { self.resize_help_open = !self.resize_help_open; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("Start Resize").color(ink).size(12.5).strong()).min_size(Vec2::new(120.0, 26.0))).clicked() {
                                apply = true;
                            }
                        });
                    });
                });
            if cancel { self.show_resize = false; self.resize_done_msg.clear(); }
            if apply {
                let t = if self.resize_targets.is_empty() { self.image_target_paths() } else { self.resize_targets.clone() };
                let spec = self.resize_spec;
                self.do_resize(t, spec, None);
            }
        }
        if self.show_resize_options {
            // The Options box itself (picture-30), verbatim layout:
            // File options radios, destination folder, Overwrite
            // existing, the preserve/auto-close/save-defaults ticks,
            // JPEG Compression Options..., OK / Cancel / Help.
            let mut ok = false;
            let mut cancel = false;
            let mut help = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let ink_muted = Color32::from_rgb(80, 80, 80);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("Options")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Options").color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(460.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("File options").color(ink).size(12.5));
                            let r0 = ui.add(egui::RadioButton::new(self.resize_options.mode == 0, RichText::new("Remove/replace original files").color(ink).size(12.5)));
                            if r0.clicked() { self.resize_options.mode = 0; }
                            let r1 = ui.add(egui::RadioButton::new(self.resize_options.mode == 1, RichText::new("Rename modified images and place in source folder").color(ink).size(12.5)));
                            if r1.clicked() { self.resize_options.mode = 1; }
                            let r2 = ui.add(egui::RadioButton::new(self.resize_options.mode == 2, RichText::new("Place the modified images in the following folder:").color(ink).size(12.5)));
                            if r2.clicked() { self.resize_options.mode = 2; }
                            ui.horizontal(|ui| {
                                ui.add_space(22.0);
                                let te = egui::TextEdit::singleline(&mut self.resize_options.dest_folder).desired_width(300.0);
                                ui.add_enabled(self.resize_options.mode == 2, te);
                                if ui.add_enabled(self.resize_options.mode == 2, egui::Button::new(RichText::new("Browse...").color(ink).size(12.0))).clicked() {
                                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                        self.resize_options.dest_folder = p.display().to_string();
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Overwrite existing").color(ink).size(12.5));
                                egui::ComboBox::from_id_source("resize_overwrite")
                                    .selected_text(RichText::new(RESIZE_OVERWRITE_LABELS[self.resize_options.overwrite.min(3) as usize]).color(ink).size(12.5))
                                    .width(170.0)
                                    .show_ui(ui, |ui| {
                                        // White backing frame: the open popup uses
                                        // the app's dark global style, so dark text
                                        // needs a light background to stay readable
                                        // (same fix as the File name case dropdown).
                                        egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                            for (i, label) in RESIZE_OVERWRITE_LABELS.iter().enumerate() {
                                                if ui.selectable_label(self.resize_options.overwrite as usize == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                    self.resize_options.overwrite = i as u8;
                                                }
                                            }
                                        });
                                    });
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.resize_options.preserve_modified, RichText::new("Preserve last-modified dates").color(ink).size(12.5));
                                ui.add_space(18.0);
                                ui.checkbox(&mut self.resize_options.preserve_metadata, RichText::new("Preserve metadata").color(ink).size(12.5));
                            });
                            ui.add_space(6.0);
                            // Saved format for the resized files: keep
                            // each file's own format, or save them all
                            // in one Convert File Format format. The
                            // button below opens that format's options.
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Output format").color(ink).size(12.5));
                                let ofmt_label = if self.resize_options.output_format.is_empty() {
                                    "Keep original format".to_string()
                                } else {
                                    convert_format(convert_format_idx(&self.resize_options.output_format)).label.to_string()
                                };
                                egui::ComboBox::from_id_source("resize_output_format")
                                    .selected_text(RichText::new(ofmt_label).color(ink).size(12.5))
                                    .width(260.0)
                                    .show_ui(ui, |ui| {
                                        egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                            if ui.selectable_label(self.resize_options.output_format.is_empty(), RichText::new("Keep original format").color(ink).size(12.5)).clicked() {
                                                self.resize_options.output_format.clear();
                                            }
                                            for f in CONVERT_FORMATS {
                                                if ui.selectable_label(self.resize_options.output_format == f.code, RichText::new(f.label).color(ink).size(12.5)).clicked() {
                                                    self.resize_options.output_format = f.code.to_string();
                                                }
                                            }
                                        });
                                    });
                            });
                        });
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.resize_options.auto_close, RichText::new("Auto-close progress dialog if all operations succeed").color(ink).size(12.5));
                        ui.checkbox(&mut self.resize_options.save_defaults, RichText::new("Save current settings as defaults").color(ink).size(12.5));
                        ui.separator();
                        let fmt_code = self.resize_options.effective_format_code(&self.resize_targets);
                        let fmt_btn = match fmt_code.as_str() {
                            "JPG" => "JPEG Compression Options...",
                            "PNG" => "PNG Options...",
                            _ => "File Format Options...",
                        };
                        if ui.button(RichText::new(fmt_btn).color(ink).size(12.5)).clicked() {
                            self.resize_format_before = self.resize_options.clone();
                            self.jpeg_quality_before = self.resize_options.jpeg_quality;
                            match fmt_code.as_str() {
                                "JPG" => self.show_jpeg_options = true,
                                "PNG" => self.show_resize_png_options = true,
                                _ => self.show_resize_format_generic = true,
                            }
                        }
                        if self.resize_help_open {
                            ui.label(RichText::new("“Ask” stops and asks before overwriting an existing destination file. Preserved metadata (EXIF/IPTC) is copied into resized JPEGs; preserved last-modified dates keep each file's original date.").color(ink_muted).size(12.0));
                        }
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Help").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { help = true; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if help { self.resize_help_open = !self.resize_help_open; }
            if ok {
                if self.resize_options.save_defaults { save_resize_options(&self.resize_options); }
                self.show_resize_options = false;
                self.set_status("Resize options saved".to_string());
            }
            if cancel {
                self.resize_options = self.resize_options_before.clone();
                self.show_resize_options = false;
            }
        }
        if self.show_jpeg_options {
            // JPEG Compression Options... for resized files saved as
            // JPEG (picture-54's button; the same choices as Convert
            // File Format's JPEG Options).
            let mut ok = false;
            let mut cancel = false;
            let mut reset_all = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("JPEG Compression Options")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(462.0, 448.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::new(60.0, 40.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("JPEG Compression Options").color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(430.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("Image quality").color(ink).size(12.5));
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Best compression").color(ink).size(12.0));
                                let mut q = self.resize_options.jpeg_quality as i32;
                                if ui.add(egui::Slider::new(&mut q, 1..=100).show_value(false)).changed() {
                                    self.resize_options.jpeg_quality = q as u32;
                                }
                                ui.label(RichText::new("Best quality").color(ink).size(12.0));
                            });
                            ui.horizontal(|ui| {
                                ui.add_space(175.0);
                                let mut q = self.resize_options.jpeg_quality as i32;
                                if ui.add(egui::DragValue::new(&mut q).clamp_range(1..=100)).changed() {
                                    self.resize_options.jpeg_quality = q as u32;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        ui.columns(2, |cols| {
                            egui::Frame::group(cols[0].style()).fill(Color32::from_rgb(247, 247, 247)).show(&mut cols[0], |ui| {
                                ui.label(RichText::new("Encoding").color(ink).size(12.5));
                                ui.checkbox(&mut self.resize_options.jpeg_progressive, RichText::new("Progressive").color(ink).size(12.5));
                                ui.checkbox(&mut self.resize_options.jpeg_optimize, RichText::new("Optimize Huffman codes").color(ink).size(12.5));
                            });
                            egui::Frame::group(cols[1].style()).fill(Color32::from_rgb(247, 247, 247)).show(&mut cols[1], |ui| {
                                ui.label(RichText::new("Color component sampling").color(ink).size(12.5));
                                let mut horiz = self.resize_options.jpeg_sampling == 0;
                                if ui.checkbox(&mut horiz, RichText::new("2:1 Horizontal").color(ink).size(12.5)).changed() && horiz {
                                    self.resize_options.jpeg_sampling = 0;
                                }
                                let mut vert = self.resize_options.jpeg_sampling == 1;
                                if ui.checkbox(&mut vert, RichText::new("2:1 Vertical").color(ink).size(12.5)).changed() && vert {
                                    self.resize_options.jpeg_sampling = 1;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("Embedded thumbnails").color(ink).size(12.5));
                            for (i, label) in ["Only update existing thumbnails", "Always add/update thumbnails", "Never add/update thumbnails"].iter().enumerate() {
                                if ui.add(egui::RadioButton::new(self.resize_options.jpeg_thumb_mode as usize == i, RichText::new(*label).color(ink).size(12.5))).clicked() {
                                    self.resize_options.jpeg_thumb_mode = i as u8;
                                }
                            }
                            ui.add_space(4.0);
                            ui.checkbox(&mut self.resize_options.jpeg_dcf, RichText::new("Generate DCF compatible thumbnails").color(ink).size(12.5));
                        });
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.resize_options.jpeg_save_defaults, RichText::new("Save these settings as the defaults").color(ink).size(12.5));
                        ui.label(RichText::new("Quality is used when a resized image is saved as JPEG; the other choices are kept with the settings.").color(Color32::from_rgb(80, 80, 80)).size(11.5));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Reset all").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { reset_all = true; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if reset_all {
                self.resize_options.jpeg_quality = 90;
                self.resize_options.jpeg_progressive = false;
                self.resize_options.jpeg_optimize = true;
                self.resize_options.jpeg_sampling = 0;
                self.resize_options.jpeg_thumb_mode = 0;
                self.resize_options.jpeg_dcf = false;
                self.resize_options.jpeg_save_defaults = false;
            }
            if ok {
                if self.resize_options.jpeg_save_defaults { save_resize_options(&self.resize_options); }
                self.show_jpeg_options = false;
            }
            if cancel {
                self.resize_options = self.resize_format_before.clone();
                self.show_jpeg_options = false;
            }
        }
        if self.show_resize_png_options {
            // PNG Options... for resized files saved as PNG (the
            // format-options button in the resize Options box).
            let mut ok = false;
            let mut cancel = false;
            let mut reset_all = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("PNG Options")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(380.0, 250.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::new(60.0, 40.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("PNG Options").color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(340.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("Encoding Options").color(ink).size(12.5));
                            ui.checkbox(&mut self.resize_options.png_interlaced, RichText::new("Interlaced").color(ink).size(12.5));
                        });
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.resize_options.png_save_default, RichText::new("Save this setting as the default").color(ink).size(12.5));
                        ui.label(RichText::new("The interlaced choice is kept with the settings.").color(Color32::from_rgb(80, 80, 80)).size(11.5));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Reset all").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { reset_all = true; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if reset_all {
                self.resize_options.png_interlaced = false;
                self.resize_options.png_save_default = false;
            }
            if ok {
                if self.resize_options.png_save_default { save_resize_options(&self.resize_options); }
                self.show_resize_png_options = false;
            }
            if cancel {
                self.resize_options = self.resize_format_before.clone();
                self.show_resize_png_options = false;
            }
        }
        if self.show_resize_format_generic {
            // Format options for a resized format without its own box.
            let mut ok = false;
            let fmt_code = self.resize_options.effective_format_code(&self.resize_targets);
            let note = format!("No extra settings for {} files in this version. Resized images are saved in that format, like Convert File Format.", fmt_code);
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new(format!("{} Options", fmt_code))
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(380.0, 160.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::new(60.0, 40.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.label(RichText::new(format!("{} Options", fmt_code)).color(Color32::WHITE).size(13.5));
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(340.0);
                        ui.label(RichText::new(note.clone()).color(ink).size(12.5));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if ok { self.show_resize_format_generic = false; }
        }
        if let Some((pending_targets, pending_width, conflicts)) = self.resize_pending.clone() {
            // Overwrite existing = Ask: the question before replacing.
            let mut replace = false;
            let mut skip = false;
            let mut cancel = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("Overwrite existing files?")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.label(RichText::new("Overwrite existing files?").color(Color32::WHITE).size(13.5));
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(380.0);
                        ui.label(RichText::new(format!("{} destination file(s) already exist. Replace them with the resized images?", conflicts)).color(ink).size(12.5));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(80.0, 26.0))).clicked() { cancel = true; }
                            if ui.button(RichText::new("Skip existing").color(ink).size(12.5)).clicked() { skip = true; }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(egui::Button::new(RichText::new("Replace existing").color(ink).size(12.5).strong()).min_size(Vec2::new(140.0, 26.0))).clicked() { replace = true; }
                            });
                        });
                    });
                });
            if replace {
                self.resize_pending = None;
                self.do_resize(pending_targets, pending_width, Some(1));
            } else if skip {
                self.resize_pending = None;
                self.do_resize(pending_targets, pending_width, Some(2));
            } else if cancel {
                self.resize_pending = None;
                self.set_status("Resize cancelled — no files were changed".to_string());
            }
        }
        if self.show_convert {
            // Convert File Format (pictures 43-47): the dark dialog —
            // Preset row, Output File Format + Settings, Output
            // Location, File Options, Convert/Cancel.
            // It closes when the conversion finishes (the person's
            // ask); the result stays in the status bar and in the
            // progress box's final line.
            let mut convert_now = false;
            let mut cancel = false;
            let mut settings_click = false;
            let mut save_preset = false;
            let mut reset_preset = false;
            let mut help_click = false;
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(43, 43, 43))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(18, 18, 18)))
                .inner_margin(egui::Margin::same(0.0));
            // Fixed height: egui Frame bodies otherwise stretch the
            // window to the screen height (as the Resize dialogs do,
            // tolerably, but here it pushed the title off-screen).
            let conv_h = 422.0
                + if self.convert_done_msg.is_empty() { 0.0 } else { 24.0 }
                + if self.convert_help_open { 64.0 } else { 0.0 }
                + if self.convert.create_subfolder { 22.0 } else { 0.0 };
            egui::Window::new("Convert File Format")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(545.0, conv_h))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    egui::Frame::none().fill(Color32::from_rgb(43, 43, 43))
                        .inner_margin(egui::Margin::symmetric(12.0, 8.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Convert File Format").color(TXT).size(13.0).strong());
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(TXT).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    ui.separator();
                    egui::Frame::none().fill(Color32::from_rgb(43, 43, 43))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(500.0);
                        // Preset row (picture-45): Last Used Settings,
                        // with save-as-preset and reset buttons.
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Preset").color(TXT).size(12.5));
                            egui::ComboBox::from_id_source("convert_preset")
                                .selected_text(RichText::new("Last Used Settings").color(TXT).size(12.5))
                                .width(300.0)
                                .show_ui(ui, |ui| {
                                    if ui.selectable_label(true, RichText::new("Last Used Settings").color(TXT).size(12.5)).clicked() {}
                                });
                            if ui.button(RichText::new("Save").color(TXT).size(12.0)).on_hover_text("Save these settings as the Last Used preset").clicked() { save_preset = true; }
                            if ui.button(RichText::new("Reset").color(TXT).size(12.0)).on_hover_text("Back to the usual defaults (JPG - JPEG, quality 90)").clicked() { reset_preset = true; }
                        });
                        let fmt_now = convert_format(self.convert.format_idx);
                        ui.label(RichText::new(format!(
                            "{} image(s) will be converted to {}",
                            self.convert_targets.len(), fmt_now.label
                        )).color(MUTED).size(12.0));
                        // Output File Format
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.label(RichText::new("Output File Format").color(TXT).size(12.5).strong());
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_source("convert_format")
                                    .selected_text(RichText::new(fmt_now.label).color(TXT).size(12.5))
                                    .width(330.0)
                                    .show_ui(ui, |ui| {
                                        for (i, f) in CONVERT_FORMATS.iter().enumerate() {
                                            if ui.selectable_label(self.convert.format_idx == i, RichText::new(f.label).color(TXT).size(12.5)).clicked() {
                                                self.convert.format_idx = i;
                                            }
                                        }
                                    });
                                if ui.button(RichText::new("Settings").color(TXT).size(12.5)).on_hover_text("Format-specific settings (JPEG / PNG Options)").clicked() { settings_click = true; }
                            });
                        });
                        ui.add_space(4.0);
                        // Output Location
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.label(RichText::new("Output Location").color(TXT).size(12.5).strong());
                            if ui.add(egui::RadioButton::new(self.convert.dest_mode == 0, RichText::new("Same as source folder").color(TXT).size(12.5))).clicked() {
                                self.convert.dest_mode = 0;
                            }
                            ui.horizontal(|ui| {
                                if ui.add(egui::RadioButton::new(self.convert.dest_mode == 1, RichText::new("Specific folder:").color(TXT).size(12.5))).clicked() {
                                    self.convert.dest_mode = 1;
                                }
                                let te = egui::TextEdit::singleline(&mut self.convert.dest_folder).desired_width(270.0);
                                ui.add_enabled(self.convert.dest_mode == 1, te);
                                if ui.add_enabled(self.convert.dest_mode == 1, egui::Button::new(RichText::new("Browse...").color(TXT).size(12.0))).clicked() {
                                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                        self.convert.dest_folder = p.display().to_string();
                                    }
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.add_space(22.0);
                                ui.checkbox(&mut self.convert.create_subfolder, RichText::new("Create subfolder:").color(TXT).size(12.5));
                                let te = egui::TextEdit::singleline(&mut self.convert.subfolder_name).desired_width(180.0);
                                ui.add_enabled(self.convert.create_subfolder, te);
                            });
                            if self.convert.create_subfolder {
                                ui.label(RichText::new("Empty name box creates a “Converted” subfolder.").color(MUTED).size(11.5));
                            }
                        });
                        ui.add_space(4.0);
                        // File Options
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.label(RichText::new("File Options").color(TXT).size(12.5).strong());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Overwrite existing files:").color(TXT).size(12.5));
                                egui::ComboBox::from_id_source("convert_overwrite")
                                    .selected_text(RichText::new(CONVERT_OVERWRITE_LABELS[self.convert.overwrite.min(3) as usize]).color(TXT).size(12.5))
                                    .width(190.0)
                                    .show_ui(ui, |ui| {
                                        for (i, label) in CONVERT_OVERWRITE_LABELS.iter().enumerate() {
                                            if ui.selectable_label(self.convert.overwrite as usize == i, RichText::new(*label).color(TXT).size(12.5)).clicked() {
                                                self.convert.overwrite = i as u8;
                                            }
                                        }
                                    });
                            });
                            ui.checkbox(&mut self.convert.preserve_modified, RichText::new("Preserve last-modified dates").color(TXT).size(12.5));
                            ui.checkbox(&mut self.convert.remove_originals, RichText::new("Remove original files").color(TXT).size(12.5));
                            ui.checkbox(&mut self.convert.preserve_metadata, RichText::new("Preserve metadata").color(TXT).size(12.5));
                        });
                        if !self.convert_done_msg.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new(self.convert_done_msg.clone()).color(TXT).size(12.5));
                        }
                        if self.convert_help_open {
                            ui.add_space(4.0);
                            ui.label(RichText::new("Convert writes new files; tick “Remove original files” to delete each source after its copy is made.").color(MUTED).size(12.0));
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button(RichText::new("?").color(TXT).size(13.0)).on_hover_text("About this dialog").clicked() { help_click = true; }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(egui::Button::new(RichText::new("Cancel").color(TXT).size(12.5)).min_size(Vec2::new(100.0, 26.0))).clicked() { cancel = true; }
                                if ui.add(egui::Button::new(RichText::new("Convert").color(TXT).size(12.5).strong()).min_size(Vec2::new(100.0, 26.0))).clicked() { convert_now = true; }
                            });
                        });
                    });
                });
            if help_click { self.convert_help_open = !self.convert_help_open; }
            if save_preset {
                save_convert_settings(&self.convert);
                self.convert_done_msg = "Saved as the Last Used preset".to_string();
                self.set_status(self.convert_done_msg.clone());
            }
            if reset_preset {
                self.convert = ConvertSettings::default();
                self.convert_done_msg = "Back to the usual defaults (JPG - JPEG, quality 90)".to_string();
                self.set_status(self.convert_done_msg.clone());
            }
            if settings_click {
                self.convert_before = self.convert.clone();
                match convert_format(self.convert.format_idx).code {
                    "JPG" => self.show_convert_jpeg = true,
                    "PNG" => self.show_convert_png = true,
                    _ => self.show_convert_generic = true,
                }
            }
            if cancel {
                self.show_convert = false;
                self.show_convert_jpeg = false;
                self.show_convert_png = false;
                self.show_convert_generic = false;
                self.convert_pending = None;
                self.convert_done_msg.clear();
            }
            if convert_now {
                let t = self.convert_targets.clone();
                let s = self.convert.clone();
                self.do_convert(t, s, None);
            }
        }
        if self.show_convert_jpeg {
            // JPEG Options (picture-46): quality slider, encoding
            // ticks, colour sampling, embedded-thumbnail choices.
            let mut ok = false;
            let mut cancel = false;
            let mut reset_all = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("JPEG Options")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(462.0, 448.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::new(50.0, 30.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("JPEG Options").color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(430.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("Image quality").color(ink).size(12.5));
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Best compression").color(ink).size(12.0));
                                let mut q = self.convert.jpeg_quality as i32;
                                if ui.add(egui::Slider::new(&mut q, 1..=100).show_value(false)).changed() {
                                    self.convert.jpeg_quality = q as u32;
                                }
                                ui.label(RichText::new("Best quality").color(ink).size(12.0));
                            });
                            ui.horizontal(|ui| {
                                ui.add_space(175.0);
                                let mut q = self.convert.jpeg_quality as i32;
                                if ui.add(egui::DragValue::new(&mut q).clamp_range(1..=100)).changed() {
                                    self.convert.jpeg_quality = q as u32;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        ui.columns(2, |cols| {
                            egui::Frame::group(cols[0].style()).fill(Color32::from_rgb(247, 247, 247)).show(&mut cols[0], |ui| {
                                ui.label(RichText::new("Encoding").color(ink).size(12.5));
                                ui.checkbox(&mut self.convert.jpeg_progressive, RichText::new("Progressive").color(ink).size(12.5));
                                ui.checkbox(&mut self.convert.jpeg_optimize, RichText::new("Optimize Huffman codes").color(ink).size(12.5));
                            });
                            egui::Frame::group(cols[1].style()).fill(Color32::from_rgb(247, 247, 247)).show(&mut cols[1], |ui| {
                                ui.label(RichText::new("Color component sampling").color(ink).size(12.5));
                                let mut horiz = self.convert.jpeg_sampling == 0;
                                if ui.checkbox(&mut horiz, RichText::new("2:1 Horizontal").color(ink).size(12.5)).changed() && horiz {
                                    self.convert.jpeg_sampling = 0;
                                }
                                let mut vert = self.convert.jpeg_sampling == 1;
                                if ui.checkbox(&mut vert, RichText::new("2:1 Vertical").color(ink).size(12.5)).changed() && vert {
                                    self.convert.jpeg_sampling = 1;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("Embedded thumbnails").color(ink).size(12.5));
                            for (i, label) in ["Only update existing thumbnails", "Always add/update thumbnails", "Never add/update thumbnails"].iter().enumerate() {
                                if ui.add(egui::RadioButton::new(self.convert.jpeg_thumb_mode as usize == i, RichText::new(*label).color(ink).size(12.5))).clicked() {
                                    self.convert.jpeg_thumb_mode = i as u8;
                                }
                            }
                            ui.add_space(4.0);
                            ui.checkbox(&mut self.convert.jpeg_dcf, RichText::new("Generate DCF compatible thumbnails").color(ink).size(12.5));
                        });
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.convert.jpeg_save_defaults, RichText::new("Save these settings as the defaults").color(ink).size(12.5));
                        ui.label(RichText::new("Quality is used when writing JPEGs; the other choices are kept with the settings.").color(Color32::from_rgb(80, 80, 80)).size(11.5));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Reset all").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { reset_all = true; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if reset_all {
                self.convert.jpeg_quality = 90;
                self.convert.jpeg_progressive = false;
                self.convert.jpeg_optimize = true;
                self.convert.jpeg_sampling = 0;
                self.convert.jpeg_thumb_mode = 0;
                self.convert.jpeg_dcf = false;
                self.convert.jpeg_save_defaults = false;
            }
            if ok {
                if self.convert.jpeg_save_defaults { save_convert_settings(&self.convert); }
                self.show_convert_jpeg = false;
            }
            if cancel {
                self.convert = self.convert_before.clone();
                self.show_convert_jpeg = false;
            }
        }
        if self.show_convert_png {
            // PNG Options (picture-47): interlaced, save as default.
            let mut ok = false;
            let mut cancel = false;
            let mut reset_all = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("PNG Options")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(380.0, 250.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::new(50.0, 30.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("PNG Options").color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(340.0);
                        egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                            ui.label(RichText::new("Encoding Options").color(ink).size(12.5));
                            ui.checkbox(&mut self.convert.png_interlaced, RichText::new("Interlaced").color(ink).size(12.5));
                        });
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.convert.png_save_default, RichText::new("Save this setting as the default").color(ink).size(12.5));
                        ui.label(RichText::new("The interlaced choice is kept with the settings.").color(Color32::from_rgb(80, 80, 80)).size(11.5));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Reset all").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { reset_all = true; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(88.0, 26.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if reset_all {
                self.convert.png_interlaced = false;
                self.convert.png_save_default = false;
            }
            if ok {
                if self.convert.png_save_default { save_convert_settings(&self.convert); }
                self.show_convert_png = false;
            }
            if cancel {
                self.convert = self.convert_before.clone();
                self.show_convert_png = false;
            }
        }
        if self.show_convert_generic {
            // Settings for a format without its own options box.
            let mut ok = false;
            let fmt = convert_format(self.convert.format_idx);
            let note = format!("No extra settings for {} files in this version.", fmt.code);
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new(format!("{} Options", fmt.code))
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(380.0, 160.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::new(50.0, 30.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.label(RichText::new(format!("{} Options", fmt.code)).color(Color32::WHITE).size(13.5));
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(340.0);
                        ui.label(RichText::new(note.clone()).color(ink).size(12.5));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("OK").color(ink).size(12.5).strong()).min_size(Vec2::new(88.0, 26.0))).clicked() { ok = true; }
                        });
                    });
                });
            if ok { self.show_convert_generic = false; }
        }
        if let Some((pending_targets, pending_settings, conflicts)) = self.convert_pending.clone() {
            // Overwrite existing = Ask: the question before writing.
            let mut replace = false;
            let mut skip = false;
            let mut cancel = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("Overwrite existing files?")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(415.0, 180.0))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.label(RichText::new("Overwrite existing files?").color(Color32::WHITE).size(13.5));
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.set_width(380.0);
                        ui.label(RichText::new(format!("{} destination file(s) already exist. Replace them with the converted images?", conflicts)).color(ink).size(12.5));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(12.5)).min_size(Vec2::new(80.0, 26.0))).clicked() { cancel = true; }
                            if ui.button(RichText::new("Skip existing").color(ink).size(12.5)).clicked() { skip = true; }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(egui::Button::new(RichText::new("Replace existing").color(ink).size(12.5).strong()).min_size(Vec2::new(140.0, 26.0))).clicked() { replace = true; }
                            });
                        });
                    });
                });
            if replace {
                self.convert_pending = None;
                self.do_convert(pending_targets, pending_settings, Some(1));
            } else if skip {
                self.convert_pending = None;
                self.do_convert(pending_targets, pending_settings, Some(2));
            } else if cancel {
                self.convert_pending = None;
                self.set_status("Convert cancelled — no files were changed".to_string());
            }
        }
        if self.show_rename {
            // Single-file rename (F2, the photo menus, and the big
            // View's Rename button / F2): type the new name, Enter
            // renames, Esc cancels and stays put — like the Delete
            // dialog in View.
            let mut go = self.rename_confirm_requested;
            self.rename_confirm_requested = false;
            let target0 = self.target_paths().first().cloned();
            egui::Window::new("Rename").collapsible(false).resizable(false).show(ctx, |ui| {
                let is_folder = target0.as_ref().map(|p| p.is_dir()).unwrap_or(false);
                if let Some(p) = &target0 {
                    ui.label(RichText::new(format!("Rename “{}”", p.file_name().unwrap_or_default().to_string_lossy())).color(TXT));
                }
                ui.label(RichText::new(if is_folder { "New folder name:" } else { "New name (without extension):" }).color(MUTED).size(12.0));
                let resp = ui.add(egui::TextEdit::singleline(&mut self.rename_text).desired_width(320.0));
                if self.rename_needs_focus && !resp.has_focus() {
                    resp.request_focus();
                    self.rename_needs_focus = false;
                }
                if !is_folder {
                    if let Some(p) = &target0 {
                        if let Some(ext) = p.extension() {
                            ui.label(RichText::new(format!("Extension .{} is kept — “{}”", ext.to_string_lossy(), format!("{}.{}", self.rename_text.trim(), ext.to_string_lossy()))).color(MUTED).size(12.0));
                        }
                    }
                }
                ui.label(RichText::new("Press Enter to rename, or Esc to cancel. For several files at once use Batch Rename…").color(MUTED).size(11.5));
                ui.horizontal(|ui| {
                    if ui.button("Rename  (Enter)").clicked() { go = true; }
                    if ui.button("Cancel  (Esc)").clicked() { self.show_rename = false; self.rename_needs_focus = true; }
                });
            });
            if go { self.show_rename = false; self.rename_needs_focus = true; let n = self.rename_text.clone(); self.rename_single_execute(&n); }
        }
        if self.show_bulk_rename {
            // The full Batch Rename wizard (attachments picture-27..29):
            // blue title bar, three tabs on the left, a live Preview on
            // the right, File name case under the tabs, and Start
            // Rename / Cancel / Help at the bottom right.
            if self.rn_settings != self.rn_prev_settings {
                self.rn_ext_confirmed = false;
                self.rn_prev_settings = self.rn_settings.clone();
            }
            if self.rn_targets.is_empty() { self.rn_targets = self.bulk_rename_targets(); }
            let targets = self.rn_targets.clone();
            // Paint first, enrich next frame: the frame the dialog
            // opens on uses only in-memory cached Photo rows (no disk
            // reads, no decodes), so the wizard appears immediately.
            // The header enrichment for any uncached targets runs on
            // the following frame (a repaint is requested below), by
            // which time the dialog is already on screen.
            if self.rn_info_cache_for == targets && !self.rn_info_enriched {
                self.rn_info_cache = self.rename_target_infos(&targets);
                self.rn_info_enriched = true;
            } else if self.rn_info_cache_for != targets {
                self.rn_info_cache = self.rename_target_infos_cheap(&targets);
                self.rn_info_cache_for = targets.clone();
                self.rn_info_enriched = false;
                ctx.request_repaint();
            }
            let infos = self.rn_info_cache.clone();
            let new_names = batch_rename_names(&infos, &self.rn_settings);
            // Conflicts: the same new name twice in one folder, or a
            // new name that already exists outside this rename set.
            // Memoised on (targets, new names, resolve setting): the
            // `exists()` stats run only when the preview actually
            // changes, not on every frame.
            let mut conflicts = vec![false; targets.len()];
            if !self.rn_settings.resolve_conflicts {
                if self.rn_conflict_targets == targets && self.rn_conflict_names == new_names && !self.rn_conflicts_resolve && self.rn_conflicts.len() == targets.len() {
                    conflicts = self.rn_conflicts.clone();
                } else {
                    let mut seen: HashMap<(String, String), usize> = HashMap::new();
                    for (i, name) in new_names.iter().enumerate() {
                        let parent = targets[i].parent().map(|p| p.display().to_string().to_lowercase()).unwrap_or_default();
                        let key = (parent.clone(), name.to_lowercase());
                        if let Some(&j) = seen.get(&key) { conflicts[i] = true; conflicts[j] = true; }
                        seen.insert(key, i);
                        let dst = targets[i].with_file_name(name);
                        if dst != targets[i] && dst.exists() && !targets.contains(&dst) { conflicts[i] = true; }
                    }
                    self.rn_conflict_targets = targets.clone();
                    self.rn_conflict_names = new_names.clone();
                    self.rn_conflicts = conflicts.clone();
                    self.rn_conflicts_resolve = false;
                }
            }
            let ext_changes = infos.iter().zip(new_names.iter()).any(|(info, name)| {
                let new_ext = if info.is_dir { String::new() } else { Path::new(name).extension().unwrap_or_default().to_string_lossy().to_string() };
                new_ext.to_lowercase() != info.ext.to_lowercase()
            });
            let mut go = self.rn_start_requested;
            self.rn_start_requested = false;
            let mut cancel = false;
            let ink = Color32::from_rgb(28, 28, 28);
            let ink_muted = Color32::from_rgb(80, 80, 80);
            let frame = egui::Frame::window(&ctx.style())
                .fill(Color32::from_rgb(240, 240, 240))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(140, 140, 140)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("Batch Rename")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .fixed_size(Vec2::new(892.0, 552.0))
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::light();
                    // blue title bar
                    egui::Frame::none().fill(Color32::from_rgb(0, 120, 215))
                        .inner_margin(egui::Margin::symmetric(12.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Batch Rename").color(Color32::WHITE).size(13.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(Color32::from_rgb(240, 240, 240))
                        .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.label(RichText::new("Set rename options").color(ink).size(14.5).strong());
                        ui.label(RichText::new("Use * to insert the original file name into the Template field.").color(ink).size(12.5));
                        ui.label(RichText::new("Use # to specify positions used by numeric or alphanumeric enumerator.").color(ink).size(12.5));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            // ----- left: tabs -----
                            ui.allocate_ui_with_layout(Vec2::new(400.0, 352.0), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                ui.horizontal(|ui| {
                                    for (tab, label) in [(RenameTab::Template, "Template"), (RenameTab::SearchReplace, "Search and Replace"), (RenameTab::Advanced, "Advanced Options")] {
                                        let sel = self.rn_tab == tab;
                                        let btn = egui::Button::new(RichText::new(label).color(ink).size(12.5))
                                            .fill(if sel { Color32::WHITE } else { Color32::from_rgb(222, 222, 222) })
                                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(170, 170, 170)))
                                            .min_size(Vec2::new(if tab == RenameTab::Template { 72.0 } else if tab == RenameTab::SearchReplace { 138.0 } else { 128.0 }, 26.0));
                                        if ui.add(btn).clicked() { self.rn_tab = tab; }
                                    }
                                });
                                egui::Frame::none().fill(Color32::from_rgb(247, 247, 247))
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(190, 190, 190)))
                                    .inner_margin(egui::Margin::same(10.0))
                                    .show(ui, |ui| {
                                    ui.allocate_ui_with_layout(Vec2::new(372.0, 252.0), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                        match self.rn_tab {
                                            RenameTab::Template => {
                                                ui.checkbox(&mut self.rn_settings.use_template, RichText::new("Use Template to rename files").color(ink).size(12.5));
                                                ui.add_space(4.0);
                                                ui.label(RichText::new("Template:").color(ink).size(12.5));
                                                ui.horizontal(|ui| {
                                                    let te = egui::TextEdit::singleline(&mut self.rn_settings.template).desired_width(258.0);
                                                    if self.rn_settings.use_template {
                                                        let out = te.show(ui);
                                                        if let Some(cr) = out.cursor_range {
                                                            self.rn_template_cursor = Some(cr.primary.ccursor.index);
                                                        }
                                                    } else {
                                                        ui.add_enabled(false, te);
                                                    }
                                                    ui.menu_button(RichText::new("Pick…").color(ink).size(12.5), |ui| {
                                                        for cand in ["*_##", "*_###", "Photo_###", "Holiday_###", "*(##)", "{YYYY}-{MM}-{DD}_*"] {
                                                            if ui.button(cand).clicked() { self.rn_settings.template = cand.to_string(); ui.close_menu(); }
                                                        }
                                                    });
                                                });
                                                if ui.add_enabled(self.rn_settings.use_template, egui::Button::new(RichText::new("Clear Templates").color(ink).size(12.5)).min_size(Vec2::new(150.0, 24.0))).clicked() {
                                                    self.rn_settings.template = "#".to_string();
                                                }
                                                ui.add_space(6.0);
                                                let r1 = ui.add_enabled(self.rn_settings.use_template, egui::RadioButton::new(!self.rn_settings.use_letters, RichText::new("Use numbers to replace #'s").color(ink).size(12.5)));
                                                if r1.clicked() { self.rn_settings.use_letters = false; }
                                                let r2 = ui.add_enabled(self.rn_settings.use_template, egui::RadioButton::new(self.rn_settings.use_letters, RichText::new("Use letters to replace #'s").color(ink).size(12.5)));
                                                if r2.clicked() { self.rn_settings.use_letters = true; }
                                                ui.add_space(6.0);
                                                ui.label(RichText::new("Start at").color(ink).size(12.5));
                                                ui.horizontal(|ui| {
                                                    let rf = ui.add_enabled(self.rn_settings.use_template, egui::RadioButton::new(self.rn_settings.start_fixed, RichText::new("Fixed value").color(ink).size(12.5)));
                                                    if rf.clicked() { self.rn_settings.start_fixed = true; }
                                                    ui.add_enabled(self.rn_settings.use_template && self.rn_settings.start_fixed, egui::DragValue::new(&mut self.rn_settings.fixed_start).clamp_range(0i64..=999999i64));
                                                });
                                                ui.horizontal(|ui| {
                                                    let ra = ui.add_enabled(self.rn_settings.use_template, egui::RadioButton::new(!self.rn_settings.start_fixed, RichText::new("Auto detect").color(ink).size(12.5)));
                                                    if ra.clicked() {
                                                        self.rn_settings.start_fixed = false;
                                                        if let Some(first) = targets.first() {
                                                            let stem = if first.is_dir() { first.file_name().unwrap_or_default().to_string_lossy().to_string() } else { first.file_stem().unwrap_or_default().to_string_lossy().to_string() };
                                                            self.rn_settings.auto_start = auto_detect_start(&stem, first_hash_run_len(&self.rn_settings.template));
                                                        }
                                                    }
                                                    ui.add_enabled(self.rn_settings.use_template && !self.rn_settings.start_fixed, egui::DragValue::new(&mut self.rn_settings.auto_start).clamp_range(0i64..=999999i64));
                                                });
                                                ui.add_space(6.0);
                                                ui.label(RichText::new("Insert metadata at the cursor position:").color(ink).size(12.5));
                                                // Choose Properties (pictures 31-41): the dark
                                                // EXIF/IPTC/File/Image property tree. OK inserts
                                                // the ticked properties at the Template cursor as
                                                // <Group:Property> tokens, e.g.
                                                // <Image Attributes:Height> by <Image Attributes:Width>.
                                                if ui.add_enabled(self.rn_settings.use_template, egui::Button::new(RichText::new("Insert Metadata...").color(ink).size(12.5)).min_size(Vec2::new(150.0, 24.0))).clicked() {
                                                    self.show_choose_props = true;
                                                }
                                                ui.label(RichText::new("e.g. <EXIF:Make>_<Image Attributes:Width>x<IPTC:Creator>").color(ink_muted).size(11.5));
                                            }
                                            RenameTab::SearchReplace => {
                                                ui.checkbox(&mut self.rn_settings.use_search, RichText::new("Use Search and Replace to rename files").color(ink).size(12.5));
                                                ui.label(RichText::new("Search and Replace is applied after Template").color(ink_muted).size(12.0));
                                                ui.add_space(6.0);
                                                ui.label(RichText::new("Search for:").color(ink).size(12.5));
                                                ui.add(egui::TextEdit::singleline(&mut self.rn_settings.search).desired_width(300.0));
                                                ui.add_space(10.0);
                                                ui.label(RichText::new("Replace with:").color(ink).size(12.5));
                                                ui.add(egui::TextEdit::singleline(&mut self.rn_settings.replace).desired_width(300.0));
                                                ui.add_space(10.0);
                                                ui.checkbox(&mut self.rn_settings.case_sensitive, RichText::new("Case sensitive").color(ink).size(12.5));
                                            }
                                            RenameTab::Advanced => {
                                                ui.checkbox(&mut self.rn_auto_close, RichText::new("Automatically close wizard when finished").color(ink).size(12.5));
                                                ui.checkbox(&mut self.rn_save_defaults, RichText::new("Save current settings as defaults").color(ink).size(12.5));
                                                ui.checkbox(&mut self.rn_warn_ext, RichText::new("Warn about extension changes").color(ink).size(12.5));
                                                ui.checkbox(&mut self.rn_settings.resolve_conflicts, RichText::new("Automatically resolve naming conflicts").color(ink).size(12.5));
                                                ui.add_space(6.0);
                                                ui.label(RichText::new("Naming conflicts — tick the last box and duplicate names get _1, _2…. Unticked, a conflicting file is skipped and the Preview marks it ⚠.").color(ink_muted).size(12.0));
                                            }
                                        }
                                    });
                                    });
                                ui.add_space(8.0);
                                ui.label(RichText::new("File name case:").color(ink).size(12.5));
                                if self.rn_case_force_open {
                                    // Staging (--batch-rename-case): hold the
                                    // dropdown open for a screenshot. The popup
                                    // id is the ComboBox button id (parent ui
                                    // persistent id for "rn_case") + "popup".
                                    let popup_id = ui.make_persistent_id(egui::Id::new("rn_case")).with("popup");
                                    ui.ctx().memory_mut(|m| m.open_popup(popup_id));
                                }
                                egui::ComboBox::from_id_source("rn_case")
                                    .selected_text(RichText::new(RENAME_CASE_LABELS[self.rn_settings.case_idx.min(6)]).color(ink).size(12.5))
                                    .width(380.0)
                                    .show_ui(ui, |ui| {
                                        // The open dropdown popup is drawn with the
                                        // app's dark global style (egui popup areas
                                        // take the context style, not this window's
                                        // light visuals), so painting the items on a
                                        // white frame behind them keeps the dark
                                        // text readable — black on dark grey was
                                        // unreadable in the person's sample.
                                        egui::Frame::none().fill(Color32::WHITE).show(ui, |ui| {
                                            for (i, label) in RENAME_CASE_LABELS.iter().enumerate() {
                                                if ui.selectable_label(self.rn_settings.case_idx == i, RichText::new(*label).color(ink).size(12.5)).clicked() {
                                                    self.rn_settings.case_idx = i;
                                                }
                                            }
                                        });
                                    });
                            });
                            // ----- right: preview -----
                            ui.add_space(10.0);
                            ui.allocate_ui_with_layout(Vec2::new(438.0, 352.0), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                ui.label(RichText::new("Preview").color(ink).size(12.5));
                                egui::Frame::none().fill(Color32::WHITE)
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(170, 170, 170)))
                                    .inner_margin(egui::Margin::same(8.0))
                                    .show(ui, |ui| {
                                    ui.allocate_ui_with_layout(Vec2::new(418.0, 322.0), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                        ui.horizontal(|ui| {
                                            ui.add_sized([185.0, 18.0], egui::Label::new(RichText::new("Current Name").color(ink_muted).size(12.0)));
                                            ui.label(RichText::new("New Name").color(ink_muted).size(12.0));
                                        });
                                        ui.separator();
                                        egui::ScrollArea::vertical().id_source("rn_preview").max_height(288.0).min_scrolled_height(285.0).show(ui, |ui| {
                                            if targets.is_empty() {
                                                ui.label(RichText::new("Select a photo or folder first — in the gallery, in the big View (F2), or in the Basket.").color(ink_muted).size(12.5));
                                            }
                                            for (i, p) in targets.iter().enumerate() {
                                                let cur = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                                                let newn = new_names.get(i).cloned().unwrap_or_default();
                                                ui.horizontal(|ui| {
                                                    ui.add_sized([185.0, 18.0], egui::Label::new(RichText::new(shorten(&cur, 28)).color(ink).size(12.5)));
                                                    ui.label(RichText::new(shorten(&newn, 30)).color(ink).size(12.5));
                                                    if conflicts.get(i).copied().unwrap_or(false) {
                                                        ui.label(RichText::new("⚠").color(Color32::from_rgb(200, 40, 40)).size(13.0)).on_hover_text("This new name is used twice, or already exists — it will be skipped unless “Automatically resolve naming conflicts” is ticked.");
                                                    }
                                                });
                                            }
                                        });
                                        // egui allocates only the space actually
                                        // used, so pad the box to its full
                                        // height (as in the person's pictures,
                                        // where the Preview stays tall with
                                        // empty space under the few rows).
                                        let used = (targets.len() as f32 * 22.0).min(285.0);
                                        ui.add_space((285.0 - used).max(0.0));
                                    });
                                    });
                                ui.label(RichText::new(format!("{} item(s) — the Preview updates as you type.", targets.len())).color(ink_muted).size(11.5));
                            });
                        });
                        if self.rn_warn_ext && ext_changes && self.rn_ext_confirmed {
                            ui.label(RichText::new("⚠ This will change some file extensions. Click Start Rename again to continue.").color(Color32::from_rgb(190, 30, 30)).size(12.5));
                        }
                        if self.rn_help_open {
                            egui::Frame::group(ui.style()).fill(Color32::from_rgb(247, 247, 247)).show(ui, |ui| {
                                ui.label(RichText::new("Template:  * = original name · each run of # = a number (or letter), padded to the run's width, e.g. Photo_### → Photo_001 · Insert Metadata... opens Choose Properties (EXIF, IPTC, File Properties and Image Attributes) and inserts the ticked properties at the cursor as <Group:Property>, e.g. <Image Attributes:Height> by <Image Attributes:Width> → 1080 by 1631 · {DateTaken}, {YYYY}, {MM}, {DD}, {Width}, {Height} also insert photo facts. Search and Replace runs after the Template, then the File name case. Enter starts the rename, Esc cancels.").color(ink).size(12.0));
                            });
                        }
                        ui.add_space(4.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Help").color(ink).size(13.0)).min_size(Vec2::new(96.0, 28.0))).clicked() { self.rn_help_open = !self.rn_help_open; }
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(ink).size(13.0)).min_size(Vec2::new(96.0, 28.0))).clicked() { cancel = true; }
                            if ui.add(egui::Button::new(RichText::new("Start Rename").color(ink).size(13.0).strong()).min_size(Vec2::new(124.0, 28.0))).clicked() { go = true; }
                        });
                    });
            });
            if cancel {
                self.show_bulk_rename = false;
                self.set_status("Batch rename cancelled".to_string());
            } else if go {
                if targets.is_empty() {
                    self.set_status("Select a photo or folder first, then open Batch Rename".to_string());
                } else if self.rn_warn_ext && ext_changes && !self.rn_ext_confirmed {
                    self.rn_ext_confirmed = true;
                    self.set_status("This will change some file extensions — click Start Rename again to continue".to_string());
                } else {
                    let settings = self.rn_settings.clone();
                    // Runs as a progress job; when it finishes it
                    // points the wizard at the new names (and closes
                    // the wizard if that option is ticked).
                    let _ = self.execute_batch_rename(targets.clone(), &settings);
                }
            }
        }
        if self.show_choose_props {
            // Choose Properties (pictures 31-41): the dark property
            // tree behind Batch Rename's "Insert Metadata...". Tick
            // one or more EXIF / IPTC / File Properties / Image
            // Attributes properties and OK inserts them at the
            // Template cursor as <Group:Property> tokens.
            let mut insert_ok = false;
            let mut cancel = false;
            let dark = Color32::from_rgb(43, 43, 43);
            let frame = egui::Frame::window(&ctx.style())
                .fill(dark)
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(110, 110, 110)))
                .inner_margin(egui::Margin::same(0.0));
            egui::Window::new("Choose Properties")
                .frame(frame)
                .title_bar(false).collapsible(false).resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    *ui.visuals_mut() = egui::Visuals::dark();
                    egui::Frame::none().fill(Color32::from_rgb(24, 24, 24))
                        .inner_margin(egui::Margin::symmetric(10.0, 6.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Choose Properties").color(Color32::WHITE).size(13.0));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let xbtn = egui::Button::new(RichText::new("×").color(Color32::WHITE).size(15.0))
                                    .fill(Color32::TRANSPARENT).min_size(Vec2::new(28.0, 20.0));
                                if ui.add(xbtn).clicked() { cancel = true; }
                            });
                        });
                    });
                    egui::Frame::none().fill(dark)
                        .inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
                        ui.set_width(400.0);
                        ui.label(RichText::new("Choose one or more properties:").color(TXT).size(12.5));
                        ui.add_space(4.0);
                        egui::Frame::none().fill(Color32::from_rgb(36, 36, 36))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 90)))
                            .inner_margin(egui::Margin::same(6.0)).show(ui, |ui| {
                            egui::ScrollArea::vertical().id_source("choose_props_tree").max_height(360.0).show(ui, |ui| {
                                for (gi, (group, tok, subs)) in METADATA_CATALOG.iter().enumerate() {
                                    let group_key = group.to_string();
                                    let group_expanded = self.props_expanded.contains(&group_key);
                                    let all_keys: Vec<String> = subs.iter().flat_map(|(_, props)| props.iter().map(|p| format!("{}|{}", tok, p))).collect();
                                    let mut group_checked = !all_keys.is_empty() && all_keys.iter().all(|k| self.chosen_props.contains(k));
                                    ui.horizontal(|ui| {
                                        let arrow = if group_expanded { "▼" } else { "▶" };
                                        if ui.add(egui::Button::new(RichText::new(arrow).color(MUTED).size(10.0)).min_size(Vec2::new(20.0, 18.0))).clicked() {
                                            if group_expanded { self.props_expanded.remove(&group_key); } else { self.props_expanded.insert(group_key.clone()); }
                                        }
                                        let resp = ui.checkbox(&mut group_checked, RichText::new(*group).color(TXT).size(12.5).strong());
                                        if resp.changed() {
                                            for k in &all_keys {
                                                if group_checked { self.chosen_props.insert(k.clone()); } else { self.chosen_props.remove(k); }
                                            }
                                        }
                                    });
                                    if group_expanded {
                                        ui.indent(egui::Id::new(format!("meta_subs_{}", gi)), |ui| {
                                            *ui.visuals_mut() = egui::Visuals::dark();
                                            for (sub, props) in *subs {
                                                let flat = subs.len() == 1 && *sub == *group;
                                                let sub_key = format!("{}|{}", group, sub);
                                                let sub_expanded = flat || self.props_expanded.contains(&sub_key);
                                                if !flat {
                                                    ui.horizontal(|ui| {
                                                        let arrow = if sub_expanded { "▼" } else { "▶" };
                                                        if ui.add(egui::Button::new(RichText::new(arrow).color(MUTED).size(10.0)).min_size(Vec2::new(20.0, 18.0))).clicked() {
                                                            if sub_expanded { self.props_expanded.remove(&sub_key); } else { self.props_expanded.insert(sub_key.clone()); }
                                                        }
                                                        ui.label(RichText::new(*sub).color(TXT).size(12.5));
                                                    });
                                                }
                                                if sub_expanded {
                                                    if props.is_empty() {
                                                        ui.horizontal(|ui| {
                                                            ui.add_space(24.0);
                                                            ui.label(RichText::new("(not read from photos)").color(MUTED).size(11.5));
                                                        });
                                                    }
                                                    for prop in *props {
                                                        let key = format!("{}|{}", tok, prop);
                                                        let mut checked = self.chosen_props.contains(&key);
                                                        ui.horizontal(|ui| {
                                                            ui.add_space(24.0);
                                                            let resp = ui.checkbox(&mut checked, RichText::new(*prop).color(TXT).size(12.5));
                                                            if resp.changed() {
                                                                if checked { self.chosen_props.insert(key.clone()); } else { self.chosen_props.remove(&key); }
                                                            }
                                                        });
                                                    }
                                                }
                                            }
                                        });
                                    }
                                }
                            });
                        });
                        ui.add_space(6.0);
                        let ordered = chosen_property_order(&self.chosen_props);
                        let will_insert: Vec<String> = ordered.iter().map(|(g, p)| format!("<{}:{}>", g, p)).collect();
                        let preview = if will_insert.is_empty() { "Tick a property above, then OK inserts it into the Template.".to_string() } else { format!("Will insert: {}", will_insert.join("")) };
                        ui.label(RichText::new(shorten(&preview, 72)).color(MUTED).size(11.5));
                        ui.add_space(4.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Cancel").color(TXT).size(12.5)).min_size(Vec2::new(96.0, 26.0))).clicked() { cancel = true; }
                            let ok_btn = egui::Button::new(RichText::new("OK").color(Color32::WHITE).size(12.5).strong()).min_size(Vec2::new(96.0, 26.0));
                            if ui.add_enabled(!self.chosen_props.is_empty(), ok_btn).clicked() { insert_ok = true; }
                        });
                    });
                });
            if insert_ok {
                let ordered = chosen_property_order(&self.chosen_props);
                let insert_text: String = ordered.iter().map(|(g, p)| format!("<{}:{}>", g, p)).collect();
                if !insert_text.is_empty() {
                    let cursor = self.rn_template_cursor;
                    let template = &mut self.rn_settings.template;
                    match cursor {
                        Some(idx) if idx <= template.chars().count() => {
                            let byte = template.char_indices().nth(idx).map(|(b, _)| b).unwrap_or(template.len());
                            template.insert_str(byte, &insert_text);
                            self.rn_template_cursor = Some(idx + insert_text.chars().count());
                        }
                        _ => template.push_str(&insert_text),
                    }
                }
                self.chosen_props.clear();
                self.show_choose_props = false;
            }
            if cancel {
                self.chosen_props.clear();
                self.show_choose_props = false;
            }
        }
        if self.show_delete {
            let targets = self.target_paths();
            let mut go = false;
            let mut cancel = false;
            egui::Window::new("Delete").collapsible(false).resizable(false).show(ctx, |ui| {
                let what = if targets.iter().any(|p| p.is_dir()) { "item(s) — a folder is deleted with everything inside it" } else { "image(s)" };
                ui.label(RichText::new(format!("Delete {} {} permanently?", targets.len(), what)).color(TXT));
                for p in targets.iter().take(5) { ui.label(RichText::new(p.file_name().unwrap_or_default().to_string_lossy()).color(MUTED).size(11.5)); }
                ui.label(RichText::new("Press Enter to delete, or Esc to cancel.").color(MUTED).size(11.5));
                ui.horizontal(|ui| {
                    if ui.button("Delete  (Enter)").clicked() { go = true; }
                    if ui.button("Cancel  (Esc)").clicked() { cancel = true; }
                });
            });
            if go { self.confirm_delete(); }
            if cancel { self.cancel_delete(); }
        }
        if self.show_props {
            let folder_prop = self.selected_folders.first().cloned();
            let idx = self.current_photo();
            egui::Window::new("Properties").collapsible(false).resizable(false).show(ctx, |ui| {
                if let Some(fp) = &folder_prop {
                    ui.label(RichText::new(fp.file_name().unwrap_or_default().to_string_lossy().to_string()).color(TXT).strong());
                    let (n_items, n_photos) = fs::read_dir(fp).map(|rd| {
                        // Description sidecars are part of their
                        // photo, not items of their own: not counted.
                        let paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                        let stems: HashSet<String> = paths
                            .iter()
                            .filter(|p| is_image(p))
                            .map(|p| descriptions::sidecar_stem_key(p))
                            .collect();
                        let mut a = 0usize; let mut b = 0usize;
                        for p in &paths {
                            if descriptions::is_description_of(p, &stems) { continue; }
                            a += 1;
                            if is_image(p) { b += 1; }
                        }
                        (a, b)
                    }).unwrap_or((0, 0));
                    let modified = fs::metadata(fp).and_then(|m| m.modified()).ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| fmt_date(d.as_secs())).unwrap_or_else(|| "—".to_string());
                    for (k, v) in [
                        ("Type".to_string(), "Folder".to_string()),
                        ("Contents".to_string(), format!("{} item(s), {} image(s)", n_items, n_photos)),
                        ("Modified".to_string(), modified),
                        ("Location".to_string(), fp.display().to_string()),
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("{}:", k)).color(MUTED).size(12.0));
                            ui.label(RichText::new(v).color(TXT).size(12.0));
                        });
                    }
                    ui.label(RichText::new("Double-click this folder in the list to open it.").color(MUTED).size(11.5));
                } else if let Some(i) = idx {
                    if let Some(p) = self.photos.get(i) {
                        let p = p.clone();
                        ui.label(RichText::new(p.name.clone()).color(TXT).strong());
                        let score_label = |s: Option<i64>| match s {
                            Some(0) => "Tagged (no score)".to_string(),
                            Some(n) => n.to_string(),
                            None => "—".to_string(),
                        };
                        for (k, v) in [
                            ("Type", p.type_label()),
                            ("Size", fmt_size(p.size)),
                            ("Dimensions", if p.width > 0 { format!("{} × {} px", p.width, p.height) } else { "—".into() }),
                            ("Date taken", fmt_date(p.taken)),
                            ("Modified", fmt_date(p.modified)),
                            ("GPS", p.gps.map(|(la, lo)| format!("{:.5}, {:.5}", la, lo)).unwrap_or_else(|| "Not in photo".into())),
                            ("Folder", p.folder().display().to_string()),
                            ("Blurry", score_label(p.blurry)),
                            ("Subjectless", score_label(p.subjectless)),
                        ] {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{}:", k)).color(MUTED).size(12.0));
                                ui.label(RichText::new(v).color(TXT).size(12.0));
                            });
                        }
                        // Metadata found in the photo (EXIF + IPTC) —
                        // the same values Batch Rename templates can
                        // insert with <Group:Property> tokens.
                        ui.add_space(4.0);
                        ui.label(RichText::new("Metadata (EXIF / IPTC in this photo)").color(MUTED).size(12.0).strong());
                        egui::ScrollArea::vertical().id_source("photo_meta").max_height(200.0).show(ui, |ui| {
                            ui.set_width(420.0);
                            let mut entries: Vec<(&String, &String)> = p.meta.iter().filter(|(_, v)| !v.trim().is_empty()).collect();
                            entries.sort_by(|a, b| a.0.cmp(b.0));
                            if entries.is_empty() {
                                ui.label(RichText::new("No EXIF or IPTC metadata in this photo.").color(MUTED).size(12.0));
                            }
                            for (k, v) in entries {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(format!("{}:", k)).color(MUTED).size(11.5));
                                    ui.label(RichText::new(v.clone()).color(TXT).size(11.5));
                                });
                            }
                        });
                        // The photo's description: its
                        // Bulk-Photo-Descriptor sidecar text file
                        // when there is one (named, with the quality
                        // scores its tags carry), else the embedded
                        // IPTC/EXIF description.
                        let body = clean_description(&p);
                        if !p.description.trim().is_empty() || p.blurry.is_some() || p.subjectless.is_some() {
                            ui.add_space(6.0);
                            match descriptions::find_sidecar(&p.path) {
                                Some(sidecar) => {
                                    let sname = sidecar.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                                    ui.label(RichText::new(format!("Description ({})", sname)).color(MUTED).size(12.0).strong());
                                }
                                None => {
                                    ui.label(RichText::new("Description (in this photo)").color(MUTED).size(12.0).strong());
                                }
                            }
                            let badges = self.visible_quality_badges(&p);
                            if !badges.is_empty() {
                                ui.label(
                                    RichText::new(badges.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("  ·  "))
                                        .color(Color32::from_rgb(232, 170, 120))
                                        .size(12.0),
                                );
                            }
                            egui::ScrollArea::vertical().id_source("photo_desc").max_height(180.0).show(ui, |ui| {
                                ui.set_width(420.0);
                                if body.trim().is_empty() {
                                    ui.label(RichText::new("(tags only — no description text)").color(MUTED).size(12.0));
                                } else {
                                    ui.label(RichText::new(body).color(TXT).size(12.0));
                                }
                            });
                        }
                    }
                } else { ui.label(RichText::new("No image selected").color(MUTED)); }
                if ui.button("Close").clicked() { self.show_props = false; }
            });
        }
        if self.show_zoom_to {
            // Zoom To... (Z / Zoom menu): an explicit percentage.
            let mut apply_pct: Option<f32> = None;
            let mut cancel = false;
            let mut invalid = false;
            let enter_pressed = ctx.input(|i| i.key_pressed(egui::Key::Enter));
            egui::Window::new("Zoom To").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(RichText::new("Zoom to (percent):").color(TXT));
                ui.horizontal(|ui| {
                    let resp = ui.text_edit_singleline(&mut self.zoom_to_text);
                    if self.zoom_to_focus { resp.request_focus(); self.zoom_to_focus = false; }
                    ui.label(RichText::new("%").color(MUTED));
                });
                ui.horizontal(|ui| {
                    for p in [25, 50, 100, 200] {
                        if ui.button(format!("{}%", p)).clicked() { self.zoom_to_text = p.to_string(); }
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("Zoom").clicked() || enter_pressed {
                        let txt = self.zoom_to_text.trim().trim_end_matches('%').trim();
                        match txt.parse::<f32>() {
                            Ok(v) if v > 0.0 => apply_pct = Some(v.clamp(1.0, 2000.0)),
                            _ => invalid = true,
                        }
                    }
                    if ui.button("Cancel").clicked() { cancel = true; }
                });
            });
            if invalid { self.set_status("Zoom To: type a percentage like 150".to_string()); }
            if cancel { self.show_zoom_to = false; }
            if let Some(pct) = apply_pct {
                self.show_zoom_to = false;
                self.view_zoom_mode = ZoomMode::Custom;
                self.view_zoom = Some((pct / 100.0).clamp(0.01, 20.0));
                self.set_status(format!("Zoom {}%", pct.round() as i32));
            }
        }
        if self.walkthrough_open {
            let steps = [
                ("1. Gallery (Manage)", "This is the folder view. Double-click a photo (or press Enter) to open it big — Enter or double-click again there returns here. A yellow folder needs two clicks to open: click it once to select it (Delete, Move… and Rename then act on that folder), and double-click to go inside. In the big view, the mouse wheel moves to the next/previous photo; Num + / Num - step zoom through 1%, 2%, 3%, 5%, 7%, 10%, 15%, 20%, 30%, 50%, 70%, 100%, 150%, 200%, 300%, 500%, 700%, 1000%, 2000%, / is full size, Num * fits the image, Alt+Right/Alt+Down fit width/height, Z opens Zoom To, Ctrl+Num / (Zoom Lock) keeps the same % on the next photo and L (Pan Lock) keeps the same pan offset (see the Zoom submenu on the right-click menu). The folder tree on the left ends with This PC listing your drives. In the path bar above the pictures, the › after any folder pops up that folder's subfolders (the drives for This PC), and clicking the empty space right of the last folder turns the bar into a text box where you can type, copy or paste a whole path — Enter opens it, Esc cancels."),
                ("2. Basket", "Select photos, then press Ctrl+B to put them in the basket at the bottom. Alt+X takes the selection back out. For bulk move, copy, rename and convert of the basket pictures, right-click a basket picture (or use the small menu at the right of the Basket header)."),
                ("3. Photo tools", "Right-click any photo for Rotate, Flip / Mirror, Resize, Convert format, Duplicate, Delete and Rename. Sorting is in the Sort menu above the grid. In the big view, Delete (Del) asks first: press Enter to delete the photo (the next one takes its place), or Esc to cancel and stay on it."),
                ("4. Map", "Selected photos (blue pins), basket photos (orange pins) and the rest of the folder (grey) are plotted on real OpenStreetMap tiles at each photo's exact GPS (the first view needs an internet connection; tiles are then cached). Drag to pan, scroll to zoom, click a pin and press Enter to view it."),
                ("5. Timeline", "The same photos laid out in time order. Drag the slider or press Play to move through them."),
            ];
            let step = self.walkthrough_step.min(steps.len() - 1);
            egui::Window::new("Walkthrough").anchor(egui::Align2::RIGHT_TOP, egui::vec2(-18.0, 90.0)).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.set_width(300.0);
                ui.label(RichText::new(steps[step].0).size(16.0).strong().color(TXT));
                ui.add_space(6.0);
                ui.label(RichText::new(steps[step].1).color(TXT));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Close").clicked() { self.walkthrough_open = false; }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if step + 1 < steps.len() {
                            if ui.button("Next").clicked() {
                                self.walkthrough_step = step + 1;
                                self.mode = match self.walkthrough_step {
                                    3 => Mode::Map,
                                    4 => Mode::Timeline,
                                    1 => Mode::Manage,
                                    _ => Mode::Manage,
                                };
                            }
                        } else if ui.button("Finish").clicked() { self.walkthrough_open = false; }
                    });
                });
            });
        }
        // The name-clash question (Replace/Skip/Cancel) while a
        // paste/copy/move is paused mid-progress at a clash,
        // then the right-drag Copy/Move choice, then the
        // long-operation progress box last so it draws on top of
        // every other dialog (it hides itself while a clash
        // dialog is up); it dismisses itself when done.
        self.paste_conflict_window(ctx);
        self.drop_choice_menu(ctx);
        self.op_progress_window(ctx);
    }

    fn handle_keys(&mut self, ctx: &Context) {
        // Windows backstop, polled every frame (even while a modal
        // dialog is open, so an edge spent behind a dialog cannot
        // latch and fire later): egui-winit turns a real Ctrl+C/X/V
        // into Event::Copy/Cut/Paste with NO Key event, and into
        // nothing at all for a paste when the clipboard holds files
        // but no text — which is why Ctrl+C "did nothing" from the
        // thumbnails while the right-click Copy menu worked. The
        // copy/cut/paste events are recognised below as well; the
        // poll covers the paste case the events miss.
        let polled = polled_ctrl_letter_edges(&mut self.clip_key_prev);
        let (ctrl_b, alt_x, ctrl_c, ctrl_v, ctrl_x, ctrl_o, ctrl_j, ctrl_r,
             enter, escape, del, f2, fkey, left, right, alt_enter, alt_c, alt_m,
             zoom_in_key, zoom_out_key, slash_key, ctrl_slash, alt_right, alt_down,
             z_key, l_key, star_text, plus_text, ctrl_alt_f, ctrl_a,
             copy_ev, cut_ev, paste_ev) = ctx.input(|i| {
            let m = i.modifiers;
            // egui merges numpad and main-row punctuation into logical
            // keys: NumPadAdd is Plus, NumPadSubtract is Minus and
            // NumPadDivide is Slash — so the person's Num + / Num - /
            // Ctrl+Num / shortcuts arrive as these keys. Num * has no
            // egui key at all (NumPadMultiply is unmapped), so it is
            // detected as the "*" text character it produces; the main
            // "+" (Shift+Equals) likewise arrives as text.
            let has_text = |needle: &str| {
                i.events.iter().any(|e| matches!(e, egui::Event::Text(t) if t == needle))
            };
            (
                m.ctrl && i.key_pressed(egui::Key::B),
                m.alt && i.key_pressed(egui::Key::X),
                m.ctrl && i.key_pressed(egui::Key::C),
                m.ctrl && i.key_pressed(egui::Key::V),
                m.ctrl && i.key_pressed(egui::Key::X),
                m.ctrl && i.key_pressed(egui::Key::O),
                m.ctrl && i.key_pressed(egui::Key::J),
                m.ctrl && i.key_pressed(egui::Key::R),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::F2),
                i.key_pressed(egui::Key::F),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                m.alt && i.key_pressed(egui::Key::Enter),
                m.alt && i.key_pressed(egui::Key::C),
                m.alt && i.key_pressed(egui::Key::M),
                i.key_pressed(egui::Key::Plus) || has_text("+"),
                i.key_pressed(egui::Key::Minus),
                i.key_pressed(egui::Key::Slash),
                m.ctrl && i.key_pressed(egui::Key::Slash),
                m.alt && i.key_pressed(egui::Key::ArrowRight),
                m.alt && i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::Z),
                i.key_pressed(egui::Key::L),
                has_text("*"),
                has_text("+"),
                m.ctrl && m.alt && i.key_pressed(egui::Key::F),
                m.ctrl && i.key_pressed(egui::Key::A),
                // The events egui-winit actually delivers for a real
                // Ctrl+C / Ctrl+X / Ctrl+V (see polled above): on
                // Windows the Key events for these three chords
                // never arrive, only these do. A focused text box
                // still gets its own copy/cut/paste below, because
                // the typing guard returns before they are used.
                i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                i.events.iter().any(|e| matches!(e, egui::Event::Cut)),
                i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))),
            )
        });
        let ctrl_c = ctrl_c || copy_ev || polled[0];
        let ctrl_v = ctrl_v || paste_ev || polled[1];
        let ctrl_x = ctrl_x || cut_ev || polled[2];
        let _ = plus_text; // folded into zoom_in_key above
        // The Delete confirmation is modal: while it is open, Enter
        // accepts (deletes) and Esc cancels — in the big View as well as
        // in the gallery. This must run before every other shortcut,
        // because the usual Enter/Esc handling below would otherwise
        // leave the View (Enter) or close the dialog AND leave the View
        // (Esc) instead of confirming/cancelling the delete. While the
        // dialog is open no other shortcut acts either.
        if self.show_delete {
            if enter { self.confirm_delete(); }
            else if escape { self.cancel_delete(); }
            return;
        }
        // The paste/copy/move name-clash question is modal too:
        // Esc cancels the rest of the transfer (the files already
        // done before this clash stay done) and no other
        // shortcut fires behind it.
        if self.paste_conflict.is_some() {
            if escape { self.cancel_paste_conflict(); }
            return;
        }
        // Same for the Resize "Overwrite existing = Ask" question.
        if self.resize_pending.is_some() {
            if escape {
                self.resize_pending = None;
                self.set_status("Resize cancelled — no files were changed".to_string());
            }
            return;
        }
        // The rename dialogs are modal too: Enter confirms (single
        // Rename renames the one file — in the big View that is the
        // photo on screen; Batch Rename starts the rename) and Esc
        // cancels, instead of the usual Enter/Esc leaving the View.
        if self.show_choose_props {
            // Esc closes only Choose Properties (back to the Template
            // tab it was opened from); Enter does nothing there.
            if escape { self.show_choose_props = false; self.chosen_props.clear(); }
            return;
        }
        if self.show_bulk_rename {
            if enter { self.rn_start_requested = true; }
            else if escape { self.show_bulk_rename = false; self.set_status("Batch rename cancelled".to_string()); }
            return;
        }
        if self.show_rename {
            if enter { self.rename_confirm_requested = true; }
            else if escape { self.show_rename = false; self.rename_needs_focus = true; self.set_status("Rename cancelled".to_string()); }
            return;
        }
        // The Convert dialogs are modal too: Esc closes only the
        // topmost one (JPEG/PNG Options restores its snapshot, like
        // its Cancel button), and no gallery shortcut fires behind
        // them. The Ask overwrite question has no keyboard answer.
        if self.show_convert_jpeg || self.show_convert_png {
            if escape {
                self.convert = self.convert_before.clone();
                self.show_convert_jpeg = false;
                self.show_convert_png = false;
            }
            return;
        }
        if self.show_convert_generic {
            if escape { self.show_convert_generic = false; }
            return;
        }
        if self.show_jpeg_options || self.show_resize_png_options {
            if escape {
                self.resize_options = self.resize_format_before.clone();
                self.show_jpeg_options = false;
                self.show_resize_png_options = false;
            }
            return;
        }
        if self.show_resize_format_generic {
            if escape { self.show_resize_format_generic = false; }
            return;
        }
        if self.show_resize_options {
            if escape {
                self.resize_options = self.resize_options_before.clone();
                self.show_resize_options = false;
            }
            return;
        }
        if self.show_resize {
            if escape {
                self.show_resize = false;
                self.show_resize_options = false;
                self.resize_done_msg.clear();
            }
            return;
        }
        if self.convert_pending.is_some() {
            if escape { self.convert_pending = None; }
            return;
        }
        if self.show_convert {
            if escape {
                self.show_convert = false;
                self.convert_done_msg.clear();
            }
            return;
        }
        // While the breadcrumb path box is being edited, ordinary
        // shortcuts must not fire: Delete/Ctrl+B/arrows are text keys
        // there, and Enter/Esc belong to the path box itself (it
        // handles them in breadcrumb_bar).
        if self.path_editing { return; }
        // Ignore shortcuts while typing in a text box (the search
        // box, Zoom To…) — but ONLY a text box. The old test ("any
        // widget has keyboard focus") was the person's "Ctrl+C /
        // Ctrl+V does nothing in the manage view": every clickable
        // tile/button grabs focus when clicked (Sense::click is
        // focusable), so after clicking a photo the shortcuts were
        // swallowed as if the person were typing. text_edit_focused
        // asks egui whether the focused widget is a TextEdit (it
        // has stored TextEditState), so file shortcuts work after
        // any ordinary click.
        let typing = text_edit_focused(ctx);
        if ctrl_b { self.add_selected_to_basket(); }
        if alt_x { self.remove_selected_from_basket(); }
        if typing { return; }
        // Face shortcuts in the viewer (Tab cycles faces, Enter
        // confirms the selected suggestion, Ctrl+Z undoes the last
        // face change) — faces.rs design 11.1.
        if self.face_shortcut(ctx) { return; }
        if ctrl_c { let t = self.target_paths(); self.set_file_clipboard(t, false); }
        if ctrl_v { self.paste_clipboard(); }
        if ctrl_x { let t = self.target_paths(); self.set_file_clipboard(t, true); }
        if ctrl_a && self.mode == Mode::Manage { self.select_all(); }
        if ctrl_o { if let Some(p) = rfd::FileDialog::new().pick_folder() { self.navigate_to(p); } }
        if ctrl_j { self.rotate_selected(true); }
        if ctrl_r { self.open_resize(); }
        if ctrl_alt_f { self.open_convert(false); }
        if alt_c { let t = self.target_paths(); self.copy_to_folder(t); }
        if alt_m { let t = self.target_paths(); self.move_to_folder(t); }
        if alt_enter { self.show_props = true; }
        if fkey && !typing && !ctrl_alt_f { self.fullscreen = !self.fullscreen; ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen)); }
        if del { self.show_delete = true; }
        if f2 { self.open_rename(); }
        // Zoom keys (single-image View only — the person's list):
        //   Num + / Num -  zoom in/out        /        full size (100%)
        //   Num *          fit image          Alt+Right fit width
        //   Alt+Down       fit height         Z        Zoom To...
        //   Ctrl+Num /     Zoom Lock          L        Pan Lock
        // Alt+Right/Down must win over the plain arrow stepping below.
        let mut zoom_arrow_used = false;
        if self.mode == Mode::View {
            if ctrl_slash {
                self.zoom_lock = !self.zoom_lock;
                self.set_status(if self.zoom_lock { "Zoom Lock on — the next photo keeps this %" } else { "Zoom Lock off" }.to_string());
            } else if alt_right {
                self.view_zoom_mode = ZoomMode::FitWidth; zoom_arrow_used = true;
            } else if alt_down {
                self.view_zoom_mode = ZoomMode::FitHeight; zoom_arrow_used = true;
            } else if zoom_in_key {
                self.view_zoom_mode = ZoomMode::Custom;
                self.view_zoom = Some(zoom_step_in(self.view_effective_zoom));
            } else if zoom_out_key {
                self.view_zoom_mode = ZoomMode::Custom;
                self.view_zoom = Some(zoom_step_out(self.view_effective_zoom));
            } else if star_text {
                self.view_zoom_mode = ZoomMode::FitImage; self.view_zoom = None; self.view_pan = Vec2::ZERO;
            } else if slash_key {
                self.view_zoom_mode = ZoomMode::FullSize; self.view_zoom = Some(1.0);
            } else if z_key {
                self.zoom_to_text = view_percent(self.view_effective_zoom).to_string();
                self.zoom_to_focus = true;
                self.show_zoom_to = true;
            } else if l_key {
                self.pan_lock = !self.pan_lock;
                self.set_status(if self.pan_lock { "Pan Lock on — the next photo keeps this pan offset" } else { "Pan Lock off" }.to_string());
            }
        }
        if left {
            match self.mode {
                Mode::View => self.step_photo(-1),
                Mode::Timeline => { self.tl_index = self.tl_index.saturating_sub(1); }
                _ => self.step_photo(-1),
            }
        }
        if right && !zoom_arrow_used {
            match self.mode {
                Mode::View => self.step_photo(1),
                Mode::Timeline => { let n = self.timeline_items_len(); self.tl_index = (self.tl_index + 1).min(n.saturating_sub(1)); }
                _ => self.step_photo(1),
            }
        }
        if enter {
            match self.mode {
                Mode::Manage => {
                    // Enter opens whatever is selected: a folder selected by a
                    // single click goes into the folder; a photo goes to View.
                    if let Some(f) = self.selected_folders.first().cloned() {
                        self.navigate_to(f);
                    } else if let Some(i) = self.current_photo() { self.open_in_view(i); }
                }
                Mode::Map | Mode::Timeline | Mode::People => {
                    if let Some(i) = self.current_photo() { self.open_in_view(i); }
                }
                Mode::View => { self.mode = Mode::Manage; }
            }
        }
        if escape {
            self.show_resize = false; self.show_convert = false; self.show_bulk_rename = false;
            self.show_resize_options = false; self.show_jpeg_options = false; self.show_resize_png_options = false; self.show_resize_format_generic = false; self.show_choose_props = false; self.show_cache_maintenance = false;
            self.show_convert_jpeg = false; self.show_convert_png = false; self.show_convert_generic = false; self.convert_pending = None;
            self.show_rename = false; self.show_props = false; self.show_delete = false; self.show_zoom_to = false;
            if self.slideshow { self.slideshow = false; }
            else if self.mode != Mode::Manage { self.mode = Mode::Manage; }
            if self.fullscreen { self.fullscreen = false; ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false)); }
        }
    }
    fn timeline_items_len(&self) -> usize { self.timeline_items().len() }
}

#[derive(Clone, Copy, PartialEq)]
enum MapKind { Selected, Basket, Folder }

impl eframe::App for ImageApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        // Drop targets are re-registered by this frame's drawing
        // (tree rows, breadcrumb chips, gallery tiles/blank).
        self.drop_targets.clear();
        // Background folder load: fold in whatever the loader thread
        // has sent since the last frame, and keep repainting while
        // it runs so the folder fills in progressively (and the
        // window stays responsive) instead of arriving all at once.
        self.poll_folder_load();
        // Background convert worker: fold in its progress/finish
        // events so the box paints while it encodes.
        self.poll_convert_worker();
        // Face indexing worker: fold in progress/finish (faces.rs).
        self.face_poll(ctx);
        self.publish_control_snapshot();
        if self.folder_loading {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        // Long-operation jobs (rotate, resize, convert…) advance at
        // the END of update (step_op_job_after_paint below), after
        // this frame has been drawn — stepping at the top, as before,
        // decoded the first file before the launching menu could be
        // seen dismissed or the progress box centred. Here we only
        // keep the frames coming while a job/box is alive.
        if self.op_job.is_some() || self.op_progress.is_some() || self.convert_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        self.handle_keys(ctx);
        if self.screenshot_path.is_some() && !self.screenshot_requested {
            self.frames += 1;
            // Wait (up to a generous cap) until the pictures on screen have
            // their sharp thumbnails, not just the first ~120 frames: the
            // two-pass loader first shows every visible tile's quick
            // preview and only then re-renders hi-res replacements, so a
            // fixed frame count could snap the picture mid-pass-2 while
            // tiles were still on their fast low-resolution previews.
            let visible_sharp = self.visible_thumbnails.iter().all(|p| self.thumbnails.is_refined(p));
            // Folder-tile pictures are done when their small final
            // preview is showing — they are never refined, so the
            // screenshot must not wait for hi-res versions of them.
            let folder_previews_done = self.visible_folder_thumbnails.iter().all(|p| self.thumbnails.has_folder_preview(p));
            // In Map mode also wait until the OSM tiles on screen have
            // arrived (or failed), so a screenshot never shows the plain
            // "loading" background instead of the real map.
            let map_tiles_done = self.mode != Mode::Map || self.map_needed_tiles.iter().all(|k| self.map_tiles.contains_key(k) || self.tile_failed.contains(k));
            if (self.frames >= 120 && visible_sharp && folder_previews_done && map_tiles_done) || self.frames >= 900 {
                if !visible_sharp || !folder_previews_done {
                    let pending: Vec<String> = self.visible_thumbnails.iter().filter(|p| !self.thumbnails.is_refined(p)).map(|p| format!("{} (in_all={})", p.display(), self.photos.iter().any(|ph| ph.path == *p))).collect();
                    let folder_pending: Vec<String> = self.visible_folder_thumbnails.iter().filter(|p| !self.thumbnails.has_folder_preview(p)).map(|p| p.display().to_string()).collect();
                    eprintln!("screenshot: frame cap hit, unrefined visible: {:?}; unfinished folder previews: {:?}", pending, folder_pending);
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
                self.screenshot_requested = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
        }
        for event in ctx.input(|i| i.raw.events.clone()) {
            if let egui::Event::Screenshot { image, .. } = event {
                if let Some(path) = &self.screenshot_path {
                    if let Some(par) = path.parent() { let _ = fs::create_dir_all(par); }
                    let rgba = image.as_raw();
                    let size = image.size;
                    let _ = image::save_buffer(path, rgba, size[0] as u32, size[1] as u32, image::ColorType::Rgba8);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        self.top_bar(ctx);
        self.tab_row(ctx);
        let show_basket = self.mode != Mode::View;
        self.bottom_bar(ctx, show_basket);
        self.left_pane(ctx);
        egui::CentralPanel::default().frame(egui::Frame::none().fill(if self.mode == Mode::View { Color32::from_rgb(17, 17, 17) } else { PANEL_BG })).show(ctx, |ui| {
            match self.mode {
                Mode::Manage => self.gallery(ui),
                Mode::View => self.view_mode(ui, ctx),
                Mode::Map => self.map_view(ui),
                Mode::Timeline => self.timeline_view(ui, ctx),
                Mode::People => self.people_view(ui, ctx),
            }
        });
        if self.mode != Mode::Manage {
            self.visible_thumbnails.clear();
            self.visible_folder_thumbnails.clear();
        }
        // Regular track: every photo in this folder (+ basket). Folder
        // track (separate, small/final only, never refined): the preview
        // pictures inside subfolder tiles. Keeping them out of `all` is
        // what stops the loader rendering hi-res thumbs for them.
        let mut all: Vec<PathBuf> = self.photos.iter().map(|p| p.path.clone()).collect();
        for p in &self.basket { if !all.contains(p) { all.push(p.clone()); } }
        let mut folder_all: Vec<PathBuf> = Vec::new();
        for v in self.folder_previews.values() { for p in v { if !folder_all.contains(p) { folder_all.push(p.clone()); } } }
        self.thumbnails.update(ctx, &all, &self.visible_thumbnails.clone(), &folder_all, &self.visible_folder_thumbnails.clone(), self.display_box_pts, self.folder_box_pts);
        self.dialogs(ctx);
        // Right-button drag release (over a folder -> the choice
        // menu) and the drag ghost label; a finished primary drag
        // that landed nowhere forgets its paths.
        self.finish_right_drag(ctx);
        // A staged drag (--drag-copy-demo/--drag-move-demo) has no
        // real button down; keep its payload so the photographed
        // cursor survives until the screenshot is taken.
        if self.drag_demo_copy.is_none() && self.dragging_paths.is_some() && !ctx.input(|i| i.pointer.any_down()) {
            self.dragging_paths = None;
        }
        self.draw_drag_ghost(ctx);
        // Only now — this frame (menu dismissal and the centred
        // progress box included) fully drawn — may a job touch its
        // first file, and only if it is not brand-new this frame.
        self.step_op_job_after_paint();
        if self.op_job.is_some() || self.op_progress.is_some() || self.convert_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
}

fn is_image(path: &Path) -> bool {
    // The Convert File Format list (picture-44) plus a few extra
    // picture files, so those files are shown in the folder
    // (PCX/WBMP via the small codecs in thumbnails.rs).
    matches!(path.extension().and_then(|s| s.to_str()).map(|s| s.to_lowercase()).as_deref(),
        Some("jpg" | "jpeg" | "png" | "bmp" | "gif" | "webp" | "tga" | "tif" | "tiff" | "pcx" | "wbmp" | "jp2" | "psd"))
}
fn ext_of(name: &str) -> String { name.rsplit('.').next().unwrap_or("IMG").to_uppercase() }
fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>()) }
}
/// A photo's actual pixel dimensions as the bottom bar shows
/// them ("755x535x24b" in attachments/picture-55), read from the
/// file header at load (orientation-adjusted), never the size the
/// picture happens to be drawn at on screen.
fn photo_dims_label(p: &Photo) -> String {
    if p.width > 0 && p.height > 0 { format!("{}x{}x24b", p.width, p.height) } else { "—".to_string() }
}
fn fmt_size(b: u64) -> String {
    if b >= 1024 * 1024 { format!("{:.1} MB", b as f64 / 1048576.0) }
    else if b >= 1024 { format!("{:.1} KB", b as f64 / 1024.0) }
    else { format!("{} B", b) }
}
fn fmt_date(ts: u64) -> String {
    match chrono::DateTime::from_timestamp(ts as i64, 0) {
        Some(dt) => dt.with_timezone(&chrono::Local).format("%m/%d/%Y %I:%M:%S %p").to_string(),
        None => "—".to_string(),
    }
}
fn fmt_date_day(ts: u64) -> String {
    match chrono::DateTime::from_timestamp(ts as i64, 0) {
        Some(dt) => dt.with_timezone(&chrono::Local).format("%m/%d/%Y").to_string(),
        None => "—".to_string(),
    }
}
fn unique_dest(p: &Path) -> PathBuf {
    if !p.exists() { return p.to_path_buf(); }
    // A folder's whole name is its stem (it has no extension to preserve).
    let (stem, ext) = if p.is_dir() {
        (p.file_name().unwrap_or_default().to_string_lossy().to_string(), String::new())
    } else {
        (p.file_stem().unwrap_or_default().to_string_lossy().to_string(),
         p.extension().unwrap_or_default().to_string_lossy().to_string())
    };
    let parent = p.parent().unwrap_or(Path::new("."));
    for n in 1..1000 {
        let cand = parent.join(if ext.is_empty() { format!("{}_{}", stem, n) } else { format!("{}_{}.{}", stem, n, ext) });
        if !cand.exists() { return cand; }
    }
    p.to_path_buf()
}
// ---------- Explorer-style copy / cut / paste / drag ----------

/// Clickable but not keyboard-focusable senses for tiles: a plain
/// `Sense::click()` grabs keyboard focus when clicked, which then
/// looks like "the user is typing" to shortcut handling.
fn click_sense() -> egui::Sense {
    egui::Sense { click: true, drag: false, focusable: false }
}
fn drag_sense() -> egui::Sense {
    egui::Sense { click: true, drag: true, focusable: false }
}

/// True only when the keyboard-focused widget is a text edit (it has
/// stored TextEditState under its id) — buttons, tiles and sliders
/// that merely hold focus after a click do not count. This is what
/// lets Ctrl+C/Ctrl+X/Ctrl+V act on files after clicking a photo,
/// while still editing text normally in the search box.
fn text_edit_focused(ctx: &Context) -> bool {
    match ctx.memory(|m| m.focused()) {
        Some(id) => egui::widgets::text_edit::TextEditState::load(ctx, id).is_some(),
        None => false,
    }
}

/// Take keyboard focus away from whatever holds it (in practice a
/// text box such as the search field). Gallery tiles are drawn
/// with non-focusable senses, so clicking one selects the picture
/// but never becomes the focused widget — and if a text box kept
/// the focus, handle_keys would treat the person as still typing
/// and swallow Ctrl+C/Ctrl+V. Clicking a tile is the person
/// leaving the text box behind, exactly as clicking a list view
/// takes focus in Explorer, so the tile handlers release it.
fn release_keyboard_focus(ctx: &Context) {
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
}

/// A fresh press edge: down now, up on the previous frame.
fn key_edge(prev: bool, now: bool) -> bool { now && !prev }

#[cfg(target_os = "windows")]
fn win_ctrl_letter_down(vk_letter: i32) -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }
    const VK_CONTROL: i32 = 0x11;
    // SAFETY: GetAsyncKeyState only reads key state; 0x8000 = down now.
    unsafe {
        GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000 != 0
            && GetAsyncKeyState(vk_letter) as u16 & 0x8000 != 0
    }
}

/// Windows polling backstop for Ctrl+C / Ctrl+V / Ctrl+X, in that
/// order. egui-winit intercepts those three chords before egui
/// ever sees them: it pushes Event::Copy / Event::Cut /
/// Event::Paste instead of a Key event (handle_keys recognises
/// those events too), and for paste it pushes nothing at all
/// when the clipboard holds files but no text — so a keyboard
/// Ctrl+V after a right-click Copy in this app or in Explorer
/// produced no egui event whatsoever. Polling the physical keys
/// (edge-detected against last frame) sees every press. Outside
/// Windows there is nothing to poll and the events alone apply.
#[cfg(target_os = "windows")]
fn polled_ctrl_letter_edges(prev: &mut [bool; 3]) -> [bool; 3] {
    const VK_C: i32 = 0x43;
    const VK_V: i32 = 0x56;
    const VK_X: i32 = 0x58;
    let now = [
        win_ctrl_letter_down(VK_C),
        win_ctrl_letter_down(VK_V),
        win_ctrl_letter_down(VK_X),
    ];
    let edges = [key_edge(prev[0], now[0]), key_edge(prev[1], now[1]), key_edge(prev[2], now[2])];
    *prev = now;
    edges
}

#[cfg(not(target_os = "windows"))]
fn polled_ctrl_letter_edges(prev: &mut [bool; 3]) -> [bool; 3] {
    *prev = [false; 3];
    [false; 3]
}

/// What a folder drop does: Copy, or Move (Explorer's own words).
#[derive(Clone, Copy, PartialEq, Debug)]
enum DropKind { Copy, Move }

/// Explorer's drag rule: Ctrl+drag copies, Shift+drag moves, and a
/// plain drag moves within the same drive but copies to another
/// drive (no drive prefix = same place = move).
fn drop_kind(sources: &[PathBuf], dest: &Path, ctrl: bool, shift: bool) -> DropKind {
    if ctrl && !shift { return DropKind::Copy; }
    if shift { return DropKind::Move; }
    let dest_prefix = path_prefix(dest);
    match sources.first() {
        Some(src) if path_prefix(src) != dest_prefix => DropKind::Copy,
        _ => DropKind::Move,
    }
}
/// What the pointer shows while files are being dragged: the same
/// answer `drop_paths` will act on, so the cursor can never promise
/// a copy and then move (or the reverse). Explorer's cue for a copy
/// is a small [+] badge on the drag cursor (the little document
/// under the arrow tip, with a plus in its corner); a move shows
/// the plain document with no plus. A right-button drag has not
/// decided yet — releasing offers Copy here / Move here — so it
/// gets its own `Choose` cursor instead of guessing.
#[derive(Clone, Copy, PartialEq, Debug)]
enum DragCursorKind { Copy, Move, Choose, NoDrop }

impl DragCursorKind {
    /// The real system cursor for this drag state.
    fn cursor_icon(self) -> egui::CursorIcon {
        match self {
            DragCursorKind::Copy => egui::CursorIcon::Copy,
            DragCursorKind::Move => egui::CursorIcon::Move,
            DragCursorKind::Choose => egui::CursorIcon::ContextMenu,
            DragCursorKind::NoDrop => egui::CursorIcon::NoDrop,
        }
    }
    /// Explorer's [+] badge appears only for a copy. A right-button
    /// drag (Choose) is undecided until release, so it shows no +:
    /// a + there would promise Copy before the person has chosen.
    /// (Decided this way when the person found the original
    /// jargon-y question unclear; flip this one match if Explorer
    /// is ever seen showing a + during a right-button drag.)
    fn shows_plus(self) -> bool { matches!(self, DragCursorKind::Copy) }
}

/// The cursor for a drag of `sources` with the pointer over `dest`
/// (`None` = over no folder a drop could land on): Ctrl = copy,
/// Shift = move, plain = `drop_kind`'s same-drive/other-drive rule,
/// exactly as on release — so pressing or releasing Ctrl/Shift
/// mid-drag flips the cursor (and its [+]) live, and dragging to
/// another drive flips a plain drag from Move to Copy. Where a drop
/// would do nothing — nowhere, This PC / a protected root, a folder
/// into itself, or a plain move back into the folder the items
/// already live in — the cursor says NoDrop instead of Move.
fn drag_cursor_kind(sources: &[PathBuf], dest: Option<&Path>, ctrl: bool, shift: bool, primary: bool) -> DragCursorKind {
    let Some(dest) = dest else { return DragCursorKind::NoDrop };
    if sources.is_empty() || dest.as_os_str().is_empty() || is_this_pc(dest) || is_protected_root(dest) {
        return DragCursorKind::NoDrop;
    }
    // A folder can never be dropped into itself (start_paste_job
    // refuses it too): showing Move there would be a lie.
    if sources.iter().any(|s| dest.starts_with(s)) { return DragCursorKind::NoDrop; }
    if !primary { return DragCursorKind::Choose; }
    match drop_kind(sources, dest, ctrl, shift) {
        DropKind::Copy => DragCursorKind::Copy,
        DropKind::Move => {
            // A plain move back into the folder every item already
            // lives in does nothing (start_paste_job refuses it), so
            // it must not advertise Move; Ctrl there is a Copy,
            // handled by the arm above.
            if sources.iter().all(|s| s.parent() == Some(dest)) { DragCursorKind::NoDrop }
            else { DragCursorKind::Move }
        }
    }
}

/// Paint Explorer's drag-cursor picture at the pointer tip: a
/// little document under the arrow's tip (the OS arrow itself is
/// drawn by the window, and is a different icon for Copy/Move —
/// see `DragCursorKind::cursor_icon`). A copy adds the small [+]
/// badge in the document's lower-right corner; a move (and a
/// not-yet-decided right-drag) shows the plain document; a
/// cannot-drop drag greys the document and crosses it out.
fn paint_drag_cursor(painter: &egui::Painter, tip: egui::Pos2, kind: DragCursorKind) {
    let doc = egui::Rect::from_min_size(tip + Vec2::new(9.0, 11.0), Vec2::new(20.0, 26.0));
    let ink = Color32::from_rgb(35, 35, 35);
    let fill = if kind == DragCursorKind::NoDrop { Color32::from_rgb(165, 165, 165) } else { Color32::from_rgb(242, 242, 242) };
    // A soft shadow keeps the white sheet readable over pale folder
    // collages and light thumbnails, not just over dark tiles.
    painter.rect_filled(doc.translate(Vec2::new(2.0, 2.0)), 2.0, Color32::from_rgba_unmultiplied(0, 0, 0, 110));
    painter.rect_filled(doc, 2.0, fill);
    painter.rect_stroke(doc, 2.0, Stroke::new(1.8_f32, ink));
    // Folded top-right corner and two text lines, like Explorer's
    // little sheet of paper.
    let corner = egui::Rect::from_min_size(egui::pos2(doc.right() - 5.0, doc.top()), Vec2::new(5.0, 5.0));
    painter.rect_filled(corner, 1.0, Color32::from_rgb(200, 200, 200));
    painter.line_segment([egui::pos2(doc.right() - 5.0, doc.top()), egui::pos2(doc.right() - 5.0, doc.top() + 5.0)], Stroke::new(1.0_f32, ink));
    painter.line_segment([egui::pos2(doc.right() - 5.0, doc.top() + 5.0), egui::pos2(doc.right(), doc.top() + 5.0)], Stroke::new(1.0_f32, ink));
    let line_stroke = Stroke::new(1.6_f32, Color32::from_rgb(130, 130, 130));
    painter.line_segment([egui::pos2(doc.left() + 4.0, doc.top() + 12.0), egui::pos2(doc.right() - 4.0, doc.top() + 12.0)], line_stroke);
    painter.line_segment([egui::pos2(doc.left() + 4.0, doc.top() + 17.0), egui::pos2(doc.right() - 5.0, doc.top() + 17.0)], line_stroke);
    if kind.shows_plus() {
        // The [+] badge: a small white square with a bold plus,
        // overlapping the document's lower-right corner — exactly
        // how Explorer marks "this drag copies".
        let badge = egui::Rect::from_min_size(egui::pos2(doc.right() - 5.0, doc.bottom() - 6.0), Vec2::new(16.0, 16.0));
        painter.rect_filled(badge.translate(Vec2::new(1.5, 1.5)), 2.0, Color32::from_rgba_unmultiplied(0, 0, 0, 110));
        painter.rect_filled(badge, 2.0, Color32::WHITE);
        painter.rect_stroke(badge, 2.0, Stroke::new(1.8_f32, ink));
        let plus = Stroke::new(2.4_f32, ink);
        let c = badge.center();
        painter.line_segment([egui::pos2(c.x - 4.5, c.y), egui::pos2(c.x + 4.5, c.y)], plus);
        painter.line_segment([egui::pos2(c.x, c.y - 4.5), egui::pos2(c.x, c.y + 4.5)], plus);
    } else if kind == DragCursorKind::NoDrop {
        painter.line_segment([doc.left_top(), doc.right_bottom()], Stroke::new(1.8_f32, Color32::from_rgb(195, 55, 55)));
    }
}

fn path_prefix(p: &Path) -> String {
    use std::path::Component;
    for c in p.components() {
        if let Component::Prefix(pfx) = c { return pfx.as_os_str().to_string_lossy().to_uppercase(); }
    }
    String::new()
}

/// Explorer's name for a copy that lands beside its original:
/// "photo.jpg" -> "photo - Copy.jpg" -> "photo - Copy (2).jpg";
/// a folder's whole name is its stem ("Holiday" -> "Holiday - Copy").
fn explorer_copy_name(dest: &Path) -> PathBuf {
    if !dest.exists() { return dest.to_path_buf(); }
    let (stem, ext) = if dest.is_dir() {
        (dest.file_name().unwrap_or_default().to_string_lossy().to_string(), String::new())
    } else {
        (dest.file_stem().unwrap_or_default().to_string_lossy().to_string(),
         dest.extension().unwrap_or_default().to_string_lossy().to_string())
    };
    let parent = dest.parent().unwrap_or(Path::new("."));
    let named = |s: &str| if ext.is_empty() { parent.join(s.to_string()) } else { parent.join(format!("{}.{}", s, ext)) };
    let first = named(&format!("{} - Copy", stem));
    if !first.exists() { return first; }
    for n in 2..1000 {
        let cand = named(&format!("{} - Copy ({})", stem, n));
        if !cand.exists() { return cand; }
    }
    unique_dest(dest)
}

/// Where a copy of `src` into `dest_folder` goes: the plain name
/// (made unique with _1, _2… when another file already has it there),
/// except copying a file into its OWN folder, which is Explorer's
/// "… - Copy" name (the plain name is the source itself).
fn copy_dest_for(src: &Path, dest_folder: &Path) -> PathBuf {
    let Some(name) = src.file_name() else { return dest_folder.to_path_buf() };
    let cand = dest_folder.join(name);
    if cand == src { explorer_copy_name(&cand) } else { unique_dest(&cand) }
}

/// The folder under `pos` among this frame's drop targets (folder
/// tiles, tree rows, breadcrumb chips, the gallery blank area),
/// last registered first — tiles registered after the blank area
/// win over it, as they are on top of it.
fn drop_dest_at(targets: &[(egui::Rect, PathBuf)], pos: egui::Pos2) -> Option<PathBuf> {
    targets.iter().rev().find(|(r, _)| r.contains(pos)).map(|(_, p)| p.clone())
}

/// The payload a tile drag carries (egui drag-and-drop).
#[derive(Clone)]
struct DragPayload {
    paths: Vec<PathBuf>,
}

/// Decide whether releasing a right-button drag over `dest` offers
/// the Copy/Move/Cancel menu: only when the pointer actually moved
/// (a right-click in place stays a right-click) and the drop folder
/// is a real folder the files are not already inside as a move.
fn right_drag_dest(targets: &[(egui::Rect, PathBuf)], press: egui::Pos2, release: egui::Pos2) -> Option<PathBuf> {
    if (release - press).length() < 6.0 { return None; }
    drop_dest_at(targets, release)
}

// -- Windows file clipboard (CF_HDROP) -----------------------------
// Ctrl+C here must be pasteable in Explorer and vice-versa, so the
// paths travel as real clipboard files. The byte layout is the
// standard DROPFILES block; build/parse are pure functions so the
// round-trip is testable without a real clipboard.

/// Serialise `paths` as a wide (Unicode) DROPFILES block:
/// 20-byte header (pFiles=20, point 0,0, fNC=false, fWide=true)
/// followed by double-NUL-terminated wide paths.
fn dropfiles_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // x
    out.extend_from_slice(&0i32.to_le_bytes()); // y
    out.extend_from_slice(&0u32.to_le_bytes()); // fNC
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide
    for p in paths {
        for u in p.to_string_lossy().encode_utf16() { out.extend_from_slice(&u.to_le_bytes()); }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Parse a DROPFILES block back into paths (wide or ANSI, at the
/// offset the header's pFiles field gives).
fn parse_dropfiles_bytes(bytes: &[u8]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if bytes.len() < 20 { return paths; }
    let at = |off: usize| -> u16 {
        if off + 1 < bytes.len() { u16::from_le_bytes([bytes[off], bytes[off + 1]]) } else { 0 }
    };
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = at(16) != 0;
    let mut i = offset.min(bytes.len());
    if wide {
        loop {
            let mut units: Vec<u16> = Vec::new();
            while i + 1 < bytes.len() {
                let u = at(i); i += 2;
                if u == 0 { break; }
                units.push(u);
            }
            if units.is_empty() { break; }
            paths.push(PathBuf::from(String::from_utf16_lossy(&units)));
            if i >= bytes.len() { break; }
        }
    } else {
        loop {
            let mut s = String::new();
            while i < bytes.len() && bytes[i] != 0 { s.push(bytes[i] as char); i += 1; }
            i += 1;
            if s.is_empty() { break; }
            paths.push(PathBuf::from(s));
            if i >= bytes.len() { break; }
        }
    }
    paths
}

#[cfg(target_os = "windows")]
fn write_clipboard_files(paths: &[PathBuf], cut: bool) {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: *const std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, data: *const std::ffi::c_void) -> *const std::ffi::c_void;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut std::ffi::c_void;
        fn GlobalLock(data: *const std::ffi::c_void) -> *mut u8;
        fn GlobalUnlock(data: *const std::ffi::c_void) -> i32;
    }
    const CF_HDROP: u32 = 15;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const GMEM_ZEROINIT: u32 = 0x0040;
    let bytes = dropfiles_bytes(paths);
    unsafe {
        if OpenClipboard(std::ptr::null()) == 0 { return; }
        EmptyClipboard();
        let handle = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len());
        if !handle.is_null() {
            let ptr = GlobalLock(handle);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                GlobalUnlock(handle);
                SetClipboardData(CF_HDROP, handle);
            }
        }
        // Preferred DropEffect: 1 = copy, 2 = move (Explorer reads
        // this to decide what a paste does with cut files).
        let name: Vec<u16> = "Preferred DropEffect".encode_utf16().chain(std::iter::once(0)).collect();
        let fmt = RegisterClipboardFormatW(name.as_ptr());
        if fmt != 0 {
            let effect: u32 = if cut { 2 } else { 1 };
            let ehandle = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 4);
            if !ehandle.is_null() {
                let eptr = GlobalLock(ehandle);
                if !eptr.is_null() {
                    std::ptr::copy_nonoverlapping(&effect as *const u32 as *const u8, eptr, 4);
                    GlobalUnlock(ehandle);
                    SetClipboardData(fmt, ehandle);
                }
            }
        }
        CloseClipboard();
    }
}
#[cfg(not(target_os = "windows"))]
fn write_clipboard_files(_paths: &[PathBuf], _cut: bool) {}

#[cfg(target_os = "windows")]
fn read_clipboard_files() -> Option<(Vec<PathBuf>, bool)> {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: *const std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *const std::ffi::c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(data: *const std::ffi::c_void) -> *mut u8;
        fn GlobalUnlock(data: *const std::ffi::c_void) -> i32;
        fn GlobalSize(data: *const std::ffi::c_void) -> usize;
    }
    const CF_HDROP: u32 = 15;
    unsafe {
        if OpenClipboard(std::ptr::null()) == 0 { return None; }
        let result = (|| {
            if IsClipboardFormatAvailable(CF_HDROP) == 0 { return None; }
            let handle = GetClipboardData(CF_HDROP);
            if handle.is_null() { return None; }
            let size = GlobalSize(handle);
            let ptr = GlobalLock(handle);
            if ptr.is_null() { return None; }
            let bytes = std::slice::from_raw_parts(ptr, size);
            let paths = parse_dropfiles_bytes(bytes);
            GlobalUnlock(handle);
            // Preferred DropEffect 2 (move) means these were cut.
            let mut cut = false;
            let name: Vec<u16> = "Preferred DropEffect".encode_utf16().chain(std::iter::once(0)).collect();
            let fmt = RegisterClipboardFormatW(name.as_ptr());
            if fmt != 0 && IsClipboardFormatAvailable(fmt) != 0 {
                let ehandle = GetClipboardData(fmt);
                if !ehandle.is_null() {
                    let eptr = GlobalLock(ehandle);
                    if !eptr.is_null() {
                        let v = u32::from_le_bytes([*eptr, *eptr.add(1), *eptr.add(2), *eptr.add(3)]);
                        cut = v == 2;
                        GlobalUnlock(ehandle);
                    }
                }
            }
            if paths.is_empty() { None } else { Some((paths, cut)) }
        })();
        CloseClipboard();
        result
    }
}
#[cfg(not(target_os = "windows"))]
fn read_clipboard_files() -> Option<(Vec<PathBuf>, bool)> { None }

#[cfg(target_os = "windows")]
fn clear_clipboard_files() {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: *const std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
    }
    unsafe {
        if OpenClipboard(std::ptr::null()) != 0 {
            EmptyClipboard();
            CloseClipboard();
        }
    }
}
#[cfg(not(target_os = "windows"))]
fn clear_clipboard_files() {}

// ---------- This PC / drives (attachments picture-22) ----------
/// Sentinel path for the virtual "This PC" place. It is never a real
/// folder: the tree shows the drives under it, and opening it shows the
/// drives as tiles in the grid.
fn this_pc_path() -> PathBuf { PathBuf::from("__thundercraft_this_pc__") }
fn is_this_pc(p: &Path) -> bool { p == this_pc_path().as_path() }

#[derive(Clone, Debug)]
struct DriveInfo {
    root: PathBuf,
    /// Explorer-style label: "Local Disk (C:)", "Data (D:)",
    /// "CD Drive (H:) HP Launcher", "HP SimpleSave (L:)".
    label: String,
    cd: bool,
}

#[cfg(target_os = "windows")]
fn scan_system_drives() -> Vec<DriveInfo> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLogicalDriveStringsW(n_buffer_length: u32, lp_buffer: *mut u16) -> u32;
        fn GetVolumeInformationW(
            lp_root_path_name: *const u16,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }
    let mut out: Vec<DriveInfo> = Vec::new();
    let mut buffer = vec![0u16; 1024];
    let got = unsafe { GetLogicalDriveStringsW(buffer.len() as u32, buffer.as_mut_ptr()) } as usize;
    if got == 0 || got > buffer.len() { return out; }
    let mut start = 0usize;
    while start < got {
        let mut end = start;
        while end < got && buffer[end] != 0 { end += 1; }
        if end == start { break; }
        let root_w: Vec<u16> = buffer[start..=end].to_vec(); // includes the NUL
        let root_s = String::from_utf16_lossy(&buffer[start..end]);
        let drive_type = unsafe { GetDriveTypeW(root_w.as_ptr()) };
        // 2 = removable, 3 = fixed, 5 = CD-ROM. Disconnected network
        // drives (4) are not listed, as in This PC.
        if matches!(drive_type, 2 | 3 | 5) {
            let mut vol = vec![0u16; 262];
            let ok = unsafe {
                GetVolumeInformationW(
                    root_w.as_ptr(), vol.as_mut_ptr(), vol.len() as u32,
                    std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(),
                    std::ptr::null_mut(), 0,
                )
            };
            let vol_name = if ok != 0 {
                let len = vol.iter().position(|&c| c == 0).unwrap_or(vol.len());
                String::from_utf16_lossy(&vol[..len]).trim().to_string()
            } else { String::new() };
            let letter = root_s.trim_end_matches('\\').trim_end_matches('/');
            let label = if drive_type == 5 {
                if vol_name.is_empty() { format!("CD Drive ({})", letter) } else { format!("CD Drive ({}) {}", letter, vol_name) }
            } else if vol_name.is_empty() {
                format!("Local Disk ({})", letter)
            } else {
                format!("{} ({})", vol_name, letter)
            };
            out.push(DriveInfo { root: PathBuf::from(&root_s), label, cd: drive_type == 5 });
        }
        start = end + 1;
    }
    out.sort_by(|a, b| a.root.cmp(&b.root));
    out
}

#[cfg(not(target_os = "windows"))]
fn scan_system_drives() -> Vec<DriveInfo> {
    vec![DriveInfo { root: PathBuf::from("/"), label: "Local Disk (/)".to_string(), cd: false }]
}

/// The real drives on this machine, listed once (volume names can be
/// slow to read) and cached for the life of the app.
fn system_drives() -> Vec<DriveInfo> {
    static CACHE: std::sync::OnceLock<Vec<DriveInfo>> = std::sync::OnceLock::new();
    CACHE.get_or_init(scan_system_drives).clone()
}

/// The drive root of a path ("C:\\" for anything under C:), if it is on
/// a lettered drive.
fn drive_root_of(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Prefix(pfx)), Some(Component::RootDir)) => {
            Some(PathBuf::from(pfx.as_os_str()).join("\\"))
        }
        (Some(Component::RootDir), _) => Some(PathBuf::from("/")),
        _ => None,
    }
}

fn is_drive_root(p: &Path) -> bool {
    !is_this_pc(p) && drive_root_of(p).map(|r| r == p).unwrap_or(false)
}

/// This PC and drive roots are places, not folders to operate on:
/// Delete/Move/Copy/Rename/Duplicate must never act on them.
fn is_protected_root(p: &Path) -> bool { is_this_pc(p) || is_drive_root(p) }

fn drive_info_for(p: &Path) -> Option<DriveInfo> {
    let root = drive_root_of(p)?;
    system_drives().into_iter().find(|d| d.root == root)
}

/// Name to show for a folder tile / tree row / status line: the drive
/// label for a drive root ("Local Disk (C:)"), "This PC" for the
/// virtual place, otherwise the folder's own name.
fn display_name_for_path(p: &Path) -> String {
    if is_this_pc(p) { return "This PC".to_string(); }
    if is_drive_root(p) {
        if let Some(d) = drive_info_for(p) { return d.label; }
        let s = p.display().to_string();
        return s.trim_end_matches('\\').trim_end_matches('/').to_string();
    }
    p.file_name().map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| p.display().to_string())
}

/// Immediate subfolders of `path` (hidden/system folders skipped),
/// sorted by name. Used by the breadcrumb › dropdowns.
fn child_folders(path: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() { continue; }
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            if name.starts_with('.') || name == "System Volume Information" || name == "$Recycle.Bin" { continue; }
            out.push(p);
        }
    }
    out.sort_by(|a, b| a.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
        .cmp(&b.file_name().unwrap_or_default().to_string_lossy().to_lowercase()));
    out
}

/// What a breadcrumb › dropdown lists for a segment: the drives for
/// This PC, the immediate subfolders for any real folder.
fn crumb_children(path: &Path) -> Vec<(String, PathBuf)> {
    if is_this_pc(path) {
        system_drives().into_iter().map(|d| (d.label, d.root)).collect()
    } else {
        child_folders(path).into_iter()
            .map(|c| (c.file_name().unwrap_or_default().to_string_lossy().to_string(), c))
            .collect()
    }
}

/// A small yellow folder glyph centred at `c`, for dropdown rows and
/// the path box's left icon.
fn paint_mini_folder(painter: &egui::Painter, c: egui::Pos2) {
    let f = egui::Rect::from_center_size(c, Vec2::new(15.0, 11.0));
    painter.rect_filled(egui::Rect::from_min_size(f.min, Vec2::new(8.0, 3.0)), 1.0, YELLOW_BOT);
    painter.rect_filled(f, 1.5, YELLOW_BOT);
    painter.rect_filled(egui::Rect::from_min_max(f.min, egui::pos2(f.right(), f.top() + 4.0)), 1.0, YELLOW_TOP);
}

/// A small drive glyph: a silver hard-disk box, or a disc over a tray
/// slot for a CD drive.
fn paint_mini_drive(painter: &egui::Painter, c: egui::Pos2, cd: bool) {
    if cd {
        let disc_c = c + Vec2::new(0.0, -2.5);
        painter.circle_filled(disc_c, 5.5, Color32::from_rgb(196, 204, 214));
        painter.circle_stroke(disc_c, 5.5, Stroke::new(1.0_f32, Color32::from_rgb(230, 236, 242)));
        painter.circle_filled(disc_c, 1.8, Color32::from_rgb(90, 96, 104));
        let tray = egui::Rect::from_center_size(c + Vec2::new(0.0, 4.0), Vec2::new(15.0, 4.0));
        painter.rect_filled(tray, 1.0, Color32::from_rgb(150, 154, 162));
    } else {
        let f = egui::Rect::from_center_size(c, Vec2::new(15.0, 11.0));
        painter.rect_filled(f, 2.0, Color32::from_rgb(172, 176, 182));
        painter.rect_stroke(f, 2.0, Stroke::new(1.0_f32, Color32::from_rgb(210, 214, 220)));
        let stripe = egui::Rect::from_min_max(egui::pos2(f.left() + 1.5, f.center().y - 0.75), egui::pos2(f.right() - 4.5, f.center().y + 0.75));
        painter.rect_filled(stripe, 0.5, Color32::from_rgb(74, 78, 86));
        painter.circle_filled(egui::pos2(f.right() - 2.5, f.center().y), 1.4, Color32::from_rgb(90, 210, 120));
    }
}

/// Replace the characters `a..b` of `text` with `insert` (character
/// indices, as egui cursor ranges use). Used by the path box's
/// right-click Cut/Paste/Delete.
fn replace_char_range(text: &mut String, a: usize, b: usize, insert: &str) {
    let mut chars: Vec<char> = text.chars().collect();
    let a = a.min(chars.len());
    let b = b.clamp(a, chars.len());
    let ins: Vec<char> = insert.chars().collect();
    chars.splice(a..b, ins);
    *text = chars.into_iter().collect();
}

/// Turn the editable path text into a folder to open: surrounding
/// quotes are dropped, forward slashes become backslashes (Windows),
/// "~" and "%USERPROFILE%" mean the home folder, "This PC" means the
/// drives page, and a relative path is taken from the open folder.
fn parse_path_text(text: &str, current: &Path) -> PathBuf {
    let mut s = text.trim().trim_matches('"').trim().to_string();
    #[cfg(target_os = "windows")]
    { s = s.replace('/', "\\"); }
    if s.eq_ignore_ascii_case("This PC") || s.eq_ignore_ascii_case("ThisPC") {
        return this_pc_path();
    }
    if let Some(home) = dirs::home_dir() {
        let upper = s.to_uppercase();
        if upper == "%USERPROFILE%" {
            s = home.display().to_string();
        } else if let Some(rest) = upper.strip_prefix("%USERPROFILE%") {
            let rest = &s[s.len() - rest.len()..];
            s = format!("{}{}", home.display(), rest);
        } else if s == "~" {
            s = home.display().to_string();
        } else if let Some(rest) = s.strip_prefix("~\\").or_else(|| s.strip_prefix("~/")) {
            s = home.join(rest).display().to_string();
        }
    }
    let p = PathBuf::from(s);
    if p.is_relative() && !is_this_pc(current) && !current.as_os_str().is_empty() {
        current.join(p)
    } else {
        p
    }
}

/// Read plain text from the clipboard (for the path box's Paste menu
/// item; Ctrl+V inside the text field is handled by egui itself).
/// Windows only — elsewhere the menu item simply does nothing.
#[cfg(target_os = "windows")]
fn read_clipboard_text() -> Option<String> {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: *const std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *const std::ffi::c_void;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(data: *const std::ffi::c_void) -> *const u16;
        fn GlobalUnlock(data: *const std::ffi::c_void) -> i32;
    }
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(std::ptr::null()) == 0 { return None; }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() { CloseClipboard(); return None; }
        let ptr = GlobalLock(handle);
        if ptr.is_null() { CloseClipboard(); return None; }
        let mut s = String::new();
        let mut i = 0usize;
        loop {
            let c = *ptr.add(i);
            if c == 0 || i > 1_000_000 { break; }
            if let Some(ch) = char::from_u32(c as u32) { s.push(ch); }
            i += 1;
        }
        GlobalUnlock(handle);
        CloseClipboard();
        if s.is_empty() { None } else { Some(s) }
    }
}

#[cfg(not(target_os = "windows"))]
fn read_clipboard_text() -> Option<String> { None }

fn breadcrumb_parts(folder: &Path) -> Vec<(String, PathBuf)> {
    use std::path::Component;
    if is_this_pc(folder) {
        return vec![("This PC".to_string(), this_pc_path())];
    }
    let mut parts: Vec<(String, PathBuf)> = vec![("This PC".to_string(), this_pc_path())];
    let mut cur = PathBuf::new();
    let mut prev_label = String::new();
    for comp in folder.components() {
        match comp {
            Component::RootDir => { cur.push("\\"); }
            Component::Prefix(pfx) => {
                cur.push(pfx.as_os_str());
                let label = drive_info_for(&cur.join("\\"))
                    .map(|d| d.label)
                    .unwrap_or_else(|| format!("Local Disk ({})", pfx.as_os_str().to_string_lossy()));
                parts.push((shorten(&label, 28), cur.join("\\")));
            }
            Component::Normal(os) => {
                cur.push(os);
                let label = os.to_string_lossy().to_string();
                // Hide the scratch-folder segments of the built-in sample set,
                // including "Users\<name>": the sample lives under the real
                // %TEMP% profile folder, and screenshots of the sample set
                // must never show the person's account name.
                let in_sample = folder.to_string_lossy().contains("craft_photo_sample");
                if in_sample && (label == "Temp" || label == "craft_photo_sample" || label == "AppData" || label == "Local" || label == "Users" || prev_label == "Users") {
                    // still recorded in cur path, just not shown
                } else {
                    parts.push((shorten(&label, 20), cur.clone()));
                }
                prev_label = label;
            }
            _ => {}
        }
    }
    // Keep "This PC" plus the last few segments so the bar stays on one line
    if parts.len() > 7 {
        let tail_start = parts.len() - 5;
        let tail: Vec<(String, PathBuf)> = parts.drain(tail_start..).collect();
        parts.truncate(1);
        parts.extend(tail);
    }
    parts
}

// ---------- sample photos for the screenshot / first run ----------
fn sample_folder() -> PathBuf {
    let base = env::temp_dir().join("craft_photo_sample").join("Pictures").join("Camera Roll");
    // Each sample photo has the shape it has in the reference pictures:
    // wide dashboard shots, ordinary landscape photos, and tall portrait
    // phone screenshots / document pages. Mixed shapes are what show
    // whether thumbnails keep their correct ratio in the grid.
    let names_kinds: [(&str, u32, u32, u32); 10] = [
        ("20261021_184749.jpg", 0, 880, 406), ("20261024_135800.jpg", 1, 720, 480),
        ("20261024_135806.jpg", 1, 720, 480), ("20261024_201356.jpg", 2, 720, 480),
        ("20261024_201405.jpg", 2, 720, 480), ("20261027_132802.jpg", 3, 880, 440),
        ("20261030_095958.jpg", 4, 720, 440), ("Screenshot_20261030_114950_Scene.jpg", 5, 360, 640),
        ("Screenshot_20261113_230026_FBReader.jpg", 6, 482, 658),
        ("Screenshot_20261114_154622_FBReader.jpg", 6, 482, 658),
    ];
    // Pictures inside the two yellow folders, at their intended shapes:
    // tall document pages in New Folder, tall ticket-on-wood panels in
    // Office Parking (as in the reference pictures).
    let subs: [(&str, [(u32, u32, u32); 4]); 2] = [
        ("New Folder", [(6, 258, 354), (6, 258, 354), (5, 258, 354), (6, 258, 354)]),
        ("Office Parking", [(7, 260, 360), (9, 260, 360), (7, 260, 360), (9, 260, 360)]),
    ];
    // Ready only if every file exists at its intended shape, so an older
    // sample set left in Temp is regenerated once.
    let shape_ok = |p: &Path, w: u32, h: u32| {
        image::io::Reader::open(p).ok()
            .and_then(|r| r.into_dimensions().ok())
            .map(|d| d == (w, h)).unwrap_or(false)
    };
    let ready = names_kinds.iter().all(|(n, _, w, h)| shape_ok(&base.join(n), *w, *h))
        && subs.iter().all(|(sub, specs)| {
            specs.iter().enumerate().all(|(i, (_, w, h))| {
                shape_ok(&base.join(sub).join(format!("inside_{}.jpg", i + 1)), *w, *h)
            })
        });
    if !ready {
        let _ = fs::create_dir_all(&base);
        for (n, k, w, h) in names_kinds.iter() {
            let _ = make_sample_image(*k, *w, *h).save(base.join(n));
        }
        for (sub, specs) in subs {
            let d = base.join(sub);
            let _ = fs::create_dir_all(&d);
            for (i, (k, w, h)) in specs.iter().enumerate() {
                let _ = make_sample_image(*k, *w, *h).save(d.join(format!("inside_{}.jpg", i + 1)));
            }
        }
    }
    base
}

fn make_sample_image(kind: u32, w: u32, h: u32) -> image::RgbImage {
    let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([30, 30, 32]));
    let mut rect = |img: &mut image::RgbImage, x: i32, y: i32, rw: i32, rh: i32, c: [u8; 3]| {
        for yy in y..y + rh {
            for xx in x..x + rw {
                if xx >= 0 && yy >= 0 && (xx as u32) < img.width() && (yy as u32) < img.height() {
                    img.put_pixel(xx as u32, yy as u32, image::Rgb(c));
                }
            }
        }
    };
    let mut ellipse = |img: &mut image::RgbImage, cx: i32, cy: i32, rx: i32, ry: i32, c: [u8; 3]| {
        for yy in (cy - ry)..(cy + ry) {
            for xx in (cx - rx)..(cx + rx) {
                let dx = (xx - cx) as f32 / rx.max(1) as f32;
                let dy = (yy - cy) as f32 / ry.max(1) as f32;
                if dx * dx + dy * dy <= 1.0 && xx >= 0 && yy >= 0 && (xx as u32) < img.width() && (yy as u32) < img.height() {
                    img.put_pixel(xx as u32, yy as u32, image::Rgb(c));
                }
            }
        }
    };
    let (w, h) = (w as i32, h as i32);
    match kind {
        0 | 3 => { // dashboard-like
            for y in 0..h { let v = 18 + (y * 30 / h.max(1)); rect(&mut img, 0, y, w, 1, [v as u8, v as u8, (v + 6) as u8]); }
            rect(&mut img, w / 5, h / 4, w * 3 / 5, h / 2, [96, 104, 138]);
            rect(&mut img, w / 5 - 4, h / 4 - 4, w * 3 / 5 + 8, 6, [250, 214, 90]);
            rect(&mut img, w / 5 - 4, h * 3 / 4 - 2, w * 3 / 5 + 8, 6, [250, 214, 90]);
            rect(&mut img, w / 5 + 24, h / 4 + 26, w * 3 / 5 - 48, 16, [235, 238, 245]);
            rect(&mut img, w / 5 + 24, h / 4 + 52, w * 3 / 5 - 70, 16, [225, 230, 240]);
            ellipse(&mut img, w * 9 / 10, h / 2, 70, 110, [12, 12, 16]);
            ellipse(&mut img, w * 9 / 10, h / 2, 58, 96, [96, 104, 138]);
            for i in 0..6 { ellipse(&mut img, w * 9 / 10 - 44 + i * 18, h / 2 - 30 + (i % 3) * 28, 5, 5, [245, 245, 245]); }
            ellipse(&mut img, w * 7 / 10, h / 6, 26, 14, [110, 240, 120]);
        }
        1 => { // grill tray with food
            for y in 0..h { let v = 26 + y * 18 / h.max(1); rect(&mut img, 0, y, w, 1, [v as u8, v as u8, v as u8]); }
            rect(&mut img, w / 10, h / 5, w * 4 / 5, h * 3 / 5, [88, 92, 98]);
            for i in 0..10 { rect(&mut img, w / 10, h / 5 + i * (h * 3 / 50), w * 4 / 5, 3, [40, 40, 44]); }
            ellipse(&mut img, w / 2, h / 2, 95, 62, [232, 128, 84]);
            ellipse(&mut img, w / 2 - 22, h / 2 - 12, 58, 38, [245, 168, 108]);
            for i in 0..40 { let hx = ((i * 53) % 150) - 75; let hy = ((i * 29) % 90) - 45; ellipse(&mut img, w / 2 + hx, h / 2 + hy, 5, 4, [196, 88, 52]); }
        }
        2 => { // pill bottles
            for y in 0..h { let v = 44 + y * 20 / h.max(1); rect(&mut img, 0, y, w, 1, [v as u8, (v - 4) as u8, (v - 8) as u8]); }
            rect(&mut img, 0, h * 4 / 5, w, h / 5, [30, 26, 22]);
            for i in 0..4 {
                let x = w / 14 + i * (w * 6 / 25);
                let bw2 = w / 5;
                rect(&mut img, x + 3, h / 5, bw2 - 6, h / 9, [240, 240, 238]); // cap
                rect(&mut img, x, h * 5 / 16, bw2, h * 9 / 20, [246, 244, 238]); // white body
                rect(&mut img, x, h * 17 / 32, bw2, h / 5, [232, 172, 92]); // orange label
                for t in 0..3 { rect(&mut img, x + 10, h * 17 / 32 + 10 + t * 14, bw2 - 22 - ((t * 13) % 20), 4, [110, 92, 60]); }
                rect(&mut img, x + bw2 - 12, h * 5 / 16, 7, h * 9 / 20, [214, 210, 202]); // side shade
            }
        }
        4 => { // person in a room (abstract)
            rect(&mut img, 0, 0, w, h * 2 / 3, [196, 178, 150]);
            rect(&mut img, 0, h * 2 / 3, w, h / 3, [120, 96, 72]);
            rect(&mut img, w * 3 / 5, h / 4, w / 4, h / 3, [60, 52, 48]);
            rect(&mut img, w / 12, h / 3, w / 5, h / 4, [150, 130, 110]);
            ellipse(&mut img, w / 3, h / 3, 26, 34, [226, 182, 140]);
            rect(&mut img, w / 3 - 34, h * 2 / 5, 68, h / 3, [44, 42, 52]);
            ellipse(&mut img, w / 3 + 30, h * 5 / 12, 22, 30, [238, 150, 90]);
        }
        5 => { // phone screenshot
            rect(&mut img, 0, 0, w, h, [238, 238, 240]);
            rect(&mut img, w / 3, 6, w / 3, h - 12, [250, 250, 252]);
            rect(&mut img, w / 3, 6, w / 3, 34, [28, 28, 34]);
            rect(&mut img, w / 3 + 10, h / 5, w / 3 - 20, 22, [40, 40, 48]);
            let mut bx = w / 3 + 14;
            for i in 0..16 { let bw2 = ((i * 7) % 9) + 2; rect(&mut img, bx, h / 3, bw2, 44, [24, 24, 24]); bx += bw2 + ((i * 5) % 7); }
            for t in 0..10 { rect(&mut img, w / 3 + 12, h / 2 + t * 9, w / 3 - 24 - (t % 2) * 30, 3, [140, 140, 146]); }
        }
        6 => { // document page
            rect(&mut img, 0, 0, w, h, [96, 96, 100]);
            rect(&mut img, w / 6, 8, w * 2 / 3, h - 16, [248, 248, 246]);
            // Blue header band across the top of the page, as in the
            // book-page screenshots inside New Folder.
            rect(&mut img, w / 6 + 10, 18, w * 2 / 3 - 20, 20, [62, 112, 184]);
            rect(&mut img, w / 6 + 18, 25, w / 4, 6, [240, 244, 250]);
            // Many thin text lines, like the tall book-page screenshots
            // in the person's New Folder: thin strokes are exactly what
            // pixel-skipping shrinks badly, averaging keeps them solid.
            let mut y = 52; let mut t = 0;
            while y < h - 24 {
                rect(&mut img, w / 6 + 16, y, w * 2 / 3 - 32 - ((t * 37) % 70), 3, [115, 115, 120]);
                y += 8; t += 1;
            }
        }
        7 => { // ticket(s) on a wood surface (Office Parking folder)
            // Vertical wood planks.
            for px in 0..(w / 42 + 1) {
                let tone = 118 + (px * 29) % 42;
                rect(&mut img, px * 42, 0, 40, h, [tone as u8, (tone * 3 / 4) as u8, (tone / 2) as u8]);
                rect(&mut img, px * 42 + 40, 0, 2, h, [74, 54, 36]);
            }
            for i in 0..26 { let gx = (i * 53) % w.max(1); rect(&mut img, gx, (i * 37) % h.max(1), 22, 2, [96, 70, 44]); }
            // Pale blue parking tickets pinned on the wood.
            for (tx, ty) in [(w / 6, h / 6), (w / 6, h * 11 / 20)] {
                rect(&mut img, tx, ty, w * 2 / 3, h / 5, [168, 196, 222]);
                rect(&mut img, tx, ty, w * 2 / 3, 12, [120, 156, 196]);
                for t in 0..3 { rect(&mut img, tx + 12, ty + 22 + t * 14, w * 2 / 3 - 26 - (t * 17) % 30, 5, [70, 96, 128]); }
            }
        }
        9 => { // a single ticket on darker wood (Office Parking variant)
            for px in 0..(w / 42 + 1) {
                let tone = 92 + (px * 23) % 34;
                rect(&mut img, px * 42, 0, 40, h, [tone as u8, (tone * 3 / 4) as u8, (tone / 2) as u8]);
                rect(&mut img, px * 42 + 40, 0, 2, h, [58, 40, 28]);
            }
            for i in 0..22 { let gx = (i * 41) % w.max(1); rect(&mut img, gx, (i * 53) % h.max(1), 20, 2, [72, 52, 34]); }
            let (tx, ty) = (w / 5, h / 4);
            rect(&mut img, tx, ty, w * 3 / 5, h / 4, [176, 202, 228]);
            rect(&mut img, tx, ty, w * 3 / 5, 13, [126, 162, 200]);
            for t in 0..4 { rect(&mut img, tx + 12, ty + 24 + t * 14, w * 3 / 5 - 26 - (t * 13) % 26, 5, [70, 96, 128]); }
            rect(&mut img, tx + 14, ty + h / 4 - 18, w * 3 / 5 - 28, 7, [96, 120, 150]);
        }
        8 => { // sunset
            for y in 0..h {
                let t = y as f32 / h as f32;
                let c = [(235.0 - t * 120.0) as u8, (150.0 - t * 70.0) as u8, (90.0 + t * 110.0) as u8];
                rect(&mut img, 0, y, w, 1, c);
            }
            ellipse(&mut img, w / 2, h * 11 / 20, 46, 46, [255, 226, 150]);
            rect(&mut img, 0, h * 3 / 4, w, h / 4, [52, 44, 52]);
        }
        _ => { // boat on lake
            rect(&mut img, 0, 0, w, h / 2, [150, 190, 225]);
            rect(&mut img, 0, h / 2, w, h / 2, [90, 140, 180]);
            ellipse(&mut img, w / 5, h / 5, 34, 34, [255, 240, 180]);
            rect(&mut img, w / 2, h * 2 / 5, 8, h / 4, [110, 80, 50]);
            for yy in 0..(h / 3) { let ww = yy * 2; rect(&mut img, w / 2 - ww, h * 2 / 5 + yy, ww * 2, 2, [248, 248, 246]); }
            rect(&mut img, w / 2 - 60, h * 2 / 3, 130, 14, [140, 90, 60]);
        }
    }
    img
}

/// Build the demo folders for the --paste-conflict-diff and
/// --paste-conflict-nonimage staging flags and return
/// (source path, destination folder): the pictured
/// 20261203_215108.jpg pair at two sizes (the destination written
/// a second later, so it is newer) for -diff, and the identical
/// ResizeError.stg pair for -nonimage. Demo files only, in temp.
fn stage_conflict_demo(nonimage: bool) -> Option<(PathBuf, PathBuf)> {
    let root = env::temp_dir().join(if nonimage {
        "thundercraft_conflict_demo_stg"
    } else {
        "thundercraft_conflict_demo_diff"
    });
    let _ = fs::remove_dir_all(&root);
    let src_dir = root.join(if nonimage { "Downloads" } else { "ThunderTest" });
    let dst_dir = root.join(if nonimage { "ThunderTest" } else { "Copy Dest" });
    fs::create_dir_all(&src_dir).ok()?;
    fs::create_dir_all(&dst_dir).ok()?;
    if nonimage {
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let src = src_dir.join("ResizeError.stg");
        fs::write(&src, &body).ok()?;
        fs::write(dst_dir.join("ResizeError.stg"), &body).ok()?;
        Some((src, dst_dir))
    } else {
        let make = |w: u32, h: u32, base: u8| -> image::RgbImage {
            image::RgbImage::from_fn(w, h, |x, y| {
                let g = ((x / 37 + y / 53) % 11) as u8;
                image::Rgb([base + g, base + g / 2, base + 20 + g])
            })
        };
        let src = src_dir.join("20261203_215108.jpg");
        image::DynamicImage::ImageRgb8(make(1848, 4000, 60)).save(&src).ok()?;
        std::thread::sleep(Duration::from_millis(1200));
        image::DynamicImage::ImageRgb8(make(1478, 3200, 80))
            .save(dst_dir.join("20261203_215108.jpg")).ok()?;
        Some((src, dst_dir))
    }
}

/// Build the --descriptions-demo folder: a handful of sample
/// photos with Bulk-Photo-Descriptor sidecars (the person's four
/// sample texts, shortened), one undescribed photo, and folder
/// text files that belong to no photo. Demo files only, in temp.
/// Three photos use the person's real file names (told us
/// 2026-12-07): `Document_20260321_0014.txt` is the man in a
/// chair, `DSC_0020.txt` the Snowbirds, `IMG00033.txt` the
/// blurry, subjectless lake shore — the same-stem rule is what
/// matches each .txt to its photo.
fn stage_descriptions_demo() -> PathBuf {
    let base = env::temp_dir().join("craft_photo_descriptions_demo").join("Described Photos");
    let _ = fs::create_dir_all(&base);
    // Clear leftovers from earlier demo runs (pre-rename names),
    // so the folder always shows exactly the six staged photos.
    for stale in [
        "blurry_person.jpg", "blurry_person.txt", "snowbirds.jpg", "snowbirds.txt",
        "lake_shore.jpg", "lake_shore.txt",
    ] {
        let _ = fs::remove_file(base.join(stale));
    }
    // (file name, sample-image kind, width, height, sidecar text)
    let items: [(&str, u32, u32, u32, Option<&str>); 6] = [
        (
            "Document_20260321_0014.jpg", 4, 720, 440,
            Some("**Blurry Photo**-9\n\nThis image shows a person seated in a chair with what appears to be a camera or some kind of device strapped to their head. The individual is not clearly identifiable due to the blurriness of the photo. The image is soft and shows camera shake or motion blur, which is why it is tagged as a \"Blurry Photo.\""),
        ),
        (
            "church_pews.jpg", 6, 720, 480,
            Some("**Blurry Photo**-7 **Subjectless Photo**-7\n\nThe photograph is a KEEPER.\n\nThe image shows an interior church, likely a chapel, with rows of wooden pews on either side of a central aisle, adorned with white ribbons tied around them."),
        ),
        (
            "DSC_0020.jpg", 8, 720, 480,
            Some("The image captures a breathtaking aerial display by the Snowbirds, a renowned aerobatic team. Nine Red Arrows jets, painted in a striking combination of red, white, and blue, are seen flying in formation against a clear blue sky."),
        ),
        (
            "IMG00033.jpg", 99, 880, 406,
            Some("**Blurry Photo**-9\n\nSubjectless Photo-9\n\nThe image is taken from the shore of a lake or sea, capturing a sandy beach that gently slopes into the water. The sky is overcast with gray, cloudy hues. There are no people, animals, or vehicles discernible in the photo."),
        ),
        (
            "grilled_dish.jpg", 1, 720, 480,
            Some("A grilled dish resting on a dark tray, photographed indoors in warm light."),
        ),
        ("sunset.jpg", 8, 720, 440, None),
    ];
    for (name, kind, w, h, text) in items {
        let _ = make_sample_image(kind, w, h).save(base.join(name));
        if let Some(text) = text {
            let stem = base.join(name).with_extension("txt");
            let _ = fs::write(stem, text);
        }
    }
    // Belong to no photo: never attached, never a tile.
    let _ = fs::write(base.join("context.txt"), "Photos from the family archive, scanned in 2026.");
    let _ = fs::write(base.join("README.txt"), "Descriptions in this folder were made by Bulk-Photo-Descriptor.");
    base
}

fn main() -> Result<(), eframe::Error> {
    let args: Vec<String> = env::args().collect();
    // `--default-viewer-commands` prints the registry steps that
    // File > Set as Default Image Viewer would run (and changes
    // nothing); `--make-default-viewer` runs them.
    if args.iter().any(|a| a == "--default-viewer-commands") {
        let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("thundercraft.exe"));
        for c in default_viewer_reg_commands(&exe) {
            println!("reg {}", c.join(" "));
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--make-default-viewer") {
        match register_default_viewer() {
            Ok(m) => println!("{m}"),
            Err(m) => { eprintln!("{m}"); std::process::exit(1); }
        }
        return Ok(());
    }
    // ArtCraft-style automation comes first: `--cli …`, a `*-cli`
    // binary name, or a known subcommand runs headlessly (CLI / MCP /
    // batch / run) and exits; anything else opens the window as usual.
    if let Some(code) = automation::cli_entry(&args) {
        std::process::exit(code);
    }
    let mut screenshot_path: Option<PathBuf> = None;
    let mut positional: Option<PathBuf> = None;
    let mut initial_mode: Option<Mode> = None;
    // Screenshot-only staging flags, so the new breadcrumb states can
    // be photographed for checking: --path-edit starts with the
    // editable path box open; --crumb-drop starts with the drive
    // segment's › dropdown open.
    let mut start_path_edit = false;
    let mut start_crumb_drop = false;
    // --batch-rename[-search|-advanced] stages the Batch Rename wizard
    // open (first three photos selected, a Photo_### template) so each
    // tab can be photographed for checking.
    let mut start_batch_rename: Option<RenameTab> = None;
    let mut start_rename_one = false;
    // --resize-options stages Batch Resize Images with its Options box
    // open (picture-30); --choose-props stages Batch Rename with the
    // Choose Properties tree open (pictures 31-41).
    let mut start_resize_options = false;
    // --resize[-pixels|-print] stages the pictured resize dialog in
    // that mode; --resize-format-jpeg/-png stages it with the
    // Options box and that format's options open.
    let mut start_resize: Option<u8> = None;
    let mut start_resize_format: Option<&str> = None;
    // --resize-pixels-single stages picture-55: ONE selected photo
    // (singular "Resize Image"), Size in pixels linked to that
    // photo's shape, with its actual dimensions in the bottom bar
    // and a Selected Folder note after them.
    let mut start_resize_single_pixels = false;
    let mut start_choose_props = false;
    // --cache-maintenance stages the Cache Maintenance window open.
    let mut start_cache_maintenance = false;
    let mut start_batch_rename_case = false;
    // --convert[-jpeg|-png] stages the Convert File Format dialog
    // (pictures 43-47) open — bare for the dialog itself, -jpeg with
    // JPEG Options on top, -png with PNG Options on top.
    let mut start_convert: Option<&str> = None;
    // --progress-demo stages the long-operation progress box open
    // (2 of 5 files done, the current one being written) so both
    // bars can be photographed for checking.
    let mut start_progress_demo = false;
    // --blank-menu stages the blank-space right-click menu open
    // (Paste / New Folder…) with a copied photo on the internal
    // clipboard, so it can be photographed for checking.
    let mut start_blank_menu = false;
    // --drag-copy-demo / --drag-move-demo stage a folder drag in
    // progress (Ctrl copy / plain move) over the first subfolder, so
    // the Copy [+] cursor and the Move cursor can be photographed.
    let mut start_drag_demo: Option<bool> = None;
    // --basket-empty / --basket-one / --basket-removed stage the
    // basket strip in its three states (at launch, after adding the
    // selected picture, after removing it again) for checking that
    // the pane looks the same in all three.
    let mut start_basket_empty = false;
    let mut start_basket_one = false;
    let mut start_basket_removed = false;
    // --grouped stages the grouped view (Group by File Type) so the
    // bottom toolbar can be photographed pinned there too.
    let mut start_grouped = false;
    // --paste-conflict stages the Confirm File Replace dialog
    // (two clashing photos) so it can be photographed;
    // --paste-conflict-menu also opens its wrench menu
    // (the person's picture-65).
    let mut start_paste_conflict = false;
    let mut start_paste_conflict_menu = false;
    // --paste-conflict-diff stages the pictured differing-photos
    // clash (source larger/newer-destination/different sizes);
    // --paste-conflict-nonimage stages the ResizeError.stg
    // non-image clash. Both build tiny demo folders in temp.
    let mut start_paste_conflict_diff = false;
    let mut start_paste_conflict_nonimage = false;
    // --automation-demo stages the Automation (CLI/MCP) dialog open
    // for checking; --control [--control-port N] starts the loopback
    // JSON control channel that mirrors the ArtCraft apps' --control.
    let mut start_automation_demo = false;
    // --descriptions-demo opens a staged folder of photos with
    // Bulk-Photo-Descriptor sidecars (badges, preview text,
    // hidden .txt files) so it can be photographed for checking.
    let mut start_descriptions_demo = false;
    // --descriptions-view is the same demo opening the first
    // described photo in the big View (caption strip check).
    let mut start_descriptions_view = false;
    // --settings-demo opens the Settings screen for checking;
    // --descriptions-demo-nudges-off is the described-photos demo
    // with both quality nudges switched off (this run only — the
    // saved settings file is not touched).
    let mut start_settings_demo = false;
    let mut start_nudges_off = false;
    // --faces-demo stages a synthetic family album (no real
    // people's photos) in People mode with the two demo people
    // taught from their first photos, so matching, the review
    // queue and the coverage timeline can be seen working.
    let mut start_faces_demo = false;
    let mut start_faces_person_demo = false;
    let mut control_requested = false;
    let mut control_port: u16 = 8791;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--screenshot" {
            if i + 1 < args.len() { screenshot_path = Some(PathBuf::from(&args[i + 1])); i += 1; }
        } else if args[i] == "--path-edit" {
            start_path_edit = true;
        } else if args[i] == "--crumb-drop" {
            start_crumb_drop = true;
        } else if args[i] == "--batch-rename" {
            start_batch_rename = Some(RenameTab::Template);
        } else if args[i] == "--batch-rename-search" {
            start_batch_rename = Some(RenameTab::SearchReplace);
        } else if args[i] == "--batch-rename-advanced" {
            start_batch_rename = Some(RenameTab::Advanced);
        } else if args[i] == "--rename-one" {
            start_rename_one = true;
        } else if args[i] == "--resize-options" {
            start_resize_options = true;
        } else if args[i] == "--resize" {
            start_resize = Some(0);
        } else if args[i] == "--resize-pixels-single" {
            start_resize_single_pixels = true;
        } else if args[i] == "--resize-pixels" {
            start_resize = Some(1);
        } else if args[i] == "--resize-print" {
            start_resize = Some(2);
        } else if args[i] == "--resize-format-jpeg" {
            start_resize = Some(0);
            start_resize_format = Some("JPG");
        } else if args[i] == "--resize-format-png" {
            start_resize = Some(0);
            start_resize_format = Some("PNG");
        } else if args[i] == "--choose-props" {
            start_choose_props = true;
        } else if args[i] == "--cache-maintenance" {
            start_cache_maintenance = true;
        } else if args[i] == "--batch-rename-case" {
            start_batch_rename_case = true;
        } else if args[i] == "--progress-demo" {
            start_progress_demo = true;
        } else if args[i] == "--blank-menu" {
            start_blank_menu = true;
        } else if args[i] == "--drag-copy-demo" {
            start_drag_demo = Some(true);
        } else if args[i] == "--drag-move-demo" {
            start_drag_demo = Some(false);
        } else if args[i] == "--basket-empty" {
            start_basket_empty = true;
        } else if args[i] == "--basket-one" {
            start_basket_one = true;
        } else if args[i] == "--basket-removed" {
            start_basket_removed = true;
        } else if args[i] == "--grouped" {
            start_grouped = true;
        } else if args[i] == "--paste-conflict" {
            start_paste_conflict = true;
        } else if args[i] == "--paste-conflict-menu" {
            start_paste_conflict = true;
            start_paste_conflict_menu = true;
        } else if args[i] == "--paste-conflict-diff" {
            start_paste_conflict = true;
            start_paste_conflict_diff = true;
        } else if args[i] == "--paste-conflict-nonimage" {
            start_paste_conflict = true;
            start_paste_conflict_nonimage = true;
        } else if args[i] == "--convert" {
            start_convert = Some("");
        } else if args[i] == "--convert-jpeg" {
            start_convert = Some("jpeg");
        } else if args[i] == "--convert-png" {
            start_convert = Some("png");
        } else if args[i] == "--automation-demo" {
            start_automation_demo = true;
        } else if args[i] == "--descriptions-demo" {
            start_descriptions_demo = true;
        } else if args[i] == "--descriptions-view" {
            start_descriptions_demo = true;
            start_descriptions_view = true;
        } else if args[i] == "--settings-demo" {
            start_settings_demo = true;
        } else if args[i] == "--faces-demo" {
            start_faces_demo = true;
            initial_mode = Some(Mode::People);
        } else if args[i] == "--faces-person-demo" {
            start_faces_demo = true;
            start_faces_person_demo = true;
            initial_mode = Some(Mode::People);
        } else if args[i] == "--descriptions-demo-nudges-off" {
            start_descriptions_demo = true;
            start_nudges_off = true;
        } else if args[i] == "--descriptions-view-nudges-off" {
            start_descriptions_demo = true;
            start_descriptions_view = true;
            start_nudges_off = true;
        } else if args[i] == "--control" {
            control_requested = true;
        } else if args[i] == "--control-port" {
            if i + 1 < args.len() {
                if let Ok(p) = args[i + 1].parse::<u16>() { control_port = p; }
                i += 1;
            }
        } else if args[i] == "--mode" {
            if i + 1 < args.len() {
                initial_mode = match args[i + 1].as_str() {
                    "map" => Some(Mode::Map),
                    "timeline" => Some(Mode::Timeline),
                    "view" => Some(Mode::View),
                    "people" => Some(Mode::People),
                    _ => Some(Mode::Manage),
                };
                i += 1;
            }
        } else if !args[i].starts_with('-') && positional.is_none() {
            positional = Some(PathBuf::from(&args[i]));
        }
        i += 1;
    }
    let (folder, initial_file) = match &positional {
        Some(p) if p.is_dir() => (Some(p.clone()), None),
        Some(p) if p.is_file() => (p.parent().map(|x| x.to_path_buf()), Some(p.clone())),
        Some(p) => {
            if p.extension().is_some() { (p.parent().map(|x| x.to_path_buf()), Some(p.clone())) }
            else { (Some(p.clone()), None) }
        }
        None => (None, None),
    };
    let has_shot = screenshot_path.is_some();
    let mut viewport = ViewportBuilder::default()
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([900.0, 600.0])
        .with_active(!has_shot);
    #[cfg(target_os = "windows")]
    if has_shot { viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom); }
    let options = NativeOptions { viewport, ..Default::default() };
    eframe::run_native("ThunderCraft", options, Box::new(move |cc| {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = PANEL_BG;
        visuals.window_fill = TOP_BG;
        visuals.faint_bg_color = Color32::from_rgb(48, 48, 48);
        visuals.extreme_bg_color = Color32::from_rgb(28, 28, 28);
        visuals.selection.bg_fill = Color32::from_rgb(0, 102, 204);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(54, 54, 54);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(70, 70, 70);
        visuals.widgets.active.bg_fill = Color32::from_rgb(88, 88, 88);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TXT);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
        cc.egui_ctx.set_visuals(visuals);
        let mut app = ImageApp::new(folder, initial_file, screenshot_path, initial_mode);
        if start_automation_demo {
            app.show_automation = true;
        }
        if start_faces_demo {
            let demo = faces::stage_faces_demo();
            app.navigate_to(demo.clone());
            app.mode = Mode::People;
            app.face_demo_seed(&demo);
            if start_faces_person_demo {
                if let Some(s) = app.face_ui.summaries.iter().find(|s| s.person.name.starts_with("Maya")) {
                    app.face_ui.selected_person = Some(s.person.id);
                    app.face_ui.edit_for = None;
                }
            }
        }
        if start_settings_demo {
            app.show_settings = true;
        }
        if start_nudges_off {
            // Screenshot staging only: in-memory, never saved.
            app.settings.show_blurry_nudges = false;
            app.settings.show_subjectless_nudges = false;
        }
        if start_descriptions_demo {
            let demo = stage_descriptions_demo();
            let first = demo.join("Document_20260321_0014.jpg");
            app.navigate_to(demo);
            // After navigate_to: starting the load clears both
            // pending slots, so they are set for the listing that
            // is already on its way. Screenshot runs drain that
            // load synchronously inside navigate_to, though, so
            // when the photo is already listed select it directly
            // (the pending path still covers interactive runs).
            app.pending_select_paths = Some(vec![first.clone()]);
            if let Some(i) = app.photos.iter().position(|p| p.path == first) {
                app.selected = vec![i];
                app.focused = Some(i);
                app.last_clicked = Some(i);
            }
            if start_descriptions_view {
                // The big View falls back to the focused photo, so
                // select-by-path above plus View mode is enough
                // once the listing lands.
                if let Some(i) = app.photos.iter().position(|p| p.path == first) {
                    app.open_in_view(i);
                } else {
                    app.pending_focus_path = Some(first);
                    app.mode = Mode::View;
                }
            }
        }
        if control_requested {
            // ArtCraft-style JSON control channel: loopback only,
            // reporting this window's folder / selection / basket.
            // The server thread runs until the app exits with it.
            let snapshot = Arc::new(Mutex::new(automation::Json::Null));
            app.control_snapshot = Some(snapshot.clone());
            let bind = format!("127.0.0.1:{control_port}");
            std::thread::spawn(move || {
                automation::run_http_server(&bind, None, false, Some(snapshot));
            });
        }
        if start_blank_menu {
            if let Some(p) = app.photos.first() { app.clip_paths = vec![p.path.clone()]; app.clip_cut = false; }
            app.blank_menu_demo = true;
        }
        if let Some(copy) = start_drag_demo {
            // Stage a drag of the first photo, as if its button were
            // still down over a subfolder: draw_drag_ghost paints the
            // copy/move cursor at that folder and the update loop
            // keeps the payload (see drag_demo_copy).
            if let Some(p) = app.photos.first() {
                let path = p.path.clone();
                app.selected = vec![0];
                app.focused = Some(0);
                app.dragging_paths = Some(vec![path]);
                app.drag_demo_copy = Some(copy);
            }
        }
        if start_basket_empty {
            // At-launch state: open, blank basket pane.
            app.basket.clear();
            app.basket_open = true;
            app.status_msg.clear();
        }
        if start_basket_one {
            // After adding the selected picture (through the real
            // add path, from a closed strip, so the reopen shows).
            app.basket.clear();
            app.basket_open = false;
            app.add_selected_to_basket();
        }
        if start_basket_removed {
            // After adding and then removing it again: the same
            // blank pane as at launch.
            app.basket.clear();
            app.basket_open = false;
            app.add_selected_to_basket();
            app.remove_selected_from_basket();
        }
        if start_grouped { app.group_by = "File Type".to_string(); }
        if start_paste_conflict {
            // Two photos pasting onto their own names in this
            // folder: stage the clash question directly (nothing
            // is copied — the screenshot exits first). The -diff
            // and -nonimage flags stage the person's pictured
            // differing-photo and non-image clashes instead.
            let (targets, staged_dest): (Vec<PathBuf>, Option<PathBuf>) =
                if start_paste_conflict_diff || start_paste_conflict_nonimage {
                    match stage_conflict_demo(start_paste_conflict_nonimage) {
                        Some((src, dest)) => (vec![src], Some(dest)),
                        None => (Vec::new(), None),
                    }
                } else {
                    (app.photos.iter().take(2).map(|p| p.path.clone()).collect(), None)
                };
            if !targets.is_empty() {
                app.paste_conflict = Some(PasteConflictPending {
                    transfer: FileTransfer::Paste { cut: false, label: "Paste".to_string() },
                    targets,
                    dest_folder: staged_dest.unwrap_or_else(|| app.folder.clone()),
                    current_index: 0,
                    apply_all: false,
                    preview_mode: ConflictPreviewMode::Thumbnails,
                    scroll_unison: true,
                    options_open: start_paste_conflict_menu,
                    zoom: 1.0,
                    pan_dest: Vec2::ZERO,
                    pan_src: Vec2::ZERO,
                    rename_text: String::new(),
                    replace_focused: false,
                    info: None,
                });
                if let Some(p) = &mut app.paste_conflict {
                    let menu = p.options_open;
                    p.init_view();
                    // init_view closes the menu; reopen it when
                    // this staging flag asked for picture-65.
                    p.options_open = menu;
                }
            }
        }
        if start_path_edit { app.enter_path_edit(); }
        if start_cache_maintenance { app.show_cache_maintenance = true; }
        if start_crumb_drop {
            app.crumb_open = Some(drive_root_of(&app.folder.clone()).unwrap_or_else(|| PathBuf::from("C:\\")));
        }
        if let Some(tab) = start_batch_rename {
            let n = app.photos.len().min(3);
            if n > 0 {
                app.selected = (0..n).collect();
                app.focused = Some(0);
                app.last_clicked = Some(0);
            }
            app.rn_settings.template = "Photo_###".to_string();
            app.rn_settings.fixed_start = 1;
            if tab == RenameTab::SearchReplace {
                app.rn_settings.use_search = true;
                app.rn_settings.search = "2026".to_string();
                app.rn_settings.replace = "Holiday".to_string();
            }
            app.open_batch_rename();
            app.rn_tab = tab;
            app.rn_prev_settings = app.rn_settings.clone();
        }
        if start_rename_one {
            app.rename_text = app.rename_seed();
            app.rename_needs_focus = true;
            app.show_rename = true;
        }
        if start_resize_options {
            let n = app.photos.len().min(3);
            if n > 0 { app.selected = (0..n).collect(); app.focused = Some(0); app.last_clicked = Some(0); }
            app.open_resize();
            app.resize_options_before = app.resize_options.clone();
            app.show_resize_options = true;
        }
        if let Some(m) = start_resize {
            let n = app.photos.len().min(3);
            if n > 0 { app.selected = (0..n).collect(); app.focused = Some(0); app.last_clicked = Some(0); }
            app.resize_spec.mode = m;
            app.open_resize();
            app.resize_spec.mode = m;
            if let Some(code) = start_resize_format {
                app.resize_options.output_format = code.to_string();
                app.resize_options_before = app.resize_options.clone();
                app.resize_format_before = app.resize_options.clone();
                app.show_resize_options = true;
                match code {
                    "JPG" => app.show_jpeg_options = true,
                    "PNG" => app.show_resize_png_options = true,
                    _ => app.show_resize_format_generic = true,
                }
            }
        }
        if start_resize_single_pixels {
            // Picture-55: a SINGLE selected photo at Size in pixels
            // (Reduce only, aspect preserved, Fit within: Width and
            // height), so the title reads "Resize Image". The fields
            // start at the default 720x720 box but open_resize now
            // reshapes them to this photo's own proportions (720x332
            // for the 880x406 sample; 720x510 for a 755x535 photo) —
            // the person's follow-up complaint was exactly the square
            // box. The bottom bar then also carries the Selected
            // Folder note after this photo's actual dimensions, as
            // pictured; folder selection is applied AFTER open_resize
            // captured its one target.
            if !app.photos.is_empty() {
                let idx = app.photos.iter().position(|p| p.name == "20261021_184749.jpg").unwrap_or(0);
                app.selected_folders.clear();
                app.selected = vec![idx];
                app.focused = Some(idx);
                app.last_clicked = Some(idx);
            }
            app.resize_spec = ResizeSpec { mode: 1, pixel_width: 720, pixel_height: 720, resize_kind: 1, preserve_aspect: true, fit_within: 2, ..ResizeSpec::default() };
            app.open_resize();
            // No second assignment: open_resize linked the fields to
            // the photo's shape (and set the reference size); forcing
            // 720x720 back here was the bug being photographed.
            if let Some(f) = app.folders.first().cloned() {
                app.selected_folders = vec![f.clone()];
                app.set_status(format!("Selected Folder \"{}\" — Delete, Move… and Rename act on this folder. Double-click to open it.", display_name_for_path(&f)));
            }
        }
        if let Some(which) = start_convert {
            // Photograph the Convert dialog as pictured (45): JPG
            // selected, same folder, Ask, the preserve ticks on —
            // regardless of any saved Last Used preset on this PC.
            if !app.photos.is_empty() { app.selected = vec![0]; app.focused = Some(0); app.last_clicked = Some(0); }
            app.convert = ConvertSettings::default();
            match which {
                "jpeg" => app.convert.format_idx = convert_format_idx("JPG"),
                "png" => app.convert.format_idx = convert_format_idx("PNG"),
                _ => {}
            }
            app.open_convert(false);
            if which == "jpeg" {
                app.convert_before = app.convert.clone();
                app.show_convert_jpeg = true;
            } else if which == "png" {
                app.convert_before = app.convert.clone();
                app.show_convert_png = true;
            }
        }
        if start_progress_demo {
            if !app.photos.is_empty() { app.selected = vec![0]; app.focused = Some(0); app.last_clicked = Some(0); }
            let current = app.photos.first().map(|p| p.name.clone()).unwrap_or_else(|| "photo.jpg".to_string());
            let mut prog = OpProgress::new("Convert file format".to_string(), current, 5);
            prog.done = 2;
            // Mid-write, as a JPG conversion's per-line reports stage
            // it: halfway through the WRITING → WRITTEN span.
            let mid_write = FILE_STAGE_WRITING + 0.5 * (FILE_STAGE_WRITTEN - FILE_STAGE_WRITING);
            prog.set_file_progress(mid_write, "Writing JPG — line 2000 of 4000");
            app.op_progress = Some(prog);
        }
        if start_choose_props {
            let n = app.photos.len().min(1);
            if n > 0 { app.selected = (0..n).collect(); app.focused = Some(0); app.last_clicked = Some(0); }
            // The person's picture-41 example: Height by Width.
            app.rn_settings.template = "<Image Attributes:Height> by <Image Attributes:Width>".to_string();
            app.open_batch_rename();
            app.rn_tab = RenameTab::Template;
            app.rn_prev_settings = app.rn_settings.clone();
            app.chosen_props.insert("Image Attributes|Height".to_string());
            app.chosen_props.insert("Image Attributes|Width".to_string());
            app.show_choose_props = true;
        }
        if start_batch_rename_case {
            // Photograph the File name case dropdown open (the person's
            // black-on-dark sample), with "both to lowercase" selected
            // as in their picture.
            let n = app.photos.len().min(3);
            if n > 0 {
                app.selected = (0..n).collect();
                app.focused = Some(0);
                app.last_clicked = Some(0);
            }
            app.rn_settings.template = "Photo_###".to_string();
            app.rn_settings.fixed_start = 1;
            app.rn_settings.case_idx = 3;
            app.open_batch_rename();
            app.rn_tab = RenameTab::Template;
            app.rn_prev_settings = app.rn_settings.clone();
            app.rn_case_force_open = true;
        }
        Box::new(app)
    }))
}

#[cfg(test)]
mod folder_selection_tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let root = env::temp_dir().join(format!("craft_photo_folder_test_{}_{}_{}", tag, std::process::id(), std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn photo_by_name(app: &ImageApp, name: &str) -> Photo {
        app.photos.iter().find(|p| p.name == name).expect("photo listed").clone()
    }

    /// Poll a background folder load to completion (the way update
    /// does between frames).
    fn poll_until_loaded(app: &mut ImageApp) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.folder_loading && Instant::now() < deadline {
            app.poll_folder_load();
            std::thread::sleep(Duration::from_millis(2));
        }
        app.poll_folder_load();
        assert!(!app.folder_loading, "background load never finished");
    }

    #[test]
    fn basket_strip_is_the_same_pane_at_launch_on_add_and_on_remove() {
        // The person's basket complaint: its representation changed
        // between first launch, adding a picture and removing it
        // again. The strip is now the same fixed pane in all three
        // states - blank when empty, pictures when added - and only
        // adding reopens it if it had been closed; removing never
        // closes it.
        let root = temp_root("basket_states");
        let a_path = root.join("a.png");
        image::RgbImage::from_pixel(80, 50, image::Rgb([180, 60, 60])).save(&a_path).unwrap();
        let db = env::temp_dir().join(format!(
            "thundercraft-basket-states-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());

        // At launch: empty basket, strip open (blank pane).
        assert!(app.basket.is_empty(), "basket starts empty at launch");
        assert!(app.basket_open, "basket strip is open at launch");

        let idx = app.photos.iter().position(|p| p.name == "a.png").expect("a.png listed");
        app.selected = vec![idx];
        app.focused = Some(idx);
        app.last_clicked = Some(idx);

        // Even from a closed strip, adding (Ctrl+B) reopens it with
        // the picture in it.
        app.basket_open = false;
        app.add_selected_to_basket();
        assert_eq!(app.basket, vec![a_path.clone()], "added picture is in the basket");
        assert!(app.basket_open, "adding a picture reopened the strip");

        // Removing (Alt+X) empties it again but leaves the same
        // strip open - back to the blank launch pane, not closed.
        app.remove_selected_from_basket();
        assert!(app.basket.is_empty(), "removed picture leaves the basket empty");
        assert!(app.basket_open, "removing the last picture keeps the strip open");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn default_viewer_registration_points_picture_extensions_at_the_exe() {
        // File > Set as Default Image Viewer registers the current
        // exe under HKCU only (no admin): a ProgId whose open
        // command launches "<exe>" "%1" (so a double-clicked photo
        // opens straight in View), and every common picture
        // extension class pointing at that ProgId.
        let exe = PathBuf::from(r"C:\Photos\thundercraft.exe");
        let cmds = default_viewer_reg_commands(&exe);
        let joined: Vec<String> = cmds.iter().map(|c| c.join(" ")).collect();
        assert!(joined.iter().all(|c| c.starts_with("add HKCU\\Software\\Classes\\")), "HKCU only: {joined:?}");
        assert!(joined.iter().any(|c| c.contains(r#""C:\Photos\thundercraft.exe" "%1""#)), "open command passes the clicked file: {joined:?}");
        for ext in DEFAULT_VIEWER_EXTS {
            assert!(joined.iter().any(|c| c.contains(&format!(r"HKCU\Software\Classes\.{ext}")) && c.contains(DEFAULT_VIEWER_PROGID)), ".{ext} points at the ProgId");
        }
        assert!(!joined.iter().any(|c| c.contains("HKLM")), "never writes HKLM (no admin): {joined:?}");
    }

    #[test]
    fn cache_remembers_folders_refreshes_edits_and_forgets_gone_photos() {
        let root = temp_root("cache_lifecycle");
        let sub = root.join("Sub");
        fs::create_dir_all(&sub).unwrap();
        let a_path = root.join("a.png");
        let b_path = root.join("b.png");
        let c_path = sub.join("c.png");
        image::RgbImage::from_pixel(120, 60, image::Rgb([200, 40, 40])).save(&a_path).unwrap();
        image::RgbImage::from_pixel(90, 90, image::Rgb([40, 40, 200])).save(&b_path).unwrap();
        image::RgbImage::from_pixel(50, 50, image::Rgb([40, 200, 40])).save(&c_path).unwrap();
        let db = env::temp_dir().join(format!(
            "thundercraft-cache-lifecycle-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());
        let cache = app.photo_cache.clone().expect("cache database opens");
        let lock = || cache.lock().unwrap();

        // First visit caches both photos' metadata (and hashes).
        {
            let c = lock();
            let ea = c.get(&a_path).expect("a.png cached on first visit");
            assert_eq!((ea.width, ea.height), (120, 60));
            assert!(!ea.file_hash.is_empty(), "file hash stored");
            assert!(c.get(&b_path).is_some());
            assert_eq!(c.get(&a_path).unwrap().blurry, None, "AI fields unknown this pass");
        }

        // A stored thumbnail survives a plain re-entry while the
        // file is unchanged (the fast path).
        lock().put_thumbnail(&a_path, b"OLDSHOULDGO").unwrap();
        app.load_folder();
        assert!(lock().has_thumbnail(&a_path), "unchanged file keeps its cached thumbnail");

        // Edit a.png (new size): re-entering refreshes the entry
        // and drops the stale thumbnail.
        std::thread::sleep(std::time::Duration::from_millis(35));
        image::RgbImage::from_pixel(200, 70, image::Rgb([30, 30, 30])).save(&a_path).unwrap();
        app.load_folder();
        {
            let c = lock();
            let ea = c.get(&a_path).expect("a.png still cached");
            assert_eq!((ea.width, ea.height), (200, 70), "edited file's entry was rebuilt");
            assert!(!c.has_thumbnail(&a_path), "stale thumbnail dropped on refresh");
        }

        // Delete b.png outside the app: entering the folder again
        // prunes its cache row.
        fs::remove_file(&b_path).unwrap();
        app.load_folder();
        assert!(lock().get(&b_path).is_none(), "gone photo pruned on folder entry");

        // Rename a.png inside the app: the cache row follows.
        let idx = app.photos.iter().position(|p| p.name == "a.png").expect("a.png listed");
        app.selected = vec![idx];
        app.focused = Some(idx);
        app.last_clicked = Some(idx);
        app.rename_single_execute("renamed");
        assert!(lock().get(&root.join("renamed.png")).is_some(), "row followed the rename");
        assert!(lock().get(&a_path).is_none());

        // Browse the subfolder (caching c.png), then exclude the
        // branch: its cached rows go and the branch reads excluded.
        app.navigate_to(sub.clone());
        assert!(lock().get(&c_path).is_some(), "subfolder photo cached when browsed");
        app.exclude_folder_from_cache(&sub);
        {
            let c = lock();
            assert!(c.get(&c_path).is_none(), "excluded branch rows removed");
            assert!(c.is_excluded(&c_path));
        }
        app.include_folder_in_cache(&sub);
        assert!(!lock().is_excluded(&c_path));

        drop(lock());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn background_folder_load_returns_at_once_and_fills_in_progressively() {
        // The person's folder-switch freeze: opening a folder must
        // not block on reading/hashing every photo. The load starts
        // on a worker thread and the listing/details arrive through
        // poll_folder_load; a selection requested during the load
        // is restored by path when the listing lands.
        let root = temp_root("bgload");
        let sub = root.join("Sub");
        fs::create_dir_all(&sub).unwrap();
        let mut first: Option<PathBuf> = None;
        for i in 0..12 {
            let p = root.join(format!("p{:02}.png", i));
            image::RgbImage::from_pixel(60 + i, 40, image::Rgb([i as u8 * 17, 90, 140]))
                .save(&p)
                .unwrap();
            if i == 3 { first = Some(p); }
        }
        let sub_pic = sub.join("inside.png");
        image::RgbImage::from_pixel(50, 50, image::Rgb([10, 200, 10])).save(&sub_pic).unwrap();
        let db = env::temp_dir().join(format!(
            "thundercraft-bgload-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());

        // Start a fresh load the interactive way (no test drain):
        // starting it must come back at once, not after every
        // photo has been read and hashed.
        let started = Instant::now();
        app.start_folder_load();
        assert!(started.elapsed() < Duration::from_secs(2), "starting a folder load blocked");
        let want = first.expect("p03 created");
        app.pending_select_paths = Some(vec![want.clone()]);

        // Poll the way update() does until the worker finishes.
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.folder_loading && Instant::now() < deadline {
            app.poll_folder_load();
            std::thread::sleep(Duration::from_millis(2));
        }
        app.poll_folder_load();
        assert!(!app.folder_loading, "background load never finished");
        assert_eq!(app.photos.len(), 12, "all photos listed");
        assert!(
            app.photos.iter().all(|p| p.width > 0 && p.height > 0),
            "every photo enriched with its real dimensions"
        );
        assert_eq!(app.folders, vec![sub.clone()], "subfolder listed");
        assert_eq!(
            app.folder_previews.get(&sub).map(|v| v.len()).unwrap_or(0),
            1,
            "folder preview picture arrived after the listing"
        );
        assert_eq!(app.selected_paths(), vec![want], "pending selection restored by path");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn description_sidecars_are_hidden_stored_and_searchable() {
        // Bulk-Photo-Descriptor: `<stem>.txt` beside a photo is
        // its description — hidden from the listing, stored in
        // the cache with its blurry/subjectless tag scores, and
        // found by searching its words or the quality words.
        let root = temp_root("sidecars");
        for name in ["blurry_shot.png", "jets.png", "plain.png"] {
            image::RgbImage::from_pixel(80, 60, image::Rgb([120, 90, 60]))
                .save(root.join(name))
                .unwrap();
        }
        fs::write(
            root.join("blurry_shot.txt"),
            "**Blurry Photo**-9\n\nThis image shows a person seated in a chair. The image is soft and shows camera shake.",
        )
        .unwrap();
        fs::write(
            root.join("jets.txt"),
            "The image captures a breathtaking aerial display by the Snowbirds, a renowned aerobatic team.",
        )
        .unwrap();
        // Neither of these belongs to a photo: both stay out of
        // the listing too (no tile is made for any .txt), and
        // neither is attached to a photo.
        fs::write(root.join("context.txt"), "In 2013 we were at Walt Disney World.").unwrap();
        fs::write(root.join("blurry_shot_notes.txt"), "unrelated notes").unwrap();

        let db = env::temp_dir().join(format!(
            "thundercraft-sidecars-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());
        app.start_folder_load();
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.folder_loading && Instant::now() < deadline {
            app.poll_folder_load();
            std::thread::sleep(Duration::from_millis(2));
        }
        app.poll_folder_load();
        assert!(!app.folder_loading, "background load never finished");

        assert_eq!(app.photos.len(), 3, "sidecar .txt files are hidden, only photos listed");
        let blurry = photo_by_name(&app, "blurry_shot.png");
        assert_eq!(blurry.blurry, Some(9), "leading tag fills the blurry score");
        assert_eq!(blurry.subjectless, None);
        assert!(blurry.description.contains("person seated"));
        let jets = photo_by_name(&app, "jets.png");
        assert_eq!(jets.blurry, None, "a good photo gets no tag");
        assert!(jets.description.contains("Snowbirds"));
        let plain = photo_by_name(&app, "plain.png");
        assert!(plain.description.is_empty() && plain.blurry.is_none());

        // Stored: the cache row carries text + scores.
        {
            let cache = app.photo_cache.clone().expect("cache database opens");
            let g = cache.lock().unwrap();
            let row = g.get(&root.join("blurry_shot.png")).expect("cache row for described photo");
            assert_eq!(row.blurry, Some(9));
            assert!(row.description.contains("camera shake"));
            assert!(!row.description_path.is_empty(), "row knows its sidecar file");
        }

        // Searchable: description words and the quality words.
        let visible_names = |app: &ImageApp| -> Vec<String> {
            app.visible_indices().iter().map(|&i| app.photos[i].name.clone()).collect()
        };
        app.filter = "person seated".to_string();
        assert_eq!(visible_names(&app), vec!["blurry_shot.png"]);
        app.filter = "snowbirds".to_string();
        assert_eq!(visible_names(&app), vec!["jets.png"], "descriptor words are searchable");
        app.filter = "blurry:8".to_string();
        assert_eq!(visible_names(&app), vec!["blurry_shot.png"], "quality word tests the stored score");
        app.filter = "subjectless".to_string();
        assert!(visible_names(&app).is_empty());
        app.filter = "has-description".to_string();
        assert_eq!(visible_names(&app).len(), 2);
        app.filter.clear();
        assert_eq!(visible_names(&app).len(), 3);

        // Editing only the .txt (photo untouched) is picked up on
        // the next load: the sidecar stamp differs.
        fs::write(
            root.join("blurry_shot.txt"),
            "**Blurry Photo**-7 **Subjectless Photo**-7\n\nThe photograph is a KEEPER. Rows of wooden pews.",
        )
        .unwrap();
        app.start_folder_load();
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.folder_loading && Instant::now() < deadline {
            app.poll_folder_load();
            std::thread::sleep(Duration::from_millis(2));
        }
        app.poll_folder_load();
        let blurry = photo_by_name(&app, "blurry_shot.png");
        assert_eq!(blurry.blurry, Some(7), "edited sidecar re-read without touching the photo");
        assert_eq!(blurry.subjectless, Some(7));
        assert!(blurry.description.contains("KEEPER"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn quality_nudges_can_be_switched_off_in_settings() {
        // Settings parsing: nudges on by default, each switch
        // remembered separately, junk lines ignored.
        assert_eq!(parse_app_settings(""), AppSettings::default());
        let parsed = parse_app_settings("show_blurry_nudges=0\nshow_subjectless_nudges=1\njunk=x\n");
        assert!(!parsed.show_blurry_nudges);
        assert!(parsed.show_subjectless_nudges);

        // The switches gate the badges the viewer shows, and
        // nothing else: the scores and the search stay.
        let root = temp_root("nudges");
        image::RgbImage::from_pixel(80, 60, image::Rgb([200, 120, 40]))
            .save(root.join("shot.png"))
            .unwrap();
        fs::write(
            root.join("shot.txt"),
            "**Blurry Photo**-9 **Subjectless Photo**-7\n\nA soft shot of nothing in particular.",
        )
        .unwrap();
        // A same-stem .md beside a photo is not its description.
        fs::write(root.join("shot.md"), "**Blurry Photo**-1\n\nWrong text.").unwrap();
        let db = env::temp_dir().join(format!(
            "thundercraft-nudges-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());
        poll_until_loaded(&mut app);
        let shot = photo_by_name(&app, "shot.png").clone();
        assert_eq!((shot.blurry, shot.subjectless), (Some(9), Some(7)), "tag scores win, .md ignored");

        app.settings = AppSettings { show_blurry_nudges: true, show_subjectless_nudges: true };
        assert_eq!(app.visible_quality_badges(&shot).len(), 2, "both nudges shown by default");
        app.settings.show_blurry_nudges = false;
        assert_eq!(
            app.visible_quality_badges(&shot),
            vec![("Subjectless 7".to_string(), false)],
            "blurry nudge hidden, subjectless still shown"
        );
        app.settings.show_subjectless_nudges = false;
        assert!(app.visible_quality_badges(&shot).is_empty(), "both nudges hidden");

        // Hiding the nudges does not hide the photo from a
        // quality-word search, and the description text stays.
        app.filter = "blurry:8".to_string();
        assert_eq!(app.visible_indices().len(), 1, "blurry search still finds it");
        assert!(shot.description.contains("nothing in particular"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn description_sidecar_travels_through_rename_duplicate_move_and_delete() {
        // The sidecar is part of its photo: app jobs carry it
        // along on rename/duplicate/move, and delete the photo's
        // description with the photo.
        let root = temp_root("sidecar_travel");
        let dest = root.join("moved_here");
        fs::create_dir_all(&dest).unwrap();
        image::RgbImage::from_pixel(80, 60, image::Rgb([200, 120, 40]))
            .save(root.join("shot.png"))
            .unwrap();
        fs::write(
            root.join("shot.txt"),
            "**Blurry Photo**-9\n\nA soft, smeared shot of a lakeside beach.",
        )
        .unwrap();
        let db = env::temp_dir().join(format!(
            "thundercraft-travel-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());
        poll_until_loaded(&mut app);
        assert_eq!(app.photos.len(), 1, "the .txt is not a listing item");
        assert_eq!(app.photos[0].blurry, Some(9));

        let index_of = |app: &ImageApp, name: &str| {
            app.photos.iter().position(|p| p.name == name).expect("photo listed")
        };

        // Rename (F2 path): text file follows the new stem.
        let i = app.photos.iter().position(|p| p.name == "shot.png").expect("photo listed");
        app.selected = vec![i];
        app.focused = Some(i);
        app.rename_single_execute("renamed");
        poll_until_loaded(&mut app);
        assert!(root.join("renamed.png").exists());
        assert!(root.join("renamed.txt").exists(), "description renamed with its photo");
        assert!(!root.join("shot.txt").exists());
        let renamed = app.photos[index_of(&app, "renamed.png")].clone();
        assert_eq!(renamed.blurry, Some(9), "scores survive the rename");
        assert!(renamed.description.contains("lakeside beach"));

        // Duplicate: the copy gets its own sidecar.
        app.duplicate_paths(vec![renamed.path.clone()]);
        app.drain_op_job();
        poll_until_loaded(&mut app);
        assert!(root.join("renamed_copy.png").exists());
        assert!(root.join("renamed_copy.txt").exists(), "duplicate carries a copy of the description");
        assert!(root.join("renamed.txt").exists(), "original description untouched");

        // Move to another folder: the sidecar moves with it.
        let copy_path = root.join("renamed_copy.png");
        assert!(app.begin_file_transfer(FileTransfer::MoveTo, vec![copy_path.clone()], dest.clone()));
        app.drain_op_job();
        poll_until_loaded(&mut app);
        assert!(dest.join("renamed_copy.png").exists());
        assert!(dest.join("renamed_copy.txt").exists(), "moved photo keeps its description beside it");
        assert!(!root.join("renamed_copy.txt").exists(), "description left the source folder with the photo");

        // Delete: photo and description go together.
        app.delete_paths(vec![dest.join("renamed_copy.png")]);
        app.drain_op_job();
        poll_until_loaded(&mut app);
        assert!(!dest.join("renamed_copy.png").exists());
        assert!(!dest.join("renamed_copy.txt").exists(), "deleted photo's description is deleted too");
        assert!(root.join("renamed.txt").exists(), "the other photo's description stays");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn cached_city_province_country_come_from_exif_iptc_only() {
        // The person's rule: city/province/country are filled from
        // EXIF/IPTC only — never worked out from GPS coordinates.
        let root = temp_root("cityrule");
        let p = root.join("place.jpg");
        image::RgbImage::from_pixel(20, 10, image::Rgb([9, 9, 9])).save(&p).unwrap();
        let base = || Photo {
            path: p.clone(),
            name: "place.jpg".to_string(),
            modified: 1_700_000_000,
            taken: 1_700_000_000,
            size: 0,
            width: 20,
            height: 10,
            ext: "jpg".to_string(),
            orientation: 1,
            // GPS present but no place metadata:
            gps: Some((43.65, -79.38)),
            meta: HashMap::new(),
            ..Default::default()
        };
        let mut photo = base();
        let e = cached_entry_for_photo(&photo);
        assert_eq!((e.city.as_str(), e.province.as_str(), e.country.as_str()), ("", "", ""),
            "GPS coordinates alone must not invent a city/province/country");
        assert_eq!(e.lat, Some(43.65), "the GPS itself is still stored");

        photo.meta.insert("iptc:city".to_string(), "Toronto".to_string());
        photo.meta.insert("iptc:state/province".to_string(), "Ontario".to_string());
        photo.meta.insert("iptc:country".to_string(), "Canada".to_string());
        let e = cached_entry_for_photo(&photo);
        assert_eq!((e.city.as_str(), e.province.as_str(), e.country.as_str()), ("Toronto", "Ontario", "Canada"),
            "IPTC place fields fill the cache row");

        photo.meta.clear();
        photo.meta.insert("exif:city".to_string(), "Toronto".to_string());
        photo.meta.insert("exif:country".to_string(), "Canada".to_string());
        let e = cached_entry_for_photo(&photo);
        assert_eq!((e.city.as_str(), e.country.as_str()), ("Toronto", "Canada"),
            "EXIF place fields are honoured too");
        assert_eq!(e.file_hash.len(), 64, "stored hash is a full SHA-256");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn xmp_place_fields_fill_the_cache_without_gps_lookup() {
        // Modern photos often carry their IPTC place names only in
        // XMP (JPEG APP1 "http://ns.adobe.com/xap/1.0/"), not in the
        // Photoshop APP13 IPTC block. The person's rule stays the
        // same: city/province/country come from the file's own
        // metadata — here XMP attribute + element forms — and the
        // GPS coordinates alone never invent a place.
        let root = temp_root("xmpcity");
        let p = root.join("xmp_place.jpg");
        let xmp = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\"><rdf:Description photoshop:City=\"Toronto &amp; York\" photoshop:State=\"Ontario\"><photoshop:Country>Canada</photoshop:Country></rdf:Description></rdf:RDF></x:xmpmeta>";
        let mut bytes: Vec<u8> = vec![0xFF, 0xD8];
        let payload = format!("http://ns.adobe.com/xap/1.0/\0{}", xmp);
        let seglen = (payload.len() + 2) as u16;
        bytes.extend_from_slice(&[0xFF, 0xE1]);
        bytes.extend_from_slice(&seglen.to_be_bytes());
        bytes.extend_from_slice(payload.as_bytes());
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        fs::write(&p, &bytes).unwrap();

        let map = read_iptc_map(&p);
        assert_eq!(map.get("iptc:city").map(|s| s.as_str()), Some("Toronto & York"),
            "XMP attribute city, XML-unescaped");
        assert_eq!(map.get("iptc:state/province").map(|s| s.as_str()), Some("Ontario"),
            "XMP attribute state/province");
        assert_eq!(map.get("iptc:country").map(|s| s.as_str()), Some("Canada"),
            "XMP element country");

        let photo = Photo {
            path: p.clone(), name: "xmp_place.jpg".to_string(),
            modified: 1_700_000_000, taken: 1_700_000_000, size: bytes.len() as u64,
            width: 20, height: 10, ext: "jpg".to_string(), orientation: 1,
            gps: Some((43.65, -79.38)), meta: map,
            ..Default::default()
        };
        let e = cached_entry_for_photo(&photo);
        assert_eq!((e.city.as_str(), e.province.as_str(), e.country.as_str()),
            ("Toronto & York", "Ontario", "Canada"),
            "cache row fills place fields from the file's XMP/IPTC metadata");
        assert_eq!(e.lat, Some(43.65), "GPS still stored as coordinates only");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_click_selected_folder_can_be_renamed_copied_moved_and_deleted() {
        let root = temp_root("ops");
        let sub = root.join("Holiday 2026");
        fs::create_dir_all(sub.join("nested")).unwrap();
        fs::write(sub.join("a.txt"), b"hello").unwrap();
        fs::write(sub.join("nested").join("b.txt"), b"world").unwrap();

        // App opens on this folder; the subfolder is "selected" by one click.
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.selected_folders = vec![sub.clone()];
        assert_eq!(app.target_paths(), vec![sub.clone()], "file actions must target the selected folder");
        assert_eq!(app.rename_seed(), "Holiday 2026");

        // Rename (F2 path): folder keeps its full new name, stays selected.
        app.rename_single_execute("Trip 2026");
        let renamed = root.join("Trip 2026");
        assert!(renamed.is_dir(), "folder should have been renamed");
        assert_eq!(app.selected_folders, vec![renamed.clone()], "renamed folder should remain selected");

        // Copy the whole folder tree to a new location.
        let copy_dest_root = root.join("copies");
        fs::create_dir_all(&copy_dest_root).unwrap();
        let copied = copy_dest_root.join("Trip 2026");
        assert!(ImageApp::copy_recursive(&renamed, &copied));
        assert_eq!(fs::read_to_string(copied.join("nested").join("b.txt")).unwrap(), "world");

        // Move it (rename across the same volume), then delete the copy.
        let moved_root = root.join("moved_to");
        fs::create_dir_all(&moved_root).unwrap();
        let moved = moved_root.join("Trip 2026");
        assert!(ImageApp::move_path(&copied, &moved));
        assert!(!copied.exists() && moved.join("a.txt").exists());
        app.selected_folders = vec![moved.clone()];
        app.delete_paths(app.target_paths()); app.drain_op_job();
        assert!(!moved.exists(), "selected folder should be deleted with its contents");
        assert!(renamed.join("a.txt").exists(), "original must be untouched by copy/move/delete of the copy");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fitted_rect_keeps_each_photos_own_ratio_centred_in_its_box() {
        let space = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(200.0, 140.0));
        // Wide landscape photo: fills the width, empty cell colour above/below.
        let wide = fitted_rect(space, Vec2::new(400.0, 184.0));
        assert!((wide.width() - 200.0).abs() < 0.01);
        assert!((wide.height() / wide.width() - 184.0 / 400.0).abs() < 0.001);
        assert!((wide.center().y - space.center().y).abs() < 0.01);
        // Tall portrait photo: fills the height, empty cell colour either side.
        let tall = fitted_rect(space, Vec2::new(184.0, 400.0));
        assert!((tall.height() - 140.0).abs() < 0.01);
        assert!(tall.width() < tall.height());
        assert!((tall.width() / tall.height() - 184.0 / 400.0).abs() < 0.001);
        assert!((tall.center().x - space.center().x).abs() < 0.01);
        // Near-square photo stays near-square.
        let square = fitted_rect(space, Vec2::new(300.0, 290.0));
        assert!((square.width() / square.height() - 300.0 / 290.0).abs() < 0.001);
    }

    #[test]
    fn fitted_zoom_shrinks_to_fit_but_never_enlarges_past_100_percent() {
        // The person's portrait example (704x1520): in a window area of
        // about 1080x685 it fits by height at ~45% — not 100%.
        let z = fitted_zoom(Vec2::new(1080.0, 685.0), Vec2::new(704.0, 1520.0));
        assert!((z - 685.0 / 1520.0).abs() < 0.001, "fit zoom {z}");
        assert_eq!(view_percent(z), 45);
        // Same photo in a taller window reads a higher fitted scale:
        // the percentage is the real display scale, so it changes with
        // the window instead of always saying 100%.
        let tall = fitted_zoom(Vec2::new(1920.0, 1080.0), Vec2::new(704.0, 1520.0));
        assert_eq!(view_percent(tall), 71);
        // A photo smaller than the window is NOT enlarged past 100%:
        // it sits at its true pixel size in a 1080p or 720p window alike.
        assert_eq!(fitted_zoom(Vec2::new(1920.0, 1080.0), Vec2::new(880.0, 406.0)), 1.0);
        assert_eq!(fitted_zoom(Vec2::new(1280.0, 720.0), Vec2::new(880.0, 406.0)), 1.0);
        // A large photo shrinks: 4000x1848 in 1200x600 -> 30% (the
        // percentage the original shows for that picture).
        let big = fitted_zoom(Vec2::new(1200.0, 600.0), Vec2::new(4000.0, 1848.0));
        assert_eq!(view_percent(big), 30);
        // Scale is absolute: fit 45%, actual pixels 100%, zoomed-in 200%.
        assert_eq!(view_percent(0.45), 45);
        assert_eq!(view_percent(1.0), 100);
        assert_eq!(view_percent(2.0), 200);
    }

    #[test]
    fn press_and_hold_anchors_on_the_cursor_point_and_pan_is_clamped() {
        // Fitted portrait centred in an 800x600 window at 45%; the user
        // presses at (500,350). At 100% the same image point must still
        // be under the cursor.
        let rect_center = egui::pos2(400.0, 300.0);
        let point = egui::pos2(500.0, 350.0);
        let pan = hold_pan_for_point(rect_center, rect_center, 0.45, point);
        let center100 = rect_center + pan;
        let under_before = (point - rect_center) / 0.45;
        let under_after = point - center100;
        assert!((under_before.x - under_after.x).abs() < 0.01, "{under_before:?} vs {under_after:?}");
        assert!((under_before.y - under_after.y).abs() < 0.01);
        // Clamping: a fitted (smaller) image cannot be panned off
        // centre; an overflowing 100% portrait (704x1520 in 800x600)
        // pans only until its edges reach the window edges.
        assert_eq!(clamp_pan(Vec2::new(50.0, -80.0), Vec2::new(800.0, 600.0), Vec2::new(400.0, 300.0)), Vec2::ZERO);
        let clamped = clamp_pan(Vec2::new(9999.0, -9999.0), Vec2::new(800.0, 600.0), Vec2::new(704.0, 1520.0));
        assert_eq!(clamped.x, 0.0);
        assert!((clamped.y + (1520.0 - 600.0) / 2.0).abs() < 0.01, "clamped {clamped:?}");
    }

    #[test]
    fn sample_photos_ignore_cached_real_coordinates() {
        // Privacy regression (the person's "map view shows my
        // location — clear that"): a cache row written by an older
        // build for a *sample* photo must never put the demo map on
        // a real place. The sample always gets the generic cluster;
        // a real photo's cached GPS is untouched.
        let sample_path = PathBuf::from(r"C:\Temp\craft_photo_sample\Pictures\Camera Roll\20261021_184749.jpg");
        let mut e = cache_db::CachedPhoto::default();
        e.path = sample_path.display().to_string();
        e.filename = "20261021_184749.jpg".to_string();
        e.lat = Some(1.0);
        e.lon = Some(2.0);
        let p = Photo::from_cached(&e).expect("cached sample builds");
        assert_eq!(p.gps, Some(sample_gps_for("20261021_184749.jpg")));
        let (la, lo) = p.gps.unwrap();
        assert!((43.64..43.67).contains(&la) && (-79.40..-79.37).contains(&lo),
            "sample pin stays in the generic downtown cluster: {la}, {lo}");

        let real_path = PathBuf::from(r"C:\Photos\real.jpg");
        let mut e2 = cache_db::CachedPhoto::default();
        e2.path = real_path.display().to_string();
        e2.filename = "real.jpg".to_string();
        e2.lat = Some(1.0);
        e2.lon = Some(2.0);
        let p2 = Photo::from_cached(&e2).expect("cached real photo builds");
        assert_eq!(p2.gps, Some((1.0, 2.0)), "real photos keep their own GPS");
    }

    #[test]
    fn osm_tile_math_puts_the_example_gps_on_the_openstreetmap_tile() {
        // A generic downtown point (43.6532, -79.3832): at zoom 15 the
        // slippy tile containing it is x=9158, y=11958. (No real
        // person's coordinates are used as a fixture.)
        assert_eq!(latlon_to_tile(43.6532, -79.3832, 15), (9158, 11958));
        assert_eq!(latlon_to_tile(43.6532, -79.3832, 14), (4579, 5979));
        assert_eq!(osm_tile_url(15, 9158, 11958), "https://tile.openstreetmap.org/15/9158/11958.png");
        // The point's world pixel lies inside that tile.
        let (wx, wy) = world_xy(43.6532, -79.3832, 15);
        assert_eq!((wx / TILE_PX).floor() as i64, 9158);
        assert_eq!((wy / TILE_PX).floor() as i64, 11958);
        // World <-> lat/lon round-trips back to the same coordinates.
        let (lat, lon) = latlon_from_world(wx, wy, 15);
        assert!((lat - 43.6532).abs() < 1e-9, "lat {lat}");
        assert!((lon - (-79.3832)).abs() < 1e-9, "lon {lon}");
        // The tile's lat/lon bounds contain the point.
        let (lat_n, lon_w) = latlon_from_world(9158.0 * TILE_PX, 11958.0 * TILE_PX, 15);
        let (lat_s, lon_e) = latlon_from_world(9159.0 * TILE_PX, 11959.0 * TILE_PX, 15);
        assert!(lat_s < 43.6532 && 43.6532 < lat_n, "{lat_s}..{lat_n}");
        assert!(lon_w < -79.3832 && -79.3832 < lon_e, "{lon_w}..{lon_e}");
        // Origin / edges clamp sensibly instead of wrapping tiles.
        assert_eq!(latlon_to_tile(0.0, -180.0, 2), (0, 2));
        assert_eq!(latlon_to_tile(85.0, 179.999, 2).0, 3);
    }

    #[test]
    fn map_pin_uses_the_same_projection_as_the_tiles() {
        // A photo exactly at the map centre must land on the rect
        // centre, and a photo 256 world-pixels east at zoom 15 must
        // land exactly one tile-width east — i.e. pins and tiles move
        // together under pan/zoom instead of drifting apart.
        let root = temp_root("map_pin");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let p = Photo {
            path: root.join("a.jpg"), name: "a.jpg".to_string(), modified: 0, taken: 0,
            size: 1, width: 10, height: 10, ext: "jpg".to_string(), orientation: 1,
            gps: Some((43.6532, -79.3832)), meta: HashMap::new(),
            ..Default::default()
        };
        app.photos = vec![p];
        app.map_tile_zoom = 15;
        app.map_center_ll = Some((43.6532, -79.3832));
        app.map_pan = Vec2::ZERO;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        assert_eq!(app.photo_xy(0, rect), rect.center());

        // One tile (256px at z15) further east in longitude:
        let lon_east = -79.3832 + 360.0 / (1i64 << 15) as f64;
        app.photos[0].gps = Some((43.6532, lon_east));
        let east = app.photo_xy(0, rect);
        assert!((east.x - (rect.center().x + 256.0)).abs() < 0.01, "east {east:?}");
        assert!((east.y - rect.center().y).abs() < 0.01, "east {east:?}");
        // Panning shifts pins and tiles by the same vector.
        app.map_pan = Vec2::new(37.0, -11.0);
        let panned = app.photo_xy(0, rect);
        assert!((panned.x - east.x - 37.0).abs() < 0.01 && (panned.y - east.y + 11.0).abs() < 0.01);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unique_dest_for_existing_folder_has_no_trailing_dot() {
        let root = temp_root("unique");
        let f = root.join("My.Folder");
        fs::create_dir_all(&f).unwrap();
        let dst = unique_dest(&f);
        assert_eq!(dst.file_name().unwrap().to_string_lossy(), "My.Folder_1");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explorer_copy_paste_cut_and_drag_rules() {
        // The person's rules, the Windows way: Ctrl+drag copies,
        // Shift+drag moves, a plain drag moves on the same drive
        // and copies to another drive.
        let src = Path::new("C:\\pics\\a.jpg");
        assert_eq!(drop_kind(&[src.to_path_buf()], Path::new("C:\\other"), true, false), DropKind::Copy);
        assert_eq!(drop_kind(&[src.to_path_buf()], Path::new("C:\\other"), false, true), DropKind::Move);
        assert_eq!(drop_kind(&[src.to_path_buf()], Path::new("C:\\other"), false, false), DropKind::Move);
        assert_eq!(drop_kind(&[src.to_path_buf()], Path::new("D:\\other"), false, false), DropKind::Copy);
        assert_eq!(drop_kind(&[src.to_path_buf()], Path::new("D:\\other"), true, false), DropKind::Copy);

        // Copying beside the original is Explorer's "- Copy" name.
        let root = temp_root("copyname");
        let orig = root.join("photo.jpg");
        fs::write(&orig, b"x").unwrap();
        assert_eq!(explorer_copy_name(&orig), root.join("photo - Copy.jpg"));
        fs::write(root.join("photo - Copy.jpg"), b"x").unwrap();
        assert_eq!(explorer_copy_name(&orig), root.join("photo - Copy (2).jpg"));
        assert_eq!(copy_dest_for(&orig, &root), root.join("photo - Copy (2).jpg"));
        let folder = root.join("Holiday");
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(explorer_copy_name(&folder), root.join("Holiday - Copy"));

        // Right-drag: a release that barely moved is just a
        // right-click (no menu); a release over a folder offers
        // the choice; a release over nowhere cancels.
        let targets = vec![
            (egui::Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(400.0, 400.0)), root.clone()),
            (egui::Rect::from_min_size(egui::pos2(100.0, 100.0), Vec2::new(80.0, 80.0)), root.join("Holiday")),
        ];
        assert_eq!(right_drag_dest(&targets, egui::pos2(10.0, 10.0), egui::pos2(12.0, 12.0)), None);
        assert_eq!(right_drag_dest(&targets, egui::pos2(10.0, 10.0), egui::pos2(50.0, 50.0)), Some(root.clone()));
        assert_eq!(right_drag_dest(&targets, egui::pos2(10.0, 10.0), egui::pos2(120.0, 120.0)), Some(root.join("Holiday")), "the tile on top of the blank area wins");
        assert_eq!(right_drag_dest(&targets, egui::pos2(10.0, 10.0), egui::pos2(900.0, 900.0)), None);

        // The Windows file clipboard block round-trips.
        let clip_paths = vec![PathBuf::from("C:\\pics\\a.jpg"), PathBuf::from("D:\\x b.png")];
        assert_eq!(parse_dropfiles_bytes(&dropfiles_bytes(&clip_paths)), clip_paths);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn drag_cursor_shows_plus_for_copy_and_plain_for_move() {
        // The person's ask: a different cursor for move vs copy, with
        // Explorer's small [+] on a copy and no + on a move — and the
        // cursor must always match what releasing would do
        // (drop_kind), flipping live with Ctrl/Shift/destination.
        let src = vec![PathBuf::from("C:\\pics\\a.jpg")];
        let same_drive = Path::new("C:\\other");
        let other_drive = Path::new("D:\\other");
        // Ctrl = copy (+ and Copy icon), Shift = move (no +, Move icon).
        let copy = drag_cursor_kind(&src, Some(same_drive), true, false, true);
        assert_eq!(copy, DragCursorKind::Copy);
        assert!(copy.shows_plus(), "a copy must show the [+] badge");
        assert_eq!(copy.cursor_icon(), egui::CursorIcon::Copy);
        let mv = drag_cursor_kind(&src, Some(same_drive), false, true, true);
        assert_eq!(mv, DragCursorKind::Move);
        assert!(!mv.shows_plus(), "a move must NOT show the [+] badge");
        assert_eq!(mv.cursor_icon(), egui::CursorIcon::Move);
        // Plain drag: same drive moves, another drive copies — so the
        // [+] appears/disappears just by crossing to the other drive.
        assert_eq!(drag_cursor_kind(&src, Some(same_drive), false, false, true), DragCursorKind::Move);
        let cross = drag_cursor_kind(&src, Some(other_drive), false, false, true);
        assert_eq!(cross, DragCursorKind::Copy);
        assert!(cross.shows_plus());
        // Ctrl+Shift together: Shift's move wins, as in drop_kind.
        assert_eq!(drag_cursor_kind(&src, Some(same_drive), true, true, true), DragCursorKind::Move);
        // Nowhere to land: NoDrop (no plus), whatever the modifiers.
        assert_eq!(drag_cursor_kind(&src, None, true, false, true), DragCursorKind::NoDrop);
        assert_eq!(drag_cursor_kind(&src, None, true, false, true).cursor_icon(), egui::CursorIcon::NoDrop);
        assert!(!drag_cursor_kind(&src, None, true, false, true).shows_plus());
        // A plain move back into the folder it already lives in does
        // nothing on release, so it must not advertise Move; Ctrl
        // there is a real copy ("- Copy") and keeps its [+].
        let home = Path::new("C:\\pics");
        assert_eq!(drag_cursor_kind(&src, Some(home), false, false, true), DragCursorKind::NoDrop);
        assert_eq!(drag_cursor_kind(&src, Some(home), false, true, true), DragCursorKind::NoDrop);
        assert_eq!(drag_cursor_kind(&src, Some(home), true, false, true), DragCursorKind::Copy);
        // A folder dropped into itself cannot move/copy at all.
        let folder = vec![PathBuf::from("C:\\pics\\Holiday")];
        assert_eq!(drag_cursor_kind(&folder, Some(Path::new("C:\\pics\\Holiday\\2026")), true, false, true), DragCursorKind::NoDrop);
        assert_eq!(drag_cursor_kind(&folder, Some(Path::new("C:\\pics\\Holiday")), false, true, true), DragCursorKind::NoDrop);
        // Right-button drag: undecided until release, so neither
        // Copy nor Move (and no [+]) — it offers the choice menu.
        let choose = drag_cursor_kind(&src, Some(same_drive), true, false, false);
        assert_eq!(choose, DragCursorKind::Choose);
        assert!(!choose.shows_plus());
        assert_eq!(drag_cursor_kind(&src, None, false, false, false), DragCursorKind::NoDrop);
        // Empty drags drop nowhere.
        assert_eq!(drag_cursor_kind(&[], Some(same_drive), true, false, true), DragCursorKind::NoDrop);
    }

    #[test]
    fn copy_cut_paste_and_drag_work_end_to_end() {
        // Ctrl+C/Ctrl+V, cut/paste, and drag copy/move against real
        // files — including Ctrl+drop in the same folder making a
        // copy (the person's report) and a plain drop back home
        // doing nothing.
        let root = temp_root("pastee2e");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let mk = |p: &Path| {
            image::RgbImage::from_pixel(8, 8, image::Rgb([200, 40, 40])).save(p).expect("test image");
        };
        mk(&src.join("a.jpg"));
        mk(&src.join("b.jpg"));
        mk(&src.join("c.jpg"));
        mk(&src.join("d.jpg"));
        #[cfg(target_os = "windows")]
        clear_clipboard_files(); // no stale Explorer files: the internal list is under test

        let mut app = ImageApp::new(Some(src.clone()), None, None, None);

        // Copy a.jpg to dst (Ctrl+C then Ctrl+V in another folder).
        app.clip_paths = vec![src.join("a.jpg")]; app.clip_cut = false;
        app.paste_into(Some(dst.clone())); app.drain_op_job();
        assert!(dst.join("a.jpg").exists(), "copy paste must land in dst");
        assert!(src.join("a.jpg").exists(), "copy paste keeps the original");

        // Cut b.jpg to dst (Ctrl+X then Ctrl+V moves it).
        app.clip_paths = vec![src.join("b.jpg")]; app.clip_cut = true;
        app.paste_into(Some(dst.clone())); app.drain_op_job();
        assert!(dst.join("b.jpg").exists() && !src.join("b.jpg").exists(), "cut paste must move the file");

        // Copy a.jpg into its own folder: Explorer's "- Copy".
        app.clip_paths = vec![src.join("a.jpg")]; app.clip_cut = false;
        app.paste_into(Some(src.clone())); app.drain_op_job();
        assert!(src.join("a - Copy.jpg").exists(), "same-folder copy must make 'a - Copy.jpg'");

        // Cut a.jpg back into its own folder: nothing happens.
        app.clip_paths = vec![src.join("a.jpg")]; app.clip_cut = true;
        assert!(!app.start_paste_job(vec![src.join("a.jpg")], src.clone(), true, "Move"), "same-folder move must be refused");
        app.drain_op_job();
        assert!(src.join("a.jpg").exists());

        // Ctrl+drag c.jpg to dst copies; plain drag a.jpg to dst
        // (same drive) moves it — but dst already holds the copy
        // made above, so the name-clash question must appear and
        // NOTHING moves until it is answered (no silent _1 name).
        app.drop_paths(vec![src.join("c.jpg")], dst.clone(), true, false); app.drain_op_job();
        assert!(dst.join("c.jpg").exists() && src.join("c.jpg").exists(), "Ctrl+drag must copy");
        app.drop_paths(vec![src.join("a.jpg")], dst.clone(), false, false); app.drain_op_job();
        assert!(app.paste_conflict.is_some(), "a same-name file in the destination must ask first");
        assert!(src.join("a.jpg").exists(), "nothing moves while the question is unanswered");
        assert!(!dst.join("a_1.jpg").exists(), "no silent unique _1 name is invented");
        app.answer_paste_conflict(ConflictChoice::Skip); app.drain_op_job();
        assert!(src.join("a.jpg").exists(), "Skip leaves the source where it was");
        assert!(dst.join("a.jpg").exists() && !dst.join("a_1.jpg").exists(), "Skip leaves the destination copy alone");

        // Ctrl+drag d.jpg onto its own folder copies it there;
        // a plain drop back home does nothing (no second copy).
        app.drop_paths(vec![src.join("d.jpg")], src.clone(), true, false); app.drain_op_job();
        assert!(src.join("d - Copy.jpg").exists(), "Ctrl+drop in the same folder must copy");
        app.drop_paths(vec![src.join("d.jpg")], src.clone(), false, false); app.drain_op_job();
        assert!(!src.join("d - Copy (2).jpg").exists(), "plain drop at home must do nothing");

        // The real Windows clipboard: what this app writes, it reads
        // back (Explorer's CF_HDROP + Preferred DropEffect).
        #[cfg(target_os = "windows")]
        {
            write_clipboard_files(&[dst.join("a.jpg")], true);
            let (paths, cut) = read_clipboard_files().expect("clipboard files must read back");
            assert_eq!(paths, vec![dst.join("a.jpg")]);
            assert!(cut, "a cut must be on the clipboard as a move");
            clear_clipboard_files();
            assert!(read_clipboard_files().is_none(), "a cleared clipboard reads as nothing");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn paste_name_clash_asks_replace_skip_cancel_and_apply_to_all() {
        // The person's answer to the open question: like the
        // original app, pasting/moving onto a same-name file asks
        // Replace/Skip/Cancel (with Apply to all for multi-file
        // pastes) instead of silently inventing a _1 name.
        let root = temp_root("pasteconflict");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let put = |p: &Path, txt: &str| { fs::write(p, txt).unwrap(); };
        put(&src.join("x.jpg"), "new-x");
        put(&src.join("y.jpg"), "new-y");
        put(&src.join("z.jpg"), "new-z");
        put(&src.join("w.jpg"), "new-w");
        put(&dst.join("x.jpg"), "old-x");
        put(&dst.join("y.jpg"), "old-y");

        let mut app = ImageApp::new(Some(src.clone()), None, None, None);

        // Replace: the destination file is overwritten, the
        // source stays (copy), and no _1 name appears. The job
        // starts at once and pauses at the clash (the dialog
        // shows as the progress reaches it); the clashing file
        // itself is untouched until answered.
        assert!(app.start_paste_job(vec![src.join("x.jpg")], dst.clone(), false, "Paste"), "the transfer starts right away");
        app.drain_op_job();
        assert!(app.paste_conflict.is_some(), "reaching the clash shows the dialog");
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "old-x", "the clashing file is untouched before the answer");
        app.answer_paste_conflict(ConflictChoice::Replace); app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "new-x");
        assert!(src.join("x.jpg").exists() && !dst.join("x_1.jpg").exists());
        assert!(app.paste_conflict.is_none());

        // Skip: both files keep their contents.
        put(&dst.join("x.jpg"), "old-x");
        app.start_paste_job(vec![src.join("x.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        app.answer_paste_conflict(ConflictChoice::Skip); app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "old-x");
        assert!(!dst.join("x_1.jpg").exists());

        // Cancel at the first file: nothing copied, moved or replaced.
        app.start_paste_job(vec![src.join("x.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict.is_some());
        app.cancel_paste_conflict(); app.drain_op_job();
        assert!(app.paste_conflict.is_none());
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "old-x");

        // Apply to all (Skip): the dialog shows for x (the first
        // clash the progress reaches); one ticked answer covers
        // y's later clash too, with no second dialog, and the
        // non-clashing z still copies.
        app.start_paste_job(vec![src.join("x.jpg"), src.join("y.jpg"), src.join("z.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert_eq!(app.paste_conflict.as_ref().map(|p| p.current_index), Some(0), "the dialog is up for the first clash only");
        assert!(!dst.join("z.jpg").exists(), "z has not been reached yet — the job is paused at x");
        app.paste_conflict.as_mut().unwrap().apply_all = true;
        app.answer_paste_conflict(ConflictChoice::Skip); app.drain_op_job();
        assert!(app.paste_conflict.is_none(), "Apply to all answers every remaining clash");
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "old-x");
        assert_eq!(fs::read_to_string(dst.join("y.jpg")).unwrap(), "old-y");
        assert_eq!(fs::read_to_string(dst.join("z.jpg")).unwrap(), "new-z", "non-clashing files still paste");
        assert!(src.join("x.jpg").exists() && src.join("y.jpg").exists());

        // Asked one by one (no Apply to all): the dialog shows
        // once per clash as the progress reaches it — Replace x,
        // the job resumes and pauses again at y, then Skip y.
        put(&dst.join("x.jpg"), "old-x");
        app.start_paste_job(vec![src.join("x.jpg"), src.join("y.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        app.answer_paste_conflict(ConflictChoice::Replace);
        app.drain_op_job();
        assert!(app.paste_conflict.is_some(), "the second clash shows the dialog again as it is reached");
        assert_eq!(app.paste_conflict.as_ref().map(|p| p.current_index), Some(1));
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "new-x", "x was replaced before the job paused at y");
        app.answer_paste_conflict(ConflictChoice::Skip); app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "new-x");
        assert_eq!(fs::read_to_string(dst.join("y.jpg")).unwrap(), "old-y");

        // Move + Replace: the source leaves, the destination is overwritten.
        put(&dst.join("x.jpg"), "old-x");
        put(&dst.join("w.jpg"), "old-w");
        app.start_paste_job(vec![src.join("w.jpg")], dst.clone(), true, "Move");
        app.drain_op_job();
        app.answer_paste_conflict(ConflictChoice::Replace); app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("w.jpg")).unwrap(), "new-w");
        assert!(!src.join("w.jpg").exists(), "a replaced move still moves the source");

        // Same-folder copy is NOT a clash: no question, Explorer's
        // "- Copy" name as before.
        app.start_paste_job(vec![src.join("x.jpg")], src.clone(), false, "Paste");
        assert!(app.paste_conflict.is_none(), "copying beside its own original must not ask");
        app.drain_op_job();
        assert!(src.join("x - Copy.jpg").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn confirm_file_replace_delete_and_rename_actions() {
        // The person's Confirm File Replace pictures, beyond
        // Replace/Skip: Rename-to (the two Delete buttons were
        // removed at the person's request), the pane facts
        // (bytes/date, dimensions/format, the stepped-up
        // suggested name) and the middle difference sentence.
        assert_eq!(conflict_rename_suggestion("20261203_215108.jpg"), "20261203_215109.jpg");
        assert_eq!(conflict_rename_suggestion("ResizeError.stg"), "ResizeError_2.stg");
        assert_eq!(conflict_rename_suggestion("holiday.jpg"), "holiday_2.jpg");
        assert_eq!(conflict_rename_suggestion("photo99"), "photo100");
        assert_eq!(fmt_commas(2659176), "2,659,176");
        assert_eq!(fmt_commas(950), "950");

        let root = temp_root("confirmreplace");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let put = |p: &Path, txt: &str| { fs::write(p, txt).unwrap(); };
        put(&src.join("x.jpg"), "new-x!");
        put(&dst.join("x.jpg"), "old-x");
        put(&src.join("y.jpg"), "new-y!");
        put(&dst.join("y.jpg"), "old-y");

        // Pane facts: the destination is smaller, so the
        // properties are not identical; the lines match the
        // picture's shape ("5 bytes, <date>", name). These stand-in
        // .jpg files hold text, so they have no picture dimensions
        // and the dimensions line is blank — exactly what a
        // non-image clash shows (ResizeError.stg picture).
        let d_info = conflict_file_info(&dst.join("x.jpg"));
        let s_info = conflict_file_info(&src.join("x.jpg"));
        assert!(!conflict_properties_identical(&d_info, &s_info));
        assert!(d_info.line1().starts_with("5 bytes, "), "got {}", d_info.line1());
        assert_eq!(d_info.line2(), "");
        assert_eq!(s_info.name, "x.jpg");

        // The middle sentence, word for word as pictured.
        let pic_dst = ConflictFileInfo { folder: "C:\\dest".into(), name: "20261203_215108.jpg".into(), bytes: 1_458_988, modified: 2_000_000_000, width: 1478, height: 3200, format: "jpeg".into(), is_dir: false, exists: true };
        let pic_src = ConflictFileInfo { folder: "C:\\src".into(), name: "20261203_215108.jpg".into(), bytes: 2_659_176, modified: 1_900_000_000, width: 1848, height: 4000, format: "jpeg".into(), is_dir: false, exists: true };
        assert_eq!(conflict_difference_message(&pic_dst, &pic_src),
            "Source file is larger. Destination file is newer. The source image has larger dimensions. The metadata tag 3 is different.");
        assert_eq!(conflict_difference_message(&pic_src, &pic_dst),
            "Destination file is larger. Source file is newer. The destination image has larger dimensions. The metadata tag 3 is different.");
        assert_eq!(conflict_difference_message(&pic_dst, &pic_dst),
            "The destination and source image properties are identical.");
        let stg_dst = ConflictFileInfo { folder: "C:\\dest".into(), name: "ResizeError.stg".into(), bytes: 101_824_440, modified: 1_900_000_000, width: 0, height: 0, format: "stg".into(), is_dir: false, exists: true };
        assert_eq!(conflict_difference_message(&stg_dst, &stg_dst),
            "The destination and source file properties are the same.");
        let stg_src = ConflictFileInfo { bytes: 200_000_000, modified: 1_800_000_000, ..stg_dst.clone() };
        assert_eq!(conflict_difference_message(&stg_dst, &stg_src),
            "Source file is larger. Destination file is newer.");
        put(&src.join("same.jpg"), "12345");
        put(&dst.join("same.jpg"), "abcde");
        assert!(conflict_properties_identical(
            &conflict_file_info(&dst.join("same.jpg")),
            &conflict_file_info(&src.join("same.jpg"))
        ), "same size, format and (zero) dimensions read as identical properties");

        let mut app = ImageApp::new(Some(src.clone()), None, None, None);

        // Replace: the incoming file takes the destination's
        // place (there are no Delete buttons any more).
        app.start_paste_job(vec![src.join("x.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict.is_some());
        app.answer_paste_conflict(ConflictChoice::Replace);
        app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "new-x!");
        assert!(src.join("x.jpg").exists(), "a copy leaves the source alone");

        // Skip: the destination is untouched, the source is
        // untouched, and nothing is copied.
        put(&dst.join("x.jpg"), "old-x");
        app.start_paste_job(vec![src.join("x.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        app.answer_paste_conflict(ConflictChoice::Skip);
        app.drain_op_job();
        assert!(src.join("x.jpg").exists());
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "old-x");
        assert!(!dst.join("x_1.jpg").exists());

        // Rename-to: the incoming file is brought in under the
        // typed name; both existing files keep their names and
        // contents.
        app.start_paste_job(vec![src.join("y.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict_rename_current("y-renamed.jpg"));
        app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("y-renamed.jpg")).unwrap(), "new-y!");
        assert_eq!(fs::read_to_string(dst.join("y.jpg")).unwrap(), "old-y");
        assert_eq!(fs::read_to_string(src.join("y.jpg")).unwrap(), "new-y!");

        // Rename-to must never overwrite a third file: naming
        // it after the existing x.jpg there lands on a free
        // variant instead.
        app.start_paste_job(vec![src.join("y.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict_rename_current("x.jpg"));
        app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("x.jpg")).unwrap(), "old-x", "the third file is not overwritten");
        assert_eq!(fs::read_to_string(dst.join("x_1.jpg")).unwrap(), "new-y!");

        // An unusable rename name keeps the question open and
        // touches nothing.
        app.start_paste_job(vec![src.join("y.jpg")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict.is_some());
        assert!(!app.paste_conflict_rename_current("../evil.jpg"));
        assert!(!app.paste_conflict_rename_current("a/b.jpg"));
        assert!(!app.paste_conflict_rename_current("   "));
        assert!(app.paste_conflict.is_some(), "a refused rename leaves the dialog up");
        app.cancel_paste_conflict(); app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("y.jpg")).unwrap(), "old-y");

        // A folder clash: Replace overwrites the destination
        // folder, then the incoming folder is copied in its place.
        fs::create_dir_all(src.join("fdir")).unwrap();
        fs::create_dir_all(dst.join("fdir")).unwrap();
        put(&src.join("fdir").join("inner.txt"), "new-inner");
        put(&dst.join("fdir").join("inner.txt"), "old-inner");
        let f_info = conflict_file_info(&dst.join("fdir"));
        assert!(f_info.is_dir && f_info.line1() == "Folder" && f_info.line2().is_empty());
        app.start_paste_job(vec![src.join("fdir")], dst.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict.is_some(), "a same-name folder must ask too");
        app.answer_paste_conflict(ConflictChoice::Replace);
        app.drain_op_job();
        assert_eq!(fs::read_to_string(dst.join("fdir").join("inner.txt")).unwrap(), "new-inner");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clash_dialog_shows_mid_progress_once_per_conflict() {
        // The person's clarification: "This dialog will show once
        // for each conflict, as the files move/copy progress."
        // The transfer must NOT ask about every clash up front:
        // files before a clash are already done when its dialog
        // shows, files after it are not done yet, and answering
        // resumes the same job. Cancelling mid-progress keeps
        // the files already done and leaves the rest undone.
        let root = temp_root("conflictprogress");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let put = |p: &Path, txt: &str| { fs::write(p, txt).unwrap(); };
        for name in ["ok1.jpg", "clash.jpg", "ok2.jpg"] {
            put(&src.join(name), &format!("new-{name}"));
        }
        put(&dst.join("clash.jpg"), "old-clash.jpg");

        let mut app = ImageApp::new(Some(src.clone()), None, None, None);
        let order = vec![src.join("ok1.jpg"), src.join("clash.jpg"), src.join("ok2.jpg")];
        assert!(app.start_paste_job(order, dst.clone(), false, "Paste"), "the transfer starts copying right away");
        app.drain_op_job();

        // Paused at the clash, mid-progress.
        assert!(app.paste_conflict.is_some(), "the dialog shows when the progress reaches the clash");
        assert_eq!(app.paste_conflict.as_ref().map(|p| p.current_index), Some(1));
        assert_eq!(fs::read_to_string(dst.join("ok1.jpg")).unwrap(), "new-ok1.jpg", "the file before the clash is already copied");
        assert_eq!(fs::read_to_string(dst.join("clash.jpg")).unwrap(), "old-clash.jpg", "the clashing file is untouched until answered");
        assert!(!dst.join("ok2.jpg").exists(), "the file after the clash has not been reached yet");
        assert_eq!(app.op_progress.as_ref().map(|p| p.done), Some(1), "the progress box counted the finished file");
        assert_eq!(app.op_progress.as_ref().map(|p| p.total), Some(3));

        // Answering resumes the same job to the end.
        app.answer_paste_conflict(ConflictChoice::Replace);
        app.drain_op_job();
        assert!(app.paste_conflict.is_none());
        assert!(app.op_job.is_none(), "the transfer finished");
        assert_eq!(fs::read_to_string(dst.join("clash.jpg")).unwrap(), "new-clash.jpg");
        assert_eq!(fs::read_to_string(dst.join("ok2.jpg")).unwrap(), "new-ok2.jpg", "the rest copied after the answer");

        // Cancel mid-progress: done stays done, the rest is not done.
        let root2 = temp_root("conflictcancel");
        let src2 = root2.join("src");
        let dst2 = root2.join("dst");
        fs::create_dir_all(&src2).unwrap();
        fs::create_dir_all(&dst2).unwrap();
        for name in ["ok1.jpg", "clash.jpg", "ok2.jpg"] {
            put(&src2.join(name), &format!("new-{name}"));
        }
        put(&dst2.join("clash.jpg"), "old-clash.jpg");
        let mut app = ImageApp::new(Some(src2.clone()), None, None, None);
        app.start_paste_job(vec![src2.join("ok1.jpg"), src2.join("clash.jpg"), src2.join("ok2.jpg")], dst2.clone(), false, "Paste");
        app.drain_op_job();
        assert!(app.paste_conflict.is_some());
        app.cancel_paste_conflict();
        app.drain_op_job();
        assert!(app.paste_conflict.is_none());
        assert!(app.op_job.is_none(), "cancel ends the transfer");
        assert_eq!(fs::read_to_string(dst2.join("ok1.jpg")).unwrap(), "new-ok1.jpg", "already-copied files stay copied after Cancel");
        assert_eq!(fs::read_to_string(dst2.join("clash.jpg")).unwrap(), "old-clash.jpg", "the clashing file was not replaced");
        assert!(!dst2.join("ok2.jpg").exists(), "files after the clash were not copied");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }

    #[test]
    fn text_edit_focused_only_counts_text_edits() {
        // Regression for "Ctrl+C / Ctrl+V does nothing": a clicked
        // button/tile holds keyboard focus, and the old "is typing"
        // test treated ANY focus as typing, swallowing the file
        // shortcuts. Only a real TextEdit may count as typing.
        let ctx = egui::Context::default();
        let mut text = "hi".to_string();
        let mut seen: Option<bool> = None;
        ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| { ui.button("B").request_focus(); });
        });
        ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui.button("B");
                seen = Some(text_edit_focused(ctx));
            });
        });
        assert_eq!(seen, Some(false), "a button holding focus is not typing");
        ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| { ui.text_edit_singleline(&mut text).request_focus(); });
        });
        ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui.text_edit_singleline(&mut text);
                seen = Some(text_edit_focused(ctx));
            });
        });
        assert_eq!(seen, Some(true), "a focused text edit is typing");
    }

    #[test]
    fn ctrl_c_from_manage_thumbnail_uses_the_egui_copy_event() {
        // The person's report: Ctrl+C from Manage (a thumbnail)
        // did nothing, the right-click Copy menu worked, Ctrl+V
        // worked. Cause, found in egui-winit 0.27.2: a real
        // Ctrl+C/X/V press never reaches egui as a Key event —
        // on_keyboard_input recognises is_copy/is_cut/is_paste_
        // command, pushes Event::Copy/Cut/Paste and returns
        // (for paste: nothing at all when the clipboard holds
        // files but no text). handle_keys only listened for Key
        // events, so the keyboard chords were dead while menu
        // buttons (which call set_file_clipboard directly)
        // worked. These runs feed handle_keys exactly what a
        // real press delivers — the Copy/Paste events, and no
        // Key::C/Key::V at all.
        assert!(key_edge(false, true) && !key_edge(true, true) && !key_edge(false, false),
            "a press edge is down-now-after-up only");

        let root = temp_root("ctrlc-thumb");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let a = src.join("a.jpg");
        image::RgbImage::from_pixel(8, 8, image::Rgb([200, 40, 40])).save(&a).expect("test image");

        // Ctrl+C on the selected thumbnail (Event::Copy, no key).
        let mut app = two_photo_app(&src);
        let ctx = egui::Context::default();
        let _ = ctx.run(
            egui::RawInput { events: vec![egui::Event::Copy], ..Default::default() },
            |ctx| { app.handle_keys(ctx); },
        );
        assert_eq!(app.clip_paths, vec![a.clone()],
            "Ctrl+C from Manage must copy the selected thumbnail (the person's report)");
        #[cfg(target_os = "windows")]
        clear_clipboard_files();

        // Ctrl+V in another folder (Event::Paste, no key) pastes it.
        let mut app = two_photo_app(&src);
        app.folder = dst.clone();
        app.clip_paths = vec![a.clone()];
        app.clip_cut = false;
        #[cfg(target_os = "windows")]
        clear_clipboard_files(); // the internal list is under test
        let ctx = egui::Context::default();
        let _ = ctx.run(
            egui::RawInput { events: vec![egui::Event::Paste("ignored".to_string())], ..Default::default() },
            |ctx| { app.handle_keys(ctx); },
        );
        app.drain_op_job();
        assert!(dst.join("a.jpg").exists(), "Ctrl+V must paste the copied thumbnail into the open folder");

        // While a text box really is being edited, the same
        // Ctrl+C belongs to the text (egui's TextEdit handles the
        // event itself) — no file copy may happen behind it.
        let mut app = two_photo_app(&src);
        let ctx = egui::Context::default();
        let mut text = "search".to_string();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| { ui.text_edit_singleline(&mut text).request_focus(); });
        });
        let _ = ctx.run(
            egui::RawInput { events: vec![egui::Event::Copy], ..Default::default() },
            |ctx| {
                app.handle_keys(ctx);
                egui::CentralPanel::default().show(ctx, |ui| { ui.text_edit_singleline(&mut text); });
            },
        );
        assert!(app.clip_paths.is_empty(), "Ctrl+C while typing must not copy files");

        // And a thumbnail click releases that text focus, so the
        // next Ctrl+C is a file copy again.
        let mut seen_after_release: Option<bool> = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            release_keyboard_focus(ctx);
            seen_after_release = Some(text_edit_focused(ctx));
            egui::CentralPanel::default().show(ctx, |ui| { ui.text_edit_singleline(&mut text); });
        });
        assert_eq!(seen_after_release, Some(false), "a thumbnail click must take focus out of the text box");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zoom_shortcut_maths_fit_width_height_and_steps() {
        // Fit Width (Alt+Right) / Fit Height (Alt+Down) for the person's
        // 704x1520 portrait in a 1080x685 window: width fills at 153%
        // (height then overflows and pans), height fits at 45%.
        let vp = Vec2::new(1080.0, 685.0);
        let portrait = Vec2::new(704.0, 1520.0);
        assert!((fit_width_zoom(vp, portrait) - 1080.0 / 704.0).abs() < 0.001);
        assert!((fit_height_zoom(vp, portrait) - 685.0 / 1520.0).abs() < 0.001);
        assert_eq!(view_percent(fit_height_zoom(vp, portrait)), 45);
        // Wide photo 880x406: fit width 123%, fit height 169%.
        let wide = Vec2::new(880.0, 406.0);
        assert!((fit_width_zoom(vp, wide) - 1080.0 / 880.0).abs() < 0.001);
        assert!((fit_height_zoom(vp, wide) - 685.0 / 406.0).abs() < 0.001);
        // Degenerate sizes fall back to 100% instead of dividing by zero.
        assert_eq!(fit_width_zoom(Vec2::ZERO, portrait), 1.0);
        assert_eq!(fit_height_zoom(vp, Vec2::ZERO), 1.0);
        // Num +/- steps through the person's exact percentage ladder:
        // 1, 2, 3, 5, 7, 10, 15, 20, 30, 50, 70, 100, 150, 200, 300, 500,
        // 700, 1000, 2000 (below 7% the person added 5%, 3%, 2%, 1%).
        // Between rungs: 45% zooms in to 50% and out to 30%.
        assert!((zoom_step_in(0.45) - 0.50).abs() < 0.001);
        assert!((zoom_step_out(0.45) - 0.30).abs() < 0.001);
        // Exactly on a rung moves to the neighbouring one.
        assert!((zoom_step_in(0.30) - 0.50).abs() < 0.001);
        assert!((zoom_step_out(0.30) - 0.20).abs() < 0.001);
        assert!((zoom_step_in(1.0) - 1.50).abs() < 0.001);
        assert!((zoom_step_out(1.0) - 0.70).abs() < 0.001);
        assert!((zoom_step_in(0.07) - 0.10).abs() < 0.001);
        assert!((zoom_step_out(0.10) - 0.07).abs() < 0.001);
        assert!((zoom_step_out(20.0) - 10.0).abs() < 0.001);
        assert!((zoom_step_in(19.0) - 20.0).abs() < 0.001);
        // Below 7% the ladder continues 5, 3, 2, 1: stepping out from
        // 7% lands on 5%, and each of those rungs steps both ways.
        assert!((zoom_step_out(0.07) - 0.05).abs() < 0.001);
        assert!((zoom_step_in(0.05) - 0.07).abs() < 0.001);
        assert!((zoom_step_out(0.05) - 0.03).abs() < 0.001);
        assert!((zoom_step_in(0.03) - 0.05).abs() < 0.001);
        assert!((zoom_step_out(0.03) - 0.02).abs() < 0.001);
        assert!((zoom_step_in(0.02) - 0.03).abs() < 0.001);
        assert!((zoom_step_out(0.02) - 0.01).abs() < 0.001);
        assert!((zoom_step_in(0.01) - 0.02).abs() < 0.001);
        // Between the low rungs it snaps to the next one either way.
        assert!((zoom_step_in(0.04) - 0.05).abs() < 0.001);
        assert!((zoom_step_out(0.04) - 0.03).abs() < 0.001);
        assert!((zoom_step_in(0.06) - 0.07).abs() < 0.001);
        assert!((zoom_step_out(0.06) - 0.05).abs() < 0.001);
        // The ends stay put, and values below the bottom rung zoom in to it.
        assert!((zoom_step_in(20.0) - 20.0).abs() < 0.001, "top of ladder stays at 2000%");
        assert!((zoom_step_out(0.01) - 0.01).abs() < 0.001, "bottom of ladder stays at 1%");
        // 0.4% displays as 0%, so zooming in lands on the bottom rung;
        // 0.5% displays as 1%, so it steps to the next rung up (2%).
        assert!((zoom_step_in(0.004) - 0.01).abs() < 0.001);
        assert!((zoom_step_in(0.005) - 0.02).abs() < 0.001);
        // A not-yet-known zoom is treated as 100%.
        assert!((zoom_step_in(0.0) - 1.50).abs() < 0.001, "unknown zoom starts from 100%");
        assert!((zoom_step_out(0.0) - 0.70).abs() < 0.001);
        // Walking in from the bottom visits every rung in order, and
        // walking back out visits them in reverse.
        let mut z = *ZOOM_LADDER_PCT.first().unwrap() / 100.0;
        for &p in &ZOOM_LADDER_PCT[1..] {
            z = zoom_step_in(z);
            assert!((z - p / 100.0).abs() < 0.001, "ladder rung {}%", p);
        }
        for &p in ZOOM_LADDER_PCT[..ZOOM_LADDER_PCT.len() - 1].iter().rev() {
            z = zoom_step_out(z);
            assert!((z - p / 100.0).abs() < 0.001, "ladder rung {}% on the way down", p);
        }
    }

    #[test]
    fn wheel_steps_to_next_and_previous_photo_not_zoom() {
        // Wheel down/towards (egui delta negative) = next photo (+1);
        // wheel up/away (positive) = previous photo (-1). One notch
        // (~50 units) is one photo; a trickle below that waits.
        assert_eq!(wheel_step(0.0, -60.0), (1, -10.0));
        assert_eq!(wheel_step(0.0, 60.0), (-1, 10.0));
        assert_eq!(wheel_step(0.0, -40.0), (0, -40.0));
        assert_eq!(wheel_step(-40.0, -40.0), (1, -30.0), "accumulated trickle steps once");
        assert_eq!(wheel_step(30.0, -80.0), (1, 0.0), "reversal cancels the accumulator first");
        assert_eq!(wheel_step(0.0, -160.0), (3, -10.0), "a big flick may step several photos");
    }

    fn two_photo_app(root: &Path) -> ImageApp {
        let mut app = ImageApp::new(Some(root.to_path_buf()), None, None, None);
        let mk = |name: &str| Photo {
            path: root.join(name), name: name.to_string(), modified: 0, taken: 0,
            size: 1, width: 100, height: 100, ext: "jpg".to_string(), orientation: 1, gps: None, meta: HashMap::new(),
            ..Default::default()
        };
        app.photos = vec![mk("a.jpg"), mk("b.jpg")];
        app.selected = vec![0]; app.focused = Some(0); app.last_clicked = Some(0);
        app
    }

    #[test]
    fn stepping_keeps_zoom_mode_unless_custom_or_zoom_locked() {
        let root = temp_root("zoomstep");
        // Zoom Lock on: the exact percentage + (with Pan Lock) the pan
        // spot carry to the next photo.
        let mut app = two_photo_app(&root);
        app.view_effective_zoom = 2.0;
        app.view_pan = Vec2::new(30.0, -12.0);
        app.zoom_lock = true; app.pan_lock = true;
        app.step_photo(1);
        assert_eq!(app.focused, Some(1));
        assert_eq!(app.view_zoom_mode, ZoomMode::Custom);
        assert_eq!(app.view_zoom, Some(2.0), "Zoom Lock keeps 200%");
        assert_eq!(app.view_pan, Vec2::new(30.0, -12.0), "Pan Lock keeps the pan spot");

        // No locks: a one-off Custom zoom re-fits, and the pan re-centres.
        let mut app = two_photo_app(&root);
        app.view_effective_zoom = 2.0;
        app.view_zoom_mode = ZoomMode::Custom; app.view_zoom = Some(2.0);
        app.view_pan = Vec2::new(30.0, -12.0);
        app.step_photo(1);
        assert_eq!(app.view_zoom_mode, ZoomMode::FitImage);
        assert_eq!(app.view_zoom, None);
        assert_eq!(app.view_pan, Vec2::ZERO);

        // Full Size / Fit Width modes persist across photos (recomputed
        // per photo by view_mode), without needing the lock.
        let mut app = two_photo_app(&root);
        app.view_zoom_mode = ZoomMode::FullSize; app.view_zoom = Some(1.0);
        app.step_photo(1);
        assert_eq!(app.view_zoom_mode, ZoomMode::FullSize);
        assert_eq!(app.view_zoom, Some(1.0));
        let mut app = two_photo_app(&root);
        app.view_zoom_mode = ZoomMode::FitWidth;
        app.step_photo(1);
        assert_eq!(app.view_zoom_mode, ZoomMode::FitWidth);

        // Pan Lock alone keeps the pan spot even when the zoom re-fits.
        let mut app = two_photo_app(&root);
        app.pan_lock = true;
        app.view_pan = Vec2::new(9.0, 4.0);
        app.step_photo(1);
        assert_eq!(app.view_pan, Vec2::new(9.0, 4.0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_dialog_enter_confirms_and_esc_cancels_in_the_big_view() {
        // The person's rule: in image view, Del asks first — Enter
        // deletes, Esc cancels and stays on the same photo. (handle_keys
        // routes Enter/Esc to confirm_delete/cancel_delete while the
        // dialog is open; these are the two halves it calls.)
        assert_eq!(index_after_delete(Some(0), 2), Some(0), "next photo slides into place");
        assert_eq!(index_after_delete(Some(1), 1), Some(0), "deleting the last lands on the new last");
        assert_eq!(index_after_delete(Some(2), 3), Some(2));
        assert_eq!(index_after_delete(None, 3), Some(0));
        assert_eq!(index_after_delete(Some(0), 0), None, "nothing left to show");

        let root = temp_root("delconfirm");
        for (name, r) in [("a.jpg", 200u8), ("b.jpg", 120), ("c.jpg", 60)] {
            image::RgbImage::from_pixel(8, 8, image::Rgb([r, 40, 40]))
                .save(root.join(name)).expect("create test image");
        }
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        assert_eq!(app.photos.len(), 3);
        app.open_in_view(0);
        assert_eq!(app.mode, Mode::View);
        assert_eq!(app.photos[app.focused.unwrap()].name, "a.jpg");

        // Esc: cancel — the file, the big view and the photo all stay.
        app.show_delete = true;
        app.cancel_delete();
        assert!(!app.show_delete);
        assert!(root.join("a.jpg").exists(), "Esc must not delete");
        assert_eq!(app.mode, Mode::View, "Esc cancels the dialog, it does not leave the big view");
        assert_eq!(app.photos[app.focused.unwrap()].name, "a.jpg");

        // Enter: delete — the next photo takes its place in the big view.
        app.show_delete = true;
        app.confirm_delete(); app.drain_op_job();
        assert!(!app.show_delete);
        assert!(!root.join("a.jpg").exists(), "Enter confirms the delete");
        assert_eq!(app.mode, Mode::View, "still viewing after deleting");
        assert_eq!(app.photos.len(), 2);
        assert_eq!(app.photos[app.focused.unwrap()].name, "b.jpg", "next photo slides into place");

        // Deleting down to the last photo returns to the folder view.
        app.show_delete = true; app.confirm_delete(); app.drain_op_job();
        assert_eq!(app.photos[app.focused.unwrap()].name, "c.jpg");
        app.show_delete = true; app.confirm_delete(); app.drain_op_job();
        assert!(app.photos.is_empty());
        assert_eq!(app.mode, Mode::Manage, "no photos left: back to the folder view");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sorted_descending_next_prev_and_delete_follow_the_displayed_order() {
        // The person's exact example: the list sorted D,C,B,A.
        // Viewing C: Next -> B, Previous -> D. Deleting C -> B.
        // Deleting A (the last one) -> B (the new last, not wrapped).
        fn make_abcd(tag: &str) -> PathBuf {
            let root = temp_root(tag);
            for (name, r) in [("a.jpg", 200u8), ("b.jpg", 150), ("c.jpg", 100), ("d.jpg", 50)] {
                image::RgbImage::from_pixel(8, 8, image::Rgb([r, 40, 40]))
                    .save(root.join(name)).expect("create test image");
            }
            root
        }
        fn pos_of(app: &ImageApp, name: &str) -> usize {
            app.photos.iter().position(|p| p.name == name).expect("photo present")
        }
        fn shown(app: &ImageApp) -> String {
            app.photos[app.current_photo().expect("a photo is shown")].name.clone()
        }

        // --- Next / Previous follow the descending order. ---
        let root = make_abcd("sortstep");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.sort_desc = true;
        app.sort_photos(false);
        let names: Vec<&str> = app.photos.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["d.jpg", "c.jpg", "b.jpg", "a.jpg"], "list is D,C,B,A");
        app.open_in_view(pos_of(&app, "c.jpg"));
        app.step_photo(1);
        assert_eq!(shown(&app), "b.jpg", "next from C is B in D,C,B,A order");
        app.step_photo(-1);
        assert_eq!(shown(&app), "c.jpg");
        app.step_photo(-1);
        assert_eq!(shown(&app), "d.jpg", "previous from C is D in D,C,B,A order");
        // At the ends the big view stops instead of wrapping (confirmed
        // by the person): Previous on the first (D) stays on D, and
        // Next on the last (A) stays on A.
        app.step_photo(-1);
        assert_eq!(shown(&app), "d.jpg", "previous on the first photo stays on it (no wrap)");
        app.open_in_view(pos_of(&app, "a.jpg"));
        app.step_photo(1);
        assert_eq!(shown(&app), "a.jpg", "next on the last photo stays on it (no wrap)");

        // --- Deleting the viewed photo shows the next one (same order). ---
        app.open_in_view(pos_of(&app, "c.jpg"));
        app.show_delete = true;
        app.confirm_delete(); app.drain_op_job();
        assert!(!root.join("c.jpg").exists(), "C deleted");
        assert_eq!(app.mode, Mode::View, "still viewing after deleting C");
        assert_eq!(shown(&app), "b.jpg", "deleting C shows B, the next in D,C,B,A order");
        let names: Vec<&str> = app.photos.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["d.jpg", "b.jpg", "a.jpg"]);
        let _ = fs::remove_dir_all(&root);

        // --- Deleting the last photo (A) shows the new last one (B). ---
        let root = make_abcd("sortdellast");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.sort_desc = true;
        app.sort_photos(false);
        app.open_in_view(pos_of(&app, "a.jpg"));
        app.show_delete = true;
        app.confirm_delete(); app.drain_op_job();
        assert!(!root.join("a.jpg").exists(), "A deleted");
        assert_eq!(app.mode, Mode::View, "still viewing after deleting the last photo");
        assert_eq!(shown(&app), "b.jpg", "deleting A (last) shows B, the new last — not wrapped to D");
        let _ = fs::remove_dir_all(&root);

        // --- Changing the sort keeps the same photo selected/shown. ---
        let root = make_abcd("sortkeep");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.open_in_view(pos_of(&app, "c.jpg"));
        assert_eq!(shown(&app), "c.jpg");
        app.sort_desc = true;
        app.sort_photos(false);
        assert_eq!(shown(&app), "c.jpg", "sorting must not move you to a different photo");
        app.step_photo(1);
        assert_eq!(shown(&app), "b.jpg", "next from C is still B after sorting");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn this_pc_lists_the_real_drives_and_protects_roots() {
        // Attachments picture-22: This PC lists the drives, e.g.
        // "Local Disk (C:)", "Data (D:)", "CD Drive (H:) HP Launcher".
        let drives = system_drives();
        assert!(!drives.is_empty(), "this machine must list at least one drive");
        for d in &drives {
            assert!(is_drive_root(&d.root), "drive root {} must read as a drive root", d.root.display());
            assert!(d.label.contains(':'), "drive label {:?}", d.label);
            assert!(is_protected_root(&d.root), "a drive root can never be deleted/renamed");
        }
        #[cfg(target_os = "windows")]
        {
            assert!(drives.iter().any(|d| d.label.contains("(C:)")), "C: must be listed: {:?}", drives.iter().map(|d| &d.label).collect::<Vec<_>>());
            assert_eq!(display_name_for_path(Path::new("C:\\")), drives.iter().find(|d| d.label.contains("(C:)")).unwrap().label);
        }
        // This PC's breadcrumb dropdown children are exactly the drives.
        let kids = crumb_children(&this_pc_path());
        assert_eq!(kids.len(), drives.len());
        assert!(kids.iter().all(|(_, p)| is_drive_root(p)));
        // Breadcrumb parts: This PC -> drive -> folders, and This PC alone.
        let parts = breadcrumb_parts(&this_pc_path());
        assert_eq!(parts, vec![("This PC".to_string(), this_pc_path())]);
        #[cfg(target_os = "windows")]
        {
            let deep = Path::new("C:\\Users\\user\\Downloads");
            let parts = breadcrumb_parts(deep);
            assert_eq!(parts[0], ("This PC".to_string(), this_pc_path()));
            assert!(parts[1].0.contains("(C:)"), "drive chip {:?}", parts[1].0);
            assert!(is_drive_root(&parts[1].1), "drive chip must point at the drive root");
            assert_eq!(parts.last().unwrap().1, deep.to_path_buf());
            assert!(parts.iter().all(|(l, _)| l != "Local Disk (C:)" || parts[1].0.contains("(C:)")));
            // The drive chip's dropdown lists C:\'s own folders.
            let drive_kids = crumb_children(&parts[1].1);
            if Path::new("C:\\Users").exists() {
                assert!(drive_kids.iter().any(|(l, _)| l == "Users"), "drive dropdown must list Users: {:?}", drive_kids);
            }
        }
        // Up from a drive root goes to This PC; This PC's page lists drives.
        let root = temp_root("thispc");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.navigate_to(this_pc_path());
        assert_eq!(app.folders.len(), system_drives().len(), "This PC page shows the drives as tiles");
        assert!(app.photos.is_empty());
        app.go_up();
        assert_eq!(app.folder, this_pc_path(), "up from This PC stays put");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn breadcrumb_of_sample_set_hides_account_name() {
        // The built-in sample set lives under the real %TEMP% profile
        // folder; its breadcrumb must never show the account name, so
        // screenshots of the sample set carry nothing personal.
        #[cfg(target_os = "windows")]
        {
            let deep = Path::new(r"C:\Users\someone_private\AppData\Local\Temp\craft_photo_sample\Pictures\Camera Roll");
            let parts = breadcrumb_parts(deep);
            let labels: Vec<&str> = parts.iter().map(|(l, _)| l.as_str()).collect();
            assert!(!labels.contains(&"someone_private"), "account name leaked into sample breadcrumb: {:?}", labels);
            assert!(!labels.contains(&"Users"), "Users segment leaked: {:?}", labels);
            assert_eq!(parts.last().unwrap().1, deep.to_path_buf(), "hidden segments still lead to the sample folder");
            assert_eq!(labels.last(), Some(&"Camera Roll"));
        }
    }

    #[test]
    fn breadcrumb_dropdown_children_are_immediate_subfolders_only() {
        let root = temp_root("crumbkids");
        fs::create_dir_all(root.join("Beta")).unwrap();
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::create_dir_all(root.join("alpha").join("nested")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("photo.jpg"), b"x").unwrap();
        let kids = crumb_children(&root);
        let names: Vec<&str> = kids.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Beta"], "only immediate subfolders, sorted, no files/hidden: {:?}", names);
        assert!(kids.iter().all(|(_, p)| p.parent() == Some(root.as_path())));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn typed_path_parsing_and_commit_open_folders_files_and_stay_on_errors() {
        let root = temp_root("pathtype");
        let sub = root.join("Downloads");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("pic.jpg"), b"x").unwrap();

        // Parsing: quotes dropped, slashes normalised, ~ and
        // %USERPROFILE% expand, relative paths join the open folder,
        // "This PC" is the drives page.
        assert_eq!(parse_path_text(&format!("\"{}\"", sub.display()), &root), sub);
        #[cfg(target_os = "windows")]
        {
            let fwd = sub.display().to_string().replace('\\', "/");
            assert_eq!(parse_path_text(&fwd, &root), sub);
            assert_eq!(parse_path_text("This PC", &root), this_pc_path());
            if let Some(home) = dirs::home_dir() {
                assert_eq!(parse_path_text("~\\Pictures", &root), home.join("Pictures"));
                assert_eq!(parse_path_text("%USERPROFILE%\\Pictures", &root), home.join("Pictures"));
            }
        }
        assert_eq!(parse_path_text("Downloads", &root), sub);

        // Commit a typed folder path: opens it and closes the box.
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.path_edit_text = sub.display().to_string();
        app.path_editing = true;
        app.commit_path_edit(true);
        assert_eq!(app.folder, sub);
        assert!(!app.path_editing);

        // Commit a typed photo file: its folder opens in the big View.
        app.path_edit_text = sub.join("pic.jpg").display().to_string();
        app.path_editing = true;
        app.commit_path_edit(true);
        assert_eq!(app.folder, sub);
        assert_eq!(app.mode, Mode::View, "a typed image file opens like the file was double-clicked");

        // A path that does not exist: Enter keeps the box open to fix
        // it; clicking away (stay_on_error=false) reverts and closes.
        app.mode = Mode::Manage;
        app.path_edit_text = root.join("no_such_place_xyz").display().to_string();
        app.path_editing = true;
        app.commit_path_edit(true);
        assert!(app.path_editing, "Enter on a bad path keeps the box open");
        assert_eq!(app.folder, sub, "a bad path must not navigate");
        app.commit_path_edit(false);
        assert!(!app.path_editing, "clicking away from a bad path closes the box");

        // Character-range replacement behind Cut/Paste/Delete.
        let mut t = "C:\\Users\\user".to_string();
        replace_char_range(&mut t, 9, 13, "bob");
        assert_eq!(t, "C:\\Users\\bob");
        replace_char_range(&mut t, 0, 3, "");
        assert_eq!(t, "Users\\bob");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_rename_template_star_hash_numbers_letters_and_auto_start() {
        // The person's picture-27 exactly: template image_994af##f with
        // Fixed value 1 gives 01, 02, 03 in the preview.
        let infos: Vec<RenameTargetInfo> = ["image_994af97f.jpg", "image_318fb86d.jpg", "image_11bb3273.jpg"]
            .iter().map(|n| RenameTargetInfo::from_path(Path::new(n))).collect();
        let mut s = RenameSettings::default();
        s.template = "image_994af##f".to_string();
        s.fixed_start = 1;
        assert_eq!(batch_rename_names(&infos, &s),
            vec!["image_994af01f.jpg", "image_994af02f.jpg", "image_994af03f.jpg"]);
        // Auto detect picks the 2-digit run already in the first name.
        assert_eq!(auto_detect_start("image_994af97f", 2), 97);
        s.start_fixed = false;
        s.auto_start = auto_detect_start("image_994af97f", 2);
        assert_eq!(batch_rename_names(&infos, &s)[0], "image_994af97f.jpg");
        assert_eq!(batch_rename_names(&infos, &s)[1], "image_994af98f.jpg");
        // Letters replace #'s: A, B, C (padded with A to the run width).
        let mut letters = RenameSettings::default();
        letters.template = "*_#".to_string();
        letters.use_letters = true;
        letters.fixed_start = 1;
        let names = batch_rename_names(&infos, &letters);
        assert!(names[0].ends_with("_A.jpg"), "{names:?}");
        assert!(names[1].ends_with("_B.jpg"), "{names:?}");
        assert!(names[2].ends_with("_C.jpg"), "{names:?}");
        // A template that types its own extension supplies it.
        let mut with_ext = RenameSettings::default();
        with_ext.template = "Photo_##.png".to_string();
        assert_eq!(batch_rename_names(&infos[..1], &with_ext), vec!["Photo_01.png"]);
    }

    #[test]
    fn batch_rename_search_replace_after_template_and_file_name_case() {
        let infos: Vec<RenameTargetInfo> = ["PIC_2026_a.jpg", "pic_2026_b.jpg"]
            .iter().map(|n| RenameTargetInfo::from_path(Path::new(n))).collect();
        let mut s = RenameSettings::default();
        s.template = "*_##".to_string();
        s.use_search = true;
        s.search = "2026".to_string();
        s.replace = "Holiday".to_string();
        assert_eq!(batch_rename_names(&infos, &s),
            vec!["PIC_Holiday_a_01.jpg", "pic_Holiday_b_02.jpg"]);
        // Case-insensitive search matches either case when unticked.
        s.search = "pic".to_string();
        s.replace = "Img".to_string();
        s.case_sensitive = false;
        let names = batch_rename_names(&infos, &s);
        assert!(names[0].starts_with("Img_"), "{names:?}");
        assert!(names[1].starts_with("Img_"), "{names:?}");
        // …but not when Case sensitive is ticked.
        s.case_sensitive = true;
        let names = batch_rename_names(&infos, &s);
        assert!(names[0].starts_with("PIC_"), "{names:?}");
        assert!(names[1].starts_with("Img_"), "{names:?}");
        // File name case: name & extension to UPPERCASE / lowercase.
        let mut c = RenameSettings::default();
        c.template = "*".to_string();
        c.case_idx = 6;
        assert_eq!(batch_rename_names(&infos[..1], &c), vec!["PIC_2026_A.JPG"]);
        c.case_idx = 3;
        assert_eq!(batch_rename_names(&infos[..1], &c), vec!["pic_2026_a.jpg"]);
        c.case_idx = 2;
        assert_eq!(batch_rename_names(&infos[..1], &c), vec!["PIC_2026_a.jpg"]);
    }

    #[test]
    fn batch_rename_executes_on_many_selected_single_in_view_and_conflicts() {
        let root = temp_root("batchrename");
        fs::write(root.join("a.jpg"), b"x").unwrap();
        fs::write(root.join("b.jpg"), b"x").unwrap();
        fs::write(root.join("Photo_01.jpg"), b"existing").unwrap();

        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let idx_of = |app: &ImageApp, name: &str| app.photos.iter().position(|p| p.name == name).unwrap();
        // Many selected: the wizard captures both, template renames both,
        // and the basket follows the new names.
        app.selected = vec![idx_of(&app, "a.jpg"), idx_of(&app, "b.jpg")];
        app.focused = Some(app.selected[0]);
        app.basket = vec![root.join("b.jpg")];
        app.open_batch_rename();
        assert_eq!(app.rn_targets.len(), 2, "both selected files are the targets");
        app.rn_settings.template = "Holiday_##".to_string();
        app.execute_batch_rename(app.rn_targets.clone(), &app.rn_settings.clone()); app.drain_op_job(); let finals = app.rename_finals.clone();
        assert!(root.join("Holiday_01.jpg").exists() && root.join("Holiday_02.jpg").exists(), "both files renamed");
        assert!(!root.join("a.jpg").exists() && !root.join("b.jpg").exists());
        assert_eq!(finals.len(), 2);
        assert!(app.basket.contains(&root.join("Holiday_02.jpg")), "basket follows the rename: {:?}", app.basket);
        assert_eq!(app.selected_paths().len(), 2, "selection follows the renamed files");

        // Single file in the big View: F2-style rename renames the photo
        // on screen and stays in View on the renamed photo.
        let i = idx_of(&app, "Holiday_02.jpg");
        app.open_in_view(i);
        assert_eq!(app.mode, Mode::View);
        app.rename_text = app.rename_seed();
        assert_eq!(app.rename_text, "Holiday_02");
        app.rename_single_execute("Trip");
        assert!(root.join("Trip.jpg").exists(), "the viewed photo was renamed");
        assert_eq!(app.mode, Mode::View, "still in the big View after renaming");
        assert_eq!(app.photos[app.current_photo().unwrap()].name, "Trip.jpg");

        // Batch Rename also works on that single viewed file.
        app.open_batch_rename();
        assert_eq!(app.rn_targets, vec![root.join("Trip.jpg")]);
        app.rn_settings.template = "Photo_##".to_string();
        app.rn_settings.fixed_start = 1;
        app.rn_settings.resolve_conflicts = false;
        app.execute_batch_rename(app.rn_targets.clone(), &app.rn_settings.clone()); app.drain_op_job(); let finals = app.rename_finals.clone();
        assert_eq!(finals, vec![root.join("Trip.jpg")], "name already exists outside the set: skipped, not overwritten");
        assert!(root.join("Trip.jpg").exists());
        assert_eq!(fs::read(root.join("Photo_01.jpg")).unwrap(), b"existing");
        // …unless Automatically resolve naming conflicts is ticked.
        app.rn_settings.resolve_conflicts = true;
        app.execute_batch_rename(app.rn_targets.clone(), &app.rn_settings.clone()); app.drain_op_job();
        assert!(root.join("Photo_01_1.jpg").exists(), "conflict resolved with _1: {:?}", root);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_routes_to_batch_for_many_selected_and_wizard_closes_when_done() {
        // The person's three asks: >1 selected -> Batch Rename (not
        // the single rename); the dialog must close when the rename
        // operation completes; one selected still gets single rename.
        let root = temp_root("renamerouting");
        fs::write(root.join("a.jpg"), b"x").unwrap();
        fs::write(root.join("b.jpg"), b"x").unwrap();
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let idx_of = |app: &ImageApp, name: &str| app.photos.iter().position(|p| p.name == name).unwrap();
        app.selected = vec![idx_of(&app, "a.jpg"), idx_of(&app, "b.jpg")];
        app.focused = Some(app.selected[0]);
        app.open_rename();
        assert!(app.show_bulk_rename, "more than one selected: Batch Rename opens");
        assert!(!app.show_rename, "more than one selected: single rename does not open");
        assert_eq!(app.rn_targets.len(), 2);
        app.rn_settings.template = "Holiday_##".to_string();
        app.execute_batch_rename(app.rn_targets.clone(), &app.rn_settings.clone());
        app.drain_op_job();
        assert!(root.join("Holiday_01.jpg").exists() && root.join("Holiday_02.jpg").exists(), "both files renamed");
        assert!(!app.show_bulk_rename, "wizard closes itself after the rename completes");

        // Exactly one selected: the single rename, as before.
        app.selected = vec![idx_of(&app, "Holiday_01.jpg")];
        app.focused = Some(app.selected[0]);
        app.last_clicked = Some(app.selected[0]);
        app.open_rename();
        assert!(app.show_rename, "one selected: single rename opens");
        assert!(!app.show_bulk_rename, "one selected: Batch Rename does not open");
        assert_eq!(app.rename_text, "Holiday_01");

        // Unticking "Automatically close wizard when finished" in
        // Advanced Options still opts out of the auto-close.
        app.show_rename = false;
        app.selected = vec![idx_of(&app, "Holiday_01.jpg"), idx_of(&app, "Holiday_02.jpg")];
        app.open_rename();
        assert!(app.show_bulk_rename);
        app.rn_auto_close = false;
        app.rn_settings.template = "Trip_##".to_string();
        app.execute_batch_rename(app.rn_targets.clone(), &app.rn_settings.clone());
        app.drain_op_job();
        assert!(root.join("Trip_01.jpg").exists() && root.join("Trip_02.jpg").exists());
        assert!(app.show_bulk_rename, "opted out: wizard stays open on the new names");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_rename_infos_skip_the_full_decode_and_enrich_from_headers() {
        // Opening Batch Rename took seconds because building the
        // preview infos fully decoded every photo. The cheap infos
        // must need no decode (and no disk read for uncached files),
        // while the enriched pass still gets dimensions from the
        // image header alone.
        let root = temp_root("renamecheap");
        image::RgbImage::from_pixel(320, 200, image::Rgb([90, 170, 60])).save(root.join("cached.jpg")).unwrap();
        let app = ImageApp::new(Some(root.clone()), None, None, None);
        // A cached photo: cheap infos already carry its dimensions
        // from the in-memory Photo row.
        let cached = app.rename_target_infos_cheap(&[root.join("cached.jpg")]);
        assert_eq!((cached[0].width, cached[0].height), (320, 200), "cached photo dims come from memory");
        assert_eq!(cached[0].bpp, 0, "no decode was needed to fill the cheap info");
        // An uncached file (basket picture from another folder): the
        // cheap pass leaves disk-derived fields empty…
        let other = root.join("elsewhere.jpg");
        image::RgbImage::from_pixel(640, 480, image::Rgb([200, 90, 40])).save(&other).unwrap();
        let cheap = app.rename_target_infos_cheap(&[other.clone()]);
        assert_eq!((cheap[0].width, cheap[0].height), (0, 0), "cheap pass reads nothing from the uncached file");
        // …and the enriched pass fills dimensions from the header.
        let full = app.rename_target_infos(&[other]);
        assert_eq!((full[0].width, full[0].height), (640, 480), "enriched pass reads the header dimensions");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn metadata_tokens_expand_in_batch_rename_templates() {
        // The person's picture-41 form: <Image Attributes:Height> by
        // <Image Attributes:Width> previews "1080 by 1631" — here a
        // 1631x1080 (stored) portrait-displayed photo, plus EXIF/IPTC
        // and File Properties values.
        let root = temp_root("metatokens");
        let p = root.join("DSC_0015.JPG");
        fs::write(&p, b"x").unwrap();
        let mut info = RenameTargetInfo::from_path(&p);
        info.width = 1080;
        info.height = 1631;
        info.meta.insert("exif:make".to_string(), "Canon".to_string());
        info.meta.insert("iptc:creator".to_string(), "Jim".to_string());
        let got = expand_rename_template(
            "<Image Attributes:Height> by <Image Attributes:Width> <EXIF:Make> <IPTC:Creator> <File Properties:Filename (w/o extension)>",
            &info, 1, false);
        assert_eq!(got, "1631 by 1080 Canon Jim DSC_0015");
        // A known-group token with no value in the photo disappears;
        // an unknown <...> is left as typed text.
        let got2 = expand_rename_template("<EXIF:Model>|<Not A Group:X>", &info, 1, false);
        assert_eq!(got2, "|<Not A Group:X>");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resize_options_choose_the_destination() {
        let root = temp_root("resizedest");
        let src = root.join("photo.jpg");
        fs::write(&src, b"x").unwrap();
        let app = ImageApp::new(Some(root.clone()), None, None, None);
        let mut o = ResizeOptions::default();
        assert_eq!(app.resize_dest_for(&src, &o), src, "mode 0 replaces the original in place");
        o.mode = 1;
        assert_eq!(app.resize_dest_for(&src, &o), root.join("photo_resized.jpg"), "mode 1 renames in the source folder");
        o.mode = 2;
        o.dest_folder = root.join("out").display().to_string();
        assert_eq!(app.resize_dest_for(&src, &o), root.join("out").join("photo.jpg"), "mode 2 places it in the chosen folder");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn metadata_catalog_has_no_maker_notes_entries() {
        // The person: "We can removed the Maker Notes - *". The Choose
        // Properties tree is built from METADATA_CATALOG, so no
        // "Maker Notes - …" subgroup may appear anywhere in it.
        for (group, _tok, subs) in METADATA_CATALOG {
            assert!(!group.to_lowercase().contains("maker notes"), "group {group} must not be a Maker Notes entry");
            for (sub, _props) in *subs {
                assert!(!sub.to_lowercase().contains("maker notes"), "subgroup {sub} must not be a Maker Notes entry");
            }
        }
        // And the EXIF subgroups that remain are exactly these four.
        let exif = METADATA_CATALOG.iter().find(|(g, _, _)| *g == "EXIF").expect("EXIF group present");
        let names: Vec<&str> = exif.2.iter().map(|(sub, _)| *sub).collect();
        assert_eq!(names, ["Camera Info", "GPS", "Image", "Miscellaneous"]);
    }

    #[test]
    fn convert_defaults_and_format_list_match_the_pictures() {
        // Attachments 44-45: the dropdown lists these formats in
        // this order, with "JPG - JPEG" as the pictured choice.
        let codes: Vec<&str> = CONVERT_FORMATS.iter().map(|f| f.code).collect();
        assert_eq!(codes, ["BMP", "GIF", "JPG", "PCX", "PNG", "TGA", "TIFF", "WBMP", "WEBP"]);
        assert_eq!(convert_format(convert_format_idx("PNG")).label, "PNG - Portable Network Graphics");
        assert_eq!(convert_format(convert_format_idx("TIFF")).label, "TIFF - Tagged Image File Format");
        assert_eq!(convert_format(convert_format_idx("WEBP")).label, "WEBP - Google WebP Image");
        let s = ConvertSettings::default();
        assert_eq!(convert_format(s.format_idx).code, "JPG");
        assert_eq!(s.jpeg_quality, 90, "JPEG Options pictured at 90");
        assert!(s.jpeg_optimize && s.jpeg_sampling == 0 && s.jpeg_thumb_mode == 0);
        assert!(s.preserve_modified && s.remove_originals && s.preserve_metadata);
        assert_eq!(s.overwrite, 0, "Overwrite existing files: Ask");
        assert_eq!(s.dest_mode, 0, "Same as source folder");
        assert!(!s.png_interlaced);
        assert!(convert_format_supported("JPG") && convert_format_supported("PCX") && convert_format_supported("WEBP"));
        assert!(CONVERT_FORMATS.iter().all(|f| convert_format_supported(f.code)), "every listed format can be written");
        assert_eq!(convert_format_idx("JPG"), 2, "JPG is the fallback and the default choice");
    }

    #[test]
    fn png_saves_use_best_compression_not_the_fast_default() {
        // The person's 11.4 MB vs 8.6 MB: our old PNG saves used the
        // image crate's default encoder, whose CompressionType
        // default is Fast. On their charger photo (1848x4000 RGB)
        // Fast+Adaptive reproduces our old file byte-for-byte in
        // size (11,901,639) and Best+Adaptive makes 8,590,414 —
        // under ACDSee's 9,020,951. Same settings must win here on a
        // photo-like synthetic (smooth gradients over fine texture,
        // like a fabric background), and stay lossless.
        let root = temp_root("png-best");
        let photo = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(640, 480, |x, y| {
            let hash = |dx: u32, dy: u32, seed: u32| -> u32 {
                let mut h = (x / dx).wrapping_mul(374761393)
                    .wrapping_add((y / dy).wrapping_mul(668265263))
                    .wrapping_add(seed.wrapping_mul(2246822519));
                h = (h ^ (h >> 13)).wrapping_mul(1274126177);
                (h ^ (h >> 16)) % 25
            };
            let n = |seed: u32| hash(3, 3, seed) as i32 - 12;
            let r = (x * 200 / 640) as i32 + n(1);
            let g = (y * 200 / 480) as i32 + n(2);
            let b = ((x + y) * 140 / 1120) as i32 + n(3) + 40;
            image::Rgb([r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8])
        }));
        let fast_path = root.join("fast.png");
        photo.save(&fast_path).expect("default (Fast) PNG must save");
        let fast_len = fs::metadata(&fast_path).unwrap().len();
        let best_path = root.join("best.png");
        assert!(save_png_best(&photo, &best_path), "best-compression PNG must save");
        let best_len = fs::metadata(&best_path).unwrap().len();
        assert!(best_len * 100 < fast_len * 92,
            "Best PNG ({best_len}) must be well under the old Fast default ({fast_len})");
        // Lossless: the decoded pixels are the photo, pixel for pixel.
        let back = thumbnails::open_image(&best_path).expect("best PNG must decode again");
        assert_eq!(back.to_rgb8().as_raw(), photo.to_rgb8().as_raw(), "Best PNG must be lossless");
        // The Convert File Format path (JPG→PNG) goes through the same writer.
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("PNG");
        let conv_path = root.join("converted.png");
        assert!(save_converted_image(&photo, &conv_path, &s), "PNG conversion must save");
        assert_eq!(fs::metadata(&conv_path).unwrap().len(), best_len,
            "conversion must use the same best-compression PNG writer");
        // A fully opaque RGBA picture drops its useless alpha channel
        // (RGB PNG, like a JPEG conversion); a transparent pixel keeps it.
        let opaque = image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(64, 48, |x, y| {
            image::Rgba([(x * 4) as u8, (y * 5) as u8, 90, 255])
        }));
        let opaque_path = root.join("opaque.png");
        assert!(save_png_best(&opaque, &opaque_path));
        let opaque_back = thumbnails::open_image(&opaque_path).unwrap();
        assert_eq!(opaque_back.color(), image::ColorType::Rgb8, "opaque RGBA must save as RGB");
        assert_eq!(opaque_back.to_rgb8().as_raw(), opaque.to_rgb8().as_raw());
        let mut alpha_buf = opaque.to_rgba8();
        alpha_buf.get_pixel_mut(0, 0)[3] = 128;
        let with_alpha = image::DynamicImage::ImageRgba8(alpha_buf);
        let alpha_path = root.join("alpha.png");
        assert!(save_png_best(&with_alpha, &alpha_path));
        let alpha_back = thumbnails::open_image(&alpha_path).unwrap();
        assert_eq!(alpha_back.color(), image::ColorType::Rgba8, "transparent pixels must keep alpha");
        assert_eq!(alpha_back.to_rgba8().get_pixel(0, 0)[3], 128);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn png_best_reports_real_line_progress() {
        // The `image` crate's PNG encoder reports no progress, so a
        // seconds-long Best encode used to sit at the WRITING
        // checkpoint. Feeding the `png` crate's streaming writer
        // one scanline at a time reports genuine line X of N:
        // strictly increasing, reaching the last line, and the
        // file is still the same lossless Best PNG.
        let root = temp_root("png-lines");
        let photo = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([((x * 2 + y) % 256) as u8, ((x + y * 3) % 256) as u8, ((x * y) % 256) as u8])
        }));
        let path = root.join("lines.png");
        let rows = std::cell::RefCell::new(Vec::new());
        assert!(save_png_best_progress(&photo, &path, &|done, total| {
            rows.borrow_mut().push((done, total));
        }), "streaming Best PNG must save");
        let rows = rows.into_inner();
        assert!(!rows.is_empty(), "the encode reported line progress");
        assert!(rows.windows(2).all(|w| w[1].0 > w[0].0), "lines strictly increase: {rows:?}");
        assert!(rows.iter().all(|&(d, t)| t == 64 && d >= 1 && d <= 64), "lines stay in range: {rows:?}");
        assert_eq!(rows.last().copied(), Some((64, 64)), "progress reaches the last line: {rows:?}");
        let back = thumbnails::open_image(&path).expect("streamed PNG must decode again");
        assert_eq!(back.to_rgb8().as_raw(), photo.to_rgb8().as_raw(), "streamed Best PNG is lossless");
        // And through a whole JPG→PNG conversion, those lines map
        // monotonically across the WRITING → WRITTEN span.
        let src = root.join("in.jpg");
        photo.save(&src).expect("test JPG saves");
        let dst = root.join("out.png");
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("PNG");
        s.preserve_metadata = false;
        s.preserve_modified = false;
        s.remove_originals = false;
        let seen = std::cell::RefCell::new(Vec::new());
        let one = convert_one_file(&src, &dst, &s, 1, &|frac, stage| {
            seen.borrow_mut().push((frac, stage.to_string()));
        });
        assert!(matches!(one, ConvertOne::Made(_, None)), "the JPG converts to PNG");
        let seen = seen.into_inner();
        assert!(seen.windows(2).all(|w| w[1].0 >= w[0].0 - 0.001), "file fraction never goes backwards: {seen:?}");
        assert!(seen.iter().any(|(f, stage)| *f > FILE_STAGE_WRITING && *f < FILE_STAGE_WRITTEN && stage.contains("line ")),
            "mid-encode reports sit between writing and written, naming the line: {seen:?}");
        assert!(seen.iter().any(|(_, stage)| stage == "Written"), "the written checkpoint still lands: {seen:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn jpg_reports_real_line_progress() {
        // As with PNG above, the `image` crate's JPEG encoder has
        // no progress callback, so a JPG write used to sit at the
        // WRITING checkpoint. It walks the picture in 8×8 blocks,
        // so feeding it through `JpegProgressView` reports each
        // completed block row as real lines done: strictly
        // increasing, reaching the last line — and the JPEG bytes
        // are exactly what the direct encoder writes.
        let root = temp_root("jpg-lines");
        let photo = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([((x * 2 + y) % 256) as u8, ((x + y * 3) % 256) as u8, ((x * y) % 256) as u8])
        }));
        let path = root.join("lines.jpg");
        let rows = std::cell::RefCell::new(Vec::new());
        assert!(save_jpeg_progress(&photo, &path, 90, &|done, total| {
            rows.borrow_mut().push((done, total));
        }), "progress-reporting JPEG must save");
        let rows = rows.into_inner();
        assert!(!rows.is_empty(), "the encode reported line progress");
        assert!(rows.windows(2).all(|w| w[1].0 > w[0].0), "lines strictly increase: {rows:?}");
        assert!(rows.iter().all(|&(d, t)| t == 64 && d >= 8 && d <= 64), "lines stay in range: {rows:?}");
        assert!(rows.iter().all(|&(d, _)| d % 8 == 0), "lines advance a completed 8-line block row at a time: {rows:?}");
        assert_eq!(rows.last().copied(), Some((64, 64)), "progress reaches the last line: {rows:?}");
        // The reporting view returns the encoder the same pixels
        // it would read directly, so its output is byte-identical.
        let expected_path = root.join("expected.jpg");
        {
            let file = fs::File::create(&expected_path).expect("expected JPEG creates");
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(file, 90);
            enc.encode_image(&photo).expect("direct JPEG encode");
        }
        assert_eq!(fs::read(&path).unwrap(), fs::read(&expected_path).unwrap(),
            "reporting progress must not change the JPEG bytes");
        let back = thumbnails::open_image(&path).expect("reported JPEG must decode again");
        assert_eq!((back.width(), back.height()), (96, 64), "reported JPEG keeps the picture's size");
        // And through a whole PNG→JPG conversion, those lines map
        // monotonically across the WRITING → WRITTEN span.
        let src = root.join("in.png");
        photo.save(&src).expect("test PNG saves");
        let dst = root.join("out.jpg");
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("JPG");
        s.preserve_metadata = false;
        s.preserve_modified = false;
        s.remove_originals = false;
        let seen = std::cell::RefCell::new(Vec::new());
        let one = convert_one_file(&src, &dst, &s, 1, &|frac, stage| {
            seen.borrow_mut().push((frac, stage.to_string()));
        });
        assert!(matches!(one, ConvertOne::Made(_, None)), "the PNG converts to JPG");
        let seen = seen.into_inner();
        assert!(seen.windows(2).all(|w| w[1].0 >= w[0].0 - 0.001), "file fraction never goes backwards: {seen:?}");
        assert!(seen.iter().any(|(f, stage)| *f > FILE_STAGE_WRITING && *f < FILE_STAGE_WRITTEN && stage.starts_with("Writing JPG — line ")),
            "mid-encode reports sit between writing and written, naming the JPG line: {seen:?}");
        assert!(seen.iter().any(|(_, stage)| stage == "Written"), "the written checkpoint still lands: {seen:?}");
        // A picture shorter than one block row still saves and
        // reports its final line (no mid-encode row to report).
        let tiny = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(16, 6, |x, y| {
            image::Rgb([(x * 8) as u8, (y * 30) as u8, 120])
        }));
        let tiny_path = root.join("tiny.jpg");
        let tiny_rows = std::cell::RefCell::new(Vec::new());
        assert!(save_jpeg_progress(&tiny, &tiny_path, 90, &|done, total| {
            tiny_rows.borrow_mut().push((done, total));
        }), "tiny JPEG must save");
        assert_eq!(tiny_rows.into_inner(), vec![(6, 6)], "a sub-block-row picture reports its final line");
        assert!(thumbnails::open_image(&tiny_path).is_ok(), "tiny JPEG must decode again");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn convert_dest_for_location_subfolder_and_extension() {
        let src = Path::new("C:\\pics\\holiday.png");
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("JPG");
        assert_eq!(convert_dest_for(src, &s), Path::new("C:\\pics\\holiday.jpg"));
        s.dest_mode = 1;
        s.dest_folder = "D:\\out".to_string();
        assert_eq!(convert_dest_for(src, &s), Path::new("D:\\out\\holiday.jpg"));
        s.create_subfolder = true;
        s.subfolder_name = "Small".to_string();
        assert_eq!(convert_dest_for(src, &s), Path::new("D:\\out\\Small\\holiday.jpg"));
        s.subfolder_name = String::new();
        assert_eq!(convert_dest_for(src, &s), Path::new("D:\\out\\Converted\\holiday.jpg"),
            "an empty subfolder name creates a Converted folder");
        s.format_idx = convert_format_idx("TIFF");
        assert_eq!(convert_dest_for(src, &s), Path::new("D:\\out\\Converted\\holiday.tif"));
    }

    fn write_test_png(path: &Path) {
        image::RgbImage::from_fn(8, 6, |x, y| image::Rgb([(x * 30) as u8, (y * 40) as u8, 120]))
            .save(path).expect("write test png");
    }

    #[test]
    fn convert_actually_converts_and_removes_the_original_when_ticked() {
        let root = temp_root("convert-basic");
        let src = root.join("holiday.png");
        write_test_png(&src);
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("JPG");
        s.overwrite = 1;
        s.preserve_modified = false;
        app.do_convert(vec![src.clone()], s, None); app.drain_op_job();
        let dst = root.join("holiday.jpg");
        assert!(dst.exists(), "converted JPG must be written next to the source: {}", app.convert_done_msg);
        assert!(thumbnails::open_image(&dst).is_ok(), "converted JPG must decode again");
        assert!(!src.exists(), "Remove original files was ticked, so the PNG must be gone");
        assert!(app.convert_done_msg.contains("Converted 1"), "result line: {}", app.convert_done_msg);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn convert_shows_progress_before_working_and_closes_its_dialog() {
        // The person's report: "Image finishes converting before
        // progress dialog is shown. Probably convert happens on UI
        // thread? Also, after image convert, dialog should close."
        // The convert now runs on a background worker gated until
        // the first frame with its progress box up has been drawn:
        // the box must be up (0%, not finished) while no file has
        // been touched yet, and the Convert dialog must be closed
        // once the job has finished.
        let root = temp_root("convert-progress-first");
        let src = root.join("holiday.png");
        write_test_png(&src);
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.show_convert = true;
        app.show_convert_jpeg = true;
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("JPG");
        s.overwrite = 1;
        s.preserve_modified = false;
        s.remove_originals = false;
        app.do_convert(vec![src.clone()], s, None);
        let prog = app.op_progress.as_ref().expect("the progress box must come up when a convert starts");
        assert_eq!(prog.title, "Convert file format");
        assert!(!prog.finished, "progress must start unfinished, not appear already done");
        assert_eq!(prog.done, 0);
        assert!(app.convert_rx.is_some(), "the conversion must be running on the background worker, not the UI thread");
        assert!(!root.join("holiday.jpg").exists(), "no file may be converted before the first painted frame releases the worker");
        assert!(app.show_convert, "the dialog stays open while the conversion runs");
        // End of the first painted frame: the gate opens.
        app.step_op_job_after_paint();
        app.drain_op_job();
        let dst = root.join("holiday.jpg");
        assert!(dst.exists(), "converted JPG must be written: {}", app.convert_done_msg);
        assert!(!app.show_convert, "the Convert dialog must close after the conversion finishes");
        assert!(!app.show_convert_jpeg, "its sub-dialogs close with it");
        assert!(app.op_progress.as_ref().unwrap().finished, "the progress box reports the finished result before dismissing itself");
        assert!(app.convert_done_msg.contains("Converted 1"), "result line: {}", app.convert_done_msg);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn convert_reports_granular_current_file_progress_for_a_batch() {
        // The person's ask: converting 3 files used to show only
        // 0% 33% 66% 100%, and each file jumped 0% -> 100%. The
        // worker must now report step checkpoints INSIDE each
        // file (opening / opened / writing / written / finishing),
        // reset for the next file, so both bars move granularly.
        let root = temp_root("convert-granular");
        let mut plan: Vec<(PathBuf, PathBuf)> = Vec::new();
        for stem in ["a", "b", "c"] {
            let src = root.join(format!("{stem}.png"));
            write_test_png(&src);
            plan.push((src, root.join(format!("{stem}.jpg"))));
        }
        let mut s = ConvertSettings::default();
        s.format_idx = convert_format_idx("JPG");
        s.overwrite = 1;
        s.preserve_modified = false;
        s.remove_originals = false;
        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (tx, rx) = mpsc::channel::<ConvertEvent>();
        let handle = std::thread::spawn(move || convert_worker_main(plan, s, 1, start_rx, tx));
        start_tx.send(()).expect("release the worker gate");
        // (done_before_this_file, current name, file fraction, stage)
        let mut progress: Vec<(usize, String, f32, String)> = Vec::new();
        let mut made = 0usize;
        loop {
            match rx.recv() {
                Ok(ConvertEvent::Progress { done, current, file_frac, stage }) => progress.push((done, current, file_frac, stage)),
                Ok(ConvertEvent::Finished { made: m, skipped, .. }) => {
                    made = m.len();
                    assert_eq!(skipped, 0, "all three test photos convert");
                    break;
                }
                Err(_) => panic!("convert worker stopped without finishing: {progress:?}"),
            }
        }
        handle.join().expect("convert worker joins");
        assert_eq!(made, 3, "three photos converted");
        for i in 0..3 {
            let seq: Vec<f32> = progress.iter().filter(|(d, _, _, _)| *d == i).map(|(_, _, f, _)| *f).collect();
            assert!(!seq.is_empty(), "file {i} reported progress: {progress:?}");
            assert_eq!(seq[0], 0.0, "file {i} starts its bar at 0: {seq:?}");
            assert!(seq.iter().all(|&f| (0.0..=1.0).contains(&f)), "file {i} fractions stay in range: {seq:?}");
            assert!(seq.windows(2).all(|w| w[1] >= w[0] - 0.001), "file {i} climbs without going backwards: {seq:?}");
            // The granular middle the person asked for: opened,
            // writing and written checkpoints, not just 0 -> 100.
            for want in [FILE_STAGE_OPENED, FILE_STAGE_WRITING, FILE_STAGE_WRITTEN] {
                assert!(seq.iter().any(|&f| (f - want).abs() < 0.001), "file {i} passes {want} (got {seq:?})");
            }
            assert!(seq.iter().any(|&f| f > 0.0 && f < 1.0), "file {i} has intermediate values, not only 0/100: {seq:?}");
            assert!(*seq.iter().max_by(|a, b| a.partial_cmp(b).unwrap()).unwrap() >= FILE_STAGE_FINISHING, "file {i} reaches finishing: {seq:?}");
        }
        assert!(progress.iter().any(|(_, _, _, stage)| stage == "Writing JPG"), "the writing step is named: {progress:?}");
        // Folded into the batch bar, (done + file fraction) / 3
        // climbs through values between the old 0/33/66/100 stops.
        let batch: Vec<f32> = progress.iter().map(|(d, _, f, _)| (*d as f32 + *f) / 3.0).collect();
        assert!(batch.windows(2).all(|w| w[1] >= w[0] - 0.001), "batch bar never goes backwards: {batch:?}");
        assert!(batch.iter().any(|&f| f > 0.0 && f < 1.0 / 3.0), "batch passes between 0% and 33%: {batch:?}");
        assert!(batch.iter().any(|&f| f > 1.0 / 3.0 && f < 2.0 / 3.0), "batch passes between 33% and 66%: {batch:?}");
        assert!(batch.iter().any(|&f| f > 2.0 / 3.0 && f < 1.0), "batch passes between 66% and 100%: {batch:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn progress_box_bars_combine_batch_and_current_file() {
        // Batch bar = whole files + the current file part-way;
        // current-file bar = the checkpoint, creeping gently
        // towards the next one only while a live step runs.
        let t0 = Instant::now();
        let mut p = OpProgress::new("Convert file format".to_string(), "b.jpg".to_string(), 3);
        p.done = 1;
        p.set_file_progress(0.5, "Writing JPG");
        assert_eq!(p.display_file_fraction(t0), 0.5, "a UI-thread checkpoint shows exactly");
        assert!((p.overall_fraction_at(t0) - 0.5).abs() < 0.001, "1 done + half of the next of 3 = 50%: {}", p.overall_fraction_at(t0));
        assert_eq!(p.percent_at(t0), "50%");
        assert_eq!(p.file_percent_at(t0), "50%");
        p.done = 0;
        p.set_file_progress(0.0, "");
        assert_eq!(p.percent_at(t0), "0%");
        p.done = 2;
        p.set_file_progress(FILE_STAGE_FINISHING, "Finishing");
        assert_eq!(p.percent_at(t0), "98%", "2 done + 95% of the third of 3");
        p.finished = true;
        assert_eq!(p.overall_fraction_at(t0), 1.0);
        assert_eq!(p.display_file_fraction(t0), 1.0);
        assert_eq!(p.percent_at(t0), "100%");
        // The creep: exact at 0s, part-way later, never reaching
        // the next checkpoint (the real report replaces it).
        assert_eq!(creep_toward(0.45, 0.85, Duration::ZERO), 0.45);
        let mid = creep_toward(0.45, 0.85, Duration::from_millis(900));
        assert!(mid > 0.45 && mid < 0.85, "creeps into the gap: {mid}");
        // Slow enough to still be early in the gap after ~1s of a
        // seconds-long encode (the old curve was already ~62% of
        // the way there and then sat parked): under a quarter of
        // the gap at 900ms, and still well short of the next
        // checkpoint at 5s, but visibly further along by then.
        assert!(mid < 0.45 + 0.25 * (0.85 - 0.45), "creep is slow at first: {mid}");
        let five = creep_toward(FILE_STAGE_WRITING, FILE_STAGE_WRITTEN, Duration::from_secs(5));
        let one = creep_toward(FILE_STAGE_WRITING, FILE_STAGE_WRITTEN, Duration::from_secs(1));
        assert!(five > one && five < FILE_STAGE_WRITING + 0.85 * (FILE_STAGE_WRITTEN - FILE_STAGE_WRITING),
            "still moving, not parked, at 5s: one={one} five={five}");
        let late = creep_toward(0.45, 0.85, Duration::from_secs(60));
        assert!(late > mid && late < 0.85, "settles below the next checkpoint: {late}");
        assert_eq!(creep_toward(0.85, 0.45, Duration::from_secs(60)), 0.85, "a backwards target stays put");
        // A live worker checkpoint creeps; a plain one does not.
        let mut live = OpProgress::new("Convert file format".to_string(), "a.jpg".to_string(), 1);
        live.set_file_progress_live(FILE_STAGE_WRITING, "Writing JPG", t0);
        assert_eq!(live.display_file_fraction(t0), FILE_STAGE_WRITING);
        let later = live.display_file_fraction(t0 + Duration::from_millis(900));
        assert!(later > FILE_STAGE_WRITING && later < FILE_STAGE_WRITTEN, "live bar creeps during the write: {later}");
        // A fresh report landing just behind the creeped display
        // (the next percent-of-rows report) must not tick the bar
        // backwards; a report of 0 (the next file) still resets it.
        live.set_file_progress_live(FILE_STAGE_WRITING, "Writing PNG — line 41 of 4000", t0 + Duration::from_millis(900));
        assert!(live.display_file_fraction(t0 + Duration::from_millis(900)) >= later - 0.001,
            "bar does not step backwards within a file");
        live.set_file_progress_live(0.0, "Opening photo", t0 + Duration::from_millis(900));
        assert_eq!(live.display_file_fraction(t0 + Duration::from_millis(900)), 0.0, "a new file resets the bar");
    }

    #[test]
    fn convert_overwrite_skip_rename_and_ask() {
        let root = temp_root("convert-overwrite");
        let src = root.join("pic.png");
        write_test_png(&src);
        let sentinel = root.join("pic.jpg");
        fs::write(&sentinel, b"keep me").unwrap();
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let base = || {
            let mut s = ConvertSettings::default();
            s.format_idx = convert_format_idx("JPG");
            s.remove_originals = false;
            s.preserve_modified = false;
            s
        };
        // Skip existing: nothing written, original kept.
        let mut s = base(); s.overwrite = 2;
        app.do_convert(vec![src.clone()], s, None); app.drain_op_job();
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep me", "Skip must not touch the existing file");
        assert!(src.exists());
        // Ask: nothing written yet, the question is pending.
        let mut s = base(); s.overwrite = 0;
        app.do_convert(vec![src.clone()], s.clone(), None); app.drain_op_job();
        assert!(app.convert_pending.is_some(), "Ask with a clash must wait for the answer");
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep me");
        // Rename automatically: a unique _1 file appears instead.
        let mut s = base(); s.overwrite = 3;
        app.do_convert(vec![src.clone()], s, None); app.drain_op_job();
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep me");
        assert!(root.join("pic_1.jpg").exists(), "Rename automatically must make pic_1.jpg");
        assert!(src.exists(), "originals kept (unticked)");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn convert_to_specific_folder_with_subfolder_and_pcx_wbmp() {
        let root = temp_root("convert-loc");
        let src = root.join("scan.png");
        write_test_png(&src);
        let out = root.join("chosen");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let mut s = ConvertSettings::default();
        s.dest_mode = 1;
        s.dest_folder = out.display().to_string();
        s.create_subfolder = true;
        s.subfolder_name = "Small".to_string();
        s.remove_originals = false;
        s.preserve_modified = false;
        s.overwrite = 1;
        s.format_idx = convert_format_idx("PCX");
        app.do_convert(vec![src.clone()], s.clone(), None); app.drain_op_job();
        let pcx = out.join("Small").join("scan.pcx");
        assert!(pcx.exists(), "PCX must land in the created subfolder: {}", app.convert_done_msg);
        let decoded = thumbnails::open_image(&pcx).expect("written PCX decodes");
        assert_eq!((decoded.width(), decoded.height()), (8, 6));
        s.format_idx = convert_format_idx("WBMP");
        app.do_convert(vec![src.clone()], s, None); app.drain_op_job();
        let wbmp = out.join("Small").join("scan.wbmp");
        assert!(wbmp.exists(), "WBMP must be written: {}", app.convert_done_msg);
        let decoded = thumbnails::open_image(&wbmp).expect("written WBMP decodes");
        assert_eq!((decoded.width(), decoded.height()), (8, 6));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn thumb_view_rotate_flip_and_resize_run_as_progress_jobs() {
        // The person's ask: in thumbnail view, rotate right/left,
        // flip horizontal/vertical and resize must work on the
        // selected files, and every operation must bring up a
        // progress box that shows percent and dismisses when done.
        let root = temp_root("opjobs");
        // a.png: 40x20 solid; b.png: 30x10 solid; c.png: 4x2 with a
        // red left half and a blue right half (so a flip is visible
        // in the pixels, not just in the file size).
        image::RgbImage::from_pixel(40, 20, image::Rgb([200, 80, 40])).save(root.join("a.png")).expect("a.png");
        image::RgbImage::from_pixel(30, 10, image::Rgb([40, 80, 200])).save(root.join("b.png")).expect("b.png");
        image::RgbImage::from_fn(4, 2, |x, _y| if x < 2 { image::Rgb([220, 20, 20]) } else { image::Rgb([20, 20, 220]) })
            .save(root.join("c.png")).expect("c.png");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let idx_of = |app: &ImageApp, name: &str| app.photos.iter().position(|p| p.name == name).unwrap();
        let dims = |p: &Path| { let i = thumbnails::open_image(p).expect("decodes"); (i.width(), i.height()) };

        // Rotate right on two selected thumbnails: the progress box
        // comes up first (nothing has run yet), then the job runs
        // and the box reports finished at 100%.
        app.selected = vec![idx_of(&app, "a.png"), idx_of(&app, "b.png")];
        app.focused = Some(app.selected[0]);
        app.rotate_selected(true);
        let prog = app.op_progress.as_ref().expect("rotate must bring up the progress box");
        assert_eq!(prog.title, "Rotate right");
        assert_eq!((prog.done, prog.total), (0, 2), "box starts at 0 of 2 files");
        assert!(!prog.finished);
        assert_eq!(dims(&root.join("a.png")), (40, 20), "no file is touched before the job steps");
        app.drain_op_job();
        assert_eq!(dims(&root.join("a.png")), (20, 40), "rotated right swaps width and height");
        assert_eq!(dims(&root.join("b.png")), (10, 30));
        let prog = app.op_progress.as_ref().expect("box stays up briefly after finishing");
        assert!(prog.finished && prog.fraction() == 1.0 && prog.percent_text() == "100%", "finished box reads 100%: {}", prog.percent_text());
        assert!(app.status_msg.contains("Rotated right"), "status: {}", app.status_msg);

        // Rotate left brings a.png back to landscape.
        app.selected = vec![idx_of(&app, "a.png")];
        app.focused = Some(app.selected[0]);
        app.rotate_selected(false);
        app.drain_op_job();
        assert_eq!(dims(&root.join("a.png")), (40, 20), "rotated left swaps back");

        // Flip horizontally mirrors c.png: red left half becomes blue.
        app.selected = vec![idx_of(&app, "c.png")];
        app.focused = Some(app.selected[0]);
        app.flip_selected(true);
        assert_eq!(app.op_progress.as_ref().unwrap().title, "Flip horizontally");
        app.drain_op_job();
        let flipped = thumbnails::open_image(&root.join("c.png")).expect("flipped c decodes").to_rgb8();
        let left = flipped.get_pixel(0, 0).0;
        let right = flipped.get_pixel(3, 0).0;
        assert!(left[2] > 150 && right[0] > 150, "horizontal flip mirrors the photo: left={:?} right={:?}", left, right);

        // Flip vertically on the same photo swaps top and bottom:
        // paint a top-red/bottom-blue copy first.
        image::RgbImage::from_fn(2, 4, |_x, y| if y < 2 { image::Rgb([220, 20, 20]) } else { image::Rgb([20, 20, 220]) })
            .save(root.join("c.png")).expect("c.png rewrite");
        app.load_folder();
        app.selected = vec![idx_of(&app, "c.png")];
        app.focused = Some(app.selected[0]);
        app.flip_selected(false);
        assert_eq!(app.op_progress.as_ref().unwrap().title, "Flip vertically");
        app.drain_op_job();
        let flipped = thumbnails::open_image(&root.join("c.png")).expect("flipped c decodes").to_rgb8();
        assert!(flipped.get_pixel(0, 0).0[2] > 150, "vertical flip puts the blue bottom on top");

        // Resize from the thumbnail view's Resize dialog path: the
        // progress box comes up before any file changes, and the
        // resize (80% of original, in place) lands after the drain.
        app.selected = vec![idx_of(&app, "b.png")];
        app.focused = Some(app.selected[0]);
        app.open_resize();
        app.resize_options.mode = 0;
        app.resize_options.overwrite = 1;
        app.resize_options.preserve_modified = false;
        app.resize_options.output_format.clear();
        let spec = ResizeSpec::default(); // 80%, width and height
        app.do_resize(app.resize_targets.clone(), spec, None);
        let prog = app.op_progress.as_ref().expect("resize must bring up the progress box");
        assert_eq!(prog.title, "Resize images");
        assert!(!prog.finished);
        assert_eq!(dims(&root.join("b.png")), (10, 30), "resize has not touched the file yet");
        app.drain_op_job();
        assert_eq!(dims(&root.join("b.png")), (8, 24), "80% of 10x30 after the job runs: {}", app.resize_done_msg);
        assert!(app.op_progress.as_ref().unwrap().finished);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_progress_box_stays_compact_not_full_height() {
        // Attachments/picture-66.png: the Copy progress box filled
        // the whole window height ("Copy, move, etc dialog is
        // really tall") with Close stranded halfway down. Drive
        // the real box for several frames at 1280x1000, running
        // and finished, and its measured size must stay a small
        // centred progress box — never the screen height.
        let root = temp_root("opboxsize");
        image::RgbImage::from_pixel(8, 8, image::Rgb([120, 60, 30])).save(root.join("a.png")).expect("a.png");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 1000.0));
        let frame = |app: &mut ImageApp, ctx: &egui::Context| {
            let mut input = egui::RawInput::default();
            input.screen_rect = Some(screen);
            let _ = ctx.run(input, |ctx| app.op_progress_window(ctx));
        };
        // Running state, several frames (the feedback loop that
        // grew the box ran frame to frame).
        app.op_progress = Some(OpProgress::new("Copy".to_string(), "a.png".to_string(), 1));
        for _ in 0..4 { frame(&mut app, &ctx); }
        assert!((300.0..=450.0).contains(&app.op_progress_last_w), "running box width {} must stay a small dialog", app.op_progress_last_w);
        assert!((80.0..=200.0).contains(&app.op_progress_last_h), "running box height {} must stay compact, not full-height", app.op_progress_last_h);
        // Finished at 100% (the picture-66 state): a line or two
        // more, still compact.
        {
            let p = app.op_progress.as_mut().unwrap();
            p.finished = true;
            p.done = 1;
            p.final_msg = "Copied 1 item(s) to D:\\Copy Dest".to_string();
        }
        for _ in 0..4 { frame(&mut app, &ctx); }
        assert!((300.0..=450.0).contains(&app.op_progress_last_w), "finished box width {} must stay a small dialog", app.op_progress_last_w);
        assert!((80.0..=260.0).contains(&app.op_progress_last_h), "finished box height {} must stay compact, not full-height", app.op_progress_last_h);
        let _ = fs::remove_dir_all(&root);
        // The pure sizing helper: a screen-height measurement
        // (or none yet) must fall back to the compact estimate.
        let (w, h) = op_progress_box_size(368.0, 787.0, true, true, "Copied 1 item(s)");
        assert!((320.0..=440.0).contains(&w) && (80.0..=260.0).contains(&h), "wild measurement clamped: {w}x{h}");
        let (w, h) = op_progress_box_size(0.0, 0.0, false, false, "");
        assert_eq!((w, h), (368.0, 158.0), "no measurement yet uses the running estimate (two bars)");
        let (_, h) = op_progress_box_size(368.0, 150.0, true, true, &"x".repeat(500));
        assert!(h <= 230.0, "a long result message is capped, got {h}");
    }

    #[test]
    fn rotate_flip_resize_convert_act_on_the_displayed_exif_photo() {
        // The person's EXIF report: a photo stored landscape but
        // tagged orientation 6 SHOWS portrait; Rotate Right must
        // turn that shown portrait, not the stored landscape.
        // (Acting on the stored pixels made "Rotate Right" look
        // unchanged and "Rotate Left" look turned by 180°.)
        //
        // Stored 40x20, four solid quadrants: TL red, TR green,
        // BL blue, BR white. Shown (90° CW, corners cycling
        // TL→TR→BR→BL): TL blue, TR red, BL white, BR green, at
        // 20x40. Each expectation below is that shown photo then
        // turned/flipped once more.
        fn write_exif6_jpeg(path: &Path) {
            use std::io::Cursor;
            let img = image::RgbImage::from_fn(40, 20, |x, y| {
                match (x >= 20, y >= 10) {
                    (false, false) => image::Rgb([230, 30, 30]),
                    (true, false) => image::Rgb([30, 200, 30]),
                    (false, true) => image::Rgb([30, 30, 230]),
                    (true, true) => image::Rgb([240, 240, 240]),
                }
            });
            let mut jpeg: Vec<u8> = Vec::new();
            img.write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).expect("jpeg encodes");
            // Little-endian TIFF, IFD0 with one entry: orientation 6.
            let mut tiff: Vec<u8> = Vec::new();
            tiff.extend_from_slice(b"II");
            tiff.extend_from_slice(&42u16.to_le_bytes());
            tiff.extend_from_slice(&8u32.to_le_bytes());
            tiff.extend_from_slice(&1u16.to_le_bytes());
            tiff.extend_from_slice(&0x0112u16.to_le_bytes());
            tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&6u16.to_le_bytes());
            tiff.extend_from_slice(&[0, 0]);
            tiff.extend_from_slice(&0u32.to_le_bytes());
            let seglen = (2 + 6 + tiff.len()) as u16;
            let mut file: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
            file.extend_from_slice(&seglen.to_be_bytes());
            file.extend_from_slice(b"Exif\0\0");
            file.extend_from_slice(&tiff);
            file.extend_from_slice(&jpeg[2..]);
            fs::write(path, &file).expect("exif6 jpeg written");
            assert_eq!(thumbnails::exif_orientation(path), Some(6), "fixture really is orientation 6");
        }
        fn quadrant(img: &image::RgbImage, x: u32, y: u32) -> &'static str {
            let p = img.get_pixel(x, y).0;
            let near = |c: [u8; 3]| (0..3).map(|i| (p[i] as i32 - c[i] as i32).abs()).sum::<i32>();
            let named = [("red", near([230, 30, 30])), ("green", near([30, 200, 30])), ("blue", near([30, 30, 230])), ("white", near([240, 240, 240]))];
            named.iter().min_by_key(|(_, d)| *d).unwrap().0
        }
        fn fresh_app(tag: &str) -> (PathBuf, ImageApp, usize) {
            let root = temp_root(tag);
            let path = root.join("photo.jpg");
            write_exif6_jpeg(&path);
            let app = ImageApp::new(Some(root.clone()), None, None, None);
            let idx = app.photos.iter().position(|p| p.name == "photo.jpg").expect("photo listed");
            (root, app, idx)
        }
        fn select(app: &mut ImageApp, idx: usize) {
            app.selected = vec![idx]; app.focused = Some(idx); app.last_clicked = Some(idx);
        }
        fn stored_rgb(path: &Path) -> image::RgbImage {
            thumbnails::open_image(path).expect("result decodes").to_rgb8()
        }

        // Rotate Right from the shown portrait: 40x20 again, with
        // white TL, blue TR, green BL, red BR.
        {
            let (root, mut app, idx) = fresh_app("exif6_rotright");
            let path = root.join("photo.jpg");
            select(&mut app, idx);
            app.rotate_selected(true);
            assert!(app.op_job_fresh, "a new job must wait for one painted frame before touching a file");
            app.step_op_job_after_paint();
            assert!(!app.op_job_fresh);
            assert_eq!(quadrant(&stored_rgb(&path), 10, 5), "red", "no file touched until a painted frame has passed — the stored TL is still red");
            app.step_op_job_after_paint();
            app.drain_op_job();
            let img = stored_rgb(&path);
            assert_eq!((img.width(), img.height()), (40, 20), "rotate right from the displayed portrait");
            assert_eq!(quadrant(&img, 10, 5), "white", "TL after rotate right");
            assert_eq!(quadrant(&img, 30, 5), "blue", "TR after rotate right");
            assert_eq!(quadrant(&img, 10, 15), "green", "BL after rotate right");
            assert_eq!(quadrant(&img, 30, 15), "red", "BR after rotate right");
            assert_eq!(thumbnails::exif_orientation(&path), None, "the saved file stands on its own pixels, no orientation tag");
            let _ = fs::remove_dir_all(&root);
        }
        // Rotate Left from the shown portrait: TL red, TR green,
        // BL blue, BR white — NOT a 180°-looking result.
        {
            let (root, mut app, idx) = fresh_app("exif6_rotleft");
            let path = root.join("photo.jpg");
            select(&mut app, idx);
            app.rotate_selected(false);
            app.drain_op_job();
            let img = stored_rgb(&path);
            assert_eq!((img.width(), img.height()), (40, 20));
            assert_eq!(quadrant(&img, 10, 5), "red", "TL after rotate left");
            assert_eq!(quadrant(&img, 30, 5), "green", "TR after rotate left");
            assert_eq!(quadrant(&img, 10, 15), "blue", "BL after rotate left");
            assert_eq!(quadrant(&img, 30, 15), "white", "BR after rotate left");
            let _ = fs::remove_dir_all(&root);
        }
        // Flip Horizontal mirrors the shown portrait (still 20x40):
        // TL red, TR blue, BL green, BR white.
        {
            let (root, mut app, idx) = fresh_app("exif6_fliph");
            let path = root.join("photo.jpg");
            select(&mut app, idx);
            app.flip_selected(true);
            app.drain_op_job();
            let img = stored_rgb(&path);
            assert_eq!((img.width(), img.height()), (20, 40), "flip keeps the displayed portrait shape");
            assert_eq!(quadrant(&img, 5, 10), "red", "TL after flip horizontal");
            assert_eq!(quadrant(&img, 15, 10), "blue", "TR after flip horizontal");
            assert_eq!(quadrant(&img, 5, 30), "green", "BL after flip horizontal");
            assert_eq!(quadrant(&img, 15, 30), "white", "BR after flip horizontal");
            let _ = fs::remove_dir_all(&root);
        }
        // Resize 50% sizes the DISPLAYED 20x40 (to 10x20) and the
        // preserved EXIF has its orientation reset, so the saved
        // JPEG does not get turned a second time on display.
        {
            let (root, mut app, idx) = fresh_app("exif6_resize");
            let path = root.join("photo.jpg");
            select(&mut app, idx);
            app.resize_options.mode = 0;
            app.resize_options.overwrite = 1;
            app.resize_options.preserve_metadata = true;
            app.resize_options.preserve_modified = false;
            app.resize_options.output_format.clear();
            let spec = ResizeSpec { mode: 0, percentage: 50.0, percent_apply: 2, ..ResizeSpec::default() };
            app.do_resize(vec![path.clone()], spec, None);
            app.drain_op_job();
            let img = stored_rgb(&path);
            assert_eq!((img.width(), img.height()), (10, 20), "50% of the displayed 20x40");
            assert_eq!(thumbnails::exif_orientation(&path), Some(1), "preserved EXIF orientation reset for the baked pixels: {}", app.resize_done_msg);
            let _ = fs::remove_dir_all(&root);
        }
        // Convert to PNG keeps the displayed portrait (a PNG has no
        // JPEG orientation tag to preserve it with).
        {
            let (root, mut app, idx) = fresh_app("exif6_convert");
            let src = root.join("photo.jpg");
            select(&mut app, idx);
            let mut s = ConvertSettings::default();
            s.format_idx = convert_format_idx("PNG");
            s.overwrite = 1;
            s.remove_originals = false;
            app.do_convert(vec![src], s, None);
            app.drain_op_job();
            let png = root.join("photo.png");
            let img = stored_rgb(&png);
            assert_eq!((img.width(), img.height()), (20, 40), "converted PNG is the displayed portrait: {}", app.convert_done_msg);
            assert_eq!(quadrant(&img, 15, 10), "red", "TR of the displayed photo survives conversion");
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn segments_with_orientation_reset_rewrites_only_the_tag() {
        // Big-endian TIFF with orientation 8: reset to 1, leaving
        // another IFD entry and the segment framing untouched.
        let mut seg: Vec<u8> = vec![0xFF, 0xE1, 0, 0];
        seg.extend_from_slice(b"Exif\0\0");
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"MM");
        tiff.extend_from_slice(&42u16.to_be_bytes());
        tiff.extend_from_slice(&8u32.to_be_bytes());
        tiff.extend_from_slice(&2u16.to_be_bytes());
        for (tag, val) in [(0x0112u16, 8u16), (0x010F, 7)] {
            tiff.extend_from_slice(&tag.to_be_bytes());
            tiff.extend_from_slice(&3u16.to_be_bytes());
            tiff.extend_from_slice(&1u32.to_be_bytes());
            tiff.extend_from_slice(&val.to_be_bytes());
            tiff.extend_from_slice(&[0, 0]);
        }
        tiff.extend_from_slice(&0u32.to_be_bytes());
        seg.extend_from_slice(&tiff);
        let seglen = (seg.len() - 2) as u16;
        seg[2] = (seglen >> 8) as u8; seg[3] = seglen as u8;
        let out = segments_with_orientation_reset(&[seg.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), seg.len(), "same framing and length");
        // Orientation entry value bytes (big-endian 1) ...
        assert_eq!(&out[0][10 + 8 + 2 + 8..10 + 8 + 2 + 8 + 2], &[0, 1]);
        // ... and the neighbouring tag keeps its value 7.
        assert_eq!(&out[0][10 + 8 + 2 + 12 + 8..10 + 8 + 2 + 12 + 8 + 2], &[0, 7]);
        // A non-EXIF segment passes through byte-identical.
        let other = vec![0xFF, 0xE2, 0, 4, 1, 2, 3, 4];
        assert_eq!(segments_with_orientation_reset(&[other.clone()]), vec![other]);
    }

    #[test]
    fn resize_percent_pixels_and_print_sizes_with_fit_and_reduce_rules() {
        // Percentage (picture-48): 80% of original, width and height.
        let mut spec = ResizeSpec::default();
        assert_eq!(resize_target_size(&spec, 1000, 500), Some((800, 400)));
        // Percentage applied to width only / height only.
        spec.percent_apply = 0;
        assert_eq!(resize_target_size(&spec, 1000, 500), Some((800, 500)));
        spec.percent_apply = 1;
        assert_eq!(resize_target_size(&spec, 1000, 500), Some((1000, 400)));

        // Size in pixels (picture-49/50): fit within 720×720,
        // preserve aspect, reduce only.
        let mut spec = ResizeSpec { mode: 1, ..ResizeSpec::default() };
        assert_eq!(resize_target_size(&spec, 1440, 720), Some((720, 360)));
        // A smaller photo would have to enlarge: reduce only skips it.
        assert_eq!(resize_target_size(&spec, 360, 180), None);
        // Enlarge only takes the small one and skips the big one.
        spec.resize_kind = 0;
        assert_eq!(resize_target_size(&spec, 360, 180), Some((720, 360)));
        assert_eq!(resize_target_size(&spec, 1440, 720), None);
        // Enlarge or reduce takes both.
        spec.resize_kind = 2;
        assert_eq!(resize_target_size(&spec, 360, 180), Some((720, 360)));
        // Fit within: width only ignores the height box.
        spec.fit_within = 0;
        spec.pixel_width = 720; spec.pixel_height = 200;
        assert_eq!(resize_target_size(&spec, 1440, 720), Some((720, 360)));
        // Width and height fits inside both sides.
        spec.fit_within = 2;
        assert_eq!(resize_target_size(&spec, 1440, 720), Some((400, 200)));
        // Width or height (largest image): the larger side (width
        // here) takes its target side.
        spec.fit_within = 3;
        assert_eq!(resize_target_size(&spec, 1440, 720), Some((720, 360)));
        // Without preserving aspect, width+height is the exact box.
        spec.fit_within = 2; spec.preserve_aspect = false;
        assert_eq!(resize_target_size(&spec, 1440, 720), Some((720, 200)));

        // Actual/Print size (picture-51/52): 6×4 inches at 300 dpi
        // is an 1800×1200 px box; cm and mm convert through inches.
        assert!((print_size_px(6.0, 0, 300) - 1800.0).abs() < 0.01);
        assert!((print_size_px(15.24, 1, 300) - 1800.0).abs() < 0.01);
        assert!((print_size_px(152.4, 2, 300) - 1800.0).abs() < 0.01);
        let spec = ResizeSpec { mode: 2, ..ResizeSpec::default() };
        assert_eq!(resize_target_size(&spec, 3600, 2400), Some((1800, 1200)));
        assert_eq!(resize_spec_summary(&spec), "to fit within 6 × 4 inches at 300 dpi (Width and height)");
    }

    #[test]
    fn bottom_bar_keeps_selected_photo_actual_dimensions_even_with_a_folder_selected() {
        // Attachments/picture-55: Resize at Size in pixels while
        // the bottom bar shows the selected image's actual
        // dimensions ("755x535x24b" there) followed by the
        // Selected Folder note — the folder does not hide them.
        // (The fields themselves are now linked to the photo's
        // shape — 720x510, not the square 720x720 the person
        // objected to; see the assertions at the end.)
        let root = temp_root("statusdims");
        // aaa.jpg sorts first, so a fallback to "the first photo"
        // would pick the wrong picture — the test proves the last
        // photo looked at is the one remembered.
        image::RgbImage::from_pixel(10, 10, image::Rgb([1, 2, 3]))
            .save(root.join("aaa.jpg")).expect("test image");
        image::RgbImage::from_pixel(755, 535, image::Rgb([120, 90, 60]))
            .save(root.join("photo.jpg")).expect("test image");
        fs::create_dir_all(root.join("ASUS")).unwrap();
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        let i = app.photos.iter().position(|p| p.name == "photo.jpg").unwrap();
        app.selected = vec![i];
        app.focused = Some(i);
        app.last_clicked = Some(i);
        app.selected_folders = vec![root.join("ASUS")];
        assert_eq!(app.status_photo_index(), Some(i), "explicit photo keeps the bar segment");
        let p = &app.photos[i];
        assert_eq!(photo_dims_label(p), "755x535x24b", "actual file dimensions, not display size");
        // The real click path: clicking a folder tile runs
        // clear_photo_selection() (select_folder) — the photo
        // selection highlight goes, file actions act on the folder,
        // yet the bar still describes the last photo looked at and
        // Resize still opens on it. (Regression: this used to clear
        // last_clicked too, so through normal clicks nothing had
        // changed — only the staged screenshot showed the fix.)
        app.clear_photo_selection();
        assert!(app.selected.is_empty() && app.focused.is_none());
        assert_eq!(app.target_paths(), vec![root.join("ASUS")], "folder actions still act on the folder");
        assert_eq!(app.status_photo_index(), Some(i), "bar keeps the last photo after a folder click");
        app.open_resize();
        assert_eq!(app.resize_targets, vec![root.join("photo.jpg")], "Resize opens on the last photo looked at, not the first");
        // No explicit photo + a folder selected: the folder takes
        // the bar (the gallery folder-tile case).
        app.selected.clear(); app.focused = None; app.last_clicked = None;
        assert_eq!(app.status_photo_index(), None);
        // And open_resize on the single explicit selection still
        // captures just that photo (the singular Resize Image).
        app.selected = vec![i]; app.focused = Some(i);
        app.selected_folders.clear();
        app.open_resize();
        assert_eq!(app.resize_targets, vec![root.join("photo.jpg")]);
        // The person's complaint (picture-55 / the GIF): the dialog
        // showed 720x720 over this 755x535 photo. With aspect
        // preserved it must open linked — 720 wide -> 510 high
        // (720 * 535 / 755 = 510.2) — and the print pair likewise
        // fits the 6x4 box at the photo's shape (height-limited:
        // 4 * 755 / 535 = 5.646 wide).
        assert_eq!((app.resize_spec.ref_width, app.resize_spec.ref_height), (755, 535));
        assert_eq!(app.resize_spec.pixel_width, 720);
        assert_eq!(app.resize_spec.pixel_height, 510, "755x535 photo must not open as a square");
        assert!((app.resize_spec.print_height - 4.0).abs() < 0.01);
        assert!((app.resize_spec.print_width - 5.6458).abs() < 0.01, "print width {} ", app.resize_spec.print_width);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resize_preserve_aspect_links_width_and_height_both_ways() {
        // The person's exact example: original 755x535, dialog box
        // 720x720, aspect preserved. Changing the width must update
        // the height; changing the height must update the width.
        let mut spec = ResizeSpec { ref_width: 755, ref_height: 535, ..ResizeSpec::default() };
        assert!(spec.preserve_aspect);
        spec.sync_pairs_to_ref();
        assert_eq!((spec.pixel_width, spec.pixel_height), (720, 510));
        // Width 500 -> height 500*535/755 = 354.3 -> 354.
        spec.pixel_width = 500;
        spec.pixel_width_edited(720, 510);
        assert_eq!(spec.pixel_height, 354);
        // Height 200 -> width 200*755/535 = 282.2 -> 282.
        spec.pixel_height = 200;
        spec.pixel_height_edited(500, 354);
        assert_eq!(spec.pixel_width, 282);
        // Round trip: height 510 -> width 510*755/535 = 719.8 -> 720.
        spec.pixel_height = 510;
        spec.pixel_height_edited(282, 200);
        assert_eq!(spec.pixel_width, 720);
        // Portrait reference: the tall side limits instead.
        let mut portrait = ResizeSpec { ref_width: 535, ref_height: 755, ..ResizeSpec::default() };
        portrait.sync_pairs_to_ref();
        assert_eq!((portrait.pixel_width, portrait.pixel_height), (510, 720));
        // Print fields link the same way (inches here).
        spec.print_width = 10.0;
        spec.print_width_edited(6.0, 4.0);
        assert!((spec.print_height - 10.0 * 535.0 / 755.0).abs() < 0.01, "print height {}", spec.print_height);
        spec.print_height = 5.0;
        spec.print_height_edited(10.0, spec.print_height);
        assert!((spec.print_width - 5.0 * 755.0 / 535.0).abs() < 0.01, "print width {}", spec.print_width);
        // With preservation off, neither side follows the other.
        let mut free = ResizeSpec { preserve_aspect: false, ref_width: 755, ref_height: 535, ..ResizeSpec::default() };
        free.pixel_width = 100;
        free.pixel_width_edited(720, 720);
        assert_eq!(free.pixel_height, 720);
        free.pixel_height = 50;
        free.pixel_height_edited(100, 720);
        assert_eq!(free.pixel_width, 100);
        // Unknown reference shape: fall back to the pair's previous
        // shape (still linked, never left square on a width edit).
        let mut unknown = ResizeSpec::default();
        unknown.pixel_width = 360;
        unknown.pixel_width_edited(720, 720);
        assert_eq!(unknown.pixel_height, 360);
        unknown.pixel_height = 180;
        unknown.pixel_height_edited(360, 360);
        assert_eq!(unknown.pixel_width, 180);
    }

    #[test]
    fn resize_single_viewed_and_multi_select_batch_and_chosen_format() {
        let root = temp_root("resize-exec");
        // Two real pictures: a big one and a small one.
        image::RgbImage::from_pixel(40, 20, image::Rgb([200, 80, 40]))
            .save(root.join("big.png")).expect("big test image");
        image::RgbImage::from_pixel(8, 4, image::Rgb([40, 80, 200]))
            .save(root.join("small.png")).expect("small test image");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        assert_eq!(app.photos.len(), 2);

        // Open Resize in the big View: it captures just that photo.
        let big_i = app.photos.iter().position(|p| p.name == "big.png").unwrap();
        app.open_in_view(big_i);
        app.open_resize();
        assert_eq!(app.resize_targets, vec![root.join("big.png")], "single viewed photo is the target");
        // Percentage resize replaces the original in place.
        app.resize_options.output_format.clear();
        app.resize_options.mode = 0;
        app.resize_options.overwrite = 1;
        app.resize_options.preserve_modified = false;
        let mut spec = ResizeSpec::default(); // 80%, width and height
        app.do_resize(app.resize_targets.clone(), spec, None); app.drain_op_job();
        let img = thumbnails::open_image(&root.join("big.png")).expect("resized big decodes");
        assert_eq!((img.width(), img.height()), (32, 16), "80% of 40×20: {}", app.resize_done_msg);

        // Batch: both selected, pixel size with reduce-only —
        // the small photo is skipped, the big one becomes 20×10 px
        // saved as a renamed copy in the source folder.
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.selected = (0..app.photos.len()).collect();
        app.focused = Some(0);
        app.open_resize();
        assert_eq!(app.resize_targets.len(), 2, "multi-select batch targets");
        app.resize_options.mode = 1;
        app.resize_options.overwrite = 1;
        app.resize_options.preserve_modified = false;
        spec = ResizeSpec { mode: 1, pixel_width: 20, pixel_height: 20, resize_kind: 1, ..ResizeSpec::default() };
        app.do_resize(app.resize_targets.clone(), spec, None); app.drain_op_job();
        let copy = root.join("big_resized.png");
        assert!(copy.exists(), "renamed copy made: {}", app.resize_done_msg);
        let img = thumbnails::open_image(&copy).expect("copy decodes");
        assert_eq!((img.width(), img.height()), (20, 10));
        assert!(!root.join("small_resized.png").exists(), "reduce-only leaves the small photo alone");

        // Chosen output format (Options): a resized JPEG copy in a
        // chosen folder, original kept.
        let out = root.join("out");
        let mut app = ImageApp::new(Some(root.clone()), None, None, None);
        app.resize_options.mode = 2;
        app.resize_options.dest_folder = out.display().to_string();
        app.resize_options.output_format = "JPG".to_string();
        app.resize_options.overwrite = 1;
        app.resize_options.preserve_modified = false;
        spec = ResizeSpec { percentage: 50.0, ..ResizeSpec::default() };
        app.do_resize(vec![root.join("small.png")], spec, None); app.drain_op_job();
        let jpg = out.join("small.jpg");
        assert!(jpg.exists(), "resized JPEG in the chosen folder: {}", app.resize_done_msg);
        let img = thumbnails::open_image(&jpg).expect("resized JPEG decodes");
        assert_eq!((img.width(), img.height()), (4, 2));
        assert!(root.join("small.png").exists(), "copy mode keeps the original");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_tiles_after_a_folder_switch_do_not_crash() {
        // The person's report: double-clicking the "Office Parking"
        // folder tile in the thumbnail grid shut the app down
        // silently. The double-click starts a folder switch that
        // clears/replaces the photo list at once; the tiles after
        // the folder in the same grid row are still drawn in that
        // same frame with their old indices, and drawing one used
        // to index past the end of the new (shorter/empty) list —
        // a panic on the UI thread, which looks like the window
        // simply vanishing. Stale tiles must draw as blanks.
        let root = temp_root("dblclick-folder");
        let sub = root.join("Office Parking");
        fs::create_dir_all(&sub).unwrap();
        for i in 0..3 {
            image::RgbImage::from_pixel(40, 30, image::Rgb([120, 80, 40]))
                .save(root.join(format!("p{}.png", i))).expect("test image");
        }
        image::RgbImage::from_pixel(40, 60, image::Rgb([90, 160, 220]))
            .save(sub.join("ticket.png")).expect("test image");
        let db = env::temp_dir().join(format!(
            "thundercraft-dblclick-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());
        assert_eq!(app.photos.len(), 3, "the parent folder lists its photos");
        let stale_count = app.photos.len();

        // The folder switch the double-click performs.
        app.navigate_to(sub.clone());
        assert_eq!(app.folder, sub);
        assert!(app.photos.len() < stale_count, "the new folder has fewer photos than the old row assumed");

        // The rest of that same frame: draw the old row's tiles
        // (old indices, some now out of range) like the grid loop
        // would after the folder tile that triggered the switch.
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for idx in 0..(stale_count + 2) {
                    let resp = app.photo_tile(ui, idx, 200.0, 150.0);
                    app.handle_tile_click(ui, resp, idx);
                }
            });
        });

        // And the double-click itself is now deferred: requesting
        // the switch must leave the current folder and its tiles
        // untouched, and only applying it (once the grid frame is
        // finished, as `gallery` does) opens the other folder.
        app.request_navigation(root.clone());
        assert_eq!(app.folder, sub, "requesting navigation must not switch mid-frame");
        assert_eq!(app.photos.len(), 1, "the current listing survives until the frame ends");
        app.apply_pending_navigation();
        assert_eq!(app.folder, root);
        assert_eq!(app.photos.len(), 3);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn tree_sync_expands_every_folder_between_pictures_and_the_open_one() {
        // Attachments/picture-57.jpg: Office Parking is open (under
        // Pictures\Camera Roll) but the tree stops at a collapsed
        // Camera Roll, so the open folder is not even a tree row.
        // The sync must expand Libraries -> Pictures -> Camera Roll
        // -> Office Parking -> ... all the way down. Synthetic
        // shell paths: the pure helper never touches the real
        // Pictures folder.
        let base = temp_root("treesyncpure");
        let home = base.join("user");
        let pics = home.join("OneDrive").join("Pictures");
        let desktop = home.join("Desktop");
        let roll = pics.join("Camera Roll");
        let office = roll.join("Office Parking");
        let tickets = office.join("Tickets");
        let library_bases = vec![
            home.join("Documents"), home.join("Music"), pics.clone(), home.join("Videos"),
        ];
        let got = ImageApp::tree_expansions_for(
            &tickets, Some(&home), Some(&desktop), Some(&pics), &library_bases, None,
        );
        for want in [&home, &pics, &roll, &office, &tickets] {
            assert!(got.contains(want), "tree must expand {} down to the open folder", want.display());
        }
        assert!(got.contains(&this_pc_path()), "This PC stays expanded");
        assert!(!got.contains(&base), "shell folders do not expand the real chain above home: {:?}", got);

        // Pictures itself open: Libraries and Pictures expand, and
        // Camera Roll (a child) is not forced open.
        let got = ImageApp::tree_expansions_for(
            &pics, Some(&home), Some(&desktop), Some(&pics), &library_bases, None,
        );
        assert!(got.contains(&home) && got.contains(&pics), "opening Pictures expands Libraries -> Pictures: {:?}", got);
        assert!(!got.contains(&roll), "a child of the open folder is not forced open");

        // Desktop subfolder: the Desktop root chain expands.
        let scans = desktop.join("Scans").join("2026");
        let got = ImageApp::tree_expansions_for(
            &scans, Some(&home), Some(&desktop), Some(&pics), &library_bases, None,
        );
        assert!(got.contains(&desktop) && got.contains(&desktop.join("Scans")) && got.contains(&scans),
            "Desktop chain expands: {:?}", got);
        assert!(!got.contains(&pics), "Desktop does not expand the Pictures branch");

        // The grafted sample set: Libraries -> real Pictures -> the
        // stand-in Camera Roll -> the open folder.
        let sample_roll = base.join("craft_photo_sample").join("Pictures").join("Camera Roll");
        let sample_office = sample_roll.join("Office Parking");
        let got = ImageApp::tree_expansions_for(
            &sample_office, Some(&home), Some(&desktop), Some(&pics), &library_bases, Some(&sample_roll),
        );
        for want in [&home, &pics, &sample_roll, &sample_office] {
            assert!(got.contains(want), "sample tree must expand {}: {:?}", want.display(), got);
        }

        // Libraries itself open, and a plain folder elsewhere.
        let got = ImageApp::tree_expansions_for(
            &home, Some(&home), Some(&desktop), Some(&pics), &library_bases, None,
        );
        assert!(got.contains(&home), "home itself expands");
        assert!(!got.contains(&base), "home does not expand the chain above it");
        let other = temp_root("treesyncplain");
        let trip = other.join("Photos").join("2026").join("Trip");
        let got = ImageApp::tree_expansions_for(
            &trip, Some(&home), Some(&desktop), Some(&pics), &library_bases, None,
        );
        assert!(got.contains(&other.join("Photos")) && got.contains(&other.join("Photos").join("2026")) && got.contains(&trip),
            "a plain folder expands its real ancestor chain: {:?}", got);
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn libraries_lists_downloads_once_and_tree_syncs_to_it() {
        // The person's ask: "In the Libraries, can we add a
        // shortcut/link to Downloads if it is not there already".
        // It was not there (only Documents, Music, Pictures, Videos).
        // Downloads must now be one of the Libraries shell folders,
        // listed once by tree_children when the real folder exists,
        // and opening it (or a subfolder) must expand+highlight
        // Libraries -> Downloads like Pictures does.
        let shell = ImageApp::library_shell_dirs();
        let mut sorted = shell.clone();
        sorted.sort(); sorted.dedup();
        assert_eq!(shell.len(), sorted.len(), "no duplicate shell folders: {:?}", shell);
        if let Some(dl) = dirs::download_dir() {
            assert!(shell.contains(&dl), "Downloads is a Libraries shell folder: {:?}", shell);
        }

        // Pure expansion check with synthetic paths (no real
        // Downloads folder is opened or listed as a photo folder).
        let base = temp_root("libdownloads");
        let home = base.join("user");
        let downloads = home.join("Downloads");
        let sub = downloads.join("2026");
        let library_bases = vec![
            home.join("Documents"), downloads.clone(), home.join("Music"),
            home.join("Pictures"), home.join("Videos"),
        ];
        for target in [downloads.clone(), sub.clone()] {
            let got = ImageApp::tree_expansions_for(
                &target, Some(&home), Some(&home.join("Desktop")),
                Some(&home.join("Pictures")), &library_bases, None,
            );
            assert!(got.contains(&home), "opening {} expands Libraries: {:?}", target.display(), got);
            assert!(got.contains(&downloads), "opening {} expands Downloads: {:?}", target.display(), got);
            assert!(got.contains(&target), "the open folder itself expands: {:?}", got);
            assert!(!got.contains(&base), "Libraries shortcuts do not expand the real chain above home: {:?}", got);
        }

        // The real Libraries row list: Downloads appears exactly
        // once (when present), in alphabetical place.
        if let (Some(home_real), Some(dl)) = (dirs::home_dir(), dirs::download_dir()) {
            if dl.exists() && home_real.exists() {
                let root = temp_root("libdownloadsreal");
                fs::create_dir_all(&root).unwrap();
                let db = env::temp_dir().join(format!(
                    "thundercraft-libdl-{}-{}.db",
                    std::process::id(),
                    std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
                ));
                let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());
                let kids = app.tree_children(&home_real, true);
                let hits: Vec<&PathBuf> = kids.iter().filter(|p| *p == &dl).collect();
                assert_eq!(hits.len(), 1, "Downloads listed exactly once under Libraries: {:?}", kids);
                let names: Vec<String> = kids.iter()
                    .map(|p| p.file_name().unwrap_or_default().to_string_lossy().to_string())
                    .collect();
                let at = names.iter().position(|n| n == "Downloads").unwrap();
                if let Some(di) = names.iter().position(|n| n == "Documents") {
                    assert!(di < at, "Downloads after Documents: {:?}", names);
                }
                if let Some(mi) = names.iter().position(|n| n == "Music") {
                    assert!(at < mi, "Downloads before Music: {:?}", names);
                }
                // Covered by the Libraries roots, so the tree row
                // (not some drive fallback) is where it highlights.
                assert!(app.shell_covered(&dl), "Downloads is shell-covered");
                assert!(app.shell_covered(&dl.join("subfolder")), "a Downloads subfolder is shell-covered");
                let _ = fs::remove_dir_all(&root);
                let _ = fs::remove_file(&db);
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tree_syncs_after_every_way_of_opening_a_folder() {
        // The person's list: double-clicking a folder thumbnail,
        // tree drilldown, folder breadcrumbs, and typing a path
        // must all leave the tree expanded to (and highlighting)
        // the open folder. Each opening below is driven the way
        // that control drives it, then the real left pane is drawn
        // headless (its once-per-folder-change sync is the
        // trigger) and the expanded chain is checked.
        let root = temp_root("treesyncnav");
        let pics = root.join("Pictures");
        let roll = pics.join("Camera Roll");
        let office = roll.join("Office Parking");
        fs::create_dir_all(&office).unwrap();
        image::RgbImage::from_pixel(40, 30, image::Rgb([120, 80, 40]))
            .save(roll.join("roll.png")).expect("test image");
        image::RgbImage::from_pixel(40, 60, image::Rgb([90, 160, 220]))
            .save(office.join("ticket.png")).expect("test image");
        let db = env::temp_dir().join(format!(
            "thundercraft-treesync-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let mut app = ImageApp::new_with_cache_path(Some(root.clone()), None, None, None, db.clone());

        fn draw_tree(app: &mut ImageApp) {
            let ctx = egui::Context::default();
            let _ = ctx.run(egui::RawInput::default(), |ctx| app.left_pane(ctx));
        }
        fn assert_expanded_to(app: &ImageApp, target: &Path) {
            assert_eq!(app.folder, target, "the folder actually open");
            assert_eq!(app.tree_synced_for.as_ref(), Some(&target.to_path_buf()),
                "the tree sync ran for the open folder");
            let mut cur = Some(target.to_path_buf());
            while let Some(p) = cur {
                assert!(app.tree_expanded.contains(&p),
                    "tree must expand {} on the way to {}", p.display(), target.display());
                cur = p.parent().map(|x| x.to_path_buf());
            }
            assert!(app.tree_expanded.contains(&this_pc_path()), "This PC stays expanded");
        }

        // 1) Double-clicking the folder thumbnail in the grid: the
        // click defers (request_navigation), gallery() applies it
        // after the frame.
        app.navigate_to(roll.clone());
        draw_tree(&mut app);
        assert_expanded_to(&app, &roll);
        app.request_navigation(office.clone());
        assert_eq!(app.folder, roll, "still mid-frame: no switch yet");
        app.apply_pending_navigation();
        draw_tree(&mut app);
        assert_expanded_to(&app, &office);

        // Collapsing a node by hand afterwards sticks: the sync
        // runs once per folder change, not every frame.
        app.tree_expanded.remove(&roll);
        draw_tree(&mut app);
        assert!(!app.tree_expanded.contains(&roll), "a manual collapse must stick");

        // 2) Breadcrumbs: a chip click and a ›-dropdown pick both
        // call navigate_to on the segment/child path.
        app.navigate_to(roll.clone());
        draw_tree(&mut app);
        assert_expanded_to(&app, &roll);
        app.navigate_to(office.clone());
        draw_tree(&mut app);
        assert_expanded_to(&app, &office);

        // 3) Typing the path in the editable breadcrumb box.
        app.navigate_to(root.clone());
        draw_tree(&mut app);
        app.path_edit_text = office.display().to_string();
        app.path_editing = true;
        app.commit_path_edit(true);
        draw_tree(&mut app);
        assert_expanded_to(&app, &office);

        // 4) Tree drilldown: clicking the folder's tree label.
        app.navigate_to(root.clone());
        draw_tree(&mut app);
        app.navigate_to(office.clone());
        draw_tree(&mut app);
        assert_expanded_to(&app, &office);

        // Back/forward are folder changes too, and must sync.
        app.go_back();
        draw_tree(&mut app);
        assert_expanded_to(&app, &root);
        app.go_forward();
        draw_tree(&mut app);
        assert_expanded_to(&app, &office);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn conflict_wrench_reads_as_open_spanner_not_magnifier() {
        // The person's minor item: the 4th icon in the zoom column
        // (zoom out / zoom in / fit / wrench) looked like a broken
        // magnifying glass. The redrawn icon must have a wide-open
        // jaw facing NW (no jaw material NW of the head centre at
        // ring radius), jaw material on the far side of the ring,
        // and a solid handle reaching SE of the button centre.
        let rect = egui::Rect::from_min_size(egui::pos2(100.0, 100.0), Vec2::new(34.0, 34.0));
        let (jaw, shaft) = ImageApp::wrench_icon_pieces(rect);
        let in_any = |p: Pos2, polys: &Vec<Vec<Pos2>>| {
            polys.iter().any(|poly| {
                let mut inside = false;
                let mut j = poly.len() - 1;
                for i in 0..poly.len() {
                    let (a, b) = (poly[i], poly[j]);
                    if (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x {
                        inside = !inside;
                    }
                    j = i;
                }
                inside
            })
        };
        let c = rect.center();
        let u = Vec2::new(1.0, 1.0).normalized();
        let head = c - u * 5.5;
        // Straight up from the head, at jaw radius, lies in the
        // open mouth (the mouth faces up, off the handle axis) —
        // no material there; the small centre hole is empty too.
        let up = Vec2::new((-100.0_f32).to_radians().cos(), (-100.0_f32).to_radians().sin());
        let mouth = head + up * 5.0;
        assert!(!in_any(mouth, &jaw), "jaw mouth above the head must be open, got material at {mouth:?}");
        assert!(!in_any(head, &jaw), "the jaw centre hole must be empty");
        assert!(!in_any(head + up * 2.0, &jaw), "the hole above centre must be empty");
        // East and south of the head are solid too.
        assert!(in_any(head + Vec2::new(5.0, 0.0), &jaw), "east side of the jaw head must be solid");
        assert!(in_any(head + Vec2::new(0.0, 5.0), &jaw), "south side of the jaw head must be solid");
        // The handle reaches well SE of the centre, on the axis.
        let tail_mid = c + Vec2::new(1.0, 1.0).normalized() * 9.0;
        assert!(in_any(tail_mid, &vec![shaft.clone()]), "handle must reach {tail_mid:?}");
        // Everything stays inside the button.
        for p in jaw.iter().flatten().chain(shaft.iter()) {
            assert!(rect.contains(*p), "wrench point {p:?} escapes its button {rect:?}");
        }
    }
}
