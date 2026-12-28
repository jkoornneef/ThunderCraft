//! Bulk-Photo-Descriptor sidecar descriptions.
//!
//! The person's other tool (github.com/jkoornneef/Bulk-Photo-Descriptor)
//! writes one plain-text file next to every photo it describes:
//! `IMG_0001.jpg` gets `IMG_0001.txt`. The first line(s) may carry
//! quality tags — `**Blurry Photo**-9 **Subjectless Photo**-7` —
//! where the number (5–10) is how sure the descriptor is that the
//! photo is a reject; good photos get no tag at all.
//!
//! This module owns everything about those files:
//! - finding/reading the sidecar that belongs to a photo
//!   (same file stem, `.txt` only — `.md` files are left out:
//!   the descriptor does not write them and they may get too big),
//! - parsing the leading quality tags into the blurry / subjectless
//!   scores stored in the cache database (the tag block only — a
//!   body sentence merely mentioning "blurry" never flags a photo,
//!   and a tag contradicting the body, as in the person's church
//!   sample, is kept as scored while the body stays searchable),
//! - deciding whether a text file is a photo's description (and so
//!   hidden from folder listings instead of shown as its own item),
//! - keeping sidecars with their photo through copy / move /
//!   rename / delete / duplicate,
//! - matching the Search box against names, descriptions and the
//!   `blurry` / `subjectless` quality scores.
//!
//! The stored description text is the sidecar's full text (tags
//! included, so every word stays searchable); [`parse_description`]
//! derives the clean body shown in the viewer from it.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// Sidecar extensions: only `.txt`. The descriptor writes `.txt`
/// beside each photo; `.md` files are deliberately left out (the
/// person decided this — the descriptor does not generate them
/// and they may get too big), so a `.md` file is an ordinary file
/// of its own: never read as a description, never hidden, and
/// never carried along with its would-be photo.
pub const SIDECAR_EXTS: [&str; 1] = ["txt"];

/// At most this much of a sidecar is read (the tag block is at the
/// very top, so a huge text file still parses).
const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

/// A parsed description: the quality scores from the leading tag
/// block (None = not tagged) and the body with the tags removed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedDescription {
    pub blurry: Option<i64>,
    pub subjectless: Option<i64>,
    pub body: String,
}

/// One photo's sidecar as read from disk: where it is, its full text,
/// the scores its tags carry, and the stamp (modified nanoseconds +
/// size) the cache freshness check compares against.
#[derive(Clone, Debug)]
pub struct SidecarInfo {
    pub path: PathBuf,
    pub text: String,
    pub blurry: Option<i64>,
    pub subjectless: Option<i64>,
    pub modified_nanos: i64,
    pub size: i64,
}

impl SidecarInfo {
    /// The description with its leading tag line(s) removed — what
    /// the viewer shows under the Blurry/Subjectless badges.
    pub fn clean_text(&self) -> String {
        parse_description(&self.text).body
    }
}

fn file_stamp(path: &Path) -> (i64, i64) {
    match fs::metadata(path) {
        Ok(m) => {
            let nanos = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            (nanos, m.len().min(i64::MAX as u64) as i64)
        }
        Err(_) => (0, 0),
    }
}

/// The sidecar path for `image` with extension `ext`
/// (`IMG_0001.jpg` + `txt` → `IMG_0001.txt`; a dotted stem such as
/// the descriptor's `IMG_0001.blurry.jpg` keeps its dots).
pub fn sidecar_path_for(image: &Path, ext: &str) -> PathBuf {
    image.with_extension(ext)
}

