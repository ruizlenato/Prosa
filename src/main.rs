#![windows_subsystem = "console"]

mod components;
mod diagnostics;
mod notifications;
mod protocol;
mod safety;
mod screens;
mod single_instance;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use protocol::models::{
    ChatListItem, MessageDeleteTarget, MessageItem, QuotedMessage, StatusGroup, TypingParticipant,
};
use protocol::{BackendEvent, BackendHandle, Command, LinkStatus};
use windows_reactor::*;

static WAKE_TX: OnceLock<mpsc::Sender<()>> = OnceLock::new();
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);

fn trigger_wake() {
    if !WAKE_PENDING.swap(true, Ordering::AcqRel)
        && let Some(tx) = WAKE_TX.get()
    {
        let _ = tx.send(());
    }
}

#[derive(Clone, Debug, PartialEq)]
enum AppScreen {
    Welcome,
    QrLogin,
    Loading,
    Main,
}

#[derive(Clone)]
enum Message {
    Wake,
    Started,
    Scheme(ColorScheme),
    TogglePane,
    SelectChat(String),
    LoadOlder(String),
    JumpToMessage(String, String),
    DownloadMedia(String),
    MarkAudioPlayed(String, String, String),
    SendText(String, String, Option<QuotedMessage>),
    EditMessage(String, String, String),
    DeleteMessages(String, Vec<MessageDeleteTarget>, bool),
    DismissError,
    LeftPanelRatioChanged(f64),
    OpenMedia(String),
    CloseMedia,
    SelectMedia(String),
    OpenStatusViewer(String, usize),
    CloseStatusViewer,
    NavigateStatusViewer(String, usize),
    MarkStatusViewed(String, String),
    LikeStatus(String, String, bool),
    ReplyToStatus(String, String, String),
    DownloadStatusMedia(String),
}

struct ProsaApp {
    backend: BackendHandle,
    wake_rx: Arc<Mutex<mpsc::Receiver<()>>>,
    scheme: ColorScheme,
    pane_open: bool,
    screen: AppScreen,
    qr_image_path: Option<String>,
    error: Option<String>,
    sync_total: i32,
    sync_completed_count: i32,
    chat_list: Arc<[Arc<ChatListItem>]>,
    archived_list: Arc<[Arc<ChatListItem>]>,
    channel_list: Arc<[Arc<ChatListItem>]>,
    status_groups: Arc<[StatusGroup]>,
    typing_by_chat: Arc<HashMap<String, Vec<TypingParticipant>>>,
    profile_picture_url: Option<String>,
    messages: Arc<[Arc<MessageItem>]>,
    messages_chat_jid: Option<String>,
    selected_chat_jid: Option<String>,
    chat_open_generation: u64,
    messages_open_generation: u64,
    older_available: bool,
    jump_seq: u64,
    jump_request: Option<(u64, String)>,
    left_panel_ratio: f64,
    render_gen: u64,
    lightbox_message_id: Option<String>,
    lightbox_items: Arc<[screens::lightbox::LightboxItem]>,
    active_status_viewer: Option<(String, usize)>,
    status_viewer_keys: screens::status_viewer::StatusViewerKeyBridge,
}

fn arm_wake(rx: &Arc<Mutex<mpsc::Receiver<()>>>, context: &ComponentContext<ProsaApp>) {
    let rx = Arc::clone(rx);
    let _ = context.spawn_background(move |_| {
        if let Ok(rx) = rx.lock() {
            let _ = rx.recv();
        }
        Message::Wake
    });
}

fn update_messages(
    prev: &[Arc<MessageItem>],
    next: Vec<MessageItem>,
) -> Arc<[Arc<MessageItem>]> {
    let existing_by_id: HashMap<&str, &Arc<MessageItem>> = prev
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect();
    next.into_iter()
        .map(|item| {
            if let Some(existing) = existing_by_id.get(item.id.as_str())
                && existing.as_ref() == &item
            {
                Arc::clone(existing)
            } else {
                Arc::new(item)
            }
        })
        .collect()
}

