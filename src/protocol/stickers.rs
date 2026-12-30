use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, mpsc};

use flate2::read::{DeflateDecoder, GzDecoder};
use image::codecs::gif::{GifEncoder, Repeat};
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, Delay, Frame, ImageDecoder, ImageFormat, RgbaImage};
use rasterlottie::{Animation, RenderConfig, Renderer, Rgba8, SupportProfile};
use whatsapp_rust::Client;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::wacore::proto_helpers::MessageExt;
use whatsapp_rust::waproto::whatsapp::message::sticker_message::Audio as StickerAudio;

const MAX_STICKER_BYTES: usize = 4 * 1024 * 1024;
const MAX_STICKER_SOURCE_DIM: u32 = 2048;
const MAX_STICKER_SOURCE_PIXELS: u64 = 2048 * 2048;

const fn sticker_download_limits() -> DownloadLimits {
    DownloadLimits::new((MAX_STICKER_BYTES as u64) + 1024, MAX_STICKER_BYTES as u64)
}

fn sticker_dimensions_allowed(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_STICKER_SOURCE_DIM
        && height <= MAX_STICKER_SOURCE_DIM
        && u64::from(width) * u64::from(height) <= MAX_STICKER_SOURCE_PIXELS
}
const MAX_STICKER_FRAMES: usize = 180;
const MAX_LOTTIE_FRAMES: usize = 90;
const MAX_ANIMATED_DIM: u32 = 200;
const MAX_STATIC_DIM: u32 = 256;
pub const MAX_CONCURRENT_STICKERS: usize = 4;
const STICKER_MAX_ATTEMPTS: u32 = 2;
const MAX_STICKER_URI_CACHE: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickerOutcome {
    Saved,
    Unsupported,
    Failed,
}

#[derive(Default)]
pub struct StickerQueue {
    order: VecDeque<String>,
    pending: HashSet<String>,
    in_flight: HashSet<String>,
    attempts: HashMap<String, u32>,
}

impl StickerQueue {
    pub fn enqueue(&mut self, message_id: &str) {
        if message_id.is_empty() || self.in_flight.contains(message_id) {
            return;
        }
        if self
            .attempts
            .get(message_id)
            .is_some_and(|count| *count >= STICKER_MAX_ATTEMPTS)
        {
            return;
        }
        if self.pending.insert(message_id.to_string()) {
            self.order.push_back(message_id.to_string());
        }
    }

    pub fn pop_next(&mut self, max_in_flight: usize) -> Option<String> {
        if self.in_flight.len() >= max_in_flight {
            return None;
        }
        while let Some(id) = self.order.pop_front() {
            if self.pending.remove(&id) {
                self.in_flight.insert(id.clone());
                return Some(id);
            }
        }
        None
    }

