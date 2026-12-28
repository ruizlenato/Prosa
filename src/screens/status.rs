use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use windows_reactor::*;

use crate::components::assets::default_avatar_uri;
use crate::protocol::media::format_file_uri;
use crate::protocol::models::StatusGroup;
use crate::screens::chat_row::avatar_placeholder;
use crate::screens::{
    chat_canvas_background, chat_list_background, contact_display_title, image, secondary_text,
    subtle_fill,
};

const DEFAULT_STATUS_BG: u32 = 0xFF1B_8755;
const RING_OUTER_SIZE: f64 = 48.0;
const RING_PIXEL_SCALE: u32 = 3;
const RING_STROKE_DIP: f64 = 2.5;
pub(crate) const STATUS_ICON_PATH: &str = "F0 M2.05,2.65 A8,8 0 0 1 13.95,2.65 L12.98,3.52 A6.7,6.7 0 0 0 3.02,3.52 Z M15.61,5.53 A8,8 0 0 1 9.66,15.82 L9.39,14.55 A6.7,6.7 0 0 0 14.37,5.93 Z M6.34,15.82 A8,8 0 0 1 0.39,5.53 L1.63,5.93 A6.7,6.7 0 0 0 6.61,14.55 Z M8,3.4 A4.6,4.6 0 1 1 7.99,3.4 Z M8,4.7 A3.3,3.3 0 1 1 7.99,4.7 Z";

static RING_URI_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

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

fn ring_cache_key(seen: &[bool], scheme: ColorScheme) -> String {
    let tag = match scheme {
        ColorScheme::Light => 'l',
        ColorScheme::Dark => 'd',
    };
    if seen.len() <= 32 {
        let bits: String = seen
            .iter()
            .map(|&v| if v { 'v' } else { 'u' })
            .collect();
        format!("{tag}_{bits}")
    } else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &v in seen {
            hash ^= u64::from(v);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("{tag}_{}_{hash:016x}", seen.len())
    }
}

fn render_ring_rgba(seen: &[bool], scheme: ColorScheme) -> Option<::image::RgbaImage> {
    let n = seen.len();
    if n == 0 {
        return None;
    }
    let px = (RING_OUTER_SIZE as u32) * RING_PIXEL_SCALE;
    let centre = px as f64 / 2.0;
    let radius = (RING_OUTER_SIZE / 2.0 - 1.5) * RING_PIXEL_SCALE as f64;
    let half_stroke = (RING_STROKE_DIP / 2.0) * RING_PIXEL_SCALE as f64;
    let sweep_rad = std::f64::consts::TAU / n as f64;
    let gap_rad = if n == 1 {
        0.0
    } else {
        (sweep_rad * 0.3).min(10.0_f64.to_radians())
    };
    let unviewed = (0x25u8, 0xD3u8, 0x66u8, 0xFFu8);
    let viewed = match scheme {
        ColorScheme::Light => (0x00u8, 0x00u8, 0x00u8, 0x45u8),
        ColorScheme::Dark => (0xFFu8, 0xFFu8, 0xFFu8, 0x55u8),
    };

    let mut img = ::image::RgbaImage::new(px, px);
    for y in 0..px {
        let dy = y as f64 + 0.5 - centre;
        for x in 0..px {
            let dx = x as f64 + 0.5 - centre;
            let r = dx.hypot(dy);
            if (r - radius).abs() > half_stroke + 1.5 {
                continue;
            }
            let (idx, dist) = if n == 1 {
                (0usize, (r - radius).abs())
            } else {
                let ang =
                    (dy.atan2(dx) + std::f64::consts::FRAC_PI_2).rem_euclid(std::f64::consts::TAU);
                let idx = ((ang / sweep_rad).floor() as usize).min(n - 1);
                let seg_start = idx as f64 * sweep_rad + gap_rad / 2.0;
                let seg_end = (idx as f64 + 1.0) * sweep_rad - gap_rad / 2.0;
                let dist = if ang >= seg_start && ang <= seg_end {
                    (r - radius).abs()
                } else {
                    let s_ang = seg_start - std::f64::consts::FRAC_PI_2;
                    let e_ang = seg_end - std::f64::consts::FRAC_PI_2;
                    let d_start = (dx - radius * s_ang.cos()).hypot(dy - radius * s_ang.sin());
                    let d_end = (dx - radius * e_ang.cos()).hypot(dy - radius * e_ang.sin());
                    d_start.min(d_end)
                };
                (idx, dist)
            };
            let cov = (half_stroke + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let (cr, cg, cb, ca) = if seen[idx] { viewed } else { unviewed };
                img.put_pixel(
                    x,
                    y,
                    ::image::Rgba([cr, cg, cb, (ca as f64 * cov).round() as u8]),
                );
            }
        }
    }
    Some(img)
}

