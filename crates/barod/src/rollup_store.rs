//! Bounded 30-day local SQLite WAL rollup store and hardware-sizing query backend.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

use baro_core::diagnostics::now_unix_ms;
use baro_core::lens::evaluate;
use baro_core::sizing::{
    CgroupRollupSample, CgroupSizingSummary, CgroupSummaryBuilder, DEFAULT_MAX_ROLLUP_DB_BYTES,
    RollupBucket, RollupEvent, RollupTier, SizingHostMeta, SizingQueryInput, SizingReport,
    SizingWindow, TIER_1M_BUCKET_MS, TIER_1M_RETENTION_MS, TIER_5M_BUCKET_MS, TIER_5M_RETENTION_MS,
    TIER_10S_BUCKET_MS, TIER_10S_RETENTION_MS, cgroup_matches_filter, evaluate_sizing_report,
};
use baro_core::types::{HealthState, Lens, SystemSnapshot};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

const SCHEMA_VERSION: i64 = 1;
const TOP_CGROUPS_PER_BUCKET: usize = 5;
const MAX_EVENTS_RETAINED: i64 = 2_000;
const MAX_QUERY_EVENTS: i64 = 200;
const FLUSH_CHANNEL_CAPACITY: usize = 8;
const PRUNE_EVERY_FLUSHES: u64 = 6;
const CAP_TRIM_PCT_DENOM: i64 = 5; // oldest 20% slice

const fn u64_to_i64(value: u64) -> i64 {
    if value > i64::MAX as u64 {
        i64::MAX
    } else {
        value.cast_signed()
    }
}

/// Errors returned by the local SQLite rollup store.
#[derive(Debug)]
pub enum RollupStoreError {
    InvalidPath(String),
    UnsupportedSchemaVersion(i64),
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for RollupStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid rollup DB path: {msg}"),
            Self::UnsupportedSchemaVersion(v) => {
                write!(
                    f,
                    "rollup DB schema version {v} is newer than supported version {SCHEMA_VERSION}"
                )
            }
            Self::Io(err) => write!(f, "rollup DB I/O error: {err}"),
            Self::Sqlite(err) => write!(f, "rollup DB SQLite error: {err}"),
        }
    }
}

impl std::error::Error for RollupStoreError {}

impl From<std::io::Error> for RollupStoreError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rusqlite::Error> for RollupStoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

/// Resolves the default persistent rollup database path, honoring `BARO_ROLLUP_DB_PATH`.
#[must_use]
pub fn default_rollup_db_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os("BARO_ROLLUP_DB_PATH").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("baro").join("history.db");
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA")
        && !local_app.trim().is_empty()
    {
        return PathBuf::from(local_app).join("baro").join("history.db");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("baro")
            .join("history.db");
    }
    std::env::temp_dir().join("baro-history.db")
}

/// Batch of completed rollup buckets, top cgroups, host metadata, and discrete events to commit.
#[derive(Debug, Clone, Default)]
pub struct RollupFlushBatch {
    pub host: Option<SizingHostMeta>,
    pub buckets_10s: Vec<RollupBucket>,
    pub buckets_1m: Vec<RollupBucket>,
    pub buckets_5m: Vec<RollupBucket>,
    pub cgroups_1m: Vec<CgroupRollupSample>,
    pub cgroups_5m: Vec<CgroupRollupSample>,
    pub events: Vec<RollupEvent>,
}

impl RollupFlushBatch {
    /// Returns `true` when there are no buckets, cgroup rows, or events to write.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buckets_10s.is_empty()
            && self.buckets_1m.is_empty()
            && self.buckets_5m.is_empty()
            && self.cgroups_1m.is_empty()
            && self.cgroups_5m.is_empty()
            && self.events.is_empty()
    }
}

#[derive(Debug, Clone)]
struct BucketAccum {
    bucket_ts_ms: u64,
    sample_count: u32,
    cpu_pct_sum: f64,
    cpu_pct_max: f32,
    cpu_psi_some_sum: f64,
    cpu_psi_some_n: u32,
    cpu_psi_some_max: Option<f32>,
    run_queue_sum: u64,
    run_queue_max: u32,
    mem_used_sum: u128,
    mem_used_max: u64,
    mem_total_bytes: u64,
    swap_used_sum: u128,
    swap_used_max: u64,
    swap_total_bytes: u64,
    mem_psi_some_sum: f64,
    mem_psi_some_n: u32,
    mem_psi_full_sum: f64,
    mem_psi_full_n: u32,
    swap_in_sum: f64,
    swap_in_n: u32,
    swap_out_sum: f64,
    swap_out_n: u32,
    majflt_sum: f64,
    majflt_n: u32,
    oom_kills_sum: u64,
    disk_read_sum: u128,
    disk_write_sum: u128,
    disk_busy_sum: f64,
    disk_await_sum: f64,
    disk_qdepth_sum: f64,
    disk_qdepth_n: u32,
    io_psi_full_sum: f64,
    io_psi_full_n: u32,
    gpu_util_sum: f64,
    gpu_util_n: u32,
    gpu_vram_used_max: Option<u64>,
    gpu_vram_total_bytes: Option<u64>,
    gpu_throttled_samples: u32,
}

impl BucketAccum {
    fn new(bucket_ts_ms: u64) -> Self {
        Self {
            bucket_ts_ms,
            sample_count: 0,
            cpu_pct_sum: 0.0,
            cpu_pct_max: 0.0,
            cpu_psi_some_sum: 0.0,
            cpu_psi_some_n: 0,
            cpu_psi_some_max: None,
            run_queue_sum: 0,
            run_queue_max: 0,
            mem_used_sum: 0,
            mem_used_max: 0,
            mem_total_bytes: 0,
            swap_used_sum: 0,
            swap_used_max: 0,
            swap_total_bytes: 0,
            mem_psi_some_sum: 0.0,
            mem_psi_some_n: 0,
            mem_psi_full_sum: 0.0,
            mem_psi_full_n: 0,
            swap_in_sum: 0.0,
            swap_in_n: 0,
            swap_out_sum: 0.0,
            swap_out_n: 0,
            majflt_sum: 0.0,
            majflt_n: 0,
            oom_kills_sum: 0,
            disk_read_sum: 0,
            disk_write_sum: 0,
            disk_busy_sum: 0.0,
            disk_await_sum: 0.0,
            disk_qdepth_sum: 0.0,
            disk_qdepth_n: 0,
            io_psi_full_sum: 0.0,
            io_psi_full_n: 0,
            gpu_util_sum: 0.0,
            gpu_util_n: 0,
            gpu_vram_used_max: None,
            gpu_vram_total_bytes: None,
            gpu_throttled_samples: 0,
        }
    }

