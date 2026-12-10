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

/// Parses a Ghostty color theme file (`background`, `foreground`, `selection-background`, `palette = N=#RRGGBB`).
///
/// # Errors
/// Returns an error description if a color value is malformed or no recognized theme fields exist.
pub fn parse_ghostty_theme(content: &str) -> Result<ThemePalette, String> {
    let mut palette = ThemePalette::from_kind(ThemeKind::Dark);
    let mut saw_field = false;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let Some((key_raw, val_raw)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim();

        match key {
            "background" => {
                palette.bg = parse_hex_color(extract_value_token(val))?;
                saw_field = true;
            }
            "foreground" => {
                palette.text_primary = parse_hex_color(extract_value_token(val))?;
                saw_field = true;
            }
            "selection-background" => {
                palette.surface_hover = parse_hex_color(extract_value_token(val))?;
                saw_field = true;
            }
            "palette" => {
                let Some((slot_raw, hex_raw)) = val.split_once('=') else {
                    return Err(format!("invalid palette entry: {val}"));
                };
                let slot: u8 = slot_raw
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid palette index: {slot_raw}"))?;
                let color = parse_hex_color(extract_value_token(hex_raw))?;
                saw_field = true;
                match slot {
                    1 => palette.stall = color,
                    2 => palette.healthy = color,
                    3 => palette.pressure = color,
                    4 => palette.accent = color,
                    7 => palette.text_secondary = color,
                    8 => {
                        palette.hairline = color;
                        palette.track_empty = color;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if !saw_field {
        return Err(String::from("theme file contains no recognized color keys"));
    }
    Ok(palette)
}

fn extract_value_token(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    let stop = trimmed
        .char_indices()
        .find(|&(idx, ch)| ch.is_whitespace() || (idx > 0 && ch == '#'))
        .map_or(trimmed.len(), |(idx, _)| idx);
    trimmed.get(..stop).unwrap_or(trimmed)
}

fn parse_hex_color(raw: &str) -> Result<Color, String> {
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if hex.len() != 6 {
        return Err(format!("expected 6-digit hex color, got '{raw}'"));
    }
    let r_str = hex.get(0..2).ok_or_else(|| String::from("slice bounds"))?;
    let g_str = hex.get(2..4).ok_or_else(|| String::from("slice bounds"))?;
    let b_str = hex.get(4..6).ok_or_else(|| String::from("slice bounds"))?;

    let r = u8::from_str_radix(r_str, 16).map_err(|_| format!("invalid red hex: {raw}"))?;
    let g = u8::from_str_radix(g_str, 16).map_err(|_| format!("invalid green hex: {raw}"))?;
    let b = u8::from_str_radix(b_str, 16).map_err(|_| format!("invalid blue hex: {raw}"))?;
    Ok(Color::Rgb(r, g, b))
}
