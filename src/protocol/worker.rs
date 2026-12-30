use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{Connection, OpenFlags};
use tokio::sync::mpsc as tokio_mpsc;
use whatsapp_rust::bot::{Bot, BotHandle};
use whatsapp_rust::http::{HttpClient, UreqHttpClient};
use whatsapp_rust::store::SqliteStore;
use whatsapp_rust::types::events::{Event, EventHandler, LazyHistorySync};
use whatsapp_rust::proto_helpers::MessageBuilderExt;
use whatsapp_rust::wacore::libsignal::protocol::SignalProtocolError;
use whatsapp_rust::wacore::request::IqError as CoreIqError;
use whatsapp_rust::wacore::send::{
    DeviceIdentityError, DmStanzaError, GroupStanzaError, PairwiseRetryError, PeerStanzaError,
    SessionSetupError,
};
use whatsapp_rust::wacore::store::cache::CacheError;
use whatsapp_rust::wacore::store::error::StoreError;
use whatsapp_rust::wacore::store::signal_cache::{IdentityPersistenceError, SenderKeyCacheError};
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::waproto::protobuf::DecodeError;
use whatsapp_rust::waproto::whatsapp as wa;
use whatsapp_rust::{
    Client, EditRequest, Freshness, GroupError, IqError, Jid, MessageId, MessageRef, SendError,
    SendOptions, SendRequest, wacore::store::DevicePropsOverride,
};

use super::avatars::{self, AvatarOutcome, AvatarQueue, MAX_CONCURRENT_AVATARS};
use super::contacts::{LidDirectory, lookup_lid_pn, normalize_bare_jid, phone_digits_from_jid};
use super::early_events::EarlyEvents;
use super::history::{
    MessageMutation, PairedMediaUpgrade, ParsedHistoryChunk, ParsedHistoryConversation,
    ParsedHistoryMessage, ParsedStatusMessage, extract_inline_edited_message,
    extract_mentioned_jids, extract_message_content,
    extract_message_mutation, extract_paired_media_upgrade, extract_quoted_message,
    extract_status_bg_argb, extract_status_is_reshared, is_initial_messages_sync,
    is_on_demand_sync, parse_history_sync_lazy,
};
use super::keyring;
use super::link_watch::{CHECK_INTERVAL, LinkWatch, Verdict};
use super::media::{self, MAX_CONCURRENT_MEDIA, MediaOutcome, MediaQueue};
use super::models::{
    ChatListItem, MessageDeleteTarget, MessageItem, NewChat, NewContact, NewMessage,
    NewStatus, QuotedMessage, StatusGroup, TypingKind, TypingParticipant,
};
use super::read_sync::ReadSync;
use super::stickers::{self, MAX_CONCURRENT_STICKERS, StickerOutcome, StickerQueue};
use super::store::{ReceiptUpdate, Store};
use crate::diagnostics::protocol_summary;

const INITIAL_MESSAGE_PAGE: i64 = 40;
const OLDER_MESSAGE_PAGE: i64 = 40;
const HISTORY_BATCH_CONV_LIMIT: usize = 50;
const HISTORY_BATCH_MESSAGE_LIMIT: usize = 400;
const MAX_CONCURRENT_VIDEO_THUMBS: usize = 2;
const META_LEFT_PANEL_WIDTH: &str = "ui.left_panel_width";
const TYPING_TTL: Duration = Duration::from_secs(25);
const MAX_OUTGOING_TEXT_BYTES: usize = 65_536;

