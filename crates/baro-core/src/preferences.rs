//! Shared validated client presentation preferences across GUI, TUI, and CLI.
//!
//! General presentation preferences (`appearance`, `light_theme`, `dark_theme`, `motion`,
//! `cursor_trail`, `cursor_effect`, `glass`) share one validated schema and persistence file
//! (`preferences.json`) while keeping GUI [`WindowDensity`] and TUI [`TerminalColors`]
//! independent.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Current schema version for persisted `preferences.json`.
pub const CLIENT_PREFERENCES_SCHEMA_VERSION: u32 = 1;

/// Validation or parsing failure for [`ClientPreferences`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferencesError(String);

impl PreferencesError {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for PreferencesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PreferencesError {}

/// How much the desktop interface animates selection, rail, inspector, and cursor feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snappy => "snappy",
            Self::Natural => "natural",
            Self::Off => "off",
        }
    }

    /// Transition length, or `None` when motion is off or reduced motion is active.
    #[must_use]
    pub const fn duration(self, reduce_motion: bool) -> Option<Duration> {
        if reduce_motion {
            return None;
        }
        match self {
            Self::Snappy => Some(Duration::from_millis(155)),
            Self::Natural => Some(Duration::from_millis(300)),
            Self::Off => None,
        }
    }

    /// Cycles forward through [`Self::ALL`].
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Snappy => Self::Natural,
            Self::Natural => Self::Off,
            Self::Off => Self::Snappy,
        }
    }

    /// Cycles backward through [`Self::ALL`].
    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Snappy => Self::Off,
            Self::Natural => Self::Snappy,
            Self::Off => Self::Natural,
        }
    }
}

impl FromStr for MotionStyle {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "snappy" => Ok(Self::Snappy),
            "natural" => Ok(Self::Natural),
            "off" => Ok(Self::Off),
            _ => Err(PreferencesError::new(format!(
                "invalid motion style {raw:?} (expected snappy, natural, or off)"
            ))),
        }
    }
}

/// Shape of the transient mark left by the history cursor while scrubbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::Ripple => "ripple",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Wake => Self::Ripple,
            Self::Ripple => Self::Wake,
        }
    }
}

impl FromStr for CursorEffect {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "wake" => Ok(Self::Wake),
            "ripple" => Ok(Self::Ripple),
            _ => Err(PreferencesError::new(format!(
                "invalid cursor effect {raw:?} (expected wake or ripple)"
            ))),
        }
    }
}

/// Shared light/dark polarity preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Resolves whether the interface should render dark given the OS appearance.
    #[must_use]
    pub const fn resolve_is_dark(self, system_is_dark: bool) -> bool {
        match self {
            Self::System => system_is_dark,
            Self::Light => false,
            Self::Dark => true,
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::System => Self::Dark,
            Self::Light => Self::System,
            Self::Dark => Self::Light,
        }
    }
}

impl FromStr for AppearanceChoice {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" => Ok(Self::System),
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            _ => Err(PreferencesError::new(format!(
                "invalid appearance {raw:?} (expected system, light, or dark)"
            ))),
        }
    }
}

/// Palette used whenever light polarity is active in the desktop client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Daylight => "daylight",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Native => Self::Daylight,
            Self::Daylight => Self::Native,
        }
    }
}

impl FromStr for LightTheme {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native" => Ok(Self::Native),
            "daylight" => Ok(Self::Daylight),
            _ => Err(PreferencesError::new(format!(
                "invalid light theme {raw:?} (expected native or daylight)"
            ))),
        }
    }
}

/// Palette used whenever dark polarity is active in the desktop client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Instrument => "instrument",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Native => Self::Instrument,
            Self::Instrument => Self::Native,
        }
    }
}

impl FromStr for DarkTheme {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native" => Ok(Self::Native),
            "instrument" => Ok(Self::Instrument),
            _ => Err(PreferencesError::new(format!(
                "invalid dark theme {raw:?} (expected native or instrument)"
            ))),
        }
    }
}

/// Desktop window spacing preset (GUI-only, independent from [`TerminalColors`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowDensity {
    #[default]
    Comfortable,
    Compact,
}

impl WindowDensity {
    pub const ALL: [Self; 2] = [Self::Comfortable, Self::Compact];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "Comfortable",
            Self::Compact => "Compact",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Compact => "compact",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Comfortable => Self::Compact,
            Self::Compact => Self::Comfortable,
        }
    }
}

