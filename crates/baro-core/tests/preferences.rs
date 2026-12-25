//! Black-box validation and property tests for shared `ClientPreferences`.

use std::time::Duration;

use proptest::prelude::*;

use baro_core::preferences::{
    AppearanceChoice, CLIENT_PREFERENCES_SCHEMA_VERSION, ClientPreferences, CursorEffect,
    DarkTheme, LightTheme, MotionStyle, TerminalColors, WindowDensity,
};

#[test]
fn defaults_and_canonical_json_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let defaults = ClientPreferences::default();
    assert_eq!(defaults.appearance, AppearanceChoice::System);
    assert_eq!(defaults.light_theme, LightTheme::Native);
    assert_eq!(defaults.dark_theme, DarkTheme::Native);
    assert_eq!(defaults.motion, MotionStyle::Snappy);
    assert!(defaults.cursor_trail);
    assert_eq!(defaults.cursor_effect, CursorEffect::Wake);
    assert!(defaults.glass);
    assert_eq!(defaults.window_density, WindowDensity::Comfortable);
    assert_eq!(defaults.terminal_colors, TerminalColors::Inherit);

    let json = defaults.to_json_pretty()?;
    assert!(json.contains(&format!("\"version\": {CLIENT_PREFERENCES_SCHEMA_VERSION}")));
    assert_eq!(ClientPreferences::from_json_str(&json)?, defaults);

    let partial = ClientPreferences::from_json_str(r#"{"appearance":"dark","motion":"off"}"#)?;
    assert_eq!(partial.appearance, AppearanceChoice::Dark);
    assert_eq!(partial.motion, MotionStyle::Off);
    assert_eq!(partial.window_density, WindowDensity::Comfortable);
    assert_eq!(partial.terminal_colors, TerminalColors::Inherit);
    assert!(partial.cursor_trail);
    assert!(partial.glass);
    Ok(())
}

#[test]
fn strict_json_rejects_unknown_fields_bad_versions_and_invalid_values() {
    for invalid in [
        "",
        "{",
        "[]",
        "null",
        "motion=Off",
        r#"{"version": 2}"#,
        r#"{"version": 0}"#,
        r#"{"appearance": "neon"}"#,
        r#"{"light_theme": "solarized"}"#,
        r#"{"dark_theme": "midnight"}"#,
        r#"{"motion": "turbo"}"#,
        r#"{"cursor_trail": "yes"}"#,
        r#"{"cursor_effect": "sparkle"}"#,
        r#"{"glass": 1}"#,
        r#"{"window_density": "spacious"}"#,
        r#"{"terminal_colors": "gruvbox"}"#,
        r#"{"appearance": "dark", "extra_key": true}"#,
    ] {
        assert!(
            ClientPreferences::from_json_str(invalid).is_err(),
            "expected rejection for {invalid:?}"
        );
    }
}

#[test]
fn strict_json_rejects_duplicate_keys_and_non_object_roots() {
    for invalid in [
        r#"{"version": 2, "version": 1}"#,
        r#"{"version": 1, "version": 1}"#,
        r#"{"\u0076ersion": 2, "version": 1}"#,
        r#"{"appearance": "light", "appearance": "dark"}"#,
        r#"{"appearance": "neon", "appearance": "dark"}"#,
        r#"{"motion": "snappy", "motion": "off"}"#,
        r#"{"glass": true, "glass": false}"#,
        "[]",
        "[1]",
        "null",
        "123",
        r#""dark""#,
        "true",
    ] {
        assert!(
            ClientPreferences::from_json_str(invalid).is_err(),
            "from_json_str must reject {invalid:?}"
        );
        assert!(
            serde_json::from_str::<ClientPreferences>(invalid).is_err(),
            "direct serde_json::from_str must reject {invalid:?}"
        );
    }
}

#[test]
fn strict_legacy_gui_text_migrates_valid_files_and_rejects_corrupt_input()
-> Result<(), Box<dyn std::error::Error>> {
    let full = ClientPreferences {
        appearance: AppearanceChoice::Light,
        light_theme: LightTheme::Daylight,
        dark_theme: DarkTheme::Instrument,
        motion: MotionStyle::Natural,
        cursor_trail: false,
        cursor_effect: CursorEffect::Ripple,
        glass: false,
        window_density: WindowDensity::Compact,
        terminal_colors: TerminalColors::Daylight,
    };
    let migrated = ClientPreferences::parse_legacy_gui_text(&full.to_legacy_gui_text())?;
    // Legacy gui-preferences never carried TUI terminal colors, so terminal_colors defaults independently.
    assert_eq!(migrated.appearance, full.appearance);
    assert_eq!(migrated.light_theme, full.light_theme);
    assert_eq!(migrated.dark_theme, full.dark_theme);
    assert_eq!(migrated.motion, full.motion);
    assert_eq!(migrated.cursor_trail, full.cursor_trail);
    assert_eq!(migrated.cursor_effect, full.cursor_effect);
    assert_eq!(migrated.glass, full.glass);
    assert_eq!(migrated.window_density, full.window_density);
    assert_eq!(migrated.terminal_colors, TerminalColors::Inherit);

    // Partial legacy text used by profiling harnesses must parse cleanly.
    let partial = ClientPreferences::parse_legacy_gui_text(
        "# comment\nmotion=Natural\ncursor_trail=true\ncursor_effect=Ripple\n",
    )?;
    assert_eq!(partial.motion, MotionStyle::Natural);
    assert!(partial.cursor_trail);
    assert_eq!(partial.cursor_effect, CursorEffect::Ripple);
    assert_eq!(partial.window_density, WindowDensity::Comfortable);
    assert_eq!(partial.terminal_colors, TerminalColors::Inherit);

    for bad in [
        "",
        "   \n# only comment\n",
        "{broken",
        "not a key value line",
        "motion=Wild",
        "cursor_trail=maybe",
        "glass=1",
        "unknown_key=foo",
    ] {
        assert!(
            ClientPreferences::parse_legacy_gui_text(bad).is_err(),
            "expected strict legacy parser to reject {bad:?}"
        );
    }
    Ok(())
}

