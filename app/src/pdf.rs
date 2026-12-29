use egui::{ColorImage, Context, TextureHandle, TextureOptions, Vec2};
use hayro::{hayro_interpret::InterpreterSettings, hayro_syntax::Pdf, PixmapSettings, RenderCache, RenderSettings};
use image::{DynamicImage, RgbaImage};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
};

const DPI: f32 = 96.0 / 72.0;
// Deep zoom re-renders the page sharper. These caps allow about 500% of a
// letter-size page (and 200% of a 300 DPI scan) while still bounding memory.
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u32 = 32_000_000;

pub(crate) fn is_pdf(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else { return false; };
    if ext.eq_ignore_ascii_case("pdf") { return true; }
    if !["jpg", "jpeg", "jpe", "jfif", "png", "bmp", "gif", "webp", "tga", "tif", "tiff", "pcx", "wbmp", "jp2", "psd"]
        .iter().any(|e| ext.eq_ignore_ascii_case(e)) { return false; }
    crate::thumbnails::sniff_format_code(path) == Some("PDF")
}

#[cfg(test)]
pub(crate) fn fixture(pages: &[(&str, &str)]) -> Vec<u8> {
    let mut data = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0usize; pages.len() * 2 + 3];
    let mut object = |id: usize, text: String, data: &mut Vec<u8>| {
        offsets[id] = data.len();
        data.extend_from_slice(format!("{id} 0 obj\n{text}\nendobj\n").as_bytes());
    };
    object(1, "<< /Type /Catalog /Pages 2 0 R >>".into(), &mut data);
    let kids = (0..pages.len()).map(|i| format!("{} 0 R", i * 2 + 3)).collect::<Vec<_>>().join(" ");
    object(2, format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", pages.len()), &mut data);
    for (i, (box_size, content)) in pages.iter().enumerate() {
        let page = i * 2 + 3;
        object(page, format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {box_size}] /Contents {} 0 R >>", page + 1), &mut data);
        object(page + 1, format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len() + 1), &mut data);
    }
    let xref = data.len();
    data.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in offsets.iter().skip(1) { data.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes()); }
    data.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len()).as_bytes());
    data
}

fn load(data: Arc<Vec<u8>>, password: Option<&str>) -> Result<Pdf, String> {
    match password {
        Some(password) => Pdf::new_with_password(data, password),
        None => Pdf::new(data),
    }.map_err(|e| match e {
        hayro::hayro_syntax::LoadPdfError::Decryption(hayro::hayro_syntax::DecryptionError::PasswordProtected) => "This PDF requires a password (or the password is incorrect)".to_string(),
        hayro::hayro_syntax::LoadPdfError::Decryption(hayro::hayro_syntax::DecryptionError::UnsupportedAlgorithm) => "This PDF uses unsupported encryption".to_string(),
        _ => format!("Could not open PDF: {e}"),
    })
}

#[derive(Clone)]
pub(crate) struct Info {
    pub(crate) pages: usize,
    pub(crate) sizes: Vec<(f32, f32)>,
}

fn info(pdf: &Pdf) -> Result<Info, String> {
    let pages = pdf.pages();
    if pages.is_empty() { return Err("This PDF has no pages".to_string()); }
    let sizes = pages.iter().map(|page| {
        let (w, h) = page.render_dimensions();
        (w * DPI, h * DPI)
    }).collect();
    Ok(Info { pages: pages.len(), sizes })
}

pub(crate) fn dimensions(path: &Path) -> Option<(u32, u32)> {
    let data = Arc::new(fs::read(path).ok()?);
    let pdf = load(data, None).ok()?;
    let info = info(&pdf).ok()?;
    let (w, h) = info.sizes[0];
    Some((w.ceil() as u32, h.ceil() as u32))
}