fn update_chat_list(
    prev: &[Arc<ChatListItem>],
    next: Vec<ChatListItem>,
) -> Arc<[Arc<ChatListItem>]> {
    let existing_by_jid: HashMap<&str, &Arc<ChatListItem>> = prev
        .iter()
        .map(|item| (item.jid.as_str(), item))
        .collect();
    next.into_iter()
        .map(|item| {
            if let Some(existing) = existing_by_jid.get(item.jid.as_str())
                && existing.as_ref() == &item
            {
                Arc::clone(existing)
            } else {
                Arc::new(item)
            }
        })
        .collect()
}

fn coalesce_backend_events(events: Vec<BackendEvent>) -> Vec<BackendEvent> {
    let mut keep = vec![true; events.len()];
    let mut seen_chats = false;
    let mut seen_archived = false;
    let mut seen_statuses = false;
    let mut seen_messages: HashSet<(&str, u64)> = HashSet::new();

    for (index, event) in events.iter().enumerate().rev() {
        match event {
            BackendEvent::ChatsUpdated(_) => {
                if seen_chats {
                    keep[index] = false;
                } else {
                    seen_chats = true;
                }
            }
            BackendEvent::ArchivedChatsUpdated(_) => {
                if seen_archived {
                    keep[index] = false;
                } else {
                    seen_archived = true;
                }
            }
            BackendEvent::StatusesUpdated(_) => {
                if seen_statuses {
                    keep[index] = false;
                } else {
                    seen_statuses = true;
                }
            }
            BackendEvent::MessagesUpdated {
                jid, generation, ..
            } => {
                if !seen_messages.insert((jid.as_str(), *generation)) {
                    keep[index] = false;
                }
            }
            _ => {}
        }
    }
    drop(seen_messages);

    events
        .into_iter()
        .zip(keep)
        .filter_map(|(event, keep)| keep.then_some(event))
        .collect()
}

impl ProsaApp {
    fn rebuild_lightbox_items(&mut self) {
        if self.lightbox_message_id.is_some() {
            let chat_jid = self.selected_chat_jid.as_deref().unwrap_or_default();
            self.lightbox_items = Arc::from(screens::lightbox::build_items(&self.messages, chat_jid));
        } else {
            self.lightbox_items = Arc::from([]);
        }
    }