    pub fn finish(&mut self, message_id: &str, outcome: StickerOutcome) {
        self.in_flight.remove(message_id);
        match outcome {
            StickerOutcome::Saved => {
                self.attempts.remove(message_id);
            }
            StickerOutcome::Unsupported => {
                self.attempts
                    .insert(message_id.to_string(), STICKER_MAX_ATTEMPTS);
            }
            StickerOutcome::Failed => {
                let count = self.attempts.entry(message_id.to_string()).or_insert(0);
                *count = count.saturating_add(1);
            }
        }
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.pending.clear();
        self.in_flight.clear();
        self.attempts.clear();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StickerMeta {
    pub cache_key: String,
    pub has_audio: bool,
}

static STICKER_DIR: OnceLock<PathBuf> = OnceLock::new();
type UriPair = (Option<String>, Option<String>);
static STICKER_URI_CACHE: OnceLock<RwLock<HashMap<String, UriPair>>> = OnceLock::new();
static AUDIO_TX: OnceLock<mpsc::Sender<String>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn uri_cache() -> &'static RwLock<HashMap<String, UriPair>> {
    STICKER_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub fn sticker_dir() -> PathBuf {
    STICKER_DIR
        .get_or_init(|| {
            let base = super::worker::base_dir();
            let media_dir = base.join("media");
            let dir = media_dir.join("stickers");
            let legacy_dir = base.join("stickers");
            if legacy_dir.exists() && !dir.exists() {
                let _ = std::fs::create_dir_all(&media_dir);
                if std::fs::rename(&legacy_dir, &dir).is_err() {
                    let _ = std::fs::create_dir_all(&dir);
                }
            } else {
                let _ = std::fs::create_dir_all(&dir);
            }
            super::worker::hide_directory(&dir);
            dir
        })
        .clone()
}

fn safe_sticker_stem(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn format_file_uri(path: &Path) -> String {
    let forward = path.to_string_lossy().replace('\\', "/");
    format!("file:///{forward}")
}

fn non_empty_file_uri(path: PathBuf) -> Option<String> {
    std::fs::metadata(&path)
        .ok()
        .filter(|meta| meta.len() > 0)
        .map(|_| format_file_uri(&path))
}

fn find_cached_visual_uri(cache_key: &str) -> Option<String> {
    let dir = sticker_dir();
    non_empty_file_uri(dir.join(format!("{cache_key}.gif")))
        .or_else(|| non_empty_file_uri(dir.join(format!("{cache_key}.png"))))
}

fn find_cached_audio_uri(cache_key: &str) -> Option<String> {
    let dir = sticker_dir();
    for ext in ["ogg", "m4a", "mp3"] {
        if let Some(uri) = non_empty_file_uri(dir.join(format!("{cache_key}_audio.{ext}"))) {
            return Some(uri);
        }
    }
    None
}

fn refresh_sticker_uri_cache(cache_key: &str) -> UriPair {
    let pair = (
        find_cached_visual_uri(cache_key),
        find_cached_audio_uri(cache_key),
    );
    if let Ok(mut cache) = uri_cache().write() {
        if cache.len() >= MAX_STICKER_URI_CACHE {
            cache.clear();
        }
        cache.insert(cache_key.to_string(), pair.clone());
    }
    pair
}

pub fn cached_sticker_uris(cache_key: &str) -> UriPair {
    if cache_key.is_empty() {
        return (None, None);
    }
    if let Ok(cache) = uri_cache().read()
        && let Some(cached) = cache.get(cache_key)
    {
        return cached.clone();
    }
    refresh_sticker_uri_cache(cache_key)
}

pub fn clear_sticker_cache() {
    if let Ok(mut cache) = uri_cache().write() {
        cache.clear();
    }
    let dir = sticker_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let legacy_dir = super::worker::base_dir().join("stickers");
    if legacy_dir.exists() {
        let _ = std::fs::remove_dir_all(&legacy_dir);
    }
    super::worker::hide_directory(&dir);
}

pub fn inspect_sticker_proto(message_id: &str, raw_proto: &[u8]) -> Option<StickerMeta> {
    let msg = whatsapp_rust::waproto::codec::message_decode(raw_proto).ok()?;
    let sticker = msg.get_base_message().sticker_message.as_option()?;
    let cache_key = sticker
        .file_sha256
        .as_deref()
        .filter(|sha| !sha.is_empty())
        .map(hex::encode)
        .unwrap_or_else(|| safe_sticker_stem(message_id));
    let has_audio = matches!(sticker.audio, Some(StickerAudio::AudioMessage(_)));
    Some(StickerMeta {
        cache_key,
        has_audio,
    })
}

fn fit_dimensions(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    if width == 0 || height == 0 || (width <= max_dim && height <= max_dim) {
        return (width.max(1), height.max(1));
    }
    if width >= height {
        let scaled_h = ((u64::from(height) * u64::from(max_dim)) / u64::from(width)).max(1) as u32;
        (max_dim, scaled_h)
    } else {
        let scaled_w = ((u64::from(width) * u64::from(max_dim)) / u64::from(height)).max(1) as u32;
        (scaled_w, max_dim)
    }
}

fn encode_animated_webp_sticker(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    let decoder = WebPDecoder::new(Cursor::new(bytes)).ok()?;
    let (w, h) = decoder.dimensions();
    if !sticker_dimensions_allowed(w, h) || !decoder.has_animation() {
        return None;
    }
    let mut frames = decoder.into_frames().take(MAX_STICKER_FRAMES);
    let first_frame = frames.next()?.ok()?;
    let frames = std::iter::once(first_frame).chain(frames.map_while(Result::ok));
    let frames = frames.map(|frame| {
        let delay = frame.delay();
        let buf = frame.into_buffer();
        let (w, h) = (buf.width(), buf.height());
        let buf = if w > MAX_ANIMATED_DIM || h > MAX_ANIMATED_DIM {
            let (nw, nh) = fit_dimensions(w, h, MAX_ANIMATED_DIM);
            image::imageops::resize(&buf, nw, nh, FilterType::Triangle)
        } else {
            buf
        };
        Frame::from_parts(buf, 0, 0, delay)
    });
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut out, 10);
        encoder.set_repeat(Repeat::Infinite).ok()?;
        encoder.encode_frames(frames).ok()?;
    }
    Some(("gif", out))
}

pub(crate) fn transcode_webp_sticker(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    if let Ok(Some(gif)) =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| encode_animated_webp_sticker(bytes)))
    {
        return Some(gif);
    }

    let (src_w, src_h) = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if !sticker_dimensions_allowed(src_w, src_h) {
        return None;
    }

    let img = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        image::load_from_memory(bytes).ok()
    }))
    .ok()
    .flatten()?;
    let img = if img.width() > MAX_STATIC_DIM || img.height() > MAX_STATIC_DIM {
        let (nw, nh) = fit_dimensions(img.width(), img.height(), MAX_STATIC_DIM);
        img.resize_exact(nw, nh, FilterType::Lanczos3)
    } else {
        img
    };
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(("png", out))
}