fn status_ring_uri(seen: &[bool], scheme: ColorScheme) -> Option<String> {
    if seen.is_empty() {
        return None;
    }
    let key = ring_cache_key(seen, scheme);
    let cache = RING_URI_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(uri) = guard.get(&key)
    {
        return Some(uri.clone());
    }
    let dir = crate::protocol::worker::base_dir().join("media").join("rings");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{key}.png"));
    if !path.exists() {
        let img = render_ring_rgba(seen, scheme)?;
        if img.save(&path).is_err() {
            return None;
        }
    }
    let uri = format_file_uri(&path);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, uri.clone());
    }
    Some(uri)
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
    if let Some(ring_uri) = status_ring_uri(seen, scheme) {
        children.push(KeyedView::new(
            "ring",
            image(&ring_uri)
                .grid_row(0)
                .grid_column(0)
                .width(RING_OUTER_SIZE)
                .height(RING_OUTER_SIZE)
                .stretch(Stretch::Uniform),
        ));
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

fn status_row(
    key: String,
    title: String,
    subtitle: String,
    avatar_uri: &str,
    seen: &[bool],
    selected: bool,
    scheme: ColorScheme,
    on_click: Callback<()>,
) -> KeyedView {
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
    let row = Border::new()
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
        );
    KeyedView::new(key, row)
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

    let mut children = vec![status_row(
        "me".to_string(),
        "My status".to_string(),
        my_subtitle,
        my_avatar,
        &my_seen,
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
        children.push(KeyedView::new(
            "recent-header",
            section_label("Recent updates", scheme),
        ));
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
            children.push(status_row(
                format!("r:{sender}"),
                status_group_title(group),
                subtitle,
                status_avatar_uri(group, profile_picture_url),
                &seen,
                false,
                scheme,
                click,
            ));
        }
    }

    if !viewed.is_empty() {
        children.push(KeyedView::new(
            "viewed-header",
            section_label("Viewed updates", scheme),
        ));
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
            children.push(status_row(
                format!("v:{sender}"),
                status_group_title(group),
                subtitle,
                status_avatar_uri(group, profile_picture_url),
                &seen,
                false,
                scheme,
                click,
            ));
        }
    }

    if groups.iter().all(|g| g.is_from_me) {
        children.push(KeyedView::new(
            "empty-list",
            TextBlock::new()
                .text("No recent status updates from your contacts.")
                .font_size(13.0)
                .foreground(secondary_text(scheme))
                .margin(Thickness::new(18.0, 20.0, 18.0, 0.0))
                .text_wrapping(TextWrapping::Wrap),
        ));
    }

    let scroll = ScrollViewer::new()
        .grid_row(1)
        .grid_column(0)
        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
        .content(
            StackPanel::new()
                .margin(Thickness::new(0.0, 4.0, 0.0, 16.0))
                .keyed_children(children),
        );

    Border::new()
        .grid_column(0)
        .grid_row(0)
        .background(chat_list_background(scheme))
        .content(
            Grid::new()
                .rows([GridLength::Auto, GridLength::STAR])
                .columns([GridLength::STAR])
                .children((header, scroll)),
        )
        .into()
}

