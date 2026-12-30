//! Adaptive terminal theme supporting TrueColor + 256-color fallback and
//! Dark/Light palettes.
//!
//! Palette selection is detected once per process from `BUILDER_THEME`,
//! `COLORFGBG`, `COLORTERM`, and terminal emulator variables, with a clean
//! dark fallback. Every painting helper respects `console::colors_enabled()`,
//! so `NO_COLOR` and non-color pipes receive plain text with zero escapes.

use std::sync::OnceLock;

/// Background polarity of the host terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polarity {
    Dark,
    Light,
}

/// Color resolution supported by the host terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Color256,
}

/// A semantic color with both 24-bit RGB and 256-color fallback encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub rgb: (u8, u8, u8),
    pub ansi256: u8,
}

impl Color {
    pub const fn new(r: u8, g: u8, b: u8, ansi256: u8) -> Self {
        Self {
            rgb: (r, g, b),
            ansi256,
        }
    }

    /// SGR parameter sequence that sets the foreground to this color.
    pub fn fg_sgr(self, depth: ColorDepth) -> String {
        match depth {
            ColorDepth::TrueColor => format!("38;2;{};{};{}", self.rgb.0, self.rgb.1, self.rgb.2),
            ColorDepth::Color256 => format!("38;5;{}", self.ansi256),
        }
    }

    /// SGR parameter sequence that sets the background to this color.
    pub fn bg_sgr(self, depth: ColorDepth) -> String {
        match depth {
            ColorDepth::TrueColor => format!("48;2;{};{};{}", self.rgb.0, self.rgb.1, self.rgb.2),
            ColorDepth::Color256 => format!("48;5;{}", self.ansi256),
        }
    }
}

/// Complete semantic color palette for one polarity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub accent: Color,
    pub title: Color,
    pub border: Color,
    pub muted: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub code: Color,
    pub link: Color,
    pub heading_h1: Color,
    pub heading_h2: Color,
    pub heading_h3: Color,
    pub paste_fg: Color,
    pub paste_bg: Color,
    pub selected_fg: Color,
    pub selected_bg: Color,

    // Unified diff surfaces
    pub diff_add_fg: Color,
    pub diff_add_bg: Color,
    pub diff_add_emph_bg: Color,
    pub diff_del_fg: Color,
    pub diff_del_bg: Color,
    pub diff_del_emph_bg: Color,
    pub diff_hunk: Color,
    pub diff_gutter: Color,

    // Syntax highlighting tokens
    pub syn_keyword: Color,
    pub syn_type: Color,
    pub syn_string: Color,
    pub syn_number: Color,
    pub syn_comment: Color,
    pub syn_function: Color,
    pub syn_attribute: Color,
    pub syn_constant: Color,
    pub syn_key: Color,
    pub syn_tag: Color,
}

/// High-contrast Obsidian / Tokyo Night dark terminal palette.
pub const DARK_PALETTE: Palette = Palette {
    accent: Color::new(125, 207, 255, 117), // #7dcfff
    title: Color::new(238, 242, 255, 153),  // #eef2ff
    border: Color::new(92, 104, 130, 240),  // hairline slate
    muted: Color::new(139, 149, 173, 245),  // #8b95ad
    success: Color::new(52, 211, 153, 114), // #34d399
    warning: Color::new(251, 191, 36, 215), // #fbbf24
    danger: Color::new(251, 113, 133, 203), // #fb7185
    code: Color::new(229, 192, 123, 180),
    link: Color::new(108, 140, 255, 75),        // #6c8cff
    heading_h1: Color::new(125, 207, 255, 117), // #7dcfff
    heading_h2: Color::new(238, 242, 255, 153), // #eef2ff
    heading_h3: Color::new(167, 139, 250, 183), // #a78bfa
    paste_fg: Color::new(251, 191, 36, 222),
    paste_bg: Color::new(26, 32, 46, 236), // #1a202e
    selected_fg: Color::new(238, 242, 255, 159),
    selected_bg: Color::new(31, 39, 59, 237), // #1f273b

    diff_add_fg: Color::new(52, 211, 153, 114), // #34d399
    diff_add_bg: Color::new(16, 41, 32, 22),
    diff_add_emph_bg: Color::new(28, 76, 56, 28),
    diff_del_fg: Color::new(251, 113, 133, 203), // #fb7185
    diff_del_bg: Color::new(56, 24, 34, 52),
    diff_del_emph_bg: Color::new(98, 38, 52, 88),
    diff_hunk: Color::new(125, 207, 255, 117),
    diff_gutter: Color::new(99, 109, 133, 242), // #636d85

    syn_keyword: Color::new(167, 139, 250, 176), // #a78bfa
    syn_type: Color::new(125, 207, 255, 117),
    syn_string: Color::new(52, 211, 153, 114),
    syn_number: Color::new(251, 191, 36, 215),
    syn_comment: Color::new(99, 109, 133, 243),
    syn_function: Color::new(108, 140, 255, 111),
    syn_attribute: Color::new(251, 191, 36, 180),
    syn_constant: Color::new(251, 191, 36, 209),
    syn_key: Color::new(125, 207, 255, 116),
    syn_tag: Color::new(251, 113, 133, 203),
};