    fn observe(&mut self, snap: &SystemSnapshot) {
        self.sample_count = self.sample_count.saturating_add(1);
        let cpu_pct = snap.cpu.total_pct.value();
        self.cpu_pct_sum += f64::from(cpu_pct);
        self.cpu_pct_max = self.cpu_pct_max.max(cpu_pct);
        if let Some(psi) = snap.cpu.psi {
            let some = psi.primary_some().value();
            self.cpu_psi_some_sum += f64::from(some);
            self.cpu_psi_some_n = self.cpu_psi_some_n.saturating_add(1);
            self.cpu_psi_some_max = Some(self.cpu_psi_some_max.map_or(some, |m| m.max(some)));
        }
        self.run_queue_sum = self
            .run_queue_sum
            .saturating_add(u64::from(snap.cpu.run_queue_len));
        self.run_queue_max = self.run_queue_max.max(snap.cpu.run_queue_len);

        let mem_used = snap
            .memory
            .total
            .as_u64()
            .saturating_sub(snap.memory.available.as_u64());
        self.mem_used_sum = self.mem_used_sum.saturating_add(u128::from(mem_used));
        self.mem_used_max = self.mem_used_max.max(mem_used);
        self.mem_total_bytes = self.mem_total_bytes.max(snap.memory.total.as_u64());
        let swap_used = snap.memory.swap_used.as_u64();
        self.swap_used_sum = self.swap_used_sum.saturating_add(u128::from(swap_used));
        self.swap_used_max = self.swap_used_max.max(swap_used);
        self.swap_total_bytes = self.swap_total_bytes.max(snap.memory.swap_total.as_u64());
        if let Some(psi) = snap.memory.psi {
            self.mem_psi_some_sum += f64::from(psi.primary_some().value());
            self.mem_psi_some_n = self.mem_psi_some_n.saturating_add(1);
            self.mem_psi_full_sum += f64::from(psi.full_avg10.value());
            self.mem_psi_full_n = self.mem_psi_full_n.saturating_add(1);
        }
        if let Some(v) = snap.memory.swap_in_pages_per_sec {
            self.swap_in_sum += v as f64;
            self.swap_in_n = self.swap_in_n.saturating_add(1);
        }
        if let Some(v) = snap.memory.swap_out_pages_per_sec {
            self.swap_out_sum += v as f64;
            self.swap_out_n = self.swap_out_n.saturating_add(1);
        }
        if let Some(v) = snap.memory.major_faults_per_sec {
            self.majflt_sum += v as f64;
            self.majflt_n = self.majflt_n.saturating_add(1);
        }
        self.oom_kills_sum = self
            .oom_kills_sum
            .saturating_add(snap.memory.oom_kills_delta.unwrap_or(0));

        self.disk_read_sum = self
            .disk_read_sum
            .saturating_add(u128::from(snap.storage.read_bytes_per_sec));
        self.disk_write_sum = self
            .disk_write_sum
            .saturating_add(u128::from(snap.storage.write_bytes_per_sec));
        self.disk_busy_sum += f64::from(snap.storage.busy_pct.value());
        self.disk_await_sum += f64::from(snap.storage.await_ms.value());
        if let Some(qd) = snap.storage.queue_depth {
            self.disk_qdepth_sum += f64::from(qd.value());
            self.disk_qdepth_n = self.disk_qdepth_n.saturating_add(1);
        }
        if let Some(psi) = snap.storage.psi {
            self.io_psi_full_sum += f64::from(psi.full_avg10.value());
            self.io_psi_full_n = self.io_psi_full_n.saturating_add(1);
        }

        if let Some(gpu) = snap.gpus.first() {
            self.gpu_util_sum += f64::from(gpu.busy_pct.value());
            self.gpu_util_n = self.gpu_util_n.saturating_add(1);
            let vram_used = gpu.vram_used.as_u64();
            self.gpu_vram_used_max = Some(
                self.gpu_vram_used_max
                    .map_or(vram_used, |m| m.max(vram_used)),
            );
            let vram_total = gpu.vram_total.as_u64();
            if vram_total > 0 {
                self.gpu_vram_total_bytes = Some(
                    self.gpu_vram_total_bytes
                        .map_or(vram_total, |m| m.max(vram_total)),
                );
            }
            if snap.gpus.iter().any(|g| g.throttled) {
                self.gpu_throttled_samples = self.gpu_throttled_samples.saturating_add(1);
            }
        }
    }

    fn finish(self) -> RollupBucket {
        let n = u64::from(self.sample_count.max(1));
        let nf = n as f64;
        let n128 = u128::from(n);
        let opt_avg = |sum: f64, cnt: u32| -> Option<f32> {
            (cnt > 0).then_some((sum / f64::from(cnt)) as f32)
        };
        RollupBucket {
            ts_ms: self.bucket_ts_ms,
            sample_count: self.sample_count,
            cpu_pct_avg: (self.cpu_pct_sum / nf) as f32,
            cpu_pct_max: self.cpu_pct_max,
            cpu_psi_some_avg: opt_avg(self.cpu_psi_some_sum, self.cpu_psi_some_n),
            cpu_psi_some_max: self.cpu_psi_some_max,
            run_queue_avg: (self.run_queue_sum as f64 / nf) as f32,
            run_queue_max: self.run_queue_max,
            mem_used_bytes_avg: u64::try_from(self.mem_used_sum / n128).unwrap_or(u64::MAX),
            mem_used_bytes_max: self.mem_used_max,
            mem_total_bytes: self.mem_total_bytes,
            swap_used_bytes_avg: u64::try_from(self.swap_used_sum / n128).unwrap_or(u64::MAX),
            swap_used_bytes_max: self.swap_used_max,
            swap_total_bytes: self.swap_total_bytes,
            mem_psi_some_avg: opt_avg(self.mem_psi_some_sum, self.mem_psi_some_n),
            mem_psi_full_avg: opt_avg(self.mem_psi_full_sum, self.mem_psi_full_n),
            swap_in_pg_s_avg: opt_avg(self.swap_in_sum, self.swap_in_n),
            swap_out_pg_s_avg: opt_avg(self.swap_out_sum, self.swap_out_n),
            majflt_s_avg: opt_avg(self.majflt_sum, self.majflt_n),
            oom_kills_sum: self.oom_kills_sum,
            disk_read_bps_avg: u64::try_from(self.disk_read_sum / n128).unwrap_or(u64::MAX),
            disk_write_bps_avg: u64::try_from(self.disk_write_sum / n128).unwrap_or(u64::MAX),
            disk_busy_pct_avg: (self.disk_busy_sum / nf) as f32,
            disk_await_ms_avg: (self.disk_await_sum / nf) as f32,
            disk_qdepth_avg: opt_avg(self.disk_qdepth_sum, self.disk_qdepth_n),
            io_psi_full_avg: opt_avg(self.io_psi_full_sum, self.io_psi_full_n),
            gpu_util_pct_avg: opt_avg(self.gpu_util_sum, self.gpu_util_n),
            gpu_vram_used_bytes_max: self.gpu_vram_used_max,
            gpu_vram_total_bytes: self.gpu_vram_total_bytes,
            gpu_throttled_samples: self.gpu_throttled_samples,
        }
    }
}

#[derive(Debug, Clone)]
struct CgroupAccum {
    sample_count: u32,
    cpu_pct_sum: f64,
    cpu_pct_max: f32,
    mem_current_max: u64,
    mem_peak_max: Option<u64>,
    mem_psi_some_sum: f64,
    mem_psi_some_n: u32,
    io_read_sum: u128,
    io_write_sum: u128,
    oom_kills_sum: u64,
}

impl CgroupAccum {
    fn new() -> Self {
        Self {
            sample_count: 0,
            cpu_pct_sum: 0.0,
            cpu_pct_max: 0.0,
            mem_current_max: 0,
            mem_peak_max: None,
            mem_psi_some_sum: 0.0,
            mem_psi_some_n: 0,
            io_read_sum: 0,
            io_write_sum: 0,
            oom_kills_sum: 0,
        }
    }

    fn observe(&mut self, cg: &baro_core::types::CgroupSample) {
        self.sample_count = self.sample_count.saturating_add(1);
        let cpu = cg.cpu_pct.value();
        self.cpu_pct_sum += f64::from(cpu);
        self.cpu_pct_max = self.cpu_pct_max.max(cpu);
        self.mem_current_max = self.mem_current_max.max(cg.memory_current.as_u64());
        if let Some(peak) = cg.memory_peak {
            let p = peak.as_u64();
            self.mem_peak_max = Some(self.mem_peak_max.map_or(p, |m| m.max(p)));
        }
        if let Some(psi) = cg.memory_psi {
            self.mem_psi_some_sum += f64::from(psi.primary_some().value());
            self.mem_psi_some_n = self.mem_psi_some_n.saturating_add(1);
        }
        self.io_read_sum = self
            .io_read_sum
            .saturating_add(u128::from(cg.io_read_bytes_per_sec));
        self.io_write_sum = self
            .io_write_sum
            .saturating_add(u128::from(cg.io_write_bytes_per_sec));
        self.oom_kills_sum = self.oom_kills_sum.saturating_add(cg.oom_kills_delta);
    }

    fn finish(self, ts_ms: u64, path: String) -> CgroupRollupSample {
        let nf = f64::from(self.sample_count.max(1));
        let n128 = u128::from(self.sample_count.max(1));
        CgroupRollupSample {
            ts_ms,
            path: Arc::from(path),
            sample_count: self.sample_count.max(1),
            cpu_pct_avg: (self.cpu_pct_sum / nf) as f32,
            cpu_pct_max: self.cpu_pct_max,
            mem_current_bytes_max: self.mem_current_max,
            mem_peak_bytes_max: self.mem_peak_max,
            mem_psi_some_avg: (self.mem_psi_some_n > 0)
                .then_some((self.mem_psi_some_sum / f64::from(self.mem_psi_some_n)) as f32),
            io_read_bps_avg: u64::try_from(self.io_read_sum / n128).unwrap_or(u64::MAX),
            io_write_bps_avg: u64::try_from(self.io_write_sum / n128).unwrap_or(u64::MAX),
            oom_kills_sum: self.oom_kills_sum,
        }
    }
}

