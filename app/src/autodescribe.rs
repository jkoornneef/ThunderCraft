//! Auto Describe: recognise the known faces in a photo and ask a
//! vision model (local Ollama, or any OpenAI-compatible endpoint
//! the person configures) to describe it, writing the answer to
//! the `<stem>.txt` sidecar beside the photo — the same file the
//! Bulk-Photo-Descriptor script writes, which `descriptions.rs`
//! already reads as the photo's description.
//!
//! The flow mirrors that script, adapted to this app's own face
//! database:
//! - Folder runs work two steps per photo: (1) faces — detect and
//!   store any photo the face database has not seen yet (photos
//!   already recognised are not rescanned), then name only the
//!   faces that match a person already in the database with HIGH
//!   confidence (`FaceStore::recognized_faces_for_image`);
//!   (2) describe — one model call per photo. A photo that already
//!   has a `.txt` description is skipped entirely.
//! - Single-photo runs assume the faces are already recognised:
//!   step 1 is just the lookup, no detection.
//! - The prompt carries the photo's full path (folder names often
//!   say where/when it was taken), the folder's `context.md` /
//!   `context.txt` when there is one, and the recognised faces as
//!   JSON with pixel boxes, so the model uses the real names.
//! - The model's answer is normalised so any quality tags land on
//!   the first line in the canonical `**Blurry Photo**-8` form
//!   (scores 5–10 only; good photos get no tag) — the form
//!   `descriptions.rs` parses into the blurry/subjectless scores.
//! - The sidecar is written beside the photo (via a `.tmp` file
//!   renamed into place, so an interrupted run never leaves an
//!   empty `.txt` that would look "already described"). Writing
//!   the file IS the record: the photo cache picks the new
//!   description up from the sidecar's stamp on the next folder
//!   load, so a lost database only means re-applying the stamps —
//!   the descriptions survive in the `.txt` files themselves.
//!
//! Everything runs on one worker thread (`spawn_describe`): the
//! model call can take several seconds per photo, so the window
//! must stay responsive and the progress modal paints from the
//! events the worker sends. Cancelling sets a flag the worker
//! checks between photos; the photo in hand finishes first (its
//! description is kept), then the run stops.

use crate::automation::{jnum, jobj, jstr, parse_json, Json};
use crate::descriptions;
use crate::faces::{FaceSettings, FaceStore};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

// ---------------- settings ----------------

/// Where the describe requests go. Persisted by the app settings
/// file (main.rs); the OpenAI key falls back to the
/// `OPENAI_API_KEY` environment variable when the field is blank,
/// like the descriptor script.
#[derive(Clone, Debug, PartialEq)]
pub struct DescribeSettings {
    /// false = local Ollama (`/api/chat` shape), true = an
    /// OpenAI-compatible chat-completions endpoint.
    pub openai: bool,
    pub ollama_url: String,
    pub ollama_model: String,
    pub openai_url: String,
    pub openai_model: String,
    pub openai_key: String,
    pub timeout_secs: u64,
}

impl Default for DescribeSettings {
    fn default() -> Self {
        DescribeSettings {
            openai: false,
            ollama_url: "http://localhost:11434/api/chat".to_string(),
            // The descriptor's face-aware wrapper uses this model
            // because it actually follows the face-name instructions.
            ollama_model: "gemma4:e4b".to_string(),
            openai_url: "https://api.openai.com/v1/chat/completions".to_string(),
            openai_model: "gpt-4o".to_string(),
            openai_key: String::new(),
            timeout_secs: 300,
        }
    }
}

impl DescribeSettings {
    /// The configured backend's address and model.
    pub fn endpoint(&self) -> (&str, &str) {
        if self.openai {
            (self.openai_url.trim(), self.openai_model.trim())
        } else {
            (self.ollama_url.trim(), self.ollama_model.trim())
        }
    }
    pub fn api_key(&self) -> String {
        let k = self.openai_key.trim();
        if !k.is_empty() {
            return k.to_string();
        }
        std::env::var("OPENAI_API_KEY").unwrap_or_default()
    }
    /// A one-line summary for the progress modal / settings screen.
    pub fn summary(&self) -> String {
        let (url, model) = self.endpoint();
        if self.openai {
            format!("OpenAI-compatible · {model} · {url}")
        } else {
            format!("Ollama (local) · {model} · {url}")
        }
    }
}

// ---------------- job ----------------

/// One photo to describe, with the capture date the face matcher
/// needs (the same pair the face indexer uses).
#[derive(Clone, Debug)]
pub struct DescribeItem {
    pub path: PathBuf,
    pub capture_secs: Option<i64>,
    pub date_reliable: bool,
}

#[derive(Clone, Debug)]
pub enum DescribeEvent {
    /// `done_steps` of `total_steps` finished (2 per photo). The
    /// stage names the step now running; `detail` carries the
    /// recognised-face names for the photo in hand.
    Progress {
        done_steps: usize,
        total_steps: usize,
        current: String,
        stage: String,
        detail: String,
        described: usize,
        skipped: usize,
        failed: usize,
        last_error: String,
    },
    Finished {
        described: usize,
        skipped: usize,
        failed: usize,
        cancelled: bool,
        last_error: String,
    },
}