/// Every sidecar file that exists for `image` (the one `.txt`).
pub fn existing_sidecars(image: &Path) -> Vec<PathBuf> {
    SIDECAR_EXTS
        .iter()
        .filter_map(|ext| {
            let p = sidecar_path_for(image, ext);
            if p.is_file() && p != image {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

/// The sidecar for `image` (its same-stem `.txt`), if there is one.
pub fn find_sidecar(image: &Path) -> Option<PathBuf> {
    existing_sidecars(image).into_iter().next()
}

/// Which place the description shown for a photo comes from: its
/// sidecar (when one is readable), else the image's own embedded
/// metadata, else nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptionSource {
    Sidecar,
    Embedded,
    None,
}

/// The embedded IPTC/EXIF description from a photo's metadata map —
/// the same key order the listing and cache use (`iptc:description`,
/// then EXIF Image Description, then EXIF User Comment).
pub fn embedded_description_from_meta(meta: &std::collections::HashMap<String, String>) -> String {
    ["iptc:description", "exif:image description", "exif:user comment"]
        .iter()
        .filter_map(|k| meta.get(*k))
        .find(|v| !v.trim().is_empty())
        .cloned()
        .unwrap_or_default()
}

/// Which source the shown description comes from. The sidecar wins
/// when it has text (the same rule the listing uses); otherwise the
/// embedded description is shown when it is not empty.
pub fn description_source(image: &Path) -> DescriptionSource {
    if read_sidecar(image).is_some() {
        return DescriptionSource::Sidecar;
    }
    if !crate::photo_metadata::read_embedded_description(image).trim().is_empty() {
        return DescriptionSource::Embedded;
    }
    DescriptionSource::None
}

/// Replace only the description body in `original`, keeping its
/// leading quality-tag block (for example `**Blurry Photo**-9`)
/// intact so the blurry/subjectless scores do not change on an edit.
pub fn replace_description_body(original: &str, new_body: &str) -> String {
    let text = original.trim_start_matches('\u{feff}');
    let lines: Vec<&str> = text.lines().collect();
    let mut body_start = lines.len();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty() { continue; }
        if scan_tag_line(t).is_none() {
            body_start = i;
            break;
        }
    }
    let prefix = lines[..body_start].join("\n").trim().to_string();
    let body = new_body.trim();
    match (prefix.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{}\n", body),
        (false, true) => format!("{}\n", prefix),
        (false, false) => format!("{}\n\n{}\n", prefix, body),
    }
}

/// Save an edited description body as the photo's `.txt` sidecar,
/// keeping any leading quality tags already in that sidecar. An empty
/// result removes the sidecar file; an empty body with no sidecar
/// does nothing.
pub fn save_sidecar_body(image: &Path, new_body: &str) -> Result<(), String> {
    let target = find_sidecar(image).unwrap_or_else(|| sidecar_path_for(image, "txt"));
    let original = fs::read_to_string(&target).unwrap_or_default();
    let combined = replace_description_body(&original, new_body);
    if combined.trim().is_empty() {
        if target.exists() {
            fs::remove_file(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        }
        return Ok(());
    }
    fs::write(&target, combined).map_err(|e| format!("{}: {e}", target.display()))
}

/// Save an edited description body into the image's own metadata,
/// keeping any leading quality tags already in the embedded text.
pub fn save_embedded_body(image: &Path, new_body: &str) -> Result<(), String> {
    let original = crate::photo_metadata::read_embedded_description(image);
    let combined = replace_description_body(&original, new_body);
    crate::photo_metadata::write_embedded_description(image, combined.trim())
}

/// Copy a photo's embedded description into its `.txt` sidecar.
/// Returns `Ok(false)` when the photo has no embedded description or
/// already has a sidecar (existing sidecar text is never replaced).
pub fn extract_to_sidecar(image: &Path) -> Result<bool, String> {
    if find_sidecar(image).is_some() { return Ok(false); }
    let embedded = crate::photo_metadata::read_embedded_description(image);
    let text = embedded.trim();
    if text.is_empty() { return Ok(false); }
    let target = sidecar_path_for(image, "txt");
    fs::write(&target, format!("{}\n", text)).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok(true)
}

/// Write a photo's sidecar description into the image's own metadata.
/// Returns `Ok(false)` when the photo has no readable sidecar.
pub fn push_sidecar_to_image(image: &Path) -> Result<bool, String> {
    let Some(sidecar) = read_sidecar(image) else { return Ok(false); };
    crate::photo_metadata::write_embedded_description(image, sidecar.text.trim())?;
    Ok(true)
}

/// Read and parse the sidecar belonging to `image`, if any.
pub fn read_sidecar(image: &Path) -> Option<SidecarInfo> {
    find_sidecar(image).and_then(|p| read_sidecar_at(&p))
}

/// Read and parse one specific sidecar file.
pub fn read_sidecar_at(path: &Path) -> Option<SidecarInfo> {
    let mut buf = Vec::new();
    let f = fs::File::open(path).ok()?;
    let _ = f.take(MAX_SIDECAR_BYTES).read_to_end(&mut buf);
    if buf.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&buf)
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string();
    if text.is_empty() {
        return None;
    }
    let parsed = parse_description(&text);
    let (modified_nanos, size) = file_stamp(path);
    Some(SidecarInfo {
        path: path.to_path_buf(),
        text,
        blurry: parsed.blurry,
        subjectless: parsed.subjectless,
        modified_nanos,
        size,
    })
}

/// True when `path` is a description-shaped file (`.txt` only).
pub fn is_sidecar_name(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()).map(|s| s.to_lowercase()).as_deref(),
        Some("txt")
    )
}

