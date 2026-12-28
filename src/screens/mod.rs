pub mod chat_detail;
pub mod chat_list;
pub mod chat_row;
pub mod home;
pub mod lightbox;
pub mod loading;
pub mod login;
pub mod status;
pub mod status_viewer;
pub mod wallpaper;
pub mod welcome;

use std::cell::RefCell;
use std::collections::HashMap;
use windows_reactor::*;

pub(crate) fn secondary_text(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x9E, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0xC5, 0xFF, 0xFF, 0xFF),
    }
}

pub(crate) fn snippet_text(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x99, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x99, 0xFF, 0xFF, 0xFF),
    }
}

pub(crate) fn subtle_fill(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x09, 0x00, 0x00, 0x00),
        ColorScheme::Dark => Color::argb(0x0F, 0xFF, 0xFF, 0xFF),
    }
}

pub(crate) fn main_background(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0xF3, 0xF3, 0xF3),
        ColorScheme::Dark => Color::rgb(0x20, 0x20, 0x20),
    }
}

pub(crate) fn layer_fill(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0x80, 0xFF, 0xFF, 0xFF),
        ColorScheme::Dark => Color::argb(0x4C, 0x3A, 0x3A, 0x3A),
    }
}

pub(crate) fn chat_list_background(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::argb(0xC0, 0xFF, 0xFF, 0xFF),
        ColorScheme::Dark => Color::rgb(0x27, 0x27, 0x27),
    }
}

pub(crate) fn chat_header_background(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0xFE, 0xFE, 0xFE),
        ColorScheme::Dark => Color::rgb(0x2C, 0x2C, 0x2C),
    }
}

pub(crate) fn chat_canvas_background(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0xEF, 0xEA, 0xE2),
        ColorScheme::Dark => Color::rgb(0x20, 0x20, 0x20),
    }
}

pub(crate) fn badge_fill(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0x1B, 0x87, 0x55),
        ColorScheme::Dark => Color::rgb(0x1D, 0xAA, 0x61),
    }
}

pub(crate) fn badge_text(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => Color::rgb(0xFF, 0xFF, 0xFF),
        ColorScheme::Dark => Color::rgb(0x00, 0x00, 0x00),
    }
}

pub(crate) fn sender_color(sender_jid: &str, scheme: ColorScheme) -> Color {
    let mut hash: u32 = 0x811C_9DC5;
    for byte in sender_jid.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let index = (hash % 11) as usize;
    match scheme {
        ColorScheme::Light => match index {
            0 => Color::rgb(0x06, 0xCF, 0x9C),
            1 => Color::rgb(0x53, 0xBD, 0xEB),
            2 => Color::rgb(0xE5, 0x42, 0xA3),
            3 => Color::rgb(0xA5, 0xB3, 0x37),
            4 => Color::rgb(0x00, 0x7B, 0xFC),
            5 => Color::rgb(0xC8, 0x96, 0x31),
            6 => Color::rgb(0x1B, 0x87, 0x55),
            7 => Color::rgb(0x7F, 0x66, 0xFF),
            8 => Color::rgb(0x5E, 0x47, 0xDE),
            9 => Color::rgb(0x1D, 0xAA, 0x61),
            _ => Color::rgb(0xFF, 0x2E, 0x74),
        },
        ColorScheme::Dark => match index {
            0 => Color::rgb(0x06, 0xCF, 0x9C),
            1 => Color::rgb(0x53, 0xBD, 0xEB),
            2 => Color::rgb(0xE2, 0x6A, 0xB6),
            3 => Color::rgb(0xA5, 0xB3, 0x37),
            4 => Color::rgb(0x53, 0xA6, 0xFD),
            5 => Color::rgb(0xFF, 0xBC, 0x38),
            6 => Color::rgb(0x1D, 0xAA, 0x61),
            7 => Color::rgb(0xA7, 0x91, 0xFF),
            8 => Color::rgb(0x7F, 0x66, 0xFF),
            9 => Color::rgb(0x42, 0xC7, 0xB8),
            _ => Color::rgb(0xFF, 0x72, 0xA1),
        },
    }
}

fn format_international_fallback(number: &rlibphonenumber::PhoneNumber, nsn: &str) -> Option<String> {
    let util = &*rlibphonenumber::PHONE_NUMBER_UTIL;
    let cc = number.country_code;
    let region = util.get_region_for_country_code(cc)?;
    let prefix = format!("+{cc} ");
    for ty in [
        rlibphonenumber::PhoneNumberType::FixedLine,
        rlibphonenumber::PhoneNumberType::Mobile,
    ] {
        let Ok(example) = util.get_example_number_for_type_and_region(region, ty) else {
            continue;
        };
        let ex_formatted = example.format_as(rlibphonenumber::PhoneNumberFormat::International);
        let Some(template) = ex_formatted.strip_prefix(&prefix) else {
            continue;
        };
        if template.chars().filter(|c| c.is_ascii_digit()).count() != nsn.len()
            || template == digits_only(template)
        {
            continue;
        }
        let mut nsn_chars = nsn.chars();
        let mut formatted_nsn = String::with_capacity(template.len());
        for ch in template.chars() {
            if ch.is_ascii_digit() {
                formatted_nsn.push(nsn_chars.next()?);
            } else {
                formatted_nsn.push(ch);
            }
        }
        return Some(format!("{prefix}{formatted_nsn}"));
    }
    None
}