    fn drain_backend_events(&mut self) {
        let mut raw_events = Vec::new();
        while let Ok(event) = self.backend.try_recv() {
            raw_events.push(event);
        }
        let mut messages_changed = false;
        for event in coalesce_backend_events(raw_events) {
            self.render_gen = self.render_gen.wrapping_add(1);
            match event {
                BackendEvent::LinkStatusChanged(status) => match status {
                    LinkStatus::Welcome => {
                        self.screen = AppScreen::Welcome;
                        self.qr_image_path = None;
                        self.profile_picture_url = None;
                        self.chat_list = Arc::from([]);
                        self.status_groups = Arc::from([]);
                        self.typing_by_chat = Arc::new(HashMap::new());
                        self.messages = Arc::from([]);
                        self.messages_chat_jid = None;
                        self.selected_chat_jid = None;
                        self.lightbox_message_id = None;
                        self.lightbox_items = Arc::from([]);
                        self.active_status_viewer = None;
                    }
                    LinkStatus::Starting | LinkStatus::Connecting => {
                        self.error = None;
                        if self.screen != AppScreen::QrLogin {
                            self.screen = AppScreen::Loading;
                        }
                    }
                    LinkStatus::Syncing => {
                        self.error = None;
                        self.screen = AppScreen::Loading;
                    }
                    LinkStatus::QrCode { qr_image_path } => {
                        self.error = None;
                        self.qr_image_path = qr_image_path;
                        self.screen = AppScreen::QrLogin;
                    }
                    LinkStatus::Connected => {
                        self.error = None;
                        self.qr_image_path = None;
                        self.screen = AppScreen::Main;
                    }
                    LinkStatus::Disconnected { reason } => {
                        self.error = Some(reason);
                    }
                    LinkStatus::Failed(msg) => {
                        self.error = Some(msg);
                        self.qr_image_path = None;
                        self.profile_picture_url = None;
                        self.typing_by_chat = Arc::new(HashMap::new());
                        self.messages = Arc::from([]);
                        self.messages_chat_jid = None;
                        self.selected_chat_jid = None;
                        self.lightbox_message_id = None;
                        self.lightbox_items = Arc::from([]);
                        self.chat_list = Arc::from([]);
                        self.archived_list = Arc::from([]);
                        self.status_groups = Arc::from([]);
                        self.active_status_viewer = None;
                        self.screen = AppScreen::Welcome;
                    }
                },
                BackendEvent::ChatsUpdated(chats) => {
                    self.chat_list = update_chat_list(&self.chat_list, chats);
                }
                BackendEvent::ArchivedChatsUpdated(archived) => {
                    self.archived_list = update_chat_list(&self.archived_list, archived);
                }
                BackendEvent::StatusesUpdated(groups) => {
                    self.status_groups = Arc::from(groups);
                }
                BackendEvent::ProfilePictureUpdated(uri) => {
                    self.profile_picture_url = uri;
                }
                BackendEvent::MessagesLoaded {
                    jid,
                    generation,
                    messages,
                    older_available,
                } => {
                    if self.selected_chat_jid.as_deref() == Some(jid.as_str())
                        && self.chat_open_generation == generation
                    {
                        self.messages = update_messages(&self.messages, messages);
                        self.messages_chat_jid = Some(jid);
                        self.messages_open_generation = generation;
                        self.older_available = older_available;
                        messages_changed = true;
                    }
                }
                BackendEvent::MessagesUpdated {
                    jid,
                    generation,
                    messages,
                    older_available,
                } => {
                    if self.selected_chat_jid.as_deref() == Some(jid.as_str())
                        && self.chat_open_generation == generation
                    {
                        self.messages = update_messages(&self.messages, messages);
                        self.messages_chat_jid = Some(jid);
                        self.older_available = older_available;
                        messages_changed = true;
                    }
                }
                BackendEvent::OlderMessagesLoaded {
                    jid,
                    generation,
                    messages,
                    older_available,
                } => {
                    if self.selected_chat_jid.as_deref() == Some(jid.as_str())
                        && self.chat_open_generation == generation
                    {
                        if !messages.is_empty() {
                            let existing: std::collections::HashSet<&str> =
                                self.messages.iter().map(|m| m.id.as_str()).collect();
                            let mut merged: Vec<Arc<MessageItem>> = messages
                                .into_iter()
                                .filter(|m| !existing.contains(m.id.as_str()))
                                .map(Arc::new)
                                .collect();
                            merged.extend(self.messages.iter().map(Arc::clone));
                            self.messages = Arc::from(merged);
                            messages_changed = true;
                        }
                        self.older_available = older_available;
                    }
                }
                BackendEvent::JumpToMessageReady {
                    jid,
                    generation,
                    target_id,
                    messages,
                    older_available,
                } => {
                    if self.selected_chat_jid.as_deref() == Some(jid.as_str())
                        && self.chat_open_generation == generation
                    {
                        let messages_len = messages.len();
                        self.messages = update_messages(&self.messages, messages);
                        self.messages_chat_jid = Some(jid.clone());
                        self.older_available = older_available;
                        self.jump_seq = self.jump_seq.wrapping_add(1);
                        self.jump_request = Some((self.jump_seq, target_id.clone()));
                        messages_changed = true;
                        tracing::info!(
                            chat_jid = %jid,
                            target_id = %target_id,
                            messages_len,
                            jump_seq = self.jump_seq,
                            "jump to message ready applied"
                        );
                    } else {
                        tracing::warn!(
                            event_jid = %jid,
                            selected_jid = ?self.selected_chat_jid,
                            event_generation = generation,
                            current_generation = self.chat_open_generation,
                            target_id = %target_id,
                            "jump to message ready ignored due to chat or generation mismatch"
                        );
                    }
                }
                BackendEvent::ChatCanonicalized { from, to } => {
                    if self.selected_chat_jid.as_deref() == Some(from.as_str()) {
                        self.selected_chat_jid = Some(to.clone());
                        messages_changed = true;
                    }
                    if self.messages_chat_jid.as_deref() == Some(from.as_str()) {
                        self.messages_chat_jid = Some(to);
                        messages_changed = true;
                    }
                }
                BackendEvent::SyncProgress { total, completed } => {
                    self.sync_total = total;
                    self.sync_completed_count = completed;
                }
                BackendEvent::ChatPresenceChanged(typing) => {
                    self.typing_by_chat = Arc::new(typing);
                }
                BackendEvent::LeftPanelRatioLoaded(ratio) => {
                    self.left_panel_ratio = ratio;
                }
                BackendEvent::NotificationOpenChat(jid) => {
                    if self.screen == AppScreen::Main {
                        if self.selected_chat_jid.as_deref() != Some(jid.as_str()) {
                            self.messages = Arc::from([]);
                            self.messages_chat_jid = None;
                        }
                        self.selected_chat_jid = Some(jid.clone());
                        self.chat_open_generation = self.chat_open_generation.wrapping_add(1);
                        self.older_available = false;
                        self.jump_request = None;
                        self.lightbox_message_id = None;
                        self.lightbox_items = Arc::from([]);
                        self.active_status_viewer = None;
                        notifications::clear_chat(&jid);
                        self.backend.send(Command::OpenChat {
                            jid,
                            generation: self.chat_open_generation,
                        });
                    }
                }
                BackendEvent::Error(msg) => {
                    self.error = Some(msg);
                }
            }
        }
        if let Some(active_id) = self.lightbox_message_id.as_deref()
            && !self.messages.iter().any(|message| message.id == active_id)
        {
            self.lightbox_message_id = None;
            self.lightbox_items = Arc::from([]);
        } else if messages_changed && self.lightbox_message_id.is_some() {
            self.rebuild_lightbox_items();
        }
    }
}