/// The lower-cased file stem a sidecar belongs to (`IMG_0001.txt`
/// → `img_0001`), for matching text files against the photos in
/// the same folder regardless of case.
pub fn sidecar_stem_key(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// True when `path` is the description of a photo in the same
/// folder — i.e. a `.txt` whose stem matches one of
/// `image_stems` (lower-cased stems) — and should therefore be
/// hidden rather than shown as a file of its own. A folder-level
/// `context.txt` (the descriptor's per-folder context file) has
/// no photo with that stem, so it is never hidden by this rule.
pub fn is_description_of(path: &Path, image_stems: &std::collections::HashSet<String>) -> bool {
    is_sidecar_name(path) && image_stems.contains(&sidecar_stem_key(path))
}

/// Parse the leading quality-tag block of a description.
///
/// Tag lines look like `**Blurry Photo**-9`, `**Subjectless Photo.**-7`,
/// `Subjectless Photo-9` or `Blurry Photo: 8`, one or two per line,
/// possibly spread over the first lines (the person's lake sample
/// puts the second tag on its own line after a blank line). Only
/// lines made of nothing but tags count; the first line with real
/// words ends the block, and everything from there on is the body.
pub fn parse_description(text: &str) -> ParsedDescription {
    let text = text.trim_start_matches('\u{feff}');
    let mut blurry: Option<i64> = None;
    let mut subjectless: Option<i64> = None;
    let lines: Vec<&str> = text.lines().collect();
    let mut body_start = lines.len();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        match scan_tag_line(t) {
            Some((b, s)) => {
                if blurry.is_none() {
                    blurry = b;
                }
                if subjectless.is_none() {
                    subjectless = s;
                }
            }
            None => {
                body_start = i;
                break;
            }
        }
    }
    let body = lines[body_start..].join("\n").trim().to_string();
    ParsedDescription {
        blurry,
        subjectless,
        body,
    }
}

/// If `line` consists solely of quality tags (plus markdown bold
/// markers and separators), return their scores; otherwise None.
fn scan_tag_line(line: &str) -> Option<(Option<i64>, Option<i64>)> {
    let lower = line.to_lowercase();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut blurry: Option<i64> = None;
    let mut subjectless: Option<i64> = None;
    for (phrase, is_blurry) in [("blurry photo", true), ("subjectless photo", false)] {
        let mut from = 0usize;
        while let Some(at) = lower[from..].find(phrase) {
            let start = from + at;
            let end = tag_span_end(&lower, start + phrase.len());
            let score = tag_score(&lower, start + phrase.len(), end);
            if is_blurry {
                if blurry.is_none() {
                    blurry = Some(score);
                }
            } else if subjectless.is_none() {
                subjectless = Some(score);
            }
            spans.push((start, end));
            from = end;
        }
    }
    if spans.is_empty() {
        return None;
    }
    // Whatever is left once the tags are lifted out must be only
    // spacing / bold markers / separators — real words mean this
    // is body text that merely mentions a tag phrase.
    let mut residual = String::new();
    let mut pos = 0usize;
    let mut sorted = spans.clone();
    sorted.sort_unstable();
    for (s, e) in sorted {
        if s > pos {
            residual.push_str(&lower[pos..s]);
        }
        pos = pos.max(e);
    }
    if pos < lower.len() {
        residual.push_str(&lower[pos..]);
    }
    if residual
        .chars()
        .all(|c| c.is_whitespace() || matches!(c, '*' | '-' | ':' | '.' | '=' | '/' | '(' | ')'))
    {
        Some((blurry, subjectless))
    } else {
        None
    }
}

/// The byte index just past a tag's optional score: skip spacing,
/// bold markers and separators (`**`, `-`, `:`, `.`), then an
/// optional number and an optional `/10`.
fn tag_span_end(lower: &str, mut i: usize) -> usize {
    let bytes = lower.as_bytes();
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'*' | b'-' | b':' | b'.' | b'=' | b'/') {
        // Stop before a '/' that introduces nothing numeric-looking
        // is unnecessary: a tag line has nothing else in it.
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > digits_start {
        // Optional "/10" denominator, consumed as part of the tag.
        let mut j = i;
        if j < bytes.len() && bytes[j] == b'/' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                i = j;
            }
        }
    }
    i
}