pub(crate) fn normalize_outgoing_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_OUTGOING_TEXT_BYTES {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn build_outgoing_text_message(
    text: &str,
    reply_to: Option<&QuotedMessage>,
    quoted_raw: Option<&[u8]>,
    participant_jid: Option<&str>,
) -> wa::Message {
    let Some(quoted) = reply_to else {
        return wa::Message::text(text);
    };
    let quoted_msg = quoted_raw
        .and_then(|bytes| whatsapp_rust::waproto::codec::message_decode(bytes).ok())
        .unwrap_or_else(|| wa::Message::text(quoted.text_content.as_deref().unwrap_or_default()));
    let mut context = wa::ContextInfo::default();
    context.stanza_id = Some(quoted.message_id.clone());
    context.participant = participant_jid.map(str::to_string);
    context.quoted_message = whatsapp_rust::protobuf::MessageField::some(quoted_msg);
    wa::Message::text_with_context(text, context)
}

fn classify_send_internal_error(
    source: &(dyn std::error::Error + Send + Sync + 'static),
) -> &'static str {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(source);
    let mut depth = 0usize;
    while let Some(err) = cur {
        if let Some(group_err) = err.downcast_ref::<GroupStanzaError>() {
            return match group_err {
                GroupStanzaError::DeviceIdentity(_) => "internal_group_stanza_device_identity",
                GroupStanzaError::Resolver(_) => "internal_group_stanza_resolver",
                GroupStanzaError::MissingDistributionTargets => {
                    "internal_group_stanza_missing_distribution_targets"
                }
                GroupStanzaError::MissingResolvedAddress => {
                    "internal_group_stanza_missing_resolved_address"
                }
                GroupStanzaError::SessionSetup(_) => "internal_group_stanza_session_setup",
                GroupStanzaError::RequiredDistribution(_) => {
                    "internal_group_stanza_required_distribution"
                }
                GroupStanzaError::SenderKeyCreation(_) => {
                    "internal_group_stanza_sender_key_creation"
                }
                GroupStanzaError::GroupEncrypt(_) => "internal_group_stanza_group_encrypt",
                _ => "internal_group_stanza_other",
            };
        }
        if err.downcast_ref::<SignalProtocolError>().is_some() {
            return "internal_signal_protocol";
        }
        if err.downcast_ref::<SessionSetupError>().is_some() {
            return "internal_session_setup";
        }
        if err.downcast_ref::<DeviceIdentityError>().is_some() {
            return "internal_device_identity";
        }
        if err.downcast_ref::<GroupError>().is_some() {
            return "internal_group_error";
        }
        if err.downcast_ref::<StoreError>().is_some() {
            return "internal_store_error";
        }
        if err.downcast_ref::<CacheError>().is_some() {
            return "internal_cache_error";
        }
        if err.downcast_ref::<SenderKeyCacheError>().is_some() {
            return "internal_sender_key_cache_error";
        }
        if err.downcast_ref::<IdentityPersistenceError>().is_some() {
            return "internal_identity_persistence_error";
        }
        if err.downcast_ref::<IqError>().is_some() || err.downcast_ref::<CoreIqError>().is_some() {
            return "internal_iq_error";
        }
        if err.downcast_ref::<DmStanzaError>().is_some() {
            return "internal_dm_stanza_error";
        }
        if err.downcast_ref::<PeerStanzaError>().is_some() {
            return "internal_peer_stanza_error";
        }
        if err.downcast_ref::<PairwiseRetryError>().is_some() {
            return "internal_pairwise_retry_error";
        }
        if err.downcast_ref::<DecodeError>().is_some() {
            return "internal_proto_decode_error";
        }
        if err.downcast_ref::<std::io::Error>().is_some() {
            return "internal_io_error";
        }

        let lower = err.to_string().to_ascii_lowercase();
        if lower == "lid not set, cannot send to group" {
            return "internal_missing_own_lid_for_group";
        } else if lower == "connection changed while preparing group message" {
            return "internal_connection_changed_during_group_prepare";
        } else if lower.contains("device-list refresh left no valid devices") {
            return "internal_empty_device_list_for_user";
        } else if lower.contains("device registry") {
            return "internal_device_registry_conflict";
        } else if lower == "unchecked device response was stale" {
            return "internal_stale_device_response";
        } else if lower.contains("ownership") || lower.contains("maintenance") {
            return "internal_device_maintenance_or_ownership";
        } else if lower.contains("adv")
            || lower.contains("primary identity")
            || lower.contains("companion device")
            || lower.contains("account alias")
            || lower.contains("device topology")
            || lower.contains("hosted list")
            || lower.contains("hosted identity")
        {
            return "internal_device_sync_adv";
        } else if lower.contains("prekey")
            || lower.contains("pre-key")
            || lower.contains("pre key")
        {
            return "internal_prekey_fetch";
        } else if lower.contains("sender key") || lower.contains("sender-key") {
            return "internal_sender_key";
        } else if lower.contains("session establishment") {
            return "internal_session_ensure_abandoned";
        } else if lower.contains("proven peer") || lower.contains("peer identity") {
            return "internal_peer_session";
        } else if lower.contains("shared group query") {
            return "internal_shared_group_query";
        } else if lower.contains("group-direct") {
            return "internal_group_direct";
        } else if lower.contains("group history") {
            return "internal_group_history";
        } else if lower.contains("group repair") {
            return "internal_group_repair";
        } else if lower.contains("sqlite") || lower.contains("database") || lower.contains("sql") {
            return "internal_sqlite";
        } else if lower.contains("timeout") || lower.contains("timed out") {
            return "internal_timeout";
        } else if lower.contains("not connected") || lower.contains("disconnect") {
            return "internal_not_connected";
        } else if lower.contains("mapping") || lower.contains("lid") {
            return "internal_lid_mapping";
        } else if lower.contains("device") {
            return "internal_device_other";
        } else if lower.contains("group") {
            return "internal_group_other";
        } else if lower.contains("session") {
            return "internal_session_other";
        }

        depth += 1;
        if depth >= 8 {
            break;
        }
        cur = err.source();
    }
    "internal_other"
}

fn error_chain_depth(err: &(dyn std::error::Error + 'static)) -> usize {
    let mut depth = 0usize;
    let mut cur = Some(err);
    while let Some(node) = cur {
        depth += 1;
        if depth >= 16 {
            break;
        }
        cur = node.source();
    }
    depth
}

fn classify_send_error(err: &SendError) -> (&'static str, Option<u16>) {
    match err {
        SendError::NotLoggedIn => ("not_logged_in", None),
        SendError::Iq(IqError::ServerError { code, .. }) => ("iq_server_error", Some(*code)),
        SendError::Iq(IqError::Timeout) => ("iq_timeout", None),
        SendError::Iq(IqError::NotConnected) => ("iq_not_connected", None),
        SendError::Iq(IqError::Disconnected(_)) => ("iq_disconnected", None),
        SendError::Iq(IqError::Socket(_)) => ("iq_socket", None),
        SendError::Iq(IqError::EncryptSend(_)) => ("iq_encrypt_send", None),
        SendError::Iq(IqError::ClientState(_)) => ("iq_client_state", None),
        SendError::Iq(_) => ("iq_other", None),
        SendError::Client(_) => ("client", None),
        SendError::InvalidRequest(_) => ("invalid_request", None),
        SendError::PrimaryDeviceRejected(_) => ("primary_device_rejected", None),
        SendError::NoRecipientDevice(_) => ("no_recipient_device", None),
        SendError::SenderKeyCache(_) => ("sender_key_cache", None),
        SendError::Store(_) => ("store", None),
        SendError::SignalMaintenance(_) => ("signal_maintenance", None),
        SendError::Internal(source) => (classify_send_internal_error(source.as_ref()), None),
        _ => ("other", None),
    }
}

fn should_retry_send_with_refresh(err: &SendError, is_group: bool) -> bool {
    match err {
        SendError::PrimaryDeviceRejected(_) | SendError::NoRecipientDevice(_) => true,
        SendError::Iq(IqError::ServerError { code, .. }) => {
            is_group && !matches!(code, 401 | 403 | 404)
        }
        SendError::Iq(IqError::Timeout)
        | SendError::SenderKeyCache(_)
        | SendError::SignalMaintenance(_)
        | SendError::Internal(_) => is_group,
        _ => false,
    }
}

fn prune_typing_map(
    states: &mut HashMap<String, HashMap<String, (TypingKind, Instant)>>,
    now: Instant,
) -> bool {
    let mut removed = false;
    states.retain(|_, senders| {
        let before = senders.len();
        senders.retain(|_, (_, updated_at)| now.saturating_duration_since(*updated_at) < TYPING_TTL);
        if senders.len() != before {
            removed = true;
        }
        !senders.is_empty()
    });
    removed
}

fn should_notify_message(
    is_from_me: bool,
    awaiting_initial_history: bool,
    offline_sync_done: bool,
    is_open_chat: bool,
    app_foreground: bool,
) -> bool {
    !is_from_me
        && !awaiting_initial_history
        && offline_sync_done
        && !(is_open_chat && app_foreground)
}

fn parse_panel_width(raw: &str) -> Option<f64> {
    let parsed = raw.trim().parse::<f64>().ok()?;
    if parsed.is_finite() && parsed >= 100.0 {
        Some(parsed.clamp(260.0, 640.0))
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkStatus {
    Welcome,
    Starting,
    QrCode { qr_image_path: Option<String> },
    Connecting,
    Syncing,
    Connected,
    Disconnected { reason: String },
    Failed(String),
}

impl LinkStatus {
    pub fn log_label(&self) -> &'static str {
        match self {
            Self::Welcome => "welcome",
            Self::Starting => "starting",
            Self::QrCode { .. } => "qr_code",
            Self::Connecting => "connecting",
            Self::Syncing => "syncing",
            Self::Connected => "connected",
            Self::Disconnected { .. } => "disconnected",
            Self::Failed(_) => "failed",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum Command {
    Start,
    OpenChat { jid: String, generation: u64 },
    LoadOlderMessages {
        jid: String,
        before_ts: i64,
        before_id: String,
        generation: u64,
    },
    JumpToMessage {
        jid: String,
        target_id: String,
        generation: u64,
    },
    SendText {
        jid: String,
        text: String,
        reply_to: Option<QuotedMessage>,
    },
    TextSent {
        session: u64,
        jid: String,
        text: String,
        reply_to: Option<QuotedMessage>,
        message_id: Option<String>,
        timestamp_ms: i64,
    },
    EditMessage {
        jid: String,
        message_id: String,
        text: String,
    },
    MessageEdited {
        session: u64,
        jid: String,
        message_id: String,
        text: String,
        edited_at: i64,
        ok: bool,
    },
    DeleteMessages {
        jid: String,
        targets: Vec<MessageDeleteTarget>,
        for_everyone: bool,
    },
    MessagesDeleted {
        session: u64,
        jid: String,
        for_everyone: bool,
        results: Vec<(MessageDeleteTarget, Result<(), String>)>,
    },
    DownloadMedia { message_id: String },
    DownloadStatusMedia { status_id: String },
    MarkAudioPlayed {
        chat_jid: String,
        message_id: String,
        sender_jid: String,
    },
    MarkChatRead {
        jid: String,
    },
    MarkStatusViewed {
        status_id: String,
        sender_jid: String,
    },
    LikeStatus {
        status_id: String,
        sender_jid: String,
        liked: bool,
    },
    ReplyToStatus {
        status_id: String,
        sender_jid: String,
        text: String,
    },
    SetLeftPanelWidth(f64),
    ContactsSyncCompleted { session: u64, ok: bool },
    HistoryChunkDecoded { session: u64, chunk: Option<ParsedHistoryChunk> },
    ReadSyncFinished {
        session: u64,
        chat: String,
        through: i64,
        ok: bool,
    },
    AvatarFetched {
        session: u64,
        jid: String,
        outcome: AvatarOutcome,
    },
    StickerFetched {
        session: u64,
        message_id: String,
        outcome: StickerOutcome,
    },
    MediaFetched {
        session: u64,
        message_id: String,
        outcome: MediaOutcome,
    },
    VideoThumbReady {
        session: u64,
        chat_jid: String,
        cache_key: String,
        ok: bool,
    },
    OnDemandHistoryRequested {
        session: u64,
        jid: String,
        ok: bool,
    },
    GroupMetadataFetched {
        session: u64,
        jid: String,
        participant_count: Option<i64>,
        admins_only: Option<bool>,
    },
    UserInfoFetched {
        session: u64,
        updates: Vec<(String, Option<String>)>,
    },
    Logout,
    Shutdown,
}

#[derive(Debug)]
pub enum BackendEvent {
    LinkStatusChanged(LinkStatus),
    ChatsUpdated(Vec<ChatListItem>),
    ArchivedChatsUpdated(Vec<ChatListItem>),
    StatusesUpdated(Vec<StatusGroup>),
    ProfilePictureUpdated(Option<String>),
    MessagesLoaded {
        jid: String,
        generation: u64,
        messages: Vec<MessageItem>,
        older_available: bool,
    },
    MessagesUpdated {
        jid: String,
        generation: u64,
        messages: Vec<MessageItem>,
        older_available: bool,
    },
    OlderMessagesLoaded {
        jid: String,
        generation: u64,
        messages: Vec<MessageItem>,
        older_available: bool,
    },
    JumpToMessageReady {
        jid: String,
        generation: u64,
        target_id: String,
        messages: Vec<MessageItem>,
        older_available: bool,
    },
    ChatCanonicalized {
        from: String,
        to: String,
    },
    SyncProgress {
        total: i32,
        completed: i32,
    },
    ChatPresenceChanged(HashMap<String, Vec<TypingParticipant>>),
    LeftPanelWidthLoaded(f64),
    NotificationOpenChat(String),
    Error(String),
}

pub struct BackendHandle {
    cmd_tx: tokio_mpsc::UnboundedSender<Command>,
    event_rx: mpsc::Receiver<BackendEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl BackendHandle {
    pub fn spawn(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (ui_cmd_tx, ui_cmd_rx) = tokio_mpsc::unbounded_channel();
        let (bg_cmd_tx, bg_cmd_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();

        let notify_cmd_tx = ui_cmd_tx.clone();
        let notify_event_tx = event_tx.clone();
        let notify_wake = Arc::clone(&wake);
        crate::notifications::init(Arc::new(move |action| match action {
            crate::notifications::NotificationAction::OpenChat(chat_jid) => {
                let _ = notify_event_tx.send(BackendEvent::NotificationOpenChat(chat_jid));
                notify_wake();
            }
            crate::notifications::NotificationAction::Reply { chat_jid, text } => {
                let _ = notify_cmd_tx.send(Command::SendText {
                    jid: chat_jid.clone(),
                    text,
                    reply_to: None,
                });
                let _ = notify_cmd_tx.send(Command::MarkChatRead {
                    jid: chat_jid.clone(),
                });
                crate::notifications::clear_chat(&chat_jid);
            }
            crate::notifications::NotificationAction::MarkRead(chat_jid) => {
                let _ = notify_cmd_tx.send(Command::MarkChatRead {
                    jid: chat_jid.clone(),
                });
                crate::notifications::clear_chat(&chat_jid);
            }
        }));

        let thread = std::thread::Builder::new()
            .name("prosa-worker".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    let mut worker = Worker::new(bg_cmd_tx, event_tx, wake);
                    worker.run(ui_cmd_rx, bg_cmd_rx).await;
                });
            })
            .expect("failed to spawn worker thread");

        Self {
            cmd_tx: ui_cmd_tx,
            event_rx,
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Result<BackendEvent, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WorkerEventBridge {
    tx: tokio_mpsc::UnboundedSender<(u64, Arc<Event>)>,
    session: u64,
}

impl EventHandler for WorkerEventBridge {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.tx.send((self.session, event));
    }
}

struct OpenChatState {
    jid: String,
    generation: u64,
    loaded_limit: i64,
}

struct Worker {
    cmd_tx: tokio_mpsc::UnboundedSender<Command>,
    event_tx: mpsc::Sender<BackendEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    store: Option<Store>,
    bot_handle: Option<BotHandle>,
    client: Option<Arc<Client>>,
    http_client: Arc<dyn HttpClient>,
    lid_dir: LidDirectory,
    avatars: AvatarQueue,
    stickers: StickerQueue,
    media: MediaQueue,
    contacts_syncing: bool,
    session_gen: u64,
    qr_gen: u64,
    current_qr_path: Option<PathBuf>,
    link_watch: LinkWatch,
    early_events: EarlyEvents,
    read_sync: ReadSync,
    pending_read_sync: HashMap<String, i64>,
    typing_states: HashMap<String, HashMap<String, (TypingKind, Instant)>>,
    on_demand_in_flight: HashSet<String>,
    on_demand_exhausted: HashSet<String>,
    group_meta_in_flight: HashSet<String>,
    group_meta_fetched: HashSet<String>,
    business_info_in_flight: HashSet<String>,
    business_info_fetched: HashSet<String>,
    video_hq_thumbs_pending: VecDeque<(String, String, String)>,
    video_hq_thumbs_pending_keys: HashSet<String>,
    video_hq_thumbs_in_flight: HashSet<String>,
    video_hq_thumbs_done: HashSet<String>,
    connected: bool,
    awaiting_initial_history: bool,
    offline_sync_done: bool,
    chats_dirty: bool,
    open_chat_dirty: bool,
    statuses_dirty: bool,
    open_chat: Option<OpenChatState>,
    pending_raw_history_syncs: VecDeque<LazyHistorySync>,
    history_decode_in_flight: bool,
    pending_history_chunks: VecDeque<PendingHistoryChunk>,
}

struct PendingConversation {
    raw_jid: String,
    name: String,
    pinned: bool,
    archived: bool,
    muted: bool,
    last_msg_time_ms: i64,
    unread_count: Option<u32>,
    read_through_hint_ms: i64,
    chat_known: Option<bool>,
    metadata_applied: bool,
    newest_ms: i64,
    conv_saved: usize,
    messages: VecDeque<ParsedHistoryMessage>,
    mutations: Vec<(String, MessageMutation)>,
    hd_upgrades: Vec<PairedMediaUpgrade>,
}

impl PendingConversation {
    fn from_conv(conv: ParsedHistoryConversation) -> Self {
        Self {
            raw_jid: conv.raw_jid,
            name: conv.name,
            pinned: conv.pinned,
            archived: conv.archived,
            muted: conv.muted,
            last_msg_time_ms: conv.last_msg_time_ms,
            unread_count: conv.unread_count,
            read_through_hint_ms: conv.read_through_hint_ms,
            chat_known: None,
            metadata_applied: false,
            newest_ms: 0,
            conv_saved: 0,
            messages: VecDeque::from(conv.messages),
            mutations: conv.mutations,
            hd_upgrades: conv.hd_upgrades,
        }
    }
}

struct PendingHistoryChunk {
    sync_type: i32,
    on_demand: bool,
    header_applied: bool,
    lid_pairs: Vec<(String, String)>,
    pushnames: Vec<(String, String)>,
    status_updates: Vec<ParsedStatusMessage>,
    status_revokes: Vec<String>,
    conversations: VecDeque<PendingConversation>,
    learned: usize,
    saved_pushnames: usize,
    saved_messages: usize,
    saved_statuses: usize,
    revoked_statuses: bool,
    status_senders: Vec<String>,
    open_chat_affected: bool,
    open_conv_saved: i64,
    on_demand_outcomes: Vec<(String, usize)>,
    skipped_conversations: usize,
}

impl PendingHistoryChunk {
    fn from_chunk(chunk: ParsedHistoryChunk) -> Self {
        Self {
            sync_type: chunk.sync_type,
            on_demand: is_on_demand_sync(chunk.sync_type),
            header_applied: false,
            lid_pairs: chunk.lid_pairs,
            pushnames: chunk.pushnames,
            status_updates: chunk.status_updates,
            status_revokes: chunk.status_revokes,
            conversations: chunk
                .conversations
                .into_iter()
                .map(PendingConversation::from_conv)
                .collect(),
            learned: 0,
            saved_pushnames: 0,
            saved_messages: 0,
            saved_statuses: 0,
            revoked_statuses: false,
            status_senders: Vec::new(),
            open_chat_affected: false,
            open_conv_saved: 0,
            on_demand_outcomes: Vec::new(),
            skipped_conversations: chunk.skipped_conversations,
        }
    }
}

async fn delete_message_target(
    client: &Client,
    chat: &Jid,
    target: &MessageDeleteTarget,
    for_everyone: bool,
) -> Result<(), String> {
    let id = MessageId::new(target.message_id.as_str()).map_err(|err| err.to_string())?;
    if for_everyone {
        if !target.is_from_me {
            return Err("only your own messages can be deleted for everyone".to_string());
        }
        let reference = MessageRef::new(chat, id, None, true).map_err(|err| err.to_string())?;
        client
            .revoke_message(&reference)
            .await
            .map_err(|err| err.to_string())?;
        return Ok(());
    }
    let sender = if !target.is_from_me && chat.is_group() {
        Some(
            target
                .sender_jid
                .parse::<Jid>()
                .map_err(|_| "invalid sender".to_string())?,
        )
    } else {
        None
    };
    let reference = MessageRef::new(chat, id, sender.as_ref(), target.is_from_me)
        .map_err(|err| err.to_string())?;
    client
        .chat_actions()
        .delete_message_for_me(&reference, true, Some(target.timestamp / 1000))
        .await
        .map_err(|err| err.to_string())
}

impl Worker {
    fn new(
        cmd_tx: tokio_mpsc::UnboundedSender<Command>,
        event_tx: mpsc::Sender<BackendEvent>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            cmd_tx,
            event_tx,
            wake,
            store: None,
            bot_handle: None,
            client: None,
            http_client: Arc::new(UreqHttpClient::new()),
            lid_dir: LidDirectory::default(),
            avatars: AvatarQueue::default(),
            stickers: StickerQueue::default(),
            media: MediaQueue::default(),
            contacts_syncing: false,
            session_gen: 0,
            qr_gen: 0,
            current_qr_path: None,
            link_watch: LinkWatch::default(),
            early_events: EarlyEvents::default(),
            read_sync: ReadSync::default(),
            pending_read_sync: HashMap::new(),
            typing_states: HashMap::new(),
            on_demand_in_flight: HashSet::new(),
            on_demand_exhausted: HashSet::new(),
            group_meta_in_flight: HashSet::new(),
            group_meta_fetched: HashSet::new(),
            business_info_in_flight: HashSet::new(),
            business_info_fetched: HashSet::new(),
            video_hq_thumbs_pending: VecDeque::new(),
            video_hq_thumbs_pending_keys: HashSet::new(),
            video_hq_thumbs_in_flight: HashSet::new(),
            video_hq_thumbs_done: HashSet::new(),
            connected: false,
            awaiting_initial_history: false,
            offline_sync_done: false,
            chats_dirty: false,
            open_chat_dirty: false,
            statuses_dirty: false,
            open_chat: None,
            pending_raw_history_syncs: VecDeque::new(),
            history_decode_in_flight: false,
            pending_history_chunks: VecDeque::new(),
        }
    }

    fn emit(&self, event: BackendEvent) {
        if let BackendEvent::LinkStatusChanged(ref status) = event {
            tracing::info!(status = status.log_label(), "Link status changed");
        }
        let _ = self.event_tx.send(event);
        (self.wake)();
    }

    async fn run(
        &mut self,
        mut ui_cmd_rx: tokio_mpsc::UnboundedReceiver<Command>,
        mut bg_cmd_rx: tokio_mpsc::UnboundedReceiver<Command>,
    ) {
        tokio::task::spawn_blocking(|| {
            let _ = media::video_codec_support();
        });
        let (wa_tx, mut wa_rx) = tokio_mpsc::unbounded_channel::<(u64, Arc<Event>)>();

        if has_valid_paired_session() {
            self.start_session(&wa_tx).await;
        } else {
            cleanup_stale_unpaired();
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Welcome));
        }

        let mut tick = tokio::time::interval(CHECK_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ui_flush = tokio::time::interval(Duration::from_millis(150));
        ui_flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut typing_tick = tokio::time::interval(Duration::from_secs(2));
        typing_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                cmd = ui_cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    if self.handle_command(cmd, &wa_tx).await {
                        break;
                    }
                }
                cmd = bg_cmd_rx.recv() => {
                    if let Some(cmd) = cmd
                        && self.handle_command(cmd, &wa_tx).await
                    {
                        break;
                    }
                }
                _ = tokio::task::yield_now(), if !self.pending_history_chunks.is_empty() => {
                    self.process_next_history_batch();
                }
                wa_event = wa_rx.recv() => {
                    if let Some((session, event)) = wa_event {
                        if session == self.session_gen {
                            self.handle_wa_event(event).await;
                        }
                    }
                }
                _ = ui_flush.tick(), if self.chats_dirty || self.open_chat_dirty || self.statuses_dirty => {
                    self.flush_dirty_ui();
                }
                _ = typing_tick.tick(), if !self.typing_states.is_empty() => {
                    if prune_typing_map(&mut self.typing_states, Instant::now()) {
                        self.emit(BackendEvent::ChatPresenceChanged(self.build_typing_snapshot()));
                    }
                }
                _ = tick.tick() => {
                    self.check_link_health().await;
                }
            }
        }
    }

    async fn handle_command(
        &mut self,
        cmd: Command,
        wa_tx: &tokio_mpsc::UnboundedSender<(u64, Arc<Event>)>,
    ) -> bool {
        match cmd {
                        Command::Start => {
                            self.start_session(&wa_tx).await;
                        }
                        Command::OpenChat { jid, generation } => {
                            self.handle_open_chat(jid, generation);
                        }
                        Command::LoadOlderMessages {
                            jid,
                            before_ts,
                            before_id,
                            generation,
                        } => {
                            self.handle_load_older(jid, before_ts, before_id, generation);
                        }
                        Command::JumpToMessage {
                            jid,
                            target_id,
                            generation,
                        } => {
                            self.handle_jump_to_message(jid, target_id, generation);
                        }
                        Command::SendText { jid, text, reply_to } => {
                            self.handle_send_text(jid, text, reply_to);
                        }
                        Command::TextSent {
                            session,
                            jid,
                            text,
                            reply_to,
                            message_id,
                            timestamp_ms,
                        } => {
                            self.handle_text_sent(
                                session,
                                jid,
                                text,
                                reply_to,
                                message_id,
                                timestamp_ms,
                            );
                        }
                        Command::EditMessage {
                            jid,
                            message_id,
                            text,
                        } => {
                            self.handle_edit_message(jid, message_id, text);
                        }
                        Command::MessageEdited {
                            session,
                            jid,
                            message_id,
                            text,
                            edited_at,
                            ok,
                        } => {
                            self.handle_message_edited(
                                session,
                                jid,
                                message_id,
                                text,
                                edited_at,
                                ok,
                            );
                        }
                        Command::DeleteMessages {
                            jid,
                            targets,
                            for_everyone,
                        } => {
                            self.handle_delete_messages(jid, targets, for_everyone);
                        }
                        Command::MessagesDeleted {
                            session,
                            jid,
                            for_everyone,
                            results,
                        } => {
                            self.handle_messages_deleted(session, jid, for_everyone, results);
                        }
                        Command::DownloadMedia { message_id } => {
                            self.media.enqueue_priority(&message_id);
                            self.pump_media();
                            self.emit_open_chat_refresh();
                        }
                        Command::DownloadStatusMedia { status_id } => {
                            self.media.enqueue_priority(&status_id);
                            self.pump_media();
                        }
                        Command::MarkAudioPlayed {
                            chat_jid,
                            message_id,
                            sender_jid,
                        } => {
                            let canonical = self.lid_dir.canonical_str(&chat_jid);
                            let changed = self
                                .store
                                .as_ref()
                                .and_then(|s| s.mark_message_played(&message_id).ok())
                                .unwrap_or(false);
                            if changed
                                && self.open_chat.as_ref().is_some_and(|open| {
                                    self.lid_dir.canonical_str(&open.jid) == canonical
                                })
                            {
                                self.open_chat_dirty = true;
                            }
                            if self.connected
                                && let Some(client) = self.client.clone()
                                && let Ok(chat) = canonical.parse::<Jid>()
                            {
                                let sender = if canonical.ends_with("@g.us")
                                    && !sender_jid.is_empty()
                                {
                                    sender_jid.parse::<Jid>().ok()
                                } else {
                                    None
                                };
                                tokio::spawn(async move {
                                    if let Err(err) = client
                                        .mark_as_played(
                                            &chat,
                                            sender.as_ref(),
                                            &[message_id.as_str()],
                                        )
                                        .await
                                    {
                                        tracing::warn!(
                                            reason = %protocol_summary(&err.to_string()),
                                            "Failed to send audio played receipt"
                                        );
                                    }
                                });
                            }
                        }
                        Command::MarkChatRead { jid } => {
                            let canonical = self.lid_dir.canonical_str(&jid);
                            let read_update = self
                                .store
                                .as_ref()
                                .and_then(|s| s.mark_chat_read_all(&canonical).ok());
                            if let Some((targets, max_ts, changed)) = read_update {
                                if changed {
                                    self.chats_dirty = true;
                                }
                                self.spawn_mark_as_read(&canonical, targets);
                                if changed {
                                    self.queue_read_sync(&canonical, max_ts);
                                }
                            }
                            crate::notifications::clear_chat(&canonical);
                        }
                        Command::MarkStatusViewed {
                            status_id,
                            sender_jid,
                        } => {
                            let changed = self
                                .store
                                .as_ref()
                                .and_then(|s| s.mark_status_viewed(&status_id).ok())
                                .unwrap_or(false);
                            if changed {
                                self.statuses_dirty = true;
                            }
                            if sender_jid != "me"
                                && !sender_jid.is_empty()
                                && self.connected
                                && let Some(client) = self.client.clone()
                            {
                                let wire_sender = self
                                    .store
                                    .as_ref()
                                    .and_then(|s| s.get_status_receipt_sender(&status_id))
                                    .or_else(|| {
                                        self.lid_dir.lid_for_pn(&sender_jid).map(str::to_string)
                                    })
                                    .unwrap_or_else(|| sender_jid.clone());
                                if let Ok(sender) = wire_sender.parse::<Jid>() {
                                    let chat = Jid::status_broadcast();
                                    tokio::spawn(async move {
                                        if let Err(err) = client
                                            .mark_as_read(&chat, Some(&sender), &[status_id.as_str()])
                                            .await
                                        {
                                            tracing::warn!(
                                                reason = %protocol_summary(&err.to_string()),
                                                "Failed to send status viewed receipt"
                                            );
                                        }
                                    });
                                }
                            }
                        }
                        Command::LikeStatus {
                            status_id,
                            sender_jid,
                            liked,
                        } => {
                            let changed = self
                                .store
                                .as_ref()
                                .and_then(|s| s.set_status_liked(&status_id, liked).ok())
                                .unwrap_or(false);
                            if changed {
                                self.statuses_dirty = true;
                            }
                            if sender_jid != "me"
                                && !sender_jid.is_empty()
                                && self.connected
                                && let Some(client) = self.client.clone()
                                && let Ok(sender) = sender_jid.parse::<Jid>()
                                && let Ok(id) = MessageId::new(status_id.as_str())
                            {
                                let emoji = if liked { "💚" } else { "" };
                                tokio::spawn(async move {
                                    let chat = Jid::status_broadcast();
                                    if let Ok(target) =
                                        MessageRef::new(&chat, id, Some(&sender), false)
                                    {
                                        let _ = client.send_reaction(&target, emoji).await;
                                    }
                                });
                            }
                        }
                        Command::ReplyToStatus {
                            status_id,
                            sender_jid,
                            text,
                        } => {
                            self.handle_reply_to_status(status_id, sender_jid, text);
                        }
                        Command::SetLeftPanelWidth(width) => {
                            if width.is_finite()
                                && let Some(ref store) = self.store
                            {
                                let clamped = width.clamp(260.0, 640.0);
                                let _ = store.set_meta(META_LEFT_PANEL_WIDTH, &format!("{clamped:.1}"));
                            }
                        }
                        Command::ContactsSyncCompleted { session, ok } => {
                            if session == self.session_gen {
                                self.contacts_syncing = false;
                                if ok {
                                    if let Some(ref store) = self.store {
                                        let _ = store.set_meta("contacts_synced_v1", "complete");
                                    }
                                    tracing::info!("Contact app-state sync completed");
                                }
                            }
                        }
                        Command::HistoryChunkDecoded { session, chunk } => {
                            if session == self.session_gen {
                                self.history_decode_in_flight = false;
                                if let Some(chunk) = chunk {
                                    self.pending_history_chunks
                                        .push_back(PendingHistoryChunk::from_chunk(chunk));
                                }
                                self.pump_history_decode();
                            }
                        }
                        Command::ReadSyncFinished {
                            session,
                            chat,
                            through,
                            ok,
                        } => {
                            if session == self.session_gen {
                                self.read_sync.finish(&chat, through, ok, Instant::now());
                                if !ok {
                                    self.pending_read_sync
                                        .entry(chat)
                                        .and_modify(|ts| *ts = (*ts).max(through))
                                        .or_insert(through);
                                }
                                self.flush_read_sync();
                            }
                        }
                        Command::AvatarFetched {
                            session,
                            jid,
                            outcome,
                        } => {
                            if session == self.session_gen {
                                self.avatars.finish(&jid, outcome);
                                if matches!(outcome, AvatarOutcome::Saved | AvatarOutcome::Missing) {
                                    if self.own_jid_str().as_deref() == Some(jid.as_str()) {
                                        self.emit(BackendEvent::ProfilePictureUpdated(
                                            avatars::avatar_uri(&jid),
                                        ));
                                    }
                                    self.chats_dirty = true;
                                    self.statuses_dirty = true;
                                    if let Some(ref open) = self.open_chat {
                                        let open_canonical = self.lid_dir.canonical_str(&open.jid);
                                        let jid_canonical = self.lid_dir.canonical_str(&jid);
                                        let affects_open = open_canonical == jid_canonical
                                            || (open_canonical.ends_with("@g.us")
                                                && self.store.as_ref().is_some_and(|s| {
                                                    s.chat_has_sender(
                                                        &open_canonical,
                                                        &jid_canonical,
                                                    )
                                                }));
                                        if affects_open {
                                            self.open_chat_dirty = true;
                                        }
                                    }
                                }
                                self.pump_avatars();
                            }
                        }
                        Command::StickerFetched {
                            session,
                            message_id,
                            outcome,
                        } => {
                            if session == self.session_gen {
                                self.stickers.finish(&message_id, outcome);
                                if outcome == StickerOutcome::Saved
                                    && self.is_message_in_open_chat(&message_id)
                                {
                                    self.open_chat_dirty = true;
                                }
                                self.pump_stickers();
                            }
                        }
                        Command::MediaFetched {
                            session,
                            message_id,
                            outcome,
                        } => {
                            if session == self.session_gen {
                                self.media.finish(&message_id, outcome);
                                if self.is_message_in_open_chat(&message_id) {
                                    self.open_chat_dirty = true;
                                }
                                if self
                                    .store
                                    .as_ref()
                                    .is_some_and(|s| s.is_status_id(&message_id))
                                {
                                    self.statuses_dirty = true;
                                }
                                self.pump_media();
                            }
                        }
                        Command::VideoThumbReady {
                            session,
                            chat_jid,
                            cache_key,
                            ok,
                        } => {
                            if session == self.session_gen {
                                self.video_hq_thumbs_in_flight.remove(&cache_key);
                                self.video_hq_thumbs_done.insert(cache_key);
                                if ok
                                    && self
                                        .open_chat
                                        .as_ref()
                                        .is_some_and(|open| {
                                            self.lid_dir.canonical_str(&open.jid) == chat_jid
                                        })
                                {
                                    self.open_chat_dirty = true;
                                }
                                self.pump_video_hq_thumbs();
                            }
                        }
                        Command::OnDemandHistoryRequested { session, jid, ok } => {
                            if session == self.session_gen && !ok {
                                self.on_demand_in_flight.remove(&jid);
                                if self
                                    .open_chat
                                    .as_ref()
                                    .is_some_and(|open| self.lid_dir.canonical_str(&open.jid) == jid)
                                {
                                    self.emit_open_chat_refresh();
                                }
                            }
                        }
                        Command::GroupMetadataFetched {
                            session,
                            jid,
                            participant_count,
                            admins_only,
                        } => {
                            if session == self.session_gen {
                                self.group_meta_in_flight.remove(&jid);
                                if participant_count.is_some() || admins_only.is_some() {
                                    self.group_meta_fetched.insert(jid.clone());
                                }
                                if let Some(ref store) = self.store {
                                    if let Some(ao) = admins_only
                                        && store.set_chat_admins_only(&jid, ao).is_ok()
                                    {
                                        self.chats_dirty = true;
                                    }
                                    if let Some(count) = participant_count
                                        && count > 0
                                    {
                                        let _ = store.set_chat_participant_count(&jid, count);
                                        if store.recompute_group_receipts(&jid).unwrap_or(false) {
                                            self.chats_dirty = true;
                                            let is_open = self.open_chat.as_ref().is_some_and(|open| {
                                                self.lid_dir.canonical_str(&open.jid) == jid
                                            });
                                            if is_open {
                                                self.open_chat_dirty = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Command::UserInfoFetched { session, updates } => {
                            if session == self.session_gen {
                                let mut any_updated = false;
                                for (raw_jid, biz_name) in updates {
                                    self.business_info_in_flight.remove(&raw_jid);
                                    self.business_info_fetched.insert(raw_jid.clone());
                                    let canonical = self.lid_dir.canonical_str(&raw_jid);
                                    self.business_info_in_flight.remove(&canonical);
                                    self.business_info_fetched.insert(canonical.clone());
                                    if let Some(name) = biz_name.filter(|n| !n.is_empty())
                                        && let Some(ref store) = self.store
                                        && store.upsert_verified_name(&canonical, &name).is_ok()
                                    {
                                        any_updated = true;
                                    }
                                }
                                if any_updated {
                                    self.chats_dirty = true;
                                    self.open_chat_dirty = true;
                                }
                            }
                        }
                        Command::Logout => {
                            crate::notifications::clear_all();
                            self.reset_session("Signed out.").await;
                        }
                        Command::Shutdown => {
                            crate::notifications::clear_all();
                            self.shutdown_session().await;
                            return true;
                        }
                    }
        false
    }

    async fn start_session(&mut self, wa_tx: &tokio_mpsc::UnboundedSender<(u64, Arc<Event>)>) {
        if self.bot_handle.is_some() {
            return;
        }
        self.session_gen = self.session_gen.wrapping_add(1);
        self.connected = false;
        self.awaiting_initial_history = false;
        self.offline_sync_done = false;
        self.chats_dirty = false;
        self.open_chat_dirty = false;
        self.statuses_dirty = false;
        self.link_watch = LinkWatch::default();
        self.early_events = EarlyEvents::default();
        self.read_sync = ReadSync::default();
        self.pending_read_sync.clear();
        self.on_demand_in_flight.clear();
        self.on_demand_exhausted.clear();
        self.group_meta_in_flight.clear();
        self.group_meta_fetched.clear();
        self.business_info_in_flight.clear();
        self.business_info_fetched.clear();
        self.video_hq_thumbs_pending.clear();
        self.video_hq_thumbs_pending_keys.clear();
        self.video_hq_thumbs_in_flight.clear();
        self.video_hq_thumbs_done.clear();
        self.avatars.clear();
        self.stickers.clear();
        self.media.clear();
        self.pending_raw_history_syncs.clear();
        self.history_decode_in_flight = false;
        self.pending_history_chunks.clear();
        self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Starting));

        let msg_path = messages_db_path();
        let key = match keyring::get_or_create_key(&msg_path) {
            Ok(key) => key,
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "Keyring access failed");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    err.to_string(),
                )));
                return;
            }
        };

        let store = match Store::open(&msg_path, &key) {
            Ok(store) => store,
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "Encrypted store open failed");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    "Could not unlock local database.".to_string(),
                )));
                return;
            }
        };

        let device_path = device_db_path();
        if let Some(parent) = device_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let device_store = match SqliteStore::open(&device_path.to_string_lossy()).await {
            Ok(s) => s,
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "Device store open failed");
                let _ = store.close();
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    "Could not open device session store.".to_string(),
                )));
                return;
            }
        };

        let bot = Bot::builder()
            .with_backend(device_store)
            .with_device_props(
                DevicePropsOverride::new()
                    .with_os("Prosa")
                    .with_platform_type(
                        whatsapp_rust::waproto::whatsapp::device_props::PlatformType::Desktop,
                    ),
            )
            .with_event_handler(WorkerEventBridge {
                tx: wa_tx.clone(),
                session: self.session_gen,
            })
            .build()
            .await;

        match bot {
            Ok(bot) => {
                let handle = bot.spawn();
                self.client = Some(handle.client());
                self.bot_handle = Some(handle);
                self.lid_dir = LidDirectory::load(&store);
                self.contacts_syncing = false;
                let saved_width = store
                    .get_meta(META_LEFT_PANEL_WIDTH)
                    .as_deref()
                    .and_then(parse_panel_width);
                self.store = Some(store);
                if let Some(width) = saved_width {
                    self.emit(BackendEvent::LeftPanelWidthLoaded(width));
                }
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connecting));
            }
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "WhatsApp client build failed");
                let _ = store.close();
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    "Could not start WhatsApp client.".to_string(),
                )));
            }
        }
    }

    async fn handle_wa_event(&mut self, event: Arc<Event>) {
        match &*event {
            Event::PairingQrCode(qr) => {
                self.qr_gen = self.qr_gen.wrapping_add(1);
                let qr_code = qr.code.clone();
                let qr_gen = self.qr_gen;
                let new_path =
                    tokio::task::spawn_blocking(move || generate_qr_png(&qr_code, qr_gen))
                        .await
                        .ok()
                        .flatten();
                self.clear_qr_file();
                self.current_qr_path = new_path.clone();
                let qr_image_path = new_path.map(|p| p.to_string_lossy().to_string());
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::QrCode {
                    qr_image_path,
                }));
            }
            Event::PairSuccess(_) => {
                self.clear_qr_file();
                self.awaiting_initial_history = true;
                tracing::info!("Device paired");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Syncing));
            }
            Event::PairError(err) => {
                let summary = protocol_summary(&err.error);
                tracing::error!(reason = %summary, "Pairing failed");
                self.emit(BackendEvent::Error("Pairing failed. Please try again.".to_string()));
            }
            Event::Connected(_) => {
                self.connected = true;
                self.clear_qr_file();
                self.maybe_sync_contacts();
                self.flush_read_sync();
                if let Some(own) = self.own_jid_str() {
                    if let Some(uri) = avatars::avatar_uri(&own) {
                        self.emit(BackendEvent::ProfilePictureUpdated(Some(uri)));
                    }
                    if !avatars::avatar_is_fresh(&own) {
                        self.avatars.enqueue(&own);
                    }
                }
                if let Some(ref store) = self.store {
                    let own_pn = self.own_jid_str().unwrap_or_default();
                    let own_lid = self.own_lid_str().unwrap_or_default();
                    let push_name = self
                        .client
                        .as_ref()
                        .map(|c| c.push_name())
                        .unwrap_or_default();
                    store.set_own_identity(&own_pn, &own_lid, &push_name);
                }
                let chats = self
                    .store
                    .as_ref()
                    .map(Store::get_chat_list)
                    .unwrap_or_default();
                let archived = self
                    .store
                    .as_ref()
                    .map(Store::get_archived_chat_list)
                    .unwrap_or_default();
                let mut avatar_jids: Vec<String> = chats.iter().map(|c| c.jid.clone()).collect();
                let now_ms = chrono::Utc::now().timestamp_millis();
                let status_groups = self
                    .store
                    .as_ref()
                    .map(|s| s.get_active_status_groups(now_ms))
                    .unwrap_or_default();
                for group in &status_groups {
                    if !group.is_from_me && !group.sender_jid.is_empty() {
                        avatar_jids.push(group.sender_jid.clone());
                    }
                }
                if self.awaiting_initial_history || (chats.is_empty() && archived.is_empty()) {
                    self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Syncing));
                } else {
                    self.emit(BackendEvent::ChatsUpdated(chats));
                    self.emit(BackendEvent::ArchivedChatsUpdated(archived));
                    self.emit(BackendEvent::StatusesUpdated(status_groups));
                    self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connected));
                }
                self.avatars.enqueue_stale(avatar_jids);
                self.pump_avatars();
                self.pump_stickers();
                self.pump_media();
                if let Some(missing_biz) = self
                    .store
                    .as_ref()
                    .map(Store::unsaved_dm_jids_missing_verified_name)
                {
                    self.request_business_info(missing_biz);
                }
                if let Some(open_jid) = self.open_chat.as_ref().map(|o| o.jid.clone())
                    && open_jid.ends_with("@g.us")
                {
                    self.request_group_metadata(&open_jid);
                }
            }
            Event::Disconnected(_) => {
                self.connected = false;
                self.offline_sync_done = false;
                if !self.typing_states.is_empty() {
                    self.typing_states.clear();
                    self.emit(BackendEvent::ChatPresenceChanged(HashMap::new()));
                }
                tracing::warn!("Connection dropped; automatic reconnect active");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Disconnected {
                    reason: "Connection lost. Reconnecting...".to_string(),
                }));
            }
            Event::ConnectFailure(fail) => {
                let summary = protocol_summary(&format!("{:?}", fail.reason));
                tracing::error!(reason = %summary, "Connect failure");
                self.reset_session("Session expired. Please pair again.").await;
            }
            Event::LoggedOut(_) => {
                tracing::warn!("Session logged out");
                self.reset_session("Session expired. Please pair again.").await;
            }
            Event::StreamReplaced(_) => {
                tracing::warn!("Stream replaced by another connection");
                self.reset_session("Another device connected with this session.")
                    .await;
            }
            Event::TemporaryBan(_) => {
                tracing::warn!("Temporary ban reported by server");
                self.reset_session("Account temporarily restricted.").await;
            }
            Event::OfflineSyncPreview(preview) => {
                self.offline_sync_done = false;
                tracing::info!(
                    total = preview.total,
                    messages = preview.messages,
                    "Offline sync preview"
                );
                self.emit(BackendEvent::SyncProgress {
                    total: preview.total,
                    completed: 0,
                });
            }
            Event::OfflineSyncCompleted(done) => {
                self.offline_sync_done = true;
                tracing::info!(count = done.count, "Offline sync completed");
                if let Some(ref store) = self.store {
                    let chats = store.get_chat_list();
                    let archived = store.get_archived_chat_list();
                    if !chats.is_empty() || !archived.is_empty() {
                        self.emit(BackendEvent::ChatsUpdated(chats));
                        self.emit(BackendEvent::ArchivedChatsUpdated(archived));
                    }
                }
                if !self.awaiting_initial_history {
                    self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connected));
                }
            }
            Event::Messages(batch) => {
                self.handle_messages_batch(batch).await;
            }
            Event::Receipt(receipt) => {
                self.handle_receipt(receipt).await;
            }
            Event::MarkChatAsReadUpdate(update) => {
                if update.jid.is_status_broadcast() {
                    if update.action.read.unwrap_or(true)
                        && let Some(ref store) = self.store
                    {
                        let through_ms = update
                            .action
                            .message_range
                            .as_option()
                            .and_then(|r| r.last_message_timestamp)
                            .map(|secs| secs as i64 * 1000)
                            .unwrap_or_else(|| update.timestamp.as_millis());
                        if store
                            .mark_statuses_viewed_through(through_ms)
                            .unwrap_or(false)
                        {
                            self.statuses_dirty = true;
                        }
                    }
                    return;
                }
                let chat_jid = self.resolve_jid_async(&update.jid, None).await;
                if let Some(ref store) = self.store {
                    if update.action.read.unwrap_or(true) {
                        let through_ms = update
                            .action
                            .message_range
                            .as_option()
                            .and_then(|r| r.last_message_timestamp)
                            .map(|secs| secs as i64 * 1000)
                            .unwrap_or_else(|| update.timestamp.as_millis());
                        let _ = store.mark_read_through(&chat_jid, through_ms);
                        self.pending_read_sync.remove(&chat_jid);
                    } else {
                        let _ = store.set_chat_unread_max(&chat_jid, 1);
                    }
                    self.chats_dirty = true;
                }
            }
            Event::PinUpdate(update) => {
                let chat_jid = self.resolve_jid_async(&update.jid, None).await;
                if let Some(ref store) = self.store {
                    let _ = store.set_chat_pinned(&chat_jid, update.action.pinned.unwrap_or(false));
                    self.chats_dirty = true;
                }
            }
            Event::MuteUpdate(update) => {
                let chat_jid = self.resolve_jid_async(&update.jid, None).await;
                if let Some(ref store) = self.store {
                    let _ = store.set_chat_muted(&chat_jid, update.action.muted.unwrap_or(false));
                    self.chats_dirty = true;
                }
            }
            Event::ArchiveUpdate(update) => {
                let chat_jid = self.resolve_jid_async(&update.jid, None).await;
                if let Some(ref store) = self.store {
                    let _ =
                        store.set_chat_archived(&chat_jid, update.action.archived.unwrap_or(false));
                    self.chats_dirty = true;
                }
            }
            Event::DeleteChatUpdate(update) => {
                let chat_jid = self.resolve_jid_async(&update.jid, None).await;
                if let Some(ref store) = self.store {
                    let _ = store.delete_chat(&chat_jid);
                    self.chats_dirty = true;
                }
            }
            Event::GroupUpdate(update) => {
                use whatsapp_rust::wacore::stanza::groups::GroupNotificationAction;
                let chat_jid = normalize_bare_jid(&update.group_jid.to_non_ad().to_string());
                match *update.action {
                    GroupNotificationAction::Subject { ref subject, .. } => {
                        if !subject.is_empty()
                            && let Some(ref store) = self.store
                        {
                            let _ = store.set_chat_name(&chat_jid, subject, true);
                            self.chats_dirty = true;
                        }
                    }
                    GroupNotificationAction::Add { .. }
                    | GroupNotificationAction::Remove { .. }
                    | GroupNotificationAction::Promote { .. }
                    | GroupNotificationAction::Demote { .. }
                    | GroupNotificationAction::Announce
                    | GroupNotificationAction::NotAnnounce => {
                        self.group_meta_fetched.remove(&chat_jid);
                        self.request_group_metadata(&chat_jid);
                    }
                    _ => {}
                }
            }
            Event::ContactUpdate(update) => {
                self.handle_contact_update(update).await;
            }
            Event::ContactNumberChanged(changed) => {
                self.handle_contact_number_changed(changed);
            }
            Event::PictureUpdate(update) => {
                let chat_jid = self.resolve_jid_async(&update.jid, None).await;
                avatars::remove_cached_avatar(&chat_jid);
                if self.own_jid_str().as_deref() == Some(chat_jid.as_str()) {
                    self.emit(BackendEvent::ProfilePictureUpdated(None));
                }
                if !update.removed {
                    self.avatars.invalidate(&chat_jid);
                    self.pump_avatars();
                }
                self.chats_dirty = true;
            }
            Event::ChatPresence(update) => {
                self.handle_chat_presence(update).await;
            }
            Event::HistorySync(lazy_sync) => {
                self.pending_raw_history_syncs
                    .push_back((**lazy_sync).clone());
                self.pump_history_decode();
            }
            _ => {}
        }
    }

    async fn resolve_jid_async(&mut self, jid: &Jid, alt: Option<&Jid>) -> String {
        let lookup_target = match self.store.as_ref() {
            Some(store) => {
                match self
                    .lid_dir
                    .fast_resolve(store, &mut self.early_events, jid, alt)
                {
                    Ok(resolved) => return resolved,
                    Err(lid_jid) => lid_jid,
                }
            }
            None => return normalize_bare_jid(&jid.to_non_ad().to_string()),
        };

        if let Some(client) = self.client.clone() {
            if let Some((lid, pn)) = lookup_lid_pn(&client, &lookup_target).await {
                if let Some(ref store) = self.store {
                    self.lid_dir
                        .learn_pair(store, &mut self.early_events, &lid, &pn);
                }
                return pn;
            }
        }
        normalize_bare_jid(&lookup_target.to_string())
    }

    fn maybe_sync_contacts(&mut self) {
        if self.contacts_syncing {
            return;
        }
        let already_synced = self
            .store
            .as_ref()
            .and_then(|s| s.get_meta("contacts_synced_v1"))
            .is_some();
        if already_synced {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.contacts_syncing = true;
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            use whatsapp_rust::wacore::appstate::patch_decode::WAPatchName;
            let ok = match client
                .resync_app_state_collection(WAPatchName::CriticalUnblockLow)
                .await
            {
                Ok(report) => report.synced.contains(&WAPatchName::CriticalUnblockLow),
                Err(err) => {
                    let summary = protocol_summary(&err.to_string());
                    tracing::warn!(reason = %summary, "Contact app-state sync failed");
                    false
                }
            };
            let _ = cmd_tx.send(Command::ContactsSyncCompleted { session, ok });
        });
    }

    async fn handle_contact_update(&mut self, update: &whatsapp_rust::types::events::ContactUpdate) {
        let Some(ref store) = self.store else {
            return;
        };
        if let (Some(lid), Some(pn)) = (
            update.action.lid_jid.as_deref(),
            update.action.pn_jid.as_deref(),
        ) {
            self.lid_dir
                .learn_pair(store, &mut self.early_events, lid, pn);
        }

        let canonical = match self
            .lid_dir
            .fast_resolve(store, &mut self.early_events, &update.jid, None)
        {
            Ok(jid) => jid,
            Err(lid_jid) => {
                if let Some(client) = self.client.clone() {
                    if let Some((lid, pn)) = lookup_lid_pn(&client, &lid_jid).await {
                        if let Some(ref store) = self.store {
                            self.lid_dir
                                .learn_pair(store, &mut self.early_events, &lid, &pn);
                        }
                        pn
                    } else {
                        normalize_bare_jid(&lid_jid.to_string())
                    }
                } else {
                    normalize_bare_jid(&lid_jid.to_string())
                }
            }
        };

        let Some(ref store) = self.store else {
            return;
        };
        let full_name = update
            .action
            .full_name
            .clone()
            .or_else(|| update.action.first_name.clone())
            .filter(|name| !name.is_empty());
        let first_name = update
            .action
            .first_name
            .clone()
            .filter(|first| !first.is_empty());

        let _ = store.upsert_contact(&NewContact {
            jid: canonical.clone(),
            full_name,
            first_name,
            push_name: None,
            phone_number: phone_digits_from_jid(&canonical),
            saved: true,
        });

        self.chats_dirty = true;
        if let Some(ref open) = self.open_chat {
            let open_canonical = self.lid_dir.canonical_str(&open.jid);
            let affects_open = open_canonical == canonical
                || (open_canonical.ends_with("@g.us")
                    && store.chat_has_sender(&open_canonical, &canonical));
            if affects_open {
                self.open_chat_dirty = true;
            }
        }
    }

    fn handle_contact_number_changed(
        &mut self,
        changed: &whatsapp_rust::types::events::ContactNumberChanged,
    ) {
        let Some(ref store) = self.store else {
            return;
        };
        let old_pn = changed.old_jid.to_non_ad().to_string();
        let new_pn = changed.new_jid.to_non_ad().to_string();
        if let Some(ref old_lid) = changed.old_lid {
            let lid = old_lid.to_non_ad().to_string();
            self.lid_dir
                .learn_pair(store, &mut self.early_events, &lid, &old_pn);
        }
        if let Some(ref new_lid) = changed.new_lid {
            let lid = new_lid.to_non_ad().to_string();
            self.lid_dir
                .learn_pair(store, &mut self.early_events, &lid, &new_pn);
        }
        self.chats_dirty = true;
        if self.open_chat.is_some() {
            self.open_chat_dirty = true;
        }
    }

    async fn handle_messages_batch(&mut self, batch: &whatsapp_rust::types::events::MessageBatch) {
        enum PreparedBatchItem {
            HdUpgrade {
                chat_jid: String,
                is_open_chat: bool,
                upgrade: PairedMediaUpgrade,
            },
            Mutation {
                chat_jid: String,
                is_open_chat: bool,
                rxn_sender: String,
                mutation: MessageMutation,
            },
            Message {
                chat_jid: String,
                sender_jid: String,
                is_open_chat: bool,
                is_from_me: bool,
                ts_ms: i64,
                push_name: String,
                verified_biz_name: Option<String>,
                new_msg: NewMessage,
            },
            Status {
                sender_jid: String,
                is_from_me: bool,
                push_name: String,
                verified_biz_name: Option<String>,
                new_status: NewStatus,
            },
            StatusRevoke {
                target_id: String,
            },
        }

        let mut prepared = Vec::with_capacity(batch.messages.len());

        for inbound in batch.messages.iter() {
            let info = &inbound.info;
            let raw_chat = info.source.chat.to_non_ad().to_string();
            if raw_chat == "status@broadcast" {
                let sender_jid = if info.source.is_from_me {
                    "me".to_string()
                } else {
                    self.resolve_jid_async(&info.source.sender, info.source.sender_alt.as_ref())
                        .await
                };
                let ts_ms = info.timestamp.as_millis();
                if let Some((text_content, kind, raw_proto)) =
                    extract_message_content(Some(&inbound.message))
                {
                    let mentioned_jids = extract_mentioned_jids(Some(&inbound.message));
                    for raw_jid in &mentioned_jids {
                        if raw_jid.ends_with("@lid")
                            && let Ok(parsed) = raw_jid.parse::<Jid>()
                        {
                            let _ = self.resolve_jid_async(&parsed, None).await;
                        }
                    }
                    let push_name = info.push_name.to_string();
                    let verified_biz_name = info
                        .verified_name
                        .as_deref()
                        .and_then(|v| v.name.as_deref())
                        .filter(|n| !n.is_empty())
                        .map(str::to_string);
                    prepared.push(PreparedBatchItem::Status {
                        sender_jid: sender_jid.clone(),
                        is_from_me: info.source.is_from_me,
                        push_name: push_name.clone(),
                        verified_biz_name,
                        new_status: NewStatus {
                            id: info.id.to_string(),
                            sender_jid,
                            is_from_me: info.source.is_from_me,
                            text_content,
                            media_type: kind.as_str().to_string(),
                            bg_argb: extract_status_bg_argb(Some(&inbound.message)),
                            timestamp: ts_ms,
                            push_name,
                            raw_proto,
                            is_viewed: info.source.is_from_me,
                            is_reshared: extract_status_is_reshared(Some(&inbound.message)),
                            receipt_sender_jid: (!info.source.is_from_me)
                                .then(|| normalize_bare_jid(&info.source.sender.to_non_ad().to_string()))
                                .filter(|s| !s.is_empty()),
                            mentioned_jids,
                        },
                    });
                } else if let Some(MessageMutation::Revoke { target_id }) =
                    extract_message_mutation(Some(&inbound.message), ts_ms)
                {
                    prepared.push(PreparedBatchItem::StatusRevoke { target_id });
                }
                continue;
            }
            if raw_chat.ends_with("@broadcast")
                || raw_chat.ends_with("@status")
                || raw_chat.ends_with("@newsletter")
            {
                continue;
            }

            let chat_alt = info
                .source
                .recipient_alt
                .as_ref()
                .or(info.source.sender_alt.as_ref());
            let chat_jid = self.resolve_jid_async(&info.source.chat, chat_alt).await;
            let sender_jid = self
                .resolve_jid_async(&info.source.sender, info.source.sender_alt.as_ref())
                .await;

            let is_open_chat = self
                .open_chat
                .as_ref()
                .is_some_and(|open| self.lid_dir.canonical_str(&open.jid) == chat_jid);
            let ts_ms = info.timestamp.as_millis();

            let msg_id = info.id.to_string();
            let (content_source, edited_at) = if let Some((edited_inner, edited_ts)) =
                extract_inline_edited_message(Some(&inbound.message), &msg_id, ts_ms)
            {
                (edited_inner, Some(edited_ts))
            } else {
                (inbound.message.as_ref(), None)
            };

            let Some((text_content, kind, raw_proto)) =
                extract_message_content(Some(content_source))
            else {
                // Future enhancement: once a Settings flyout option exists (blocked on
                // microsoft/windows-rs#5688 for FlyoutPresenter styling), allow users to
                // keep auto-downloads in Standard Quality (SD) and download HD on demand
                // via an on-bubble button instead of auto-upgrading here.
                if let Some(upgrade) = extract_paired_media_upgrade(Some(&inbound.message)) {
                    prepared.push(PreparedBatchItem::HdUpgrade {
                        chat_jid,
                        is_open_chat,
                        upgrade,
                    });
                    continue;
                }
                if let Some(mutation) = extract_message_mutation(Some(&inbound.message), ts_ms) {
                    let rxn_sender = if info.source.is_from_me && !raw_chat.ends_with("@g.us") {
                        "me".to_string()
                    } else {
                        sender_jid
                    };
                    prepared.push(PreparedBatchItem::Mutation {
                        chat_jid,
                        is_open_chat,
                        rxn_sender,
                        mutation,
                    });
                }
                continue;
            };

            let kind_str = kind.as_str().to_string();
            let mentioned_jids = extract_mentioned_jids(Some(content_source));
            for raw_jid in &mentioned_jids {
                if raw_jid.ends_with("@lid")
                    && let Ok(parsed) = raw_jid.parse::<Jid>()
                {
                    let _ = self.resolve_jid_async(&parsed, None).await;
                }
            }
            let parsed_quote = extract_quoted_message(Some(content_source));
            let (quoted_message_id, quoted_sender_jid, quoted_text, quoted_media_type) =
                if let Some(q) = parsed_quote {
                    let resolved_q_sender = if q.raw_sender.is_empty() {
                        String::new()
                    } else if let Ok(parsed) = q.raw_sender.parse::<Jid>() {
                        self.resolve_jid_async(&parsed, None).await
                    } else {
                        self.lid_dir.canonical_str(&q.raw_sender)
                    };
                    (
                        (!q.message_id.is_empty()).then_some(q.message_id),
                        self.normalize_quoted_sender(&resolved_q_sender),
                        q.text_content,
                        Some(q.kind.as_str().to_string()),
                    )
                } else {
                    (None, None, None, None)
                };
            let push_name = info.push_name.to_string();
            let verified_biz_name = info
                .verified_name
                .as_deref()
                .and_then(|v| v.name.as_deref())
                .filter(|n| !n.is_empty())
                .map(str::to_string);
            let new_msg = NewMessage {
                id: msg_id,
                chat_jid: chat_jid.clone(),
                sender_jid: sender_jid.clone(),
                is_from_me: info.source.is_from_me,
                is_delivered: false,
                is_read: false,
                is_played: false,
                text_content,
                message_type: kind_str.clone(),
                media_type: kind_str,
                timestamp: ts_ms,
                push_name: push_name.clone(),
                edited_at,
                raw_proto,
                quoted_message_id,
                quoted_sender_jid,
                quoted_text,
                quoted_media_type,
                mentioned_jids,
            };
            prepared.push(PreparedBatchItem::Message {
                chat_jid,
                sender_jid,
                is_open_chat,
                is_from_me: info.source.is_from_me,
                ts_ms,
                push_name,
                verified_biz_name,
                new_msg,
            });
        }

        if prepared.is_empty() {
            return;
        }

        let Some(ref store) = self.store else {
            return;
        };
        let awaiting_initial_history = self.awaiting_initial_history;
        let offline_sync_done = self.offline_sync_done;
        let app_foreground = crate::notifications::is_app_foreground();
        let early_events = &mut self.early_events;
        let Ok((
            changed_chats,
            changed_statuses,
            open_chat_added,
            open_chat_mutated,
            upgraded_media,
            open_reads,
            typing_clears,
            new_status_senders,
            revoked_status_media,
            notifications,
        )) = store.in_transaction(|store| {
            let mut changed_chats = false;
            let mut changed_statuses = false;
            let mut open_chat_added: i64 = 0;
            let mut open_chat_mutated = false;
            let mut upgraded_media: Vec<(String, Option<(String, Vec<u8>)>)> = Vec::new();
            let mut open_reads: Vec<(String, Vec<(String, String)>, i64)> = Vec::new();
            let mut read_through_by_chat: HashMap<String, i64> = HashMap::new();
            let mut open_read_chats: HashSet<String> = HashSet::new();
            let mut notify_by_chat: HashMap<String, (String, String, String, String)> =
                HashMap::new();
            let mut typing_clears: Vec<(String, String)> = Vec::new();
            let mut new_status_senders: Vec<String> = Vec::new();
            let mut revoked_status_media: Vec<(String, String, Vec<u8>)> = Vec::new();

            for item in prepared {
                match item {
                    PreparedBatchItem::HdUpgrade {
                        chat_jid,
                        is_open_chat,
                        upgrade,
                    } => {
                        let old_media = store.get_message_media_proto(&upgrade.parent_id);
                        match store.upgrade_message_media_proto(
                            &chat_jid,
                            &upgrade.parent_id,
                            &upgrade.raw_proto,
                            upgrade.caption.as_deref(),
                        ) {
                            Ok(true) => {
                                upgraded_media.push((upgrade.parent_id, old_media));
                                changed_chats = true;
                                if is_open_chat {
                                    open_chat_mutated = true;
                                }
                            }
                            Ok(false) => {
                                early_events.wait_hd_upgrade(
                                    &chat_jid,
                                    &upgrade.parent_id,
                                    upgrade.raw_proto,
                                    upgrade.caption,
                                );
                            }
                            Err(_) => {}
                        }
                    }
                    PreparedBatchItem::Mutation {
                        chat_jid,
                        is_open_chat,
                        rxn_sender,
                        mutation,
                    } => {
                        if apply_mutation(store, &chat_jid, &rxn_sender, mutation) {
                            changed_chats = true;
                            if is_open_chat {
                                open_chat_mutated = true;
                            }
                        }
                    }
                    PreparedBatchItem::Message {
                        chat_jid,
                        sender_jid,
                        is_open_chat,
                        is_from_me,
                        ts_ms,
                        push_name,
                        verified_biz_name,
                        new_msg,
                    } => {
                        let msg_id = new_msg.id.clone();
                        let should_notify = should_notify_message(
                            is_from_me,
                            awaiting_initial_history,
                            offline_sync_done,
                            is_open_chat,
                            app_foreground,
                        );
                        let notify_payload = should_notify.then(|| {
                            let body = new_msg
                                .text_content
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|s| s.replace(['\r', '\n'], " "))
                                .unwrap_or_else(|| {
                                    crate::screens::chat_detail::media_label(&new_msg.media_type)
                                        .to_string()
                                });
                            (
                                msg_id.clone(),
                                sender_jid.clone(),
                                push_name.clone(),
                                body,
                            )
                        });
                        let early_receipt = early_events.take_receipt(&chat_jid, &msg_id);
                        let early_hd_upgrade = early_events.take_hd_upgrade(&chat_jid, &msg_id);
                        if !store.save_message(&new_msg, early_receipt).unwrap_or(false) {
                            continue;
                        }
                        if let Some((nid, nsender, npush, nbody)) = notify_payload {
                            notify_by_chat.insert(chat_jid.clone(), (nid, nsender, npush, nbody));
                        }
                        if let Some((hd_raw_proto, hd_caption)) = early_hd_upgrade
                            && store
                                .upgrade_message_media_proto(
                                    &chat_jid,
                                    &msg_id,
                                    &hd_raw_proto,
                                    hd_caption.as_deref(),
                                )
                                .unwrap_or(false)
                        {
                            let old = new_msg
                                .raw_proto
                                .map(|raw| (new_msg.media_type.clone(), raw));
                            upgraded_media.push((msg_id, old));
                        }
                        changed_chats = true;
                        if is_open_chat {
                            open_chat_added += 1;
                        }
                        if !is_from_me {
                            if !push_name.is_empty() {
                                let _ = store.upsert_push_name(&sender_jid, &push_name);
                            }
                            if let Some(ref biz_name) = verified_biz_name {
                                let _ = store.upsert_verified_name(&sender_jid, biz_name);
                            }
                            typing_clears.push((chat_jid.clone(), sender_jid));
                        }
                        if is_from_me {
                            read_through_by_chat
                                .entry(chat_jid)
                                .and_modify(|prev| *prev = (*prev).max(ts_ms))
                                .or_insert(ts_ms);
                        } else if is_open_chat {
                            open_read_chats.insert(chat_jid);
                        } else {
                            let _ = store.bump_chat_unread(&chat_jid, ts_ms);
                        }
                    }
                    PreparedBatchItem::Status {
                        sender_jid,
                        is_from_me,
                        push_name,
                        verified_biz_name,
                        mut new_status,
                    } => {
                        let status_id = new_status.id.clone();
                        if matches!(
                            early_events.take_receipt("status@broadcast", &status_id),
                            Some((_, true))
                        ) {
                            new_status.is_viewed = true;
                        }
                        if !store.save_status(&new_status).unwrap_or(false) {
                            continue;
                        }
                        changed_statuses = true;
                        if !is_from_me {
                            if !push_name.is_empty() {
                                let _ = store.upsert_push_name(&sender_jid, &push_name);
                            }
                            if let Some(ref biz_name) = verified_biz_name {
                                let _ = store.upsert_verified_name(&sender_jid, biz_name);
                            }
                            new_status_senders.push(sender_jid);
                        }
                    }
                    PreparedBatchItem::StatusRevoke { target_id } => {
                        let old_media = store.get_status_media_proto(&target_id);
                        if store.revoke_status(&target_id).unwrap_or(false) {
                            changed_statuses = true;
                            if let Some((media_type, raw_proto)) = old_media {
                                revoked_status_media.push((target_id, media_type, raw_proto));
                            }
                        }
                    }
                }
            }
            for chat_jid in &open_read_chats {
                if let Ok((targets, max_ts, changed)) = store.mark_chat_read_all(chat_jid)
                    && changed
                {
                    open_reads.push((chat_jid.clone(), targets, max_ts));
                }
            }
            for (chat_jid, through_ts) in read_through_by_chat {
                if !open_read_chats.contains(&chat_jid) {
                    let _ = store.mark_read_through(&chat_jid, through_ts);
                }
            }
            let mut notifications = Vec::new();
            for (chat_jid, (msg_id, sender_jid, push_name, raw_body)) in notify_by_chat {
                let (muted, archived, display_name, contact_saved) =
                    store.get_chat_notification_info(&chat_jid);
                if muted || archived {
                    continue;
                }
                let title =
                    crate::screens::contact_display_title(&chat_jid, &display_name, contact_saved);
                let body = if chat_jid.ends_with("@g.us") {
                    let sender_label = store
                        .get_sender_display_name(&sender_jid)
                        .or_else(|| (!push_name.is_empty()).then_some(push_name))
                        .unwrap_or_else(|| crate::screens::jid_phone(&sender_jid));
                    if sender_label.is_empty() {
                        raw_body
                    } else {
                        format!("{sender_label}: {raw_body}")
                    }
                } else {
                    raw_body
                };
                let avatar_uri = super::avatars::avatar_uri(&chat_jid);
                notifications.push((chat_jid, msg_id, title, body, avatar_uri));
            }
            (
                changed_chats,
                changed_statuses,
                open_chat_added,
                open_chat_mutated,
                upgraded_media,
                open_reads,
                typing_clears,
                new_status_senders,
                revoked_status_media,
                notifications,
            )
        }) else {
            return;
        };

        for (chat_jid, msg_id, title, body, avatar_uri) in notifications {
            crate::notifications::show_message(
                &chat_jid,
                &msg_id,
                &title,
                &body,
                avatar_uri.as_deref(),
            );
        }

        for (parent_id, old_media) in upgraded_media {
            if let Some((old_type, old_raw)) = old_media {
                media::remove_cached_media_for_proto(&parent_id, &old_type, &old_raw);
            }
            self.media.invalidate(&parent_id);
        }
        for (status_id, media_type, raw_proto) in revoked_status_media {
            media::remove_cached_media_for_proto(&status_id, &media_type, &raw_proto);
            self.media.invalidate(&status_id);
        }
        if !new_status_senders.is_empty() {
            self.avatars.enqueue_stale(new_status_senders);
            self.pump_avatars();
        }

        let mut typing_changed = false;
        for (chat_jid, sender_jid) in typing_clears {
            if self.clear_sender_typing(&chat_jid, &sender_jid) {
                typing_changed = true;
            }
        }
        for (chat_jid, targets, max_ts) in open_reads {
            self.spawn_mark_as_read(&chat_jid, targets);
            self.queue_read_sync(&chat_jid, max_ts);
        }

        if typing_changed {
            self.emit(BackendEvent::ChatPresenceChanged(self.build_typing_snapshot()));
        }

        if changed_statuses {
            self.statuses_dirty = true;
        }
        if changed_chats {
            self.chats_dirty = true;
            if open_chat_added > 0 || open_chat_mutated {
                if open_chat_added > 0
                    && let Some(ref mut open) = self.open_chat
                {
                    open.loaded_limit = open.loaded_limit.saturating_add(open_chat_added);
                }
                self.emit_open_chat_refresh();
            }
        }
    }

    async fn handle_receipt(&mut self, receipt: &whatsapp_rust::types::events::Receipt) {
        use whatsapp_rust::wacore::types::presence::ReceiptType;
        if receipt.source.chat.is_status_broadcast() {
            let is_read_or_played = matches!(
                receipt.r#type,
                ReceiptType::Read
                    | ReceiptType::Played
                    | ReceiptType::ReadSelf
                    | ReceiptType::PlayedSelf
            );
            if !is_read_or_played {
                return;
            }
            let explicit_self = matches!(
                receipt.r#type,
                ReceiptType::ReadSelf | ReceiptType::PlayedSelf
            );
            let viewer_jid = if explicit_self {
                String::new()
            } else {
                self.resolve_jid_async(&receipt.source.sender, receipt.source.sender_alt.as_ref())
                    .await
            };
            let is_self_viewed = explicit_self
                || receipt.source.is_from_me
                || (!viewer_jid.is_empty() && self.is_own_jid(&viewer_jid));
            if is_self_viewed {
                if let Some(ref store) = self.store {
                    let (any_updated, missing_ids) = store
                        .in_transaction(|store| {
                            let mut updated = false;
                            let mut missing = Vec::new();
                            for msg_id in &receipt.message_ids {
                                let id = msg_id.to_string();
                                if store.mark_status_viewed(&id).unwrap_or(false) {
                                    updated = true;
                                } else if !store.is_status_id(&id) {
                                    missing.push(id);
                                }
                            }
                            (updated, missing)
                        })
                        .unwrap_or((false, Vec::new()));
                    for id in missing_ids {
                        self.early_events
                            .wait_receipt("status@broadcast", &id, true, true);
                    }
                    if any_updated {
                        self.statuses_dirty = true;
                    }
                    tracing::debug!(
                        receipt_type = ?receipt.r#type,
                        is_from_me = receipt.source.is_from_me,
                        count = receipt.message_ids.len(),
                        updated = any_updated,
                        "Processed status viewed receipt"
                    );
                }
            } else if !viewer_jid.is_empty()
                && let Some(ref store) = self.store
            {
                let any_updated = store
                    .in_transaction(|store| {
                        let mut updated = false;
                        for msg_id in &receipt.message_ids {
                            let id = msg_id.to_string();
                            if store.record_status_view(&id, &viewer_jid).unwrap_or(false) {
                                updated = true;
                            }
                        }
                        updated
                    })
                    .unwrap_or(false);
                if any_updated {
                    self.statuses_dirty = true;
                }
                tracing::debug!(
                    receipt_type = ?receipt.r#type,
                    is_from_me = receipt.source.is_from_me,
                    count = receipt.message_ids.len(),
                    updated = any_updated,
                    "Processed status viewer receipt"
                );
            }
            return;
        }
        let chat_alt = receipt
            .source
            .recipient_alt
            .as_ref()
            .or(receipt.source.sender_alt.as_ref());
        let chat_jid = self.resolve_jid_async(&receipt.source.chat, chat_alt).await;

        match receipt.r#type {
            ReceiptType::ReadSelf | ReceiptType::PlayedSelf => {
                let is_played = matches!(receipt.r#type, ReceiptType::PlayedSelf);
                let through_ms = receipt.timestamp.as_millis();
                let mut status_updated = false;
                let mut audio_updated = false;
                if let Some(ref store) = self.store {
                    let _ = store.mark_read_through(&chat_jid, through_ms);
                    for msg_id in &receipt.message_ids {
                        let id = msg_id.to_string();
                        if store.mark_status_viewed(&id).unwrap_or(false) {
                            status_updated = true;
                        }
                        if is_played && store.mark_message_played(&id).unwrap_or(false) {
                            audio_updated = true;
                        }
                    }
                }
                if status_updated {
                    self.statuses_dirty = true;
                }
                if audio_updated
                    && self
                        .open_chat
                        .as_ref()
                        .is_some_and(|open| self.lid_dir.canonical_str(&open.jid) == chat_jid)
                {
                    self.open_chat_dirty = true;
                }
                self.pending_read_sync.remove(&chat_jid);
                self.chats_dirty = true;
            }
            ReceiptType::Delivered | ReceiptType::Read | ReceiptType::Played => {
                let is_played = matches!(receipt.r#type, ReceiptType::Played);
                let is_read = matches!(receipt.r#type, ReceiptType::Read | ReceiptType::Played);
                let is_delivered = is_read || matches!(receipt.r#type, ReceiptType::Delivered);
                if chat_jid.ends_with("@g.us") {
                    let recipient_jid = self
                        .resolve_jid_async(&receipt.source.sender, receipt.source.sender_alt.as_ref())
                        .await;
                    if recipient_jid.is_empty() || self.is_own_jid(&recipient_jid) {
                        return;
                    }
                    let (any_updated, needs_meta) = if let Some(ref store) = self.store {
                        store
                            .in_transaction(|store| {
                                let mut any_updated = false;
                                for msg_id in &receipt.message_ids {
                                    let id = msg_id.to_string();
                                    if store
                                        .record_group_receipt(
                                            &chat_jid,
                                            &id,
                                            &recipient_jid,
                                            is_delivered,
                                            is_read,
                                        )
                                        .unwrap_or(false)
                                    {
                                        any_updated = true;
                                    }
                                    if is_played && store.mark_message_played(&id).unwrap_or(false) {
                                        any_updated = true;
                                    }
                                }
                                let needs_meta =
                                    store.get_chat_participant_count(&chat_jid).is_none();
                                (any_updated, needs_meta)
                            })
                            .unwrap_or((false, false))
                    } else {
                        (false, false)
                    };
                    if needs_meta {
                        self.request_group_metadata(&chat_jid);
                    }
                    if any_updated {
                        self.chats_dirty = true;
                        let is_open = self
                            .open_chat
                            .as_ref()
                            .is_some_and(|open| self.lid_dir.canonical_str(&open.jid) == chat_jid);
                        if is_open {
                            self.open_chat_dirty = true;
                        }
                    }
                    return;
                }
                let Some(ref store) = self.store else {
                    return;
                };
                let early_events = &mut self.early_events;
                let any_updated = store
                    .in_transaction(|store| {
                        let mut any_updated = false;
                        for msg_id in &receipt.message_ids {
                            let id = msg_id.to_string();
                            match store.mark_message_receipt(&id, is_delivered, is_read) {
                                Ok(ReceiptUpdate::Updated) => any_updated = true,
                                Ok(ReceiptUpdate::NotFound) => early_events.wait_receipt(
                                    &chat_jid,
                                    &id,
                                    is_delivered,
                                    is_read,
                                ),
                                Ok(ReceiptUpdate::Unchanged) | Err(_) => {}
                            }
                            if is_played && store.mark_message_played(&id).unwrap_or(false) {
                                any_updated = true;
                            }
                        }
                        any_updated
                    })
                    .unwrap_or(false);
                if any_updated {
                    self.chats_dirty = true;
                    let is_open = self
                        .open_chat
                        .as_ref()
                        .is_some_and(|open| self.lid_dir.canonical_str(&open.jid) == chat_jid);
                    if is_open {
                        self.open_chat_dirty = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn flush_dirty_ui(&mut self) {
        if self.chats_dirty {
            self.chats_dirty = false;
            if let Some(ref store) = self.store {
                self.emit(BackendEvent::ChatsUpdated(store.get_chat_list()));
                self.emit(BackendEvent::ArchivedChatsUpdated(
                    store.get_archived_chat_list(),
                ));
            }
        }
        if self.open_chat_dirty {
            self.open_chat_dirty = false;
            self.emit_open_chat_refresh();
        }
        if self.statuses_dirty {
            self.statuses_dirty = false;
            if let Some(ref store) = self.store {
                let now_ms = chrono::Utc::now().timestamp_millis();
                self.emit(BackendEvent::StatusesUpdated(
                    store.get_active_status_groups(now_ms),
                ));
            }
        }
    }

    fn pump_history_decode(&mut self) {
        if self.history_decode_in_flight || !self.pending_history_chunks.is_empty() {
            return;
        }
        let Some(lazy) = self.pending_raw_history_syncs.pop_front() else {
            return;
        };
        self.history_decode_in_flight = true;
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::task::spawn_blocking(move || {
            let chunk = parse_history_sync_lazy(&lazy);
            drop(lazy);
            let _ = cmd_tx.send(Command::HistoryChunkDecoded { session, chunk });
        });
    }

    fn process_next_history_batch(&mut self) {
        let own_pn = self.own_jid_str();
        let own_lid = self.own_lid_str();
        let open_chat_jid = self.open_chat.as_ref().map(|open| open.jid.clone());
        let Some(ref store) = self.store else {
            return;
        };
        let Some(pending) = self.pending_history_chunks.front_mut() else {
            return;
        };
        let lid_dir = &mut self.lid_dir;
        let early_events = &mut self.early_events;
        let on_demand = pending.on_demand;

        let Ok((
            batch_learned,
            batch_pushnames,
            batch_saved_messages,
            batch_saved_statuses,
            revoked_status_media,
            batch_status_senders,
            batch_open_chat_affected,
            batch_open_conv_saved,
            batch_on_demand_outcomes,
            upgraded_media,
        )) = store.in_transaction(|store| {
            let mut learned = 0usize;
            let mut saved_pushnames = 0usize;
            let mut saved_statuses = 0usize;
            let mut revoked_status_media: Vec<(String, String, Vec<u8>)> = Vec::new();
            let mut status_senders: Vec<String> = Vec::new();

            if !pending.header_applied {
                pending.header_applied = true;
                for (lid, pn) in std::mem::take(&mut pending.lid_pairs) {
                    if lid_dir.learn_pair(store, early_events, &lid, &pn).is_some() {
                        learned += 1;
                    }
                }
                for (raw_jid, push_name) in std::mem::take(&mut pending.pushnames) {
                    let canonical = lid_dir.canonical_str(&raw_jid);
                    if store.upsert_push_name(&canonical, &push_name).is_ok() {
                        saved_pushnames += 1;
                    }
                }
                for status in std::mem::take(&mut pending.status_updates) {
                    let is_from_me = status.is_from_me
                        || (!status.raw_sender.is_empty()
                            && (own_pn.as_deref() == Some(status.raw_sender.as_str())
                                || own_lid.as_deref() == Some(status.raw_sender.as_str())));
                    let sender_jid = if is_from_me {
                        "me".to_string()
                    } else {
                        lid_dir.canonical_str(&status.raw_sender)
                    };
                    if !is_from_me && sender_jid.is_empty() {
                        continue;
                    }
                    let status_id = status.id.clone();
                    let early_viewed = matches!(
                        early_events.take_receipt("status@broadcast", &status_id),
                        Some((_, true))
                    );
                    let saved = store
                        .save_status(&NewStatus {
                            id: status.id,
                            sender_jid: sender_jid.clone(),
                            is_from_me,
                            text_content: status.text_content,
                            media_type: status.kind.as_str().to_string(),
                            bg_argb: status.bg_argb,
                            timestamp: status.timestamp_ms,
                            push_name: status.push_name.clone(),
                            raw_proto: status.raw_proto,
                            is_viewed: status.is_viewed || early_viewed,
                            is_reshared: status.is_reshared,
                            receipt_sender_jid: (!is_from_me && !status.raw_sender.is_empty())
                                .then(|| normalize_bare_jid(&status.raw_sender)),
                            mentioned_jids: status.mentioned_jids,
                        })
                        .unwrap_or(false);
                    for raw_viewer in status.viewers {
                        let canon = lid_dir.canonical_str(&raw_viewer);
                        if !canon.is_empty()
                            && own_pn.as_deref() != Some(canon.as_str())
                            && own_lid.as_deref() != Some(canon.as_str())
                            && store.record_status_view(&status_id, &canon).unwrap_or(false)
                        {
                            saved_statuses += 1;
                        }
                    }
                    if saved {
                        saved_statuses += 1;
                        if !is_from_me {
                            if !status.push_name.is_empty() {
                                let _ = store.upsert_push_name(&sender_jid, &status.push_name);
                            }
                            if let Some(ref biz_name) = status.verified_biz_name {
                                let _ = store.upsert_verified_name(&sender_jid, biz_name);
                            }
                            status_senders.push(sender_jid);
                        }
                    }
                }
                for target_id in std::mem::take(&mut pending.status_revokes) {
                    let old_media = store.get_status_media_proto(&target_id);
                    if store.revoke_status(&target_id).unwrap_or(false)
                        && let Some((media_type, raw_proto)) = old_media
                    {
                        revoked_status_media.push((target_id, media_type, raw_proto));
                    }
                }
            }

            let open_canonical = open_chat_jid
                .as_deref()
                .map(|jid| lid_dir.canonical_str(jid));

            let mut saved_messages = 0usize;
            let mut open_chat_affected = false;
            let mut open_conv_saved: i64 = 0;
            let mut on_demand_outcomes: Vec<(String, usize)> = Vec::new();
            let mut upgraded_media: Vec<(String, Option<(String, Vec<u8>)>)> = Vec::new();
            let mut batch_convs = 0usize;
            let mut batch_msgs = 0usize;

            while batch_convs < HISTORY_BATCH_CONV_LIMIT && batch_msgs < HISTORY_BATCH_MESSAGE_LIMIT {
                let Some(conv) = pending.conversations.front_mut() else {
                    break;
                };

                let chat_jid = lid_dir.canonical_str(&conv.raw_jid);
                let chat_known = *conv
                    .chat_known
                    .get_or_insert_with(|| store.chat_exists(&chat_jid));
                let is_open_conv = open_canonical.as_deref() == Some(chat_jid.as_str());

                if !conv.metadata_applied {
                    conv.metadata_applied = true;
                    if !conv.name.is_empty()
                        || conv.pinned
                        || conv.archived
                        || conv.muted
                        || conv.last_msg_time_ms > 0
                    {
                        let _ = store.upsert_chat(
                            &NewChat {
                                jid: chat_jid.clone(),
                                name: conv.name.clone(),
                                muted: conv.muted,
                                pinned: conv.pinned,
                                last_message_time: conv.last_msg_time_ms,
                                archived: conv.archived,
                            },
                            false,
                        );
                    }
                    if conv.archived {
                        let _ = store.set_chat_archived(&chat_jid, true);
                    }
                }

                let remaining_msgs = HISTORY_BATCH_MESSAGE_LIMIT.saturating_sub(batch_msgs);
                for _ in 0..remaining_msgs {
                    let Some(msg) = conv.messages.pop_front() else {
                        break;
                    };
                    batch_msgs += 1;
                    conv.newest_ms = conv.newest_ms.max(msg.timestamp_ms);
                    let sender_jid = lid_dir.canonical_str(&msg.raw_sender);
                    if let Some(ref biz_name) = msg.verified_biz_name {
                        let _ = store.set_chat_name(&chat_jid, biz_name, false);
                        let target_jid = if !msg.is_from_me && !sender_jid.is_empty() {
                            sender_jid.as_str()
                        } else if !chat_jid.ends_with("@g.us") {
                            chat_jid.as_str()
                        } else {
                            ""
                        };
                        if !target_jid.is_empty() {
                            let _ = store.upsert_verified_name(target_jid, biz_name);
                        }
                    }
                    if !msg.is_from_me && !msg.push_name.is_empty() {
                        let _ = store.upsert_push_name(&sender_jid, &msg.push_name);
                    }
                    let early = early_events.take_receipt(&chat_jid, &msg.id);
                    let kind_str = msg.kind.as_str().to_string();
                    let msg_id = msg.id.clone();
                    let (quoted_message_id, quoted_sender_jid, quoted_text, quoted_media_type) =
                        if let Some(q) = msg.quoted {
                            let canonical = if q.raw_sender.is_empty() {
                                None
                            } else {
                                let resolved = lid_dir.canonical_str(&q.raw_sender);
                                if own_pn.as_deref() == Some(resolved.as_str())
                                    || own_lid.as_deref() == Some(resolved.as_str())
                                {
                                    Some("me".to_string())
                                } else {
                                    Some(resolved)
                                }
                            };
                            (
                                (!q.message_id.is_empty()).then_some(q.message_id),
                                canonical,
                                q.text_content,
                                Some(q.kind.as_str().to_string()),
                            )
                        } else {
                            (None, None, None, None)
                        };
                    let new_msg = NewMessage {
                        id: msg.id,
                        chat_jid: chat_jid.clone(),
                        sender_jid,
                        is_from_me: msg.is_from_me,
                        is_delivered: msg.is_delivered,
                        is_read: msg.is_read,
                        is_played: msg.is_played,
                        text_content: msg.text_content,
                        message_type: kind_str.clone(),
                        media_type: kind_str,
                        timestamp: msg.timestamp_ms,
                        push_name: msg.push_name,
                        edited_at: msg.edited_at,
                        raw_proto: msg.raw_proto,
                        quoted_message_id,
                        quoted_sender_jid,
                        quoted_text,
                        quoted_media_type,
                        mentioned_jids: msg.mentioned_jids,
                    };
                    if store.save_message(&new_msg, early).unwrap_or(false) {
                        saved_messages += 1;
                        conv.conv_saved += 1;
                        if let Some((hd_raw_proto, hd_caption)) =
                            early_events.take_hd_upgrade(&chat_jid, &msg_id)
                            && store
                                .upgrade_message_media_proto(
                                    &chat_jid,
                                    &msg_id,
                                    &hd_raw_proto,
                                    hd_caption.as_deref(),
                                )
                                .unwrap_or(false)
                        {
                            let old = new_msg
                                .raw_proto
                                .map(|raw| (new_msg.media_type.clone(), raw));
                            upgraded_media.push((msg_id.clone(), old));
                        }
                        if is_open_conv {
                            open_chat_affected = true;
                        }
                    }
                    if new_msg.is_from_me && chat_jid.ends_with("@g.us") {
                        let mut any_receipt_changed = false;
                        for (r_user, delivered, read) in &msg.user_receipts {
                            let canon = lid_dir.canonical_str(r_user);
                            if canon.is_empty()
                                || own_pn.as_deref() == Some(canon.as_str())
                                || own_lid.as_deref() == Some(canon.as_str())
                            {
                                continue;
                            }
                            if store
                                .record_group_receipt_raw(&msg_id, &canon, *delivered, *read)
                                .unwrap_or(false)
                            {
                                any_receipt_changed = true;
                            }
                        }
                        if any_receipt_changed
                            && store
                                .recompute_group_receipt_for_message(&chat_jid, &msg_id)
                                .unwrap_or(false)
                            && is_open_conv
                        {
                            open_chat_affected = true;
                        }
                    }
                    for (r_sender, r_emoji, r_ts) in msg.reactions {
                        let canon = if r_sender == "me" {
                            r_sender
                        } else {
                            lid_dir.canonical_str(&r_sender)
                        };
                        if store
                            .apply_reaction(&msg_id, &canon, &r_emoji, r_ts)
                            .unwrap_or(false)
                            && is_open_conv
                        {
                            open_chat_affected = true;
                        }
                    }
                }

                if !conv.messages.is_empty() {
                    break;
                }

                let Some(conv) = pending.conversations.pop_front() else {
                    break;
                };
                batch_convs += 1;

                for upgrade in conv.hd_upgrades {
                    let old_media = store.get_message_media_proto(&upgrade.parent_id);
                    match store.upgrade_message_media_proto(
                        &chat_jid,
                        &upgrade.parent_id,
                        &upgrade.raw_proto,
                        upgrade.caption.as_deref(),
                    ) {
                        Ok(true) => {
                            upgraded_media.push((upgrade.parent_id, old_media));
                            if is_open_conv {
                                open_chat_affected = true;
                            }
                        }
                        Ok(false) => {
                            early_events.wait_hd_upgrade(
                                &chat_jid,
                                &upgrade.parent_id,
                                upgrade.raw_proto,
                                upgrade.caption,
                            );
                        }
                        Err(_) => {}
                    }
                }

                for (m_sender, mutation) in conv.mutations {
                    let canon = if m_sender == "me" {
                        m_sender
                    } else {
                        lid_dir.canonical_str(&m_sender)
                    };
                    if apply_mutation(store, &chat_jid, &canon, mutation) && is_open_conv {
                        open_chat_affected = true;
                    }
                }

                if on_demand {
                    on_demand_outcomes.push((chat_jid.clone(), conv.conv_saved));
                    if is_open_conv && conv.conv_saved > 0 {
                        open_conv_saved = open_conv_saved.saturating_add(conv.conv_saved as i64);
                    }
                }

                if !on_demand || !chat_known {
                    match conv.unread_count {
                        Some(0) => {
                            let through = conv.read_through_hint_ms.max(conv.newest_ms);
                            let _ = store.mark_read_through(&chat_jid, through);
                        }
                        Some(unread) => {
                            let local = store.history_unread(&chat_jid, i64::from(unread));
                            let _ = store.set_chat_unread_max(&chat_jid, local);
                        }
                        None => {}
                    }
                }
            }
            (
                learned,
                saved_pushnames,
                saved_messages,
                saved_statuses,
                revoked_status_media,
                status_senders,
                open_chat_affected,
                open_conv_saved,
                on_demand_outcomes,
                upgraded_media,
            )
        }) else {
            self.pending_history_chunks.pop_front();
            self.pump_history_decode();
            return;
        };

        let batch_revoked_statuses = !revoked_status_media.is_empty();
        pending.learned += batch_learned;
        pending.saved_pushnames += batch_pushnames;
        pending.saved_messages += batch_saved_messages;
        pending.saved_statuses += batch_saved_statuses;
        pending.revoked_statuses |= batch_revoked_statuses;
        pending.status_senders.extend(batch_status_senders);
        pending.open_chat_affected |= batch_open_chat_affected;
        pending.open_conv_saved = pending.open_conv_saved.saturating_add(batch_open_conv_saved);
        pending.on_demand_outcomes.extend(batch_on_demand_outcomes);
        let chunk_done = pending.conversations.is_empty();

        for (parent_id, old_media) in upgraded_media {
            if let Some((old_type, old_raw)) = old_media {
                media::remove_cached_media_for_proto(&parent_id, &old_type, &old_raw);
            }
            self.media.invalidate(&parent_id);
        }
        for (status_id, media_type, raw_proto) in revoked_status_media {
            media::remove_cached_media_for_proto(&status_id, &media_type, &raw_proto);
            self.media.invalidate(&status_id);
        }
        if batch_saved_statuses > 0
            || batch_revoked_statuses
            || batch_learned > 0
            || batch_pushnames > 0
        {
            self.statuses_dirty = true;
        }

        if !chunk_done {
            if batch_open_chat_affected {
                self.emit_open_chat_refresh();
            }
            return;
        }

        let Some(done) = self.pending_history_chunks.pop_front() else {
            return;
        };
        let chats = self
            .store
            .as_ref()
            .map(Store::get_chat_list)
            .unwrap_or_default();
        let archived = self
            .store
            .as_ref()
            .map(Store::get_archived_chat_list)
            .unwrap_or_default();
        let mut chat_jids: Vec<String> = chats.iter().map(|c| c.jid.clone()).collect();
        chat_jids.extend(done.status_senders);

        if done.skipped_conversations > 0 {
            tracing::warn!(
                sync_type = done.sync_type,
                on_demand = done.on_demand,
                skipped_conversations = done.skipped_conversations,
                "Skipped undecodable conversations in history sync chunk"
            );
        }
        tracing::info!(
            sync_type = done.sync_type,
            lid_mappings = done.learned,
            pushnames = done.saved_pushnames,
            messages = done.saved_messages,
            statuses = done.saved_statuses,
            "Applied history sync chunk"
        );
        if self.awaiting_initial_history {
            if done.saved_messages > 0 || is_initial_messages_sync(done.sync_type) {
                self.awaiting_initial_history = false;
                if !chats.is_empty() || !archived.is_empty() {
                    self.emit(BackendEvent::ChatsUpdated(chats));
                    self.emit(BackendEvent::ArchivedChatsUpdated(archived));
                    self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connected));
                }
            }
        } else if !chats.is_empty() || !archived.is_empty() {
            self.emit(BackendEvent::ChatsUpdated(chats));
            self.emit(BackendEvent::ArchivedChatsUpdated(archived));
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connected));
        }

        let mut open_chat_affected = done.open_chat_affected;
        if done.on_demand {
            if done.open_conv_saved > 0
                && let Some(ref mut open) = self.open_chat
            {
                open.loaded_limit = open.loaded_limit.saturating_add(done.open_conv_saved);
            }
            if done.on_demand_outcomes.is_empty() {
                if done.skipped_conversations > 0 {
                    tracing::warn!(
                        sync_type = done.sync_type,
                        skipped_conversations = done.skipped_conversations,
                        "On-demand history sync finished with skipped conversations; keeping chats unexhausted"
                    );
                }
                self.on_demand_in_flight.clear();
                open_chat_affected = true;
            } else {
                for (chat_jid, conv_saved) in done.on_demand_outcomes {
                    self.on_demand_in_flight.remove(&chat_jid);
                    if conv_saved == 0 {
                        self.on_demand_exhausted.insert(chat_jid);
                    }
                    open_chat_affected = true;
                }
            }
        }
        if open_chat_affected || done.learned > 0 || done.saved_pushnames > 0 {
            self.emit_open_chat_refresh();
        }
        if !chat_jids.is_empty() {
            self.avatars.enqueue_stale(chat_jids);
            self.pump_avatars();
        }
        self.pump_history_decode();
    }

    fn own_jid_str(&self) -> Option<String> {
        self.client
            .as_ref()
            .and_then(|c| c.pn())
            .map(|j| normalize_bare_jid(&j.to_non_ad().to_string()))
    }

    fn own_lid_str(&self) -> Option<String> {
        self.client
            .as_ref()
            .and_then(|c| c.lid())
            .map(|j| normalize_bare_jid(&j.to_non_ad().to_string()))
    }

    fn is_own_jid(&self, jid: &str) -> bool {
        self.own_jid_str().as_deref() == Some(jid) || self.own_lid_str().as_deref() == Some(jid)
    }

    fn is_message_in_open_chat(&self, message_id: &str) -> bool {
        let Some(ref open) = self.open_chat else {
            return false;
        };
        let Some(ref store) = self.store else {
            return false;
        };
        let Some(msg_chat) = store.message_chat_jid(message_id) else {
            return false;
        };
        self.lid_dir.canonical_str(&open.jid) == self.lid_dir.canonical_str(&msg_chat)
    }

    fn normalize_quoted_sender(&self, canonical_sender: &str) -> Option<String> {
        if canonical_sender.is_empty() {
            None
        } else if self.is_own_jid(canonical_sender) {
            Some("me".to_string())
        } else {
            Some(canonical_sender.to_string())
        }
    }

    fn request_business_info(&mut self, jids: Vec<String>) {
        if !self.connected || jids.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let mut parsed_pairs: Vec<(String, Jid)> = Vec::new();
        for raw in jids {
            if raw.ends_with("@g.us")
                || raw.ends_with("@newsletter")
                || raw.ends_with("@broadcast")
                || raw.ends_with("@status")
                || self.business_info_in_flight.contains(&raw)
                || self.business_info_fetched.contains(&raw)
            {
                continue;
            }
            if let Ok(parsed) = raw.parse::<Jid>()
                && (parsed.is_pn() || parsed.is_lid())
            {
                self.business_info_in_flight.insert(raw.clone());
                parsed_pairs.push((raw, parsed));
            }
        }
        if parsed_pairs.is_empty() {
            return;
        }
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            for chunk in parsed_pairs.chunks(25) {
                let query_jids: Vec<Jid> = chunk.iter().map(|(_, jid)| jid.clone()).collect();
                let mut by_jid: HashMap<String, Option<String>> =
                    chunk.iter().map(|(raw, _)| (raw.clone(), None)).collect();
                match client.contacts().get_user_info(&query_jids).await {
                    Ok(info_map) => {
                        for (ret_jid, user_info) in info_map {
                            let key = normalize_bare_jid(&ret_jid.to_string());
                            let biz = user_info
                                .verified_name
                                .and_then(|v| v.name)
                                .filter(|n| !n.is_empty());
                            if let Some(slot) = by_jid.get_mut(&key) {
                                if biz.is_some() {
                                    *slot = biz;
                                }
                            } else if biz.is_some() {
                                by_jid.insert(key, biz);
                            }
                        }
                    }
                    Err(err) => {
                        let summary = protocol_summary(&err.to_string());
                        tracing::debug!(reason = %summary, "Business contact info fetch failed");
                    }
                }
                let updates: Vec<(String, Option<String>)> = by_jid.into_iter().collect();
                if cmd_tx
                    .send(Command::UserInfoFetched { session, updates })
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    fn request_group_metadata(&mut self, group_jid: &str) {
        if !self.connected
            || !group_jid.ends_with("@g.us")
            || self.group_meta_in_flight.contains(group_jid)
            || self.group_meta_fetched.contains(group_jid)
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Ok(parsed_jid) = group_jid.parse::<Jid>() else {
            return;
        };
        let jid = group_jid.to_string();
        self.group_meta_in_flight.insert(jid.clone());
        let own_pn = self.own_jid_str();
        let own_lid = self.own_lid_str();
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            use whatsapp_rust::wacore::iq::groups::ParticipantType;
            let (participant_count, admins_only) = match client.groups().fetch_metadata(&parsed_jid).await {
                Ok(meta) => {
                    let count = meta
                        .participant_count
                        .map(i64::from)
                        .unwrap_or(0)
                        .max(meta.participants.len() as i64);
                    let is_own_admin = meta.participants.iter().any(|p| {
                        if !matches!(
                            p.participant_type,
                            ParticipantType::Admin | ParticipantType::SuperAdmin
                        ) {
                            return false;
                        }
                        let candidates = [
                            Some(normalize_bare_jid(&p.jid.to_non_ad().to_string())),
                            p.phone_number
                                .as_ref()
                                .map(|j| normalize_bare_jid(&j.to_non_ad().to_string())),
                            p.lid
                                .as_ref()
                                .map(|j| normalize_bare_jid(&j.to_non_ad().to_string())),
                        ];
                        candidates.into_iter().flatten().any(|cand| {
                            own_pn.as_deref() == Some(cand.as_str())
                                || own_lid.as_deref() == Some(cand.as_str())
                        })
                    });
                    (
                        (count > 0).then_some(count),
                        Some(meta.is_announcement && !is_own_admin),
                    )
                }
                Err(err) => {
                    let summary = protocol_summary(&err.to_string());
                    tracing::debug!(reason = %summary, "Group metadata fetch failed");
                    (None, None)
                }
            };
            let _ = cmd_tx.send(Command::GroupMetadataFetched {
                session,
                jid,
                participant_count,
                admins_only,
            });
        });
    }

    fn pump_avatars(&mut self) {
        if !self.connected {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        while let Some(jid) = self.avatars.pop_next(MAX_CONCURRENT_AVATARS) {
            if avatars::avatar_is_fresh(&jid) {
                self.avatars.finish(&jid, AvatarOutcome::Unchanged);
                if self.own_jid_str().as_deref() == Some(jid.as_str()) {
                    self.emit(BackendEvent::ProfilePictureUpdated(avatars::avatar_uri(&jid)));
                }
                continue;
            }
            let client = Arc::clone(&client);
            let http = self.http_client.clone();
            let session = self.session_gen;
            let cmd_tx = self.cmd_tx.clone();
            tokio::spawn(async move {
                let outcome = avatars::fetch_avatar_to_cache(&client, &http, &jid).await;
                let _ = cmd_tx.send(Command::AvatarFetched {
                    session,
                    jid,
                    outcome,
                });
            });
        }
    }

    fn compute_older_available(&self, store: &Store, jid: &str, messages: &[MessageItem]) -> bool {
        let local_older = messages
            .first()
            .is_some_and(|oldest| store.has_messages_before(jid, oldest.timestamp, &oldest.id));
        let can_fetch_remote =
            self.connected && !messages.is_empty() && !self.on_demand_exhausted.contains(jid);
        local_older || can_fetch_remote
    }

    fn enqueue_group_sender_avatars(&mut self, senders: Vec<String>) {
        if senders.is_empty() {
            return;
        }
        self.avatars.enqueue_stale(senders);
        self.pump_avatars();
    }

    fn enqueue_sticker_ids(&mut self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        for id in ids {
            self.stickers.enqueue(&id);
        }
        self.pump_stickers();
    }

    fn pump_stickers(&mut self) {
        if !self.connected {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        while let Some(message_id) = self.stickers.pop_next(MAX_CONCURRENT_STICKERS) {
            let Some(raw_proto) = self
                .store
                .as_ref()
                .and_then(|s| s.get_message_raw_proto(&message_id))
            else {
                self.stickers.finish(&message_id, StickerOutcome::Unsupported);
                continue;
            };
            let client = Arc::clone(&client);
            let session = self.session_gen;
            let cmd_tx = self.cmd_tx.clone();
            tokio::spawn(async move {
                let outcome =
                    stickers::fetch_sticker_to_cache(&client, &message_id, &raw_proto).await;
                let _ = cmd_tx.send(Command::StickerFetched {
                    session,
                    message_id,
                    outcome,
                });
            });
        }
    }

    fn stamp_media_downloading(&self, messages: &mut [MessageItem]) {
        for msg in messages {
            if let Some(ref mut att) = msg.media {
                att.downloading = att.uri.is_none() && self.media.is_in_flight(&msg.id);
            }
        }
    }

    fn enqueue_auto_images(&mut self, messages: &[MessageItem]) {
        let mut added = false;
        for msg in messages {
            if !msg.is_deleted
                && msg.media_type == "image"
                && msg
                    .media
                    .as_ref()
                    .is_some_and(|m| !m.is_video && !m.is_view_once && m.uri.is_none())
            {
                self.media.enqueue(&msg.id);
                added = true;
            }
        }
        if added {
            self.pump_media();
        }
    }

    fn pump_media(&mut self) {
        if !self.connected {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        while let Some(message_id) = self.media.pop_next(MAX_CONCURRENT_MEDIA) {
            let Some((media_type, raw_proto)) = self
                .store
                .as_ref()
                .and_then(|s| {
                    s.get_message_media_proto(&message_id)
                        .or_else(|| s.get_status_media_proto(&message_id))
                })
            else {
                self.media.finish(&message_id, MediaOutcome::Unsupported);
                continue;
            };
            let client = Arc::clone(&client);
            let session = self.session_gen;
            let cmd_tx = self.cmd_tx.clone();
            tokio::spawn(async move {
                let outcome =
                    media::fetch_media_to_cache(&client, &message_id, &media_type, &raw_proto)
                        .await;
                let _ = cmd_tx.send(Command::MediaFetched {
                    session,
                    message_id,
                    outcome,
                });
            });
        }
    }

    fn handle_open_chat(&mut self, jid: String, generation: u64) {
        crate::notifications::clear_chat(&jid);
        self.open_chat = Some(OpenChatState {
            jid: jid.clone(),
            generation,
            loaded_limit: INITIAL_MESSAGE_PAGE,
        });
        let Some(ref store) = self.store else {
            return;
        };
        let mut messages = store.get_recent_messages(&jid, INITIAL_MESSAGE_PAGE);
        let senders = collect_group_senders(&jid, &messages);
        let older_available = self.compute_older_available(store, &jid, &messages);
        let sticker_ids: Vec<String> = messages
            .iter()
            .filter(|m| !m.is_deleted && m.media_type == "sticker" && m.sticker_uri.is_none())
            .map(|m| m.id.clone())
            .collect();
        let should_fetch_biz = !jid.ends_with("@g.us")
            && !jid.ends_with("@newsletter")
            && !self.business_info_in_flight.contains(&jid)
            && !self.business_info_fetched.contains(&jid)
            && store.dm_missing_verified_name(&jid);
        let read_update = store
            .mark_chat_read_all(&jid)
            .ok()
            .and_then(|(targets, max_ts, changed)| {
                changed.then(|| {
                    (
                        targets,
                        max_ts,
                        store.get_chat_list(),
                        store.get_archived_chat_list(),
                    )
                })
            });
        self.enqueue_auto_images(&messages);
        self.enqueue_missing_video_hq_thumbs(&jid, &messages);
        self.stamp_media_downloading(&mut messages);
        self.emit(BackendEvent::MessagesLoaded {
            jid: jid.clone(),
            generation,
            messages,
            older_available,
        });

        if let Some((targets, max_ts, chats, archived)) = read_update {
            self.emit(BackendEvent::ChatsUpdated(chats));
            self.emit(BackendEvent::ArchivedChatsUpdated(archived));
            self.spawn_mark_as_read(&jid, targets);
            self.queue_read_sync(&jid, max_ts);
        }
        self.enqueue_group_sender_avatars(senders);
        self.enqueue_sticker_ids(sticker_ids);
        if jid.ends_with("@g.us") {
            self.request_group_metadata(&jid);
        } else if should_fetch_biz {
            self.request_business_info(vec![jid]);
        }
    }

    fn emit_open_chat_refresh(&mut self) {
        let Some(ref store) = self.store else {
            return;
        };
        let (canonical, old_jid, generation, loaded_limit) = {
            let Some(ref mut open) = self.open_chat else {
                return;
            };
            let canonical = self.lid_dir.canonical_str(&open.jid);
            let old_jid = if canonical != open.jid {
                Some(std::mem::replace(&mut open.jid, canonical.clone()))
            } else {
                None
            };
            (canonical, old_jid, open.generation, open.loaded_limit)
        };
        if let Some(old) = old_jid {
            self.emit(BackendEvent::ChatCanonicalized {
                from: old,
                to: canonical.clone(),
            });
        }
        let mut messages = store.get_recent_messages(&canonical, loaded_limit);
        let senders = collect_group_senders(&canonical, &messages);
        let older_available = self.compute_older_available(store, &canonical, &messages);
        let sticker_ids: Vec<String> = messages
            .iter()
            .filter(|m| !m.is_deleted && m.media_type == "sticker" && m.sticker_uri.is_none())
            .map(|m| m.id.clone())
            .collect();
        self.enqueue_auto_images(&messages);
        self.enqueue_missing_video_hq_thumbs(&canonical, &messages);
        self.stamp_media_downloading(&mut messages);
        self.emit(BackendEvent::MessagesUpdated {
            jid: canonical,
            generation,
            messages,
            older_available,
        });
        self.enqueue_group_sender_avatars(senders);
        self.enqueue_sticker_ids(sticker_ids);
    }

    fn enqueue_missing_video_hq_thumbs(&mut self, chat_jid: &str, messages: &[MessageItem]) {
        let mut added = false;
        for msg in messages {
            if msg.is_deleted {
                continue;
            }
            let Some(ref att) = msg.media else {
                continue;
            };
            if !att.is_video || att.is_view_once {
                continue;
            }
            if att.thumb_uri.as_deref().is_some_and(|u| u.ends_with("_hq.jpg")) {
                continue;
            }
            let Some(video_uri) = att.uri.as_deref() else {
                continue;
            };
            let Some(video_path) = media::local_path_from_file_uri(video_uri) else {
                continue;
            };
            let Some(cache_key) = video_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                continue;
            };
            if self.video_hq_thumbs_in_flight.contains(&cache_key)
                || self.video_hq_thumbs_done.contains(&cache_key)
                || self.video_hq_thumbs_pending_keys.contains(&cache_key)
            {
                continue;
            }
            self.video_hq_thumbs_pending_keys.insert(cache_key.clone());
            self.video_hq_thumbs_pending.push_back((
                chat_jid.to_string(),
                cache_key,
                video_path.to_string_lossy().into_owned(),
            ));
            added = true;
        }
        if added {
            self.pump_video_hq_thumbs();
        }
    }

    fn pump_video_hq_thumbs(&mut self) {
        while self.video_hq_thumbs_in_flight.len() < MAX_CONCURRENT_VIDEO_THUMBS {
            let Some((chat, cache_key, video_path)) = self.video_hq_thumbs_pending.pop_front()
            else {
                break;
            };
            self.video_hq_thumbs_pending_keys.remove(&cache_key);
            if self.video_hq_thumbs_in_flight.contains(&cache_key)
                || self.video_hq_thumbs_done.contains(&cache_key)
            {
                continue;
            }
            self.video_hq_thumbs_in_flight.insert(cache_key.clone());
            let session = self.session_gen;
            let cmd_tx = self.cmd_tx.clone();
            let path = PathBuf::from(video_path);
            tokio::task::spawn_blocking(move || {
                let ok = media::extract_video_hq_thumbnail(&cache_key, &path).is_some();
                let _ = cmd_tx.send(Command::VideoThumbReady {
                    session,
                    chat_jid: chat,
                    cache_key,
                    ok,
                });
            });
        }
    }

    fn spawn_mark_as_read(&self, chat_jid: &str, targets: Vec<(String, String)>) {
        if targets.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Ok(chat) = chat_jid.parse::<Jid>() else {
            return;
        };
        let is_group = chat_jid.ends_with("@g.us");
        tokio::spawn(async move {
            if !is_group {
                let refs: Vec<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
                let _ = client.mark_as_read(&chat, None, &refs).await;
                return;
            }
            let mut by_sender: HashMap<String, Vec<String>> = HashMap::new();
            for (id, sender) in targets {
                by_sender.entry(sender).or_default().push(id);
            }
            for (sender, ids) in by_sender {
                let Ok(sender_jid) = sender.parse::<Jid>() else {
                    continue;
                };
                let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                let _ = client.mark_as_read(&chat, Some(&sender_jid), &refs).await;
            }
        });
    }

    fn queue_read_sync(&mut self, chat_jid: &str, through_ms: i64) {
        self.pending_read_sync
            .entry(chat_jid.to_string())
            .and_modify(|ts| *ts = (*ts).max(through_ms))
            .or_insert(through_ms);
        self.flush_read_sync();
    }

    fn flush_read_sync(&mut self) {
        if !self.connected || self.pending_read_sync.is_empty() {
            return;
        }
        let now = Instant::now();
        if !self.read_sync.ready(now) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(chat_jid) = self.pending_read_sync.keys().next().cloned() else {
            return;
        };
        let Some(through) = self.pending_read_sync.remove(&chat_jid) else {
            return;
        };
        let Ok(parsed) = chat_jid.parse::<Jid>() else {
            return;
        };
        if !self.read_sync.start(&chat_jid, through, now) {
            self.pending_read_sync.insert(chat_jid, through);
            return;
        }
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let ok = client
                .chat_actions()
                .mark_chat_as_read(&parsed, true, None)
                .await
                .is_ok();
            let _ = cmd_tx.send(Command::ReadSyncFinished {
                session,
                chat: chat_jid,
                through,
                ok,
            });
        });
    }

    fn handle_load_older(
        &mut self,
        jid: String,
        before_ts: i64,
        before_id: String,
        generation: u64,
    ) {
        let Some(ref store) = self.store else {
            return;
        };
        let mut messages = store.get_messages_before(&jid, before_ts, &before_id, OLDER_MESSAGE_PAGE);
        if messages.is_empty() {
            if self.connected
                && !self.on_demand_in_flight.contains(&jid)
                && !self.on_demand_exhausted.contains(&jid)
                && let Some((oldest_id, oldest_from_me, oldest_ts_ms)) =
                    store.get_oldest_message_anchor(&jid)
                && let Ok(parsed_jid) = jid.parse::<Jid>()
                && let Some(client) = self.client.clone()
            {
                self.on_demand_in_flight.insert(jid.clone());
                let session = self.session_gen;
                let cmd_tx = self.cmd_tx.clone();
                let chat = jid.clone();
                tokio::spawn(async move {
                    let ok = client
                        .fetch_message_history(
                            &parsed_jid,
                            &oldest_id,
                            oldest_from_me,
                            oldest_ts_ms,
                            50,
                        )
                        .await
                        .is_ok();
                    let _ = cmd_tx.send(Command::OnDemandHistoryRequested {
                        session,
                        jid: chat,
                        ok,
                    });
                });
            } else if !self.on_demand_in_flight.contains(&jid) {
                self.emit(BackendEvent::OlderMessagesLoaded {
                    jid,
                    generation,
                    messages: Vec::new(),
                    older_available: false,
                });
            }
            return;
        }
        let senders = collect_group_senders(&jid, &messages);
        let older_available = self.compute_older_available(store, &jid, &messages);
        let sticker_ids: Vec<String> = messages
            .iter()
            .filter(|m| !m.is_deleted && m.media_type == "sticker" && m.sticker_uri.is_none())
            .map(|m| m.id.clone())
            .collect();
        self.enqueue_auto_images(&messages);
        self.enqueue_missing_video_hq_thumbs(&jid, &messages);
        self.stamp_media_downloading(&mut messages);
        if let Some(ref mut open) = self.open_chat
            && open.jid == jid
            && open.generation == generation
        {
            open.loaded_limit = open.loaded_limit.saturating_add(messages.len() as i64);
        }
        self.emit(BackendEvent::OlderMessagesLoaded {
            jid,
            generation,
            messages,
            older_available,
        });
        self.enqueue_group_sender_avatars(senders);
        self.enqueue_sticker_ids(sticker_ids);
    }

    fn handle_jump_to_message(&mut self, jid: String, target_id: String, generation: u64) {
        let Some(ref store) = self.store else {
            tracing::warn!(chat_jid = %jid, target_id = %target_id, "jump skipped: no store");
            return;
        };
        let Some(ref mut open) = self.open_chat else {
            tracing::warn!(chat_jid = %jid, target_id = %target_id, "jump skipped: no open_chat");
            return;
        };
        let canonical = self.lid_dir.canonical_str(&open.jid);
        if open.generation != generation
            || (canonical != jid && open.jid != jid && canonical != self.lid_dir.canonical_str(&jid))
        {
            tracing::warn!(
                request_jid = %jid,
                open_jid = %open.jid,
                canonical = %canonical,
                request_generation = generation,
                open_generation = open.generation,
                target_id = %target_id,
                "jump skipped: generation or jid mismatch"
            );
            return;
        }
        let Some(needed) = store.count_messages_from_target(&canonical, &target_id) else {
            tracing::warn!(
                chat_jid = %canonical,
                target_id = %target_id,
                "jump skipped: target not found in sqlite store"
            );
            return;
        };
        open.loaded_limit = open.loaded_limit.max(needed);
        let loaded_limit = open.loaded_limit;
        let mut messages = store.get_recent_messages(&canonical, loaded_limit);
        let senders = collect_group_senders(&canonical, &messages);
        let older_available = self.compute_older_available(store, &canonical, &messages);
        let sticker_ids: Vec<String> = messages
            .iter()
            .filter(|m| !m.is_deleted && m.media_type == "sticker" && m.sticker_uri.is_none())
            .map(|m| m.id.clone())
            .collect();
        self.enqueue_auto_images(&messages);
        self.stamp_media_downloading(&mut messages);
        tracing::info!(
            chat_jid = %canonical,
            target_id = %target_id,
            needed,
            loaded_limit,
            messages_len = messages.len(),
            "emitting jump to message ready"
        );
        self.emit(BackendEvent::JumpToMessageReady {
            jid: canonical,
            generation,
            target_id,
            messages,
            older_available,
        });
        self.enqueue_group_sender_avatars(senders);
        self.enqueue_sticker_ids(sticker_ids);
    }

    fn handle_reply_to_status(&self, status_id: String, sender_jid: String, text: String) {
        if !self.connected || sender_jid == "me" || sender_jid.is_empty() {
            return;
        }
        let Some(trimmed) = normalize_outgoing_text(&text) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let Ok(parsed_jid) = sender_jid.parse::<Jid>() else {
            return;
        };
        let quote_info = self
            .store
            .as_ref()
            .and_then(|s| s.get_status_quote_info(&status_id));
        let (quoted_text, quoted_media_type, quoted_raw) = quote_info
            .unwrap_or_else(|| (None, "text".to_string(), None));
        let quoted_msg = quoted_raw
            .as_deref()
            .and_then(|bytes| whatsapp_rust::waproto::codec::message_decode(bytes).ok())
            .unwrap_or_else(|| {
                wa::Message::text(quoted_text.as_deref().unwrap_or_default())
            });
        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some(status_id.clone());
        context.participant = Some(sender_jid.clone());
        context.remote_jid = Some("status@broadcast".to_string());
        context.quoted_message = whatsapp_rust::protobuf::MessageField::some(quoted_msg);
        let outgoing = wa::Message::text_with_context(&trimmed, context);
        let reply_to = Some(QuotedMessage {
            message_id: status_id,
            sender_jid: sender_jid.clone(),
            sender_name: String::new(),
            sender_saved: false,
            is_from_me: false,
            text_content: quoted_text,
            media_type: quoted_media_type,
            thumb_uri: None,
        });
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let message_id = match client.send(SendRequest::new(&parsed_jid, outgoing)).await {
                Ok(res) => Some(res.message_id.to_string()),
                Err(err) => {
                    let (kind, iq_code) = classify_send_error(&err);
                    tracing::warn!(kind, iq_code, "Failed to reply to status");
                    None
                }
            };
            let timestamp_ms = chrono::Utc::now().timestamp_millis();
            let _ = cmd_tx.send(Command::TextSent {
                session,
                jid: sender_jid,
                text: trimmed,
                reply_to,
                message_id,
                timestamp_ms,
            });
        });
    }

    fn handle_edit_message(&self, jid: String, message_id: String, text: String) {
        if !self.connected {
            return;
        }
        let Some(trimmed) = normalize_outgoing_text(&text) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let canonical = self.lid_dir.canonical_str(&jid);
        let Ok(parsed_jid) = canonical.parse::<Jid>() else {
            return;
        };
        let Ok(parsed_id) = MessageId::try_from(message_id.clone()) else {
            return;
        };
        let outgoing = build_outgoing_text_message(&trimmed, None, None, None);
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        let edited_at = chrono::Utc::now().timestamp_millis();
        tokio::spawn(async move {
            let ok = match MessageRef::new(&parsed_jid, parsed_id, None, true) {
                Ok(target) => match client.edit_message(EditRequest::new(target, outgoing)).await {
                    Ok(_) => true,
                    Err(err) => {
                        tracing::warn!(
                            chat_jid = %canonical,
                            reason = %protocol_summary(&err.to_string()),
                            "Failed to edit message"
                        );
                        false
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        chat_jid = %canonical,
                        reason = %protocol_summary(&err.to_string()),
                        "Invalid message reference for edit"
                    );
                    false
                }
            };
            let _ = cmd_tx.send(Command::MessageEdited {
                session,
                jid: canonical,
                message_id,
                text: trimmed,
                edited_at,
                ok,
            });
        });
    }

    fn handle_message_edited(
        &mut self,
        session: u64,
        jid: String,
        message_id: String,
        text: String,
        edited_at: i64,
        ok: bool,
    ) {
        if session != self.session_gen {
            return;
        }
        if !ok {
            self.emit(BackendEvent::Error("Could not edit message.".to_string()));
            return;
        }
        let Some(ref store) = self.store else {
            return;
        };
        let canonical = self.lid_dir.canonical_str(&jid);
        if store
            .apply_message_edit(&canonical, &message_id, &text, edited_at)
            .unwrap_or(false)
        {
            self.chats_dirty = true;
            if self
                .open_chat
                .as_ref()
                .is_some_and(|open| self.lid_dir.canonical_str(&open.jid) == canonical)
            {
                self.open_chat_dirty = true;
            }
        }
    }

    fn handle_send_text(&self, jid: String, text: String, reply_to: Option<QuotedMessage>) {
        if !self.connected {
            return;
        }
        let Some(trimmed) = normalize_outgoing_text(&text) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let Ok(parsed_jid) = jid.parse::<Jid>() else {
            return;
        };
        let is_group = parsed_jid.is_group();
        let quoted_raw = reply_to
            .as_ref()
            .and_then(|q| self.store.as_ref().and_then(|s| s.get_message_raw_proto(&q.message_id)));
        let participant_jid = reply_to.as_ref().and_then(|q| {
            if q.is_from_me {
                if is_group {
                    self.own_lid_str().or_else(|| self.own_jid_str())
                } else {
                    self.own_jid_str()
                }
            } else {
                (!q.sender_jid.is_empty() && q.sender_jid != "me").then(|| q.sender_jid.clone())
            }
        });
        let outgoing = build_outgoing_text_message(
            &trimmed,
            reply_to.as_ref(),
            quoted_raw.as_deref(),
            participant_jid.as_deref(),
        );
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut retried = false;
            let result = match client.send(SendRequest::new(&parsed_jid, outgoing.clone())).await {
                Ok(res) => Ok(res),
                Err(err) if should_retry_send_with_refresh(&err, is_group) => {
                    retried = true;
                    let options = SendOptions::default()
                        .with_group_metadata_freshness(Freshness::Refresh)
                        .with_device_freshness(Freshness::Refresh);
                    let request = SendRequest::new(&parsed_jid, outgoing).with_options(options);
                    client.send(request).await
                }
                Err(err) => Err(err),
            };
            let message_id = match result {
                Ok(res) => Some(res.message_id.to_string()),
                Err(err) => {
                    let (kind, iq_code) = classify_send_error(&err);
                    let has_own_lid = client.lid().is_some();
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let chain_depth = error_chain_depth(&err);
                    tracing::warn!(
                        kind,
                        iq_code,
                        is_group,
                        retried,
                        has_own_lid,
                        elapsed_ms,
                        chain_depth,
                        "Failed to send text message"
                    );
                    None
                }
            };
            let timestamp_ms = chrono::Utc::now().timestamp_millis();
            let _ = cmd_tx.send(Command::TextSent {
                session,
                jid,
                text: trimmed,
                reply_to,
                message_id,
                timestamp_ms,
            });
        });
    }

    fn handle_text_sent(
        &mut self,
        session: u64,
        jid: String,
        text: String,
        reply_to: Option<QuotedMessage>,
        message_id: Option<String>,
        timestamp_ms: i64,
    ) {
        if session != self.session_gen {
            return;
        }
        let Some(msg_id) = message_id else {
            return;
        };
        let canonical = self.lid_dir.canonical_str(&jid);
        let sender_jid = self.own_jid_str().unwrap_or_else(|| "me".to_string());
        let (quoted_message_id, quoted_sender_jid, quoted_text, quoted_media_type) = match reply_to {
            Some(q) => {
                let q_sender = if q.is_from_me {
                    Some("me".to_string())
                } else if !q.sender_jid.is_empty() {
                    Some(self.lid_dir.canonical_str(&q.sender_jid))
                } else {
                    None
                };
                (
                    Some(q.message_id),
                    q_sender,
                    q.text_content
                        .map(|t| crate::safety::sanitize_message_text(&t)),
                    Some(q.media_type),
                )
            }
            None => (None, None, None, None),
        };
        let new_msg = NewMessage {
            id: msg_id.clone(),
            chat_jid: canonical.clone(),
            sender_jid,
            is_from_me: true,
            is_delivered: false,
            is_read: false,
            is_played: false,
            text_content: Some(crate::safety::sanitize_message_text(&text)),
            message_type: "text".to_string(),
            media_type: "text".to_string(),
            timestamp: timestamp_ms,
            push_name: String::new(),
            edited_at: None,
            raw_proto: None,
            quoted_message_id,
            quoted_sender_jid,
            quoted_text,
            quoted_media_type,
            mentioned_jids: Vec::new(),
        };
        let early_receipt = self.early_events.take_receipt(&canonical, &msg_id);
        let Some(ref store) = self.store else {
            return;
        };
        if !store.save_message(&new_msg, early_receipt).unwrap_or(false) {
            return;
        }
        let _ = store.mark_read_through(&canonical, timestamp_ms);
        let chats = store.get_chat_list();
        let archived = store.get_archived_chat_list();
        if !chats.is_empty() || !archived.is_empty() {
            self.emit(BackendEvent::ChatsUpdated(chats));
            self.emit(BackendEvent::ArchivedChatsUpdated(archived));
        }
        if let Some(ref mut open) = self.open_chat
            && self.lid_dir.canonical_str(&open.jid) == canonical
        {
            open.loaded_limit = open.loaded_limit.saturating_add(1);
            self.emit_open_chat_refresh();
        }
    }

    fn handle_delete_messages(
        &self,
        jid: String,
        targets: Vec<MessageDeleteTarget>,
        for_everyone: bool,
    ) {
        if targets.is_empty() {
            return;
        }
        let client = self.connected.then(|| self.client.clone()).flatten();
        let Some(client) = client else {
            self.emit(BackendEvent::Error(
                "Connect to WhatsApp to delete messages".to_string(),
            ));
            return;
        };
        let Ok(chat) = jid.parse::<Jid>() else {
            self.emit(BackendEvent::Error(
                "Could not delete the message: invalid chat".to_string(),
            ));
            return;
        };
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let mut results = Vec::with_capacity(targets.len());
            for target in targets {
                let outcome = delete_message_target(&client, &chat, &target, for_everyone).await;
                results.push((target, outcome));
            }
            let _ = cmd_tx.send(Command::MessagesDeleted {
                session,
                jid,
                for_everyone,
                results,
            });
        });
    }

    fn handle_messages_deleted(
        &mut self,
        session: u64,
        jid: String,
        for_everyone: bool,
        results: Vec<(MessageDeleteTarget, Result<(), String>)>,
    ) {
        if session != self.session_gen {
            return;
        }
        let canonical = self.lid_dir.canonical_str(&jid);
        let (changed, failures) = if let Some(ref store) = self.store {
            store
                .in_transaction(|store| {
                    let mut changed = false;
                    let mut failures: Vec<String> = Vec::new();
                    for (target, outcome) in &results {
                        if let Err(err) = outcome {
                            tracing::warn!(
                                message_id = %target.message_id,
                                for_everyone,
                                error = %err,
                                "Failed to delete message"
                            );
                            failures.push(err.clone());
                            continue;
                        }
                        let apply = |chat_jid: &str| {
                            if for_everyone {
                                store.apply_message_revoke(chat_jid, &target.message_id)
                            } else {
                                store.delete_message(chat_jid, &target.message_id)
                            }
                        };
                        let applied = match apply(&canonical) {
                            Ok(false) if canonical != jid => apply(&jid),
                            other => other,
                        };
                        match applied {
                            Ok(true) => changed = true,
                            Ok(false) => {}
                            Err(err) => {
                                tracing::warn!(
                                    message_id = %target.message_id,
                                    for_everyone,
                                    error = %err,
                                    "Failed to apply message deletion locally"
                                );
                                failures.push(err.to_string());
                            }
                        }
                    }
                    (changed, failures)
                })
                .unwrap_or_else(|err| (false, vec![err.to_string()]))
        } else {
            let mut failures = Vec::new();
            for (target, outcome) in &results {
                if let Err(err) = outcome {
                    tracing::warn!(
                        message_id = %target.message_id,
                        for_everyone,
                        error = %err,
                        "Failed to delete message"
                    );
                    failures.push(err.clone());
                }
            }
            (false, failures)
        };
        if changed {
            self.chats_dirty = true;
            self.open_chat_dirty = true;
            self.flush_dirty_ui();
        }
        if !failures.is_empty() {
            self.emit(BackendEvent::Error(if failures.len() == 1 {
                format!("Could not delete the message: {}", failures[0])
            } else {
                format!("Could not delete {} messages", failures.len())
            }));
        }
    }

    async fn check_link_health(&mut self) {
        if !self.connected {
            return;
        }
        self.flush_read_sync();
        let frames = self
            .client
            .as_ref()
            .map(|c| c.stats().frames_received);
        let socket_connected = self
            .client
            .as_ref()
            .is_some_and(|c| c.is_socket_connected());
        let verdict = self.link_watch.check(
            Instant::now(),
            SystemTime::now(),
            frames,
            socket_connected,
        );
        let Some(client) = self.client.clone() else {
            return;
        };
        match verdict {
            Verdict::Healthy => {}
            Verdict::Slept(gap) => {
                tracing::info!(seconds = gap.as_secs(), "Link resumed after sleep; reconnecting");
                client.reconnect().await;
            }
            Verdict::Silent(quiet) => {
                tracing::warn!(seconds = quiet.as_secs(), "Link silent; reconnecting");
                client.reconnect().await;
            }
            Verdict::SocketLost => {
                tracing::warn!("Socket lost while connected; reconnecting");
                client.reconnect().await;
            }
        }
    }

    async fn reset_session(&mut self, message: &str) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.connected = false;
        self.awaiting_initial_history = false;
        self.offline_sync_done = false;
        self.chats_dirty = false;
        self.open_chat_dirty = false;
        self.statuses_dirty = false;
        self.open_chat = None;
        self.typing_states.clear();
        self.emit(BackendEvent::ChatPresenceChanged(HashMap::new()));
        self.on_demand_in_flight.clear();
        self.on_demand_exhausted.clear();
        self.group_meta_in_flight.clear();
        self.group_meta_fetched.clear();
        self.business_info_in_flight.clear();
        self.business_info_fetched.clear();
        self.video_hq_thumbs_pending.clear();
        self.video_hq_thumbs_pending_keys.clear();
        self.video_hq_thumbs_in_flight.clear();
        self.video_hq_thumbs_done.clear();
        self.avatars.clear();
        self.stickers.clear();
        self.media.clear();
        self.pending_raw_history_syncs.clear();
        self.history_decode_in_flight = false;
        self.pending_history_chunks.clear();
        self.clear_qr_file();

        if let Some(client) = self.client.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), client.logout()).await;
        }
        if let Some(handle) = self.bot_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
        }
        if let Some(store) = self.store.take() {
            let _ = store.close();
        }

        remove_session_files_with_retry().await;
        let _ = tokio::task::spawn_blocking(|| {
            avatars::clear_avatar_cache();
            stickers::clear_sticker_cache();
            media::clear_media_cache();
        })
        .await;
        let _ = keyring::delete_key();
        tracing::info!("Session and databases cleared");

        if message.is_empty() {
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Welcome));
        } else {
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                message.to_string(),
            )));
        }
    }

    async fn shutdown_session(&mut self) {
        self.connected = false;
        self.typing_states.clear();
        self.video_hq_thumbs_pending.clear();
        self.video_hq_thumbs_pending_keys.clear();
        self.video_hq_thumbs_in_flight.clear();
        self.video_hq_thumbs_done.clear();
        self.pending_raw_history_syncs.clear();
        self.history_decode_in_flight = false;
        self.pending_history_chunks.clear();
        self.clear_qr_file();
        self.client.take();
        if let Some(handle) = self.bot_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
        }
        if let Some(store) = self.store.take() {
            let _ = store.close();
        }
    }

    fn clear_qr_file(&mut self) {
        if let Some(path) = self.current_qr_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }

    async fn handle_chat_presence(
        &mut self,
        update: &whatsapp_rust::types::events::ChatPresenceUpdate,
    ) {
        use whatsapp_rust::wacore::types::presence::ChatActivity;
        if update.source.is_from_me {
            return;
        }
        let raw_chat = update.source.chat.to_non_ad().to_string();
        if raw_chat.ends_with("@broadcast")
            || raw_chat.ends_with("@status")
            || raw_chat.ends_with("@newsletter")
        {
            return;
        }

        let chat_alt = update
            .source
            .recipient_alt
            .as_ref()
            .or(update.source.sender_alt.as_ref());
        let chat_jid = self.resolve_jid_async(&update.source.chat, chat_alt).await;
        let sender_jid = self
            .resolve_jid_async(&update.source.sender, update.source.sender_alt.as_ref())
            .await;

        let changed = match update.state {
            ChatActivity::Typing => {
                self.set_sender_typing(&chat_jid, &sender_jid, TypingKind::Typing)
            }
            ChatActivity::RecordingAudio => {
                self.set_sender_typing(&chat_jid, &sender_jid, TypingKind::RecordingAudio)
            }
            ChatActivity::Idle => self.clear_sender_typing(&chat_jid, &sender_jid),
            _ => false,
        };
        if changed {
            self.emit(BackendEvent::ChatPresenceChanged(self.build_typing_snapshot()));
        }
    }

    fn set_sender_typing(&mut self, chat_jid: &str, sender_jid: &str, kind: TypingKind) -> bool {
        if chat_jid.is_empty() || sender_jid.is_empty() {
            return false;
        }
        if !avatars::avatar_is_fresh(sender_jid) {
            self.avatars.enqueue(sender_jid);
            self.pump_avatars();
        }
        let entry = self.typing_states.entry(chat_jid.to_string()).or_default();
        let prev = entry.insert(sender_jid.to_string(), (kind, Instant::now()));
        prev.is_none_or(|(prev_kind, _)| prev_kind != kind)
    }

    fn clear_sender_typing(&mut self, chat_jid: &str, sender_jid: &str) -> bool {
        let Some(senders) = self.typing_states.get_mut(chat_jid) else {
            return false;
        };
        let removed = senders.remove(sender_jid).is_some();
        if senders.is_empty() {
            self.typing_states.remove(chat_jid);
        }
        removed
    }

    fn build_typing_snapshot(&self) -> HashMap<String, Vec<TypingParticipant>> {
        let mut snapshot = HashMap::new();
        for (chat_jid, senders) in &self.typing_states {
            let mut participants: Vec<TypingParticipant> = senders
                .iter()
                .map(|(sender_jid, (kind, _))| {
                    let (display_name, saved) = self
                        .store
                        .as_ref()
                        .map(|store| store.resolve_contact_display(sender_jid))
                        .unwrap_or_default();
                    TypingParticipant {
                        sender_jid: sender_jid.clone(),
                        display_name,
                        saved,
                        avatar_uri: avatars::avatar_uri(sender_jid),
                        kind: *kind,
                    }
                })
                .collect();
            participants.sort_by(|a, b| a.sender_jid.cmp(&b.sender_jid));
            if !participants.is_empty() {
                snapshot.insert(chat_jid.clone(), participants);
            }
        }
        snapshot
    }
}

