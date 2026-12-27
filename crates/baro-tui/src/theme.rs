use baro_core::preferences::TerminalColors;
use baro_core::theme::{BaroThemeTokens, Rgb, parse_ghostty_theme_tokens};
use clap::ValueEnum;
use ratatui::style::Color;

/// Selectable terminal theme modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ThemeKind {
    /// Uses the host terminal's foreground/background and ANSI slots.
    #[default]
    Inherit,
    /// Dark instrument truecolor palette (`#121417` canvas).
    Dark,
    /// Daylight truecolor palette (`#F5F6F8` canvas).
    Daylight,
}

impl From<TerminalColors> for ThemeKind {
    fn from(colors: TerminalColors) -> Self {
        match colors {
            TerminalColors::Inherit => Self::Inherit,
            TerminalColors::Dark => Self::Dark,
            TerminalColors::Daylight => Self::Daylight,
        }
    }
}

impl From<ThemeKind> for TerminalColors {
    fn from(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Inherit => Self::Inherit,
            ThemeKind::Dark => Self::Dark,
            ThemeKind::Daylight => Self::Daylight,
        }
    }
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
            ThemeKind::Dark => Self::from_tokens(&BaroThemeTokens::DARK),
            ThemeKind::Daylight => Self::from_tokens(&BaroThemeTokens::DAYLIGHT),
        }
    }

    const fn from_tokens(tokens: &BaroThemeTokens) -> Self {
        Self {
            bg: rgb_to_ratatui(tokens.bg_canvas),
            surface_hover: rgb_to_ratatui(tokens.bg_hover),
            hairline: rgb_to_ratatui(tokens.border_hairline),
            text_primary: rgb_to_ratatui(tokens.text_primary),
            text_secondary: rgb_to_ratatui(tokens.text_secondary),
            track_empty: rgb_to_ratatui(tokens.track_empty),
            accent: rgb_to_ratatui(tokens.accent),
            healthy: rgb_to_ratatui(tokens.healthy),
            pressure: rgb_to_ratatui(tokens.pressure),
            stall: rgb_to_ratatui(tokens.stall),
        }
    }
}

const fn rgb_to_ratatui(c: Rgb) -> Color {
    Color::Rgb(c.r, c.g, c.b)
}

/// Parses a Ghostty color theme file (`background`, `foreground`, `selection-background`, `palette = N=#RRGGBB`).
///
/// # Errors
/// Returns an error description if a color value is malformed or no recognized theme fields exist.
pub fn parse_ghostty_theme(content: &str) -> Result<ThemePalette, String> {
    parse_ghostty_theme_tokens(content).map(|tokens| ThemePalette::from_tokens(&tokens))
}

/// Reads and parses a bounded Ghostty theme file into a [`ThemePalette`].
///
/// # Errors
/// Returns an error description if reading fails, the file exceeds `64 KiB`, or colors are invalid.
pub fn load_ghostty_theme_file(path: &std::path::Path) -> Result<ThemePalette, String> {
    baro_core::theme::load_ghostty_theme_file(path).map(|tokens| ThemePalette::from_tokens(&tokens))
}