fn read_bounded<R: Read>(reader: R, limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    reader.take((limit + 1) as u64).read_to_end(&mut out).ok()?;
    if out.len() > limit {
        return None;
    }
    Some(out)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn decompress_zip_entry(method: u16, compressed: &[u8]) -> Option<Vec<u8>> {
    match method {
        0 => (compressed.len() <= MAX_STICKER_BYTES).then(|| compressed.to_vec()),
        8 => read_bounded(DeflateDecoder::new(compressed), MAX_STICKER_BYTES),
        _ => None,
    }
}

fn extract_json_from_zip(bytes: &[u8]) -> Option<String> {
    let min_eocd = 22usize;
    let search_start = bytes.len().saturating_sub(min_eocd + 65535);
    let search_end = bytes.len().saturating_sub(min_eocd);
    let mut eocd = None;
    for i in (search_start..=search_end).rev() {
        if bytes.get(i..i + 4) == Some([0x50, 0x4B, 0x05, 0x06].as_slice()) {
            eocd = Some(i);
            break;
        }
    }

    let mut fallback_json: Option<String> = None;

    if let Some(eocd_off) = eocd {
        let cd_size = read_u32_le(bytes, eocd_off + 12)? as usize;
        let cd_offset = read_u32_le(bytes, eocd_off + 16)? as usize;
        let cd_end = cd_offset.checked_add(cd_size)?;
        if cd_end <= bytes.len() {
            let mut pos = cd_offset;
            while pos + 46 <= cd_end {
                if bytes.get(pos..pos + 4) != Some([0x50, 0x4B, 0x01, 0x02].as_slice()) {
                    break;
                }
                let method = read_u16_le(bytes, pos + 10)?;
                let comp_size = read_u32_le(bytes, pos + 20)? as usize;
                let uncomp_size = read_u32_le(bytes, pos + 24)? as usize;
                let name_len = read_u16_le(bytes, pos + 28)? as usize;
                let extra_len = read_u16_le(bytes, pos + 30)? as usize;
                let comment_len = read_u16_le(bytes, pos + 32)? as usize;
                let local_off = read_u32_le(bytes, pos + 42)? as usize;

                let next = pos + 46 + name_len + extra_len + comment_len;
                if next > cd_end {
                    break;
                }
                let name = std::str::from_utf8(bytes.get(pos + 46..pos + 46 + name_len)?).ok();
                pos = next;

                let Some(name) = name else { continue };
                if !name.to_ascii_lowercase().ends_with(".json")
                    || uncomp_size > MAX_STICKER_BYTES
                    || bytes.get(local_off..local_off + 4)
                        != Some([0x50, 0x4B, 0x03, 0x04].as_slice())
                {
                    continue;
                }
                let lh_name_len = read_u16_le(bytes, local_off + 26)? as usize;
                let lh_extra_len = read_u16_le(bytes, local_off + 28)? as usize;
                let data_start = local_off
                    .checked_add(30)?
                    .checked_add(lh_name_len)?
                    .checked_add(lh_extra_len)?;
                let data_end = data_start.checked_add(comp_size)?;
                let Some(compressed) = bytes.get(data_start..data_end) else {
                    continue;
                };
                if let Some(raw) = decompress_zip_entry(method, compressed)
                    && let Ok(text) = String::from_utf8(raw)
                {
                    if !name.eq_ignore_ascii_case("manifest.json") {
                        return Some(text);
                    }
                    fallback_json = Some(text);
                }
            }
            return fallback_json;
        }
    }

    let mut pos = 0usize;
    while pos + 30 <= bytes.len()
        && bytes.get(pos..pos + 4) == Some([0x50, 0x4B, 0x03, 0x04].as_slice())
    {
        let flags = read_u16_le(bytes, pos + 6)?;
        let method = read_u16_le(bytes, pos + 8)?;
        let comp_size = read_u32_le(bytes, pos + 18)? as usize;
        let uncomp_size = read_u32_le(bytes, pos + 22)? as usize;
        let name_len = read_u16_le(bytes, pos + 26)? as usize;
        let extra_len = read_u16_le(bytes, pos + 28)? as usize;
        if flags & 0x08 != 0 || comp_size == 0 {
            break;
        }
        let data_start = pos.checked_add(30)?.checked_add(name_len)?.checked_add(extra_len)?;
        let data_end = data_start.checked_add(comp_size)?;
        let Some(compressed) = bytes.get(data_start..data_end) else {
            break;
        };
        let name = std::str::from_utf8(bytes.get(pos + 30..pos + 30 + name_len)?).ok();
        pos = data_end;
        if let Some(name) = name
            && name.to_ascii_lowercase().ends_with(".json")
            && uncomp_size <= MAX_STICKER_BYTES
            && let Some(raw) = decompress_zip_entry(method, compressed)
            && let Ok(text) = String::from_utf8(raw)
        {
            if !name.eq_ignore_ascii_case("manifest.json") {
                return Some(text);
            }
            fallback_json = Some(text);
        }
    }
    fallback_json
}

fn extract_lottie_json(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > MAX_STICKER_BYTES {
        return None;
    }
    if bytes.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
        return extract_json_from_zip(bytes);
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let decompressed = read_bounded(GzDecoder::new(bytes), MAX_STICKER_BYTES)?;
        if decompressed.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
            return extract_json_from_zip(&decompressed);
        }
        let trimmed = decompressed
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| &decompressed[i..])?;
        if trimmed.first() == Some(&b'{') {
            return String::from_utf8(decompressed).ok();
        }
        return None;
    }
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &bytes[i..])?;
    if trimmed.first() == Some(&b'{') {
        return String::from_utf8(bytes.to_vec()).ok();
    }
    None
}

