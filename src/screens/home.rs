use crate::components::assets::default_avatar_uri;
use crate::protocol::models::{
    ChatListItem, EditingMessage, MessageDeleteTarget, MessageItem, QuotedMessage, StatusGroup,
    TypingParticipant, selection_can_revoke_for_everyone,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use crate::screens::chat_detail;
use crate::screens::chat_list;
use crate::screens::chat_row::avatar_placeholder;
use crate::screens::status;
use crate::screens::{
    badge_fill, badge_text, chat_canvas_background, contact_display_title, layer_fill,
    secondary_text,
};
use windows::Foundation::{TimeSpan, Uri};
use windows::Media::Core::MediaSource;
use windows::Media::Playback::MediaPlayer;
use windows::core::HSTRING;
use windows_reactor::*;

pub const DEFAULT_LEFT_PANEL_WIDTH: f64 = 366.0;
pub const MIN_LEFT_PANEL_WIDTH: f64 = 260.0;
pub const MAX_LEFT_PANEL_WIDTH: f64 = 640.0;
const MIN_CONVERSATION_WIDTH: f64 = 380.0;

#[derive(Clone)]
pub struct HomeProps {
    pub chat_list: Arc<[Arc<ChatListItem>]>,
    pub archived_list: Arc<[Arc<ChatListItem>]>,
    pub channel_list: Arc<[Arc<ChatListItem>]>,
    pub status_groups: Arc<[StatusGroup]>,
    pub typing_by_chat: Arc<HashMap<String, Vec<TypingParticipant>>>,
    pub profile_picture_url: Option<String>,
    pub render_gen: u64,
    pub messages: Arc<[Arc<MessageItem>]>,
    pub selected_chat_jid: Option<String>,
    pub messages_chat_jid: Option<String>,
    pub messages_open_generation: u64,
    pub has_older: bool,
    pub jump_request: Option<(u64, String)>,
    pub left_panel_width: f64,
    pub pane_open: bool,
    pub scheme: ColorScheme,
    pub on_chat_selected: Callback<String>,
    pub on_load_older: Callback<String>,
    pub on_jump_to_message: Callback<(String, String)>,
    pub on_download_media: Callback<String>,
    pub on_mark_audio_played: Callback<(String, String, String)>,
    pub on_send_text: Callback<(String, String, Option<QuotedMessage>)>,
    pub on_edit_message: Callback<(String, String, String)>,
    pub on_delete_messages: Callback<(String, Vec<MessageDeleteTarget>, bool)>,
    pub on_dismiss_error: Callback<()>,
    pub error: Option<String>,
    pub on_left_panel_width_changed: Callback<f64>,
    pub on_open_media: Callback<String>,
    pub on_close_media: Callback<()>,
    pub on_open_status: Callback<(String, usize)>,
}

impl PartialEq for HomeProps {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.chat_list, &other.chat_list) || self.chat_list == other.chat_list)
            && (Arc::ptr_eq(&self.archived_list, &other.archived_list)
                || self.archived_list == other.archived_list)
            && (Arc::ptr_eq(&self.channel_list, &other.channel_list)
                || self.channel_list == other.channel_list)
            && (Arc::ptr_eq(&self.status_groups, &other.status_groups)
                || self.status_groups == other.status_groups)
            && (Arc::ptr_eq(&self.typing_by_chat, &other.typing_by_chat)
                || self.typing_by_chat == other.typing_by_chat)
            && self.profile_picture_url == other.profile_picture_url
            && self.render_gen == other.render_gen
            && (Arc::ptr_eq(&self.messages, &other.messages) || self.messages == other.messages)
            && self.selected_chat_jid == other.selected_chat_jid
            && self.messages_chat_jid == other.messages_chat_jid
            && self.messages_open_generation == other.messages_open_generation
            && self.has_older == other.has_older
            && self.jump_request == other.jump_request
            && (self.left_panel_width - other.left_panel_width).abs() < 0.1
            && self.pane_open == other.pane_open
            && self.scheme == other.scheme
            && self.error == other.error
    }
}

#[derive(Clone)]
pub enum HomeMessage {
    PaneReady,
    NavSelected(Option<String>),
    SearchChanged(String),
    SelectChat(String),
    OpenStatus(String, usize),
    OpenMedia(String),
    PanelMetrics(ScrollViewMetrics),
    DragStart,
    DragEnter(bool),
    SplitterExited,
    DragEnd,
    DragMove { x: f64, pressed: bool },
    StartReply(QuotedMessage),
    CancelReply,
    StartEdit(EditingMessage),
    CancelEdit,
    TypeToFocus(char),
    StartSelect(String),
    ToggleSelect(String),
    CancelSelect,
    RequestDelete(Vec<String>),
    DeleteDialogClosed(ContentDialogResult),
    AudioToggle(String),
    AudioCycleSpeed(String),
    AudioSeek(String, f64),
    CloseAudio,
    OpenAudioChat,
    DismissError,
}

struct ActiveAudioTrack {
    chat_jid: String,
    chat_name: String,
    message_id: String,
    sender_jid: String,
    avatar_uri: Option<String>,
    is_from_me: bool,
    is_played: bool,
    is_ptt: bool,
    duration_secs: u32,
    waveform: Option<Vec<u8>>,
}

pub struct HomeScreen {
    pane_ready: bool,
    selected_nav: String,
    search_text: String,
    selected_chat: Option<String>,
    last_prop_selected_chat: Option<String>,
    reply_by_chat: HashMap<String, QuotedMessage>,
    editing_message: Option<EditingMessage>,
    composer_focus_gen: u64,
    typed_char_event: Option<(u64, char)>,
    composer_focused: Arc<AtomicBool>,
    left_panel_width: f64,
    panel_width: f64,
    panel_probe: ElementRef<ScrollView>,
    _panel_observation: ElementObservation,
    splitter_hovered: bool,
    is_dragging: bool,
    selection_mode: bool,
    selected_message_ids: Vec<String>,
    delete_request: Option<Vec<String>>,
    on_chat_selected: Callback<String>,
    on_download_media: Callback<String>,
    on_mark_audio_played: Callback<(String, String, String)>,
    on_left_panel_width_changed: Callback<f64>,
    on_open_media: Callback<String>,
    on_close_media: Callback<()>,
    on_open_status: Callback<(String, usize)>,
    audio_player: Option<MediaPlayer>,
    active_audio: Option<ActiveAudioTrack>,
    audio_revision: u64,
    audio_rate: f64,
    audio_pending_play: Option<(String, String)>,
}