pub(crate) fn intl_phone(digits: &str) -> String {
    let trimmed: String = digits.chars().filter(|c| c.is_ascii_digit()).collect();
    if trimmed.is_empty() {
        return String::new();
    }
    thread_local! {
        static PHONE_CACHE: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    }
    if let Some(cached) = PHONE_CACHE.with(|cache| cache.borrow().get(&trimmed).cloned()) {
        return cached;
    }
    let candidate = format!("+{trimmed}");
    let formatted = match candidate.parse::<rlibphonenumber::PhoneNumber>() {
        Ok(number) => {
            let formatted = number
                .format_as(rlibphonenumber::PhoneNumberFormat::International)
                .into_owned();
            let cc = number.country_code;
            let nsn = rlibphonenumber::get_national_significant_number_owned(&number);
            if formatted.strip_prefix(&format!("+{cc} ")) == Some(nsn.as_str()) {
                format_international_fallback(&number, &nsn).unwrap_or(formatted)
            } else {
                formatted
            }
        }
        Err(_) => candidate,
    };
    PHONE_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() >= 2048 {
            map.clear();
        }
        map.insert(trimmed, formatted.clone());
    });
    formatted
}

pub(crate) fn jid_phone(jid: &str) -> String {
    if !crate::protocol::contacts::is_pn_jid(jid) {
        return String::new();
    }
    let local = jid.split('@').next().unwrap_or(jid);
    let digits: String = local.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return String::new();
    }
    intl_phone(&digits)
}

fn digits_only(text: &str) -> String {
    text.chars().filter(|c| c.is_ascii_digit()).collect()
}

pub(crate) fn contact_display_title(
    jid: &str,
    display_name: &str,
    contact_saved: bool,
) -> String {
    if crate::protocol::contacts::is_lid_jid(jid) {
        if contact_saved && !display_name.is_empty() {
            return display_name.to_string();
        }
        return if display_name.is_empty() {
            "Unknown contact".to_string()
        } else {
            format!("~ {display_name}")
        };
    }

    let is_contact_chat = !(jid.ends_with("@g.us")
        || jid.ends_with("@newsletter")
        || jid.ends_with("@broadcast")
        || jid.ends_with("@status"));
    if !is_contact_chat || contact_saved {
        return display_name.to_string();
    }
    let phone = jid_phone(jid);
    if phone.is_empty() {
        return if display_name.is_empty() {
            "Unknown contact".to_string()
        } else {
            display_name.to_string()
        };
    }
    if display_name.is_empty() {
        return phone;
    }
    let display_digits = digits_only(display_name);
    if !display_digits.is_empty() && display_digits == digits_only(&phone) {
        return phone;
    }
    format!("~ {display_name} ({phone})")
}

pub(crate) fn image(uri: &str) -> Image {
    Image::new()
        .source(uri)
        .unwrap_or_else(|_| Image::new().source(encode_uri(uri)).unwrap_or_default())
}

fn encode_uri(uri: &str) -> String {
    let mut encoded = String::with_capacity(uri.len());
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in uri.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::contact_display_title;

    #[test]
    fn lid_is_never_formatted_as_phone_number() {
        assert_eq!(
            contact_display_title("123456789012345@lid", "", false),
            "Unknown contact"
        );
        assert_eq!(
            contact_display_title("123456789012345@lid", "Maria", false),
            "~ Maria"
        );
        assert_eq!(
            contact_display_title("123456789012345@hosted.lid", "Maria", true),
            "Maria"
        );
    }

    #[test]
    fn pn_formats_internationally_when_unsaved() {
        let title = contact_display_title("5511999887766@s.whatsapp.net", "Maria", false);
        assert_eq!(title, "~ Maria (+55 11 99988-7766)");
    }

    #[test]
    fn intl_phone_formats_legacy_and_standard_international_numbers() {
        assert_eq!(super::intl_phone("559188229771"), "+55 91 8822-9771");
        assert_eq!(super::intl_phone("5511999887766"), "+55 11 99988-7766");
        assert_eq!(super::intl_phone("554420181218"), "+55 44 2018-1218");
        assert_eq!(super::intl_phone("16505550100"), "+1 650-555-0100");
    }
}
