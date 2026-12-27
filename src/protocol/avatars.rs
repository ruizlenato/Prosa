use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use whatsapp_rust::http::{HttpClient, HttpRequest};
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::{
    Client, ProfilePictureLookup, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType,
};

const AVATAR_FRESH: Duration = Duration::from_secs(24 * 60 * 60);
const AVATAR_MAX_ATTEMPTS: u32 = 3;
const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_CONCURRENT_AVATARS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarOutcome {
    Saved,
    Missing,
    Unchanged,
    Failed,
}

#[derive(Default)]
pub struct AvatarQueue {
    order: VecDeque<String>,
    pending: HashSet<String>,
    in_flight: HashSet<String>,
    attempts: HashMap<String, u32>,
}

impl AvatarQueue {
    pub fn enqueue(&mut self, jid: &str) {
        if jid.is_empty() || self.in_flight.contains(jid) {
            return;
        }
        if self
            .attempts
            .get(jid)
            .is_some_and(|count| *count >= AVATAR_MAX_ATTEMPTS)
        {
            return;
        }
        if self.pending.insert(jid.to_string()) {
            self.order.push_back(jid.to_string());
        }
    }

    pub fn enqueue_stale(&mut self, jids: impl IntoIterator<Item = String>) {
        for jid in jids {
            if !avatar_is_fresh(&jid) {
                self.enqueue(&jid);
            }
        }
    }

    pub fn invalidate(&mut self, jid: &str) {
        self.attempts.remove(jid);
        self.enqueue(jid);
    }

    pub fn pop_next(&mut self, max_in_flight: usize) -> Option<String> {
        if self.in_flight.len() >= max_in_flight {
            return None;
        }
        while let Some(jid) = self.order.pop_front() {
            if self.pending.remove(&jid) {
                self.in_flight.insert(jid.clone());
                return Some(jid);
            }
        }
        None
    }

