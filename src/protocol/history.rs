use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;
use whatsapp_rust::waproto::whatsapp::{self as wa, HistorySync, Message, UserReceipt, web_message_info};

use super::models::MessageKind;

#[derive(Debug)]
pub struct ParsedHistoryChunk {
    pub sync_type: i32,
    pub lid_pairs: Vec<(String, String)>,
    pub pushnames: Vec<(String, String)>,
    pub conversations: Vec<ParsedHistoryConversation>,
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
    pub is_delivered: bool,
    pub is_read: bool,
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

fn unwrap_container<'a>(mut msg: &'a Message) -> &'a Message {
    for _ in 0..4 {
        if let Some(inner) = msg
            .ephemeral_message
            .as_option()
            .and_then(|e| e.message.as_option())
        {
            msg = inner;
        } else if let Some(inner) = msg
            .view_once_message
            .as_option()
            .and_then(|v| v.message.as_option())
        {
            msg = inner;
        } else if let Some(inner) = msg
            .view_once_message_v2
            .as_option()
            .and_then(|v| v.message.as_option())
        {
            msg = inner;
        } else if let Some(inner) = msg
            .document_with_caption_message
            .as_option()
            .and_then(|d| d.message.as_option())
        {
            msg = inner;
        } else {
            break;
        }
    }
    msg
}

pub fn extract_message_content(
    msg: Option<&Message>,
) -> Option<(Option<String>, MessageKind, Option<Vec<u8>>)> {
    let msg = unwrap_container(msg?);

    let text = msg
        .conversation
        .as_deref()
        .filter(|t| !t.is_empty())
        .or_else(|| {
            msg.extended_text_message
                .as_option()
                .and_then(|etm| etm.text.as_deref())
                .filter(|t| !t.is_empty())
        });

    if let Some(text) = text {
        return Some((Some(text.to_string()), MessageKind::Text, None));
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

    let raw_proto = msg.try_encode_to_vec().ok();
    Some((None, kind, raw_proto))
}

pub fn parse_history_sync(history: &HistorySync) -> ParsedHistoryChunk {
    let sync_type = history.sync_type as i32;
    let lid_pairs: Vec<(String, String)> = history
        .phone_number_to_lid_mappings
        .iter()
        .filter_map(|m| Some((m.lid_jid.clone()?, m.pn_jid.clone()?)))
        .collect();
    let pushnames: Vec<(String, String)> = history
        .pushnames
        .iter()
        .filter_map(|p| Some((p.id.clone()?, p.pushname.clone()?)))
        .collect();

    let mut conversations = Vec::with_capacity(history.conversations.len());
    for conv in &history.conversations {
        let raw_jid = conv.id.clone();
        if raw_jid.is_empty()
            || raw_jid.ends_with("@broadcast")
            || raw_jid.ends_with("@status")
            || raw_jid.ends_with("@newsletter")
        {
            continue;
        }

        let archived = conv.archived.unwrap_or(false)
            || conv.suspended.unwrap_or(false)
            || conv.terminated.unwrap_or(false);
        let name = conv
            .display_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| conv.name.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("")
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
                .unwrap_or(&name)
                .to_string();
            let verified_biz_name = wmi
                .verified_biz_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let Some((text_content, kind, raw_proto)) =
                extract_message_content(wmi.message.as_option())
            else {
                continue;
            };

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
                is_delivered,
                is_read,
            });
        }

        conversations.push(ParsedHistoryConversation {
            raw_jid,
            name,
            pinned,
            archived,
            muted,
            last_msg_time_ms,
            unread_count: conv.unread_count,
            read_through_hint_ms,
            messages,
        });
    }

    ParsedHistoryChunk {
        sync_type,
        lid_pairs,
        pushnames,
        conversations,
    }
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
}
