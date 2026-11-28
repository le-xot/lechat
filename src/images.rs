use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use egui::{
    ColorImage, TextureHandle, TextureOptions,
    load::{
        BytesPoll, LoadError, SizeHint, SizedTexture, TextureLoadResult, TextureLoader,
        TexturePoll,
    },
    mutex::Mutex,
};
use image_webp::WebPDecoder;

const MAX_FRAMES: u32 = 120;

/// Animation rate shared by every emote in the feed, in frames per second.
///
/// A global tick keeps the redraw rate independent of how many animated emotes
/// are on screen: with a per-emote timer the feed is redrawn on the earliest
/// deadline of them all, which is every display frame once enough emotes are
/// visible.
pub const ANIMATION_FPS: f32 = 15.0;
pub const MIN_FPS: f32 = 5.0;
pub const MAX_FPS: f32 = 30.0;

/// Frame shown at `seconds` of the global animation clock.
pub fn frame_index(seconds: f64, frames: usize, fps: f32) -> usize {
    if frames <= 1 {
        return 0;
    }
    let fps = f64::from(fps.clamp(MIN_FPS, MAX_FPS));
    let ticks = (seconds.max(0.0) * fps) as u64;
    (ticks % frames as u64) as usize
}

/// Time left until the next animation tick.
pub fn next_tick(seconds: f64, fps: f32) -> Duration {
    let fps = f64::from(fps.clamp(MIN_FPS, MAX_FPS));
    let period = 1.0 / fps;
    let phase = seconds.max(0.0) % period;
    Duration::from_secs_f64((period - phase).max(0.001))
}

pub fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

#[derive(Clone)]
struct AnimatedWebp {
    frames: Vec<Arc<ColorImage>>,
    /// Texel size as stored in the file, before decoding to the painted size.
    source: [usize; 2],
}

impl AnimatedWebp {
    /// Decodes the animation at the size it is about to be painted at.
    ///
    /// The source emote is usually larger than the row it ends up in (7TV ships
    /// 112 px art for a ~25–50 px cell), and holding 120 full-size RGBA frames
    /// costs megabytes per emote. `hint` is in physical pixels, so it already
    /// accounts for HiDPI scaling.
    fn decode(bytes: &[u8], hint: SizeHint) -> Result<Self, String> {
        let mut decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let (width, height) = decoder.dimensions();
        let (width, height) = (width as usize, height as usize);
        let buffer_len = decoder
            .output_buffer_size()
            .unwrap_or(width * height * 4);
        let mut buffer = vec![0u8; buffer_len];
        let mut frames = Vec::new();

        let target = target_size(hint, [width, height]);
        let animated = decoder.is_animated();
        let count = if animated {
            decoder.num_frames().clamp(1, MAX_FRAMES)
        } else {
            1
        };

        for _ in 0..count {
            if animated {
                decoder.read_frame(&mut buffer).map_err(|e| e.to_string())?;
            } else {
                decoder
                    .read_image(&mut buffer)
                    .map_err(|e| e.to_string())?;
            }
            let frame = to_color_image(&buffer, width, height)?;
            frames.push(Arc::new(match target {
                Some((target_width, target_height)) => {
                    downscale(&frame, target_width, target_height)
                }
                None => frame,
            }));
        }

        Ok(Self {
            frames,
            source: [width, height],
        })
    }

    fn size(&self) -> egui::Vec2 {
        let [width, height] = self.frames[0].size;
        egui::vec2(width as f32, height as f32)
    }

    /// Height of the decoded frames, in texels.
    fn height(&self) -> usize {
        self.frames[0].size[1]
    }

    /// Original texel size of the file.
    fn source(&self) -> [usize; 2] {
        self.source
    }

    fn byte_len(&self) -> usize {
        self.frames
            .iter()
            .map(|frame| frame.pixels.len() * std::mem::size_of::<egui::Color32>())
            .sum()
    }
}

/// Decoded heights are rounded up to this step, so dragging the emote-size
/// slider does not re-decode every animation on every pixel of movement.
const DECODE_STEP_PX: usize = 16;

