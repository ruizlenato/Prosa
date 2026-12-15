use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock, mpsc};

use image::codecs::gif::{GifEncoder, Repeat};
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, Frame, ImageFormat};
use whatsapp_rust::Client;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::wacore::proto_helpers::MessageExt;
use whatsapp_rust::waproto::whatsapp::message::sticker_message::Audio as StickerAudio;

const MAX_STICKER_BYTES: usize = 4 * 1024 * 1024;
const MAX_STICKER_FRAMES: usize = 180;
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

fn uri_cache() -> &'static RwLock<HashMap<String, UriPair>> {
    STICKER_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub fn sticker_dir() -> PathBuf {
    STICKER_DIR
        .get_or_init(|| {
            let dir = super::worker::base_dir().join("stickers");
            let _ = std::fs::create_dir_all(&dir);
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

pub(crate) fn transcode_webp_sticker(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    if let Ok(decoder) = WebPDecoder::new(Cursor::new(bytes))
        && decoder.has_animation()
    {
        let mut frames = Vec::new();
        for frame_result in decoder.into_frames().take(MAX_STICKER_FRAMES) {
            let Ok(frame) = frame_result else {
                break;
            };
            let delay = frame.delay();
            let buf = frame.into_buffer();
            let (w, h) = (buf.width(), buf.height());
            if w > MAX_ANIMATED_DIM || h > MAX_ANIMATED_DIM {
                let (nw, nh) = fit_dimensions(w, h, MAX_ANIMATED_DIM);
                let resized = image::imageops::resize(&buf, nw, nh, FilterType::Triangle);
                frames.push(Frame::from_parts(resized, 0, 0, delay));
            } else {
                frames.push(Frame::from_parts(buf, 0, 0, delay));
            }
        }
        if frames.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        {
            let mut encoder = GifEncoder::new_with_speed(&mut out, 10);
            encoder.set_repeat(Repeat::Infinite).ok()?;
            encoder.encode_frames(frames).ok()?;
        }
        return Some(("gif", out));
    }

    let img = image::load_from_memory(bytes).ok()?;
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

fn write_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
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
    let (existing_visual, existing_audio) = cached_sticker_uris(&cache_key);
    if existing_visual.is_some() && (!has_audio || existing_audio.is_some()) {
        return StickerOutcome::Saved;
    }

    if existing_visual.is_none() {
        if sticker.is_lottie.unwrap_or(false) {
            let Some(thumb) = sticker.png_thumbnail.as_deref().filter(|b| !b.is_empty()) else {
                return StickerOutcome::Unsupported;
            };
            let thumb = thumb.to_vec();
            let key = cache_key.clone();
            let saved = tokio::task::spawn_blocking(move || {
                let img = image::load_from_memory(&thumb).ok()?;
                let img = if img.width() > MAX_STATIC_DIM || img.height() > MAX_STATIC_DIM {
                    let (nw, nh) = fit_dimensions(img.width(), img.height(), MAX_STATIC_DIM);
                    img.resize_exact(nw, nh, FilterType::Lanczos3)
                } else {
                    img
                };
                let mut out = Vec::new();
                img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
                    .ok()?;
                write_file_atomic(&sticker_dir().join(format!("{key}.png")), &out).ok()
            })
            .await
            .ok()
            .flatten()
            .is_some();
            if !saved {
                return StickerOutcome::Failed;
            }
        } else {
            let Ok(bytes) = client.download(&sticker, DownloadLimits::default()).await else {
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
            .download(audio_msg.as_ref(), DownloadLimits::default())
            .await
        && !audio_bytes.is_empty()
        && audio_bytes.len() <= MAX_STICKER_BYTES
    {
        let ext = audio_extension(audio_msg.mimetype.as_deref());
        let path = sticker_dir().join(format!("{cache_key}_audio.{ext}"));
        let _ = write_file_atomic(&path, &audio_bytes);
    }

    let (visual_uri, _) = refresh_sticker_uri_cache(&cache_key);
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
}
