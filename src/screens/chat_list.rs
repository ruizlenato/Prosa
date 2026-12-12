use crate::components::assets::default_avatar_uri;
use crate::protocol::models::ChatListItem;
use crate::screens::chat_row;
use crate::screens::secondary_text;
use crate::screens::chat_list_background;
use windows_reactor::*;

pub fn chat_list_panel(
    title: &str,
    chats: &[ChatListItem],
    search_text: &str,
    set_search_text: &Callback<String>,
    selected_chat: &Option<String>,
    set_selected_chat: &Callback<String>,
    scheme: ColorScheme,
) -> View {
    let search_lower = search_text.to_lowercase();
    let filtered_chats: Vec<ChatListItem> = chats
        .iter()
        .filter(|item| item.display_name.to_lowercase().contains(&search_lower))
        .cloned()
        .collect();

    let fallback_uri = default_avatar_uri();

    let chats_title = TextBlock::new()
        .text(title)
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
        .text(search_text)
        .placeholder_text("Search or start new chat")
        .on_text_changed({
            let set_search_text = set_search_text.clone();
            move |text: std::rc::Rc<str>| {
                let _ = set_search_text.call(text.to_string());
            }
        })
        .grid_row(1)
        .margin(Thickness::new(3.0, 6.0, 3.0, 10.0));

    let list_content: View = if filtered_chats.is_empty() {
        let empty_message = if search_text.is_empty() {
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
        let name_max_chars: usize = 28;
        let preview_max_chars: usize = 42;

        let items: Vec<DataItem> = filtered_chats
            .into_iter()
            .map(|item| {
                let is_selected = selected_chat.as_ref() == Some(&item.jid);
                let jid = item.jid.clone();
                let cell = chat_row::chat_row(
                    item,
                    fallback_uri,
                    name_max_chars,
                    preview_max_chars,
                    is_selected,
                    scheme,
                    set_selected_chat,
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