/// Height in texels that `hint` asks for, never larger than the source.
///
/// `SizeHint` is already in physical pixels (egui multiplies by
/// `pixels_per_point` before calling a texture loader), so display scaling
/// must not be applied here twice.
fn wanted_height(hint: SizeHint, source: [usize; 2]) -> usize {
    let [source_width, source_height] = source;
    let wanted = match hint {
        SizeHint::Scale(scale) => (source_height as f32 * scale.0).round() as usize,
        SizeHint::Height(height) => height as usize,
        SizeHint::Width(width) => {
            (width as usize * source_height) / source_width.max(1)
        }
        SizeHint::Size {
            width,
            height,
            maintain_aspect_ratio,
        } if maintain_aspect_ratio => {
            let by_width = (width as usize * source_height) / source_width.max(1);
            (height as usize).min(by_width)
        }
        SizeHint::Size { height, .. } => height as usize,
    };
    // Never upscale: the source size is as large as the art gets. `max(1)`
    // keeps a junk hint from asking for a zero-height texture.
    let wanted = wanted.min(source_height).max(1);
    wanted.next_multiple_of(DECODE_STEP_PX).min(source_height)
}

/// Texel size to decode to, or `None` when the source size is already right.
fn target_size(hint: SizeHint, source: [usize; 2]) -> Option<(usize, usize)> {
    let [source_width, source_height] = source;
    if source_width == 0 || source_height == 0 {
        return None;
    }
    let height = wanted_height(hint, source);
    if height >= source_height {
        return None;
    }
    let width = ((source_width * height) as f32 / source_height as f32).round() as usize;
    Some((width.max(1), height))
}

/// Box filter down to `width`×`height`.
///
/// `Color32` is premultiplied, so averaging the channels is exactly what
/// compositing a smaller version of the image would produce.
fn downscale(image: &ColorImage, width: usize, height: usize) -> ColorImage {
    let [source_width, source_height] = image.size;
    let mut pixels = Vec::with_capacity(width * height);
    for row in 0..height {
        let (top, bottom) = span(row, source_height, height);
        for column in 0..width {
            let (left, right) = span(column, source_width, width);
            let mut sum = [0u32; 4];
            for y in top..bottom {
                for x in left..right {
                    let [r, g, b, a] = image.pixels[y * source_width + x].to_array();
                    sum[0] += u32::from(r);
                    sum[1] += u32::from(g);
                    sum[2] += u32::from(b);
                    sum[3] += u32::from(a);
                }
            }
            let count = ((right - left) * (bottom - top)) as u32;
            pixels.push(egui::Color32::from_rgba_premultiplied(
                (sum[0] / count) as u8,
                (sum[1] / count) as u8,
                (sum[2] / count) as u8,
                (sum[3] / count) as u8,
            ));
        }
    }
    ColorImage::new([width, height], pixels)
}

/// Source texels covered by texel `index` of `target`, at least one of them.
fn span(index: usize, source: usize, target: usize) -> (usize, usize) {
    let start = (index * source / target).min(source.saturating_sub(1));
    let end = ((index + 1) * source / target).max(start + 1).min(source);
    (start, end)
}

/// One texture and all decoded frames of a single emote.
///
/// egui's animated-image path asks for `uri#frame` and would otherwise upload a
/// separate texture for every frame of every emote ever shown; we keep one
/// texture and rewrite it whenever the frame changes.
struct Animated {
    webp: Arc<AnimatedWebp>,
    handle: TextureHandle,
    shown: usize,
}

impl Animated {
    fn show(&mut self, index: usize, options: TextureOptions) {
        let index = index % self.webp.frames.len();
        if index != self.shown {
            self.handle
                .set(self.webp.frames[index].as_ref().clone(), options);
            self.shown = index;
        }
    }

    fn texture(&self) -> SizedTexture {
        SizedTexture::new(self.handle.id(), self.webp.size())
    }
}

fn to_color_image(buffer: &[u8], width: usize, height: usize) -> Result<ColorImage, String> {
    let pixels = width * height;
    if buffer.len() >= pixels * 4 {
        return Ok(ColorImage::from_rgba_unmultiplied(
            [width, height],
            &buffer[..pixels * 4],
        ));
    }
    if buffer.len() >= pixels * 3 {
        let mut rgba = Vec::with_capacity(pixels * 4);
        let (chunks, _) = buffer[..pixels * 3].as_chunks::<3>();
        for chunk in chunks {
            rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
        }
        return Ok(ColorImage::from_rgba_unmultiplied([width, height], &rgba));
    }
    Err(format!(
        "webp: неожиданный размер буфера {} для {}x{}",
        buffer.len(),
        width,
        height
    ))
}

type Entry = Result<Animated, String>;

pub struct WebpAnimationLoader {
    cache: Mutex<HashMap<String, Entry>>,
    painted: Mutex<HashSet<String>>,
    animate: AtomicBool,
    fps: AtomicU32,
}