impl Component for ProsaApp {
    type Input = ();
    type Message = Message;

    fn create(_input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = WAKE_TX.set(tx);
        let wake_rx = Arc::new(Mutex::new(rx));
        arm_wake(&wake_rx, context);

        let backend = BackendHandle::spawn(Arc::new(trigger_wake));

        Self {
            backend,
            wake_rx,
            scheme: ColorScheme::Light,
            pane_open: false,
            screen: AppScreen::Welcome,
            qr_image_path: None,
            error: None,
            sync_total: 0,
            sync_completed_count: 0,
            chat_list: Arc::from([]),
            archived_list: Arc::from([]),
            channel_list: Arc::from([]),
            status_groups: Arc::from([]),
            typing_by_chat: Arc::new(HashMap::new()),
            profile_picture_url: None,
            messages: Arc::from([]),
            messages_chat_jid: None,
            selected_chat_jid: None,
            chat_open_generation: 0,
            messages_open_generation: 0,
            older_available: false,
            jump_seq: 0,
            jump_request: None,
            left_panel_ratio: screens::home::DEFAULT_LEFT_PANEL_RATIO,
            render_gen: 0,
            lightbox_message_id: None,
            lightbox_items: Arc::from([]),
            active_status_viewer: None,
            status_viewer_keys: screens::status_viewer::StatusViewerKeyBridge::default(),
        }
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        match message {
            Message::Wake => {
                WAKE_PENDING.store(false, Ordering::Release);
                self.drain_backend_events();
                arm_wake(&self.wake_rx, context);
            }
            Message::Started => {
                self.error = None;
                self.screen = AppScreen::QrLogin;
                self.backend.send(Command::Start);
            }
            Message::Scheme(scheme) => self.scheme = scheme,
            Message::TogglePane => self.pane_open = !self.pane_open,
            Message::SelectChat(jid) => {
                if self.selected_chat_jid.as_deref() != Some(jid.as_str()) {
                    self.messages = Arc::from([]);
                    self.messages_chat_jid = None;
                }
                self.selected_chat_jid = Some(jid.clone());
                self.chat_open_generation = self.chat_open_generation.wrapping_add(1);
                self.older_available = false;
                self.jump_request = None;
                self.lightbox_message_id = None;
                self.lightbox_items = Arc::from([]);
                self.backend.send(Command::OpenChat {
                    jid,
                    generation: self.chat_open_generation,
                });
            }
            Message::LoadOlder(jid) => {
                if let Some((before_ts, before_id)) =
                    self.messages.first().map(|m| (m.timestamp, m.id.clone()))
                {
                    self.backend.send(Command::LoadOlderMessages {
                        jid,
                        before_ts,
                        before_id,
                        generation: self.chat_open_generation,
                    });
                }
            }
            Message::JumpToMessage(jid, target_id) => {
                let in_memory = self.messages.iter().any(|m| m.id == target_id);
                tracing::info!(
                    chat_jid = %jid,
                    target_id = %target_id,
                    in_memory,
                    loaded_count = self.messages.len(),
                    generation = self.chat_open_generation,
                    "jump to message requested"
                );
                if in_memory {
                    self.jump_seq = self.jump_seq.wrapping_add(1);
                    self.jump_request = Some((self.jump_seq, target_id));
                } else {
                    self.backend.send(Command::JumpToMessage {
                        jid,
                        target_id,
                        generation: self.chat_open_generation,
                    });
                }
            }
            Message::DownloadMedia(message_id) => {
                self.backend.send(Command::DownloadMedia { message_id });
            }
            Message::MarkAudioPlayed(chat_jid, message_id, sender_jid) => {
                self.backend.send(Command::MarkAudioPlayed {
                    chat_jid,
                    message_id,
                    sender_jid,
                });
            }
            Message::SendText(jid, text, reply_to) => {
                self.backend.send(Command::SendText {
                    jid,
                    text,
                    reply_to,
                });
            }
            Message::EditMessage(jid, message_id, text) => {
                self.backend.send(Command::EditMessage {
                    jid,
                    message_id,
                    text,
                });
            }
            Message::DeleteMessages(jid, targets, for_everyone) => {
                self.backend.send(Command::DeleteMessages {
                    jid,
                    targets,
                    for_everyone,
                });
            }
            Message::DismissError => self.error = None,
            Message::LeftPanelRatioChanged(ratio) => {
                self.left_panel_ratio = ratio;
                self.backend.send(Command::SetLeftPanelRatio(ratio));
            }
            Message::OpenMedia(message_id) => {
                self.lightbox_message_id = Some(message_id);
                self.rebuild_lightbox_items();
            }
            Message::CloseMedia => {
                self.lightbox_message_id = None;
                self.lightbox_items = Arc::from([]);
            }
            Message::SelectMedia(message_id) => {
                if self.messages.iter().any(|message| message.id == message_id) {
                    self.lightbox_message_id = Some(message_id);
                }
            }
            Message::OpenStatusViewer(sender, index) => {
                self.lightbox_message_id = None;
                self.lightbox_items = Arc::from([]);
                self.active_status_viewer = Some((sender, index));
            }
            Message::CloseStatusViewer => {
                self.active_status_viewer = None;
            }
            Message::NavigateStatusViewer(sender, index) => {
                self.active_status_viewer = Some((sender, index));
            }
            Message::MarkStatusViewed(sender_jid, status_id) => {
                self.backend.send(Command::MarkStatusViewed {
                    status_id,
                    sender_jid,
                });
            }
            Message::LikeStatus(sender_jid, status_id, liked) => {
                self.backend.send(Command::LikeStatus {
                    status_id,
                    sender_jid,
                    liked,
                });
            }
            Message::ReplyToStatus(sender_jid, status_id, text) => {
                self.backend.send(Command::ReplyToStatus {
                    status_id,
                    sender_jid,
                    text,
                });
            }
            Message::DownloadStatusMedia(status_id) => {
                self.backend.send(Command::DownloadStatusMedia { status_id });
            }
        }
    }