fn unpremultiply_rgba(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    for px in out.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    out
}

pub(crate) fn transcode_lottie_sticker(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    let json = extract_lottie_json(bytes)?;
    let animation = Animation::from_json_str(&json).ok()?;
    let src_w = u32::try_from(animation.width).ok()?;
    let src_h = u32::try_from(animation.height).ok()?;
    if !sticker_dimensions_allowed(src_w, src_h) {
        return None;
    }
    let max_dim = src_w.max(src_h) as f32;
    let scale = (MAX_ANIMATED_DIM as f32 / max_dim).min(1.0);
    let scaled_w = (src_w as f32 * scale).round() as u32;
    let scaled_h = (src_h as f32 * scale).round() as u32;
    if scaled_w == 0
        || scaled_h == 0
        || scaled_w > MAX_ANIMATED_DIM
        || scaled_h > MAX_ANIMATED_DIM
    {
        return None;
    }

    let mut profile = SupportProfile::default();
    profile.allow_effects = true;
    profile.allow_unknown_shape_items = true;
    let prepared = Renderer::new(profile).prepare(&animation).ok()?;
    let config = RenderConfig::new(Rgba8::TRANSPARENT, scale);
    let mut pixmap = prepared.new_scratch_pixmap_for_config(config).ok()?;
    let width = pixmap.width();
    let height = pixmap.height();
    if width == 0 || height == 0 || width > MAX_ANIMATED_DIM || height > MAX_ANIMATED_DIM {
        return None;
    }

    let total_frames = animation.duration_frames().max(0.0);
    let fps = if animation.frame_rate.is_finite() && animation.frame_rate > 0.0 {
        animation.frame_rate
    } else {
        30.0
    };
    let duration_secs = total_frames / fps;
    let frame_count = if total_frames <= 1.0 || duration_secs <= 0.0 {
        1usize
    } else {
        ((duration_secs * 24.0).round() as usize).clamp(2, MAX_LOTTIE_FRAMES)
    };

    if frame_count <= 1 {
        prepared
            .render_frame_into_pixmap(animation.in_point, config, &mut pixmap)
            .ok()?;
        let rgba = RgbaImage::from_raw(width, height, unpremultiply_rgba(pixmap.data()))?;
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .ok()?;
        return Some(("png", out));
    }

    let delay_ms = ((duration_secs * 1000.0) / frame_count as f32)
        .round()
        .clamp(20.0, 5000.0) as u32;
    let delay = Delay::from_numer_denom_ms(delay_ms, 1);
    let span = (animation.out_point - animation.in_point).max(0.0);
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut out, 10);
        encoder.set_repeat(Repeat::Infinite).ok()?;
        for idx in 0..frame_count {
            let t = idx as f32 / frame_count as f32;
            let frame_num = animation.in_point + span * t;
            prepared
                .render_frame_into_pixmap(frame_num, config, &mut pixmap)
                .ok()?;
            let rgba = RgbaImage::from_raw(width, height, unpremultiply_rgba(pixmap.data()))?;
            encoder
                .encode_frame(Frame::from_parts(rgba, 0, 0, delay))
                .ok()?;
        }
    }
    Some(("gif", out))
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn audio_extension(mimetype: Option<&str>) -> &'static str {
    let mime = mimetype.unwrap_or("").to_ascii_lowercase();
    if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "m4a"
    } else if mime.contains("mpeg") || mime.contains("mp3") {
        "mp3"
    } else {
        "ogg"
    }
}

