#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use baro_core::report::IncidentReport;
use baro_core::types::Lens;
use serde_json::Value;

struct CliSandbox {
    root: PathBuf,
}

impl CliSandbox {
    fn new(tag: &str) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "baro-cli-parity-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("config"))?;
        Ok(Self { root })
    }

    fn daemon_config_path(&self) -> PathBuf {
        self.root.join("config/baro/daemon.json")
    }

    // REASON(2026-12-27): Black-box CLI integration test executes the built `baro` binary in an isolated sandbox.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("BARO_HOSTS_PATH", self.root.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.root.join("lenses.json"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args)
            .output()
    }
}

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn f01_open_report_conflicts_with_once_and_rejects_non_tty_without_ansi_or_hang()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f01")?;
    let report_path = sb.root.join("ml-report.json");
    let report_str = report_path.to_str().ok_or("utf8 report path")?;

    let export = sb.run(&[
        "report", "export", "--demo", "--frames", "120", "--output", report_str, "--json",
    ])?;
    assert!(
        export.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );

    for args in [
        &["--open-report", report_str, "--once"][..],
        &["--once", "--open-report", report_str][..],
        &["--open-report", report_str, "--once", "--json"][..],
        &["--open-report", report_str][..],
    ] {
        let out = sb.run(args)?;
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(
            out.stdout.is_empty(),
            "{args:?} wrote stdout bytes (possible raw ANSI leak): {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("baro report inspect"),
            "{args:?} stderr should guide users to `baro report inspect`: {stderr}"
        );
        assert!(!stderr.contains('\x1b'), "{args:?} emitted ANSI on stderr");
    }
    Ok(())
}

#[test]
fn f02_once_host_lookup_sanitizes_private_endpoints_from_hosts_json_on_stderr()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f02")?;
    let private_unix = "unix:///private/vault/secret-node-999.sock";
    let private_tcp = "tcp://127.0.0.1:1";

    let add = sb.run(&[
        "hosts",
        "add",
        "secretbox",
        private_unix,
        private_tcp,
        "--json",
    ])?;
    assert!(
        add.status.success(),
        "hosts add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    for args in [
        &["-S", "secretbox", "--once"][..],
        &["-S", "secretbox", "--once", "--json"][..],
    ] {
        let out = sb.run(args)?;
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?} unexpectedly wrote stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("secretbox") && stderr.contains("baro hosts check"),
            "{args:?} stderr missing actionable guidance: {stderr}"
        );
        for secret in [
            "secret-node-999.sock",
            "/private/vault",
            "unix://",
            "tcp://",
            "127.0.0.1:1",
        ] {
            assert!(
                !stderr.contains(secret),
                "{args:?} leaked private endpoint `{secret}` on stderr: {stderr}"
            );
        }
    }

    Ok(())
}

#[test]
fn f02_literal_uri_malformed_hosts_tcp_status_and_peer_once_are_safe()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f02-extended")?;

    // Literal URIs must not echo derived socket filenames or raw addresses on stderr.
    for (args, forbidden) in [
        (
            &["-S", "unix:///private/private-payroll.sock", "--once"][..],
            &["private-payroll", "/private/", "unix://"][..],
        ),
        (
            &["-S", "tcp://127.0.0.1:1", "--once", "--json"][..],
            &["127.0.0.1:1", "tcp://"][..],
        ),
        (
            &["server", "status", "--tcp", "127.0.0.1:1"][..],
            &["127.0.0.1:1", "tcp://"][..],
        ),
    ] {
        let out = sb.run(args)?;
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert_eq!(out.stdout, b"");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for secret in forbidden {
            assert!(
                !stderr.contains(secret),
                "{args:?} leaked `{secret}` on stderr: {stderr}"
            );
        }
    }

    // `--peer` combined with `--once` must fail with usage exit code 2 instead of collecting local host.
    for args in [
        &["--peer", "tcp://127.0.0.1:1", "--once"][..],
        &["--peer", "secretbox", "--once", "--json"][..],
    ] {
        let out = sb.run(args)?;
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert_eq!(out.stdout, b"");
        assert!(String::from_utf8_lossy(&out.stderr).contains("Usage:"));
    }

    // Malformed hosts.json containing a raw endpoint string must not echo path or endpoint on stderr.
    let hosts_path = sb.root.join("hosts.json");
    let hosts_dir = sb.root.to_string_lossy().into_owned();
    fs::write(
        &hosts_path,
        r#"{"hosts":[{"label":"bad","endpoints":["tcp://10.22.33.44:badport"]}]}"#,
    )?;
    for args in [
        &["-S", "bad", "--once"][..],
        &["hosts", "list"][..],
        &["hosts", "check"][..],
    ] {
        let out = sb.run(args)?;
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert_eq!(out.stdout, b"");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for secret in ["10.22.33.44", "badport", hosts_dir.as_str()] {
            assert!(
                !stderr.contains(secret),
                "{args:?} leaked `{secret}` from malformed hosts.json: {stderr}"
            );
        }
    }
    Ok(())
}