impl FromStr for WindowDensity {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "comfortable" => Ok(Self::Comfortable),
            "compact" => Ok(Self::Compact),
            _ => Err(PreferencesError::new(format!(
                "invalid window density {raw:?} (expected comfortable or compact)"
            ))),
        }
    }
}

/// Terminal palette mode (TUI-only, independent from [`WindowDensity`] and desktop appearance).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalColors {
    /// Inherits the host terminal's foreground/background and ANSI palette slots.
    #[default]
    Inherit,
    /// Bundled Dark Instrument truecolor palette.
    Dark,
    /// Bundled Daylight truecolor palette.
    Daylight,
}

impl TerminalColors {
    pub const ALL: [Self; 3] = [Self::Inherit, Self::Dark, Self::Daylight];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inherit => "Inherit",
            Self::Dark => "Dark",
            Self::Daylight => "Daylight",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Dark => "dark",
            Self::Daylight => "daylight",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Inherit => Self::Dark,
            Self::Dark => Self::Daylight,
            Self::Daylight => Self::Inherit,
        }
    }

    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Inherit => Self::Daylight,
            Self::Dark => Self::Inherit,
            Self::Daylight => Self::Dark,
        }
    }
}

impl FromStr for TerminalColors {
    type Err = PreferencesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inherit" => Ok(Self::Inherit),
            "dark" => Ok(Self::Dark),
            "daylight" => Ok(Self::Daylight),
            _ => Err(PreferencesError::new(format!(
                "invalid terminal colors {raw:?} (expected inherit, dark, or daylight)"
            ))),
        }
    }
}

const RAW_CLIENT_PREFERENCES_FIELDS: &[&str] = &[
    "version",
    "appearance",
    "light_theme",
    "dark_theme",
    "motion",
    "cursor_trail",
    "cursor_effect",
    "glass",
    "window_density",
    "terminal_colors",
];

fn set_once<'de, A, T>(
    slot: &mut Option<T>,
    field: &'static str,
    map: &mut A,
) -> Result<(), A::Error>
where
    A: serde::de::MapAccess<'de>,
    T: Deserialize<'de>,
{
    if slot.is_some() {
        return Err(serde::de::Error::duplicate_field(field));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct RawClientPreferences {
    version: u32,
    appearance: AppearanceChoice,
    light_theme: LightTheme,
    dark_theme: DarkTheme,
    motion: MotionStyle,
    cursor_trail: bool,
    cursor_effect: CursorEffect,
    glass: bool,
    window_density: WindowDensity,
    terminal_colors: TerminalColors,
}

impl<'de> Deserialize<'de> for RawClientPreferences {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RawClientPreferences;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a client preferences JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut version = None;
                let mut appearance = None;
                let mut light_theme = None;
                let mut dark_theme = None;
                let mut motion = None;
                let mut cursor_trail = None;
                let mut cursor_effect = None;
                let mut glass = None;
                let mut window_density = None;
                let mut terminal_colors = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "version" => set_once(&mut version, "version", &mut map)?,
                        "appearance" => set_once(&mut appearance, "appearance", &mut map)?,
                        "light_theme" => set_once(&mut light_theme, "light_theme", &mut map)?,
                        "dark_theme" => set_once(&mut dark_theme, "dark_theme", &mut map)?,
                        "motion" => set_once(&mut motion, "motion", &mut map)?,
                        "cursor_trail" => set_once(&mut cursor_trail, "cursor_trail", &mut map)?,
                        "cursor_effect" => {
                            set_once(&mut cursor_effect, "cursor_effect", &mut map)?;
                        }
                        "glass" => set_once(&mut glass, "glass", &mut map)?,
                        "window_density" => {
                            set_once(&mut window_density, "window_density", &mut map)?;
                        }
                        "terminal_colors" => {
                            set_once(&mut terminal_colors, "terminal_colors", &mut map)?;
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                RAW_CLIENT_PREFERENCES_FIELDS,
                            ));
                        }
                    }
                }

                let defaults = ClientPreferences::default();
                Ok(RawClientPreferences {
                    version: version.unwrap_or(CLIENT_PREFERENCES_SCHEMA_VERSION),
                    appearance: appearance.unwrap_or(defaults.appearance),
                    light_theme: light_theme.unwrap_or(defaults.light_theme),
                    dark_theme: dark_theme.unwrap_or(defaults.dark_theme),
                    motion: motion.unwrap_or(defaults.motion),
                    cursor_trail: cursor_trail.unwrap_or(defaults.cursor_trail),
                    cursor_effect: cursor_effect.unwrap_or(defaults.cursor_effect),
                    glass: glass.unwrap_or(defaults.glass),
                    window_density: window_density.unwrap_or(defaults.window_density),
                    terminal_colors: terminal_colors.unwrap_or(defaults.terminal_colors),
                })
            }
        }

        deserializer.deserialize_map(Visitor)
    }
}

