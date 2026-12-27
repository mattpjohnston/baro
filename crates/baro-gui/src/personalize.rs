//! Desktop personalisation backed by shared `baro-core` / `barod` client preferences.
//!
//! General presentation preferences (`appearance`, `light_theme`, `dark_theme`, `motion`,
//! `cursor_trail`, `cursor_effect`, `glass`) share `<config_dir>/preferences.json` across the
//! GUI, TUI, and CLI, while GUI window density stays independent from TUI terminal colors.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use baro_core::preferences::{
    AppearanceChoice, ClientPreferences, CursorEffect, DarkTheme, LightTheme, MotionStyle,
};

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

/// Resolves an [`AppearanceChoice`] against the current OS light/dark appearance.
#[must_use]
pub const fn resolve_appearance(
    choice: AppearanceChoice,
    system: SystemAppearance,
) -> SystemAppearance {
    if choice.resolve_is_dark(matches!(system, SystemAppearance::Dark)) {
        SystemAppearance::Dark
    } else {
        SystemAppearance::Light
    }
}

/// Desktop-relevant slice of [`ClientPreferences`].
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
        Self::from(ClientPreferences::default())
    }
}

impl From<ClientPreferences> for Personalization {
    fn from(prefs: ClientPreferences) -> Self {
        Self {
            motion: prefs.motion,
            cursor_trail: prefs.cursor_trail,
            cursor_effect: prefs.cursor_effect,
            appearance: prefs.appearance,
            light_theme: prefs.light_theme,
            dark_theme: prefs.dark_theme,
            density: Density::from_window_density(prefs.window_density),
            glass: prefs.glass,
        }
    }
}

/// Per-field one-run CLI overrides (`--theme`, `--density`) that stay active for this launch
/// without being written back to `preferences.json` unless the user edits that specific field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
// REASON(2026-12-25): Four orthogonal flags correspond 1:1 to the fields modifiable by `--theme` and `--density`.
#[allow(clippy::struct_excessive_bools)]
pub struct CliPreferenceOverrides {
    pub appearance: bool,
    pub light_theme: bool,
    pub dark_theme: bool,
    pub density: bool,
}

impl CliPreferenceOverrides {
    /// Marks only the fields altered by a `--theme` launch flag.
    #[must_use]
    pub const fn for_theme(mode: GuiThemeMode) -> Self {
        match mode {
            GuiThemeMode::Native => Self {
                appearance: true,
                light_theme: true,
                dark_theme: true,
                density: false,
            },
            GuiThemeMode::Daylight => Self {
                appearance: true,
                light_theme: true,
                dark_theme: false,
                density: false,
            },
            GuiThemeMode::Dark => Self {
                appearance: true,
                light_theme: false,
                dark_theme: true,
                density: false,
            },
        }
    }

    /// Marks the density field altered by `--density`.
    #[must_use]
    pub const fn with_density(mut self, density: bool) -> Self {
        self.density = density;
        self
    }

    /// Clears all one-run overrides (for example, on explicit Reload or Reset defaults).
    pub const fn clear_all(&mut self) {
        self.appearance = false;
        self.light_theme = false;
        self.dark_theme = false;
        self.density = false;
    }

    /// Clears only the fields that actually changed between `before` and `after`.
    pub fn clear_changed(&mut self, before: Personalization, after: Personalization) {
        if after.appearance != before.appearance {
            self.appearance = false;
        }
        if after.light_theme != before.light_theme {
            self.light_theme = false;
        }
        if after.dark_theme != before.dark_theme {
            self.dark_theme = false;
        }
        if after.density != before.density {
            self.density = false;
        }
    }

    /// Returns the active one-run override fields cleared when the user selects `mode` via shortcut.
    #[must_use]
    pub const fn cleared_mask_for_theme_choice(self, mode: GuiThemeMode) -> PersonalizationMask {
        let mut mask = PersonalizationMask::EMPTY;
        if self.appearance {
            mask = mask.union(PersonalizationMask::APPEARANCE);
        }
        match mode {
            GuiThemeMode::Native => {
                if self.light_theme {
                    mask = mask.union(PersonalizationMask::LIGHT_THEME);
                }
                if self.dark_theme {
                    mask = mask.union(PersonalizationMask::DARK_THEME);
                }
            }
            GuiThemeMode::Daylight => {
                if self.light_theme {
                    mask = mask.union(PersonalizationMask::LIGHT_THEME);
                }
            }
            GuiThemeMode::Dark => {
                if self.dark_theme {
                    mask = mask.union(PersonalizationMask::DARK_THEME);
                }
            }
        }
        mask
    }