impl Drop for HomeScreen {
    fn drop(&mut self) {
        if let Some(player) = self.audio_player.take() {
            let _ = player.Pause();
            let _ = player.Close();
        }
    }
}

fn build_audio_track(
    input: &HomeProps,
    chat_jid: &str,
    msg: &MessageItem,
) -> Option<(ActiveAudioTrack, Option<String>, bool)> {
    let att = msg.media.as_ref()?;
    if !att.is_audio || att.is_view_once {
        return None;
    }
    let chat_item = input
        .chat_list
        .iter()
        .chain(input.archived_list.iter())
        .chain(input.channel_list.iter())
        .find(|c| c.jid == chat_jid);
    let chat_name = chat_item
        .map(|c| contact_display_title(chat_jid, &c.display_name, c.contact_saved))
        .unwrap_or_else(|| "Voice message".to_string());
    let avatar_uri = msg
        .sender_avatar_uri
        .clone()
        .or_else(|| chat_item.and_then(|c| c.avatar_uri.clone()));
    let track = ActiveAudioTrack {
        chat_jid: chat_jid.to_string(),
        chat_name,
        message_id: msg.id.clone(),
        sender_jid: msg.sender_jid.clone(),
        avatar_uri,
        is_from_me: msg.is_from_me,
        is_played: msg.is_played,
        is_ptt: att.is_ptt,
        duration_secs: att.duration_secs.unwrap_or(0),
        waveform: att.waveform.clone(),
    };
    Some((track, att.uri.clone(), att.downloading))
}

impl HomeScreen {
    fn cancel_selection(&mut self) {
        self.selection_mode = false;
        self.selected_message_ids.clear();
        self.delete_request = None;
    }

    fn stop_audio(&mut self) {
        if let Some(player) = self.audio_player.take() {
            let _ = player.Pause();
            let _ = player.Close();
        }
        self.active_audio = None;
        self.audio_pending_play = None;
        self.audio_revision = self.audio_revision.wrapping_add(1);
    }

    fn start_audio_track(&mut self, mut track: ActiveAudioTrack, uri: &str) {
        if self.audio_player.is_none() {
            self.audio_player = MediaPlayer::new().ok();
        }
        let Some(ref player) = self.audio_player else {
            return;
        };
        let Ok(win_uri) = Uri::CreateUri(&HSTRING::from(uri)) else {
            return;
        };
        let Ok(source) = MediaSource::CreateFromUri(&win_uri) else {
            return;
        };
        if player.SetSource(&source).is_ok() {
            if let Ok(session) = player.PlaybackSession() {
                let _ = session.SetPlaybackRate(self.audio_rate);
            }
            if player.Play().is_ok() && !track.is_from_me && !track.is_played {
                track.is_played = true;
                self.on_mark_audio_played.call((
                    track.chat_jid.clone(),
                    track.message_id.clone(),
                    track.sender_jid.clone(),
                ));
            }
            self.active_audio = Some(track);
            self.audio_revision = self.audio_revision.wrapping_add(1);
        }
    }
}

