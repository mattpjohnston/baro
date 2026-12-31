// REASON(2026-12-31): Integration tests verify file permissions, symlink rejection, and live MCP backend behavior.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::diagnostics::now_unix_ms;
use baro_core::mcp::{
    MCP_CGROUP_TOP_SCHEMA, MCP_DIAGNOSE_SCHEMA, MCP_HARDWARE_SIZING_SCHEMA,
    MCP_HISTORY_SUMMARY_SCHEMA, McpAuthError, McpBackend, McpCgroupTopParams, McpDiagnoseParams,
    McpGrantStatus, McpHardwareSizingParams, McpHistorySummaryParams, McpHistoryWindow, McpTool,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::sizing::TIER_10S_BUCKET_MS;
use baro_core::types::{Bytes, CgroupSample, NonNegF32, Percent, PsiMetric};
use barod::mcp::{
    LiveMcpBackend, LiveMcpConfig, create_grant, load_grants, prune_inactive_grants,
    read_token_file, revoke_all_grants, revoke_grant,
};
use barod::rollup_store::{RollupAggregator, RollupStore};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("barod-mcp-{name}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn grants_store_persists_hashes_only_enforces_0600_and_revokes_live() {
    let dir = temp_dir("store");
    let grants_path = dir.join("mcp_grants.json");
    let now = now_unix_ms();

    let created = create_grant(
        &grants_path,
        "local-cli",
        vec![McpTool::Diagnose, McpTool::HardwareSizing],
        Some(300),
        now,
    )
    .expect("create");
    let raw = fs::read_to_string(&grants_path).expect("read grants");
    assert!(
        !raw.contains(&created.bearer_token),
        "raw token leaked on disk"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&grants_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "mcp_grants.json must be 0600");
    }

    let backend = LiveMcpBackend::new(LiveMcpConfig {
        grants_path: grants_path.clone(),
        socket_path: None,
        rollup_db_path: dir.join("history.db"),
        demo: Some((SimScenario::MlDataloader, true)),
        token: Some(created.bearer_token.clone()),
    });
    assert!(backend.authorize().is_ok());

    let revoked = revoke_grant(&grants_path, &created.summary.id, now + 100).expect("revoke");
    assert_eq!(revoked.status, McpGrantStatus::Revoked);
    assert!(matches!(
        backend.authorize(),
        Err(McpAuthError::Revoked { .. })
    ));

    let c2 = create_grant(
        &grants_path,
        "second",
        vec![McpTool::CgroupTop],
        None,
        now + 200,
    )
    .expect("c2");
    assert_eq!(
        revoke_all_grants(&grants_path, now + 300).expect("rev all"),
        1
    );
    let _ = c2;
    assert_eq!(
        prune_inactive_grants(&grants_path, now + 400).expect("prune"),
        2
    );
    assert_eq!(
        load_grants(&grants_path).expect("reload").grants,
        [] as [baro_core::mcp::McpGrantRecord; 0]
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_and_future_schema_grants_fail_closed_without_overwrite() {
    let dir = temp_dir("corrupt");
    let grants_path = dir.join("mcp_grants.json");
    let corrupt = "{not valid json";
    fs::write(&grants_path, corrupt).expect("write corrupt");
    assert!(load_grants(&grants_path).is_err());
    assert!(create_grant(&grants_path, "x", vec![McpTool::Diagnose], None, 1000).is_err());
    assert_eq!(fs::read_to_string(&grants_path).expect("kept"), corrupt);

    let future = r#"{"schema_version":99,"grants":[]}"#;
    fs::write(&grants_path, future).expect("write future");
    assert!(load_grants(&grants_path).is_err());
    assert_eq!(fs::read_to_string(&grants_path).expect("kept"), future);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn symlink_paths_and_insecure_token_file_permissions_are_rejected() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::fs::symlink;

    let dir = temp_dir("symlink");
    let real_file = dir.join("real.json");
    fs::write(&real_file, r#"{"schema_version":1,"grants":[]}"#).expect("write");
    let link_grants = dir.join("mcp_grants.json");
    symlink(&real_file, &link_grants).expect("symlink");
    assert!(load_grants(&link_grants).is_err());
    assert!(create_grant(&link_grants, "x", vec![McpTool::Diagnose], None, 1000).is_err());

    let good_grants = dir.join("ok.json");
    let lock_target = dir.join("lock_target");
    fs::write(&lock_target, "").expect("write lock target");
    let lock_link = dir.join("ok.json.lock");
    symlink(&lock_target, &lock_link).expect("lock symlink");
    assert!(create_grant(&good_grants, "x", vec![McpTool::Diagnose], None, 1000).is_err());

    let tok_file = dir.join("tok");
    fs::write(&tok_file, "bmcp_secret\n").expect("write tok");
    fs::set_permissions(&tok_file, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    assert!(read_token_file(&tok_file).is_err());
    fs::set_permissions(&tok_file, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    assert_eq!(read_token_file(&tok_file).expect("read ok"), "bmcp_secret");

    let tok_link = dir.join("tok.link");
    symlink(&tok_file, &tok_link).expect("tok symlink");
    assert!(read_token_file(&tok_link).is_err());

    // Group- and world-writable mcp_grants.json must fail closed.
    fs::set_permissions(&real_file, fs::Permissions::from_mode(0o620)).expect("chmod 620");
    assert!(load_grants(&real_file).is_err());
    fs::set_permissions(&real_file, fs::Permissions::from_mode(0o664)).expect("chmod 664");
    assert!(load_grants(&real_file).is_err());
    fs::set_permissions(&real_file, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    assert!(load_grants(&real_file).is_ok());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_token_file_validates_empty_oversize_and_trims_whitespace() {
    let dir = temp_dir("tok-xplat");
    let empty_file = dir.join("empty");
    fs::write(&empty_file, "   \r\n").expect("write empty");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&empty_file, fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    assert!(read_token_file(&empty_file).is_err());

    let big_file = dir.join("big");
    fs::write(&big_file, vec![b'a'; 5_000]).expect("write big");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&big_file, fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    assert!(read_token_file(&big_file).is_err());

    let ok_file = dir.join("ok");
    fs::write(&ok_file, "  bmcp_cross_platform  \r\n").expect("write ok");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&ok_file, fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    assert_eq!(
        read_token_file(&ok_file).expect("read ok"),
        "bmcp_cross_platform"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_mcp_backend_queries_isolated_sqlite_rollup_db_and_demo_mode() {
    let dir = temp_dir("backend");
    let grants_path = dir.join("mcp_grants.json");
    let db_path = dir.join("history.db");
    let now = now_unix_ms();

    let mut store = RollupStore::open_rw(db_path.clone(), 8 * 1024 * 1024).expect("open db");
    let mut agg = RollupAggregator::new();
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(12);
    let base_ts = (now.saturating_sub(120_000) / TIER_10S_BUCKET_MS) * TIER_10S_BUCKET_MS;
    for (i, snap) in frames.iter_mut().enumerate() {
        snap.timestamp_ms = base_ts + (i as u64) * 5_000;
        snap.cgroups.push(CgroupSample {
            path: Arc::from("/user.slice/user-1000.slice/train-token=secret123.service"),
            cpu_pct: NonNegF32::new(42.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(2 * 1_073_741_824),
            memory_peak: Some(Bytes(3 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(Percent::new(1.5), Percent::ZERO)),
            io_read_bytes_per_sec: 10 * 1_048_576,
            io_write_bytes_per_sec: 2 * 1_048_576,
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
    drop(store);

    let created =
        create_grant(&grants_path, "all", McpTool::ALL.to_vec(), None, now).expect("grant");
    let live = LiveMcpBackend::new(LiveMcpConfig {
        grants_path: grants_path.clone(),
        socket_path: None,
        rollup_db_path: db_path,
        demo: None,
        token: Some(created.bearer_token.clone()),
    });
    let hist = live
        .history_summary(&McpHistorySummaryParams {
            window: Some(McpHistoryWindow::Hours48),
            ..McpHistorySummaryParams::default()
        })
        .expect("history");
    assert_eq!(hist.schema, MCP_HISTORY_SUMMARY_SCHEMA);
    assert!(hist.sample_count > 0);
    let sizing = live
        .hardware_sizing(&McpHardwareSizingParams::default())
        .expect("sizing");
    assert_eq!(sizing.schema, MCP_HARDWARE_SIZING_SCHEMA);
    let sizing_json = serde_json::to_string(&sizing).expect("json");
    assert!(!sizing_json.contains("user-1000"));
    assert!(!sizing_json.contains("secret123"));

    let demo = LiveMcpBackend::new(LiveMcpConfig {
        grants_path,
        socket_path: None,
        rollup_db_path: dir.join("unused.db"),
        demo: Some((SimScenario::AgentsMemory, true)),
        token: Some(created.bearer_token),
    });
    assert_eq!(
        demo.diagnose(&McpDiagnoseParams::default())
            .expect("diag")
            .schema,
        MCP_DIAGNOSE_SCHEMA
    );
    let cg = demo
        .cgroup_top(&McpCgroupTopParams::default())
        .expect("cg top");
    assert_eq!(cg.schema, MCP_CGROUP_TOP_SCHEMA);
    assert!(cg.available);
    let cg_json = serde_json::to_string(&cg).expect("json");
    assert!(!cg_json.contains("user-1000"));
    assert!(!cg_json.contains("abc123"));

    let _ = fs::remove_dir_all(&dir);
}

fn push_ranked_cgroup(
    snap: &mut baro_core::types::SystemSnapshot,
    path: &str,
    cpu: f32,
    mem_gib: u64,
    io_mib: u64,
) {
    snap.cgroups.push(CgroupSample {
        path: Arc::from(path),
        cpu_pct: NonNegF32::new(cpu),
        cpu_throttled_pct: None,
        memory_current: Bytes(mem_gib * 1_073_741_824),
        memory_peak: Some(Bytes(mem_gib * 1_073_741_824)),
        memory_psi: Some(PsiMetric::new(Percent::new(0.5), Percent::ZERO)),
        io_read_bytes_per_sec: io_mib * 1_048_576,
        io_write_bytes_per_sec: 0,
        oom_kills_delta: 0,
        memory_high_events_delta: 0,
        memory_max_events_delta: 0,
        is_leaf: true,
    });
}

fn seed_three_bucket_cgroups(db_path: &std::path::Path, now: u64) {
    let mut store = RollupStore::open_rw(db_path.to_path_buf(), 8 * 1024 * 1024).expect("open db");
    let mut agg = RollupAggregator::new();
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(3);
    // Spread 15 distinct cgroups across 3 one-minute buckets (RollupAggregator stores top 5 per bucket).
    let base_ts = (now.saturating_sub(300_000) / 60_000) * 60_000;
    for (bucket, snap) in frames.iter_mut().enumerate() {
        snap.cgroups.clear();
        snap.timestamp_ms = base_ts + (bucket as u64) * 60_000;
        match bucket {
            0 => {
                for idx in 0..5 {
                    push_ranked_cgroup(
                        snap,
                        &format!("/workloads.slice/cpu-{idx:02}.service"),
                        80.0 - idx as f32,
                        1,
                        1,
                    );
                }
            }
            1 => {
                for idx in 5..10 {
                    push_ranked_cgroup(
                        snap,
                        &format!("/workloads.slice/cpu-{idx:02}.service"),
                        80.0 - idx as f32,
                        1,
                        1,
                    );
                }
            }
            _ => {
                push_ranked_cgroup(snap, "/workloads.slice/cpu-10.service", 70.0, 1, 1);
                push_ranked_cgroup(snap, "/workloads.slice/cpu-11.service", 69.0, 1, 1);
                push_ranked_cgroup(snap, "/workloads.slice/low-cpu-mem-hog.service", 2.0, 20, 1);
                push_ranked_cgroup(snap, "/workloads.slice/low-cpu-io-hog.service", 1.0, 1, 500);
                push_ranked_cgroup(
                    snap,
                    "/user.slice/user-1000.slice/job-token=secret123.service",
                    3.0,
                    2,
                    2,
                );
                if let Some(last) = snap.cgroups.last_mut() {
                    last.oom_kills_delta = 2;
                }
            }
        }
        if let Some(batch) = agg.observe(snap) {
            store.write_batch(&batch).expect("write batch");
        }
    }
    if let Some(batch) = agg.flush_all() {
        store.write_batch(&batch).expect("flush batch");
    }
}

#[test]
fn rollup_cgroup_top_ranks_uncapped_and_blocks_raw_filter_oracle() {
    use baro_core::mcp::{McpCgroupSort, McpCgroupWindow};

    let dir = temp_dir("rank-oracle");
    let grants_path = dir.join("mcp_grants.json");
    let db_path = dir.join("history.db");
    let now = now_unix_ms();

    seed_three_bucket_cgroups(&db_path, now);

    let created =
        create_grant(&grants_path, "rank", McpTool::ALL.to_vec(), None, now).expect("grant");
    let live = LiveMcpBackend::new(LiveMcpConfig {
        grants_path,
        socket_path: None,
        rollup_db_path: db_path,
        demo: None,
        token: Some(created.bearer_token),
    });

    let mem_top = live
        .cgroup_top(&McpCgroupTopParams {
            window: Some(McpCgroupWindow::Hours48),
            sort: Some(McpCgroupSort::Memory),
            limit: Some(15),
            cgroup: None,
        })
        .expect("mem top");
    assert_eq!(mem_top.total_matching, 15);
    assert_eq!(mem_top.cgroups.len(), 15);
    assert_eq!(
        mem_top.cgroups[0].path,
        "/workloads.slice/low-cpu-mem-hog.service"
    );
    assert_eq!(mem_top.cgroups[0].memory_current_bytes, None);
    assert!(mem_top.cgroups[0].memory_peak_bytes.is_some());

    let io_top = live
        .cgroup_top(&McpCgroupTopParams {
            window: Some(McpCgroupWindow::Hours48),
            sort: Some(McpCgroupSort::Io),
            limit: Some(5),
            cgroup: None,
        })
        .expect("io top");
    assert_eq!(
        io_top.cgroups[0].path,
        "/workloads.slice/low-cpu-io-hog.service"
    );

    for raw_probe in ["secret123", "user-1000"] {
        let probed = live
            .cgroup_top(&McpCgroupTopParams {
                window: Some(McpCgroupWindow::Hours48),
                sort: Some(McpCgroupSort::Cpu),
                limit: Some(10),
                cgroup: Some(String::from(raw_probe)),
            })
            .expect("probe");
        assert_eq!(probed.total_matching, 0, "raw filter leaked {raw_probe}");
    }
    let redacted_match = live
        .cgroup_top(&McpCgroupTopParams {
            window: Some(McpCgroupWindow::Hours48),
            sort: Some(McpCgroupSort::Cpu),
            limit: Some(10),
            cgroup: Some(String::from("user-[uid].slice")),
        })
        .expect("redacted filter");
    assert_eq!(redacted_match.total_matching, 1);
    assert!(redacted_match.cgroups[0].path.contains("user-[uid].slice"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rollup_sizing_and_history_redact_before_filtering_and_block_glob_oracle() {
    let dir = temp_dir("sizing-hist-oracle");
    let grants_path = dir.join("mcp_grants.json");
    let db_path = dir.join("history.db");
    let now = now_unix_ms();

    seed_three_bucket_cgroups(&db_path, now);
    let created =
        create_grant(&grants_path, "oracle", McpTool::ALL.to_vec(), None, now).expect("grant");
    let live = LiveMcpBackend::new(LiveMcpConfig {
        grants_path,
        socket_path: None,
        rollup_db_path: db_path,
        demo: None,
        token: Some(created.bearer_token),
    });

    // Redacted filter matches both top_cgroups and events consistently.
    let sizing = live
        .hardware_sizing(&McpHardwareSizingParams {
            cgroup: Some(String::from("user-[uid].slice")),
            ..McpHardwareSizingParams::default()
        })
        .expect("sizing");
    assert_eq!(sizing.sizing.top_cgroups.len(), 1);
    assert_ne!(
        sizing.sizing.events,
        [] as [baro_core::sizing::RollupEvent; 0]
    );
    assert_eq!(sizing.sizing.event_count, sizing.sizing.events.len());

    let hist = live
        .history_summary(&McpHistorySummaryParams {
            window: Some(McpHistoryWindow::Hours48),
            cgroup: Some(String::from("user-[uid].slice")),
            ..McpHistorySummaryParams::default()
        })
        .expect("history");
    assert_ne!(hist.events, [] as [baro_core::sizing::RollupEvent; 0]);
    assert_eq!(hist.event_count, hist.events.len());

    // Glob probe targeting hidden raw char 's' in `secret123` (absent from `[redacted]`) matches nothing.
    let probe_sizing = live
        .hardware_sizing(&McpHardwareSizingParams {
            cgroup: Some(String::from("/user.slice/user-*.slice/*s*")),
            ..McpHardwareSizingParams::default()
        })
        .expect("probe sizing");
    assert_eq!(probe_sizing.sizing.top_cgroups.len(), 0);
    assert_eq!(probe_sizing.sizing.events.len(), 0);
    assert_eq!(probe_sizing.sizing.event_count, 0);

    let probe_hist = live
        .history_summary(&McpHistorySummaryParams {
            window: Some(McpHistoryWindow::Hours48),
            cgroup: Some(String::from("/user.slice/user-*.slice/*s*")),
            ..McpHistorySummaryParams::default()
        })
        .expect("probe hist");
    assert_eq!(probe_hist.events.len(), 0);
    assert_eq!(probe_hist.event_count, 0);

    let _ = fs::remove_dir_all(&dir);
}