fn transcode_lottie_thumbnail(thumb: &[u8]) -> Option<Vec<u8>> {
    let (src_w, src_h) = image::ImageReader::new(Cursor::new(thumb))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if !sticker_dimensions_allowed(src_w, src_h) {
        return None;
    }
    let img = image::load_from_memory(thumb).ok()?;
    let img = if img.width() > MAX_STATIC_DIM || img.height() > MAX_STATIC_DIM {
        let (nw, nh) = fit_dimensions(img.width(), img.height(), MAX_STATIC_DIM);
        img.resize_exact(nw, nh, FilterType::Lanczos3)
    } else {
        img
    };
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(out)
}

pub async fn fetch_sticker_to_cache(
    client: &Arc<Client>,
    message_id: &str,
    raw_proto: &[u8],
) -> StickerOutcome {
    let Ok(msg) = whatsapp_rust::waproto::codec::message_decode(raw_proto) else {
        return StickerOutcome::Failed;
    };
    let Some(sticker) = msg.get_base_message().sticker_message.as_option().cloned() else {
        return StickerOutcome::Unsupported;
    };
    let cache_key = sticker
        .file_sha256
        .as_deref()
        .filter(|sha| !sha.is_empty())
        .map(hex::encode)
        .unwrap_or_else(|| safe_sticker_stem(message_id));

    let has_audio = matches!(sticker.audio, Some(StickerAudio::AudioMessage(_)));
    let check_key = cache_key.clone();
    let (existing_visual, existing_audio) =
        tokio::task::spawn_blocking(move || cached_sticker_uris(&check_key))
            .await
            .unwrap_or((None, None));
    if existing_visual.is_some() && (!has_audio || existing_audio.is_some()) {
        return StickerOutcome::Saved;
    }

    if existing_visual.is_none() {
        if sticker.is_lottie.unwrap_or(false) {
            let mut saved = false;
            if let Ok(bytes) = client.download(&sticker, sticker_download_limits()).await
                && !bytes.is_empty()
                && bytes.len() <= MAX_STICKER_BYTES
            {
                let key = cache_key.clone();
                saved = tokio::task::spawn_blocking(move || {
                    let (ext, encoded) = transcode_lottie_sticker(&bytes)?;
                    write_file_atomic(&sticker_dir().join(format!("{key}.{ext}")), &encoded).ok()
                })
                .await
                .ok()
                .flatten()
                .is_some();
            }
            if !saved
                && let Some(thumb) = sticker.png_thumbnail.as_deref().filter(|b| !b.is_empty())
            {
                let thumb = thumb.to_vec();
                let key = cache_key.clone();
                saved = tokio::task::spawn_blocking(move || {
                    let out = transcode_lottie_thumbnail(&thumb)?;
                    write_file_atomic(&sticker_dir().join(format!("{key}.png")), &out).ok()
                })
                .await
                .ok()
                .flatten()
                .is_some();
            }
            if !saved {
                return StickerOutcome::Failed;
            }
        } else {
            let Ok(bytes) = client.download(&sticker, sticker_download_limits()).await else {
                return StickerOutcome::Failed;
            };
            if bytes.is_empty() || bytes.len() > MAX_STICKER_BYTES {
                return StickerOutcome::Failed;
            }
            let key = cache_key.clone();
            let saved = tokio::task::spawn_blocking(move || {
                let (ext, encoded) = transcode_webp_sticker(&bytes)?;
                write_file_atomic(&sticker_dir().join(format!("{key}.{ext}")), &encoded).ok()
            })
            .await
            .ok()
            .flatten()
            .is_some();
            if !saved {
                return StickerOutcome::Failed;
            }
        }
    }

    if let Some(StickerAudio::AudioMessage(ref audio_msg)) = sticker.audio
        && existing_audio.is_none()
        && let Ok(audio_bytes) = client
            .download(audio_msg.as_ref(), sticker_download_limits())
            .await
        && !audio_bytes.is_empty()
        && audio_bytes.len() <= MAX_STICKER_BYTES
    {
        let ext = audio_extension(audio_msg.mimetype.as_deref());
        let key = cache_key.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let path = sticker_dir().join(format!("{key}_audio.{ext}"));
            let _ = write_file_atomic(&path, &audio_bytes);
        })
        .await;
    }

    let refresh_key = cache_key.clone();
    let (visual_uri, _) =
        tokio::task::spawn_blocking(move || refresh_sticker_uri_cache(&refresh_key))
            .await
            .unwrap_or((None, None));
    if visual_uri.is_some() {
        StickerOutcome::Saved
    } else {
        StickerOutcome::Failed
    }
}

