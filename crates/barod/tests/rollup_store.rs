//! Integration tests for `barod`'s bounded 30-day SQLite WAL rollup store and sizing queries.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::sizing::{
    CgroupRollupSample, RollupBucket, RollupEvent, RollupTier, SizingHostMeta, SizingVerdictLevel,
    SizingWindow, TIER_1M_BUCKET_MS, TIER_1M_RETENTION_MS, TIER_5M_BUCKET_MS, TIER_5M_RETENTION_MS,
    TIER_10S_BUCKET_MS, TIER_10S_RETENTION_MS,
};
use baro_core::types::{Bytes, CgroupSample, NonNegF32, SystemSnapshot};
use barod::rollup_store::{
    MAX_ROLLUP_DB_BYTES, RollupAggregator, RollupFlushBatch, RollupStore, RollupStoreError,
    query_sizing_report,
};
use barod::server::{DaemonConfig, DaemonServer};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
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

fn sample_host() -> SizingHostMeta {
    let gib = 1_073_741_824_u64;
    SizingHostMeta {
        host_id: String::from("test-linux"),
        os_name: String::from("Linux"),
        cpu_model: String::from("AMD Ryzen 7 5800X3D"),
        logical_cores: 16,
        mem_total_bytes: 64 * gib,
        swap_total_bytes: 8 * gib,
        gpu_name: Some(String::from("RX 6800 XT")),
        gpu_vram_total_bytes: Some(16 * gib),
    }
}

fn make_bucket(ts_ms: u64, seed: u64) -> RollupBucket {
    let gib = 1_073_741_824_u64;
    let hot = seed.is_multiple_of(10);
    let cpu = if hot {
        78.5 + (seed % 13) as f32
    } else {
        18.0 + (seed % 27) as f32
    };
    RollupBucket {
        ts_ms,
        sample_count: 60,
        cpu_pct_avg: cpu,
        cpu_pct_max: (cpu + 9.5).min(100.0),
        cpu_psi_some_avg: Some(if hot { 14.2 } else { 0.8 }),
        cpu_psi_some_max: Some(if hot { 22.0 } else { 1.9 }),
        run_queue_avg: if hot { 11.5 } else { 2.1 },
        run_queue_max: if hot { 19 } else { 5 },
        mem_used_bytes_avg: (if hot { 52 } else { 28 } + (seed % 5)) * gib,
        mem_used_bytes_max: (if hot { 56 } else { 31 } + (seed % 5)) * gib,
        mem_total_bytes: 64 * gib,
        swap_used_bytes_avg: if hot { 2 * gib } else { 0 },
        swap_used_bytes_max: if hot { 3 * gib } else { 0 },
        swap_total_bytes: 8 * gib,
        mem_psi_some_avg: Some(if hot { 6.3 } else { 0.1 }),
        mem_psi_full_avg: Some(if hot { 2.1 } else { 0.0 }),
        swap_in_pg_s_avg: Some(if hot { 4.5 } else { 0.0 }),
        swap_out_pg_s_avg: Some(if hot { 9.2 } else { 0.0 }),
        majflt_s_avg: Some(if hot { 15.0 } else { 0.4 }),
        oom_kills_sum: 0,
        disk_read_bps_avg: 100_000_000 + (seed % 9) * 25_000_000,
        disk_write_bps_avg: 30_000_000 + (seed % 7) * 10_000_000,
        disk_busy_pct_avg: if hot { 81.0 } else { 14.0 + (seed % 11) as f32 },
        disk_await_ms_avg: if hot {
            14.8
        } else {
            0.9 + (seed % 4) as f32 * 0.2
        },
        disk_qdepth_avg: Some(if hot { 7.4 } else { 0.6 }),
        io_psi_full_avg: Some(if hot { 3.5 } else { 0.05 }),
        gpu_util_pct_avg: Some(if hot { 88.0 } else { 12.0 + (seed % 20) as f32 }),
        gpu_vram_used_bytes_max: Some((if hot { 14 } else { 4 } + (seed % 2)) * gib),
        gpu_vram_total_bytes: Some(16 * gib),
        gpu_throttled_samples: 0,
    }
}