/// The progress modal's state in the window (main.rs paints it).
#[derive(Clone, Debug)]
pub struct DescribeProgress {
    pub done_steps: usize,
    pub total_steps: usize,
    pub current: String,
    pub stage: String,
    pub detail: String,
    pub described: usize,
    pub skipped: usize,
    pub failed: usize,
    pub last_error: String,
    /// Set once the worker has finished (or been cancelled).
    pub finished: Option<String>,
    pub cancel_requested: bool,
}

impl DescribeProgress {
    pub fn new(total_steps: usize, current: String) -> Self {
        DescribeProgress {
            done_steps: 0,
            total_steps: total_steps.max(1),
            current,
            stage: "Recognizing faces".to_string(),
            detail: String::new(),
            described: 0,
            skipped: 0,
            failed: 0,
            last_error: String::new(),
            finished: None,
            cancel_requested: false,
        }
    }
    pub fn fraction(&self) -> f32 {
        if self.total_steps == 0 {
            1.0
        } else {
            (self.done_steps as f32 / self.total_steps as f32).clamp(0.0, 1.0)
        }
    }
}

/// Start the describe worker. `recognize_faces` is the folder
/// run's first step (detect/store unseen photos, then name known
/// faces); a single-photo run passes false and only reads the
/// faces already recognised. `overwrite` replaces an existing
/// sidecar (single-photo runs after the person confirms; folder
/// runs always skip described photos).
pub fn spawn_describe(
    face_db_path: PathBuf,
    face_settings: FaceSettings,
    settings: DescribeSettings,
    items: Vec<DescribeItem>,
    recognize_faces: bool,
    overwrite: bool,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<DescribeEvent> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("auto-describe".into())
        .spawn(move || {
            describe_worker(face_db_path, face_settings, settings, items, recognize_faces, overwrite, cancel, &tx);
        })
        .ok();
    rx
}

fn describe_worker(
    face_db_path: PathBuf,
    face_settings: FaceSettings,
    settings: DescribeSettings,
    items: Vec<DescribeItem>,
    recognize_faces: bool,
    overwrite: bool,
    cancel: Arc<AtomicBool>,
    tx: &mpsc::Sender<DescribeEvent>,
) {
    let total_steps = items.len() * 2;
    let store = FaceStore::open_at(face_db_path).ok();
    let mut described = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut last_error = String::new();
    let mut cancelled = false;
    let send = |done_steps: usize, item: &DescribeItem, stage: &str, detail: &str, described: usize, skipped: usize, failed: usize, last_error: &str| {
        let _ = tx.send(DescribeEvent::Progress {
            done_steps,
            total_steps,
            current: item.path.file_name().unwrap_or_default().to_string_lossy().to_string(),
            stage: stage.to_string(),
            detail: detail.to_string(),
            described,
            skipped,
            failed,
            last_error: last_error.to_string(),
        });
    };
    for (i, item) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        // Step 1 of 2: faces.
        send(i * 2, item, "Recognizing faces", "", described, skipped, failed, &last_error);
        let mut prompt_faces: Vec<PromptFace> = Vec::new();
        if let Some(store) = &store {
            if recognize_faces && store.faces_for_image_path(&item.path).is_empty() {
                // Not recognised yet: detect + store (this itself
                // skips quickly when the content hash is already
                // indexed with no faces).
                let _ = store.index_image(&item.path, item.capture_secs, item.date_reliable, false);
            }
            let recognized = store.recognized_faces_for_image(&item.path, &face_settings);
            prompt_faces = prompt_faces_for(&item.path, &recognized);
        }
        let detail = face_detail(&prompt_faces);
        send(i * 2 + 1, item, "Describing photo", &detail, described, skipped, failed, &last_error);
        // Already described? Stop and go to the next file.
        if !overwrite && descriptions::find_sidecar(&item.path).is_some() {
            skipped += 1;
            send(i * 2 + 2, item, "", &detail, described, skipped, failed, &last_error);
            continue;
        }
        // Step 2 of 2: describe.
        let prompt = build_prompt(&item.path, &prompt_faces);
        match call_model(&settings, &item.path, &prompt) {
            Ok(raw) => match write_description(&item.path, &normalize_quality_tags(&raw)) {
                Ok(_) => described += 1,
                Err(e) => {
                    failed += 1;
                    last_error = format!("{}: {}", item.path.display(), e);
                }
            },
            Err(e) => {
                failed += 1;
                last_error = format!("{}: {}", item.path.file_name().unwrap_or_default().to_string_lossy(), e);
            }
        }
        send(i * 2 + 2, item, "", &detail, described, skipped, failed, &last_error);
    }
    let _ = tx.send(DescribeEvent::Finished { described, skipped, failed, cancelled, last_error });
}

