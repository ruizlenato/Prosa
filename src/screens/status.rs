use std::f64::consts::TAU;
use std::fmt::Write;
use std::sync::Arc;

use windows_reactor::*;

use crate::components::assets::default_avatar_uri;
use crate::protocol::models::StatusGroup;
use crate::screens::chat_row::avatar_placeholder;
use crate::screens::{
    chat_canvas_background, chat_list_background, contact_display_title, secondary_text, subtle_fill,
};

const DEFAULT_STATUS_BG: u32 = 0xFF1B_8755;
const RING_OUTER_SIZE: f64 = 48.0;
const RING_RADIUS: f64 = RING_OUTER_SIZE / 2.0 - 1.5;
const RING_STROKE_DIP: f64 = 2.5;
pub(crate) const STATUS_ICON_PATH: &str = "F0 M2.05,2.65 A8,8 0 0 1 13.95,2.65 L12.98,3.52 A6.7,6.7 0 0 0 3.02,3.52 Z M15.61,5.53 A8,8 0 0 1 9.66,15.82 L9.39,14.55 A6.7,6.7 0 0 0 14.37,5.93 Z M6.34,15.82 A8,8 0 0 1 0.39,5.53 L1.63,5.93 A6.7,6.7 0 0 0 6.61,14.55 Z M8,3.4 A4.6,4.6 0 1 1 7.99,3.4 Z M8,4.7 A3.3,3.3 0 1 1 7.99,4.7 Z";

pub(crate) fn status_bg_color(bg_argb: Option<u32>) -> Color {
    let raw = bg_argb.filter(|&v| v != 0).unwrap_or(DEFAULT_STATUS_BG);
    let a = ((raw >> 24) & 0xFF) as u8;
    let r = ((raw >> 16) & 0xFF) as u8;
    let g = ((raw >> 8) & 0xFF) as u8;
    let b = (raw & 0xFF) as u8;
    let alpha = if a == 0 { 0xFF } else { a };
    Color::argb(alpha, r, g, b)
}

pub(crate) fn format_status_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let Some(dt) = chrono::DateTime::from_timestamp_millis(ts_ms) else {
        return String::new();
    };
    let local = dt.with_timezone(&chrono::Local);
    let now = chrono::Local::now();
    let elapsed_secs = now.signed_duration_since(local).num_seconds();
    if elapsed_secs < 60 {
        "Just now".to_string()
    } else if elapsed_secs < 3600 {
        format!("{}m ago", elapsed_secs / 60)
    } else if local.date_naive() == now.date_naive() {
        format!("Today, {}", local.format("%H:%M"))
    } else {
        format!("Yesterday, {}", local.format("%H:%M"))
    }
}

pub(crate) fn status_group_title(group: &StatusGroup) -> String {
    if group.is_from_me {
        return "My status".to_string();
    }
    let title = contact_display_title(&group.sender_jid, &group.display_name, group.contact_saved);
    if title.is_empty() {
        "Unknown contact".to_string()
    } else {
        title
    }
}

pub(crate) fn status_avatar_uri<'a>(
    group: &'a StatusGroup,
    profile_picture_url: Option<&'a str>,
) -> &'a str {
    if group.is_from_me {
        profile_picture_url
            .or(group.avatar_uri.as_deref())
            .unwrap_or(default_avatar_uri())
    } else {
        group
            .avatar_uri
            .as_deref()
            .unwrap_or(default_avatar_uri())
    }
}

fn ring_color(seen: bool, scheme: ColorScheme) -> Color {
    match (seen, scheme) {
        (false, _) => Color::rgb(0x25, 0xD3, 0x66),
        (true, ColorScheme::Light) => Color::argb(0x45, 0, 0, 0),
        (true, ColorScheme::Dark) => Color::argb(0x55, 255, 255, 255),
    }
}

fn ring_point(angle: f64) -> (f64, f64) {
    let center = RING_OUTER_SIZE / 2.0;
    let (sin, cos) = angle.sin_cos();
    (center + RING_RADIUS * sin, center - RING_RADIUS * cos)
}

