use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use image::{AnimationDecoder, RgbaImage};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format { Gif, Png, WebP }

struct Frame {
    image: RgbaImage,
    delay: Duration,
}

enum Event {
    Frame(Frame),
    Done,
    Error(String),
}

fn format(path: &Path) -> Option<Format> {
    match crate::thumbnails::sniff_format_code(path)? {
        "GIF" => Some(Format::Gif),
        "PNG" => Some(Format::Png),
        "WEBP" => Some(Format::WebP),
        _ => None,
    }
}

fn gif_block<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = *bytes.get(*pos)? as usize;
    *pos += 1;
    let end = pos.checked_add(len)?;
    let data = bytes.get(*pos..end)?;
    *pos = end;
    Some(data)
}

fn gif_loop_extension(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 13 { return None; }
    let mut pos = 13;
    if bytes[10] & 0x80 != 0 { pos += 3 * (1usize << ((bytes[10] & 7) + 1)); }
    while let Some(&kind) = bytes.get(pos) {
        pos += 1;
        match kind {
            0x21 => {
                let Some(&label) = bytes.get(pos) else { break; };
                pos += 1;
                let Some(first) = gif_block(bytes, &mut pos) else { break; };
                let netscape = label == 0xff && (first == b"NETSCAPE2.0" || first == b"ANIMEXTS1.0");
                loop {
                    let Some(data) = gif_block(bytes, &mut pos) else { return None; };
                    if data.is_empty() { break; }
                    if netscape && data.len() == 3 && data[0] == 1 { return Some(u16::from_le_bytes([data[1], data[2]])); }
                }
            }
            0x2c => {
                let Some(&flags) = pos.checked_add(8).and_then(|i| bytes.get(i)) else { break; };
                pos += 9;
                if flags & 0x80 != 0 { pos += 3 * (1usize << ((flags & 7) + 1)); }
                pos += 1; // LZW minimum code size
                loop {
                    let Some(data) = gif_block(bytes, &mut pos) else { return None; };
                    if data.is_empty() { break; }
                }
            }
            0x3b => break,
            _ => break,
        }
    }
    None
}

fn animation<'a>(bytes: &'a [u8], format: Format) -> Result<Option<(Option<u32>, image::Frames<'a>)>, String> {
    let reader = Cursor::new(bytes);
    let (count, frames) = match format {
        Format::Gif => {
            let decoder = image::codecs::gif::GifDecoder::new(reader).map_err(|e| e.to_string())?;
            // image 0.25 maps both "no extension" and an explicit zero to
            // infinite. GIFs without the extension play just once.
            let count = match gif_loop_extension(bytes) {
                None => Some(1),
                Some(0) => None,
                Some(n) => Some(u32::from(n) + 1),
            };
            (count, decoder.into_frames())
        }
        Format::Png => {
            let decoder = image::codecs::png::PngDecoder::new(reader).map_err(|e| e.to_string())?;
            if !decoder.is_apng().map_err(|e| e.to_string())? { return Ok(None); }
            let decoder = decoder.apng().map_err(|e| e.to_string())?;
            let count = loop_count(decoder.loop_count());
            (count, decoder.into_frames())
        }
        Format::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(reader).map_err(|e| e.to_string())?;
            if !decoder.has_animation() { return Ok(None); }
            let count = loop_count(decoder.loop_count());
            (count, decoder.into_frames())
        }
    };
    Ok(Some((count, frames)))
}

fn loop_count(count: image::metadata::LoopCount) -> Option<u32> {
    match count {
        image::metadata::LoopCount::Infinite => None,
        image::metadata::LoopCount::Finite(n) => Some(n.get()),
    }
}

fn frame(frame: image::Frame, format: Format) -> Frame {
    let delay = Duration::from(frame.delay());
    Frame {
        image: frame.into_buffer(),
        delay: if delay.is_zero() && format == Format::Gif {
            Duration::from_millis(100)
        } else {
            delay.max(Duration::from_millis(10))
        },
    }
}