    /// Clears only the theme fields set when the user explicitly selects `mode` via shortcut.
    pub const fn clear_for_theme_choice(&mut self, mode: GuiThemeMode) {
        match mode {
            GuiThemeMode::Native => {
                self.appearance = false;
                self.light_theme = false;
                self.dark_theme = false;
            }
            GuiThemeMode::Daylight => {
                self.appearance = false;
                self.light_theme = false;
            }
            GuiThemeMode::Dark => {
                self.appearance = false;
                self.dark_theme = false;
            }
        }
    }

    /// Re-applies active one-run overrides from `current` onto an externally loaded [`Personalization`].
    #[must_use]
    pub const fn preserve_over_external(
        self,
        mut external: Personalization,
        current: Personalization,
    ) -> Personalization {
        if self.appearance {
            external.appearance = current.appearance;
        }
        if self.light_theme {
            external.light_theme = current.light_theme;
        }
        if self.dark_theme {
            external.dark_theme = current.dark_theme;
        }
        if self.density {
            external.density = current.density;
        }
        external
    }

    /// Masks still-overridden one-run fields back to `expected` before persisting to disk.
    #[must_use]
    pub const fn mask_for_save(
        self,
        mut updated: ClientPreferences,
        expected: ClientPreferences,
    ) -> ClientPreferences {
        if self.appearance {
            updated.appearance = expected.appearance;
        }
        if self.light_theme {
            updated.light_theme = expected.light_theme;
        }
        if self.dark_theme {
            updated.dark_theme = expected.dark_theme;
        }
        if self.density {
            updated.window_density = expected.window_density;
        }
        updated
    }
}

/// Bitmask of desktop/shared presentation fields modified by the user while an async Reload is
/// queued or in flight.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PersonalizationMask(u8);

impl PersonalizationMask {
    pub const EMPTY: Self = Self(0);
    pub const APPEARANCE: Self = Self(1 << 0);
    pub const LIGHT_THEME: Self = Self(1 << 1);
    pub const DARK_THEME: Self = Self(1 << 2);
    pub const MOTION: Self = Self(1 << 3);
    pub const CURSOR_TRAIL: Self = Self(1 << 4);
    pub const CURSOR_EFFECT: Self = Self(1 << 5);
    pub const GLASS: Self = Self(1 << 6);
    pub const DENSITY: Self = Self(1 << 7);
    pub const ALL: Self = Self(u8::MAX);

