use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
};

/// Longest side of a first ("quick") thumbnail, in pixels. This pass is
/// deliberately small and fast: it only has to get *a* recognisable
/// preview into every visible tile as soon as possible. The refined pass
/// (Lanczos, made at display size — see below) replaces it afterwards.
pub(crate) const QUICK_MAX: u32 = 192;
/// Refined/folder thumbnails are made at the size they will actually be
/// shown at (physical pixels), *not* at a fixed large size. This matters
/// because egui/glow 0.27 has no mipmaps: when a 640 px texture is drawn
/// ~140 px tall, `LINEAR` minification samples only the 2x2 texels around
/// each output pixel — it *skips* most texels instead of averaging them.
/// For smooth photos that is barely noticeable, but for tall pages of
/// thin text (the circled screenshots in New Folder) strokes land on the
/// sample grid or miss it, so the refined thumbnail came out dotted and
/// sparser than the quick one it replaced. Making the final thumbnail at
/// (about) display size and letting the CPU resize filter average the
/// pixels (Triangle/Lanczos, never pixel-skipping) fixes that: the GPU
/// then only has to shrink it by ~1.15x at most.
const DISPLAY_BOX_MARGIN: f32 = 1.15;
/// Thumbnail display boxes are rounded up to this step (physical px) so
/// dragging the window or the thumbnail-size slider does not remake every
/// thumbnail for a 1 px change.
const DISPLAY_BOX_STEP: u32 = 16;
const DISPLAY_BOX_MIN: u32 = 48;
const DISPLAY_BOX_MAX: u32 = 768;

/// Turn a display box measured in points into a physical-pixel thumbnail
/// box: points x pixels-per-point x a small headroom margin, rounded up
/// to `DISPLAY_BOX_STEP`, clamped to a sane range. A zero/invalid box
/// falls back to a generous square so callers without a measured box
/// (tests) still get a normal thumbnail.
fn physical_box(pts: (f32, f32), pixels_per_point: f32) -> (u32, u32) {
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 { pixels_per_point } else { 1.0 };
    let conv = |v: f32| -> u32 {
        if !(v.is_finite() && v > 0.0) { return 640; }
        let px = v * ppp * DISPLAY_BOX_MARGIN;
        let rounded = ((px.ceil() as u32) + DISPLAY_BOX_STEP - 1) / DISPLAY_BOX_STEP * DISPLAY_BOX_STEP;
        rounded.clamp(DISPLAY_BOX_MIN, DISPLAY_BOX_MAX)
    };
    (conv(pts.0), conv(pts.1))
}

/// The size a source picture becomes when fitted inside a display box:
/// the largest size with the picture's own aspect ratio that fits the
/// box, never larger than the source (no upscaling — an upscale adds no
/// detail, it only gives the GPU more texels to skip when shrinking).
pub(crate) fn fitted_size(src_w: u32, src_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || box_w == 0 || box_h == 0 { return (1, 1); }
    let scale = (box_w as f32 / src_w as f32)
        .min(box_h as f32 / src_h as f32)
        .min(1.0);
    let w = (src_w as f32 * scale).round().max(1.0) as u32;
    let h = (src_h as f32 * scale).round().max(1.0) as u32;
    (w.min(src_w), h.min(src_h))
}
/// Embedded camera previews smaller than this are not worth even showing
/// as a quick preview: they are typically ~160 px on the long side (fine
/// for the 192 px quick pass), but a ~32 px preview upscaled to tile size
/// is a pixelated smear. Below this, the quick pass decodes the real
/// photo instead, and the refined pass always decodes the real photo.
const EMBEDDED_MIN_LONG_SIDE: u32 = 128;
const WORKERS: usize = 3;

/// Extract a JPEG's embedded EXIF thumbnail (IFD1 tags 0x0201/0x0202), if present.
/// Many cameras/phones store a small preview in the APP1 segment, so the first
/// (quick) thumbnail can be shown without decoding the full-resolution image.
/// Returns None for non-JPEG files or photos without an embedded preview; the
/// caller then falls back to a normal decode. Only the first 256 KiB are read:
/// an APP1 segment is at most ~64 KiB, so the thumbnail always lives inside it.
pub(crate) fn embedded_jpeg_thumbnail(path: &Path) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; 262144];
    let n = std::fs::File::open(path).ok()?.read(&mut buf).ok()?;
    buf.truncate(n);
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 { return None; }
    let mut i = 2usize;
    while i + 4 <= buf.len() {
        if buf[i] != 0xFF { break; }
        let marker = buf[i + 1];
        if marker == 0xDA || marker == 0xD9 { break; }
        let seglen = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
        if seglen < 2 || i + 2 + seglen > buf.len() { break; }
        if marker == 0xE1 && seglen >= 8 && &buf[i + 4..i + 10] == b"Exif\0\0" {
            return exif_thumbnail(&buf[i + 10..i + 2 + seglen]);
        }
        i += 2 + seglen;
    }
    None
}

/// Read EXIF orientation (tag 0x0112, 1-8) from a JPEG's IFD0, if present.
/// Phone photos are often stored landscape with orientation 6/8, so without
/// this they would be shown sideways (and with the wrong width/height ratio).
pub(crate) fn exif_orientation(path: &Path) -> Option<u16> {
    let mut buf = vec![0u8; 262144];
    let n = std::fs::File::open(path).ok()?.read(&mut buf).ok()?;
    buf.truncate(n);
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 { return None; }
    let mut i = 2usize;
    while i + 4 <= buf.len() {
        if buf[i] != 0xFF { break; }
        let marker = buf[i + 1];
        if marker == 0xDA || marker == 0xD9 { break; }
        let seglen = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
        if seglen < 2 || i + 2 + seglen > buf.len() { break; }
        if marker == 0xE1 && seglen >= 8 && &buf[i + 4..i + 10] == b"Exif\0\0" {
            return tiff_orientation(&buf[i + 10..i + 2 + seglen]);
        }
        i += 2 + seglen;
    }
    None
}

