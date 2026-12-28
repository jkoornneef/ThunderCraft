//! Embedded image descriptions: reading the description stored in a
//! JPEG's EXIF/IPTC metadata, and writing an edited description back
//! into the JPEG without touching its pixels.
//!
//! The writer keeps every other JPEG segment and every other metadata
//! item. For EXIF it appends a fresh copy of IFD0 (and ExifIFD when
//! present) at the end of the TIFF block, so existing offsets keep
//! pointing at the original bytes. It also writes the IPTC
//! Description dataset, because the app (and many other tools) gives
//! IPTC Description priority over the EXIF copy.

use std::fs;
use std::path::Path;

use crate::descriptions;

/// The embedded description of an image, from EXIF/IPTC metadata.
pub fn read_embedded_description(path: &Path) -> String {
    let ex = crate::read_exif_metadata(path);
    let mut meta = ex.meta;
    for (k, v) in crate::read_iptc_map(path) {
        meta.entry(k).or_insert(v);
    }
    descriptions::embedded_description_from_meta(&meta)
}

/// Write `text` as the embedded description of a JPEG image.
/// The text may include description quality tags.
pub fn write_embedded_description(path: &Path, text: &str) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("Embedded descriptions are only supported for JPEG images".to_string());
    }
    let out = jpeg_with_description(&bytes, text)?;
    write_replace(path, &out)
}

fn write_replace(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = parent.join(format!(
        ".{}.tc-tmp-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            let r = fs::copy(&tmp, path);
            let _ = fs::remove_file(&tmp);
            r.map(|_| ()).map_err(|e| format!("{}: {e}", path.display()))
        }
    }
}

fn write_segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) -> Result<(), String> {
    if payload.len() + 2 > 65535 {
        return Err("Description is too long for JPEG metadata".to_string());
    }
    out.push(0xFF);
    out.push(marker);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Copy a JPEG, replacing its EXIF and IPTC description with `text`.
fn jpeg_with_description(data: &[u8], text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len() + text.len() + 512);
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut i = 2usize;
    let mut rest_start = data.len();
    let mut seen_exif = false;
    let mut seen_iptc = false;
    while i + 2 <= data.len() {
        if data[i] != 0xFF {
            rest_start = i;
            break;
        }
        let mut marker_i = i;
        while marker_i + 1 < data.len() && data[marker_i] == 0xFF && data[marker_i + 1] == 0xFF {
            marker_i += 1;
        }
        if marker_i + 1 >= data.len() {
            rest_start = i;
            break;
        }
        let marker = data[marker_i + 1];
        if marker == 0xDA || marker == 0xD9 {
            rest_start = i;
            break;
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            out.extend_from_slice(&data[i..marker_i + 2]);
            i = marker_i + 2;
            continue;
        }
        if marker_i + 4 > data.len() {
            return Err("JPEG is cut short".to_string());
        }
        let len = u16::from_be_bytes([data[marker_i + 2], data[marker_i + 3]]) as usize;
        if len < 2 || marker_i + 2 + len > data.len() {
            return Err("JPEG has a bad segment".to_string());
        }
        let seg_start = marker_i + 4;
        let seg_end = marker_i + 2 + len;
        let payload = &data[seg_start..seg_end];
        if marker == 0xE1 && payload.len() >= 6 && &payload[..6] == b"Exif\0\0" {
            if !seen_exif {
                let updated = set_exif_description(&payload[6..], text)?;
                let mut new_payload = Vec::with_capacity(6 + updated.len());
                new_payload.extend_from_slice(b"Exif\0\0");
                new_payload.extend_from_slice(&updated);
                write_segment(&mut out, 0xE1, &new_payload)?;
                seen_exif = true;
            } else {
                out.extend_from_slice(&data[i..seg_end]);
            }
        } else if (marker == 0xED || marker == 0xEE) && photoshop_data(payload).is_some() {
            if !seen_iptc {
                let updated = set_iptc_description(payload, text)?;
                write_segment(&mut out, 0xED, &updated)?;
                seen_iptc = true;
            } else {
                // Later Photoshop blocks must not keep an old IPTC
                // Description (the reader joins repeated datasets).
                let updated = set_iptc_description(payload, "")?;
                write_segment(&mut out, 0xED, &updated)?;
            }
        } else {
            out.extend_from_slice(&data[i..seg_end]);
        }
        i = seg_end;
    }
    if !seen_exif && !text.trim().is_empty() {
        let tiff = new_tiff_with_description(text)?;
        let mut payload = Vec::with_capacity(6 + tiff.len());
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&tiff);
        write_segment(&mut out, 0xE1, &payload)?;
    }
    if !seen_iptc && !text.trim().is_empty() {
        let payload = new_photoshop_with_iptc(text)?;
        write_segment(&mut out, 0xED, &payload)?;
    }
    out.extend_from_slice(&data[rest_start.min(data.len())..]);
    Ok(out)
}