fn target_size(size: (f32, f32), scale: f32) -> (u32, u32) {
    let (w, h) = size;
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 { return (1, 1); }
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let scale = scale.min(MAX_SIDE as f32 / w.max(h))
        .min((MAX_PIXELS as f32 / (w * h)).sqrt());
    ((w * scale).round().clamp(1.0, MAX_SIDE as f32) as u32,
     (h * scale).round().clamp(1.0, MAX_SIDE as f32) as u32)
}

fn render(data: Arc<Vec<u8>>, page: usize, size: (u32, u32), password: Option<&str>) -> Result<RgbaImage, String> {
    let pdf = load(data, password)?;
    let page = pdf.pages().get(page).ok_or_else(|| "PDF page does not exist".to_string())?;
    let (w, h) = page.render_dimensions();
    if w <= 0.0 || h <= 0.0 { return Err("This PDF page has invalid dimensions".to_string()); }
    let cache = RenderCache::new();
    let settings = PixmapSettings {
        x_scale: size.0 as f32 / w,
        y_scale: size.1 as f32 / h,
        ..PixmapSettings::default()
    };
    let pixmap = hayro::render(page, &cache, &InterpreterSettings::default(), &RenderSettings::default(), &settings);
    let (w, h) = (pixmap.width() as u32, pixmap.height() as u32);
    if w == 0 || h == 0 { return Err("This PDF page could not be rendered".to_string()); }
    let mut rgba = pixmap.data_as_u8_slice().to_vec();
    // The renderer returns premultiplied RGBA. Composite transparent PDF
    // backgrounds over white before handing it to egui and image.
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = pixel[3];
        for channel in &mut pixel[..3] {
            *channel = channel.saturating_add(255 - alpha);
        }
        pixel[3] = 255;
    }
    RgbaImage::from_raw(w, h, rgba).ok_or_else(|| "This PDF page could not be rendered".to_string())
}

pub(crate) fn thumbnail(path: &Path, box_w: u32, box_h: u32) -> Result<DynamicImage, String> {
    let data = Arc::new(fs::read(path).map_err(|e| e.to_string())?);
    let info = info(&load(data.clone(), None)?)?;
    let (w, h) = info.sizes[0];
    let scale = (box_w as f32 / w).min(box_h as f32 / h).min(1.0);
    let size = target_size((w, h), scale);
    render(data, 0, size, None).map(DynamicImage::ImageRgba8)
}

enum Event {
    Loaded { data: Arc<Vec<u8>>, info: Info },
    Rendered { page: usize, size: (u32, u32), rotation: u8, image: RgbaImage },
    RenderError { page: usize, size: (u32, u32), rotation: u8, error: String },
    Error(String),
}

pub(crate) struct View {
    path: PathBuf,
    data: Option<Arc<Vec<u8>>>,
    info: Option<Info>,
    page: usize,
    rotation: u8,
    texture: Option<TextureHandle>,
    texture_page: Option<usize>,
    texture_size: Option<(u32, u32)>,
    texture_rotation: Option<u8>,
    pending: Option<(usize, (u32, u32), u8)>,
    loading: bool,
    error: Option<String>,
    rx: mpsc::Receiver<Event>,
    password: Option<String>,
}

impl View {
    pub(crate) fn new(path: &Path, ctx: &Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let view = Self {
            path: path.to_path_buf(), data: None, info: None, page: 0, rotation: 0, texture: None, texture_page: None,
            texture_size: None, texture_rotation: None, pending: None, loading: true, error: None, rx, password: None,
        };
        view.start_load(tx, ctx, None);
        view
    }

