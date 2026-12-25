use baro_core::preferences::WindowDensity;
use baro_core::theme::{BaroThemeTokens, Rgb};
use baro_core::types::HealthState;
use clap::ValueEnum;
use gpui::{
    Hsla, Rgba, SharedString, TitlebarOptions, WindowAppearance, WindowBackgroundAppearance, point,
    px, rgb, rgba, transparent_black,
};

/// Compile-time target operating system driving native theme tokens and window chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    MacOs,
    Windows,
    Linux,
}

impl TargetOs {
    /// Operating system for this compiled binary.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

/// Host desktop light/dark appearance resolved from GPUI's window appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SystemAppearance {
    #[default]
    Dark,
    Light,
}

impl SystemAppearance {
    /// Maps GPUI's reported window appearance (including vibrant variants) to dark or light.
    #[must_use]
    pub const fn from_window_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::Light,
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::Dark,
        }
    }
}

/// Selectable GUI color modes covering OS Native auto-sync and Baro Instrument presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum GuiThemeMode {
    /// Follows host OS Dark/Light appearance with per-platform native palette and window chrome.
    #[default]
    Native,
    /// Cool slate-obsidian Dark Instrument canvas (`#121417`).
    Dark,
    /// Calibrated Daylight canvas (`#F5F6F8`).
    Daylight,
}

impl GuiThemeMode {
    /// Cycles `Native -> Dark -> Daylight -> Native`.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Native => Self::Dark,
            Self::Dark => Self::Daylight,
            Self::Daylight => Self::Native,
        }
    }

    /// Short sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Dark => "Dark",
            Self::Daylight => "Daylight",
        }
    }

    /// Resolved debug/theme identifier incorporating active OS light/dark state when `Native`.
    #[must_use]
    pub const fn resolved_tag(self, appearance: SystemAppearance) -> &'static str {
        match self {
            Self::Native => match appearance {
                SystemAppearance::Dark => "Native-Dark",
                SystemAppearance::Light => "Native-Light",
            },
            Self::Dark => "Dark",
            Self::Daylight => "Daylight",
        }
    }

    /// Calibrated [`BaroThemeTokens`] for `os` and `appearance`.
    #[must_use]
    pub const fn tokens_for(self, os: TargetOs, appearance: SystemAppearance) -> BaroThemeTokens {
        match self {
            Self::Dark => BaroThemeTokens::DARK,
            Self::Daylight => BaroThemeTokens::DAYLIGHT,
            Self::Native => native_tokens_for(os, appearance),
        }
    }
}

