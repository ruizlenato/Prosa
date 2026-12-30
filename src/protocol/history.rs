use whatsapp_rust::wacore::history_sync::HistorySyncStream;
use whatsapp_rust::wacore::proto_helpers::MessageExt;
use whatsapp_rust::wacore::types::events::LazyHistorySync;
use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
use whatsapp_rust::waproto::whatsapp::{self as wa, HistorySync, Message, UserReceipt, web_message_info};

use super::media::{VideoCodecSupport, is_hd_paired_media_type, video_codec_support};
use super::models::MessageKind;

#[derive(Debug)]
pub struct ParsedHistoryChunk {
    pub sync_type: i32,
    pub lid_pairs: Vec<(String, String)>,
    pub pushnames: Vec<(String, String)>,
    pub conversations: Vec<ParsedHistoryConversation>,
    pub status_updates: Vec<ParsedStatusMessage>,
    pub status_revokes: Vec<String>,
    pub skipped_conversations: usize,
}

#[derive(Debug)]
pub struct ParsedStatusMessage {
    pub id: String,
    pub is_from_me: bool,
    pub raw_sender: String,
    pub text_content: Option<String>,
    pub kind: MessageKind,
    pub bg_argb: Option<u32>,
    pub raw_proto: Option<Vec<u8>>,
    pub timestamp_ms: i64,
    pub push_name: String,
    pub verified_biz_name: Option<String>,
    pub is_viewed: bool,
    pub is_reshared: bool,
    pub viewers: Vec<String>,
    pub mentioned_jids: Vec<String>,
}

#[derive(Debug)]
pub struct ParsedHistoryConversation {
    pub raw_jid: String,
    pub name: String,
    pub pinned: bool,
    pub archived: bool,
    pub muted: bool,
    pub last_msg_time_ms: i64,
    pub unread_count: Option<u32>,
    pub read_through_hint_ms: i64,
    pub messages: Vec<ParsedHistoryMessage>,
    pub mutations: Vec<(String, MessageMutation)>,
    pub hd_upgrades: Vec<PairedMediaUpgrade>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedMediaUpgrade {
    pub parent_id: String,
    pub kind: MessageKind,
    pub raw_proto: Vec<u8>,
    pub caption: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuote {
    pub message_id: String,
    pub raw_sender: String,
    pub text_content: Option<String>,
    pub kind: MessageKind,
}

#[derive(Debug)]
pub struct ParsedHistoryMessage {
    pub id: String,
    pub is_from_me: bool,
    pub raw_sender: String,
    pub text_content: Option<String>,
    pub kind: MessageKind,
    pub raw_proto: Option<Vec<u8>>,
    pub timestamp_ms: i64,
    pub push_name: String,
    pub verified_biz_name: Option<String>,
    pub edited_at: Option<i64>,
    pub is_delivered: bool,
    pub is_read: bool,
    pub is_played: bool,
    pub user_receipts: Vec<(String, bool, bool)>,
    pub reactions: Vec<(String, String, i64)>,
    pub quoted: Option<ParsedQuote>,
    pub mentioned_jids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageMutation {
    Edit {
        target_id: String,
        new_text: String,
        edited_at: i64,
    },
    Revoke {
        target_id: String,
    },
    Reaction {
        target_id: String,
        emoji: String,
        timestamp_ms: i64,
    },
}

pub fn outgoing_delivery_state(
    from_me: bool,
    group: bool,
    status: Option<web_message_info::Status>,
    receipts: &[UserReceipt],
) -> (bool, bool) {
    use web_message_info::Status;
    if !from_me {
        return (false, false);
    }
    let read = matches!(status, Some(Status::Read | Status::Played))
        || (!group && receipts.iter().any(|r| r.read_timestamp.is_some_and(|at| at > 0)));
    let delivered = read
        || matches!(status, Some(Status::DeliveryAck))
        || (!group
            && receipts
                .iter()
                .any(|r| r.receipt_timestamp.is_some_and(|at| at > 0)));
    (delivered, read)
}

// Peel only container wrappers that carry the same message payload.
// Do NOT use `MessageExt::get_base_message()` here because it also peels
// `associated_child_message`, `group_status_mention_message`, etc., which
// would turn HD dual-uploads and motion-photo clips into duplicate bubbles.
pub(crate) fn unwrap_container(msg: &Message) -> &Message {
    let mut current = msg;
    macro_rules! peel {
        ($field:ident) => {
            if let Some(inner) = current
                .$field
                .as_option()
                .and_then(|wrapper| wrapper.message.as_option())
            {
                current = inner;
            }
        };
    }
    for _ in 0..8 {
        let before = current;
        peel!(device_sent_message);
        peel!(ephemeral_message);
        peel!(view_once_message);
        peel!(view_once_message_v2);
        peel!(view_once_message_v2_extension);
        peel!(document_with_caption_message);
        peel!(edited_message);
        if std::ptr::eq(current, before) {
            break;
        }
    }
    current
}

fn message_association_type(msg: &Message) -> Option<wa::message_association::AssociationType> {
    msg.message_context_info
        .as_option()
        .and_then(|ctx| ctx.message_association.as_option())
        .and_then(|assoc| assoc.association_type)
}

fn child_paired_media_type(child: &Message) -> Option<wa::context_info::PairedMediaType> {
    child
        .image_message
        .as_option()
        .and_then(|img| img.context_info.as_option())
        .or_else(|| {
            child
                .video_message
                .as_option()
                .or_else(|| child.ptv_message.as_option())
                .and_then(|vid| vid.context_info.as_option())
        })
        .and_then(|ctx| ctx.paired_media_type)
}

fn is_motion_photo_child(base: &Message, child: &Message) -> bool {
    use wa::context_info::PairedMediaType;
    use wa::message_association::AssociationType;

    message_association_type(base) == Some(AssociationType::MOTION_PHOTO)
        || message_association_type(child) == Some(AssociationType::MOTION_PHOTO)
        || child_paired_media_type(child) == Some(PairedMediaType::MOTION_PHOTO_CHILD)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairedUpgradeKind {
    Image(wa::context_info::PairedMediaType),
    StandardVideo(wa::context_info::PairedMediaType),
    HevcVideo,
    Av1Video,
}

fn classify_paired_upgrade(base: &Message, child: &Message) -> Option<PairedUpgradeKind> {
    use wa::context_info::PairedMediaType;
    use wa::message_association::AssociationType;

    let assoc = message_association_type(base).or_else(|| message_association_type(child));
    let paired = child_paired_media_type(child);

    match assoc {
        Some(AssociationType::HD_IMAGE_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::Image(PairedMediaType::HD_IMAGE_CHILD));
        }
        Some(AssociationType::ORIGINAL_IMAGE_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::Image(
                PairedMediaType::ORIGINAL_IMAGE_CHILD,
            ));
        }
        Some(AssociationType::HD_VIDEO_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::StandardVideo(
                PairedMediaType::HD_VIDEO_CHILD,
            ));
        }
        Some(AssociationType::STREAMED_HD_VIDEO_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::StandardVideo(
                PairedMediaType::STREAMED_VIDEO_CHILD,
            ));
        }
        Some(AssociationType::ORIGINAL_VIDEO_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::StandardVideo(
                PairedMediaType::ORIGINAL_VIDEO_CHILD,
            ));
        }
        Some(AssociationType::HEVC_VIDEO_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::HevcVideo);
        }
        Some(AssociationType::AV1_VIDEO_DUAL_UPLOAD) => {
            return Some(PairedUpgradeKind::Av1Video);
        }
        _ => {}
    }

    match paired {
        Some(PairedMediaType::HD_IMAGE_CHILD) => {
            Some(PairedUpgradeKind::Image(PairedMediaType::HD_IMAGE_CHILD))
        }
        Some(PairedMediaType::ORIGINAL_IMAGE_CHILD) => Some(PairedUpgradeKind::Image(
            PairedMediaType::ORIGINAL_IMAGE_CHILD,
        )),
        Some(PairedMediaType::HD_VIDEO_CHILD) => Some(PairedUpgradeKind::StandardVideo(
            PairedMediaType::HD_VIDEO_CHILD,
        )),
        Some(PairedMediaType::STREAMED_VIDEO_CHILD) => Some(PairedUpgradeKind::StandardVideo(
            PairedMediaType::STREAMED_VIDEO_CHILD,
        )),
        Some(PairedMediaType::ORIGINAL_VIDEO_CHILD) => Some(PairedUpgradeKind::StandardVideo(
            PairedMediaType::ORIGINAL_VIDEO_CHILD,
        )),
        Some(PairedMediaType::HEVC_VIDEO_CHILD) => Some(PairedUpgradeKind::HevcVideo),
        Some(PairedMediaType::AV1_VIDEO_CHILD) => Some(PairedUpgradeKind::Av1Video),
        _ => None,
    }
}

