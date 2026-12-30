use crate::components::assets::{delivered_tick_uri, read_tick_uri, sent_tick_uri};
use crate::protocol::models::{ChatListItem, TypingKind, TypingParticipant};
use crate::screens::chat_detail::media_label;
use crate::screens::{badge_text, contact_display_title, image, jid_phone, snippet_text, subtle_fill};
use windows_reactor::*;

fn format_timestamp(ts_ms: i64, now: chrono::DateTime<chrono::Local>) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let dt = match chrono::DateTime::from_timestamp_millis(ts_ms) {
        Some(dt) => dt.with_timezone(&chrono::Local),
        None => return String::new(),
    };
    let diff_days = (now - dt).num_days();
    if diff_days == 0 {
        dt.format("%H:%M").to_string()
    } else if diff_days < 7 {
        dt.format("%a").to_string()
    } else {
        dt.format("%d/%m/%Y").to_string()
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let truncated: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{truncated}…")
    }
}

fn bold_close(chars: &[char], open: usize) -> Option<usize> {
    let mut index = open + 1;
    while index < chars.len() {
        if chars[index] == '*' {
            if index == open + 1 {
                return None;
            }
            let content = &chars[open + 1..index];
            if content.iter().any(|c| *c == '*') {
                return None;
            }
            if content[0].is_whitespace() || content[content.len() - 1].is_whitespace() {
                return None;
            }
            return Some(index);
        }
        index += 1;
    }
    None
}

fn preview_segments(text: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let mut segments: Vec<(String, bool)> = Vec::new();
    let mut plain = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '*' {
            if let Some(close) = bold_close(&chars, index) {
                let content: String = chars[index + 1..close].iter().collect();
                if !plain.is_empty() {
                    segments.push((std::mem::take(&mut plain), false));
                }
                segments.push((content, true));
                index = close + 1;
                continue;
            }
        }
        plain.push(chars[index]);
        index += 1;
    }
    if !plain.is_empty() {
        segments.push((plain, false));
    }
    if segments.is_empty() {
        segments.push((text.to_string(), false));
    }
    segments
}

fn preview_block(text: &str, bold: bool, scheme: ColorScheme) -> TextBlock {
    let weight = if bold {
        FontWeight::SEMI_BOLD
    } else {
        FontWeight::NORMAL
    };
    TextBlock::new()
        .text(text)
        .font_size(13.0)
        .font_weight(weight)
        .foreground(snippet_text(scheme))
        .text_wrapping(TextWrapping::NoWrap)
        .text_trimming(TextTrimming::CharacterEllipsis)
        .max_lines(1)
        .grid_column(0)
        .vertical_alignment(VerticalAlignment::Center)
}

fn preview_view(preview: &str, prefix: Option<String>, scheme: ColorScheme) -> View {
    let mut spans: Vec<(String, bool)> = Vec::new();
    let has_prefix = prefix.is_some();
    if let Some(prefix) = prefix {
        spans.push((prefix, false));
    }
    let body_start = spans.len();
    spans.extend(preview_segments(preview));
    if spans.len() == 1 {
        let (text, bold) = &spans[0];
        return preview_block(text, *bold, scheme).into();
    }
    let count = spans.len();
    let mut columns: Vec<GridLength> = Vec::with_capacity(count);
    for index in 0..count {
        if index + 1 == count {
            columns.push(GridLength::STAR);
        } else {
            columns.push(GridLength::Auto);
        }
    }
    let blocks: Vec<KeyedView> = spans
        .iter()
        .enumerate()
        .map(|(index, (text, bold))| {
            let mut block = preview_block(text, *bold, scheme).grid_column(index as i32);
            if has_prefix && index == body_start {
                block = block.margin(Thickness::new(4.0, 0.0, 0.0, 0.0));
            }
            KeyedView::new(format!("preview-{index}"), block)
        })
        .collect();
    Grid::new()
        .columns(columns)
        .grid_column(0)
        .vertical_alignment(VerticalAlignment::Center)
        .keyed_children(blocks)
        .into()
}

fn preview_text(item: &ChatListItem) -> String {
    let body = item.last_message.as_deref().unwrap_or("");
    if body.is_empty() {
        let media_type = item.last_media_type.as_str();
        if media_type.is_empty() || media_type == "text" {
            return "No messages".to_string();
        }
        return media_label(media_type).to_string();
    }
    let flat: String = body
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let squeezed = flat.split(' ').filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
    truncate(&squeezed, 160)
}

fn timestamp_unread(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0x1B, 0x87, 0x55),
        ColorScheme::Dark => Color::rgb(0x1D, 0xAA, 0x61),
    }
}

fn selected_fill(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x14, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x59, 0xA8, 0xA8, 0xA8),
    }
}

