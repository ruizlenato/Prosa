use crate::components::assets::{
    delivered_tick_uri, media_scrim_uri, read_tick_uri, sent_tick_uri,
};
use crate::protocol::media::{format_duration, format_file_size};
use crate::protocol::models::{
    EditingMessage, MediaAttachment, MessageItem, MessageKind, QuotedMessage, TypingKind,
    TypingParticipant,
};
use crate::screens::chat_row::{avatar_placeholder, typing_preview_text, typing_status_color};
use crate::screens::{
    badge_fill, badge_text, chat_canvas_background, chat_header_background, chat_list_background,
    contact_display_title, image, intl_phone, jid_phone, layer_fill, secondary_text, sender_color,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Foundation::Uri;
use windows::Media::Playback::{MediaPlaybackState, MediaPlayer};
use windows::core::HSTRING;
use windows_composition::{
    BorderMode, CompositionColor, CompositionColorBrush, CompositionRoundedRectangleGeometry,
    CompositionSpriteShape, Compositor, ContainerVisual, ShapeVisual, Vector2, Vector3,
};
use windows_reactor::*;

pub(crate) fn media_label(media_type: &str) -> &'static str {
    let kind = media_type.to_ascii_lowercase();
    if kind.contains("live_location")
        || kind.contains("live-location")
        || kind.contains("livelocation")
    {
        return "📍 Real time Location";
    }
    match MessageKind::from_media_type(media_type) {
        MessageKind::Image => "🖼 Image",
        MessageKind::Audio => "🎤 Voice message",
        MessageKind::Video => "📹 Video",
        MessageKind::Sticker => "🎭 Sticker",
        MessageKind::Location => "📍 Location",
        MessageKind::Poll => "📊 Poll",
        MessageKind::Text | MessageKind::Document | MessageKind::Unknown => "📎 File",
    }
}

fn format_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let dt = match chrono::DateTime::from_timestamp_millis(ts_ms) {
        Some(dt) => dt.with_timezone(&chrono::Local),
        None => return String::new(),
    };
    dt.format("%H:%M").to_string()
}

fn message_date(ts_ms: i64) -> Option<chrono::NaiveDate> {
    if ts_ms <= 0 {
        return None;
    }
    let timestamp = chrono::DateTime::from_timestamp_millis(ts_ms)?;
    Some(timestamp.with_timezone(&chrono::Local).date_naive())
}

fn date_header(date: chrono::NaiveDate, today: chrono::NaiveDate) -> (String, String) {
    let key = date.format("%Y-%m-%d").to_string();
    let diff_days = today.signed_duration_since(date).num_days();
    let label = match diff_days {
        0 => "Today".to_string(),
        1 => "Yesterday".to_string(),
        _ => date.format("%d/%m/%Y").to_string(),
    };
    (key, label)
}

#[derive(Default)]
struct MessageDates {
    entries: Vec<(i64, Option<chrono::NaiveDate>)>,
}

impl MessageDates {
    fn sync(&mut self, timestamps: impl DoubleEndedIterator<Item = i64> + ExactSizeIterator + Clone) {
        let prefix = self.entries.iter().zip(timestamps.clone())
            .take_while(|(entry, ts)| entry.0 == *ts)
            .count();
        if prefix == self.entries.len() && prefix == timestamps.len() {
            return;
        }
        let tail = timestamps.skip(prefix);
        let suffix = self.entries[prefix..].iter().rev().zip(tail.clone().rev())
            .take_while(|(entry, ts)| entry.0 == *ts)
            .count();
        let changed = tail.len() - suffix;
        self.entries.splice(
            prefix..self.entries.len() - suffix,
            tail.take(changed).map(|ts| (ts, message_date(ts))),
        );
    }
}

fn is_inline_meta_candidate(
    raw: &str,
    is_deleted: bool,
    is_edited: bool,
    segment_count: usize,
    bubble_max_width: f64,
) -> bool {
    let reserved = if is_edited { 146.0 } else { 104.0 };
    let max_chars = ((bubble_max_width - reserved) / 7.8).clamp(20.0, 56.0) as usize;
    !is_deleted
        && segment_count == 1
        && !raw.contains('\n')
        && !raw.contains('\r')
        && raw.chars().count() <= max_chars
}

fn compute_bubble_max_width(viewport_width: f64, is_group_incoming: bool) -> f64 {
    if viewport_width <= 0.0 {
        return 520.0;
    }
    let gutter = 48.0 + if is_group_incoming { 40.0 } else { 0.0 };
    let available = (viewport_width - gutter).max(160.0);
    (available * 0.72).clamp(160.0, available.min(760.0))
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

fn styled_spans(text: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans: Vec<(String, bool)> = Vec::new();
    let mut plain = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '*' {
            let closed = bold_close(&chars, index)
                .filter(|close| *close > index + 1 && !chars[index + 1].is_whitespace());
            if let Some(close) = closed {
                let content: String = chars[index + 1..close].iter().collect();
                if !plain.is_empty() {
                    spans.push((std::mem::take(&mut plain), false));
                }
                spans.push((content, true));
                index = close + 1;
                continue;
            }
        }
        plain.push(chars[index]);
        index += 1;
    }
    if !plain.is_empty() {
        spans.push((plain, false));
    }
    spans
}

fn link_ranges(text: &str) -> Vec<(usize, usize)> {
    let lowered = text.to_ascii_lowercase();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < lowered.len() {
        let rest_lower = &lowered[cursor..];
        let next = match (rest_lower.find("http://"), rest_lower.find("https://")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(rel_start) = next else {
            break;
        };
        let start = cursor + rel_start;
        let rest = &text[start..];
        let length = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let end = start + length;
        ranges.push((start, end));
        cursor = end;
    }
    ranges
}

fn message_segments(raw: &str) -> Vec<(String, bool, bool)> {
    let spans = styled_spans(raw);
    let mut combined = String::new();
    for (text, _) in &spans {
        combined.push_str(text);
    }
    let links = link_ranges(&combined);
    let mut segments: Vec<(String, bool, bool)> = Vec::new();
    let mut offset = 0;
    for (text, bold) in spans {
        let start = offset;
        let end = offset + text.len();
        offset = end;
        let mut cursor = start;
        let mut parts: Vec<(String, bool, bool)> = Vec::new();
        for &(link_start, link_end) in &links {
            if link_end <= cursor {
                continue;
            }
            if link_start >= end {
                break;
            }
            let low = link_start.max(cursor);
            let high = link_end.min(end);
            if low > cursor {
                parts.push((text[cursor - start..low - start].to_string(), bold, false));
            }
            if high > low {
                parts.push((text[low - start..high - start].to_string(), bold, true));
            }
            cursor = high;
        }
        if cursor < end {
            parts.push((text[cursor - start..].to_string(), bold, false));
        }
        for part in parts {
            if part.0.is_empty() {
                continue;
            }
            match segments.last_mut() {
                Some(last) if last.1 == part.1 && last.2 == part.2 => last.0.push_str(&part.0),
                _ => segments.push(part),
            }
        }
    }
    if segments.is_empty() {
        segments.push((raw.to_string(), false, false));
    }
    segments
}

fn is_valid_hyperlink_uri(uri: &str) -> bool {
    let lowered = uri.to_ascii_lowercase();
    let rest = if let Some(rest) = lowered.strip_prefix("https://") {
        rest
    } else if let Some(rest) = lowered.strip_prefix("http://") {
        rest
    } else {
        return false;
    };
    !rest.is_empty() && Uri::CreateUri(&HSTRING::from(uri)).is_ok()
}

fn rich_text_inlines(segments: &[(String, bool, bool)]) -> Vec<RichTextInline> {
    let mut inlines = Vec::with_capacity(segments.len());
    for (text, bold, is_link) in segments {
        if *is_link && is_valid_hyperlink_uri(text) {
            inlines.push(RichTextInline::Hyperlink(RichTextHyperlink {
                text: text.clone(),
                uri: text.clone(),
            }));
            continue;
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut parts = normalized.split('\n').peekable();
        while let Some(part) = parts.next() {
            if !part.is_empty() {
                inlines.push(RichTextInline::Run(RichTextRun {
                    text: part.to_string(),
                    is_bold: *bold,
                    is_italic: false,
                }));
            }
            if parts.peek().is_some() {
                inlines.push(RichTextInline::LineBreak);
            }
        }
    }
    inlines
}

fn sender_fallback(sender_jid: &str) -> String {
    if !crate::protocol::contacts::is_pn_jid(sender_jid) {
        return "Unknown contact".to_string();
    }
    let local = sender_jid.split('@').next().unwrap_or(sender_jid);
    let digits: String = local.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return "Unknown contact".to_string();
    }
    intl_phone(&digits)
}

fn group_sender_header_parts(msg: &MessageItem) -> (String, Option<String>) {
    if msg.sender_saved && !msg.sender_name.is_empty() {
        return (msg.sender_name.clone(), None);
    }
    if !msg.sender_name.is_empty() {
        let primary = format!("~ {}", msg.sender_name);
        let secondary = crate::protocol::contacts::is_pn_jid(&msg.sender_jid)
            .then(|| sender_fallback(&msg.sender_jid))
            .filter(|s| s != "Unknown contact");
        return (primary, secondary);
    }
    (sender_fallback(&msg.sender_jid), None)
}

fn bubble_fill(is_from_me: bool, scheme: ColorScheme) -> Color {
    match (is_from_me, scheme) {
        (true, ColorScheme::Light) => Color::rgb(0xD9, 0xFD, 0xD3),
        (true, ColorScheme::Dark) => Color::rgb(0x00, 0x5C, 0x4B),
        (false, ColorScheme::Light) => Color::rgb(0xFF, 0xFF, 0xFF),
        (false, ColorScheme::Dark) => Color::rgb(0x36, 0x36, 0x36),
    }
}

const BUBBLE_CORNER_RADIUS: f64 = 7.0;

fn bubble_border_color(_is_from_me: bool, scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x14, 0x0B, 0x14, 0x1A),
        ColorScheme::Dark => Color::argb(0x45, 0x00, 0x00, 0x00),
    }
}

fn bubble_border_thickness(scheme: ColorScheme) -> Thickness {
    match scheme {
        ColorScheme::Light => Thickness::new(1.0, 1.0, 1.0, 1.0),
        ColorScheme::Dark => Thickness::new(0.0, 0.0, 0.0, 1.0),
    }
}

fn sender_phone_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x66, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x66, 0xFF, 0xFF, 0xFF),
    }
}

fn bubble_text_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0xE4, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::rgb(0xFF, 0xFF, 0xFF),
    }
}

fn bubble_meta_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x72, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x87, 0xFF, 0xFF, 0xFF),
    }
}

fn date_header_background(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0xCD, 0xEA, 0xEA, 0xEA),
        ColorScheme::Dark => Color::argb(0xCD, 0x16, 0x16, 0x16),
    }
}

fn reaction_pill_colors(scheme: ColorScheme) -> (Color, Color) {
    match scheme {
        ColorScheme::Light => (Color::rgb(0xFF, 0xFF, 0xFF), Color::argb(0x0F, 0x00, 0x00, 0x00)),
        ColorScheme::Dark => (Color::rgb(0x30, 0x30, 0x30), Color::argb(0x0F, 0xFF, 0xFF, 0xFF)),
    }
}

fn reaction_count_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x99, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0xCC, 0xFF, 0xFF, 0xFF),
    }
}

fn quote_background_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x0D, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x24, 0x00, 0x00, 0x00),
    }
}

fn quote_text_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x9E, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0xC5, 0xFF, 0xFF, 0xFF),
    }
}

fn quote_own_accent_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0x1B, 0x87, 0x55),
        ColorScheme::Dark => Color::rgb(0x1D, 0xAA, 0x61),
    }
}

fn quote_sender_label(quoted: &QuotedMessage) -> Option<String> {
    if quoted.is_from_me {
        return Some("You".to_string());
    }
    if !quoted.sender_name.is_empty() {
        return Some(if quoted.sender_saved {
            quoted.sender_name.clone()
        } else {
            format!("~ {}", quoted.sender_name)
        });
    }
    let phone = jid_phone(&quoted.sender_jid);
    (!phone.is_empty()).then_some(phone)
}

fn quote_preview_text(quoted: &QuotedMessage) -> String {
    let normalized = quoted
        .text_content
        .as_deref()
        .map(|raw| {
            let unified = raw.replace("\r\n", "\n").replace('\r', "\n");
            let mut lines: Vec<String> = unified
                .split('\n')
                .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect();
            while lines.first().is_some_and(String::is_empty) {
                lines.remove(0);
            }
            while lines.last().is_some_and(String::is_empty) {
                lines.pop();
            }
            lines.join("\n")
        })
        .filter(|s| !s.is_empty());
    let has_media = !quoted.media_type.is_empty()
        && quoted.media_type != "text"
        && quoted.media_type != "unknown";
    if has_media {
        let label = media_label(&quoted.media_type);
        match normalized {
            Some(caption) => format!("{label} {caption}"),
            None => label.to_string(),
        }
    } else if let Some(text) = normalized {
        text
    } else {
        "Message".to_string()
    }
}

fn quote_highlight_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x24, 0x1B, 0x87, 0x55),
        ColorScheme::Dark => Color::argb(0x28, 0x1D, 0xAA, 0x61),
    }
}

struct JumpEstimate {
    target_y: f64,
    target_idx: usize,
    mid: f64,
    total_weight: f64,
    dist_from_bottom: f64,
    weight_proportional: f64,
    index_proportional: f64,
    index_blend: f64,
    zone: f64,
    target_px: f64,
}

#[cfg(test)]
fn estimate_message_scroll_offset<T: std::borrow::Borrow<MessageItem>>(
    messages: &[T],
    target_id: &str,
    has_older: bool,
    is_group: bool,
    viewport_width: f64,
    extent_height: f64,
    viewport_height: f64,
) -> Option<f64> {
    estimate_message_scroll_offset_details(
        messages,
        target_id,
        has_older,
        is_group,
        viewport_width,
        extent_height,
        viewport_height,
    )
    .map(|est| est.target_y)
}

fn estimate_message_scroll_offset_details<T: std::borrow::Borrow<MessageItem>>(
    messages: &[T],
    target_id: &str,
    has_older: bool,
    is_group: bool,
    viewport_width: f64,
    extent_height: f64,
    viewport_height: f64,
) -> Option<JumpEstimate> {
    if extent_height <= 0.0 || messages.is_empty() {
        return None;
    }
    let mut last_date = None;
    let mut prev_sender: Option<(bool, &str)> = None;
    let mut total_weight = 8.0 + if has_older { 38.0 } else { 0.0 };
    let mut target_mid: Option<f64> = None;
    let mut target_idx: Option<usize> = None;

    for (idx, msg) in messages.iter().enumerate() {
        let msg = std::borrow::Borrow::borrow(msg);
        let new_day = if let Some(date) = message_date(msg.timestamp)
            && last_date != Some(date)
        {
            total_weight += 42.0;
            last_date = Some(date);
            true
        } else {
            false
        };
        let is_first_in_group = if idx == 0 || new_day {
            true
        } else if let Some((prev_me, prev_jid)) = prev_sender {
            prev_me != msg.is_from_me || (!msg.is_from_me && prev_jid != msg.sender_jid.as_str())
        } else {
            true
        };
        prev_sender = Some((msg.is_from_me, msg.sender_jid.as_str()));

        let top_margin = if new_day || idx == 0 {
            0.0
        } else if is_first_in_group {
            10.0
        } else {
            2.0
        };
        total_weight += top_margin;

        let bubble_max_width =
            compute_bubble_max_width(viewport_width, is_group && !msg.is_from_me);
        let mut h = 0.0;
        if is_group && !msg.is_from_me && is_first_in_group {
            h += 20.0;
        }
        if !msg.is_deleted
            && let Some(ref quoted) = msg.quoted
        {
            h += if quoted.thumb_uri.is_some() {
                58.0
            } else {
                52.0
            };
        }
        if !msg.is_deleted && msg.media_type == "sticker" {
            h += 234.0;
        } else if !msg.is_deleted
            && let Some(ref att) = msg.media
            && !att.is_view_once
        {
            if att.is_audio {
                h += 58.0;
            } else {
                let (_, box_h) = media_box_size(att.width, att.height, bubble_max_width);
                h += box_h + 10.0;
                if let Some(ref cap) = msg.text_content
                    && !cap.is_empty()
                {
                    let chars_per_line = ((bubble_max_width - 24.0) / 7.6).clamp(18.0, 96.0);
                    let lines: f64 = cap
                        .split('\n')
                        .map(|line| ((line.chars().count().max(1) as f64) / chars_per_line).ceil())
                        .sum::<f64>()
                        .min(120.0);
                    h += lines * 21.5 + 10.0;
                }
            }
        } else {
            let raw = msg
                .text_content
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| media_label(&msg.media_type));
            let chars_per_line = ((bubble_max_width - 24.0) / 7.6).clamp(18.0, 96.0);
            let lines: f64 = raw
                .split('\n')
                .map(|line| ((line.chars().count().max(1) as f64) / chars_per_line).ceil())
                .sum::<f64>()
                .min(120.0);
            h += lines * 21.5 + 16.0;
            if !is_inline_meta_candidate(
                raw,
                msg.is_deleted,
                msg.edited_at.is_some() && !msg.is_deleted,
                1,
                bubble_max_width,
            ) {
                h += 16.0;
            }
        }
        if !msg.is_deleted && !msg.reactions.is_empty() {
            h += 22.0;
        }
        if msg.id == target_id {
            target_mid = Some(total_weight + h * 0.5);
            target_idx = Some(idx);
        }
        total_weight += h;
    }
    total_weight += 20.0;

    let mid = target_mid?;
    let target_idx = target_idx?;
    if total_weight <= 0.0 {
        return None;
    }
    let max_offset = (extent_height - viewport_height).max(0.0);
    let ratio = (mid / total_weight).clamp(0.0, 1.0);
    let weight_proportional = ratio * extent_height;
    let index_proportional =
        ((target_idx as f64 + 0.5) / messages.len() as f64) * extent_height;
    let mismatch = (extent_height / total_weight).max(total_weight / extent_height);
    let index_blend = ((mismatch - 1.25) / 0.75).clamp(0.0, 1.0);
    let proportional =
        weight_proportional * (1.0 - index_blend) + index_proportional * index_blend;
    let dist_from_bottom = (total_weight - mid).max(0.0);
    let zone = (viewport_height * 2.0).max(800.0).min(total_weight * 0.45);
    let target_px = if zone > 0.0 && dist_from_bottom <= zone {
        let w = (dist_from_bottom / zone).clamp(0.0, 1.0);
        let from_bottom = (extent_height - dist_from_bottom).max(0.0);
        from_bottom * (1.0 - w) + proportional * w
    } else if zone > 0.0 && mid <= zone {
        let w = (mid / zone).clamp(0.0, 1.0);
        mid * (1.0 - w) + proportional * w
    } else {
        proportional
    };
    let target_y = (target_px - viewport_height * 0.5).clamp(0.0, max_offset);
    Some(JumpEstimate {
        target_y,
        target_idx,
        mid,
        total_weight,
        dist_from_bottom,
        weight_proportional,
        index_proportional,
        index_blend,
        zone,
        target_px,
    })
}

#[derive(Clone)]
pub struct MessageSelection {
    pub active: bool,
    pub selected: Arc<[String]>,
    pub on_start: Callback<String>,
    pub on_toggle: Callback<String>,
    pub on_cancel: Callback<()>,
    pub on_delete: Callback<Vec<String>>,
}

impl PartialEq for MessageSelection {
    fn eq(&self, other: &Self) -> bool {
        self.active == other.active && self.selected == other.selected
    }
}

#[derive(Clone)]
struct RowActions {
    on_jump_to_quote: Callback<(String, String)>,
    on_download_media: Callback<String>,
    on_open_media: Callback<String>,
    on_audio_toggle: Callback<String>,
    on_audio_cycle_speed: Callback<String>,
    on_audio_seek: Callback<(String, f64)>,
    on_reply: Callback<QuotedMessage>,
    on_edit: Callback<EditingMessage>,
    on_start_select: Callback<String>,
    on_toggle_select: Callback<String>,
    on_delete_message: Callback<String>,
}

fn selection_checkbox(checked: bool, scheme: ColorScheme) -> View {
    let fill = if checked {
        badge_fill(scheme)
    } else {
        Color::transparent()
    };
    let outline = if checked {
        badge_fill(scheme)
    } else {
        secondary_text(scheme)
    };
    let mut checkbox = Border::new()
        .width(20.0)
        .height(20.0)
        .corner_radius(4.0)
        .background(fill)
        .border_brush(outline)
        .border_thickness(Thickness::new(1.0, 1.0, 1.0, 1.0))
        .vertical_alignment(VerticalAlignment::Center)
        .margin(Thickness::new(0.0, 0.0, 12.0, 0.0))
        .grid_column(0);
    if checked {
        checkbox = checkbox.content(
            FontIcon::new()
                .glyph("\u{E73E}")
                .font_size(12.0)
                .foreground(badge_text(scheme))
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
        );
    }
    checkbox.into()
}

fn icon_label_button(glyph: &str, label: &str) -> Button {
    Button::new().style(ButtonStyle::Subtle).content(
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                FontIcon::new()
                    .glyph(glyph)
                    .font_size(16.0)
                    .foreground(ThemeBrush::PrimaryText),
                TextBlock::new()
                    .text(label)
                    .font_size(14.0)
                    .foreground(ThemeBrush::PrimaryText),
            )),
    )
}

