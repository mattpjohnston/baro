//! Local desktop personalisation: motion style, cursor trail, theme slots, density and chrome glass.
//!
//! Preferences are a GUI-only concern, so they live beside the window in a small `key=value` file
//! rather than in daemon settings shared with the TUI and CLI.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::theme::{Density, GuiThemeMode, SystemAppearance};

gpui::actions!(
    baro_preferences,
    [
        /// Opens the local appearance and motion panel.
        OpenPreferences
    ]
);

/// Whether the desktop or `BARO_REDUCE_MOTION` requests reduced motion.
#[must_use]
pub fn system_reduce_motion() -> bool {
    refresh_reduce_motion(false)
}

pub(crate) fn refresh_reduce_motion(previous: bool) -> bool {
    std::env::var_os("BARO_REDUCE_MOTION").is_some_and(|v| v != "0")
        || crate::overlay_sys::prefers_reduced_motion(previous)
}

/// How much the interface animates selection, rail, inspector and cursor feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MotionStyle {
    #[default]
    Snappy,
    Natural,
    Off,
}

impl MotionStyle {
    pub const ALL: [Self; 3] = [Self::Snappy, Self::Natural, Self::Off];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Snappy => "Snappy",
            Self::Natural => "Natural",
            Self::Off => "Off",
        }
    }

    /// Transition length, or `None` when motion is off or the OS asks for reduced motion.
    #[must_use]
    pub const fn duration(self, reduce_motion: bool) -> Option<Duration> {
        if reduce_motion {
            return None;
        }
        match self {
            Self::Snappy => Some(Duration::from_millis(155)),
            Self::Natural => Some(Duration::from_millis(340)),
            Self::Off => None,
        }
    }
}

/// Shape of the transient mark left by the history cursor while scrubbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorEffect {
    /// A short directional fade trailing the cursor.
    #[default]
    Wake,
    /// An expanding ring at the selected sample.
    Ripple,
}

impl CursorEffect {
    pub const ALL: [Self; 2] = [Self::Wake, Self::Ripple];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Wake => "Wake",
            Self::Ripple => "Ripple",
        }
    }
}

/// Which polarity the window uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppearanceChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceChoice {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    #[must_use]
    pub const fn resolve(self, system: SystemAppearance) -> SystemAppearance {
        match self {
            Self::System => system,
            Self::Light => SystemAppearance::Light,
            Self::Dark => SystemAppearance::Dark,
        }
    }
}

/// Palette used whenever the window is light.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LightTheme {
    /// The platform's own light palette.
    #[default]
    Native,
    /// Baro's calibrated daylight canvas.
    Daylight,
}

impl LightTheme {
    pub const ALL: [Self; 2] = [Self::Native, Self::Daylight];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Daylight => "Daylight",
        }
    }
}

/// Palette used whenever the window is dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DarkTheme {
    /// The platform's own dark palette.
    #[default]
    Native,
    /// Baro's slate instrument canvas.
    Instrument,
}

impl DarkTheme {
    pub const ALL: [Self; 2] = [Self::Native, Self::Instrument];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Instrument => "Instrument",
        }
    }
}

/// Everything a person can personalise about the desktop window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Personalization {
    pub motion: MotionStyle,
    pub cursor_trail: bool,
    pub cursor_effect: CursorEffect,
    pub appearance: AppearanceChoice,
    pub light_theme: LightTheme,
    pub dark_theme: DarkTheme,
    pub density: Density,
    /// Translucent chrome where the platform offers a backdrop material; opaque otherwise.
    pub glass: bool,
}

impl Default for Personalization {
    fn default() -> Self {
        Self {
            motion: MotionStyle::Snappy,
            cursor_trail: true,
            cursor_effect: CursorEffect::Wake,
            appearance: AppearanceChoice::System,
            light_theme: LightTheme::Native,
            dark_theme: DarkTheme::Native,
            density: Density::Comfortable,
            glass: true,
        }
    }
}

/// Theme mode and polarity the window should render with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTheme {
    pub mode: GuiThemeMode,
    pub appearance: SystemAppearance,
}