const fn native_tokens_for(os: TargetOs, appearance: SystemAppearance) -> BaroThemeTokens {
    match (os, appearance) {
        // macOS Dark Aqua
        (TargetOs::MacOs, SystemAppearance::Dark) => BaroThemeTokens {
            bg_canvas: Rgb::new(0x1E, 0x1E, 0x1E),
            bg_rail: Rgb::new(0x25, 0x25, 0x27),
            bg_hover: Rgb::new(0x32, 0x32, 0x36),
            bg_elevated: Rgb::new(0x28, 0x28, 0x2B),
            border_hairline: Rgb::new(0x38, 0x38, 0x3C),
            border_strong: Rgb::new(0x4C, 0x4C, 0x52),
            text_primary: Rgb::new(0xF5, 0xF5, 0xF7),
            text_secondary: Rgb::new(0xA1, 0xA1, 0xA6),
            text_muted: Rgb::new(0x6E, 0x6E, 0x73),
            track_empty: Rgb::new(0x34, 0x34, 0x38),
            accent: Rgb::new(0x0A, 0x84, 0xFF),
            healthy: Rgb::new(0x58, 0xB8, 0x86),
            pressure: Rgb::new(0xE5, 0xA2, 0x3C),
            stall: Rgb::new(0xE8, 0x5B, 0x56),
        },
        // macOS Aqua Light
        (TargetOs::MacOs, SystemAppearance::Light) => BaroThemeTokens {
            bg_canvas: Rgb::new(0xFF, 0xFF, 0xFF),
            bg_rail: Rgb::new(0xF2, 0xF2, 0xF5),
            bg_hover: Rgb::new(0xE5, 0xE5, 0xEA),
            bg_elevated: Rgb::new(0xFF, 0xFF, 0xFF),
            border_hairline: Rgb::new(0xDC, 0xDC, 0xDE),
            border_strong: Rgb::new(0xC7, 0xC7, 0xCC),
            text_primary: Rgb::new(0x1D, 0x1D, 0x1F),
            text_secondary: Rgb::new(0x51, 0x51, 0x55),
            text_muted: Rgb::new(0x86, 0x86, 0x8B),
            track_empty: Rgb::new(0xE5, 0xE5, 0xEA),
            accent: Rgb::new(0x00, 0x7A, 0xFF),
            healthy: Rgb::new(0x2B, 0x8A, 0x5E),
            pressure: Rgb::new(0xB8, 0x78, 0x14),
            stall: Rgb::new(0xD1, 0x38, 0x34),
        },
        // Windows 11 Fluent Dark
        (TargetOs::Windows, SystemAppearance::Dark) => BaroThemeTokens {
            bg_canvas: Rgb::new(0x20, 0x20, 0x20),
            bg_rail: Rgb::new(0x1C, 0x1C, 0x1C),
            bg_hover: Rgb::new(0x2D, 0x2D, 0x2D),
            bg_elevated: Rgb::new(0x2C, 0x2C, 0x2C),
            border_hairline: Rgb::new(0x35, 0x35, 0x35),
            border_strong: Rgb::new(0x47, 0x47, 0x47),
            text_primary: Rgb::new(0xF3, 0xF3, 0xF3),
            text_secondary: Rgb::new(0xA6, 0xA6, 0xA6),
            text_muted: Rgb::new(0x7A, 0x7A, 0x7A),
            track_empty: Rgb::new(0x38, 0x38, 0x38),
            accent: Rgb::new(0x60, 0xCD, 0xFF),
            healthy: Rgb::new(0x58, 0xB8, 0x86),
            pressure: Rgb::new(0xE5, 0xA2, 0x3C),
            stall: Rgb::new(0xE8, 0x5B, 0x56),
        },
        // Windows 11 Fluent Light
        (TargetOs::Windows, SystemAppearance::Light) => BaroThemeTokens {
            bg_canvas: Rgb::new(0xF9, 0xF9, 0xF9),
            bg_rail: Rgb::new(0xF3, 0xF3, 0xF3),
            bg_hover: Rgb::new(0xE9, 0xE9, 0xE9),
            bg_elevated: Rgb::new(0xFF, 0xFF, 0xFF),
            border_hairline: Rgb::new(0xE2, 0xE2, 0xE2),
            border_strong: Rgb::new(0xCC, 0xCC, 0xCC),
            text_primary: Rgb::new(0x1A, 0x1A, 0x1A),
            text_secondary: Rgb::new(0x5C, 0x5C, 0x5C),
            text_muted: Rgb::new(0x78, 0x78, 0x78),
            track_empty: Rgb::new(0xE5, 0xE5, 0xE5),
            accent: Rgb::new(0x00, 0x67, 0xC0),
            healthy: Rgb::new(0x2B, 0x8A, 0x5E),
            pressure: Rgb::new(0xB8, 0x78, 0x14),
            stall: Rgb::new(0xC7, 0x38, 0x3E),
        },
        // Linux Adwaita Dark
        (TargetOs::Linux, SystemAppearance::Dark) => BaroThemeTokens {
            bg_canvas: Rgb::new(0x1E, 0x1E, 0x22),
            bg_rail: Rgb::new(0x25, 0x25, 0x2A),
            bg_hover: Rgb::new(0x30, 0x30, 0x36),
            bg_elevated: Rgb::new(0x2B, 0x2B, 0x30),
            border_hairline: Rgb::new(0x37, 0x37, 0x3E),
            border_strong: Rgb::new(0x4A, 0x4A, 0x54),
            text_primary: Rgb::new(0xF2, 0xF2, 0xF5),
            text_secondary: Rgb::new(0xA3, 0xA3, 0xAE),
            text_muted: Rgb::new(0x74, 0x74, 0x80),
            track_empty: Rgb::new(0x36, 0x36, 0x3E),
            accent: Rgb::new(0x78, 0xAE, 0xED),
            healthy: Rgb::new(0x58, 0xB8, 0x86),
            pressure: Rgb::new(0xE5, 0xA2, 0x3C),
            stall: Rgb::new(0xE8, 0x5B, 0x56),
        },
        // Linux Adwaita Light
        (TargetOs::Linux, SystemAppearance::Light) => BaroThemeTokens {
            bg_canvas: Rgb::new(0xFA, 0xFA, 0xFA),
            bg_rail: Rgb::new(0xEF, 0xEF, 0xF2),
            bg_hover: Rgb::new(0xE4, 0xE4, 0xE8),
            bg_elevated: Rgb::new(0xFF, 0xFF, 0xFF),
            border_hairline: Rgb::new(0xD9, 0xD9, 0xDF),
            border_strong: Rgb::new(0xC2, 0xC2, 0xCA),
            text_primary: Rgb::new(0x1F, 0x1F, 0x24),
            text_secondary: Rgb::new(0x57, 0x57, 0x62),
            text_muted: Rgb::new(0x7A, 0x7A, 0x86),
            track_empty: Rgb::new(0xDF, 0xDF, 0xE6),
            accent: Rgb::new(0x35, 0x84, 0xE4),
            healthy: Rgb::new(0x2B, 0x8A, 0x5E),
            pressure: Rgb::new(0xB8, 0x78, 0x14),
            stall: Rgb::new(0xC7, 0x38, 0x3E),
        },
    }
}