fn selection_actions_bar(selection: &MessageSelection, scheme: ColorScheme) -> View {
    let count = selection.selected.len();
    let on_delete = selection.on_delete.clone();
    let on_cancel = selection.on_cancel.clone();
    let selected: Vec<String> = selection.selected.to_vec();
    let delete_button = icon_label_button("\u{E74D}", "Delete")
        .grid_column(1)
        .vertical_alignment(VerticalAlignment::Center)
        .is_enabled(count > 0)
        .on_click(move || on_delete.call(selected.clone()));
    let cancel_button = icon_label_button("\u{E711}", "Cancel")
        .grid_column(2)
        .vertical_alignment(VerticalAlignment::Center)
        .on_click(move || on_cancel.call(()));

    Border::new()
        .height(63.0)
        .background(chat_header_background(scheme))
        .border_brush(layer_fill(scheme))
        .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
        .padding(Thickness::new(20.0, 10.0, 20.0, 10.0))
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .grid_row(0)
        .content(
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto, GridLength::Auto])
                .column_spacing(8.0)
                .children((
                    TextBlock::new()
                        .text(count.to_string())
                        .grid_column(0)
                        .font_size(16.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(ThemeBrush::PrimaryText)
                        .vertical_alignment(VerticalAlignment::Center),
                    delete_button,
                    cancel_button,
                )),
        )
        .into()
}

fn quoted_from_message(msg: &MessageItem) -> QuotedMessage {
    let thumb_uri = if !msg.is_deleted && matches!(msg.media_type.as_str(), "image" | "video") {
        msg.media
            .as_ref()
            .filter(|att| !att.is_view_once)
            .and_then(|att| att.thumb_uri.clone().or_else(|| att.uri.clone()))
    } else {
        None
    };
    QuotedMessage {
        message_id: msg.id.clone(),
        sender_jid: if msg.is_from_me {
            "me".to_string()
        } else {
            msg.sender_jid.clone()
        },
        sender_name: msg.sender_name.clone(),
        sender_saved: msg.sender_saved,
        is_from_me: msg.is_from_me,
        text_content: msg.text_content.clone(),
        media_type: msg.media_type.clone(),
        thumb_uri,
    }
}

fn is_primary_press(info: &PointerEventInfo) -> bool {
    info.is_left_button_pressed
        && !info.is_right_button_pressed
        && !info.is_middle_button_pressed
}

fn build_quoted_card(
    quoted: &QuotedMessage,
    chat_jid: &str,
    actions: &RowActions,
    scheme: ColorScheme,
    inset_in_text_bubble: bool,
) -> View {
    let accent = if quoted.is_from_me {
        quote_own_accent_color(scheme)
    } else {
        sender_color(&quoted.sender_jid, scheme)
    };
    let bar = Border::new()
        .width(4.0)
        .corner_radius(CornerRadius::new(4.0, 0.0, 0.0, 4.0))
        .background(accent)
        .vertical_alignment(VerticalAlignment::Stretch)
        .grid_column(0);

    let mut content_children: Vec<KeyedView> = Vec::new();
    if let Some(sender_label) = quote_sender_label(quoted) {
        content_children.push(KeyedView::new(
            "quote-sender",
            TextBlock::new()
                .text(&sender_label)
                .font_size(12.5)
                .font_weight(FontWeight::SEMI_BOLD)
                .foreground(accent)
                .max_lines(1)
                .text_wrapping(TextWrapping::NoWrap)
                .text_trimming(TextTrimming::CharacterEllipsis),
        ));
    }
    let preview = quote_preview_text(quoted);
    content_children.push(KeyedView::new(
        "quote-preview",
        TextBlock::new()
            .text(&preview)
            .font_size(12.5)
            .foreground(quote_text_color(scheme))
            .max_lines(2)
            .text_wrapping(TextWrapping::Wrap)
            .text_trimming(TextTrimming::CharacterEllipsis),
    ));

    let content = StackPanel::new()
        .spacing(2.0)
        .margin(Thickness::new(10.0, 5.0, 10.0, 6.0))
        .grid_column(1)
        .keyed_children(content_children);

    let margin = if inset_in_text_bubble {
        Thickness::new(-5.0, -1.0, -5.0, 4.0)
    } else {
        Thickness::new(0.0, 0.0, 0.0, 4.0)
    };
    let mut card = Border::new()
        .background(quote_background_color(scheme))
        .corner_radius(4.0)
        .margin(margin)
        .content(if let Some(ref thumb_uri) = quoted.thumb_uri {
            let thumb = Border::new()
                .width(50.0)
                .height(50.0)
                .corner_radius(3.0)
                .margin(Thickness::new(2.0, 2.0, 2.0, 2.0))
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(2)
                .content(
                    image(thumb_uri)
                        .stretch(Stretch::UniformToFill)
                        .vertical_alignment(VerticalAlignment::Center)
                        .horizontal_alignment(HorizontalAlignment::Center),
                );
            Grid::new()
                .columns([GridLength::Pixel(4.0), GridLength::STAR, GridLength::Auto])
                .children((bar, content, thumb))
        } else {
            Grid::new()
                .columns([GridLength::Pixel(4.0), GridLength::STAR])
                .children((bar, content))
        });
    if !quoted.message_id.is_empty() {
        let jid = chat_jid.to_string();
        let target_id = quoted.message_id.clone();
        let on_jump = actions.on_jump_to_quote.clone();
        card = card.on_pointer_pressed(move |info: PointerEventInfo| {
            if is_primary_press(&info) {
                tracing::info!(
                    chat_jid = %jid,
                    target_id = %target_id,
                    "quote card clicked"
                );
                on_jump.call((jid.clone(), target_id.clone()));
            }
        });
    } else {
        let jid = chat_jid.to_string();
        card = card.on_pointer_pressed(move |info: PointerEventInfo| {
            if is_primary_press(&info) {
                tracing::warn!(
                    chat_jid = %jid,
                    "quote card clicked with empty target message_id"
                );
            }
        });
    }
    card.into()
}

fn build_sticker_bubble(
    msg: &MessageItem,
    chat_jid: &str,
    sender_line: Option<View>,
    actions: &RowActions,
    bubble_max_width: f64,
    scheme: ColorScheme,
) -> View {
    let alignment = if msg.is_from_me {
        HorizontalAlignment::Right
    } else {
        HorizontalAlignment::Left
    };
    let mut stack_children: Vec<KeyedView> = Vec::new();
    if sender_line.is_some() || msg.quoted.is_some() {
        let mut header_items: Vec<KeyedView> = Vec::new();
        if let Some(sender) = sender_line {
            header_items.push(KeyedView::new("sender", sender));
        }
        if let Some(quoted) = &msg.quoted {
            header_items.push(KeyedView::new(
                "quote",
                build_quoted_card(quoted, chat_jid, actions, scheme, false),
            ));
        }
        stack_children.push(KeyedView::new(
            "sticker-header",
            Border::new()
                .background(bubble_fill(msg.is_from_me, scheme))
                .border_brush(bubble_border_color(msg.is_from_me, scheme))
                .border_thickness(bubble_border_thickness(scheme))
                .corner_radius(BUBBLE_CORNER_RADIUS)
                .padding(Thickness::new(10.0, 6.0, 10.0, 6.0))
                .margin(Thickness::new(0.0, 0.0, 0.0, 4.0))
                .max_width(bubble_max_width)
                .horizontal_alignment(alignment)
                .content(StackPanel::new().spacing(2.0).keyed_children(header_items)),
        ));
    }

    let base_visual: View = if let Some(uri) = &msg.sticker_uri {
        image(uri).width(200.0).height(200.0).into()
    } else {
        let placeholder_bg = match scheme {
            ColorScheme::Light => Color::argb(0x1A, 0x00, 0x00, 0x00),
            ColorScheme::Dark => Color::argb(0x14, 0xFF, 0xFF, 0xFF),
        };
        let spinner = Border::new()
            .width(44.0)
            .height(44.0)
            .corner_radius(22.0)
            .background(Color::argb(0x4D, 0x00, 0x00, 0x00))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                ProgressRing::new()
                    .is_active(true)
                    .width(22.0)
                    .height(22.0)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );
        Border::new()
            .width(200.0)
            .height(200.0)
            .corner_radius(3.0)
            .background(placeholder_bg)
            .content(spinner)
            .into()
    };

    let sticker_view: View = if msg.sticker_has_audio {
        let speaker_badge = Border::new()
            .width(28.0)
            .height(28.0)
            .corner_radius(14.0)
            .background(Color::argb(0xB3, 0x18, 0x18, 0x18))
            .horizontal_alignment(HorizontalAlignment::Left)
            .vertical_alignment(VerticalAlignment::Bottom)
            .margin(Thickness::new(6.0, 0.0, 0.0, 6.0))
            .content(
                FontIcon::new()
                    .glyph("\u{E767}")
                    .font_size(14.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );
        let grid = Grid::new().children((base_visual, speaker_badge));
        if let Some(audio_uri) = msg.sticker_audio_uri.clone() {
            Border::new()
                .background(Color::transparent())
                .horizontal_alignment(alignment)
                .on_pointer_pressed(move |info: PointerEventInfo| {
                    if is_primary_press(&info) {
                        crate::protocol::stickers::toggle_sticker_audio(&audio_uri);
                    }
                })
                .content(grid)
                .into()
        } else {
            grid.into()
        }
    } else {
        base_visual
    };
    stack_children.push(KeyedView::new("sticker-visual", sticker_view));

    let time = format_time(msg.timestamp);
    let mut meta_items: Vec<KeyedView> = Vec::new();
    meta_items.push(KeyedView::new(
        "time",
        TextBlock::new()
            .text(&time)
            .font_size(11.0)
            .foreground(bubble_meta_color(scheme))
            .vertical_alignment(VerticalAlignment::Center),
    ));
    if msg.is_from_me {
        let tick_uri = if msg.is_read {
            read_tick_uri()
        } else if msg.is_delivered {
            delivered_tick_uri()
        } else {
            sent_tick_uri()
        };
        meta_items.push(KeyedView::new(
            "tick",
            image(tick_uri)
                .width(14.0)
                .height(14.0)
                .vertical_alignment(VerticalAlignment::Center),
        ));
    }
    let meta_pill = Border::new()
        .background(date_header_background(scheme))
        .corner_radius(6.0)
        .padding(Thickness::new(6.0, 2.0, 6.0, 2.0))
        .margin(Thickness::new(0.0, 2.0, 0.0, 0.0))
        .horizontal_alignment(HorizontalAlignment::Right)
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .keyed_children(meta_items),
        );
    stack_children.push(KeyedView::new("sticker-meta", meta_pill));

    StackPanel::new()
        .spacing(2.0)
        .horizontal_alignment(alignment)
        .keyed_children(stack_children)
        .into()
}

const AUDIO_WAVE_BARS: usize = 44;
const AUDIO_WAVE_WIDTH: f64 = 180.0;
const AUDIO_WAVE_HEIGHT: f64 = 20.0;
const DEFAULT_AUDIO_WAVE: [f64; 14] = [
    0.26, 0.48, 0.72, 0.54, 0.88, 0.64, 0.38, 0.78, 0.92, 0.58, 0.44, 0.80, 0.50, 0.32,
];

fn to_comp_color(color: Color) -> CompositionColor {
    CompositionColor::rgba(color.r, color.g, color.b, color.a)
}

#[derive(Clone)]
struct AudioWaveformProps {
    msg_id: String,
    width: f64,
    bars: Vec<f64>,
    progress: f64,
    active_color: Color,
    inactive_color: Color,
    on_seek: Callback<(String, f64)>,
}

fn active_bars(progress: f64, count: usize) -> usize {
    (progress.clamp(0.0, 1.0) * count as f64).round() as usize
}

impl PartialEq for AudioWaveformProps {
    fn eq(&self, other: &Self) -> bool {
        self.msg_id == other.msg_id
            && (self.width - other.width).abs() < 0.5
            && self.bars == other.bars
            && active_bars(self.progress, self.bars.len()) == active_bars(other.progress, other.bars.len())
            && self.active_color == other.active_color
            && self.inactive_color == other.inactive_color
    }
}

#[derive(Clone)]
enum AudioWaveformMessage {
    Host(CompositionHostEvent),
}

struct AudioWaveform {
    host_ref: ElementRef<Grid>,
    _host_observation: ElementObservation,
    width: f64,
    bars: Vec<f64>,
    progress: f64,
    active_color: Color,
    inactive_color: Color,
    compositor: Option<Compositor>,
    root_visual: Option<ContainerVisual>,
    shape_visual: Option<ShapeVisual>,
    active_brush: Option<CompositionColorBrush>,
    inactive_brush: Option<CompositionColorBrush>,
    bar_shapes: Vec<(CompositionRoundedRectangleGeometry, CompositionSpriteShape)>,
}

impl AudioWaveform {
    fn rebuild_bar_visuals(&mut self) {
        let (Some(comp), Some(root)) = (&self.compositor, &self.root_visual) else {
            return;
        };
        let shape_visual = comp.create_shape_visual();
        shape_visual.set_size(self.width as f32, AUDIO_WAVE_HEIGHT as f32);
        shape_visual.set_border_mode(BorderMode::Soft);
        let shapes = shape_visual.shapes();
        self.bar_shapes.clear();
        for _ in 0..self.bars.len() {
            let geom = comp.create_rounded_rectangle_geometry();
            geom.set_corner_radius(Vector2::new(1.0, 1.0));
            let shape = comp.create_sprite_shape(&geom);
            shapes.append(&shape);
            self.bar_shapes.push((geom, shape));
        }
        let children = root.children();
        children.remove_all();
        children.insert_at_top(&shape_visual);
        self.shape_visual = Some(shape_visual);
        self.layout_bars();
        self.apply_brushes(None);
    }

    fn apply_brushes(&self, previous: Option<f64>) {
        let (Some(active), Some(inactive)) = (&self.active_brush, &self.inactive_brush) else {
            return;
        };
        let count = self.bar_shapes.len();
        let end = active_bars(self.progress, count);
        let range = match previous {
            Some(progress) => {
                let start = active_bars(progress, count);
                start.min(end)..start.max(end)
            }
            None => 0..count,
        };
        for idx in range {
            self.bar_shapes[idx]
                .1
                .set_fill_brush(if idx < end { active } else { inactive });
        }
    }

    fn layout_bars(&self) {
        if let Some(ref root) = self.root_visual {
            root.set_size(self.width as f32, AUDIO_WAVE_HEIGHT as f32);
        }
        if let Some(ref shape_visual) = self.shape_visual {
            shape_visual.set_size(self.width as f32, AUDIO_WAVE_HEIGHT as f32);
        }
        let count = self.bar_shapes.len();
        if count == 0 {
            return;
        }
        let bar_w = 2.0_f32;
        let gap = if count > 1 {
            (((self.width as f32) - bar_w * (count as f32)) / ((count - 1) as f32)).max(0.0)
        } else {
            0.0
        };
        for (idx, (geom, shape)) in self.bar_shapes.iter().enumerate() {
            let level = self.bars.get(idx).copied().unwrap_or(0.3);
            let bar_h = (level * 18.0).round().clamp(3.0, 18.0) as f32;
            let x = (idx as f32) * (bar_w + gap);
            let y = ((AUDIO_WAVE_HEIGHT as f32) - bar_h) * 0.5;
            geom.set_size(Vector2::new(bar_w, bar_h));
            shape.set_offset(Vector2::new(x, y));
        }
    }
}

impl Component for AudioWaveform {
    type Input = AudioWaveformProps;
    type Message = AudioWaveformMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let host_ref = ElementRef::new();
        let observed = context.callback(AudioWaveformMessage::Host);
        let host_observation =
            host_ref.observe_composition_host(move |event| observed.call(event));
        Self {
            host_ref,
            _host_observation: host_observation,
            width: input.width,
            bars: input.bars.clone(),
            progress: input.progress,
            active_color: input.active_color,
            inactive_color: input.inactive_color,
            compositor: None,
            root_visual: None,
            shape_visual: None,
            active_brush: None,
            inactive_brush: None,
            bar_shapes: Vec::new(),
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        if self.active_color != input.active_color {
            self.active_color = input.active_color;
            if let Some(ref brush) = self.active_brush {
                brush.set_color(to_comp_color(input.active_color));
            }
        }
        if self.inactive_color != input.inactive_color {
            self.inactive_color = input.inactive_color;
            if let Some(ref brush) = self.inactive_brush {
                brush.set_color(to_comp_color(input.inactive_color));
            }
        }
        let width_changed = (self.width - input.width).abs() >= 0.5;
        let bars_changed = self.bars != input.bars;
        if width_changed {
            self.width = input.width;
        }
        if bars_changed {
            self.bars = input.bars.clone();
        }
        let previous = std::mem::replace(&mut self.progress, input.progress);
        if self.root_visual.is_some() && self.bars.len() != self.bar_shapes.len() {
            self.rebuild_bar_visuals();
        } else {
            if width_changed || bars_changed {
                self.layout_bars();
            }
            self.apply_brushes(Some(previous));
        }
    }

    fn update(&mut self, message: Self::Message, _context: &ComponentContext<Self>) {
        let AudioWaveformMessage::Host(CompositionHostEvent::Ready { compositor, .. }) = message
        else {
            return;
        };
        let Ok(comp) = Compositor::from_host(compositor) else {
            return;
        };
        let root = comp.create_container_visual();
        root.set_size(self.width as f32, AUDIO_WAVE_HEIGHT as f32);

        let active_brush = comp.create_color_brush(to_comp_color(self.active_color));
        let inactive_brush = comp.create_color_brush(to_comp_color(self.inactive_color));
        let host_visual = root.host_visual();
        self.compositor = Some(comp);
        self.root_visual = Some(root);
        self.active_brush = Some(active_brush);
        self.inactive_brush = Some(inactive_brush);
        self.rebuild_bar_visuals();

        let _ = self
            .host_ref
            .request_set_child_visual(Some(host_visual), |_| {});
    }

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let on_seek = input.on_seek.clone();
        let msg_id = input.msg_id.clone();
        let width = input.width;
        Border::new()
            .width(width)
            .height(AUDIO_WAVE_HEIGHT)
            .background(Color::transparent())
            .on_pointer_pressed(move |info: PointerEventInfo| {
                if is_primary_press(&info) && width > 0.0 {
                    let ratio = (info.x / width).clamp(0.0, 1.0);
                    on_seek.call((msg_id.clone(), ratio));
                }
            })
            .content(
                Grid::new()
                    .element_ref(&self.host_ref)
                    .width(width)
                    .height(AUDIO_WAVE_HEIGHT),
            )
            .into()
    }
}

#[derive(Clone)]
struct AudioPlaybackView {
    is_active: bool,
    is_playing: bool,
    position_secs: f64,
    duration_secs: f64,
    rate: f64,
}

fn format_playback_rate(rate: f64) -> &'static str {
    if (rate - 1.5).abs() < 0.05 {
        "1.5x"
    } else if (rate - 2.0).abs() < 0.05 {
        "2x"
    } else {
        "1x"
    }
}

pub(crate) fn next_playback_rate(rate: f64) -> f64 {
    if (rate - 1.0).abs() < 0.05 {
        1.5
    } else if (rate - 1.5).abs() < 0.05 {
        2.0
    } else {
        1.0
    }
}

fn resample_waveform(waveform: Option<&[u8]>, count: usize) -> Vec<f64> {
    if count == 0 {
        return Vec::new();
    }
    if let Some(raw) = waveform
        && !raw.is_empty()
        && let Some(max_val) = raw.iter().copied().max()
        && max_val > 0
    {
        let denom = f64::from(max_val);
        return (0..count)
            .map(|idx| {
                let start = idx * raw.len() / count;
                let end = (((idx + 1) * raw.len()) / count).max(start + 1).min(raw.len());
                let peak = raw[start..end].iter().copied().max().unwrap_or(0);
                (f64::from(peak) / denom).clamp(0.15, 1.0)
            })
            .collect();
    }
    (0..count)
        .map(|idx| DEFAULT_AUDIO_WAVE[idx % DEFAULT_AUDIO_WAVE.len()])
        .collect()
}

fn audio_accent_color(is_from_me: bool, is_played: bool, scheme: ColorScheme) -> Color {
    match (is_from_me, is_played, scheme) {
        (false, true, _) => Color::rgb(0x33, 0x76, 0xD0),
        (true, true, _) => Color::rgb(0x34, 0x7E, 0xE0),
        (_, false, ColorScheme::Light) => Color::rgb(0x1B, 0x87, 0x55),
        (_, false, ColorScheme::Dark) => Color::rgb(0x1D, 0xAA, 0x61),
    }
}

fn audio_waveform_colors(scheme: ColorScheme) -> (Color, Color) {
    match scheme {
        ColorScheme::Light => (
            Color::argb(0xC8, 0x1E, 0x1E, 0x1E),
            Color::argb(0x44, 0x00, 0x00, 0x00),
        ),
        ColorScheme::Dark => (
            Color::argb(0xC8, 0xF0, 0xF0, 0xF0),
            Color::argb(0x44, 0xFF, 0xFF, 0xFF),
        ),
    }
}

fn audio_speed_pill_background(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x72, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x7F, 0x24, 0x35, 0x3F),
    }
}

fn build_waveform_with_thumb(
    msg_id: String,
    width: f64,
    bars: Vec<f64>,
    progress: f64,
    accent: Color,
    scheme: ColorScheme,
    on_seek: Callback<(String, f64)>,
) -> View {
    let (active_color, inactive_color) = audio_waveform_colors(scheme);
    let wave_view = View::component::<AudioWaveform>(AudioWaveformProps {
        msg_id,
        width,
        bars,
        progress,
        active_color,
        inactive_color,
        on_seek,
    });
    let thumb = Border::new()
        .width(10.0)
        .height(10.0)
        .corner_radius(5.0)
        .background(accent)
        .horizontal_alignment(HorizontalAlignment::Left)
        .vertical_alignment(VerticalAlignment::Center)
        .margin(Thickness::new((progress * (width - 10.0)).max(0.0), 0.0, 0.0, 0.0));
    Grid::new()
        .width(width)
        .height(AUDIO_WAVE_HEIGHT)
        .horizontal_alignment(HorizontalAlignment::Left)
        .children((wave_view, thumb))
        .into()
}