/// The score inside a tag span (0 = tagged, no number stated;
/// otherwise clamped to the descriptor's 1–10 scale).
fn tag_score(lower: &str, from: usize, to: usize) -> i64 {
    let digits: String = lower[from..to].chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return 0;
    }
    // A "/10" denominator contributes its own digits after the
    // score's; the score is the run before any '/'.
    let head = lower[from..to].split('/').next().unwrap_or("");
    let head_digits: String = head.chars().filter(|c| c.is_ascii_digit()).collect();
    match head_digits.parse::<i64>() {
        Ok(n) if n > 0 => n.min(10),
        _ => 0,
    }
}

/// The quality badges to actually show, honouring the person's
/// Settings choices: `show_blurry` / `show_subjectless` turn each
/// kind of nudge on or off. Turning a nudge off hides only the
/// badge — the scores are still stored and still searchable, and
/// the description text itself is unaffected.
pub fn visible_quality_badges(
    blurry: Option<i64>,
    subjectless: Option<i64>,
    show_blurry: bool,
    show_subjectless: bool,
) -> Vec<(String, bool)> {
    quality_badges(
        if show_blurry { blurry } else { None },
        if show_subjectless { subjectless } else { None },
    )
}

/// Badge labels for a photo's quality tags — ("Blurry 9", true),
/// ("Subjectless 7", false) — in display order. A tagged score of
/// 0 (tag present, no number) shows without a number.
pub fn quality_badges(blurry: Option<i64>, subjectless: Option<i64>) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    if let Some(s) = blurry {
        out.push((if s > 0 { format!("Blurry {}", s) } else { "Blurry".to_string() }, true));
    }
    if let Some(s) = subjectless {
        out.push((
            if s > 0 { format!("Subjectless {}", s) } else { "Subjectless".to_string() },
            false,
        ));
    }
    out
}

/// The (source, destination) sidecar pairs that belong to copying
/// or moving `src_image` to `dst_image`: the existing `.txt`
/// sidecar of the source, aimed at the destination's stem. A pair
/// whose destination is the source itself (same folder, same stem,
/// different photo extension — e.g. converting JPG→PNG in place)
/// is skipped: the sidecar already sits beside the result.
pub fn companion_pairs(src_image: &Path, dst_image: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for src in existing_sidecars(src_image) {
        let ext = src
            .extension()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let dst = sidecar_path_for(dst_image, &ext);
        if dst != src {
            out.push((src, dst));
        }
    }
    out
}

/// Copy every sidecar of `src_image` beside `dst_image`.
/// Returns how many were copied.
pub fn copy_companions(src_image: &Path, dst_image: &Path) -> usize {
    let mut n = 0;
    for (src, dst) in companion_pairs(src_image, dst_image) {
        if fs::copy(&src, &dst).is_ok() {
            n += 1;
        }
    }
    n
}

/// Move every sidecar of `src_image` beside `dst_image`.
/// Returns how many were moved.
pub fn move_companions(src_image: &Path, dst_image: &Path) -> usize {
    let mut n = 0;
    for (src, dst) in companion_pairs(src_image, dst_image) {
        if move_one(&src, &dst) {
            n += 1;
        }
    }
    n
}

/// Rename/copy-then-remove for one file (the app's own move rule:
/// a straight rename, falling back across drives).
fn move_one(src: &Path, dst: &Path) -> bool {
    if fs::rename(src, dst).is_ok() {
        return true;
    }
    if fs::copy(src, dst).is_ok() {
        let _ = fs::remove_file(src);
        true
    } else {
        false
    }
}

/// A score threshold written after a search keyword, as in
/// `blurry:8`, `blurry>=8` or `blurry8+` (no number = any score).
/// Returns the minimum score the word asks for.
fn threshold_after<'a>(word: &'a str, keyword: &str) -> Option<i64> {
    let rest = word.strip_prefix(keyword)?;
    let rest = rest
        .trim_start_matches(|c| matches!(c, ':' | '>' | '=' | '-' | '<'))
        .trim_end_matches('+');
    if rest.is_empty() {
        Some(0)
    } else {
        rest.parse::<i64>().ok()
    }
}

