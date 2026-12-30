use crate::components::assets::default_avatar_uri;
use crate::protocol::models::{ChatListItem, StatusGroup, TypingParticipant};
use crate::screens::chat_row;
use crate::screens::secondary_text;
use crate::screens::chat_list_background;
use std::collections::HashMap;
use std::sync::Arc;
use windows_reactor::*;

#[derive(Clone)]
pub struct ChatListPanelProps {
    pub title: String,
    pub chats: Arc<[Arc<ChatListItem>]>,
    pub status_groups: Arc<[StatusGroup]>,
    pub typing_by_chat: Arc<HashMap<String, Vec<TypingParticipant>>>,
    pub search_text: String,
    pub selected_chat: Option<String>,
    pub scheme: ColorScheme,
    pub set_search_text: Callback<String>,
    pub set_selected_chat: Callback<String>,
    pub on_open_status: Option<Callback<(String, usize)>>,
}

impl PartialEq for ChatListPanelProps {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && (Arc::ptr_eq(&self.chats, &other.chats) || self.chats == other.chats)
            && (Arc::ptr_eq(&self.status_groups, &other.status_groups)
                || self.status_groups == other.status_groups)
            && (Arc::ptr_eq(&self.typing_by_chat, &other.typing_by_chat)
                || self.typing_by_chat == other.typing_by_chat)
            && self.search_text == other.search_text
            && self.selected_chat == other.selected_chat
            && self.scheme == other.scheme
    }
}

#[derive(Clone)]
struct ChatRowProps {
    item: Arc<ChatListItem>,
    typing: Vec<TypingParticipant>,
    is_selected: bool,
    unviewed_status_index: Option<usize>,
    today: chrono::NaiveDate,
    scheme: ColorScheme,
    set_selected_chat: Callback<String>,
    on_open_status: Option<Callback<(String, usize)>>,
}

impl PartialEq for ChatRowProps {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.item, &other.item) || self.item == other.item)
            && self.typing == other.typing
            && self.is_selected == other.is_selected
            && self.unviewed_status_index == other.unviewed_status_index
            && self.today == other.today
            && self.scheme == other.scheme
    }
}

struct ChatRow;

impl Component for ChatRow {
    type Input = ChatRowProps;
    type Message = ();

    fn create(_input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        Self
    }

    fn update(&mut self, _message: Self::Message, _context: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        chat_row::chat_row(
            input.item.as_ref(),
            &input.typing,
            default_avatar_uri(),
            input.is_selected,
            input.unviewed_status_index,
            chrono::Local::now(),
            input.scheme,
            &input.set_selected_chat,
            input.on_open_status.as_ref(),
        )
    }
}

fn unviewed_status_indices(status_groups: &[StatusGroup]) -> HashMap<&str, usize> {
    status_groups
        .iter()
        .filter(|group| !group.is_from_me && group.unviewed_count > 0)
        .filter_map(|group| {
            let index = group.items.iter().position(|item| !item.is_viewed)?;
            Some((group.sender_jid.as_str(), index))
        })
        .collect()
}

fn build_lower_names(
    prev_chats: &[Arc<ChatListItem>],
    prev_lower: Option<&[Arc<str>]>,
    next_chats: &[Arc<ChatListItem>],
) -> Vec<Arc<str>> {
    if let Some(prev_lower) = prev_lower {
        let by_ptr: HashMap<*const ChatListItem, &Arc<str>> = prev_chats
            .iter()
            .zip(prev_lower.iter())
            .map(|(chat, lower)| (Arc::as_ptr(chat), lower))
            .collect();
        next_chats
            .iter()
            .map(|item| {
                if let Some(lower) = by_ptr.get(&Arc::as_ptr(item)) {
                    Arc::clone(lower)
                } else {
                    Arc::from(item.display_name.to_lowercase())
                }
            })
            .collect()
    } else {
        next_chats
            .iter()
            .map(|item| Arc::from(item.display_name.to_lowercase()))
            .collect()
    }
}

pub struct ChatListPanel {
    cached_chats: Arc<[Arc<ChatListItem>]>,
    cached_lower: Option<Vec<Arc<str>>>,
}

impl Component for ChatListPanel {
    type Input = ChatListPanelProps;
    type Message = ();