impl Default for WebpAnimationLoader {
    fn default() -> Self {
        Self {
            cache: Mutex::default(),
            painted: Mutex::default(),
            animate: AtomicBool::new(true),
            fps: AtomicU32::new(ANIMATION_FPS.to_bits()),
        }
    }
}

impl WebpAnimationLoader {
    pub const ID: &'static str = "lechat_webp_animation";

    /// Emote animation settings come from the config and can change while the
    /// app runs, so they live behind atomics that the UI thread writes and the
    /// paint path reads.
    pub fn set_animation(&self, animate: bool, fps: f32) {
        self.animate.store(animate, Ordering::Relaxed);
        self.fps
            .store(fps.clamp(MIN_FPS, MAX_FPS).to_bits(), Ordering::Relaxed);
    }

    pub fn animation_enabled(&self) -> bool {
        self.animate.load(Ordering::Relaxed)
    }

    pub fn fps(&self) -> f32 {
        let fps = f32::from_bits(self.fps.load(Ordering::Relaxed));
        if fps.is_finite() {
            fps.clamp(MIN_FPS, MAX_FPS)
        } else {
            ANIMATION_FPS
        }
    }

    /// Bytes of decoded animation frames currently held.
    pub fn cached_bytes(&self) -> usize {
        self.cache
            .lock()
            .values()
            .filter_map(|entry| entry.as_ref().ok())
            .map(|animated| animated.webp.byte_len())
            .sum()
    }

    /// Emotes that were painted since the last call. Only painted emotes need
    /// their pixels; everything else in the feed is invisible.
    pub fn take_painted(&self) -> HashSet<String> {
        std::mem::take(&mut *self.painted.lock())
    }

    /// Returns the texture for the frame that is due at this moment.
    ///
    /// The frame index is derived from the global animation clock instead of a
    /// timer per emote, so a feed full of animated emotes still costs one
    /// redraw per tick rather than one per emote.
    fn cached(&self, ctx: &egui::Context, uri: &str, options: TextureOptions) -> TextureLoadResult {
        self.painted.lock().insert(uri.to_string());
        let now = ctx.input(|input| input.time);
        let fps = self.fps();
        let mut cache = self.cache.lock();
        match cache.get_mut(uri) {
            Some(Ok(animated)) => {
                if self.animation_enabled() {
                    animated.show(frame_index(now, animated.webp.frames.len(), fps), options);
                    if animated.webp.frames.len() > 1 {
                        ctx.request_repaint_after(next_tick(now, fps));
                    }
                }
                Ok(TexturePoll::Ready {
                    texture: animated.texture(),
                })
            }
            Some(Err(err)) => Err(LoadError::Loading(err.clone())),
            None => Err(LoadError::NotSupported),
        }
    }

    fn insert(
        &self,
        ctx: &egui::Context,
        uri: &str,
        options: TextureOptions,
        decoded: Result<AnimatedWebp, String>,
    ) -> TextureLoadResult {
        match decoded {
            Ok(webp) => {
                let handle = ctx.load_texture(uri, webp.frames[0].as_ref().clone(), options);
                let animated = Animated {
                    webp: Arc::new(webp),
                    handle,
                    shown: 0,
                };
                self.cache.lock().insert(uri.to_string(), Ok(animated));
                self.cached(ctx, uri, options)
            }
            Err(err) => {
                self.cache
                    .lock()
                    .insert(uri.to_string(), Err(err.clone()));
                Err(LoadError::Loading(err))
            }
        }
    }
}

impl TextureLoader for WebpAnimationLoader {
    fn id(&self) -> &str {
        Self::ID
    }

    fn load(
        &self,
        ctx: &egui::Context,
        frame_uri: &str,
        options: TextureOptions,
        hint: SizeHint,
    ) -> TextureLoadResult {
        let Ok((uri, _index)) = egui::decode_animated_image_uri(frame_uri) else {
            return Err(LoadError::NotSupported);
        };

        // Frames are decoded at the size they are painted at, so a cached emote
        // stays good enough only while the window does not grow it. The check
        // goes through the source size: comparing against the decoded one would
        // clamp every later request and the emote would never get its pixels back.
        let decode_needed = {
            let cache = self.cache.lock();
            match cache.get(uri) {
                Some(Ok(animated)) => {
                    wanted_height(hint, animated.webp.source()) > animated.webp.height()
                }
                Some(Err(err)) => return Err(LoadError::Loading(err.clone())),
                None => true,
            }
        };
        if !decode_needed {
            return self.cached(ctx, uri, options);
        }

        match ctx.try_load_bytes(uri) {
            Ok(BytesPoll::Ready { bytes, .. }) => {
                if !is_webp(&bytes) {
                    return Err(LoadError::NotSupported);
                }
                self.insert(ctx, uri, options, AnimatedWebp::decode(&bytes, hint))
            }
            Ok(BytesPoll::Pending { size }) => Ok(TexturePoll::Pending { size }),
            Err(err) => Err(err),
        }
    }