fn make_cgroup(ts_ms: u64, path: &str, seed: u64, oom: u64) -> CgroupRollupSample {
    let gib = 1_073_741_824_u64;
    CgroupRollupSample {
        ts_ms,
        path: Arc::from(path),
        sample_count: 60,
        cpu_pct_avg: 50.0 + (seed % 150) as f32,
        cpu_pct_max: 120.0 + (seed % 200) as f32,
        mem_current_bytes_max: (2 + (seed % 16)) * gib,
        mem_peak_bytes_max: Some((4 + (seed % 16)) * gib),
        mem_psi_some_avg: Some(if oom > 0 { 12.5 } else { 0.5 }),
        io_read_bps_avg: 20_000_000 + (seed % 5) * 10_000_000,
        io_write_bps_avg: 5_000_000 + (seed % 3) * 4_000_000,
        oom_kills_sum: oom,
    }
}

fn make_test_cgroup_sample(path: &str, cpu_pct: f32, oom: u64) -> CgroupSample {
    CgroupSample {
        path: Arc::from(path),
        cpu_pct: NonNegF32::new(cpu_pct),
        cpu_throttled_pct: None,
        memory_current: Bytes(8 * 1_073_741_824),
        memory_peak: Some(Bytes(10 * 1_073_741_824)),
        memory_psi: None,
        io_read_bytes_per_sec: 12_000_000,
        io_write_bytes_per_sec: 3_000_000,
        oom_kills_delta: oom,
        memory_high_events_delta: 0,
        memory_max_events_delta: 0,
        is_leaf: true,
    }
}

#[test]
fn aggregator_rolls_all_tiers_and_persists_across_reopen() {
    let dir = TempDirGuard::new("baro-rollup-tiers");
    let db_path = dir.path().join("history.db");

    let mut sim = SimCollector::with_scenario(42, SimScenario::MlDataloader);
    let mut agg = RollupAggregator::new();
    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");
    let base_ts = 1_765_000_200_000_u64; // aligned to 5m boundary

    for sec in 0..305_u64 {
        let mut snap = sim.collect().expect("sim collect");
        snap.timestamp_ms = base_ts + sec * 1_000;
        snap.cgroups = vec![make_test_cgroup_sample(
            "/user.slice/user-1000.slice/ml-train.scope",
            180.0,
            u64::from(sec == 42),
        )];
        if sec == 42 {
            snap.memory.oom_kills_delta = Some(1);
        }
        if let Some(batch) = agg.observe(&snap) {
            store.write_batch(&batch).expect("write rollover batch");
        }
    }
    if let Some(final_batch) = agg.flush_all() {
        store.write_batch(&final_batch).expect("write final batch");
    }
    store.checkpoint_truncate().expect("checkpoint");
    drop(store);

    let now_ms = base_ts + 305_000;
    let r48 = query_sizing_report(&db_path, SizingWindow::Hours48, None, now_ms).expect("48h");
    assert_eq!(r48.tier, Some(RollupTier::TenSec));
    assert!(r48.bucket_count >= 30);
    assert!(r48.event_count >= 1);
    assert!(r48.events.iter().any(|e| {
        e.kind == "oom_kill"
            && e.cgroup_path.as_deref() == Some("/user.slice/user-1000.slice/ml-train.scope")
    }));

    let r7 = query_sizing_report(&db_path, SizingWindow::Days7, None, now_ms).expect("7d");
    assert_eq!(r7.tier, Some(RollupTier::OneMin));
    assert!(r7.bucket_count >= 5);
    assert_eq!(r7.top_cgroups.len(), 1);

    let r30 = query_sizing_report(&db_path, SizingWindow::Days30, None, now_ms).expect("30d");
    assert_eq!(r30.tier, Some(RollupTier::FiveMin));
    assert!(r30.bucket_count >= 1);
    assert!(r30.host.is_some());
}