/// Platform-native window backdrop, titlebar geometry, and control corner radii.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlatformChrome {
    pub window_background: WindowBackgroundAppearance,
    pub rail_alpha: f32,
    pub toolbar_height_px: f32,
    pub toolbar_leading_inset_px: f32,
    pub unified_titlebar: bool,
    pub control_radius_px: f32,
    pub row_radius_px: f32,
    pub modal_radius_px: f32,
    pub hud_radius_px: f32,
    pub fluent_active_indicator: bool,
}

impl PlatformChrome {
    /// Resolves window chrome geometry and backdrop material for `os`, `mode`, Ghostty override, and Mica support.
    #[must_use]
    pub const fn for_mode(
        os: TargetOs,
        mode: GuiThemeMode,
        has_custom_tokens: bool,
        windows_mica_supported: bool,
    ) -> Self {
        let native_active = matches!(mode, GuiThemeMode::Native) && !has_custom_tokens;
        if native_active {
            return match os {
                TargetOs::MacOs => Self {
                    window_background: WindowBackgroundAppearance::Blurred,
                    rail_alpha: 0.92,
                    toolbar_height_px: 38.0,
                    toolbar_leading_inset_px: 78.0,
                    unified_titlebar: true,
                    control_radius_px: 6.0,
                    row_radius_px: 6.0,
                    modal_radius_px: 12.0,
                    hud_radius_px: 10.0,
                    fluent_active_indicator: false,
                },
                TargetOs::Windows => Self {
                    window_background: if windows_mica_supported {
                        WindowBackgroundAppearance::MicaBackdrop
                    } else {
                        WindowBackgroundAppearance::Opaque
                    },
                    rail_alpha: if windows_mica_supported { 0.85 } else { 1.0 },
                    toolbar_height_px: 36.0,
                    toolbar_leading_inset_px: 0.0,
                    unified_titlebar: false,
                    control_radius_px: 4.0,
                    row_radius_px: 4.0,
                    modal_radius_px: 8.0,
                    hud_radius_px: 8.0,
                    fluent_active_indicator: true,
                },
                TargetOs::Linux => Self {
                    window_background: WindowBackgroundAppearance::Opaque,
                    rail_alpha: 1.0,
                    toolbar_height_px: 36.0,
                    toolbar_leading_inset_px: 0.0,
                    unified_titlebar: false,
                    control_radius_px: 6.0,
                    row_radius_px: 6.0,
                    modal_radius_px: 10.0,
                    hud_radius_px: 8.0,
                    fluent_active_indicator: false,
                },
            };
        }

        match os {
            TargetOs::MacOs => Self {
                window_background: WindowBackgroundAppearance::Opaque,
                rail_alpha: 1.0,
                toolbar_height_px: 38.0,
                toolbar_leading_inset_px: 78.0,
                unified_titlebar: true,
                control_radius_px: 6.0,
                row_radius_px: 6.0,
                modal_radius_px: 10.0,
                hud_radius_px: 8.0,
                fluent_active_indicator: false,
            },
            TargetOs::Windows => Self {
                window_background: WindowBackgroundAppearance::Opaque,
                rail_alpha: 1.0,
                toolbar_height_px: 36.0,
                toolbar_leading_inset_px: 0.0,
                unified_titlebar: false,
                control_radius_px: 4.0,
                row_radius_px: 4.0,
                modal_radius_px: 8.0,
                hud_radius_px: 8.0,
                fluent_active_indicator: false,
            },
            TargetOs::Linux => Self {
                window_background: WindowBackgroundAppearance::Opaque,
                rail_alpha: 1.0,
                toolbar_height_px: 36.0,
                toolbar_leading_inset_px: 0.0,
                unified_titlebar: false,
                control_radius_px: 5.0,
                row_radius_px: 5.0,
                modal_radius_px: 8.0,
                hud_radius_px: 8.0,
                fluent_active_indicator: false,
            },
        }
    }
}