/// Shared client presentation preferences persisted in `<config_dir>/preferences.json`.
///
/// Desktop [`WindowDensity`] and terminal [`TerminalColors`] remain explicitly independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawClientPreferences", into = "RawClientPreferences")]
pub struct ClientPreferences {
    pub appearance: AppearanceChoice,
    pub light_theme: LightTheme,
    pub dark_theme: DarkTheme,
    pub motion: MotionStyle,
    pub cursor_trail: bool,
    pub cursor_effect: CursorEffect,
    pub glass: bool,
    /// GUI window spacing density (independent of [`Self::terminal_colors`]).
    pub window_density: WindowDensity,
    /// TUI terminal palette mode (independent of [`Self::window_density`] and desktop appearance).
    pub terminal_colors: TerminalColors,
}

impl Default for ClientPreferences {
    fn default() -> Self {
        Self {
            appearance: AppearanceChoice::System,
            light_theme: LightTheme::Native,
            dark_theme: DarkTheme::Native,
            motion: MotionStyle::Snappy,
            cursor_trail: true,
            cursor_effect: CursorEffect::Wake,
            glass: true,
            window_density: WindowDensity::Comfortable,
            terminal_colors: TerminalColors::Inherit,
        }
    }
}

impl TryFrom<RawClientPreferences> for ClientPreferences {
    type Error = PreferencesError;

    fn try_from(raw: RawClientPreferences) -> Result<Self, Self::Error> {
        if raw.version != CLIENT_PREFERENCES_SCHEMA_VERSION {
            return Err(PreferencesError::new(format!(
                "unsupported preferences schema version {} (expected {CLIENT_PREFERENCES_SCHEMA_VERSION})",
                raw.version
            )));
        }
        Ok(Self {
            appearance: raw.appearance,
            light_theme: raw.light_theme,
            dark_theme: raw.dark_theme,
            motion: raw.motion,
            cursor_trail: raw.cursor_trail,
            cursor_effect: raw.cursor_effect,
            glass: raw.glass,
            window_density: raw.window_density,
            terminal_colors: raw.terminal_colors,
        })
    }
}

impl From<ClientPreferences> for RawClientPreferences {
    fn from(prefs: ClientPreferences) -> Self {
        Self {
            version: CLIENT_PREFERENCES_SCHEMA_VERSION,
            appearance: prefs.appearance,
            light_theme: prefs.light_theme,
            dark_theme: prefs.dark_theme,
            motion: prefs.motion,
            cursor_trail: prefs.cursor_trail,
            cursor_effect: prefs.cursor_effect,
            glass: prefs.glass,
            window_density: prefs.window_density,
            terminal_colors: prefs.terminal_colors,
        }
    }
}

impl ClientPreferences {
    /// Parses strict canonical JSON into validated [`ClientPreferences`].
    ///
    /// # Errors
    /// Returns [`PreferencesError`] on syntax errors, non-object JSON roots, duplicate keys,
    /// unknown fields, invalid enum values, or unsupported schema versions.
    pub fn from_json_str(raw: &str) -> Result<Self, PreferencesError> {
        serde_json::from_str(raw).map_err(|err| PreferencesError::new(err.to_string()))
    }