fn ring_angles(index: usize, count: usize) -> (f64, f64) {
    let sweep = TAU / count as f64;
    let half_gap = (sweep * 0.3).min(10.0_f64.to_radians()) / 2.0;
    let start = index as f64 * sweep;
    (start + half_gap, start + sweep - half_gap)
}

fn ring_paths(seen: &[bool], scheme: ColorScheme) -> String {
    let mut paths = String::new();
    for (index, &viewed) in seen.iter().enumerate() {
        let (start, end) = ring_angles(index, seen.len());
        let (x1, y1) = ring_point(start);
        let (x2, y2) = ring_point(end);
        let Color { a, r, g, b } = ring_color(viewed, scheme);
        let opacity = f64::from(a) / 255.0;
        write!(
            paths,
            r##"<path d="M{x1:.4} {y1:.4} A{RING_RADIUS} {RING_RADIUS} 0 0 1 {x2:.4} {y2:.4}"
                fill="none" stroke="#{r:02X}{g:02X}{b:02X}" stroke-opacity="{opacity:.6}"
                stroke-width="{RING_STROKE_DIP}" stroke-linecap="round"/>"##
        )
        .unwrap();
    }
    paths
}

fn status_svg(view_box: f64, paths: &str) -> Image {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{RING_OUTER_SIZE}"
            height="{RING_OUTER_SIZE}" viewBox="0 0 {view_box} {view_box}">{paths}</svg>"#
    );
    Image::new()
        .source_svg(EncodedImage::new(svg.into_bytes()))
        .width(RING_OUTER_SIZE)
        .height(RING_OUTER_SIZE)
        .stretch(Stretch::Uniform)
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
}

fn status_ring(seen: &[bool], scheme: ColorScheme) -> Option<View> {
    match seen {
        [] => None,
        [viewed] => {
            let diameter = 2.0 * RING_RADIUS + RING_STROKE_DIP;
            Some(
                Ellipse::new()
                    .width(diameter)
                    .height(diameter)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center)
                    .stroke(ring_color(*viewed, scheme))
                    .stroke_thickness(RING_STROKE_DIP)
                    .into(),
            )
        }
        _ => Some(status_svg(RING_OUTER_SIZE, &ring_paths(seen, scheme)).into()),
    }
}

fn status_ring_avatar(avatar_uri: &str, size: f64, seen: &[bool], scheme: ColorScheme) -> View {
    let radius = size / 2.0;
    let avatar = Border::new()
        .grid_row(0)
        .grid_column(0)
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .content(avatar_placeholder(avatar_uri, size, radius, scheme));
    let mut children: Vec<KeyedView> = Vec::with_capacity(2);
    if let Some(ring) = status_ring(seen, scheme) {
        children.push(KeyedView::new("ring", ring));
    }
    children.push(KeyedView::new("avatar", avatar));
    Grid::new()
        .width(RING_OUTER_SIZE)
        .height(RING_OUTER_SIZE)
        .rows([GridLength::STAR])
        .columns([GridLength::STAR])
        .keyed_children(children)
        .into()
}

#[derive(Clone)]
struct StatusRowProps {
    title: String,
    subtitle: String,
    avatar_uri: String,
    seen: Vec<bool>,
    is_selected: bool,
    scheme: ColorScheme,
    on_click: Callback<()>,
}

impl PartialEq for StatusRowProps {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && self.subtitle == other.subtitle
            && self.avatar_uri == other.avatar_uri
            && self.seen == other.seen
            && self.is_selected == other.is_selected
            && self.scheme == other.scheme
    }
}

struct StatusRow;

impl Component for StatusRow {
    type Input = StatusRowProps;
    type Message = ();

    fn create(_input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        Self
    }