/// Crisp light terminal palette (high contrast on white/cream backgrounds).
pub const LIGHT_PALETTE: Palette = Palette {
    accent: Color::new(18, 97, 181, 25),
    title: Color::new(27, 68, 138, 24),
    border: Color::new(148, 156, 170, 246),
    muted: Color::new(100, 109, 125, 243),
    success: Color::new(30, 125, 62, 28),
    warning: Color::new(166, 98, 12, 136),
    danger: Color::new(192, 38, 63, 160),
    code: Color::new(142, 74, 24, 130),
    link: Color::new(9, 105, 218, 26),
    heading_h1: Color::new(18, 97, 181, 25),
    heading_h2: Color::new(27, 68, 138, 24),
    heading_h3: Color::new(112, 54, 168, 91),
    paste_fg: Color::new(124, 68, 8, 94),
    paste_bg: Color::new(244, 236, 216, 254),
    selected_fg: Color::new(14, 62, 122, 18),
    selected_bg: Color::new(219, 234, 254, 253),

    diff_add_fg: Color::new(22, 108, 52, 28),
    diff_add_bg: Color::new(226, 246, 232, 194),
    diff_add_emph_bg: Color::new(182, 232, 198, 151),
    diff_del_fg: Color::new(178, 30, 53, 160),
    diff_del_bg: Color::new(252, 230, 234, 224),
    diff_del_emph_bg: Color::new(244, 189, 198, 217),
    diff_hunk: Color::new(18, 97, 181, 25),
    diff_gutter: Color::new(124, 132, 146, 245),

    syn_keyword: Color::new(130, 56, 178, 91),
    syn_type: Color::new(14, 104, 145, 31),
    syn_string: Color::new(28, 122, 58, 28),
    syn_number: Color::new(176, 86, 12, 130),
    syn_comment: Color::new(115, 124, 138, 244),
    syn_function: Color::new(24, 88, 184, 25),
    syn_attribute: Color::new(150, 92, 16, 136),
    syn_constant: Color::new(176, 86, 12, 130),
    syn_key: Color::new(14, 114, 114, 30),
    syn_tag: Color::new(182, 34, 62, 160),
};

/// Active adaptive terminal theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub polarity: Polarity,
    pub depth: ColorDepth,
    pub palette: Palette,
}

impl Theme {
    pub const fn new(polarity: Polarity, depth: ColorDepth) -> Self {
        let palette = match polarity {
            Polarity::Dark => DARK_PALETTE,
            Polarity::Light => LIGHT_PALETTE,
        };
        Self {
            polarity,
            depth,
            palette,
        }
    }

    pub const fn dark_256() -> Self {
        Self::new(Polarity::Dark, ColorDepth::Color256)
    }

    pub const fn dark_truecolor() -> Self {
        Self::new(Polarity::Dark, ColorDepth::TrueColor)
    }

    pub const fn light_256() -> Self {
        Self::new(Polarity::Light, ColorDepth::Color256)
    }

    pub const fn light_truecolor() -> Self {
        Self::new(Polarity::Light, ColorDepth::TrueColor)
    }

    /// Detect theme polarity and color depth from the process environment.
    pub fn detect() -> Self {
        Self::from_env(|key| std::env::var(key).ok())
    }