/// One face as the model hears about it: a name (or "unknown")
/// and its pixel box in the photo.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptFace {
    pub name: String,
    pub x1: i64,
    pub y1: i64,
    pub x2: i64,
    pub y2: i64,
    pub score: Option<f64>,
}

fn prompt_faces_for(path: &Path, recognized: &[crate::faces::RecognizedFace]) -> Vec<PromptFace> {
    let (w, h) = image_dims(path);
    recognized
        .iter()
        .map(|r| {
            let (x, y, fw, fh) = r.bbox;
            PromptFace {
                name: r.name.clone().unwrap_or_else(|| "unknown".to_string()),
                x1: (x * w as f64).round() as i64,
                y1: (y * h as f64).round() as i64,
                x2: ((x + fw) * w as f64).round() as i64,
                y2: ((y + fh) * h as f64).round() as i64,
                score: r.score,
            }
        })
        .collect()
}

fn image_dims(path: &Path) -> (u32, u32) {
    image::ImageReader::open(path)
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .unwrap_or((1000, 1000))
}

/// "Faces: Jack (0.91), unknown" — the modal's detail line.
fn face_detail(faces: &[PromptFace]) -> String {
    if faces.is_empty() {
        return "Faces: none found".to_string();
    }
    let parts: Vec<String> = faces
        .iter()
        .map(|f| match f.score {
            Some(s) if f.name != "unknown" => format!("{} ({:.2})", f.name, s),
            _ => f.name.clone(),
        })
        .collect();
    format!("Faces: {}", parts.join(", "))
}

// ---------------- prompt ----------------

/// The folder context file beside the photo (`context.md` first,
/// then `context.txt`, as in the descriptor script), capped so a
/// huge notes file cannot swamp the prompt.
pub fn read_context_file(dir: &Path) -> Option<String> {
    for name in ["context.md", "context.txt"] {
        let p = dir.join(name);
        if let Ok(text) = std::fs::read_to_string(&p) {
            let text = text.trim();
            if !text.is_empty() {
                let capped: String = text.chars().take(8000).collect();
                return Some(capped);
            }
        }
    }
    None
}

const DESCRIBE_PROMPT: &str = "\
Describe this photograph in detail for use in a personal photo-search system.\n\
\n\
The description should make the photograph searchable by concepts, objects, \
places, activities, people, events, and visual characteristics. Include, when \
applicable: the main subject and important objects; landscapes, buildings, \
beaches, water, snow, forests; vehicles, boats and aircraft (with types when \
reasonably identifiable); signs, logos and other visible text (transcribe \
visible text); activities taking place; recognizable landmarks or locations; \
weather, season and general environment; colours and distinctive visual \
characteristics; types of animals; and any other distinctive details that \
would help someone find this photo.\n\
\n\
Do not invent information that cannot reasonably be determined from the image. \
If a location, person, aircraft, object or other detail is uncertain, describe \
it as uncertain rather than guessing.\n\
\n\
---\n\
PHOTO QUALITY TAGS\n\
---\n\
\n\
This is a family photo library: candid snapshots from cameras and phones, \
plus some scanned film. Many are old, grainy, soft, dim or slightly shaky, \
and that is normal. Almost every photograph here is worth keeping. Only flag \
a photo that is genuinely UNUSABLE - nothing in it can be made out or \
salvaged. Not ugly, not plain, not technically imperfect, and not boring.\n\
\n\
If the photograph is a KEEPER - you can tell what it shows, even if grainy, \
poorly lit or not perfectly sharp - output NO TAG AT ALL and begin your \
response directly with the description. Most photographs are keepers.\n\
\n\
Only when there is a real quality concern, begin your response with a tag \
line, in exactly this form (include only the tags that apply; both may apply):\n\
\n\
**Blurry Photo**-8 **Subjectless Photo**-9\n\
\n\
**Blurry Photo**-<N>: the image is out of focus, shows camera shake or motion \
blur, or the subject is unrecognisable because of blur. Judge the usefulness \
of the whole photograph: a slightly soft person, or a soft background while \
the subject is clear, is a LOW score (5-6), never 8+.\n\
\n\
**Subjectless Photo**-<N>: no clear, identifiable subject; nothing in the \
frame can be named or recognised as what the photographer meant to capture.\n\
\n\
<N> is a whole number 1-10: 10 unusable, 9 almost certainly unusable, \
8 genuinely unusable for a family library, 7 serious defect but a \
recognizable family photo may still be kept, 6 noticeable defect but usable, \
5 borderline. 1-4 means no meaningful problem: omit the tag instead. Do not \
use a score below 5 for a tag. Do not write the words confidence, rating or \
score in the tag line. When in doubt, do not tag it.\n\
\n\
Do not tag: a sharp photo of anything identifiable, however plain (empty \
beach, forest, sunset, cityscape, wall, sky are all keepers); a candid \
snapshot of ordinary life you can make out; a film scan (grain, colour cast, \
dust, crooked scan are never defects); a noisy dim photo that is still \
readable; shallow depth of field with a sharp subject (soft background and \
bokeh are deliberate); a reasonably sharp night sky (stars, Milky Way, moon \
are a subject); a small, distant or partially cropped subject.\n\
\n\
Do flag the genuine rejects: the whole frame smeared by camera shake with no \
sharp edge anywhere; a finger or thumb over the lens; an accidental shot of \
ground, ceiling or car floor with nothing recognisable in it; lens cap on or \
a completely black/white frame; a crop so tight it is an unrecognisable patch \
of texture; a night sky of nothing but star trailing. The test for 8-10: \
could a family member identify the subject and want this photo back? If yes, \
do not use 8, 9 or 10. Still describe whatever can be determined, and say \
plainly why it was tagged.\n\
\n\
Write a concise but reasonably detailed natural-language description. Do not \
use JSON. Do not use markdown headings. A quality tag line at the top, when \
warranted, is the only bold text permitted.\n";