fn is_media_album_child(base: &Message, child: &Message) -> bool {
    use wa::message_association::AssociationType;

    !is_motion_photo_child(base, child)
        && classify_paired_upgrade(base, child).is_none()
        && (message_association_type(base) == Some(AssociationType::MEDIA_ALBUM)
            || message_association_type(child) == Some(AssociationType::MEDIA_ALBUM))
}

fn extract_parent_message_id(base: &Message, child: &Message) -> Option<String> {
    [base, child].into_iter().find_map(|message| {
        message
            .message_context_info
            .as_option()?
            .message_association
            .as_option()?
            .parent_message_key
            .as_option()?
            .id
            .clone()
            .filter(|id| !id.is_empty())
    })
}

// Future enhancement: add a user setting (like WhatsApp mobile) to configure
// auto-downloads for Standard Quality (SD) only and show an on-bubble button
// to download the HD copy on demand instead of upgrading automatically.
// This setting belongs in the Settings flyout once microsoft/windows-rs#5688
// (FlyoutPresenter styling) is resolved.
pub fn extract_paired_media_upgrade(msg: Option<&Message>) -> Option<PairedMediaUpgrade> {
    extract_paired_media_upgrade_with_codecs(msg, video_codec_support())
}

pub fn extract_paired_media_upgrade_with_codecs(
    msg: Option<&Message>,
    codecs: VideoCodecSupport,
) -> Option<PairedMediaUpgrade> {
    use wa::context_info::PairedMediaType;

    let base = unwrap_container(msg?);
    let raw_child = base
        .associated_child_message
        .as_option()?
        .message
        .as_option()?;
    let child = unwrap_container(raw_child);

    if is_motion_photo_child(base, child) {
        return None;
    }

    let upgrade_kind = classify_paired_upgrade(base, child)?;
    let stamp_type = match upgrade_kind {
        PairedUpgradeKind::Image(paired_type) => paired_type,
        PairedUpgradeKind::StandardVideo(paired_type) => paired_type,
        PairedUpgradeKind::HevcVideo => {
            if !codecs.hevc {
                return None;
            }
            PairedMediaType::HEVC_VIDEO_CHILD
        }
        PairedUpgradeKind::Av1Video => {
            if !codecs.av1 {
                return None;
            }
            PairedMediaType::AV1_VIDEO_CHILD
        }
    };

    let parent_id = extract_parent_message_id(base, child)
        .or_else(|| extract_parent_message_id(base, raw_child))?;

    let caption = child
        .get_caption()
        .filter(|c| !c.is_empty())
        .map(crate::safety::sanitize_message_text);

    match upgrade_kind {
        PairedUpgradeKind::Image(_) => {
            let mut img = child.image_message.as_option()?.clone();
            let already_hd = is_hd_paired_media_type(
                img.context_info
                    .as_option()
                    .and_then(|ctx| ctx.paired_media_type),
            );
            if !already_hd {
                img.context_info.get_or_insert_default().paired_media_type = Some(stamp_type);
            }
            let mut proto = wa::Message::default();
            proto.image_message = Some(img).into();
            let raw_proto = proto.try_encode_to_vec().ok()?;
            Some(PairedMediaUpgrade {
                parent_id,
                kind: MessageKind::Image,
                raw_proto,
                caption,
            })
        }
        PairedUpgradeKind::StandardVideo(_)
        | PairedUpgradeKind::HevcVideo
        | PairedUpgradeKind::Av1Video => {
            let mut vid = child
                .video_message
                .as_option()
                .or_else(|| child.ptv_message.as_option())?
                .clone();
            let already_hd = is_hd_paired_media_type(
                vid.context_info
                    .as_option()
                    .and_then(|ctx| ctx.paired_media_type),
            );
            if !already_hd {
                vid.context_info.get_or_insert_default().paired_media_type = Some(stamp_type);
            }
            let mut proto = wa::Message::default();
            proto.video_message = Some(vid).into();
            let raw_proto = proto.try_encode_to_vec().ok()?;
            Some(PairedMediaUpgrade {
                parent_id,
                kind: MessageKind::Video,
                raw_proto,
                caption,
            })
        }
    }
}

fn extract_plain_text(msg: &Message) -> Option<String> {
    let msg = unwrap_container(msg);
    msg.conversation
        .as_deref()
        .filter(|t| !t.is_empty())
        .or_else(|| {
            msg.extended_text_message
                .as_option()
                .and_then(|etm| etm.text.as_deref())
                .filter(|t| !t.is_empty())
        })
        .map(str::to_string)
}

fn extract_edited_text(msg: &Message) -> Option<String> {
    let msg = unwrap_container(msg);
    extract_plain_text(msg)
        .or_else(|| {
            msg.image_message
                .as_option()
                .and_then(|img| img.caption.as_deref())
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            msg.video_message
                .as_option()
                .or_else(|| msg.ptv_message.as_option())
                .and_then(|vid| vid.caption.as_deref())
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            msg.document_message
                .as_option()
                .and_then(|doc| doc.caption.as_deref())
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        })
}

pub fn extract_inline_edited_message<'a>(
    msg: Option<&'a Message>,
    message_id: &str,
    fallback_ts_ms: i64,
) -> Option<(&'a Message, i64)> {
    use wa::message::protocol_message::Type;

    let base = unwrap_container(msg?);
    let proto = base.protocol_message.as_option()?;
    if proto.r#type != Some(Type::MESSAGE_EDIT) {
        return None;
    }
    if proto.key.id.as_deref() != Some(message_id) {
        return None;
    }
    let inner = proto.edited_message.as_option()?;
    let edited_at = proto.timestamp_ms.unwrap_or(fallback_ts_ms);
    Some((inner, edited_at))
}

pub fn extract_history_edited_snapshot<'a>(
    msg: Option<&'a Message>,
    fallback_id: &'a str,
    fallback_ts_ms: i64,
) -> Option<(&'a str, &'a Message, i64)> {
    use wa::message::protocol_message::Type;

    let base = unwrap_container(msg?);
    let proto = base.protocol_message.as_option()?;
    if proto.r#type != Some(Type::MESSAGE_EDIT) {
        return None;
    }
    let target_id = proto
        .key
        .id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(fallback_id);
    let inner = proto.edited_message.as_option()?;
    let edited_at = proto.timestamp_ms.unwrap_or(fallback_ts_ms);
    Some((target_id, inner, edited_at))
}

pub fn extract_message_content(
    msg: Option<&Message>,
) -> Option<(Option<String>, MessageKind, Option<Vec<u8>>)> {
    let base = unwrap_container(msg?);

    if base.album_message.is_set() || base.group_status_mention_message.is_set() {
        return None;
    }

    let msg = if let Some(child_wrapper) = base.associated_child_message.as_option() {
        let child = unwrap_container(child_wrapper.message.as_option()?);
        if is_media_album_child(base, child) {
            child
        } else {
            return None;
        }
    } else {
        base
    };

    if let Some(text) = extract_plain_text(msg) {
        return Some((Some(text), MessageKind::Text, None));
    }

    let kind = if msg.image_message.is_set() {
        MessageKind::Image
    } else if msg.video_message.is_set() || msg.ptv_message.is_set() {
        MessageKind::Video
    } else if msg.audio_message.is_set() {
        MessageKind::Audio
    } else if msg.document_message.is_set() {
        MessageKind::Document
    } else if msg.sticker_message.is_set() {
        MessageKind::Sticker
    } else if msg.location_message.is_set() || msg.live_location_message.is_set() {
        MessageKind::Location
    } else if msg.poll_creation_message.is_set()
        || msg.poll_creation_message_v2.is_set()
        || msg.poll_creation_message_v3.is_set()
    {
        MessageKind::Poll
    } else if msg.contact_message.is_set() || msg.contacts_array_message.is_set() {
        MessageKind::Unknown
    } else {
        return None;
    };

    let caption = msg
        .get_caption()
        .filter(|c| !c.is_empty())
        .map(crate::safety::sanitize_message_text);
    let raw_proto = msg.try_encode_to_vec().ok();
    Some((caption, kind, raw_proto))
}