    fn start_load(&self, tx: mpsc::Sender<Event>, ctx: &Context, password: Option<String>) {
        let path = self.path.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| {
                let data = Arc::new(fs::read(&path).map_err(|e| e.to_string())?);
                let pdf = load(data.clone(), password.as_deref())?;
                Ok(Event::Loaded { data, info: info(&pdf)? })
            })();
            let _ = tx.send(result.unwrap_or_else(Event::Error));
            ctx.request_repaint();
        });
    }

    pub(crate) fn is_for(&self, path: &Path) -> bool { self.path == path }

    pub(crate) fn set_page(&mut self, page: usize) {
        if self.info.as_ref().is_some_and(|i| page < i.pages) && page != self.page {
            self.page = page;
            self.texture = None;
            self.texture_page = None;
            self.texture_size = None;
            self.texture_rotation = None;
            self.error = None;
        }
    }

    pub(crate) fn rotate_left(&mut self) {
        self.rotation = (self.rotation + 3) % 4;
        self.texture_page = None;
        self.texture_size = None;
        self.texture_rotation = None;
        self.error = None;
    }

    pub(crate) fn rotate_right(&mut self) {
        self.rotation = (self.rotation + 1) % 4;
        self.texture_page = None;
        self.texture_size = None;
        self.texture_rotation = None;
        self.error = None;
    }

    #[cfg(test)]
    pub(crate) fn rendered_size(&self) -> Option<(u32, u32)> { self.texture_size }

    pub(crate) fn page(&self) -> usize { self.page }
    pub(crate) fn pages(&self) -> Option<usize> { self.info.as_ref().map(|i| i.pages) }
    pub(crate) fn error(&self) -> Option<&str> { self.error.as_deref() }
    pub(crate) fn natural(&self) -> Option<Vec2> {
        let (w, h) = self.info.as_ref()?.sizes.get(self.page)?;
        if self.rotation % 2 == 1 { Some(Vec2::new(*h, *w)) } else { Some(Vec2::new(*w, *h)) }
    }

    fn start_render(&mut self, ctx: &Context, size: (u32, u32)) {
        let Some(data) = self.data.clone() else { return; };
        let (tx, rx) = mpsc::channel();
        self.rx = rx;
        self.pending = Some((self.page, size, self.rotation));
        let page = self.page;
        let rotation = self.rotation;
        let password = self.password.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            // The target size is for the rotated page; render at the
            // unrotated page's matching size, then turn the pixels.
            let render_size = if rotation % 2 == 1 { (size.1, size.0) } else { size };
            let result = render(data, page, render_size, password.as_deref())
                .map(|image| rotate_image(image, rotation))
                .map(|image| Event::Rendered { page, size, rotation, image })
                .unwrap_or_else(|error| Event::RenderError { page, size, rotation, error });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    pub(crate) fn poll(&mut self, ctx: &Context, zoom: f32, pixels_per_point: f32) -> Option<TextureHandle> {
        if let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Loaded { data, info } => {
                    self.data = Some(data);
                    self.info = Some(info);
                    self.loading = false;
                    self.error = None;
                }
                Event::Rendered { page, size, rotation, image } => {
                    self.pending = None;
                    if page == self.page && rotation == self.rotation {
                        let color = ColorImage::from_rgba_unmultiplied([image.width() as usize, image.height() as usize], image.as_raw());
                        if let Some(texture) = &mut self.texture {
                            texture.set(color, TextureOptions::LINEAR);
                        } else {
                            self.texture = Some(ctx.load_texture(format!("pdf-{}-{}", self.path.display(), page), color, TextureOptions::LINEAR));
                        }
                        self.texture_page = Some(page);
                        self.texture_size = Some(size);
                        self.texture_rotation = Some(rotation);
                    }
                }
                Event::RenderError { page, size, rotation, error } => {
                    self.pending = None;
                    if page == self.page && rotation == self.rotation && self.texture_size != Some(size) { self.error = Some(error); }
                }
                Event::Error(error) => {
                    self.loading = false;
                    self.pending = None;
                    self.error = Some(error);
                }
            }
        }
        if self.error.is_some() { return self.texture.clone(); }
        if let Some(natural) = self.natural() {
            let (w, h) = (natural.x, natural.y);
            let size = target_size((w, h), zoom * pixels_per_point);
            if self.texture_page != Some(self.page) || self.texture_size != Some(size) || self.texture_rotation != Some(self.rotation) {
                if self.pending.is_none() {
                    self.start_render(ctx, size);
                } else if self.pending != Some((self.page, size, self.rotation)) {
                    // The old render may finish; do not launch a new thread
                    // for every wheel/resize frame while it is still working.
                    ctx.request_repaint_after(std::time::Duration::from_millis(40));
                }
            }
        }
        self.texture.clone()
    }

    pub(crate) fn retry(&mut self, ctx: &Context, password: String) {
        if password.is_empty() { return; }
        let (tx, rx) = mpsc::channel();
        self.rx = rx;
        self.password = Some(password.clone());
        self.loading = true;
        self.error = None;
        self.start_load(tx, ctx, Some(password));
    }

    pub(crate) fn is_loading(&self) -> bool { self.loading }
}

