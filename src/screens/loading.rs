use crate::screens::secondary_text;
use windows_reactor::*;

#[derive(Clone, Debug, PartialEq)]
pub struct LoadingProps {
    pub sync_total: i32,
    pub sync_completed_count: i32,
}

pub fn loading_screen(props: &LoadingProps, scheme: ColorScheme) -> View {
    let has_progress = props.sync_total > 0;
    let progress_text = if has_progress {
        format!(
            "Syncing messages… ({}/{})",
            props.sync_completed_count, props.sync_total
        )
    } else {
        "Syncing messages…".to_string()
    };

    let progress_bar: View = if has_progress {
        ProgressBar::new()
            .minimum(0.0)
            .maximum(props.sync_total as f64)
            .value(props.sync_completed_count as f64)
            .width(280.0)
            .horizontal_alignment(HorizontalAlignment::Center)
            .into()
    } else {
        ProgressBar::new()
            .is_indeterminate(true)
            .width(280.0)
            .horizontal_alignment(HorizontalAlignment::Center)
            .into()
    };

    StackPanel::new()
        .spacing(20.0)
        .vertical_alignment(VerticalAlignment::Center)
        .horizontal_alignment(HorizontalAlignment::Center)
        .children((
            progress_bar,
            TextBlock::new()
                .text(&progress_text)
                .font_size(16.0)
                .foreground(ThemeBrush::PrimaryText)
                .horizontal_alignment(HorizontalAlignment::Center),
            TextBlock::new()
                .text("This may take a moment while your chats are prepared.")
                .font_size(13.0)
                .foreground(secondary_text(scheme))
                .horizontal_alignment(HorizontalAlignment::Center)
                .text_wrapping(TextWrapping::Wrap),
        ))
        .into()
}
