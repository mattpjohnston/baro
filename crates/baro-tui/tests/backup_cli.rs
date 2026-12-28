//! Black-box `baro backup export|validate|preview|restore` tests against isolated config dirs (`#32`).

use std::fs;
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use baro_core::profiles::{LensBook, LensConfig, Profile};
use baro_core::types::Lens;
use serde_json::Value;

const EID: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// One isolated "machine": its own config dir, lenses and hosts files.
struct Machine {
    root: PathBuf,
}

impl Machine {
    fn create(name: &str) -> io::Result<Self> {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "baro-backup-cli-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config/baro"))?;
        Ok(Self { root })
    }

    fn file(&self, name: &str) -> PathBuf {
        match name {
            "preferences.json" => self.root.join("config/baro/preferences.json"),
            other => self.root.join(other),
        }
    }

    fn write(&self, name: &str, body: &str) -> io::Result<()> {
        fs::write(self.file(name), body)
    }

    fn read(&self, name: &str) -> Option<Vec<u8>> {
        fs::read(self.file(name)).ok()
    }

    // REASON(2026-12-28): Black-box CLI test runs the built `baro` binary inside an isolated config root.
    #[expect(clippy::disallowed_types)]
    fn baro(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .args(args)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("HOME", &self.root)
            .env("BARO_HOSTS_PATH", self.file("hosts.json"))
            .env("BARO_LENSES_PATH", self.file("lenses.json"))
            .env_remove("BARO_PREFS_PATH")
            .env_remove("BARO_GUI_PREFS_PATH")
            .output()
    }

    fn json(&self, args: &[&str], expect_code: i32) -> Result<Value, Box<dyn std::error::Error>> {
        let out = self.baro(args)?;
        assert_eq!(
            out.status.code(),
            Some(expect_code),
            "{args:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn seed_source(machine: &Machine) -> Result<(), Box<dyn std::error::Error>> {
    machine.write(
        "preferences.json",
        r#"{"motion":"natural","window_density":"compact","terminal_colors":"dark"}"#,
    )?;
    let mut render = Profile::preset(Lens::General);
    render.name = String::from("Render");
    render.filter = String::from("blender");
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    config.profiles.push(render);
    config
        .peer_hosts
        .insert(String::from("registry:lab"), String::from("Render"));
    config
        .peer_hosts
        .insert(String::from("local"), String::from("Development"));
    let book = LensBook::try_from(config)?;
    machine.write("lenses.json", &serde_json::to_string_pretty(&book)?)?;
    machine.write(
        "hosts.json",
        &format!(
            r#"{{"hosts":[
                {{"label":"lab","endpoints":[{{"Unix":"/run/user/1000/baro.sock"}},{{"Pair":{{"endpoint_id":"{EID}"}}}},{{"Tcp":{{"host":"10.0.0.5","port":7878}}}}],"icon":null}},
                {{"label":"trusted-only","endpoints":[{{"Pair":{{"endpoint_id":"{EID}"}}}}],"icon":null}},
                {{"label":"ci","endpoints":[{{"Ssh":{{"target":"me@ci.example.com","port":2222,"remote_bin":null}}}}],"icon":null}}
            ]}}"#
        ),
    )?;
    Ok(())
}

fn export(source: &Machine) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let file = source.root.join("settings-backup.json");
    let report = source.json(
        &["backup", "export", "--file", path_str(&file), "--json"],
        0,
    )?;
    assert_eq!(at(&report, "/ok"), true);
    Ok(file)
}

fn at(value: &Value, pointer: &str) -> Value {
    value.pointer(pointer).cloned().unwrap_or(Value::Null)
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap_or_default()
}