fn rotate_image(image: RgbaImage, rotation: u8) -> RgbaImage {
    match rotation % 4 {
        1 => image::imageops::rotate90(&image),
        2 => image::imageops::rotate180(&image),
        3 => image::imageops::rotate270(&image),
        _ => image,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    #[test]
    fn renders_pages_and_detects_misnamed_pdfs() {
        let data = Arc::new(fixture(&[("72 36", "0 0 1 rg 0 0 72 36 re f"), ("36 72", "")]));
        let pdf = load(data.clone(), None).unwrap();
        let info = info(&pdf).unwrap();
        assert_eq!(info.pages, 2);
        assert_eq!(info.sizes, vec![(96.0, 48.0), (48.0, 96.0)]);
        let first = render(data.clone(), 0, (96, 48), None).unwrap();
        assert_eq!(first.dimensions(), (96, 48));
        assert_eq!(first.get_pixel(20, 20).0, [0, 0, 255, 255]);
        assert_eq!(render(data.clone(), 1, (48, 96), None).unwrap().get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert!(render(data.clone(), 2, (1, 1), None).is_err());
        assert!(is_pdf(Path::new("document.PDF")));
        assert!(!is_pdf(Path::new("document.png")));
        let misnamed = std::env::temp_dir().join(format!("thundercraft_pdf_misnamed_{}.jpg", std::process::id()));
        fs::write(&misnamed, &*data).unwrap();
        assert!(is_pdf(&misnamed));
        assert!(!crate::is_image(&misnamed));
        assert!(crate::is_viewable(&misnamed));
        assert_eq!(crate::thumbnails::image_dimensions(&misnamed), Some((96, 48)));
        fs::remove_file(misnamed).unwrap();
    }

    #[test]
    fn caps_large_renders_and_rejects_invalid_pdfs() {
        assert_eq!(target_size((100_000.0, 100_000.0), 1.0), (5657, 5657));
        assert_eq!(target_size((100.0, 200.0), 2.0), (200, 400));
        assert!(load(Arc::new(b"not a PDF".to_vec()), None).is_err());
    }

    #[test]
    fn background_view_loads_and_changes_pages() {
        let path = std::env::temp_dir().join(format!("thundercraft_pdf_view_{}.pdf", std::process::id()));
        fs::write(&path, fixture(&[("72 36", ""), ("36 72", "")])).unwrap();
        assert_eq!(thumbnail(&path, 48, 48).unwrap().dimensions(), (48, 24));
        let ctx = Context::default();
        let mut view = View::new(&path, &ctx);
        let wait = |view: &mut View, size: [usize; 2]| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(texture) = view.poll(&ctx, 1.0, 1.0) {
                    if texture.size() == size { break; }
                }
                assert!(std::time::Instant::now() < deadline, "PDF render timed out: {:?}", view.error());
                thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        wait(&mut view, [96, 48]);
        assert_eq!(view.pages(), Some(2));
        view.set_page(1);
        wait(&mut view, [48, 96]);
        assert_eq!(view.page(), 1);
        view.set_page(2);
        assert_eq!(view.page(), 1);
        fs::remove_file(path).unwrap();
    }
}
