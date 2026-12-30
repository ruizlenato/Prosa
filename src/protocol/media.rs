use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::{DynamicImage, ImageDecoder, ImageFormat};
use whatsapp_rust::Client;
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::wacore::proto_helpers::MessageExt;
use whatsapp_rust::waproto::whatsapp as wa;

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_VIDEO_BYTES: usize = 100 * 1024 * 1024;
const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
const MAX_THUMB_BYTES: usize = 512 * 1024;
const MAX_VIDEO_HQ_THUMB_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CONCURRENT_MEDIA: usize = 4;

const fn download_limits_for(max_plaintext: usize) -> DownloadLimits {
    DownloadLimits::new((max_plaintext as u64) + 1024, max_plaintext as u64)
}
const MEDIA_MAX_ATTEMPTS: u32 = 2;
const MAX_MEDIA_URI_CACHE: usize = 4096;
const IMAGE_PREVIEW_SIDE: u32 = 768;
const MAX_IMAGE_PREVIEW_SOURCE_SIDE: u32 = 8192;
const MAX_IMAGE_PREVIEW_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_IMAGE_PREVIEW_BYTES: usize = 384 * 1024;

static IMAGES_DIR: OnceLock<PathBuf> = OnceLock::new();
static VIDEOS_DIR: OnceLock<PathBuf> = OnceLock::new();
static AUDIOS_DIR: OnceLock<PathBuf> = OnceLock::new();
static THUMBS_DIR: OnceLock<PathBuf> = OnceLock::new();
static MEDIA_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();
static THUMB_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();
static VIDEO_HQ_THUMB_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> =
    OnceLock::new();
static IMAGE_PREVIEW_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> =
    OnceLock::new();
static IMAGE_PREVIEW_WORKER: Mutex<()> = Mutex::new(());
static VIDEO_CODEC_SUPPORT: OnceLock<VideoCodecSupport> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

// MFVideoFormat_AV1 subtype GUID (FOURCC 'AV01') for Windows CodecQuery.
const VIDEO_SUBTYPE_AV1: &str = "{31305641-0000-0010-8000-00AA00389B71}";
const VIDEO_SUBTYPE_HEVC_FALLBACK: &str = "{43564548-0000-0010-8000-00AA00389B71}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoCodecSupport {
    pub hevc: bool,
    pub av1: bool,
}

pub fn video_codec_support() -> VideoCodecSupport {
    *VIDEO_CODEC_SUPPORT.get_or_init(detect_windows_video_codecs)
}

fn detect_windows_video_codecs() -> VideoCodecSupport {
    use windows::Media::Core::{CodecCategory, CodecKind, CodecQuery, CodecSubtypes};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let Ok(query) = CodecQuery::new() else {
        tracing::debug!("CodecQuery initialization failed; defaulting HEVC/AV1 support to false");
        return VideoCodecSupport {
            hevc: false,
            av1: false,
        };
    };

    let has_decoder = |subtype: &HSTRING| -> bool {
        query
            .FindAllAsync(CodecKind::Video, CodecCategory::Decoder, subtype)
            .and_then(|op| op.join())
            .and_then(|list| list.Size())
            .map(|count| count > 0)
            .unwrap_or(false)
    };

    let hevc_subtype = CodecSubtypes::VideoFormatHevc()
        .unwrap_or_else(|_| HSTRING::from(VIDEO_SUBTYPE_HEVC_FALLBACK));
    let mut hevc = has_decoder(&hevc_subtype);
    if !hevc
        && let Ok(h265_subtype) = CodecSubtypes::VideoFormatH265()
    {
        hevc = has_decoder(&h265_subtype);
    }

    let av1_subtype = HSTRING::from(VIDEO_SUBTYPE_AV1);
    let av1 = has_decoder(&av1_subtype);

    tracing::debug!(hevc, av1, "Detected Windows video codec decoders");
    VideoCodecSupport { hevc, av1 }
}

pub fn is_hd_paired_media_type(paired: Option<wa::context_info::PairedMediaType>) -> bool {
    use wa::context_info::PairedMediaType;
    matches!(
        paired,
        Some(
            PairedMediaType::HD_IMAGE_CHILD
                | PairedMediaType::HD_VIDEO_CHILD
                | PairedMediaType::HEVC_VIDEO_CHILD
                | PairedMediaType::AV1_VIDEO_CHILD
                | PairedMediaType::STREAMED_VIDEO_CHILD
                | PairedMediaType::ORIGINAL_IMAGE_CHILD
                | PairedMediaType::ORIGINAL_VIDEO_CHILD
        )
    )
}

pub fn is_paired_child_media_type(paired: Option<wa::context_info::PairedMediaType>) -> bool {
    use wa::context_info::PairedMediaType;
    is_hd_paired_media_type(paired) || matches!(paired, Some(PairedMediaType::MOTION_PHOTO_CHILD))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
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
    pub is_ptt: bool,
    pub is_view_once: bool,
    pub is_hd: bool,
    pub caption: Option<String>,
    pub jpeg_thumbnail: Option<Arc<[u8]>>,
    pub waveform: Option<Arc<[u8]>>,
}