pub fn extract_mentioned_jids(msg: Option<&Message>) -> Vec<String> {
    let Some(msg) = msg else {
        return Vec::new();
    };
    let base = unwrap_container(msg);
    let inner = if let Some(child_wrapper) = base.associated_child_message.as_option()
        && let Some(child) = child_wrapper.message.as_option().map(unwrap_container)
        && is_media_album_child(base, child)
    {
        child
    } else {
        base
    };
    let Some(ctx) = inner.context_info() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for jid in &ctx.mentioned_jid {
        let trimmed = jid.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn extract_quoted_message(msg: Option<&Message>) -> Option<ParsedQuote> {
    let ctx = msg?.context_info()?;
    let stanza_id = ctx.stanza_id.as_deref().filter(|s| !s.is_empty());
    let quoted_msg = ctx.quoted_message.as_option();
    if stanza_id.is_none() && quoted_msg.is_none() {
        return None;
    }
    let raw_sender = ctx.participant.as_deref().unwrap_or("").to_string();
    let (text_content, kind) = if let Some(qm) = quoted_msg {
        if let Some((text, kind, _)) = extract_message_content(Some(qm)) {
            if text.is_none()
                && let Some(caption) = qm.get_caption().filter(|c| !c.is_empty())
            {
                (Some(caption.to_string()), kind)
            } else {
                (text, kind)
            }
        } else {
            (None, MessageKind::Unknown)
        }
    } else {
        (None, MessageKind::Unknown)
    };
    Some(ParsedQuote {
        message_id: stanza_id.unwrap_or("").to_string(),
        raw_sender,
        text_content,
        kind,
    })
}

pub fn extract_message_mutation(
    msg: Option<&Message>,
    fallback_ts_ms: i64,
) -> Option<MessageMutation> {
    let msg = unwrap_container(msg?);
    let msg = msg
        .edited_message
        .as_option()
        .and_then(|e| e.message.as_option())
        .map(unwrap_container)
        .unwrap_or(msg);

    if let Some(proto) = msg.protocol_message.as_option() {
        use wa::message::protocol_message::Type;
        let target_id = proto
            .key
            .id
            .as_deref()
            .filter(|id| !id.is_empty())?
            .to_string();
        match proto.r#type {
            Some(Type::REVOKE) => return Some(MessageMutation::Revoke { target_id }),
            Some(Type::MESSAGE_EDIT) => {
                let new_text = proto.edited_message.as_option().and_then(extract_edited_text)?;
                let edited_at = proto.timestamp_ms.unwrap_or(fallback_ts_ms);
                return Some(MessageMutation::Edit {
                    target_id,
                    new_text,
                    edited_at,
                });
            }
            _ => {}
        }
    }

    if let Some(rxn) = msg.reaction_message.as_option() {
        let target_id = rxn
            .key
            .id
            .as_deref()
            .filter(|id| !id.is_empty())?
            .to_string();
        let emoji = rxn.text.clone().unwrap_or_default();
        let timestamp_ms = rxn.sender_timestamp_ms.unwrap_or(fallback_ts_ms);
        return Some(MessageMutation::Reaction {
            target_id,
            emoji,
            timestamp_ms,
        });
    }

    None
}

pub fn extract_status_bg_argb(msg: Option<&Message>) -> Option<u32> {
    let base = unwrap_container(msg?);
    base.extended_text_message
        .as_option()
        .and_then(|etm| etm.background_argb)
        .filter(|&argb| argb != 0)
}

pub fn extract_status_is_reshared(msg: Option<&Message>) -> bool {
    let Some(base) = msg.map(unwrap_container) else {
        return false;
    };
    let Some(ctx) = base.context_info() else {
        return false;
    };
    if ctx
        .status_attribution_type
        .is_some_and(|t| t != wa::context_info::StatusAttributionType::NONE)
    {
        return true;
    }
    if ctx.status_attributions.iter().any(|attr| {
        attr.r#type == Some(wa::status_attribution::Type::RESHARE)
            || matches!(
                attr.attribution_data,
                Some(wa::status_attribution::AttributionData::StatusReshare(_))
            )
    }) {
        return true;
    }
    ctx.is_forwarded == Some(true) || ctx.forwarding_score.is_some_and(|s| s > 0)
}

fn parse_status_wmi(
    wmi: &wa::WebMessageInfo,
    status_updates: &mut Vec<ParsedStatusMessage>,
    status_revokes: &mut Vec<String>,
) {
    let id = wmi.key.id.as_deref().unwrap_or("").to_string();
    if id.is_empty() {
        return;
    }
    let is_from_me = wmi.key.from_me.unwrap_or(false);
    let raw_sender = wmi
        .key
        .participant
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            wmi.key
                .remote_jid
                .as_deref()
                .filter(|s| !s.is_empty() && *s != "status@broadcast")
        })
        .unwrap_or("")
        .to_string();
    if raw_sender.is_empty() && !is_from_me {
        return;
    }
    let timestamp_ms = (wmi.message_timestamp.unwrap_or(0) as i64) * 1000;
    let push_name = wmi.push_name.as_deref().unwrap_or("").to_string();
    let verified_biz_name = wmi
        .verified_biz_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let Some((text_content, kind, raw_proto)) = extract_message_content(wmi.message.as_option())
    else {
        if let Some(MessageMutation::Revoke { target_id }) =
            extract_message_mutation(wmi.message.as_option(), timestamp_ms)
        {
            status_revokes.push(target_id);
        }
        return;
    };

    let bg_argb = extract_status_bg_argb(wmi.message.as_option());
    let is_reshared = extract_status_is_reshared(wmi.message.as_option());
    let mentioned_jids = extract_mentioned_jids(wmi.message.as_option());
    let is_viewed = is_from_me
        || matches!(
            wmi.status,
            Some(web_message_info::Status::Read | web_message_info::Status::Played)
        )
        || wmi.user_receipt.iter().any(|r| {
            r.read_timestamp.is_some_and(|t| t > 0)
                || r.played_timestamp.is_some_and(|t| t > 0)
        });
    let viewers = if is_from_me {
        wmi.user_receipt
            .iter()
            .filter_map(|r| {
                let read = r.read_timestamp.is_some_and(|t| t > 0)
                    || r.played_timestamp.is_some_and(|t| t > 0);
                (read && !r.user_jid.is_empty()).then(|| r.user_jid.clone())
            })
            .collect()
    } else {
        Vec::new()
    };
    status_updates.push(ParsedStatusMessage {
        id,
        is_from_me,
        raw_sender,
        text_content,
        kind,
        bg_argb,
        raw_proto,
        timestamp_ms,
        push_name,
        verified_biz_name,
        is_viewed,
        is_reshared,
        viewers,
        mentioned_jids,
    });
}

