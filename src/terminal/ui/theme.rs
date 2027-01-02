//! Adaptive terminal theme supporting TrueColor + 256-color fallback and
//! Dark/Light palettes.
//!
//! Palette selection is detected once per process from `BUILDOG_THEME`,
//! `COLORFGBG`, `COLORTERM`, and terminal emulator variables, with a clean
//! dark fallback. Every painting helper respects `console::colors_enabled()`,
//! so `NO_COLOR` and non-color pipes receive plain text with zero escapes.

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

/// Named curated theme presets supported by Buildog's terminal UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ThemePreset {
    Obsidian = 0,
    TokyoNight = 1,
    Catppuccin = 2,
    Nord = 3,
    Daylight = 4,
}

impl ThemePreset {
    pub const ALL: [Self; 5] = [
        Self::Obsidian,
        Self::TokyoNight,
        Self::Catppuccin,
        Self::Nord,
        Self::Daylight,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Obsidian => "obsidian",
            Self::TokyoNight => "tokyonight",
            Self::Catppuccin => "catppuccin",
            Self::Nord => "nord",
            Self::Daylight => "daylight",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Obsidian => "Obsidian",
            Self::TokyoNight => "Tokyo Night",
            Self::Catppuccin => "Catppuccin Mocha",
            Self::Nord => "Nord Polar",
            Self::Daylight => "Daylight",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "obsidian" | "dark" | "default" => Some(Self::Obsidian),
            "tokyonight" | "tokyo-night" | "tokyo_night" | "tokyo" => Some(Self::TokyoNight),
            "catppuccin" | "mocha" => Some(Self::Catppuccin),
            "nord" => Some(Self::Nord),
            "daylight" | "light" => Some(Self::Daylight),
            _ => None,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::TokyoNight,
            2 => Self::Catppuccin,
            3 => Self::Nord,
            4 => Self::Daylight,
            _ => Self::Obsidian,
        }
    }

    pub fn polarity(self) -> Polarity {
        match self {
            Self::Daylight => Polarity::Light,
            _ => Polarity::Dark,
        }
    }

    pub fn palette(self) -> Palette {
        match self {
            Self::Obsidian => DARK_PALETTE,
            Self::TokyoNight => TOKYO_NIGHT_PALETTE,
            Self::Catppuccin => CATPPUCCIN_PALETTE,
            Self::Nord => NORD_PALETTE,
            Self::Daylight => LIGHT_PALETTE,
        }
    }

    pub fn surfaces(self) -> SurfaceTokens {
        match self {
            Self::Obsidian => OBSIDIAN_SURFACES,
            Self::TokyoNight => TOKYO_NIGHT_SURFACES,
            Self::Catppuccin => CATPPUCCIN_SURFACES,
            Self::Nord => NORD_SURFACES,
            Self::Daylight => DAYLIGHT_SURFACES,
        }
    }

    /// Signature swatch dot color representing this theme in theme strips.
    pub fn swatch(self) -> Color {
        match self {
            Self::Obsidian => Color::new(125, 207, 255, 117),
            Self::TokyoNight => Color::new(122, 162, 247, 111),
            Self::Catppuccin => Color::new(203, 166, 247, 183),
            Self::Nord => Color::new(136, 192, 208, 116),
            Self::Daylight => Color::new(245, 158, 11, 214),
        }
    }
}

/// 5-tier layered surface and chrome palette for the full-screen Ratatui TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceTokens {
    pub canvas_bg: Color,
    pub sidebar_bg: Color,
    pub card_bg: Color,
    pub elevated_bg: Color,
    pub code_bg: Color,
    pub user_bg: Color,
    pub hairline: Color,
    pub border_focus: Color,
    pub accent_secondary: Color,
    pub badge_bg: Color,
    pub keycap_bg: Color,
    pub keycap_fg: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
}