#[test]
fn correlation_query_filters_window_and_cgroup_patterns() {
    let dir = TempDirGuard::new("baro-rollup-corr");
    let db_path = dir.path().join("history.db");
    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");

    let t0 = 1_765_000_000_000_u64;
    let batch = RollupFlushBatch {
        host: Some(sample_host()),
        buckets_1m: (0..10_u64)
            .map(|i| make_bucket(t0 + i * TIER_1M_BUCKET_MS, i))
            .collect(),
        cgroups_1m: vec![
            make_cgroup(
                t0 + 2 * TIER_1M_BUCKET_MS,
                "/user.slice/cede-job-alpha.scope",
                1,
                0,
            ),
            make_cgroup(
                t0 + 3 * TIER_1M_BUCKET_MS,
                "/user.slice/ml-train.scope",
                2,
                1,
            ),
            make_cgroup(
                t0 + 8 * TIER_1M_BUCKET_MS,
                "/user.slice/cede-job-beta.scope",
                3,
                0,
            ),
        ],
        events: vec![RollupEvent {
            ts_ms: t0 + 3 * TIER_1M_BUCKET_MS,
            kind: String::from("oom_kill"),
            severity: String::from("stalled"),
            cgroup_path: Some(String::from("/user.slice/ml-train.scope")),
            detail: String::from("1 kill in ml-train.scope"),
        }],
        ..RollupFlushBatch::default()
    };
    store.write_batch(&batch).expect("write");
    drop(store);

    let win = SizingWindow::Custom {
        from_ms: t0 + TIER_1M_BUCKET_MS,
        to_ms: t0 + 5 * TIER_1M_BUCKET_MS,
    };

    let sub = query_sizing_report(&db_path, win, Some("cede-job"), t0 + 10 * TIER_1M_BUCKET_MS)
        .expect("substring");
    assert_eq!(sub.bucket_count, 5);
    assert_eq!(sub.top_cgroups.len(), 1);
    assert!(
        sub.top_cgroups
            .first()
            .is_some_and(|c| c.path.contains("cede-job-alpha"))
    );
    assert_eq!(sub.event_count, 0);

    let exact = query_sizing_report(
        &db_path,
        win,
        Some("/user.slice/ml-train.scope"),
        t0 + 10 * TIER_1M_BUCKET_MS,
    )
    .expect("exact");
    assert_eq!(exact.top_cgroups.len(), 1);
    assert_eq!(exact.event_count, 1);

    let glob = query_sizing_report(&db_path, win, Some("*ml-*"), t0 + 10 * TIER_1M_BUCKET_MS)
        .expect("glob");
    assert_eq!(glob.top_cgroups.len(), 1);

    let miss = query_sizing_report(
        &db_path,
        win,
        Some("does-not-exist"),
        t0 + 10 * TIER_1M_BUCKET_MS,
    )
    .expect("miss");
    assert_eq!(miss.top_cgroups.len(), 0);
    assert_eq!(miss.event_count, 0);
}

#[test]
fn retention_pruning_orphan_cleanup_and_disk_cap_trim() {
    let dir = TempDirGuard::new("baro-rollup-prune");
    let db_path = dir.path().join("history.db");
    let now_ms = 1_766_000_000_000_u64;
    let mut store = RollupStore::open_rw(db_path.clone(), 1024 * 1024).expect("open rw");

    let old_10s = now_ms - TIER_10S_RETENTION_MS - 60_000;
    let old_1m = now_ms - TIER_1M_RETENTION_MS - 60_000;
    let old_5m = now_ms - TIER_5M_RETENTION_MS - 300_000;
    let fresh = now_ms - 60_000;

    store
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_10s: vec![make_bucket(old_10s, 1), make_bucket(fresh, 2)],
            buckets_1m: vec![make_bucket(old_1m, 3), make_bucket(fresh, 4)],
            buckets_5m: vec![make_bucket(old_5m, 5), make_bucket(fresh, 6)],
            cgroups_1m: vec![
                make_cgroup(old_1m, "/user.slice/expired-only.scope", 1, 0),
                make_cgroup(fresh, "/user.slice/live.scope", 2, 0),
            ],
            cgroups_5m: vec![make_cgroup(old_5m, "/user.slice/expired-5m.scope", 3, 0)],
            events: Vec::new(),
        })
        .expect("seed prune");
    store.prune_and_cap(now_ms).expect("prune");
    drop(store);

    let conn =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("ro");
    let c10: i64 = conn
        .query_row("SELECT COUNT(*) FROM rollup_10s;", [], |r| r.get(0))
        .expect("c10");
    let c1m: i64 = conn
        .query_row("SELECT COUNT(*) FROM rollup_1m;", [], |r| r.get(0))
        .expect("c1m");
    let c5m: i64 = conn
        .query_row("SELECT COUNT(*) FROM rollup_5m;", [], |r| r.get(0))
        .expect("c5m");
    let dict_n: i64 = conn
        .query_row("SELECT COUNT(*) FROM cgroup_dict;", [], |r| r.get(0))
        .expect("dict");
    assert_eq!((c10, c1m, c5m, dict_n), (1, 1, 1, 1));
    drop(conn);

    // Exercise hard disk cap (1 MiB minimum inside RollupStore::open_rw).
    let cap_path = dir.path().join("cap.db");
    let mut cap_store = RollupStore::open_rw(cap_path, 1024 * 1024).expect("cap open");
    let mut buckets_10s = Vec::with_capacity(8_000);
    for i in 0..8_000_u64 {
        buckets_10s.push(make_bucket(now_ms - 8_000 * 10_000 + i * 10_000, i));
    }
    cap_store
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_10s,
            ..RollupFlushBatch::default()
        })
        .expect("bulk cap write");
    cap_store.checkpoint_truncate().expect("cap ckpt");
    let before = cap_store.total_disk_bytes();
    assert!(
        before > 1024 * 1024,
        "expected > 1 MiB before cap trim, got {before}"
    );
    cap_store.prune_and_cap(now_ms).expect("cap prune");
    let after = cap_store.total_disk_bytes();
    assert!(
        after <= 1024 * 1024,
        "expected <= 1 MiB after cap trim, got {after} (before={before})"
    );
}