    /// Serializes [`ClientPreferences`] to pretty JSON.
    ///
    /// # Errors
    /// Returns [`PreferencesError`] if serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, PreferencesError> {
        serde_json::to_string_pretty(self).map_err(|err| PreferencesError::new(err.to_string()))
    }

    /// Transition length for UI motion under these preferences.
    #[must_use]
    pub const fn transition(&self, reduce_motion: bool) -> Option<Duration> {
        self.motion.duration(reduce_motion)
    }

    /// Duration for the scrub cursor trail, or `None` when disabled or reduced motion is active.
    #[must_use]
    pub const fn trail(&self, reduce_motion: bool) -> Option<Duration> {
        if !self.cursor_trail {
            return None;
        }
        self.motion.duration(reduce_motion)
    }

    /// Applies shared + GUI window density fields from `updated` while preserving `self.terminal_colors`.
    #[must_use]
    pub const fn with_gui_fields_from(self, updated: Self) -> Self {
        Self {
            terminal_colors: self.terminal_colors,
            ..updated
        }
    }

    /// Applies shared + TUI terminal colors fields from `updated` while preserving `self.window_density`.
    #[must_use]
    pub const fn with_tui_fields_from(self, updated: Self) -> Self {
        Self {
            window_density: self.window_density,
            ..updated
        }
    }

    /// Resets shared + GUI window density preferences to defaults while keeping `terminal_colors` intact.
    #[must_use]
    pub fn reset_gui_defaults(self) -> Self {
        self.with_gui_fields_from(Self::default())
    }

    /// Resets shared + TUI terminal colors preferences to defaults while keeping `window_density` intact.
    #[must_use]
    pub fn reset_tui_defaults(self) -> Self {
        self.with_tui_fields_from(Self::default())
    }

    /// Strictly parses legacy `gui-preferences` `key=value` format for read-only migration.
    ///
    /// # Errors
    /// Rejects empty files, malformed lines, unknown keys, or invalid values so broken files
    /// are never silently overwritten or coerced to defaults.
    pub fn parse_legacy_gui_text(text: &str) -> Result<Self, PreferencesError> {
        let mut out = Self::default();
        let mut parsed_entries = 0usize;
        for (idx, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line_no = idx + 1;
            let Some((key, value)) = line.split_once('=') else {
                return Err(PreferencesError::new(format!(
                    "line {line_no}: expected key=value entry"
                )));
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "motion" => out.motion = value.parse()?,
                "cursor_trail" => {
                    out.cursor_trail = parse_strict_bool(value, "cursor_trail", line_no)?;
                }
                "cursor_effect" => out.cursor_effect = value.parse()?,
                "appearance" => out.appearance = value.parse()?,
                "light_theme" => out.light_theme = value.parse()?,
                "dark_theme" => out.dark_theme = value.parse()?,
                "density" | "window_density" => out.window_density = value.parse()?,
                "glass" => out.glass = parse_strict_bool(value, "glass", line_no)?,
                _ => {
                    return Err(PreferencesError::new(format!(
                        "line {line_no}: unknown legacy preference key {key:?}"
                    )));
                }
            }
            parsed_entries += 1;
        }
        if parsed_entries == 0 {
            return Err(PreferencesError::new("preferences file is empty"));
        }
        Ok(out)
    }

    /// Lossy legacy `key=value` parser kept for explicit text-fallback helpers.
    #[must_use]
    pub fn from_legacy_gui_text_lossy(text: &str) -> Self {
        let mut out = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "motion" => {
                    if let Ok(v) = value.parse() {
                        out.motion = v;
                    }
                }
                "cursor_trail" => {
                    if let Ok(v) = value.parse() {
                        out.cursor_trail = v;
                    }
                }
                "cursor_effect" => {
                    if let Ok(v) = value.parse() {
                        out.cursor_effect = v;
                    }
                }
                "appearance" => {
                    if let Ok(v) = value.parse() {
                        out.appearance = v;
                    }
                }
                "light_theme" => {
                    if let Ok(v) = value.parse() {
                        out.light_theme = v;
                    }
                }
                "dark_theme" => {
                    if let Ok(v) = value.parse() {
                        out.dark_theme = v;
                    }
                }
                "density" | "window_density" => {
                    if let Ok(v) = value.parse() {
                        out.window_density = v;
                    }
                }
                "glass" => {
                    if let Ok(v) = value.parse() {
                        out.glass = v;
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Serializes GUI-relevant fields to the legacy `key=value` format.
    #[must_use]
    pub fn to_legacy_gui_text(&self) -> String {
        format!(
            "motion={}\ncursor_trail={}\ncursor_effect={}\nappearance={}\nlight_theme={}\ndark_theme={}\ndensity={}\nglass={}\n",
            self.motion.label(),
            self.cursor_trail,
            self.cursor_effect.label(),
            self.appearance.label(),
            self.light_theme.label(),
            self.dark_theme.label(),
            self.window_density.label(),
            self.glass,
        )
    }
}

fn parse_strict_bool(value: &str, key: &str, line_no: usize) -> Result<bool, PreferencesError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(PreferencesError::new(format!(
            "line {line_no}: invalid boolean for {key} {value:?} (expected true or false)"
        ))),
    }
}