/// Native GPUI [`TitlebarOptions`] for the main Baro window on `os`.
///
/// Windows and Linux keep `appears_transparent: false` so native caption frames and snap controls stay intact.
#[must_use]
pub fn main_window_titlebar_options(os: TargetOs) -> TitlebarOptions {
    match os {
        TargetOs::MacOs => TitlebarOptions {
            title: Some(SharedString::from("Baro")),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.0), px(12.0))),
        },
        TargetOs::Windows | TargetOs::Linux => TitlebarOptions {
            title: Some(SharedString::from("Baro")),
            appears_transparent: false,
            traffic_light_position: None,
        },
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
    /// Converts from the shared core [`WindowDensity`] value.
    #[must_use]
    pub const fn from_window_density(density: WindowDensity) -> Self {
        match density {
            WindowDensity::Comfortable => Self::Comfortable,
            WindowDensity::Compact => Self::Compact,
        }
    }

    /// Converts to the shared core [`WindowDensity`] value.
    #[must_use]
    pub const fn to_window_density(self) -> WindowDensity {
        match self {
            Self::Comfortable => WindowDensity::Comfortable,
            Self::Compact => WindowDensity::Compact,
        }
    }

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
    pub bg_window: Hsla,
    pub bg_rail: Hsla,
    pub bg_rail_surface: Hsla,
    pub bg_hover: Hsla,
    pub bg_elevated: Hsla,
    pub backdrop_scrim: Hsla,
    pub border_hairline: Hsla,
    pub border_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub track_empty: Hsla,
    pub accent: Hsla,
    pub accent_text: Hsla,
    pub accent_soft: Hsla,
    pub healthy: Hsla,
    pub pressure: Hsla,
    pub pressure_bg: Hsla,
    pub stall: Hsla,
    pub stall_bg: Hsla,
}

