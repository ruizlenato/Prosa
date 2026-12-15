use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use image::ImageFormat;
use whatsapp_rust::Client;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::wacore::proto_helpers::MessageExt;

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_VIDEO_BYTES: usize = 100 * 1024 * 1024;
const MAX_THUMB_BYTES: usize = 512 * 1024;
pub const MAX_CONCURRENT_MEDIA: usize = 4;
const MEDIA_MAX_ATTEMPTS: u32 = 2;
const MAX_MEDIA_URI_CACHE: usize = 4096;

static IMAGES_DIR: OnceLock<PathBuf> = OnceLock::new();
static VIDEOS_DIR: OnceLock<PathBuf> = OnceLock::new();
static THUMBS_DIR: OnceLock<PathBuf> = OnceLock::new();
static MEDIA_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();
static THUMB_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaOutcome {
    Cached,
    Failed,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaMeta {
    pub kind: MediaKind,
    pub cache_key: String,
    pub ext: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<u32>,
    pub file_length: Option<u64>,
    pub is_gif: bool,
    pub is_view_once: bool,
    pub caption: Option<String>,
    pub jpeg_thumbnail: Option<Vec<u8>>,
}

#[derive(Default)]
pub struct MediaQueue {
    pending: VecDeque<String>,
    in_flight: HashSet<String>,
    completed: HashSet<String>,
    attempts: HashMap<String, u32>,
}

impl MediaQueue {
    pub fn enqueue(&mut self, id: &str) {
        if self.in_flight.contains(id) || self.completed.contains(id) {
            return;
        }
        if self.attempts.get(id).copied().unwrap_or(0) >= MEDIA_MAX_ATTEMPTS {
            return;
        }
        if !self.pending.iter().any(|existing| existing == id) {
            self.pending.push_back(id.to_string());
        }
    }

    pub fn enqueue_priority(&mut self, id: &str) {
        if self.in_flight.contains(id) {
            return;
        }
        self.completed.remove(id);
        self.attempts.remove(id);
        self.pending.retain(|existing| existing != id);
        self.pending.push_front(id.to_string());
    }

    pub fn is_in_flight(&self, id: &str) -> bool {
        self.in_flight.contains(id)
    }

    pub fn pop_next(&mut self, max_concurrent: usize) -> Option<String> {
        if self.in_flight.len() >= max_concurrent {
            return None;
        }
        let next = self.pending.pop_front()?;
        self.in_flight.insert(next.clone());
        Some(next)
    }

    pub fn finish(&mut self, id: &str, outcome: MediaOutcome) {
        self.in_flight.remove(id);
        match outcome {
            MediaOutcome::Cached | MediaOutcome::Unsupported => {
                self.completed.insert(id.to_string());
                self.attempts.remove(id);
            }
            MediaOutcome::Failed => {
                let count = self.attempts.entry(id.to_string()).or_insert(0);
                *count = count.saturating_add(1);
            }
        }
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.in_flight.clear();
        self.completed.clear();
        self.attempts.clear();
    }
}

fn ensure_hidden_media_subdir(name: &str) -> PathBuf {
    let dir = super::worker::base_dir().join("media").join(name);
    let _ = std::fs::create_dir_all(&dir);
    super::worker::hide_directory(&dir);
    dir
}

pub fn images_dir() -> PathBuf {
    IMAGES_DIR
        .get_or_init(|| ensure_hidden_media_subdir("images"))
        .clone()
}

pub fn videos_dir() -> PathBuf {
    VIDEOS_DIR
        .get_or_init(|| ensure_hidden_media_subdir("videos"))
        .clone()
}

pub fn thumbs_dir() -> PathBuf {
    THUMBS_DIR
        .get_or_init(|| ensure_hidden_media_subdir("thumbs"))
        .clone()
}

fn media_uri_cache() -> &'static RwLock<HashMap<String, Option<String>>> {
    MEDIA_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn thumb_uri_cache() -> &'static RwLock<HashMap<String, Option<String>>> {
    THUMB_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn safe_media_stem(raw: &str) -> String {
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

fn image_ext_from_mime(mime: Option<&str>) -> &'static str {
    let lower = mime.unwrap_or("").to_ascii_lowercase();
    if lower.contains("png") {
        "png"
    } else if lower.contains("webp") {
        "webp"
    } else if lower.contains("gif") {
        "gif"
    } else {
        "jpg"
    }
}

fn image_ext_from_bytes(bytes: &[u8], fallback: &'static str) -> &'static str {
    match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => "png",
        Ok(ImageFormat::WebP) => "webp",
        Ok(ImageFormat::Gif) => "gif",
        Ok(ImageFormat::Jpeg) => "jpg",
        _ => fallback,
    }
}

fn video_ext_from_mime(mime: Option<&str>) -> &'static str {
    let lower = mime.unwrap_or("").to_ascii_lowercase();
    if lower.contains("quicktime") || lower.contains("mov") {
        "mov"
    } else if lower.contains("webm") {
        "webm"
    } else {
        "mp4"
    }
}