#[test]
fn export_validate_preview_restore_round_trip_between_machines() -> TestResult {
    let source = Machine::create("source")?;
    seed_source(&source)?;
    let file = source.root.join("settings-backup.json");
    let report = source.json(
        &["backup", "export", "--file", path_str(&file), "--json"],
        0,
    )?;
    assert_eq!(at(&report, "/schema"), "baro.settings_backup.v1");
    assert_eq!(at(&report, "/report/omitted_hosts/0"), "trusted-only");
    assert_eq!(
        at(&report, "/report/hosts/0/endpoints/0"),
        "tcp://10.0.0.5:7878"
    );

    let text = fs::read_to_string(&file)?;
    for forbidden in ["unix://", "pair://", EID, "/run/user", "Unix", "Pair"] {
        assert!(
            !text.contains(forbidden),
            "backup leaked {forbidden:?}:\n{text}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
    }

    let validated = source.json(
        &["backup", "validate", "--file", path_str(&file), "--json"],
        0,
    )?;
    assert_eq!(at(&validated, "/summary/lenses"), 5);
    assert_eq!(at(&validated, "/summary/host_preferences"), 2);

    let target = Machine::create("target")?;
    let preview = target.json(
        &["backup", "preview", "--file", path_str(&file), "--json"],
        0,
    )?;
    assert_eq!(at(&preview, "/ok"), true);
    assert_eq!(at(&preview, "/will_write"), true);
    assert_eq!(at(&preview, "/diff/counts/conflicts"), 0);
    assert_eq!(target.read("hosts.json"), None, "preview never writes");

    let unconfirmed = target.baro(&["backup", "restore", "--file", path_str(&file)])?;
    assert_eq!(unconfirmed.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unconfirmed.stderr).contains("--yes"));
    assert_eq!(
        target.read("hosts.json"),
        None,
        "restore without --yes never writes"
    );

    let restored = target.json(
        &[
            "backup",
            "restore",
            "--file",
            path_str(&file),
            "--yes",
            "--json",
        ],
        0,
    )?;
    assert_eq!(
        at(&restored, "/written"),
        serde_json::json!(["preferences", "lenses", "hosts"])
    );
    let prefs: Value =
        serde_json::from_slice(&target.read("preferences.json").unwrap_or_default())?;
    assert_eq!(at(&prefs, "/motion"), "natural");
    let hosts = String::from_utf8(target.read("hosts.json").unwrap_or_default())?;
    assert!(hosts.contains("10.0.0.5") && hosts.contains("ci.example.com"));
    assert!(!hosts.contains("Pair") && !hosts.contains("Unix"));
    let listed = target.json(&["lenses", "list", "--json"], 0)?;
    assert!(listed.to_string().contains("Render"));

    let again = target.json(
        &["backup", "preview", "--file", path_str(&file), "--json"],
        0,
    )?;
    assert_eq!(
        at(&again, "/will_write"),
        false,
        "a second restore has nothing to do"
    );
    Ok(())
}

#[test]
fn conflicts_follow_the_policy_and_fail_leaves_files_untouched() -> TestResult {
    let source = Machine::create("conflict-src")?;
    seed_source(&source)?;
    let file = export(&source)?;
    let target = Machine::create("conflict-dst")?;
    target.write("preferences.json", r#"{"motion":"off"}"#)?;
    let before = target.read("preferences.json");

    let preview = target.json(
        &["backup", "preview", "--file", path_str(&file), "--json"],
        3,
    )?;
    assert_eq!(at(&preview, "/ok"), false);
    assert_eq!(at(&preview, "/exit_code"), 3);
    assert_eq!(at(&preview, "/diff/counts/conflicts"), 1);
    assert!(
        at(&preview, "/blocked_reason")
            .as_str()
            .unwrap_or_default()
            .contains("conflict")
    );

    let failed = target.json(
        &[
            "backup",
            "restore",
            "--file",
            path_str(&file),
            "--yes",
            "--json",
        ],
        3,
    )?;
    assert_eq!(at(&failed, "/written"), serde_json::json!([]));
    assert_eq!(target.read("preferences.json"), before);
    assert_eq!(target.read("lenses.json"), None);

    target.json(
        &[
            "backup",
            "restore",
            "--file",
            path_str(&file),
            "--yes",
            "--on-conflict",
            "skip",
            "--include",
            "preferences",
            "--json",
        ],
        0,
    )?;
    let prefs: Value =
        serde_json::from_slice(&target.read("preferences.json").unwrap_or_default())?;
    assert_eq!(at(&prefs, "/motion"), "off", "skip keeps the local value");
    assert_eq!(at(&prefs, "/window_density"), "compact");

    target.json(
        &[
            "backup",
            "restore",
            "--file",
            path_str(&file),
            "--yes",
            "--on-conflict",
            "overwrite",
            "--json",
        ],
        0,
    )?;
    let prefs: Value =
        serde_json::from_slice(&target.read("preferences.json").unwrap_or_default())?;
    assert_eq!(at(&prefs, "/motion"), "natural");

    let text = target.baro(&["backup", "preview", "--file", path_str(&file)])?;
    assert_eq!(text.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&text.stdout).contains("Nothing to restore"));
    Ok(())
}

#[test]
fn invalid_backups_exit_2_with_structured_codes() -> TestResult {
    let machine = Machine::create("invalid")?;
    let cases = [
        ("malformed.json", String::from("{\"schema\": "), "malformed"),
        (
            "future.json",
            String::from(r#"{"schema":"baro.settings_backup.v9","created_at_ms":1}"#),
            "incompatible_schema",
        ),
        (
            "dup.json",
            String::from(
                r#"{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"x","source_os":"linux","hosts":[{"label":"a","endpoints":["tcp://a.example:1"]},{"label":"a","endpoints":["tcp://b.example:1"]}]}"#,
            ),
            "duplicate_host",
        ),
        (
            "unix.json",
            String::from(
                r#"{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"x","source_os":"linux","hosts":[{"label":"a","endpoints":["unix:///tmp/x.sock"]}]}"#,
            ),
            "excluded_endpoint",
        ),
    ];
    for (name, body, code) in cases {
        let path = machine.root.join(name);
        fs::write(&path, body)?;
        for command in ["validate", "preview"] {
            let out = machine.json(&["backup", command, "--file", path_str(&path), "--json"], 2)?;
            assert_eq!(at(&out, "/ok"), false);
            assert_eq!(at(&out, "/error/code"), code, "{name} {command}");
        }
    }
    let missing = machine.root.join("missing.json");
    let out = machine.json(
        &["backup", "validate", "--file", path_str(&missing), "--json"],
        1,
    )?;
    assert_eq!(at(&out, "/error/code"), "io");

    let bad_section = machine.baro(&[
        "backup",
        "export",
        "--file",
        path_str(&missing),
        "--include",
        "secrets",
    ])?;
    assert_eq!(bad_section.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_section.stderr).contains("unknown section"));
    Ok(())
}