#[test]
fn concurrent_wal_readers_and_writer_see_zero_lock_errors() {
    let dir = TempDirGuard::new("baro-rollup-wal");
    let db_path = dir.path().join("history.db");
    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");
    let base_ts = 1_765_000_000_000_u64;
    store
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_10s: vec![make_bucket(base_ts, 0)],
            ..RollupFlushBatch::default()
        })
        .expect("seed");

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let p = db_path.clone();
        let s = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let mut reads = 0_u64;
            while !s.load(Ordering::Acquire) {
                let res = query_sizing_report(&p, SizingWindow::Hours48, None, base_ts + 300_000);
                assert!(res.is_ok(), "concurrent reader failed: {res:?}");
                reads = reads.saturating_add(1);
            }
            reads
        }));
    }

    for i in 1..=80_u64 {
        store
            .write_batch(&RollupFlushBatch {
                buckets_10s: vec![make_bucket(base_ts + i * TIER_10S_BUCKET_MS, i)],
                ..RollupFlushBatch::default()
            })
            .expect("concurrent write");
    }
    stop.store(true, Ordering::Release);
    for h in readers {
        let reads = h.join().expect("reader join");
        assert!(reads > 0);
    }
}

#[test]
fn explain_query_plan_uses_indexes_on_all_rollup_queries() {
    let dir = TempDirGuard::new("baro-rollup-plan");
    let db_path = dir.path().join("history.db");
    let store = RollupStore::open_rw(db_path, MAX_ROLLUP_DB_BYTES).expect("open rw");

    for (sql, expected) in [
        (
            "SELECT ts_ms FROM rollup_10s WHERE ts_ms >= 100 AND ts_ms <= 200 ORDER BY ts_ms ASC;",
            "PRIMARY KEY",
        ),
        (
            "SELECT ts_ms FROM rollup_1m WHERE ts_ms >= 100 AND ts_ms <= 200 ORDER BY ts_ms ASC;",
            "PRIMARY KEY",
        ),
        (
            "SELECT ts_ms FROM rollup_5m WHERE ts_ms >= 100 AND ts_ms <= 200 ORDER BY ts_ms ASC;",
            "PRIMARY KEY",
        ),
        (
            "SELECT ts_ms FROM cgroup_rollup_1m WHERE path_id = 1 AND ts_ms >= 100 AND ts_ms <= 200 ORDER BY ts_ms ASC;",
            "PRIMARY KEY",
        ),
        (
            "SELECT ts_ms FROM cgroup_rollup_5m WHERE path_id = 1 AND ts_ms >= 100 AND ts_ms <= 200 ORDER BY ts_ms ASC;",
            "PRIMARY KEY",
        ),
        (
            "DELETE FROM cgroup_rollup_1m WHERE ts_ms < 100;",
            "idx_cg_1m_ts",
        ),
        (
            "DELETE FROM cgroup_rollup_5m WHERE ts_ms < 100;",
            "idx_cg_5m_ts",
        ),
    ] {
        let plan = store.explain_query_plan(sql).expect("explain plan");
        let joined = plan.join(" | ");
        assert!(
            joined.contains(expected),
            "expected plan for `{sql}` to contain `{expected}`, got `{joined}`"
        );
    }
}