pub const OBSIDIAN_SURFACES: SurfaceTokens = SurfaceTokens {
    canvas_bg: Color::new(9, 12, 18, 232), // #090c12 deep studio void
    sidebar_bg: Color::new(14, 18, 27, 233), // #0e121b chrome rail
    card_bg: Color::new(20, 26, 38, 235),  // #141a26 elevated card
    elevated_bg: Color::new(27, 35, 52, 236), // #1b2334 modal / popover
    code_bg: Color::new(13, 17, 25, 234),  // #0d1119 recessed code well
    user_bg: Color::new(17, 25, 40, 235),  // #111928 cool user tint
    hairline: Color::new(37, 46, 66, 238), // #252e42 architectural hairline
    border_focus: Color::new(108, 140, 255, 75), // #6c8cff electric focus
    accent_secondary: Color::new(167, 139, 250, 183), // #a78bfa studio violet
    badge_bg: Color::new(24, 33, 50, 236), // #182132 quiet chip
    keycap_bg: Color::new(28, 37, 56, 237), // #1c2538 tactile keycap
    keycap_fg: Color::new(200, 214, 242, 189), // #c8d6f2 crisp key label
    text_primary: Color::new(237, 242, 252, 255), // #edf2fc warm alabaster
    text_secondary: Color::new(180, 193, 218, 250), // #b4c1da secondary copy
    text_muted: Color::new(112, 125, 152, 244), // #707d98 quiet metadata
};

pub const TOKYO_NIGHT_SURFACES: SurfaceTokens = SurfaceTokens {
    canvas_bg: Color::new(20, 22, 32, 233),           // #141620
    sidebar_bg: Color::new(26, 29, 43, 234),          // #1a1d2b
    card_bg: Color::new(33, 37, 55, 236),             // #212537
    elevated_bg: Color::new(43, 49, 73, 237),         // #2b3149
    code_bg: Color::new(23, 26, 38, 234),             // #171a26
    user_bg: Color::new(30, 36, 56, 236),             // #1e2438
    hairline: Color::new(54, 61, 89, 239),            // #363d59
    border_focus: Color::new(122, 162, 247, 111),     // #7aa2f7
    accent_secondary: Color::new(187, 154, 247, 183), // #bb9af7
    badge_bg: Color::new(38, 44, 66, 237),
    keycap_bg: Color::new(46, 53, 80, 238),
    keycap_fg: Color::new(196, 206, 248, 189),
    text_primary: Color::new(214, 222, 250, 255),
    text_secondary: Color::new(169, 177, 214, 250),
    text_muted: Color::new(112, 120, 160, 244),
};

pub const CATPPUCCIN_SURFACES: SurfaceTokens = SurfaceTokens {
    canvas_bg: Color::new(17, 17, 27, 233),   // #11111b crust
    sidebar_bg: Color::new(24, 24, 37, 234),  // #181825 mantle
    card_bg: Color::new(30, 30, 46, 235),     // #1e1e2e base
    elevated_bg: Color::new(44, 45, 64, 237), // #2c2d40 surface0+
    code_bg: Color::new(21, 21, 33, 234),
    user_bg: Color::new(34, 35, 54, 236),
    hairline: Color::new(66, 68, 88, 239),            // #424458
    border_focus: Color::new(137, 180, 250, 111),     // #89b4fa
    accent_secondary: Color::new(203, 166, 247, 183), // #cba6f7
    badge_bg: Color::new(39, 40, 58, 236),
    keycap_bg: Color::new(50, 52, 72, 237),
    keycap_fg: Color::new(205, 214, 244, 189),
    text_primary: Color::new(205, 214, 244, 255), // #cdd6f4
    text_secondary: Color::new(186, 194, 222, 250), // #bac2de
    text_muted: Color::new(124, 129, 154, 244),   // #7c819a
};

pub const NORD_SURFACES: SurfaceTokens = SurfaceTokens {
    canvas_bg: Color::new(34, 39, 49, 235),   // #222731
    sidebar_bg: Color::new(41, 46, 58, 236),  // #292e3a
    card_bg: Color::new(46, 52, 64, 236),     // #2e3440
    elevated_bg: Color::new(59, 66, 82, 238), // #3b4252
    code_bg: Color::new(37, 42, 53, 235),
    user_bg: Color::new(50, 57, 71, 237),
    hairline: Color::new(67, 76, 94, 239),            // #434c5e
    border_focus: Color::new(136, 192, 208, 116),     // #88c0d0
    accent_secondary: Color::new(180, 142, 173, 139), // #b48ead
    badge_bg: Color::new(55, 62, 77, 237),
    keycap_bg: Color::new(65, 74, 92, 239),
    keycap_fg: Color::new(229, 233, 240, 254),
    text_primary: Color::new(236, 239, 244, 255), // #eceff4
    text_secondary: Color::new(216, 222, 233, 252), // #d8dee9
    text_muted: Color::new(134, 144, 165, 245),
};