pub(crate) fn avatar_placeholder(
    uri: &str,
    size: f64,
    corner_radius: f64,
    scheme: ColorScheme,
) -> View {
    Border::new()
        .width(size)
        .height(size)
        .corner_radius(corner_radius)
        .background(subtle_fill(scheme))
        .content(
            image(uri)
                .stretch(Stretch::UniformToFill)
                .vertical_alignment(VerticalAlignment::Center)
                .horizontal_alignment(HorizontalAlignment::Center),
        )
        .into()
}

pub(crate) fn typing_status_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0x1B, 0x87, 0x55),
        ColorScheme::Dark => Color::rgb(0x1D, 0xAA, 0x61),
    }
}

pub(crate) fn typing_preview_text(chat_jid: &str, participants: &[TypingParticipant]) -> Option<String> {
    let first = participants.first()?;
    let verb = if participants
        .iter()
        .any(|p| p.kind == TypingKind::RecordingAudio)
    {
        "recording audio..."
    } else {
        "typing..."
    };
    if !chat_jid.ends_with("@g.us") {
        return Some(verb.to_string());
    }
    let label = if !first.display_name.is_empty() {
        if first.saved {
            first.display_name.clone()
        } else {
            format!("~ {}", first.display_name)
        }
    } else {
        let phone = jid_phone(&first.sender_jid);
        if phone.is_empty() {
            "Someone".to_string()
        } else {
            phone
        }
    };
    if participants.len() == 1 {
        Some(format!("{label} is {verb}"))
    } else {
        Some(format!("{label} and {} others are {verb}", participants.len() - 1))
    }
}

fn group_sender_prefix(item: &ChatListItem) -> Option<String> {
    if !item.jid.ends_with("@g.us") || item.last_is_from_me {
        return None;
    }
    if !item.last_sender_name.is_empty() {
        return Some(if item.last_sender_saved {
            format!("{}: ", item.last_sender_name)
        } else {
            format!("~ {}: ", item.last_sender_name)
        });
    }
    let phone = jid_phone(&item.last_sender_jid);
    if phone.is_empty() {
        None
    } else {
        Some(format!("{phone}: "))
    }
}

