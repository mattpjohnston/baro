use baro_core::profiles::{LensBook, LensConfig};
use baro_core::sim::{SimCollector, SimScenario};

#[test]
fn auto_explains_the_visible_winner_and_the_default_fallback() {
    let mut sim = SimCollector::with_scenario(5, SimScenario::GamingStutter);
    let frame = sim.preseed_history(1).pop().unwrap();
    let mut config = LensConfig::default();
    config.profiles.retain(|p| p.name == "Gaming");
    let profile = config.profiles.first_mut().unwrap();
    profile.name = "Latency".into();
    let book = LensBook::try_from(config.clone()).unwrap();
    assert_eq!(book.label(book.resolved(1, &frame)), "Latency");
    assert_eq!(book.auto_reason(&frame), "Latency · Frame timing available");

    config.profiles.first_mut().unwrap().hidden = true;
    let book = LensBook::try_from(config).unwrap();
    assert_eq!(book.resolved(1, &frame), 0);
    assert_eq!(
        book.auto_reason(&frame),
        "Default · No visible rule matched"
    );
}