    fn view(&self, _input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        context.window_visuals(
            WindowVisuals::new()
                .backdrop(SystemBackdrop::None)
                .client_size(900.0, 600.0)
                .constraints(WindowConstraints::default()),
        );
        let scheme_callback = context.callback(Message::Scheme);
        context.on_color_scheme(scheme_callback);

        let is_welcome = self.screen == AppScreen::Welcome;
        let is_main = self.screen == AppScreen::Main;
        let frame = if is_welcome { 48.0 } else { 0.0 };

        let title_bar = TitleBar::new()
            .title(if is_main { "Prosa" } else { "" })
            .is_pane_toggle_button_visible(is_main)
            .preferred_height(WindowTitleBarHeight::Standard)
            .on_pane_toggle_requested(context.message(Message::TogglePane));

        let title_bar: View = title_bar.right_header(TextBlock::new()).into();

        let content: View = match self.screen {
            AppScreen::Welcome => {
                let welcome = screens::welcome::welcome_screen(
                    self.scheme,
                    context.message(Message::Started),
                );
                if let Some(ref err) = self.error {
                    StackPanel::new()
                        .spacing(12.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .children((
                            welcome,
                            TextBlock::new()
                                .text(err)
                                .foreground(Color::rgb(0xC4, 0x2B, 0x1C))
                                .horizontal_alignment(HorizontalAlignment::Center)
                                .text_wrapping(TextWrapping::Wrap),
                        ))
                        .into()
                } else {
                    welcome
                }
            }
            AppScreen::QrLogin => screens::login::login_screen(
                &screens::login::LoginProps {
                    mode: screens::login::LoginMode::QrCode {
                        qr_image_path: self.qr_image_path.clone(),
                    },
                },
                self.scheme,
            ),
            AppScreen::Loading => screens::loading::loading_screen(
                &screens::loading::LoadingProps {
                    sync_total: self.sync_total,
                    sync_completed_count: self.sync_completed_count,
                },
                self.scheme,
            ),
            AppScreen::Main => {
                let select_cb = context.callback(Message::SelectChat);
                let older_cb = context.callback(Message::LoadOlder);
                let jump_cb = context.callback(|(jid, target_id)| Message::JumpToMessage(jid, target_id));
                let download_cb = context.callback(Message::DownloadMedia);
                let mark_audio_played_cb = context.callback(|(chat_jid, message_id, sender_jid)| {
                    Message::MarkAudioPlayed(chat_jid, message_id, sender_jid)
                });
                let send_text_cb = context
                    .callback(|(jid, text, reply_to)| Message::SendText(jid, text, reply_to));
                let edit_message_cb = context
                    .callback(|(jid, message_id, text)| Message::EditMessage(jid, message_id, text));
                let ratio_cb = context.callback(Message::LeftPanelRatioChanged);
                let delete_cb = context.callback(|(jid, targets, for_everyone)| {
                    Message::DeleteMessages(jid, targets, for_everyone)
                });
                let dismiss_error_cb = context.message(Message::DismissError);
                let open_media_cb = context.callback(Message::OpenMedia);
                let close_media_cb = context.message(Message::CloseMedia);
                let open_status_cb = context
                    .callback(|(sender, index)| Message::OpenStatusViewer(sender, index));
                View::component::<screens::home::HomeScreen>(screens::home::HomeProps {
                    chat_list: Arc::clone(&self.chat_list),
                    archived_list: Arc::clone(&self.archived_list),
                    channel_list: Arc::clone(&self.channel_list),
                    status_groups: Arc::clone(&self.status_groups),
                    typing_by_chat: Arc::clone(&self.typing_by_chat),
                    profile_picture_url: self.profile_picture_url.clone(),
                    render_gen: self.render_gen,
                    messages: Arc::clone(&self.messages),
                    selected_chat_jid: self.selected_chat_jid.clone(),
                    messages_chat_jid: self.messages_chat_jid.clone(),
                    messages_open_generation: self.messages_open_generation,
                    has_older: self.older_available,
                    jump_request: self.jump_request.clone(),
                    left_panel_ratio: self.left_panel_ratio,
                    pane_open: self.pane_open,
                    scheme: self.scheme,
                    on_chat_selected: select_cb,
                    on_load_older: older_cb,
                    on_jump_to_message: jump_cb,
                    on_download_media: download_cb,
                    on_mark_audio_played: mark_audio_played_cb,
                    on_send_text: send_text_cb,
                    on_edit_message: edit_message_cb,
                    on_delete_messages: delete_cb,
                    on_dismiss_error: dismiss_error_cb,
                    error: self.error.clone(),
                    on_left_panel_ratio_changed: ratio_cb,
                    on_open_media: open_media_cb,
                    on_close_media: close_media_cb,
                    on_open_status: open_status_cb,
                })
            }
        };

        let chrome = Border::new()
            .grid_row(0)
            .margin(Thickness::new(frame, frame, frame, 0.0))
            .content(title_bar);

        let body = Border::new()
            .grid_row(1)
            .margin(Thickness::new(frame, 0.0, frame, frame))
            .content(content);

        let mut root_children = vec![
            KeyedView::new("chrome", chrome),
            KeyedView::new("body", body),
        ];
        if is_main
            && let Some(active_id) = self.lightbox_message_id.as_deref()
            && let Some(current_index) = self
                .lightbox_items
                .iter()
                .position(|item| item.message_id == active_id)
        {
            let overlay = View::component::<screens::lightbox::LightboxOverlay>(
                screens::lightbox::LightboxProps {
                    items: Arc::clone(&self.lightbox_items),
                    current_index,
                    on_close: context.message(Message::CloseMedia),
                    on_select_message: context.callback(Message::SelectMedia),
                },
            );
            root_children.push(KeyedView::new(
                "lightbox",
                Border::new().grid_row(0).grid_row_span(2).content(overlay),
            ));
        }
        if is_main
            && let Some((sender_jid, item_index)) = &self.active_status_viewer
        {
            let overlay = View::component::<screens::status_viewer::StatusViewerOverlay>(
                screens::status_viewer::StatusViewerProps {
                    groups: Arc::clone(&self.status_groups),
                    sender_jid: sender_jid.clone(),
                    item_index: *item_index,
                    profile_picture_url: self.profile_picture_url.clone(),
                    key_bridge: self.status_viewer_keys.clone(),
                    on_close: context.message(Message::CloseStatusViewer),
                    on_navigate: context
                        .callback(|(sender, index)| Message::NavigateStatusViewer(sender, index)),
                    on_mark_viewed: context
                        .callback(|(sender, id)| Message::MarkStatusViewed(sender, id)),
                    on_like_status: context.callback(|(sender, id, liked)| {
                        Message::LikeStatus(sender, id, liked)
                    }),
                    on_reply_status: context.callback(|(sender, id, text)| {
                        Message::ReplyToStatus(sender, id, text)
                    }),
                    on_download_media: context.callback(Message::DownloadStatusMedia),
                },
            );
            root_children.push(KeyedView::new(
                "status-viewer",
                Border::new().grid_row(0).grid_row_span(2).content(overlay),
            ));
        }

        let status_keys = self.status_viewer_keys.clone();
        Border::new()
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .on_preview_key_down(RoutedCallback::new(move |info: KeyEventInfo| {
                status_keys.handle_key(info)
            }))
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::STAR])
                    .background(screens::main_background(self.scheme))
                    .keyed_children(root_children),
            )
            .into()
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(_instance_guard) = single_instance::acquire() else {
        return Ok(());
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "prosa=info,whatsapp_rust=warn".into()),
        )
        .init();

    App::run_component::<ProsaApp>(())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message(id: &str, text: &str) -> MessageItem {
        MessageItem {
            id: id.to_string(),
            is_from_me: false,
            is_delivered: true,
            is_read: false,
            is_played: false,
            sender_jid: "123@s.whatsapp.net".to_string(),
            sender_avatar_uri: None,
            text_content: Some(text.to_string()),
            timestamp: 1000,
            push_name: String::new(),
            media_type: String::new(),
            sender_name: "Alice".to_string(),
            sender_saved: true,
            edited_at: None,
            is_deleted: false,
            reactions: Vec::new(),
            quoted: None,
            sticker_uri: None,
            sticker_audio_uri: None,
            sticker_has_audio: false,
            media: None,
        }
    }

    #[test]
    fn update_messages_reuses_unchanged_arcs_and_replaces_changed_ones() {
        let prev = vec![
            Arc::new(sample_message("m1", "hello")),
            Arc::new(sample_message("m2", "world")),
        ];
        let next = vec![
            sample_message("m1", "hello"),
            sample_message("m2", "updated"),
            sample_message("m3", "new"),
        ];

        let updated = update_messages(&prev, next);

        assert_eq!(updated.len(), 3);
        assert!(Arc::ptr_eq(&prev[0], &updated[0]));
        assert!(!Arc::ptr_eq(&prev[1], &updated[1]));
        assert_eq!(updated[1].text_content.as_deref(), Some("updated"));
        assert_eq!(updated[2].id, "m3");
    }

    fn sample_chat(jid: &str) -> ChatListItem {
        ChatListItem {
            jid: jid.to_string(),
            display_name: jid.to_string(),
            contact_saved: false,
            muted: false,
            pinned: false,
            admins_only: false,
            last_message_timestamp: 0,
            last_message: None,
            last_media_type: String::new(),
            last_sender_name: String::new(),
            last_sender_jid: String::new(),
            last_sender_saved: false,
            last_is_from_me: false,
            last_is_delivered: false,
            last_is_read: false,
            unread_count: 0,
            avatar_uri: None,
        }
    }

    fn sample_status_group(sender_jid: &str) -> StatusGroup {
        StatusGroup {
            sender_jid: sender_jid.to_string(),
            is_from_me: false,
            display_name: sender_jid.to_string(),
            contact_saved: false,
            avatar_uri: None,
            latest_timestamp: 0,
            unviewed_count: 0,
            items: Vec::new(),
        }
    }

    #[test]
    fn coalesce_backend_events_keeps_latest_snapshots_and_preserves_order() {
        let events = vec![
            BackendEvent::ChatsUpdated(vec![sample_chat("c1")]),
            BackendEvent::StatusesUpdated(vec![sample_status_group("s1")]),
            BackendEvent::MessagesUpdated {
                jid: "a@s.whatsapp.net".to_string(),
                generation: 1,
                messages: vec![sample_message("a1", "old")],
                older_available: false,
            },
            BackendEvent::LinkStatusChanged(LinkStatus::Connected),
            BackendEvent::MessagesUpdated {
                jid: "b@s.whatsapp.net".to_string(),
                generation: 1,
                messages: vec![sample_message("b1", "only")],
                older_available: true,
            },
            BackendEvent::ChatsUpdated(vec![sample_chat("c2")]),
            BackendEvent::MessagesUpdated {
                jid: "a@s.whatsapp.net".to_string(),
                generation: 1,
                messages: vec![sample_message("a2", "new")],
                older_available: true,
            },
            BackendEvent::MessagesUpdated {
                jid: "a@s.whatsapp.net".to_string(),
                generation: 2,
                messages: vec![sample_message("a3", "gen2")],
                older_available: false,
            },
            BackendEvent::ChatCanonicalized {
                from: "old".to_string(),
                to: "new".to_string(),
            },
            BackendEvent::StatusesUpdated(vec![sample_status_group("s2")]),
        ];

        let coalesced = coalesce_backend_events(events);
        assert_eq!(coalesced.len(), 7);

        assert!(matches!(coalesced[0], BackendEvent::LinkStatusChanged(LinkStatus::Connected)));
        assert!(matches!(
            &coalesced[1],
            BackendEvent::MessagesUpdated { jid, generation: 1, messages, .. }
                if jid == "b@s.whatsapp.net" && messages[0].id == "b1"
        ));
        assert!(matches!(
            &coalesced[2],
            BackendEvent::ChatsUpdated(chats) if chats.len() == 1 && chats[0].jid == "c2"
        ));
        assert!(matches!(
            &coalesced[3],
            BackendEvent::MessagesUpdated { jid, generation: 1, messages, .. }
                if jid == "a@s.whatsapp.net" && messages[0].id == "a2"
        ));
        assert!(matches!(
            &coalesced[4],
            BackendEvent::MessagesUpdated { jid, generation: 2, messages, .. }
                if jid == "a@s.whatsapp.net" && messages[0].id == "a3"
        ));
        assert!(matches!(
            &coalesced[5],
            BackendEvent::ChatCanonicalized { from, to } if from == "old" && to == "new"
        ));
        assert!(matches!(
            &coalesced[6],
            BackendEvent::StatusesUpdated(groups) if groups.len() == 1 && groups[0].sender_jid == "s2"
        ));
    }
}
