// REASON(2026-12-31): Integration tests spawn the real `baro` binary and inspect Ratatui buffers directly.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_types
)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::mcp::{
    ERR_INVALID_REQUEST, ERR_SCOPE_DENIED, ERR_UNAUTHORIZED, MAX_MCP_REQUEST_BYTES,
    MCP_CGROUP_TOP_SCHEMA, MCP_DIAGNOSE_SCHEMA,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_tui::app::{AppState, InputMode};
use baro_tui::mcp_ui::{McpKeyOutcome, handle_mcp_key};
use baro_tui::theme::{ThemeKind, ThemePalette};
use common::{assert_no_box_corners, render_to_string};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("baro-mcp-cli-{name}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn baro_bin() -> &'static str {
    env!("CARGO_BIN_EXE_baro")
}

fn send_json(stdin: &mut impl Write, stdout: &mut impl BufRead, req: &Value) -> Value {
    let encoded = serde_json::to_string(req).expect("enc");
    writeln!(stdin, "{encoded}").expect("write");
    stdin.flush().expect("flush");
    let mut line = String::new();
    let n = stdout.read_line(&mut line).expect("read");
    assert!(n > 0, "unexpected EOF");
    serde_json::from_str(&line).expect("resp json")
}

fn assert_fresh_status_and_unauth(grants_path: &std::path::Path) {
    let grants_str = grants_path.to_str().expect("utf8");
    let status_out = Command::new(baro_bin())
        .args(["mcp", "status", "--grants-file", grants_str, "--json"])
        .output()
        .expect("status");
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("json");
    assert_eq!(status_json["enabled"], false);
    assert_eq!(status_json["active_grants"], 0);

    let mut unauth = Command::new(baro_bin())
        .args(["mcp", "serve", "--demo", "--grants-file", grants_str])
        .env_remove("BARO_MCP_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn unauth");
    {
        let mut stdin = unauth.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(unauth.stdout.take().expect("stdout"));
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-03-26"}}}}"#
        )
        .expect("write");
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        let _ = stdout.read_line(&mut line).expect("read");
        let init: Value = serde_json::from_str(&line).expect("init json");
        assert_eq!(
            init["result"]["capabilities"]["experimental"]["baro"]["authorized"],
            false
        );
        line.clear();
        let _ = stdout.read_line(&mut line).expect("read");
        let denied: Value = serde_json::from_str(&line).expect("denied json");
        assert_eq!(denied["error"]["code"], ERR_UNAUTHORIZED);
    }
    assert!(unauth.wait().expect("wait").success());
}

fn create_cli_grant(
    grants_path: &std::path::Path,
    label: &str,
    tools: Option<&str>,
) -> (String, String) {
    let grants_str = grants_path.to_str().expect("utf8");
    let mut cmd = Command::new(baro_bin());
    let _ = cmd.args(["mcp", "grant", "create", "--label", label]);
    if let Some(t) = tools {
        let _ = cmd.args(["--tools", t]);
    }
    let out = cmd
        .args(["--grants-file", grants_str, "--json"])
        .output()
        .expect("create");
    assert!(out.status.success());
    let created: Value = serde_json::from_slice(&out.stdout).expect("created json");
    (
        created["grant"]["id"].as_str().expect("id").to_owned(),
        created["token"].as_str().expect("token").to_owned(),
    )
}

fn assert_scoped_session_and_live_revocation(
    grants_path: &std::path::Path,
    grant_id: &str,
    token: &str,
) {
    let grants_str = grants_path.to_str().expect("utf8");
    let mut child = Command::new(baro_bin())
        .args(["mcp", "serve", "--demo", "--grants-file", grants_str])
        .env("BARO_MCP_TOKEN", token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn serve");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

        let listed = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        );
        assert_eq!(listed["result"]["tools"].as_array().expect("arr").len(), 2);

        let diag = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"baro.diagnose","arguments":{}}}),
        );
        assert_eq!(
            diag["result"]["structuredContent"]["schema"],
            MCP_DIAGNOSE_SCHEMA
        );

        let cg = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"baro.cgroup_top","arguments":{"limit":2}}}),
        );
        assert_eq!(
            cg["result"]["structuredContent"]["schema"],
            MCP_CGROUP_TOP_SCHEMA
        );

        let denied = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"baro.hardware_sizing","arguments":{}}}),
        );
        assert_eq!(denied["error"]["code"], ERR_SCOPE_DENIED);

        // Oversized line (> 64 KiB) returns -32600 without crashing the server.
        let mut huge = vec![b'a'; MAX_MCP_REQUEST_BYTES + 64];
        huge.push(b'\n');
        stdin.write_all(&huge).expect("write huge");
        stdin.flush().expect("flush huge");
        let mut huge_line = String::new();
        let _ = stdout.read_line(&mut huge_line).expect("read huge resp");
        let huge_resp: Value = serde_json::from_str(&huge_line).expect("huge json");
        assert_eq!(huge_resp["error"]["code"], ERR_INVALID_REQUEST);

        // Revoke while serve child is still alive -> immediate denial on next call.
        let rev_out = Command::new(baro_bin())
            .args([
                "mcp",
                "grant",
                "revoke",
                grant_id,
                "--grants-file",
                grants_str,
                "--json",
            ])
            .output()
            .expect("revoke");
        assert!(rev_out.status.success());

        let after_rev = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"baro.diagnose","arguments":{}}}),
        );
        assert_eq!(after_rev["error"]["code"], ERR_UNAUTHORIZED);
        let list_after_rev = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":6,"method":"tools/list"}),
        );
        assert_eq!(list_after_rev["error"]["code"], ERR_UNAUTHORIZED);
    }
    assert!(child.wait().expect("wait child").success());
}

