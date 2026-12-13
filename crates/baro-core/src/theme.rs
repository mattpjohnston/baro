/// Compact 24-bit RGB color token used across TUI and native GUI palettes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    /// Constructs an [`Rgb`] triple.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Converts this color to packed `0x00RRGGBB` format for GPU styling APIs.
    #[must_use]
    pub const fn to_u32(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    const fn is_light(self) -> bool {
        let luma = (self.r as u32) * 299 + (self.g as u32) * 587 + (self.b as u32) * 114;
        luma >= 128_000
    }

    const fn nudge(self, light_delta: i16, dark_delta: i16) -> Self {
        let delta = if self.is_light() {
            light_delta
        } else {
            dark_delta
        };
        Self::new(
            nudge_channel(self.r, delta),
            nudge_channel(self.g, delta),
            nudge_channel(self.b, delta),
        )
    }
}

const fn nudge_channel(channel: u8, delta: i16) -> u8 {
    let shifted = (channel as i16) + delta;
    if shifted < 0 {
        0
    } else if shifted > 255 {
        255
    } else {
        shifted as u8
    }
}

/// Complete visual token set backing Dark Instrument, Daylight, and Ghostty palettes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaroThemeTokens {
    pub bg_canvas: Rgb,
    pub bg_rail: Rgb,
    pub bg_hover: Rgb,
    pub bg_elevated: Rgb,
    pub border_hairline: Rgb,
    pub border_strong: Rgb,
    pub text_primary: Rgb,
    pub text_secondary: Rgb,
    pub text_muted: Rgb,
    pub track_empty: Rgb,
    pub accent: Rgb,
    pub healthy: Rgb,
    pub pressure: Rgb,
    pub stall: Rgb,
}

impl BaroThemeTokens {
    /// Default cool slate-obsidian Dark Instrument tokens.
    pub const DARK: Self = Self {
        bg_canvas: Rgb::new(0x12, 0x14, 0x17),
        bg_rail: Rgb::new(0x17, 0x1A, 0x1F),
        bg_hover: Rgb::new(0x1E, 0x22, 0x29),
        bg_elevated: Rgb::new(0x15, 0x18, 0x1D),
        border_hairline: Rgb::new(0x27, 0x2C, 0x35),
        border_strong: Rgb::new(0x34, 0x3B, 0x47),
        text_primary: Rgb::new(0xE6, 0xE9, 0xEF),
        text_secondary: Rgb::new(0x8B, 0x94, 0xA3),
        text_muted: Rgb::new(0x63, 0x6C, 0x7B),
        track_empty: Rgb::new(0x2E, 0x34, 0x40),
        accent: Rgb::new(0x6E, 0x9E, 0xF2),
        healthy: Rgb::new(0x5F, 0xB3, 0x8A),
        pressure: Rgb::new(0xD9, 0x9B, 0x38),
        stall: Rgb::new(0xE0, 0x56, 0x5B),
    };

    /// Daylight high-contrast light tokens.
    pub const DAYLIGHT: Self = Self {
        bg_canvas: Rgb::new(0xF5, 0xF6, 0xF8),
        bg_rail: Rgb::new(0xEC, 0xEF, 0xF3),
        bg_hover: Rgb::new(0xE3, 0xE7, 0xEE),
        bg_elevated: Rgb::new(0xFF, 0xFF, 0xFF),
        border_hairline: Rgb::new(0xD8, 0xDE, 0xE6),
        border_strong: Rgb::new(0xC3, 0xCC, 0xD8),
        text_primary: Rgb::new(0x17, 0x1A, 0x1F),
        text_secondary: Rgb::new(0x5A, 0x64, 0x75),
        text_muted: Rgb::new(0x7A, 0x84, 0x94),
        track_empty: Rgb::new(0xDC, 0xE2, 0xEC),
        accent: Rgb::new(0x3B, 0x6F, 0xD4),
        healthy: Rgb::new(0x2E, 0x8B, 0x63),
        pressure: Rgb::new(0xB8, 0x78, 0x14),
        stall: Rgb::new(0xC7, 0x38, 0x3E),
    };
}

/// Parses a Ghostty `key = value` theme configuration into [`BaroThemeTokens`].
///
/// # Errors
/// Returns an error description when a hex color or palette index is malformed, or no known keys exist.
pub fn parse_ghostty_theme_tokens(content: &str) -> Result<BaroThemeTokens, String> {
    let mut tokens = BaroThemeTokens::DARK;
    let mut saw_field = false;
    let mut custom_bg: Option<Rgb> = None;
    let mut custom_hairline = false;
    let mut custom_secondary = false;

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
                let color = parse_hex_rgb(extract_value_token(val))?;
                tokens.bg_canvas = color;
                custom_bg = Some(color);
                saw_field = true;
            }
            "foreground" => {
                tokens.text_primary = parse_hex_rgb(extract_value_token(val))?;
                saw_field = true;
            }
            "selection-background" => {
                tokens.bg_hover = parse_hex_rgb(extract_value_token(val))?;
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
                let color = parse_hex_rgb(extract_value_token(hex_raw))?;
                saw_field = true;
                match slot {
                    1 => tokens.stall = color,
                    2 => tokens.healthy = color,
                    3 => tokens.pressure = color,
                    4 => tokens.accent = color,
                    7 => {
                        tokens.text_secondary = color;
                        custom_secondary = true;
                    }
                    8 => {
                        tokens.border_hairline = color;
                        tokens.track_empty = color;
                        tokens.border_strong = color.nudge(-18, 12);
                        custom_hairline = true;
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
    if let Some(bg) = custom_bg {
        tokens.bg_rail = bg.nudge(-8, 5);
        tokens.bg_elevated = bg.nudge(8, 3);
        if !custom_hairline {
            tokens.border_hairline = bg.nudge(-24, 18);
            tokens.border_strong = tokens.border_hairline.nudge(-18, 12);
            tokens.track_empty = bg.nudge(-20, 26);
        }
        if !custom_secondary && bg.is_light() {
            tokens.text_secondary = BaroThemeTokens::DAYLIGHT.text_secondary;
            tokens.text_muted = BaroThemeTokens::DAYLIGHT.text_muted;
        }
    }
    if custom_secondary {
        tokens.text_muted = tokens.text_secondary.nudge(26, -34);
    }

    Ok(tokens)
}

fn extract_value_token(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    let stop = trimmed
        .char_indices()
        .find(|&(idx, ch)| ch.is_whitespace() || (idx > 0 && ch == '#'))
        .map_or(trimmed.len(), |(idx, _)| idx);
    trimmed.get(..stop).unwrap_or(trimmed)
}

fn parse_hex_rgb(raw: &str) -> Result<Rgb, String> {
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
    Ok(Rgb::new(r, g, b))
}