/// Build the full prompt for one photo: known faces first (so a
/// vision model is less likely to bury the names under the longer
/// instructions), then the describe/quality instructions, then
/// the folder context and the photo's path — the path and its
/// folder names often carry the trip, place, event or date.
pub fn build_prompt(path: &Path, faces: &[PromptFace]) -> String {
    let mut prompt = String::new();
    if !faces.is_empty() {
        let items: Vec<Json> = faces
            .iter()
            .map(|f| {
                let mut pairs: Vec<(&str, Json)> = vec![
                    ("name", jstr(f.name.clone())),
                    ("x1", jnum(f.x1 as f64)),
                    ("y1", jnum(f.y1 as f64)),
                    ("x2", jnum(f.x2 as f64)),
                    ("y2", jnum(f.y2 as f64)),
                ];
                if let Some(s) = f.score {
                    pairs.push(("score", jnum(s)));
                }
                jobj(pairs)
            })
            .collect();
        prompt.push_str("KNOWN PEOPLE IN THIS IMAGE (face recognition, trust these names)\n\n");
        prompt.push_str(&Json::Arr(items).to_pretty());
        prompt.push_str(
            "\n\nUse the coordinates to match each name to the correct face in the photo. \
When a face has a real name, always use that name in your description (for example: \
\"Jack is holding an ice cream\", not \"a boy is holding an ice cream\"). When name is \
\"unknown\", describe that person generically; never invent a name for an unknown face. \
The score is the face matcher's confidence (higher is surer); only real names are given \
when the match was strong.\n\n",
        );
    }
    prompt.push_str(DESCRIBE_PROMPT);
    if !faces.is_empty() {
        prompt.push_str(
            "\nREMINDER: The face-recognition names given at the start of this prompt must \
be used for those people in your description. Do not write \"a man\" or \"a woman\" for \
a face that was given a real name.\n",
        );
    }
    if let Some(dir) = path.parent() {
        if let Some(context) = read_context_file(dir) {
            prompt.push_str(&format!(
                "\n\n### CONTEXT INFORMATION:\n{context}\n\nThis context applies to the following image and is verified factual and may be referred to:"
            ));
        }
    }
    prompt.push_str(&format!(
        "\n\nThe original filename is: {}\n\nThe image resides in directory structure: {}\nThe filename and/or file path may contain useful context (trip, location, event, date), but do not assume that information is true unless the image supports it.",
        path.file_name().unwrap_or_default().to_string_lossy(),
        path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
    ));
    prompt
}

// ---------------- model call ----------------

fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().unwrap_or_default().to_string_lossy().to_lowercase().as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => "image/jpeg",
    }
}

fn http_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let mut body = String::new();
            let _ = resp.into_reader().take(400).read_to_string(&mut body);
            let body = body.trim();
            if body.is_empty() {
                format!("the service answered HTTP {code}")
            } else {
                format!("the service answered HTTP {code}: {}", body.chars().take(300).collect::<String>())
            }
        }
        other => other.to_string(),
    }
}