pub fn chat_row(
    item: &ChatListItem,
    typing: &[TypingParticipant],
    fallback_uri: &str,
    is_selected: bool,
    unviewed_status_index: Option<usize>,
    now: chrono::DateTime<chrono::Local>,
    scheme: ColorScheme,
    set_selected_chat: &Callback<String>,
    on_open_status: Option<&Callback<(String, usize)>>,
) -> View {
    let display_name = contact_display_title(&item.jid, &item.display_name, item.contact_saved);
    let typing_text = typing_preview_text(&item.jid, typing);
    let preview = preview_text(item);
    let sender_prefix = group_sender_prefix(item);
    let timestamp = format_timestamp(item.last_message_timestamp, now);
    let unread = item.unread_count;

    let unread_cell: View = if unread > 0 {
        let badge_label = if unread > 999 {
            "999+".to_string()
        } else {
            unread.to_string()
        };
        let badge_padding = if badge_label.len() > 1 {
            Thickness::new(5.0, 0.0, 5.0, 0.0)
        } else {
            Thickness::new(0.0, 0.0, 0.0, 0.0)
        };
        let unread_badge = TextBlock::new()
            .text(&badge_label)
            .font_size(11.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(badge_text(scheme))
            .margin(Thickness::new(0.0, 0.0, 0.0, 1.0))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center);
        Border::new()
            .background(Color::rgb(0x1D, 0xAA, 0x61))
            .corner_radius(9.0)
            .min_width(18.0)
            .height(18.0)
            .padding(badge_padding)
            .margin(Thickness::new(7.0, 0.0, 0.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .content(unread_badge)
            .into()
    } else {
        TextBlock::new().into()
    };

    let muted_icon: View = if item.muted {
        FontIcon::new()
            .glyph("\u{E74F}")
            .font_size(13.0)
            .foreground(snippet_text(scheme))
            .margin(Thickness::new(7.0, 0.0, 0.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    } else {
        TextBlock::new().into()
    };

    let pin_icon: View = if item.pinned {
        FontIcon::new()
            .glyph("\u{E718}")
            .font_size(11.5)
            .foreground(snippet_text(scheme))
            .margin(Thickness::new(7.0, 0.0, 0.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    } else {
        TextBlock::new().into()
    };

    let flags_strip = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .height(18.0)
        .min_width(14.0)
        .vertical_alignment(VerticalAlignment::Top)
        .grid_column(1)
        .children((muted_icon, pin_icon, unread_cell));

    let timestamp_style = if unread > 0 {
        (timestamp_unread(scheme), FontWeight::SEMI_BOLD)
    } else {
        (snippet_text(scheme), FontWeight::NORMAL)
    };

    let title_row = Grid::new()
        .columns([GridLength::STAR, GridLength::Auto])
        .grid_row(0)
        .vertical_alignment(VerticalAlignment::Bottom)
        .margin(Thickness::new(0.0, 0.0, 0.0, 1.0))
        .children((
            TextBlock::new()
                .text(&display_name)
                .font_size(14.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .line_height(20.0)
                .foreground(ThemeBrush::PrimaryText)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .max_lines(1)
                .vertical_alignment(VerticalAlignment::Center),
            TextBlock::new()
                .text(&timestamp)
                .font_size(12.0)
                .font_weight(timestamp_style.1)
                .line_height(16.0)
                .foreground(timestamp_style.0)
                .margin(Thickness::new(14.0, 0.0, 0.0, 1.0))
                .grid_column(1)
                .horizontal_alignment(HorizontalAlignment::Right)
                .vertical_alignment(VerticalAlignment::Bottom),
        ));

    let preview_left: View = if let Some(ref status) = typing_text {
        TextBlock::new()
            .text(status)
            .font_size(13.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(typing_status_color(scheme))
            .text_wrapping(TextWrapping::NoWrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .max_lines(1)
            .grid_column(0)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    } else if item.last_is_from_me {
        let tick_uri = if item.last_is_read {
            read_tick_uri()
        } else if item.last_is_delivered {
            delivered_tick_uri()
        } else {
            sent_tick_uri()
        };
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(4.0)
            .grid_column(0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                image(tick_uri)
                    .width(14.0)
                    .height(14.0)
                    .margin(Thickness::new(0.0, 1.0, 0.0, 0.0))
                    .vertical_alignment(VerticalAlignment::Center),
                preview_view(&preview, sender_prefix, scheme),
            ))
            .into()
    } else {
        preview_view(&preview, sender_prefix, scheme)
    };

    let preview_row = Grid::new()
        .columns([GridLength::STAR, GridLength::Auto])
        .grid_row(1)
        .vertical_alignment(VerticalAlignment::Top)
        .margin(Thickness::new(0.0, 1.0, 0.0, 0.0))
        .children((preview_left, flags_strip));

    let open_status_target = unviewed_status_index.zip(on_open_status);

    let text_stack = Grid::new()
        .rows([GridLength::Star(1.0), GridLength::Star(1.0)])
        .children((title_row, preview_row));

    let avatar_uri = item.avatar_uri.as_deref().unwrap_or(fallback_uri);
    let avatar_photo = Border::new()
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .content(avatar_placeholder(avatar_uri, 48.0, 24.0, scheme));

    let mut avatar_children = vec![KeyedView::new("avatar", avatar_photo)];
    if open_status_target.is_some() {
        let ring = Border::new()
            .width(56.0)
            .height(56.0)
            .corner_radius(28.0)
            .border_thickness(Thickness::new(2.0, 2.0, 2.0, 2.0))
            .border_brush(Color::rgb(0x1D, 0xAA, 0x61))
            .background(Color::transparent())
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center);
        avatar_children.push(KeyedView::new("status-ring", ring));
    }

    let avatar_container = Border::new()
        .grid_column(0)
        .width(56.0)
        .height(56.0)
        .vertical_alignment(VerticalAlignment::Center)
        .margin(Thickness::new(20.0, 8.0, 10.0, 8.0))
        .background(Color::transparent())
        .content(Grid::new().keyed_children(avatar_children));

    let background = Border::new()
        .margin(Thickness::new(10.0, 2.0, 10.0, 2.0))
        .corner_radius(5.0);
    let background = if is_selected {
        background.background(selected_fill(scheme))
    } else {
        background
    };

    if let Some((status_index, on_open_status)) = open_status_target {
        let avatar_cell = avatar_container.on_pointer_released({
            let on_open_status = on_open_status.clone();
            let jid = item.jid.clone();
            move |_| {
                let _ = on_open_status.call((jid.clone(), status_index));
            }
        });
        let text_area = Border::new()
            .grid_column(1)
            .grid_column_span(2)
            .padding(Thickness::new(0.0, 0.0, 24.0, 0.0))
            .background(Color::transparent())
            .vertical_alignment(VerticalAlignment::Stretch)
            .on_pointer_released({
                let set_selected_chat = set_selected_chat.clone();
                let jid = item.jid.clone();
                move |_| {
                    let _ = set_selected_chat.call(jid.clone());
                }
            })
            .content(text_stack);
        let content = Grid::new()
            .columns([
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Pixel(24.0),
            ])
            .children((avatar_cell, text_area));

        Border::new()
            .margin(Thickness::new(-16.0, 0.0, -12.0, 0.0))
            .background(Color::transparent())
            .content(Grid::new().children((background, content)))
            .into()
    } else {
        let content = Grid::new()
            .columns([
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Pixel(24.0),
            ])
            .children((avatar_container, text_stack.grid_column(1)));

        Border::new()
            .margin(Thickness::new(-16.0, 0.0, -12.0, 0.0))
            .background(Color::transparent())
            .on_pointer_released({
                let set_selected_chat = set_selected_chat.clone();
                let jid = item.jid.clone();
                move |_| {
                    let _ = set_selected_chat.call(jid.clone());
                }
            })
            .content(Grid::new().children((background, content)))
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_chat_item(jid: &str) -> ChatListItem {
        ChatListItem {
            jid: jid.to_string(),
            display_name: "Chat".to_string(),
            contact_saved: false,
            muted: false,
            pinned: false,
            admins_only: false,
            last_message_timestamp: 1000,
            last_message: Some("Hello".to_string()),
            last_media_type: "text".to_string(),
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

    #[test]
    fn format_timestamp_handles_non_positive_values() {
        let now = chrono::Local::now();
        assert_eq!(format_timestamp(0, now), "");
        assert_eq!(format_timestamp(-1, now), "");
    }

    #[test]
    fn group_sender_prefix_falls_back_to_pn_phone_without_leaking_lid() {
        let mut saved = sample_chat_item("120363000000000001@g.us");
        saved.last_sender_name = "Ana".to_string();
        saved.last_sender_saved = true;
        assert_eq!(group_sender_prefix(&saved).as_deref(), Some("Ana: "));

        let mut unsaved = sample_chat_item("120363000000000001@g.us");
        unsaved.last_sender_name = "Ana".to_string();
        assert_eq!(group_sender_prefix(&unsaved).as_deref(), Some("~ Ana: "));

        let mut nameless_pn = sample_chat_item("120363000000000001@g.us");
        nameless_pn.last_sender_jid = "5511999887766@s.whatsapp.net".to_string();
        assert_eq!(
            group_sender_prefix(&nameless_pn).as_deref(),
            Some("+55 11 99988-7766: ")
        );

        let mut nameless_lid = sample_chat_item("120363000000000001@g.us");
        nameless_lid.last_sender_jid = "123456789012345@lid".to_string();
        assert_eq!(group_sender_prefix(&nameless_lid), None);

        let mut from_me = nameless_pn.clone();
        from_me.last_is_from_me = true;
        assert_eq!(group_sender_prefix(&from_me), None);

        let mut dm = sample_chat_item("5511999887766@s.whatsapp.net");
        dm.last_sender_name = "Ana".to_string();
        dm.last_sender_jid = "5511999887766@s.whatsapp.net".to_string();
        assert_eq!(group_sender_prefix(&dm), None);
    }

    #[test]
    fn typing_preview_text_formats_dm_and_group_states_without_lid() {
        let saved = TypingParticipant {
            sender_jid: "5511999887766@s.whatsapp.net".to_string(),
            display_name: "Ana".to_string(),
            saved: true,
            avatar_uri: None,
            kind: TypingKind::Typing,
        };
        assert_eq!(typing_preview_text("5511999887766@s.whatsapp.net", &[]), None);
        assert_eq!(
            typing_preview_text("5511999887766@s.whatsapp.net", std::slice::from_ref(&saved)).as_deref(),
            Some("typing...")
        );

        let recording = TypingParticipant {
            kind: TypingKind::RecordingAudio,
            ..saved.clone()
        };
        assert_eq!(
            typing_preview_text("5511999887766@s.whatsapp.net", std::slice::from_ref(&recording)).as_deref(),
            Some("recording audio...")
        );

        let group = "120363000000000001@g.us";
        assert_eq!(
            typing_preview_text(group, std::slice::from_ref(&saved)).as_deref(),
            Some("Ana is typing...")
        );

        let unsaved = TypingParticipant {
            saved: false,
            ..saved.clone()
        };
        assert_eq!(
            typing_preview_text(group, std::slice::from_ref(&unsaved)).as_deref(),
            Some("~ Ana is typing...")
        );

        let nameless_pn = TypingParticipant {
            display_name: String::new(),
            saved: false,
            ..saved.clone()
        };
        assert_eq!(
            typing_preview_text(group, std::slice::from_ref(&nameless_pn)).as_deref(),
            Some("+55 11 99988-7766 is typing...")
        );

        let nameless_lid = TypingParticipant {
            sender_jid: "123456789012345@lid".to_string(),
            display_name: String::new(),
            saved: false,
            avatar_uri: None,
            kind: TypingKind::Typing,
        };
        assert_eq!(
            typing_preview_text(group, std::slice::from_ref(&nameless_lid)).as_deref(),
            Some("Someone is typing...")
        );

        assert_eq!(
            typing_preview_text(group, &[saved, recording]).as_deref(),
            Some("Ana and 1 others are recording audio...")
        );
    }
}