fn top_cgroup_rows(
    ts_ms: u64,
    map: HashMap<String, CgroupAccum>,
    limit: usize,
) -> Vec<CgroupRollupSample> {
    let mut rows: Vec<CgroupRollupSample> = map
        .into_iter()
        .map(|(path, acc)| acc.finish(ts_ms, path))
        .collect();
    rows.sort_by(|a, b| {
        b.oom_kills_sum
            .cmp(&a.oom_kills_sum)
            .then_with(|| b.cpu_pct_max.total_cmp(&a.cpu_pct_max))
            .then_with(|| b.mem_current_bytes_max.cmp(&a.mem_current_bytes_max))
            .then_with(|| a.path.cmp(&b.path))
    });
    rows.truncate(limit);
    rows
}

fn host_meta_from_snapshot(snap: &SystemSnapshot) -> SizingHostMeta {
    let first_gpu = snap.gpus.first();
    SizingHostMeta {
        host_id: snap.host.id.as_str().to_owned(),
        os_name: snap.host.os_name.clone(),
        cpu_model: snap.host.hardware_summary.clone(),
        logical_cores: snap.logical_core_count(),
        mem_total_bytes: snap.memory.total.as_u64(),
        swap_total_bytes: snap.memory.swap_total.as_u64(),
        gpu_name: first_gpu.map(|g| g.name.clone()),
        gpu_vram_total_bytes: first_gpu.map(|g| g.vram_total.as_u64()).filter(|&b| b > 0),
    }
}

/// Pure in-memory accumulator converting 1 Hz snapshots into 10s, 1m, and 5m rollup batches.
#[derive(Debug, Default)]
pub struct RollupAggregator {
    host: Option<SizingHostMeta>,
    open_10s: Option<BucketAccum>,
    open_1m: Option<BucketAccum>,
    open_5m: Option<BucketAccum>,
    cgroups_1m: HashMap<String, CgroupAccum>,
    cgroups_5m: HashMap<String, CgroupAccum>,
    pending_events: Vec<RollupEvent>,
    was_stalled: bool,
    was_gpu_throttled: bool,
}

impl RollupAggregator {
    /// Creates an empty aggregator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Observes one snapshot and returns a batch whenever the 10s, 1m, or 5m bucket rolls over.
    pub fn observe(&mut self, snap: &SystemSnapshot) -> Option<RollupFlushBatch> {
        self.host = Some(host_meta_from_snapshot(snap));
        let mut batch = RollupFlushBatch::default();

        let ts_10s = (snap.timestamp_ms / TIER_10S_BUCKET_MS) * TIER_10S_BUCKET_MS;
        let ts_1m = (snap.timestamp_ms / TIER_1M_BUCKET_MS) * TIER_1M_BUCKET_MS;
        let ts_5m = (snap.timestamp_ms / TIER_5M_BUCKET_MS) * TIER_5M_BUCKET_MS;

        if self
            .open_10s
            .as_ref()
            .is_some_and(|b| b.bucket_ts_ms != ts_10s)
            && let Some(done) = self.open_10s.take()
        {
            batch.buckets_10s.push(done.finish());
        }
        if self
            .open_1m
            .as_ref()
            .is_some_and(|b| b.bucket_ts_ms != ts_1m)
            && let Some(done) = self.open_1m.take()
        {
            let ts = done.bucket_ts_ms;
            batch.buckets_1m.push(done.finish());
            let cg_map = std::mem::take(&mut self.cgroups_1m);
            batch
                .cgroups_1m
                .extend(top_cgroup_rows(ts, cg_map, TOP_CGROUPS_PER_BUCKET));
        }
        if self
            .open_5m
            .as_ref()
            .is_some_and(|b| b.bucket_ts_ms != ts_5m)
            && let Some(done) = self.open_5m.take()
        {
            let ts = done.bucket_ts_ms;
            batch.buckets_5m.push(done.finish());
            let cg_map = std::mem::take(&mut self.cgroups_5m);
            batch
                .cgroups_5m
                .extend(top_cgroup_rows(ts, cg_map, TOP_CGROUPS_PER_BUCKET));
        }

        self.open_10s
            .get_or_insert_with(|| BucketAccum::new(ts_10s))
            .observe(snap);
        self.open_1m
            .get_or_insert_with(|| BucketAccum::new(ts_1m))
            .observe(snap);
        self.open_5m
            .get_or_insert_with(|| BucketAccum::new(ts_5m))
            .observe(snap);
        for cg in &snap.cgroups {
            if !cg.is_leaf {
                continue;
            }
            self.cgroups_1m
                .entry(cg.path.as_ref().to_owned())
                .or_insert_with(CgroupAccum::new)
                .observe(cg);
            self.cgroups_5m
                .entry(cg.path.as_ref().to_owned())
                .or_insert_with(CgroupAccum::new)
                .observe(cg);
        }

        self.detect_events(snap);
        if batch.is_empty() {
            None
        } else {
            batch.host.clone_from(&self.host);
            batch.events = std::mem::take(&mut self.pending_events);
            Some(batch)
        }
    }

    fn detect_events(&mut self, snap: &SystemSnapshot) {
        let host_oom = snap.memory.oom_kills_delta.unwrap_or(0);
        let oom_cg = snap
            .cgroups
            .iter()
            .filter(|c| c.oom_kills_delta > 0)
            .max_by_key(|c| (c.is_leaf, c.oom_kills_delta));
        if host_oom > 0 || oom_cg.is_some() {
            let cg_path = oom_cg.map(|c| c.path.as_ref().to_owned());
            let detail = oom_cg.map_or_else(
                || format!("{host_oom} process(es) killed by OOM killer"),
                |cg| {
                    if host_oom > cg.oom_kills_delta {
                        format!(
                            "{host_oom} OOM kill(s) ({} in cgroup {})",
                            cg.oom_kills_delta,
                            cg.short_name()
                        )
                    } else {
                        format!(
                            "{} kill(s) in cgroup {}",
                            cg.oom_kills_delta,
                            cg.short_name()
                        )
                    }
                },
            );
            self.pending_events.push(RollupEvent {
                ts_ms: snap.timestamp_ms,
                kind: String::from("oom_kill"),
                severity: String::from("stalled"),
                cgroup_path: cg_path,
                detail,
            });
        }

        let eval = evaluate(snap, Lens::General);
        let is_stalled = eval.health == HealthState::Stalled;
        if is_stalled && !self.was_stalled && host_oom == 0 {
            let banner = baro_core::explain::banner_verdict(&eval);
            let detail = if banner.state != HealthState::Healthy && !banner.detail.is_empty() {
                banner.detail.to_owned()
            } else if banner.state != HealthState::Healthy {
                banner.title.to_owned()
            } else {
                String::from("Host entered Stalled state")
            };
            let cgroup_path = (banner.from_verdict
                && eval.verdict.scope == baro_core::explain::VerdictScope::Cgroup)
                .then(|| {
                    eval.verdict
                        .culprit
                        .as_ref()
                        .and_then(|c| c.cgroup_path.clone())
                })
                .flatten();
            self.pending_events.push(RollupEvent {
                ts_ms: snap.timestamp_ms,
                kind: String::from("stalled"),
                severity: String::from("stalled"),
                cgroup_path,
                detail,
            });
        }
        self.was_stalled = is_stalled;

        let is_throttled = snap.gpus.iter().any(|g| g.throttled);
        if is_throttled && !self.was_gpu_throttled {
            let name = snap
                .gpus
                .iter()
                .find(|g| g.throttled)
                .map_or("GPU", |g| g.name.as_str());
            self.pending_events.push(RollupEvent {
                ts_ms: snap.timestamp_ms,
                kind: String::from("gpu_throttle"),
                severity: String::from("pressured"),
                cgroup_path: None,
                detail: format!("{name} reported thermal/power throttling"),
            });
        }
        self.was_gpu_throttled = is_throttled;
    }

    /// Flushes all open partial buckets and pending events (used on daemon shutdown).
    pub fn flush_all(&mut self) -> Option<RollupFlushBatch> {
        let mut batch = RollupFlushBatch {
            host: self.host.clone(),
            events: std::mem::take(&mut self.pending_events),
            ..RollupFlushBatch::default()
        };
        if let Some(done) = self.open_10s.take() {
            batch.buckets_10s.push(done.finish());
        }
        if let Some(done) = self.open_1m.take() {
            let ts = done.bucket_ts_ms;
            batch.buckets_1m.push(done.finish());
            let cg_map = std::mem::take(&mut self.cgroups_1m);
            batch
                .cgroups_1m
                .extend(top_cgroup_rows(ts, cg_map, TOP_CGROUPS_PER_BUCKET));
        }
        if let Some(done) = self.open_5m.take() {
            let ts = done.bucket_ts_ms;
            batch.buckets_5m.push(done.finish());
            let cg_map = std::mem::take(&mut self.cgroups_5m);
            batch
                .cgroups_5m
                .extend(top_cgroup_rows(ts, cg_map, TOP_CGROUPS_PER_BUCKET));
        }
        (!batch.is_empty()).then_some(batch)
    }
}