/// Send one photo to the configured model and return its raw
/// answer. One attempt: the caller records the failure and moves
/// on to the next photo (a retry loop would stall the whole
/// folder on one bad photo; the run can simply be started again —
/// described photos are skipped).
pub fn call_model(settings: &DescribeSettings, path: &Path, prompt: &str) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("could not read the photo: {e}"))?;
    let image_b64 = base64_encode(&bytes);
    let (url, model) = settings.endpoint();
    if url.is_empty() {
        return Err("no service address is set (Tools > Settings...)".to_string());
    }
    if model.is_empty() {
        return Err("no model name is set (Tools > Settings...)".to_string());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(settings.timeout_secs.max(10)))
        .build();
    let payload = if settings.openai {
        jobj(vec![
            ("model", jstr(model.to_string())),
            (
                "messages",
                Json::Arr(vec![jobj(vec![
                    ("role", jstr("user")),
                    (
                        "content",
                        Json::Arr(vec![
                            jobj(vec![("type", jstr("text")), ("text", jstr(prompt.to_string()))]),
                            jobj(vec![
                                ("type", jstr("image_url")),
                                ("image_url", jobj(vec![("url", jstr(format!("data:{};base64,{}", mime_for(path), image_b64)))])),
                            ]),
                        ]),
                    ),
                ])]),
            ),
        ])
    } else {
        jobj(vec![
            ("model", jstr(model.to_string())),
            (
                "messages",
                Json::Arr(vec![jobj(vec![
                    ("role", jstr("user")),
                    ("images", Json::Arr(vec![jstr(image_b64)])),
                    ("content", jstr(prompt.to_string())),
                ])]),
            ),
            ("stream", Json::Bool(false)),
        ])
    };
    let mut req = agent.post(url).set("Content-Type", "application/json");
    if settings.openai {
        let key = settings.api_key();
        if !key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
    }
    let resp = req.send_string(&payload.to_compact()).map_err(http_error)?;
    let mut text = String::new();
    resp.into_reader()
        .read_to_string(&mut text)
        .map_err(|e| format!("could not read the service's answer: {e}"))?;
    let json = parse_json(&text)
        .map_err(|e| format!("the service's answer was not understood ({e}): {}", text.chars().take(200).collect::<String>()))?;
    // Ollama /api/chat: message.content. OpenAI-compatible:
    // choices[0].message.content. Accept either shape.
    let content = json
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .or_else(|| {
            json.get("choices")
                .and_then(|c| c.as_arr())
                .and_then(|a| a.first())
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
        })
        .map(|s| s.to_string());
    let description = content
        .ok_or_else(|| format!("the service sent no description: {}", text.chars().take(200).collect::<String>()))?
        .trim()
        .to_string();
    if description.is_empty() {
        return Err("the model sent an empty description".to_string());
    }
    // The known Qwen failure mode: a wall of '*' characters.
    let non_space: String = description.chars().filter(|c| *c != ' ' && *c != '\n').collect();
    if non_space.len() >= 10 && non_space.chars().all(|c| c == '*') {
        return Err("the model sent \"*\" characters instead of a description".to_string());
    }
    Ok(description)
}

// ---------------- quality-tag normalisation ----------------