#[test]
fn cli_mcp_serve_enforces_scopes_revocation_live_and_line_limits() {
    let dir = temp_dir("e2e");
    let grants_path = dir.join("mcp_grants.json");

    assert_fresh_status_and_unauth(&grants_path);
    let (grant_id, token) = create_cli_grant(&grants_path, "qa-agent", Some("diagnose,cgroup_top"));
    assert_scoped_session_and_live_revocation(&grants_path, &grant_id, &token);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn tui_mcp_panel_supports_full_grant_workflow_and_narrow_borderless_layout() {
    let dir = temp_dir("tui");
    let grants_path = dir.join("mcp_grants.json");
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.settings.demo_mode = false;
    state.input_mode = InputMode::Mcp;
    state.mcp.open(&grants_path, false);

    // Toggle tool 2 off, cycle TTL, edit label, create grant.
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert!(state.mcp.revealed_token.is_some());
    assert_eq!(state.mcp.grants.len(), 1);
    assert_eq!(state.mcp.grants[0].tools.len(), 3);

    // Render wide & narrow panes cleanly with zero box borders.
    let wide = render_to_string(&state, 110, 32);
    assert!(wide.contains("MCP read-only access"));
    assert!(wide.contains("BARO_MCP_TOKEN="));
    assert_no_box_corners(&wide);
    let narrow = render_to_string(&state, 60, 20);
    assert!(narrow.contains("MCP access"));
    assert_no_box_corners(&narrow);

    // Revoke, prune, and close clears one-time token.
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert!(state.mcp.revealed_token.is_none());
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Redraw
    );
    assert_eq!(state.mcp.grants, [] as [baro_core::mcp::McpGrantSummary; 0]);
    assert_eq!(
        handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &grants_path
        ),
        McpKeyOutcome::Close
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn seed_isolated_rollup_db(db_path: &std::path::Path) {
    use baro_core::diagnostics::now_unix_ms;
    use baro_core::sizing::TIER_10S_BUCKET_MS;
    use baro_core::types::{Bytes, CgroupSample, NonNegF32, Percent, PsiMetric};
    use barod::rollup_store::{RollupAggregator, RollupStore};
    use std::sync::Arc;

    let now = now_unix_ms();
    let base_ts = (now.saturating_sub(120_000) / TIER_10S_BUCKET_MS) * TIER_10S_BUCKET_MS;
    let mut store = RollupStore::open_rw(db_path.to_path_buf(), 8 * 1024 * 1024).expect("open db");
    let mut agg = RollupAggregator::new();
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(6);
    for (i, snap) in frames.iter_mut().enumerate() {
        snap.timestamp_ms = base_ts + (i as u64) * 5_000;
        snap.cgroups.push(CgroupSample {
            path: Arc::from("/user.slice/user-1000.slice/job-token=secret777.service"),
            cpu_pct: NonNegF32::new(40.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(2 * 1_073_741_824),
            memory_peak: Some(Bytes(3 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(Percent::new(1.5), Percent::ZERO)),
            io_read_bytes_per_sec: 12 * 1_048_576,
            io_write_bytes_per_sec: 4 * 1_048_576,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        });
        if let Some(batch) = agg.observe(snap) {
            store.write_batch(&batch).expect("write batch");
        }
    }
    if let Some(batch) = agg.flush_all() {
        store.write_batch(&batch).expect("flush batch");
    }
}

#[cfg(unix)]
fn spawn_demo_barod(
    barod_bin: &std::path::Path,
    sock: &std::path::Path,
    cfg_dir: &std::path::Path,
) -> std::process::Child {
    use std::time::{Duration, Instant};

    let daemon = Command::new(barod_bin)
        .args([
            "--socket",
            sock.to_str().expect("sock"),
            "--demo",
            "--tick-ms",
            "200",
            "--no-rollup-db",
        ])
        .env("XDG_CONFIG_HOME", cfg_dir)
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
    std::thread::sleep(Duration::from_millis(250));
    daemon
}

#[cfg(unix)]
fn assert_live_socket_and_rollup_tools(
    sock: &std::path::Path,
    db_path: &std::path::Path,
    grants_path: &std::path::Path,
    token: &str,
) -> std::process::ExitStatus {
    use baro_core::mcp::{MCP_HARDWARE_SIZING_SCHEMA, MCP_HISTORY_SUMMARY_SCHEMA};

    let mut child = Command::new(baro_bin())
        .args([
            "mcp",
            "serve",
            "--socket",
            sock.to_str().expect("sock"),
            "--db",
            db_path.to_str().expect("db"),
            "--grants-file",
            grants_path.to_str().expect("grants"),
        ])
        .env("BARO_MCP_TOKEN", token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn serve");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

        let diag = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"baro.diagnose","arguments":{}}}),
        );
        assert_eq!(
            diag["result"]["structuredContent"]["schema"],
            MCP_DIAGNOSE_SCHEMA
        );
        assert_eq!(
            diag["result"]["structuredContent"]["diagnostics"]["verdict"],
            "healthy"
        );

        let hist = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"baro.history_summary","arguments":{"window":"48h"}}}),
        );
        assert_eq!(
            hist["result"]["structuredContent"]["schema"],
            MCP_HISTORY_SUMMARY_SCHEMA
        );
        assert!(
            hist["result"]["structuredContent"]["sample_count"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );

        let sizing = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"baro.hardware_sizing","arguments":{"window":"48h"}}}),
        );
        assert_eq!(
            sizing["result"]["structuredContent"]["schema"],
            MCP_HARDWARE_SIZING_SCHEMA
        );
        let sizing_str = serde_json::to_string(&sizing).expect("str");
        assert!(!sizing_str.contains("user-1000"));
        assert!(!sizing_str.contains("secret777"));

        let cg = send_json(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"baro.cgroup_top","arguments":{"window":"48h","limit":5}}}),
        );
        assert_eq!(
            cg["result"]["structuredContent"]["schema"],
            MCP_CGROUP_TOP_SCHEMA
        );
        let cg_str = serde_json::to_string(&cg).expect("str");
        assert!(cg_str.contains("user-[uid].slice"));
        assert!(!cg_str.contains("user-1000"));
        assert!(!cg_str.contains("secret777"));
    }
    child.wait().expect("wait serve")
}