#[test]
fn f03_and_f04_report_export_matches_history_peak_baseline_diagnosis_and_units()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f03-f04-peak")?;

    let history_out = sb.run(&["history", "--demo", "--peak", "--json"])?;
    assert!(
        history_out.status.success(),
        "history --peak failed: {}",
        String::from_utf8_lossy(&history_out.stderr)
    );
    let history_json: Value = serde_json::from_slice(&history_out.stdout)?;
    let expected_before = history_json
        .pointer("/before_ms")
        .and_then(Value::as_u64)
        .ok_or("missing history before_ms")?;
    let expected_after = history_json
        .pointer("/after_ms")
        .and_then(Value::as_u64)
        .ok_or("missing history after_ms")?;
    let expected_samples = history_json
        .pointer("/baseline_period/sample_count")
        .and_then(Value::as_u64)
        .ok_or("missing history baseline sample_count")?;

    let export_out = sb.run(&["report", "export", "--demo", "--frames", "120", "--json"])?;
    assert!(
        export_out.status.success(),
        "report export failed: {}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let export_str = String::from_utf8(export_out.stdout)?;
    let report = IncidentReport::from_json_str(&export_str)?;

    assert_eq!(report.requested_range.requested_lens, Lens::General);
    assert_eq!(report.baseline.selected_timestamp_ms, Some(expected_before));
    assert_eq!(
        report.baseline.candidate_sample_count as u64,
        expected_samples
    );
    let target = report
        .target_measurements
        .as_ref()
        .ok_or("missing target measurements")?;
    assert_eq!(target.timestamp_ms, expected_after);
    assert_eq!(target.effective_lens, Lens::General);
    assert_eq!(
        target.anomaly_title.as_deref(),
        Some("Possible I/O-limited GPU workload")
    );
    assert_eq!(target.memory_pressure.unit, "pts");
    assert_eq!(
        report
            .deltas
            .iter()
            .find(|d| d.metric == "memory.pressure")
            .map(|d| d.unit.as_str()),
        Some("pts")
    );
    assert_eq!(
        report.workloads.first().map(|w| w.application.as_str()),
        Some("python-script")
    );
    assert!(!export_str.contains("train_eval.py"));
    Ok(())
}

#[test]
fn f04_report_export_lens_supports_default_legacy_and_saved_lens_book_entries()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f04-lens")?;

    // Explicit built-in, case-insensitive, and legacy lens names all resolve cleanly.
    for (flag, expected_lens) in [
        ("default", Lens::General),
        ("Default", Lens::General),
        ("Auto", Lens::Auto),
        ("Compute", Lens::MlCompute),
        ("ml", Lens::MlCompute),
        ("Development", Lens::Agents),
        ("agents", Lens::Agents),
        ("Gaming", Lens::Gaming),
        ("Server", Lens::Server),
    ] {
        let out = sb.run(&[
            "report", "export", "--demo", "--frames", "20", "--lens", flag, "--json",
        ])?;
        assert!(
            out.status.success(),
            "--lens {flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = IncidentReport::from_json_str(&String::from_utf8(out.stdout)?)?;
        assert_eq!(
            parsed.requested_range.requested_lens, expected_lens,
            "unexpected lens for --lens {flag}"
        );
    }

    // Saved custom lens from LensBook resolves its base lens and flags custom thresholds.
    let create_lens = sb.run(&[
        "lenses",
        "create",
        "Postgres",
        "--from",
        "Server",
        "--memory-warning",
        "50",
    ])?;
    assert!(
        create_lens.status.success(),
        "lenses create failed: {}",
        String::from_utf8_lossy(&create_lens.stderr)
    );
    let custom_out = sb.run(&[
        "report", "export", "--demo", "--frames", "20", "--lens", "Postgres", "--json",
    ])?;
    assert!(
        custom_out.status.success(),
        "--lens Postgres failed: {}",
        String::from_utf8_lossy(&custom_out.stderr)
    );
    let custom_report = IncidentReport::from_json_str(&String::from_utf8(custom_out.stdout)?)?;
    assert_eq!(custom_report.requested_range.requested_lens, Lens::Server);
    assert!(
        custom_report
            .uncertainties
            .iter()
            .any(|note| note.code == "custom_lens_preset_thresholds"),
        "expected custom threshold uncertainty for custom LensBook profile"
    );

    // Unknown lens names return usage exit code 2.
    let unknown_lens = sb.run(&["report", "export", "--demo", "--lens", "no-such-lens"])?;
    assert_eq!(unknown_lens.status.code(), Some(2));
    assert_eq!(unknown_lens.stdout, b"");
    assert_ne!(unknown_lens.stderr, b"");
    Ok(())
}