impl Personalization {
    pub fn choose_theme(&mut self, mode: GuiThemeMode) {
        match mode {
            GuiThemeMode::Native => {
                self.appearance = AppearanceChoice::System;
                self.dark_theme = DarkTheme::Native;
                self.light_theme = LightTheme::Native;
            }
            GuiThemeMode::Daylight => {
                self.appearance = AppearanceChoice::Light;
                self.light_theme = LightTheme::Daylight;
            }
            GuiThemeMode::Dark => {
                self.appearance = AppearanceChoice::Dark;
                self.dark_theme = DarkTheme::Instrument;
            }
        }
    }

    /// Picks the palette for the polarity in force, so light and dark choices stay independent.
    #[must_use]
    pub const fn resolve_theme(&self, system: SystemAppearance) -> ResolvedTheme {
        let appearance = self.appearance.resolve(system);
        let mode = match appearance {
            SystemAppearance::Light => match self.light_theme {
                LightTheme::Native => GuiThemeMode::Native,
                LightTheme::Daylight => GuiThemeMode::Daylight,
            },
            SystemAppearance::Dark => match self.dark_theme {
                DarkTheme::Native => GuiThemeMode::Native,
                DarkTheme::Instrument => GuiThemeMode::Dark,
            },
        };
        ResolvedTheme { mode, appearance }
    }

    /// Duration for UI transitions under these preferences.
    #[must_use]
    pub const fn transition(&self, reduce_motion: bool) -> Option<Duration> {
        self.motion.duration(reduce_motion)
    }

    /// Duration for the cursor trail, or `None` when the trail or motion is off.
    #[must_use]
    pub const fn trail(&self, reduce_motion: bool) -> Option<Duration> {
        if !self.cursor_trail {
            return None;
        }
        self.motion.duration(reduce_motion)
    }

    /// Serialises to the local preferences file format.
    #[must_use]
    pub fn to_text(&self) -> String {
        format!(
            "motion={}\ncursor_trail={}\ncursor_effect={}\nappearance={}\nlight_theme={}\ndark_theme={}\ndensity={}\nglass={}\n",
            self.motion.label(),
            self.cursor_trail,
            self.cursor_effect.label(),
            self.appearance.label(),
            self.light_theme.label(),
            self.dark_theme.label(),
            self.density.label(),
            self.glass,
        )
    }

    /// Parses the preferences file; unknown keys and bad values keep their defaults.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        fn pick<T: Copy>(all: &[T], label: fn(T) -> &'static str, value: &str, fallback: T) -> T {
            all.iter()
                .copied()
                .find(|v| label(*v) == value)
                .unwrap_or(fallback)
        }
        let mut out = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "motion" => {
                    out.motion = pick(&MotionStyle::ALL, MotionStyle::label, value, out.motion);
                }
                "cursor_trail" => out.cursor_trail = value.parse().unwrap_or(out.cursor_trail),
                "cursor_effect" => {
                    out.cursor_effect = pick(
                        &CursorEffect::ALL,
                        CursorEffect::label,
                        value,
                        out.cursor_effect,
                    );
                }
                "appearance" => {
                    out.appearance = pick(
                        &AppearanceChoice::ALL,
                        AppearanceChoice::label,
                        value,
                        out.appearance,
                    );
                }
                "light_theme" => {
                    out.light_theme =
                        pick(&LightTheme::ALL, LightTheme::label, value, out.light_theme);
                }
                "dark_theme" => {
                    out.dark_theme = pick(&DarkTheme::ALL, DarkTheme::label, value, out.dark_theme);
                }
                "density" => {
                    out.density = pick(
                        &[Density::Comfortable, Density::Compact],
                        Density::label,
                        value,
                        out.density,
                    );
                }
                "glass" => out.glass = value.parse().unwrap_or(out.glass),
                _ => {}
            }
        }
        out
    }

    /// Default location: `BARO_GUI_PREFS_PATH`, else `<config>/baro/gui-preferences`.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        if let Some(explicit) = std::env::var_os("BARO_GUI_PREFS_PATH") {
            return Some(PathBuf::from(explicit));
        }
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(base.join("baro").join("gui-preferences"))
    }

    /// Loads preferences, falling back to defaults when the file is missing or unreadable.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .map_or_else(|_| Self::default(), |text| Self::from_text(&text))
    }

    /// Writes preferences via a temp file and rename so a crash never leaves half a file.
    ///
    /// # Errors
    /// Returns the I/O error when the directory or file cannot be written.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, self.to_text())?;
        std::fs::rename(&tmp, path)
    }
}