impl Component for HomeScreen {
    type Input = HomeProps;
    type Message = HomeMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let panel_probe = ElementRef::new();
        let observed = context.callback(HomeMessage::PanelMetrics);
        let panel_observation = panel_probe.observe_view(move |metrics| observed.call(metrics));
        Self {
            pane_ready: false,
            selected_nav: "chats".to_string(),
            search_text: String::new(),
            selected_chat: input.selected_chat_jid.clone(),
            last_prop_selected_chat: input.selected_chat_jid.clone(),
            reply_by_chat: HashMap::new(),
            editing_message: None,
            composer_focus_gen: 0,
            typed_char_event: None,
            composer_focused: Arc::new(AtomicBool::new(false)),
            left_panel_width: input.left_panel_width,
            panel_width: 852.0,
            panel_probe,
            _panel_observation: panel_observation,
            splitter_hovered: false,
            is_dragging: false,
            selection_mode: false,
            selected_message_ids: Vec::new(),
            delete_request: None,
            on_chat_selected: input.on_chat_selected.clone(),
            on_download_media: input.on_download_media.clone(),
            on_mark_audio_played: input.on_mark_audio_played.clone(),
            on_left_panel_width_changed: input.on_left_panel_width_changed.clone(),
            on_open_media: input.on_open_media.clone(),
            on_close_media: input.on_close_media.clone(),
            on_open_status: input.on_open_status.clone(),
            audio_player: None,
            active_audio: None,
            audio_revision: 0,
            audio_rate: 1.0,
            audio_pending_play: None,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        self.on_chat_selected = input.on_chat_selected.clone();
        self.on_download_media = input.on_download_media.clone();
        self.on_mark_audio_played = input.on_mark_audio_played.clone();
        self.on_left_panel_width_changed = input.on_left_panel_width_changed.clone();
        self.on_open_media = input.on_open_media.clone();
        self.on_close_media = input.on_close_media.clone();
        self.on_open_status = input.on_open_status.clone();
        if !self.is_dragging {
            self.left_panel_width = input.left_panel_width;
        }
        if input.selected_chat_jid != self.last_prop_selected_chat {
            if self.selected_chat == self.last_prop_selected_chat {
                self.selected_chat = input.selected_chat_jid.clone();
            }
            self.last_prop_selected_chat = input.selected_chat_jid.clone();
        }
        if !self.selected_message_ids.is_empty() && self.selected_chat == input.messages_chat_jid {
            let valid_ids: HashSet<&str> = input.messages.iter().map(|m| m.id.as_str()).collect();
            self.selected_message_ids
                .retain(|id| valid_ids.contains(id.as_str()));
            if self.selected_message_ids.is_empty() {
                self.selection_mode = false;
            }
        }
        let pending_ready = self.audio_pending_play.as_ref().and_then(|(jid, msg_id)| {
            if input.messages_chat_jid.as_deref() != Some(jid.as_str()) {
                return None;
            }
            let msg = input.messages.iter().find(|m| &m.id == msg_id)?;
            let (track, Some(uri), _) = build_audio_track(input, jid, msg)? else {
                return None;
            };
            Some((track, uri))
        });
        if let Some((track, uri)) = pending_ready {
            self.audio_pending_play = None;
            self.start_audio_track(track, &uri);
        }
        let deleted_active = self.active_audio.as_ref().is_some_and(|track| {
            input.messages_chat_jid.as_deref() == Some(track.chat_jid.as_str())
                && input
                    .messages
                    .iter()
                    .any(|m| m.id == track.message_id && m.is_deleted)
        });
        if deleted_active {
            self.stop_audio();
        }
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        match message {
            HomeMessage::PaneReady => self.pane_ready = true,
            HomeMessage::NavSelected(tag) => {
                if let Some(tag) = tag {
                    self.selected_nav = tag;
                    (self.on_close_media).call(());
                    self.cancel_selection();
                }
            }
            HomeMessage::SearchChanged(text) => self.search_text = text,
            HomeMessage::SelectChat(jid) => {
                self.selected_chat = Some(jid.clone());
                (self.on_close_media).call(());
                self.editing_message = None;
                self.composer_focus_gen = self.composer_focus_gen.wrapping_add(1);
                self.typed_char_event = None;
                self.composer_focused.store(false, Ordering::Release);
                self.cancel_selection();
                (self.on_chat_selected).call(jid);
            }
            HomeMessage::OpenStatus(sender, index) => {
                (self.on_open_status).call((sender, index));
            }
            HomeMessage::OpenMedia(message_id) => {
                (self.on_open_media).call(message_id);
            }
            HomeMessage::PanelMetrics(metrics) => {
                if metrics.viewport_width > 0.0
                    && (metrics.viewport_width - self.panel_width).abs() > 0.5
                {
                    self.panel_width = metrics.viewport_width;
                }
            }
            HomeMessage::DragStart => {
                self.is_dragging = true;
                self.splitter_hovered = true;
            }
            HomeMessage::DragEnter(pressed) => {
                self.splitter_hovered = true;
                if pressed {
                    self.is_dragging = true;
                }
            }
            HomeMessage::SplitterExited => self.splitter_hovered = false,
            HomeMessage::DragEnd => {
                if self.is_dragging {
                    self.is_dragging = false;
                    (self.on_left_panel_width_changed).call(self.left_panel_width);
                }
            }
            HomeMessage::DragMove { x, pressed } => {
                if self.is_dragging {
                    if !pressed {
                        self.is_dragging = false;
                        (self.on_left_panel_width_changed).call(self.left_panel_width);
                    } else {
                        self.left_panel_width = clamp_left_panel_width(self.panel_width, x);
                    }
                }
            }
            HomeMessage::StartReply(quoted) => {
                if let Some(ref jid) = self.selected_chat {
                    self.editing_message = None;
                    self.reply_by_chat.insert(jid.clone(), quoted);
                    self.composer_focus_gen = self.composer_focus_gen.wrapping_add(1);
                }
            }
            HomeMessage::CancelReply => {
                if let Some(ref jid) = self.selected_chat {
                    self.reply_by_chat.remove(jid);
                }
            }
            HomeMessage::StartEdit(editing) => {
                if let Some(ref jid) = self.selected_chat {
                    self.reply_by_chat.remove(jid);
                    self.editing_message = Some(editing);
                    self.composer_focus_gen = self.composer_focus_gen.wrapping_add(1);
                }
            }
            HomeMessage::CancelEdit => {
                self.editing_message = None;
            }
            HomeMessage::TypeToFocus(ch) => {
                self.composer_focus_gen = self.composer_focus_gen.wrapping_add(1);
                self.typed_char_event = Some((self.composer_focus_gen, ch));
            }
            HomeMessage::StartSelect(message_id) => {
                self.selection_mode = true;
                self.selected_message_ids = vec![message_id];
                (self.on_close_media).call(());
            }
            HomeMessage::ToggleSelect(message_id) => {
                if !self.selection_mode {
                    return;
                }
                if let Some(index) = self
                    .selected_message_ids
                    .iter()
                    .position(|id| id == &message_id)
                {
                    self.selected_message_ids.remove(index);
                } else {
                    self.selected_message_ids.push(message_id);
                }
            }
            HomeMessage::CancelSelect => self.cancel_selection(),
            HomeMessage::RequestDelete(ids) => {
                if !ids.is_empty() {
                    self.delete_request = Some(ids);
                }
            }
            HomeMessage::DeleteDialogClosed(result) => {
                let Some(ids) = self.delete_request.take() else {
                    return;
                };
                let input = context.input();
                let for_everyone = match result {
                    ContentDialogResult::Primary => selection_can_revoke_for_everyone(
                        &input.messages,
                        &ids,
                        chrono::Utc::now().timestamp_millis(),
                    ),
                    ContentDialogResult::Secondary => false,
                    _ => return,
                };
                let targets: Vec<MessageDeleteTarget> = input
                    .messages
                    .iter()
                    .filter(|m| !m.is_deleted && ids.contains(&m.id))
                    .map(|m| MessageDeleteTarget {
                        message_id: m.id.clone(),
                        sender_jid: m.sender_jid.clone(),
                        is_from_me: m.is_from_me,
                        timestamp: m.timestamp,
                    })
                    .collect();
                self.cancel_selection();
                if !targets.is_empty()
                    && let Some(jid) = self.selected_chat.clone()
                {
                    input.on_delete_messages.call((jid, targets, for_everyone));
                }
            }
            HomeMessage::AudioToggle(message_id) => {
                if self
                    .active_audio
                    .as_ref()
                    .is_some_and(|track| track.message_id == message_id)
                {
                    if let Some(ref player) = self.audio_player
                        && let Ok(session) = player.PlaybackSession()
                    {
                        if session.PlaybackState().is_ok_and(chat_detail::audio_running) {
                            let _ = player.Pause();
                        } else {
                            let _ = session.SetPlaybackRate(self.audio_rate);
                            let _ = player.Play();
                        }
                        self.audio_revision = self.audio_revision.wrapping_add(1);
                    }
                } else {
                    let target = {
                        let input = context.input();
                        input
                            .messages_chat_jid
                            .as_deref()
                            .or(self.selected_chat.as_deref())
                            .and_then(|chat_jid| {
                                let msg = input.messages.iter().find(|m| m.id == message_id)?;
                                build_audio_track(input, chat_jid, msg)
                            })
                    };
                    if let Some((track, Some(uri), _)) = target {
                        self.audio_pending_play = None;
                        self.start_audio_track(track, &uri);
                    } else if let Some((track, None, downloading)) = target
                        && !downloading
                    {
                        self.audio_pending_play = Some((track.chat_jid, message_id.clone()));
                        self.on_download_media.call(message_id);
                    }
                }
            }
            HomeMessage::AudioCycleSpeed(message_id) => {
                self.audio_rate = chat_detail::next_playback_rate(self.audio_rate);
                if self
                    .active_audio
                    .as_ref()
                    .is_some_and(|track| track.message_id == message_id)
                    && let Some(ref player) = self.audio_player
                    && let Ok(session) = player.PlaybackSession()
                {
                    let _ = session.SetPlaybackRate(self.audio_rate);
                }
                self.audio_revision = self.audio_revision.wrapping_add(1);
            }
            HomeMessage::AudioSeek(message_id, fraction) => {
                if self
                    .active_audio
                    .as_ref()
                    .is_some_and(|track| track.message_id == message_id)
                    && let Some(ref player) = self.audio_player
                    && let Ok(session) = player.PlaybackSession()
                    && let Ok(duration) = session.NaturalDuration()
                    && duration.duration > 0
                {
                    let ts = TimeSpan {
                        duration: (fraction.clamp(0.0, 1.0) * duration.duration as f64) as i64,
                    };
                    let _ = session.SetPosition(ts);
                    self.audio_revision = self.audio_revision.wrapping_add(1);
                }
            }
            HomeMessage::CloseAudio => self.stop_audio(),
            HomeMessage::OpenAudioChat => {
                if let Some(chat_jid) = self.active_audio.as_ref().map(|a| a.chat_jid.clone()) {
                    let is_archived = context
                        .input()
                        .archived_list
                        .iter()
                        .any(|c| c.jid == chat_jid);
                    self.selected_nav = if is_archived {
                        "archived".to_string()
                    } else {
                        "chats".to_string()
                    };
                    self.selected_chat = Some(chat_jid.clone());
                    (self.on_close_media).call(());
                    self.composer_focus_gen = self.composer_focus_gen.wrapping_add(1);
                    self.typed_char_event = None;
                    self.composer_focused.store(false, Ordering::Release);
                    self.cancel_selection();
                    (self.on_chat_selected).call(chat_jid);
                }
            }
            HomeMessage::DismissError => context.input().on_dismiss_error.call(()),
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let scheme = input.scheme;

        let pane_ready = self.pane_ready;
        let sender = context.sender();
        context.use_effect("pane-open-initialization", pane_ready, move || {
            if !pane_ready {
                let _ = sender.send(HomeMessage::PaneReady);
            }
            None
        });

        let fallback_avatar = default_avatar_uri();
        let profile_uri = input.profile_picture_url.as_deref().unwrap_or(fallback_avatar);

        let unread_total: i64 = input.chat_list.iter().map(|item| item.unread_count).sum();
        let chats_badge = if unread_total > 0 {
            Some(if unread_total > 999 {
                "999+".to_string()
            } else {
                unread_total.to_string()
            })
        } else {
            None
        };
        let archived_unread_total: i64 = input
            .archived_list
            .iter()
            .map(|item| item.unread_count)
            .sum();
        let archived_badge = if archived_unread_total > 0 {
            Some(if archived_unread_total > 999 {
                "999+".to_string()
            } else {
                archived_unread_total.to_string()
            })
        } else {
            None
        };
        let unviewed_status_contacts = input
            .status_groups
            .iter()
            .filter(|g| !g.is_from_me && g.unviewed_count > 0)
            .count();
        let status_badge = if unviewed_status_contacts > 0 {
            Some(unviewed_status_contacts.to_string())
        } else {
            None
        };

        let set_search_text = context.callback(HomeMessage::SearchChanged);
        let set_selected_chat = context.callback(HomeMessage::SelectChat);
        let left_width = clamp_left_panel_width(self.panel_width, self.left_panel_width);
        let active_reply = self
            .selected_chat
            .as_ref()
            .and_then(|jid| self.reply_by_chat.get(jid));
        let active_edit = self.editing_message.as_ref();
        let on_reply = context.callback(HomeMessage::StartReply);
        let on_cancel_reply = context.callback(|_| HomeMessage::CancelReply);
        let on_start_edit = context.callback(HomeMessage::StartEdit);
        let on_cancel_edit = context.callback(|_| HomeMessage::CancelEdit);
        let on_type_to_focus = context.callback(HomeMessage::TypeToFocus);
        let selection = chat_detail::MessageSelection {
            active: self.selection_mode,
            selected: Arc::from(self.selected_message_ids.as_slice()),
            on_start: context.callback(HomeMessage::StartSelect),
            on_toggle: context.callback(HomeMessage::ToggleSelect),
            on_cancel: context.message(HomeMessage::CancelSelect),
            on_delete: context.callback(HomeMessage::RequestDelete),
        };

        let audio_callbacks = chat_detail::AudioCallbacks {
            on_toggle: context.callback(HomeMessage::AudioToggle),
            on_cycle_speed: context.callback(HomeMessage::AudioCycleSpeed),
            on_seek: context.callback(|(id, ratio)| HomeMessage::AudioSeek(id, ratio)),
        };
        let active_audio_control = self.active_audio.as_ref().and_then(|track| {
            self.audio_player
                .clone()
                .map(|player| chat_detail::AudioControl {
                    message_id: track.message_id.clone(),
                    player,
                    revision: self.audio_revision,
                    rate: self.audio_rate,
                })
        });
        let chat_audio_control = if self
            .active_audio
            .as_ref()
            .is_some_and(|t| self.selected_chat.as_deref() == Some(t.chat_jid.as_str()))
        {
            active_audio_control.as_ref()
        } else {
            None
        };
        let out_of_chat_bar: Option<View> = match (&self.active_audio, &active_audio_control) {
            (Some(track), Some(control))
                if (self.selected_nav != "chats" && self.selected_nav != "archived")
                    || self.selected_chat.as_deref() != Some(track.chat_jid.as_str()) =>
            {
                Some(View::component::<chat_detail::OutOfChatAudioBar>(
                    chat_detail::OutOfChatAudioProps {
                        chat_name: track.chat_name.clone(),
                        avatar_uri: track.avatar_uri.clone(),
                        is_from_me: track.is_from_me,
                        is_played: track.is_played,
                        is_ptt: track.is_ptt,
                        duration_secs: track.duration_secs,
                        waveform: track.waveform.clone(),
                        control: control.clone(),
                        panel_width: left_width,
                        scheme,
                        on_open_chat: context.message(HomeMessage::OpenAudioChat),
                        on_close: context.message(HomeMessage::CloseAudio),
                        on_toggle: audio_callbacks.on_toggle.clone(),
                        on_cycle_speed: audio_callbacks.on_cycle_speed.clone(),
                        on_seek: audio_callbacks.on_seek.clone(),
                    },
                ))
            }
            _ => None,
        };

        let messages_loaded_for_selected =
            self.selected_chat.is_some() && self.selected_chat == input.messages_chat_jid;
        let empty_messages: Arc<[Arc<MessageItem>]> = Arc::from([]);
        let active_messages = if messages_loaded_for_selected {
            &input.messages
        } else {
            &empty_messages
        };
        let active_has_older = messages_loaded_for_selected && input.has_older;
        let active_jump_request = if messages_loaded_for_selected {
            input.jump_request.as_ref()
        } else {
            None
        };
        let messages_loading = self.selected_chat.is_some() && !messages_loaded_for_selected;

        let content: View = if self.selected_nav == "channels" {
            let active: &[Arc<ChatListItem>] = &input.channel_list;

            let selected_chat_name = self.selected_chat.as_ref().and_then(|jid| {
                active
                    .iter()
                    .find(|item| &item.jid == jid)
                    .map(|item| item.display_name.clone())
            });
            let selected_chat_avatar = self.selected_chat.as_ref().and_then(|jid| {
                active
                    .iter()
                    .find(|item| &item.jid == jid)
                    .and_then(|item| item.avatar_uri.clone())
            });
            let selected_chat_saved = self
                .selected_chat
                .as_ref()
                .and_then(|jid| {
                    active
                        .iter()
                        .find(|item| &item.jid == jid)
                        .map(|item| item.contact_saved)
                })
                .unwrap_or(false);

            let channel_list_panel = View::component::<chat_list::ChatListPanel>(chat_list::ChatListPanelProps {
                title: "Canais".to_string(),
                chats: Arc::clone(&input.channel_list),
                status_groups: Arc::from([]),
                typing_by_chat: Arc::clone(&input.typing_by_chat),
                search_text: self.search_text.clone(),
                selected_chat: self.selected_chat.clone(),
                scheme,
                set_search_text: set_search_text.clone(),
                set_selected_chat: set_selected_chat.clone(),
                on_open_status: None,
            });

            let selected_typing = self
                .selected_chat
                .as_ref()
                .and_then(|jid| input.typing_by_chat.get(jid))
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let on_open_media = context.callback(HomeMessage::OpenMedia);
            let channel_detail = chat_detail::chat_detail(
                selected_chat_name.as_deref(),
                selected_chat_avatar.as_deref(),
                active_messages,
                input.messages_open_generation,
                messages_loading,
                active_has_older,
                active_jump_request,
                selected_typing,
                &input.on_load_older,
                &input.on_jump_to_message,
                &input.on_download_media,
                &on_open_media,
                &input.on_send_text,
                &input.on_edit_message,
                active_reply,
                active_edit,
                self.composer_focus_gen,
                self.typed_char_event,
                &self.composer_focused,
                &on_type_to_focus,
                &on_reply,
                &on_cancel_reply,
                &on_start_edit,
                &on_cancel_edit,
                self.selected_chat.as_deref().unwrap_or_default(),
                selected_chat_saved,
                true,
                chat_audio_control,
                &audio_callbacks,
                &selection,
                scheme,
            );

            let splitter = panel_splitter(scheme, self.splitter_hovered, self.is_dragging, context);

            split_grid(
                left_width,
                &self.panel_probe,
                (channel_list_panel, splitter, channel_detail),
                out_of_chat_bar,
                context,
            )
        } else if self.selected_nav == "chats" || self.selected_nav == "archived" {
            let is_archived = self.selected_nav == "archived";
            let active_list = if is_archived {
                &input.archived_list
            } else {
                &input.chat_list
            };
            let list_title = if is_archived { "Archived" } else { "Chats" };
            let selected_item = self.selected_chat.as_ref().and_then(|jid| {
                active_list
                    .iter()
                    .chain(input.chat_list.iter())
                    .chain(input.archived_list.iter())
                    .find(|item| &item.jid == jid)
            });
            let selected_chat_name = selected_item.map(|item| item.display_name.clone());
            let selected_chat_avatar = selected_item.and_then(|item| item.avatar_uri.clone());
            let selected_chat_saved = selected_item.map(|item| item.contact_saved).unwrap_or(false);
            let selected_chat_admins_only =
                selected_item.map(|item| item.admins_only).unwrap_or(false);

            let on_open_status =
                context.callback(|(sender, index)| HomeMessage::OpenStatus(sender, index));
            let chat_list_panel = View::component::<chat_list::ChatListPanel>(chat_list::ChatListPanelProps {
                title: list_title.to_string(),
                chats: Arc::clone(active_list),
                status_groups: Arc::clone(&input.status_groups),
                typing_by_chat: Arc::clone(&input.typing_by_chat),
                search_text: self.search_text.clone(),
                selected_chat: self.selected_chat.clone(),
                scheme,
                set_search_text,
                set_selected_chat,
                on_open_status: Some(on_open_status),
            });

            let selected_typing = self
                .selected_chat
                .as_ref()
                .and_then(|jid| input.typing_by_chat.get(jid))
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let on_open_media = context.callback(HomeMessage::OpenMedia);
            let chat_detail = chat_detail::chat_detail(
                selected_chat_name.as_deref(),
                selected_chat_avatar.as_deref(),
                active_messages,
                input.messages_open_generation,
                messages_loading,
                active_has_older,
                active_jump_request,
                selected_typing,
                &input.on_load_older,
                &input.on_jump_to_message,
                &input.on_download_media,
                &on_open_media,
                &input.on_send_text,
                &input.on_edit_message,
                active_reply,
                active_edit,
                self.composer_focus_gen,
                self.typed_char_event,
                &self.composer_focused,
                &on_type_to_focus,
                &on_reply,
                &on_cancel_reply,
                &on_start_edit,
                &on_cancel_edit,
                self.selected_chat.as_deref().unwrap_or_default(),
                selected_chat_saved,
                selected_chat_admins_only,
                chat_audio_control,
                &audio_callbacks,
                &selection,
                scheme,
            );

            let splitter = panel_splitter(scheme, self.splitter_hovered, self.is_dragging, context);

            split_grid(
                left_width,
                &self.panel_probe,
                (chat_list_panel, splitter, chat_detail),
                out_of_chat_bar,
                context,
            )
        } else if self.selected_nav == "status" {
            let on_open_status =
                context.callback(|(sender, index)| HomeMessage::OpenStatus(sender, index));
            let list_panel = status::status_list_panel(
                &input.status_groups,
                input.profile_picture_url.as_deref(),
                scheme,
                &on_open_status,
            );
            let detail_panel = status::status_detail_panel(scheme);
            let splitter = panel_splitter(scheme, self.splitter_hovered, self.is_dragging, context);
            split_grid(
                left_width,
                &self.panel_probe,
                (list_panel, splitter, detail_panel),
                out_of_chat_bar,
                context,
            )
        } else {
            Border::new()
                .background(chat_canvas_background(scheme))
                .content(
                    StackPanel::new()
                        .spacing(16.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .children((
                            TextBlock::new()
                                .text("Select a chat")
                                .font_size(20.0)
                                .foreground(ThemeBrush::PrimaryText)
                                .horizontal_alignment(HorizontalAlignment::Center),
                            TextBlock::new()
                                .text("Choose a conversation from the list to start messaging.")
                                .font_size(14.0)
                                .foreground(secondary_text(scheme))
                                .horizontal_alignment(HorizontalAlignment::Center)
                                .text_wrapping(TextWrapping::Wrap),
                        )),
                )
                .into()
        };

        let navigation = NavigationView::new()
            .open_pane_length(230.0)
            .pane_display_mode(NavigationViewPaneDisplayMode::Left);
        let navigation = if self.pane_ready {
            navigation.is_pane_open(input.pane_open)
        } else {
            navigation
        };
        let base_view: View = Border::new()
            .content(
                navigation
                    .is_settings_visible(false)
                    .is_back_button_visible(NavigationViewBackButtonVisible::Collapsed)
                    .is_pane_toggle_button_visible(false)
                    .on_selected_tag_changed(context.callback(|tag: Option<std::rc::Rc<str>>| {
                        HomeMessage::NavSelected(tag.map(|tag| tag.to_string()))
                    }))
                    .keyed_menu_items([
                        KeyedView::new(
                            "chats",
                            nav_item(
                                "Chats",
                                "chats",
                                Symbol::Message,
                                self.selected_nav == "chats",
                                chats_badge.as_deref(),
                                scheme,
                            ),
                        ),
                        KeyedView::new(
                            "status",
                            nav_item(
                                "Status",
                                "status",
                                Icon::path(status::STATUS_ICON_PATH),
                                self.selected_nav == "status",
                                status_badge.as_deref(),
                                scheme,
                            ),
                        ),
                        KeyedView::new(
                            "channels",
                            nav_item(
                                "Canais",
                                "channels",
                                Symbol::Volume,
                                self.selected_nav == "channels",
                                None,
                                scheme,
                            ),
                        ),
                    ])
                    .content(content)
                    .pane_footer(sidebar_footer(
                        scheme,
                        profile_uri,
                        input.pane_open,
                        self.selected_nav == "archived",
                        archived_badge.as_deref(),
                        context.callback(|_| {
                            HomeMessage::NavSelected(Some("archived".to_string()))
                        }),
                    )),
            )
            .into();

        let mut root_children = vec![KeyedView::new("main", base_view)];
        if let Some(error) = &input.error {
            root_children.push(KeyedView::new(
                "error",
                InfoBar::new()
                    .severity(InfoBarSeverity::Error)
                    .message(error)
                    .is_open(true)
                    .is_closable(true)
                    .on_closed(context.message(HomeMessage::DismissError))
                    .vertical_alignment(VerticalAlignment::Bottom)
                    .margin(Thickness::new(12.0, 0.0, 12.0, 12.0)),
            ));
        }
        let delete_ids = self.delete_request.clone().unwrap_or_default();
        let can_revoke = selection_can_revoke_for_everyone(
            &input.messages,
            &delete_ids,
            chrono::Utc::now().timestamp_millis(),
        );
        let delete_title = if delete_ids.len() > 1 {
            format!("Delete {} messages?", delete_ids.len())
        } else {
            "Delete message?".to_string()
        };
        let delete_body = if can_revoke {
            "You can delete messages for everyone or just for yourself."
        } else {
            "This has no effect on your recipients' chats."
        };
        let delete_dialog = ContentDialog::new()
            .title(delete_title)
            .content(
                TextBlock::new()
                    .text(delete_body)
                    .text_wrapping(TextWrapping::Wrap),
            )
            .primary_button_text(if can_revoke {
                "Delete for everyone"
            } else {
                "Delete for me"
            })
            .secondary_button_text(if can_revoke { "Delete for me" } else { "" })
            .close_button_text("Cancel")
            .default_button(ContentDialogButton::Close)
            .is_open(self.delete_request.is_some())
            .on_closed(context.callback(HomeMessage::DeleteDialogClosed));

        Grid::new()
            .keyed_children(root_children)
            .content_dialog(delete_dialog)
            .into()
    }
}

fn archived_footer_item(
    scheme: ColorScheme,
    pane_open: bool,
    selected: bool,
    badge: Option<&str>,
    on_select: Callback<()>,
) -> View {
    let selected_bg = match scheme {
        ColorScheme::Light => Color::argb(0x0B, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x10, 0xFF, 0xFF, 0xFF),
    };
    let mut children: Vec<KeyedView> = Vec::with_capacity(4);
    if selected {
        children.push(KeyedView::new(
            "indicator",
            Border::new()
                .width(3.0)
                .height(16.0)
                .corner_radius(1.5)
                .background(badge_fill(scheme))
                .grid_column(0)
                .horizontal_alignment(HorizontalAlignment::Left)
                .vertical_alignment(VerticalAlignment::Center),
        ));
    }
    children.push(KeyedView::new(
        "icon",
        FontIcon::new()
            .glyph("\u{E7B8}")
            .font_size(16.0)
            .foreground(ThemeBrush::PrimaryText)
            .grid_column(0)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center),
    ));
    if pane_open {
        children.push(KeyedView::new(
            "label",
            TextBlock::new()
                .text("Archived chats")
                .foreground(ThemeBrush::PrimaryText)
                .grid_column(1)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness::new(4.0, -2.0, 0.0, 0.0)),
        ));
        if let Some(text) = badge {
            children.push(KeyedView::new(
                "badge",
                Border::new()
                    .background(badge_fill(scheme))
                    .corner_radius(8.0)
                    .min_width(16.0)
                    .height(16.0)
                    .padding(Thickness::new(3.0, 0.0, 3.0, 0.0))
                    .margin(Thickness::new(0.0, 0.0, 8.0, 0.0))
                    .grid_column(2)
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .vertical_alignment(VerticalAlignment::Center)
                    .content(
                        TextBlock::new()
                            .text(text)
                            .font_size(11.0)
                            .foreground(badge_text(scheme))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center),
                    ),
            ));
        }
    }
    Border::new()
        .height(40.0)
        .margin(Thickness::new(4.0, 2.0, 4.0, 2.0))
        .corner_radius(4.0)
        .background(if selected {
            selected_bg
        } else {
            Color::transparent()
        })
        .on_pointer_released(move |_| {
            on_select.call(());
        })
        .content(
            Grid::new()
                .columns([GridLength::Pixel(40.0), GridLength::STAR, GridLength::Auto])
                .keyed_children(children),
        )
        .into()
}