#[test]
fn export_refuses_to_replace_without_force() -> TestResult {
    let machine = Machine::create("force")?;
    let file = machine.root.join("existing.json");
    fs::write(&file, "keep me")?;
    let out = machine.baro(&["backup", "export", "--file", path_str(&file)])?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--force"));
    assert_eq!(fs::read_to_string(&file)?, "keep me");
    let out = machine.baro(&["backup", "export", "--file", path_str(&file), "--force"])?;
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Never included"));
    Ok(())
}

#[test]
fn restoring_hosts_never_opens_a_connection() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let machine = Machine::create("no-network")?;
    let file = machine.root.join("hosts-only.json");
    fs::write(
        &file,
        format!(
            r#"{{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"x","source_os":"windows","hosts":[{{"label":"listener","endpoints":["tcp://127.0.0.1:{port}"]}}]}}"#
        ),
    )?;
    machine.json(
        &[
            "backup",
            "restore",
            "--file",
            path_str(&file),
            "--yes",
            "--json",
        ],
        0,
    )?;
    assert!(
        String::from_utf8(machine.read("hosts.json").unwrap_or_default())?.contains("listener")
    );
    let listed = machine.json(&["hosts", "list", "--json"], 0)?;
    assert_eq!(at(&listed, "/hosts/0/inactive"), true);
    let text_list = machine.baro(&["hosts", "list"])?;
    assert!(String::from_utf8_lossy(&text_list.stdout).contains("[inactive]"));
    match listener.accept() {
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
        Ok((_, peer)) => {
            return Err(format!("restore connected to the imported host from {peer}").into());
        }
        Err(err) => return Err(err.into()),
    }
    let enabled = machine.json(&["hosts", "enable", "listener", "--json"], 0)?;
    assert_eq!(at(&enabled, "/enabled"), true);
    let listed_after = machine.json(&["hosts", "list", "--json"], 0)?;
    assert_eq!(at(&listed_after, "/hosts/0/inactive"), Value::Null);
    Ok(())
}

#[test]
fn bulk_hosts_check_never_dials_an_inactive_restored_host() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let machine = Machine::create("bulk-check")?;
    let file = machine.root.join("hosts-only.json");
    fs::write(
        &file,
        format!(
            r#"{{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"x","source_os":"linux","hosts":[{{"label":"restored","endpoints":["tcp://127.0.0.1:{port}"]}}]}}"#
        ),
    )?;
    let restore = [
        "backup",
        "restore",
        "--file",
        path_str(&file),
        "--yes",
        "--json",
    ];
    machine.json(&restore, 0)?;

    let report = machine.json(&["hosts", "check", "--json"], 0)?;
    assert_eq!(at(&report, "/checked"), 0);
    assert_eq!(at(&report, "/failed"), 0);
    assert_eq!(at(&report, "/skipped_inactive/0"), "restored");
    let text = machine.baro(&["hosts", "check"])?;
    assert_eq!(text.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("SKIP restored"), "{stdout}");
    assert!(
        matches!(listener.accept(), Err(ref err) if err.kind() == io::ErrorKind::WouldBlock),
        "bulk check must open no connection to an inactive host"
    );

    // Naming the host is an explicit request, which also proves the listener sees real dials.
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if listener.accept().is_ok() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    });
    machine.json(&["hosts", "check", "restored", "--json"], 1)?;
    assert!(server.join().unwrap_or(false), "explicit check dials");
    Ok(())
}

#[test]
fn help_documents_sections_policies_and_exit_codes() -> TestResult {
    let machine = Machine::create("help")?;
    let out = machine.baro(&["backup", "--help"])?;
    let help = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "export",
        "validate",
        "preview",
        "restore",
        "host_preferences",
        "overwrite",
        "Exit codes",
        "3  Conflicts",
    ] {
        assert!(help.contains(needle), "missing {needle:?} in:\n{help}");
    }
    let restore = machine.baro(&["backup", "restore", "--help"])?;
    let restore_help = String::from_utf8_lossy(&restore.stdout);
    assert!(restore_help.contains("--yes") && restore_help.contains("--on-conflict"));
    Ok(())
}