    /// Pure environment-based detection for deterministic testing.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let polarity = detect_polarity(&get);
        let depth = detect_depth(&get);
        Self::new(polarity, depth)
    }

    pub fn fg_code(&self, color: Color) -> String {
        color.fg_sgr(self.depth)
    }

    pub fn bg_code(&self, color: Color) -> String {
        color.bg_sgr(self.depth)
    }

    pub fn to_cell_color(&self, color: Color) -> super::viewport::CellColor {
        super::viewport::CellColor::from_theme_color(color, self.depth)
    }

    pub fn paint(&self, sgr: &str, text: &str, styled: bool) -> String {
        if !styled || text.is_empty() {
            return text.to_owned();
        }
        format!("\x1b[{sgr}m{text}\x1b[0m")
    }

    pub fn paint_fg(&self, color: Color, text: &str, styled: bool) -> String {
        if !styled || text.is_empty() {
            return text.to_owned();
        }
        format!("\x1b[{}m{text}\x1b[39m", self.fg_code(color))
    }

    pub fn paint_fg_bold(&self, color: Color, text: &str, styled: bool) -> String {
        self.paint(&format!("1;{}", self.fg_code(color)), text, styled)
    }

    pub fn paint_fg_bg(
        &self,
        fg: Color,
        bg: Color,
        bold: bool,
        text: &str,
        styled: bool,
    ) -> String {
        let prefix = if bold { "1;" } else { "" };
        self.paint(
            &format!("{prefix}{};{}", self.fg_code(fg), self.bg_code(bg)),
            text,
            styled,
        )
    }

    pub fn accent_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg_bold(self.palette.accent, text, styled)
    }

    pub fn title_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg_bold(self.palette.title, text, styled)
    }

    pub fn border_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg(self.palette.border, text, styled)
    }

    pub fn muted_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg(self.palette.muted, text, styled)
    }

    pub fn bold_styled(&self, text: &str, styled: bool) -> String {
        self.paint("1", text, styled)
    }

    pub fn dim_strike_styled(&self, text: &str, styled: bool) -> String {
        self.paint("2;9", text, styled)
    }

    pub fn italic_dim_styled(&self, text: &str, styled: bool) -> String {
        self.paint("2;3", text, styled)
    }

    pub fn success_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg(self.palette.success, text, styled)
    }

    pub fn warning_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg(self.palette.warning, text, styled)
    }

    pub fn warning_bold_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg_bold(self.palette.warning, text, styled)
    }

    pub fn danger_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg(self.palette.danger, text, styled)
    }

    pub fn code_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg(self.palette.code, text, styled)
    }

    pub fn paste_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg_bg(
            self.palette.paste_fg,
            self.palette.paste_bg,
            false,
            text,
            styled,
        )
    }

    pub fn selected_styled(&self, text: &str, styled: bool) -> String {
        self.paint_fg_bg(
            self.palette.selected_fg,
            self.palette.selected_bg,
            true,
            text,
            styled,
        )
    }
}

fn detect_polarity(get: &impl Fn(&str) -> Option<String>) -> Polarity {
    if let Some(explicit) = get("BUILDER_THEME") {
        match explicit.trim().to_ascii_lowercase().as_str() {
            "light" => return Polarity::Light,
            "dark" => return Polarity::Dark,
            _ => {}
        }
    }
    if let Some(fgbg) = get("COLORFGBG")
        && let Some(bg) = fgbg
            .rsplit(';')
            .next()
            .and_then(|s| s.trim().parse::<u8>().ok())
    {
        // Standard rxvt/iTerm/xterm `COLORFGBG`: 0..=6 and 8 are dark;
        // 7 (light gray) and 9..=15 (bright/white) are light.
        return if bg == 7 || (9..=15).contains(&bg) {
            Polarity::Light
        } else {
            Polarity::Dark
        };
    }
    Polarity::Dark
}

