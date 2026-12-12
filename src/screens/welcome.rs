use crate::screens::secondary_text;
use windows_reactor::*;

pub fn welcome_screen(scheme: ColorScheme, on_get_started: Callback<()>) -> View {
    let fg = match scheme {
        ColorScheme::Light => Color::rgb(255, 255, 255),
        ColorScheme::Dark => Color::rgb(0, 0, 0),
    };

    StackPanel::new()
        .spacing(16.0)
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .children((
            TextBlock::new()
                .text("Welcome to Prosa")
                .font_size(28.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .horizontal_alignment(HorizontalAlignment::Center),
            TextBlock::new()
                .text("A simple, reliable, and private way to use WhatsApp on your computer.")
                .foreground(secondary_text(scheme))
                .horizontal_alignment(HorizontalAlignment::Center),
            Button::new()
                .resource_overrides(
                    ResourceOverrides::new()
                        .set("ButtonBackground", Color::rgb(29, 170, 97))
                        .set("ButtonForeground", fg),
                )
                .min_width(200.0)
                .horizontal_alignment(HorizontalAlignment::Center)
                .on_click(on_get_started)
                .content("Get started"),
            TextBlock::new()
                .text(env!("CARGO_PKG_VERSION"))
                .font_size(12.0)
                .foreground(secondary_text(scheme))
                .horizontal_alignment(HorizontalAlignment::Center),
        ))
        .into()
}