/// An eased value that can be redirected mid-flight without jumping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transition {
    from: f32,
    to: f32,
    start: Option<Instant>,
    duration: Duration,
}

impl Transition {
    #[must_use]
    pub const fn settled(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            start: None,
            duration: Duration::ZERO,
        }
    }

    /// Value the transition is heading to.
    #[must_use]
    pub const fn target(&self) -> f32 {
        self.to
    }

    /// Redirects toward `to` from wherever the value is now; a `None` duration snaps.
    pub fn retarget(&mut self, to: f32, now: Instant, duration: Option<Duration>) {
        if duration.is_some() && (to - self.to).abs() < f32::EPSILON {
            return;
        }
        let current = self.value_at(now);
        if let Some(d) = duration.filter(|d| !d.is_zero()) {
            self.from = current;
            self.start = Some(now);
            self.duration = d;
        } else {
            self.from = to;
            self.start = None;
        }
        self.to = to;
    }

    /// Smoothstep-eased value at `now`.
    #[must_use]
    pub fn value_at(&self, now: Instant) -> f32 {
        let t = self.progress(now);
        let eased = t * t * 2.0f32.mul_add(-t, 3.0);
        (self.to - self.from).mul_add(eased, self.from)
    }

    /// Whether frames are still needed; false once settled so idle windows stay dormant.
    #[must_use]
    pub fn is_animating(&self, now: Instant) -> bool {
        self.start.is_some() && self.progress(now) < 1.0
    }

    fn progress(&self, now: Instant) -> f32 {
        let Some(start) = self.start else {
            return 1.0;
        };
        let secs = self.duration.as_secs_f32();
        if secs <= 0.0 {
            return 1.0;
        }
        (now.saturating_duration_since(start).as_secs_f32() / secs).clamp(0.0, 1.0)
    }
}

/// One frame of the cursor trail, in ribbon-relative ratios.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailFrame {
    pub effect: CursorEffect,
    /// Where the cursor moved from (0..1 across the ribbon).
    pub from_ratio: f32,
    /// Where the cursor is now.
    pub to_ratio: f32,
    /// 0 when the move happened, approaching 1 as the trail fades.
    pub progress: f32,
}

/// Transient feedback for history scrubbing; it never changes the values shown.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CursorTrail {
    active: Option<(TrailFrame, Instant, Duration)>,
}

impl CursorTrail {
    /// Records a cursor move; disabled motion clears the trail.
    pub fn record(
        &mut self,
        from: f32,
        to: f32,
        effect: CursorEffect,
        now: Instant,
        duration: Option<Duration>,
    ) {
        let Some(duration) = duration.filter(|d| !d.is_zero()) else {
            self.active = None;
            return;
        };
        if (from - to).abs() < f32::EPSILON {
            return;
        }
        let frame = TrailFrame {
            effect,
            from_ratio: from.clamp(0.0, 1.0),
            to_ratio: to.clamp(0.0, 1.0),
            progress: 0.0,
        };
        self.active = Some((frame, now, duration));
    }

    pub const fn clear(&mut self) {
        self.active = None;
    }

    /// Current trail frame, or `None` once it has faded.
    #[must_use]
    pub fn frame(&self, now: Instant) -> Option<TrailFrame> {
        let (frame, start, duration) = self.active?;
        let progress = now.saturating_duration_since(start).as_secs_f32() / duration.as_secs_f32();
        (progress < 1.0).then_some(TrailFrame { progress, ..frame })
    }
}