/// Rewrite any blurry/subjectless tags in the model's answer to
/// the canonical first line (`**Blurry Photo**-8`), keeping only
/// scores of 5 and above, and lifting the tag text out of the
/// body. Good photos (no tag, or only a sub-5 tag) come back as
/// the plain description. This is the form `descriptions.rs`
/// parses, so a tag the model wrote loosely ("Blurry Photo: 8"
/// halfway down) still lands in the database fields.
pub fn normalize_quality_tags(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = text.to_lowercase().chars().collect();
    if lower.len() != chars.len() {
        // Rare unicode lowercasing that changes length: keep the
        // answer as-is rather than risk mis-slicing.
        return text.trim().to_string();
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut found: Vec<(&'static str, i64)> = Vec::new();
    for (word, label) in [("blurry", "Blurry Photo"), ("subjectless", "Subjectless Photo")] {
        if let Some((start, end, score)) = find_tag(&chars, &lower, word) {
            spans.push((start, end));
            if score >= 5 {
                found.push((label, score));
            }
        }
    }
    if spans.is_empty() {
        return text.trim().to_string();
    }
    spans.sort();
    let mut body: Vec<char> = Vec::new();
    let mut at = 0usize;
    for (s, e) in &spans {
        body.extend_from_slice(&chars[at..*s]);
        at = *e;
    }
    body.extend_from_slice(&chars[at..]);
    let body = strip_junk_header(&body.iter().collect::<String>());
    if body.trim().is_empty() {
        // The tags were the whole answer: keep the model's text.
        return text.trim().to_string();
    }
    if found.is_empty() {
        return body.trim().to_string();
    }
    // Canonical order: Blurry first, then Subjectless.
    let mut header = String::new();
    for label in ["Blurry Photo", "Subjectless Photo"] {
        if let Some((_, score)) = found.iter().find(|(l, _)| *l == label) {
            if !header.is_empty() {
                header.push(' ');
            }
            header.push_str(&format!("**{label}**-{score}"));
        }
    }
    format!("{header}\n\n{}", body.trim())
}

/// Find one quality tag for `word` ("blurry"/"subjectless") in the
/// answer: the tag word, an optional photo/image/picture word,
/// separators, and a 1–2 digit score. A mention counts only when
/// it is bolded (`**Blurry Photo**…`) or sits in the header area
/// (first 250 characters with nothing else on its line) — the
/// words inside a descriptive sentence never become tags. A
/// bolded tag without a number counts as score 5. Returns the
/// character span to strip and the score.
fn find_tag(chars: &[char], lower: &[char], word: &str) -> Option<(usize, usize, i64)> {
    let w: Vec<char> = word.chars().collect();
    let mut i = 0usize;
    while i + w.len() <= lower.len() {
        if lower[i..i + w.len()] != w[..] {
            i += 1;
            continue;
        }
        let start = i;
        let before_ok = start == 0 || !chars[start - 1].is_alphanumeric();
        let after = start + w.len();
        let after_ok = after >= lower.len() || !lower[after].is_alphanumeric();
        if !before_ok || !after_ok {
            i += 1;
            continue;
        }
        let bolded = start >= 2 && chars[start - 1] == '*' && chars[start - 2] == '*';
        // Parse what follows: optional photo-ish word, separators, digits.
        let mut j = after;
        let skip_sep = |j: &mut usize| {
            while *j < chars.len()
                && (chars[*j].is_whitespace() || matches!(chars[*j], '*' | ':' | '-' | '–' | '—' | '='))
            {
                *j += 1;
            }
        };
        skip_sep(&mut j);
        for kind in ["photo", "image", "picture", "shot", "frame"] {
            let kw: Vec<char> = kind.chars().collect();
            if j + kw.len() <= lower.len() && lower[j..j + kw.len()] == kw[..] {
                let e = j + kw.len();
                if e >= lower.len() || !lower[e].is_alphanumeric() {
                    // Only consume the kind word when a score (or the
                    // bold close) follows it; otherwise "blurry photo
                    // of a dog" in prose would be eaten as a tag.
                    let mut k = e;
                    skip_sep(&mut k);
                    let followed = chars.get(k).map(|c| c.is_ascii_digit()).unwrap_or(false)
                        || (bolded && (k < chars.len() && chars[k] == '*'));
                    if followed {
                        j = e;
                        skip_sep(&mut j);
                    }
                }
                break;
            }
        }
        let digits_start = j;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        let has_digits = j > digits_start && j - digits_start <= 2;
        // Swallow a trailing "/10".
        let mut end = j;
        if has_digits {
            let mut k = j;
            while k < chars.len() && (chars[k] == ' ' || chars[k] == '/') {
                k += 1;
            }
            if k + 1 < chars.len() && chars[k] == '1' && chars[k + 1] == '0'
                && (k + 2 >= chars.len() || !chars[k + 2].is_ascii_digit())
                && chars[k - 1] == '/'
            {
                end = k + 2;
            }
        }
        if has_digits {
            let score: i64 = chars[digits_start..j].iter().collect::<String>().parse().unwrap_or(0);
            // Non-bolded candidates must live in the header: within
            // the first 250 chars and alone (with junk) on their line.
            if bolded || header_line_is_junk(chars, start, end) {
                let span_start = if bolded { start - 2 } else { start };
                return Some((span_start, end.max(digits_start), score.min(10)));
            }
        } else if bolded {
            // Bolded tag with no number, e.g. "**Blurry Photo**".
            // The span covers the stars, word and photo-ish word.
            let mut e = after; // at least the word itself
            let mut k = after;
            while k < chars.len() && (chars[k] == ' ' || chars[k] == '*') {
                k += 1;
            }
            // Extend over a following photo-ish word when present.
            for kind in ["photo", "image", "picture"] {
                let kw: Vec<char> = kind.chars().collect();
                let mut s = after;
                while s < chars.len() && chars[s] == ' ' {
                    s += 1;
                }
                if s + kw.len() <= lower.len() && lower[s..s + kw.len()] == kw[..] {
                    e = s + kw.len();
                    let _ = k;
                    break;
                }
            }
            if e == after {
                e = k.min(chars.len());
            }
            return Some((start - 2, e.max(after), 5));
        }
        i = after;
    }
    None
}

/// True when the line holding chars[start..end] contains nothing
/// but junk characters (spaces, stars, dashes…) outside the span,
/// and the span starts within the header window — the shape of a
/// tag line, as opposed to a sentence mentioning the word.
fn header_line_is_junk(chars: &[char], start: usize, end: usize) -> bool {
    if start > 250 {
        return false;
    }
    let junk = |c: char| c.is_whitespace() || matches!(c, '*' | '-' | '–' | '—' | '#' | '.' | '…' | ':' | '|');
    let mut i = start;
    while i > 0 && chars[i - 1] != '\n' {
        i -= 1;
        if !junk(chars[i]) {
            return false;
        }
    }
    let mut j = end;
    while j < chars.len() && chars[j] != '\n' {
        if !junk(chars[j]) {
            return false;
        }
        j += 1;
    }
    true
}

/// Drop leading lines left empty (junk only) once the tag spans
/// have been lifted out of the body.
fn strip_junk_header(text: &str) -> String {
    let junk = |line: &str| {
        line.chars().all(|c: char| {
            c.is_whitespace() || matches!(c, '*' | '-' | '–' | '—' | '#' | '.' | '…' | ':' | '|')
        })
    };
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.first().map(|l| junk(l)).unwrap_or(false) {
        lines.remove(0);
    }
    lines.join("\n")
}

// ---------------- writing the sidecar ----------------

/// Write `text` as the photo's description sidecar (`<stem>.txt`
/// beside the photo) via a temporary file renamed into place, so
/// an interrupted write never leaves an empty `.txt` behind.
pub fn write_description(path: &Path, text: &str) -> Result<PathBuf, String> {
    let dest = descriptions::sidecar_path_for(path, "txt");
    let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = dest.with_file_name(tmp_name);
    std::fs::write(&tmp, format!("{}\n", text.trim_end()))
        .map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    if dest.exists() {
        let _ = std::fs::remove_file(&dest);
    }
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not finish {}: {e}", dest.display())
    })?;
    Ok(dest)
}

