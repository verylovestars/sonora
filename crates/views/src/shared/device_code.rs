use gpui::prelude::*;
use gpui::{App, FontWeight, SharedString, div};
use i18n::t;
use ui::ActiveTheme as _;
use ui::{Button, Label, Text};

use crate::shared::copy_text;

/// The code a device sign-in asks the listener to type on the provider's site, centred in
/// whatever holds it, with a button that copies it and one that copies the page `url` it is
/// typed on, each saying so in a toast. The login screen and the settings dialog both show it.
pub(crate) fn device_code(code: String, url: String, cx: &App) -> impl IntoElement {
    let theme = *cx.theme();
    let code_row = div()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .w_full()
        .child(
            Label::new(SharedString::from(code.clone()))
                .spoken("device-code")
                .text_size(theme.text(Text::Title))
                .font_weight(FontWeight::BOLD),
        )
        .child(
            Button::new("copy-code")
                .icon("icons/copy.svg")
                .tooltip("common-copy")
                .ghost()
                .small()
                .on_click(move |_, _, cx| copy_text(code.clone(), "toast-code-copied", cx)),
        );
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .w_full()
        .child(code_row)
        .child(
            Button::new("copy-code-link")
                .icon("icons/copy.svg")
                .label(t!("menu-copy-link"))
                .outline()
                .small()
                .on_click(move |_, _, cx| copy_text(url.clone(), "toast-link-copied", cx)),
        )
}