// ---------------- EXIF / TIFF ----------------

fn align2(n: usize) -> usize {
    n + (n & 1)
}

fn get_u16(b: &[u8], le: bool) -> u16 {
    if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) }
}

fn get_u32(b: &[u8], le: bool) -> u32 {
    if le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}

fn put_u16(b: &mut [u8], v: u16, le: bool) {
    b[..2].copy_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
}

fn put_u32(b: &mut [u8], v: u32, le: bool) {
    b[..4].copy_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
}

fn ifd_entries(tiff: &[u8], off: usize, le: bool) -> Option<(Vec<[u8; 12]>, u32)> {
    if off + 2 > tiff.len() { return None; }
    let count = get_u16(&tiff[off..off + 2], le) as usize;
    let end = off + 2 + count * 12;
    if end + 4 > tiff.len() { return None; }
    let mut entries = Vec::with_capacity(count);
    for k in 0..count {
        let e = off + 2 + k * 12;
        let mut raw = [0u8; 12];
        raw.copy_from_slice(&tiff[e..e + 12]);
        entries.push(raw);
    }
    Some((entries, get_u32(&tiff[end..end + 4], le)))
}

fn entry_tag(entry: &[u8; 12], le: bool) -> u16 {
    get_u16(&entry[0..2], le)
}

fn entry_value(tiff: &[u8], entry: &[u8; 12], le: bool) -> Option<Vec<u8>> {
    let ty = get_u16(&entry[2..4], le);
    let count = get_u32(&entry[4..8], le) as usize;
    let unit = match ty {
        1 | 2 | 6 | 7 => 1usize,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        16 | 17 | 18 => 8,
        _ => 1,
    };
    let total = unit.checked_mul(count)?;
    if total <= 4 {
        return Some(entry[8..8 + total].to_vec());
    }
    let off = get_u32(&entry[8..12], le) as usize;
    if off + total > tiff.len() { return None; }
    Some(tiff[off..off + total].to_vec())
}

/// Encode one 12-byte IFD entry. Values longer than 4 bytes live at
/// `external` (relative to the TIFF block start).
fn encode_entry(le: bool, tag: u16, ty: u16, count: u32, value: &[u8], external: u32) -> [u8; 12] {
    let mut e = [0u8; 12];
    put_u16(&mut e[0..2], tag, le);
    put_u16(&mut e[2..4], ty, le);
    put_u32(&mut e[4..8], count, le);
    if value.len() <= 4 {
        e[8..8 + value.len()].copy_from_slice(value);
    } else {
        put_u32(&mut e[8..12], external, le);
    }
    e
}