fn read_frames(path: &Path, format: Format, send: &mut impl FnMut(Event) -> bool) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let Some((plays, mut frames)) = animation(&bytes, format)? else { return Ok(()); };
    let first = match frames.next().transpose().map_err(|e| e.to_string())? {
        Some(first) => first,
        None => return Ok(()),
    };
    // GIF has no animation flag. One frame (including a static GIF) should
    // stay on the normal still-image path, with no extra texture or repaint.
    let second = match frames.next().transpose().map_err(|e| e.to_string())? {
        Some(second) => second,
        None => return Ok(()),
    };
    if !send(Event::Frame(frame(first, format))) || !send(Event::Frame(frame(second, format))) { return Ok(()); }
    for item in frames {
        if !send(Event::Frame(frame(item.map_err(|e| e.to_string())?, format))) { return Ok(()); }
    }
    let mut played = 1u32;
    while plays.map_or(true, |n| played < n) {
        played = played.saturating_add(1);
        // Reopen the same bytes instead of retaining every full-size frame
        // for a loop. The bounded channel keeps memory use independent of
        // animation length and lets a new selection cancel old decoding.
        let Some((_, frames)) = animation(&bytes, format)? else { break; };
        for item in frames {
            if !send(Event::Frame(frame(item.map_err(|e| e.to_string())?, format))) { return Ok(()); }
        }
    }
    Ok(())
}

struct Player {
    rx: mpsc::Receiver<Event>,
    cancel: Arc<AtomicBool>,
    texture: Option<TextureHandle>,
    next: Option<Frame>,
    due: Option<Instant>,
    pause_remaining: Option<Duration>,
    paused: bool,
    finished: bool,
}