#[allow(clippy::too_many_arguments)]
fn build_audio_bubble(
    msg: &MessageItem,
    att: &MediaAttachment,
    chat_jid: &str,
    default_avatar: &str,
    sender_line: Option<View>,
    meta: View,
    playback: AudioPlaybackView,
    audio_bars: Option<&[f64]>,
    actions: &RowActions,
    bubble_bg: Color,
    bubble_max_width: f64,
    scheme: ColorScheme,
) -> View {
    if att.is_view_once {
        let mut children: Vec<KeyedView> = Vec::new();
        if let Some(sender) = sender_line {
            children.push(KeyedView::new("sender", sender));
        }
        if let Some(quoted) = &msg.quoted {
            children.push(KeyedView::new(
                "quote",
                build_quoted_card(quoted, chat_jid, actions, scheme, true),
            ));
        }
        let label = TextBlock::new()
            .text("🔒 View once voice message")
            .font_size(14.0)
            .foreground(bubble_meta_color(scheme));
        let body = Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .children((label, Border::new().grid_column(1).content(meta)));
        children.push(KeyedView::new("body", body));
        return Border::new()
            .background(bubble_bg)
            .border_brush(bubble_border_color(msg.is_from_me, scheme))
            .border_thickness(bubble_border_thickness(scheme))
            .corner_radius(BUBBLE_CORNER_RADIUS)
            .padding(Thickness::new(11.0, 6.0, 11.0, 6.0))
            .max_width(bubble_max_width)
            .content(StackPanel::new().spacing(2.0).keyed_children(children))
            .into();
    }

    let accent = audio_accent_color(msg.is_from_me, msg.is_played, scheme);
    let total_secs = if playback.is_active && playback.duration_secs > 0.0 {
        playback.duration_secs
    } else {
        f64::from(att.duration_secs.unwrap_or(0))
    };
    let progress = if playback.is_active && total_secs > 0.0 {
        (playback.position_secs / total_secs).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let leading_slot: View = if playback.is_active && playback.is_playing {
        let on_speed = actions.on_audio_cycle_speed.clone();
        let msg_id = msg.id.clone();
        let pill_bg = audio_speed_pill_background(scheme);
        Border::new()
            .width(40.0)
            .height(28.0)
            .corner_radius(14.0)
            .background(pill_bg)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .on_pointer_pressed(move |info: PointerEventInfo| {
                if is_primary_press(&info) {
                    on_speed.call(msg_id.clone());
                }
            })
            .content(
                TextBlock::new()
                    .text(format_playback_rate(playback.rate))
                    .font_size(12.0)
                    .font_weight(FontWeight::BOLD)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            )
            .into()
    } else if att.is_ptt {
        let avatar_uri = msg.sender_avatar_uri.as_deref().unwrap_or(default_avatar);
        let mic_badge = Border::new()
            .width(16.0)
            .height(16.0)
            .corner_radius(8.0)
            .background(bubble_bg)
            .horizontal_alignment(HorizontalAlignment::Right)
            .vertical_alignment(VerticalAlignment::Bottom)
            .content(
                FontIcon::new()
                    .glyph("\u{E720}")
                    .font_size(10.0)
                    .foreground(accent)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );
        Grid::new()
            .width(44.0)
            .height(44.0)
            .children((
                Border::new()
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .vertical_alignment(VerticalAlignment::Center)
                    .content(avatar_placeholder(avatar_uri, 40.0, 20.0, scheme)),
                mic_badge,
            ))
            .into()
    } else {
        Border::new()
            .width(40.0)
            .height(40.0)
            .corner_radius(20.0)
            .background(accent)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                FontIcon::new()
                    .glyph("\u{E8D6}")
                    .font_size(16.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            )
            .into()
    };

    let leading_box = Border::new()
        .width(50.0)
        .height(48.0)
        .grid_column(0)
        .vertical_alignment(VerticalAlignment::Center)
        .content(leading_slot);

    let play_content: View = if att.downloading {
        ProgressRing::new()
            .is_active(true)
            .width(20.0)
            .height(20.0)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    } else {
        FontIcon::new()
            .glyph(if playback.is_active && playback.is_playing {
                "\u{E769}"
            } else {
                "\u{E768}"
            })
            .font_size(16.0)
            .foreground(bubble_text_color(scheme))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };

    let play_btn = {
        let on_toggle = actions.on_audio_toggle.clone();
        let msg_id = msg.id.clone();
        let downloading = att.downloading;
        Border::new()
            .width(32.0)
            .height(32.0)
            .corner_radius(16.0)
            .margin(Thickness::new(4.0, 0.0, 4.0, 0.0))
            .background(Color::transparent())
            .grid_column(1)
            .vertical_alignment(VerticalAlignment::Center)
            .on_pointer_pressed(move |info: PointerEventInfo| {
                if is_primary_press(&info) && !downloading {
                    on_toggle.call(msg_id.clone());
                }
            })
            .content(play_content)
    };

    let bars = audio_bars
        .map(|bars| bars.to_vec())
        .unwrap_or_else(|| resample_waveform(att.waveform.as_deref(), AUDIO_WAVE_BARS));
    let wave_view = build_waveform_with_thumb(
        msg.id.clone(),
        AUDIO_WAVE_WIDTH,
        bars,
        progress,
        accent,
        scheme,
        actions.on_audio_seek.clone(),
    );

    let shown_secs = if playback.is_active && (playback.is_playing || playback.position_secs > 0.5) {
        playback.position_secs.round().max(0.0) as u32
    } else {
        total_secs.round().max(0.0) as u32
    };
    let duration_el = TextBlock::new()
        .text(&format_duration(shown_secs))
        .font_size(11.0)
        .foreground(bubble_meta_color(scheme))
        .vertical_alignment(VerticalAlignment::Center);

    let bottom_row = Grid::new()
        .columns([GridLength::STAR, GridLength::Auto])
        .children((
            duration_el,
            Border::new()
                .grid_column(1)
                .vertical_alignment(VerticalAlignment::Center)
                .content(meta),
        ));

    let center_col = StackPanel::new()
        .spacing(2.0)
        .grid_column(2)
        .vertical_alignment(VerticalAlignment::Center)
        .children((wave_view, bottom_row));

    let audio_row = Grid::new()
        .columns([GridLength::Auto, GridLength::Auto, GridLength::STAR])
        .children((leading_box, play_btn, center_col));

    let mut children: Vec<KeyedView> = Vec::new();
    if let Some(sender) = sender_line {
        children.push(KeyedView::new("sender", sender));
    }
    if let Some(quoted) = &msg.quoted {
        children.push(KeyedView::new(
            "quote",
            build_quoted_card(quoted, chat_jid, actions, scheme, false),
        ));
    }
    children.push(KeyedView::new("audio", audio_row));

    let bubble_w = bubble_max_width.clamp(284.0, 324.0);
    Border::new()
        .background(bubble_bg)
        .border_brush(bubble_border_color(msg.is_from_me, scheme))
        .border_thickness(bubble_border_thickness(scheme))
        .corner_radius(BUBBLE_CORNER_RADIUS)
        .padding(Thickness::new(8.0, 6.0, 10.0, 6.0))
        .width(bubble_w)
        .max_width(bubble_max_width)
        .content(StackPanel::new().spacing(2.0).keyed_children(children))
        .into()
}

fn media_box_size(width: Option<u32>, height: Option<u32>, bubble_max_width: f64) -> (f64, f64) {
    let max_w = (bubble_max_width - 10.0).clamp(180.0, 330.0);
    let max_h = 330.0;
    let (w, h) = match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (f64::from(w), f64::from(h)),
        _ => (4.0, 3.0),
    };
    let scale = (max_w / w).min(max_h / h);
    let bw = (w * scale).clamp(180.0, max_w);
    let bh = (h * scale).clamp(120.0, max_h);
    (bw, bh)
}

#[allow(clippy::too_many_arguments)]
fn build_media_bubble(
    msg: &MessageItem,
    att: &MediaAttachment,
    chat_jid: &str,
    sender_line: Option<View>,
    caption_el: Option<View>,
    inline_meta: bool,
    meta: View,
    actions: &RowActions,
    bubble_bg: Color,
    bubble_max_width: f64,
    scheme: ColorScheme,
) -> View {
    if att.is_view_once {
        let mut children: Vec<KeyedView> = Vec::new();
        if let Some(sender) = sender_line {
            children.push(KeyedView::new("sender", sender));
        }
        if let Some(quoted) = &msg.quoted {
            children.push(KeyedView::new(
                "quote",
                build_quoted_card(quoted, chat_jid, actions, scheme, true),
            ));
        }
        let label = TextBlock::new()
            .text(if att.is_video {
                "🔒 View once video"
            } else {
                "🔒 View once photo"
            })
            .font_size(14.0)
            .foreground(bubble_meta_color(scheme));
        let body = Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .children((label, meta));
        children.push(KeyedView::new("body", body));
        return Border::new()
            .background(bubble_bg)
            .border_brush(bubble_border_color(msg.is_from_me, scheme))
            .border_thickness(bubble_border_thickness(scheme))
            .corner_radius(BUBBLE_CORNER_RADIUS)
            .padding(Thickness::new(11.0, 6.0, 11.0, 6.0))
            .max_width(bubble_max_width)
            .content(StackPanel::new().spacing(2.0).keyed_children(children))
            .into();
    }

    let (box_w, box_h) = media_box_size(att.width, att.height, bubble_max_width);
    let preview_uri = if att.is_video {
        att.thumb_uri.as_deref()
    } else {
        att.preview_uri
            .as_deref()
            .or(att.uri.as_deref())
            .or(att.thumb_uri.as_deref())
    };

    let mut overlay_children: Vec<KeyedView> = Vec::new();
    if let Some(uri) = preview_uri {
        let preview = image(uri);
        overlay_children.push(KeyedView::new(
            "preview",
            preview
                .stretch(Stretch::UniformToFill)
                .width(box_w)
                .height(box_h),
        ));
    }

    if caption_el.is_none() || att.is_video || (att.is_hd && !att.is_view_once) {
        overlay_children.push(KeyedView::new(
            "meta-scrim",
            image(media_scrim_uri())
                .stretch(Stretch::Fill)
                .height(64.0)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .vertical_alignment(VerticalAlignment::Bottom),
        ));
    }

    if att.is_video && att.uri.is_some() {
        let play_circle = Border::new()
            .width(48.0)
            .height(48.0)
            .corner_radius(24.0)
            .background(Color::argb(0x99, 0x00, 0x00, 0x00))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                FontIcon::new()
                    .glyph("\u{E768}")
                    .font_size(18.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );
        overlay_children.push(KeyedView::new("play", play_circle));
    } else if att.uri.is_none() && att.downloading {
        let spinner = Border::new()
            .width(44.0)
            .height(44.0)
            .corner_radius(22.0)
            .background(Color::argb(0x88, 0x00, 0x00, 0x00))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                ProgressRing::new()
                    .is_active(true)
                    .width(22.0)
                    .height(22.0)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );
        overlay_children.push(KeyedView::new("loading", spinner));
    } else if att.uri.is_none() {
        let size_label = att
            .file_length
            .map(format_file_size)
            .or_else(|| att.is_video.then(|| "Video".to_string()));
        let icon = FontIcon::new()
            .glyph("\u{E896}")
            .font_size(15.0)
            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
            .vertical_alignment(VerticalAlignment::Center);
        let pill_content: View = if let Some(label) = size_label {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    icon,
                    TextBlock::new()
                        .text(&label)
                        .font_size(12.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                        .vertical_alignment(VerticalAlignment::Center),
                ))
                .into()
        } else {
            icon.into()
        };
        let dl_pill = Border::new()
            .min_width(44.0)
            .min_height(40.0)
            .corner_radius(20.0)
            .background(Color::argb(0x99, 0x00, 0x00, 0x00))
            .padding(Thickness::new(12.0, 6.0, 12.0, 6.0))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .content(pill_content);
        overlay_children.push(KeyedView::new("download", dl_pill));
    }

    let mut bottom_left_badges: Vec<KeyedView> = Vec::new();
    if att.is_hd && !att.is_view_once {
        // Future: add an auto-download quality setting (like WhatsApp mobile:
        // auto-download Standard Quality / SD only, with an on-bubble button
        // to download HD on demand). This setting will live in the app's
        // Settings flyout once microsoft/windows-rs#5688 (FlyoutPresenter
        // styling) is resolved.
        let hd_badge = Border::new()
            .background(Color::argb(235, 255, 255, 255))
            .corner_radius(4.0)
            .padding(Thickness::new(5.0, 1.0, 5.0, 1.0))
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                TextBlock::new()
                    .text("HD")
                    .font_size(11.0)
                    .font_weight(FontWeight::BOLD)
                    .foreground(Color::rgb(28, 28, 28))
                    .vertical_alignment(VerticalAlignment::Center),
            );
        bottom_left_badges.push(KeyedView::new("hd-badge", hd_badge));
    }

    if att.is_video {
        let badge_text = if att.is_gif {
            "GIF".to_string()
        } else if let Some(secs) = att.duration_secs {
            format_duration(secs)
        } else {
            "Video".to_string()
        };
        let badge = Border::new()
            .background(Color::argb(0x88, 0x00, 0x00, 0x00))
            .corner_radius(4.0)
            .padding(Thickness::new(6.0, 2.0, 6.0, 2.0))
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(4.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .children((
                        FontIcon::new()
                            .glyph("\u{E714}")
                            .font_size(11.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .vertical_alignment(VerticalAlignment::Center),
                        TextBlock::new()
                            .text(&badge_text)
                            .font_size(11.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .vertical_alignment(VerticalAlignment::Center),
                    )),
            );
        bottom_left_badges.push(KeyedView::new("video-badge", badge));
    }

    if !bottom_left_badges.is_empty() {
        let badges_row = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(4.0)
            .margin(Thickness::new(8.0, 0.0, 0.0, 8.0))
            .horizontal_alignment(HorizontalAlignment::Left)
            .vertical_alignment(VerticalAlignment::Bottom)
            .grid_row(0)
            .grid_column(0)
            .keyed_children(bottom_left_badges);
        overlay_children.push(KeyedView::new("bottom-left-badges", badges_row));
    }

    if caption_el.is_none() {
        let time = format_time(msg.timestamp);
        let mut pill_items: Vec<KeyedView> = Vec::new();
        if msg.edited_at.is_some() && !msg.is_deleted {
            pill_items.push(KeyedView::new(
                "edited",
                TextBlock::new()
                    .text("Edited")
                    .font_size(11.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .margin(Thickness::new(0.0, 0.0, 2.0, 0.0))
                    .vertical_alignment(VerticalAlignment::Center),
            ));
        }
        pill_items.push(KeyedView::new(
            "time",
            TextBlock::new()
                .text(&time)
                .font_size(11.0)
                .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                .vertical_alignment(VerticalAlignment::Center),
        ));
        if msg.is_from_me {
            let tick_uri = if msg.is_read {
                read_tick_uri()
            } else if msg.is_delivered {
                delivered_tick_uri()
            } else {
                sent_tick_uri()
            };
            pill_items.push(KeyedView::new(
                "tick",
                image(tick_uri)
                    .width(14.0)
                    .height(14.0)
                    .vertical_alignment(VerticalAlignment::Center),
            ));
        }
        let meta_overlay = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(3.0)
            .margin(Thickness::new(0.0, 0.0, 7.0, 5.0))
            .horizontal_alignment(HorizontalAlignment::Right)
            .vertical_alignment(VerticalAlignment::Bottom)
            .keyed_children(pill_items);
        overlay_children.push(KeyedView::new("meta-overlay", meta_overlay));
    }

    let mut media_box = Border::new()
        .width(box_w)
        .height(box_h)
        .corner_radius(4.0)
        .background(Color::rgb(0x1E, 0x1E, 0x1E))
        .content(Grid::new().keyed_children(overlay_children));

    if att.uri.is_some() {
        let on_open = actions.on_open_media.clone();
        let message_id = msg.id.clone();
        media_box = media_box.on_pointer_pressed(move |info: PointerEventInfo| {
            if is_primary_press(&info) {
                on_open.call(message_id.clone());
            }
        });
    } else if !att.downloading {
        let on_download = actions.on_download_media.clone();
        let message_id = msg.id.clone();
        media_box = media_box.on_pointer_pressed(move |info: PointerEventInfo| {
            if is_primary_press(&info) {
                on_download.call(message_id.clone());
            }
        });
    }

    let mut bubble_children: Vec<KeyedView> = Vec::new();
    if let Some(sender) = sender_line {
        bubble_children.push(KeyedView::new(
            "sender",
            Border::new()
                .padding(Thickness::new(7.0, 2.0, 7.0, 0.0))
                .content(sender),
        ));
    }
    if let Some(quoted) = &msg.quoted {
        bubble_children.push(KeyedView::new(
            "quote",
            Border::new()
                .padding(Thickness::new(3.0, 0.0, 3.0, 0.0))
                .content(build_quoted_card(quoted, chat_jid, actions, scheme, false)),
        ));
    }
    bubble_children.push(KeyedView::new("media", media_box));
    if let Some(cap) = caption_el {
        let caption_wrap: View = if inline_meta {
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((cap, meta))
                .into()
        } else {
            StackPanel::new().spacing(2.0).children((cap, meta)).into()
        };
        bubble_children.push(KeyedView::new(
            "caption",
            Border::new()
                .padding(Thickness::new(6.0, 5.0, 6.0, 3.0))
                .content(caption_wrap),
        ));
    }

    Border::new()
        .background(bubble_bg)
        .border_brush(bubble_border_color(msg.is_from_me, scheme))
        .border_thickness(bubble_border_thickness(scheme))
        .corner_radius(BUBBLE_CORNER_RADIUS)
        .padding(Thickness::new(4.0, 4.0, 4.0, 4.0))
        .max_width((box_w + 10.0).max(200.0))
        .content(StackPanel::new().spacing(2.0).keyed_children(bubble_children))
        .into()
}

const TYPING_DOT_DIAMETER: f32 = 5.0;
const TYPING_DOT_SPACING: f32 = 3.5;
const TYPING_HOST_WIDTH: f32 = TYPING_DOT_DIAMETER * 3.0 + TYPING_DOT_SPACING * 2.0;
const TYPING_HOST_HEIGHT: f32 = 14.0;
const TYPING_CYCLE_MS: u64 = 1080;
const TYPING_STAGGER_MS: u64 = 160;

fn typing_dot_offset_x(dot_index: usize) -> f32 {
    (dot_index as f32) * (TYPING_DOT_DIAMETER + TYPING_DOT_SPACING)
}

fn typing_dot_delay_ms(dot_index: usize) -> u64 {
    (dot_index as u64) * TYPING_STAGGER_MS
}

fn typing_dot_composition_color(scheme: ColorScheme) -> CompositionColor {
    match scheme {
        ColorScheme::Light => CompositionColor::rgb(0x88, 0x8C, 0x90),
        ColorScheme::Dark => CompositionColor::rgb(0xA4, 0xA9, 0xAD),
    }
}

#[derive(Clone, PartialEq)]
struct TypingBubbleProps {
    is_group: bool,
    participants: Vec<TypingParticipant>,
    scheme: ColorScheme,
}

#[derive(Clone)]
enum TypingBubbleMessage {
    Host(CompositionHostEvent),
}

struct TypingBubble {
    host_ref: ElementRef<Grid>,
    _host_observation: ElementObservation,
    brushes: Vec<CompositionColorBrush>,
    scheme: ColorScheme,
}

impl Component for TypingBubble {
    type Input = TypingBubbleProps;
    type Message = TypingBubbleMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let host_ref = ElementRef::new();
        let observed = context.callback(TypingBubbleMessage::Host);
        let host_observation =
            host_ref.observe_composition_host(move |event| observed.call(event));
        Self {
            host_ref,
            _host_observation: host_observation,
            brushes: Vec::new(),
            scheme: input.scheme,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        if self.scheme != input.scheme {
            self.scheme = input.scheme;
            let color = typing_dot_composition_color(self.scheme);
            for brush in &self.brushes {
                brush.set_color(color);
            }
        }
    }

    fn update(&mut self, message: Self::Message, _context: &ComponentContext<Self>) {
        let TypingBubbleMessage::Host(CompositionHostEvent::Ready { compositor, .. }) = message
        else {
            return;
        };
        let Ok(comp) = Compositor::from_host(compositor) else {
            return;
        };
        let root = comp.create_container_visual();
        root.set_size(TYPING_HOST_WIDTH, TYPING_HOST_HEIGHT);
        let ease =
            comp.create_cubic_bezier_easing_function(Vector2::new(0.42, 0.0), Vector2::new(0.58, 1.0));
        let dot_color = typing_dot_composition_color(self.scheme);
        let radius = TYPING_DOT_DIAMETER / 2.0;
        self.brushes.clear();

        for dot_index in 0..3usize {
            let x = typing_dot_offset_x(dot_index);
            let base_y = 6.5_f32;
            let shape_visual = comp.create_shape_visual();
            shape_visual.set_size(TYPING_DOT_DIAMETER, TYPING_DOT_DIAMETER);
            shape_visual.set_offset(x, base_y, 0.0);
            shape_visual.set_center_point(Vector3::new(radius, radius, 0.0));
            shape_visual.set_border_mode(BorderMode::Soft);

            let ellipse = comp.create_ellipse_geometry();
            ellipse.set_radius(Vector2::new(radius, radius));
            let sprite = comp.create_sprite_shape(&ellipse);
            sprite.set_offset(Vector2::new(radius, radius));
            let brush = comp.create_color_brush(dot_color);
            sprite.set_fill_brush(&brush);
            shape_visual.shapes().append(&sprite);

            let offset_anim = comp.create_vector3_key_frame_animation();
            offset_anim.insert_key_frame_with_easing(0.0, Vector3::new(x, base_y, 0.0), &ease);
            offset_anim.insert_key_frame_with_easing(
                0.22,
                Vector3::new(x, base_y - 4.0, 0.0),
                &ease,
            );
            offset_anim.insert_key_frame_with_easing(0.48, Vector3::new(x, base_y, 0.0), &ease);
            offset_anim.insert_key_frame_with_easing(1.0, Vector3::new(x, base_y, 0.0), &ease);
            offset_anim.set_duration(Duration::from_millis(TYPING_CYCLE_MS));
            offset_anim.set_delay(Duration::from_millis(typing_dot_delay_ms(dot_index)));
            offset_anim.set_iterate_forever();

            let scale_anim = comp.create_vector3_key_frame_animation();
            scale_anim.insert_key_frame_with_easing(0.0, Vector3::new(0.88, 0.88, 1.0), &ease);
            scale_anim.insert_key_frame_with_easing(0.22, Vector3::new(1.08, 1.08, 1.0), &ease);
            scale_anim.insert_key_frame_with_easing(0.48, Vector3::new(0.88, 0.88, 1.0), &ease);
            scale_anim.insert_key_frame_with_easing(1.0, Vector3::new(0.88, 0.88, 1.0), &ease);
            scale_anim.set_duration(Duration::from_millis(TYPING_CYCLE_MS));
            scale_anim.set_delay(Duration::from_millis(typing_dot_delay_ms(dot_index)));
            scale_anim.set_iterate_forever();

            shape_visual.start_animation("Offset", &offset_anim);
            shape_visual.start_animation("Scale", &scale_anim);
            root.children().insert_at_top(&shape_visual);
            self.brushes.push(brush);
        }

        let _ = self
            .host_ref
            .request_set_child_visual(Some(root.host_visual()), |_| {});
    }

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let scheme = input.scheme;
        let is_recording = input
            .participants
            .iter()
            .any(|p| p.kind == TypingKind::RecordingAudio);

        let dots_host = Grid::new()
            .element_ref(&self.host_ref)
            .width(f64::from(TYPING_HOST_WIDTH))
            .height(f64::from(TYPING_HOST_HEIGHT))
            .vertical_alignment(VerticalAlignment::Center);

        let inner: View = if is_recording {
            let mic = FontIcon::new()
                .glyph("\u{E720}")
                .font_size(14.0)
                .foreground(typing_status_color(scheme))
                .vertical_alignment(VerticalAlignment::Center);
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((mic, dots_host))
                .into()
        } else {
            dots_host.into()
        };

        let bubble: View = Border::new()
            .background(bubble_fill(false, scheme))
            .border_brush(bubble_border_color(false, scheme))
            .border_thickness(bubble_border_thickness(scheme))
            .corner_radius(BUBBLE_CORNER_RADIUS)
            .padding(Thickness::new(10.0, 7.0, 10.0, 7.0))
            .horizontal_alignment(HorizontalAlignment::Left)
            .content(inner)
            .into();

        if input.is_group {
            let default_avatar = crate::components::assets::default_avatar_uri();
            let avatar_uri = input
                .participants
                .first()
                .and_then(|p| p.avatar_uri.as_deref())
                .unwrap_or(default_avatar);
            let avatar_slot = Border::new()
                .vertical_alignment(VerticalAlignment::Bottom)
                .margin(Thickness::new(0.0, 0.0, 8.0, 0.0))
                .content(avatar_placeholder(avatar_uri, 32.0, 16.0, scheme));
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .horizontal_alignment(HorizontalAlignment::Left)
                .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
                .children((avatar_slot, bubble))
                .into()
        } else {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .horizontal_alignment(HorizontalAlignment::Left)
                .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
                .children((bubble,))
                .into()
        }
    }
}

#[derive(Clone)]
struct MessageListProps {
    chat_jid: String,
    messages: Arc<[Arc<MessageItem>]>,
    open_generation: u64,
    is_loading: bool,
    has_older: bool,
    jump_request: Option<(u64, String)>,
    typing: Vec<TypingParticipant>,
    can_reply: bool,
    on_load_older: Callback<String>,
    on_jump_to_message: Callback<(String, String)>,
    on_download_media: Callback<String>,
    on_open_media: Callback<String>,
    on_reply: Callback<QuotedMessage>,
    on_edit: Callback<EditingMessage>,
    active_audio: Option<AudioControl>,
    audio_callbacks: AudioCallbacks,
    selection: MessageSelection,
    scheme: ColorScheme,
}

impl PartialEq for MessageListProps {
    fn eq(&self, other: &Self) -> bool {
        self.chat_jid == other.chat_jid
            && (Arc::ptr_eq(&self.messages, &other.messages)
                || (self.messages.len() == other.messages.len()
                    && self
                        .messages
                        .iter()
                        .zip(other.messages.iter())
                        .all(|(a, b)| Arc::ptr_eq(a, b) || a == b)))
            && self.open_generation == other.open_generation
            && self.is_loading == other.is_loading
            && self.has_older == other.has_older
            && self.jump_request == other.jump_request
            && self.typing == other.typing
            && self.can_reply == other.can_reply
            && self.active_audio == other.active_audio
            && self.selection == other.selection
            && self.scheme == other.scheme
    }
}

#[derive(Clone)]
enum MessageListMessage {
    View(ScrollViewMetrics),
    OpenReady,
    RevealTimeout,
    JumpReady,
    JumpLayoutTimeout,
    ClearJumpRetarget,
    JumpScrollCompleted(u64, ScrollViewMetrics),
    LoadOlder(String),
    LoadOlderTimeout,
    JumpToQuote(String, String),
    DownloadMedia(String),
    OpenMedia(String),
    Reply(QuotedMessage),
    Edit(EditingMessage),
    StartSelect(String),
    ToggleSelect(String),
    DeleteMessage(String),
    ClearHighlight,
}

const AUTO_LOAD_OLDER_THRESHOLD: f64 = 240.0;

fn should_auto_load_older(
    has_older: bool,
    pending_open: bool,
    loading_older: bool,
    has_pending_prepend: bool,
    has_pending_jump: bool,
    metrics: ScrollViewMetrics,
) -> bool {
    has_older
        && !pending_open
        && !loading_older
        && !has_pending_prepend
        && !has_pending_jump
        && metrics.viewport_height > 0.0
        && metrics.extent_height > metrics.viewport_height + 24.0
        && metrics.vertical_offset <= AUTO_LOAD_OLDER_THRESHOLD
}

struct ScrollGate {
    metrics: ScrollViewMetrics,
    last_reported_viewport_width: f64,
    pending_open: bool,
    pending_prepend: bool,
    pending_jump: bool,
    has_older: bool,
    loading_older: bool,
}

fn should_notify_scroll_view(gate: &mut ScrollGate, metrics: ScrollViewMetrics) -> bool {
    gate.metrics = metrics;
    let width_changed = (metrics.viewport_width - gate.last_reported_viewport_width).abs() >= 8.0;
    if width_changed {
        gate.last_reported_viewport_width = metrics.viewport_width;
    }
    let auto_load = should_auto_load_older(
        gate.has_older,
        gate.pending_open,
        gate.loading_older,
        gate.pending_prepend,
        gate.pending_jump,
        metrics,
    );
    gate.pending_open || gate.pending_prepend || gate.pending_jump || width_changed || auto_load
}

struct PrependAnchor {
    first_message_id: Option<String>,
    message_count: usize,
    vertical_offset: f64,
    extent_height: f64,
}

#[derive(Clone)]
struct MessageRowProps {
    msg: Arc<MessageItem>,
    chat_jid: Arc<str>,
    is_group: bool,
    is_first_in_group: bool,
    top_margin: f64,
    bubble_max_width: f64,
    is_highlighted: bool,
    can_reply: bool,
    selection_active: bool,
    is_selected: bool,
    audio_playback: Option<AudioControl>,
    scheme: ColorScheme,
    actions: std::rc::Rc<RowActions>,
}

impl PartialEq for MessageRowProps {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.msg, &other.msg) || self.msg == other.msg)
            && (Arc::ptr_eq(&self.chat_jid, &other.chat_jid) || self.chat_jid == other.chat_jid)
            && self.is_group == other.is_group
            && self.is_first_in_group == other.is_first_in_group
            && self.top_margin.to_bits() == other.top_margin.to_bits()
            && self.bubble_max_width.to_bits() == other.bubble_max_width.to_bits()
            && self.is_highlighted == other.is_highlighted
            && self.can_reply == other.can_reply
            && self.selection_active == other.selection_active
            && self.is_selected == other.is_selected
            && self.audio_playback == other.audio_playback
            && self.scheme == other.scheme
    }
}