#[test]
fn window_density_and_terminal_colors_remain_independent_on_merge_and_reset() {
    let base = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        light_theme: LightTheme::Daylight,
        dark_theme: DarkTheme::Instrument,
        motion: MotionStyle::Natural,
        cursor_trail: false,
        cursor_effect: CursorEffect::Ripple,
        glass: false,
        window_density: WindowDensity::Compact,
        terminal_colors: TerminalColors::Daylight,
    };

    let gui_update = ClientPreferences {
        appearance: AppearanceChoice::Light,
        window_density: WindowDensity::Comfortable,
        terminal_colors: TerminalColors::Inherit,
        ..base
    };
    let desktop_merged = base.with_gui_fields_from(gui_update);
    assert_eq!(desktop_merged.appearance, AppearanceChoice::Light);
    assert_eq!(desktop_merged.window_density, WindowDensity::Comfortable);
    assert_eq!(desktop_merged.terminal_colors, TerminalColors::Daylight);

    let tui_update = ClientPreferences {
        motion: MotionStyle::Off,
        window_density: WindowDensity::Comfortable,
        terminal_colors: TerminalColors::Dark,
        ..base
    };
    let terminal_merged = base.with_tui_fields_from(tui_update);
    assert_eq!(terminal_merged.motion, MotionStyle::Off);
    assert_eq!(terminal_merged.terminal_colors, TerminalColors::Dark);
    assert_eq!(terminal_merged.window_density, WindowDensity::Compact);

    let desktop_reset = base.reset_gui_defaults();
    assert_eq!(desktop_reset.appearance, AppearanceChoice::System);
    assert_eq!(desktop_reset.window_density, WindowDensity::Comfortable);
    assert_eq!(desktop_reset.terminal_colors, TerminalColors::Daylight);

    let terminal_reset = base.reset_tui_defaults();
    assert_eq!(terminal_reset.appearance, AppearanceChoice::System);
    assert_eq!(terminal_reset.terminal_colors, TerminalColors::Inherit);
    assert_eq!(terminal_reset.window_density, WindowDensity::Compact);
}

#[test]
fn motion_durations_and_trail_respect_off_and_reduced_motion() {
    assert_eq!(
        MotionStyle::Snappy.duration(false),
        Some(Duration::from_millis(155))
    );
    assert_eq!(
        MotionStyle::Natural.duration(false),
        Some(Duration::from_millis(300))
    );
    assert_eq!(MotionStyle::Off.duration(false), None);
    for style in MotionStyle::ALL {
        assert_eq!(style.duration(true), None);
    }
    let no_trail = ClientPreferences {
        cursor_trail: false,
        ..ClientPreferences::default()
    };
    assert_eq!(no_trail.trail(false), None);
}

proptest! {
    #[test]
    fn prop_client_preferences_json_roundtrip(
        appearance in prop::sample::select(AppearanceChoice::ALL.to_vec()),
        light_theme in prop::sample::select(LightTheme::ALL.to_vec()),
        dark_theme in prop::sample::select(DarkTheme::ALL.to_vec()),
        motion in prop::sample::select(MotionStyle::ALL.to_vec()),
        cursor_trail in any::<bool>(),
        cursor_effect in prop::sample::select(CursorEffect::ALL.to_vec()),
        glass in any::<bool>(),
        window_density in prop::sample::select(WindowDensity::ALL.to_vec()),
        terminal_colors in prop::sample::select(TerminalColors::ALL.to_vec()),
    ) {
        let prefs = ClientPreferences {
            appearance,
            light_theme,
            dark_theme,
            motion,
            cursor_trail,
            cursor_effect,
            glass,
            window_density,
            terminal_colors,
        };
        let encoded = prefs.to_json_pretty().expect("serialize");
        let decoded = ClientPreferences::from_json_str(&encoded).expect("deserialize");
        prop_assert_eq!(decoded, prefs);
    }
}
