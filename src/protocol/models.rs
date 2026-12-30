#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Text,
    Image,
    Audio,
    Video,
    Document,
    Sticker,
    Location,
    Poll,
    Unknown,
}

impl MessageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Document => "document",
            Self::Sticker => "sticker",
            Self::Location => "location",
            Self::Poll => "poll",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_media_type(raw: &str) -> Self {
        let kind = raw.to_ascii_lowercase();
        if kind == "text" || kind.is_empty() {
            Self::Text
        } else if kind.contains("image") {
            Self::Image
        } else if kind.contains("audio") || kind.contains("ptt") || kind == "voice" {
            Self::Audio
        } else if kind.contains("video") || kind == "ptv" {
            Self::Video
        } else if kind.contains("document") || kind.contains("file") {
            Self::Document
        } else if kind.contains("sticker") {
            Self::Sticker
        } else if kind.contains("location") {
            Self::Location
        } else if kind.contains("poll") {
            Self::Poll
        } else {
            Self::Unknown
        }
    }
}

#[derive(Clone, Debug)]
pub struct NewMessage {
    pub id: String,
    pub chat_jid: String,
    pub sender_jid: String,
    pub is_from_me: bool,
    pub is_delivered: bool,
    pub is_read: bool,
    pub is_played: bool,
    pub text_content: Option<String>,
    pub message_type: String,
    pub media_type: String,
    pub timestamp: i64,
    pub push_name: String,
    pub edited_at: Option<i64>,
    pub raw_proto: Option<Vec<u8>>,
    pub quoted_message_id: Option<String>,
    pub quoted_sender_jid: Option<String>,
    pub quoted_text: Option<String>,
    pub quoted_media_type: Option<String>,
    pub mentioned_jids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct NewChat {
    pub jid: String,
    pub name: String,
    pub muted: bool,
    pub pinned: bool,
    pub last_message_time: i64,
    pub archived: bool,
}

#[derive(Clone, Debug)]
pub struct NewContact {
    pub jid: String,
    pub full_name: Option<String>,
    pub first_name: Option<String>,
    pub push_name: Option<String>,
    pub phone_number: Option<String>,
    pub saved: bool,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactItem {
    pub jid: String,
    pub full_name: Option<String>,
    pub first_name: Option<String>,
    pub push_name: Option<String>,
    pub phone_number: Option<String>,
    pub saved: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatListItem {
    pub jid: String,
    pub display_name: String,
    pub contact_saved: bool,
    pub muted: bool,
    pub pinned: bool,
    pub admins_only: bool,
    pub last_message_timestamp: i64,
    pub last_message: Option<String>,
    pub last_media_type: String,
    pub last_sender_name: String,
    pub last_sender_jid: String,
    pub last_sender_saved: bool,
    pub last_is_from_me: bool,
    pub last_is_delivered: bool,
    pub last_is_read: bool,
    pub unread_count: i64,
    pub avatar_uri: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotedMessage {
    pub message_id: String,
    pub sender_jid: String,
    pub sender_name: String,
    pub sender_saved: bool,
    pub is_from_me: bool,
    pub text_content: Option<String>,
    pub media_type: String,
    pub thumb_uri: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaAttachment {
    pub is_video: bool,
    pub is_audio: bool,
    pub is_ptt: bool,
    pub uri: Option<String>,
    pub preview_uri: Option<String>,
    pub thumb_uri: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<u32>,
    pub file_length: Option<u64>,
    pub is_gif: bool,
    pub is_view_once: bool,
    pub is_hd: bool,
    pub downloading: bool,
    pub waveform: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MessageItem {
    pub id: String,
    pub is_from_me: bool,
    pub is_delivered: bool,
    pub is_read: bool,
    pub is_played: bool,
    pub sender_jid: String,
    pub sender_avatar_uri: Option<String>,
    pub text_content: Option<String>,
    pub timestamp: i64,
    pub push_name: String,
    pub media_type: String,
    pub sender_name: String,
    pub sender_saved: bool,
    pub edited_at: Option<i64>,
    pub is_deleted: bool,
    pub reactions: Vec<(String, usize)>,
    pub quoted: Option<QuotedMessage>,
    pub sticker_uri: Option<String>,
    pub sticker_audio_uri: Option<String>,
    pub sticker_has_audio: bool,
    pub media: Option<MediaAttachment>,
}

pub const REVOKE_WINDOW_MS: i64 = 2 * 24 * 60 * 60 * 1000;
pub const EDIT_WINDOW_MS: i64 = 15 * 60 * 1000;
pub const STATUS_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditingMessage {
    pub message_id: String,
    pub original_text: String,
}

#[derive(Clone, Debug)]
pub struct NewStatus {
    pub id: String,
    pub sender_jid: String,
    pub is_from_me: bool,
    pub text_content: Option<String>,
    pub media_type: String,
    pub bg_argb: Option<u32>,
    pub timestamp: i64,
    pub push_name: String,
    pub raw_proto: Option<Vec<u8>>,
    pub is_viewed: bool,
    pub is_reshared: bool,
    pub receipt_sender_jid: Option<String>,
    pub mentioned_jids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusViewer {
    pub jid: String,
    pub display_name: String,
    pub saved: bool,
    pub avatar_uri: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusItem {
    pub id: String,
    pub sender_jid: String,
    pub is_from_me: bool,
    pub text_content: Option<String>,
    pub media_type: String,
    pub bg_argb: Option<u32>,
    pub timestamp: i64,
    pub push_name: String,
    pub is_viewed: bool,
    pub is_liked: bool,
    pub is_reshared: bool,
    pub view_count: usize,
    pub viewers: Vec<StatusViewer>,
    pub media: Option<MediaAttachment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusGroup {
    pub sender_jid: String,
    pub is_from_me: bool,
    pub display_name: String,
    pub contact_saved: bool,
    pub avatar_uri: Option<String>,
    pub latest_timestamp: i64,
    pub unviewed_count: usize,
    pub items: Vec<StatusItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageDeleteTarget {
    pub message_id: String,
    pub sender_jid: String,
    pub is_from_me: bool,
    pub timestamp: i64,
}

impl MessageItem {
    pub fn can_revoke_for_everyone(&self, now_ms: i64) -> bool {
        self.is_from_me
            && !self.is_deleted
            && now_ms.saturating_sub(self.timestamp) <= REVOKE_WINDOW_MS
    }

    pub fn can_edit(&self, now_ms: i64) -> bool {
        self.is_from_me
            && !self.is_deleted
            && self.media_type == "text"
            && self
                .text_content
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
            && now_ms.saturating_sub(self.timestamp) < EDIT_WINDOW_MS
    }
}

pub fn selection_can_revoke_for_everyone<T: std::borrow::Borrow<MessageItem>>(
    messages: &[T],
    ids: &[String],
    now_ms: i64,
) -> bool {
    !ids.is_empty()
        && ids.iter().all(|id| {
            messages
                .iter()
                .map(std::borrow::Borrow::borrow)
                .find(|message| &message.id == id)
                .is_some_and(|message| message.can_revoke_for_everyone(now_ms))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypingKind {
    Typing,
    RecordingAudio,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypingParticipant {
    pub sender_jid: String,
    pub display_name: String,
    pub saved: bool,
    pub avatar_uri: Option<String>,
    pub kind: TypingKind,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, is_from_me: bool, is_deleted: bool, timestamp: i64) -> MessageItem {
        MessageItem {
            id: id.to_string(),
            is_from_me,
            is_delivered: false,
            is_read: false,
            is_played: false,
            sender_jid: "5511999887766@s.whatsapp.net".to_string(),
            sender_avatar_uri: None,
            text_content: Some("hi".to_string()),
            timestamp,
            push_name: String::new(),
            media_type: "text".to_string(),
            sender_name: String::new(),
            sender_saved: false,
            edited_at: None,
            is_deleted,
            reactions: Vec::new(),
            quoted: None,
            sticker_uri: None,
            sticker_audio_uri: None,
            sticker_has_audio: false,
            media: None,
        }
    }

    #[test]
    fn revoke_window_allows_only_own_recent_messages() {
        let now = 10 * REVOKE_WINDOW_MS;
        assert!(message("a", true, false, now).can_revoke_for_everyone(now));
        assert!(message("a", true, false, now - REVOKE_WINDOW_MS).can_revoke_for_everyone(now));
        assert!(!message("a", true, false, now - REVOKE_WINDOW_MS - 1).can_revoke_for_everyone(now));
        assert!(!message("a", false, false, now).can_revoke_for_everyone(now));
        assert!(!message("a", true, true, now).can_revoke_for_everyone(now));
    }

    #[test]
    fn selection_requires_every_message_to_be_revocable() {
        let now = 10 * REVOKE_WINDOW_MS;
        let messages = vec![
            message("own", true, false, now),
            message("old", true, false, now - REVOKE_WINDOW_MS - 1),
            message("peer", false, false, now),
            message("revoked", true, true, now),
        ];
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();

        assert!(selection_can_revoke_for_everyone(&messages, &ids(&["own"]), now));
        assert!(selection_can_revoke_for_everyone(&messages, &ids(&["own", "own"]), now));
        assert!(!selection_can_revoke_for_everyone(&messages, &[], now));
        assert!(!selection_can_revoke_for_everyone(&messages, &ids(&["own", "old"]), now));
        assert!(!selection_can_revoke_for_everyone(&messages, &ids(&["own", "peer"]), now));
        assert!(!selection_can_revoke_for_everyone(&messages, &ids(&["own", "revoked"]), now));
        assert!(!selection_can_revoke_for_everyone(&messages, &ids(&["missing"]), now));
    }

    #[test]
    fn edit_window_allows_only_own_recent_non_empty_text_messages() {
        let now = 10 * EDIT_WINDOW_MS;
        assert!(message("a", true, false, now).can_edit(now));
        assert!(message("a", true, false, now - EDIT_WINDOW_MS + 1).can_edit(now));
        assert!(!message("a", true, false, now - EDIT_WINDOW_MS).can_edit(now));
        assert!(!message("a", false, false, now).can_edit(now));
        assert!(!message("a", true, true, now).can_edit(now));

        let mut media_msg = message("img", true, false, now);
        media_msg.media_type = "image".to_string();
        assert!(!media_msg.can_edit(now));

        let mut empty_msg = message("empty", true, false, now);
        empty_msg.text_content = Some("   ".to_string());
        assert!(!empty_msg.can_edit(now));
    }
}