fn detect_depth(get: &impl Fn(&str) -> Option<String>) -> ColorDepth {
    if let Some(colorterm) = get("COLORTERM") {
        let lower = colorterm.to_ascii_lowercase();
        if lower.contains("truecolor") || lower.contains("24bit") {
            return ColorDepth::TrueColor;
        }
    }
    if get("WT_SESSION").is_some()
        || get("KITTY_WINDOW_ID").is_some()
        || get("GHOSTTY_RESOURCES_DIR").is_some()
        || get("WEZTERM_EXECUTABLE").is_some()
    {
        return ColorDepth::TrueColor;
    }
    if let Some(program) = get("TERM_PROGRAM")
        && matches!(
            program.as_str(),
            "iTerm.app" | "WezTerm" | "ghostty" | "vscode" | "Alacritty" | "Hyper" | "WarpTerminal"
        )
    {
        return ColorDepth::TrueColor;
    }
    ColorDepth::Color256
}

/// Whether the active terminal is known to support OSC-8 clickable hyperlinks.
pub fn supports_hyperlinks() -> bool {
    use std::io::IsTerminal;
    supports_hyperlinks_from_env(std::io::stdout().is_terminal(), |key| {
        std::env::var(key).ok()
    })
}

/// Pure OSC-8 capability check for deterministic unit testing.
pub fn supports_hyperlinks_from_env(
    is_terminal: bool,
    get: impl Fn(&str) -> Option<String>,
) -> bool {
    if !is_terminal {
        return false;
    }
    if get("TERM").is_some_and(|term| term == "dumb") {
        return false;
    }
    if get("NO_COLOR").is_some() {
        return false;
    }
    if get("WT_SESSION").is_some()
        || get("KITTY_WINDOW_ID").is_some()
        || get("GHOSTTY_RESOURCES_DIR").is_some()
        || get("WEZTERM_EXECUTABLE").is_some()
        || get("VTE_VERSION").is_some()
        || get("KONSOLE_VERSION").is_some()
    {
        return true;
    }
    if let Some(program) = get("TERM_PROGRAM") {
        return matches!(
            program.as_str(),
            "iTerm.app"
                | "WezTerm"
                | "ghostty"
                | "vscode"
                | "Alacritty"
                | "Hyper"
                | "WarpTerminal"
                | "Apple_Terminal"
        );
    }
    get("COLORTERM").is_some_and(|ct| {
        let lower = ct.to_ascii_lowercase();
        lower.contains("truecolor") || lower.contains("24bit")
    })
}

static CURRENT: OnceLock<Theme> = OnceLock::new();

/// The detected adaptive theme for this process.
pub fn current() -> Theme {
    *CURRENT.get_or_init(Theme::detect)
}

fn colors_on() -> bool {
    console::colors_enabled()
}

pub fn paste(text: &str) -> String {
    current().paste_styled(text, colors_on())
}

pub fn accent(text: &str) -> String {
    current().accent_styled(text, colors_on())
}

pub fn muted(text: &str) -> String {
    current().muted_styled(text, colors_on())
}

pub fn bold(text: &str) -> String {
    current().bold_styled(text, colors_on())
}

pub fn dim_strike(text: &str) -> String {
    current().dim_strike_styled(text, colors_on())
}

pub fn italic_dim(text: &str) -> String {
    current().italic_dim_styled(text, colors_on())
}

pub fn border(text: &str) -> String {
    current().border_styled(text, colors_on())
}

pub fn selected(text: &str) -> String {
    current().selected_styled(text, colors_on())
}

pub fn title(text: &str) -> String {
    current().title_styled(text, colors_on())
}

pub fn success(text: &str) -> String {
    current().success_styled(text, colors_on())
}

pub fn warning(text: &str) -> String {
    current().warning_styled(text, colors_on())
}

pub fn warning_bold(text: &str) -> String {
    current().warning_bold_styled(text, colors_on())
}

pub fn danger(text: &str) -> String {
    current().danger_styled(text, colors_on())
}

pub fn code(text: &str) -> String {
    current().code_styled(text, colors_on())
}

/// Legacy 256-colour palette constants retained for compatibility with
/// existing callers.
pub const BORDER: u8 = DARK_PALETTE.border.ansi256;
pub const ACCENT: u8 = DARK_PALETTE.accent.ansi256;
pub const TITLE: u8 = DARK_PALETTE.title.ansi256;
pub const CODE: u8 = DARK_PALETTE.code.ansi256;
pub const LINK: u8 = DARK_PALETTE.link.ansi256;