    fn create(input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        let cached_lower = if input.search_text.is_empty() {
            None
        } else {
            Some(build_lower_names(&[], None, &input.chats))
        };
        Self {
            cached_chats: Arc::clone(&input.chats),
            cached_lower,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        let chats_changed = !Arc::ptr_eq(&self.cached_chats, &input.chats);
        if input.search_text.is_empty() {
            if chats_changed {
                self.cached_chats = Arc::clone(&input.chats);
                self.cached_lower = None;
            }
        } else if chats_changed || self.cached_lower.is_none() {
            let next_lower = build_lower_names(
                &self.cached_chats,
                self.cached_lower.as_deref(),
                &input.chats,
            );
            self.cached_chats = Arc::clone(&input.chats);
            self.cached_lower = Some(next_lower);
        }
    }

    fn update(&mut self, _message: Self::Message, _context: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let search_empty = input.search_text.is_empty();
        let search_lower = if search_empty {
            String::new()
        } else {
            input.search_text.to_lowercase()
        };

        let scheme = input.scheme;
        let today = chrono::Local::now().date_naive();
        let selected_chat = input.selected_chat.as_deref();
        let status_by_sender = unviewed_status_indices(&input.status_groups);

        let chats_title = TextBlock::new()
            .text(&input.title)
            .font_size(20.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(ThemeBrush::PrimaryText)
            .vertical_alignment(VerticalAlignment::Center);

        let chat_list_header = Grid::new()
            .height(48.0)
            .margin(Thickness::xy(20.0, 5.0))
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
            .margin(Thickness::new(20.0, 12.0, 20.0, 12.0));

        let items: Vec<DataItem> = self
            .cached_chats
            .iter()
            .enumerate()
            .filter(|(index, item)| {
                if search_empty {
                    return true;
                }
                if let Some(lower) = self.cached_lower.as_deref() {
                    lower
                        .get(*index)
                        .is_some_and(|name| name.contains(&search_lower))
                } else {
                    item.display_name.to_lowercase().contains(&search_lower)
                }
            })
            .map(|(_, item)| {
                let jid = item.jid.as_str();
                let is_selected = selected_chat == Some(jid);
                let unviewed_status_index = status_by_sender.get(jid).copied();
                let typing = input
                    .typing_by_chat
                    .get(jid)
                    .cloned()
                    .unwrap_or_default();
                let cell = View::component::<ChatRow>(ChatRowProps {
                    item: Arc::clone(item),
                    typing,
                    is_selected,
                    unviewed_status_index,
                    today,
                    scheme,
                    set_selected_chat: input.set_selected_chat.clone(),
                    on_open_status: input.on_open_status.clone(),
                });
                DataItem::new(jid.to_string(), "").content(cell)
            })
            .collect();

        let list_content: View = if items.is_empty() {
            let empty_message = if search_empty {
                if input.title == "Archived" {
                    "No archived chats"
                } else {
                    "No chats yet"
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::models::StatusItem;

    fn status_item(id: &str, is_viewed: bool) -> StatusItem {
        StatusItem {
            id: id.to_string(),
            sender_jid: "123@s.whatsapp.net".to_string(),
            is_from_me: false,
            text_content: None,
            media_type: "text".to_string(),
            bg_argb: None,
            timestamp: 1000,
            push_name: String::new(),
            is_viewed,
            is_liked: false,
            is_reshared: false,
            view_count: 0,
            viewers: Vec::new(),
            media: None,
        }
    }

    fn status_group(sender_jid: &str, is_from_me: bool, viewed: &[bool]) -> StatusGroup {
        let items: Vec<StatusItem> = viewed
            .iter()
            .enumerate()
            .map(|(i, &is_viewed)| status_item(&format!("s{i}"), is_viewed))
            .collect();
        let unviewed_count = items.iter().filter(|item| !item.is_viewed).count();
        StatusGroup {
            sender_jid: sender_jid.to_string(),
            is_from_me,
            display_name: sender_jid.to_string(),
            contact_saved: false,
            avatar_uri: None,
            latest_timestamp: 1000,
            unviewed_count,
            items,
        }
    }

    #[test]
    fn unviewed_status_indices_picks_first_unviewed_for_contacts_only() {
        let groups = vec![
            status_group("me@s.whatsapp.net", true, &[false, false]),
            status_group("alice@s.whatsapp.net", false, &[true, false, false]),
            status_group("bob@s.whatsapp.net", false, &[true, true]),
            status_group("carol@s.whatsapp.net", false, &[false]),
        ];

        let map = unviewed_status_indices(&groups);

        assert_eq!(map.get("me@s.whatsapp.net"), None);
        assert_eq!(map.get("alice@s.whatsapp.net"), Some(&1));
        assert_eq!(map.get("bob@s.whatsapp.net"), None);
        assert_eq!(map.get("carol@s.whatsapp.net"), Some(&0));
        assert_eq!(map.get("missing@s.whatsapp.net"), None);
    }

    fn sample_chat_arc(jid: &str, name: &str) -> Arc<ChatListItem> {
        Arc::new(ChatListItem {
            jid: jid.to_string(),
            display_name: name.to_string(),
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
        })
    }

    #[test]
    fn build_lower_names_reuses_unchanged_chat_arcs() {
        let prev = vec![
            sample_chat_arc("c1", "Alice"),
            sample_chat_arc("c2", "Bob"),
        ];
        let prev_lower = build_lower_names(&[], None, &prev);
        let next = vec![
            Arc::clone(&prev[0]),
            sample_chat_arc("c2", "Robert"),
        ];

        let next_lower = build_lower_names(&prev, Some(&prev_lower), &next);

        assert!(Arc::ptr_eq(&prev_lower[0], &next_lower[0]));
        assert_eq!(next_lower[0].as_ref(), "alice");
        assert_eq!(next_lower[1].as_ref(), "robert");
    }
}