fn media_cache_key(file_sha256: Option<&[u8]>, message_id: &str) -> String {
    file_sha256
        .filter(|sha| !sha.is_empty())
        .map(hex::encode)
        .unwrap_or_else(|| safe_media_stem(message_id))
}

fn find_cached_media_on_disk(kind: MediaKind, cache_key: &str) -> Option<String> {
    let (dir, exts): (PathBuf, &[&str]) = match kind {
        MediaKind::Image => (images_dir(), &["jpg", "png", "webp", "gif"]),
        MediaKind::Video => (videos_dir(), &["mp4", "mov", "webm"]),
    };
    for ext in exts {
        if let Some(uri) = non_empty_file_uri(dir.join(format!("{cache_key}.{ext}"))) {
            return Some(uri);
        }
    }
    None
}

fn media_cache_slot(kind: MediaKind, cache_key: &str) -> String {
    let prefix = match kind {
        MediaKind::Image => 'i',
        MediaKind::Video => 'v',
    };
    format!("{prefix}:{cache_key}")
}

pub fn cached_media_uri(kind: MediaKind, cache_key: &str) -> Option<String> {
    if cache_key.is_empty() {
        return None;
    }
    let slot = media_cache_slot(kind, cache_key);
    if let Ok(cache) = media_uri_cache().read()
        && let Some(cached) = cache.get(&slot)
    {
        return cached.clone();
    }
    let found = find_cached_media_on_disk(kind, cache_key);
    if let Ok(mut cache) = media_uri_cache().write() {
        if cache.len() >= MAX_MEDIA_URI_CACHE {
            cache.clear();
        }
        cache.insert(slot, found.clone());
    }
    found
}

fn invalidate_media_uri(kind: MediaKind, cache_key: &str) {
    if let Ok(mut cache) = media_uri_cache().write() {
        cache.remove(&media_cache_slot(kind, cache_key));
    }
}

pub fn ensure_thumbnail_uri(cache_key: &str, jpeg_bytes: &[u8]) -> Option<String> {
    if cache_key.is_empty() || jpeg_bytes.is_empty() || jpeg_bytes.len() > MAX_THUMB_BYTES {
        return None;
    }
    if let Ok(cache) = thumb_uri_cache().read()
        && let Some(cached) = cache.get(cache_key)
    {
        return cached.clone();
    }
    let path = thumbs_dir().join(format!("{cache_key}.jpg"));
    let uri = if let Some(existing) = non_empty_file_uri(path.clone()) {
        Some(existing)
    } else if write_file_atomic(&path, jpeg_bytes).is_ok() {
        Some(format_file_uri(&path))
    } else {
        None
    };
    if let Ok(mut cache) = thumb_uri_cache().write() {
        if cache.len() >= MAX_MEDIA_URI_CACHE {
            cache.clear();
        }
        cache.insert(cache_key.to_string(), uri.clone());
    }
    uri
}

pub fn clear_media_cache() {
    if let Ok(mut cache) = media_uri_cache().write() {
        cache.clear();
    }
    if let Ok(mut cache) = thumb_uri_cache().write() {
        cache.clear();
    }
    for dir in [images_dir(), videos_dir(), thumbs_dir()] {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        super::worker::hide_directory(&dir);
    }
}

fn sanitize_caption(raw: Option<&str>) -> Option<String> {
    let text = raw.filter(|s| !s.is_empty())?;
    let clean = crate::safety::sanitize_message_text(text);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(clean)
    }
}

