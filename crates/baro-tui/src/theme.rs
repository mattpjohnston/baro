use clap::ValueEnum;
use ratatui::style::Color;

/// Selectable terminal theme modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ThemeKind {
    /// Uses the host terminal's foreground/background and ANSI slots (default for Ghostty/Rex).
    #[default]
    Inherit,
    /// Dark instrument truecolor palette (`#121417` canvas).
    Dark,
    /// Daylight truecolor palette (`#F5F6F8` canvas).
    Daylight,
}

/// Resolved Ratatui colors for rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub bg: Color,
    pub surface_hover: Color,
    pub hairline: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub track_empty: Color,
    pub accent: Color,
    pub healthy: Color,
    pub pressure: Color,
    pub stall: Color,
}

impl ThemePalette {
    /// Builds the concrete color palette for a [`ThemeKind`].
    #[must_use]
    pub const fn from_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Inherit => Self {
                bg: Color::Reset,
                surface_hover: Color::DarkGray,
                hairline: Color::DarkGray,
                text_primary: Color::Reset,
                text_secondary: Color::Gray,
                track_empty: Color::DarkGray,
                accent: Color::Blue,
                healthy: Color::Green,
                pressure: Color::Yellow,
                stall: Color::Red,
            },
            ThemeKind::Dark => Self {
                bg: Color::Rgb(18, 20, 23),
                surface_hover: Color::Rgb(30, 34, 41),
                hairline: Color::Rgb(39, 44, 53),
                text_primary: Color::Rgb(230, 233, 239),
                text_secondary: Color::Rgb(139, 148, 163),
                track_empty: Color::Rgb(46, 52, 64),
                accent: Color::Rgb(110, 158, 242),
                healthy: Color::Rgb(95, 179, 138),
                pressure: Color::Rgb(217, 155, 56),
                stall: Color::Rgb(224, 86, 91),
            },
            ThemeKind::Daylight => Self {
                bg: Color::Rgb(245, 246, 248),
                surface_hover: Color::Rgb(227, 231, 238),
                hairline: Color::Rgb(216, 222, 230),
                text_primary: Color::Rgb(23, 26, 31),
                text_secondary: Color::Rgb(90, 100, 117),
                track_empty: Color::Rgb(220, 226, 236),
                accent: Color::Rgb(59, 111, 212),
                healthy: Color::Rgb(46, 139, 99),
                pressure: Color::Rgb(184, 120, 20),
                stall: Color::Rgb(199, 56, 62),
            },
        }
    }
}