pub fn toggle_sticker_audio(audio_uri: &str) {
    if audio_uri.is_empty() {
        return;
    }
    let tx = AUDIO_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<String>();
        let _ = std::thread::Builder::new()
            .name("prosa-sticker-audio".to_string())
            .spawn(move || run_audio_loop(rx));
        tx
    });
    let _ = tx.send(audio_uri.to_string());
}

fn run_audio_loop(rx: mpsc::Receiver<String>) {
    use windows::Foundation::Uri;
    use windows::Media::Core::MediaSource;
    use windows::Media::Playback::{MediaPlaybackState, MediaPlayer};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let Ok(player) = MediaPlayer::new() else {
        return;
    };
    let mut current_uri: Option<String> = None;

    while let Ok(uri) = rx.recv() {
        let is_same_playing = current_uri.as_deref() == Some(uri.as_str())
            && player
                .PlaybackSession()
                .and_then(|s| s.PlaybackState())
                .ok()
                == Some(MediaPlaybackState::Playing);
        if is_same_playing {
            let _ = player.Pause();
            current_uri = None;
            continue;
        }
        let Ok(win_uri) = Uri::CreateUri(&HSTRING::from(uri.as_str())) else {
            continue;
        };
        let Ok(source) = MediaSource::CreateFromUri(&win_uri) else {
            continue;
        };
        if player.SetSource(&source).is_ok() {
            let _ = player.Play();
            current_uri = Some(uri);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifDecoder;
    use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
    use whatsapp_rust::waproto::whatsapp as wa;

    #[test]
    fn sticker_queue_deduplicates_and_caps_failures() {
        let mut q = StickerQueue::default();
        q.enqueue("m1");
        q.enqueue("m1");
        assert_eq!(q.pop_next(4).as_deref(), Some("m1"));
        assert_eq!(q.pop_next(4), None);

        q.finish("m1", StickerOutcome::Failed);
        q.enqueue("m1");
        assert_eq!(q.pop_next(4).as_deref(), Some("m1"));
        q.finish("m1", StickerOutcome::Failed);
        q.enqueue("m1");
        assert_eq!(q.pop_next(4), None);
    }

    #[test]
    fn inspect_sticker_proto_handles_regular_audio_and_lottie() {
        let mut sticker = wa::message::StickerMessage::default();
        sticker.file_sha256 = Some(vec![0xaa, 0xbb, 0xcc]);
        let mut msg = wa::Message::default();
        msg.sticker_message = Some(sticker).into();
        let bytes = msg.encode_to_vec();
        assert_eq!(
            inspect_sticker_proto("id1", &bytes),
            Some(StickerMeta {
                cache_key: "aabbcc".to_string(),
                has_audio: false,
            })
        );

        let mut audio_msg = wa::message::AudioMessage::default();
        audio_msg.direct_path = Some("/v/audio".to_string());
        let mut audio_sticker = wa::message::StickerMessage::default();
        audio_sticker.file_sha256 = Some(vec![0x01, 0x02]);
        audio_sticker.audio = Some(StickerAudio::AudioMessage(Box::new(audio_msg)));
        let mut wrapper = wa::Message::default();
        wrapper.sticker_message = Some(audio_sticker).into();
        let mut outer = wa::Message::default();
        let mut fp = wa::message::FutureProofMessage::default();
        fp.message = Some(wrapper).into();
        outer.audio_sticker_message = Some(fp).into();
        let outer_bytes = outer.encode_to_vec();
        assert_eq!(
            inspect_sticker_proto("id2", &outer_bytes),
            Some(StickerMeta {
                cache_key: "0102".to_string(),
                has_audio: true,
            })
        );
    }

    #[test]
    fn transcodes_static_image_to_bounded_png() {
        let img = image::RgbaImage::from_pixel(400, 300, image::Rgba([12, 34, 56, 255]));
        let mut raw = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut raw), ImageFormat::WebP)
            .unwrap();

        let (ext, png_bytes) = transcode_webp_sticker(&raw).unwrap();
        assert_eq!(ext, "png");
        let decoded = image::load_from_memory(&png_bytes).unwrap();
        assert_eq!(decoded.width(), 256);
        assert_eq!(decoded.height(), 192);
    }

    fn build_animated_webp(width: u32, height: u32, frames: &[(u32, Option<[u8; 4]>)]) -> Vec<u8> {
        fn append_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(tag);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data.len() % 2 != 0 {
                out.push(0);
            }
        }

        let width_bits = (width - 1).to_le_bytes();
        let height_bits = (height - 1).to_le_bytes();
        let mut out = b"RIFF\0\0\0\0WEBP".to_vec();
        let mut extended_header = [0; 10];
        extended_header[0] = 0x02;
        extended_header[4..7].copy_from_slice(&width_bits[..3]);
        extended_header[7..10].copy_from_slice(&height_bits[..3]);
        append_chunk(&mut out, b"VP8X", &extended_header);
        append_chunk(&mut out, b"ANIM", &[0, 0, 0, 0, 1, 0]);

        for &(delay, color) in frames {
            let mut frame = vec![0; 16];
            frame[6..9].copy_from_slice(&width_bits[..3]);
            frame[9..12].copy_from_slice(&height_bits[..3]);
            frame[12..15].copy_from_slice(&delay.to_le_bytes()[..3]);
            frame[15] = 0x02;
            if let Some(color) = color {
                let still = RgbaImage::from_pixel(width, height, image::Rgba(color));
                let mut bytes = Vec::new();
                image::DynamicImage::ImageRgba8(still)
                    .write_to(&mut Cursor::new(&mut bytes), ImageFormat::WebP)
                    .unwrap();
                frame.extend_from_slice(&bytes[12..]);
            } else {
                append_chunk(&mut frame, b"VP8L", &[0; 8]);
            }
            append_chunk(&mut out, b"ANMF", &frame);
        }
        let riff_size = out.len() as u32 - 8;
        out[4..8].copy_from_slice(&riff_size.to_le_bytes());
        out
    }

    #[test]
    fn transcodes_webp_prefix_before_a_decode_error() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let webp = build_animated_webp(240, 120, &[(30, Some(red)), (70, Some(blue)), (50, None)]);

        let (ext, gif_bytes) = transcode_webp_sticker(&webp).unwrap();
        assert_eq!(ext, "gif");
        assert!(gif_bytes.windows(11).any(|bytes| bytes == b"NETSCAPE2.0"));
        let decoder = GifDecoder::new(Cursor::new(gif_bytes)).unwrap();
        assert!(matches!(
            decoder.loop_count(),
            image::metadata::LoopCount::Infinite
        ));
        let mut frames = decoder.into_frames();
        for (color, delay) in [(red, 30), (blue, 70)] {
            let frame = frames.next().unwrap().unwrap();
            assert_eq!(frame.buffer().dimensions(), (MAX_ANIMATED_DIM, 100));
            assert_eq!(frame.buffer().get_pixel(0, 0).0, color);
            assert_eq!(frame.delay().numer_denom_ms(), (delay, 1));
        }
        assert!(frames.next().is_none());
    }

    #[test]
    fn transcodes_webp_up_to_the_frame_limit() {
        let frames = [(20, Some([12, 34, 56, 255])); MAX_STICKER_FRAMES + 1];
        let webp = build_animated_webp(2, 2, &frames);

        let (ext, gif_bytes) = transcode_webp_sticker(&webp).unwrap();
        assert_eq!(ext, "gif");
        let decoder = GifDecoder::new(Cursor::new(gif_bytes)).unwrap();
        let mut frames = decoder.into_frames();
        for _ in 0..MAX_STICKER_FRAMES {
            assert!(frames.next().unwrap().is_ok());
        }
        assert!(frames.next().is_none());
    }

    #[test]
    fn rejects_animated_webp_when_the_first_frame_cannot_be_decoded() {
        let webp = build_animated_webp(2, 2, &[(20, None), (40, Some([12, 34, 56, 255]))]);
        let decoder = WebPDecoder::new(Cursor::new(&webp)).unwrap();
        assert!(decoder.into_frames().next().unwrap().is_err());
        assert!(encode_animated_webp_sticker(&webp).is_none());
    }

    fn minimal_lottie_json() -> &'static str {
        r#"{"v":"5.7.4","fr":30,"ip":0,"op":30,"w":256,"h":256,"nm":"dot","ddd":0,"assets":[],"layers":[{"ddd":0,"ind":1,"ty":4,"nm":"shape","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":0,"k":[128,128,0]},"a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},"ao":0,"shapes":[{"ty":"el","p":{"a":0,"k":[0,0]},"s":{"a":0,"k":[80,80]},"nm":"ellipse"},{"ty":"fl","c":{"a":0,"k":[0.1,0.6,0.9,1]},"o":{"a":0,"k":100},"nm":"fill"}],"ip":0,"op":30,"st":0}]}"#
    }

    fn build_test_zip(entry_name: &str, payload: &[u8], deflate: bool) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::DeflateEncoder;
        use std::io::Write;

        let (method, comp): (u16, Vec<u8>) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, payload.to_vec())
        };

        let name = entry_name.as_bytes();
        let mut out = Vec::new();
        let local_offset = out.len() as u32;
        out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&comp);

        let cd_offset = out.len() as u32;
        out.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&local_offset.to_le_bytes());
        out.extend_from_slice(name);

        let cd_size = out.len() as u32 - cd_offset;
        out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn extracts_lottie_json_from_plain_gzip_and_zip_was() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let json = minimal_lottie_json();
        assert_eq!(extract_lottie_json(json.as_bytes()).as_deref(), Some(json));

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(json.as_bytes()).unwrap();
        let gz_bytes = gz.finish().unwrap();
        assert_eq!(extract_lottie_json(&gz_bytes).as_deref(), Some(json));

        let stored_zip = build_test_zip("animation.json", json.as_bytes(), false);
        assert_eq!(extract_lottie_json(&stored_zip).as_deref(), Some(json));

        let deflated_zip = build_test_zip("animations/sticker.json", json.as_bytes(), true);
        assert_eq!(extract_lottie_json(&deflated_zip).as_deref(), Some(json));
    }

    #[test]
    fn transcodes_lottie_json_to_animated_gif() {
        let (ext, gif_bytes) = transcode_lottie_sticker(minimal_lottie_json().as_bytes()).unwrap();
        assert_eq!(ext, "gif");
        assert!(gif_bytes.starts_with(b"GIF89a"));

        let decoder = GifDecoder::new(Cursor::new(&gif_bytes)).unwrap();
        let mut frames = decoder.into_frames();
        for _ in 0..24 {
            let frame = frames.next().unwrap().unwrap();
            assert_eq!(
                frame.buffer().dimensions(),
                (MAX_ANIMATED_DIM, MAX_ANIMATED_DIM)
            );
            assert_eq!(frame.delay().numer_denom_ms(), (40, 1));
        }
        assert!(frames.next().is_none());
    }

    #[test]
    fn transcodes_single_frame_lottie_to_png() {
        let json = minimal_lottie_json().replacen(r#""op":30"#, r#""op":1"#, 1);
        let (ext, png_bytes) = transcode_lottie_sticker(json.as_bytes()).unwrap();
        assert_eq!(ext, "png");
        let image = image::load_from_memory_with_format(&png_bytes, ImageFormat::Png).unwrap();
        assert_eq!(
            (image.width(), image.height()),
            (MAX_ANIMATED_DIM, MAX_ANIMATED_DIM)
        );
    }

    #[test]
    fn sticker_dir_lives_under_media_folder() {
        assert!(sticker_dir().ends_with(Path::new("media").join("stickers")));
    }

    #[test]
    fn transcode_webp_sticker_handles_invalid_bytes_without_panicking() {
        assert_eq!(transcode_webp_sticker(b""), None);
        assert_eq!(transcode_webp_sticker(b"RIFF\x10\x00\x00\x00WEBPVP8 "), None);
        assert_eq!(transcode_webp_sticker(&[0u8; 64]), None);
    }

    #[test]
    fn rejects_oversized_sticker_dimensions_before_decoding() {
        assert!(sticker_dimensions_allowed(512, 512));
        assert!(sticker_dimensions_allowed(2048, 2048));
        assert!(!sticker_dimensions_allowed(0, 512));
        assert!(!sticker_dimensions_allowed(2049, 512));
        assert!(!sticker_dimensions_allowed(512, 2049));

        let mut png = Vec::new();
        let img = image::RgbaImage::new(2049, 1);
        img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert_eq!(transcode_webp_sticker(&png), None);
        assert_eq!(transcode_lottie_thumbnail(&png), None);

        let oversized_lottie = minimal_lottie_json()
            .replacen(r#""w":256"#, r#""w":100000"#, 1)
            .replacen(r#""h":256"#, r#""h":100000"#, 1);
        assert_eq!(transcode_lottie_sticker(oversized_lottie.as_bytes()), None);
    }
}
