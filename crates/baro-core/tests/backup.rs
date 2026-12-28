//! Portable settings backup schema, validation and restore preview (`#32`).

use std::collections::BTreeSet;

use baro_core::backup::{
    BackupError, BackupMeta, BackupSection, ConflictPolicy, CurrentSettings, EntryAction,
    EntryStatus, ExportSelection, RestoreSelection, SETTINGS_BACKUP_SCHEMA, SectionSet,
    SettingsBackup, build_backup, plan_restore, preview_restore,
};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::preferences::{ClientPreferences, MotionStyle, TerminalColors, WindowDensity};
use baro_core::profiles::{LensBook, LensConfig, Profile};
use baro_core::types::{HostId, Lens};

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