    #[must_use]
    pub const fn any(self) -> bool {
        self.0 != 0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    /// Full mask of fields semantically written by explicitly selecting `mode` via a theme
    /// shortcut, so an in-flight Reload merge keeps every field implied by the chosen theme.
    #[must_use]
    pub const fn for_theme_choice(mode: GuiThemeMode) -> Self {
        match mode {
            GuiThemeMode::Native => Self::APPEARANCE
                .union(Self::LIGHT_THEME)
                .union(Self::DARK_THEME),
            GuiThemeMode::Daylight => Self::APPEARANCE.union(Self::LIGHT_THEME),
            GuiThemeMode::Dark => Self::APPEARANCE.union(Self::DARK_THEME),
        }
    }

    /// Computes which fields differ between `before` and `after`.
    #[must_use]
    pub fn diff(before: Personalization, after: Personalization) -> Self {
        let mut bits = 0u8;
        if after.appearance != before.appearance {
            bits |= Self::APPEARANCE.0;
        }
        if after.light_theme != before.light_theme {
            bits |= Self::LIGHT_THEME.0;
        }
        if after.dark_theme != before.dark_theme {
            bits |= Self::DARK_THEME.0;
        }
        if after.motion != before.motion {
            bits |= Self::MOTION.0;
        }
        if after.cursor_trail != before.cursor_trail {
            bits |= Self::CURSOR_TRAIL.0;
        }
        if after.cursor_effect != before.cursor_effect {
            bits |= Self::CURSOR_EFFECT.0;
        }
        if after.glass != before.glass {
            bits |= Self::GLASS.0;
        }
        if after.density != before.density {
            bits |= Self::DENSITY.0;
        }
        Self(bits)
    }

    /// Merges only the fields set in `self` from `overlay` onto `base`, keeping all unrelated
    /// fields from `base`.
    #[must_use]
    pub const fn merge_dirty(
        self,
        mut base: Personalization,
        overlay: Personalization,
    ) -> Personalization {
        if self.contains(Self::APPEARANCE) {
            base.appearance = overlay.appearance;
        }
        if self.contains(Self::LIGHT_THEME) {
            base.light_theme = overlay.light_theme;
        }
        if self.contains(Self::DARK_THEME) {
            base.dark_theme = overlay.dark_theme;
        }
        if self.contains(Self::MOTION) {
            base.motion = overlay.motion;
        }
        if self.contains(Self::CURSOR_TRAIL) {
            base.cursor_trail = overlay.cursor_trail;
        }
        if self.contains(Self::CURSOR_EFFECT) {
            base.cursor_effect = overlay.cursor_effect;
        }
        if self.contains(Self::GLASS) {
            base.glass = overlay.glass;
        }
        if self.contains(Self::DENSITY) {
            base.density = overlay.density;
        }
        base
    }
}

/// Startup bundle passed from `baro-gui` launch into [`crate::view::BaroGuiView`].
#[derive(Debug, Clone)]
pub struct ClientPreferencesInit {
    pub active: Personalization,
    pub saved: Option<ClientPreferences>,
    pub target: Option<barod::preferences::ClientPreferencesTarget>,
    pub load_error: Option<String>,
    pub cli_overrides: CliPreferenceOverrides,
    pub reduce_motion: bool,
}

/// Theme mode and polarity the window should render with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTheme {
    pub mode: GuiThemeMode,
    pub appearance: SystemAppearance,
}

impl Personalization {
    /// Applies these desktop and shared settings onto `base`, preserving `base.terminal_colors`.
    #[must_use]
    pub const fn apply_to_client_preferences(self, base: ClientPreferences) -> ClientPreferences {
        ClientPreferences {
            appearance: self.appearance,
            light_theme: self.light_theme,
            dark_theme: self.dark_theme,
            motion: self.motion,
            cursor_trail: self.cursor_trail,
            cursor_effect: self.cursor_effect,
            glass: self.glass,
            window_density: self.density.to_window_density(),
            terminal_colors: base.terminal_colors,
        }
    }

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
        let appearance = resolve_appearance(self.appearance, system);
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

    /// Serialises to the legacy `key=value` preferences text format.
    #[must_use]
    pub fn to_text(&self) -> String {
        self.apply_to_client_preferences(ClientPreferences::default())
            .to_legacy_gui_text()
    }

    /// Parses legacy `key=value` text; unknown keys and bad values keep their defaults.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        Self::from(ClientPreferences::from_legacy_gui_text_lossy(text))
    }

    /// Canonical shared location: `BARO_PREFS_PATH`, else `BARO_GUI_PREFS_PATH`, else
    /// `<config>/baro/preferences.json`.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        Some(barod::preferences::default_client_preferences_path())
    }

    /// Strictly loads preferences from `path` (accepting JSON or legacy `key=value` text).
    ///
    /// # Errors
    /// Returns an I/O or `InvalidData` error if the file exists and cannot be read or validated.
    pub fn try_load(path: &Path) -> std::io::Result<Self> {
        let target =
            barod::preferences::ClientPreferencesTarget::legacy_override(path.to_path_buf());
        barod::preferences::load_client_preferences_for(&target).map(Self::from)
    }

    /// Loads preferences, falling back to defaults when the file is missing or unreadable.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        Self::try_load(path).unwrap_or_default()
    }

    /// Atomically writes preferences as canonical JSON while preserving any independent
    /// `terminal_colors` setting already stored in `path`.
    ///
    /// # Errors
    /// Returns an error when the existing file is malformed or the directory/file cannot be written.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let updated = *self;
        let target =
            barod::preferences::ClientPreferencesTarget::legacy_override(path.to_path_buf());
        let _ = barod::preferences::edit_client_preferences_for(&target, None, |prefs| {
            *prefs = updated.apply_to_client_preferences(*prefs);
            Ok(())
        })?;
        Ok(())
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