#[derive(Clone, PartialEq)]
pub struct AudioControl {
    pub message_id: String,
    pub player: MediaPlayer,
    pub revision: u64,
    pub rate: f64,
}

#[derive(Clone)]
pub struct AudioCallbacks {
    pub on_toggle: Callback<String>,
    pub on_cycle_speed: Callback<String>,
    pub on_seek: Callback<(String, f64)>,
}

pub(crate) fn audio_running(state: MediaPlaybackState) -> bool {
    matches!(
        state,
        MediaPlaybackState::Playing | MediaPlaybackState::Opening | MediaPlaybackState::Buffering
    )
}

pub(crate) fn audio_seconds(time: TimeSpan) -> f64 {
    time.duration.max(0) as f64 / 10_000_000.0
}

#[derive(Clone)]
pub struct OutOfChatAudioProps {
    pub chat_name: String,
    pub avatar_uri: Option<String>,
    pub is_from_me: bool,
    pub is_played: bool,
    pub is_ptt: bool,
    pub duration_secs: u32,
    pub waveform: Option<Vec<u8>>,
    pub control: AudioControl,
    pub panel_width: f64,
    pub scheme: ColorScheme,
    pub on_open_chat: Callback<()>,
    pub on_close: Callback<()>,
    pub on_toggle: Callback<String>,
    pub on_cycle_speed: Callback<String>,
    pub on_seek: Callback<(String, f64)>,
}

impl PartialEq for OutOfChatAudioProps {
    fn eq(&self, other: &Self) -> bool {
        self.chat_name == other.chat_name
            && self.avatar_uri == other.avatar_uri
            && self.is_from_me == other.is_from_me
            && self.is_played == other.is_played
            && self.is_ptt == other.is_ptt
            && self.duration_secs == other.duration_secs
            && self.waveform == other.waveform
            && self.control == other.control
            && (self.panel_width - other.panel_width).abs() < 0.5
            && self.scheme == other.scheme
    }
}

pub struct OutOfChatAudioBar {
    playback: Option<AudioPlaybackView>,
    audio_timer: Option<ComponentTimer>,
    last_message_id: String,
    was_playing: bool,
    cached_bars: Vec<f64>,
    cached_bar_count: usize,
    cached_waveform: Option<Vec<u8>>,
}

fn out_of_chat_wave_metrics(panel_width: f64) -> (f64, usize) {
    let wave_width = (panel_width - 134.0).max(100.0);
    let bar_count = ((wave_width / 4.2).round() as usize).clamp(24, 96);
    (wave_width, bar_count)
}

impl OutOfChatAudioBar {
    fn sync_waveform(&mut self, input: &OutOfChatAudioProps) {
        let (_, bar_count) = out_of_chat_wave_metrics(input.panel_width);
        if self.cached_bar_count != bar_count || self.cached_waveform != input.waveform {
            self.cached_bar_count = bar_count;
            self.cached_waveform = input.waveform.clone();
            self.cached_bars = resample_waveform(input.waveform.as_deref(), bar_count);
        }
    }

    fn sync_audio(
        &mut self,
        input: &OutOfChatAudioProps,
        context: &ComponentContext<Self>,
        command: bool,
    ) {
        self.audio_timer = None;
        self.playback = None;
        if self.last_message_id != input.control.message_id {
            self.last_message_id = input.control.message_id.clone();
            self.was_playing = false;
        }
        let Ok(session) = input.control.player.PlaybackSession() else {
            self.was_playing = false;
            return;
        };
        let is_playing = session.PlaybackState().is_ok_and(audio_running);
        let mut position_secs = session.Position().map(audio_seconds).unwrap_or_default();
        let duration_secs = session.NaturalDuration().map(audio_seconds).unwrap_or_default();
        if self.was_playing
            && !is_playing
            && duration_secs > 0.0
            && position_secs >= duration_secs - 0.35
        {
            self.was_playing = false;
            input.on_close.call(());
            return;
        }
        self.was_playing = is_playing;
        if is_playing || command {
            self.audio_timer = Some(context.set_timeout(Duration::from_millis(200), ()));
        } else if duration_secs > 0.0 && position_secs >= duration_secs - 0.35 {
            position_secs = 0.0;
        }
        self.playback = Some(AudioPlaybackView {
            is_active: true,
            is_playing,
            position_secs,
            duration_secs,
            rate: input.control.rate,
        });
    }
}

impl Component for OutOfChatAudioBar {
    type Input = OutOfChatAudioProps;
    type Message = ();

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let (_, bar_count) = out_of_chat_wave_metrics(input.panel_width);
        let cached_bars = resample_waveform(input.waveform.as_deref(), bar_count);
        let mut bar = Self {
            playback: None,
            audio_timer: None,
            last_message_id: input.control.message_id.clone(),
            was_playing: false,
            cached_bars,
            cached_bar_count: bar_count,
            cached_waveform: input.waveform.clone(),
        };
        bar.sync_audio(input, context, true);
        bar
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        self.sync_waveform(input);
        self.sync_audio(input, context, true);
    }

    fn update(&mut self, (): (), context: &ComponentContext<Self>) {
        self.sync_audio(context.input(), context, false);
    }

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let scheme = input.scheme;
        let playback = self.playback.clone().unwrap_or(AudioPlaybackView {
            is_active: true,
            is_playing: false,
            position_secs: 0.0,
            duration_secs: f64::from(input.duration_secs),
            rate: input.control.rate,
        });
        let accent = audio_accent_color(input.is_from_me, input.is_played, scheme);
        let total_secs = if playback.duration_secs > 0.0 {
            playback.duration_secs
        } else {
            f64::from(input.duration_secs)
        };
        let progress = if total_secs > 0.0 {
            (playback.position_secs / total_secs).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (border_color, header_bg, body_bg, title_color) = match scheme {
            ColorScheme::Light => (
                Color::argb(0x1A, 0x00, 0x00, 0x00),
                Color::rgb(0xF3, 0xF3, 0xF3),
                Color::rgb(0xFF, 0xFF, 0xFF),
                Color::argb(0xE6, 0x20, 0x20, 0x20),
            ),
            ColorScheme::Dark => (
                Color::argb(0x1A, 0xFF, 0xFF, 0xFF),
                Color::rgb(0x20, 0x20, 0x20),
                Color::rgb(0x2C, 0x2C, 0x2C),
                Color::argb(0xE6, 0xDF, 0xDF, 0xDF),
            ),
        };
        let default_avatar = crate::components::assets::default_avatar_uri();
        let msg_id = input.control.message_id.clone();

        let on_open_chat = input.on_open_chat.clone();
        let on_close = input.on_close.clone();
        let header_row = Border::new()
            .grid_row(0)
            .background(header_bg)
            .corner_radius(CornerRadius::new(5.0, 5.0, 0.0, 0.0))
            .content(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Pixel(40.0)])
                    .children((
                        Border::new()
                            .grid_column(0)
                            .background(Color::transparent())
                            .on_pointer_released(move |_| {
                                on_open_chat.call(());
                            })
                            .content(
                                TextBlock::new()
                                    .text(&input.chat_name)
                                    .font_size(12.0)
                                    .font_weight(FontWeight::NORMAL)
                                    .foreground(title_color)
                                    .margin(Thickness::new(8.0, 0.0, 4.0, 0.0))
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .text_wrapping(TextWrapping::NoWrap)
                                    .max_lines(1)
                                    .text_trimming(TextTrimming::CharacterEllipsis),
                            ),
                        Border::new()
                            .grid_column(1)
                            .width(28.0)
                            .height(24.0)
                            .corner_radius(4.0)
                            .background(Color::transparent())
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center)
                            .on_pointer_released(move |_| {
                                on_close.call(());
                            })
                            .content(
                                FontIcon::new()
                                    .glyph("\u{E711}")
                                    .font_size(9.0)
                                    .foreground(title_color)
                                    .horizontal_alignment(HorizontalAlignment::Center)
                                    .vertical_alignment(VerticalAlignment::Center),
                            ),
                    )),
            );

        let leading_slot: View = if playback.is_playing {
            let on_speed = input.on_cycle_speed.clone();
            let speed_msg_id = msg_id.clone();
            let pill_bg = audio_speed_pill_background(scheme);
            Border::new()
                .width(40.0)
                .height(28.0)
                .corner_radius(14.0)
                .background(pill_bg)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .on_pointer_pressed(move |info: PointerEventInfo| {
                    if is_primary_press(&info) {
                        on_speed.call(speed_msg_id.clone());
                    }
                })
                .content(
                    TextBlock::new()
                        .text(format_playback_rate(playback.rate))
                        .font_size(12.0)
                        .font_weight(FontWeight::BOLD)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                )
                .into()
        } else if input.is_ptt {
            let avatar_uri = input.avatar_uri.as_deref().unwrap_or(default_avatar);
            let mic_badge = Border::new()
                .width(16.0)
                .height(16.0)
                .corner_radius(8.0)
                .background(body_bg)
                .horizontal_alignment(HorizontalAlignment::Right)
                .vertical_alignment(VerticalAlignment::Bottom)
                .content(
                    FontIcon::new()
                        .glyph("\u{E720}")
                        .font_size(9.5)
                        .foreground(accent)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                );
            Grid::new()
                .width(44.0)
                .height(44.0)
                .children((
                    Border::new()
                        .horizontal_alignment(HorizontalAlignment::Left)
                        .vertical_alignment(VerticalAlignment::Center)
                        .content(avatar_placeholder(avatar_uri, 40.0, 20.0, scheme)),
                    mic_badge,
                ))
                .into()
        } else {
            Border::new()
                .width(40.0)
                .height(40.0)
                .corner_radius(20.0)
                .background(accent)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .content(
                    FontIcon::new()
                        .glyph("\u{E8D6}")
                        .font_size(16.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                )
                .into()
        };

        let on_toggle = input.on_toggle.clone();
        let toggle_msg_id = msg_id.clone();
        let play_btn = Border::new()
            .grid_column(1)
            .width(32.0)
            .height(32.0)
            .margin(Thickness::new(4.0, 0.0, 4.0, 0.0))
            .corner_radius(16.0)
            .background(Color::transparent())
            .vertical_alignment(VerticalAlignment::Center)
            .on_pointer_pressed(move |info: PointerEventInfo| {
                if is_primary_press(&info) {
                    on_toggle.call(toggle_msg_id.clone());
                }
            })
            .content(
                FontIcon::new()
                    .glyph(if playback.is_playing {
                        "\u{E769}"
                    } else {
                        "\u{E768}"
                    })
                    .font_size(16.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );

        let (wave_width, _) = out_of_chat_wave_metrics(input.panel_width);
        let wave_stack = build_waveform_with_thumb(
            msg_id,
            wave_width,
            self.cached_bars.clone(),
            progress,
            accent,
            scheme,
            input.on_seek.clone(),
        );

        let shown_secs = if playback.is_playing || playback.position_secs > 0.5 {
            playback.position_secs.round().max(0.0) as u32
        } else {
            total_secs.round().max(0.0) as u32
        };
        let duration_el = TextBlock::new()
            .text(&format_duration(shown_secs))
            .font_size(11.0)
            .foreground(secondary_text(scheme));

        let body_row = Border::new()
            .grid_row(1)
            .background(body_bg)
            .padding(Thickness::uniform(6.0))
            .corner_radius(CornerRadius::new(0.0, 0.0, 5.0, 5.0))
            .content(
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Auto, GridLength::STAR])
                    .children((
                        Border::new()
                            .grid_column(0)
                            .width(50.0)
                            .height(48.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .content(leading_slot),
                        play_btn,
                        StackPanel::new()
                            .grid_column(2)
                            .spacing(1.0)
                            .margin(Thickness::new(4.0, 0.0, 6.0, 0.0))
                            .vertical_alignment(VerticalAlignment::Center)
                            .children((wave_stack, duration_el)),
                    )),
            );

        Border::new()
            .height(90.0)
            .margin(Thickness::new(5.0, 5.0, 5.0, 5.0))
            .vertical_alignment(VerticalAlignment::Bottom)
            .border_brush(border_color)
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(6.0)
            .content(
                Grid::new()
                    .rows([GridLength::Pixel(30.0), GridLength::Pixel(60.0)])
                    .children((header_row, body_row)),
            )
            .into()
    }
}

struct MessageRow {
    text: RowText,
    playback: Option<AudioPlaybackView>,
    audio_timer: Option<ComponentTimer>,
}

struct RowText {
    source: Arc<MessageItem>,
    time: String,
    segments: Vec<(String, bool, bool)>,
    audio_bars: Option<Vec<f64>>,
}

fn row_content(msg: &MessageItem) -> &str {
    msg.text_content
        .as_deref()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| media_label(&msg.media_type))
}

fn row_audio_waveform(msg: &MessageItem) -> Option<Option<&[u8]>> {
    let att = msg.media.as_ref()?;
    if !att.is_audio || att.is_view_once {
        return None;
    }
    Some(att.waveform.as_deref())
}

fn row_audio_bars(msg: &MessageItem) -> Option<Vec<f64>> {
    row_audio_waveform(msg).map(|waveform| resample_waveform(waveform, AUDIO_WAVE_BARS))
}

impl RowText {
    fn new(msg: &Arc<MessageItem>) -> Self {
        Self {
            source: Arc::clone(msg),
            time: format_time(msg.timestamp),
            segments: message_segments(row_content(msg)),
            audio_bars: row_audio_bars(msg),
        }
    }

    fn sync(&mut self, msg: &Arc<MessageItem>) {
        if Arc::ptr_eq(&self.source, msg) {
            return;
        }
        if self.source.timestamp != msg.timestamp {
            self.time = format_time(msg.timestamp);
        }
        if row_content(&self.source) != row_content(msg) {
            self.segments = message_segments(row_content(msg));
        }
        if row_audio_waveform(&self.source) != row_audio_waveform(msg) {
            self.audio_bars = row_audio_bars(msg);
        }
        self.source = Arc::clone(msg);
    }
}