    fn forget(&self, uri: &str) {
        let base = egui::decode_animated_image_uri(uri).map_or(uri, |(base, _)| base);
        self.cache.lock().remove(base);
    }

    fn forget_all(&self) {
        self.cache.lock().clear();
    }

    fn byte_size(&self) -> usize {
        self.cached_bytes()
    }
}

/// Bounds the decoded frames and textures that egui never releases on its own:
/// emotes leave the feed after `MAX_ENTRIES` messages, but their pixels stay
/// cached forever.
///
/// Tracks when every URI was last on screen and reports the ones that are safe
/// to forget.
pub struct ImageCache {
    last_seen: HashMap<String, f64>,
    grace_secs: f64,
    budget_bytes: usize,
}

impl ImageCache {
    /// Long enough for a message to come back into view after a scroll.
    pub const GRACE_SECS: f64 = 180.0;
    pub const BUDGET_BYTES: usize = 48 * 1024 * 1024;

    pub fn new() -> Self {
        Self::with_limits(Self::GRACE_SECS, Self::BUDGET_BYTES)
    }

    pub fn with_limits(grace_secs: f64, budget_bytes: usize) -> Self {
        Self {
            last_seen: HashMap::new(),
            grace_secs,
            budget_bytes,
        }
    }

    /// Marks every `used` URI as seen at `now` (seconds).
    pub fn touch(&mut self, now: f64, used: &HashSet<String>) {
        for uri in used {
            self.last_seen.insert(uri.clone(), now);
        }
    }

    /// URIs to forget: everything that left the feed more than `grace_secs`
    /// ago, or — once `cached_bytes` is over budget — everything that is not on
    /// screen right now. Forgetting is reported once.
    pub fn evict(&mut self, now: f64, used: &HashSet<String>, cached_bytes: usize) -> Vec<String> {
        let urgent = cached_bytes > self.budget_bytes;
        let mut victims = Vec::new();
        self.last_seen.retain(|uri, seen| {
            let keep = used.contains(uri) || (!urgent && now - *seen < self.grace_secs);
            if !keep {
                victims.push(uri.clone());
            }
            keep
        });
        victims.sort();
        victims
    }

    #[allow(dead_code)]
    pub fn tracked(&self) -> usize {
        self.last_seen.len()
    }
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animation_advances_one_frame_per_tick() {
        assert_eq!(frame_index(0.0, 4, 10.0), 0);
        assert_eq!(frame_index(0.099, 4, 10.0), 0);
        assert_eq!(frame_index(0.1, 4, 10.0), 1);
        assert_eq!(frame_index(0.35, 4, 10.0), 3);
        // Loops around after the last frame.
        assert_eq!(frame_index(0.4, 4, 10.0), 0);
    }

    #[test]
    fn static_image_never_advances() {
        assert_eq!(frame_index(1234.5, 1, 10.0), 0);
    }

    #[test]
    fn next_tick_is_within_one_period() {
        assert_eq!(next_tick(0.0, 10.0), Duration::from_millis(100));
        let delay = next_tick(0.08, 10.0);
        assert!(delay > Duration::ZERO);
        assert!(delay <= Duration::from_millis(20));
    }

    #[test]
    fn animation_settings_are_shared_with_the_loader() {
        let loader = WebpAnimationLoader::default();
        assert!(loader.animation_enabled());
        assert_eq!(loader.fps(), ANIMATION_FPS);
        loader.set_animation(false, 8.0);
        assert!(!loader.animation_enabled());
        assert_eq!(loader.fps(), 8.0);
        // Junk from a hand-edited config must not produce a zero-length tick.
        loader.set_animation(true, 0.0);
        assert!(loader.fps() >= MIN_FPS);
        loader.set_animation(true, 1000.0);
        assert!(loader.fps() <= MAX_FPS);
    }