fn srgb_channel_linear(channel: u8) -> f64 {
    let normalized = f64::from(channel) / 255.0;
    if normalized <= 0.040_45 {
        normalized / 12.92
    } else {
        ((normalized + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(color: Rgb) -> f64 {
    0.2126 * srgb_channel_linear(color.r)
        + 0.7152 * srgb_channel_linear(color.g)
        + 0.0722 * srgb_channel_linear(color.b)
}

/// WCAG 2.x relative luminance contrast ratio (`1.0..=21.0`) between two sRGB colors.
#[must_use]
pub fn wcag_contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let lum_a = relative_luminance(a);
    let lum_b = relative_luminance(b);
    let (hi, lo) = if lum_a >= lum_b {
        (lum_a, lum_b)
    } else {
        (lum_b, lum_a)
    };
    (hi + 0.05) / (lo + 0.05)
}

fn blend_rgb(from: Rgb, to: Rgb, num: u16, den: u16) -> Rgb {
    let keep = den.saturating_sub(num);
    let mix = |a: u8, b: u8| -> u8 {
        let value = (u16::from(a) * keep + u16::from(b) * num + den / 2) / den;
        u8::try_from(value.min(255)).unwrap_or(255)
    };
    Rgb::new(mix(from.r, to.r), mix(from.g, to.g), mix(from.b, to.b))
}

fn backdrop_bleed_pct(chrome: PlatformChrome) -> u16 {
    if matches!(chrome.window_background, WindowBackgroundAppearance::Opaque)
        || chrome.rail_alpha >= 1.0
    {
        return 0;
    }
    let target = ((1.0 - chrome.rail_alpha.clamp(0.0, 1.0)) * 100.0).round();
    (0_u16..=100)
        .find(|&pct| f32::from(pct) >= target)
        .unwrap_or(100)
}

/// Returns a small-text accent color meeting WCAG AA (`>= 4.6:1`) against `tokens.bg_rail`,
/// `tokens.bg_canvas`, their 14% `accent_soft` tinted surfaces, and worst-case translucent
/// `rail_alpha` compositing when the window uses a non-opaque backdrop.
#[must_use]
pub fn accent_text_rgb(tokens: &BaroThemeTokens, chrome: PlatformChrome) -> Rgb {
    const MIN_TEXT_CONTRAST: f64 = 4.6;
    let soft_rail = blend_rgb(tokens.bg_rail, tokens.accent, 14, 100);
    let soft_canvas = blend_rgb(tokens.bg_canvas, tokens.accent, 14, 100);
    let bleed = backdrop_bleed_pct(chrome);
    let worst_backdrop = if tokens.bg_rail.is_light() {
        Rgb::new(0x00, 0x00, 0x00)
    } else {
        Rgb::new(0xFF, 0xFF, 0xFF)
    };
    let composited_rail = blend_rgb(tokens.bg_rail, worst_backdrop, bleed, 100);
    let soft_composited_rail = blend_rgb(composited_rail, tokens.accent, 14, 100);
    let meets_all = |fg: Rgb| {
        [
            tokens.bg_rail,
            tokens.bg_canvas,
            soft_rail,
            soft_canvas,
            composited_rail,
            soft_composited_rail,
        ]
        .into_iter()
        .all(|bg| wcag_contrast_ratio(fg, bg) >= MIN_TEXT_CONTRAST)
    };
    if meets_all(tokens.accent) {
        return tokens.accent;
    }
    for step in 1..=32 {
        let candidate = blend_rgb(tokens.accent, worst_backdrop, step, 32);
        if meets_all(candidate) {
            return candidate;
        }
    }
    worst_backdrop
}

impl GuiPalette {
    pub(crate) fn high_contrast(self) -> Self {
        let light = self.bg_canvas.l > 0.5;
        let pair = |day, night| Hsla::from(rgb(if light { day } else { night }));
        let ink = pair(0, 0xff_ff_ff);
        let paper = pair(0xff_ff_ff, 0);
        let accent = pair(0x00_2b_88, 0x80_db_ff);
        Self {
            bg_canvas: paper,
            bg_window: paper,
            bg_rail: paper,
            bg_rail_surface: paper,
            bg_elevated: paper,
            bg_hover: pair(0xe2_ea_ff, 0x26_31_43),
            text_primary: ink,
            text_secondary: ink,
            text_muted: ink,
            border_hairline: pair(0x62_62_62, 0xa0_a0_a0),
            border_strong: ink,
            track_empty: pair(0xb0_b0_b0, 0x55_55_55),
            accent,
            accent_text: accent,
            accent_soft: pair(0xc6_da_ff, 0x18_3c_56),
            healthy: ink,
            pressure: pair(0x70_36_00, 0xff_cd_68),
            stall: pair(0x96_00_1c, 0xff_99_99),
            ..self
        }
    }

    /// Converts shared [`BaroThemeTokens`] and [`PlatformChrome`] into GPUI [`Hsla`] colors.
    #[must_use]
    pub fn from_tokens_with_chrome(tokens: &BaroThemeTokens, chrome: PlatformChrome) -> Self {
        let accent: Rgba = rgb(tokens.accent.to_u32());
        let accent_text: Rgba = rgb(accent_text_rgb(tokens, chrome).to_u32());
        let pressure: Rgba = rgb(tokens.pressure.to_u32());
        let stall: Rgba = rgb(tokens.stall.to_u32());
        let bg_canvas: Hsla = rgb(tokens.bg_canvas.to_u32()).into();
        let bg_rail: Hsla = rgb(tokens.bg_rail.to_u32()).into();
        let transparent_window =
            !matches!(chrome.window_background, WindowBackgroundAppearance::Opaque);
        let bg_window = if transparent_window {
            transparent_black()
        } else {
            bg_canvas
        };
        let bg_rail_surface = if transparent_window {
            bg_rail.opacity(chrome.rail_alpha)
        } else {
            bg_rail
        };
        let backdrop_scrim = if tokens.bg_canvas.is_light() {
            rgba(0x0000_0038).into()
        } else {
            rgba(0x080A_0C90).into()
        };

        Self {
            bg_canvas,
            bg_window,
            bg_rail,
            bg_rail_surface,
            bg_hover: rgb(tokens.bg_hover.to_u32()).into(),
            bg_elevated: rgb(tokens.bg_elevated.to_u32()).into(),
            backdrop_scrim,
            border_hairline: rgb(tokens.border_hairline.to_u32()).into(),
            border_strong: rgb(tokens.border_strong.to_u32()).into(),
            text_primary: rgb(tokens.text_primary.to_u32()).into(),
            text_secondary: rgb(tokens.text_secondary.to_u32()).into(),
            text_muted: rgb(tokens.text_muted.to_u32()).into(),
            track_empty: rgb(tokens.track_empty.to_u32()).into(),
            accent: accent.into(),
            accent_text: accent_text.into(),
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
            HealthState::Notice => self.text_secondary,
            HealthState::Pressured => self.pressure,
            HealthState::Stalled => self.stall,
        }
    }

    /// Returns workspace dimming opacity (`0.80`) while unfocused and no host is constrained.
    #[must_use]
    pub const fn inactive_opacity(window_active: bool, worst_health: HealthState) -> f32 {
        if !window_active && matches!(worst_health, HealthState::Healthy | HealthState::Notice) {
            0.80
        } else {
            1.0
        }
    }
}