impl MessageRow {
    fn sync_audio(
        &mut self,
        input: &MessageRowProps,
        context: &ComponentContext<Self>,
        command: bool,
    ) {
        self.audio_timer = None;
        self.playback = None;
        let Some(control) = &input.audio_playback else {
            return;
        };
        let Ok(session) = control.player.PlaybackSession() else {
            return;
        };
        let is_playing = session.PlaybackState().is_ok_and(audio_running);
        let mut position_secs = session.Position().map(audio_seconds).unwrap_or_default();
        let duration_secs = session.NaturalDuration().map(audio_seconds).unwrap_or_default();
        if is_playing || command {
            self.audio_timer = Some(context.set_timeout(Duration::from_millis(200), ()));
        } else if duration_secs > 0.0 && position_secs >= duration_secs - 0.35 {
            position_secs = 0.0;
        }
        self.playback = Some(AudioPlaybackView {
            is_active: true,
            is_playing,
            position_secs,
            duration_secs,
            rate: control.rate,
        });
    }
}

impl Component for MessageRow {
    type Input = MessageRowProps;
    type Message = ();

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let mut row = Self {
            text: RowText::new(&input.msg),
            playback: None,
            audio_timer: None,
        };
        row.sync_audio(input, context, true);
        row
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        self.text.sync(&input.msg);
        self.sync_audio(input, context, true);
    }

    fn update(&mut self, (): (), context: &ComponentContext<Self>) {
        self.sync_audio(context.input(), context, false);
    }

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let msg: &MessageItem = &input.msg;
        let chat_jid: &str = &input.chat_jid;
        let scheme = input.scheme;
        let is_group = input.is_group;
        let is_first_in_group = input.is_first_in_group;
        let top_margin = input.top_margin;
        let bubble_max_width = input.bubble_max_width;
        let actions: &RowActions = &input.actions;
        let default_avatar = crate::components::assets::default_avatar_uri();

        let text_opt = msg
            .text_content
            .as_deref()
            .filter(|content| !content.is_empty());
        let inline_meta = is_inline_meta_candidate(
            row_content(msg),
            msg.is_deleted,
            msg.edited_at.is_some() && !msg.is_deleted,
            self.text.segments.len(),
            bubble_max_width,
        );

        let sender_line: Option<View> = if is_group && !msg.is_from_me && is_first_in_group {
            let (primary, secondary) = group_sender_header_parts(msg);
            let primary_view: View = TextBlock::new()
                .text(&primary)
                .font_size(12.5)
                .font_weight(FontWeight::SEMI_BOLD)
                .foreground(sender_color(&msg.sender_jid, scheme))
                .text_wrapping(TextWrapping::NoWrap)
                .max_lines(1)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .grid_column(0)
                .into();
            let header_view: View = if let Some(phone) = secondary {
                let phone_view: View = TextBlock::new()
                    .text(&phone)
                    .font_size(12.0)
                    .foreground(sender_phone_color(scheme))
                    .margin(Thickness::new(10.0, 0.0, 0.0, 0.0))
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .vertical_alignment(VerticalAlignment::Center)
                    .text_wrapping(TextWrapping::NoWrap)
                    .max_lines(1)
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .grid_column(1)
                    .into();
                Grid::new()
                    .columns([GridLength::Auto, GridLength::STAR])
                    .margin(Thickness::new(0.0, 0.0, 0.0, 2.0))
                    .children((primary_view, phone_view))
                    .into()
            } else {
                Grid::new()
                    .columns([GridLength::Auto, GridLength::STAR])
                    .margin(Thickness::new(0.0, 0.0, 0.0, 2.0))
                    .children((primary_view,))
                    .into()
            };
            Some(header_view)
        } else {
            None
        };

        let bubble_bg = bubble_fill(msg.is_from_me, scheme);

        let time_el: View = TextBlock::new()
            .text(&self.text.time)
            .font_size(11.0)
            .foreground(bubble_meta_color(scheme))
            .vertical_alignment(VerticalAlignment::Center)
            .into();

        let edited_el: Option<View> = if msg.edited_at.is_some() && !msg.is_deleted {
            Some(
                TextBlock::new()
                    .text("Edited")
                    .font_size(11.0)
                    .foreground(bubble_meta_color(scheme))
                    .margin(Thickness::new(0.0, 0.0, 2.0, 0.0))
                    .vertical_alignment(VerticalAlignment::Center)
                    .into(),
            )
        } else {
            None
        };

        let meta_margin = if inline_meta {
            Thickness::new(10.0, 0.0, -2.0, -2.0)
        } else {
            Thickness::new(8.0, 0.0, -2.0, -2.0)
        };

        let meta_stack = {
            let mut meta_items: Vec<KeyedView> = Vec::new();
            if let Some(ed) = edited_el {
                meta_items.push(KeyedView::new("edited", ed));
            }
            meta_items.push(KeyedView::new("time", time_el));
            if msg.is_from_me {
                let tick_uri = if msg.is_read {
                    read_tick_uri()
                } else if msg.is_delivered {
                    delivered_tick_uri()
                } else {
                    sent_tick_uri()
                };
                let tick_view: View = image(tick_uri)
                    .width(14.0)
                    .height(14.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .into();
                meta_items.push(KeyedView::new("tick", tick_view));
            }
            let panel = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(3.0)
                .horizontal_alignment(HorizontalAlignment::Right)
                .margin(meta_margin)
                .keyed_children(meta_items);
            if inline_meta {
                panel
                    .grid_column(1)
                    .vertical_alignment(VerticalAlignment::Bottom)
            } else {
                panel
            }
        };
        let meta: View = meta_stack.into();

        let text_el: View = if msg.is_deleted {
            TextBlock::new()
                .text("⊘ This message was deleted")
                .font_size(14.0)
                .foreground(bubble_meta_color(scheme))
                .text_wrapping(TextWrapping::Wrap)
                .into()
        } else if let [(segment_text, bold, false)] = self.text.segments.as_slice() {
            let weight = if *bold {
                FontWeight::SEMI_BOLD
            } else {
                FontWeight::NORMAL
            };
            TextBlock::new()
                .text(segment_text)
                .font_size(14.0)
                .font_weight(weight)
                .foreground(bubble_text_color(scheme))
                .text_wrapping(TextWrapping::Wrap)
                .into()
        } else {
            RichTextBlock::new()
                .paragraphs(RichText::single_paragraph(rich_text_inlines(
                    &self.text.segments,
                )))
                .font_size(14.0)
                .text_wrapping(TextWrapping::Wrap)
                .into()
        };

        let bubble: View = if !msg.is_deleted && msg.media_type == "sticker" {
            build_sticker_bubble(msg, chat_jid, sender_line, actions, bubble_max_width, scheme)
        } else if !msg.is_deleted
            && let Some(att) = &msg.media
        {
            if att.is_audio {
                let playback = self.playback.clone().unwrap_or(AudioPlaybackView {
                    is_active: false,
                    is_playing: false,
                    position_secs: 0.0,
                    duration_secs: 0.0,
                    rate: 1.0,
                });
                build_audio_bubble(
                    msg,
                    att,
                    chat_jid,
                    default_avatar,
                    sender_line,
                    meta,
                    playback,
                    self.text.audio_bars.as_deref(),
                    actions,
                    bubble_bg,
                    bubble_max_width,
                    scheme,
                )
            } else {
                build_media_bubble(
                    msg,
                    att,
                    chat_jid,
                    sender_line,
                    text_opt.map(|_| text_el),
                    inline_meta,
                    meta,
                    actions,
                    bubble_bg,
                    bubble_max_width,
                    scheme,
                )
            }
        } else {
            let mut bubble_children: Vec<KeyedView> = Vec::new();
            if let Some(sender) = sender_line {
                bubble_children.push(KeyedView::new("sender", sender));
            }
            if !msg.is_deleted
                && let Some(quoted) = &msg.quoted
            {
                bubble_children.push(KeyedView::new(
                    "quote",
                    build_quoted_card(quoted, chat_jid, actions, scheme, true),
                ));
            }
            if inline_meta {
                let body = Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .children((text_el, meta));
                bubble_children.push(KeyedView::new("body", body));
            } else {
                bubble_children.push(KeyedView::new("text", text_el));
                bubble_children.push(KeyedView::new("meta", meta));
            }

            Border::new()
                .background(bubble_bg)
                .border_brush(bubble_border_color(msg.is_from_me, scheme))
                .border_thickness(bubble_border_thickness(scheme))
                .corner_radius(BUBBLE_CORNER_RADIUS)
                .padding(Thickness::new(10.0, 6.0, 10.0, 7.0))
                .max_width(bubble_max_width)
                .content(
                    StackPanel::new()
                        .spacing(1.0)
                        .keyed_children(bubble_children),
                )
                .into()
        };

        let bubble: View = if msg.is_deleted || input.selection_active {
            bubble
        } else {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let mut items = Vec::with_capacity(4);
            if input.can_reply {
                items.push(MenuItem::item("reply", "Reply"));
            }
            if input.can_reply && msg.can_edit(now_ms) {
                items.push(MenuItem::item("edit", "Edit"));
            }
            if !chat_jid.ends_with("@newsletter") {
                items.push(MenuItem::item("select", "Select"));
                items.push(MenuItem::item("delete", "Delete"));
            }
            if items.is_empty() {
                bubble
            } else {
                let on_reply = actions.on_reply.clone();
                let on_edit = actions.on_edit.clone();
                let on_select = actions.on_start_select.clone();
                let on_delete = actions.on_delete_message.clone();
                let reply_target = quoted_from_message(msg);
                let edit_target = msg.text_content.clone().map(|original_text| EditingMessage {
                    message_id: msg.id.clone(),
                    original_text,
                });
                let message_id = msg.id.clone();
                bubble.menu(Menu::new(items, move |key: Key| match key.as_str() {
                    Some("reply") => on_reply.call(reply_target.clone()),
                    Some("edit") => {
                        if let Some(ref target) = edit_target {
                            on_edit.call(target.clone());
                        }
                    }
                    Some("select") => on_select.call(message_id.clone()),
                    Some("delete") => on_delete.call(message_id.clone()),
                    _ => {}
                }))
            }
        };

        let alignment = if msg.is_from_me {
            HorizontalAlignment::Right
        } else {
            HorizontalAlignment::Left
        };

        let bubble_block: View = if !msg.is_deleted && !msg.reactions.is_empty() {
            let (rxn_bg, rxn_border) = reaction_pill_colors(scheme);
            let emojis = msg
                .reactions
                .iter()
                .take(3)
                .map(|(emoji, _)| emoji.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let total_count: usize = msg.reactions.iter().map(|(_, count)| *count).sum();
            let mut pill_items: Vec<KeyedView> = vec![KeyedView::new(
                "emojis",
                TextBlock::new()
                    .text(&emojis)
                    .font_size(12.5)
                    .foreground(ThemeBrush::PrimaryText)
                    .vertical_alignment(VerticalAlignment::Center),
            )];
            if total_count > 1 {
                pill_items.push(KeyedView::new(
                    "count",
                    TextBlock::new()
                        .text(total_count.to_string())
                        .font_size(11.5)
                        .foreground(reaction_count_color(scheme))
                        .vertical_alignment(VerticalAlignment::Center),
                ));
            }
            let rxn_bar = Border::new()
                .background(rxn_bg)
                .border_brush(rxn_border)
                .border_thickness(Thickness::new(1.0, 1.0, 1.0, 1.0))
                .corner_radius(12.0)
                .padding(Thickness::new(7.0, 2.0, 7.0, 3.0))
                .margin(Thickness::new(8.0, -7.0, 8.0, 3.0))
                .horizontal_alignment(alignment)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(4.0)
                        .keyed_children(pill_items),
                );
            StackPanel::new()
                .spacing(0.0)
                .horizontal_alignment(alignment)
                .children((bubble, rxn_bar))
                .into()
        } else {
            bubble
        };

        let row_content: View = if is_group && !msg.is_from_me {
            let avatar_slot: View = if is_first_in_group {
                let avatar_uri = msg.sender_avatar_uri.as_deref().unwrap_or(default_avatar);
                Border::new()
                    .vertical_alignment(VerticalAlignment::Top)
                    .margin(Thickness::new(0.0, 0.0, 8.0, 0.0))
                    .content(avatar_placeholder(avatar_uri, 32.0, 16.0, scheme))
                    .into()
            } else {
                Border::new()
                    .width(32.0)
                    .margin(Thickness::new(0.0, 0.0, 8.0, 0.0))
                    .content(TextBlock::new())
                    .into()
            };
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .horizontal_alignment(HorizontalAlignment::Left)
                .margin(Thickness::new(0.0, top_margin, 0.0, 0.0))
                .children((avatar_slot, bubble_block))
                .into()
        } else {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .horizontal_alignment(alignment)
                .margin(Thickness::new(0.0, top_margin, 0.0, 0.0))
                .children((bubble_block,))
                .into()
        };

        let row: View = if input.is_highlighted {
            Border::new()
                .background(quote_highlight_color(scheme))
                .corner_radius(6.0)
                .padding(Thickness::new(4.0, 2.0, 4.0, 2.0))
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .content(row_content)
                .into()
        } else {
            row_content
        };

        if !input.selection_active || msg.is_deleted {
            return row;
        }

        let on_toggle = actions.on_toggle_select.clone();
        let message_id = msg.id.clone();
        let overlay = Border::new()
            .background(Color::transparent())
            .grid_column(0)
            .grid_column_span(2)
            .on_pointer_pressed(move |info: PointerEventInfo| {
                if is_primary_press(&info) {
                    on_toggle.call(message_id.clone());
                }
            });
        Grid::new()
            .columns([GridLength::Auto, GridLength::STAR])
            .children((
                selection_checkbox(input.is_selected, scheme),
                Border::new().grid_column(1).content(row),
                overlay,
            ))
            .into()
    }
}

struct MessageList {
    dates: MessageDates,
    scroll_view: ElementRef<ScrollView>,
    _scroll_observation: ElementObservation,
    scroll_gate: Arc<Mutex<ScrollGate>>,
    metrics: ScrollViewMetrics,
    chat_jid: String,
    open_generation: u64,
    scroll_request: Option<u64>,
    pending_open: bool,
    open_ready: bool,
    hide_until_scrolled: bool,
    _reveal_timer: Option<ComponentTimer>,
    loading_older: bool,
    last_first_message_id: Option<String>,
    last_newest_message_id: Option<String>,
    _load_older_timer: Option<ComponentTimer>,
    pending_prepend: Option<PrependAnchor>,
    last_jump_seq: u64,
    pending_jump_id: Option<String>,
    jump_layout_base_extent: Option<f64>,
    _jump_layout_timer: Option<ComponentTimer>,
    jump_retarget: Option<(String, u8)>,
    _jump_retarget_timer: Option<ComponentTimer>,
    last_message_count: usize,
    highlighted_id: Option<String>,
    _highlight_timer: Option<ComponentTimer>,
}

impl MessageList {

    fn try_scroll_to_latest(&mut self) {
        if !self.pending_open
            || !self.open_ready
            || self.metrics.viewport_height <= 0.0
            || self.metrics.extent_height <= 0.0
        {
            return;
        }
        let max_offset = (self.metrics.extent_height - self.metrics.viewport_height).max(0.0);
        if self.metrics.vertical_offset >= max_offset - 1.0 {
            self.pending_open = false;
            self.open_ready = false;
            self.hide_until_scrolled = false;
            self._reveal_timer = None;
            return;
        }
        let _ = self
            .scroll_view
            .request_scroll_to(0.0, 1_000_000.0, false, |_| {});
    }

    fn try_restore_prepend(&mut self, input: &MessageListProps) -> bool {
        let Some(anchor) = self.pending_prepend.as_mut() else {
            return false;
        };
        let first_id = input.messages.first().map(|message| message.id.as_str());
        if first_id == anchor.first_message_id.as_deref() {
            anchor.message_count = input.messages.len();
            anchor.vertical_offset = self.metrics.vertical_offset;
            anchor.extent_height = self.metrics.extent_height;
            return false;
        }
        if input.messages.len() <= anchor.message_count
            || self.metrics.extent_height <= anchor.extent_height
        {
            return false;
        }
        let anchor = self.pending_prepend.take().unwrap();
        if anchor.vertical_offset > 0.5 {
            return true;
        }
        let target = anchor.vertical_offset + self.metrics.extent_height - anchor.extent_height;
        let accepted = self
            .scroll_view
            .request_scroll_to(0.0, target, false, |_| {});
        if !accepted {
            self.pending_prepend = Some(anchor);
        }
        accepted
    }

    fn sync_scroll_gate(&self, has_older: bool) {
        if let Ok(mut gate) = self.scroll_gate.lock() {
            gate.pending_open = self.pending_open;
            gate.pending_prepend = self.pending_prepend.is_some();
            gate.pending_jump = self.pending_jump_id.is_some() || self.jump_retarget.is_some() || self.highlighted_id.is_some();
            gate.has_older = has_older;
            gate.loading_older = self.loading_older;
        }
    }

    fn request_load_older(&mut self, input: &MessageListProps, context: &ComponentContext<Self>) {
        if self.loading_older
            || !input.has_older
            || self.pending_open
            || self.pending_jump_id.is_some()
        {
            return;
        }
        if let Ok(gate) = self.scroll_gate.lock() {
            self.metrics = gate.metrics;
        }
        self.loading_older = true;
        self.pending_prepend = Some(PrependAnchor {
            first_message_id: input.messages.first().map(|message| message.id.clone()),
            message_count: input.messages.len(),
            vertical_offset: self.metrics.vertical_offset,
            extent_height: self.metrics.extent_height,
        });
        self._load_older_timer = Some(
            context.set_timeout(Duration::from_secs(6), MessageListMessage::LoadOlderTimeout),
        );
        self.sync_scroll_gate(input.has_older);
        input.on_load_older.call(input.chat_jid.clone());
    }

    fn try_jump_to_target(
        &mut self,
        input: &MessageListProps,
        context: &ComponentContext<Self>,
    ) {
        let Some(ref target_id) = self.pending_jump_id else {
            return;
        };
        if let Ok(gate) = self.scroll_gate.lock() {
            if gate.metrics.viewport_height > 0.0 && gate.metrics.extent_height > 0.0 {
                self.metrics = gate.metrics;
            }
        }
        if let Some(base_extent) = self.jump_layout_base_extent
            && (self.metrics.extent_height - base_extent).abs() > 100.0
        {
            self.jump_layout_base_extent = None;
            self._jump_layout_timer = None;
        }
        if self.jump_layout_base_extent.is_some()
            || self.metrics.viewport_height <= 0.0
            || self.metrics.extent_height <= 0.0
        {
            tracing::info!(
                chat_jid = %self.chat_jid,
                target_id = %target_id,
                jump_needs_layout = self.jump_layout_base_extent.is_some(),
                extent_height = self.metrics.extent_height,
                viewport_height = self.metrics.viewport_height,
                "jump to target deferred"
            );
            return;
        }
        let is_group = self.chat_jid.ends_with("@g.us");
        let Some(est) = estimate_message_scroll_offset_details(
            &input.messages,
            target_id,
            input.has_older,
            is_group,
            self.metrics.viewport_width,
            self.metrics.extent_height,
            self.metrics.viewport_height,
        ) else {
            tracing::warn!(
                chat_jid = %self.chat_jid,
                target_id = %target_id,
                messages_len = input.messages.len(),
                "jump to target offset not found"
            );
            self.pending_jump_id = None;
            return;
        };
        let target_msg = &input.messages[est.target_idx];
        let target_media = target_msg.media_type.as_str();
        let target_preview: String = target_msg
            .text_content
            .as_deref()
            .unwrap_or("")
            .chars()
            .take(40)
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        let done_jid = self.chat_jid.clone();
        let done_target = target_id.clone();
        let requested_y = est.target_y;
        let jump_seq = self.last_jump_seq;
        let sender = context.sender();
        let accepted = self
            .scroll_view
            .request_scroll_to(0.0, est.target_y, false, move |res| match res {
                Ok(m) => {
                    tracing::info!(
                        chat_jid = %done_jid,
                        target_id = %done_target,
                        requested_y,
                        final_offset = m.vertical_offset,
                        final_extent = m.extent_height,
                        final_viewport = m.viewport_height,
                        "jump scroll_to completed"
                    );
                    let _ = sender.send(MessageListMessage::JumpScrollCompleted(jump_seq, m));
                }
                Err(err) => tracing::warn!(
                    chat_jid = %done_jid,
                    target_id = %done_target,
                    requested_y,
                    error = ?err,
                    "jump scroll_to failed"
                ),
            });
        tracing::info!(
            chat_jid = %self.chat_jid,
            target_id = %target_id,
            target_idx = est.target_idx,
            messages_len = input.messages.len(),
            target_media,
            target_preview = %target_preview,
            start_offset = self.metrics.vertical_offset,
            target_y = est.target_y,
            mid = est.mid,
            total_weight = est.total_weight,
            dist_from_bottom = est.dist_from_bottom,
            weight_proportional = est.weight_proportional,
            index_proportional = est.index_proportional,
            index_blend = est.index_blend,
            zone = est.zone,
            target_px = est.target_px,
            extent_height = self.metrics.extent_height,
            viewport_height = self.metrics.viewport_height,
            viewport_width = self.metrics.viewport_width,
            accepted,
            "jump to target scroll requested"
        );
        if accepted {
            let retarget_id = target_id.clone();
            self.pending_jump_id = None;
            self.jump_retarget = Some((retarget_id, 3));
            self._jump_retarget_timer = Some(context.set_timeout(
                Duration::from_millis(1200),
                MessageListMessage::ClearJumpRetarget,
            ));
        }
    }
}