fn parse_history_conversation(
    conv: &wa::Conversation,
    status_updates: &mut Vec<ParsedStatusMessage>,
    status_revokes: &mut Vec<String>,
) -> Option<ParsedHistoryConversation> {
    let raw_jid = conv.id.clone();
    if raw_jid == "status@broadcast" {
        for hs_msg in &conv.messages {
            if let Some(wmi) = hs_msg.message.as_option() {
                parse_status_wmi(wmi, status_updates, status_revokes);
            }
        }
        return None;
    }
    if raw_jid.is_empty()
        || raw_jid.ends_with("@broadcast")
        || raw_jid.ends_with("@status")
        || raw_jid.ends_with("@newsletter")
    {
        return None;
    }

    let archived = conv.archived.unwrap_or(false)
        || conv.suspended.unwrap_or(false)
        || conv.terminated.unwrap_or(false);
    let name = conv
        .display_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| conv.name.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .to_string();
        let pinned = conv.pinned.unwrap_or(0) > 0;
        let muted = conv.mute_end_time.unwrap_or(0) > 0;
        let last_msg_time_ms = conv.last_msg_timestamp.unwrap_or(0) as i64 * 1000;
        let read_through_hint_ms = conv
            .conversation_timestamp
            .map(|t| t as i64 * 1000)
            .unwrap_or(last_msg_time_ms);

        let is_group = raw_jid.ends_with("@g.us");
        let mut messages = Vec::new();
        let mut mutations = Vec::new();
        let mut hd_upgrades = Vec::new();
        for hs_msg in &conv.messages {
            let Some(wmi) = hs_msg.message.as_option() else {
                continue;
            };
            let id = wmi.key.id.as_deref().unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            let is_from_me = wmi.key.from_me.unwrap_or(false);
            let (is_delivered, is_read) =
                outgoing_delivery_state(is_from_me, is_group, wmi.status, &wmi.user_receipt);
            let is_played = matches!(wmi.status, Some(web_message_info::Status::Played))
                || wmi
                    .user_receipt
                    .iter()
                    .any(|r| r.played_timestamp.is_some_and(|t| t > 0));
            let user_receipts = if is_from_me && is_group {
                wmi.user_receipt
                    .iter()
                    .filter_map(|r| {
                        let user_jid = r.user_jid.as_str();
                        if user_jid.is_empty() {
                            return None;
                        }
                        let read = r.read_timestamp.is_some_and(|t| t > 0)
                            || r.played_timestamp.is_some_and(|t| t > 0);
                        let delivered = read || r.receipt_timestamp.is_some_and(|t| t > 0);
                        if delivered || read {
                            Some((user_jid.to_string(), delivered, read))
                        } else {
                            None
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let raw_sender = wmi
                .key
                .participant
                .as_deref()
                .or(wmi.key.remote_jid.as_deref())
                .unwrap_or(&raw_jid)
                .to_string();
            let timestamp_ms = (wmi.message_timestamp.unwrap_or(0) as i64) * 1000;
            let push_name = wmi
                .push_name
                .as_deref()
                .unwrap_or("")
                .to_string();
            let verified_biz_name = wmi
                .verified_biz_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let (id, content_source, edited_at) = if let Some((target_id, edited_inner, edited_ts)) =
                extract_history_edited_snapshot(wmi.message.as_option(), &id, timestamp_ms)
            {
                (target_id.to_string(), Some(edited_inner), Some(edited_ts))
            } else {
                let wrapped_edit = wmi
                    .message
                    .as_option()
                    .is_some_and(|m| m.edited_message.is_set());
                (id, wmi.message.as_option(), wrapped_edit.then_some(timestamp_ms))
            };

            let Some((text_content, kind, raw_proto)) =
                extract_message_content(content_source)
            else {
                if let Some(upgrade) = extract_paired_media_upgrade(wmi.message.as_option()) {
                    hd_upgrades.push(upgrade);
                } else if let Some(mutation) =
                    extract_message_mutation(wmi.message.as_option(), timestamp_ms)
                {
                    mutations.push((raw_sender, mutation));
                }
                continue;
            };

            let reactions = wmi
                .reactions
                .iter()
                .filter_map(|r| {
                    let sender = if let Some(p) = r.key.participant.as_deref().filter(|s| !s.is_empty()) {
                        p.to_string()
                    } else if r.key.from_me.unwrap_or(false) {
                        "me".to_string()
                    } else {
                        r.key
                            .remote_jid
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&raw_jid)
                            .to_string()
                    };
                    let emoji = r.text.clone().unwrap_or_default();
                    let ts = r.sender_timestamp_ms.unwrap_or(timestamp_ms);
                    Some((sender, emoji, ts))
                })
                .collect();

            let quoted = extract_quoted_message(content_source);
            let mentioned_jids = extract_mentioned_jids(content_source);
            messages.push(ParsedHistoryMessage {
                id,
                is_from_me,
                raw_sender,
                text_content,
                kind,
                raw_proto,
                timestamp_ms,
                push_name,
                verified_biz_name,
                edited_at,
                is_delivered,
                is_read,
                is_played,
                user_receipts,
                reactions,
                quoted,
                mentioned_jids,
            });
        }

    Some(ParsedHistoryConversation {
        raw_jid,
        name,
        pinned,
        archived,
        muted,
        last_msg_time_ms,
        unread_count: conv.unread_count,
        read_through_hint_ms,
        messages,
        mutations,
        hd_upgrades,
    })
}

fn fill_history_remainder(
    history: HistorySync,
    mut conversations: Vec<ParsedHistoryConversation>,
    mut conv_status_updates: Vec<ParsedStatusMessage>,
    mut conv_status_revokes: Vec<String>,
    skipped_conversations: usize,
) -> ParsedHistoryChunk {
    let sync_type = history.sync_type as i32;
    let lid_pairs: Vec<(String, String)> = history
        .phone_number_to_lid_mappings
        .into_iter()
        .filter_map(|m| Some((m.lid_jid?, m.pn_jid?)))
        .collect();
    let pushnames: Vec<(String, String)> = history
        .pushnames
        .into_iter()
        .filter_map(|p| Some((p.id?, p.pushname?)))
        .collect();

    let mut status_updates =
        Vec::with_capacity(history.status_v3_messages.len() + conv_status_updates.len());
    let mut status_revokes = Vec::with_capacity(conv_status_revokes.len());
    for wmi in &history.status_v3_messages {
        parse_status_wmi(wmi, &mut status_updates, &mut status_revokes);
    }
    status_updates.append(&mut conv_status_updates);
    status_revokes.append(&mut conv_status_revokes);

    if !history.conversations.is_empty() {
        conversations.reserve(history.conversations.len());
        for conv in &history.conversations {
            if let Some(parsed) =
                parse_history_conversation(conv, &mut status_updates, &mut status_revokes)
            {
                conversations.push(parsed);
            }
        }
    }

    ParsedHistoryChunk {
        sync_type,
        lid_pairs,
        pushnames,
        conversations,
        status_updates,
        status_revokes,
        skipped_conversations,
    }
}

#[cfg(test)]
pub fn parse_history_sync(history: HistorySync) -> ParsedHistoryChunk {
    fill_history_remainder(history, Vec::new(), Vec::new(), Vec::new(), 0)
}

pub fn parse_history_sync_stream(mut stream: HistorySyncStream<'_>) -> Option<ParsedHistoryChunk> {
    let mut conversations = Vec::new();
    let mut status_updates = Vec::new();
    let mut status_revokes = Vec::new();
    let mut conv = wa::Conversation::default();

    loop {
        ProtoMessage::clear(&mut conv);
        if !stream.next_conversation_into(&mut conv).ok()? {
            break;
        }
        if let Some(parsed) =
            parse_history_conversation(&conv, &mut status_updates, &mut status_revokes)
        {
            conversations.push(parsed);
        }
    }

    let skipped_conversations = stream.skipped_conversations();
    let remainder = stream.remainder().ok()?;
    Some(fill_history_remainder(
        remainder,
        conversations,
        status_updates,
        status_revokes,
        skipped_conversations,
    ))
}

pub fn parse_history_sync_lazy(lazy: &LazyHistorySync) -> Option<ParsedHistoryChunk> {
    parse_history_sync_stream(lazy.stream())
}

pub fn is_on_demand_sync(sync_type: i32) -> bool {
    sync_type == wa::history_sync::HistorySyncType::ON_DEMAND as i32
}

pub fn is_initial_messages_sync(sync_type: i32) -> bool {
    sync_type == wa::history_sync::HistorySyncType::RECENT as i32
        || sync_type == wa::history_sync::HistorySyncType::FULL as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_and_media_placeholders_with_raw_proto() {
        let mut text_msg = wa::Message::default();
        text_msg.conversation = Some("hello".to_string());
        assert_eq!(
            extract_message_content(Some(&text_msg)),
            Some((Some("hello".to_string()), MessageKind::Text, None))
        );

        let mut img_msg = wa::Message::default();
        img_msg.image_message = Some(Default::default()).into();
        let extracted = extract_message_content(Some(&img_msg)).unwrap();
        assert_eq!(extracted.0, None);
        assert_eq!(extracted.1, MessageKind::Image);
        assert!(extracted.2.is_some());

        let mut protocol_msg = wa::Message::default();
        protocol_msg.protocol_message = Some(Default::default()).into();
        assert_eq!(extract_message_content(Some(&protocol_msg)), None);
    }

    #[test]
    fn computes_outgoing_delivery_state() {
        use web_message_info::Status;
        assert_eq!(
            outgoing_delivery_state(true, false, Some(Status::DeliveryAck), &[]),
            (true, false)
        );
        assert_eq!(
            outgoing_delivery_state(true, false, Some(Status::Read), &[]),
            (true, true)
        );
        assert_eq!(
            outgoing_delivery_state(false, false, Some(Status::Read), &[]),
            (false, false)
        );
    }

    #[test]
    fn extracts_edit_revoke_and_reaction_mutations() {
        let mut edited_body = wa::Message::default();
        edited_body.conversation = Some("edited text".to_string());
        let mut edit_proto = wa::message::ProtocolMessage::default();
        edit_proto.r#type = Some(wa::message::protocol_message::Type::MESSAGE_EDIT);
        edit_proto.timestamp_ms = Some(9999);
        let mut key = wa::MessageKey::default();
        key.id = Some("target_1".to_string());
        edit_proto.key = Some(key).into();
        edit_proto.edited_message = Some(edited_body).into();
        let mut edit_msg = wa::Message::default();
        edit_msg.protocol_message = Some(edit_proto).into();
        assert_eq!(
            extract_message_mutation(Some(&edit_msg), 1000),
            Some(MessageMutation::Edit {
                target_id: "target_1".to_string(),
                new_text: "edited text".to_string(),
                edited_at: 9999,
            })
        );

        let mut revoke_proto = wa::message::ProtocolMessage::default();
        revoke_proto.r#type = Some(wa::message::protocol_message::Type::REVOKE);
        let mut rkey = wa::MessageKey::default();
        rkey.id = Some("target_2".to_string());
        revoke_proto.key = Some(rkey).into();
        let mut revoke_msg = wa::Message::default();
        revoke_msg.protocol_message = Some(revoke_proto).into();
        assert_eq!(
            extract_message_mutation(Some(&revoke_msg), 1000),
            Some(MessageMutation::Revoke {
                target_id: "target_2".to_string(),
            })
        );

        let mut rxn = wa::message::ReactionMessage::default();
        let mut rxn_key = wa::MessageKey::default();
        rxn_key.id = Some("target_3".to_string());
        rxn.key = Some(rxn_key).into();
        rxn.text = Some("👍".to_string());
        rxn.sender_timestamp_ms = Some(4321);
        let mut rxn_msg = wa::Message::default();
        rxn_msg.reaction_message = Some(rxn).into();
        assert_eq!(
            extract_message_mutation(Some(&rxn_msg), 1000),
            Some(MessageMutation::Reaction {
                target_id: "target_3".to_string(),
                emoji: "👍".to_string(),
                timestamp_ms: 4321,
            })
        );
    }

    #[test]
    fn group_history_message_without_push_name_stays_empty() {
        let mut msg_body = wa::Message::default();
        msg_body.conversation = Some("hello group".to_string());

        let mut key = wa::MessageKey::default();
        key.id = Some("m1".to_string());
        key.remote_jid = Some("120363000000000000@g.us".to_string());
        key.participant = Some("5511999990000@s.whatsapp.net".to_string());

        let mut wmi = wa::WebMessageInfo::default();
        wmi.key = Some(key).into();
        wmi.message = Some(msg_body).into();
        wmi.message_timestamp = Some(1_700_000_000);
        wmi.push_name = None;

        let mut hs_msg = wa::HistorySyncMsg::default();
        hs_msg.message = Some(wmi).into();

        let mut conv = wa::Conversation::default();
        conv.id = "120363000000000000@g.us".to_string();
        conv.name = Some("Group Subject".to_string());
        conv.messages = vec![hs_msg];

        let mut hs = HistorySync::default();
        hs.conversations = vec![conv];

        let parsed = parse_history_sync(hs);
        assert_eq!(parsed.conversations.len(), 1);
        assert_eq!(parsed.conversations[0].messages.len(), 1);
        assert_eq!(parsed.conversations[0].messages[0].push_name, "");
    }

    #[test]
    fn extracts_quoted_message_from_context_info() {
        let mut quoted_body = wa::Message::default();
        quoted_body.conversation = Some("original message".to_string());
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("orig_1".to_string());
        ctx.participant = Some("5511999990001@s.whatsapp.net".to_string());
        ctx.quoted_message = Some(quoted_body).into();

        let mut etm = wa::message::ExtendedTextMessage::default();
        etm.text = Some("my reply".to_string());
        etm.context_info = Some(ctx).into();
        let mut reply = wa::Message::default();
        reply.extended_text_message = Some(etm).into();

        assert_eq!(
            extract_quoted_message(Some(&reply)),
            Some(ParsedQuote {
                message_id: "orig_1".to_string(),
                raw_sender: "5511999990001@s.whatsapp.net".to_string(),
                text_content: Some("original message".to_string()),
                kind: MessageKind::Text,
            })
        );

        let mut img = wa::message::ImageMessage::default();
        img.caption = Some("photo caption".to_string());
        let mut quoted_img = wa::Message::default();
        quoted_img.image_message = Some(img).into();
        let mut ctx_media = wa::ContextInfo::default();
        ctx_media.stanza_id = Some("orig_2".to_string());
        ctx_media.quoted_message = Some(quoted_img).into();
        let mut etm_media = wa::message::ExtendedTextMessage::default();
        etm_media.text = Some("nice photo".to_string());
        etm_media.context_info = Some(ctx_media).into();
        let mut reply_media = wa::Message::default();
        reply_media.extended_text_message = Some(etm_media).into();

        assert_eq!(
            extract_quoted_message(Some(&reply_media)),
            Some(ParsedQuote {
                message_id: "orig_2".to_string(),
                raw_sender: String::new(),
                text_content: Some("photo caption".to_string()),
                kind: MessageKind::Image,
            })
        );

        let mut mention_ctx = wa::ContextInfo::default();
        mention_ctx.mentioned_jid = vec!["5511999990001@s.whatsapp.net".to_string()];
        let mut mention_etm = wa::message::ExtendedTextMessage::default();
        mention_etm.text = Some("@ana hi".to_string());
        mention_etm.context_info = Some(mention_ctx).into();
        let mut mention_msg = wa::Message::default();
        mention_msg.extended_text_message = Some(mention_etm).into();
        assert_eq!(extract_quoted_message(Some(&mention_msg)), None);
    }

    fn make_associated_child(
        child: wa::Message,
        assoc_type: Option<wa::message_association::AssociationType>,
        parent_id: Option<&str>,
    ) -> wa::Message {
        let mut future = wa::message::FutureProofMessage::default();
        future.message = Some(child).into();

        let mut outer = wa::Message::default();
        outer.associated_child_message = Some(future).into();

        if assoc_type.is_some() || parent_id.is_some() {
            let mut assoc = wa::MessageAssociation::default();
            assoc.association_type = assoc_type;
            if let Some(pid) = parent_id {
                let mut key = wa::MessageKey::default();
                key.id = Some(pid.to_string());
                assoc.parent_message_key = Some(key).into();
            }
            let mut mci = wa::MessageContextInfo::default();
            mci.message_association = Some(assoc).into();
            outer.message_context_info = Some(mci).into();
        }
        outer
    }

    #[test]
    fn hd_image_dual_upload_produces_upgrade_and_stamps_paired_media_type() {
        use wa::message_association::AssociationType;

        let mut img = wa::message::ImageMessage::default();
        img.file_sha256 = Some(vec![0xde, 0xad, 0xbe, 0xef]);
        img.width = Some(3000);
        img.height = Some(2000);
        let mut child = wa::Message::default();
        child.image_message = Some(img).into();

        let wrapped = make_associated_child(
            child,
            Some(AssociationType::HD_IMAGE_DUAL_UPLOAD),
            Some("parent_img_1"),
        );

        assert_eq!(extract_message_content(Some(&wrapped)), None);
        let upgrade = extract_paired_media_upgrade_with_codecs(
            Some(&wrapped),
            VideoCodecSupport {
                hevc: false,
                av1: false,
            },
        )
        .expect("HD image upgrade should be extracted");
        assert_eq!(upgrade.parent_id, "parent_img_1");
        assert_eq!(upgrade.kind, MessageKind::Image);

        let meta =
            super::super::media::inspect_media_proto("parent_img_1", "image", &upgrade.raw_proto)
                .unwrap();
        assert!(meta.is_hd);
        assert_eq!(meta.width, Some(3000));
        assert_eq!(meta.height, Some(2000));
    }

    #[test]
    fn hevc_and_av1_video_upgrades_respect_codec_support() {
        use wa::message_association::AssociationType;

        let make_video_upgrade = |assoc: AssociationType, parent: &str| {
            let mut vid = wa::message::VideoMessage::default();
            vid.file_sha256 = Some(vec![0x11, 0x22]);
            vid.seconds = Some(12);
            let mut child = wa::Message::default();
            child.video_message = Some(vid).into();
            make_associated_child(child, Some(assoc), Some(parent))
        };

        let hevc_msg = make_video_upgrade(AssociationType::HEVC_VIDEO_DUAL_UPLOAD, "p_hevc");
        let av1_msg = make_video_upgrade(AssociationType::AV1_VIDEO_DUAL_UPLOAD, "p_av1");
        let hd_msg = make_video_upgrade(AssociationType::HD_VIDEO_DUAL_UPLOAD, "p_hd");

        let no_codecs = VideoCodecSupport {
            hevc: false,
            av1: false,
        };
        assert_eq!(extract_message_content(Some(&hevc_msg)), None);
        assert_eq!(extract_message_content(Some(&av1_msg)), None);
        assert_eq!(extract_message_content(Some(&hd_msg)), None);
        assert_eq!(
            extract_paired_media_upgrade_with_codecs(Some(&hevc_msg), no_codecs),
            None
        );
        assert_eq!(
            extract_paired_media_upgrade_with_codecs(Some(&av1_msg), no_codecs),
            None
        );
        let hd_upgrade =
            extract_paired_media_upgrade_with_codecs(Some(&hd_msg), no_codecs).unwrap();
        assert_eq!(hd_upgrade.parent_id, "p_hd");
        assert_eq!(hd_upgrade.kind, MessageKind::Video);

        let hevc_only = VideoCodecSupport {
            hevc: true,
            av1: false,
        };
        let hevc_up =
            extract_paired_media_upgrade_with_codecs(Some(&hevc_msg), hevc_only).unwrap();
        assert_eq!(hevc_up.parent_id, "p_hevc");
        assert!(
            super::super::media::inspect_media_proto("p_hevc", "video", &hevc_up.raw_proto)
                .unwrap()
                .is_hd
        );
        assert_eq!(
            extract_paired_media_upgrade_with_codecs(Some(&av1_msg), hevc_only),
            None
        );

        let av1_only = VideoCodecSupport {
            hevc: false,
            av1: true,
        };
        assert_eq!(
            extract_paired_media_upgrade_with_codecs(Some(&hevc_msg), av1_only),
            None
        );
        let av1_up = extract_paired_media_upgrade_with_codecs(Some(&av1_msg), av1_only).unwrap();
        assert_eq!(av1_up.parent_id, "p_av1");
        assert!(
            super::super::media::inspect_media_proto("p_av1", "video", &av1_up.raw_proto)
                .unwrap()
                .is_hd
        );
    }

    #[test]
    fn motion_photo_album_header_and_group_status_mention_are_dropped_while_media_album_child_is_kept()
    {
        use wa::context_info::PairedMediaType;
        use wa::message_association::AssociationType;

        // Motion photo clip is dropped (not a message, not an HD upgrade).
        let mut motion_vid = wa::message::VideoMessage::default();
        let mut motion_ctx = wa::ContextInfo::default();
        motion_ctx.paired_media_type = Some(PairedMediaType::MOTION_PHOTO_CHILD);
        motion_vid.context_info = Some(motion_ctx).into();
        let mut motion_child = wa::Message::default();
        motion_child.video_message = Some(motion_vid).into();
        let motion_msg = make_associated_child(
            motion_child,
            Some(AssociationType::MOTION_PHOTO),
            Some("parent_photo"),
        );
        assert_eq!(extract_message_content(Some(&motion_msg)), None);
        assert_eq!(
            extract_paired_media_upgrade_with_codecs(
                Some(&motion_msg),
                VideoCodecSupport {
                    hevc: true,
                    av1: true,
                },
            ),
            None
        );

        // Album header and group status mention are dropped.
        let mut album_header = wa::Message::default();
        album_header.album_message = Some(Default::default()).into();
        assert_eq!(extract_message_content(Some(&album_header)), None);

        let mut status_inner = wa::Message::default();
        status_inner.conversation = Some("status mention".to_string());
        let mut status_fp = wa::message::FutureProofMessage::default();
        status_fp.message = Some(status_inner).into();
        let mut status_msg = wa::Message::default();
        status_msg.group_status_mention_message = Some(status_fp).into();
        assert_eq!(extract_message_content(Some(&status_msg)), None);

        // MEDIA_ALBUM associated_child_message is unwrapped and kept as a normal media message.
        let mut album_img = wa::message::ImageMessage::default();
        album_img.caption = Some("Album photo".to_string());
        let mut album_child = wa::Message::default();
        album_child.image_message = Some(album_img).into();
        let album_item = make_associated_child(
            album_child,
            Some(AssociationType::MEDIA_ALBUM),
            Some("album_parent_1"),
        );
        let (caption, kind, raw) = extract_message_content(Some(&album_item))
            .expect("MEDIA_ALBUM child must be kept as a normal media message");
        assert_eq!(caption.as_deref(), Some("Album photo"));
        assert_eq!(kind, MessageKind::Image);
        assert!(raw.is_some());
    }

    #[test]
    fn extract_mentioned_jids_handles_text_and_image_caption_with_dedup() {
        let mut text_ctx = wa::ContextInfo::default();
        text_ctx.mentioned_jid = vec![
            "111222333444@lid".to_string(),
            "".to_string(),
            "5511999990001@s.whatsapp.net".to_string(),
            "111222333444@lid".to_string(),
        ];
        let mut etm = wa::message::ExtendedTextMessage::default();
        etm.text = Some("@111222333444 @5511999990001 hi".to_string());
        etm.context_info = Some(text_ctx).into();
        let mut text_msg = wa::Message::default();
        text_msg.extended_text_message = Some(etm).into();
        assert_eq!(
            extract_mentioned_jids(Some(&text_msg)),
            vec![
                "111222333444@lid".to_string(),
                "5511999990001@s.whatsapp.net".to_string(),
            ]
        );

        let mut img_ctx = wa::ContextInfo::default();
        img_ctx.mentioned_jid = vec![
            "999888777666@lid".to_string(),
            "999888777666@lid".to_string(),
        ];
        let mut img = wa::message::ImageMessage::default();
        img.caption = Some("look @999888777666".to_string());
        img.context_info = Some(img_ctx).into();
        let mut img_msg = wa::Message::default();
        img_msg.image_message = Some(img).into();
        assert_eq!(
            extract_mentioned_jids(Some(&img_msg)),
            vec!["999888777666@lid".to_string()]
        );

        let mut plain = wa::Message::default();
        plain.conversation = Some("no mentions".to_string());
        assert!(extract_mentioned_jids(Some(&plain)).is_empty());
        assert!(extract_mentioned_jids(None).is_empty());
    }

    #[test]
    fn parses_status_v3_and_status_broadcast_with_bg_and_revokes() {
        let mut etm = wa::message::ExtendedTextMessage::default();
        etm.text = Some("Good morning".to_string());
        etm.background_argb = Some(0xFF1B_8755);
        let mut text_status_msg = wa::Message::default();
        text_status_msg.extended_text_message = Some(etm).into();

        assert_eq!(extract_status_bg_argb(Some(&text_status_msg)), Some(0xFF1B_8755));

        let mut key1 = wa::MessageKey::default();
        key1.id = Some("st_1".to_string());
        key1.remote_jid = Some("status@broadcast".to_string());
        key1.participant = Some("5511999990001@s.whatsapp.net".to_string());
        let mut wmi1 = wa::WebMessageInfo::default();
        wmi1.key = Some(key1).into();
        wmi1.message = Some(text_status_msg).into();
        wmi1.message_timestamp = Some(1_700_000_000);
        wmi1.push_name = Some("Alice".to_string());
        wmi1.status = Some(web_message_info::Status::Read);

        let mut revoke_proto = wa::message::ProtocolMessage::default();
        revoke_proto.r#type = Some(wa::message::protocol_message::Type::REVOKE);
        let mut rkey = wa::MessageKey::default();
        rkey.id = Some("st_old".to_string());
        revoke_proto.key = Some(rkey).into();
        let mut revoke_msg = wa::Message::default();
        revoke_msg.protocol_message = Some(revoke_proto).into();
        let mut key_r = wa::MessageKey::default();
        key_r.id = Some("st_rev_ev".to_string());
        key_r.remote_jid = Some("status@broadcast".to_string());
        key_r.participant = Some("5511999990001@s.whatsapp.net".to_string());
        let mut wmi_r = wa::WebMessageInfo::default();
        wmi_r.key = Some(key_r).into();
        wmi_r.message = Some(revoke_msg).into();
        wmi_r.message_timestamp = Some(1_700_000_010);

        let mut img_msg = wa::Message::default();
        let mut img = wa::message::ImageMessage::default();
        img.caption = Some("Sunset".to_string());
        img_msg.image_message = Some(img).into();
        let mut key2 = wa::MessageKey::default();
        key2.id = Some("st_2".to_string());
        key2.remote_jid = Some("status@broadcast".to_string());
        key2.from_me = Some(true);
        let mut wmi2 = wa::WebMessageInfo::default();
        wmi2.key = Some(key2).into();
        wmi2.message = Some(img_msg).into();
        wmi2.message_timestamp = Some(1_700_000_020);
        let mut hs_msg = wa::HistorySyncMsg::default();
        hs_msg.message = Some(wmi2).into();
        let mut conv = wa::Conversation::default();
        conv.id = "status@broadcast".to_string();
        conv.messages = vec![hs_msg];

        let mut hs = HistorySync::default();
        hs.status_v3_messages = vec![wmi1, wmi_r];
        hs.conversations = vec![conv];

        let parsed = parse_history_sync(hs);
        assert!(parsed.conversations.is_empty());
        assert_eq!(parsed.status_updates.len(), 2);
        assert_eq!(parsed.status_updates[0].id, "st_1");
        assert_eq!(parsed.status_updates[0].bg_argb, Some(0xFF1B_8755));
        assert_eq!(parsed.status_updates[0].push_name, "Alice");
        assert!(parsed.status_updates[0].is_viewed);
        assert_eq!(parsed.status_updates[1].id, "st_2");
        assert!(parsed.status_updates[1].is_from_me);
        assert!(parsed.status_updates[1].is_viewed);
        assert_eq!(parsed.status_updates[1].kind, MessageKind::Image);
        assert_eq!(parsed.status_revokes, vec!["st_old".to_string()]);
    }

    #[test]
    fn detects_reshared_status_flags() {
        let mut plain = wa::Message::default();
        plain.conversation = Some("hello".to_string());
        assert!(!extract_status_is_reshared(Some(&plain)));

        let mut from_mention = wa::Message::default();
        let mut img_mention = wa::message::ImageMessage::default();
        let mut ctx_mention = wa::ContextInfo::default();
        ctx_mention.status_attribution_type =
            Some(wa::context_info::StatusAttributionType::RESHARED_FROM_MENTION);
        img_mention.context_info = Some(ctx_mention).into();
        from_mention.image_message = Some(img_mention).into();
        assert!(extract_status_is_reshared(Some(&from_mention)));

        let mut from_attr = wa::Message::default();
        let mut vid_attr = wa::message::VideoMessage::default();
        let mut ctx_attr = wa::ContextInfo::default();
        let mut attr = wa::StatusAttribution::default();
        attr.r#type = Some(wa::status_attribution::Type::RESHARE);
        ctx_attr.status_attributions = vec![attr];
        vid_attr.context_info = Some(ctx_attr).into();
        from_attr.video_message = Some(vid_attr).into();
        assert!(extract_status_is_reshared(Some(&from_attr)));

        let mut forwarded = wa::Message::default();
        let mut etm = wa::message::ExtendedTextMessage::default();
        let mut ctx_fwd = wa::ContextInfo::default();
        ctx_fwd.is_forwarded = Some(true);
        etm.context_info = Some(ctx_fwd).into();
        forwarded.extended_text_message = Some(etm).into();
        assert!(extract_status_is_reshared(Some(&forwarded)));
    }

    #[test]
    fn streams_history_sync_without_leaking_between_conversations() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        use whatsapp_rust::wacore::history_sync::MAX_DECOMPRESSED;

        let make_text_wmi = |id: &str, chat_jid: &str, text: &str, ts: u64| {
            let mut key = wa::MessageKey::default();
            key.id = Some(id.to_string());
            key.remote_jid = Some(chat_jid.to_string());
            key.from_me = Some(false);
            let mut msg = wa::Message::default();
            msg.conversation = Some(text.to_string());
            let mut wmi = wa::WebMessageInfo::default();
            wmi.key = Some(key).into();
            wmi.message = Some(msg).into();
            wmi.message_timestamp = Some(ts);
            let mut hs_msg = wa::HistorySyncMsg::default();
            hs_msg.message = Some(wmi).into();
            hs_msg
        };

        let mut hs = HistorySync::default();
        hs.sync_type = wa::history_sync::HistorySyncType::RECENT;
        let mut lid = wa::PhoneNumberToLIDMapping::default();
        lid.lid_jid = Some("12345@lid".to_string());
        lid.pn_jid = Some("5511999990001@s.whatsapp.net".to_string());
        hs.phone_number_to_lid_mappings = vec![lid];
        let mut pn = wa::Pushname::default();
        pn.id = Some("5511999990001@s.whatsapp.net".to_string());
        pn.pushname = Some("Alice".to_string());
        hs.pushnames = vec![pn];

        let mut status_wmi = make_text_wmi("st_v3", "status@broadcast", "hi", 1_700_000_001)
            .message
            .into_option()
            .unwrap();
        let mut status_key = status_wmi.key.into_option().unwrap();
        status_key.participant = Some("5511999990001@s.whatsapp.net".to_string());
        status_wmi.key = Some(status_key).into();
        status_wmi.push_name = Some("Alice".to_string());
        hs.status_v3_messages = vec![status_wmi];

        let mut status_bc_wmi = make_text_wmi(
            "st_bc",
            "status@broadcast",
            "status bc",
            1_700_000_002,
        )
        .message
        .into_option()
        .unwrap();
        let mut status_bc_key = status_bc_wmi.key.into_option().unwrap();
        status_bc_key.participant = Some("5511999990002@s.whatsapp.net".to_string());
        status_bc_wmi.key = Some(status_bc_key).into();
        let mut status_bc = wa::HistorySyncMsg::default();
        status_bc.message = Some(status_bc_wmi).into();
        let mut status_conv = wa::Conversation::default();
        status_conv.id = "status@broadcast".to_string();
        status_conv.messages = vec![status_bc];

        let mut c1 = wa::Conversation::default();
        c1.id = "5511999990001@s.whatsapp.net".to_string();
        c1.display_name = Some("Alice".to_string());
        c1.messages = vec![
            make_text_wmi("m1", &c1.id, "first", 1_700_000_010),
            make_text_wmi("m2", &c1.id, "second", 1_700_000_020),
        ];

        let mut c2 = wa::Conversation::default();
        c2.id = "5511999990002@s.whatsapp.net".to_string();
        c2.messages = vec![make_text_wmi("m3", &c2.id, "third", 1_700_000_030)];

        hs.conversations = vec![c1, status_conv, c2];

        let raw = hs.encode_to_vec();
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).unwrap();
        let compressed = enc.finish().unwrap();

        let expected = parse_history_sync(hs);
        let streamed =
            parse_history_sync_stream(HistorySyncStream::new(&compressed, MAX_DECOMPRESSED))
                .expect("stream decode should succeed");

        assert_eq!(streamed.sync_type, expected.sync_type);
        assert_eq!(streamed.lid_pairs, expected.lid_pairs);
        assert_eq!(streamed.pushnames, expected.pushnames);
        assert_eq!(streamed.status_revokes, expected.status_revokes);
        assert_eq!(streamed.status_updates.len(), expected.status_updates.len());
        assert_eq!(streamed.status_updates[0].id, "st_v3");
        assert_eq!(streamed.status_updates[1].id, "st_bc");
        assert_eq!(streamed.conversations.len(), 2);
        assert_eq!(streamed.conversations[0].raw_jid, "5511999990001@s.whatsapp.net");
        assert_eq!(streamed.conversations[0].messages.len(), 2);
        assert_eq!(streamed.conversations[1].raw_jid, "5511999990002@s.whatsapp.net");
        assert_eq!(streamed.conversations[1].messages.len(), 1);
        assert_eq!(streamed.conversations[1].messages[0].id, "m3");
    }

    #[test]
    fn parses_inline_edited_message_in_history_sync_with_edited_at() {
        let mut inner = wa::Message::default();
        inner.conversation = Some("edited body".to_string());

        let mut target_key = wa::MessageKey::default();
        target_key.id = Some("m_edit_1".to_string());
        target_key.remote_jid = Some("5511999990001@s.whatsapp.net".to_string());
        target_key.from_me = Some(true);

        let mut proto = wa::message::ProtocolMessage::default();
        proto.key = Some(target_key.clone()).into();
        proto.r#type = Some(wa::message::protocol_message::Type::MESSAGE_EDIT);
        proto.edited_message = Some(inner).into();
        proto.timestamp_ms = Some(1_700_000_099_000);

        let mut proto_container = wa::Message::default();
        proto_container.protocol_message = Some(proto).into();

        let mut future_proof = wa::message::FutureProofMessage::default();
        future_proof.message = Some(proto_container).into();

        let mut outer = wa::Message::default();
        outer.edited_message = Some(future_proof).into();

        let mut wmi = wa::WebMessageInfo::default();
        wmi.key = Some(target_key).into();
        wmi.message = Some(outer).into();
        wmi.message_timestamp = Some(1_700_000_010);

        let mut hs_msg = wa::HistorySyncMsg::default();
        hs_msg.message = Some(wmi).into();

        let mut conv = wa::Conversation::default();
        conv.id = "5511999990001@s.whatsapp.net".to_string();
        conv.messages = vec![hs_msg];

        let mut hs = HistorySync::default();
        hs.conversations = vec![conv];

        let parsed = parse_history_sync(hs);
        assert_eq!(parsed.conversations.len(), 1);
        assert!(parsed.conversations[0].mutations.is_empty());
        assert_eq!(parsed.conversations[0].messages.len(), 1);
        let msg = &parsed.conversations[0].messages[0];
        assert_eq!(msg.id, "m_edit_1");
        assert_eq!(msg.text_content.as_deref(), Some("edited body"));
        assert_eq!(msg.edited_at, Some(1_700_000_099_000));
    }

    #[test]
    fn extracts_edited_caption_mutation_for_media_messages() {
        let mut img = wa::message::ImageMessage::default();
        img.caption = Some("updated caption".to_string());
        let mut edited = wa::Message::default();
        edited.image_message = Some(img).into();

        let mut key = wa::MessageKey::default();
        key.id = Some("img_1".to_string());

        let mut proto = wa::message::ProtocolMessage::default();
        proto.key = Some(key).into();
        proto.r#type = Some(wa::message::protocol_message::Type::MESSAGE_EDIT);
        proto.edited_message = Some(edited).into();
        proto.timestamp_ms = Some(123_456);

        let mut msg = wa::Message::default();
        msg.protocol_message = Some(proto).into();

        assert_eq!(
            extract_message_mutation(Some(&msg), 1000),
            Some(MessageMutation::Edit {
                target_id: "img_1".to_string(),
                new_text: "updated caption".to_string(),
                edited_at: 123_456,
            })
        );
    }

    #[test]
    fn parses_rekeyed_edited_message_snapshot_in_history_sync() {
        let mut inner = wa::Message::default();
        inner.conversation = Some("rekeyed edited body".to_string());

        let mut target_key = wa::MessageKey::default();
        target_key.id = Some("orig_msg_1".to_string());
        target_key.remote_jid = Some("5511999990001@s.whatsapp.net".to_string());
        target_key.from_me = Some(true);

        let mut proto = wa::message::ProtocolMessage::default();
        proto.key = Some(target_key).into();
        proto.r#type = Some(wa::message::protocol_message::Type::MESSAGE_EDIT);
        proto.edited_message = Some(inner).into();
        proto.timestamp_ms = Some(1_700_000_200_000);

        let mut outer = wa::Message::default();
        outer.protocol_message = Some(proto).into();

        let mut envelope_key = wa::MessageKey::default();
        envelope_key.id = Some("edit_envelope_1".to_string());
        envelope_key.remote_jid = Some("5511999990001@s.whatsapp.net".to_string());
        envelope_key.from_me = Some(true);

        let mut wmi = wa::WebMessageInfo::default();
        wmi.key = Some(envelope_key).into();
        wmi.message = Some(outer).into();
        wmi.message_timestamp = Some(1_700_000_010);

        let mut hs_msg = wa::HistorySyncMsg::default();
        hs_msg.message = Some(wmi).into();

        let mut conv = wa::Conversation::default();
        conv.id = "5511999990001@s.whatsapp.net".to_string();
        conv.messages = vec![hs_msg];

        let mut hs = HistorySync::default();
        hs.conversations = vec![conv];

        let parsed = parse_history_sync(hs);
        assert_eq!(parsed.conversations.len(), 1);
        assert!(parsed.conversations[0].mutations.is_empty());
        assert_eq!(parsed.conversations[0].messages.len(), 1);
        let msg = &parsed.conversations[0].messages[0];
        assert_eq!(msg.id, "orig_msg_1");
        assert_eq!(msg.text_content.as_deref(), Some("rekeyed edited body"));
        assert_eq!(msg.edited_at, Some(1_700_000_200_000));
    }

    #[test]
    fn unwraps_nested_edited_and_ephemeral_containers() {
        let mut inner = wa::Message::default();
        inner.conversation = Some("nested edited body".to_string());

        let mut target_key = wa::MessageKey::default();
        target_key.id = Some("nested_orig_1".to_string());
        target_key.remote_jid = Some("5511999990001@s.whatsapp.net".to_string());
        target_key.from_me = Some(false);

        let mut proto = wa::message::ProtocolMessage::default();
        proto.key = Some(target_key).into();
        proto.r#type = Some(wa::message::protocol_message::Type::MESSAGE_EDIT);
        proto.edited_message = Some(inner).into();
        proto.timestamp_ms = Some(1_700_000_300_000);

        let mut proto_msg = wa::Message::default();
        proto_msg.protocol_message = Some(proto).into();

        let mut ephemeral = wa::message::FutureProofMessage::default();
        ephemeral.message = Some(proto_msg).into();

        let mut ephemeral_msg = wa::Message::default();
        ephemeral_msg.ephemeral_message = Some(ephemeral).into();

        let mut edited_wrap = wa::message::FutureProofMessage::default();
        edited_wrap.message = Some(ephemeral_msg).into();

        let mut outer = wa::Message::default();
        outer.edited_message = Some(edited_wrap).into();

        let mut envelope_key = wa::MessageKey::default();
        envelope_key.id = Some("nested_env_1".to_string());
        envelope_key.remote_jid = Some("5511999990001@s.whatsapp.net".to_string());
        envelope_key.from_me = Some(false);

        let mut wmi = wa::WebMessageInfo::default();
        wmi.key = Some(envelope_key).into();
        wmi.message = Some(outer).into();
        wmi.message_timestamp = Some(1_700_000_020);

        let mut hs_msg = wa::HistorySyncMsg::default();
        hs_msg.message = Some(wmi).into();

        let mut conv = wa::Conversation::default();
        conv.id = "5511999990001@s.whatsapp.net".to_string();
        conv.messages = vec![hs_msg];

        let mut hs = HistorySync::default();
        hs.conversations = vec![conv];

        let parsed = parse_history_sync(hs);
        assert_eq!(parsed.conversations.len(), 1);
        assert!(parsed.conversations[0].mutations.is_empty());
        assert_eq!(parsed.conversations[0].messages.len(), 1);
        let msg = &parsed.conversations[0].messages[0];
        assert_eq!(msg.id, "nested_orig_1");
        assert_eq!(msg.text_content.as_deref(), Some("nested edited body"));
        assert_eq!(msg.edited_at, Some(1_700_000_300_000));
    }
}