#[cfg(unix)]
#[test]
fn cli_mcp_serve_reads_isolated_barod_socket_and_sqlite_rollup_db() {
    let barod_bin = PathBuf::from(baro_bin())
        .parent()
        .expect("bin dir")
        .join("barod");
    if !barod_bin.is_file() {
        return;
    }
    let dir = temp_dir("sock-db");
    let sock = dir.join("barod.sock");
    let cfg_dir = dir.join("config");
    let db_path = dir.join("history.db");
    let grants_path = dir.join("mcp_grants.json");
    fs::create_dir_all(&cfg_dir).expect("mkdir cfg");

    seed_isolated_rollup_db(&db_path);
    let mut daemon = spawn_demo_barod(&barod_bin, &sock, &cfg_dir);
    let (_, token) = create_cli_grant(&grants_path, "live-test", None);
    let serve_status = assert_live_socket_and_rollup_tools(&sock, &db_path, &grants_path, &token);
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&dir);
    assert!(serve_status.success());
}

#[test]
fn tui_mcp_panel_scrolls_selected_grant_into_view_and_fits_80_cols() {
    let dir = temp_dir("tui-scroll");
    let grants_path = dir.join("mcp_grants.json");
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.settings.demo_mode = false;
    state.input_mode = InputMode::Mcp;
    state.mcp.open(&grants_path, true);

    for _ in 0..20 {
        assert_eq!(
            handle_mcp_key(
                &mut state.mcp,
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
                &grants_path
            ),
            McpKeyOutcome::Redraw
        );
    }
    assert_eq!(state.mcp.grants.len(), 20);
    assert_eq!(state.mcp.selected, 19);

    let screen = render_to_string(&state, 80, 24);
    assert_no_box_corners(&screen);
    assert!(
        screen.contains("1[x] diag"),
        "80-col tools clipped:\n{screen}"
    );
    assert!(
        screen.contains("4[x] cg"),
        "80-col tools clipped:\n{screen}"
    );
    assert!(
        screen.contains("demo-0020"),
        "selected grant scrolled off screen:\n{screen}"
    );
    assert!(screen.contains("of 20"), "missing scroll range:\n{screen}");

    for _ in 0..19 {
        let _ = handle_mcp_key(
            &mut state.mcp,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
            &grants_path,
        );
    }
    assert_eq!(state.mcp.selected, 0);
    let top_screen = render_to_string(&state, 80, 24);
    assert!(
        top_screen.contains("demo-0001"),
        "first grant missing after scrolling up:\n{top_screen}"
    );

    let _ = fs::remove_dir_all(&dir);
}
