use console::style;

pub fn paste(text: &str) -> String {
    style(text).color256(222).on_color256(236).to_string()
}

pub fn accent(text: &str) -> String {
    style(text).color256(ACCENT).bold().to_string()
}
pub fn muted(text: &str) -> String {
    style(text).dim().to_string()
}
pub fn border(text: &str) -> String {
    style(text).color256(BORDER).to_string()
}
pub fn selected(text: &str) -> String {
    style(text)
        .color256(159)
        .on_color256(237)
        .bold()
        .to_string()
}
pub fn title(text: &str) -> String {
    style(text).color256(TITLE).bold().to_string()
}
pub fn success(text: &str) -> String {
    style(text).color256(114).to_string()
}
pub fn warning(text: &str) -> String {
    style(text).color256(215).to_string()
}
pub fn danger(text: &str) -> String {
    style(text).color256(203).to_string()
}

/// The 256-colour palette entries the interface paints with. The markdown
/// renderer writes its own escapes (it adds them to text it has already
/// filtered), so it takes the numbers from here, as the `console` styles
/// above do.
pub const BORDER: u8 = 240;
pub const ACCENT: u8 = 117;
pub const TITLE: u8 = 153;
pub const CODE: u8 = 180;
pub const LINK: u8 = 75;

/// The SGR parameters that set the foreground to palette entry `color`.
pub fn fg(color: u8) -> String {
    format!("38;5;{color}")
}