#[test]
fn security_checks_symlink_perms_missing_and_future_schema() {
    let dir = TempDirGuard::new("baro-rollup-sec");

    // 1. Missing DB returns InsufficientData without creating any file.
    let missing = dir.path().join("does-not-exist.db");
    let report = query_sizing_report(&missing, SizingWindow::Days7, None, 1_765_000_000_000)
        .expect("missing ok");
    assert_eq!(report.overall, SizingVerdictLevel::InsufficientData);
    assert!(!missing.exists());

    // 2. Real DB enforces 0o600 permissions on Unix.
    let real_db = dir.path().join("real.db");
    let store = RollupStore::open_rw(real_db.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");
    drop(store);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&real_db).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0o600 on history DB, got {mode:o}");
    }

    // 3. Symlink path is rejected for both RW open and RO query.
    #[cfg(unix)]
    {
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&real_db, &link).expect("symlink");
        assert!(matches!(
            RollupStore::open_rw(link.clone(), MAX_ROLLUP_DB_BYTES),
            Err(RollupStoreError::InvalidPath(_))
        ));
        assert!(matches!(
            query_sizing_report(&link, SizingWindow::Days7, None, 1_765_000_000_000),
            Err(RollupStoreError::InvalidPath(_))
        ));
    }

    // 4. Future user_version fails closed on both RW and RO.
    let future_db = dir.path().join("future.db");
    let conn = rusqlite::Connection::open(&future_db).expect("open future");
    conn.execute_batch("PRAGMA user_version = 99;")
        .expect("set user_version");
    drop(conn);
    assert!(matches!(
        RollupStore::open_rw(future_db.clone(), MAX_ROLLUP_DB_BYTES),
        Err(RollupStoreError::UnsupportedSchemaVersion(99))
    ));
    assert!(matches!(
        query_sizing_report(&future_db, SizingWindow::Days7, None, 1_765_000_000_000),
        Err(RollupStoreError::UnsupportedSchemaVersion(99))
    ));
}

fn build_30d_batch(now_ms: u64) -> RollupFlushBatch {
    let start_10s = now_ms - TIER_10S_RETENTION_MS;
    let start_1m = now_ms - TIER_1M_RETENTION_MS;
    let start_5m = now_ms - TIER_5M_RETENTION_MS;
    let cg_paths = [
        "/user.slice/user-1000.slice/ml-train.scope",
        "/user.slice/user-1000.slice/app.slice/baro-build.scope",
        "/user.slice/user-1000.slice/app.slice/editor.scope",
        "/system.slice/docker.service",
        "/system.slice/systemd-journald.service",
    ];
    let buckets_10s: Vec<RollupBucket> = (0..17_280_u64)
        .map(|i| make_bucket(start_10s + i * TIER_10S_BUCKET_MS, i))
        .collect();
    let buckets_1m: Vec<RollupBucket> = (0..10_080_u64)
        .map(|i| make_bucket(start_1m + i * TIER_1M_BUCKET_MS, i))
        .collect();
    let mut cgroups_1m = Vec::with_capacity(50_400);
    for i in 0..10_080_u64 {
        let ts = start_1m + i * TIER_1M_BUCKET_MS;
        for (j, path) in cg_paths.iter().enumerate() {
            cgroups_1m.push(make_cgroup(ts, path, i + j as u64, 0));
        }
    }
    let buckets_5m: Vec<RollupBucket> = (0..8_640_u64)
        .map(|i| make_bucket(start_5m + i * TIER_5M_BUCKET_MS, i))
        .collect();
    let mut cgroups_5m = Vec::with_capacity(43_200);
    for i in 0..8_640_u64 {
        let ts = start_5m + i * TIER_5M_BUCKET_MS;
        for (j, path) in cg_paths.iter().enumerate() {
            cgroups_5m.push(make_cgroup(ts, path, i + j as u64, 0));
        }
    }
    let events: Vec<RollupEvent> = (0..500_u64)
        .map(|i| RollupEvent {
            ts_ms: start_5m + i * TIER_5M_BUCKET_MS * 10,
            kind: String::from("stalled"),
            severity: String::from("stalled"),
            cgroup_path: Some(String::from(cg_paths.first().copied().unwrap_or_default())),
            detail: format!("synthetic pressure spike #{i}"),
        })
        .collect();
    RollupFlushBatch {
        host: Some(sample_host()),
        buckets_10s,
        buckets_1m,
        buckets_5m,
        cgroups_1m,
        cgroups_5m,
        events,
    }
}