/// Update IFD0's ImageDescription tag in a TIFF block. If an ExifIFD
/// is present its UserComment is updated too, so an old User Comment
/// cannot reappear when the description is cleared.
fn set_exif_description(tiff: &[u8], text: &str) -> Result<Vec<u8>, String> {
    if tiff.len() < 8 { return Err("EXIF data is too short".to_string()); }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err("Unsupported EXIF byte order".to_string()),
    };
    if get_u16(&tiff[2..4], le) != 42 {
        return Err("Unsupported EXIF header".to_string());
    }
    let ifd0_off = get_u32(&tiff[4..8], le) as usize;
    let (ifd0_entries, ifd0_next) = ifd_entries(tiff, ifd0_off, le)
        .ok_or_else(|| "EXIF header is damaged".to_string())?;

    let desc_bytes: Vec<u8> = {
        let mut v = text.as_bytes().to_vec();
        v.push(0);
        v
    };

    // Optional ExifIFD with UserComment.
    let exif_off = ifd0_entries
        .iter()
        .find(|e| entry_tag(e, le) == 0x8769)
        .and_then(|e| entry_value(tiff, e, le))
        .and_then(|v| if v.len() >= 4 { Some(get_u32(&v[..4], le) as usize) } else { None });
    let exif_new = match exif_off {
        Some(off) => ifd_entries(tiff, off, le).map(|(entries, next)| (off, entries, next)),
        None => None,
    };

    let mut new_ifd0: Vec<[u8; 12]> = Vec::new();
    for e in &ifd0_entries {
        let tag = entry_tag(e, le);
        if tag == 0x010E || tag == 0x8769 { continue; }
        new_ifd0.push(*e);
    }

    let mut new_exif_entries: Option<Vec<[u8; 12]>> = None;
    let mut exif_next = 0u32;
    let mut uc_bytes: Vec<u8> = Vec::new();
    if let Some((_, entries, next)) = &exif_new {
        exif_next = *next;
        let mut kept: Vec<[u8; 12]> = Vec::new();
        for e in entries {
            if entry_tag(e, le) == 0x9286 { continue; }
            kept.push(*e);
        }
        if !text.is_empty() {
            uc_bytes.extend_from_slice(b"ASCII\0\0\0");
            uc_bytes.extend_from_slice(text.as_bytes());
            kept.push([0u8; 12]); // placeholder, filled once offsets are known
        }
        new_exif_entries = Some(kept);
    }

    let has_exif = new_exif_entries.is_some();
    let exif_new_off = align2(tiff.len());
    let exif_table_len = if let Some(ref entries) = new_exif_entries {
        2 + entries.len() * 12 + 4
    } else { 0 };
    let ifd0_new_off = align2(exif_new_off + exif_table_len);
    // The final IFD0 holds the kept entries, the new ImageDescription
    // and, when the file has an ExifIFD, its updated pointer.
    let ifd0_table_len = 2 + (new_ifd0.len() + 1 + usize::from(has_exif)) * 12 + 4;
    let desc_off = align2(ifd0_new_off + ifd0_table_len);
    let uc_off = align2(desc_off + desc_bytes.len());

    // Fill in the ExifIFD entries and its UserComment, then keep the
    // required ascending tag order.
    if let Some(mut entries) = new_exif_entries.take() {
        if !uc_bytes.is_empty() {
            let last = entries.len() - 1;
            entries[last] = encode_entry(le, 0x9286, 7, uc_bytes.len() as u32, &uc_bytes, uc_off as u32);
        }
        entries.sort_by_key(|e| entry_tag(e, le));
        new_exif_entries = Some(entries);
    }

    // IFD0 gets the new ImageDescription and, when present, the
    // pointer to the copied ExifIFD.
    new_ifd0.push(encode_entry(le, 0x010E, 2, desc_bytes.len() as u32, &desc_bytes, desc_off as u32));
    if has_exif {
        new_ifd0.push(encode_entry(le, 0x8769, 4, 1, &(exif_new_off as u32).to_le_bytes(), 0));
        // Fix byte order of the pointer value when the TIFF is big-endian.
        let last = new_ifd0.len() - 1;
        put_u32(&mut new_ifd0[last][8..12], exif_new_off as u32, le);
    }
    // Keep the entry list sorted by tag (TIFF requires ascending tags).
    new_ifd0.sort_by_key(|e| entry_tag(e, le));

    let mut out = tiff.to_vec();
    if let Some(entries) = new_exif_entries {
        out.resize(exif_new_off, 0);
        let mut count = [0u8; 2];
        put_u16(&mut count, entries.len() as u16, le);
        out.extend_from_slice(&count);
        for e in entries {
            out.extend_from_slice(&e);
        }
        let mut next = [0u8; 4];
        put_u32(&mut next, exif_next, le);
        out.extend_from_slice(&next);
    }
    out.resize(ifd0_new_off, 0);
    let mut count = [0u8; 2];
    put_u16(&mut count, new_ifd0.len() as u16, le);
    out.extend_from_slice(&count);
    for e in &new_ifd0 {
        out.extend_from_slice(e);
    }
    let mut next = [0u8; 4];
    put_u32(&mut next, ifd0_next, le);
    out.extend_from_slice(&next);
    out.resize(desc_off, 0);
    out.extend_from_slice(&desc_bytes);
    if has_exif {
        out.resize(uc_off, 0);
        out.extend_from_slice(&uc_bytes);
    }
    put_u32(&mut out[4..8], ifd0_new_off as u32, le);
    if out.len() > 65527 {
        return Err("Description is too long for JPEG EXIF metadata".to_string());
    }
    Ok(out)
}

