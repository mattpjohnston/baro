// REASON(2026-12-31): CLI/TUI integration tests spawn the local baro/barod binaries with isolated temp dirs.
#![allow(clippy::disallowed_types, clippy::unwrap_used, clippy::expect_used)]

mod common;

#[cfg(unix)]
use std::fs;
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::explain::{EXPLAIN_ERROR_SCHEMA_ID, EXPLAIN_SCHEMA_ID, ExplainReport};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, CgroupSample, NonNegF32, Percent, PsiMetric};
use baro_tui::app::AppState;
use baro_tui::theme::{ThemeKind, ThemePalette};
use common::{assert_no_box_corners, render_to_string};

fn baro_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_baro"))
}

#[cfg(unix)]
fn barod_bin() -> PathBuf {
    baro_bin().parent().expect("bin dir").join("barod")
}

#[cfg(unix)]
fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base = if std::path::Path::new("/var/tmp").is_dir() {
        std::path::Path::new("/var/tmp")
    } else {
        std::path::Path::new("/tmp")
    };
    let dir = base.join(format!("baro-explain-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("mkdir temp dir");
    dir
}

#[test]
fn cli_explain_demo_outputs_valid_schema_and_redacts_errors() {
    let healthy = Command::new(baro_bin())
        .args(["explain", "--demo", "--one-line"])
        .output()
        .expect("run healthy one-line");
    assert!(healthy.status.success());
    let h_line = String::from_utf8_lossy(&healthy.stdout);
    assert!(h_line.starts_with("Healthy headroom · "), "got {h_line}");
    assert_eq!(h_line.lines().count(), 1);

    let peak_json = Command::new(baro_bin())
        .args([
            "explain",
            "--demo",
            "--demo-scenario",
            "ml",
            "--peak",
            "--json",
        ])
        .output()
        .expect("run peak json");
    assert!(peak_json.status.success());
    let report: ExplainReport = serde_json::from_slice(&peak_json.stdout).expect("parse explain");
    assert_eq!(report.schema, EXPLAIN_SCHEMA_ID);
    assert!(report.read_only);
    assert!(report.fresh);
    assert!(report.verdict.is_bottleneck());
    assert_eq!(report.verdict.headline, "Storage saturation");
    assert!(
        report
            .one_line
            .starts_with("Possible I/O-limited GPU workload"),
        "got {}",
        report.one_line
    );

    let agents_peak = Command::new(baro_bin())
        .args([
            "explain",
            "--demo",
            "--demo-scenario",
            "agents",
            "--peak",
            "--one-line",
        ])
        .output()
        .expect("run agents peak one-line");
    assert!(agents_peak.status.success());
    let agents_line = String::from_utf8_lossy(&agents_peak.stdout);
    assert!(
        agents_line.starts_with("High memory pressure"),
        "got {agents_line}"
    );
    assert!(!agents_line.contains("Healthy headroom"));

    let ml_peak_text = Command::new(baro_bin())
        .args(["explain", "--demo", "--demo-scenario", "ml", "--peak"])
        .output()
        .expect("run ml peak text");
    assert!(ml_peak_text.status.success());
    let ml_text = String::from_utf8_lossy(&ml_peak_text.stdout);
    assert!(
        ml_text.contains("Possible I/O-limited GPU workload"),
        "got {ml_text}"
    );
    assert!(
        ml_text.contains("Verdict   Storage saturation"),
        "got {ml_text}"
    );
    assert!(ml_text.contains("read-heavy"), "got {ml_text}");

    let text_out = Command::new(baro_bin())
        .args(["explain", "--demo", "--demo-scenario", "gaming", "--peak"])
        .output()
        .expect("run text");
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert_no_box_corners(&text);
    assert!(text.contains("Frame pacing spike"), "got {text}");
}

#[test]
fn cli_explain_redacts_errors_and_exit_codes() {
    let bad_uri = Command::new(baro_bin())
        .args(["explain", "ftp://secret-host.invalid", "--json"])
        .output()
        .expect("run bad uri");
    assert_eq!(bad_uri.status.code(), Some(2));
    let raw = String::from_utf8_lossy(&bad_uri.stdout);
    assert!(!raw.contains("secret-host.invalid"));
    assert!(!raw.contains("ftp://"));
    let val: serde_json::Value = serde_json::from_str(&raw).expect("error json");
    assert_eq!(
        val.get("schema").and_then(serde_json::Value::as_str),
        Some(EXPLAIN_ERROR_SCHEMA_ID)
    );

    let missing_sock = Command::new(baro_bin())
        .args([
            "explain",
            "--socket",
            "/var/tmp/baro-explain-missing-secret.sock",
            "--json",
        ])
        .output()
        .expect("run missing socket");
    assert_eq!(missing_sock.status.code(), Some(1));
    assert!(
        !String::from_utf8_lossy(&missing_sock.stdout).contains("missing-secret"),
        "unreachable socket error must not leak path"
    );

    let bad_tcp = Command::new(baro_bin())
        .args(["explain", "--tcp", "unix:///tmp/nope.sock", "--json"])
        .output()
        .expect("run bad tcp");
    assert_eq!(bad_tcp.status.code(), Some(2));

    let bad_flag = Command::new(baro_bin())
        .args(["explain", "--bogus-secret=abc123", "--json"])
        .output()
        .expect("run bad flag");
    assert_eq!(bad_flag.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&bad_flag.stdout).contains("abc123"));
}