fn tiff_orientation(t: &[u8]) -> Option<u16> {
    if t.len() < 8 { return None; }
    let le = match &t[0..2] { b"II" => true, b"MM" => false, _ => return None };
    let u16v = |o: usize| -> Option<u16> {
        let b = t.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32v = |o: usize| -> Option<u32> {
        let b = t.get(o..o + 4)?;
        Some(if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
    };
    if u16v(2)? != 42 { return None; }
    let ifd0 = u32v(4)? as usize;
    let count = u16v(ifd0)? as usize;
    for k in 0..count {
        let e = ifd0 + 2 + k * 12;
        if u16v(e)? != 0x0112 { continue; }
        // SHORT, count 1: value lives in the first two bytes of the value field.
        let v = u16v(e + 8)?;
        return if (1..=8).contains(&v) { Some(v) } else { None };
    }
    None
}

/// Rotate/flip a decoded image so it displays the way the camera intended,
/// per EXIF orientation 1-8. Orientations 5-8 swap width and height.
pub(crate) fn apply_exif_orientation(img: image::DynamicImage, orientation: u16) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate90().flipv(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Upper-case picture type read from the file's first bytes ("PNG"
/// for a PNG saved as `.jpg`), for the tile's type badge. Only a few
/// bytes are read. None when the content has no known starting bytes
/// (e.g. TGA), and the caller then falls back to the file extension.
pub(crate) fn sniff_format_code(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut head = [0u8; 16];
    let mut f = std::fs::File::open(path).ok()?;
    let n = f.read(&mut head).ok()?;
    let h = &head[..n];
    if h.starts_with(b"%PDF-") { return Some("PDF"); }
    if h.len() >= 8 && &h[..8] == b"\x89PNG\r\n\x1a\n" { return Some("PNG"); }
    if h.len() >= 3 && h[0] == 0xFF && h[1] == 0xD8 && h[2] == 0xFF { return Some("JPG"); }
    if h.len() >= 6 && (&h[..6] == b"GIF87a" || &h[..6] == b"GIF89a") { return Some("GIF"); }
    if h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"WEBP" { return Some("WEBP"); }
    if h.len() >= 2 && &h[..2] == b"BM" { return Some("BMP"); }
    if h.len() >= 4 && (&h[..4] == b"II*\0" || &h[..4] == b"MM\0*") { return Some("TIFF"); }
    if h.len() >= 2 && h[0] == 0 && h[1] == 0 { return Some("WBMP"); }
    // PCX has no fixed magic: 0x0A maker byte, version 0/2/3/4/5, RLE 1.
    if h.len() >= 4 && h[0] == 0x0A && matches!(h[1], 0 | 2 | 3 | 4 | 5) && h[2] == 1 { return Some("PCX"); }
    None
}

/// Decode a picture from its bytes, choosing the decoder from the
/// content (not the file name): a PNG saved as `.jpg` or a WebP named
/// `.png` still opens. PCX and WBMP are found by their own starting
/// bytes too.
fn decode_image_bytes(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    // Content sniffing first: the first bytes name the format.
    if let Ok(img) = image::load_from_memory(bytes) { return Ok(img); }
    // Formats the guessing does not cover (or with weak starting
    // bytes): try each decoder the `image` crate was built with.
    for fmt in [
        image::ImageFormat::Png,
        image::ImageFormat::Jpeg,
        image::ImageFormat::Gif,
        image::ImageFormat::WebP,
        image::ImageFormat::Bmp,
        image::ImageFormat::Tiff,
        image::ImageFormat::Tga,
    ] {
        if let Ok(img) = image::load_from_memory_with_format(bytes, fmt) { return Ok(img); }
    }
    if bytes.first().copied() == Some(0x0A) {
        if let Some(img) = decode_pcx(bytes) { return Ok(img); }
    }
    if bytes.len() >= 2 && bytes[0] == 0 && bytes[1] == 0 {
        if let Some(img) = decode_wbmp(bytes) { return Ok(img); }
    }
    Err("not a readable picture".to_string())
}

/// Open any picture the app can show: everything the `image` crate
/// decodes (JPG/PNG/BMP/GIF/TGA/TIFF/WEBP), plus PCX and WBMP, which it
/// does not — small hand-written codecs below, so those two formats
/// from the Convert File Format list (attachments picture-44) are
/// viewable as well as convertible. When the file extension is wrong
/// (a PNG saved as `.jpg`, a WebP named `.png`, …) the file is read
/// once and the decoder is picked from its first bytes instead. Only
/// files the app already lists as pictures reach here, so unrelated
/// files are never read.
pub(crate) fn open_image(path: &Path) -> Result<image::DynamicImage, String> {
    // Fast path: open by file extension.
    if let Ok(img) = image::open(path) { return Ok(img); }
    // Extension wrong or unsupported: sniff the content.
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    decode_image_bytes(&bytes).map_err(|_| format!("Could not open {}", path.display()))
}

/// A picture's pixel size from its file header, with the format
/// guessed from the content (not the extension), so a misnamed file
/// still reports its size. Falls back to a full decode for formats
/// whose header reader is missing (PCX/WBMP).
pub(crate) fn image_dimensions(path: &Path) -> Option<(u32, u32)> {
    if crate::pdf::is_pdf(path) { return crate::pdf::dimensions(path); }
    if let Ok(r) = image::ImageReader::open(path) {
        if let Ok(r) = r.with_guessed_format() {
            if let Ok(d) = r.into_dimensions() {
                if d.0 > 0 && d.1 > 0 { return Some(d); }
            }
        }
    }
    open_image(path).ok().map(|img| (img.width(), img.height()))
}

/// Open a picture as it is DISPLAYED (its EXIF orientation baked into
/// the pixels) — the exact same view the thumbnails and the big View
/// show. Every pixel operation that writes a new file (rotate, flip,
/// resize, convert) must start from this, never from the raw stored
/// pixels: a phone photo stored landscape with orientation 6 shows
/// portrait, so "Rotate Right" from that view must turn the portrait
/// photo, not the landscape storage. Operating on the raw pixels (the
/// old behaviour) made Rotate Right on such a photo reproduce the
/// picture it already showed, and Rotate Left turn it through 180° —
/// the person's sample (their pictures 58–60: the same label stored
/// sideways, shown upright, then rotated the "wrong" way). Baking the
/// orientation in also means the saved file needs no orientation tag:
/// its pixels already stand upright.
pub(crate) fn open_image_displayed(path: &Path) -> Result<image::DynamicImage, String> {
    let img = open_image(path)?;
    Ok(apply_exif_orientation(img, exif_orientation(path).unwrap_or(1)))
}

// ---------- PCX (ZSoft Paintbrush) ----------
fn pcx_rle_line(data: &[u8], pos: &mut usize, out: &mut [u8]) {
    let mut filled = 0usize;
    while filled < out.len() {
        let Some(&b) = data.get(*pos) else { break };
        *pos += 1;
        if b >= 0xC0 {
            let count = (b & 0x3F) as usize;
            let val = data.get(*pos).copied().unwrap_or(0);
            *pos += 1;
            for _ in 0..count {
                if filled >= out.len() { break; }
                out[filled] = val;
                filled += 1;
            }
        } else {
            out[filled] = b;
            filled += 1;
        }
    }
}
pub(crate) fn decode_pcx(data: &[u8]) -> Option<image::DynamicImage> {
    if data.len() < 128 || data[0] != 0x0A { return None; }
    let bpp = data[3] as usize;
    let u16le = |o: usize| u16::from_le_bytes([data[o], data[o + 1]]) as usize;
    let width = u16le(8).saturating_sub(u16le(4)) + 1;
    let height = u16le(10).saturating_sub(u16le(6)) + 1;
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 { return None; }
    let planes = data[66] as usize;
    let bytes_per_line = u16le(68);
    if planes == 0 || bytes_per_line == 0 { return None; }
    // 256-colour palette appended after the image data (marker 0x0C).
    let palette256: Option<Vec<[u8; 3]>> = if data.len() >= 769 && data[data.len() - 769] == 0x0C {
        let mut pal = Vec::with_capacity(256);
        for i in 0..256 {
            let o = data.len() - 768 + i * 3;
            pal.push([data[o], data[o + 1], data[o + 2]]);
        }
        Some(pal)
    } else { None };
    let rle = data[2] == 1;
    let mut pos = 128usize;
    // Decode every scanline plane by plane, as PCX stores them.
    let mut lines: Vec<Vec<u8>> = Vec::with_capacity(height * planes);
    for _ in 0..(height * planes) {
        let mut line = vec![0u8; bytes_per_line];
        if rle {
            pcx_rle_line(data, &mut pos, &mut line);
        } else {
            let end = (pos + bytes_per_line).min(data.len());
            line[..(end - pos.min(end))].copy_from_slice(&data[pos.min(end)..end]);
            pos += bytes_per_line;
        }
        lines.push(line);
    }
    let line_at = |y: usize, plane: usize| &lines[y * planes + plane];
    let mut img = image::RgbImage::new(width as u32, height as u32);
    for y in 0..height {
        for x in 0..width {
            let px = if planes == 3 && bpp == 8 {
                [line_at(y, 0).get(x).copied().unwrap_or(0),
                 line_at(y, 1).get(x).copied().unwrap_or(0),
                 line_at(y, 2).get(x).copied().unwrap_or(0)]
            } else if planes == 1 && bpp == 8 {
                let idx = line_at(y, 0).get(x).copied().unwrap_or(0);
                match &palette256 {
                    Some(pal) => pal[idx as usize],
                    None => [idx, idx, idx],
                }
            } else if bpp == 1 {
                let mut idx = 0usize;
                for p in 0..planes {
                    let byte = line_at(y, p).get(x / 8).copied().unwrap_or(0);
                    if byte & (0x80 >> (x % 8)) != 0 { idx |= 1 << p; }
                }
                let o = (idx.min(15)) * 3;
                [data.get(16 + o).copied().unwrap_or(0),
                 data.get(17 + o).copied().unwrap_or(0),
                 data.get(18 + o).copied().unwrap_or(0)]
            } else if planes == 1 && bpp == 4 {
                let byte = line_at(y, 0).get(x / 2).copied().unwrap_or(0);
                let idx = if x % 2 == 0 { (byte >> 4) as usize } else { (byte & 0x0F) as usize };
                let o = idx.min(15) * 3;
                [data.get(16 + o).copied().unwrap_or(0),
                 data.get(17 + o).copied().unwrap_or(0),
                 data.get(18 + o).copied().unwrap_or(0)]
            } else {
                let g = line_at(y, 0).get(x).copied().unwrap_or(0);
                [g, g, g]
            };
            img.put_pixel(x as u32, y as u32, image::Rgb(px));
        }
    }
    Some(image::DynamicImage::ImageRgb8(img))
}
fn pcx_rle_encode(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut i = 0usize;
    while i < bytes.len() {
        let val = bytes[i];
        let mut run = 1usize;
        while i + run < bytes.len() && bytes[i + run] == val && run < 63 { run += 1; }
        if run > 1 || val >= 0xC0 {
            out.push(0xC0 | run as u8);
            out.push(val);
        } else {
            out.push(val);
        }
        i += run;
    }
}
pub(crate) fn encode_pcx(img: &image::DynamicImage) -> Option<Vec<u8>> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w == 0 || h == 0 || w > 65535 || h > 65535 { return None; }
    let rgb = img.to_rgb8();
    let bytes_per_line = if w % 2 == 0 { w } else { w + 1 };
    let mut out = vec![0u8; 128];
    out[0] = 0x0A; out[1] = 5; out[2] = 1; out[3] = 8; // PCX, RLE, 8 bits per plane
    let put16 = |out: &mut [u8], o: usize, v: usize| { out[o] = v as u8; out[o + 1] = (v >> 8) as u8; };
    put16(&mut out, 4, 0); put16(&mut out, 6, 0);
    put16(&mut out, 8, w - 1); put16(&mut out, 10, h - 1);
    put16(&mut out, 12, 96); put16(&mut out, 14, 96);
    out[66] = 3; // three colour planes: R, G, B
    put16(&mut out, 68, bytes_per_line);
    put16(&mut out, 70, 1); // colour palette information
    for y in 0..h {
        for plane in 0..3 {
            let mut line = vec![0u8; bytes_per_line];
            for x in 0..w { line[x] = rgb.get_pixel(x as u32, y as u32).0[plane]; }
            pcx_rle_encode(&mut out, &line);
        }
    }
    Some(out)
}

// ---------- WBMP (Wireless Bitmap: 1-bit, black on white) ----------
fn wbmp_mb_int(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let mut value: u32 = 0;
    loop {
        let b = *bytes.get(*pos)?; *pos += 1;
        value = (value << 7) | (b & 0x7F) as u32;
        if b & 0x80 == 0 { return Some(value); }
        if *pos > bytes.len() { return None; }
    }
}
fn wbmp_put_mb_int(out: &mut Vec<u8>, mut value: u32) {
    let mut tmp = vec![(value & 0x7F) as u8];
    value >>= 7;
    while value > 0 {
        tmp.push(((value & 0x7F) as u8) | 0x80);
        value >>= 7;
    }
    tmp.reverse();
    out.extend_from_slice(&tmp);
}
pub(crate) fn decode_wbmp(data: &[u8]) -> Option<image::DynamicImage> {
    if data.len() < 4 || data[0] != 0x00 || data[1] != 0x00 { return None; }
    let mut pos = 2usize;
    let width = wbmp_mb_int(data, &mut pos)? as usize;
    let height = wbmp_mb_int(data, &mut pos)? as usize;
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 { return None; }
    let row_bytes = (width + 7) / 8;
    let mut img = image::GrayImage::new(width as u32, height as u32);
    for y in 0..height {
        for x in 0..width {
            let byte = data.get(pos + y * row_bytes + x / 8).copied().unwrap_or(0);
            // WBMP bit 0 is white, bit 1 is black.
            let black = byte & (0x80 >> (x % 8)) != 0;
            img.put_pixel(x as u32, y as u32, image::Luma([if black { 0 } else { 255 }]));
        }
    }
    Some(image::DynamicImage::ImageLuma8(img))
}
pub(crate) fn encode_wbmp(img: &image::DynamicImage) -> Option<Vec<u8>> {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 { return None; }
    let gray = img.to_luma8();
    let mut out = vec![0u8, 0u8];
    wbmp_put_mb_int(&mut out, w);
    wbmp_put_mb_int(&mut out, h);
    let row_bytes = ((w as usize) + 7) / 8;
    for y in 0..h {
        for i in 0..row_bytes {
            let mut byte = 0u8;
            for bit in 0..8 {
                let x = i * 8 + bit;
                if (x as u32) < w && gray.get_pixel(x as u32, y).0[0] < 128 {
                    byte |= 0x80 >> bit;
                }
            }
            out.push(byte);
        }
    }
    Some(out)
}

fn exif_thumbnail(t: &[u8]) -> Option<Vec<u8>> {
    if t.len() < 8 { return None; }
    let le = match &t[0..2] { b"II" => true, b"MM" => false, _ => return None };
    let u16v = |o: usize| -> Option<u16> {
        let b = t.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32v = |o: usize| -> Option<u32> {
        let b = t.get(o..o + 4)?;
        Some(if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
    };
    if u16v(2)? != 42 { return None; }
    let type_size = |ty: u16| -> usize { match ty { 1 | 2 | 6 | 7 => 1, 3 | 8 => 2, 4 | 9 | 11 => 4, 5 | 10 | 12 => 8, _ => 1 } };
    let tag_u32 = |off: usize, want: u16| -> Option<u32> {
        let count = u16v(off)? as usize;
        for k in 0..count {
            let e = off + 2 + k * 12;
            if u16v(e)? != want { continue; }
            let ty = u16v(e + 2)?;
            let cnt = u32v(e + 4)? as usize;
            if type_size(ty) * cnt <= 4 { return u32v(e + 8); }
            return u32v(u32v(e + 8)? as usize);
        }
        None
    };
    // IFD1 (which holds the thumbnail pointers) is the "next IFD" after IFD0.
    let ifd0 = u32v(4)? as usize;
    let ifd0_count = u16v(ifd0)? as usize;
    let ifd1 = u32v(ifd0 + 2 + ifd0_count * 12)? as usize;
    if ifd1 == 0 { return None; }
    let start = tag_u32(ifd1, 0x0201)? as usize;
    let len = tag_u32(ifd1, 0x0202)? as usize;
    let bytes = t.get(start..start.checked_add(len)?)?;
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 { return None; }
    Some(bytes.to_vec())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quality { Quick, Refined, Small }

/// Decode one picture and shrink it (averaging, via the `image` crate's
/// resampling filters — never pixel-skipping) to fit inside the given
/// physical-pixel box, upright per its EXIF orientation. Quick/small
/// passes may start from the photo's own embedded preview when that
/// preview is big enough to show; refined always decodes the real photo.
/// A cache lookup shared with the app: returns the cached thumbnail
/// JPEG for a photo when one is stored and still fresh (the app
/// checks stamps + exclusions). Workers try it before decoding the
/// full photo, which is what makes a cached folder open fast.
pub(crate) type CacheLookup = Arc<dyn Fn(&Path) -> Option<Vec<u8>> + Send + Sync>;
/// Called on the UI thread with a finished refined thumbnail's JPEG
/// bytes, so the app can store it in the cache database.
pub(crate) type CacheStore = Arc<dyn Fn(PathBuf, Vec<u8>) + Send + Sync>;

/// True when a cached thumbnail is at least the size this photo
/// would be rendered at for the given display box — i.e. serving
/// it needs no upscaling. Cached thumbnails are stored at exactly
/// the size they were rendered at in the thumbnail view, so when
/// the view has since grown (bigger window / larger thumbnails)
/// a too-small cached thumb must not be stretched: the caller
/// falls through and re-renders from the original photo at the
/// new display size (and that fresh render replaces the stored
/// thumb). A genuinely small photo (its whole size fits the box)
/// always passes: its rendered size *is* its own size.
fn cache_covers_display(orig_w: u32, orig_h: u32, cached_w: u32, cached_h: u32, box_w: u32, box_h: u32) -> bool {
    if orig_w == 0 || orig_h == 0 || cached_w == 0 || cached_h == 0 {
        return false;
    }
    let (tw, th) = fitted_size(orig_w, orig_h, box_w, box_h);
    cached_w >= tw.saturating_sub(1) && cached_h >= th.saturating_sub(1)
}

fn render_thumbnail(
    path: &Path,
    quality: Quality,
    box_w: u32,
    box_h: u32,
    cache_lookup: Option<&CacheLookup>,
) -> Result<ColorImage, String> {
    // Cache first: a stored thumbnail is already upright (it was
    // rendered orientation-applied), so it is only resized here —
    // never orientation-applied a second time. But only when it
    // covers the size being rendered now (see
    // `cache_covers_display`): a thumb stored for a smaller tile
    // would otherwise be upscaled blurry instead of re-rendered
    // from the original at the current thumbnail-view size.
    if let Some(lookup) = cache_lookup {
        if let Some(bytes) = lookup(path) {
            if let Ok(img) = image::load_from_memory(&bytes) {
                let covers = match image_dimensions(path) {
                    Some((ow, oh)) => {
                        // Compare upright-to-upright: orientations
                        // 5-8 display the photo swapped.
                        let (uw, uh) = if (5..=8).contains(&exif_orientation(path).unwrap_or(1)) { (oh, ow) } else { (ow, oh) };
                        cache_covers_display(uw, uh, img.width(), img.height(), box_w, box_h)
                    }
                    // Header unreadable: trust the cache as before.
                    None => true,
                };
                if covers {
                    let filter = match quality {
                        Quality::Quick => image::imageops::FilterType::Triangle,
                        Quality::Refined | Quality::Small => image::imageops::FilterType::Lanczos3,
                    };
                    let (tw, th) = fitted_size(img.width(), img.height(), box_w, box_h);
                    let thumbnail = img.resize(tw, th, filter).to_rgba8();
                    let size = [thumbnail.width() as usize, thumbnail.height() as usize];
                    return Ok(ColorImage::from_rgba_unmultiplied(size, thumbnail.as_raw()));
                }
            }
        }
    }
    let embedded = if quality != Quality::Refined {
        embedded_jpeg_thumbnail(path)
            .and_then(|bytes| image::load_from_memory(&bytes).ok())
            .filter(|img| img.width().max(img.height()) >= EMBEDDED_MIN_LONG_SIDE)
    } else { None };
    let opened = match embedded {
        Some(img) => Ok(img),
        None if crate::pdf::is_pdf(path) => crate::pdf::thumbnail(path, box_w, box_h),
        None => open_image(path),
    };
    let image = opened?;
    let image = apply_exif_orientation(image, exif_orientation(path).unwrap_or(1));
    let filter = match quality {
        Quality::Quick => image::imageops::FilterType::Triangle,
        Quality::Refined | Quality::Small => image::imageops::FilterType::Lanczos3,
    };
    let (tw, th) = fitted_size(image.width(), image.height(), box_w, box_h);
    let thumbnail = image.resize(tw, th, filter).to_rgba8();
    let size = [thumbnail.width() as usize, thumbnail.height() as usize];
    Ok(ColorImage::from_rgba_unmultiplied(size, thumbnail.as_raw()))
}

struct Job {
    path: PathBuf,
    generation: u64,
    /// Display-box epoch this job was scheduled for; results from an
    /// older epoch (made for a different tile/window size) are discarded.
    epoch: u64,
    quality: Quality,
    box_w: u32,
    box_h: u32,
    context: Context,
    cache_lookup: Option<CacheLookup>,
}

struct Completed {
    path: PathBuf,
    generation: u64,
    epoch: u64,
    quality: Quality,
    image: Result<ColorImage, String>,
    /// JPEG bytes of a refined thumbnail, for the cache database.
    cache_jpeg: Option<Vec<u8>>,
}

/// Encode a finished thumbnail as a JPEG for the cache (quality 82:
/// tile-sized pictures stay small, a few tens of KB each).
fn encode_cache_jpeg(img: &ColorImage) -> Option<Vec<u8>> {
    use std::io::Cursor;
    let (w, h) = (img.size[0] as u32, img.size[1] as u32);
    if w == 0 || h == 0 {
        return None;
    }
    let mut rgb = image::RgbImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let p = img[(x as usize, y as usize)];
            rgb.put_pixel(x, y, image::Rgb([p.r(), p.g(), p.b()]));
        }
    }
    let dyn_img = image::DynamicImage::ImageRgb8(rgb);
    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(Cursor::new(&mut buf), 82)
        .encode_image(&dyn_img)
        .ok()?;
    Some(buf)
}

pub struct Thumbnails {
    jobs: Sender<Job>,
    results: Receiver<Completed>,
    generation: u64,
    in_flight: usize,
    quick_done: HashSet<PathBuf>,
    refined_done: HashSet<PathBuf>,
    small_done: HashSet<PathBuf>,
    quick_pending: HashSet<PathBuf>,
    refined_pending: HashSet<PathBuf>,
    small_pending: HashSet<PathBuf>,
    errors: HashMap<PathBuf, String>,
    textures: HashMap<PathBuf, TextureHandle>,
    /// Physical-pixel display boxes refined/small thumbnails are made
    /// to fit, and the epoch identifying them. When the window or the
    /// thumbnail-size slider changes the box, the epoch bumps and
    /// refined/small thumbnails are remade at the new size (the quick
    /// preview stays on screen meanwhile).
    display_epoch: u64,
    tile_box: Option<(u32, u32)>,
    folder_box: Option<(u32, u32)>,
    cache_lookup: Option<CacheLookup>,
    cache_store: Option<CacheStore>,
}

/// Pick the next thumbnail job, in strict two-pass order (the person's
/// requested loading behaviour):
///
/// Pass 1 — quick previews: *every currently visible* picture gets its
/// fast, low-resolution preview first. No visible picture is refined
/// while any other visible picture still lacks its quick preview.
/// ("Previously" this interleaved per picture — quick then refined for
/// one tile before the next tile's quick — and before that, every quick
/// in the whole folder ran before any refinement, starving the tiles
/// actually on screen. Neither is the requested order.)
///
/// Folder previews (`folder_visible` / `folder_all`) are a third,
/// separate track: the 4 little pictures inside a folder tile. Each is
/// under a quarter of a regular tile, so they get a small final preview
/// (`Quality::Small`, made to fit the folder-slot display box) and *never* a hi-res
/// refined job as a folder preview. Scheduling-wise they sit in pass 1
/// beside the visible quicks (they are what is on screen), and folder
/// previews for off-screen folders fill idle slots beside the
/// background quicks. A file that is also a regular visible/background
/// picture is handled by the regular track instead (no Small job), so
/// it still earns its refined thumb at regular tile size.
///
/// Pass 2 — hi-res replacement: only once all visible quick previews
/// are done *and* have been shown (the caller passes
/// `visible_quick_shown`, true only when every visible quick — and
/// visible folder small — was already complete at the start of a frame
/// update — i.e. after a frame in which those previews were actually
/// painted) do refined jobs for visible pictures become eligible,
/// replacing the quick texture in place.
///
/// While pass 1 / pass 2 jobs are in flight on the workers, idle slots
/// fill with background quick previews (and background folder smalls)
/// for the rest of the folder, and background refined previews follow
/// the same rule over the whole folder (`all_quick_shown`).
#[allow(clippy::too_many_arguments)]
fn next_job(
    all: &[PathBuf],
    visible: &[PathBuf],
    folder_all: &[PathBuf],
    folder_visible: &[PathBuf],
    quick: &HashSet<PathBuf>,
    refined: &HashSet<PathBuf>,
    small: &HashSet<PathBuf>,
    quick_pending: &HashSet<PathBuf>,
    refined_pending: &HashSet<PathBuf>,
    small_pending: &HashSet<PathBuf>,
    visible_quick_shown: bool,
    all_quick_shown: bool,
) -> Option<(PathBuf, Quality)> {
    // Pass 1: a quick preview for every visible picture, first.
    for path in visible {
        if !quick.contains(path) && !quick_pending.contains(path) {
            return Some((path.clone(), Quality::Quick));
        }
    }
    // Pass 1, folder track: a small final preview for every picture
    // shown inside a visible folder tile. Never refined (see above);
    // a path that is also a regular visible picture already got its
    // Quick above and will get its Refined below, so skip it here.
    for path in folder_visible {
        if visible.contains(path) { continue; }
        if !small.contains(path) && !small_pending.contains(path) {
            return Some((path.clone(), Quality::Small));
        }
    }
    // Pass 2 (visible): hi-res replacements, gated on *all* visible
    // quicks being done (checked here, so this function is safe on its
    // own) and on those quicks having been shown for a frame (checked
    // by the caller at the start of the update).
    let visible_refined_unlocked = visible_quick_shown
        && visible.iter().all(|path| quick.contains(path));
    if visible_refined_unlocked {
        for path in visible {
            if !refined.contains(path) && !refined_pending.contains(path) {
                return Some((path.clone(), Quality::Refined));
            }
        }
    }
    // Background quick previews fill idle worker slots meanwhile.
    if let Some(path) = all.iter().chain(visible.iter()).find(|path| !quick.contains(*path) && !quick_pending.contains(*path)) {
        return Some((path.clone(), Quality::Quick));
    }
    // Background folder smalls: prefetch off-screen folder tiles at
    // their final small size (again, never refined). A path in the
    // regular background track is left to that track.
    if let Some(path) = folder_all.iter().chain(folder_visible.iter()).find(|path| {
        !visible.contains(*path)
            && !small.contains(*path)
            && !small_pending.contains(*path)
    }) {
        return Some((path.clone(), Quality::Small));
    }
    // Background hi-res replacements, same two-pass rule folder-wide.
    let background_refined_unlocked = all_quick_shown
        && all.iter().chain(visible.iter()).all(|path| quick.contains(path));
    if background_refined_unlocked {
        if let Some(path) = all.iter().chain(visible.iter()).find(|path| !refined.contains(*path) && !refined_pending.contains(*path)) {
            return Some((path.clone(), Quality::Refined));
        }
    }
    None
}

impl Thumbnails {
    pub fn new() -> Self {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (result_tx, results) = mpsc::channel();
        let job_rx = Arc::new(Mutex::new(job_rx));
        for w in 0..WORKERS {
            let job_rx = Arc::clone(&job_rx);
            let result_tx = result_tx.clone();
            thread::Builder::new().name(format!("thumbnails-{w}").into()).spawn(move || {
                loop {
                    let job = {
                        let rx = job_rx.lock().expect("thumbnail job queue");
                        match rx.recv() { Ok(job) => job, Err(_) => return }
                    };
                    // `render_thumbnail` does the shrinking on the CPU with
                    // an averaging resampling filter, to the display box
                    // this job carries — see `physical_box`/`fitted_size`.
                    let image = render_thumbnail(&job.path, job.quality, job.box_w, job.box_h, job.cache_lookup.as_ref());
                    // A refined result also produces the JPEG blob the
                    // app stores in the cache database (on the UI
                    // thread, when the result is accepted below).
                    let cache_jpeg = if job.quality == Quality::Refined {
                        image.as_ref().ok().and_then(encode_cache_jpeg)
                    } else {
                        None
                    };
                    let result = Completed { path: job.path, generation: job.generation, epoch: job.epoch, quality: job.quality, image, cache_jpeg };
                    if result_tx.send(result).is_err() { break; }
                    job.context.request_repaint();
                }
            }).expect("Could not start thumbnail worker");
        }
        drop(result_tx);
        Self { jobs, results, generation: 0, in_flight: 0, quick_done: HashSet::new(), refined_done: HashSet::new(), small_done: HashSet::new(), quick_pending: HashSet::new(), refined_pending: HashSet::new(), small_pending: HashSet::new(), errors: HashMap::new(), textures: HashMap::new(), display_epoch: 0, tile_box: None, folder_box: None, cache_lookup: None, cache_store: None }
    }

    pub fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.quick_done.clear();
        self.refined_done.clear();
        self.small_done.clear();
        self.quick_pending.clear();
        self.refined_pending.clear();
        self.small_pending.clear();
        self.errors.clear();
        self.textures.clear();
    }

    /// Share the app's photo cache: workers consult the lookup
    /// before decoding a full photo, and refined results are handed
    /// to the store callback (on this UI thread) for the database.
    pub fn set_cache(&mut self, lookup: CacheLookup, store: CacheStore) {
        self.cache_lookup = Some(lookup);
        self.cache_store = Some(store);
    }

    /// True once the fast (quick) preview for this picture is showing.
    pub fn has_quick(&self, path: &std::path::Path) -> bool { self.quick_done.contains(path) }

    /// True once the sharp (refined) thumbnail for this picture is showing.
    pub fn is_refined(&self, path: &std::path::Path) -> bool { self.refined_done.contains(path) }

    /// True once the small final folder-tile preview for this picture is
    /// showing. Folder previews deliberately never become `is_refined`:
    /// at under a quarter of a regular tile, small *is* their final size.
    pub fn has_folder_preview(&self, path: &std::path::Path) -> bool {
        self.small_done.contains(path) || self.quick_done.contains(path) || self.refined_done.contains(path)
    }

    /// Forget one picture's thumbnails (a background detail pass found
    /// the file changed under identical size/date stamps, so what is
    /// on screen may be the old picture): the tile falls back to its
    /// placeholder for a frame and the workers re-render it from disk.
    pub fn invalidate(&mut self, path: &std::path::Path) {
        self.textures.remove(path);
        self.quick_done.remove(path);
        self.refined_done.remove(path);
        self.small_done.remove(path);
        self.errors.remove(path);
    }

    pub fn texture(&self, path: &std::path::Path) -> Option<&TextureHandle> { self.textures.get(path) }
    pub fn error(&self, path: &std::path::Path) -> Option<&str> { self.errors.get(path).map(String::as_str) }

    /// `tile_box_pts` / `folder_box_pts` are the on-screen boxes (points)
    /// a regular tile thumbnail / a folder-slot picture is fitted into.
    /// Refined and small thumbnails are made at that size in physical
    /// pixels (see `physical_box`); when the box changes, refined/small
    /// work is rescheduled at the new size and stale results discarded.
    pub fn update(
        &mut self,
        ctx: &Context,
        all: &[PathBuf],
        visible: &[PathBuf],
        folder_all: &[PathBuf],
        folder_visible: &[PathBuf],
        tile_box_pts: (f32, f32),
        folder_box_pts: (f32, f32),
    ) {
        let ppp = ctx.pixels_per_point();
        let new_tile_box = physical_box(tile_box_pts, ppp);
        let new_folder_box = physical_box(folder_box_pts, ppp);
        if (self.tile_box.is_some() && self.tile_box != Some(new_tile_box))
            || (self.folder_box.is_some() && self.folder_box != Some(new_folder_box))
        {
            // Tiles are now shown at a different size (window resized or
            // thumbnail size changed): thumbnails made for the old size
            // would be magnified blurry or minified by skipping. Remake
            // the refined/small ones at the new size; quick previews
            // stay up meanwhile, and in-flight old-size results are
            // dropped by the epoch check in the drain below.
            self.display_epoch = self.display_epoch.wrapping_add(1);
            self.refined_done.clear();
            self.small_done.clear();
            self.refined_pending.clear();
            self.small_pending.clear();
        }
        self.tile_box = Some(new_tile_box);
        self.folder_box = Some(new_folder_box);
        // "Shown" barrier, sampled *before* draining new results: the
        // gallery is painted before this call in each frame, so if every
        // relevant quick preview was already complete at this point, it
        // has been on screen for at least one frame. A quick preview
        // that lands in the drain below therefore unlocks refinement
        // only from the *next* frame — never in the same breath. Folder
        // smalls are part of the on-screen previews for this barrier,
        // but they are never themselves refined.
        let visible_quick_shown = visible.iter().all(|path| self.quick_done.contains(path))
            && folder_visible.iter().all(|path| self.has_folder_preview(path));
        let all_quick_shown = all.iter().chain(visible.iter()).all(|path| self.quick_done.contains(path));
        while let Ok(result) = self.results.try_recv() {
            self.in_flight = self.in_flight.saturating_sub(1);
            match result.quality {
                Quality::Quick => { self.quick_pending.remove(&result.path); }
                Quality::Refined => { self.refined_pending.remove(&result.path); }
                Quality::Small => { self.small_pending.remove(&result.path); }
            }
            if result.generation != self.generation { continue; }
            // A refined/small result made for a previous display-box
            // size must not replace the current thumbnail: it would be
            // the wrong size again (blurry if too small, pixel-skipping
            // if too large). Quick results are size-independent here.
            if result.quality != Quality::Quick && result.epoch != self.display_epoch { continue; }
            // A quick/small result must never overwrite a refined
            // thumbnail that is already showing (defensive: workers
            // finish out of order now that there are several of them).
            let already_refined = self.refined_done.contains(&result.path);
            match result.quality {
                Quality::Quick => { self.quick_done.insert(result.path.clone()); }
                Quality::Refined => { self.refined_done.insert(result.path.clone()); }
                Quality::Small => { self.small_done.insert(result.path.clone()); }
            }
            // Hand a refined thumbnail's JPEG to the cache database
            // (UI thread — the store callback locks the database).
            // Stale-generation/epoch results were skipped above, so
            // only current-size thumbnails are stored.
            if let Some(bytes) = &result.cache_jpeg {
                if let Some(store) = &self.cache_store {
                    store(result.path.clone(), bytes.clone());
                }
            }
            match result.image {
                Ok(image) => {
                    if result.quality != Quality::Refined && already_refined {
                        // Keep the sharp version already on screen.
                    } else if let Some(existing) = self.textures.get_mut(&result.path) {
                        // Replace the pixels in the existing texture slot, so
                        // every tile showing this picture switches to the
                        // sharp version on the next frame — no stale handle.
                        existing.set(image, TextureOptions::LINEAR);
                    } else {
                        let texture = ctx.load_texture(
                            format!("thumb#{}#g{}", result.path.display(), self.generation),
                            image,
                            TextureOptions::LINEAR,
                        );
                        self.textures.insert(result.path, texture);
                    }
                }
                Err(error) => {
                    eprintln!("Thumbnail for {}: {}", result.path.display(), error);
                    self.errors.insert(result.path.clone(), error);
                    self.quick_done.insert(result.path.clone());
                    self.small_done.insert(result.path.clone());
                    self.refined_done.insert(result.path);
                }
            }
        }
        while self.in_flight < WORKERS {
            let Some((path, quality)) = next_job(
                all,
                visible,
                folder_all,
                folder_visible,
                &self.quick_done,
                &self.refined_done,
                &self.small_done,
                &self.quick_pending,
                &self.refined_pending,
                &self.small_pending,
                visible_quick_shown,
                all_quick_shown,
            ) else { break };
            match quality {
                Quality::Quick => { self.quick_pending.insert(path.clone()); }
                Quality::Refined => { self.refined_pending.insert(path.clone()); }
                Quality::Small => { self.small_pending.insert(path.clone()); }
            }
            let (box_w, box_h) = match quality {
                Quality::Quick => (QUICK_MAX, QUICK_MAX),
                Quality::Refined => self.tile_box.unwrap_or((640, 640)),
                Quality::Small => self.folder_box.unwrap_or((160, 160)),
            };
            let job = Job { path: path.clone(), generation: self.generation, epoch: self.display_epoch, quality, box_w, box_h, context: ctx.clone(), cache_lookup: self.cache_lookup.clone() };
            match self.jobs.send(job) {
                Ok(()) => self.in_flight += 1,
                Err(error) => {
                    eprintln!("Thumbnail worker stopped: {error}");
                    match quality {
                        Quality::Quick => { self.quick_pending.remove(&path); }
                        Quality::Refined => { self.refined_pending.remove(&path); }
                        Quality::Small => { self.small_pending.remove(&path); }
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_thumb_only_serves_when_it_covers_the_display_size() {
        // Stored at the size it was rendered at in the thumbnail
        // view (4000x3000 photo fitted into a 320x240 box):
        // serving that same box is fine…
        assert!(cache_covers_display(4000, 3000, 320, 240, 320, 240));
        // …serving a grown thumbnail view is not: 320x240 would be
        // stretched to 640x480 instead of re-rendered sharp.
        assert!(!cache_covers_display(4000, 3000, 320, 240, 640, 480));
        // A photo no bigger than the box renders at its own size,
        // so its cached thumb always covers.
        assert!(cache_covers_display(200, 150, 200, 150, 640, 480));
        // Portrait (upright) pairs compare upright-to-upright.
        assert!(cache_covers_display(3000, 4000, 180, 240, 180, 240));
        assert!(!cache_covers_display(3000, 4000, 180, 240, 400, 534));
    }

    #[test]
    fn every_folder_image_is_cached_at_the_rendered_thumbnail_size() {
        // The person's settled rule: cached thumbnails are stored at
        // the size they are rendered at in the thumbnail view, and
        // that applies to the whole folder list — an image that is
        // not on screen yet still earns its refined (and cached)
        // thumbnail in the background, at that same rendered size.
        let folder = PathBuf::from("target").join(format!("cache-size-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create cache-size test directory");
        let mut paths = Vec::new();
        for name in ["one.png", "two.png"] {
            let path = folder.join(name);
            image::RgbImage::from_pixel(800, 400, image::Rgb([90, 170, 60]))
                .save(&path).expect("create test image");
            paths.push(path);
        }
        let stored: Arc<Mutex<Vec<(PathBuf, (u32, u32))>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&stored);
        let store: CacheStore = Arc::new(move |path: PathBuf, jpeg: Vec<u8>| {
            if let Ok(img) = image::load_from_memory(&jpeg) {
                recorded.lock().expect("stored list").push((path, (img.width(), img.height())));
            }
        });
        let lookup: CacheLookup = Arc::new(|_| None);
        let context = Context::default();
        let mut thumbs = Thumbnails::new();
        thumbs.set_cache(lookup, store);
        // Only the first picture is "visible"; the second is off-screen
        // background work in the same folder list.
        let visible = vec![paths[0].clone()];
        let (bw, bh) = physical_box((256.0, 200.0), context.pixels_per_point());
        let want = fitted_size(800, 400, bw, bh);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            thumbs.update(&context, &paths, &visible, &[], &[], (256.0, 200.0), (96.0, 64.0));
            if stored.lock().expect("stored list").len() >= paths.len() { break; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let got = stored.lock().expect("stored list").clone();
        assert_eq!(got.len(), paths.len(), "both folder images must reach the cache, got {got:?}");
        for (path, dims) in &got {
            assert!(paths.contains(path), "unexpected cached path {path:?}");
            assert_eq!(*dims, want, "cached thumbnail for {path:?} must be at the rendered thumbnail-view size");
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn background_worker_decodes_then_refines_and_resets() {
        let folder = PathBuf::from("target").join(format!("thumbnail-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create thumbnail test directory");
        let path = folder.join("photo.png");
        image::RgbImage::from_pixel(256, 200, image::Rgb([80, 160, 240]))
            .save(&path).expect("create test image");
        let paths = vec![path.clone()];
        let context = Context::default();
        let mut thumbnails = Thumbnails::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !thumbnails.refined_done.contains(&path) && std::time::Instant::now() < deadline {
            thumbnails.update(&context, &paths, &paths, &[], &[], (256.0, 200.0), (96.0, 64.0));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(thumbnails.quick_done.contains(&path));
        assert!(thumbnails.refined_done.contains(&path));
        assert!(thumbnails.texture(&path).is_some());
        thumbnails.reset();
        assert!(thumbnails.texture(&path).is_none());
        assert!(thumbnails.quick_done.is_empty());
        std::fs::remove_file(&path).expect("remove test image");
        std::fs::remove_dir(&folder).expect("remove test directory");
    }

    #[test]
    fn all_visible_quick_previews_precede_any_visible_refinement() {
        // The requested two-pass order: pass 1 gives *every* visible
        // picture its quick preview; pass 2 (hi-res) for visible pictures
        // starts only after all visible quicks are done AND shown.
        // Pending jobs are never picked twice.
        let all: Vec<_> = ["a", "b", "c", "d"].into_iter().map(PathBuf::from).collect();
        let mut quick = HashSet::new();
        let mut refined = HashSet::new();
        let empty = HashSet::new();
        let visible = &all[1..3]; // b and c are on screen; a and d are background
        // Pass 1: b's quick, then c's quick — b refinements must wait even
        // after b's own quick is done.
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, false, false), Some((all[1].clone(), Quality::Quick)));
        quick.insert(all[1].clone());
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, false, false), Some((all[2].clone(), Quality::Quick)));
        quick.insert(all[2].clone());
        // Both visible quicks are done, but not yet *shown* for a frame:
        // still no visible refinement (a background quick fills the slot).
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, false, false), Some((all[0].clone(), Quality::Quick)));
        // Shown now: visible hi-res replacements come next, in order,
        // before any more background work.
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, false), Some((all[1].clone(), Quality::Refined)));
        refined.insert(all[1].clone());
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, false), Some((all[2].clone(), Quality::Refined)));
        refined.insert(all[2].clone());
        // Then background quicks, then background refined passes.
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, false), Some((all[0].clone(), Quality::Quick)));
        quick.insert(all[0].clone());
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, false), Some((all[3].clone(), Quality::Quick)));
        quick.insert(all[3].clone());
        // Background refinement also waits until every quick has been shown.
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, false), None);
        assert_eq!(next_job(&all, visible, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, true), Some((all[0].clone(), Quality::Refined)));
        // A pending job is skipped, so parallel workers never duplicate it.
        let mut pending = HashSet::new();
        pending.insert(all[0].clone());
        assert_eq!(next_job(&all, &[], &[], &[], &quick, &refined, &empty, &empty, &pending, &empty, true, true), Some((all[3].clone(), Quality::Refined)));
    }

    #[test]
    fn visible_refinement_is_self_gated_without_a_shown_flag() {
        // Even if a caller claims the visible quicks were shown, next_job
        // itself refuses to refine a visible picture while another
        // visible picture's quick preview is missing.
        let all: Vec<_> = ["a", "b"].into_iter().map(PathBuf::from).collect();
        let mut quick = HashSet::new();
        let refined = HashSet::new();
        let empty = HashSet::new();
        quick.insert(all[0].clone());
        assert_eq!(
            next_job(&all, &all, &[], &[], &quick, &refined, &empty, &empty, &empty, &empty, true, true),
            Some((all[1].clone(), Quality::Quick)),
            "b's quick preview must come before a's hi-res replacement"
        );
    }

    #[test]
    fn visible_refinement_waits_until_every_visible_quick_is_shown() {
        // End-to-end on the worker pool: refined thumbnails for visible
        // pictures must never appear before a state in which every
        // visible quick preview was already installed (and therefore
        // painted by the next gallery frame) with nothing refined yet.
        let folder = PathBuf::from("target").join(format!("two-pass-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create two-pass test directory");
        let mut paths = Vec::new();
        for (name, rgb) in [("one.png", image::Rgb([200, 60, 60])), ("two.png", image::Rgb([60, 60, 200]))] {
            let path = folder.join(name);
            image::RgbImage::from_pixel(320, 200, rgb).save(&path).expect("create test image");
            paths.push(path);
        }
        let context = Context::default();
        let mut thumbs = Thumbnails::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut saw_all_quick_without_refined = false;
        while !paths.iter().all(|p| thumbs.refined_done.contains(p)) && std::time::Instant::now() < deadline {
            thumbs.update(&context, &paths, &paths, &[], &[], (320.0, 200.0), (96.0, 64.0));
            if paths.iter().all(|p| thumbs.quick_done.contains(p)) && thumbs.refined_done.is_empty() {
                saw_all_quick_without_refined = true;
            }
            if !thumbs.refined_done.is_empty() {
                assert!(saw_all_quick_without_refined, "refinement started before every visible quick preview had been shown");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(paths.iter().all(|p| thumbs.refined_done.contains(p)), "both pictures must eventually be refined");
        assert!(saw_all_quick_without_refined);
        // The textures that remain are the refined ones, made at the
        // 320x200 display box (never upscaled beyond the 320x200 photo)
        // — and the quick pass really was the small (192 px) one first.
        for p in &paths {
            assert_eq!(thumbs.texture(p).expect("refined texture").size(), [320, 200]);
        }
        assert!(QUICK_MAX < 320);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn refined_thumbnail_replaces_tiny_embedded_preview_at_display_size() {
        // Regression test for the reported bug: a photo whose embedded EXIF
        // preview is tiny (160px and under) must end up with a full-size
        // refined thumbnail decoded from the real photo, not the upscaled
        // embedded preview.
        use std::io::Cursor;
        let folder = PathBuf::from("target").join(format!("refined-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create refined test directory");
        // Real photo: 800x400 solid red JPEG.
        let mut full: Vec<u8> = Vec::new();
        image::RgbImage::from_pixel(800, 400, image::Rgb([220, 30, 30]))
            .write_to(&mut Cursor::new(&mut full), image::ImageFormat::Jpeg)
            .expect("encode full jpeg");
        // Tiny embedded preview: 32x16 blue JPEG inside an EXIF APP1.
        let mut inner: Vec<u8> = Vec::new();
        image::RgbImage::from_pixel(32, 16, image::Rgb([30, 30, 220]))
            .write_to(&mut Cursor::new(&mut inner), image::ImageFormat::Jpeg)
            .expect("encode embedded jpeg");
        let thumb_at: u32 = 44;
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&14u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        for (tag, val) in [(0x0201u16, thumb_at), (0x0202u16, inner.len() as u32)] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&4u16.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&val.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len() as u32, thumb_at);
        tiff.extend_from_slice(&inner);
        let seglen = (2 + 6 + tiff.len()) as u16;
        let mut file: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        file.extend_from_slice(&seglen.to_be_bytes());
        file.extend_from_slice(b"Exif\0\0");
        file.extend_from_slice(&tiff);
        // Append the real photo without its SOI marker.
        file.extend_from_slice(&full[2..]);
        let path = folder.join("photo_with_tiny_preview.jpg");
        std::fs::write(&path, &file).expect("write test jpeg");
        // Sanity: the embedded preview really is tiny, and the file decodes.
        let emb = embedded_jpeg_thumbnail(&path).expect("embedded preview present");
        let emb_img = image::load_from_memory(&emb).expect("embedded preview decodes");
        assert!(emb_img.width().max(emb_img.height()) < EMBEDDED_MIN_LONG_SIDE);
        let opened = image::open(&path).expect("test jpeg decodes");
        assert_eq!((opened.width(), opened.height()), (800, 400));

        let paths = vec![path.clone()];
        let context = Context::default();
        let mut thumbs = Thumbnails::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !thumbs.refined_done.contains(&path) && std::time::Instant::now() < deadline {
            // A 550pt square tile box at 1x becomes a 640px physical box
            // (x1.15 headroom, rounded up to a 16px step).
            thumbs.update(&context, &paths, &paths, &[], &[], (550.0, 550.0), (96.0, 64.0));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(thumbs.refined_done.contains(&path), "refined pass must run");
        let tex = thumbs.texture(&path).expect("refined texture present");
        // 800x400 fitted into a 640x640 display box is 640x320 — the
        // full photo, not the 32px embedded preview upscaled.
        assert_eq!(tex.size(), [640, 320]);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn exif_orientation_6_turns_a_stored_landscape_photo_portrait() {
        // 2x1 stored image: red left, blue right. Orientation 6 (rotate
        // 90° clockwise for display) gives a 1x2 portrait, red on top.
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(2, 1, |x, _| {
            if x == 0 { image::Rgb([255, 0, 0]) } else { image::Rgb([0, 0, 255]) }
        }));
        let turned = apply_exif_orientation(img, 6);
        assert_eq!((turned.width(), turned.height()), (1, 2));
        assert_eq!(turned.to_rgb8().get_pixel(0, 0), &image::Rgb([255, 0, 0]));
        assert_eq!(turned.to_rgb8().get_pixel(0, 1), &image::Rgb([0, 0, 255]));
        // Orientation 1 leaves the pixels (and the ratio) alone.
        let plain = apply_exif_orientation(image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(3, 2, image::Rgb([9, 9, 9]))), 1);
        assert_eq!((plain.width(), plain.height()), (3, 2));
    }

    #[test]
    fn embedded_jpeg_thumbnail_is_extracted_from_exif_ifd1() {
        use std::io::Cursor;
        // A tiny real JPEG to act as the embedded preview.
        let mut inner: Vec<u8> = Vec::new();
        image::RgbImage::from_pixel(8, 6, image::Rgb([200, 40, 40]))
            .write_to(&mut Cursor::new(&mut inner), image::ImageFormat::Jpeg)
            .expect("encode embedded jpeg");
        // Minimal little-endian TIFF: IFD0 (empty, next=IFD1), IFD1 with
        // 0x0201 (offset) and 0x0202 (length), then the thumbnail bytes.
        let thumb_at: u32 = 44;
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8
        tiff.extend_from_slice(&0u16.to_le_bytes()); // IFD0: no entries
        tiff.extend_from_slice(&14u32.to_le_bytes()); // next IFD (IFD1) at 14
        tiff.extend_from_slice(&2u16.to_le_bytes()); // IFD1: 2 entries
        for (tag, val) in [(0x0201u16, thumb_at), (0x0202u16, inner.len() as u32)] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
            tiff.extend_from_slice(&1u32.to_le_bytes()); // count
            tiff.extend_from_slice(&val.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes()); // IFD1: no next
        assert_eq!(tiff.len() as u32, thumb_at);
        tiff.extend_from_slice(&inner);
        // Wrap in SOI + APP1 "Exif\0\0" + TIFF + EOI.
        let seglen = (2 + 6 + tiff.len()) as u16;
        let mut file: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        file.extend_from_slice(&seglen.to_be_bytes());
        file.extend_from_slice(b"Exif\0\0");
        file.extend_from_slice(&tiff);
        file.extend_from_slice(&[0xFF, 0xD9]);
        let folder = PathBuf::from("target").join(format!("exif-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create exif test directory");
        let path = folder.join("with_thumb.jpg");
        std::fs::write(&path, &file).expect("write exif test jpeg");
        let found = embedded_jpeg_thumbnail(&path).expect("embedded thumbnail extracted");
        assert_eq!(found, inner);
        assert!(image::load_from_memory(&found).is_ok());
        // A plain PNG has no EXIF segment and must fall back to a normal decode.
        let png = folder.join("plain.png");
        image::RgbImage::from_pixel(4, 4, image::Rgb([0, 0, 255])).save(&png).expect("save png");
        assert!(embedded_jpeg_thumbnail(&png).is_none());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn folder_previews_get_a_small_final_preview_and_never_a_refined_one() {
        // The person's rule this turn: a folder tile shows 4 little
        // pictures, each under a quarter of a regular tile, so a folder
        // preview never needs the hi-res refined render.
        let reg = PathBuf::from("regular.jpg");
        let f1 = PathBuf::from("in-folder-1.jpg");
        let f2 = PathBuf::from("in-folder-2.jpg");
        let f3 = PathBuf::from("in-folder-3.jpg");
        let all = vec![reg.clone()];
        let visible = vec![reg.clone()];
        let folder_visible = vec![f1.clone(), f2.clone()];
        let folder_all = vec![f1.clone(), f2.clone(), f3.clone()];
        let (mut quick, mut refined, mut small) = (HashSet::new(), HashSet::new(), HashSet::new());
        let empty = HashSet::new();
        let job = |quick: &HashSet<PathBuf>, refined: &HashSet<PathBuf>, small: &HashSet<PathBuf>| {
            next_job(&all, &visible, &folder_all, &folder_visible, quick, refined, small, &empty, &empty, &empty, true, true)
        };
        // Pass 1: the visible regular picture's quick preview still comes first.
        assert_eq!(job(&quick, &refined, &small), Some((reg.clone(), Quality::Quick)));
        quick.insert(reg.clone());
        // Then the visible folder pictures, at their small final size...
        assert_eq!(job(&quick, &refined, &small), Some((f1.clone(), Quality::Small)));
        small.insert(f1.clone());
        assert_eq!(job(&quick, &refined, &small), Some((f2.clone(), Quality::Small)));
        small.insert(f2.clone());
        // ...and only the regular picture is ever refined.
        assert_eq!(job(&quick, &refined, &small), Some((reg.clone(), Quality::Refined)));
        refined.insert(reg.clone());
        // Off-screen folder pictures are prefetched small, too.
        assert_eq!(job(&quick, &refined, &small), Some((f3.clone(), Quality::Small)));
        small.insert(f3.clone());
        // Nothing left — and at no point was a folder picture refined.
        assert_eq!(job(&quick, &refined, &small), None);
        assert!(!refined.contains(&f1) && !refined.contains(&f2) && !refined.contains(&f3));

        // Dual role: the same file shown as a regular visible tile (not
        // only inside a folder tile) still earns Quick + Refined, and
        // gets no Small job.
        let (mut quick2, mut refined2, small2) = (HashSet::new(), HashSet::new(), HashSet::new());
        let dual = |quick: &HashSet<PathBuf>, refined: &HashSet<PathBuf>, small: &HashSet<PathBuf>| {
            next_job(&all, &visible, &folder_all, &visible, quick, refined, small, &empty, &empty, &empty, true, true)
        };
        assert_eq!(dual(&quick2, &refined2, &small2), Some((reg.clone(), Quality::Quick)));
        quick2.insert(reg.clone());
        // No Small job for the dual-role file: it goes straight to Refined.
        assert_eq!(dual(&quick2, &refined2, &small2), Some((reg.clone(), Quality::Refined)));
        refined2.insert(reg.clone());
        // Folder-only pictures in the background track still get Small.
        assert_eq!(dual(&quick2, &refined2, &small2), Some((f1.clone(), Quality::Small)));
        assert!(small2.is_empty(), "scheduling alone must not mark anything done");
        // (Small jobs are made to fit the folder-slot display box, which
        // is far smaller than a regular tile box — see the worker test
        // below for the resulting texture size.)
    }

    #[test]
    fn folder_preview_worker_never_produces_a_hi_res_texture() {
        // End to end: an 800x400 photo shown only inside a folder tile
        // ends at the small folder size (160x80), is marked done as a
        // folder preview, and is never refined — even with idle workers.
        let folder = PathBuf::from("target").join(format!("folder-preview-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create folder preview test directory");
        let path = folder.join("inside_folder.png");
        image::RgbImage::from_pixel(800, 400, image::Rgb([60, 180, 90]))
            .save(&path).expect("create test image");
        let context = Context::default();
        let mut thumbs = Thumbnails::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !thumbs.small_done.contains(&path) && std::time::Instant::now() < deadline {
            // 130pt folder box at 1x -> 160px physical (x1.15, 16px step).
            thumbs.update(&context, &[], &[], &[path.clone()], &[path.clone()], (236.0, 134.0), (130.0, 130.0));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(thumbs.small_done.contains(&path), "small folder preview must be produced");
        // Give idle workers every chance to (wrongly) refine it.
        for _ in 0..60 {
            thumbs.update(&context, &[], &[], &[path.clone()], &[path.clone()], (236.0, 134.0), (130.0, 130.0));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!thumbs.refined_done.contains(&path), "a folder preview must never be refined");
        assert!(!thumbs.quick_done.contains(&path), "a folder preview uses the Small track, not Quick");
        assert!(thumbs.has_folder_preview(&path));
        assert!(!thumbs.is_refined(&path));
        let tex = thumbs.texture(&path).expect("folder preview texture present");
        assert_eq!(tex.size(), [160, 80]);
        thumbs.reset();
        assert!(!thumbs.has_folder_preview(&path));
        assert!(thumbs.texture(&path).is_none());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn fitted_size_matches_the_display_box_and_never_upscales() {
        // Tall portrait page in a wide tile box (236x134pt at 1x, with
        // headroom): fitted by height, so the texture is only as tall
        // as it will be shown — not a fixed 640px on the long side.
        assert_eq!(fitted_size(1080, 2400, 272, 160), (72, 160));
        // Wide landscape photo: fitted by width.
        assert_eq!(fitted_size(800, 400, 272, 160), (272, 136));
        // Smaller source than the box: kept at source size, not upscaled.
        assert_eq!(fitted_size(100, 50, 272, 160), (100, 50));
        assert_eq!(fitted_size(0, 50, 272, 160), (1, 1));
    }

    #[test]
    fn refined_downscale_averages_pixels_instead_of_skipping_them() {
        // Direct proof of the person's question on our CPU resize:
        // alternating 1px black/white rows shrunk 10x must come out
        // mid-grey in every row (each output pixel averages ~10 source
        // rows). Pixel-skipping would give pure black/white rows.
        let folder = PathBuf::from("target").join(format!("average-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create averaging test directory");
        let path = folder.join("stripes.png");
        let img = image::RgbImage::from_fn(360, 1600, |_x, y| {
            if y % 2 == 0 { image::Rgb([0, 0, 0]) } else { image::Rgb([255, 255, 255]) }
        });
        img.save(&path).expect("save stripes test image");
        let thumb = render_thumbnail(&path, Quality::Refined, 72, 160, None).expect("render stripes thumb");
        assert_eq!(thumb.size, [36, 160]);
        let mut sum = 0u32;
        for px in &thumb.pixels {
            let r = px.r() as u32;
            assert!((70..=185).contains(&r), "averaged row pixel should be grey, got {r} (skipping would be 0/255)");
            sum += r;
        }
        let mean = sum as f32 / thumb.pixels.len() as f32;
        assert!((110.0..=145.0).contains(&mean), "stripes should average to mid-grey, mean {mean}");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn tall_text_page_refined_texture_is_made_at_display_size_not_640px() {
        // End to end, the reported New Folder case: a tall page of thin
        // text lines. Its refined texture must be about the size it is
        // drawn at (~134pt tall in a tile), so the GPU only shrinks it
        // slightly — the old fixed 640px-long-side texture was shrunk
        // ~4-5x by sample-skipping and the text went dotted.
        let folder = PathBuf::from("target").join(format!("tall-page-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create tall page test directory");
        let path = folder.join("page.png");
        let img = image::RgbImage::from_fn(540, 1200, |x, y| {
            // Thin dark text-like lines on white, like the circled pages.
            let in_line = y % 12 >= 10 && x > 60 && x < 480 && (x % 37) != 0;
            if in_line { image::Rgb([20, 20, 20]) } else { image::Rgb([250, 250, 250]) }
        });
        img.save(&path).expect("save tall page test image");
        let paths = vec![path.clone()];
        let context = Context::default();
        let mut thumbs = Thumbnails::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !thumbs.refined_done.contains(&path) && std::time::Instant::now() < deadline {
            thumbs.update(&context, &paths, &paths, &[], &[], (236.0, 134.0), (96.0, 64.0));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(thumbs.refined_done.contains(&path), "refined pass must run for the tall page");
        let tex = thumbs.texture(&path).expect("tall page texture present");
        // 236x134pt at 1x with 1.15 headroom -> 272x160px box; the
        // 540x1200 page fits it at 72x160 — close to display size.
        assert_eq!(tex.size(), [72, 160]);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn changing_the_display_box_remakes_refined_at_the_new_size() {
        // Resizing tiles (slider/window) must not leave thumbnails made
        // for the old size on screen — too small now magnifies blurry,
        // too large now skips pixels. They are remade at the new size.
        let folder = PathBuf::from("target").join(format!("resize-box-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("create resize-box test directory");
        let path = folder.join("photo.png");
        image::RgbImage::from_pixel(800, 400, image::Rgb([90, 140, 220]))
            .save(&path).expect("create test image");
        let paths = vec![path.clone()];
        let context = Context::default();
        let mut thumbs = Thumbnails::new();
        let drive = |thumbs: &mut Thumbnails, tile: (f32, f32), done: &dyn Fn(&Thumbnails) -> bool| {
            // Update first, then check: changing the box invalidates the
            // previous "done" state inside `update`, so checking before
            // the first call would exit on the stale state.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                thumbs.update(&context, &paths, &paths, &[], &[], tile, (96.0, 64.0));
                if done(thumbs) || std::time::Instant::now() >= deadline { break; }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        drive(&mut thumbs, (550.0, 550.0), &|t| t.refined_done.contains(&path));
        assert_eq!(thumbs.texture(&path).expect("large texture").size(), [640, 320]);
        // Shrink the tiles: refined work is invalidated and remade.
        drive(&mut thumbs, (160.0, 160.0), &|t| t.refined_done.contains(&path));
        assert!(thumbs.refined_done.contains(&path), "refined pass must rerun at the new size");
        assert_eq!(thumbs.texture(&path).expect("small texture").size(), [192, 96]);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn pcx_and_wbmp_round_trip() {
        // PCX and WBMP are in the Convert File Format list
        // (attachment 44) but the `image` crate cannot write them,
        // so they use the small codecs above: writing then reading
        // back must reproduce the picture (WBMP at 1-bit black/white).
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(5, 3, |x, y| {
            image::Rgb([(x * 50) as u8, (y * 80) as u8, 200])
        }));
        let pcx = encode_pcx(&img).expect("encode pcx");
        let back = decode_pcx(&pcx).expect("decode pcx");
        assert_eq!((back.width(), back.height()), (5, 3));
        let rgb = back.to_rgb8();
        for y in 0..3u32 {
            for x in 0..5u32 {
                assert_eq!(rgb.get_pixel(x, y).0, [(x * 50) as u8, (y * 80) as u8, 200], "pcx pixel {x},{y}");
            }
        }
        let bw = image::DynamicImage::ImageLuma8(image::GrayImage::from_fn(5, 2, |x, y| {
            image::Luma([if (x + y) % 2 == 0 { 0 } else { 255 }])
        }));
        let wbmp = encode_wbmp(&bw).expect("encode wbmp");
        let back = decode_wbmp(&wbmp).expect("decode wbmp");
        assert_eq!((back.width(), back.height()), (5, 2));
        let gray = back.to_luma8();
        for y in 0..2u32 {
            for x in 0..5u32 {
                let want = if (x + y) % 2 == 0 { 0 } else { 255 };
                assert_eq!(gray.get_pixel(x, y).0[0], want, "wbmp pixel {x},{y}");
            }
        }
        assert!(decode_pcx(b"not a pcx").is_none());
        assert!(decode_wbmp(b"not a wbmp").is_none());
    }

    #[test]
    fn misnamed_picture_opens_by_content_not_extension() {
        // A PNG saved as .jpg (web download, AI generator output): the
        // decoder must pick PNG from the file's first bytes, and the
        // size reader must do the same.
        let dir = std::env::temp_dir().join(format!("thundercraft-misnamed-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png_as_jpg = dir.join("really_png.jpg");
        image::RgbImage::from_pixel(37, 21, image::Rgb([10, 200, 30]))
            .save_with_format(&png_as_jpg, image::ImageFormat::Png).unwrap();
        let img = open_image(&png_as_jpg).expect("PNG named .jpg decodes");
        assert_eq!((img.width(), img.height()), (37, 21));
        assert_eq!(image_dimensions(&png_as_jpg), Some((37, 21)));
        let shown = open_image_displayed(&png_as_jpg).expect("displayed open works too");
        assert_eq!((shown.width(), shown.height()), (37, 21));
        // A BMP named .png.
        let bmp_as_png = dir.join("really_bmp.png");
        image::RgbImage::from_pixel(12, 9, image::Rgb([200, 10, 30]))
            .save_with_format(&bmp_as_png, image::ImageFormat::Bmp).unwrap();
        let img = open_image(&bmp_as_png).expect("BMP named .png decodes");
        assert_eq!((img.width(), img.height()), (12, 9));
        assert_eq!(image_dimensions(&bmp_as_png), Some((12, 9)));
        // The tile badge type comes from the content too.
        assert_eq!(sniff_format_code(&png_as_jpg), Some("PNG"));
        assert_eq!(sniff_format_code(&bmp_as_png), Some("BMP"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
