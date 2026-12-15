use crate::components::assets::default_avatar_uri;
use crate::protocol::models::{ChatListItem, TypingParticipant};
use crate::screens::chat_row;
use crate::screens::secondary_text;
use crate::screens::chat_list_background;
use std::collections::HashMap;
use std::sync::Arc;
use windows_reactor::*;

#[derive(Clone)]
pub struct ChatListPanelProps {
    pub title: String,
    pub chats: Arc<[ChatListItem]>,
    pub typing_by_chat: Arc<HashMap<String, Vec<TypingParticipant>>>,
    pub search_text: String,
    pub selected_chat: Option<String>,
    pub scheme: ColorScheme,
    pub set_search_text: Callback<String>,
    pub set_selected_chat: Callback<String>,
}

impl PartialEq for ChatListPanelProps {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && (Arc::ptr_eq(&self.chats, &other.chats) || self.chats == other.chats)
            && (Arc::ptr_eq(&self.typing_by_chat, &other.typing_by_chat)
                || self.typing_by_chat == other.typing_by_chat)
            && self.search_text == other.search_text
            && self.selected_chat == other.selected_chat
            && self.scheme == other.scheme
    }
}

pub struct ChatListPanel;

impl Component for ChatListPanel {
    type Input = ChatListPanelProps;
    type Message = ();

    fn create(_input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        Self
    }

    fn update(&mut self, _message: Self::Message, _context: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let search_empty = input.search_text.is_empty();
        let search_lower = if search_empty {
            String::new()
        } else {
            input.search_text.to_lowercase()
        };
        let filtered: Vec<&ChatListItem> = input
            .chats
            .iter()
            .filter(|item| {
                search_empty || item.display_name.to_lowercase().contains(&search_lower)
            })
            .collect();

        let fallback_uri = default_avatar_uri();
        let scheme = input.scheme;

        let chats_title = TextBlock::new()
            .text(&input.title)
            .font_size(20.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(ThemeBrush::PrimaryText)
            .vertical_alignment(VerticalAlignment::Center);

        let chat_list_header = Grid::new()
            .height(48.0)
            .margin(Thickness::xy(16.0, 5.0))
            .grid_row(0)
            .children((chats_title,));

        let search_box = TextBox::new()
            .text(&input.search_text)
            .placeholder_text("Search or start new chat")
            .height(32.0)
            .on_text_changed({
                let set_search_text = input.set_search_text.clone();
                move |text: std::rc::Rc<str>| {
                    let _ = set_search_text.call(text.to_string());
                }
            })
            .grid_row(1)
            .margin(Thickness::new(8.0, 12.0, 8.0, 12.0));

        let list_content: View = if filtered.is_empty() {
            let empty_message = if search_empty {
                "No chats yet"
            } else {
                "No matching chats"
            };
            ScrollViewer::new()
                .grid_row(2)
                .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
                .content(
                    StackPanel::new()
                        .vertical_alignment(VerticalAlignment::Center)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .children((
                            TextBlock::new()
                                .text(empty_message)
                                .foreground(secondary_text(scheme))
                                .font_size(14.0)
                                .horizontal_alignment(HorizontalAlignment::Center)
                                .vertical_alignment(VerticalAlignment::Center),
                        )),
                )
                .into()
        } else {
            let now = chrono::Local::now();
            let items: Vec<DataItem> = filtered
                .into_iter()
                .map(|item| {
                    let is_selected = input.selected_chat.as_ref() == Some(&item.jid);
                    let jid = item.jid.clone();
                    let typing = input
                        .typing_by_chat
                        .get(&jid)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let cell = chat_row::chat_row(
                        item,
                        typing,
                        fallback_uri,
                        is_selected,
                        now,
                        scheme,
                        &input.set_selected_chat,
                    );
                    DataItem::new(jid, "").content(cell)
                })
                .collect();

            ListView::new()
                .selection_mode(ListViewSelectionMode::None)
                .grid_row(2)
                .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
                .items(items)
                .into()
        };

        Border::new()
            .background(chat_list_background(scheme))
            .corner_radius(CornerRadius::new(7.0, 0.0, 0.0, 0.0))
            .padding(Thickness::new(12.0, 0.0, 12.0, 0.0))
            .grid_column(0)
            .vertical_alignment(VerticalAlignment::Stretch)
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Auto, GridLength::STAR])
                    .children((chat_list_header, search_box, list_content)),
            )
            .into()
    }
}