#[derive(Default)]
pub struct MediaQueue {
    pending: VecDeque<String>,
    pending_set: HashSet<String>,
    in_flight: HashSet<String>,
    completed: HashSet<String>,
    attempts: HashMap<String, u32>,
}

impl MediaQueue {
    pub fn enqueue(&mut self, id: &str) {
        if self.in_flight.contains(id)
            || self.completed.contains(id)
            || self.pending_set.contains(id)
        {
            return;
        }
        if self.attempts.get(id).copied().unwrap_or(0) >= MEDIA_MAX_ATTEMPTS {
            return;
        }
        let owned = id.to_string();
        self.pending_set.insert(owned.clone());
        self.pending.push_back(owned);
    }

    pub fn enqueue_priority(&mut self, id: &str) {
        if self.in_flight.contains(id) {
            return;
        }
        self.completed.remove(id);
        self.attempts.remove(id);
        if self.pending_set.contains(id) {
            if self.pending.front().map(String::as_str) == Some(id) {
                return;
            }
            self.pending.retain(|existing| existing != id);
        } else {
            self.pending_set.insert(id.to_string());
        }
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
        self.pending_set.remove(&next);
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

    pub fn invalidate(&mut self, id: &str) {
        self.completed.remove(id);
        self.attempts.remove(id);
        if self.pending_set.remove(id) {
            self.pending.retain(|existing| existing != id);
        }
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.pending_set.clear();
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

fn ensure_visible_media_subdir(name: &str) -> PathBuf {
    let dir = super::worker::base_dir().join("media").join(name);
    let _ = std::fs::create_dir_all(&dir);
    super::worker::mark_directory_not_indexed(&dir);
    dir
}

pub fn images_dir() -> PathBuf {
    IMAGES_DIR
        .get_or_init(|| ensure_visible_media_subdir("images"))
        .clone()
}

pub fn videos_dir() -> PathBuf {
    VIDEOS_DIR
        .get_or_init(|| ensure_visible_media_subdir("videos"))
        .clone()
}

pub fn audios_dir() -> PathBuf {
    AUDIOS_DIR
        .get_or_init(|| ensure_hidden_media_subdir("audio"))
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

fn video_hq_thumb_uri_cache() -> &'static RwLock<HashMap<String, Option<String>>> {
    VIDEO_HQ_THUMB_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn image_preview_uri_cache() -> &'static RwLock<HashMap<String, Option<String>>> {
    IMAGE_PREVIEW_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub fn image_preview_path(cache_key: &str) -> PathBuf {
    thumbs_dir().join(format!("{cache_key}_preview.jpg"))
}

fn preview_cache_key_from_uri(uri: &str) -> Option<&str> {
    let filename = uri.rsplit(['/', '\\']).next()?;
    let (stem, ext) = filename.rsplit_once('.')?;
    if stem.is_empty() || stem.ends_with("_preview") {
        return None;
    }
    (ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")).then_some(stem)
}

fn set_cached_image_preview_uri(cache_key: &str, uri: Option<String>) {
    if let Ok(mut cache) = image_preview_uri_cache().write() {
        if cache.len() >= MAX_MEDIA_URI_CACHE {
            cache.clear();
        }
        cache.insert(cache_key.to_string(), uri);
    }
}

pub fn cached_image_preview_uri_for_uri(original_uri: &str) -> Option<String> {
    let key = preview_cache_key_from_uri(original_uri)?;
    if let Ok(cache) = image_preview_uri_cache().read()
        && let Some(cached) = cache.get(key)
    {
        return cached.clone();
    }
    let uri = non_empty_file_uri(image_preview_path(key));
    set_cached_image_preview_uri(key, uri.clone());
    uri
}

pub fn local_path_from_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file:///")
        .or_else(|| uri.strip_prefix("file://"))?;
    let mut decoded: Vec<u8> = Vec::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let escape = (bytes[index] == b'%')
            .then(|| rest.get(index + 1..index + 3))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match escape {
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    let path = String::from_utf8(decoded).ok()?.replace('/', "\\");
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub fn video_hq_thumb_path(cache_key: &str) -> PathBuf {
    thumbs_dir().join(format!("{cache_key}_hq.jpg"))
}

pub fn cached_video_hq_thumb_uri(cache_key: &str) -> Option<String> {
    if cache_key.is_empty() {
        return None;
    }
    if let Ok(cache) = video_hq_thumb_uri_cache().read()
        && let Some(cached) = cache.get(cache_key)
    {
        return cached.clone();
    }
    let uri = non_empty_file_uri(video_hq_thumb_path(cache_key));
    if let Ok(mut cache) = video_hq_thumb_uri_cache().write() {
        if cache.len() >= MAX_MEDIA_URI_CACHE {
            cache.clear();
        }
        cache.insert(cache_key.to_string(), uri.clone());
    }
    uri
}

pub fn extract_video_hq_thumbnail(cache_key: &str, video_path: &Path) -> Option<String> {
    use windows::Storage::FileProperties::{ThumbnailMode, ThumbnailOptions, ThumbnailType};
    use windows::Storage::StorageFile;
    use windows::Storage::Streams::DataReader;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    if cache_key.is_empty() {
        return None;
    }
    if let Some(existing) = cached_video_hq_thumb_uri(cache_key) {
        return Some(existing);
    }
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(video_path.as_os_str()))
        .ok()?
        .join()
        .ok()?;
    let thumb = file
        .GetThumbnailAsync(
            ThumbnailMode::VideosView,
            640,
            ThumbnailOptions::ResizeThumbnail,
        )
        .ok()?
        .join()
        .ok()?;
    if thumb.Type().ok()? != ThumbnailType::Image {
        return None;
    }
    let size = thumb.Size().ok()?;
    if size == 0 || (size as usize) > MAX_VIDEO_HQ_THUMB_BYTES {
        return None;
    }
    let stream = thumb.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let loaded = reader.LoadAsync(size as u32).ok()?.join().ok()?;
    if loaded == 0 {
        return None;
    }
    let mut bytes = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    let path = video_hq_thumb_path(cache_key);
    write_file_atomic(&path, &bytes).ok()?;
    let uri = format_file_uri(&path);
    if let Ok(mut cache) = video_hq_thumb_uri_cache().write() {
        if cache.len() >= MAX_MEDIA_URI_CACHE {
            cache.clear();
        }
        cache.insert(cache_key.to_string(), Some(uri.clone()));
    }
    Some(uri)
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

pub(crate) fn format_file_uri(path: &Path) -> String {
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

fn image_ext_from_file(path: &Path, fallback: &'static str) -> &'static str {
    let Ok(mut file) = std::fs::File::open(path) else {
        return fallback;
    };
    let mut header = [0u8; 64];
    let Ok(read) = file.read(&mut header) else {
        return fallback;
    };
    image_ext_from_bytes(&header[..read], fallback)
}

fn encode_image_preview_from_file(path: &Path) -> Option<Vec<u8>> {
    let _worker = IMAGE_PREVIEW_WORKER.lock().ok()?;
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = JpegDecoder::new(BufReader::new(file)).ok()?;
    let (width, height) = decoder.dimensions();
    let longest_side = width.max(height);
    if width == 0
        || height == 0
        || longest_side <= IMAGE_PREVIEW_SIDE
        || longest_side > MAX_IMAGE_PREVIEW_SOURCE_SIDE
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PREVIEW_SOURCE_PIXELS
    {
        return None;
    }

    let orientation = decoder.orientation().ok()?;
    let mut preview = DynamicImage::from_decoder(decoder)
        .ok()?
        .thumbnail(IMAGE_PREVIEW_SIDE, IMAGE_PREVIEW_SIDE);
    preview.apply_orientation(orientation);
    let mut encoded = Vec::new();
    JpegEncoder::new_with_quality(&mut encoded, 80)
        .encode_image(&preview)
        .ok()?;
    (encoded.len() <= MAX_IMAGE_PREVIEW_BYTES).then_some(encoded)
}

fn ensure_image_preview_from_file(cache_key: &str, source_path: &Path) -> Option<String> {
    if cache_key.is_empty() {
        return None;
    }
    let path = image_preview_path(cache_key);
    if let Some(existing) = non_empty_file_uri(path.clone()) {
        return Some(existing);
    }
    let encoded = encode_image_preview_from_file(source_path)?;
    write_file_atomic(&path, &encoded).ok()?;
    Some(format_file_uri(&path))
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

fn audio_ext_from_mime(mime: Option<&str>) -> &'static str {
    let lower = mime.unwrap_or("").to_ascii_lowercase();
    if lower.contains("ogg") || lower.contains("opus") {
        "ogg"
    } else if lower.contains("mpeg") || lower.contains("mp3") {
        "mp3"
    } else if lower.contains("mp4") || lower.contains("m4a") {
        "m4a"
    } else if lower.contains("aac") {
        "aac"
    } else if lower.contains("wav") {
        "wav"
    } else {
        "ogg"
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
        MediaKind::Audio => (audios_dir(), &["ogg", "m4a", "mp3", "aac", "wav", "opus"]),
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
        MediaKind::Audio => 'a',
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

fn set_cached_media_uri(kind: MediaKind, cache_key: &str, uri: Option<String>) {
    if let Ok(mut cache) = media_uri_cache().write() {
        if cache.len() >= MAX_MEDIA_URI_CACHE {
            cache.clear();
        }
        cache.insert(media_cache_slot(kind, cache_key), uri);
    }
}

fn invalidate_media_uri(kind: MediaKind, cache_key: &str) {
    if let Ok(mut cache) = media_uri_cache().write() {
        cache.remove(&media_cache_slot(kind, cache_key));
    }
    if kind == MediaKind::Image
        && let Ok(mut cache) = image_preview_uri_cache().write()
    {
        cache.remove(cache_key);
    }
}

pub fn remove_cached_media_for_proto(message_id: &str, media_type: &str, raw_proto: &[u8]) {
    let Some(meta) = inspect_media_proto(message_id, media_type, raw_proto) else {
        return;
    };
    let (dir, exts): (PathBuf, &[&str]) = match meta.kind {
        MediaKind::Image => (images_dir(), &["jpg", "png", "webp", "gif"]),
        MediaKind::Video => (videos_dir(), &["mp4", "mov", "webm"]),
        MediaKind::Audio => (audios_dir(), &["ogg", "m4a", "mp3", "aac", "wav", "opus"]),
    };
    let fallback_key = safe_media_stem(message_id);
    for key in [meta.cache_key.as_str(), fallback_key.as_str()] {
        if key.is_empty() {
            continue;
        }
        for ext in exts {
            let _ = std::fs::remove_file(dir.join(format!("{key}.{ext}")));
        }
        invalidate_media_uri(meta.kind, key);
        if meta.kind == MediaKind::Image {
            let _ = std::fs::remove_file(image_preview_path(key));
        }
        if meta.kind == MediaKind::Video {
            let _ = std::fs::remove_file(video_hq_thumb_path(key));
            if let Ok(mut cache) = video_hq_thumb_uri_cache().write() {
                cache.remove(key);
            }
        }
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
    if let Ok(mut cache) = video_hq_thumb_uri_cache().write() {
        cache.clear();
    }
    if let Ok(mut cache) = image_preview_uri_cache().write() {
        cache.clear();
    }
    for dir in [images_dir(), videos_dir()] {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        super::worker::mark_directory_not_indexed(&dir);
    }
    for dir in [audios_dir(), thumbs_dir()] {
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

pub fn inspect_media_message(
    message_id: &str,
    media_type: &str,
    msg: &wa::Message,
) -> Option<MediaMeta> {
    let outer_view_once = msg.view_once_message.is_set()
        || msg.view_once_message_v2.is_set()
        || msg.view_once_message_v2_extension.is_set();
    let base = msg.get_base_message();

    let want_video = media_type == "video"
        || base.video_message.is_set()
        || base.ptv_message.is_set();
    let want_image = media_type == "image" || base.image_message.is_set();
    let want_audio = media_type == "audio" || base.audio_message.is_set();

    if want_image && let Some(img) = base.image_message.as_option() {
        let is_view_once = outer_view_once || img.view_once.unwrap_or(false);
        let thumb = if is_view_once {
            None
        } else {
            img.jpeg_thumbnail
                .as_deref()
                .filter(|b| !b.is_empty() && b.len() <= MAX_THUMB_BYTES)
                .map(Arc::from)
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
            is_ptt: false,
            is_view_once,
            is_hd: is_hd_paired_media_type(
                img.context_info
                    .as_option()
                    .and_then(|ctx| ctx.paired_media_type),
            ),
            caption: sanitize_caption(img.caption.as_deref()),
            jpeg_thumbnail: thumb,
            waveform: None,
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
                .map(Arc::from)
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
            is_ptt: false,
            is_view_once,
            is_hd: is_hd_paired_media_type(
                vid.context_info
                    .as_option()
                    .and_then(|ctx| ctx.paired_media_type),
            ),
            caption: sanitize_caption(vid.caption.as_deref()),
            jpeg_thumbnail: thumb,
            waveform: None,
        });
    }

    if want_audio && let Some(aud) = base.audio_message.as_option() {
        let is_view_once = outer_view_once || aud.view_once.unwrap_or(false);
        let waveform = if is_view_once {
            None
        } else {
            aud.waveform
                .as_deref()
                .filter(|w| !w.is_empty())
                .map(|w| Arc::from(&w[..w.len().min(64)]))
        };
        return Some(MediaMeta {
            kind: MediaKind::Audio,
            cache_key: media_cache_key(aud.file_sha256.as_deref(), message_id),
            ext: audio_ext_from_mime(aud.mimetype.as_deref()),
            width: None,
            height: None,
            duration_secs: aud.seconds.filter(|&s| s > 0),
            file_length: aud.file_length.filter(|&n| n > 0),
            is_gif: false,
            is_ptt: aud.ptt.unwrap_or(false),
            is_view_once,
            is_hd: false,
            caption: None,
            jpeg_thumbnail: None,
            waveform,
        });
    }

    None
}

pub fn inspect_media_proto(
    message_id: &str,
    media_type: &str,
    raw_proto: &[u8],
) -> Option<MediaMeta> {
    let msg = whatsapp_rust::waproto::codec::message_decode(raw_proto).ok()?;
    inspect_media_message(message_id, media_type, &msg)
}

#[cfg(test)]
pub fn extract_quoted_preview_uri(
    quoted_message_id: &str,
    quoted_media_type: &str,
    reply_raw_proto: Option<&[u8]>,
    quoted_raw_proto: Option<&[u8]>,
) -> Option<String> {
    if quoted_media_type != "image" && quoted_media_type != "video" {
        return None;
    }

    if let Some(raw) = quoted_raw_proto
        && let Some(meta) = inspect_media_proto(quoted_message_id, quoted_media_type, raw)
    {
        if meta.is_view_once {
            return None;
        }
        if meta.kind == MediaKind::Image
            && let Some(uri) = cached_media_uri(MediaKind::Image, &meta.cache_key)
        {
            return Some(uri);
        }
        if let Some(thumb) = meta.jpeg_thumbnail.as_deref()
            && let Some(uri) = ensure_thumbnail_uri(&meta.cache_key, thumb)
        {
            return Some(uri);
        }
    }

    let reply_raw = reply_raw_proto?;
    let msg = whatsapp_rust::waproto::codec::message_decode(reply_raw).ok()?;
    let qm = msg.context_info()?.quoted_message.as_option()?;
    let outer_view_once = qm.view_once_message.is_set()
        || qm.view_once_message_v2.is_set()
        || qm.view_once_message_v2_extension.is_set();
    let base = qm.get_base_message();
    let fallback_id = if quoted_message_id.is_empty() {
        "q_quote".to_string()
    } else {
        format!("q_{quoted_message_id}")
    };

    if quoted_media_type == "image"
        && let Some(img) = base.image_message.as_option()
    {
        if outer_view_once || img.view_once.unwrap_or(false) {
            return None;
        }
        let key = media_cache_key(img.file_sha256.as_deref(), &fallback_id);
        return cached_media_uri(MediaKind::Image, &key).or_else(|| {
            img.jpeg_thumbnail
                .as_deref()
                .and_then(|b| ensure_thumbnail_uri(&key, b))
        });
    }

    if quoted_media_type == "video"
        && let Some(vid) = base
            .video_message
            .as_option()
            .or_else(|| base.ptv_message.as_option())
    {
        if outer_view_once || vid.view_once.unwrap_or(false) {
            return None;
        }
        let key = media_cache_key(vid.file_sha256.as_deref(), &fallback_id);
        return vid
            .jpeg_thumbnail
            .as_deref()
            .and_then(|b| ensure_thumbnail_uri(&key, b));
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
    let Some(meta) = inspect_media_message(message_id, media_type, &msg) else {
        return MediaOutcome::Unsupported;
    };
    if meta.is_view_once {
        return MediaOutcome::Unsupported;
    }
    let check_kind = meta.kind;
    let check_key = meta.cache_key.clone();
    let already_cached =
        tokio::task::spawn_blocking(move || cached_media_uri(check_kind, &check_key))
            .await
            .ok()
            .flatten()
            .is_some();
    if already_cached {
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
            let key = meta.cache_key.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                let dir = images_dir();
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_path = dir.join(format!("{key}.tmp.{}.{seq}", std::process::id()));
                let tmp_file = std::fs::File::create(&tmp_path).ok()?;
                Some((tmp_path, dir, tmp_file))
            })
            .await
            .ok()
            .flatten();
            let Some((tmp_path, dir, tmp_file)) = prepared else {
                return MediaOutcome::Failed;
            };
            let result = client
                .download_to_writer(&img, tmp_file, download_limits_for(MAX_IMAGE_BYTES))
                .await;
            let Ok(file) = result else {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_file(&tmp_path);
                })
                .await;
                return MediaOutcome::Failed;
            };
            let key = meta.cache_key.clone();
            let fallback_ext = meta.ext;
            let saved_uri = tokio::task::spawn_blocking(move || {
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                drop(file);
                if len == 0 || len as usize > MAX_IMAGE_BYTES {
                    let _ = std::fs::remove_file(&tmp_path);
                    return None;
                }
                let ext = image_ext_from_file(&tmp_path, fallback_ext);
                let final_path = dir.join(format!("{key}.{ext}"));
                if std::fs::rename(&tmp_path, &final_path).is_err() {
                    let _ = std::fs::remove_file(&tmp_path);
                    return None;
                }
                if ext == "jpg" {
                    let preview_uri = ensure_image_preview_from_file(&key, &final_path);
                    set_cached_image_preview_uri(&key, preview_uri);
                }
                Some(format_file_uri(&final_path))
            })
            .await
            .ok()
            .flatten();
            let Some(uri) = saved_uri else {
                return MediaOutcome::Failed;
            };
            set_cached_media_uri(MediaKind::Image, &meta.cache_key, Some(uri));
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
            let key = meta.cache_key.clone();
            let ext = meta.ext;
            let prepared = tokio::task::spawn_blocking(move || {
                let dir = videos_dir();
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_path = dir.join(format!("{key}.tmp.{}.{seq}", std::process::id()));
                let final_path = dir.join(format!("{key}.{ext}"));
                let tmp_file = std::fs::File::create(&tmp_path).ok()?;
                Some((tmp_path, final_path, tmp_file))
            })
            .await
            .ok()
            .flatten();
            let Some((tmp_path, final_path, tmp_file)) = prepared else {
                return MediaOutcome::Failed;
            };
            let result = client
                .download_to_writer(&vid, tmp_file, download_limits_for(MAX_VIDEO_BYTES))
                .await;
            let Ok(file) = result else {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_file(&tmp_path);
                })
                .await;
                return MediaOutcome::Failed;
            };
            let hq_key = meta.cache_key.clone();
            let saved_uri = tokio::task::spawn_blocking(move || {
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                drop(file);
                if len == 0 || len as usize > MAX_VIDEO_BYTES {
                    let _ = std::fs::remove_file(&tmp_path);
                    return None;
                }
                if std::fs::rename(&tmp_path, &final_path).is_err() {
                    let _ = std::fs::remove_file(&tmp_path);
                    return None;
                }
                let _ = extract_video_hq_thumbnail(&hq_key, &final_path);
                Some(format_file_uri(&final_path))
            })
            .await
            .ok()
            .flatten();
            let Some(uri) = saved_uri else {
                return MediaOutcome::Failed;
            };
            set_cached_media_uri(MediaKind::Video, &meta.cache_key, Some(uri));
            MediaOutcome::Cached
        }
        MediaKind::Audio => {
            let Some(aud) = base.audio_message.as_option().cloned() else {
                return MediaOutcome::Unsupported;
            };
            if aud.file_length.is_some_and(|n| n as usize > MAX_AUDIO_BYTES) {
                return MediaOutcome::Unsupported;
            }
            let key = meta.cache_key.clone();
            let ext = meta.ext;
            let prepared = tokio::task::spawn_blocking(move || {
                let dir = audios_dir();
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_path = dir.join(format!("{key}.tmp.{}.{seq}", std::process::id()));
                let final_path = dir.join(format!("{key}.{ext}"));
                let tmp_file = std::fs::File::create(&tmp_path).ok()?;
                Some((tmp_path, final_path, tmp_file))
            })
            .await
            .ok()
            .flatten();
            let Some((tmp_path, final_path, tmp_file)) = prepared else {
                return MediaOutcome::Failed;
            };
            let result = client
                .download_to_writer(&aud, tmp_file, download_limits_for(MAX_AUDIO_BYTES))
                .await;
            let Ok(file) = result else {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_file(&tmp_path);
                })
                .await;
                return MediaOutcome::Failed;
            };
            let saved_uri = tokio::task::spawn_blocking(move || {
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                drop(file);
                if len == 0 || len as usize > MAX_AUDIO_BYTES {
                    let _ = std::fs::remove_file(&tmp_path);
                    return None;
                }
                if std::fs::rename(&tmp_path, &final_path).is_err() {
                    let _ = std::fs::remove_file(&tmp_path);
                    return None;
                }
                Some(format_file_uri(&final_path))
            })
            .await
            .ok()
            .flatten();
            let Some(uri) = saved_uri else {
                return MediaOutcome::Failed;
            };
            set_cached_media_uri(MediaKind::Audio, &meta.cache_key, Some(uri));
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
    use image::{ImageEncoder, Rgb, RgbImage};
    use std::io::Cursor;
    use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
    use whatsapp_rust::waproto::whatsapp as wa;

    fn write_temp_test_file(name: &str, bytes: &[u8]) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{name}_{}_{seq}.jpg", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn jpeg_preview_resizes_and_preserves_exif_orientation() {
        let source = RgbImage::from_fn(800, 400, |x, _| {
            if x < 400 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new(&mut bytes);
        encoder
            .set_exif_metadata(
                b"II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00"
                    .to_vec(),
            )
            .unwrap();
        encoder.encode_image(&source).unwrap();

        let src_path = write_temp_test_file("preview_exif", &bytes);
        let preview = encode_image_preview_from_file(&src_path).unwrap();
        let _ = std::fs::remove_file(&src_path);
        let preview = image::load_from_memory_with_format(&preview, ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        assert_eq!(preview.dimensions(), (384, IMAGE_PREVIEW_SIDE));
        let Rgb([red_top, _, blue_top]) = *preview.get_pixel(192, 192);
        let Rgb([red_bottom, _, blue_bottom]) = *preview.get_pixel(192, 576);
        assert!(red_top > blue_top);
        assert!(red_bottom < blue_bottom);
    }

    #[test]
    fn jpeg_preview_skips_small_invalid_and_oversized_sources() {
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode_image(&RgbImage::new(32, 16))
            .unwrap();
        let small_path = write_temp_test_file("preview_small", &bytes);
        assert!(encode_image_preview_from_file(&small_path).is_none());
        let _ = std::fs::remove_file(&small_path);

        let invalid_path = write_temp_test_file("preview_invalid", b"not a JPEG");
        assert!(encode_image_preview_from_file(&invalid_path).is_none());
        let _ = std::fs::remove_file(&invalid_path);

        let sof = bytes
            .windows(2)
            .position(|marker| marker == [0xff, 0xc0])
            .unwrap();
        for (width, height) in [(8193u16, 16u16), (8192, 8192)] {
            bytes[sof + 5..sof + 7].copy_from_slice(&height.to_be_bytes());
            bytes[sof + 7..sof + 9].copy_from_slice(&width.to_be_bytes());
            let decoder = JpegDecoder::new(Cursor::new(&bytes)).unwrap();
            assert_eq!(decoder.dimensions(), (u32::from(width), u32::from(height)));
            let oversized_path = write_temp_test_file("preview_oversized", &bytes);
            assert!(encode_image_preview_from_file(&oversized_path).is_none());
            let _ = std::fs::remove_file(&oversized_path);
        }
    }

    #[test]
    fn image_preview_disk_cache_persists_uri_and_cleans_on_remove() {
        let key = format!("test_img_preview_{}", std::process::id());
        let preview_path = image_preview_path(&key);
        let _ = std::fs::remove_file(&preview_path);
        if let Ok(mut cache) = image_preview_uri_cache().write() {
            cache.remove(&key);
        }

        let original_jpg_uri = format!("file:///images/{key}.jpg");
        let original_jpeg_uri = format!("file:///images/{key}.JPEG");
        let original_png_uri = format!("file:///images/{key}.png");
        assert_eq!(cached_image_preview_uri_for_uri(&original_jpg_uri), None);

        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode_image(&RgbImage::new(900, 600))
            .unwrap();
        let src_path = write_temp_test_file("preview_src", &bytes);
        let generated_uri = ensure_image_preview_from_file(&key, &src_path).unwrap();
        let _ = std::fs::remove_file(&src_path);
        assert!(preview_path.exists());
        assert!(generated_uri.ends_with(&format!("{key}_preview.jpg")));

        set_cached_image_preview_uri(&key, Some(generated_uri.clone()));
        assert_eq!(
            cached_image_preview_uri_for_uri(&original_jpg_uri).as_deref(),
            Some(generated_uri.as_str())
        );
        assert_eq!(
            cached_image_preview_uri_for_uri(&original_jpeg_uri).as_deref(),
            Some(generated_uri.as_str())
        );
        assert_eq!(cached_image_preview_uri_for_uri(&original_png_uri), None);
        assert_eq!(cached_image_preview_uri_for_uri(&generated_uri), None);

        if let Ok(mut cache) = image_preview_uri_cache().write() {
            cache.remove(&key);
        }
        assert_eq!(
            cached_image_preview_uri_for_uri(&original_jpg_uri).as_deref(),
            Some(generated_uri.as_str())
        );

        let mut img = wa::message::ImageMessage::default();
        img.mimetype = Some("image/jpeg".to_string());
        let mut msg = wa::Message::default();
        msg.image_message = Some(img).into();
        let raw = msg.try_encode_to_vec().unwrap();
        remove_cached_media_for_proto(&key, "image", &raw);
        assert!(!preview_path.exists());
        assert_eq!(cached_image_preview_uri_for_uri(&original_jpg_uri), None);
    }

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
    fn video_hq_thumb_cache_reads_and_cleans_hq_file() {
        let key = format!("test_hq_thumb_{}", std::process::id());
        let hq_path = video_hq_thumb_path(&key);
        let _ = std::fs::remove_file(&hq_path);
        if let Ok(mut cache) = video_hq_thumb_uri_cache().write() {
            cache.remove(&key);
        }
        assert_eq!(cached_video_hq_thumb_uri(&key), None);

        std::fs::write(&hq_path, [0xff, 0xd8, 0xff, 0xd9]).unwrap();
        if let Ok(mut cache) = video_hq_thumb_uri_cache().write() {
            cache.remove(&key);
        }
        let uri = cached_video_hq_thumb_uri(&key);
        assert!(uri.as_deref().is_some_and(|u| u.ends_with("_hq.jpg")));

        let mut vid = wa::message::VideoMessage::default();
        vid.mimetype = Some("video/mp4".to_string());
        let mut msg = wa::Message::default();
        msg.video_message = Some(vid).into();
        let raw = msg.try_encode_to_vec().unwrap();
        remove_cached_media_for_proto(&key, "video", &raw);
        assert!(!hq_path.exists());
        assert_eq!(cached_video_hq_thumb_uri(&key), None);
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
    fn media_queue_dedup_priority_invalidate_and_clear() {
        let mut q = MediaQueue::default();
        q.enqueue("a");
        q.enqueue("b");
        q.enqueue("a");
        q.enqueue("b");
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending_set.len(), 2);

        q.enqueue_priority("b");
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending_set.len(), 2);
        assert_eq!(q.pending.front().map(String::as_str), Some("b"));

        q.enqueue_priority("b");
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending_set.len(), 2);

        q.enqueue_priority("c");
        assert_eq!(q.pending.len(), 3);
        assert_eq!(q.pending_set.len(), 3);

        assert_eq!(q.pop_next(4).as_deref(), Some("c"));
        assert!(!q.pending_set.contains("c"));
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending_set.len(), 2);

        q.enqueue("c");
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending_set.len(), 2);

        q.invalidate("a");
        assert!(!q.pending_set.contains("a"));
        assert_eq!(q.pending.len(), 1);
        assert_eq!(q.pending_set.len(), 1);

        q.enqueue("a");
        assert!(q.pending_set.contains("a"));
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending_set.len(), 2);

        assert_eq!(q.pop_next(4).as_deref(), Some("b"));
        assert_eq!(q.pop_next(4).as_deref(), Some("a"));
        assert_eq!(q.pop_next(4), None);
        assert!(q.pending_set.is_empty());

        q.finish("c", MediaOutcome::Cached);
        q.enqueue("c");
        assert!(q.pending.is_empty());
        assert!(q.pending_set.is_empty());

        q.invalidate("c");
        q.enqueue("c");
        assert_eq!(q.pending.len(), 1);
        assert!(q.pending_set.contains("c"));

        q.clear();
        assert!(q.pending.is_empty());
        assert!(q.pending_set.is_empty());
        assert!(q.in_flight.is_empty());
        assert!(q.completed.is_empty());
        assert!(q.attempts.is_empty());
        assert_eq!(q.pop_next(4), None);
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

    #[test]
    fn extract_quoted_preview_uri_reads_embedded_thumb_and_skips_view_once() {
        let mut q_img = wa::message::ImageMessage::default();
        q_img.file_sha256 = Some(vec![0xde, 0xad, 0xbe, 0xef]);
        q_img.jpeg_thumbnail = Some(vec![0xff, 0xd8, 0xff, 0xd9]);
        let mut q_msg = wa::Message::default();
        q_msg.image_message = Some(q_img).into();

        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("q-img-1".to_string());
        ctx.quoted_message = Some(q_msg).into();

        let mut ext = wa::message::ExtendedTextMessage::default();
        ext.text = Some("nice photo".to_string());
        ext.context_info = Some(ctx).into();

        let mut reply = wa::Message::default();
        reply.extended_text_message = Some(ext).into();
        let reply_raw = reply.try_encode_to_vec().unwrap();

        let uri = extract_quoted_preview_uri("q-img-1", "image", Some(&reply_raw), None);
        assert!(uri.as_deref().is_some_and(|u| u.ends_with("deadbeef.jpg")));

        let mut vo_img = wa::message::ImageMessage::default();
        vo_img.file_sha256 = Some(vec![0xca, 0xfe, 0xba, 0xbe]);
        vo_img.view_once = Some(true);
        vo_img.jpeg_thumbnail = Some(vec![0xff, 0xd8, 0xff, 0xd9]);
        let mut vo_q_msg = wa::Message::default();
        vo_q_msg.image_message = Some(vo_img).into();

        let mut vo_ctx = wa::ContextInfo::default();
        vo_ctx.stanza_id = Some("q-vo-1".to_string());
        vo_ctx.quoted_message = Some(vo_q_msg).into();

        let mut vo_ext = wa::message::ExtendedTextMessage::default();
        vo_ext.text = Some("secret".to_string());
        vo_ext.context_info = Some(vo_ctx).into();

        let mut vo_reply = wa::Message::default();
        vo_reply.extended_text_message = Some(vo_ext).into();
        let vo_raw = vo_reply.try_encode_to_vec().unwrap();

        assert_eq!(
            extract_quoted_preview_uri("q-vo-1", "image", Some(&vo_raw), None),
            None
        );
    }

    #[test]
    fn inspect_media_proto_extracts_audio_ptt_and_waveform() {
        let mut aud = wa::message::AudioMessage::default();
        aud.file_sha256 = Some(vec![0x12, 0x34, 0x56]);
        aud.mimetype = Some("audio/ogg; codecs=opus".to_string());
        aud.seconds = Some(19);
        aud.file_length = Some(18_432);
        aud.ptt = Some(true);
        aud.waveform = Some(vec![10, 45, 90, 60, 20]);
        let mut msg = wa::Message::default();
        msg.audio_message = Some(aud).into();
        let raw = msg.try_encode_to_vec().unwrap();

        let meta = inspect_media_proto("a1", "audio", &raw).unwrap();
        assert_eq!(meta.kind, MediaKind::Audio);
        assert_eq!(meta.cache_key, "123456");
        assert_eq!(meta.ext, "ogg");
        assert_eq!(meta.duration_secs, Some(19));
        assert_eq!(meta.file_length, Some(18_432));
        assert!(meta.is_ptt);
        assert!(!meta.is_view_once);
        assert_eq!(meta.waveform.as_deref(), Some(&[10, 45, 90, 60, 20][..]));
    }
}