impl Component for MessageList {
    type Input = MessageListProps;
    type Message = MessageListMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let mut dates = MessageDates::default();
        dates.sync(input.messages.iter().map(|msg| msg.timestamp));
        let scroll_request = (!input.messages.is_empty()).then_some(input.open_generation);
        let scroll_view = ElementRef::new();
        let observed = context.callback(MessageListMessage::View);
        let scroll_gate = Arc::new(Mutex::new(ScrollGate {
            metrics: ScrollViewMetrics::default(),
            last_reported_viewport_width: 0.0,
            pending_open: scroll_request.is_some(),
            pending_prepend: false,
            pending_jump: false,
            has_older: input.has_older,
            loading_older: false,
        }));
        let gate_for_cb = Arc::clone(&scroll_gate);
        let scroll_observation = scroll_view.observe_view(move |metrics| {
            let notify = gate_for_cb
                .lock()
                .map(|mut gate| should_notify_scroll_view(&mut gate, metrics))
                .unwrap_or(true);
            if notify {
                observed.call(metrics);
            }
        });
        Self {
            dates,
            scroll_view,
            _scroll_observation: scroll_observation,
            scroll_gate,
            metrics: ScrollViewMetrics::default(),
            chat_jid: input.chat_jid.clone(),
            open_generation: input.open_generation,
            pending_open: scroll_request.is_some(),
            open_ready: false,
            hide_until_scrolled: scroll_request.is_some(),
            _reveal_timer: scroll_request.map(|_| {
                context.set_timeout(Duration::from_millis(180), MessageListMessage::RevealTimeout)
            }),
            loading_older: false,
            last_first_message_id: input.messages.first().map(|m| m.id.clone()),
            last_newest_message_id: input.messages.last().map(|m| m.id.clone()),
            _load_older_timer: None,
            pending_prepend: None,
            scroll_request,
            last_jump_seq: input.jump_request.as_ref().map_or(0, |(seq, _)| *seq),
            pending_jump_id: None,
            jump_layout_base_extent: None,
            _jump_layout_timer: None,
            jump_retarget: None,
            _jump_retarget_timer: None,
            last_message_count: input.messages.len(),
            highlighted_id: None,
            _highlight_timer: None,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        self.dates.sync(input.messages.iter().map(|msg| msg.timestamp));
        let mut chat_or_gen_changed = false;
        if self.chat_jid != input.chat_jid {
            chat_or_gen_changed = true;
            self.chat_jid = input.chat_jid.clone();
            self.metrics.vertical_offset = 0.0;
            self.metrics.extent_height = 0.0;
            self.metrics.viewport_height = 0.0;
            self.scroll_request = None;
            self.pending_open = false;
            self.open_ready = false;
            self.hide_until_scrolled = true;
            self._reveal_timer = None;
            self.loading_older = false;
            self._load_older_timer = None;
            self.last_first_message_id = input.messages.first().map(|m| m.id.clone());
            self.last_newest_message_id = input.messages.last().map(|m| m.id.clone());
            self.pending_prepend = None;
            self.pending_jump_id = None;
            self.jump_layout_base_extent = None;
            self._jump_layout_timer = None;
            self.jump_retarget = None;
            self._jump_retarget_timer = None;
            self.highlighted_id = None;
            self._highlight_timer = None;
            self.last_message_count = input.messages.len();
        }
        if self.open_generation != input.open_generation {
            chat_or_gen_changed = true;
            self.open_generation = input.open_generation;
            self.scroll_request = (!input.messages.is_empty()).then_some(input.open_generation);
            self.pending_open = self.scroll_request.is_some();
            self.open_ready = false;
            self.hide_until_scrolled = self.pending_open;
            self._reveal_timer = self.pending_open.then(|| {
                context.set_timeout(Duration::from_millis(180), MessageListMessage::RevealTimeout)
            });
            self.loading_older = false;
            self._load_older_timer = None;
            self.last_first_message_id = input.messages.first().map(|m| m.id.clone());
            self.last_newest_message_id = input.messages.last().map(|m| m.id.clone());
            self.pending_prepend = None;
            self.pending_jump_id = None;
            self.jump_layout_base_extent = None;
            self._jump_layout_timer = None;
            self.jump_retarget = None;
            self._jump_retarget_timer = None;
            self.highlighted_id = None;
            self._highlight_timer = None;
        }
        let newest = input.messages.last();
        let newest_id = newest.map(|m| m.id.as_str());
        if !chat_or_gen_changed && newest_id != self.last_newest_message_id.as_deref() {
            if newest.is_some_and(|m| m.is_from_me) {
                self.pending_open = true;
                self.open_ready = false;
                let next_req = self.scroll_request.unwrap_or(0).wrapping_add(1).max(1);
                self.scroll_request = Some(next_req);
            }
            self.last_newest_message_id = newest_id.map(ToString::to_string);
        } else if chat_or_gen_changed {
            self.last_newest_message_id = newest_id.map(ToString::to_string);
        }
        let first_id = input.messages.first().map(|m| m.id.as_str());
        if first_id != self.last_first_message_id.as_deref() || !input.has_older {
            self.loading_older = false;
            self._load_older_timer = None;
            self.last_first_message_id = first_id.map(ToString::to_string);
        }
        if let Some((seq, target_id)) = &input.jump_request
            && *seq != self.last_jump_seq
        {
            self.last_jump_seq = *seq;
            self.pending_open = false;
            self.hide_until_scrolled = false;
            self._reveal_timer = None;
            self.jump_layout_base_extent = (input.messages.len() != self.last_message_count
                && self.metrics.extent_height > 0.0)
                .then_some(self.metrics.extent_height);
            self._jump_layout_timer = self.jump_layout_base_extent.is_some().then(|| {
                context.set_timeout(
                    Duration::from_millis(250),
                    MessageListMessage::JumpLayoutTimeout,
                )
            });
            self.pending_jump_id = Some(target_id.clone());
            self.highlighted_id = Some(target_id.clone());
            self._highlight_timer = Some(
                context.set_timeout(Duration::from_millis(1800), MessageListMessage::ClearHighlight),
            );
            tracing::info!(
                chat_jid = %self.chat_jid,
                seq,
                target_id = %target_id,
                messages_len = input.messages.len(),
                last_message_count = self.last_message_count,
                jump_needs_layout = self.jump_layout_base_extent.is_some(),
                extent_height = self.metrics.extent_height,
                viewport_height = self.metrics.viewport_height,
                "jump request latched"
            );
        }
        self.last_message_count = input.messages.len();
        self.sync_scroll_gate(input.has_older);
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        let is_view_update = matches!(message, MessageListMessage::View(_));
        match message {
            MessageListMessage::View(metrics) => {
                if let Some(base_extent) = self.jump_layout_base_extent
                    && (metrics.extent_height - base_extent).abs() > 100.0
                {
                    self.jump_layout_base_extent = None;
                    self._jump_layout_timer = None;
                }
                self.metrics = metrics;
            }
            MessageListMessage::OpenReady => self.open_ready = true,
            MessageListMessage::RevealTimeout => {
                self.hide_until_scrolled = false;
                self._reveal_timer = None;
            }
            MessageListMessage::JumpReady => {}
            MessageListMessage::JumpLayoutTimeout => {
                if self.jump_layout_base_extent.take().is_some() {
                    tracing::warn!(
                        chat_jid = %self.chat_jid,
                        pending_jump_id = ?self.pending_jump_id,
                        extent_height = self.metrics.extent_height,
                        viewport_height = self.metrics.viewport_height,
                        "jump layout timeout fired before extent_height changed"
                    );
                }
                self._jump_layout_timer = None;
            }
            MessageListMessage::ClearJumpRetarget => {
                self.jump_retarget = None;
                self._jump_retarget_timer = None;
            }
            MessageListMessage::JumpScrollCompleted(seq, metrics) => {
                self.metrics = metrics;
                if seq != self.last_jump_seq {
                    return;
                }
                if let Some((target_id, remaining)) = self.jump_retarget.clone() {
                    if remaining > 0
                        && metrics.viewport_height > 0.0
                        && metrics.extent_height > 0.0
                        && let Some(est) = estimate_message_scroll_offset_details(
                            &context.input().messages,
                            &target_id,
                            context.input().has_older,
                            self.chat_jid.ends_with("@g.us"),
                            metrics.viewport_width,
                            metrics.extent_height,
                            metrics.viewport_height,
                        )
                    {
                        if (est.target_y - metrics.vertical_offset).abs() > 60.0 {
                            let done_jid = self.chat_jid.clone();
                            let done_target = target_id.clone();
                            let requested_y = est.target_y;
                            let sender = context.sender();
                            let _ = self.scroll_view.request_scroll_to(
                                0.0,
                                est.target_y,
                                false,
                                move |res| match res {
                                    Ok(m) => {
                                        tracing::info!(
                                            chat_jid = %done_jid,
                                            target_id = %done_target,
                                            requested_y,
                                            final_offset = m.vertical_offset,
                                            final_extent = m.extent_height,
                                            final_viewport = m.viewport_height,
                                            "jump retarget scroll_to completed"
                                        );
                                        let _ = sender.send(
                                            MessageListMessage::JumpScrollCompleted(seq, m),
                                        );
                                    }
                                    Err(err) => tracing::warn!(
                                        chat_jid = %done_jid,
                                        target_id = %done_target,
                                        requested_y,
                                        error = ?err,
                                        "jump retarget scroll_to failed"
                                    ),
                                },
                            );
                            tracing::info!(
                                chat_jid = %self.chat_jid,
                                target_id = %target_id,
                                new_extent = metrics.extent_height,
                                actual_offset = metrics.vertical_offset,
                                new_target_y = est.target_y,
                                mid = est.mid,
                                total_weight = est.total_weight,
                                index_blend = est.index_blend,
                                remaining = remaining - 1,
                                "jump retargeted after scroll completed"
                            );
                            self.jump_retarget = Some((target_id, remaining - 1));
                        } else {
                            self.jump_retarget = None;
                            self._jump_retarget_timer = None;
                        }
                    } else {
                        self.jump_retarget = None;
                        self._jump_retarget_timer = None;
                    }
                }
            }
            MessageListMessage::LoadOlder(_jid) => {
                self.request_load_older(context.input(), context);
            }
            MessageListMessage::LoadOlderTimeout => {
                self.loading_older = false;
                self.pending_prepend = None;
                self._load_older_timer = None;
            }
            MessageListMessage::JumpToQuote(jid, target_id) => {
                context.input().on_jump_to_message.call((jid, target_id));
            }
            MessageListMessage::DownloadMedia(message_id) => {
                context.input().on_download_media.call(message_id);
            }
            MessageListMessage::OpenMedia(message_id) => {
                context.input().on_open_media.call(message_id);
            }
            MessageListMessage::Reply(quoted) => {
                context.input().on_reply.call(quoted);
            }
            MessageListMessage::Edit(editing) => {
                context.input().on_edit.call(editing);
            }
            MessageListMessage::StartSelect(message_id) => {
                context.input().selection.on_start.call(message_id);
            }
            MessageListMessage::ToggleSelect(message_id) => {
                context.input().selection.on_toggle.call(message_id);
            }
            MessageListMessage::DeleteMessage(message_id) => {
                context.input().selection.on_delete.call(vec![message_id]);
            }
            MessageListMessage::ClearHighlight => {
                self.highlighted_id = None;
                self._highlight_timer = None;
            }
        }
        self.try_scroll_to_latest();
        let restored_prepend = self.try_restore_prepend(context.input());
        self.try_jump_to_target(context.input(), context);
        if is_view_update && !restored_prepend {
            let input = context.input();
            if should_auto_load_older(
                input.has_older,
                self.pending_open,
                self.loading_older,
                self.pending_prepend.is_some(),
                self.pending_jump_id.is_some() || self.jump_retarget.is_some() || self.highlighted_id.is_some(),
                self.metrics,
            ) {
                self.request_load_older(input, context);
            }
        }
        self.sync_scroll_gate(context.input().has_older);
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        if let Some(request) = self.scroll_request {
            let ready = context.sender();
            context.use_effect("open-latest", request, move || {
                let _ = ready.send(MessageListMessage::OpenReady);
                None
            });
        }
        if let Some((seq, _)) = &input.jump_request {
            let jump_ready = context.sender();
            context.use_effect("jump-to-quote", *seq, move || {
                let _ = jump_ready.send(MessageListMessage::JumpReady);
                None
            });
        }
        let messages = &input.messages;
        let has_older = input.has_older;
        let chat_jid = input.chat_jid.as_str();
        let scheme = input.scheme;
        if input.is_loading {
            return Border::new()
                .background(Color::transparent())
                .grid_row(1)
                .into();
        }
        if messages.is_empty() && input.typing.is_empty() {
            Border::new()
                .background(Color::transparent())
                .grid_row(1)
                .content(
                    ScrollViewer::new().content(
                        StackPanel::new()
                            .vertical_alignment(VerticalAlignment::Center)
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .children((
                                TextBlock::new()
                                    .text("No messages")
                                    .foreground(secondary_text(scheme))
                                    .font_size(14.0)
                                    .horizontal_alignment(HorizontalAlignment::Center)
                                    .vertical_alignment(VerticalAlignment::Center),
                            )),
                    ),
                )
                .into()
        } else {
            let mut bubbles: Vec<KeyedView> = Vec::new();

            if has_older {
                let pill: View = if self.loading_older {
                    Border::new()
                        .background(chat_list_background(scheme))
                        .corner_radius(8.0)
                        .padding(Thickness::new(10.0, 6.0, 10.0, 6.0))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .content(
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .children((
                                    ProgressRing::new()
                                        .is_active(true)
                                        .width(14.0)
                                        .height(14.0)
                                        .vertical_alignment(VerticalAlignment::Center),
                                    TextBlock::new()
                                        .text("Loading earlier messages...")
                                        .font_size(12.0)
                                        .font_weight(FontWeight::SEMI_BOLD)
                                        .foreground(secondary_text(scheme))
                                        .vertical_alignment(VerticalAlignment::Center),
                                )),
                        )
                        .into()
                } else {
                    let jid = chat_jid.to_string();
                    let load_older = context.sender();
                    Border::new()
                        .background(chat_list_background(scheme))
                        .corner_radius(8.0)
                        .padding(Thickness::new(10.0, 6.0, 10.0, 6.0))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .on_pointer_released(move |_| {
                            let _ = load_older.send(MessageListMessage::LoadOlder(jid.clone()));
                        })
                        .content(
                            TextBlock::new()
                                .text("Load earlier messages")
                                .font_size(12.0)
                                .font_weight(FontWeight::SEMI_BOLD)
                                .foreground(ThemeBrush::PrimaryText),
                        )
                        .into()
                };
                bubbles.push(KeyedView::new("load-older", pill));
            }

            let is_group = chat_jid.ends_with("@g.us");
            let today = chrono::Local::now().date_naive();
            let mut last_date = None;
            let normal_width = compute_bubble_max_width(self.metrics.viewport_width, false).round();
            let incoming_width = compute_bubble_max_width(self.metrics.viewport_width, is_group).round();
            let row_chat_jid: Arc<str> = Arc::from(chat_jid);
            let actions = std::rc::Rc::new(RowActions {
                on_jump_to_quote: context
                    .callback(|(jid, target_id)| MessageListMessage::JumpToQuote(jid, target_id)),
                on_download_media: context.callback(MessageListMessage::DownloadMedia),
                on_open_media: context.callback(MessageListMessage::OpenMedia),
                on_audio_toggle: input.audio_callbacks.on_toggle.clone(),
                on_audio_cycle_speed: input.audio_callbacks.on_cycle_speed.clone(),
                on_audio_seek: input.audio_callbacks.on_seek.clone(),
                on_reply: context.callback(MessageListMessage::Reply),
                on_edit: context.callback(MessageListMessage::Edit),
                on_start_select: context.callback(MessageListMessage::StartSelect),
                on_toggle_select: context.callback(MessageListMessage::ToggleSelect),
                on_delete_message: context.callback(MessageListMessage::DeleteMessage),
            });

            for (message_index, msg) in messages.iter().enumerate() {
                let new_day = if let Some(date) = self.dates.entries[message_index].1
                    && last_date != Some(date)
                {
                    let (key, label) = date_header(date, today);
                    bubbles.push(KeyedView::new(
                        format!("date-{key}"),
                        Border::new()
                            .background(date_header_background(scheme))
                            .corner_radius(6.0)
                            .padding(Thickness::new(12.0, 5.0, 12.0, 5.0))
                            .margin(Thickness::new(0.0, 10.0, 0.0, 6.0))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .content(
                                TextBlock::new()
                                    .text(&label)
                                    .font_size(12.0)
                                    .font_weight(FontWeight::SEMI_BOLD)
                                    .foreground(secondary_text(scheme)),
                            ),
                    ));
                    last_date = Some(date);
                    true
                } else {
                    false
                };

                let is_first_in_group = if message_index == 0 || new_day {
                    true
                } else {
                    let prev = &messages[message_index - 1];
                    prev.is_from_me != msg.is_from_me
                        || (!msg.is_from_me && prev.sender_jid != msg.sender_jid)
                };
                let top_margin = if new_day || (message_index == 0 && !has_older) {
                    0.0
                } else if message_index == 0 {
                    6.0
                } else if is_first_in_group {
                    10.0
                } else {
                    2.0
                };
                let bubble_max_width = if msg.is_from_me { normal_width } else { incoming_width };
                let is_audio_msg = !msg.is_deleted
                    && msg.media.as_ref().is_some_and(|att| att.is_audio);
                let audio_playback = input
                    .active_audio
                    .as_ref()
                    .filter(|control| is_audio_msg && control.message_id == msg.id)
                    .cloned();

                bubbles.push(KeyedView::new(
                    msg.id.clone(),
                    View::component::<MessageRow>(MessageRowProps {
                        msg: Arc::clone(msg),
                        chat_jid: Arc::clone(&row_chat_jid),
                        is_group,
                        is_first_in_group,
                        top_margin,
                        bubble_max_width,
                        is_highlighted: self.highlighted_id.as_deref() == Some(msg.id.as_str()),
                        can_reply: input.can_reply,
                        selection_active: input.selection.active && !msg.is_deleted,
                        is_selected: input.selection.selected.iter().any(|id| id == &msg.id),
                        audio_playback,
                        scheme,
                        actions: std::rc::Rc::clone(&actions),
                    }),
                ));
            }

            if !input.typing.is_empty() {
                bubbles.push(KeyedView::new(
                    "typing-indicator",
                    View::component::<TypingBubble>(TypingBubbleProps {
                        is_group,
                        participants: input.typing.clone(),
                        scheme,
                    }),
                ));
            }

            Border::new()
                .background(Color::transparent())
                .grid_row(1)
                .opacity(if self.hide_until_scrolled { 0.0 } else { 1.0 })
                .content(
                    ScrollView::new()
                        .element_ref(&self.scroll_view)
                        .content_orientation(ScrollingContentOrientation::Vertical)
                        .vertical_anchor_ratio(
                            if self.pending_jump_id.is_some()
                                || self.jump_retarget.is_some()
                                || self.highlighted_id.is_some()
                            {
                                0.0
                            } else {
                                1.0
                            },
                        )
                        .content(
                            Border::new()
                                .padding(Thickness::new(24.0, 8.0, 24.0, 20.0))
                                .content(
                                    ItemsRepeater::new()
                                        .vertical_alignment(VerticalAlignment::Bottom)
                                        .items(bubbles),
                                ),
                        ),
                )
                .into()
        }
    }
}

fn composer_icon_button(glyph: &str, col: i32, right_margin: f64, scheme: ColorScheme) -> View {
    Button::new()
        .style(ButtonStyle::Subtle)
        .width(40.0)
        .height(40.0)
        .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
        .margin(Thickness::new(0.0, 0.0, right_margin, 0.0))
        .grid_row(1)
        .grid_column(col)
        .vertical_alignment(VerticalAlignment::Bottom)
        .content(
            FontIcon::new()
                .glyph(glyph)
                .font_size(16.0)
                .foreground(secondary_text(scheme)),
        )
        .into()
}

fn printable_type_to_focus_char(code_unit: u16) -> Option<char> {
    let ch = char::from_u32(u32::from(code_unit))?;
    (!ch.is_control()).then_some(ch)
}

#[derive(Clone)]
struct MessageComposerProps {
    chat_jid: String,
    reply_to: Option<QuotedMessage>,
    editing: Option<EditingMessage>,
    composer_focus_gen: u64,
    typed_char_event: Option<(u64, char)>,
    focused_flag: Arc<AtomicBool>,
    on_send_text: Callback<(String, String, Option<QuotedMessage>)>,
    on_edit_message: Callback<(String, String, String)>,
    on_cancel_reply: Callback<()>,
    on_cancel_edit: Callback<()>,
    scheme: ColorScheme,
}

impl PartialEq for MessageComposerProps {
    fn eq(&self, other: &Self) -> bool {
        self.chat_jid == other.chat_jid
            && self.reply_to == other.reply_to
            && self.editing == other.editing
            && self.composer_focus_gen == other.composer_focus_gen
            && self.typed_char_event == other.typed_char_event
            && self.scheme == other.scheme
    }
}

#[derive(Clone)]
enum ComposerMessage {
    TextChanged(String),
    Submit,
    CancelReply,
    CancelEdit,
    FocusInput,
}

struct MessageComposer {
    chat_jid: String,
    draft: String,
    drafts: std::collections::HashMap<String, String>,
    last_editing_id: Option<String>,
    input_ref: ElementRef<TextBox>,
    last_focus_gen: u64,
    last_typed_gen: u64,
    _focus_timer: Option<ComponentTimer>,
}