#[test]
fn f04_saved_lens_named_general_and_auto_winner_thresholds_match_lens_book()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f04-general-auto")?;

    // A saved lens named `General` takes precedence over the built-in `general` alias.
    let create_general = sb.run(&[
        "lenses",
        "create",
        "General",
        "--from",
        "Server",
        "--memory-warning",
        "50",
    ])?;
    assert!(
        create_general.status.success(),
        "lenses create General failed: {}",
        String::from_utf8_lossy(&create_general.stderr)
    );
    let general_out = sb.run(&[
        "report", "export", "--demo", "--frames", "20", "--lens", "General", "--json",
    ])?;
    assert!(general_out.status.success());
    let general_rep = IncidentReport::from_json_str(&String::from_utf8(general_out.stdout)?)?;
    assert_eq!(general_rep.requested_range.requested_lens, Lens::Server);
    assert!(
        general_rep
            .uncertainties
            .iter()
            .any(|note| note.code == "custom_lens_preset_thresholds")
    );

    // `Default` remains fixed to Lens::General with preset thresholds.
    let default_out = sb.run(&[
        "report", "export", "--demo", "--frames", "20", "--lens", "Default", "--json",
    ])?;
    assert!(default_out.status.success());
    let default_rep = IncidentReport::from_json_str(&String::from_utf8(default_out.stdout)?)?;
    assert_eq!(default_rep.requested_range.requested_lens, Lens::General);
    assert!(
        !default_rep
            .uncertainties
            .iter()
            .any(|note| note.code == "custom_lens_preset_thresholds")
    );

    // A shadowed second visible profile with the same trigger (`compute`) cannot win Auto,
    // so `--lens Auto` must not falsely claim custom thresholds (matching LensBook::uses_custom_thresholds).
    let shadow_compute = sb.run(&[
        "lenses",
        "create",
        "ShadowCompute",
        "--from",
        "Compute",
        "--when",
        "compute",
        "--memory-warning",
        "50",
    ])?;
    assert!(shadow_compute.status.success());
    let auto_shadow_out = sb.run(&[
        "report", "export", "--demo", "--frames", "20", "--lens", "Auto", "--json",
    ])?;
    assert!(auto_shadow_out.status.success());
    let auto_shadow_rep =
        IncidentReport::from_json_str(&String::from_utf8(auto_shadow_out.stdout)?)?;
    assert!(
        !auto_shadow_rep
            .uncertainties
            .iter()
            .any(|note| note.code == "custom_lens_preset_thresholds"),
        "shadowed Compute trigger profile must not set custom_lens_preset_thresholds for Auto"
    );

    // Customizing the winning `Compute` profile DOES flag custom thresholds for `--lens Auto`.
    let edit_compute = sb.run(&["lenses", "edit", "Compute", "--memory-warning", "50"])?;
    assert!(edit_compute.status.success());
    let auto_winner_out = sb.run(&[
        "report", "export", "--demo", "--frames", "20", "--lens", "Auto", "--json",
    ])?;
    assert!(auto_winner_out.status.success());
    let auto_winner_rep =
        IncidentReport::from_json_str(&String::from_utf8(auto_winner_out.stdout)?)?;
    assert!(
        auto_winner_rep
            .uncertainties
            .iter()
            .any(|note| note.code == "custom_lens_preset_thresholds"),
        "winning Compute trigger profile with custom threshold must set custom_lens_preset_thresholds for Auto"
    );
    Ok(())
}