/// A fresh little-endian TIFF block with just ImageDescription.
fn new_tiff_with_description(text: &str) -> Result<Vec<u8>, String> {
    let mut desc = text.as_bytes().to_vec();
    desc.push(0);
    let ifd0_off = 8u32;
    let table_len = 2 + 12 + 4;
    let desc_off = ifd0_off as usize + table_len;
    let entry = encode_entry(true, 0x010E, 2, desc.len() as u32, &desc, desc_off as u32);
    let mut out = Vec::new();
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&ifd0_off.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&entry);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&desc);
    if out.len() > 65527 {
        return Err("Description is too long for JPEG EXIF metadata".to_string());
    }
    Ok(out)
}

// ---------------- IPTC / Photoshop APP13 ----------------

const PHOTOSHOP_HEADER: &[u8] = b"Photoshop 3.0\0";

/// The IRB data after the Photoshop APP13 header. Standard files use
/// "Photoshop 3.0\0"; the short old form is accepted too.
fn photoshop_data(payload: &[u8]) -> Option<&[u8]> {
    if payload.starts_with(PHOTOSHOP_HEADER) {
        Some(&payload[PHOTOSHOP_HEADER.len()..])
    } else if payload.starts_with(b"Photoshop\0\0") {
        Some(&payload[11..])
    } else {
        None
    }
}

fn new_photoshop_with_iptc(text: &str) -> Result<Vec<u8>, String> {
    let data = rebuild_iptc_block(&[], text)?;
    let mut out = Vec::new();
    out.extend_from_slice(PHOTOSHOP_HEADER);
    append_resource(&mut out, b"8BIM", 0x0404, &data)?;
    Ok(out)
}

fn append_resource(out: &mut Vec<u8>, sig: &[u8], id: u16, data: &[u8]) -> Result<(), String> {
    out.extend_from_slice(sig);
    out.extend_from_slice(&id.to_be_bytes());
    out.push(0);
    out.push(0); // empty Pascal name padded to even length
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
    if out.len() + 2 > 65535 {
        return Err("Description is too long for JPEG IPTC metadata".to_string());
    }
    Ok(())
}

/// Replace IPTC record 2 dataset 120 (Description) in a Photoshop
/// APP13 payload, keeping all other resource blocks and datasets.
fn set_iptc_description(payload: &[u8], text: &str) -> Result<Vec<u8>, String> {
    let data = photoshop_data(payload).ok_or_else(|| "Unsupported Photoshop metadata".to_string())?;
    let header_len = payload.len() - data.len();
    let mut out = Vec::new();
    out.extend_from_slice(PHOTOSHOP_HEADER);
    let mut p = header_len;
    let mut found = false;
    while p + 4 <= payload.len() {
        let sig = &payload[p..p + 4];
        if sig != b"8BIM" && sig != b"PHUT" {
            return Err("Unsupported Photoshop metadata layout".to_string());
        }
        let block_start = p;
        p += 4;
        if p + 2 > payload.len() { return Err("Photoshop metadata is cut short".to_string()); }
        let id = u16::from_be_bytes([payload[p], payload[p + 1]]);
        p += 2;
        if p >= payload.len() { return Err("Photoshop metadata is cut short".to_string()); }
        let name_len = payload[p] as usize;
        let name_total = 1 + name_len;
        let name_padded = if name_total % 2 == 1 { name_total + 1 } else { name_total };
        if p + name_padded + 4 > payload.len() {
            return Err("Photoshop metadata is cut short".to_string());
        }
        p += name_padded;
        let size = get_u32(&payload[p..p + 4], false) as usize;
        p += 4;
        let data_end = p.checked_add(size).ok_or_else(|| "Photoshop metadata is damaged".to_string())?;
        if data_end > payload.len() { return Err("Photoshop metadata is cut short".to_string()); }
        let block_end = data_end + (size % 2);
        if block_end > payload.len() { return Err("Photoshop metadata is cut short".to_string()); }
        if id == 0x0404 {
            let new_data = if !found {
                found = true;
                rebuild_iptc_block(&payload[p..data_end], text)?
            } else {
                rebuild_iptc_block(&payload[p..data_end], "")?
            };
            if !new_data.is_empty() {
                append_resource(&mut out, sig, id, &new_data)?;
            }
        } else {
            out.extend_from_slice(&payload[block_start..block_end]);
        }
        p = block_end;
    }
    if p < payload.len() {
        out.extend_from_slice(&payload[p..]);
    }
    if !found && !text.trim().is_empty() {
        let data = rebuild_iptc_block(&[], text)?;
        append_resource(&mut out, b"8BIM", 0x0404, &data)?;
    }
    if out.len() + 2 > 65535 {
        return Err("Description is too long for JPEG IPTC metadata".to_string());
    }
    Ok(out)
}