impl Component for MessageComposer {
    type Input = MessageComposerProps;
    type Message = ComposerMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        Self {
            chat_jid: input.chat_jid.clone(),
            draft: input
                .editing
                .as_ref()
                .map(|e| e.original_text.clone())
                .unwrap_or_default(),
            drafts: std::collections::HashMap::new(),
            last_editing_id: input.editing.as_ref().map(|e| e.message_id.clone()),
            input_ref: ElementRef::new(),
            last_focus_gen: input.composer_focus_gen,
            last_typed_gen: input.typed_char_event.map_or(0, |(generation, _)| generation),
            _focus_timer: Some(
                context.set_timeout(Duration::from_millis(60), ComposerMessage::FocusInput),
            ),
        }
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        if self.chat_jid != input.chat_jid {
            if self.last_editing_id.is_none() {
                if self.draft.trim().is_empty() {
                    self.drafts.remove(&self.chat_jid);
                } else {
                    self.drafts.insert(self.chat_jid.clone(), std::mem::take(&mut self.draft));
                }
            } else {
                self.last_editing_id = None;
            }
            self.chat_jid = input.chat_jid.clone();
            self.draft = self.drafts.remove(&self.chat_jid).unwrap_or_default();
        }
        let next_editing_id = input.editing.as_ref().map(|e| e.message_id.as_str());
        if self.last_editing_id.as_deref() != next_editing_id {
            if let Some(ref edit) = input.editing {
                if self.last_editing_id.is_none() && !self.draft.trim().is_empty() {
                    self.drafts.insert(self.chat_jid.clone(), std::mem::take(&mut self.draft));
                }
                self.draft = edit.original_text.clone();
                self.last_editing_id = Some(edit.message_id.clone());
            } else {
                self.last_editing_id = None;
                self.draft = self.drafts.remove(&self.chat_jid).unwrap_or_default();
            }
        }
        if let Some((generation, ch)) = input.typed_char_event {
            if generation != self.last_typed_gen {
                self.last_typed_gen = generation;
                self.draft.push(ch);
            }
        }
        if input.composer_focus_gen != self.last_focus_gen {
            self.last_focus_gen = input.composer_focus_gen;
            let _ = self.input_ref.request_focus();
            self._focus_timer =
                Some(context.set_timeout(Duration::from_millis(60), ComposerMessage::FocusInput));
        }
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        match message {
            ComposerMessage::TextChanged(text) => self.draft = text,
            ComposerMessage::Submit => {
                if let Some(trimmed) = crate::protocol::worker::normalize_outgoing_text(&self.draft) {
                    let input = context.input();
                    if let Some(ref edit) = input.editing {
                        if trimmed != edit.original_text {
                            input.on_edit_message.call((
                                self.chat_jid.clone(),
                                edit.message_id.clone(),
                                trimmed,
                            ));
                        }
                        self.last_editing_id = None;
                        self.draft = self.drafts.remove(&self.chat_jid).unwrap_or_default();
                        input.on_cancel_edit.call(());
                    } else {
                        let reply_to = input.reply_to.clone();
                        input
                            .on_send_text
                            .call((self.chat_jid.clone(), trimmed, reply_to.clone()));
                        if reply_to.is_some() {
                            input.on_cancel_reply.call(());
                        }
                        self.draft.clear();
                        self.drafts.remove(&self.chat_jid);
                    }
                }
            }
            ComposerMessage::CancelReply => {
                context.input().on_cancel_reply.call(());
            }
            ComposerMessage::CancelEdit => {
                self.last_editing_id = None;
                self.draft = self.drafts.remove(&self.chat_jid).unwrap_or_default();
                context.input().on_cancel_edit.call(());
            }
            ComposerMessage::FocusInput => {
                let _ = self.input_ref.request_focus();
                self._focus_timer = None;
            }
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let scheme = input.scheme;
        let emoji_btn = composer_icon_button("\u{E76E}", 0, 4.0, scheme);
        let attach_btn = composer_icon_button("\u{E723}", 1, 4.0, scheme);
        let has_reply = input.reply_to.is_some();
        let has_edit = input.editing.is_some();

        let key_sender = context.sender();
        let got_focus_flag = Arc::clone(&input.focused_flag);
        let lost_focus_flag = Arc::clone(&input.focused_flag);
        let message_input = Border::new()
            .background(Color::transparent())
            .margin(Thickness::new(0.0, 0.0, 4.0, 0.0))
            .grid_row(1)
            .grid_column(2)
            .vertical_alignment(VerticalAlignment::Center)
            .on_got_focus(move |_info: FocusEventInfo| {
                got_focus_flag.store(true, Ordering::Release);
            })
            .on_lost_focus(move |_info: FocusEventInfo| {
                lost_focus_flag.store(false, Ordering::Release);
            })
            .on_preview_key_down(RoutedCallback::new(move |info: KeyEventInfo| {
                if info.key == VirtualKey::ENTER && !info.modifiers.contains(InputModifiers::SHIFT) {
                    let _ = key_sender.send(ComposerMessage::Submit);
                    true
                } else if info.key == VirtualKey::ESCAPE && has_edit {
                    let _ = key_sender.send(ComposerMessage::CancelEdit);
                    true
                } else if info.key == VirtualKey::ESCAPE && has_reply {
                    let _ = key_sender.send(ComposerMessage::CancelReply);
                    true
                } else {
                    false
                }
            }))
            .content(
                TextBox::new()
                    .element_ref(&self.input_ref)
                    .text(&self.draft)
                    .background(Color::transparent())
                    .border_brush(Color::transparent())
                    .border_thickness(Thickness::new(0.0, 0.0, 0.0, 0.0))
                    .padding(Thickness::new(12.0, 8.0, 12.0, 8.0))
                    .placeholder_text("Type a message")
                    .text_wrapping(TextWrapping::Wrap)
                    .accepts_return(true)
                    .min_width(40.0)
                    .min_height(36.0)
                    .max_height(120.0)
                    .on_text_changed(context.callback(|text: std::rc::Rc<str>| {
                        ComposerMessage::TextChanged(text.to_string())
                    })),
            );

        let trailing_btn: View = if self.draft.trim().is_empty() {
            composer_icon_button("\u{E720}", 3, 0.0, scheme)
        } else {
            let send_sender = context.sender();
            let send_color = match scheme {
                ColorScheme::Light => Color::rgb(0x1B, 0x87, 0x55),
                ColorScheme::Dark => Color::rgb(0x1D, 0xAA, 0x61),
            };
            Button::new()
                .style(ButtonStyle::Subtle)
                .width(40.0)
                .height(40.0)
                .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
                .grid_row(1)
                .grid_column(3)
                .vertical_alignment(VerticalAlignment::Bottom)
                .on_click(move || {
                    let _ = send_sender.send(ComposerMessage::Submit);
                })
                .content(
                    FontIcon::new()
                        .glyph("\u{E724}")
                        .font_size(16.0)
                        .foreground(send_color),
                )
                .into()
        };

        let cancel_sender = context.sender();
        let reply_banner: Option<View> = input.reply_to.as_ref().map(|reply| {
            let accent = if reply.is_from_me {
                quote_own_accent_color(scheme)
            } else {
                sender_color(&reply.sender_jid, scheme)
            };
            let bar = Border::new()
                .width(4.0)
                .corner_radius(CornerRadius::new(8.0, 0.0, 0.0, 8.0))
                .background(accent)
                .vertical_alignment(VerticalAlignment::Stretch)
                .grid_column(0);

            let mut text_children: Vec<KeyedView> = Vec::new();
            if let Some(sender_label) = quote_sender_label(reply) {
                text_children.push(KeyedView::new(
                    "reply-sender",
                    TextBlock::new()
                        .text(&sender_label)
                        .font_size(12.5)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(accent)
                        .max_lines(1)
                        .text_wrapping(TextWrapping::NoWrap)
                        .text_trimming(TextTrimming::CharacterEllipsis),
                ));
            }
            text_children.push(KeyedView::new(
                "reply-preview",
                TextBlock::new()
                    .text(&quote_preview_text(reply).replace('\n', " "))
                    .font_size(12.5)
                    .foreground(quote_text_color(scheme))
                    .max_lines(1)
                    .text_wrapping(TextWrapping::NoWrap)
                    .text_trimming(TextTrimming::CharacterEllipsis),
            ));
            let text_col = StackPanel::new()
                .spacing(2.0)
                .margin(Thickness::new(10.0, 6.0, 8.0, 6.0))
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1)
                .keyed_children(text_children);

            let close_btn = |col: i32| {
                Border::new()
                    .width(32.0)
                    .height(32.0)
                    .corner_radius(4.0)
                    .background(Color::transparent())
                    .margin(Thickness::new(0.0, 4.0, 4.0, 4.0))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(col)
                    .on_pointer_released(move |_| {
                        let _ = cancel_sender.send(ComposerMessage::CancelReply);
                    })
                    .content(
                        FontIcon::new()
                            .glyph("\u{E711}")
                            .font_size(12.0)
                            .foreground(secondary_text(scheme))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center),
                    )
            };

            Border::new()
                .background(quote_background_color(scheme))
                .corner_radius(8.0)
                .margin(Thickness::new(0.0, 0.0, 0.0, 4.0))
                .grid_row(0)
                .grid_column(2)
                .grid_column_span(2)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .content(if let Some(ref thumb_uri) = reply.thumb_uri {
                    let thumb = Border::new()
                        .width(44.0)
                        .height(44.0)
                        .corner_radius(4.0)
                        .margin(Thickness::new(4.0, 4.0, 4.0, 4.0))
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(2)
                        .content(
                            image(thumb_uri)
                                .stretch(Stretch::UniformToFill)
                                .vertical_alignment(VerticalAlignment::Center)
                                .horizontal_alignment(HorizontalAlignment::Center),
                        );
                    Grid::new()
                        .columns([
                            GridLength::Pixel(4.0),
                            GridLength::STAR,
                            GridLength::Auto,
                            GridLength::Auto,
                        ])
                        .children((bar, text_col, thumb, close_btn(3)))
                } else {
                    Grid::new()
                        .columns([GridLength::Pixel(4.0), GridLength::STAR, GridLength::Auto])
                        .children((bar, text_col, close_btn(2)))
                })
                .into()
        });

        let edit_cancel_sender = context.sender();
        let edit_banner: Option<View> = input.editing.as_ref().map(|edit| {
            let accent = quote_own_accent_color(scheme);
            let bar = Border::new()
                .width(4.0)
                .corner_radius(CornerRadius::new(8.0, 0.0, 0.0, 8.0))
                .background(accent)
                .vertical_alignment(VerticalAlignment::Stretch)
                .grid_column(0);

            let text_col = StackPanel::new()
                .spacing(2.0)
                .margin(Thickness::new(10.0, 6.0, 8.0, 6.0))
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1)
                .children((
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(6.0)
                        .children((
                            FontIcon::new()
                                .glyph("\u{E70F}")
                                .font_size(12.0)
                                .foreground(accent)
                                .vertical_alignment(VerticalAlignment::Center),
                            TextBlock::new()
                                .text("Editing message")
                                .font_size(12.5)
                                .font_weight(FontWeight::SEMI_BOLD)
                                .foreground(accent)
                                .vertical_alignment(VerticalAlignment::Center)
                                .max_lines(1)
                                .text_wrapping(TextWrapping::NoWrap)
                                .text_trimming(TextTrimming::CharacterEllipsis),
                        )),
                    TextBlock::new()
                        .text(&edit.original_text.replace(['\r', '\n'], " "))
                        .font_size(12.5)
                        .foreground(quote_text_color(scheme))
                        .max_lines(1)
                        .text_wrapping(TextWrapping::NoWrap)
                        .text_trimming(TextTrimming::CharacterEllipsis),
                ));

            let close_btn = Border::new()
                .width(32.0)
                .height(32.0)
                .corner_radius(4.0)
                .background(Color::transparent())
                .margin(Thickness::new(0.0, 4.0, 4.0, 4.0))
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(2)
                .on_pointer_released(move |_| {
                    let _ = edit_cancel_sender.send(ComposerMessage::CancelEdit);
                })
                .content(
                    FontIcon::new()
                        .glyph("\u{E711}")
                        .font_size(12.0)
                        .foreground(secondary_text(scheme))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                );

            Border::new()
                .background(quote_background_color(scheme))
                .corner_radius(8.0)
                .margin(Thickness::new(0.0, 0.0, 0.0, 4.0))
                .grid_row(0)
                .grid_column(2)
                .grid_column_span(2)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .content(
                    Grid::new()
                        .columns([GridLength::Pixel(4.0), GridLength::STAR, GridLength::Auto])
                        .children((bar, text_col, close_btn)),
                )
                .into()
        });

        let mut composer_children: Vec<KeyedView> = Vec::with_capacity(5);
        if let Some(banner) = edit_banner {
            composer_children.push(KeyedView::new("composer-edit", banner));
        } else if let Some(banner) = reply_banner {
            composer_children.push(KeyedView::new("composer-reply", banner));
        }
        composer_children.push(KeyedView::new("composer-emoji", emoji_btn));
        composer_children.push(KeyedView::new("composer-attach", attach_btn));
        composer_children.push(KeyedView::new("composer-input", message_input));
        composer_children.push(KeyedView::new("composer-trailing", trailing_btn));

        Border::new()
            .background(chat_list_background(scheme))
            .border_brush(layer_fill(scheme))
            .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
            .corner_radius(CornerRadius::new(0.0, 0.0, 7.0, 0.0))
            .min_height(49.0)
            .padding(Thickness::new(8.0, 4.0, 8.0, 5.0))
            .grid_row(2)
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Auto])
                    .columns([
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::STAR,
                        GridLength::Auto,
                    ])
                    .keyed_children(composer_children),
            )
            .into()
    }
}