impl Player {
    fn new(path: &Path, format: Format, ctx: &Context) -> Self {
        let (tx, rx) = mpsc::sync_channel(2);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let path = path.to_path_buf();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut send = |event| {
                if worker_cancel.load(Ordering::Relaxed) { return false; }
                if tx.send(event).is_err() { return false; }
                ctx.request_repaint();
                true
            };
            if let Err(error) = read_frames(&path, format, &mut send) {
                send(Event::Error(error));
            } else {
                send(Event::Done);
            }
        });
        Self { rx, cancel, texture: None, next: None, due: None, pause_remaining: None, paused: false, finished: false }
    }

    fn show(&mut self, frame: Frame, ctx: &Context, path: &Path) {
        let size = [frame.image.width() as usize, frame.image.height() as usize];
        let image = ColorImage::from_rgba_unmultiplied(size, frame.image.as_raw());
        if let Some(texture) = &mut self.texture {
            texture.set(image, TextureOptions::LINEAR);
        } else {
            self.texture = Some(ctx.load_texture(format!("animation-{}", path.display()), image, TextureOptions::LINEAR));
        }
        self.due = Some(Instant::now() + frame.delay);
    }

    fn poll(&mut self, ctx: &Context, path: &Path, paused: bool) -> Option<String> {
        if paused != self.paused {
            if paused {
                self.pause_remaining = self.due.map(|due| due.saturating_duration_since(Instant::now()));
            } else if let Some(remaining) = self.pause_remaining.take() {
                self.due = Some(Instant::now() + remaining);
            }
            self.paused = paused;
        }
        if paused { return None; }
        if let Some(due) = self.due {
            if Instant::now() >= due {
                if let Some(frame) = self.next.take() {
                    self.show(frame, ctx, path);
                } else if self.finished {
                    self.due = None;
                }
            }
        }
        if self.next.is_none() && !self.finished {
            match self.rx.try_recv() {
                Ok(Event::Frame(frame)) => {
                    if self.texture.is_none() {
                        self.show(frame, ctx, path);
                    } else {
                        self.next = Some(frame);
                        if self.due.is_some_and(|due| Instant::now() >= due) {
                            if let Some(frame) = self.next.take() { self.show(frame, ctx, path); }
                        }
                    }
                }
                Ok(Event::Done) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.finished = true;
                    if self.next.is_none() { self.due = None; }
                }
                Ok(Event::Error(error)) => {
                    self.finished = true;
                    if self.next.is_none() { self.due = None; }
                    return Some(error);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(due) = self.due {
            ctx.request_repaint_after(due.saturating_duration_since(Instant::now()).max(Duration::from_millis(10)));
        }
        None
    }
}

impl Drop for Player {
    fn drop(&mut self) { self.cancel.store(true, Ordering::Relaxed); }
}

pub(crate) struct View {
    path: PathBuf,
    player: Option<Player>,
}

impl View {
    pub(crate) fn new(path: &Path, ctx: &Context) -> Self {
        Self { path: path.to_path_buf(), player: format(path).map(|f| Player::new(path, f, ctx)) }
    }

    pub(crate) fn is_for(&self, path: &Path) -> bool { self.path == path }

    pub(crate) fn poll(&mut self, ctx: &Context, paused: bool) -> (Option<TextureHandle>, Option<String>) {
        let Some(player) = &mut self.player else { return (None, None); };
        let error = player.poll(ctx, &self.path, paused);
        (player.texture.clone(), error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn pixel(color: [u8; 4]) -> RgbaImage { RgbaImage::from_pixel(2, 2, Rgba(color)) }

    fn gif(colors: &[[u8; 4]], repeat: image::codecs::gif::Repeat) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        encoder.set_repeat(repeat).unwrap();
        for (i, color) in colors.iter().enumerate() {
            encoder.encode_frame(image::Frame::from_parts(pixel(*color), 0, 0, image::Delay::from_numer_denom_ms((i as u32 + 1) * 20, 1))).unwrap();
        }
        drop(encoder);
        bytes
    }

    fn png(colors: &[[u8; 4]], plays: u32, poster: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            if plays > 0 { encoder.set_animated(colors.len() as u32, plays).unwrap(); }
            if poster { encoder.set_sep_def_img(true).unwrap(); }
            let mut writer = encoder.write_header().unwrap();
            if poster { writer.write_image_data(pixel([0, 0, 255, 255]).as_raw()).unwrap(); }
            for (i, color) in colors.iter().enumerate() {
                if plays > 0 { writer.set_frame_delay(i as u16 + 1, 10).unwrap(); }
                writer.write_image_data(pixel(*color).as_raw()).unwrap();
            }
            writer.finish().unwrap();
        }
        bytes
    }

    fn chunk(bytes: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        if data.len() % 2 != 0 { bytes.push(0); }
    }

    fn webp(colors: &[[u8; 4]], animated: bool, loops: u16) -> Vec<u8> {
        let mut frames = Vec::new();
        for color in colors {
            let mut bytes = Vec::new();
            image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
                .encode(pixel(*color).as_raw(), 2, 2, image::ExtendedColorType::Rgba8).unwrap();
            if !animated { return bytes; }
            let mut frame = vec![0; 16];
            frame[6..9].copy_from_slice(&[1, 0, 0]); // width minus one
            frame[9..12].copy_from_slice(&[1, 0, 0]); // height minus one
            frame[12..15].copy_from_slice(&[40, 0, 0]); // duration in milliseconds
            frame.extend_from_slice(&bytes[12..]);
            chunk(&mut frames, b"ANMF", &frame);
        }
        let mut body = Vec::new();
        chunk(&mut body, b"VP8X", &[0x12, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
        let mut anim = vec![0, 0, 0, 0];
        anim.extend_from_slice(&loops.to_le_bytes());
        chunk(&mut body, b"ANIM", &anim);
        body.extend_from_slice(&frames);
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(&body);
        bytes
    }

    fn fixture(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("thundercraft_animation_{tag}_{}.jpg", std::process::id()));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn frames(path: &Path, format: Format) -> Vec<Frame> {
        let mut out = Vec::new();
        read_frames(path, format, &mut |event| {
            if let Event::Frame(frame) = event { out.push(frame); }
            true
        }).unwrap();
        out
    }

    #[test]
    fn gif_composites_offsets_and_honors_repeat_and_delays() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let path = fixture("gif", &gif(&[red, blue], image::codecs::gif::Repeat::Finite(1)));
        assert_eq!(format(&path), Some(Format::Gif));
        let out = frames(&path, Format::Gif);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].image.get_pixel(0, 0).0, red);
        assert_eq!(out[1].image.get_pixel(0, 0).0, blue);
        assert_eq!(out[2].image.get_pixel(0, 0).0, red);
        assert_eq!(out[3].image.get_pixel(0, 0).0, blue);
        assert_eq!(out[0].delay, Duration::from_millis(20));
        assert_eq!(out[1].delay, Duration::from_millis(40));
        fs::remove_file(path).unwrap();
        let path = fixture("gif_static", &gif(&[red], image::codecs::gif::Repeat::Infinite));
        assert!(frames(&path, Format::Gif).is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn gif_without_loop_extension_plays_once_and_explicit_zero_repeats() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let path = fixture("gif_once", &gif(&[red, blue], image::codecs::gif::Repeat::Finite(0)));
        assert_eq!(gif_loop_extension(&fs::read(&path).unwrap()), None);
        assert_eq!(frames(&path, Format::Gif).len(), 2);
        fs::remove_file(path).unwrap();

        let path = fixture("gif_infinite", &gif(&[red, blue], image::codecs::gif::Repeat::Infinite));
        assert_eq!(gif_loop_extension(&fs::read(&path).unwrap()), Some(0));
        let mut count = 0;
        read_frames(&path, Format::Gif, &mut |event| {
            if matches!(event, Event::Frame(_)) { count += 1; }
            count < 5
        }).unwrap();
        assert_eq!(count, 5);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn gif_offsets_are_composited_on_the_canvas() {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            encoder.encode_frame(image::Frame::from_parts(pixel([255, 0, 0, 255]), 0, 0, image::Delay::from_numer_denom_ms(20, 1))).unwrap();
            let small = RgbaImage::from_pixel(1, 1, Rgba([0, 0, 255, 255]));
            encoder.encode_frame(image::Frame::from_parts(small, 1, 1, image::Delay::from_numer_denom_ms(20, 1))).unwrap();
        }
        // image's GIF encoder does not copy frame offsets and always uses
        // Background disposal; patch those two descriptor fields in the fixture.
        let control = bytes.windows(3).position(|w| w == [0x21, 0xf9, 4]).unwrap();
        bytes[control + 3] = (bytes[control + 3] & !0x1c) | (1 << 2);
        let descriptor = bytes.windows(10).rposition(|w| w[..9] == [0x2c, 0, 0, 0, 0, 1, 0, 1, 0] && w[9] & 0x80 != 0).unwrap();
        bytes[descriptor + 1] = 1;
        bytes[descriptor + 3] = 1;
        let path = fixture("gif_offsets", &bytes);
        let out = frames(&path, Format::Gif);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].image.dimensions(), (2, 2));
        assert_eq!(out[1].image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(out[1].image.get_pixel(1, 1).0, [0, 0, 255, 255]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn apng_uses_animation_frames_not_the_separate_poster() {
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let path = fixture("apng", &png(&[red, green], 2, true));
        assert_eq!(format(&path), Some(Format::Png));
        assert_eq!(crate::thumbnails::open_image(&path).unwrap().to_rgba8().get_pixel(0, 0).0, [0, 0, 255, 255]);
        let out = frames(&path, Format::Png);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].image.get_pixel(0, 0).0, red);
        assert_eq!(out[1].image.get_pixel(0, 0).0, green);
        assert_eq!(out[2].image.get_pixel(0, 0).0, red);
        assert_eq!(out[0].delay, Duration::from_millis(100));
        fs::remove_file(path).unwrap();
        let path = fixture("png_static", &png(&[red], 0, false));
        assert!(frames(&path, Format::Png).is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn webp_plays_frames_and_static_webp_stays_static() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let path = fixture("webp", &webp(&[red, blue], true, 2));
        assert_eq!(format(&path), Some(Format::WebP));
        let out = frames(&path, Format::WebP);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].image.get_pixel(0, 0).0, red);
        assert_eq!(out[1].image.get_pixel(0, 0).0, blue);
        assert_eq!(out[0].delay, Duration::from_millis(40));
        fs::remove_file(path).unwrap();
        let path = fixture("webp_static", &webp(&[red], false, 0));
        assert!(frames(&path, Format::WebP).is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn playback_stops_at_the_last_frame_and_restarts_on_reentry() {
        let ctx = Context::default();
        let (tx, rx) = mpsc::sync_channel(2);
        let path = PathBuf::from("test.gif");
        let mut player = Player { rx, cancel: Arc::new(AtomicBool::new(false)), texture: None, next: None, due: None, pause_remaining: None, paused: false, finished: false };
        tx.send(Event::Frame(Frame { image: pixel([255, 0, 0, 255]), delay: Duration::from_millis(1000) })).unwrap();
        player.poll(&ctx, &path, false);
        assert!(player.texture.is_some());
        tx.send(Event::Frame(Frame { image: pixel([0, 0, 255, 255]), delay: Duration::from_millis(1000) })).unwrap();
        player.poll(&ctx, &path, true);
        assert!(player.next.is_none());
        player.poll(&ctx, &path, false);
        assert!(player.next.is_some());
        player.due = Some(Instant::now() - Duration::from_millis(1));
        player.poll(&ctx, &path, false);
        assert!(player.next.is_none());
        assert_eq!(player.texture.as_ref().unwrap().size(), [2, 2]);
        tx.send(Event::Done).unwrap();
        player.poll(&ctx, &path, false);
        assert!(player.finished);
        assert!(player.due.is_none());
        drop(player);
        let view = View::new(&path, &ctx);
        assert!(view.player.is_none());
    }
}