/// Which photo paths in a folder still need a description (no
/// sidecar yet) — the folder run's work list.
pub fn undescribed(items: &[PathBuf]) -> Vec<PathBuf> {
    items
        .iter()
        .filter(|p| descriptions::find_sidecar(p).is_none())
        .cloned()
        .collect()
}

/// The set of paths that already have a sidecar, for tests/dedup.
pub fn described_paths(items: &[PathBuf]) -> HashSet<PathBuf> {
    items
        .iter()
        .filter(|p| descriptions::find_sidecar(p).is_some())
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xee]), "/+4=");
    }

    #[test]
    fn prompt_carries_faces_path_and_context() {
        let dir = std::env::temp_dir().join("craft_describe_prompt_test");
        let sub = dir.join("March Vacation").join("Water Park");
        let _ = std::fs::create_dir_all(&sub);
        std::fs::write(sub.join("context.txt"), "In 2013 we were at Walt Disney World.").unwrap();
        let photo = sub.join("IMG00023.jpg");
        let faces = vec![
            PromptFace { name: "Jack".into(), x1: 10, y1: 20, x2: 110, y2: 220, score: Some(0.91) },
            PromptFace { name: "unknown".into(), x1: 300, y1: 40, x2: 400, y2: 240, score: Some(0.4) },
        ];
        let prompt = build_prompt(&photo, &faces);
        assert!(prompt.contains("KNOWN PEOPLE IN THIS IMAGE"), "faces go first:\n{prompt}");
        assert!(prompt.contains("\"name\": \"Jack\""));
        assert!(prompt.contains("\"x1\": 10"));
        assert!(prompt.contains("never invent a name for an unknown face"));
        assert!(prompt.contains("In 2013 we were at Walt Disney World."));
        assert!(prompt.contains("IMG00023.jpg"));
        assert!(prompt.contains("March Vacation"));
        assert!(prompt.contains("**Blurry Photo**-8"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_without_faces_has_no_face_section() {
        let photo = Path::new(r"C:\photos\IMG_1.jpg");
        let prompt = build_prompt(photo, &[]);
        assert!(!prompt.contains("KNOWN PEOPLE"));
        assert!(prompt.contains("Describe this photograph"));
    }

    #[test]
    fn normalize_keeps_canonical_tags_and_lifts_them_from_body() {
        let raw = "**Blurry Photo**-9\n\nSubjectless Photo-7\n\nA blurry shore at dusk. The word blurry in a sentence stays.";
        let out = normalize_quality_tags(raw);
        assert_eq!(out, "**Blurry Photo**-9 **Subjectless Photo**-7\n\nA blurry shore at dusk. The word blurry in a sentence stays.");
    }

    #[test]
    fn normalize_drops_sub5_tags_and_keeps_body() {
        let out = normalize_quality_tags("**Blurry Photo**-3\n\nA sharp photo of a cat on a mat.");
        assert_eq!(out, "A sharp photo of a cat on a mat.");
    }

    #[test]
    fn normalize_untagged_answer_is_unchanged() {
        let raw = "A family picnic in the park. Everyone is smiling at the camera.";
        assert_eq!(normalize_quality_tags(raw), raw);
    }

    #[test]
    fn normalize_snaps_loose_tag_formats_to_canonical() {
        let out = normalize_quality_tags("Blurry Photo: 8\n\nEverything is smeared by camera shake.");
        assert_eq!(out, "**Blurry Photo**-8\n\nEverything is smeared by camera shake.");
        let out = normalize_quality_tags("subjectless photo-10/10\n\nNothing recognisable here.");
        assert_eq!(out, "**Subjectless Photo**-10\n\nNothing recognisable here.");
    }

    #[test]
    fn normalize_bold_tag_without_number_scores_5() {
        let out = normalize_quality_tags("**Subjectless Photo**\n\nAn accidental shot of the floor.");
        assert_eq!(out, "**Subjectless Photo**-5\n\nAn accidental shot of the floor.");
    }

    #[test]
    fn normalize_never_tags_a_sentence_mention() {
        let raw = "A sharp portrait; the subjectless photo debate aside, she smiled. Blurry backgrounds are fine here.";
        assert_eq!(normalize_quality_tags(raw), raw);
    }

    #[test]
    fn write_description_goes_beside_the_photo_and_replaces() {
        let dir = std::env::temp_dir().join("craft_describe_write_test");
        std::fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("IMG_0001.jpg");
        std::fs::write(&photo, b"not really a jpeg").unwrap();
        let side = write_description(&photo, "**Blurry Photo**-8\n\nA smeared shot.").unwrap();
        assert_eq!(side, dir.join("IMG_0001.txt"));
        assert_eq!(std::fs::read_to_string(&side).unwrap(), "**Blurry Photo**-8\n\nA smeared shot.\n");
        // And descriptions.rs reads it back as the photo's description.
        let info = descriptions::read_sidecar(&photo).expect("sidecar read back");
        assert_eq!(info.blurry, Some(8));
        // Rewriting replaces, leaving no .tmp behind.
        write_description(&photo, "A clean new description.").unwrap();
        assert_eq!(descriptions::read_sidecar(&photo).unwrap().clean_text(), "A clean new description.");
        assert!(!dir.join("IMG_0001.txt.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-photo fake Ollama server on loopback: captures the
    /// request, answers with a fixed description.
    fn fake_ollama(answer: String) -> (String, mpsc::Receiver<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/chat", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                // Read headers + body (Content-Length) with a short cap.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            let text = String::from_utf8_lossy(&buf);
                            if let Some(pos) = text.find("\r\n\r\n") {
                                let len: usize = text[..pos]
                                    .lines()
                                    .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                                    .unwrap_or(0);
                                if buf.len() >= pos + 4 + len {
                                    break;
                                }
                            }
                            if buf.len() > 8_000_000 {
                                break;
                            }
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
                let body = crate::automation::jobj(vec![(
                    "message",
                    crate::automation::jobj(vec![("content", crate::automation::jstr(answer))]),
                )])
                .to_compact();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (url, rx)
    }

    fn drain_describe(rx: mpsc::Receiver<DescribeEvent>) -> (usize, usize, usize, bool) {
        let mut last = (0, 0, 0, false);
        loop {
            match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(DescribeEvent::Progress { .. }) => continue,
                Ok(DescribeEvent::Finished { described, skipped, failed, cancelled, .. }) => {
                    last = (described, skipped, failed, cancelled);
                    break;
                }
                Err(_) => break,
            }
        }
        last
    }

    #[test]
    fn worker_describes_writes_sidecar_then_skips_on_rerun() {
        let dir = std::env::temp_dir().join("craft_describe_worker_test");
        let _ = std::fs::create_dir_all(&dir);
        let photo = dir.join("IMG_0001.jpg");
        std::fs::write(&photo, b"fake-jpeg-bytes").unwrap();
        // Start clean: a sidecar left by an interrupted earlier run
        // would make the first pass skip instead of describe.
        let _ = std::fs::remove_file(dir.join("IMG_0001.txt"));
        let db = dir.join("faces-test.db");
        let (url, requests) = fake_ollama("**Blurry Photo**-3\n\nA cat asleep on a mat.".to_string());
        let mut settings = DescribeSettings::default();
        settings.ollama_url = url;
        let items = vec![DescribeItem { path: photo.clone(), capture_secs: None, date_reliable: false }];
        let rx = spawn_describe(
            db.clone(),
            FaceSettings::default(),
            settings.clone(),
            items.clone(),
            false,
            false,
            Arc::new(AtomicBool::new(false)),
        );
        let (described, skipped, failed, cancelled) = drain_describe(rx);
        assert_eq!((described, skipped, failed, cancelled), (1, 0, 0, false));
        // The sidecar landed beside the photo, tag below 5 dropped.
        assert_eq!(
            std::fs::read_to_string(dir.join("IMG_0001.txt")).unwrap(),
            "A cat asleep on a mat.\n"
        );
        // The request carried the photo path and the prompt.
        let sent = requests.recv_timeout(Duration::from_secs(5)).expect("request captured");
        assert!(sent.contains("IMG_0001.jpg"), "prompt carries the filename:\n{}", &sent[..sent.len().min(2000)]);
        assert!(sent.contains("Describe this photograph"));
        // Second run: already described, so it is skipped outright.
        let rx = spawn_describe(db.clone(), FaceSettings::default(), settings, items, false, false, Arc::new(AtomicBool::new(false)));
        let (described, skipped, failed, _) = drain_describe(rx);
        assert_eq!((described, skipped, failed), (0, 1, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_cancel_before_start_describes_nothing() {
        let dir = std::env::temp_dir().join("craft_describe_cancel_test");
        let _ = std::fs::create_dir_all(&dir);
        let photo = dir.join("IMG_0002.jpg");
        std::fs::write(&photo, b"fake").unwrap();
        let mut settings = DescribeSettings::default();
        settings.ollama_url = "http://127.0.0.1:1/api/chat".to_string();
        let items = vec![DescribeItem { path: photo, capture_secs: None, date_reliable: false }];
        let rx = spawn_describe(
            dir.join("faces-cancel.db"),
            FaceSettings::default(),
            settings,
            items,
            false,
            false,
            Arc::new(AtomicBool::new(true)),
        );
        let (described, _, _, cancelled) = drain_describe(rx);
        assert_eq!(described, 0);
        assert!(cancelled);
        assert!(!dir.join("IMG_0002.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_summary_names_backend_and_model() {
        let s = DescribeSettings::default();
        assert!(s.summary().contains("Ollama"));
        assert_eq!(s.endpoint().0, "http://localhost:11434/api/chat");
        let mut o = s.clone();
        o.openai = true;
        assert!(o.summary().contains("OpenAI-compatible"));
        assert_eq!(o.endpoint().1, "gpt-4o");
    }
}