pub fn chat_detail(
    selected_chat_name: Option<&str>,
    selected_chat_avatar: Option<&str>,
    messages: &Arc<[Arc<MessageItem>]>,
    messages_open_generation: u64,
    messages_loading: bool,
    has_older: bool,
    jump_request: Option<&(u64, String)>,
    typing: &[TypingParticipant],
    on_load_older: &Callback<String>,
    on_jump_to_message: &Callback<(String, String)>,
    on_download_media: &Callback<String>,
    on_open_media: &Callback<String>,
    on_send_text: &Callback<(String, String, Option<QuotedMessage>)>,
    on_edit_message: &Callback<(String, String, String)>,
    reply_to: Option<&QuotedMessage>,
    editing: Option<&EditingMessage>,
    composer_focus_gen: u64,
    typed_char_event: Option<(u64, char)>,
    composer_focused: &Arc<AtomicBool>,
    on_type_to_focus: &Callback<char>,
    on_reply: &Callback<QuotedMessage>,
    on_cancel_reply: &Callback<()>,
    on_start_edit: &Callback<EditingMessage>,
    on_cancel_edit: &Callback<()>,
    chat_jid: &str,
    contact_saved: bool,
    admins_only: bool,
    active_audio: Option<&AudioControl>,
    audio_callbacks: &AudioCallbacks,
    selection: &MessageSelection,
    scheme: ColorScheme,
) -> View {
    if let Some(name) = selected_chat_name {
        let fallback = crate::components::assets::default_avatar_uri();
        let pic_uri = selected_chat_avatar.as_deref().unwrap_or(fallback);
        let title_text = contact_display_title(chat_jid, name, contact_saved);
        let header_title: View = if let Some(status) = typing_preview_text(chat_jid, typing) {
            StackPanel::new()
                .spacing(1.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    TextBlock::new()
                        .text(&title_text)
                        .font_size(16.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(ThemeBrush::PrimaryText)
                        .text_wrapping(TextWrapping::NoWrap)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .max_lines(1),
                    TextBlock::new()
                        .text(&status)
                        .font_size(12.0)
                        .foreground(typing_status_color(scheme))
                        .text_wrapping(TextWrapping::NoWrap)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .max_lines(1),
                ))
                .into()
        } else {
            TextBlock::new()
                .text(&title_text)
                .font_size(16.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .foreground(ThemeBrush::PrimaryText)
                .vertical_alignment(VerticalAlignment::Center)
                .into()
        };

        let header = Border::new()
            .height(63.0)
            .background(chat_header_background(scheme))
            .border_brush(layer_fill(scheme))
            .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
            .padding(Thickness::new(16.0, 0.0, 16.0, 0.0))
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .grid_row(0)
            .content(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(12.0)
                    .children((
                        Border::new()
                            .vertical_alignment(VerticalAlignment::Center)
                            .content(avatar_placeholder(&pic_uri, 41.0, 20.5, scheme)),
                        header_title,
                    )),
            );

        let header: View = if selection.active {
            selection_actions_bar(selection, scheme)
        } else {
            header.into()
        };

        let messages_list = View::component::<MessageList>(MessageListProps {
            chat_jid: chat_jid.to_string(),
            messages: Arc::clone(messages),
            open_generation: messages_open_generation,
            is_loading: messages_loading,
            has_older,
            jump_request: jump_request.cloned(),
            typing: typing.to_vec(),
            can_reply: !admins_only,
            on_load_older: on_load_older.clone(),
            on_jump_to_message: on_jump_to_message.clone(),
            on_download_media: on_download_media.clone(),
            on_open_media: on_open_media.clone(),
            on_reply: on_reply.clone(),
            on_edit: on_start_edit.clone(),
            active_audio: active_audio.cloned(),
            audio_callbacks: audio_callbacks.clone(),
            selection: selection.clone(),
            scheme,
        });

        let input_bar: View = if admins_only {
            Border::new()
                .background(chat_list_background(scheme))
                .border_brush(layer_fill(scheme))
                .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
                .min_height(50.0)
                .padding(Thickness::new(16.0, 8.0, 16.0, 8.0))
                .content(
                    TextBlock::new()
                        .text("Only admins can send messages")
                        .font_size(13.0)
                        .foreground(secondary_text(scheme))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center)
                        .text_wrapping(TextWrapping::Wrap),
                )
                .into()
        } else {
            View::component::<MessageComposer>(MessageComposerProps {
                chat_jid: chat_jid.to_string(),
                reply_to: reply_to.cloned(),
                editing: editing.cloned(),
                composer_focus_gen,
                typed_char_event,
                focused_flag: Arc::clone(composer_focused),
                on_send_text: on_send_text.clone(),
                on_edit_message: on_edit_message.clone(),
                on_cancel_reply: on_cancel_reply.clone(),
                on_cancel_edit: on_cancel_edit.clone(),
                scheme,
            })
        };
        let input_bar = Border::new().grid_row(2).content(input_bar);
        let input_bar: View = if selection.active {
            input_bar
                .height(0.0)
                .opacity(0.0)
                .is_hit_test_visible(false)
                .into()
        } else {
            input_bar.into()
        };

        let pane_focused = Arc::clone(composer_focused);
        let type_to_focus = on_type_to_focus.clone();
        let selection_active = selection.active;
        let wallpaper = View::component::<crate::screens::wallpaper::ChatWallpaper>(
            crate::screens::wallpaper::ChatWallpaperProps { scheme },
        );
        let pane_grid = Grid::new()
            .rows([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .background(chat_canvas_background(scheme))
            .children((header, wallpaper, messages_list, input_bar));
        Border::new()
            .grid_column(2)
            .vertical_alignment(VerticalAlignment::Stretch)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .on_character_received(RoutedCallback::new(move |info: CharacterEventInfo| {
                if admins_only || selection_active || pane_focused.load(Ordering::Acquire) {
                    return false;
                }
                if let Some(ch) = printable_type_to_focus_char(info.character) {
                    type_to_focus.call(ch);
                    true
                } else {
                    false
                }
            }))
            .content(pane_grid)
            .into()
    } else {
        Border::new()
            .background(chat_canvas_background(scheme))
            .grid_column(2)
            .vertical_alignment(VerticalAlignment::Stretch)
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_follow_history_edits_and_duplicate_timestamps() {
        let day = 86_400_000;
        let mut dates = MessageDates::default();
        for timestamps in [
            vec![day, day],
            vec![0, day, day],
            vec![0, day, day, day * 2],
            vec![0, day * 2, day, day * 2],
            vec![day, day * 2],
            vec![],
        ] {
            dates.sync(timestamps.iter().copied());
            let expected: Vec<_> = timestamps.into_iter().map(|ts| (ts, message_date(ts))).collect();
            assert_eq!(dates.entries, expected);
        }
    }

    #[test]
    fn row_text_reuses_formatting_until_content_changes() {
        let mut msg = Arc::new(make_test_msg("123", "User", true));
        Arc::make_mut(&mut msg).text_content = Some("*hello*".into());
        let mut text = RowText::new(&msg);
        let segments = text.segments.as_ptr();
        Arc::make_mut(&mut msg).timestamp = 86_400_000;
        text.sync(&msg);
        assert_eq!(text.segments.as_ptr(), segments);
        assert_eq!(text.time, format_time(msg.timestamp));
        Arc::make_mut(&mut msg).text_content = Some("edited".into());
        text.sync(&msg);
        assert_eq!(text.segments, message_segments("edited"));
    }

    #[test]
    fn audio_polling_covers_startup_and_buffering_but_stops_on_pause() {
        assert!(audio_running(MediaPlaybackState::Opening));
        assert!(audio_running(MediaPlaybackState::Buffering));
        assert!(audio_running(MediaPlaybackState::Playing));
        assert!(!audio_running(MediaPlaybackState::Paused));
        assert!(!audio_running(MediaPlaybackState::None));
        assert_eq!(audio_seconds(TimeSpan { duration: 15_000_000 }), 1.5);
    }

    #[test]
    fn media_label_maps_all_media_kinds() {
        assert_eq!(media_label("image"), "🖼 Image");
        assert_eq!(media_label("audio"), "🎤 Voice message");
        assert_eq!(media_label("ptt"), "🎤 Voice message");
        assert_eq!(media_label("video"), "📹 Video");
        assert_eq!(media_label("document"), "📎 File");
        assert_eq!(media_label("sticker"), "🎭 Sticker");
        assert_eq!(media_label("location"), "📍 Location");
        assert_eq!(media_label("live_location"), "📍 Real time Location");
        assert_eq!(media_label("poll"), "📊 Poll");
        assert_eq!(media_label("unknown"), "📎 File");
    }

    #[test]
    fn sender_fallback_never_formats_lid_as_phone() {
        assert_eq!(sender_fallback("12345678901234@lid"), "Unknown contact");
        assert_eq!(
            sender_fallback("12345678901234@hosted.lid"),
            "Unknown contact"
        );
        let pn = sender_fallback("5511999887766@s.whatsapp.net");
        assert!(pn.starts_with("+55"));
    }

    fn make_test_msg(sender_jid: &str, sender_name: &str, sender_saved: bool) -> MessageItem {
        MessageItem {
            id: "m1".to_string(),
            is_from_me: false,
            is_delivered: false,
            is_read: false,
            is_played: false,
            sender_jid: sender_jid.to_string(),
            sender_avatar_uri: None,
            text_content: Some("hi".to_string()),
            timestamp: 1000,
            push_name: String::new(),
            media_type: "text".to_string(),
            sender_name: sender_name.to_string(),
            sender_saved,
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
    fn group_sender_header_formats_saved_unsaved_pn_and_lid() {
        let saved = make_test_msg("5511999887766@s.whatsapp.net", "Ana Silva", true);
        assert_eq!(
            group_sender_header_parts(&saved),
            ("Ana Silva".to_string(), None)
        );

        let unsaved_pn = make_test_msg("5511999887766@s.whatsapp.net", "Joao", false);
        let (primary, secondary) = group_sender_header_parts(&unsaved_pn);
        assert_eq!(primary, "~ Joao");
        assert!(secondary.as_deref().is_some_and(|s| s.starts_with("+55")));

        let unsaved_lid = make_test_msg("12345678901234@lid", "Maria", false);
        assert_eq!(
            group_sender_header_parts(&unsaved_lid),
            ("~ Maria".to_string(), None)
        );

        let unknown_lid = make_test_msg("12345678901234@lid", "", false);
        assert_eq!(
            group_sender_header_parts(&unknown_lid),
            ("Unknown contact".to_string(), None)
        );
    }

    #[test]
    fn inline_meta_only_matches_short_single_line_text() {
        assert!(is_inline_meta_candidate("Oi, tudo bem?", false, false, 1, 390.0));
        assert!(is_inline_meta_candidate("123456789012345678901234567890123456", false, false, 1, 390.0));
        assert!(!is_inline_meta_candidate("1234567890123456789012345678901234567", false, false, 1, 390.0));
        assert!(is_inline_meta_candidate("1234567890123456789012345678901", false, true, 1, 390.0));
        assert!(!is_inline_meta_candidate("12345678901234567890123456789012", false, true, 1, 390.0));
        assert!(!is_inline_meta_candidate("linha 1\nlinha 2", false, false, 1, 390.0));
        assert!(!is_inline_meta_candidate("oi", true, false, 1, 390.0));
        assert!(!is_inline_meta_candidate("veja https://example.com", false, false, 2, 390.0));
    }

    #[test]
    fn date_header_formats_today_yesterday_and_dates() {
        use chrono::TimeZone;
        let date_header_for_timestamp = |ts, today| message_date(ts).map(|date| date_header(date, today));
        let today = chrono::Local::now().date_naive();
        assert_eq!(date_header_for_timestamp(0, today), None);

        let today_noon = chrono::Local
            .from_local_datetime(&today.and_hms_opt(12, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            date_header_for_timestamp(today_noon, today),
            Some((today.format("%Y-%m-%d").to_string(), "Today".to_string()))
        );

        let yesterday = today.pred_opt().unwrap();
        let yesterday_noon = chrono::Local
            .from_local_datetime(&yesterday.and_hms_opt(12, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            date_header_for_timestamp(yesterday_noon, today),
            Some((
                yesterday.format("%Y-%m-%d").to_string(),
                "Yesterday".to_string()
            ))
        );

        let older = yesterday.pred_opt().unwrap();
        let older_noon = chrono::Local
            .from_local_datetime(&older.and_hms_opt(12, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            date_header_for_timestamp(older_noon, today),
            Some((
                older.format("%Y-%m-%d").to_string(),
                older.format("%d/%m/%Y").to_string()
            ))
        );
    }

    #[test]
    fn bubble_max_width_scales_with_viewport() {
        assert!((compute_bubble_max_width(0.0, false) - 520.0).abs() < 0.01);
        assert!((compute_bubble_max_width(400.0, false) - (352.0 * 0.72)).abs() < 0.01);
        assert!((compute_bubble_max_width(700.0, false) - (652.0 * 0.72)).abs() < 0.01);
        assert!((compute_bubble_max_width(1000.0, false) - (952.0 * 0.72)).abs() < 0.01);
        assert!((compute_bubble_max_width(1600.0, false) - 760.0).abs() < 0.01);
        let dm = compute_bubble_max_width(700.0, false);
        let group_in = compute_bubble_max_width(700.0, true);
        assert!(group_in < dm);
        assert!((group_in - (612.0 * 0.72)).abs() < 0.01);
    }

    #[test]
    fn typing_dots_geometry_and_stagger_are_evenly_spaced() {
        assert!((typing_dot_offset_x(0) - 0.0).abs() < 0.01);
        assert!((typing_dot_offset_x(1) - 8.5).abs() < 0.01);
        assert!((typing_dot_offset_x(2) - 17.0).abs() < 0.01);
        assert_eq!(typing_dot_delay_ms(0), 0);
        assert_eq!(typing_dot_delay_ms(1), TYPING_STAGGER_MS);
        assert_eq!(typing_dot_delay_ms(2), TYPING_STAGGER_MS * 2);
    }

    #[test]
    fn quote_preview_preserves_line_breaks() {
        let quoted = QuotedMessage {
            message_id: "q-multiline".to_string(),
            sender_jid: "5591999999999@s.whatsapp.net".to_string(),
            sender_name: "Fernanda".to_string(),
            sender_saved: false,
            is_from_me: false,
            text_content: Some("\n  1.10 x 0.80\r\nFaço   35.00 cada ok\n\n".to_string()),
            media_type: "text".to_string(),
            thumb_uri: None,
        };
        assert_eq!(quote_preview_text(&quoted), "1.10 x 0.80\nFaço 35.00 cada ok");
    }

    #[test]
    fn quote_sender_and_preview_never_leak_lid() {
        let self_quote = QuotedMessage {
            message_id: "q1".to_string(),
            sender_jid: "me".to_string(),
            sender_name: String::new(),
            sender_saved: false,
            is_from_me: true,
            text_content: Some("line1\n  line2\tline3".to_string()),
            media_type: "text".to_string(),
            thumb_uri: None,
        };
        assert_eq!(quote_sender_label(&self_quote).as_deref(), Some("You"));
        assert_eq!(quote_preview_text(&self_quote), "line1\nline2 line3");

        let unsaved = QuotedMessage {
            message_id: "q2".to_string(),
            sender_jid: "12345678901234@lid".to_string(),
            sender_name: "Carlos".to_string(),
            sender_saved: false,
            is_from_me: false,
            text_content: Some("caption text".to_string()),
            media_type: "image".to_string(),
            thumb_uri: None,
        };
        assert_eq!(quote_sender_label(&unsaved).as_deref(), Some("~ Carlos"));
        assert_eq!(quote_preview_text(&unsaved), "🖼 Image caption text");

        let bare_lid = QuotedMessage {
            message_id: "q3".to_string(),
            sender_jid: "12345678901234@lid".to_string(),
            sender_name: String::new(),
            sender_saved: false,
            is_from_me: false,
            text_content: None,
            media_type: "audio".to_string(),
            thumb_uri: None,
        };
        assert_eq!(quote_sender_label(&bare_lid), None);
        assert_eq!(quote_preview_text(&bare_lid), "🎤 Voice message");

        let pn_fallback = QuotedMessage {
            message_id: "q4".to_string(),
            sender_jid: "5511999887766@s.whatsapp.net".to_string(),
            sender_name: String::new(),
            sender_saved: false,
            is_from_me: false,
            text_content: None,
            media_type: "text".to_string(),
            thumb_uri: None,
        };
        assert!(quote_sender_label(&pn_fallback).as_deref().is_some_and(|s| s.starts_with("+55")));
        assert_eq!(quote_preview_text(&pn_fallback), "Message");
    }

    #[test]
    fn estimate_message_scroll_offset_targets_top_middle_and_bottom() {
        let msgs: Vec<MessageItem> = (0..10)
            .map(|i| {
                let mut m = make_test_msg("551100000001@s.whatsapp.net", "Ana", true);
                m.id = format!("m_{i}");
                m.timestamp = 1_700_000_000_000 + i * 60_000;
                m
            })
            .collect();

        let top = estimate_message_scroll_offset(&msgs, "m_0", false, false, 800.0, 1000.0, 400.0).unwrap();
        let mid = estimate_message_scroll_offset(&msgs, "m_5", false, false, 800.0, 1000.0, 400.0).unwrap();
        let end = estimate_message_scroll_offset(&msgs, "m_9", false, false, 800.0, 1000.0, 400.0).unwrap();
        assert!(top < mid);
        assert!(mid <= end);
        assert!(end <= 600.0);
        assert_eq!(estimate_message_scroll_offset(&msgs, "missing", false, false, 800.0, 1000.0, 400.0), None);
    }

    #[test]
    fn estimate_message_scroll_offset_accounts_for_media_height() {
        let mut msgs: Vec<MessageItem> = (0..5)
            .map(|i| {
                let mut m = make_test_msg("551100000001@s.whatsapp.net", "Ana", true);
                m.id = format!("t_{i}");
                m.text_content = Some("hi".to_string());
                m.timestamp = 1_700_000_000_000 + i * 60_000;
                m
            })
            .collect();
        let mut photo = make_test_msg("551100000001@s.whatsapp.net", "Ana", true);
        photo.id = "img_0".to_string();
        photo.media_type = "image".to_string();
        photo.text_content = None;
        photo.timestamp = 1_700_000_000_000;
        photo.media = Some(MediaAttachment {
            is_video: false,
            is_audio: false,
            is_ptt: false,
            uri: Some("file:///img.jpg".to_string()),
            preview_uri: None,
            thumb_uri: None,
            width: Some(800),
            height: Some(800),
            duration_secs: None,
            file_length: None,
            waveform: None,
            is_view_once: false,
            is_gif: false,
            is_hd: false,
            downloading: false,
        });
        msgs.insert(0, photo);

        let after_photo =
            estimate_message_scroll_offset(&msgs, "t_0", false, false, 800.0, 1000.0, 200.0).unwrap();
        assert!(after_photo > 350.0);
    }

    #[test]
    fn estimate_message_scroll_offset_centers_near_bottom_without_overshooting() {
        let msgs: Vec<MessageItem> = (0..40)
            .map(|i| {
                let mut m = make_test_msg("551100000001@s.whatsapp.net", "Ana", true);
                m.id = format!("m_{i}");
                m.text_content = Some("hi".to_string());
                m.timestamp = 1_700_000_000_000 + i * 60_000;
                m
            })
            .collect();

        let extent_height = 6000.0;
        let viewport_height = 800.0;
        let near_bottom = estimate_message_scroll_offset(
            &msgs, "m_30", false, false, 800.0, extent_height, viewport_height,
        )
        .unwrap();
        let proportional_only = (30.5 / 40.0) * extent_height - viewport_height * 0.5;
        let approx_dist_from_bottom = 20.0 + 9.5 * 39.5;
        let expected_centered = extent_height - approx_dist_from_bottom - viewport_height * 0.5;
        assert!(
            (near_bottom - expected_centered).abs() < (proportional_only - expected_centered).abs(),
            "near_bottom={near_bottom} expected={expected_centered} proportional={proportional_only}"
        );
        assert!(near_bottom > proportional_only);
    }

    #[test]
    fn estimate_message_scroll_offset_avoids_double_counting_inflated_extent() {
        let msgs: Vec<MessageItem> = (0..48)
            .map(|i| {
                let mut m = make_test_msg("551100000001@s.whatsapp.net", "Ana", false);
                m.id = format!("m_{i}");
                m.timestamp = 1_700_000_000_000 + i * 60_000;
                if i < 6 {
                    m.media_type = "image".to_string();
                    m.text_content = None;
                    m.media = Some(MediaAttachment {
                        is_video: false,
                        is_audio: false,
                        is_ptt: false,
                        uri: Some("file:///img.jpg".to_string()),
                        preview_uri: None,
                        thumb_uri: None,
                        width: Some(800),
                        height: Some(800),
                        duration_secs: None,
                        file_length: None,
                        waveform: None,
                        is_view_once: false,
                        is_gif: false,
                        is_hd: false,
                        downloading: false,
                    });
                } else {
                    m.text_content = Some("hi".to_string());
                }
                m
            })
            .collect();

        let offset = estimate_message_scroll_offset(
            &msgs, "m_6", true, true, 1330.0, 14236.0, 870.0,
        )
        .unwrap();
        assert!(offset > 800.0 && offset < 2200.0, "offset={offset}");
    }

    #[test]
    fn waveform_changes_only_at_bar_midpoints() {
        assert_eq!(active_bars(-0.1, 28), 0);
        assert_eq!(active_bars(0.49 / 28.0, 28), 0);
        assert_eq!(active_bars(0.5 / 28.0, 28), 1);
        assert_eq!(active_bars(0.5, 28), 14);
        assert_eq!(active_bars(1.1, 28), 28);
    }

    #[test]
    fn resample_waveform_and_playback_rate_format_cleanly() {
        let sampled = resample_waveform(Some(&[0, 50, 100, 25]), AUDIO_WAVE_BARS);
        assert_eq!(sampled.len(), AUDIO_WAVE_BARS);
        assert!(sampled.iter().all(|&v| (0.15..=1.0).contains(&v)));
        assert!((sampled[AUDIO_WAVE_BARS / 2] - 1.0).abs() < 1e-6);

        let fallback = resample_waveform(None, AUDIO_WAVE_BARS);
        assert_eq!(fallback.len(), AUDIO_WAVE_BARS);
        assert!(fallback.iter().all(|&v| v > 0.0 && v <= 1.0));

        assert_eq!(format_playback_rate(1.0), "1x");
        assert_eq!(format_playback_rate(1.5), "1.5x");
        assert_eq!(format_playback_rate(2.0), "2x");
        assert_eq!(next_playback_rate(1.0), 1.5);
        assert_eq!(next_playback_rate(1.5), 2.0);
        assert_eq!(next_playback_rate(2.0), 1.0);
    }

    #[test]
    fn should_auto_load_older_only_when_scrolled_near_top_and_idle() {
        let scrollable_top = ScrollViewMetrics {
            vertical_offset: 120.0,
            extent_height: 2000.0,
            viewport_height: 600.0,
            ..ScrollViewMetrics::default()
        };
        assert!(should_auto_load_older(
            true,
            false,
            false,
            false,
            false,
            scrollable_top
        ));
        assert!(!should_auto_load_older(
            false,
            false,
            false,
            false,
            false,
            scrollable_top
        ));
        assert!(!should_auto_load_older(
            true,
            true,
            false,
            false,
            false,
            scrollable_top
        ));
        assert!(!should_auto_load_older(
            true,
            false,
            true,
            false,
            false,
            scrollable_top
        ));
        assert!(!should_auto_load_older(
            true,
            false,
            false,
            true,
            false,
            scrollable_top
        ));
        assert!(!should_auto_load_older(
            true,
            false,
            false,
            false,
            true,
            scrollable_top
        ));

        let mid_scroll = ScrollViewMetrics {
            vertical_offset: 600.0,
            ..scrollable_top
        };
        assert!(!should_auto_load_older(
            true, false, false, false, false, mid_scroll
        ));

        let short_list = ScrollViewMetrics {
            vertical_offset: 0.0,
            extent_height: 500.0,
            viewport_height: 600.0,
            ..ScrollViewMetrics::default()
        };
        assert!(!should_auto_load_older(
            true, false, false, false, false, short_list
        ));
    }

    #[test]
    fn should_notify_scroll_view_ignores_normal_mid_scroll_and_wakes_when_needed() {
        let mut gate = ScrollGate {
            metrics: ScrollViewMetrics::default(),
            last_reported_viewport_width: 800.0,
            pending_open: false,
            pending_prepend: false,
            pending_jump: false,
            has_older: true,
            loading_older: false,
        };
        let mid = ScrollViewMetrics {
            vertical_offset: 600.0,
            extent_height: 2000.0,
            viewport_height: 600.0,
            viewport_width: 802.0,
            ..ScrollViewMetrics::default()
        };
        assert!(!should_notify_scroll_view(&mut gate, mid));

        let near_top = ScrollViewMetrics {
            vertical_offset: 100.0,
            ..mid
        };
        assert!(should_notify_scroll_view(&mut gate, near_top));

        let resized = ScrollViewMetrics {
            viewport_width: 820.0,
            ..mid
        };
        assert!(should_notify_scroll_view(&mut gate, resized));
        assert!(!should_notify_scroll_view(&mut gate, resized));

        gate.pending_open = true;
        assert!(should_notify_scroll_view(&mut gate, mid));
    }

    #[test]
    fn quoted_from_message_captures_metadata_and_media_thumbnail() {
        let mut msg = make_test_msg("5511999887766@s.whatsapp.net", "Ana", true);
        msg.media_type = "image".to_string();
        msg.text_content = Some("foto".to_string());
        msg.media = Some(MediaAttachment {
            is_video: false,
            is_audio: false,
            is_ptt: false,
            uri: Some("file:///img.jpg".to_string()),
            preview_uri: None,
            thumb_uri: Some("file:///thumb.jpg".to_string()),
            width: Some(100),
            height: Some(100),
            duration_secs: None,
            file_length: None,
            is_gif: false,
            is_hd: false,
            is_view_once: false,
            downloading: false,
            waveform: None,
        });

        let quoted = quoted_from_message(&msg);
        assert_eq!(quoted.message_id, "m1");
        assert_eq!(quoted.sender_jid, "5511999887766@s.whatsapp.net");
        assert_eq!(quoted.sender_name, "Ana");
        assert!(quoted.sender_saved);
        assert!(!quoted.is_from_me);
        assert_eq!(quoted.text_content.as_deref(), Some("foto"));
        assert_eq!(quoted.thumb_uri.as_deref(), Some("file:///thumb.jpg"));

        msg.is_from_me = true;
        msg.media.as_mut().unwrap().is_view_once = true;
        let self_quoted = quoted_from_message(&msg);
        assert_eq!(self_quoted.sender_jid, "me");
        assert_eq!(self_quoted.thumb_uri, None);
    }

    #[test]
    fn is_primary_press_only_matches_left_mouse_button() {
        let mut info = PointerEventInfo::default();
        assert!(!is_primary_press(&info));

        info.is_left_button_pressed = true;
        assert!(is_primary_press(&info));

        info.is_right_button_pressed = true;
        assert!(!is_primary_press(&info));

        info.is_right_button_pressed = false;
        info.is_middle_button_pressed = true;
        assert!(!is_primary_press(&info));

        info.is_left_button_pressed = false;
        info.is_middle_button_pressed = false;
        info.is_right_button_pressed = true;
        assert!(!is_primary_press(&info));
    }

    #[test]
    fn printable_type_to_focus_char_filters_control_and_surrogate_code_units() {
        assert_eq!(printable_type_to_focus_char(b'a' as u16), Some('a'));
        assert_eq!(printable_type_to_focus_char(0x00E7), Some('ç'));
        assert_eq!(printable_type_to_focus_char(b' ' as u16), Some(' '));
        assert_eq!(printable_type_to_focus_char(0x0D), None);
        assert_eq!(printable_type_to_focus_char(0x1B), None);
        assert_eq!(printable_type_to_focus_char(0x08), None);
        assert_eq!(printable_type_to_focus_char(0x03), None);
        assert_eq!(printable_type_to_focus_char(0xD800), None);
    }

    #[test]
    fn rich_text_inlines_flow_bold_plain_links_and_preserve_newlines() {
        let segments = message_segments(
            "📣 *Fora Trump de Cuba e da América Latina!* Nós do MSI...\n\nVeja https://example.com e http://prosa.test/ok",
        );
        let inlines = rich_text_inlines(&segments);
        assert_eq!(
            inlines,
            vec![
                RichTextInline::Run(RichTextRun {
                    text: "📣 ".to_string(),
                    is_bold: false,
                    is_italic: false,
                }),
                RichTextInline::Run(RichTextRun {
                    text: "Fora Trump de Cuba e da América Latina!".to_string(),
                    is_bold: true,
                    is_italic: false,
                }),
                RichTextInline::Run(RichTextRun {
                    text: " Nós do MSI...".to_string(),
                    is_bold: false,
                    is_italic: false,
                }),
                RichTextInline::LineBreak,
                RichTextInline::LineBreak,
                RichTextInline::Run(RichTextRun {
                    text: "Veja ".to_string(),
                    is_bold: false,
                    is_italic: false,
                }),
                RichTextInline::Hyperlink(RichTextHyperlink {
                    text: "https://example.com".to_string(),
                    uri: "https://example.com".to_string(),
                }),
                RichTextInline::Run(RichTextRun {
                    text: " e ".to_string(),
                    is_bold: false,
                    is_italic: false,
                }),
                RichTextInline::Hyperlink(RichTextHyperlink {
                    text: "http://prosa.test/ok".to_string(),
                    uri: "http://prosa.test/ok".to_string(),
                }),
            ]
        );
    }

    #[test]
    fn rich_text_inlines_preserve_bold_across_crlf_and_fallback_invalid_links() {
        let segments = message_segments("*linha 1\r\nlinha 2* https://");
        let inlines = rich_text_inlines(&segments);
        assert_eq!(
            inlines,
            vec![
                RichTextInline::Run(RichTextRun {
                    text: "linha 1".to_string(),
                    is_bold: true,
                    is_italic: false,
                }),
                RichTextInline::LineBreak,
                RichTextInline::Run(RichTextRun {
                    text: "linha 2".to_string(),
                    is_bold: true,
                    is_italic: false,
                }),
                RichTextInline::Run(RichTextRun {
                    text: " ".to_string(),
                    is_bold: false,
                    is_italic: false,
                }),
                RichTextInline::Run(RichTextRun {
                    text: "https://".to_string(),
                    is_bold: false,
                    is_italic: false,
                }),
            ]
        );
    }
}