pub const DAYLIGHT_SURFACES: SurfaceTokens = SurfaceTokens {
    canvas_bg: Color::new(245, 247, 250, 255), // #f5f7fa alabaster canvas
    sidebar_bg: Color::new(236, 240, 246, 254), // #ecf0f6 studio chrome
    card_bg: Color::new(255, 255, 255, 231),   // #ffffff crisp paper card
    elevated_bg: Color::new(230, 236, 245, 253), // #e6ecf5 elevated chip/popover
    code_bg: Color::new(240, 243, 248, 254),   // #f0f3f8 recessed code well
    user_bg: Color::new(235, 243, 255, 254),   // #ebf3ff sky-tinted prompt
    hairline: Color::new(209, 217, 229, 251),  // #d1d9e5 architectural hairline
    border_focus: Color::new(37, 99, 235, 26), // #2563eb cobalt focus
    accent_secondary: Color::new(109, 40, 217, 91), // #6d28d9 royal violet
    badge_bg: Color::new(228, 235, 246, 254),
    keycap_bg: Color::new(224, 231, 242, 253),
    keycap_fg: Color::new(30, 41, 59, 236),
    text_primary: Color::new(15, 23, 42, 234), // #0f172a deep slate ink
    text_secondary: Color::new(51, 65, 85, 238), // #334155 secondary ink
    text_muted: Color::new(100, 116, 139, 244), // #64748b quiet metadata
};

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

    diff_add_fg: Color::new(21, 128, 61, 28),
    diff_add_bg: Color::new(220, 252, 231, 194),
    diff_add_emph_bg: Color::new(167, 243, 208, 151),
    diff_del_fg: Color::new(185, 28, 28, 160),
    diff_del_bg: Color::new(254, 226, 226, 224),
    diff_del_emph_bg: Color::new(252, 165, 165, 217),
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

/// Tokyo Night Storm semantic palette.
pub const TOKYO_NIGHT_PALETTE: Palette = Palette {
    accent: Color::new(122, 162, 247, 111), // #7aa2f7
    title: Color::new(212, 220, 248, 255),
    border: Color::new(86, 95, 137, 240), // #565f89
    muted: Color::new(120, 128, 168, 245),
    success: Color::new(158, 206, 106, 149), // #9ece6a
    warning: Color::new(224, 175, 104, 179), // #e0af68
    danger: Color::new(247, 118, 142, 204),  // #f7768e
    code: Color::new(224, 175, 104, 179),
    link: Color::new(125, 207, 255, 117),
    heading_h1: Color::new(122, 162, 247, 111),
    heading_h2: Color::new(187, 154, 247, 183),
    heading_h3: Color::new(125, 207, 255, 117),
    paste_fg: Color::new(224, 175, 104, 179),
    paste_bg: Color::new(36, 40, 59, 236),
    selected_fg: Color::new(212, 220, 248, 255),
    selected_bg: Color::new(46, 52, 78, 237),

    diff_add_fg: Color::new(158, 206, 106, 149),
    diff_add_bg: Color::new(26, 44, 34, 22),
    diff_add_emph_bg: Color::new(40, 74, 52, 28),
    diff_del_fg: Color::new(247, 118, 142, 204),
    diff_del_bg: Color::new(56, 28, 38, 52),
    diff_del_emph_bg: Color::new(96, 42, 58, 88),
    diff_hunk: Color::new(125, 207, 255, 117),
    diff_gutter: Color::new(86, 95, 137, 242),

    syn_keyword: Color::new(187, 154, 247, 183),
    syn_type: Color::new(42, 195, 222, 80),
    syn_string: Color::new(158, 206, 106, 149),
    syn_number: Color::new(255, 158, 100, 215),
    syn_comment: Color::new(86, 95, 137, 243),
    syn_function: Color::new(122, 162, 247, 111),
    syn_attribute: Color::new(224, 175, 104, 179),
    syn_constant: Color::new(255, 158, 100, 215),
    syn_key: Color::new(115, 218, 202, 116),
    syn_tag: Color::new(247, 118, 142, 204),
};

