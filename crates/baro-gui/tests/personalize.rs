//! Black-box checks for local appearance and motion preferences.

use std::time::{Duration, Instant};

use baro_gui::personalize::{
    AppearanceChoice, CursorEffect, CursorTrail, DarkTheme, LightTheme, MotionStyle,
    Personalization, Transition,
};
use baro_gui::theme::{Density, GuiThemeMode, SystemAppearance};

#[test]
fn light_and_dark_theme_choices_resolve_independently() {
    let prefs = Personalization {
        light_theme: LightTheme::Daylight,
        dark_theme: DarkTheme::Native,
        ..Personalization::default()
    };
    let light = prefs.resolve_theme(SystemAppearance::Light);
    assert_eq!(
        (light.mode, light.appearance),
        (GuiThemeMode::Daylight, SystemAppearance::Light)
    );
    let dark = prefs.resolve_theme(SystemAppearance::Dark);
    assert_eq!(
        (dark.mode, dark.appearance),
        (GuiThemeMode::Native, SystemAppearance::Dark)
    );

    let forced = Personalization {
        appearance: AppearanceChoice::Dark,
        dark_theme: DarkTheme::Instrument,
        ..prefs
    };
    let resolved = forced.resolve_theme(SystemAppearance::Light);
    assert_eq!(
        (resolved.mode, resolved.appearance),
        (GuiThemeMode::Dark, SystemAppearance::Dark)
    );
}

#[test]
fn motion_styles_respect_reduced_motion_and_off() {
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
        assert_eq!(
            style.duration(true),
            None,
            "{style:?} must pause under reduced motion"
        );
    }
    let no_trail = Personalization {
        cursor_trail: false,
        ..Personalization::default()
    };
    assert_eq!(no_trail.trail(false), None);
}

#[test]
fn preferences_round_trip_and_ignore_garbage() {
    let prefs = Personalization {
        motion: MotionStyle::Natural,
        cursor_trail: false,
        cursor_effect: CursorEffect::Ripple,
        appearance: AppearanceChoice::Light,
        light_theme: LightTheme::Daylight,
        dark_theme: DarkTheme::Instrument,
        density: Density::Compact,
        glass: false,
    };
    assert_eq!(Personalization::from_text(&prefs.to_text()), prefs);
    let junk = Personalization::from_text("motion=Wild\nglass=maybe\nnot a line\n\u{0}=x");
    assert_eq!(junk, Personalization::default());
}

#[test]
fn preferences_save_and_load_from_disk() {
    let dir = std::env::temp_dir().join(format!("baro-prefs-{}", std::process::id()));
    let path = dir.join("nested").join("gui-preferences");
    let prefs = Personalization {
        motion: MotionStyle::Off,
        ..Personalization::default()
    };
    prefs.save(&path).expect("save prefs");
    assert_eq!(Personalization::load(&path), prefs);
    assert_eq!(
        Personalization::load(&dir.join("missing")),
        Personalization::default()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transitions_are_interruptible_without_jumps_and_settle() {
    let t0 = Instant::now();
    let mut rail = Transition::settled(1.0);
    assert!(!rail.is_animating(t0));
    rail.retarget(0.0, t0, Some(Duration::from_millis(200)));
    let mid = t0 + Duration::from_millis(100);
    let at_mid = rail.value_at(mid);
    assert!(at_mid > 0.0 && at_mid < 1.0);
    // Reversing mid-flight starts from the current value rather than snapping.
    rail.retarget(1.0, mid, Some(Duration::from_millis(200)));
    assert!((rail.value_at(mid) - at_mid).abs() < 1e-4);
    let done = mid + Duration::from_millis(250);
    assert!((rail.value_at(done) - 1.0).abs() < 1e-6);
    assert!(
        !rail.is_animating(done),
        "settled transitions must stop requesting frames"
    );
    rail.retarget(0.0, done, None);
    assert!(rail.value_at(done).abs() < 1e-6, "motion off snaps");
}

#[test]
fn cursor_trail_is_directional_transient_and_dormant_when_off() {
    let t0 = Instant::now();
    let mut trail = CursorTrail::default();
    trail.record(
        0.2,
        0.6,
        CursorEffect::Wake,
        t0,
        Some(Duration::from_millis(155)),
    );
    let frame = trail
        .frame(t0 + Duration::from_millis(50))
        .expect("trail visible while moving");
    assert!(frame.to_ratio > frame.from_ratio);
    assert!(frame.progress > 0.0 && frame.progress < 1.0);
    assert!(
        trail.frame(t0 + Duration::from_millis(200)).is_none(),
        "trail fades out"
    );

    trail.record(0.6, 0.1, CursorEffect::Ripple, t0, None);
    assert!(trail.frame(t0).is_none(), "no trail without motion");
}

#[test]
fn disabling_motion_settles_an_in_flight_reveal_immediately() {
    let now = Instant::now();
    let mut value = Transition::settled(0.);
    value.retarget(1., now, Some(Duration::from_millis(300)));
    value.retarget(1., now, None);
    assert!(!value.is_animating(now));
    assert!((value.value_at(now) - 1.).abs() < f32::EPSILON);
}
