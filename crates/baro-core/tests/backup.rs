//! Portable settings backup schema, validation and restore preview (`#32`).

use std::collections::BTreeSet;

use baro_core::backup::{
    BackupError, BackupMeta, BackupSection, ConflictPolicy, CurrentSettings, EntryAction,
    EntryStatus, ExportSelection, RestoreSelection, SETTINGS_BACKUP_SCHEMA, SectionSet,
    SettingsBackup, build_backup, is_portable, plan_restore, preview_restore,
};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::preferences::{
    AppearanceChoice, ClientPreferences, CursorEffect, DarkTheme, LightTheme, MotionStyle,
    TerminalColors, WindowDensity,
};
use baro_core::profiles::{LensBook, LensConfig, Profile};
use baro_core::types::{HostId, Lens};
use proptest::prelude::*;

const EID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn meta() -> BackupMeta {
    BackupMeta {
        created_at_ms: 1_700_000_000_000,
        app_version: String::from("0.1.0"),
        source_os: String::from("linux"),
    }
}

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

fn host(label: &str, uris: &[&str]) -> TestResult<HostEntry> {
    Ok(HostEntry {
        label: HostId::new(label)?,
        endpoints: uris
            .iter()
            .map(|u| Endpoint::parse(u))
            .collect::<Result<_, _>>()?,
        icon: None,
    })
}

fn custom_settings() -> TestResult<CurrentSettings> {
    let mut config = LensConfig::default();
    let mut build = Profile::preset(Lens::General);
    build.name = String::from("Build farm");
    build.filter = String::from("cargo");
    config.profiles.push(build);
    config.hide_auto = true;
    config
        .peer_hosts
        .insert(String::from("registry:lab"), String::from("Build farm"));
    config
        .hosts
        .insert(String::from("lab"), String::from("Development"));
    Ok(CurrentSettings {
        preferences: ClientPreferences {
            motion: MotionStyle::Natural,
            window_density: WindowDensity::Compact,
            terminal_colors: TerminalColors::Dark,
            ..ClientPreferences::default()
        },
        lenses: LensBook::try_from(config)?,
        hosts: HostRegistry {
            hosts: vec![
                host(
                    "lab",
                    &[
                        "unix:///run/user/1000/baro.sock",
                        &format!("pair://{EID}?host_id=lab"),
                        "tcp://10.0.0.5:7878",
                        "ssh://me@lab.example.com:2222",
                    ],
                )?,
                host("paired-only", &[&format!("pair://{EID}")])?,
                host("ci", &["tcp://ci.example.com:7878"])?,
            ],
            ..HostRegistry::default()
        },
    })
}

fn export_all(current: &CurrentSettings) -> Result<SettingsBackup, BackupError> {
    build_backup(current, &ExportSelection::default(), meta()).map(|(backup, _)| backup)
}

fn backup_json(body: &str) -> String {
    format!(
        r#"{{"schema":"{SETTINGS_BACKUP_SCHEMA}","created_at_ms":1,"app_version":"0.1.0","source_os":"linux",{body}}}"#
    )
}

fn parse_err(raw: &str) -> Option<BackupError> {
    SettingsBackup::from_json_str(raw).err()
}

fn code(raw: &str) -> &'static str {
    parse_err(raw).map_or("ok", |err| err.code())
}

#[test]
fn export_round_trips_and_carries_only_portable_routes() {
    let current = custom_settings().unwrap();
    let (backup, report) = build_backup(&current, &ExportSelection::default(), meta()).unwrap();
    let json = backup.to_json_pretty().unwrap();

    assert!(json.contains(SETTINGS_BACKUP_SCHEMA));
    assert!(
        !json.contains("unix://"),
        "machine-local sockets must never export"
    );
    assert!(!json.contains("pair://"), "device trust must never export");
    assert!(
        !json.contains(EID),
        "pairing endpoint ids must never export"
    );
    assert!(
        !json.contains("daemon"),
        "daemon settings are not part of a backup"
    );

    let reparsed = SettingsBackup::from_json_str(&json).unwrap();
    assert_eq!(reparsed, backup);
    assert_eq!(reparsed.sections(), SectionSet::all());
    assert_eq!(reparsed.preferences(), Some(&current.preferences));
    assert_eq!(
        reparsed.lenses().unwrap().profiles,
        current.lenses.config().profiles
    );

    let labels: Vec<&str> = reparsed.hosts().iter().map(|h| h.label.as_str()).collect();
    assert_eq!(labels, ["lab", "ci"]);
    assert_eq!(report.omitted_hosts, ["paired-only"]);
    let omitted: Vec<(&str, &str)> = report
        .omitted_endpoints
        .iter()
        .map(|o| (o.host.as_str(), o.scheme))
        .collect();
    assert_eq!(
        omitted,
        [("lab", "unix"), ("lab", "pair"), ("paired-only", "pair")]
    );
    assert_eq!(
        report.hosts.first().map(|h| h.endpoints.clone()),
        Some(vec![
            String::from("tcp://10.0.0.5:7878"),
            String::from("ssh://me@lab.example.com:2222"),
        ])
    );
}