/// Catppuccin Mocha semantic palette.
pub const CATPPUCCIN_PALETTE: Palette = Palette {
    accent: Color::new(137, 180, 250, 111),     // #89b4fa
    title: Color::new(205, 214, 244, 255),      // #cdd6f4
    border: Color::new(88, 91, 112, 240),       // #585b70
    muted: Color::new(147, 153, 178, 245),      // #9399b2
    success: Color::new(166, 227, 161, 151),    // #a6e3a1
    warning: Color::new(249, 226, 175, 223),    // #f9e2af
    danger: Color::new(243, 139, 168, 211),     // #f38ba8
    code: Color::new(250, 179, 135, 216),       // #fab387
    link: Color::new(137, 220, 235, 117),       // #89dceb
    heading_h1: Color::new(203, 166, 247, 183), // #cba6f7
    heading_h2: Color::new(137, 180, 250, 111),
    heading_h3: Color::new(148, 226, 213, 116),
    paste_fg: Color::new(249, 226, 175, 223),
    paste_bg: Color::new(40, 41, 60, 236),
    selected_fg: Color::new(205, 214, 244, 255),
    selected_bg: Color::new(49, 50, 68, 237),

    diff_add_fg: Color::new(166, 227, 161, 151),
    diff_add_bg: Color::new(24, 43, 35, 22),
    diff_add_emph_bg: Color::new(40, 74, 56, 28),
    diff_del_fg: Color::new(243, 139, 168, 211),
    diff_del_bg: Color::new(56, 28, 40, 52),
    diff_del_emph_bg: Color::new(96, 44, 62, 88),
    diff_hunk: Color::new(137, 220, 235, 117),
    diff_gutter: Color::new(108, 112, 134, 242),

    syn_keyword: Color::new(203, 166, 247, 183),
    syn_type: Color::new(249, 226, 175, 223),
    syn_string: Color::new(166, 227, 161, 151),
    syn_number: Color::new(250, 179, 135, 216),
    syn_comment: Color::new(108, 112, 134, 243),
    syn_function: Color::new(137, 180, 250, 111),
    syn_attribute: Color::new(249, 226, 175, 223),
    syn_constant: Color::new(250, 179, 135, 216),
    syn_key: Color::new(148, 226, 213, 116),
    syn_tag: Color::new(243, 139, 168, 211),
};

/// Nord Polar semantic palette.
pub const NORD_PALETTE: Palette = Palette {
    accent: Color::new(136, 192, 208, 116), // #88c0d0
    title: Color::new(236, 239, 244, 255),  // #eceff4
    border: Color::new(76, 86, 106, 240),   // #4c566a
    muted: Color::new(144, 154, 174, 245),
    success: Color::new(163, 190, 140, 150), // #a3be8c
    warning: Color::new(235, 203, 139, 222), // #ebcb8b
    danger: Color::new(191, 97, 106, 167),   // #bf616a
    code: Color::new(208, 135, 112, 173),    // #d08770
    link: Color::new(129, 161, 193, 110),    // #81a1c1
    heading_h1: Color::new(136, 192, 208, 116),
    heading_h2: Color::new(129, 161, 193, 110),
    heading_h3: Color::new(180, 142, 173, 139),
    paste_fg: Color::new(235, 203, 139, 222),
    paste_bg: Color::new(59, 66, 82, 237),
    selected_fg: Color::new(236, 239, 244, 255),
    selected_bg: Color::new(67, 76, 94, 238),

    diff_add_fg: Color::new(163, 190, 140, 150),
    diff_add_bg: Color::new(36, 52, 46, 22),
    diff_add_emph_bg: Color::new(52, 78, 62, 28),
    diff_del_fg: Color::new(191, 97, 106, 167),
    diff_del_bg: Color::new(64, 38, 44, 52),
    diff_del_emph_bg: Color::new(98, 52, 60, 88),
    diff_hunk: Color::new(136, 192, 208, 116),
    diff_gutter: Color::new(104, 116, 138, 242),

    syn_keyword: Color::new(129, 161, 193, 110),
    syn_type: Color::new(143, 188, 187, 109),
    syn_string: Color::new(163, 190, 140, 150),
    syn_number: Color::new(180, 142, 173, 139),
    syn_comment: Color::new(97, 110, 136, 243),
    syn_function: Color::new(136, 192, 208, 116),
    syn_attribute: Color::new(235, 203, 139, 222),
    syn_constant: Color::new(208, 135, 112, 173),
    syn_key: Color::new(143, 188, 187, 109),
    syn_tag: Color::new(191, 97, 106, 167),
};