/// Does this photo match the Search box text? Every word must
/// match: quality words (`blurry`, `blurry:8`, `subjectless`,
/// `has-description`) test the stored scores/description,
/// skin-tone words (`deep-skin`) pass here and are tested by the
/// caller against the face database, and any
/// other word must appear in the file name or the description
/// (the descriptor's words — "church", "Snowbirds", "KEEPER" —
/// are searchable exactly like the person's other searches,
/// with the single-word name search behaving as before).
pub fn matches_query(
    name: &str,
    description: &str,
    blurry: Option<i64>,
    subjectless: Option<i64>,
    query: &str,
) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    let haystack = format!("{} {}", name, description).to_lowercase();
    for word in q.split_whitespace() {
        // Skin-tone words (`deep-skin` = brown-or-deep skin tone
        // as measured on a detected face) pass the text stage
        // here; the caller applies the real test against the
        // face database (see ImageApp::visible_indices), because
        // names/descriptions carry no tones. The words name the
        // visible tone only — never a race or nationality.
        if crate::faces::skin_tone_bands_for_query_word(word).is_some() {
            continue;
        }
        if word == "has-description" || word == "described" {
            if description.trim().is_empty() {
                return false;
            }
            continue;
        }
        if let Some(min) = threshold_after(word, "blurry") {
            match blurry {
                Some(s) if s >= min => continue,
                _ => return false,
            }
        }
        if let Some(min) = threshold_after(word, "subjectless").or_else(|| threshold_after(word, "nosubject")) {
            match subjectless {
                Some(s) if s >= min => continue,
                _ => return false,
            }
        }
        if !haystack.contains(word) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    // The person's four sample descriptions, verbatim.

    const PERSON_BLURRY: &str = "**Blurry Photo**-9\n\nThis image shows a person seated in a chair with what appears to be a camera or some kind of device strapped to their head, possibly for filming purposes. The individual is not clearly identifiable due to the blurriness of the photo. There is no visible text or distinctive objects that can provide additional context. The setting looks like a casual, indoor environment, possibly a film set or a space designed for recording or filming. There are no recognizable landmarks or significant details that would make the location identifiable. The image is soft and shows camera shake or motion blur, which is why it is tagged as a \"Blurry Photo.\"";

    const CHURCH_TAGGED_KEEPER: &str = "**Blurry Photo**-7 **Subjectless Photo**-7\n\nThe photograph is a KEEPER.\n\nThe image shows an interior church, likely a chapel or a part of a larger church, with rows of wooden pews on either side of a central aisle. The pews are arranged in neatly spaced rows and are adorned with white ribbons tied around them. The altar is not visible in the photograph, suggesting that the focus is on the seating area rather than the religious ceremonial space.\n\nThere is no text visible in the image.\n\nThe environment suggests an indoor setting, specifically a place of worship. The presence of the ribbons on the pews indicates a special event, most likely a wedding ceremony, as suggested by the context provided. The ribbons are a common decorative element used for such occasions to mark off the seating areas for the wedding party and guests.\n\nThe photograph is a color photograph, and the lighting is natural, implying that the photo was taken during the day. The overall quality of the image is clear and sharp, capturing the details of the pews and the neatness of the arrangement.";

    const JETS_NORMAL: &str = "The image captures a breathtaking aerial display by the Snowbirds, a renowned aerobatic team. Nine Red Arrows jets, painted in a striking combination of red, white, and blue, are seen flying in formation against the backdrop of a clear blue sky. The precision and synchronicity of their flight path is a testament to their exceptional skill and training. This moment encapsulates the thrill and excitement of their performance.";

    const LAKE_BLURRY_SUBJECTLESS: &str = "**Blurry Photo**-9\n\nSubjectless Photo-9\n\nThe image is taken from the shore of a lake or sea, capturing a sandy beach that gently slopes into the water. The sky is overcast with gray, cloudy hues, suggesting an overcast day or possibly early morning or late evening light. The water appears calm, with small ripples indicating a light breeze or a gentle lapping at the shore. The horizon is not visible in the image. There are no people, animals, or vehicles discernible in the photo, and no text or distinctive landmarks are present. The image has a naturalistic quality, capturing a serene and undisturbed landscape. The absence of any identifiable subjects or distinctive features makes this a \"subjectless\" photo, and the motion blur is evident, tagging it as \"blurry.\"";

    #[test]
    fn the_four_samples_parse_to_their_scores() {
        let p = parse_description(PERSON_BLURRY);
        assert_eq!(p.blurry, Some(9));
        assert_eq!(p.subjectless, None);
        assert!(p.body.starts_with("This image shows a person seated"));

        let c = parse_description(CHURCH_TAGGED_KEEPER);
        assert_eq!(c.blurry, Some(7));
        assert_eq!(c.subjectless, Some(7));
        assert!(c.body.starts_with("The photograph is a KEEPER."));

        let j = parse_description(JETS_NORMAL);
        assert_eq!(j.blurry, None);
        assert_eq!(j.subjectless, None);
        assert!(j.body.starts_with("The image captures a breathtaking aerial display by the Snowbirds"));

        // The lake sample's subjectless tag sits on its own line,
        // unbolded, after a blank line — still part of the block.
        let l = parse_description(LAKE_BLURRY_SUBJECTLESS);
        assert_eq!(l.blurry, Some(9));
        assert_eq!(l.subjectless, Some(9));
        assert!(l.body.starts_with("The image is taken from the shore of a lake"));
    }

    #[test]
    fn tag_wording_variants_parse() {
        let p = parse_description("Blurry Photo: 8\n\nA soft shot.");
        assert_eq!(p.blurry, Some(8));
        assert_eq!(p.body, "A soft shot.");

        let p = parse_description("**Subjectless Photo.**-10\n\nNothing here.");
        assert_eq!(p.subjectless, Some(10));
        assert_eq!(p.blurry, None);

        let p = parse_description("**Blurry Photo**-8/10\n\nSoft.");
        assert_eq!(p.blurry, Some(8));

        // A bare tag with no number still flags the photo.
        let p = parse_description("**Blurry Photo**\n\nSoft.");
        assert_eq!(p.blurry, Some(0));
    }

    #[test]
    fn body_mentions_do_not_flag_a_photo() {
        // "blurry" inside a sentence is prose, not a tag — only
        // the leading tag block fills the score fields.
        let p = parse_description("A sharp photo of a blurry-background portrait. The subjectless photo debate aside, she smiled.");
        assert_eq!(p.blurry, None);
        assert_eq!(p.subjectless, None);
        assert!(p.body.starts_with("A sharp photo"));
    }

    #[test]
    fn badges_label_the_scores() {
        assert_eq!(
            quality_badges(Some(9), Some(7)),
            vec![
                ("Blurry 9".to_string(), true),
                ("Subjectless 7".to_string(), false)
            ]
        );
        assert!(quality_badges(None, None).is_empty());
        assert_eq!(quality_badges(Some(0), None), vec![("Blurry".to_string(), true)]);

        // The Settings switches hide each nudge independently.
        assert_eq!(
            visible_quality_badges(Some(9), Some(7), true, true),
            quality_badges(Some(9), Some(7))
        );
        assert_eq!(
            visible_quality_badges(Some(9), Some(7), false, true),
            vec![("Subjectless 7".to_string(), false)]
        );
        assert_eq!(
            visible_quality_badges(Some(9), Some(7), true, false),
            vec![("Blurry 9".to_string(), true)]
        );
        assert!(visible_quality_badges(Some(9), Some(7), false, false).is_empty());
    }

    #[test]
    fn md_sidecars_do_not_count() {
        // The person decided .md files are out: a same-stem .md is
        // not a description — it is not read, not hidden, and does
        // not travel with the photo. Only the .txt counts.
        let dir = temp_dir("mdout");
        let img = dir.join("IMG_0001.jpg");
        fs::write(&img, b"photo").unwrap();
        fs::write(dir.join("IMG_0001.md"), "**Blurry Photo**-9\n\nSoft.").unwrap();

        assert!(find_sidecar(&img).is_none(), ".md is not read as a description");
        assert!(read_sidecar(&img).is_none());
        let stems: std::collections::HashSet<String> = ["img_0001".to_string()].into_iter().collect();
        assert!(!is_description_of(&dir.join("IMG_0001.md"), &stems), ".md is not hidden");
        assert!(!is_sidecar_name(&dir.join("IMG_0001.md")));

        // Beside a real .txt, the .txt is the description and the
        // .md stays behind on copy.
        fs::write(dir.join("IMG_0001.txt"), JETS_NORMAL).unwrap();
        let info = read_sidecar(&img).expect("txt sidecar read");
        assert!(info.text.contains("Snowbirds"));
        let dst = dir.join("elsewhere.jpg");
        assert_eq!(copy_companions(&img, &dst), 1, "only the .txt travels");
        assert!(dir.join("elsewhere.txt").exists());
        assert!(!dir.join("elsewhere.md").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_matches_names_descriptions_and_scores() {
        let church = ("IMG_0001.jpg", CHURCH_TAGGED_KEEPER, Some(7), Some(7));
        let jets = ("IMG_0002.jpg", JETS_NORMAL, None, None);
        let lake = ("IMG_0003.jpg", LAKE_BLURRY_SUBJECTLESS, Some(9), Some(9));

        // Plain words find their way into the description text.
        assert!(matches_query(church.0, church.1, church.2, church.3, "church pews"));
        assert!(matches_query(church.0, church.1, church.2, church.3, "keeper"));
        assert!(matches_query(jets.0, jets.1, jets.2, jets.3, "snowbirds"));
        assert!(!matches_query(jets.0, jets.1, jets.2, jets.3, "church"));

        // The quality words test the stored scores.
        assert!(matches_query(church.0, church.1, church.2, church.3, "blurry"));
        assert!(!matches_query(church.0, church.1, church.2, church.3, "blurry:8"));
        assert!(matches_query(lake.0, lake.1, lake.2, lake.3, "subjectless:9"));
        assert!(matches_query(lake.0, lake.1, lake.2, lake.3, "blurry>=9"));
        assert!(!matches_query(jets.0, jets.1, jets.2, jets.3, "blurry"));
        assert!(!matches_query(jets.0, jets.1, jets.2, jets.3, "subjectless"));

        // Skin-tone words pass the text stage (the caller tests
        // the measured face tones in its face database).
        assert!(matches_query(jets.0, jets.1, jets.2, jets.3, "deep-skin"));
        assert!(!matches_query(jets.0, jets.1, jets.2, jets.3, "church deep-skin"));

        // Name search behaves as before, and described-only works.
        assert!(matches_query(church.0, church.1, church.2, church.3, "img_0001"));
        assert!(matches_query(jets.0, jets.1, jets.2, jets.3, "has-description"));
        assert!(!matches_query(jets.0, "", None, None, "has-description"));
        assert!(matches_query(jets.0, jets.1, jets.2, jets.3, ""));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "craft_desc_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn sidecar_is_found_read_and_hidden() {
        let dir = temp_dir("find");
        let img = dir.join("IMG_0001.jpg");
        fs::write(&img, b"not really a photo").unwrap();
        fs::write(dir.join("IMG_0001.txt"), PERSON_BLURRY).unwrap();
        fs::write(dir.join("context.txt"), "folder context").unwrap();
        fs::write(dir.join("notes.txt"), "unrelated").unwrap();

        let info = read_sidecar(&img).expect("sidecar read");
        assert_eq!(info.blurry, Some(9));
        assert_eq!(info.subjectless, None);
        assert!(info.text.contains("person seated"));
        assert!(info.clean_text().starts_with("This image shows"));

        let stems: std::collections::HashSet<String> = ["img_0001".to_string()].into_iter().collect();
        assert!(is_description_of(&dir.join("IMG_0001.txt"), &stems));
        assert!(!is_description_of(&dir.join("context.txt"), &stems));
        assert!(!is_description_of(&dir.join("notes.txt"), &stems));
        assert!(!is_description_of(&img, &stems));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn users_named_files_match_by_exact_stem() {
        // The person's own files, named 2026-12-07: the .txt stem
        // is the photo's stem, whatever the photo's extension or
        // case — `IMG00033.txt` describes `IMG00033.jpg` (the
        // blurry, subjectless lake shore), `DSC_0020.txt` the
        // Snowbirds, and `Document_20260321_0014.txt` the man
        // sitting in a chair.
        let dir = temp_dir("named");
        for photo in ["IMG00033.jpg", "DSC_0020.JPG", "Document_20260321_0014.png"] {
            fs::write(dir.join(photo), b"photo").unwrap();
        }
        fs::write(dir.join("IMG00033.txt"), LAKE_BLURRY_SUBJECTLESS).unwrap();
        fs::write(dir.join("DSC_0020.txt"), JETS_NORMAL).unwrap();
        fs::write(dir.join("Document_20260321_0014.txt"), PERSON_BLURRY).unwrap();

        let lake = read_sidecar(&dir.join("IMG00033.jpg")).expect("lake sidecar");
        assert_eq!((lake.blurry, lake.subjectless), (Some(9), Some(9)));
        assert!(lake.text.contains("sandy beach that gently slopes"));

        let jets = read_sidecar(&dir.join("DSC_0020.JPG")).expect("snowbirds sidecar");
        assert_eq!((jets.blurry, jets.subjectless), (None, None));
        assert!(jets.text.contains("Snowbirds"));

        let man = read_sidecar(&dir.join("Document_20260321_0014.png")).expect("chair sidecar");
        assert_eq!((man.blurry, man.subjectless), (Some(9), None));
        assert!(man.text.contains("person seated in a chair"));

        // All three .txt files hide beside their photos; none of
        // them attaches to a different stem.
        let stems: std::collections::HashSet<String> = ["IMG00033.jpg", "DSC_0020.JPG", "Document_20260321_0014.png"]
            .iter()
            .map(|n| sidecar_stem_key(&dir.join(n)))
            .collect();
        for txt in ["IMG00033.txt", "DSC_0020.txt", "Document_20260321_0014.txt"] {
            assert!(is_description_of(&dir.join(txt), &stems), "{txt} hidden");
        }
        assert!(!is_description_of(&dir.join("DSC_0021.txt"), &stems));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn companions_follow_copy_move_and_delete() {
        let dir = temp_dir("companions");
        let src_dir = dir.join("src");
        let dst_dir = dir.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let img = src_dir.join("IMG_0001.jpg");
        fs::write(&img, b"photo").unwrap();
        fs::write(src_dir.join("IMG_0001.txt"), LAKE_BLURRY_SUBJECTLESS).unwrap();
        // A same-stem .md is not a description (the person left
        // .md files out): it stays where it is at every step.
        fs::write(src_dir.join("IMG_0001.md"), "# extra notes").unwrap();

        // Copy to a new name (and new format): the .txt follows
        // the destination stem, the source stays put, and the .md
        // is left behind.
        let copied = dst_dir.join("IMG_0002.png");
        assert_eq!(copy_companions(&img, &copied), 1);
        assert!(dst_dir.join("IMG_0002.txt").exists());
        assert!(!dst_dir.join("IMG_0002.md").exists());
        assert!(src_dir.join("IMG_0001.txt").exists());
        assert!(src_dir.join("IMG_0001.md").exists());

        // Move: the .txt leaves the source folder with the photo.
        let moved = dst_dir.join("IMG_0003.jpg");
        assert_eq!(move_companions(&img, &moved), 1);
        assert!(dst_dir.join("IMG_0003.txt").exists());
        assert!(!src_dir.join("IMG_0001.txt").exists());
        assert!(src_dir.join("IMG_0001.md").exists(), ".md never travels");

        // Same-stem destination (JPG→PNG in place): the sidecar
        // already sits beside the result, so no pairs at all.
        let img2 = dir.join("A.jpg");
        fs::write(&img2, b"photo").unwrap();
        fs::write(dir.join("A.txt"), JETS_NORMAL).unwrap();
        assert!(companion_pairs(&img2, &dir.join("A.png")).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_keeps_tags_and_extract_and_push_round_trip() {
        let dir = temp_dir("edit");
        let img = dir.join("photo.jpg");
        image::RgbImage::from_pixel(16, 16, image::Rgb([90, 140, 190]))
            .save(&img)
            .expect("create test jpeg");

        // Editing a sidecar keeps its quality tags and scores.
        fs::write(
            dir.join("photo.txt"),
            "**Blurry Photo**-9\n\nOld body text.",
        )
        .unwrap();
        assert_eq!(description_source(&img), DescriptionSource::Sidecar);
        save_sidecar_body(&img, "New body text.").unwrap();
        let info = read_sidecar(&img).expect("sidecar still there");
        assert_eq!(info.blurry, Some(9), "tag kept");
        assert_eq!(info.clean_text(), "New body text.");
        assert!(info.text.contains("**Blurry Photo**-9"));

        // Push the sidecar into the image, then extract back from an
        // image with embedded text but no sidecar.
        assert!(push_sidecar_to_image(&img).unwrap());
        assert_eq!(
            crate::photo_metadata::read_embedded_description(&img),
            "**Blurry Photo**-9\n\nNew body text."
        );
        fs::remove_file(dir.join("photo.txt")).unwrap();
        assert_eq!(description_source(&img), DescriptionSource::Embedded);
        assert!(extract_to_sidecar(&img).unwrap(), "sidecar written");
        assert_eq!(
            read_sidecar(&img).expect("extracted sidecar").clean_text(),
            "New body text."
        );
        assert!(!extract_to_sidecar(&img).unwrap(), "existing sidecar not replaced");

        // Editing embedded text keeps its tags too; clearing an
        // undescribed photo leaves no sidecar.
        fs::remove_file(dir.join("photo.txt")).unwrap();
        save_embedded_body(&img, "Edited in the image.").unwrap();
        assert_eq!(
            crate::photo_metadata::read_embedded_description(&img),
            "**Blurry Photo**-9\n\nEdited in the image."
        );
        let empty = dir.join("empty.jpg");
        image::RgbImage::from_pixel(8, 8, image::Rgb([1, 1, 1])).save(&empty).unwrap();
        assert_eq!(description_source(&empty), DescriptionSource::None);
        save_sidecar_body(&empty, "   ").unwrap();
        assert!(find_sidecar(&empty).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