fn reject_if_symlink(path: &Path) -> Result<(), RollupStoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(RollupStoreError::InvalidPath(format!(
            "refusing symlink path '{}'",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RollupStoreError::Io(err)),
    }
}

fn ensure_private_parent(path: &Path) -> Result<(), RollupStoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        reject_if_symlink(parent)?;
        if !parent.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(parent)?;
            }
        }
    }
    Ok(())
}

fn chmod_private_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_size_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

fn rollup_table_name(tier: RollupTier) -> &'static str {
    match tier {
        RollupTier::TenSec => "rollup_10s",
        RollupTier::OneMin => "rollup_1m",
        RollupTier::FiveMin => "rollup_5m",
    }
}

fn cgroup_table_name(tier: RollupTier) -> Option<&'static str> {
    match tier {
        RollupTier::TenSec => None,
        RollupTier::OneMin => Some("cgroup_rollup_1m"),
        RollupTier::FiveMin => Some("cgroup_rollup_5m"),
    }
}

fn init_schema(conn: &Connection) -> Result<(), RollupStoreError> {
    let ver: i64 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if ver > SCHEMA_VERSION {
        return Err(RollupStoreError::UnsupportedSchemaVersion(ver));
    }
    if ver == 0 {
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA auto_vacuum = INCREMENTAL;",
        )?;
    }
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;",
    )?;
    let create_rollup_sql = |table: &str| {
        format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                ts_ms INTEGER PRIMARY KEY,
                sample_count INTEGER NOT NULL,
                cpu_pct_avg REAL NOT NULL,
                cpu_pct_max REAL NOT NULL,
                cpu_psi_some_avg REAL,
                cpu_psi_some_max REAL,
                run_queue_avg REAL NOT NULL,
                run_queue_max INTEGER NOT NULL,
                mem_used_bytes_avg INTEGER NOT NULL,
                mem_used_bytes_max INTEGER NOT NULL,
                mem_total_bytes INTEGER NOT NULL,
                swap_used_bytes_avg INTEGER NOT NULL,
                swap_used_bytes_max INTEGER NOT NULL,
                swap_total_bytes INTEGER NOT NULL,
                mem_psi_some_avg REAL,
                mem_psi_full_avg REAL,
                swap_in_pg_s_avg REAL,
                swap_out_pg_s_avg REAL,
                majflt_s_avg REAL,
                oom_kills_sum INTEGER NOT NULL,
                disk_read_bps_avg INTEGER NOT NULL,
                disk_write_bps_avg INTEGER NOT NULL,
                disk_busy_pct_avg REAL NOT NULL,
                disk_await_ms_avg REAL NOT NULL,
                disk_qdepth_avg REAL,
                io_psi_full_avg REAL,
                gpu_util_pct_avg REAL,
                gpu_vram_used_bytes_max INTEGER,
                gpu_vram_total_bytes INTEGER,
                gpu_throttled_samples INTEGER NOT NULL
            ) STRICT, WITHOUT ROWID;"
        )
    };
    let create_cg_sql = |table: &str, idx: &str| {
        format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                ts_ms INTEGER NOT NULL,
                path_id INTEGER NOT NULL,
                sample_count INTEGER NOT NULL DEFAULT 1,
                cpu_pct_avg REAL NOT NULL,
                cpu_pct_max REAL NOT NULL,
                mem_current_bytes_max INTEGER NOT NULL,
                mem_peak_bytes_max INTEGER,
                mem_psi_some_avg REAL,
                io_read_bps_avg INTEGER NOT NULL,
                io_write_bps_avg INTEGER NOT NULL,
                oom_kills_sum INTEGER NOT NULL,
                PRIMARY KEY (path_id, ts_ms),
                FOREIGN KEY (path_id) REFERENCES cgroup_dict(id) ON DELETE CASCADE
            ) STRICT, WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS {idx} ON {table} (ts_ms);"
        )
    };
    let mut ddl = String::from(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS cgroup_dict (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL UNIQUE
        ) STRICT;
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY,
            ts_ms INTEGER NOT NULL,
            kind TEXT NOT NULL,
            severity TEXT NOT NULL,
            cgroup_path TEXT,
            detail TEXT NOT NULL
        ) STRICT;
        CREATE INDEX IF NOT EXISTS idx_events_ts ON events (ts_ms, id);",
    );
    ddl.push_str(&create_rollup_sql("rollup_10s"));
    ddl.push_str(&create_rollup_sql("rollup_1m"));
    ddl.push_str(&create_rollup_sql("rollup_5m"));
    ddl.push_str(&create_cg_sql("cgroup_rollup_1m", "idx_cg_1m_ts"));
    ddl.push_str(&create_cg_sql("cgroup_rollup_5m", "idx_cg_5m_ts"));
    let _ = write!(ddl, "PRAGMA user_version = {SCHEMA_VERSION};");
    conn.execute_batch(&ddl)?;
    Ok(())
}

/// Direct read/write handle to the SQLite WAL rollup store (used by writer thread and tests).
pub struct RollupStore {
    conn: Connection,
    path: PathBuf,
    max_bytes: u64,
}