/// Active adaptive terminal theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub preset: ThemePreset,
    pub polarity: Polarity,
    pub depth: ColorDepth,
    pub palette: Palette,
}

impl Theme {
    pub const fn new(polarity: Polarity, depth: ColorDepth) -> Self {
        let (preset, palette) = match polarity {
            Polarity::Dark => (ThemePreset::Obsidian, DARK_PALETTE),
            Polarity::Light => (ThemePreset::Daylight, LIGHT_PALETTE),
        };
        Self {
            preset,
            polarity,
            depth,
            palette,
        }
    }

    pub fn from_preset(preset: ThemePreset, depth: ColorDepth) -> Self {
        Self {
            preset,
            polarity: preset.polarity(),
            depth,
            palette: preset.palette(),
        }
    }

    pub fn surfaces(self) -> SurfaceTokens {
        self.preset.surfaces()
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

    /// Detect theme preset, polarity, and color depth from the process environment.
    pub fn detect() -> Self {
        Self::from_env(|key| std::env::var(key).ok())
    }

    /// Pure environment-based detection for deterministic testing.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let preset = detect_preset(&get);
        let depth = detect_depth(&get);
        Self::from_preset(preset, depth)
    }

    pub fn fg_code(&self, color: Color) -> String {
        color.fg_sgr(self.depth)
    }