/// The SGR parameters that set the foreground to 256-palette entry `color`.
pub fn fg(color: u8) -> String {
    format!("38;5;{color}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn detects_dark_and_light_polarity_from_builder_theme_and_colorfgbg() {
        assert_eq!(Theme::from_env(env(&[])).polarity, Polarity::Dark);
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "0;15")])).polarity,
            Polarity::Light
        );
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "0;default;7")])).polarity,
            Polarity::Light
        );
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "15;0")])).polarity,
            Polarity::Dark
        );
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "15;8")])).polarity,
            Polarity::Dark
        );
        // Explicit BUILDER_THEME overrides COLORFGBG.
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "15;0"), ("BUILDER_THEME", "light")])).polarity,
            Polarity::Light
        );
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "0;15"), ("BUILDER_THEME", "dark")])).polarity,
            Polarity::Dark
        );
    }

    #[test]
    fn detects_truecolor_and_falls_back_to_256_color() {
        assert_eq!(Theme::from_env(env(&[])).depth, ColorDepth::Color256);
        assert_eq!(
            Theme::from_env(env(&[("COLORTERM", "truecolor")])).depth,
            ColorDepth::TrueColor
        );
        assert_eq!(
            Theme::from_env(env(&[("COLORTERM", "24bit")])).depth,
            ColorDepth::TrueColor
        );
        assert_eq!(
            Theme::from_env(env(&[("TERM_PROGRAM", "iTerm.app")])).depth,
            ColorDepth::TrueColor
        );
        assert_eq!(
            Theme::from_env(env(&[("KITTY_WINDOW_ID", "1")])).depth,
            ColorDepth::TrueColor
        );
        assert_eq!(
            Theme::from_env(env(&[("TERM_PROGRAM", "Apple_Terminal")])).depth,
            ColorDepth::Color256
        );
    }

    #[test]
    fn encodes_truecolor_and_256_sgr_sequences_and_respects_unstyled_mode() {
        let dark_tc = Theme::dark_truecolor();
        let dark_256 = Theme::dark_256();
        let light_tc = Theme::light_truecolor();

        assert_eq!(dark_tc.fg_code(dark_tc.palette.accent), "38;2;125;207;255");
        assert_eq!(dark_256.fg_code(dark_256.palette.accent), "38;5;117");
        assert_ne!(
            dark_tc.palette.accent.rgb, light_tc.palette.accent.rgb,
            "dark and light palettes must differ"
        );
        assert_eq!(dark_tc.accent_styled("hello", false), "hello");
        assert_eq!(dark_tc.accent_styled("", true), "");
        assert!(
            dark_tc
                .accent_styled("hello", true)
                .contains("\x1b[1;38;2;")
        );
        assert!(
            dark_256
                .accent_styled("hello", true)
                .contains("\x1b[1;38;5;117m")
        );
        assert_eq!(DARK_PALETTE.accent.rgb, (125, 207, 255));
        assert_eq!(DARK_PALETTE.link.rgb, (108, 140, 255));
        assert_eq!(DARK_PALETTE.success.rgb, (52, 211, 153));
        assert_eq!(DARK_PALETTE.warning.rgb, (251, 191, 36));
        assert_eq!(DARK_PALETTE.danger.rgb, (251, 113, 133));
        assert_eq!(DARK_PALETTE.heading_h3.rgb, (167, 139, 250));
    }

    #[test]
    fn hyperlink_detection_checks_tty_and_terminal_capabilities() {
        assert!(!supports_hyperlinks_from_env(
            false,
            env(&[("TERM_PROGRAM", "iTerm.app")])
        ));
        assert!(!supports_hyperlinks_from_env(
            true,
            env(&[("TERM", "dumb"), ("TERM_PROGRAM", "iTerm.app")])
        ));
        assert!(!supports_hyperlinks_from_env(
            true,
            env(&[("NO_COLOR", "1"), ("TERM_PROGRAM", "iTerm.app")])
        ));
        assert!(supports_hyperlinks_from_env(
            true,
            env(&[("TERM_PROGRAM", "iTerm.app")])
        ));
        assert!(supports_hyperlinks_from_env(
            true,
            env(&[("COLORTERM", "truecolor")])
        ));
        assert!(!supports_hyperlinks_from_env(
            true,
            env(&[("TERM", "xterm")])
        ));
    }
}