#[test]
fn export_honors_section_and_host_selection() {
    let current = custom_settings().unwrap();
    let selection = ExportSelection {
        sections: SectionSet::parse_list("preferences,hosts").unwrap(),
        hosts: Some(BTreeSet::from([String::from("ci")])),
    };
    let (backup, _) = build_backup(&current, &selection, meta()).unwrap();
    assert!(backup.lenses().is_none());
    assert!(backup.host_preferences().is_none());
    assert_eq!(backup.hosts().len(), 1);

    let unknown = ExportSelection {
        sections: SectionSet::all(),
        hosts: Some(BTreeSet::from([String::from("nope")])),
    };
    assert_eq!(
        build_backup(&current, &unknown, meta()).unwrap_err(),
        BackupError::UnknownHost(String::from("nope"))
    );
    let none = ExportSelection {
        sections: SectionSet::empty(),
        hosts: None,
    };
    assert_eq!(
        build_backup(&current, &none, meta()).unwrap_err(),
        BackupError::NothingSelected
    );
}

#[test]
fn rejects_incompatible_and_malformed_documents() {
    let v2 = r#"{"schema":"baro.settings_backup.v2","created_at_ms":1}"#;
    assert_eq!(code(v2), "incompatible_schema");
    assert!(
        parse_err(v2)
            .unwrap()
            .to_string()
            .contains("unsupported backup version")
    );
    let report = r#"{"schema":"baro.incident_report.v1"}"#;
    assert_eq!(code(report), "incompatible_schema");
    assert!(
        parse_err(report)
            .unwrap()
            .to_string()
            .contains("not a Baro settings backup")
    );

    assert_eq!(code("{\"hosts\": [}"), "malformed");
    assert_eq!(code("[1, 2]"), "malformed");
    assert_eq!(code("{}"), "malformed");
    assert_eq!(code(r#"{"schema": 1}"#), "malformed");
    assert_eq!(code(&backup_json(r#""surprise":true"#)), "malformed");
    assert_eq!(
        code(&backup_json(r#""preferences":{},"preferences":{}"#)),
        "malformed"
    );
    assert_eq!(
        parse_err(&backup_json(
            r#""host_preferences":{"peer_hosts":{"local":"Development","local":"Gaming"}}"#
        ))
        .unwrap()
        .code(),
        "malformed"
    );
    let empty = format!(
        r#"{{"schema":"{SETTINGS_BACKUP_SCHEMA}","created_at_ms":1,"app_version":"x","source_os":"linux"}}"#
    );
    assert_eq!(parse_err(&empty).unwrap(), BackupError::Empty);
    let huge = " ".repeat(baro_core::backup::MAX_BACKUP_BYTES + 1);
    assert_eq!(code(&huge), "too_large");
}

#[test]
fn rejects_duplicate_hosts_invalid_and_excluded_endpoints() {
    let dup = backup_json(
        r#""hosts":[{"label":"lab","endpoints":["tcp://a.example:1"]},{"label":"lab","endpoints":["tcp://b.example:1"]}]"#,
    );
    assert_eq!(
        parse_err(&dup).unwrap(),
        BackupError::DuplicateHost(String::from("lab"))
    );

    let bad = backup_json(r#""hosts":[{"label":"lab","endpoints":["tcp://a.example:0"]}]"#);
    assert_eq!(code(&bad), "invalid_endpoint");

    let unix = backup_json(r#""hosts":[{"label":"lab","endpoints":["unix:///tmp/x.sock"]}]"#);
    assert_eq!(
        parse_err(&unix).unwrap(),
        BackupError::ExcludedEndpoint {
            host: String::from("lab"),
            scheme: "unix"
        }
    );
    let pair = backup_json(&format!(
        r#""hosts":[{{"label":"lab","endpoints":["pair://{EID}"]}}]"#
    ));
    assert_eq!(code(&pair), "excluded_endpoint");

    let none = backup_json(r#""hosts":[{"label":"lab","endpoints":[]}]"#);
    assert_eq!(code(&none), "invalid_host");
    let spaced = backup_json(r#""hosts":[{"label":" lab","endpoints":["tcp://a.example:1"]}]"#);
    assert_eq!(code(&spaced), "invalid_host");
}

#[test]
fn rejects_missing_lens_references_and_duplicate_lenses() {
    let lens = serde_json::to_string(&Profile::preset(Lens::Gaming)).unwrap();
    let missing = backup_json(&format!(
        r#""lenses":{{"hide_auto":false,"profiles":[{lens}]}},"host_preferences":{{"peer_hosts":{{"registry:lab":"Ghost"}}}}"#
    ));
    assert_eq!(
        parse_err(&missing).unwrap(),
        BackupError::MissingLensReference {
            key: String::from("registry:lab"),
            lens: String::from("Ghost")
        }
    );
    let dup = backup_json(&format!(
        r#""lenses":{{"hide_auto":false,"profiles":[{lens},{lens}]}}"#
    ));
    assert_eq!(
        parse_err(&dup).unwrap(),
        BackupError::DuplicateLens(String::from("Gaming"))
    );
    let bad_key = backup_json(r#""host_preferences":{"peer_hosts":{"nope:x":"Gaming"}}"#);
    assert_eq!(code(&bad_key), "invalid_host_preference");
}

#[test]
fn preview_classifies_entries_and_policies_decide_conflicts() {
    let source = custom_settings().unwrap();
    let backup = export_all(&source).unwrap();
    let selection = RestoreSelection::everything_in(&backup);

    // Fresh machine: everything is added or updates a default, nothing conflicts.
    let fresh = CurrentSettings::default();
    let plan = plan_restore(&backup, &fresh, &selection, ConflictPolicy::Fail).unwrap();
    assert_eq!(plan.diff.counts.conflicts, 0, "{:#?}", plan.diff.entries);
    assert!(!plan.diff.is_blocked());
    assert_eq!(plan.preferences, Some(source.preferences));
    let restored = plan.lenses.clone().unwrap();
    assert_eq!(restored.config().profiles, source.lenses.config().profiles);
    assert_eq!(
        restored.config().peer_hosts,
        source.lenses.config().peer_hosts
    );
    let hosts = plan.hosts.clone().unwrap();
    assert_eq!(hosts.list().len(), 2);
    assert!(hosts.is_inactive("lab") && hosts.is_inactive("ci"));
    assert_eq!(hosts.active_registry().list(), []);
    assert!(
        hosts
            .list()
            .iter()
            .flat_map(|h| &h.endpoints)
            .all(baro_core::backup::is_portable)
    );
    assert_eq!(plan.diff.included_hosts.len(), 2);

    // Customized machine: differing customized values conflict.
    let mut local = fresh.clone();
    local.preferences.motion = MotionStyle::Off;
    local.hosts = HostRegistry {
        hosts: vec![
            host(
                "ci",
                &[&format!("pair://{EID}"), "tcp://old-ci.example.com:7878"],
            )
            .unwrap(),
        ],
        ..HostRegistry::default()
    };
    let fail = plan_restore(&backup, &local, &selection, ConflictPolicy::Fail).unwrap();
    assert!(fail.diff.is_blocked());
    assert!(fail.diff.blocked_reason().unwrap().contains("conflict"));
    assert!(!fail.has_writes(), "a blocked plan never carries writes");
    let motion = fail
        .diff
        .entries
        .iter()
        .find(|e| e.key == "motion")
        .unwrap();
    assert_eq!(motion.status, EntryStatus::Conflict);
    assert_eq!(motion.action, EntryAction::BlocksRestore);
    let density = fail
        .diff
        .entries
        .iter()
        .find(|e| e.key == "window_density")
        .unwrap();
    assert_eq!(density.status, EntryStatus::Updated);
    assert_eq!(fail.diff.counts_for(BackupSection::Hosts).conflicts, 1);
    assert_eq!(fail.diff.counts_for(BackupSection::Hosts).added, 1);

    let skip = plan_restore(&backup, &local, &selection, ConflictPolicy::Skip).unwrap();
    assert!(!skip.diff.is_blocked());
    let prefs = skip.preferences.unwrap();
    assert_eq!(prefs.motion, MotionStyle::Off, "skip keeps the local value");
    assert_eq!(prefs.window_density, WindowDensity::Compact);
    let ci = skip.hosts.as_ref().unwrap().get("ci").unwrap().clone();
    assert_eq!(ci.endpoints.len(), 2, "skip leaves the local host alone");

    let over = plan_restore(&backup, &local, &selection, ConflictPolicy::Overwrite).unwrap();
    assert_eq!(over.preferences.unwrap().motion, MotionStyle::Natural);
    let ci = over.hosts.as_ref().unwrap().get("ci").unwrap().clone();
    let uris: Vec<String> = ci.endpoints.iter().map(ToString::to_string).collect();
    assert_eq!(
        uris,
        [
            format!("pair://{EID}"),
            String::from("tcp://ci.example.com:7878")
        ],
        "overwrite replaces portable routes but keeps local trust routes"
    );
}

#[test]
fn applying_a_plan_is_idempotent() {
    let backup = export_all(&custom_settings().unwrap()).unwrap();
    let selection = RestoreSelection::everything_in(&backup);
    let mut local = CurrentSettings::default();
    local.preferences.motion = MotionStyle::Off;
    let plan = plan_restore(&backup, &local, &selection, ConflictPolicy::Overwrite).unwrap();
    let after = CurrentSettings {
        preferences: plan.preferences.unwrap_or(local.preferences),
        lenses: plan.lenses.clone().unwrap_or(local.lenses.clone()),
        hosts: plan.hosts.clone().unwrap_or(local.hosts.clone()),
    };
    let again = plan_restore(&backup, &after, &selection, ConflictPolicy::Fail).unwrap();
    assert!(!again.has_writes(), "{:#?}", again.diff.entries);
    assert_eq!(again.diff.counts.conflicts, 0);
    assert_eq!(again.diff.counts.added, 0);
    assert!(
        again
            .diff
            .entries
            .iter()
            .all(|e| e.status == EntryStatus::Unchanged)
    );
}

#[test]
fn host_preferences_without_lenses_report_missing_references() {
    let backup = export_all(&custom_settings().unwrap()).unwrap();
    let selection = RestoreSelection {
        sections: SectionSet::parse_list("host_preferences").unwrap(),
        hosts: None,
    };
    let diff = preview_restore(
        &backup,
        &CurrentSettings::default(),
        &selection,
        ConflictPolicy::Overwrite,
    )
    .unwrap();
    assert!(diff.is_blocked());
    assert_eq!(diff.missing_lens_references.len(), 1);
    assert_eq!(
        diff.missing_lens_references
            .first()
            .map(|m| m.lens.as_str()),
        Some("Build farm")
    );
    assert!(diff.blocked_reason().unwrap().contains("Build farm"));
}

#[test]
fn lens_order_and_customized_lenses_conflict() {
    let backup = export_all(&custom_settings().unwrap()).unwrap();
    let selection = RestoreSelection {
        sections: SectionSet::parse_list("lenses").unwrap(),
        hosts: None,
    };
    let mut config = LensConfig::default();
    config.profiles.reverse();
    if let Some(agents) = config.profiles.iter_mut().find(|p| p.name == "Development") {
        agents.hidden = true;
    }
    let local = CurrentSettings {
        lenses: LensBook::try_from(config).unwrap(),
        ..CurrentSettings::default()
    };
    let skip = plan_restore(&backup, &local, &selection, ConflictPolicy::Skip).unwrap();
    let order = skip
        .diff
        .entries
        .iter()
        .find(|e| e.key == "Lens order")
        .unwrap();
    assert_eq!(order.status, EntryStatus::Conflict);
    let agents = skip
        .diff
        .entries
        .iter()
        .find(|e| e.key == "Development")
        .unwrap();
    assert_eq!(agents.status, EntryStatus::Conflict);
    let merged = skip.lenses.unwrap();
    let names: Vec<&str> = merged
        .config()
        .profiles
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["Server", "Gaming", "Compute", "Development", "Build farm"]
    );
    assert!(
        merged
            .config()
            .profiles
            .iter()
            .any(|p| p.name == "Development" && p.hidden)
    );
}

#[test]
fn selection_must_match_backup_contents() {
    let current = custom_settings().unwrap();
    let selection = ExportSelection {
        sections: SectionSet::parse_list("preferences").unwrap(),
        hosts: None,
    };
    let (backup, _) = build_backup(&current, &selection, meta()).unwrap();
    let wants_hosts = RestoreSelection {
        sections: SectionSet::parse_list("preferences,hosts").unwrap(),
        hosts: None,
    };
    assert_eq!(
        preview_restore(&backup, &current, &wants_hosts, ConflictPolicy::Fail).unwrap_err(),
        BackupError::SectionNotInBackup(BackupSection::Hosts)
    );
    let full = export_all(&current).unwrap();
    let unknown = RestoreSelection {
        sections: SectionSet::parse_list("hosts").unwrap(),
        hosts: Some(BTreeSet::from([String::from("paired-only")])),
    };
    assert_eq!(
        preview_restore(&full, &current, &unknown, ConflictPolicy::Fail).unwrap_err(),
        BackupError::UnknownHost(String::from("paired-only"))
    );
    assert_eq!(
        SectionSet::parse_list("prefs").unwrap_err().code(),
        "unknown_section"
    );
    assert_eq!(
        SectionSet::parse_list("host-preferences, lenses").unwrap(),
        [BackupSection::HostPreferences, BackupSection::Lenses]
            .into_iter()
            .collect()
    );
    assert_eq!(
        "OVERWRITE".parse::<ConflictPolicy>(),
        Ok(ConflictPolicy::Overwrite)
    );
}

#[test]
fn export_deduplicates_portable_endpoints_and_enforces_size_limit() {
    let mut current = custom_settings().unwrap();
    current.hosts.upsert(
        host(
            "dup",
            &[
                "tcp://10.0.0.9:7878",
                "ssh://me@dup.example.com",
                "tcp://10.0.0.9:7878",
            ],
        )
        .unwrap(),
    );
    let (backup, _) = build_backup(&current, &ExportSelection::default(), meta()).unwrap();
    let dup = backup
        .hosts()
        .iter()
        .find(|h| h.label.as_str() == "dup")
        .unwrap();
    assert_eq!(dup.endpoints.len(), 2);
    let bytes = backup.to_validated_json_bytes().unwrap();
    let reparsed = SettingsBackup::from_json_str(std::str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(reparsed, backup);

    // Oversized export (> 1 MiB) fails cleanly before writing.
    let mut big = CurrentSettings::default();
    let mut cfg = LensConfig::default();
    let huge_filter = "x".repeat(60_000);
    for idx in 0..20 {
        let mut profile = Profile::preset(Lens::General);
        profile.name = format!("Lens {idx}");
        profile.filter.clone_from(&huge_filter);
        cfg.profiles.push(profile);
    }
    big.lenses = LensBook::try_from(cfg).unwrap();
    let err = build_backup(&big, &ExportSelection::default(), meta()).unwrap_err();
    assert_eq!(err.code(), "too_large");
}

#[test]
fn merge_lenses_preserves_local_only_positions_without_unpreviewed_reorder() {
    let mut local_cfg = LensConfig {
        hide_auto: false,
        profiles: vec![
            {
                let mut custom = Profile::preset(Lens::General);
                custom.name = String::from("Custom");
                custom
            },
            Profile::preset(Lens::Agents),
            Profile::preset(Lens::MlCompute),
        ],
        ..LensConfig::default()
    };
    let local = CurrentSettings {
        lenses: LensBook::try_from(local_cfg.clone()).unwrap(),
        ..CurrentSettings::default()
    };
    let incoming_same = CurrentSettings {
        lenses: LensBook::try_from(LensConfig {
            hide_auto: false,
            profiles: vec![
                Profile::preset(Lens::Agents),
                Profile::preset(Lens::MlCompute),
            ],
            ..LensConfig::default()
        })
        .unwrap(),
        ..CurrentSettings::default()
    };
    let backup_same = export_all(&incoming_same).unwrap();
    let plan = plan_restore(
        &backup_same,
        &local,
        &RestoreSelection {
            sections: SectionSet::parse_list("lenses").unwrap(),
            hosts: None,
        },
        ConflictPolicy::Fail,
    )
    .unwrap();
    assert!(
        plan.lenses.is_none(),
        "local-only Custom must stay in place when common order is unchanged: {:#?}",
        plan.lenses
    );

    // Adding a new lens positioned before Development keeps Custom at index 0 and is idempotent.
    let mut build = Profile::preset(Lens::General);
    build.name = String::from("Build farm");
    let incoming_new = CurrentSettings {
        lenses: LensBook::try_from(LensConfig {
            hide_auto: false,
            profiles: vec![
                build,
                Profile::preset(Lens::Agents),
                Profile::preset(Lens::MlCompute),
            ],
            ..LensConfig::default()
        })
        .unwrap(),
        ..CurrentSettings::default()
    };
    let backup_new = export_all(&incoming_new).unwrap();
    let plan = plan_restore(
        &backup_new,
        &local,
        &RestoreSelection {
            sections: SectionSet::parse_list("lenses").unwrap(),
            hosts: None,
        },
        ConflictPolicy::Fail,
    )
    .unwrap();
    let merged = plan.lenses.unwrap();
    let names: Vec<&str> = merged
        .config()
        .profiles
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, ["Custom", "Build farm", "Development", "Compute"]);
    local_cfg = merged.config().clone();
    let after = CurrentSettings {
        lenses: LensBook::try_from(local_cfg).unwrap(),
        ..CurrentSettings::default()
    };
    let second = plan_restore(
        &backup_new,
        &after,
        &RestoreSelection {
            sections: SectionSet::parse_list("lenses").unwrap(),
            hosts: None,
        },
        ConflictPolicy::Fail,
    )
    .unwrap();
    assert!(second.lenses.is_none(), "second restore must be idempotent");
}

#[test]
fn legacy_and_structured_host_preferences_trigger_conflict_handling() {
    // Local legacy hosts["lab"] = "Gaming" vs incoming peer_hosts["registry:lab"] = "Server".
    let mut local_cfg = LensConfig::default();
    local_cfg
        .hosts
        .insert(String::from("lab"), String::from("Gaming"));
    let local = CurrentSettings {
        lenses: LensBook::try_from(local_cfg).unwrap(),
        hosts: HostRegistry {
            hosts: vec![host("lab", &["tcp://10.0.0.5:7878"]).unwrap()],
            ..HostRegistry::default()
        },
        ..CurrentSettings::default()
    };
    let incoming_peer = SettingsBackup::from_json_str(&backup_json(
        r#""host_preferences":{"peer_hosts":{"registry:lab":"Server"}}"#,
    ))
    .unwrap();
    let sel = RestoreSelection::everything_in(&incoming_peer);
    let fail = plan_restore(&incoming_peer, &local, &sel, ConflictPolicy::Fail).unwrap();
    assert!(fail.diff.is_blocked());
    assert_eq!(fail.diff.counts.conflicts, 1);

    let skip = plan_restore(&incoming_peer, &local, &sel, ConflictPolicy::Skip).unwrap();
    assert!(
        skip.lenses.is_none(),
        "skip must preserve legacy hosts[lab]=Gaming"
    );

    let over = plan_restore(&incoming_peer, &local, &sel, ConflictPolicy::Overwrite).unwrap();
    let book = over.lenses.unwrap();
    assert_eq!(
        book.config()
            .peer_hosts
            .get("registry:lab")
            .map(String::as_str),
        Some("Server")
    );
    assert!(
        !book.config().hosts.contains_key("lab"),
        "overwrite clears superseded legacy key"
    );

    // Mirror: local peer_hosts["registry:lab"] = "Gaming" vs incoming legacy hosts["lab"] = "Server".
    let mut local_peer_cfg = LensConfig::default();
    local_peer_cfg
        .peer_hosts
        .insert(String::from("registry:lab"), String::from("Gaming"));
    let local_peer = CurrentSettings {
        lenses: LensBook::try_from(local_peer_cfg).unwrap(),
        hosts: local.hosts.clone(),
        ..CurrentSettings::default()
    };
    let incoming_legacy = SettingsBackup::from_json_str(&backup_json(
        r#""host_preferences":{"hosts":{"lab":"Server"}}"#,
    ))
    .unwrap();
    let sel_legacy = RestoreSelection::everything_in(&incoming_legacy);
    let fail2 = plan_restore(
        &incoming_legacy,
        &local_peer,
        &sel_legacy,
        ConflictPolicy::Fail,
    )
    .unwrap();
    assert!(fail2.diff.is_blocked());
    assert_eq!(fail2.diff.counts.conflicts, 1);
    let skip2 = plan_restore(
        &incoming_legacy,
        &local_peer,
        &sel_legacy,
        ConflictPolicy::Skip,
    )
    .unwrap();
    assert!(skip2.lenses.is_none());
    let over2 = plan_restore(
        &incoming_legacy,
        &local_peer,
        &sel_legacy,
        ConflictPolicy::Overwrite,
    )
    .unwrap();
    let book2 = over2.lenses.unwrap();
    assert_eq!(
        book2.config().hosts.get("lab").map(String::as_str),
        Some("Server")
    );
    assert!(!book2.config().peer_hosts.contains_key("registry:lab"));
}

#[test]
fn restoring_a_saved_host_with_a_legacy_choice_keeps_the_same_named_alias_choice() {
    let mut local_cfg = LensConfig::default();
    local_cfg
        .peer_hosts
        .insert(String::from("alias:lab"), String::from("Gaming"));
    let local = CurrentSettings {
        lenses: LensBook::try_from(local_cfg).unwrap(),
        ..CurrentSettings::default()
    };
    let incoming = SettingsBackup::from_json_str(&backup_json(
        r#""host_preferences":{"hosts":{"lab":"Server"}},"hosts":[{"label":"lab","endpoints":["tcp://10.0.0.5:7878"]}]"#,
    ))
    .unwrap();
    let plan = plan_restore(
        &incoming,
        &local,
        &RestoreSelection::everything_in(&incoming),
        ConflictPolicy::Overwrite,
    )
    .unwrap();
    let book = plan.lenses.unwrap();
    let config = book.config();
    assert_eq!(
        config.peer_hosts.get("alias:lab").map(String::as_str),
        Some("Gaming"),
        "the alias choice is independent of the restored saved host"
    );
    assert_eq!(config.hosts.get("lab").map(String::as_str), Some("Server"));
    assert_eq!(plan.diff.counts.conflicts, 0);
    let sections: Vec<BackupSection> = plan.diff.entries.iter().map(|e| e.section).collect();
    assert_eq!(
        sections,
        [BackupSection::HostPreferences, BackupSection::Hosts]
    );
}

#[test]
fn host_filter_never_collapses_all_selected_to_unrestricted() {
    let mut current = custom_settings().unwrap();
    let filter = baro_core::backup::host_filter([("ci", true)]);
    assert_eq!(filter, Some(BTreeSet::from([String::from("ci")])));
    // Another client adds a new host before export runs.
    current
        .hosts
        .upsert(host("unreviewed", &["tcp://10.0.0.99:7878"]).unwrap());
    let (backup, _) = build_backup(
        &current,
        &ExportSelection {
            sections: SectionSet::all(),
            hosts: filter,
        },
        meta(),
    )
    .unwrap();
    let labels: Vec<&str> = backup.hosts().iter().map(|h| h.label.as_str()).collect();
    assert_eq!(labels, ["ci"]);
}

#[test]
fn tcp_hosts_accept_one_dns_root_dot() {
    let uri = "tcp://lab.example.com.:47621";
    let endpoint = Endpoint::parse(uri).unwrap();
    assert_eq!(endpoint.to_string(), uri);
    for bad in [
        "tcp://.:47621",
        "tcp://..:47621",
        "tcp://lab.example.com..:47621",
        "tcp://lab..example.com:47621",
        "tcp://.example.com:47621",
        "tcp://lab-.:47621",
        "tcp://[::1].:47621",
    ] {
        assert!(Endpoint::parse(bad).is_err(), "{bad}");
    }
    assert!(Endpoint::is_tailnet_or_lan_host("lab.tail1.ts.net."));
    assert!(!Endpoint::is_tailnet_or_lan_host("lab.example.com."));
}

#[test]
fn rejects_malformed_tcp_authorities_and_accepts_ipv6() {
    for bad in [
        "tcp://lab:bad:443",
        "tcp://::1:443",
        "tcp://[not-ipv6]:443",
        "tcp://lab:+443",
        "tcp://lab?x:443",
        "tcp://.bad:443",
        "tcp://-bad:443",
        "tcp://:443",
        "tcp://lab:0",
        "tcp://lab:99999",
    ] {
        let doc = backup_json(&format!(
            r#""hosts":[{{"label":"lab","endpoints":["{bad}"]}}]"#
        ));
        assert_eq!(
            code(&doc),
            "invalid_endpoint",
            "expected rejection for {bad}"
        );
    }
    let ipv6 = backup_json(r#""hosts":[{"label":"v6","endpoints":["tcp://[::1]:47621"]}]"#);
    let parsed = SettingsBackup::from_json_str(&ipv6).unwrap();
    assert_eq!(
        parsed
            .hosts()
            .first()
            .and_then(|h| h.endpoints.first())
            .map(ToString::to_string),
        Some(String::from("tcp://[::1]:47621"))
    );
}

#[derive(Debug, Clone)]
struct GeneratedHost {
    label: &'static str,
    route_mask: u8,
    tcp_port: Option<u16>,
    icon: Option<&'static str>,
    inactive: bool,
}

fn arb_prefs() -> impl Strategy<Value = ClientPreferences> {
    (
        prop::sample::select(AppearanceChoice::ALL.to_vec()),
        prop::sample::select(LightTheme::ALL.to_vec()),
        prop::sample::select(DarkTheme::ALL.to_vec()),
        prop::sample::select(MotionStyle::ALL.to_vec()),
        any::<bool>(),
        prop::sample::select(CursorEffect::ALL.to_vec()),
        any::<bool>(),
        prop::sample::select(WindowDensity::ALL.to_vec()),
        prop::sample::select(TerminalColors::ALL.to_vec()),
    )
        .prop_map(
            |(
                appearance,
                light_theme,
                dark_theme,
                motion,
                cursor_trail,
                cursor_effect,
                glass,
                window_density,
                terminal_colors,
            )| ClientPreferences {
                appearance,
                light_theme,
                dark_theme,
                motion,
                cursor_trail,
                cursor_effect,
                glass,
                window_density,
                terminal_colors,
            },
        )
}

fn arb_host(label: &'static str) -> impl Strategy<Value = Option<GeneratedHost>> {
    prop::option::of((
        0_u8..16_u8,
        prop::option::of(40_000_u16..40_020_u16),
        prop::sample::select(vec![None, Some("gpu"), Some("server")]),
        any::<bool>(),
    ))
    .prop_map(move |opt| {
        opt.map(|(route_mask, tcp_port, icon, inactive)| GeneratedHost {
            label,
            route_mask,
            tcp_port,
            icon,
            inactive,
        })
    })
}

fn build_generated_hosts(
    pair_eid: &str,
    specs: [Option<GeneratedHost>; 3],
) -> Result<HostRegistry, TestCaseError> {
    let mut hosts = HostRegistry::default();
    for spec in specs.into_iter().flatten() {
        let parse = |uri: String| {
            Endpoint::parse(&uri)
                .map_err(|err| TestCaseError::fail(format!("generated endpoint: {err:?}")))
        };
        let mut endpoints = Vec::new();
        if spec.route_mask & 1 != 0 {
            endpoints.push(parse(format!("unix:///run/baro/{}.sock", spec.label))?);
        }
        if spec.route_mask & 2 != 0 {
            endpoints.push(parse(format!("pair://{pair_eid}?host_id={}", spec.label))?);
        }
        if let Some(port) = spec.tcp_port {
            let tcp = parse(format!("tcp://{}.example.com:{port}", spec.label))?;
            endpoints.push(tcp.clone());
            if spec.route_mask & 4 != 0 {
                endpoints.push(tcp);
            }
        }
        if spec.route_mask & 8 != 0 {
            endpoints.push(parse(format!("ssh://ops@{}.example.com:2222", spec.label))?);
        }
        if endpoints.is_empty() {
            endpoints.push(parse(format!("pair://{pair_eid}"))?);
        }
        hosts.upsert(HostEntry {
            label: HostId::new(spec.label)
                .map_err(|err| TestCaseError::fail(format!("generated label: {err:?}")))?,
            endpoints,
            icon: spec.icon.map(str::to_owned),
        });
        if spec.inactive {
            hosts.mark_inactive(spec.label);
        }
    }
    Ok(hosts)
}

fn arb_settings(
    pair_eid: &'static str,
    custom_name: &'static str,
) -> impl Strategy<Value = Result<CurrentSettings, TestCaseError>> {
    (
        arb_prefs(),
        any::<bool>(),
        Just(vec![
            Lens::Agents,
            Lens::MlCompute,
            Lens::Gaming,
            Lens::Server,
        ])
        .prop_shuffle(),
        prop::collection::vec(
            (any::<bool>(), prop::sample::select(vec!["", "cargo", "py"])),
            4..=4,
        ),
        any::<bool>(),
        0_usize..5,
        0_usize..5,
        any::<bool>(),
        arb_host("lab"),
        arb_host("ci"),
        arb_host("edge"),
    )
        .prop_map(
            move |(
                preferences,
                hide_auto,
                preset_order,
                preset_mods,
                include_custom,
                peer_lab_idx,
                legacy_lab_idx,
                set_legacy_lab,
                h_lab,
                h_ci,
                h_edge,
            )| {
                let mut profiles: Vec<Profile> = preset_order
                    .into_iter()
                    .zip(preset_mods)
                    .map(|(base, (hidden, filter))| {
                        let mut p = Profile::preset(base);
                        p.hidden = hidden;
                        filter.clone_into(&mut p.filter);
                        p
                    })
                    .collect();
                if include_custom {
                    let mut custom = Profile::preset(Lens::General);
                    custom_name.clone_into(&mut custom.name);
                    custom.filter = String::from("worker");
                    profiles.push(custom);
                }
                let pick_lens = |idx: usize| -> String {
                    profiles
                        .get(idx % profiles.len())
                        .map_or_else(|| String::from("Development"), |p| p.name.clone())
                };
                let mut cfg = LensConfig {
                    hide_auto,
                    profiles: profiles.clone(),
                    ..LensConfig::default()
                };
                cfg.peer_hosts
                    .insert(String::from("registry:lab"), pick_lens(peer_lab_idx));
                if set_legacy_lab {
                    cfg.hosts
                        .insert(String::from("lab"), pick_lens(legacy_lab_idx));
                }
                Ok(CurrentSettings {
                    preferences,
                    lenses: LensBook::try_from(cfg)
                        .map_err(|err| TestCaseError::fail(format!("generated lenses: {err:?}")))?,
                    hosts: build_generated_hosts(pair_eid, [h_lab, h_ci, h_edge])?,
                })
            },
        )
}

fn verify_policy_restore(
    backup: &SettingsBackup,
    local: &CurrentSettings,
    selection: &RestoreSelection,
    policy: ConflictPolicy,
) -> Result<CurrentSettings, TestCaseError> {
    let plan = plan_restore(backup, local, selection, policy)
        .map_err(|err| TestCaseError::fail(format!("plan failed: {err:?}")))?;
    prop_assert!(!plan.diff.is_blocked());
    let applied = CurrentSettings {
        preferences: plan.preferences.unwrap_or(local.preferences),
        lenses: plan.lenses.clone().unwrap_or_else(|| local.lenses.clone()),
        hosts: plan.hosts.clone().unwrap_or_else(|| local.hosts.clone()),
    };

    for local_host in local.hosts.list() {
        let expected_non_portable: Vec<&Endpoint> = local_host
            .endpoints
            .iter()
            .filter(|e| !is_portable(e))
            .collect();
        let actual = applied.hosts.get(local_host.label.as_str());
        prop_assert!(actual.is_some());
        if let Some(actual) = actual {
            let actual_non_portable: Vec<&Endpoint> = actual
                .endpoints
                .iter()
                .filter(|e| !is_portable(e))
                .collect();
            prop_assert_eq!(actual_non_portable, expected_non_portable);
        }
    }

    for entry in plan
        .diff
        .entries
        .iter()
        .filter(|e| e.section == BackupSection::Hosts && e.action == EntryAction::Write)
    {
        prop_assert!(applied.hosts.is_inactive(&entry.key));
    }

    if policy == ConflictPolicy::Skip {
        for entry in plan
            .diff
            .entries
            .iter()
            .filter(|e| e.status == EntryStatus::Conflict)
        {
            prop_assert_eq!(entry.action, EntryAction::KeepLocal);
        }
    }
    Ok(applied)
}

const LOCAL_EID: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_backup_export_restore_preserves_trust_inactivity_and_idempotence(
        source in arb_settings(EID, "Build farm"),
        local in arb_settings(LOCAL_EID, "Local only"),
    ) {
        let (source, local) = (source?, local?);
        let (backup, report) =
            build_backup(&source, &ExportSelection::default(), meta()).expect("export");
        let json = backup.to_json_pretty().expect("serialize");

        // Security boundary: local sockets and pairing trust never leak into backups.
        prop_assert!(!json.contains("unix://"));
        prop_assert!(!json.contains("pair://"));
        prop_assert!(!json.contains(EID));

        let reparsed = SettingsBackup::from_json_str(&json).expect("reparse");
        prop_assert_eq!(&reparsed, &backup);

        for entry in backup.hosts() {
            prop_assert!(entry.endpoints.iter().all(is_portable));
            let unique: BTreeSet<String> =
                entry.endpoints.iter().map(ToString::to_string).collect();
            prop_assert_eq!(unique.len(), entry.endpoints.len());
        }
        for src_host in source.hosts.list() {
            let has_portable = src_host.endpoints.iter().any(is_portable);
            prop_assert_eq!(
                backup.hosts().iter().any(|h| h.label == src_host.label),
                has_portable
            );
            prop_assert_eq!(
                report
                    .omitted_hosts
                    .iter()
                    .any(|label| label == src_host.label.as_str()),
                !has_portable
            );
        }

        let selection = RestoreSelection::everything_in(&backup);

        // Fail policy: blocked plans never carry partial file writes, and tally matches entries.
        let fail_plan =
            plan_restore(&backup, &local, &selection, ConflictPolicy::Fail).expect("fail plan");
        let count_status = |st: EntryStatus| {
            fail_plan
                .diff
                .entries
                .iter()
                .filter(|e| e.status == st)
                .count()
        };
        prop_assert_eq!(fail_plan.diff.counts.added, count_status(EntryStatus::Added));
        prop_assert_eq!(
            fail_plan.diff.counts.updated,
            count_status(EntryStatus::Updated)
        );
        prop_assert_eq!(
            fail_plan.diff.counts.unchanged,
            count_status(EntryStatus::Unchanged)
        );
        prop_assert_eq!(
            fail_plan.diff.counts.conflicts,
            count_status(EntryStatus::Conflict)
        );
        if fail_plan.diff.is_blocked() {
            prop_assert!(!fail_plan.has_writes());
        }

        // Skip and Overwrite must preserve local trust routes and keep written hosts inactive.
        let _ = verify_policy_restore(&backup, &local, &selection, ConflictPolicy::Skip)?;
        let applied =
            verify_policy_restore(&backup, &local, &selection, ConflictPolicy::Overwrite)?;

        // Applying Overwrite makes an immediate Fail re-plan a clean zero-write no-op.
        let again = plan_restore(&backup, &applied, &selection, ConflictPolicy::Fail)
            .expect("idempotent replan");
        prop_assert!(!again.diff.is_blocked());
        prop_assert!(!again.has_writes());
        prop_assert_eq!(again.diff.counts.conflicts, 0);
        prop_assert_eq!(again.diff.counts.added, 0);
        prop_assert_eq!(again.diff.counts.updated, 0);
        prop_assert!(
            again
                .diff
                .entries
                .iter()
                .all(|e| e.status == EntryStatus::Unchanged)
        );
    }
}
