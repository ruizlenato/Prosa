use whatsapp_rust::wacore::proto_helpers::MessageExt;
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
    pub mutations: Vec<(String, MessageMutation)>,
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
    pub is_delivered: bool,
    pub is_read: bool,
    pub user_receipts: Vec<(String, bool, bool)>,
    pub reactions: Vec<(String, String, i64)>,
    pub quoted: Option<ParsedQuote>,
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

pub fn extract_message_content(
    msg: Option<&Message>,
) -> Option<(Option<String>, MessageKind, Option<Vec<u8>>)> {
    let msg = unwrap_container(msg?);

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

    let raw_proto = msg.try_encode_to_vec().ok();
    Some((None, kind, raw_proto))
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
                let new_text = proto.edited_message.as_option().and_then(extract_plain_text)?;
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
        let mut mutations = Vec::new();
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

            let Some((text_content, kind, raw_proto)) =
                extract_message_content(wmi.message.as_option())
            else {
                if let Some(mutation) = extract_message_mutation(wmi.message.as_option(), timestamp_ms) {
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

            let quoted = extract_quoted_message(wmi.message.as_option());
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
                user_receipts,
                reactions,
                quoted,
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
            mutations,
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

        let parsed = parse_history_sync(&hs);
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
}