pub fn inspect_media_proto(
    message_id: &str,
    media_type: &str,
    raw_proto: &[u8],
) -> Option<MediaMeta> {
    let msg = whatsapp_rust::waproto::codec::message_decode(raw_proto).ok()?;
    let outer_view_once = msg.view_once_message.is_set()
        || msg.view_once_message_v2.is_set()
        || msg.view_once_message_v2_extension.is_set();
    let base = msg.get_base_message();

    let want_video = media_type == "video"
        || base.video_message.is_set()
        || base.ptv_message.is_set();
    let want_image = media_type == "image" || base.image_message.is_set();

    if want_image && let Some(img) = base.image_message.as_option() {
        let is_view_once = outer_view_once || img.view_once.unwrap_or(false);
        let thumb = if is_view_once {
            None
        } else {
            img.jpeg_thumbnail
                .as_deref()
                .filter(|b| !b.is_empty() && b.len() <= MAX_THUMB_BYTES)
                .map(|b| b.to_vec())
        };
        return Some(MediaMeta {
            kind: MediaKind::Image,
            cache_key: media_cache_key(img.file_sha256.as_deref(), message_id),
            ext: image_ext_from_mime(img.mimetype.as_deref()),
            width: img.width.filter(|&w| w > 0),
            height: img.height.filter(|&h| h > 0),
            duration_secs: None,
            file_length: img.file_length.filter(|&n| n > 0),
            is_gif: false,
            is_view_once,
            caption: sanitize_caption(img.caption.as_deref()),
            jpeg_thumbnail: thumb,
        });
    }

    if want_video
        && let Some(vid) = base
            .video_message
            .as_option()
            .or_else(|| base.ptv_message.as_option())
    {
        let is_view_once = outer_view_once || vid.view_once.unwrap_or(false);
        let thumb = if is_view_once {
            None
        } else {
            vid.jpeg_thumbnail
                .as_deref()
                .filter(|b| !b.is_empty() && b.len() <= MAX_THUMB_BYTES)
                .map(|b| b.to_vec())
        };
        return Some(MediaMeta {
            kind: MediaKind::Video,
            cache_key: media_cache_key(vid.file_sha256.as_deref(), message_id),
            ext: video_ext_from_mime(vid.mimetype.as_deref()),
            width: vid.width.filter(|&w| w > 0),
            height: vid.height.filter(|&h| h > 0),
            duration_secs: vid.seconds.filter(|&s| s > 0),
            file_length: vid.file_length.filter(|&n| n > 0),
            is_gif: vid.gif_playback.unwrap_or(false),
            is_view_once,
            caption: sanitize_caption(vid.caption.as_deref()),
            jpeg_thumbnail: thumb,
        });
    }

    None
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

pub async fn fetch_media_to_cache(
    client: &Client,
    message_id: &str,
    media_type: &str,
    raw_proto: &[u8],
) -> MediaOutcome {
    let Ok(msg) = whatsapp_rust::waproto::codec::message_decode(raw_proto) else {
        return MediaOutcome::Failed;
    };
    let Some(meta) = inspect_media_proto(message_id, media_type, raw_proto) else {
        return MediaOutcome::Unsupported;
    };
    if meta.is_view_once {
        return MediaOutcome::Unsupported;
    }
    if cached_media_uri(meta.kind, &meta.cache_key).is_some() {
        return MediaOutcome::Cached;
    }

    let base = msg.get_base_message();
    match meta.kind {
        MediaKind::Image => {
            let Some(img) = base.image_message.as_option().cloned() else {
                return MediaOutcome::Unsupported;
            };
            if img.file_length.is_some_and(|n| n as usize > MAX_IMAGE_BYTES) {
                return MediaOutcome::Unsupported;
            }
            let Ok(bytes) = client.download(&img, DownloadLimits::default()).await else {
                return MediaOutcome::Failed;
            };
            if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
                return MediaOutcome::Failed;
            }
            let key = meta.cache_key.clone();
            let fallback_ext = meta.ext;
            let saved = tokio::task::spawn_blocking(move || {
                let ext = image_ext_from_bytes(&bytes, fallback_ext);
                write_file_atomic(&images_dir().join(format!("{key}.{ext}")), &bytes).ok()
            })
            .await
            .ok()
            .flatten()
            .is_some();
            if !saved {
                return MediaOutcome::Failed;
            }
            invalidate_media_uri(MediaKind::Image, &meta.cache_key);
            if let Some(uri) = cached_media_uri(MediaKind::Image, &meta.cache_key) {
                let _ = uri;
            }
            MediaOutcome::Cached
        }
        MediaKind::Video => {
            let Some(vid) = base
                .video_message
                .as_option()
                .or_else(|| base.ptv_message.as_option())
                .cloned()
            else {
                return MediaOutcome::Unsupported;
            };
            if vid.file_length.is_some_and(|n| n as usize > MAX_VIDEO_BYTES) {
                return MediaOutcome::Unsupported;
            }
            let dir = videos_dir();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = dir.join(format!("{}.tmp.{}.{seq}", meta.cache_key, std::process::id()));
            let Ok(tmp_file) = std::fs::File::create(&tmp_path) else {
                return MediaOutcome::Failed;
            };
            let result = client
                .download_to_writer(&vid, tmp_file, DownloadLimits::default())
                .await;
            let Ok(file) = result else {
                let _ = std::fs::remove_file(&tmp_path);
                return MediaOutcome::Failed;
            };
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            drop(file);
            if len == 0 || len as usize > MAX_VIDEO_BYTES {
                let _ = std::fs::remove_file(&tmp_path);
                return MediaOutcome::Failed;
            }
            let final_path = dir.join(format!("{}.{}", meta.cache_key, meta.ext));
            if std::fs::rename(&tmp_path, &final_path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
                return MediaOutcome::Failed;
            }
            invalidate_media_uri(MediaKind::Video, &meta.cache_key);
            let _ = cached_media_uri(MediaKind::Video, &meta.cache_key);
            MediaOutcome::Cached
        }
    }
}

