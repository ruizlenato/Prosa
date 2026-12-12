use crate::components::assets::default_avatar_uri;
use crate::protocol::models::{ChatListItem, MessageItem};
use crate::screens::chat_detail;
use crate::screens::chat_list;
use crate::screens::chat_row::avatar_placeholder;
use crate::screens::{badge_fill, badge_text, layer_fill, secondary_text};
use windows_reactor::*;

#[derive(Clone)]
pub struct HomeProps {
    pub chat_list: Vec<ChatListItem>,
    pub channel_list: Vec<ChatListItem>,
    pub profile_picture_url: Option<String>,
    pub render_gen: u64,
    pub messages: Vec<MessageItem>,
    pub messages_open_generation: u64,
    pub has_older: bool,
    pub pane_open: bool,
    pub scheme: ColorScheme,
    pub on_chat_selected: Callback<String>,
    pub on_load_older: Callback<String>,
}

impl PartialEq for HomeProps {
    fn eq(&self, other: &Self) -> bool {
        self.chat_list == other.chat_list
            && self.channel_list == other.channel_list
            && self.profile_picture_url == other.profile_picture_url
            && self.render_gen == other.render_gen
            && self.messages == other.messages
            && self.messages_open_generation == other.messages_open_generation
            && self.has_older == other.has_older
            && self.pane_open == other.pane_open
            && self.scheme == other.scheme
    }
}

#[derive(Clone)]
pub enum HomeMessage {
    PaneReady,
    NavSelected(Option<String>),
    SearchChanged(String),
    SelectChat(String),
    DragStart,
    DragEnter(bool),
    DragEnd,
    DragMove(f64),
}

pub struct HomeScreen {
    pane_ready: bool,
    selected_nav: String,
    search_text: String,
    selected_chat: Option<String>,
    list_width: f64,
    is_dragging: bool,
    on_chat_selected: Callback<String>,
}

impl Component for HomeScreen {
    type Input = HomeProps;
    type Message = HomeMessage;

    fn create(input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        Self {
            pane_ready: false,
            selected_nav: "chats".to_string(),
            search_text: String::new(),
            selected_chat: None,
            list_width: 340.0,
            is_dragging: false,
            on_chat_selected: input.on_chat_selected.clone(),
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        self.on_chat_selected = input.on_chat_selected.clone();
    }

    fn update(&mut self, message: Self::Message, _context: &ComponentContext<Self>) {
        match message {
            HomeMessage::PaneReady => self.pane_ready = true,
            HomeMessage::NavSelected(tag) => {
                if let Some(tag) = tag {
                    self.selected_nav = tag;
                }
            }
            HomeMessage::SearchChanged(text) => self.search_text = text,
            HomeMessage::SelectChat(jid) => {
                self.selected_chat = Some(jid.clone());
                (self.on_chat_selected).call(jid);
            }
            HomeMessage::DragStart => self.is_dragging = true,
            HomeMessage::DragEnter(pressed) => {
                if pressed {
                    self.is_dragging = true;
                }
            }
            HomeMessage::DragEnd => self.is_dragging = false,
            HomeMessage::DragMove(x) => {
                if self.is_dragging {
                    self.list_width = x.clamp(280.0, 500.0);
                }
            }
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

        let set_search_text = context.callback(HomeMessage::SearchChanged);
        let set_selected_chat = context.callback(HomeMessage::SelectChat);

        let content: View = if self.selected_nav == "channels" {
            let active: &Vec<ChatListItem> = &input.channel_list;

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

            let channel_list_panel = chat_list::chat_list_panel(
                "Canais",
                &input.channel_list,
                &self.search_text,
                &set_search_text,
                &self.selected_chat,
                &set_selected_chat,
                scheme,
            );

            let channel_detail = chat_detail::chat_detail(
                selected_chat_name.as_deref(),
                selected_chat_avatar.as_deref(),
                &input.messages,
                input.messages_open_generation,
                input.has_older,
                &input.on_load_older,
                self.selected_chat.as_deref().unwrap_or_default(),
                selected_chat_saved,
                scheme,
            );

            let splitter = Border::new()
                .width(1.5)
                .background(layer_fill(scheme))
                .grid_column(1)
                .vertical_alignment(VerticalAlignment::Stretch)
                .horizontal_alignment(HorizontalAlignment::Center)
                .on_pointer_pressed(context.callback(|_| HomeMessage::DragStart))
                .on_pointer_entered(context.callback(|info: PointerEventInfo| {
                    HomeMessage::DragEnter(info.is_left_button_pressed)
                }))
                .content(TextBlock::new().text(""));

            split_grid(
                self.list_width,
                (channel_list_panel, splitter.into(), channel_detail),
                context,
            )
        } else if self.selected_nav == "chats" {
            let selected_chat_name = self.selected_chat.as_ref().and_then(|jid| {
                input
                    .chat_list
                    .iter()
                    .find(|item| &item.jid == jid)
                    .map(|item| item.display_name.clone())
            });
            let selected_chat_avatar = self.selected_chat.as_ref().and_then(|jid| {
                input
                    .chat_list
                    .iter()
                    .find(|item| &item.jid == jid)
                    .and_then(|item| item.avatar_uri.clone())
            });
            let selected_chat_saved = self
                .selected_chat
                .as_ref()
                .and_then(|jid| {
                    input
                        .chat_list
                        .iter()
                        .find(|item| &item.jid == jid)
                        .map(|item| item.contact_saved)
                })
                .unwrap_or(false);

            let chat_list_panel = chat_list::chat_list_panel(
                "Chats",
                &input.chat_list,
                &self.search_text,
                &set_search_text,
                &self.selected_chat,
                &set_selected_chat,
                scheme,
            );

            let chat_detail = chat_detail::chat_detail(
                selected_chat_name.as_deref(),
                selected_chat_avatar.as_deref(),
                &input.messages,
                input.messages_open_generation,
                input.has_older,
                &input.on_load_older,
                self.selected_chat.as_deref().unwrap_or_default(),
                selected_chat_saved,
                scheme,
            );

            let splitter = Border::new()
                .width(1.5)
                .background(layer_fill(scheme))
                .grid_column(1)
                .vertical_alignment(VerticalAlignment::Stretch)
                .horizontal_alignment(HorizontalAlignment::Center)
                .on_pointer_pressed(context.callback(|_| HomeMessage::DragStart))
                .on_pointer_entered(context.callback(|info: PointerEventInfo| {
                    HomeMessage::DragEnter(info.is_left_button_pressed)
                }))
                .content(TextBlock::new().text(""));

            split_grid(
                self.list_width,
                (chat_list_panel, splitter.into(), chat_detail),
                context,
            )
        } else {
            Border::new()
                .background(ThemeBrush::CardBackground)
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
        Border::new().content(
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
                .pane_footer(profile_footer(scheme, profile_uri, input.pane_open)),
        )
        .into()
    }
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
        .margin(Thickness::new(0.0, 0.0, 0.0, 2.0))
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

fn split_grid(
    list_width: f64,
    children: (View, View, View),
    context: &ViewContext<HomeScreen>,
) -> View {
    Border::new()
        .on_pointer_moved(context.callback(|info: PointerEventInfo| {
            HomeMessage::DragMove(info.x)
        }))
        .on_pointer_released(context.callback(|_| HomeMessage::DragEnd))
        .content(
            Grid::new()
                .columns([
                    GridLength::Pixel(list_width),
                    GridLength::Auto,
                    GridLength::STAR,
                ])
                .children(children),
        )
        .into()
}

fn nav_item(
    label: &str,
    tag: &str,
    icon: Symbol,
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