#[cfg(unix)]
#[test]
fn cli_explain_reads_isolated_local_daemon_socket() {
    let bin = barod_bin();
    if !bin.is_file() {
        return;
    }
    let dir = unique_tmp_dir("sock");
    let sock = dir.join("barod.sock");
    let xdg_cfg = dir.join("config");
    fs::create_dir_all(&xdg_cfg).expect("mkdir cfg");

    let mut child = Command::new(&bin)
        .args([
            "--socket",
            sock.to_str().expect("utf8 sock"),
            "--demo",
            "--tick-ms",
            "200",
            "--no-rollup-db",
        ])
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod");

    let start = Instant::now();
    while !sock.exists() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "barod socket did not appear");
    std::thread::sleep(Duration::from_millis(300));

    let out = Command::new(baro_bin())
        .args([
            "explain",
            "--socket",
            sock.to_str().expect("utf8 sock"),
            "--json",
        ])
        .output()
        .expect("run explain --socket");
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: ExplainReport = serde_json::from_slice(&out.stdout).expect("json report");
    assert_eq!(report.schema, EXPLAIN_SCHEMA_ID);
    assert_eq!(
        report.source,
        baro_core::explain::ExplainSourceKind::LiveDaemon
    );
    assert!(report.read_only);
}

#[test]
fn tui_header_banner_shows_healthy_headroom_and_bottlenecks_without_shift() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(120);
    let healthy_state =
        AppState::with_history(frames.clone(), ThemePalette::from_kind(ThemeKind::Dark));
    for (w, h) in [(110_u16, 32_u16), (80, 24), (58, 24), (45, 20)] {
        let rendered = render_to_string(&healthy_state, w, h);
        assert_no_box_corners(&rendered);
        assert!(
            rendered.contains("Healthy headroom"),
            "missing at {w}x{h}:\n{rendered}"
        );
        assert!(
            rendered.contains("[q] Quit"),
            "clipped quit at {w}x{h}:\n{rendered}"
        );
    }

    // Mutate latest tick to have cgroup memory pressure while host remains below thresholds.
    if let Some(last) = frames.last_mut() {
        last.cgroups = vec![CgroupSample {
            path: Arc::from("/user.slice/cargo-check.scope"),
            cpu_pct: NonNegF32::new(10.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(3 * 1_073_741_824),
            memory_peak: Some(Bytes(4 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(Percent::new(12.0), Percent::new(6.0))),
            io_read_bytes_per_sec: 0,
            io_write_bytes_per_sec: 0,
            oom_kills_delta: 0,
            memory_high_events_delta: 2,
            memory_max_events_delta: 0,
            is_leaf: true,
        }];
    }
    let cg_state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    let full = render_to_string(&cg_state, 110, 32);
    let healthy_full = render_to_string(&healthy_state, 110, 32);
    assert!(full.contains("Cgroup memory pressure"), "got:\n{full}");
    assert!(
        full.contains("● Stalled"),
        "header must match banner state:\n{full}"
    );
    assert!(
        !full.contains("● Healthy"),
        "header must not say Healthy beside bottleneck:\n{full}"
    );
    assert_eq!(full.lines().count(), healthy_full.lines().count());
    assert_no_box_corners(&full);

    for (w, h) in [(58_u16, 24_u16), (45, 20)] {
        let narrow = render_to_string(&cg_state, w, h);
        assert_no_box_corners(&narrow);
        assert!(
            narrow.contains("Cgroup memory pressure"),
            "missing at {w}x{h}:\n{narrow}"
        );
        assert!(
            narrow.contains("● Stalled"),
            "header mismatch at {w}x{h}:\n{narrow}"
        );
        assert!(
            narrow.contains("[q] Quit"),
            "clipped quit at {w}x{h}:\n{narrow}"
        );
    }
}