impl fmt::Debug for RollupStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RollupStore")
            .field("path", &self.path)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl RollupStore {
    /// Opens or creates the rollup database with strict permissions and WAL mode.
    ///
    /// # Errors
    /// Rejects symlinks, newer schema versions, I/O errors, or SQLite errors.
    pub fn open_rw(path: PathBuf, max_bytes: u64) -> Result<Self, RollupStoreError> {
        reject_if_symlink(&path)?;
        ensure_private_parent(&path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        chmod_private_file(&path);
        init_schema(&conn)?;
        chmod_private_file(&sidecar_path(&path, "-wal"));
        chmod_private_file(&sidecar_path(&path, "-shm"));
        Ok(Self {
            conn,
            path,
            max_bytes: max_bytes.max(1024 * 1024),
        })
    }

    /// Commits one [`RollupFlushBatch`] atomically inside `BEGIN IMMEDIATE ... COMMIT`.
    ///
    /// # Errors
    /// Returns SQLite errors without leaving partial rows committed.
    pub fn write_batch(&mut self, batch: &RollupFlushBatch) -> Result<(), RollupStoreError> {
        if batch.is_empty() && batch.host.is_none() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(ref host) = batch.host {
            let json = serde_json::to_string(host).unwrap_or_default();
            if !json.is_empty() {
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES ('host', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value;",
                    params![json],
                )?;
            }
        }
        insert_rollup_rows(&tx, RollupTier::TenSec, &batch.buckets_10s)?;
        insert_rollup_rows(&tx, RollupTier::OneMin, &batch.buckets_1m)?;
        insert_rollup_rows(&tx, RollupTier::FiveMin, &batch.buckets_5m)?;
        insert_cgroup_rows(&tx, "cgroup_rollup_1m", &batch.cgroups_1m)?;
        insert_cgroup_rows(&tx, "cgroup_rollup_5m", &batch.cgroups_5m)?;
        if !batch.events.is_empty() {
            let mut stmt = tx.prepare(
                "INSERT INTO events (ts_ms, kind, severity, cgroup_path, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5);",
            )?;
            for ev in &batch.events {
                stmt.execute(params![
                    u64_to_i64(ev.ts_ms),
                    ev.kind,
                    ev.severity,
                    ev.cgroup_path,
                    ev.detail
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Applies tiered retention pruning, orphan dictionary cleanup, and hard disk-cap enforcement.
    ///
    /// # Errors
    /// Returns SQLite errors encountered during pruning or checkpointing.
    pub fn prune_and_cap(&mut self, now_ms: u64) -> Result<(), RollupStoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cut_10s = u64_to_i64(now_ms.saturating_sub(TIER_10S_RETENTION_MS));
        let cut_1m = u64_to_i64(now_ms.saturating_sub(TIER_1M_RETENTION_MS));
        let cut_5m = u64_to_i64(now_ms.saturating_sub(TIER_5M_RETENTION_MS));
        tx.execute("DELETE FROM rollup_10s WHERE ts_ms < ?1;", params![cut_10s])?;
        tx.execute("DELETE FROM rollup_1m WHERE ts_ms < ?1;", params![cut_1m])?;
        tx.execute("DELETE FROM rollup_5m WHERE ts_ms < ?1;", params![cut_5m])?;
        tx.execute(
            "DELETE FROM cgroup_rollup_1m WHERE ts_ms < ?1;",
            params![cut_1m],
        )?;
        tx.execute(
            "DELETE FROM cgroup_rollup_5m WHERE ts_ms < ?1;",
            params![cut_5m],
        )?;
        tx.execute(
            "DELETE FROM events WHERE id NOT IN (
                SELECT id FROM events ORDER BY ts_ms DESC, id DESC LIMIT ?1
            );",
            params![MAX_EVENTS_RETAINED],
        )?;
        delete_orphan_cgroups(&tx)?;
        tx.commit()?;

        run_incremental_vacuum(&self.conn, 64)?;
        run_wal_checkpoint(&self.conn, "PASSIVE")?;

        if self.total_disk_bytes() > self.max_bytes {
            self.trim_for_disk_cap()?;
        }
        Ok(())
    }

    fn trim_for_disk_cap(&mut self) -> Result<(), RollupStoreError> {
        for _ in 0..12 {
            let before_bytes = self.total_disk_bytes();
            if before_bytes <= self.max_bytes {
                break;
            }
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            trim_oldest_slice(&tx, "rollup_10s")?;
            trim_oldest_slice(&tx, "rollup_1m")?;
            trim_oldest_slice(&tx, "rollup_5m")?;
            trim_oldest_slice(&tx, "cgroup_rollup_1m")?;
            trim_oldest_slice(&tx, "cgroup_rollup_5m")?;
            delete_orphan_cgroups(&tx)?;
            tx.commit()?;
            run_incremental_vacuum(&self.conn, 1024)?;
            run_wal_checkpoint(&self.conn, "TRUNCATE")?;
            if self.total_disk_bytes() >= before_bytes {
                break;
            }
        }
        Ok(())
    }

    /// Runs a full truncating WAL checkpoint (used on clean shutdown and size measurements).
    ///
    /// # Errors
    /// Returns SQLite errors from `wal_checkpoint(TRUNCATE)`.
    pub fn checkpoint_truncate(&self) -> Result<(), RollupStoreError> {
        run_incremental_vacuum(&self.conn, 1024)?;
        run_wal_checkpoint(&self.conn, "TRUNCATE")?;
        Ok(())
    }

    /// Total on-disk bytes for the DB file plus `-wal` sidecar.
    #[must_use]
    pub fn total_disk_bytes(&self) -> u64 {
        let wal = sidecar_path(&self.path, "-wal");
        file_size_or_zero(&self.path).saturating_add(file_size_or_zero(&wal))
    }

    /// Database main-file bytes.
    #[must_use]
    pub fn main_db_bytes(&self) -> u64 {
        file_size_or_zero(&self.path)
    }

    /// Returns SQLite `EXPLAIN QUERY PLAN` output for `sql` (used by tests to verify index usage).
    ///
    /// # Errors
    /// Returns SQLite errors from preparing or stepping the plan query.
    pub fn explain_query_plan(&self, sql: &str) -> Result<Vec<String>, RollupStoreError> {
        let mut stmt = self.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(3))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn run_incremental_vacuum(conn: &Connection, pages: u32) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({pages});"))?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

fn run_wal_checkpoint(conn: &Connection, mode: &str) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA wal_checkpoint({mode});"))?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

fn delete_orphan_cgroups(tx: &rusqlite::Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute(
        "DELETE FROM cgroup_dict WHERE NOT EXISTS (
            SELECT 1 FROM cgroup_rollup_1m WHERE path_id = cgroup_dict.id
        ) AND NOT EXISTS (
            SELECT 1 FROM cgroup_rollup_5m WHERE path_id = cgroup_dict.id
        );",
        [],
    )?;
    Ok(())
}

fn trim_oldest_slice(tx: &rusqlite::Transaction<'_>, table: &str) -> Result<(), rusqlite::Error> {
    let count: i64 = tx.query_row(&format!("SELECT COUNT(*) FROM {table};"), [], |r| r.get(0))?;
    if count <= 1 {
        return Ok(());
    }
    let drop_n = (count / CAP_TRIM_PCT_DENOM).max(1);
    let cutoff: Option<i64> = tx
        .query_row(
            &format!("SELECT ts_ms FROM {table} ORDER BY ts_ms ASC LIMIT 1 OFFSET ?1;"),
            params![drop_n],
            |r| r.get(0),
        )
        .ok();
    if let Some(ts) = cutoff {
        tx.execute(
            &format!("DELETE FROM {table} WHERE ts_ms < ?1;"),
            params![ts],
        )?;
    }
    Ok(())
}

fn weighted_real_sql(table: &str, col: &str) -> String {
    format!(
        "((1.0 * {table}.{col} * {table}.sample_count) + (1.0 * excluded.{col} * excluded.sample_count)) / MAX(1, {table}.sample_count + excluded.sample_count)"
    )
}

fn weighted_int_sql(table: &str, col: &str) -> String {
    format!("CAST(ROUND({}) AS INTEGER)", weighted_real_sql(table, col))
}

fn weighted_opt_real_sql(table: &str, col: &str) -> String {
    format!(
        "CASE WHEN {table}.{col} IS NULL THEN excluded.{col} WHEN excluded.{col} IS NULL THEN {table}.{col} ELSE {} END",
        weighted_real_sql(table, col)
    )
}

fn max_opt_sql(table: &str, col: &str) -> String {
    format!(
        "CASE WHEN {table}.{col} IS NULL THEN excluded.{col} WHEN excluded.{col} IS NULL THEN {table}.{col} ELSE MAX({table}.{col}, excluded.{col}) END"
    )
}

fn rollup_upsert_sql(table: &str) -> String {
    format!(
        "INSERT INTO {table} (
            ts_ms, sample_count, cpu_pct_avg, cpu_pct_max,
            cpu_psi_some_avg, cpu_psi_some_max, run_queue_avg, run_queue_max,
            mem_used_bytes_avg, mem_used_bytes_max, mem_total_bytes,
            swap_used_bytes_avg, swap_used_bytes_max, swap_total_bytes,
            mem_psi_some_avg, mem_psi_full_avg, swap_in_pg_s_avg, swap_out_pg_s_avg,
            majflt_s_avg, oom_kills_sum, disk_read_bps_avg, disk_write_bps_avg,
            disk_busy_pct_avg, disk_await_ms_avg, disk_qdepth_avg, io_psi_full_avg,
            gpu_util_pct_avg, gpu_vram_used_bytes_max, gpu_vram_total_bytes, gpu_throttled_samples
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30
        ) ON CONFLICT(ts_ms) DO UPDATE SET
            cpu_pct_avg = {cpu_avg},
            cpu_pct_max = MAX({table}.cpu_pct_max, excluded.cpu_pct_max),
            cpu_psi_some_avg = {cpu_psi_avg},
            cpu_psi_some_max = {cpu_psi_max},
            run_queue_avg = {rq_avg},
            run_queue_max = MAX({table}.run_queue_max, excluded.run_queue_max),
            mem_used_bytes_avg = {mem_avg},
            mem_used_bytes_max = MAX({table}.mem_used_bytes_max, excluded.mem_used_bytes_max),
            mem_total_bytes = MAX({table}.mem_total_bytes, excluded.mem_total_bytes),
            swap_used_bytes_avg = {swap_avg},
            swap_used_bytes_max = MAX({table}.swap_used_bytes_max, excluded.swap_used_bytes_max),
            swap_total_bytes = MAX({table}.swap_total_bytes, excluded.swap_total_bytes),
            mem_psi_some_avg = {mem_psi_some},
            mem_psi_full_avg = {mem_psi_full},
            swap_in_pg_s_avg = {swap_in},
            swap_out_pg_s_avg = {swap_out},
            majflt_s_avg = {majflt},
            oom_kills_sum = {table}.oom_kills_sum + excluded.oom_kills_sum,
            disk_read_bps_avg = {disk_read},
            disk_write_bps_avg = {disk_write},
            disk_busy_pct_avg = {disk_busy},
            disk_await_ms_avg = {disk_await},
            disk_qdepth_avg = {disk_qd},
            io_psi_full_avg = {io_psi},
            gpu_util_pct_avg = {gpu_util},
            gpu_vram_used_bytes_max = {gpu_vram_used},
            gpu_vram_total_bytes = {gpu_vram_total},
            gpu_throttled_samples = {table}.gpu_throttled_samples + excluded.gpu_throttled_samples,
            sample_count = {table}.sample_count + excluded.sample_count;",
        cpu_avg = weighted_real_sql(table, "cpu_pct_avg"),
        cpu_psi_avg = weighted_opt_real_sql(table, "cpu_psi_some_avg"),
        cpu_psi_max = max_opt_sql(table, "cpu_psi_some_max"),
        rq_avg = weighted_real_sql(table, "run_queue_avg"),
        mem_avg = weighted_int_sql(table, "mem_used_bytes_avg"),
        swap_avg = weighted_int_sql(table, "swap_used_bytes_avg"),
        mem_psi_some = weighted_opt_real_sql(table, "mem_psi_some_avg"),
        mem_psi_full = weighted_opt_real_sql(table, "mem_psi_full_avg"),
        swap_in = weighted_opt_real_sql(table, "swap_in_pg_s_avg"),
        swap_out = weighted_opt_real_sql(table, "swap_out_pg_s_avg"),
        majflt = weighted_opt_real_sql(table, "majflt_s_avg"),
        disk_read = weighted_int_sql(table, "disk_read_bps_avg"),
        disk_write = weighted_int_sql(table, "disk_write_bps_avg"),
        disk_busy = weighted_real_sql(table, "disk_busy_pct_avg"),
        disk_await = weighted_real_sql(table, "disk_await_ms_avg"),
        disk_qd = weighted_opt_real_sql(table, "disk_qdepth_avg"),
        io_psi = weighted_opt_real_sql(table, "io_psi_full_avg"),
        gpu_util = weighted_opt_real_sql(table, "gpu_util_pct_avg"),
        gpu_vram_used = max_opt_sql(table, "gpu_vram_used_bytes_max"),
        gpu_vram_total = max_opt_sql(table, "gpu_vram_total_bytes"),
    )
}

fn insert_rollup_rows(
    tx: &rusqlite::Transaction<'_>,
    tier: RollupTier,
    rows: &[RollupBucket],
) -> Result<(), rusqlite::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let sql = rollup_upsert_sql(rollup_table_name(tier));
    let mut stmt = tx.prepare(&sql)?;
    for b in rows {
        stmt.execute(params![
            u64_to_i64(b.ts_ms),
            i64::from(b.sample_count),
            f64::from(b.cpu_pct_avg),
            f64::from(b.cpu_pct_max),
            b.cpu_psi_some_avg.map(f64::from),
            b.cpu_psi_some_max.map(f64::from),
            f64::from(b.run_queue_avg),
            i64::from(b.run_queue_max),
            u64_to_i64(b.mem_used_bytes_avg),
            u64_to_i64(b.mem_used_bytes_max),
            u64_to_i64(b.mem_total_bytes),
            u64_to_i64(b.swap_used_bytes_avg),
            u64_to_i64(b.swap_used_bytes_max),
            u64_to_i64(b.swap_total_bytes),
            b.mem_psi_some_avg.map(f64::from),
            b.mem_psi_full_avg.map(f64::from),
            b.swap_in_pg_s_avg.map(f64::from),
            b.swap_out_pg_s_avg.map(f64::from),
            b.majflt_s_avg.map(f64::from),
            u64_to_i64(b.oom_kills_sum),
            u64_to_i64(b.disk_read_bps_avg),
            u64_to_i64(b.disk_write_bps_avg),
            f64::from(b.disk_busy_pct_avg),
            f64::from(b.disk_await_ms_avg),
            b.disk_qdepth_avg.map(f64::from),
            b.io_psi_full_avg.map(f64::from),
            b.gpu_util_pct_avg.map(f64::from),
            b.gpu_vram_used_bytes_max.map(u64_to_i64),
            b.gpu_vram_total_bytes.map(u64_to_i64),
            i64::from(b.gpu_throttled_samples),
        ])?;
    }
    Ok(())
}

fn insert_cgroup_rows(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    rows: &[CgroupRollupSample],
) -> Result<(), rusqlite::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut dict_insert =
        tx.prepare("INSERT INTO cgroup_dict (path) VALUES (?1) ON CONFLICT(path) DO NOTHING;")?;
    let mut dict_get = tx.prepare("SELECT id FROM cgroup_dict WHERE path = ?1;")?;
    let sql = format!(
        "INSERT INTO {table} (
            ts_ms, path_id, sample_count, cpu_pct_avg, cpu_pct_max, mem_current_bytes_max,
            mem_peak_bytes_max, mem_psi_some_avg, io_read_bps_avg, io_write_bps_avg, oom_kills_sum
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        ON CONFLICT(path_id, ts_ms) DO UPDATE SET
            cpu_pct_avg = {cpu_avg},
            cpu_pct_max = MAX({table}.cpu_pct_max, excluded.cpu_pct_max),
            mem_current_bytes_max = MAX({table}.mem_current_bytes_max, excluded.mem_current_bytes_max),
            mem_peak_bytes_max = {mem_peak},
            mem_psi_some_avg = {mem_psi},
            io_read_bps_avg = {io_read},
            io_write_bps_avg = {io_write},
            oom_kills_sum = {table}.oom_kills_sum + excluded.oom_kills_sum,
            sample_count = {table}.sample_count + excluded.sample_count;",
        cpu_avg = weighted_real_sql(table, "cpu_pct_avg"),
        mem_peak = max_opt_sql(table, "mem_peak_bytes_max"),
        mem_psi = weighted_opt_real_sql(table, "mem_psi_some_avg"),
        io_read = weighted_int_sql(table, "io_read_bps_avg"),
        io_write = weighted_int_sql(table, "io_write_bps_avg"),
    );
    let mut insert = tx.prepare(&sql)?;
    for cg in rows {
        dict_insert.execute(params![cg.path.as_ref()])?;
        let path_id: i64 = dict_get.query_row(params![cg.path.as_ref()], |r| r.get(0))?;
        insert.execute(params![
            u64_to_i64(cg.ts_ms),
            path_id,
            i64::from(cg.sample_count.max(1)),
            f64::from(cg.cpu_pct_avg),
            f64::from(cg.cpu_pct_max),
            u64_to_i64(cg.mem_current_bytes_max),
            cg.mem_peak_bytes_max.map(u64_to_i64),
            cg.mem_psi_some_avg.map(f64::from),
            u64_to_i64(cg.io_read_bps_avg),
            u64_to_i64(cg.io_write_bps_avg),
            u64_to_i64(cg.oom_kills_sum),
        ])?;
    }
    Ok(())
}

/// Non-blocking background SQLite writer fed over a bounded channel from `barod`'s collector loop.
pub struct RollupWriterHandle {
    tx: Option<SyncSender<RollupFlushBatch>>,
    join: Option<JoinHandle<()>>,
    dropped_batches: Arc<AtomicU64>,
}

impl fmt::Debug for RollupWriterHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RollupWriterHandle")
            .field(
                "dropped_batches",
                &self.dropped_batches.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl RollupWriterHandle {
    /// Opens `path` and spawns the dedicated `barod-rollup` writer thread.
    ///
    /// # Errors
    /// Fails immediately if the DB cannot be opened, is a symlink, or has a newer schema version.
    pub fn spawn(path: PathBuf, max_bytes: u64) -> Result<Self, RollupStoreError> {
        let mut store = RollupStore::open_rw(path, max_bytes)?;
        let (tx, rx) = mpsc::sync_channel::<RollupFlushBatch>(FLUSH_CHANNEL_CAPACITY);
        let dropped_batches = Arc::new(AtomicU64::new(0));
        let join = thread::Builder::new()
            .name(String::from("barod-rollup"))
            .spawn(move || {
                let mut flushes = 0_u64;
                while let Ok(batch) = rx.recv() {
                    if store.write_batch(&batch).is_ok() {
                        flushes = flushes.saturating_add(1);
                        if flushes.is_multiple_of(PRUNE_EVERY_FLUSHES) {
                            let _ = store.prune_and_cap(now_unix_ms());
                        }
                    }
                }
                let _ = store.prune_and_cap(now_unix_ms());
                let _ = store.checkpoint_truncate();
            })?;
        Ok(Self {
            tx: Some(tx),
            join: Some(join),
            dropped_batches,
        })
    }

    /// Enqueues a flush batch without blocking the collector thread.
    pub fn enqueue(&self, batch: RollupFlushBatch) {
        let Some(ref tx) = self.tx else {
            return;
        };
        if let Err(TrySendError::Full(_)) = tx.try_send(batch) {
            let _ = self.dropped_batches.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Number of flush batches dropped due to backpressure.
    #[must_use]
    pub fn dropped_batches(&self) -> u64 {
        self.dropped_batches.load(Ordering::Relaxed)
    }

    /// Sends an optional final shutdown batch without dropping it on a full channel, then waits
    /// for the writer thread to commit, prune, and checkpoint cleanly.
    pub fn flush_and_shutdown(&mut self, final_batch: Option<RollupFlushBatch>) {
        if let (Some(batch), Some(tx)) = (final_batch, self.tx.as_ref()) {
            let _ = tx.send(batch);
        }
        self.shutdown();
    }

    /// Closes the channel and waits for the writer thread to commit and checkpoint cleanly.
    pub fn shutdown(&mut self) {
        drop(self.tx.take());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for RollupWriterHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_ro(path: &Path) -> Result<Option<Connection>, RollupStoreError> {
    reject_if_symlink(path)?;
    if !path.exists() {
        return Ok(None);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    let ver: i64 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if ver > SCHEMA_VERSION {
        return Err(RollupStoreError::UnsupportedSchemaVersion(ver));
    }
    Ok(Some(conn))
}

fn read_host_meta(conn: &Connection) -> Option<SizingHostMeta> {
    let raw: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'host';", [], |r| {
            r.get(0)
        })
        .ok()?;
    serde_json::from_str(&raw).ok()
}

fn read_buckets_for_tier(
    conn: &Connection,
    tier: RollupTier,
    from_ms: u64,
    to_ms: u64,
) -> Result<Vec<RollupBucket>, RollupStoreError> {
    let table = rollup_table_name(tier);
    let sql = format!(
        "SELECT ts_ms, sample_count, cpu_pct_avg, cpu_pct_max,
                cpu_psi_some_avg, cpu_psi_some_max, run_queue_avg, run_queue_max,
                mem_used_bytes_avg, mem_used_bytes_max, mem_total_bytes,
                swap_used_bytes_avg, swap_used_bytes_max, swap_total_bytes,
                mem_psi_some_avg, mem_psi_full_avg, swap_in_pg_s_avg, swap_out_pg_s_avg,
                majflt_s_avg, oom_kills_sum, disk_read_bps_avg, disk_write_bps_avg,
                disk_busy_pct_avg, disk_await_ms_avg, disk_qdepth_avg, io_psi_full_avg,
                gpu_util_pct_avg, gpu_vram_used_bytes_max, gpu_vram_total_bytes, gpu_throttled_samples
         FROM {table}
         WHERE ts_ms >= ?1 AND ts_ms <= ?2
         ORDER BY ts_ms ASC;"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params![u64_to_i64(from_ms), u64_to_i64(to_ms)])?;
    let mut out = Vec::with_capacity(2_048);
    while let Some(r) = rows.next()? {
        out.push(RollupBucket {
            ts_ms: r.get::<_, i64>(0)?.max(0) as u64,
            sample_count: r.get::<_, i64>(1)?.max(0) as u32,
            cpu_pct_avg: r.get::<_, f64>(2)? as f32,
            cpu_pct_max: r.get::<_, f64>(3)? as f32,
            cpu_psi_some_avg: r.get::<_, Option<f64>>(4)?.map(|v| v as f32),
            cpu_psi_some_max: r.get::<_, Option<f64>>(5)?.map(|v| v as f32),
            run_queue_avg: r.get::<_, f64>(6)? as f32,
            run_queue_max: r.get::<_, i64>(7)?.max(0) as u32,
            mem_used_bytes_avg: r.get::<_, i64>(8)?.max(0) as u64,
            mem_used_bytes_max: r.get::<_, i64>(9)?.max(0) as u64,
            mem_total_bytes: r.get::<_, i64>(10)?.max(0) as u64,
            swap_used_bytes_avg: r.get::<_, i64>(11)?.max(0) as u64,
            swap_used_bytes_max: r.get::<_, i64>(12)?.max(0) as u64,
            swap_total_bytes: r.get::<_, i64>(13)?.max(0) as u64,
            mem_psi_some_avg: r.get::<_, Option<f64>>(14)?.map(|v| v as f32),
            mem_psi_full_avg: r.get::<_, Option<f64>>(15)?.map(|v| v as f32),
            swap_in_pg_s_avg: r.get::<_, Option<f64>>(16)?.map(|v| v as f32),
            swap_out_pg_s_avg: r.get::<_, Option<f64>>(17)?.map(|v| v as f32),
            majflt_s_avg: r.get::<_, Option<f64>>(18)?.map(|v| v as f32),
            oom_kills_sum: r.get::<_, i64>(19)?.max(0) as u64,
            disk_read_bps_avg: r.get::<_, i64>(20)?.max(0) as u64,
            disk_write_bps_avg: r.get::<_, i64>(21)?.max(0) as u64,
            disk_busy_pct_avg: r.get::<_, f64>(22)? as f32,
            disk_await_ms_avg: r.get::<_, f64>(23)? as f32,
            disk_qdepth_avg: r.get::<_, Option<f64>>(24)?.map(|v| v as f32),
            io_psi_full_avg: r.get::<_, Option<f64>>(25)?.map(|v| v as f32),
            gpu_util_pct_avg: r.get::<_, Option<f64>>(26)?.map(|v| v as f32),
            gpu_vram_used_bytes_max: r.get::<_, Option<i64>>(27)?.map(|v| v.max(0) as u64),
            gpu_vram_total_bytes: r.get::<_, Option<i64>>(28)?.map(|v| v.max(0) as u64),
            gpu_throttled_samples: r.get::<_, i64>(29)?.max(0) as u32,
        });
    }
    Ok(out)
}

fn matches_cgroup(path: &str, pat: &str, redacted: bool) -> bool {
    if redacted {
        baro_core::mcp::mcp_cgroup_matches_filter(path, pat)
    } else {
        cgroup_matches_filter(path, pat)
    }
}

fn read_cgroup_summaries(
    conn: &Connection,
    tier: RollupTier,
    from_ms: u64,
    to_ms: u64,
    filter: Option<&str>,
    redacted_filter: bool,
) -> Result<Vec<CgroupSizingSummary>, RollupStoreError> {
    let Some(table) = cgroup_table_name(tier) else {
        return Ok(Vec::new());
    };
    let mut dict_stmt = conn.prepare("SELECT id, path FROM cgroup_dict ORDER BY id ASC;")?;
    let matching: Vec<(i64, String)> = dict_stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .filter_map(Result::ok)
        .filter(|(_, path)| filter.is_none_or(|pat| matches_cgroup(path, pat, redacted_filter)))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT cpu_pct_avg, mem_current_bytes_max, mem_peak_bytes_max,
                mem_psi_some_avg, io_read_bps_avg, io_write_bps_avg, oom_kills_sum
         FROM {table}
         WHERE path_id = ?1 AND ts_ms >= ?2 AND ts_ms <= ?3;"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut out = Vec::with_capacity(matching.len());
    for (path_id, path) in matching {
        let mut builder = CgroupSummaryBuilder::new(path);
        let mut rows = stmt.query(params![path_id, u64_to_i64(from_ms), u64_to_i64(to_ms)])?;
        while let Some(r) = rows.next()? {
            builder.observe(
                r.get::<_, f64>(0)? as f32,
                r.get::<_, i64>(1)?.max(0) as u64,
                r.get::<_, Option<i64>>(2)?.map(|v| v.max(0) as u64),
                r.get::<_, Option<f64>>(3)?.map(|v| v as f32),
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
                r.get::<_, i64>(6)?.max(0) as u64,
            );
        }
        if let Some(summary) = builder.finish() {
            out.push(summary);
        }
    }
    Ok(out)
}

fn read_events(
    conn: &Connection,
    from_ms: u64,
    to_ms: u64,
    cgroup_filter: Option<&str>,
    redacted_filter: bool,
) -> Result<(Vec<RollupEvent>, usize), RollupStoreError> {
    let filter = cgroup_filter.map(str::trim).filter(|s| !s.is_empty());
    if let Some(pat) = filter {
        let mut stmt = conn.prepare(
            "SELECT ts_ms, kind, severity, cgroup_path, detail
             FROM events
             WHERE ts_ms >= ?1 AND ts_ms <= ?2
             ORDER BY ts_ms DESC, id DESC;",
        )?;
        let mut rows = stmt.query(params![u64_to_i64(from_ms), u64_to_i64(to_ms)])?;
        let mut out = Vec::new();
        let mut total = 0_usize;
        let limit = usize::try_from(MAX_QUERY_EVENTS).unwrap_or(200);
        while let Some(r) = rows.next()? {
            let cgroup_path: Option<String> = r.get(3)?;
            if !cgroup_path
                .as_deref()
                .is_some_and(|p| matches_cgroup(p, pat, redacted_filter))
            {
                continue;
            }
            total = total.saturating_add(1);
            if out.len() < limit {
                out.push(RollupEvent {
                    ts_ms: r.get::<_, i64>(0)?.max(0) as u64,
                    kind: r.get(1)?,
                    severity: r.get(2)?,
                    cgroup_path,
                    detail: r.get(4)?,
                });
            }
        }
        return Ok((out, total));
    }
    let total_i64: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events WHERE ts_ms >= ?1 AND ts_ms <= ?2;",
        params![u64_to_i64(from_ms), u64_to_i64(to_ms)],
        |r| r.get(0),
    )?;
    let total = usize::try_from(total_i64.max(0)).unwrap_or(0);
    let mut stmt = conn.prepare(
        "SELECT ts_ms, kind, severity, cgroup_path, detail
         FROM events
         WHERE ts_ms >= ?1 AND ts_ms <= ?2
         ORDER BY ts_ms DESC, id DESC
         LIMIT ?3;",
    )?;
    let rows = stmt.query_map(
        params![u64_to_i64(from_ms), u64_to_i64(to_ms), MAX_QUERY_EVENTS],
        |r| {
            Ok(RollupEvent {
                ts_ms: r.get::<_, i64>(0)?.max(0) as u64,
                kind: r.get(1)?,
                severity: r.get(2)?,
                cgroup_path: r.get(3)?,
                detail: r.get(4)?,
            })
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok((out, total))
}

fn tier_fallback_order(preferred: RollupTier) -> [RollupTier; 3] {
    match preferred {
        RollupTier::TenSec => [RollupTier::TenSec, RollupTier::OneMin, RollupTier::FiveMin],
        RollupTier::OneMin => [RollupTier::OneMin, RollupTier::TenSec, RollupTier::FiveMin],
        RollupTier::FiveMin => [RollupTier::FiveMin, RollupTier::OneMin, RollupTier::TenSec],
    }
}

/// Queries the local SQLite rollup database read-only and returns a [`SizingReport`].
/// A missing database file returns `InsufficientData` without creating any file.
///
/// # Errors
/// Rejects symlinks, newer schema versions, and unreadable/corrupt SQLite files.
pub fn query_sizing_report(
    db_path: &Path,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
    now_ms: u64,
) -> Result<SizingReport, RollupStoreError> {
    query_sizing_report_inner(db_path, window, cgroup_filter, now_ms, false)
}

/// Queries the local SQLite rollup database read-only, matching `cgroup_filter` strictly
/// against redacted cgroup paths so callers cannot probe redacted path segments.
///
/// # Errors
/// Rejects symlinks, newer schema versions, and unreadable/corrupt SQLite files.
pub fn query_sizing_report_redacted_filter(
    db_path: &Path,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
    now_ms: u64,
) -> Result<SizingReport, RollupStoreError> {
    query_sizing_report_inner(db_path, window, cgroup_filter, now_ms, true)
}

struct WindowRollupData {
    tier: Option<RollupTier>,
    buckets: Vec<RollupBucket>,
    cgroups: Vec<CgroupSizingSummary>,
}

fn read_buckets_and_cgroups_for_window(
    conn: &Connection,
    window: SizingWindow,
    from_ms: u64,
    to_ms: u64,
    now_ms: u64,
    cgroup_filter: Option<&str>,
    redacted_filter: bool,
) -> Result<WindowRollupData, RollupStoreError> {
    let preferred = window.preferred_tier(now_ms);
    let mut chosen_tier = None;
    let mut buckets = Vec::new();
    for tier in tier_fallback_order(preferred) {
        let rows = read_buckets_for_tier(conn, tier, from_ms, to_ms)?;
        if !rows.is_empty() {
            chosen_tier = Some(tier);
            buckets = rows;
            break;
        }
    }
    let cg_tier = match chosen_tier {
        Some(RollupTier::FiveMin) => RollupTier::FiveMin,
        _ => RollupTier::OneMin,
    };
    let mut cgroups = read_cgroup_summaries(
        conn,
        cg_tier,
        from_ms,
        to_ms,
        cgroup_filter,
        redacted_filter,
    )?;
    if cgroups.is_empty() && cg_tier == RollupTier::OneMin {
        cgroups = read_cgroup_summaries(
            conn,
            RollupTier::FiveMin,
            from_ms,
            to_ms,
            cgroup_filter,
            redacted_filter,
        )?;
    }
    Ok(WindowRollupData {
        tier: chosen_tier,
        buckets,
        cgroups,
    })
}

/// Queries all matching cgroup rollup summaries uncapped, matching `cgroup_filter` strictly
/// against redacted cgroup paths. Returns an empty vector when the database file is absent.
///
/// # Errors
/// Rejects symlinks, newer schema versions, and unreadable/corrupt SQLite files.
pub fn query_rollup_cgroups_redacted(
    db_path: &Path,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
    now_ms: u64,
) -> Result<Vec<CgroupSizingSummary>, RollupStoreError> {
    let (from_ms, to_ms) = window.resolve_bounds(now_ms);
    let Some(conn) = open_ro(db_path)? else {
        return Ok(Vec::new());
    };
    let data = read_buckets_and_cgroups_for_window(
        &conn,
        window,
        from_ms,
        to_ms,
        now_ms,
        cgroup_filter,
        true,
    )?;
    Ok(data.cgroups)
}

fn query_sizing_report_inner(
    db_path: &Path,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
    now_ms: u64,
    redacted_filter: bool,
) -> Result<SizingReport, RollupStoreError> {
    let (from_ms, to_ms) = window.resolve_bounds(now_ms);
    let Some(conn) = open_ro(db_path)? else {
        return Ok(evaluate_sizing_report(SizingQueryInput {
            host: None,
            window,
            from_ms,
            to_ms,
            tier: None,
            cgroup_filter,
            buckets: &[],
            cgroups: &[],
            precomputed_cgroups: None,
            events: &[],
            total_event_count: Some(0),
        }));
    };
    let host = read_host_meta(&conn);
    let WindowRollupData {
        tier: chosen_tier,
        buckets,
        mut cgroups,
    } = read_buckets_and_cgroups_for_window(
        &conn,
        window,
        from_ms,
        to_ms,
        now_ms,
        cgroup_filter,
        redacted_filter,
    )?;
    let (mut events, total_events) =
        read_events(&conn, from_ms, to_ms, cgroup_filter, redacted_filter)?;
    if redacted_filter {
        // Redact before evaluate_sizing_report re-applies cgroup_filter so raw segments
        // can never act as a glob oracle and redacted filters (e.g. user-[uid].slice) match.
        for cg in &mut cgroups {
            cg.path = baro_core::mcp::redact_cgroup_path(&cg.path);
        }
        for ev in &mut events {
            ev.cgroup_path = ev
                .cgroup_path
                .as_deref()
                .map(baro_core::mcp::redact_cgroup_path);
        }
    }
    Ok(evaluate_sizing_report(SizingQueryInput {
        host: host.as_ref(),
        window,
        from_ms,
        to_ms,
        tier: chosen_tier,
        cgroup_filter,
        buckets: &buckets,
        cgroups: &[],
        precomputed_cgroups: Some(&cgroups),
        events: &events,
        total_event_count: Some(total_events),
    }))
}

/// Convenience helper returning a default-path sizing report using current wall-clock time.
///
/// # Errors
/// Propagates errors from [`query_sizing_report`].
pub fn query_default_sizing_report(
    window: SizingWindow,
    cgroup_filter: Option<&str>,
) -> Result<SizingReport, RollupStoreError> {
    query_sizing_report(
        &default_rollup_db_path(),
        window,
        cgroup_filter,
        now_unix_ms(),
    )
}

/// Default maximum rollup DB size constant re-exported for callers.
pub const MAX_ROLLUP_DB_BYTES: u64 = DEFAULT_MAX_ROLLUP_DB_BYTES;
