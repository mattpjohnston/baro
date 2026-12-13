use baro_core::theme::BaroThemeTokens;
use baro_core::types::HealthState;
use clap::ValueEnum;
use gpui::{Hsla, Rgba, rgb};

/// Selectable GUI color modes matching Baro's Dark Instrument and Daylight tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum GuiThemeMode {
    /// Cool slate-obsidian Dark Instrument canvas (`#121417`).
    #[default]
    Dark,
    /// Calibrated Daylight canvas (`#F5F6F8`).
    Daylight,
}

impl GuiThemeMode {
    /// Toggles between Dark Instrument and Daylight modes.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Daylight,
            Self::Daylight => Self::Dark,
        }
    }

    /// Short sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Daylight => "Daylight",
        }
    }

    /// Shared theme tokens corresponding to this mode.
    #[must_use]
    pub const fn tokens(self) -> BaroThemeTokens {
        match self {
            Self::Dark => BaroThemeTokens::DARK,
            Self::Daylight => BaroThemeTokens::DAYLIGHT,
        }
    }
}

/// Workspace spacing density preset (`comfortable` vs. `compact`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

impl Density {
    /// Toggles between comfortable and compact layout spacing.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Comfortable => Self::Compact,
            Self::Compact => Self::Comfortable,
        }
    }

    /// Short sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "Comfortable",
            Self::Compact => "Compact",
        }
    }

    /// Concrete pixel metrics for this density mode.
    #[must_use]
    pub const fn metrics(self) -> DensityMetrics {
        match self {
            Self::Comfortable => DensityMetrics {
                row_height_px: 28.0,
                section_pad_x: 16.0,
                section_pad_y: 12.0,
                rail_width_px: 216.0,
                inspector_width_px: 312.0,
                ribbon_track_height_px: 20.0,
            },
            Self::Compact => DensityMetrics {
                row_height_px: 22.0,
                section_pad_x: 12.0,
                section_pad_y: 8.0,
                rail_width_px: 188.0,
                inspector_width_px: 280.0,
                ribbon_track_height_px: 16.0,
            },
        }
    }
}

/// Resolved pixel spacing tokens derived from [`Density`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DensityMetrics {
    pub row_height_px: f32,
    pub section_pad_x: f32,
    pub section_pad_y: f32,
    pub rail_width_px: f32,
    pub inspector_width_px: f32,
    pub ribbon_track_height_px: f32,
}

/// Resolved GPUI `Hsla` color tokens for desktop rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GuiPalette {
    pub bg_canvas: Hsla,
    pub bg_rail: Hsla,
    pub bg_hover: Hsla,
    pub bg_elevated: Hsla,
    pub border_hairline: Hsla,
    pub border_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub track_empty: Hsla,
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub healthy: Hsla,
    pub pressure: Hsla,
    pub pressure_bg: Hsla,
    pub stall: Hsla,
    pub stall_bg: Hsla,
}

impl GuiPalette {
    /// Converts shared [`BaroThemeTokens`] into GPUI [`Hsla`] colors.
    #[must_use]
    pub fn from_tokens(tokens: &BaroThemeTokens) -> Self {
        let accent: Rgba = rgb(tokens.accent.to_u32());
        let pressure: Rgba = rgb(tokens.pressure.to_u32());
        let stall: Rgba = rgb(tokens.stall.to_u32());
        Self {
            bg_canvas: rgb(tokens.bg_canvas.to_u32()).into(),
            bg_rail: rgb(tokens.bg_rail.to_u32()).into(),
            bg_hover: rgb(tokens.bg_hover.to_u32()).into(),
            bg_elevated: rgb(tokens.bg_elevated.to_u32()).into(),
            border_hairline: rgb(tokens.border_hairline.to_u32()).into(),
            border_strong: rgb(tokens.border_strong.to_u32()).into(),
            text_primary: rgb(tokens.text_primary.to_u32()).into(),
            text_secondary: rgb(tokens.text_secondary.to_u32()).into(),
            text_muted: rgb(tokens.text_muted.to_u32()).into(),
            track_empty: rgb(tokens.track_empty.to_u32()).into(),
            accent: accent.into(),
            accent_soft: accent.opacity(0.14).into(),
            healthy: rgb(tokens.healthy.to_u32()).into(),
            pressure: pressure.into(),
            pressure_bg: pressure.opacity(0.12).into(),
            stall: stall.into(),
            stall_bg: stall.opacity(0.13).into(),
        }
    }

    /// Maps a [`HealthState`] to its calm or semantic color.
    #[must_use]
    pub const fn status_color(&self, state: HealthState) -> Hsla {
        match state {
            HealthState::Healthy => self.healthy,
            HealthState::Pressured => self.pressure,
            HealthState::Stalled => self.stall,
        }
    }

    /// Returns workspace dimming opacity (`0.80`) only while unfocused and every host is healthy.
    #[must_use]
    pub const fn inactive_opacity(window_active: bool, worst_health: HealthState) -> f32 {
        if !window_active && matches!(worst_health, HealthState::Healthy) {
            0.80
        } else {
            1.0
        }
    }
}