fn collect_group_senders(chat_jid: &str, messages: &[MessageItem]) -> Vec<String> {
    if !chat_jid.ends_with("@g.us") {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    messages
        .iter()
        .filter(|m| !m.is_from_me && !m.sender_jid.is_empty())
        .filter(|m| seen.insert(m.sender_jid.clone()))
        .map(|m| m.sender_jid.clone())
        .collect()
}

fn apply_mutation(
    store: &Store,
    chat_jid: &str,
    sender_jid: &str,
    mutation: MessageMutation,
) -> bool {
    match mutation {
        MessageMutation::Edit {
            target_id,
            new_text,
            edited_at,
        } => store
            .apply_message_edit(chat_jid, &target_id, &new_text, edited_at)
            .unwrap_or(false),
        MessageMutation::Revoke { target_id } => {
            store.apply_message_revoke(chat_jid, &target_id).unwrap_or(false)
        }
        MessageMutation::Reaction {
            target_id,
            emoji,
            timestamp_ms,
        } => store
            .apply_reaction(&target_id, sender_jid, &emoji, timestamp_ms)
            .unwrap_or(false),
    }
}

pub(crate) fn base_dir() -> PathBuf {
    let base = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Prosa");
    let _ = std::fs::create_dir_all(&base);
    base
}

pub(crate) fn hide_directory(path: &Path) {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_FLAGS_AND_ATTRIBUTES,
        GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };
    use windows::core::HSTRING;

    let wide = HSTRING::from(path.as_os_str());
    let extra = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0;
    let current = unsafe { GetFileAttributesW(&wide) };
    let next = if current == INVALID_FILE_ATTRIBUTES {
        extra
    } else {
        current | extra
    };
    if current != next {
        let _ = unsafe { SetFileAttributesW(&wide, FILE_FLAGS_AND_ATTRIBUTES(next)) };
    }
}