#[test]
fn f05_server_config_set_rejects_unbounded_values_with_exit_2_and_preserves_file()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f05")?;

    let valid = sb.run(&[
        "server",
        "config",
        "set",
        "--tick-ms",
        "500",
        "--history-frames",
        "300",
        "--json",
    ])?;
    assert!(
        valid.status.success(),
        "valid config set failed: {}",
        String::from_utf8_lossy(&valid.stderr)
    );
    let saved_bytes = fs::read(sb.daemon_config_path())?;

    for bad_args in [
        &["server", "config", "set", "--tick-ms", "49"][..],
        &["server", "config", "set", "--tick-ms", "60001"][..],
        &["server", "config", "set", "--tick-ms", "99999999"][..],
        &["server", "config", "set", "--history-frames", "0"][..],
        &["server", "config", "set", "--history-frames", "7201"][..],
        &["server", "config", "set", "--history-frames", "99999999"][..],
        &[
            "server",
            "config",
            "set",
            "--tick-ms",
            "99999999",
            "--history-frames",
            "99999999",
            "--json",
        ][..],
        &[
            "server",
            "config",
            "set",
            "--host",
            "lab",
            "--tick-ms",
            "99999999",
        ][..],
        &[
            "server",
            "config",
            "set",
            "--host",
            "lab",
            "--history-frames",
            "99999999",
        ][..],
    ] {
        let out = sb.run(bad_args)?;
        assert_eq!(out.status.code(), Some(2), "{bad_args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{bad_args:?} wrote stdout");
        assert!(!out.stderr.is_empty(), "{bad_args:?} missing stderr");
        assert_eq!(fs::read(sb.daemon_config_path())?, saved_bytes);
    }

    // Upper boundary values are accepted cleanly.
    let at_max = sb.run(&[
        "server",
        "config",
        "set",
        "--tick-ms",
        "60000",
        "--history-frames",
        "7200",
        "--json",
    ])?;
    assert!(
        at_max.status.success(),
        "boundary config set failed: {}",
        String::from_utf8_lossy(&at_max.stderr)
    );
    let parsed: Value = serde_json::from_slice(&at_max.stdout)?;
    assert_eq!(
        parsed.pointer("/saved/tick_ms").and_then(Value::as_u64),
        Some(60_000)
    );
    assert_eq!(
        parsed
            .pointer("/saved/history_frames")
            .and_then(Value::as_u64),
        Some(7_200)
    );

    Ok(())
}

#[test]
fn f05_legacy_daemon_config_remains_readable_recoverable_and_resettable()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f05-legacy")?;
    fs::create_dir_all(sb.root.join("config/baro"))?;

    // Legacy daemon.json files with larger previously-valid values remain inspectable,
    // recoverable via corrective `set`, and resettable via `reset`.
    let legacy_json = r#"{"tick_ms":120000,"history_frames":100000}"#;
    fs::write(sb.daemon_config_path(), legacy_json)?;
    let legacy_show = sb.run(&["server", "config", "show", "--json"])?;
    assert!(
        legacy_show.status.success(),
        "legacy show failed: {}",
        String::from_utf8_lossy(&legacy_show.stderr)
    );
    let shown: Value = serde_json::from_slice(&legacy_show.stdout)?;
    assert_eq!(
        shown.pointer("/saved/tick_ms").and_then(Value::as_u64),
        Some(120_000)
    );
    assert_eq!(
        shown
            .pointer("/saved/history_frames")
            .and_then(Value::as_u64),
        Some(100_000)
    );

    // Updating only tick_ms while legacy history_frames exceeds the write cap is rejected cleanly.
    let partial_legacy = sb.run(&["server", "config", "set", "--tick-ms", "1000"])?;
    assert_eq!(partial_legacy.status.code(), Some(2));
    assert_eq!(fs::read_to_string(sb.daemon_config_path())?, legacy_json);

    // Corrective set bringing both values within caps succeeds cleanly.
    let recover = sb.run(&[
        "server",
        "config",
        "set",
        "--tick-ms",
        "1000",
        "--history-frames",
        "900",
        "--json",
    ])?;
    assert!(
        recover.status.success(),
        "legacy recovery set failed: {}",
        String::from_utf8_lossy(&recover.stderr)
    );

    // Resetting a legacy daemon.json back to defaults also succeeds cleanly.
    fs::write(sb.daemon_config_path(), legacy_json)?;
    let reset = sb.run(&["server", "config", "reset", "--json"])?;
    assert!(
        reset.status.success(),
        "legacy reset failed: {}",
        String::from_utf8_lossy(&reset.stderr)
    );
    let reset_val: Value = serde_json::from_slice(&reset.stdout)?;
    assert_eq!(
        reset_val.pointer("/saved/tick_ms").and_then(Value::as_u64),
        Some(1_000)
    );
    assert_eq!(
        reset_val
            .pointer("/saved/history_frames")
            .and_then(Value::as_u64),
        Some(900)
    );
    Ok(())
}

