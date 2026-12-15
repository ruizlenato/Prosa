// Display name sanitization adapted from ZapFast (MIT License).

pub fn disguises(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

pub fn sanitize_display_name(name: &str) -> String {
    // Strip control chars and bidi/zero-width spoofing marks while keeping ZWJ/ZWNJ for emoji and scripts.
    name.chars()
        .filter(|&c| !c.is_control() && !disguises(c))
        .collect()
}

pub fn sanitize_message_text(text: &str) -> String {
    text.chars()
        .filter(|&c| (!c.is_control() || c == '\n' || c == '\t') && !disguises(c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::sanitize_display_name;

    #[test]
    fn strips_bidi_spoofing_and_control_characters() {
        let spoofed = "Alice\u{202E}bob\n\r\0\u{200B}";
        assert_eq!(sanitize_display_name(spoofed), "Alicebob");
    }

    #[test]
    fn preserves_zwj_emoji_sequences() {
        let family = "Ana 👨‍👩‍👧‍👦";
        assert_eq!(sanitize_display_name(family), family);
    }
}
