use std::path::PathBuf;
use std::sync::OnceLock;

const DEFAULT_AVATAR_PNG: &[u8] = include_bytes!("assets/default_avatar.png");
const READ_TICK_PNG: &[u8] = include_bytes!("assets/read_tick.png");
const DELIVERED_TICK_PNG: &[u8] = include_bytes!("assets/delivered_tick.png");
const SENT_TICK_PNG: &[u8] = include_bytes!("assets/sent_tick.png");

static AVATAR_URI: OnceLock<String> = OnceLock::new();
static READ_TICK_URI: OnceLock<String> = OnceLock::new();
static DELIVERED_TICK_URI: OnceLock<String> = OnceLock::new();
static SENT_TICK_URI: OnceLock<String> = OnceLock::new();

pub fn default_avatar_uri() -> &'static str {
    AVATAR_URI.get_or_init(|| cached_asset_uri("default_avatar.png", DEFAULT_AVATAR_PNG))
}

pub fn read_tick_uri() -> &'static str {
    READ_TICK_URI.get_or_init(|| cached_asset_uri("read_tick.png", READ_TICK_PNG))
}

pub fn delivered_tick_uri() -> &'static str {
    DELIVERED_TICK_URI.get_or_init(|| cached_asset_uri("delivered_tick.png", DELIVERED_TICK_PNG))
}

pub fn sent_tick_uri() -> &'static str {
    SENT_TICK_URI.get_or_init(|| cached_asset_uri("sent_tick.png", SENT_TICK_PNG))
}

pub fn path_to_file_uri(path: &std::path::Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_str().expect("path must be valid UTF-8");
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    let forward = s.replace('\\', "/");
    format!("file:///{forward}")
}

fn cached_asset_uri(name: &str, bytes: &[u8]) -> String {
    let path = temp_path(name);
    if !path.exists() {
        std::fs::write(&path, bytes).expect("failed to write cached asset");
    }
    path_to_file_uri(&path)
}

fn temp_path(name: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    dir.push("Prosa");
    std::fs::create_dir_all(&dir).expect("failed to create Prosa temp dir");
    dir.push(name);
    dir
}