    fn update(&mut self, _message: Self::Message, _context: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        status_row_view(
            &input.title,
            &input.subtitle,
            &input.avatar_uri,
            &input.seen,
            input.is_selected,
            input.scheme,
            input.on_click.clone(),
        )
    }
}

fn status_row_view(
    title: &str,
    subtitle: &str,
    avatar_uri: &str,
    seen: &[bool],
    selected: bool,
    scheme: ColorScheme,
    on_click: Callback<()>,
) -> View {
    let bg = if selected {
        subtle_fill(scheme)
    } else {
        Color::transparent()
    };
    let avatar = Border::new()
        .grid_column(0)
        .grid_row(0)
        .vertical_alignment(VerticalAlignment::Center)
        .content(status_ring_avatar(avatar_uri, 40.0, seen, scheme));
    let text = StackPanel::new()
        .grid_column(1)
        .grid_row(0)
        .spacing(2.0)
        .margin(Thickness::new(12.0, 0.0, 0.0, 0.0))
        .vertical_alignment(VerticalAlignment::Center)
        .children((
            TextBlock::new()
                .text(title)
                .font_size(14.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .foreground(ThemeBrush::PrimaryText)
                .text_trimming(TextTrimming::CharacterEllipsis)
                .max_lines(1),
            TextBlock::new()
                .text(subtitle)
                .font_size(12.0)
                .foreground(secondary_text(scheme))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .max_lines(1),
        ));
    Border::new()
        .background(bg)
        .corner_radius(6.0)
        .margin(Thickness::new(8.0, 2.0, 8.0, 2.0))
        .padding(Thickness::new(10.0, 8.0, 10.0, 8.0))
        .on_pointer_pressed(move |_| on_click.call(()))
        .content(
            Grid::new()
                .columns([GridLength::Auto, GridLength::STAR])
                .rows([GridLength::Auto])
                .children((avatar, text)),
        )
        .into()
}

fn status_row(
    key: String,
    title: String,
    subtitle: String,
    avatar_uri: &str,
    seen: Vec<bool>,
    is_selected: bool,
    scheme: ColorScheme,
    on_click: Callback<()>,
) -> DataItem {
    let cell = View::component::<StatusRow>(StatusRowProps {
        title,
        subtitle,
        avatar_uri: avatar_uri.to_string(),
        seen,
        is_selected,
        scheme,
        on_click,
    });
    DataItem::new(key, "").content(cell)
}

fn section_label(text: &str, scheme: ColorScheme) -> View {
    TextBlock::new()
        .text(text)
        .font_size(12.0)
        .font_weight(FontWeight::SEMI_BOLD)
        .foreground(secondary_text(scheme))
        .margin(Thickness::new(18.0, 14.0, 16.0, 4.0))
        .into()
}

pub fn status_list_panel(
    groups: &Arc<[StatusGroup]>,
    profile_picture_url: Option<&str>,
    scheme: ColorScheme,
    on_open_viewer: &Callback<(String, usize)>,
) -> View {
    let header = Grid::new()
        .grid_row(0)
        .grid_column(0)
        .height(48.0)
        .margin(Thickness::xy(16.0, 5.0))
        .children((TextBlock::new()
            .grid_row(0)
            .grid_column(0)
            .text("Status")
            .font_size(20.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(ThemeBrush::PrimaryText)
            .vertical_alignment(VerticalAlignment::Center),));

    let my_group = groups.iter().find(|g| g.is_from_me);
    let my_avatar = my_group
        .map(|g| status_avatar_uri(g, profile_picture_url))
        .unwrap_or_else(|| profile_picture_url.unwrap_or(default_avatar_uri()));
    let my_subtitle = match my_group {
        Some(g) if !g.items.is_empty() => {
            let count = g.items.len();
            let noun = if count == 1 { "update" } else { "updates" };
            let time = format_status_time(g.latest_timestamp);
            if time.is_empty() {
                format!("{count} {noun}")
            } else {
                format!("{count} {noun} \u{2022} {time}")
            }
        }
        _ => "No updates".to_string(),
    };
    let my_has_updates = my_group.is_some_and(|g| !g.items.is_empty());
    let my_seen: Vec<bool> = my_group
        .map(|g| vec![false; g.items.len()])
        .unwrap_or_default();
    let my_open = on_open_viewer.clone();
    let my_click = Callback::new(move |_| {
        if my_has_updates {
            my_open.call(("me".to_string(), 0));
        }
    });

    let mut items = vec![status_row(
        "me".to_string(),
        "My status".to_string(),
        my_subtitle,
        my_avatar,
        my_seen,
        false,
        scheme,
        my_click,
    )];

    let recent: Vec<&StatusGroup> = groups
        .iter()
        .filter(|g| !g.is_from_me && g.unviewed_count > 0)
        .collect();
    let viewed: Vec<&StatusGroup> = groups
        .iter()
        .filter(|g| !g.is_from_me && g.unviewed_count == 0)
        .collect();

    if !recent.is_empty() {
        items.push(
            DataItem::new("recent-header", "").content(section_label("Recent updates", scheme)),
        );
        for group in recent {
            let sender = group.sender_jid.clone();
            let open = on_open_viewer.clone();
            let first_unviewed = group
                .items
                .iter()
                .position(|item| !item.is_viewed)
                .unwrap_or(0);
            let click_sender = sender.clone();
            let click = Callback::new(move |_| {
                open.call((click_sender.clone(), first_unviewed));
            });
            let time = format_status_time(group.latest_timestamp);
            let count = group.items.len();
            let subtitle = if count > 1 {
                format!("{count} updates \u{2022} {time}")
            } else {
                time
            };
            let seen: Vec<bool> = group.items.iter().map(|item| item.is_viewed).collect();
            items.push(status_row(
                format!("r:{sender}"),
                status_group_title(group),
                subtitle,
                status_avatar_uri(group, profile_picture_url),
                seen,
                false,
                scheme,
                click,
            ));
        }
    }

    if !viewed.is_empty() {
        items.push(
            DataItem::new("viewed-header", "").content(section_label("Viewed updates", scheme)),
        );
        for group in viewed {
            let sender = group.sender_jid.clone();
            let open = on_open_viewer.clone();
            let click_sender = sender.clone();
            let click = Callback::new(move |_| {
                open.call((click_sender.clone(), 0));
            });
            let time = format_status_time(group.latest_timestamp);
            let count = group.items.len();
            let subtitle = if count > 1 {
                format!("{count} updates \u{2022} {time}")
            } else {
                time
            };
            let seen: Vec<bool> = group.items.iter().map(|item| item.is_viewed).collect();
            items.push(status_row(
                format!("v:{sender}"),
                status_group_title(group),
                subtitle,
                status_avatar_uri(group, profile_picture_url),
                seen,
                false,
                scheme,
                click,
            ));
        }
    }

    if groups.iter().all(|g| g.is_from_me) {
        items.push(
            DataItem::new("empty-list", "").content(
                TextBlock::new()
                    .text("No recent status updates from your contacts.")
                    .font_size(13.0)
                    .foreground(secondary_text(scheme))
                    .margin(Thickness::new(18.0, 20.0, 18.0, 0.0))
                    .text_wrapping(TextWrapping::Wrap),
            ),
        );
    }

    let list = ListView::new()
        .selection_mode(ListViewSelectionMode::None)
        .grid_row(1)
        .grid_column(0)
        .margin(Thickness::new(0.0, 4.0, 0.0, 16.0))
        .items(items);

    Border::new()
        .grid_column(0)
        .grid_row(0)
        .background(chat_list_background(scheme))
        .content(
            Grid::new()
                .rows([GridLength::Auto, GridLength::STAR])
                .columns([GridLength::STAR])
                .children((header, list)),
        )
        .into()
}

fn empty_detail(scheme: ColorScheme) -> View {
    let fill = match scheme {
        ColorScheme::Light => "#5E5E5E",
        ColorScheme::Dark => "#9E9E9E",
    };
    let path = STATUS_ICON_PATH.trim_start_matches("F0 ");
    let icon = status_svg(
        16.0,
        &format!(r#"<path d="{path}" fill="{fill}" fill-rule="evenodd"/>"#),
    );
    let center = StackPanel::new()
        .grid_row(0)
        .grid_column(0)
        .spacing(12.0)
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .children((
            icon,
            TextBlock::new()
                .text("Click on a contact to view their status updates")
                .font_size(14.0)
                .foreground(secondary_text(scheme))
                .text_wrapping(TextWrapping::Wrap)
                .horizontal_alignment(HorizontalAlignment::Center),
        ));

    let footer = StackPanel::new()
        .grid_row(1)
        .grid_column(0)
        .orientation(Orientation::Horizontal)
        .spacing(6.0)
        .horizontal_alignment(HorizontalAlignment::Center)
        .margin(Thickness::new(0.0, 0.0, 0.0, 20.0))
        .children((
            FontIcon::new()
                .glyph("\u{E72E}")
                .font_size(12.0)
                .foreground(secondary_text(scheme))
                .vertical_alignment(VerticalAlignment::Center),
            TextBlock::new()
                .text("Your status updates are end-to-end encrypted")
                .font_size(12.0)
                .foreground(secondary_text(scheme))
                .vertical_alignment(VerticalAlignment::Center),
        ));

    Border::new()
        .grid_column(2)
        .grid_row(0)
        .background(chat_canvas_background(scheme))
        .content(
            Grid::new()
                .rows([GridLength::STAR, GridLength::Auto])
                .columns([GridLength::STAR])
                .children((center, footer)),
        )
        .into()
}

pub fn status_detail_panel(scheme: ColorScheme) -> View {
    empty_detail(scheme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_status_has_no_ring_and_single_status_has_a_full_circle() {
        assert!(status_ring(&[], ColorScheme::Dark).is_none());
        let circle: View = Ellipse::new()
            .width(47.5)
            .height(47.5)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .stroke(Color::rgb(0x25, 0xD3, 0x66))
            .stroke_thickness(2.5)
            .into();
        assert_eq!(status_ring(&[false], ColorScheme::Light), Some(circle));
    }

    #[test]
    fn segments_run_clockwise_from_the_top_in_dips() {
        let points = [(24.0, 1.5), (46.5, 24.0), (24.0, 46.5), (1.5, 24.0)];
        for (index, (x, y)) in points.into_iter().enumerate() {
            let (px, py) = ring_point(index as f64 * TAU / 4.0);
            assert!((px - x).hypot(py - y) < 1e-9);
        }
    }

    #[test]
    fn gaps_are_centered_and_shrink_for_dense_rings() {
        for (count, gap_degrees) in [(2, 10.0_f64), (3, 10.0), (36, 3.0)] {
            let half_gap = gap_degrees.to_radians() / 2.0;
            for index in 0..count {
                let (start, end) = ring_angles(index, count);
                let sector = TAU / count as f64;
                assert!((start - index as f64 * sector - half_gap).abs() < 1e-9);
                assert!((end - (index + 1) as f64 * sector + half_gap).abs() < 1e-9);
                assert!(start < end && end - start < TAU / 2.0);
            }
        }
    }

    #[test]
    fn segment_colors_follow_seen_order_in_both_themes() {
        for (scheme, gray, alpha) in [
            (ColorScheme::Light, "#000000", 0x45),
            (ColorScheme::Dark, "#FFFFFF", 0x55),
        ] {
            assert_eq!(ring_color(true, scheme).a, alpha);
            let paths = ring_paths(&[false, true, true], scheme);
            let colors: Vec<_> = paths
                .split("stroke=\"")
                .skip(1)
                .map(|value| value.split_once('"').unwrap().0)
                .collect();
            assert_eq!(colors, ["#25D366", gray, gray]);
        }
    }
}
