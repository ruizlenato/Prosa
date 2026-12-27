#![windows_subsystem = "console"]

mod components;
mod diagnostics;
mod protocol;
mod safety;
mod screens;
mod single_instance;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use protocol::models::{
    ChatListItem, MessageDeleteTarget, MessageItem, QuotedMessage, TypingParticipant,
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
    SendText(String, String, Option<QuotedMessage>),
    DeleteMessages(String, Vec<MessageDeleteTarget>, bool),
    DismissError,
    LeftPanelRatioChanged(f64),
    OpenMedia(String),
    CloseMedia,
    SelectMedia(String),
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
    chat_list: Arc<[ChatListItem]>,
    channel_list: Arc<[ChatListItem]>,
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

fn wrap_messages(messages: Vec<MessageItem>) -> Arc<[Arc<MessageItem>]> {
    messages.into_iter().map(Arc::new).collect()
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
        let mut messages_changed = false;
        while let Ok(event) = self.backend.try_recv() {
            self.render_gen = self.render_gen.wrapping_add(1);
            match event {
                BackendEvent::LinkStatusChanged(status) => match status {
                    LinkStatus::Welcome => {
                        self.screen = AppScreen::Welcome;
                        self.qr_image_path = None;
                        self.profile_picture_url = None;
                        self.chat_list = Arc::from([]);
                        self.typing_by_chat = Arc::new(HashMap::new());
                        self.messages = Arc::from([]);
                        self.messages_chat_jid = None;
                        self.selected_chat_jid = None;
                        self.lightbox_message_id = None;
                        self.lightbox_items = Arc::from([]);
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
                        self.screen = AppScreen::Welcome;
                    }
                },
                BackendEvent::ChatsUpdated(chats) => {
                    self.chat_list = Arc::from(chats);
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
                        self.messages = wrap_messages(messages);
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
                        self.messages = wrap_messages(messages);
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
                        self.messages = wrap_messages(messages);
                        self.messages_chat_jid = Some(jid);
                        self.older_available = older_available;
                        self.jump_seq = self.jump_seq.wrapping_add(1);
                        self.jump_request = Some((self.jump_seq, target_id));
                        messages_changed = true;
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
            channel_list: Arc::from([]),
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
                if self.messages.iter().any(|m| m.id == target_id) {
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
            Message::SendText(jid, text, reply_to) => {
                self.backend.send(Command::SendText {
                    jid,
                    text,
                    reply_to,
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
                let send_text_cb = context
                    .callback(|(jid, text, reply_to)| Message::SendText(jid, text, reply_to));
                let ratio_cb = context.callback(Message::LeftPanelRatioChanged);
                let delete_cb = context.callback(|(jid, targets, for_everyone)| {
                    Message::DeleteMessages(jid, targets, for_everyone)
                });
                let dismiss_error_cb = context.message(Message::DismissError);
                let open_media_cb = context.callback(Message::OpenMedia);
                let close_media_cb = context.message(Message::CloseMedia);
                View::component::<screens::home::HomeScreen>(screens::home::HomeProps {
                    chat_list: Arc::clone(&self.chat_list),
                    channel_list: Arc::clone(&self.channel_list),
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
                    on_send_text: send_text_cb,
                    on_delete_messages: delete_cb,
                    on_dismiss_error: dismiss_error_cb,
                    error: self.error.clone(),
                    on_left_panel_ratio_changed: ratio_cb,
                    on_open_media: open_media_cb,
                    on_close_media: close_media_cb,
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

        Grid::new()
            .rows([GridLength::Auto, GridLength::STAR])
            .background(screens::main_background(self.scheme))
            .keyed_children(root_children)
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