#[test]
fn full_30_day_volume_fits_under_16_mib_and_queries_under_50_ms() {
    let dir = TempDirGuard::new("baro-rollup-30d");
    let db_path = dir.path().join("history-30d.db");
    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");

    let now_ms = 1_766_000_000_000_u64;
    let batch = build_30d_batch(now_ms);
    store
        .write_batch(&batch)
        .expect("write 30d synthetic dataset");
    store.checkpoint_truncate().expect("checkpoint 30d");
    let db_bytes = store.total_disk_bytes();
    let main_bytes = store.main_db_bytes();
    let db_mib = db_bytes as f64 / (1024.0 * 1024.0);
    drop(store);

    let t_start = Instant::now();
    let report = query_sizing_report(&db_path, SizingWindow::Days30, None, now_ms).expect("30d");
    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1_000.0;

    let t_cg = Instant::now();
    let cg_report = query_sizing_report(&db_path, SizingWindow::Days30, Some("ml-train"), now_ms)
        .expect("30d cg");
    let cg_ms = t_cg.elapsed().as_secs_f64() * 1_000.0;

    // REASON(2026-12-31): Print measured 30d synthetic DB size and query latency for --nocapture benchmarks.
    #[allow(clippy::print_stdout)]
    {
        println!(
            "30d synthetic DB: total={db_bytes} B ({db_mib:.2} MiB), main={main_bytes} B, query_30d={elapsed_ms:.2} ms, query_30d_cg={cg_ms:.2} ms, buckets={}, cgroups={}",
            report.bucket_count,
            report.top_cgroups.len()
        );
    }
    assert_eq!(report.bucket_count, 8_640);
    assert_eq!(report.event_count, 500);
    assert_eq!(report.events.len(), 200);
    assert_eq!(cg_report.top_cgroups.len(), 1);
    assert_eq!(cg_report.event_count, 500);
    assert_eq!(cg_report.events.len(), 200);
    assert!(
        db_bytes <= 16 * 1024 * 1024,
        "30d DB exceeded 16 MiB target: {db_mib:.2} MiB"
    );
    #[cfg(not(debug_assertions))]
    {
        assert!(
            elapsed_ms < 50.0,
            "30d query exceeded 50 ms target: {elapsed_ms:.2} ms"
        );
        assert!(
            cg_ms < 50.0,
            "30d cgroup query exceeded 50 ms target: {cg_ms:.2} ms"
        );
    }
    #[cfg(debug_assertions)]
    {
        assert!(
            elapsed_ms < 500.0,
            "30d debug query unexpectedly slow: {elapsed_ms:.2} ms"
        );
        assert!(
            cg_ms < 500.0,
            "30d debug cgroup query unexpectedly slow: {cg_ms:.2} ms"
        );
    }
}

struct WallClockSimCollector(SimCollector);

impl Collector for WallClockSimCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let mut snap = self.0.collect()?;
        snap.timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Ok(snap)
    }

    fn needs_priming(&self) -> bool {
        self.0.needs_priming()
    }
}

#[test]
fn daemon_server_enables_rollup_store_and_flushes_on_drop() {
    let dir = TempDirGuard::new("baro-rollup-daemon");
    let db_path = dir.path().join("daemon.db");
    let sim = WallClockSimCollector(SimCollector::with_scenario(7, SimScenario::MlDataloader));
    let config = DaemonConfig {
        tick_ms: 100,
        ..DaemonConfig::default()
    };
    let server = DaemonServer::spawn(sim, config).expect("spawn daemon");
    server
        .enable_rollup_store(db_path.clone(), MAX_ROLLUP_DB_BYTES)
        .expect("enable rollup");
    thread::sleep(Duration::from_millis(350));
    drop(server);

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let report = query_sizing_report(&db_path, SizingWindow::Hours48, None, now_ms)
        .expect("read daemon rollup");
    assert!(report.host.is_some());
    assert!(
        report.bucket_count >= 1,
        "expected daemon shutdown flush to persist >=1 bucket, got {}",
        report.bucket_count
    );
}

