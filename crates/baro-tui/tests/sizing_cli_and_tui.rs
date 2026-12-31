//! Integration tests for `baro sizing` CLI and borderless TUI Hardware Sizing panel (`S`).

// REASON(2026-12-31): Integration test invokes the built `baro` CLI binary directly.
#![allow(clippy::disallowed_types)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::sizing::{
    CgroupRollupSample, RollupBucket, SIZING_SCHEMA_VERSION, SizingHostMeta, SizingVerdictLevel,
    SizingWindow, TIER_10S_BUCKET_MS,
};
use barod::rollup_store::{MAX_ROLLUP_DB_BYTES, RollupFlushBatch, RollupStore};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::theme::ThemeKind;
use baro_tui::ui::render;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(
            fs::create_dir_all(&dir).is_ok(),
            "create temp dir {}",
            dir.display()
        );
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn baro_bin() -> &'static str {
    env!("CARGO_BIN_EXE_baro")
}

fn sample_bucket(ts_ms: u64) -> RollupBucket {
    let gib = 1_073_741_824_u64;
    RollupBucket {
        ts_ms,
        sample_count: 10,
        cpu_pct_avg: 52.0,
        cpu_pct_max: 74.0,
        cpu_psi_some_avg: Some(3.5),
        cpu_psi_some_max: Some(6.0),
        run_queue_avg: 5.0,
        run_queue_max: 11,
        mem_used_bytes_avg: 40 * gib,
        mem_used_bytes_max: 44 * gib,
        mem_total_bytes: 64 * gib,
        swap_used_bytes_avg: 0,
        swap_used_bytes_max: 0,
        swap_total_bytes: 8 * gib,
        mem_psi_some_avg: Some(0.5),
        mem_psi_full_avg: Some(0.0),
        swap_in_pg_s_avg: Some(0.0),
        swap_out_pg_s_avg: Some(0.0),
        majflt_s_avg: Some(1.0),
        oom_kills_sum: 0,
        disk_read_bps_avg: 120_000_000,
        disk_write_bps_avg: 30_000_000,
        disk_busy_pct_avg: 22.0,
        disk_await_ms_avg: 1.5,
        disk_qdepth_avg: Some(1.1),
        io_psi_full_avg: Some(0.1),
        gpu_util_pct_avg: Some(40.0),
        gpu_vram_used_bytes_max: Some(8 * gib),
        gpu_vram_total_bytes: Some(16 * gib),
        gpu_throttled_samples: 0,
    }
}

fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| render(frame, state))
        .expect("draw sizing view");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn cli_sizing_demo_json_text_filter_and_validation() {
    let json_out = Command::new(baro_bin())
        .args(["sizing", "--demo", "--window", "30d", "--json"])
        .output()
        .expect("run baro sizing json");
    assert!(
        json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("parse json");
    assert_eq!(
        val.get("schema").and_then(|v| v.as_str()),
        Some(SIZING_SCHEMA_VERSION)
    );
    assert_eq!(
        val.get("overall").and_then(|v| v.as_str()),
        Some("upgrade_recommended")
    );
    assert_eq!(
        val.get("memory")
            .and_then(|m| m.get("suggested_ram_gib"))
            .and_then(serde_json::Value::as_u64),
        Some(128)
    );
    assert_eq!(
        val.get("window_label").and_then(|v| v.as_str()),
        Some("30d")
    );

    let filtered = Command::new(baro_bin())
        .args([
            "sizing", "--demo", "--window", "30d", "--cgroup", "ml-train", "--json",
        ])
        .output()
        .expect("run baro sizing cgroup filter");
    assert!(filtered.status.success());
    let fval: serde_json::Value = serde_json::from_slice(&filtered.stdout).expect("parse filtered");
    assert_eq!(
        fval.get("top_cgroups")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(1)
    );

    let text_out = Command::new(baro_bin())
        .args(["sizing", "--demo", "--window", "7d"])
        .output()
        .expect("run baro sizing text");
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("Hardware sizing"));
    assert!(text.contains("Memory"));
    assert!(text.contains("UTC") || text.contains("Z ("));

    let bad = Command::new(baro_bin())
        .args(["sizing", "--from", "200", "--to", "100"])
        .output()
        .expect("run baro sizing bad range");
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn cli_sizing_reads_live_sqlite_db_file() {
    let dir = TempDirGuard::new("baro-cli-sizing-db");
    let db_path = dir.path().join("history.db");
    let base_ts = 1_765_000_000_000_u64;
    let gib = 1_073_741_824_u64;
    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open db");
    store
        .write_batch(&RollupFlushBatch {
            host: Some(SizingHostMeta {
                host_id: String::from("ci-host"),
                os_name: String::from("Linux"),
                cpu_model: String::from("Test CPU"),
                logical_cores: 8,
                mem_total_bytes: 64 * gib,
                swap_total_bytes: 8 * gib,
                gpu_name: None,
                gpu_vram_total_bytes: None,
            }),
            buckets_10s: vec![
                sample_bucket(base_ts),
                sample_bucket(base_ts + TIER_10S_BUCKET_MS),
            ],
            cgroups_1m: vec![CgroupRollupSample {
                ts_ms: base_ts,
                path: Arc::from("/user.slice/build.scope"),
                sample_count: 10,
                cpu_pct_avg: 120.0,
                cpu_pct_max: 240.0,
                mem_current_bytes_max: 4 * gib,
                mem_peak_bytes_max: Some(6 * gib),
                mem_psi_some_avg: Some(0.2),
                io_read_bps_avg: 10_000_000,
                io_write_bps_avg: 4_000_000,
                oom_kills_sum: 0,
            }],
            ..RollupFlushBatch::default()
        })
        .expect("write db");
    store.checkpoint_truncate().expect("ckpt");
    drop(store);

    let out = Command::new(baro_bin())
        .args([
            "sizing",
            "--db",
            db_path.to_str().expect("utf8 path"),
            "--from",
            &base_ts.to_string(),
            "--to",
            &(base_ts + 60_000).to_string(),
            "--cgroup",
            "build.scope",
            "--json",
        ])
        .output()
        .expect("run baro sizing --db");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse db json");
    assert_eq!(
        val.get("schema").and_then(|v| v.as_str()),
        Some(SIZING_SCHEMA_VERSION)
    );
    assert_eq!(
        val.get("bucket_count").and_then(serde_json::Value::as_u64),
        Some(2)
    );
    assert_eq!(
        val.get("host")
            .and_then(|h| h.get("host_id"))
            .and_then(|v| v.as_str()),
        Some("ci-host")
    );
    assert_eq!(
        val.get("top_cgroups")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(1)
    );
}

#[test]
fn tui_sizing_modal_switches_windows_scrolls_and_stays_borderless() {
    let mut state = AppState::new(ThemeKind::Dark).with_demo_mode(true);
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

    assert_eq!(
        state.handle_key(press(KeyCode::Char('S'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Sizing);
    assert_eq!(state.active_modal_name(), Some("sizing"));
    assert_eq!(state.sizing.load.window, SizingWindow::Days7);
    assert_eq!(
        state.sizing.load.report.as_ref().map(|r| r.overall),
        Some(SizingVerdictLevel::UpgradeRecommended)
    );

    assert_eq!(
        state.handle_key(press(KeyCode::Char('3'))),
        LoopAction::Redraw
    );
    assert_eq!(state.sizing.load.window, SizingWindow::Days30);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('2'))),
        LoopAction::Redraw
    );
    assert_eq!(state.sizing.load.window, SizingWindow::Hours48);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('7'))),
        LoopAction::Redraw
    );
    assert_eq!(state.sizing.load.window, SizingWindow::Days7);
    let short = render_to_string(&state, 68, 12);
    let max_scroll = state.sizing.max_scroll();
    assert!(
        max_scroll > 0,
        "expected short viewport to scroll:\n{short}"
    );
    for _ in 0..50 {
        assert_eq!(
            state.handle_key(press(KeyCode::Char('j'))),
            LoopAction::Redraw
        );
    }
    assert_eq!(state.sizing.scroll, max_scroll);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('k'))),
        LoopAction::Redraw
    );
    assert_eq!(state.sizing.scroll, max_scroll.saturating_sub(1));

    for (w, h) in [(110, 32), (68, 24)] {
        let rendered = render_to_string(&state, w, h);
        assert!(
            rendered.contains("Hardware sizing  "),
            "missing spaced header at {w}x{h}:\n{rendered}"
        );
        assert!(
            rendered.contains("Z  oom_kill") || rendered.contains("UTC"),
            "expected formatted UTC event timestamp at {w}x{h}:\n{rendered}"
        );
        for corner in ['┌', '┐', '└', '┘', '╭', '╮', '╰', '╯'] {
            assert!(
                !rendered.contains(corner),
                "unexpected border corner `{corner}` at {w}x{h}:\n{rendered}"
            );
        }
    }

    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Normal);
}