fn rebuild_iptc_block(data: &[u8], text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        if data[i] != 0x1C {
            match data[i..].iter().position(|&b| b == 0x1C) {
                Some(at) => { i += at; continue; }
                None => break,
            }
        }
        if i + 5 > data.len() { break; }
        let rec = data[i + 1];
        let ds = data[i + 2];
        let len = u16::from_be_bytes([data[i + 3], data[i + 4]]) as usize;
        let start = i + 5;
        let end = start + len;
        if end > data.len() { break; }
        if !(rec == 2 && ds == 120) {
            out.extend_from_slice(&data[i..end]);
        }
        i = end;
    }
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        let bytes = trimmed.as_bytes();
        if bytes.len() > 65535 {
            return Err("Description is too long for JPEG IPTC metadata".to_string());
        }
        out.extend_from_slice(&[0x1C, 2, 120]);
        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "craft_meta_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_jpeg(path: &Path) {
        image::RgbImage::from_pixel(16, 16, image::Rgb([80, 120, 160]))
            .save(path)
            .expect("create test jpeg");
    }

    #[test]
    fn embedded_description_round_trips_in_jpeg_and_keeps_pixels() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("photo.jpg");
        write_jpeg(&path);
        let before = fs::read(&path).unwrap();

        write_embedded_description(&path, "A lake at sunset.").unwrap();
        assert_eq!(read_embedded_description(&path), "A lake at sunset.");
        let after = fs::read(&path).unwrap();
        assert!(after.len() > before.len());
        // The picture still decodes to the same pixels.
        let a = image::load_from_memory(&before).unwrap().to_rgb8();
        let b = image::load_from_memory(&after).unwrap().to_rgb8();
        assert_eq!(a.dimensions(), b.dimensions());
        assert_eq!(a.as_raw(), b.as_raw());

        // A second edit replaces the description, not joins it.
        write_embedded_description(&path, "A snowy mountain.").unwrap();
        assert_eq!(read_embedded_description(&path), "A snowy mountain.");
        assert_eq!(crate::read_iptc_map(&path).get("iptc:description").map(String::as_str), Some("A snowy mountain."));

        // Clearing removes the visible description.
        write_embedded_description(&path, "").unwrap();
        assert_eq!(read_embedded_description(&path), "");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exif_description_without_iptc_can_be_edited_and_cleared() {
        let dir = temp_dir("exifonly");
        let path = dir.join("photo.jpg");
        write_jpeg(&path);
        // A JPEG with an EXIF ImageDescription but no IPTC block.
        let data = fs::read(&path).unwrap();
        let tiff = new_tiff_with_description("Old EXIF description").unwrap();
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let mut out = vec![0xFF, 0xD8];
        write_segment(&mut out, 0xE1, &payload).unwrap();
        let app0_end = 2usize;
        // Insert after SOI and before the original APP0..SOS bytes.
        out.extend_from_slice(&data[app0_end..]);
        fs::write(&path, &out).unwrap();
        assert_eq!(read_embedded_description(&path), "Old EXIF description");

        write_embedded_description(&path, "New description").unwrap();
        assert_eq!(read_embedded_description(&path), "New description");

        write_embedded_description(&path, "").unwrap();
        assert_eq!(read_embedded_description(&path), "");
        let _ = fs::remove_dir_all(&dir);
    }

    fn tiff_with_exif_ifd(old_comment: &str) -> Vec<u8> {
        let mut uc = b"ASCII\0\0\0".to_vec();
        uc.extend_from_slice(old_comment.as_bytes());
        let ifd0_off = 8usize;
        let exif_off = ifd0_off + 2 + 2 * 12 + 4;
        let uc_off = exif_off + 2 + 12 + 4;
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&(ifd0_off as u32).to_le_bytes());
        // IFD0: Make + ExifIFD pointer.
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&encode_entry(true, 0x010F, 2, 4, b"Cam\0", 0));
        let mut ptr = [0u8; 12];
        put_u16(&mut ptr[0..2], 0x8769, true);
        put_u16(&mut ptr[2..4], 4, true);
        put_u32(&mut ptr[4..8], 1, true);
        put_u32(&mut ptr[8..12], exif_off as u32, true);
        out.extend_from_slice(&ptr);
        out.extend_from_slice(&0u32.to_le_bytes());
        // ExifIFD: UserComment.
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&encode_entry(true, 0x9286, 7, uc.len() as u32, &uc, uc_off as u32));
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&uc);
        out
    }

    #[test]
    fn exif_with_exif_ifd_stays_valid_after_description_edit() {
        let dir = temp_dir("exififd");
        let path = dir.join("photo.jpg");
        write_jpeg(&path);
        let data = fs::read(&path).unwrap();
        let tiff = tiff_with_exif_ifd("Old user comment");
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let mut out = vec![0xFF, 0xD8];
        write_segment(&mut out, 0xE1, &payload).unwrap();
        out.extend_from_slice(&data[2..]);
        fs::write(&path, &out).unwrap();

        write_embedded_description(&path, "New description").unwrap();
        assert_eq!(read_embedded_description(&path), "New description");

        // The rewritten EXIF must be well formed: IFD0 and ExifIFD
        // parse, tags stay sorted, and UserComment is updated.
        let after = fs::read(&path).unwrap();
        let mut i = 2usize;
        let mut tiff_out: Option<Vec<u8>> = None;
        while i + 4 <= after.len() && after[i] == 0xFF {
            let marker = after[i + 1];
            if marker == 0xDA || marker == 0xD9 { break; }
            let len = u16::from_be_bytes([after[i + 2], after[i + 3]]) as usize;
            let seg_end = i + 2 + len;
            let p = &after[i + 4..seg_end];
            if marker == 0xE1 && p.starts_with(b"Exif\0\0") {
                tiff_out = Some(p[6..].to_vec());
                break;
            }
            i = seg_end;
        }
        let t = tiff_out.expect("EXIF segment");
        let ifd0_off = u32::from_le_bytes([t[4], t[5], t[6], t[7]]) as usize;
        let (ifd0, next) = ifd_entries(&t, ifd0_off, true).expect("IFD0 parses");
        assert_eq!(next, 0);
        let tags: Vec<u16> = ifd0.iter().map(|e| entry_tag(e, true)).collect();
        let mut sorted = tags.clone();
        sorted.sort_unstable();
        assert_eq!(tags, sorted);
        assert!(tags.contains(&0x010E) && tags.contains(&0x8769));
        let exif_val = ifd0
            .iter()
            .find(|e| entry_tag(e, true) == 0x8769)
            .and_then(|e| entry_value(&t, e, true))
            .unwrap();
        let exif_off = u32::from_le_bytes([exif_val[0], exif_val[1], exif_val[2], exif_val[3]]) as usize;
        assert!(exif_off < t.len());
        let (exif_entries, _) = ifd_entries(&t, exif_off, true).expect("ExifIFD parses");
        let uc_entry = exif_entries
            .iter()
            .find(|e| entry_tag(e, true) == 0x9286)
            .expect("UserComment kept");
        let uc = entry_value(&t, uc_entry, true).unwrap();
        assert_eq!(&uc[..8], b"ASCII\0\0\0");
        assert_eq!(&uc[8..], b"New description");

        // Clearing must not bring the old comment back.
        write_embedded_description(&path, "").unwrap();
        assert_eq!(read_embedded_description(&path), "");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_jpeg_description_write_is_reported() {
        let dir = temp_dir("png");
        let path = dir.join("photo.png");
        image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3])).save(&path).unwrap();
        assert!(write_embedded_description(&path, "text").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