    pub fn bg_code(&self, color: Color) -> String {
        color.bg_sgr(self.depth)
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

fn detect_preset(get: &impl Fn(&str) -> Option<String>) -> ThemePreset {
    if let Some(explicit) = get("BUILDOG_THEME")
        && let Some(preset) = ThemePreset::parse(&explicit)
    {
        return preset;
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
            ThemePreset::Daylight
        } else {
            ThemePreset::Obsidian
        };
    }
    ThemePreset::Obsidian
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

static DETECTED: OnceLock<Theme> = OnceLock::new();
/// `u8::MAX` means "use environment-detected preset"; otherwise a `ThemePreset` discriminant.
static OVERRIDE_PRESET: AtomicU8 = AtomicU8::new(u8::MAX);
/// Remembers the user's preferred dark preset so `DEC 2031` Light → Dark
/// hot-swap restores `TokyoNight` / `Catppuccin` / `Nord` instead of forcing `Obsidian`.
static PREFERRED_DARK_PRESET: AtomicU8 = AtomicU8::new(ThemePreset::Obsidian as u8);
/// Tracks whether the user explicitly locked a theme via `BUILDOG_THEME` or `/theme`.
static USER_LOCKED_THEME: AtomicBool = AtomicBool::new(false);
/// Ensures the startup `OSC 11` probe runs at most once per process.
static OSC11_PROBED: AtomicBool = AtomicBool::new(false);

/// The active adaptive theme for this process (honoring live `/theme` switches
/// and `OSC 11` / `DEC 2031` OS polarity updates).
pub fn current() -> Theme {
    let base = *DETECTED.get_or_init(Theme::detect);
    let override_raw = OVERRIDE_PRESET.load(Ordering::Relaxed);
    if override_raw == u8::MAX {
        base
    } else {
        Theme::from_preset(ThemePreset::from_u8(override_raw), base.depth)
    }
}

/// Switch the live process theme preset (e.g. via `/theme catppuccin`).
pub fn set_preset(preset: ThemePreset) {
    if preset.polarity() == Polarity::Dark {
        PREFERRED_DARK_PRESET.store(preset as u8, Ordering::Relaxed);
    }
    OVERRIDE_PRESET.store(preset as u8, Ordering::Relaxed);
    USER_LOCKED_THEME.store(true, Ordering::Relaxed);
}

/// Apply an OS-reported dark/light polarity (from `OSC 11` startup luminance
/// detection or live `DEC 2031` notifications). Returns `true` when the active
/// preset changed.
///
/// Honors explicit `BUILDOG_THEME` environment lock, and when switching back to
/// dark mode restores the user's preferred dark preset (default `Obsidian`).
pub fn apply_os_polarity(polarity: Polarity) -> bool {
    if std::env::var("BUILDOG_THEME").is_ok_and(|raw| ThemePreset::parse(&raw).is_some()) {
        return false;
    }
    let next = match polarity {
        Polarity::Light => ThemePreset::Daylight,
        Polarity::Dark => ThemePreset::from_u8(PREFERRED_DARK_PRESET.load(Ordering::Relaxed)),
    };
    let prev = current_preset();
    if prev == next {
        return false;
    }
    OVERRIDE_PRESET.store(next as u8, Ordering::Relaxed);
    true
}

/// Parse an `OSC 11` background color reply (`\x1b]11;rgb:RRRR/GGGG/BBBB\x07` or
/// `ST`, or bare `11;rgb:...`) into 8-bit `(r, g, b)`.
pub fn parse_osc_11_response(raw: &str) -> Option<(u8, u8, u8)> {
    let body = raw
        .strip_prefix("\x1b]")
        .unwrap_or(raw)
        .trim_end_matches('\x07')
        .trim_end_matches("\x1b\\")
        .trim();
    let rgb_part = body.strip_prefix("11;rgb:")?;
    let mut channels = rgb_part.split('/');
    let r = parse_xcolor_channel(channels.next()?)?;
    let g = parse_xcolor_channel(channels.next()?)?;
    let b = parse_xcolor_channel(channels.next()?)?;
    if channels.next().is_some() {
        return None;
    }
    Some((r, g, b))
}

/// Scale 1-, 2-, 3-, or 4-hex-digit XParseColor channels into `0..=255`.
fn parse_xcolor_channel(hex: &str) -> Option<u8> {
    if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    let max = (1u32 << (hex.len() * 4)) - 1;
    Some(((val * 255 + max / 2) / max) as u8)
}

/// Relative luminance in `[0.0, 1.0]` using sRGB luma coefficients.
pub fn relative_luminance(r: u8, g: u8, b: u8) -> f32 {
    (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.0
}

/// Classify an `OSC 11` terminal background RGB triple as dark or light.
pub fn polarity_from_rgb(r: u8, g: u8, b: u8) -> Polarity {
    if relative_luminance(r, g, b) >= 0.5 {
        Polarity::Light
    } else {
        Polarity::Dark
    }
}

/// Parse a `DEC 2031` unsolicited color-scheme report (`CSI ? 997 ; 1 n` = Dark,
/// `CSI ? 997 ; 2 n` = Light).
pub fn parse_dec_2031_report(raw: &str) -> Option<Polarity> {
    let body = raw
        .strip_prefix("\x1b[")
        .or_else(|| raw.strip_prefix('['))
        .unwrap_or(raw);
    match body {
        "?997;1n" => Some(Polarity::Dark),
        "?997;2n" => Some(Polarity::Light),
        _ => None,
    }
}

/// Perform a single bounded 50ms `OSC 11` background luminance query when
/// entering the full-screen TUI on a real color TTY with no explicit theme
/// override. Any unrelated user keystrokes that arrive during the 50ms window
/// are pushed back via [`crate::terminal::tui::events::unread`] so nothing is lost.
pub fn probe_osc_11_if_needed() {
    use std::io::{IsTerminal, Write as _};
    use std::time::{Duration, Instant};

    if OSC11_PROBED.swap(true, Ordering::Relaxed) {
        return;
    }
    if USER_LOCKED_THEME.load(Ordering::Relaxed)
        || !colors_on()
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || std::env::var("TERM").is_ok_and(|t| t == "dumb")
        || std::env::var_os("NO_COLOR").is_some()
        || std::env::var("BUILDOG_THEME").is_ok_and(|raw| ThemePreset::parse(&raw).is_some())
        || std::env::var_os("COLORFGBG").is_some()
    {
        return;
    }

    {
        let mut out = std::io::stdout().lock();
        if out.write_all(b"\x1b]11;?\x1b\\").is_err() || out.flush().is_err() {
            return;
        }
    }

    let deadline = Instant::now() + Duration::from_millis(50);
    let mut stashed = Vec::new();
    let mut osc_buf: Option<String> = None;

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match crossterm::event::poll(remaining) {
            Ok(true) => {}
            _ => break,
        }
        let Ok(ev) = crossterm::event::read() else {
            break;
        };
        if let Some(buf) = osc_buf.as_mut() {
            match &ev {
                crossterm::event::Event::Key(k)
                    if k.kind != crossterm::event::KeyEventKind::Release =>
                {
                    let alt = k.modifiers.contains(crossterm::event::KeyModifiers::ALT);
                    let ctrl = k
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL);
                    if (alt && k.code == crossterm::event::KeyCode::Char('\\'))
                        || (ctrl && matches!(k.code, crossterm::event::KeyCode::Char('g' | 'G')))
                    {
                        if let Some((r, g, b)) = parse_osc_11_response(buf) {
                            apply_os_polarity(polarity_from_rgb(r, g, b));
                        }
                        break;
                    }
                    if let crossterm::event::KeyCode::Char(c) = k.code
                        && !ctrl
                        && !alt
                        && buf.len() < 64
                    {
                        buf.push(c);
                        continue;
                    }
                }
                _ => {}
            }
            // Unexpected event inside OSC reply: abort and keep event.
            stashed.push(ev);
            break;
        }
        // Crossterm 0.29 delivers `ESC ]` as `Alt+]`.
        if let crossterm::event::Event::Key(k) = &ev
            && k.kind != crossterm::event::KeyEventKind::Release
            && k.modifiers.contains(crossterm::event::KeyModifiers::ALT)
            && k.code == crossterm::event::KeyCode::Char(']')
        {
            osc_buf = Some(String::with_capacity(32));
            continue;
        }
        stashed.push(ev);
    }

    if !stashed.is_empty() {
        crate::terminal::tui::events::unread(stashed.into_iter());
    }
}

/// Start with the theme saved by an earlier `/theme`, unless `BUILDOG_THEME`
/// names one for this process.
pub fn start_with_saved(saved: Option<&str>) {
    let chosen =
        std::env::var("BUILDOG_THEME").is_ok_and(|name| ThemePreset::parse(&name).is_some());
    if let Some(preset) = saved.and_then(ThemePreset::parse)
        && !chosen
    {
        set_preset(preset);
    }
}

/// Active preset name for display in `/theme` and the sidebar.
pub fn current_preset() -> ThemePreset {
    current().preset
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
        // Explicit BUILDOG_THEME overrides COLORFGBG.
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "15;0"), ("BUILDOG_THEME", "light")])).polarity,
            Polarity::Light
        );
        assert_eq!(
            Theme::from_env(env(&[("COLORFGBG", "0;15"), ("BUILDOG_THEME", "dark")])).polarity,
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

    #[test]
    fn parses_osc_11_luminance_and_dec_2031_polarity_reports() {
        assert_eq!(
            parse_osc_11_response("\x1b]11;rgb:ffff/ffff/ffff\x1b\\"),
            Some((255, 255, 255))
        );
        assert_eq!(
            parse_osc_11_response("\x1b]11;rgb:0909/0c0c/1212\x07"),
            Some((9, 12, 18))
        );
        assert_eq!(
            parse_osc_11_response("11;rgb:f5/f7/fa"),
            Some((0xf5, 0xf7, 0xfa))
        );
        assert_eq!(parse_osc_11_response("11;rgb:nothex/00/00"), None);
        assert_eq!(polarity_from_rgb(245, 247, 250), Polarity::Light);
        assert_eq!(polarity_from_rgb(9, 12, 18), Polarity::Dark);

        assert_eq!(parse_dec_2031_report("\x1b[?997;1n"), Some(Polarity::Dark));
        assert_eq!(parse_dec_2031_report("\x1b[?997;2n"), Some(Polarity::Light));
        assert_eq!(parse_dec_2031_report("?997;1n"), Some(Polarity::Dark));
        assert_eq!(parse_dec_2031_report("?997;9n"), None);
    }
}
