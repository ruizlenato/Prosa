use crate::screens::subtle_fill;
use windows_reactor::*;

#[derive(Clone)]
pub enum LoginMode {
    QrCode {
        qr_image_path: Option<String>,
    },
}

impl PartialEq for LoginMode {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::QrCode { qr_image_path: a }, Self::QrCode { qr_image_path: b }) => a == b,
        }
    }
}

#[derive(Clone)]
pub struct LoginProps {
    pub mode: LoginMode,
}

impl PartialEq for LoginProps {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode
    }
}

pub fn login_screen(props: &LoginProps, scheme: ColorScheme) -> View {
    match &props.mode {
        LoginMode::QrCode { qr_image_path } => qr_code_screen(qr_image_path.as_deref(), scheme),
    }
}

fn login_card(content: impl Into<View>) -> View {
    Border::new()
        .background(ThemeBrush::CardBackground)
        .corner_radius(8.0)
        .padding(Thickness::uniform(32.0))
        .vertical_alignment(VerticalAlignment::Center)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .max_width(740.0)
        .margin(Thickness::uniform(32.0))
        .content(content)
        .into()
}

fn qr_code_screen(qr_image_path: Option<&str>, scheme: ColorScheme) -> View {
    let qr_area: View = match qr_image_path {
        Some(path) => {
            let uri = format!("file:///{}", path.replace('\\', "/"));
            crate::screens::image(&uri)
                .stretch(Stretch::Uniform)
                .min_width(200.0)
                .min_height(200.0)
                .grid_column(1)
                .vertical_alignment(VerticalAlignment::Center)
                .horizontal_alignment(HorizontalAlignment::Center)
                .into()
        }
        None => Border::new()
            .background(subtle_fill(scheme))
            .grid_column(1)
            .vertical_alignment(VerticalAlignment::Center)
            .horizontal_alignment(HorizontalAlignment::Center)
            .min_width(200.0)
            .min_height(200.0)
            .content(TextBlock::new().text(""))
            .into(),
    };

    let left_panel = StackPanel::new()
        .spacing(16.0)
        .grid_column(0)
        .vertical_alignment(VerticalAlignment::Center)
        .children((
            TextBlock::new()
                .text("To set up WhatsApp on your computer")
                .font_size(20.0)
                .font_weight(FontWeight::SEMI_BOLD),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .margin(Thickness::new(0.0, 18.0, 0.0, 0.0))
                .children((
                    TextBlock::new().text("1."),
                    TextBlock::new()
                        .text("Open WhatsApp on your phone")
                        .foreground(crate::screens::secondary_text(scheme)),
                )),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children((
                    TextBlock::new().text("2."),
                    TextBlock::new()
                        .text("Tap Menu on Android, or Settings on iPhone")
                        .foreground(crate::screens::secondary_text(scheme)),
                )),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children((
                    TextBlock::new().text("3."),
                    TextBlock::new()
                        .text("Tap Linked devices and then Link a device")
                        .foreground(crate::screens::secondary_text(scheme)),
                )),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children((
                    TextBlock::new().text("4."),
                    TextBlock::new()
                        .text("Point your phone at this screen to capture the QR code")
                        .foreground(crate::screens::secondary_text(scheme)),
                )),
            HyperlinkButton::new().content(
                TextBlock::new()
                    .text("Link with phone number")
                    .foreground(Color::rgb(0x1D, 0xAA, 0x61)),
            ),
        ));

    let card_content = Grid::new()
        .columns([GridLength::Star(5.0), GridLength::Star(3.0)])
        .column_spacing(24.0)
        .children((left_panel, qr_area));

    login_card(card_content)
}