#[test]
fn restart_within_same_bucket_merges_counters_and_weighted_averages() {
    let dir = TempDirGuard::new("baro-rollup-merge");
    let db_path = dir.path().join("merge.db");
    let ts_ms = 1_765_000_200_000_u64;

    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open 1");
    let mut b1 = make_bucket(ts_ms, 1);
    b1.sample_count = 60;
    b1.cpu_pct_avg = 80.0;
    b1.cpu_pct_max = 96.0;
    b1.oom_kills_sum = 1;
    let mut c1 = make_cgroup(ts_ms, "/user.slice/ml-train.scope", 1, 1);
    c1.sample_count = 60;
    c1.cpu_pct_avg = 400.0;
    c1.cpu_pct_max = 650.0;
    store
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_5m: vec![b1],
            cgroups_5m: vec![c1],
            ..RollupFlushBatch::default()
        })
        .expect("write part 1");
    store.checkpoint_truncate().expect("ckpt 1");
    drop(store);

    let mut store2 = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open 2");
    let mut b2 = make_bucket(ts_ms, 2);
    b2.sample_count = 180;
    b2.cpu_pct_avg = 20.0;
    b2.cpu_pct_max = 45.0;
    b2.oom_kills_sum = 0;
    let mut c2 = make_cgroup(ts_ms, "/user.slice/ml-train.scope", 2, 0);
    c2.sample_count = 180;
    c2.cpu_pct_avg = 100.0;
    c2.cpu_pct_max = 200.0;
    store2
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_5m: vec![b2],
            cgroups_5m: vec![c2],
            ..RollupFlushBatch::default()
        })
        .expect("write part 2");
    store2.checkpoint_truncate().expect("ckpt 2");
    drop(store2);

    let conn =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("ro");
    let (sc, cpu_avg, cpu_max, oom): (i64, f64, f64, i64) = conn
        .query_row(
            "SELECT sample_count, cpu_pct_avg, cpu_pct_max, oom_kills_sum FROM rollup_5m WHERE ts_ms = ?1;",
            rusqlite::params![ts_ms.cast_signed()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("merged bucket");
    assert_eq!(sc, 240);
    assert!(
        (cpu_avg - 35.0).abs() < 0.01,
        "expected 35.0, got {cpu_avg}"
    );
    assert!(
        (cpu_max - 96.0).abs() < 0.01,
        "expected 96.0, got {cpu_max}"
    );
    assert_eq!(oom, 1);

    let (cg_sc, cg_cpu_avg, cg_cpu_max, cg_oom): (i64, f64, f64, i64) = conn
        .query_row(
            "SELECT sample_count, cpu_pct_avg, cpu_pct_max, oom_kills_sum FROM cgroup_rollup_5m WHERE ts_ms = ?1;",
            rusqlite::params![ts_ms.cast_signed()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("merged cgroup");
    assert_eq!(cg_sc, 240);
    assert!(
        (cg_cpu_avg - 175.0).abs() < 0.01,
        "expected 175.0, got {cg_cpu_avg}"
    );
    assert!((cg_cpu_max - 650.0).abs() < 0.01);
    assert_eq!(cg_oom, 1);
    drop(conn);

    let report =
        query_sizing_report(&db_path, SizingWindow::Days30, None, ts_ms + 300_000).expect("report");
    assert_eq!(report.memory.oom_kills_total, 1);
    assert_eq!(report.overall, SizingVerdictLevel::UpgradeRecommended);
    assert_eq!(
        report.top_cgroups.first().map(|c| c.oom_kills_total),
        Some(1)
    );
}

#[test]
fn custom_window_straddling_retention_boundary_uses_full_coverage_tier() {
    let dir = TempDirGuard::new("baro-rollup-straddle");
    let db_path = dir.path().join("straddle.db");
    let now_ms = 1_766_000_000_000_u64;
    let hour = 3_600_000_u64;
    let day = 24 * hour;

    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");
    let buckets_10s: Vec<RollupBucket> = (0..48_u64)
        .map(|h| make_bucket(now_ms - (47 - h) * hour, h))
        .collect();
    let buckets_1m: Vec<RollupBucket> = (0..168_u64)
        .map(|h| make_bucket(now_ms - (167 - h) * hour, h))
        .collect();
    let buckets_5m: Vec<RollupBucket> = (0..720_u64)
        .map(|h| make_bucket(now_ms - (719 - h) * hour, h))
        .collect();
    store
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_10s,
            buckets_1m,
            buckets_5m,
            ..RollupFlushBatch::default()
        })
        .expect("seed tiers");
    drop(store);

    let r_60_36 = query_sizing_report(
        &db_path,
        SizingWindow::Custom {
            from_ms: now_ms - 60 * hour,
            to_ms: now_ms - 36 * hour,
        },
        None,
        now_ms,
    )
    .expect("60h..36h");
    assert_eq!(r_60_36.tier, Some(RollupTier::OneMin));
    assert_eq!(r_60_36.bucket_count, 25);

    let r_10d_8d = query_sizing_report(
        &db_path,
        SizingWindow::Custom {
            from_ms: now_ms - 10 * day,
            to_ms: now_ms - 8 * day,
        },
        None,
        now_ms,
    )
    .expect("10d..8d");
    assert_eq!(r_10d_8d.tier, Some(RollupTier::FiveMin));
    assert_eq!(r_10d_8d.bucket_count, 49);
}

#[test]
fn events_filter_before_limit_finds_older_cgroup_oom_and_reports_exact_count() {
    let dir = TempDirGuard::new("baro-rollup-events");
    let db_path = dir.path().join("events.db");
    let t0 = 1_765_000_000_000_u64;
    let mut events = Vec::with_capacity(251);
    events.push(RollupEvent {
        ts_ms: t0,
        kind: String::from("oom_kill"),
        severity: String::from("stalled"),
        cgroup_path: Some(String::from("/user.slice/ml-train.scope")),
        detail: String::from("1 kill in ml-train.scope"),
    });
    for i in 1..=250_u64 {
        events.push(RollupEvent {
            ts_ms: t0 + i * 1_000,
            kind: String::from("stalled"),
            severity: String::from("stalled"),
            cgroup_path: Some(String::from("/system.slice/other.service")),
            detail: format!("unrelated spike #{i}"),
        });
    }

    let mut store = RollupStore::open_rw(db_path.clone(), MAX_ROLLUP_DB_BYTES).expect("open rw");
    store
        .write_batch(&RollupFlushBatch {
            host: Some(sample_host()),
            buckets_1m: vec![make_bucket(t0, 1)],
            events,
            ..RollupFlushBatch::default()
        })
        .expect("write events");
    drop(store);

    let win = SizingWindow::Custom {
        from_ms: t0,
        to_ms: t0 + 300_000,
    };
    let unfiltered = query_sizing_report(&db_path, win, None, t0 + 300_000).expect("unfiltered");
    assert_eq!(unfiltered.event_count, 251);
    assert_eq!(unfiltered.events.len(), 200);

    let filtered =
        query_sizing_report(&db_path, win, Some("ml-train"), t0 + 300_000).expect("filtered");
    assert_eq!(filtered.event_count, 1);
    assert_eq!(filtered.events.len(), 1);
    assert_eq!(
        filtered.events.first().map(|e| e.kind.as_str()),
        Some("oom_kill")
    );
}

#[test]
fn daemon_server_survives_rollup_store_open_error_and_records_warning() {
    let dir = TempDirGuard::new("baro-rollup-fallback");
    let bad_db = dir.path().join("future.db");
    let conn = rusqlite::Connection::open(&bad_db).expect("open future");
    conn.execute_batch("PRAGMA user_version = 99;")
        .expect("set user_version");
    drop(conn);

    let sim = WallClockSimCollector(SimCollector::with_scenario(7, SimScenario::MlDataloader));
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 100,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn daemon");
    let err = server.enable_rollup_store(bad_db, MAX_ROLLUP_DB_BYTES);
    assert!(matches!(
        err,
        Err(RollupStoreError::UnsupportedSchemaVersion(99))
    ));
    server.record_rollup_warning("Persistent rollup history disabled: schema version 99");
    thread::sleep(Duration::from_millis(220));
    assert!(server.snapshot_count() >= 2);
}
