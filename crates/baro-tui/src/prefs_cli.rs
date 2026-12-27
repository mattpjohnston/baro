//! Scriptable CLI (`baro prefs show|set|reset`) for shared client presentation preferences.

use std::fmt;
use std::io::{self, Write};
use std::path::Path;

use clap::{ArgGroup, Subcommand, ValueEnum};

use baro_core::preferences::{
    AppearanceChoice, ClientPreferences, CursorEffect, DarkTheme, LightTheme, MotionStyle,
    TerminalColors, WindowDensity,
};
use barod::preferences::{
    LoadedClientPreferences, PreferencesSource, default_client_preferences_path,
    edit_client_preferences, load_client_preferences_with_source,
};

/// Exit-code-carrying error for `baro prefs` commands.
#[derive(Debug)]
pub struct PrefsCliError {
    pub exit_code: u8,
    pub message: String,
}

impl PrefsCliError {
    fn runtime(msg: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            message: msg.into(),
        }
    }
}

impl fmt::Display for PrefsCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PrefsCliError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliAppearance {
    System,
    Light,
    Dark,
}

impl From<CliAppearance> for AppearanceChoice {
    fn from(val: CliAppearance) -> Self {
        match val {
            CliAppearance::System => Self::System,
            CliAppearance::Light => Self::Light,
            CliAppearance::Dark => Self::Dark,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliLightTheme {
    Native,
    Daylight,
}

impl From<CliLightTheme> for LightTheme {
    fn from(val: CliLightTheme) -> Self {
        match val {
            CliLightTheme::Native => Self::Native,
            CliLightTheme::Daylight => Self::Daylight,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliDarkTheme {
    Native,
    Instrument,
}

impl From<CliDarkTheme> for DarkTheme {
    fn from(val: CliDarkTheme) -> Self {
        match val {
            CliDarkTheme::Native => Self::Native,
            CliDarkTheme::Instrument => Self::Instrument,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliMotion {
    Snappy,
    Natural,
    Off,
}

impl From<CliMotion> for MotionStyle {
    fn from(val: CliMotion) -> Self {
        match val {
            CliMotion::Snappy => Self::Snappy,
            CliMotion::Natural => Self::Natural,
            CliMotion::Off => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliCursorEffect {
    Wake,
    Ripple,
}

impl From<CliCursorEffect> for CursorEffect {
    fn from(val: CliCursorEffect) -> Self {
        match val {
            CliCursorEffect::Wake => Self::Wake,
            CliCursorEffect::Ripple => Self::Ripple,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliWindowDensity {
    Comfortable,
    Compact,
}

impl From<CliWindowDensity> for WindowDensity {
    fn from(val: CliWindowDensity) -> Self {
        match val {
            CliWindowDensity::Comfortable => Self::Comfortable,
            CliWindowDensity::Compact => Self::Compact,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTerminalColors {
    Inherit,
    Dark,
    Daylight,
}

impl From<CliTerminalColors> for TerminalColors {
    fn from(val: CliTerminalColors) -> Self {
        match val {
            CliTerminalColors::Inherit => Self::Inherit,
            CliTerminalColors::Dark => Self::Dark,
            CliTerminalColors::Daylight => Self::Daylight,
        }
    }
}

/// Subcommands under `baro prefs`.
#[derive(Debug, Subcommand)]
pub enum PrefsAction {
    /// Show saved shared client presentation preferences without creating files.
    Show {
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Update one or more shared or client-specific presentation preferences atomically.
    #[command(group(
        ArgGroup::new("prefs_update")
            .required(true)
            .multiple(true)
            .args([
                "appearance",
                "light_theme",
                "dark_theme",
                "motion",
                "cursor_trail",
                "cursor_effect",
                "glass",
                "density",
                "terminal_colors",
            ])
    ))]
    Set {
        /// Shared light/dark polarity (`system`, `light`, or `dark`).
        #[arg(long, value_enum)]
        appearance: Option<CliAppearance>,
        /// Desktop palette used in light appearance (`native` or `daylight`).
        #[arg(long, value_enum)]
        light_theme: Option<CliLightTheme>,
        /// Desktop palette used in dark appearance (`native` or `instrument`).
        #[arg(long, value_enum)]
        dark_theme: Option<CliDarkTheme>,
        /// Motion style (`snappy`, `natural`, or `off`).
        #[arg(long, value_enum)]
        motion: Option<CliMotion>,
        /// Enable or disable the scrub cursor trail (`true` or `false`).
        #[arg(long)]
        cursor_trail: Option<bool>,
        /// Scrub cursor feedback effect (`wake` or `ripple`).
        #[arg(long, value_enum)]
        cursor_effect: Option<CliCursorEffect>,
        /// Enable or disable translucent desktop window chrome (`true` or `false`).
        #[arg(long)]
        glass: Option<bool>,
        /// Desktop window spacing density (`comfortable` or `compact`); independent from terminal colors.
        #[arg(long, alias = "window-density", value_enum)]
        density: Option<CliWindowDensity>,
        /// Terminal palette mode (`inherit`, `dark`, or `daylight`); independent from window density.
        #[arg(long, value_enum)]
        terminal_colors: Option<CliTerminalColors>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Reset saved client presentation preferences to defaults (refuses to overwrite invalid files).
    Reset {
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
}

/// Executes `baro prefs show|set|reset` and writes calm text or JSON to `out`.
///
/// # Errors
/// Returns [`PrefsCliError`] with exit code `1` on malformed files, conflicts, or I/O errors.
pub fn run_prefs_action(action: &PrefsAction, out: &mut impl Write) -> Result<(), PrefsCliError> {
    match action {
        PrefsAction::Show { json } => {
            let loaded = load_client_preferences_with_source()
                .map_err(|err| PrefsCliError::runtime(err.to_string()))?;
            emit_report(out, &loaded, *json)
        }
        PrefsAction::Set {
            appearance,
            light_theme,
            dark_theme,
            motion,
            cursor_trail,
            cursor_effect,
            glass,
            density,
            terminal_colors,
            json,
        } => {
            let saved = edit_client_preferences(|prefs| {
                if let Some(v) = *appearance {
                    prefs.appearance = v.into();
                }
                if let Some(v) = *light_theme {
                    prefs.light_theme = v.into();
                }
                if let Some(v) = *dark_theme {
                    prefs.dark_theme = v.into();
                }
                if let Some(v) = *motion {
                    prefs.motion = v.into();
                }
                if let Some(v) = *cursor_trail {
                    prefs.cursor_trail = v;
                }
                if let Some(v) = *cursor_effect {
                    prefs.cursor_effect = v.into();
                }
                if let Some(v) = *glass {
                    prefs.glass = v;
                }
                if let Some(v) = *density {
                    prefs.window_density = v.into();
                }
                if let Some(v) = *terminal_colors {
                    prefs.terminal_colors = v.into();
                }
                Ok(())
            })
            .map_err(|err| PrefsCliError::runtime(err.to_string()))?;
            let path = default_client_preferences_path();
            let loaded = LoadedClientPreferences {
                preferences: saved,
                source: PreferencesSource::File(path.clone()),
                path,
            };
            emit_report(out, &loaded, *json)
        }
        PrefsAction::Reset { json } => {
            let saved = edit_client_preferences(|prefs| {
                *prefs = ClientPreferences::default();
                Ok(())
            })
            .map_err(|err| PrefsCliError::runtime(err.to_string()))?;
            let path = default_client_preferences_path();
            let loaded = LoadedClientPreferences {
                preferences: saved,
                source: PreferencesSource::File(path.clone()),
                path,
            };
            emit_report(out, &loaded, *json)
        }
    }
}

fn emit_report(
    out: &mut impl Write,
    loaded: &LoadedClientPreferences,
    json: bool,
) -> Result<(), PrefsCliError> {
    if json {
        let payload = serde_json::json!({
            "config_path": loaded.path.display().to_string(),
            "source": loaded.source.cli_tag(),
            "legacy_source_path": loaded.source.legacy_path().map(|p| p.display().to_string()),
            "preferences": loaded.preferences,
        });
        serde_json::to_writer_pretty(&mut *out, &payload)
            .and_then(|()| writeln!(out).map_err(serde_json::Error::io))
            .map_err(|err| PrefsCliError::runtime(err.to_string()))?;
        return Ok(());
    }
    write_text_report(out, loaded).map_err(|err| PrefsCliError::runtime(err.to_string()))
}

fn write_text_report(out: &mut impl Write, loaded: &LoadedClientPreferences) -> io::Result<()> {
    let p = loaded.preferences;
    let source_note = match &loaded.source {
        PreferencesSource::File(_) => String::from("saved"),
        PreferencesSource::LegacyFallback(legacy) => {
            format!("read-only migration fallback from {}", legacy.display())
        }
        PreferencesSource::Defaults => String::from("defaults (not yet saved)"),
    };
    let motion_detail = match p.motion.duration(false) {
        Some(dur) => format!("{} ({} ms)", p.motion.label(), dur.as_millis()),
        None => String::from("Off"),
    };
    writeln!(
        out,
        "Config: {} ({source_note})",
        display_path(&loaded.path)
    )?;
    writeln!(out, "Shared presentation:")?;
    writeln!(out, "  Appearance:         {}", p.appearance.label())?;
    writeln!(out, "  Light theme:        {}", p.light_theme.label())?;
    writeln!(out, "  Dark theme:         {}", p.dark_theme.label())?;
    writeln!(out, "  Motion:             {motion_detail}")?;
    writeln!(
        out,
        "  Cursor trail:       {}",
        if p.cursor_trail { "On" } else { "Off" }
    )?;
    writeln!(out, "  Cursor effect:      {}", p.cursor_effect.label())?;
    writeln!(
        out,
        "  Translucent chrome: {}",
        if p.glass { "On" } else { "Off" }
    )?;
    writeln!(out, "Independent client settings:")?;
    writeln!(out, "  Window density (GUI):  {}", p.window_density.label())?;
    writeln!(
        out,
        "  Terminal colors (TUI): {}",
        p.terminal_colors.label()
    )?;
    Ok(())
}

fn display_path(path: &Path) -> String {
    path.display().to_string()
}