#[test]
fn f02_uri_shaped_saved_labels_never_leak_endpoints() -> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f02-uri-labels")?;
    let hosts_path = sb.root.join("hosts.json");

    // Even if a saved host label in hosts.json is URI-, path-, or slashless-scheme-shaped,
    // CLI error/probe output must replace it with a generic endpoint placeholder.
    for (saved_label, saved_endpoint, secrets) in [
        (
            "unix:///private/saved-payroll.sock",
            "unix:///private/saved-payroll.sock",
            &["saved-payroll", "/private/", "unix://"][..],
        ),
        (
            "ssh:alice@payroll.internal",
            "unix:///private/ssh-payroll.sock",
            &["ssh:", "alice", "payroll.internal", "ssh-payroll"][..],
        ),
        (
            "TcP:payroll",
            "unix:///private/tcp-payroll.sock",
            &["TcP:", "tcp:", "payroll", "tcp-payroll"][..],
        ),
    ] {
        let _ = fs::remove_file(&hosts_path);
        let add_uri_label = sb.run(&["hosts", "add", saved_label, saved_endpoint])?;
        assert!(
            add_uri_label.status.success(),
            "hosts add URI-shaped label `{saved_label}` failed: {}",
            String::from_utf8_lossy(&add_uri_label.stderr)
        );
        for (args, expected_placeholder) in [
            (&["-S", saved_label, "--once"][..], "requested endpoint"),
            (
                &["history", "--host", saved_label][..],
                "requested endpoint",
            ),
            (&["hosts", "check", saved_label, "--json"][..], "endpoint"),
            (&["hosts", "check", "--json"][..], "endpoint"),
        ] {
            let out = sb.run(args)?;
            assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                combined.contains(expected_placeholder),
                "{args:?} missing placeholder `{expected_placeholder}`: {combined}"
            );
            for secret in secrets {
                assert!(
                    !combined.contains(secret),
                    "{args:?} leaked `{secret}`: {combined}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn f02_history_host_sanitizes_literal_uris_and_malformed_hosts()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = CliSandbox::new("f02-history-host")?;
    let hosts_path = sb.root.join("hosts.json");
    let hosts_dir = sb.root.to_string_lossy().into_owned();

    // Literal URI on `history --host` must not echo derived socket stem.
    let lit_hist = sb.run(&["history", "--host", "unix:///private/private-payroll.sock"])?;
    assert_eq!(lit_hist.status.code(), Some(1));
    assert_eq!(lit_hist.stdout, b"");
    let lit_err = String::from_utf8_lossy(&lit_hist.stderr);
    assert!(lit_err.contains("requested endpoint"));
    for secret in ["private-payroll", "/private/", "unix://"] {
        assert!(
            !lit_err.contains(secret),
            "history --host leaked `{secret}`: {lit_err}"
        );
    }

    // Malformed hosts.json on `history --host` must keep "Repair this file" without leaking paths/endpoints.
    fs::write(
        &hosts_path,
        r#"{"hosts":[{"label":"bad","endpoints":["tcp://10.22.33.44:badport"]}]}"#,
    )?;
    for args in [
        &["history", "--host", "bad"][..],
        &["history", "--host", "tcp://127.0.0.1:1"][..],
    ] {
        let out = sb.run(args)?;
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert_eq!(out.stdout, b"");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("Repair this file"), "{args:?}: {stderr}");
        for secret in ["10.22.33.44", "badport", hosts_dir.as_str()] {
            assert!(
                !stderr.contains(secret),
                "{args:?} leaked `{secret}` from malformed hosts.json: {stderr}"
            );
        }
    }
    Ok(())
}