fn footer_separator(scheme: ColorScheme) -> View {
    let color = match scheme {
        ColorScheme::Light => Color::argb(0x18, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x18, 0xFF, 0xFF, 0xFF),
    };
    Border::new()
        .height(1.0)
        .margin(Thickness::new(10.0, 4.0, 10.0, 4.0))
        .background(color)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .into()
}

fn sidebar_footer(
    scheme: ColorScheme,
    profile_uri: &str,
    pane_open: bool,
    archived_selected: bool,
    archived_badge: Option<&str>,
    on_select_archived: Callback<()>,
) -> View {
    StackPanel::new()
        .orientation(Orientation::Vertical)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .children((
            archived_footer_item(
                scheme,
                pane_open,
                archived_selected,
                archived_badge,
                on_select_archived,
            ),
            footer_separator(scheme),
            profile_footer(scheme, profile_uri, pane_open),
        ))
        .into()
}

fn profile_footer(scheme: ColorScheme, profile_uri: &str, pane_open: bool) -> View {
    let (width, size, radius) = if pane_open {
        (None, 27.0, 13.5)
    } else {
        (Some(48.0), 24.0, 12.0)
    };

    let avatar_cell = Border::new()
        .width(48.0)
        .vertical_alignment(VerticalAlignment::Center)
        .content(avatar_placeholder(profile_uri, size, radius, scheme));

    let label = TextBlock::new()
        .text(if pane_open { "Perfil" } else { "" })
        .foreground(ThemeBrush::PrimaryText)
        .vertical_alignment(VerticalAlignment::Center)
        .margin(Thickness::new(4.0, -2.0, 8.0, 0.0));

    let footer = Border::new()
        .horizontal_alignment(HorizontalAlignment::Left)
        .vertical_alignment(VerticalAlignment::Bottom)
        .margin(Thickness::new(0.0, 4.0, 0.0, 6.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .children((avatar_cell, label)),
        );
    let footer = if let Some(width) = width {
        footer.width(width)
    } else {
        footer
    };
    footer.into()
}

fn clamp_left_panel_width(panel_width: f64, width: f64) -> f64 {
    let requested = if width.is_finite() {
        width
    } else {
        DEFAULT_LEFT_PANEL_WIDTH
    };
    if panel_width <= 0.0 {
        return requested.clamp(MIN_LEFT_PANEL_WIDTH, MAX_LEFT_PANEL_WIDTH);
    }
    let max_px = (panel_width - MIN_CONVERSATION_WIDTH)
        .clamp(MIN_LEFT_PANEL_WIDTH, MAX_LEFT_PANEL_WIDTH);
    requested.clamp(MIN_LEFT_PANEL_WIDTH, max_px)
}

fn splitter_line_style(scheme: ColorScheme, hovered: bool, dragging: bool) -> (f64, Color) {
    let alpha = if dragging {
        0x44
    } else if hovered {
        0x28
    } else {
        return (1.0, layer_fill(scheme));
    };
    let color = match scheme {
        ColorScheme::Light => Color::argb(alpha, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(alpha, 0xFF, 0xFF, 0xFF),
    };
    (2.0, color)
}

fn panel_splitter(
    scheme: ColorScheme,
    hovered: bool,
    dragging: bool,
    context: &ViewContext<HomeScreen>,
) -> View {
    let (line_width, line_color) = splitter_line_style(scheme, hovered, dragging);
    Border::new()
        .width(14.0)
        .margin(Thickness::new(-6.0, 0.0, -7.0, 0.0))
        .background(Color::transparent())
        .grid_column(1)
        .vertical_alignment(VerticalAlignment::Stretch)
        .horizontal_alignment(HorizontalAlignment::Left)
        .on_pointer_pressed(context.callback(|_| HomeMessage::DragStart))
        .on_pointer_entered(context.callback(|info: PointerEventInfo| {
            HomeMessage::DragEnter(info.is_left_button_pressed)
        }))
        .on_pointer_exited(context.callback(|_| HomeMessage::SplitterExited))
        .content(
            Border::new()
                .width(line_width)
                .background(line_color)
                .vertical_alignment(VerticalAlignment::Stretch)
                .horizontal_alignment(HorizontalAlignment::Center)
                .content(TextBlock::new().text("")),
        )
        .into()
}

fn split_grid(
    list_width: f64,
    panel_probe: &ElementRef<ScrollView>,
    children: (View, View, View),
    out_of_chat_audio: Option<View>,
    context: &ViewContext<HomeScreen>,
) -> View {
    let probe: View = ScrollView::new()
        .element_ref(panel_probe)
        .grid_column(0)
        .grid_column_span(3)
        .height(0.0)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .vertical_alignment(VerticalAlignment::Top)
        .into();

    let mut left_children = vec![KeyedView::new("left-panel", children.0)];
    if let Some(bar) = out_of_chat_audio {
        left_children.push(KeyedView::new("out-of-chat-audio", bar));
    }
    let left_column: View = Grid::new()
        .grid_column(0)
        .keyed_children(left_children)
        .into();

    Border::new()
        .on_pointer_moved(context.callback(|info: PointerEventInfo| HomeMessage::DragMove {
            x: info.x,
            pressed: info.is_left_button_pressed,
        }))
        .on_pointer_released(context.callback(|_| HomeMessage::DragEnd))
        .content(
            Grid::new()
                .columns([
                    GridLength::Pixel(list_width),
                    GridLength::Auto,
                    GridLength::STAR,
                ])
                .children((probe, left_column, children.2, children.1)),
        )
        .into()
}

fn nav_item(
    label: &str,
    tag: &str,
    icon: impl Into<Icon>,
    selected: bool,
    badge: Option<&str>,
    scheme: ColorScheme,
) -> View {
    let label = TextBlock::new()
        .text(label)
        .foreground(ThemeBrush::PrimaryText)
        .margin(Thickness::new(4.0, -2.0, 0.0, 0.0));

    let badge: View = match badge {
        Some(text) => Border::new()
            .background(badge_fill(scheme))
            .corner_radius(8.0)
            .min_width(16.0)
            .height(16.0)
            .padding(Thickness::new(3.0, 0.0, 3.0, 0.0))
            .grid_column(1)
            .horizontal_alignment(HorizontalAlignment::Right)
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                TextBlock::new()
                    .text(text)
                    .font_size(11.0)
                    .foreground(badge_text(scheme))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            )
            .into(),
        None => TextBlock::new().into(),
    };

    NavigationViewItem::new()
        .tag(tag)
        .is_selected(selected)
        .icon(icon)
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .children((label, badge)),
        )
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_panel_width_stays_fixed_and_clamps_to_available_space() {
        assert!((clamp_left_panel_width(900.0, DEFAULT_LEFT_PANEL_WIDTH) - 366.0).abs() < 0.01);
        assert!((clamp_left_panel_width(1280.0, DEFAULT_LEFT_PANEL_WIDTH) - 366.0).abs() < 0.01);
        assert!((clamp_left_panel_width(1920.0, DEFAULT_LEFT_PANEL_WIDTH) - 366.0).abs() < 0.01);
        assert!((clamp_left_panel_width(700.0, DEFAULT_LEFT_PANEL_WIDTH) - 320.0).abs() < 0.01);
        assert!((clamp_left_panel_width(600.0, DEFAULT_LEFT_PANEL_WIDTH) - 260.0).abs() < 0.01);
    }

    #[test]
    fn drag_x_clamps_left_panel_width() {
        assert!((clamp_left_panel_width(1000.0, 400.0) - 400.0).abs() < 0.01);
        assert!((clamp_left_panel_width(1000.0, 100.0) - 260.0).abs() < 0.01);
        assert!((clamp_left_panel_width(1000.0, 900.0) - 620.0).abs() < 0.01);
        assert!((clamp_left_panel_width(1920.0, 900.0) - 640.0).abs() < 0.01);
        assert!((clamp_left_panel_width(0.0, 400.0) - 400.0).abs() < 0.01);
        assert!((clamp_left_panel_width(1280.0, f64::NAN) - 366.0).abs() < 0.01);
    }
}
