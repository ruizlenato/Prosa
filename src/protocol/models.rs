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
    pub thumb_uri: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<u32>,
    pub file_length: Option<u64>,
    pub is_gif: bool,
    pub is_view_once: bool,
    pub downloading: bool,
    pub waveform: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MessageItem {
    pub id: String,
    pub is_from_me: bool,
    pub is_delivered: bool,
    pub is_read: bool,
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