fn render_empty_status_icon_rgba(scheme: ColorScheme) -> ::image::RgbaImage {
    let px = (RING_OUTER_SIZE as u32) * RING_PIXEL_SCALE;
    let centre = px as f64 / 2.0;
    let unit = px as f64 / 16.0;
    let inner_mid = 3.95 * unit;
    let outer_mid = 7.35 * unit;
    let half_band = 0.65 * unit;
    let sector_rad = std::f64::consts::TAU / 3.0;
    let half_sector_rad = sector_rad / 2.0;
    let arc_half_rad = 48.0_f64.to_radians();
    let (cr, cg, cb) = match scheme {
        ColorScheme::Light => (0x5Eu8, 0x5Eu8, 0x5Eu8),
        ColorScheme::Dark => (0x9Eu8, 0x9Eu8, 0x9Eu8),
    };

    let mut img = ::image::RgbaImage::new(px, px);
    for y in 0..px {
        let dy = y as f64 + 0.5 - centre;
        for x in 0..px {
            let dx = x as f64 + 0.5 - centre;
            let r = dx.hypot(dy);
            let inner_cov = (half_band + 0.5 - (r - inner_mid).abs()).clamp(0.0, 1.0);
            let outer_rad_cov = (half_band + 0.5 - (r - outer_mid).abs()).clamp(0.0, 1.0);
            let outer_cov = if outer_rad_cov > 0.0 {
                let ang = (dy.atan2(dx) + std::f64::consts::FRAC_PI_2)
                    .rem_euclid(std::f64::consts::TAU);
                let local = (ang + half_sector_rad).rem_euclid(sector_rad) - half_sector_rad;
                let ang_dist_px = (local.abs() - arc_half_rad) * r;
                let ang_cov = (0.5 - ang_dist_px).clamp(0.0, 1.0);
                outer_rad_cov.min(ang_cov)
            } else {
                0.0
            };
            let cov = inner_cov.max(outer_cov);
            if cov > 0.0 {
                img.put_pixel(x, y, ::image::Rgba([cr, cg, cb, (255.0 * cov).round() as u8]));
            }
        }
    }
    img
}

fn empty_status_icon_uri(scheme: ColorScheme) -> Option<String> {
    let key = match scheme {
        ColorScheme::Light => "empty_l",
        ColorScheme::Dark => "empty_d",
    };
    let cache = RING_URI_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(uri) = guard.get(key)
    {
        return Some(uri.clone());
    }
    let dir = crate::protocol::worker::base_dir().join("media").join("rings");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{key}.png"));
    if !path.exists() {
        let img = render_empty_status_icon_rgba(scheme);
        if img.save(&path).is_err() {
            return None;
        }
    }
    let uri = format_file_uri(&path);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key.to_string(), uri.clone());
    }
    Some(uri)
}

fn empty_detail(scheme: ColorScheme) -> View {
    let icon: View = match empty_status_icon_uri(scheme) {
        Some(uri) => image(&uri)
            .width(48.0)
            .height(48.0)
            .stretch(Stretch::Uniform)
            .horizontal_alignment(HorizontalAlignment::Center)
            .into(),
        None => TextBlock::new().into(),
    };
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
    fn ring_render_empty_returns_none() {
        assert!(render_ring_rgba(&[], ColorScheme::Dark).is_none());
        assert!(render_ring_rgba(&[], ColorScheme::Light).is_none());
    }

    #[test]
    fn ring_render_segments_colors_and_gaps() {
        let img = render_ring_rgba(&[false, true, false], ColorScheme::Dark).unwrap();
        assert_eq!(img.dimensions(), (144, 144));
        assert_eq!(img.get_pixel(72, 72).0[3], 0);
        assert_eq!(img.get_pixel(72, 4).0[3], 0);

        let seg0 = img.get_pixel(130, 38).0;
        assert_eq!((seg0[0], seg0[1], seg0[2]), (0x25, 0xD3, 0x66));
        assert!(seg0[3] > 200);

        let seg1 = img.get_pixel(72, 139).0;
        assert_eq!((seg1[0], seg1[1], seg1[2]), (0xFF, 0xFF, 0xFF));
        assert!(seg1[3] > 0 && seg1[3] <= 0x55);

        let seg2 = img.get_pixel(13, 38).0;
        assert_eq!((seg2[0], seg2[1], seg2[2]), (0x25, 0xD3, 0x66));
        assert!(seg2[3] > 200);
    }

    #[test]
    fn empty_status_icon_has_three_arcs_and_inner_ring() {
        let img = render_empty_status_icon_rgba(ColorScheme::Dark);
        assert_eq!(img.dimensions(), (144, 144));
        assert_eq!(img.get_pixel(72, 72).0[3], 0);
        assert_eq!(img.get_pixel(72, 138).0[3], 0);
        assert!(img.get_pixel(72, 6).0[3] > 200);
        assert!(img.get_pixel(72, 36).0[3] > 200);
    }
}