    pub fn finish(&mut self, jid: &str, outcome: AvatarOutcome) {
        self.in_flight.remove(jid);
        match outcome {
            AvatarOutcome::Saved | AvatarOutcome::Unchanged => {
                self.attempts.remove(jid);
            }
            AvatarOutcome::Missing => {
                self.attempts.insert(jid.to_string(), AVATAR_MAX_ATTEMPTS);
            }
            AvatarOutcome::Failed => {
                let count = self.attempts.entry(jid.to_string()).or_insert(0);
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

static AVATAR_DIR: OnceLock<PathBuf> = OnceLock::new();
static AVATAR_URI_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();
const MAX_AVATAR_URI_CACHE: usize = 4096;

fn uri_cache() -> &'static RwLock<HashMap<String, Option<String>>> {
    AVATAR_URI_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn format_file_uri(path: &Path) -> String {
    let forward = path.to_string_lossy().replace('\\', "/");
    format!("file:///{forward}")
}

fn set_cached_avatar_uri(jid: &str, uri: Option<String>) {
    let stem = safe_avatar_stem(jid);
    if let Ok(mut cache) = uri_cache().write() {
        if cache.len() >= MAX_AVATAR_URI_CACHE {
            cache.clear();
        }
        cache.insert(stem, uri);
    }
}

pub fn avatar_dir() -> PathBuf {
    AVATAR_DIR
        .get_or_init(|| {
            let dir = super::worker::base_dir()
                .join("media")
                .join("profile_photos");
            let _ = std::fs::create_dir_all(&dir);
            super::worker::hide_directory(&dir);
            dir
        })
        .clone()
}

fn safe_avatar_stem(jid: &str) -> String {
    jid.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn avatar_file_path(jid: &str) -> PathBuf {
    avatar_dir().join(format!("{}.jpg", safe_avatar_stem(jid)))
}

pub fn avatar_uri(jid: &str) -> Option<String> {
    let stem = safe_avatar_stem(jid);
    if let Ok(cache) = uri_cache().read()
        && let Some(cached) = cache.get(&stem)
    {
        return cached.clone();
    }
    let path = avatar_dir().join(format!("{stem}.jpg"));
    let computed = std::fs::metadata(&path)
        .ok()
        .filter(|metadata| metadata.len() > 0)
        .map(|_| format_file_uri(&path));
    if let Ok(mut cache) = uri_cache().write() {
        if cache.len() >= MAX_AVATAR_URI_CACHE {
            cache.clear();
        }
        cache.insert(stem, computed.clone());
    }
    computed
}

pub fn avatar_is_fresh(jid: &str) -> bool {
    let Ok(metadata) = std::fs::metadata(avatar_file_path(jid)) else {
        return false;
    };
    if metadata.len() == 0 {
        return false;
    }
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < AVATAR_FRESH)
}

pub fn remove_cached_avatar(jid: &str) {
    let _ = std::fs::remove_file(avatar_file_path(jid));
    set_cached_avatar_uri(jid, None);
}

pub fn clear_avatar_cache() {
    let dir = avatar_dir();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    super::worker::hide_directory(&dir);
    if let Ok(mut cache) = uri_cache().write() {
        cache.clear();
    }
}

pub async fn fetch_avatar_to_cache(
    client: &Client,
    http_client: &Arc<dyn HttpClient>,
    jid_str: &str,
) -> AvatarOutcome {
    let Ok(jid) = jid_str.parse::<whatsapp_rust::Jid>() else {
        return AvatarOutcome::Missing;
    };
    let bare_jid = jid.to_non_ad();
    if bare_jid.user.is_empty() {
        return AvatarOutcome::Missing;
    }

    let target = if bare_jid.is_group() {
        ProfilePictureTarget::Group(&bare_jid)
    } else {
        ProfilePictureTarget::Contact(&bare_jid)
    };

    let lookup = match client
        .pictures()
        .lookup(ProfilePictureRequest::new(target, ProfilePictureType::Preview))
        .await
    {
        Ok(ProfilePictureLookup::NotFound) => client
            .pictures()
            .lookup(ProfilePictureRequest::new(target, ProfilePictureType::Full))
            .await,
        other => other,
    };

    let canonical = bare_jid.to_string();
    match lookup {
        Ok(ProfilePictureLookup::Found(pic)) => {
            match http_client.execute(HttpRequest::get(&pic.url)).await {
                Ok(resp)
                    if resp.status_code == 200
                        && !resp.body.is_empty()
                        && resp.body.len() <= MAX_AVATAR_BYTES =>
                {
                    let body = resp.body;
                    let canonical_for_write = canonical.clone();
                    let written_uri = tokio::task::spawn_blocking(move || {
                        let path = avatar_file_path(&canonical_for_write);
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        std::fs::write(&path, &body)
                            .ok()
                            .map(|()| format_file_uri(&path))
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(uri) = written_uri {
                        set_cached_avatar_uri(&canonical, Some(uri));
                        AvatarOutcome::Saved
                    } else {
                        AvatarOutcome::Failed
                    }
                }
                _ => AvatarOutcome::Failed,
            }
        }
        Ok(ProfilePictureLookup::Unchanged) => AvatarOutcome::Unchanged,
        Ok(ProfilePictureLookup::NotFound | ProfilePictureLookup::NotAuthorized) => {
            let canonical_for_remove = canonical.clone();
            let _ = tokio::task::spawn_blocking(move || {
                remove_cached_avatar(&canonical_for_remove);
            })
            .await;
            AvatarOutcome::Missing
        }
        Ok(_) => AvatarOutcome::Failed,
        Err(_) => AvatarOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_avatar_stem_strips_path_separators_and_dots() {
        assert_eq!(
            safe_avatar_stem("551199998888@s.whatsapp.net"),
            "551199998888_s_whatsapp_net"
        );
        assert_eq!(safe_avatar_stem("123:4@lid"), "123_4_lid");
        assert_eq!(safe_avatar_stem("../../etc/passwd"), "______etc_passwd");
        assert_eq!(safe_avatar_stem(r"..\secret"), "___secret");
    }

    #[test]
    fn queue_deduplicates_limits_concurrency_and_tracks_attempts() {
        let mut q = AvatarQueue::default();
        let a = "551100000001@s.whatsapp.net";
        let b = "551100000002@s.whatsapp.net";
        let c = "551100000003@s.whatsapp.net";

        q.enqueue(a);
        q.enqueue(a);
        q.enqueue(b);
        q.enqueue(c);
        q.enqueue("");

        assert_eq!(q.pop_next(2).as_deref(), Some(a));
        assert_eq!(q.pop_next(2).as_deref(), Some(b));
        assert_eq!(q.pop_next(2), None);

        q.enqueue(a);
        q.finish(a, AvatarOutcome::Failed);
        assert_eq!(q.pop_next(2).as_deref(), Some(c));

        q.finish(b, AvatarOutcome::Missing);
        q.enqueue(b);
        assert_eq!(q.pop_next(3), None);

        q.invalidate(b);
        assert_eq!(q.pop_next(3).as_deref(), Some(b));

        q.finish(a, AvatarOutcome::Failed);
        q.enqueue(a);
        assert_eq!(q.pop_next(3).as_deref(), Some(a));
        q.finish(a, AvatarOutcome::Failed);
        q.enqueue(a);
        assert_eq!(q.pop_next(3), None);
    }

    #[test]
    fn avatar_uri_caches_lookups_and_updates_on_removal() {
        let jid = "cache_test_551199990000@s.whatsapp.net";
        let path = avatar_file_path(jid);
        remove_cached_avatar(jid);
        assert_eq!(avatar_uri(jid), None);

        std::fs::write(&path, b"fake-jpeg").unwrap();
        assert_eq!(avatar_uri(jid), None);

        set_cached_avatar_uri(jid, Some(format_file_uri(&path)));
        assert!(avatar_uri(jid).is_some_and(|u| u.starts_with("file:///")));

        remove_cached_avatar(jid);
        assert_eq!(avatar_uri(jid), None);
    }
}