    #[test]
    fn detects_webp_header() {
        assert!(is_webp(b"RIFF\x24\x00\x00\x00WEBPVP8 "));
        assert!(!is_webp(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_webp(b"RIFF"));
    }

    #[test]
    fn ignores_non_webp_for_animation() {
        assert!(!is_webp(b"GIF89a"));
    }

    #[test]
    fn converts_rgb_buffer_without_panicking() {
        let image = to_color_image(&[1, 2, 3, 4, 5, 6], 2, 1).unwrap();
        assert_eq!(image.size, [2, 1]);
        assert_eq!(image.pixels[0], egui::Color32::from_rgb(1, 2, 3));
        assert_eq!(image.pixels[1], egui::Color32::from_rgb(4, 5, 6));
    }

    #[test]
    fn rejects_short_buffer() {
        assert!(to_color_image(&[1, 2, 3], 4, 4).is_err());
    }

    fn uris(items: &[&str]) -> HashSet<String> {
        items.iter().map(|uri| (*uri).to_string()).collect()
    }

    #[test]
    fn keeps_images_that_stay_on_screen() {
        let mut cache = ImageCache::with_limits(60.0, 1024);
        cache.touch(0.0, &uris(&["a"]));
        assert!(cache.evict(10_000.0, &uris(&["a"]), 0).is_empty());
        assert_eq!(cache.tracked(), 1);
    }

    #[test]
    fn forgets_images_after_grace() {
        let mut cache = ImageCache::with_limits(60.0, 1024);
        cache.touch(100.0, &uris(&["a", "b"]));
        assert!(cache.evict(130.0, &uris(&[]), 0).is_empty());
        assert_eq!(cache.evict(200.0, &uris(&[]), 0), vec!["a", "b"]);
        assert_eq!(cache.tracked(), 0);
    }

    #[test]
    fn reports_each_forgotten_image_once() {
        let mut cache = ImageCache::with_limits(60.0, 1024);
        cache.touch(0.0, &uris(&["a"]));
        assert_eq!(cache.evict(120.0, &uris(&[]), 0), vec!["a"]);
        assert!(cache.evict(120.0, &uris(&[]), 0).is_empty());
    }

    #[test]
    fn budget_forgets_hidden_images_immediately() {
        let mut cache = ImageCache::with_limits(600.0, 1024);
        cache.touch(0.0, &uris(&["a", "b"]));
        assert_eq!(cache.evict(1.0, &uris(&["a"]), 2048), vec!["b"]);
    }

    #[test]
    fn budget_never_forgets_visible_images() {
        let mut cache = ImageCache::with_limits(600.0, 0);
        cache.touch(0.0, &uris(&["a"]));
        assert!(cache.evict(1.0, &uris(&["a"]), 1_000_000).is_empty());
    }

    #[test]
    fn forgotten_image_can_be_tracked_again() {
        let mut cache = ImageCache::with_limits(60.0, 1024);
        cache.touch(0.0, &uris(&["a"]));
        assert_eq!(cache.evict(120.0, &uris(&[]), 0), vec!["a"]);
        cache.touch(120.0, &uris(&["a"]));
        assert!(cache.evict(150.0, &uris(&["a"]), 0).is_empty());
    }

    /// A lossless WebP of a checkerboard; big enough to be downscaled.
    fn encode_webp(size: [u32; 2]) -> Vec<u8> {
        let mut pixels = Vec::with_capacity((size[0] * size[1] * 4) as usize);
        for y in 0..size[1] {
            for x in 0..size[0] {
                let value = if (x + y) % 2 == 0 { 0u8 } else { 255 };
                pixels.extend_from_slice(&[value, value, value, 255]);
            }
        }
        let mut bytes = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
            .encode(&pixels, size[0], size[1], image::ExtendedColorType::Rgba8)
            .expect("webp encoder");
        bytes
    }

    #[test]
    fn decodes_frames_at_the_painted_size() {
        let bytes = encode_webp([64, 64]);
        let hint = SizeHint::Size {
            width: 32,
            height: 32,
            maintain_aspect_ratio: true,
        };
        let animated = AnimatedWebp::decode(&bytes, hint).expect("decode");
        assert_eq!(animated.source(), [64, 64], "source size is remembered");
        assert_eq!(animated.frames[0].size, [32, 32], "frames shrink to the hint");
        assert_eq!(animated.size(), egui::vec2(32.0, 32.0));
    }

    #[test]
    fn keeps_the_source_size_when_it_already_fits() {
        let bytes = encode_webp([64, 64]);
        let hint = SizeHint::Size {
            width: 64,
            height: 64,
            maintain_aspect_ratio: true,
        };
        let animated = AnimatedWebp::decode(&bytes, hint).expect("decode");
        assert_eq!(animated.frames[0].size, [64, 64], "emotes are never upscaled");
    }

    #[test]
    fn size_hint_maps_to_a_pixel_height() {
        let square = [112, 112];
        assert_eq!(wanted_height(SizeHint::Height(40), square), 48);
        assert_eq!(wanted_height(SizeHint::Width(56), square), 64);
        assert_eq!(
            wanted_height(SizeHint::Scale(egui::emath::OrderedFloat(0.5)), square),
            64
        );
        assert_eq!(
            wanted_height(
                SizeHint::Size {
                    width: 50,
                    height: 50,
                    maintain_aspect_ratio: true,
                },
                square
            ),
            64
        );
        // A hint larger than the source is clamped: no upscaling.
        assert_eq!(wanted_height(SizeHint::Height(1000), square), 112);
        // Junk hints must not ask for a zero-height texture.
        assert_eq!(wanted_height(SizeHint::Height(0), square), DECODE_STEP_PX);
        // Neighbouring heights share a decode step: no flicker from re-decoding
        // on every pixel of a slider drag.
        assert_eq!(
            wanted_height(SizeHint::Height(20), square),
            wanted_height(SizeHint::Height(30), square)
        );
    }

    #[test]
    fn target_size_keeps_aspect_ratio() {
        assert_eq!(target_size(SizeHint::Height(20), [112, 56]), Some((64, 32)));
        assert_eq!(target_size(SizeHint::Height(56), [112, 56]), None);
    }

    fn loader_with_animation(size: [u32; 2]) -> (egui::Context, std::sync::Arc<WebpAnimationLoader>) {
        let ctx = egui::Context::default();
        ctx.include_bytes("test://emote.webp", encode_webp(size));
        let loader = std::sync::Arc::new(WebpAnimationLoader::default());
        ctx.add_texture_loader(loader.clone());
        (ctx, loader)
    }

    fn painted_texture(
        ctx: &egui::Context,
        loader: &WebpAnimationLoader,
        hint: SizeHint,
    ) -> SizedTexture {
        match loader.load(ctx, "test://emote.webp#0", TextureOptions::LINEAR, hint) {
            Ok(TexturePoll::Ready { texture }) => texture,
            _ => panic!("emote texture is not ready"),
        }
    }

    #[test]
    fn loader_decodes_to_the_size_it_is_painted_at() {
        let (ctx, loader) = loader_with_animation([64, 64]);
        let texture = painted_texture(
            &ctx,
            &loader,
            SizeHint::Size {
                width: 25,
                height: 25,
                maintain_aspect_ratio: true,
            },
        );
        assert_eq!(texture.size, egui::vec2(32.0, 32.0), "decoded at the painted size");
        assert!(loader.cached_bytes() > 0);
    }

    #[test]
    fn loader_decodes_the_source_when_the_emote_grows() {
        let (ctx, loader) = loader_with_animation([64, 64]);
        let small = SizeHint::Size {
            width: 25,
            height: 25,
            maintain_aspect_ratio: true,
        };
        assert_eq!(painted_texture(&ctx, &loader, small).size, egui::vec2(32.0, 32.0));

        // A bigger window asks again: the cached 32px frames are too small and
        // the animation has to be decoded again, this time at the source size.
        let big = SizeHint::Size {
            width: 64,
            height: 64,
            maintain_aspect_ratio: true,
        };
        assert_eq!(painted_texture(&ctx, &loader, big).size, egui::vec2(64.0, 64.0));

        loader.forget("test://emote.webp#0");
        assert_eq!(loader.cached_bytes(), 0, "forget drops the decoded frames");
    }

    #[test]
    fn downscale_averages_source_texels() {
        let image = ColorImage::new(
            [2, 2],
            vec![
                egui::Color32::BLACK,
                egui::Color32::WHITE,
                egui::Color32::WHITE,
                egui::Color32::BLACK,
            ],
        );
        let small = downscale(&image, 1, 1);
        assert_eq!(small.size, [1, 1]);
        assert_eq!(small.pixels[0], egui::Color32::from_rgb(127, 127, 127));
    }

    #[test]
    fn downscale_keeps_every_target_texel_and_its_colour() {
        let color = egui::Color32::from_rgb(10, 20, 30);
        let image = ColorImage::filled([7, 5], color);
        let small = downscale(&image, 3, 2);
        assert_eq!(small.size, [3, 2]);
        assert!(small.pixels.iter().all(|pixel| *pixel == color));
    }
}