pub(crate) fn mark_directory_not_indexed(path: &Path) {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_FLAGS_AND_ATTRIBUTES,
        GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };
    use windows::core::HSTRING;

    let wide = HSTRING::from(path.as_os_str());
    let current = unsafe { GetFileAttributesW(&wide) };
    let next = if current == INVALID_FILE_ATTRIBUTES {
        FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0
    } else {
        (current & !FILE_ATTRIBUTE_HIDDEN.0) | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0
    };
    if current != next {
        let _ = unsafe { SetFileAttributesW(&wide, FILE_FLAGS_AND_ATTRIBUTES(next)) };
    }
}

pub fn device_db_path() -> PathBuf {
    base_dir().join("device.db")
}

pub fn messages_db_path() -> PathBuf {
    base_dir().join("messages.db")
}

fn has_valid_paired_session() -> bool {
    let device_path = device_db_path();
    if !device_path.exists() || !keyring::has_key() {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(&device_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    conn.query_row("SELECT pn FROM device LIMIT 1", [], |row| {
        row.get::<_, String>(0)
    })
    .map(|pn| !pn.is_empty())
    .unwrap_or(false)
}

fn cleanup_stale_unpaired() {
    let device_path = device_db_path();
    let msg_path = messages_db_path();
    if device_path.exists() && !has_valid_paired_session() {
        remove_db_files(&device_path);
        remove_db_files(&msg_path);
        let _ = keyring::delete_key();
        tracing::info!("Cleared stale unpaired session");
    }
}

fn remove_db_files(path: &Path) {
    let base = path.to_string_lossy();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{base}{suffix}"));
    }
}

async fn remove_session_files_with_retry() {
    let paths = [device_db_path(), messages_db_path()];
    for _ in 0..15 {
        let mut remaining = false;
        for path in &paths {
            let base = path.to_string_lossy();
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let candidate = format!("{base}{suffix}");
                if Path::new(&candidate).exists() && std::fs::remove_file(&candidate).is_err() {
                    remaining = true;
                }
            }
        }
        if !remaining {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    tracing::warn!("Some session files could not be removed after retries");
}

fn generate_qr_png(data: &str, qr_gen: u64) -> Option<PathBuf> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let img = code
        .render::<image::Luma<u8>>()
        .min_dimensions(400, 400)
        .dark_color(image::Luma([0u8]))
        .light_color(image::Luma([255u8]))
        .build();

    let path = std::env::temp_dir().join(format!("prosa_qr_{qr_gen}.png"));
    img.save(&path).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use crate::protocol::models::MessageKind;
    use super::*;

    #[test]
    fn parse_panel_width_clamps_and_persists_in_store() {
        assert_eq!(parse_panel_width("366.0"), Some(366.0));
        assert_eq!(parse_panel_width("150.0"), Some(260.0));
        assert_eq!(parse_panel_width("900.0"), Some(640.0));
        assert_eq!(parse_panel_width("0.36"), None);
        assert_eq!(parse_panel_width("NaN"), None);
        assert_eq!(parse_panel_width("invalid"), None);

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("messages.db");
        let key = [0x31u8; 32];
        {
            let store = Store::open(&db_path, &key).unwrap();
            store.set_meta(META_LEFT_PANEL_WIDTH, "412.5").unwrap();
            store.close().unwrap();
        }
        let reopened = Store::open(&db_path, &key).unwrap();
        let restored = reopened
            .get_meta(META_LEFT_PANEL_WIDTH)
            .as_deref()
            .and_then(parse_panel_width);
        assert_eq!(restored, Some(412.5));
    }

    #[test]
    fn should_notify_message_blocks_offline_sync_and_open_foreground_chat() {
        assert!(!should_notify_message(false, false, false, false, false));
        assert!(!should_notify_message(false, true, true, false, false));
        assert!(!should_notify_message(true, false, true, false, false));
        assert!(!should_notify_message(false, false, true, true, true));
        assert!(should_notify_message(false, false, true, true, false));
        assert!(should_notify_message(false, false, true, false, true));
    }

    #[test]
    fn prune_typing_map_removes_stale_entries_and_preserves_fresh() {
        let base = Instant::now();
        let mut states: HashMap<String, HashMap<String, (TypingKind, Instant)>> = HashMap::new();
        let mut chat1 = HashMap::new();
        chat1.insert("a@s.whatsapp.net".to_string(), (TypingKind::Typing, base));
        chat1.insert(
            "b@s.whatsapp.net".to_string(),
            (TypingKind::RecordingAudio, base + Duration::from_secs(10)),
        );
        states.insert("group@g.us".to_string(), chat1);

        let mut chat2 = HashMap::new();
        chat2.insert("c@s.whatsapp.net".to_string(), (TypingKind::Typing, base));
        states.insert("dm@s.whatsapp.net".to_string(), chat2);

        let now = base + TYPING_TTL + Duration::from_secs(1);
        assert!(prune_typing_map(&mut states, now));
        assert!(!states.contains_key("dm@s.whatsapp.net"));
        let remaining = states.get("group@g.us").unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(remaining.contains_key("b@s.whatsapp.net"));
        assert!(!prune_typing_map(&mut states, now));
    }

    #[test]
    fn hide_directory_sets_hidden_and_not_indexed_attributes() {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, GetFileAttributesW,
            INVALID_FILE_ATTRIBUTES,
        };
        use windows::core::HSTRING;

        let dir = tempfile::tempdir().unwrap();
        hide_directory(dir.path());
        let wide = HSTRING::from(dir.path().as_os_str());
        let attrs = unsafe { GetFileAttributesW(&wide) };
        assert_ne!(attrs, INVALID_FILE_ATTRIBUTES);
        assert_ne!(attrs & FILE_ATTRIBUTE_HIDDEN.0, 0);
        assert_ne!(attrs & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0, 0);
    }

    #[test]
    fn mark_directory_not_indexed_sets_flag_and_clears_hidden() {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_FLAGS_AND_ATTRIBUTES,
            GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
        };
        use windows::core::HSTRING;

        let dir = tempfile::tempdir().unwrap();
        let wide = HSTRING::from(dir.path().as_os_str());
        let initial = unsafe { GetFileAttributesW(&wide) };
        assert_ne!(initial, INVALID_FILE_ATTRIBUTES);
        let _ = unsafe {
            SetFileAttributesW(&wide, FILE_FLAGS_AND_ATTRIBUTES(initial | FILE_ATTRIBUTE_HIDDEN.0))
        };

        mark_directory_not_indexed(dir.path());
        let attrs = unsafe { GetFileAttributesW(&wide) };
        assert_ne!(attrs, INVALID_FILE_ATTRIBUTES);
        assert_eq!(attrs & FILE_ATTRIBUTE_HIDDEN.0, 0);
        assert_ne!(attrs & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0, 0);
    }

    #[test]
    fn normalize_outgoing_text_trims_and_rejects_empty_or_oversized() {
        assert_eq!(normalize_outgoing_text(""), None);
        assert_eq!(normalize_outgoing_text("   \n\t "), None);
        assert_eq!(
            normalize_outgoing_text("  Hello world\n ").as_deref(),
            Some("Hello world")
        );
        let too_long = "a".repeat(MAX_OUTGOING_TEXT_BYTES + 1);
        assert_eq!(normalize_outgoing_text(&too_long), None);
    }

    #[test]
    fn classify_send_error_and_retry_predicate_match_expected_variants() {
        let not_logged_in = SendError::NotLoggedIn;
        assert_eq!(classify_send_error(&not_logged_in), ("not_logged_in", None));
        assert!(!should_retry_send_with_refresh(&not_logged_in, true));
        assert!(!should_retry_send_with_refresh(&not_logged_in, false));

        let iq_timeout = SendError::Iq(IqError::Timeout);
        assert_eq!(classify_send_error(&iq_timeout), ("iq_timeout", None));
        assert!(should_retry_send_with_refresh(&iq_timeout, true));
        assert!(!should_retry_send_with_refresh(&iq_timeout, false));

        let iq_not_connected = SendError::Iq(IqError::NotConnected);
        assert_eq!(classify_send_error(&iq_not_connected), ("iq_not_connected", None));
        assert!(!should_retry_send_with_refresh(&iq_not_connected, true));
        assert!(!should_retry_send_with_refresh(&iq_not_connected, false));

        let invalid_req = SendError::InvalidRequest("bad target".into());
        assert_eq!(classify_send_error(&invalid_req), ("invalid_request", None));
        assert!(!should_retry_send_with_refresh(&invalid_req, true));
        assert!(!should_retry_send_with_refresh(&invalid_req, false));

        let missing_targets = SendError::Internal(Box::new(GroupStanzaError::MissingDistributionTargets));
        assert_eq!(
            classify_send_error(&missing_targets),
            ("internal_group_stanza_missing_distribution_targets", None)
        );
        assert!(should_retry_send_with_refresh(&missing_targets, true));

        #[derive(Debug)]
        struct OpaqueError;
        impl std::fmt::Display for OpaqueError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("opaque")
            }
        }
        impl std::error::Error for OpaqueError {}

        let unknown_internal = SendError::Internal(Box::new(OpaqueError));
        assert_eq!(classify_send_error(&unknown_internal), ("internal_other", None));
        assert!(should_retry_send_with_refresh(&unknown_internal, true));

        #[derive(Debug)]
        struct WrappedIoError(std::io::Error);
        impl std::fmt::Display for WrappedIoError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("outer wrapper")
            }
        }
        impl std::error::Error for WrappedIoError {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let nested_io = SendError::Internal(Box::new(WrappedIoError(std::io::Error::other(
            "inner",
        ))));
        assert_eq!(classify_send_error(&nested_io), ("internal_io_error", None));
    }

    #[test]
    fn build_outgoing_text_message_populates_quote_context_when_replying() {
        let plain = build_outgoing_text_message("hello", None, None, None);
        assert_eq!(plain.conversation.as_deref(), Some("hello"));
        assert!(plain.extended_text_message.as_option().is_none());

        let reply_target = QuotedMessage {
            message_id: "MSG-123".to_string(),
            sender_jid: "5511999887766@s.whatsapp.net".to_string(),
            sender_name: "Ana".to_string(),
            sender_saved: true,
            is_from_me: false,
            text_content: Some("original text".to_string()),
            media_type: "text".to_string(),
            thumb_uri: None,
        };
        let replied = build_outgoing_text_message(
            "my reply",
            Some(&reply_target),
            None,
            Some("5511999887766@s.whatsapp.net"),
        );
        let ext = replied
            .extended_text_message
            .as_option()
            .expect("reply uses extended_text_message");
        assert_eq!(ext.text.as_deref(), Some("my reply"));
        let ctx = ext.context_info.as_option().expect("reply sets context_info");
        assert_eq!(ctx.stanza_id.as_deref(), Some("MSG-123"));
        assert_eq!(
            ctx.participant.as_deref(),
            Some("5511999887766@s.whatsapp.net")
        );
        let quoted_proto = ctx
            .quoted_message
            .as_option()
            .expect("reply embeds quoted_message");
        assert_eq!(quoted_proto.conversation.as_deref(), Some("original text"));
    }

    #[test]
    fn on_demand_unknown_conv_preserves_chat_known_across_sub_batches() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("messages.db"), &[0x55u8; 32]).unwrap();
        let (cmd_tx, _cmd_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::channel();
        let mut worker = Worker::new(cmd_tx, event_tx, Arc::new(|| {}));
        worker.store = Some(store);

        let chat_jid = "551188887777@s.whatsapp.net";
        let total_msgs = HISTORY_BATCH_MESSAGE_LIMIT + 5;
        let messages: Vec<ParsedHistoryMessage> = (0..total_msgs)
            .map(|i| ParsedHistoryMessage {
                id: format!("od_{i}"),
                is_from_me: false,
                raw_sender: chat_jid.to_string(),
                text_content: Some(format!("msg {i}")),
                kind: MessageKind::Text,
                raw_proto: None,
                timestamp_ms: 1_700_000_000_000 + i as i64 * 1000,
                push_name: "Bob".to_string(),
                verified_biz_name: None,
                edited_at: None,
                is_delivered: true,
                is_read: false,
                is_played: false,
                user_receipts: Vec::new(),
                reactions: Vec::new(),
                quoted: None,
                mentioned_jids: Vec::new(),
            })
            .collect();

        let chunk = ParsedHistoryChunk {
            sync_type: wa::history_sync::HistorySyncType::ON_DEMAND as i32,
            lid_pairs: Vec::new(),
            pushnames: Vec::new(),
            status_updates: Vec::new(),
            status_revokes: Vec::new(),
            skipped_conversations: 0,
            conversations: vec![ParsedHistoryConversation {
                raw_jid: chat_jid.to_string(),
                name: "Bob".to_string(),
                pinned: false,
                archived: false,
                muted: false,
                last_msg_time_ms: 1_700_000_000_000 + (total_msgs as i64 - 1) * 1000,
                unread_count: Some(3),
                read_through_hint_ms: 0,
                messages,
                mutations: Vec::new(),
                hd_upgrades: Vec::new(),
            }],
        };

        worker
            .pending_history_chunks
            .push_back(PendingHistoryChunk::from_chunk(chunk));

        worker.process_next_history_batch();
        assert_eq!(worker.pending_history_chunks.len(), 1);
        assert_eq!(
            worker.pending_history_chunks[0].conversations[0].chat_known,
            Some(false)
        );
        assert!(worker.store.as_ref().unwrap().chat_exists(chat_jid));

        worker.process_next_history_batch();
        assert!(worker.pending_history_chunks.is_empty());

        let chats = worker.store.as_ref().unwrap().get_chat_list();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].jid, chat_jid);
        assert_eq!(chats[0].unread_count, 3);
    }
}