pub fn format_duration(seconds: u32) -> String {
    let mins = seconds / 60;
    let secs = seconds % 60;
    if mins >= 60 {
        format!("{}:{:02}:{:02}", mins / 60, mins % 60, secs)
    } else {
        format!("{mins}:{secs:02}")
    }
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
    use whatsapp_rust::waproto::whatsapp as wa;

    #[test]
    fn inspect_media_proto_extracts_image_and_video_metadata() {
        let mut img = wa::message::ImageMessage::default();
        img.file_sha256 = Some(vec![0x11, 0x22, 0x33]);
        img.mimetype = Some("image/png".to_string());
        img.width = Some(1200);
        img.height = Some(800);
        img.file_length = Some(45_000);
        img.caption = Some("Sunset".to_string());
        img.jpeg_thumbnail = Some(vec![0xff, 0xd8, 0xff]);
        let mut msg = wa::Message::default();
        msg.image_message = Some(img).into();
        let raw = msg.try_encode_to_vec().unwrap();

        let meta = inspect_media_proto("m1", "image", &raw).unwrap();
        assert_eq!(meta.kind, MediaKind::Image);
        assert_eq!(meta.cache_key, "112233");
        assert_eq!(meta.ext, "png");
        assert_eq!(meta.width, Some(1200));
        assert_eq!(meta.height, Some(800));
        assert_eq!(meta.file_length, Some(45_000));
        assert_eq!(meta.caption.as_deref(), Some("Sunset"));
        assert!(!meta.is_view_once);
        assert!(meta.jpeg_thumbnail.is_some());

        let mut vid = wa::message::VideoMessage::default();
        vid.file_sha256 = Some(vec![0xaa, 0xbb]);
        vid.mimetype = Some("video/mp4".to_string());
        vid.width = Some(720);
        vid.height = Some(1280);
        vid.seconds = Some(65);
        vid.file_length = Some(2_500_000);
        vid.gif_playback = Some(true);
        let mut vmsg = wa::Message::default();
        vmsg.video_message = Some(vid).into();
        let vraw = vmsg.try_encode_to_vec().unwrap();

        let vmeta = inspect_media_proto("m2", "video", &vraw).unwrap();
        assert_eq!(vmeta.kind, MediaKind::Video);
        assert_eq!(vmeta.cache_key, "aabb");
        assert_eq!(vmeta.ext, "mp4");
        assert_eq!(vmeta.duration_secs, Some(65));
        assert!(vmeta.is_gif);
        assert!(!vmeta.is_view_once);
    }

    #[test]
    fn inspect_media_proto_marks_view_once() {
        let mut img = wa::message::ImageMessage::default();
        img.file_sha256 = Some(vec![0x01]);
        img.view_once = Some(true);
        img.jpeg_thumbnail = Some(vec![1, 2, 3]);
        let mut inner = wa::Message::default();
        inner.image_message = Some(img).into();
        let mut future = wa::message::FutureProofMessage::default();
        future.message = Some(inner).into();
        let mut outer = wa::Message::default();
        outer.view_once_message = Some(future).into();
        let raw = outer.try_encode_to_vec().unwrap();

        let meta = inspect_media_proto("m3", "image", &raw).unwrap();
        assert!(meta.is_view_once);
        assert!(meta.jpeg_thumbnail.is_none());
    }

    #[test]
    fn media_queue_prioritizes_manual_download_and_retries() {
        let mut q = MediaQueue::default();
        q.enqueue("img1");
        q.enqueue("img2");
        q.enqueue_priority("vid1");
        assert_eq!(q.pop_next(4).as_deref(), Some("vid1"));
        assert!(q.is_in_flight("vid1"));

        q.finish("vid1", MediaOutcome::Failed);
        q.enqueue("vid1");
        q.finish("vid1", MediaOutcome::Failed);
        q.enqueue("vid1");
        // After MEDIA_MAX_ATTEMPTS failures, auto-enqueue skips it,
        // but manual enqueue_priority resets the attempt budget.
        assert_ne!(q.pop_next(4).as_deref(), Some("vid1"));
        q.enqueue_priority("vid1");
        assert_eq!(q.pop_next(4).as_deref(), Some("vid1"));
    }

    #[test]
    fn formats_duration_and_file_size() {
        assert_eq!(format_duration(9), "0:09");
        assert_eq!(format_duration(75), "1:15");
        assert_eq!(format_duration(3661), "1:01:01");
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(25_600), "25 KB");
        assert_eq!(format_file_size(2_621_440), "2.5 MB");
    }
}
