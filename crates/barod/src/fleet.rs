//! Bounded concurrent fleet prober for `baro fleet` CLI snapshots.
//!
//! Queries local telemetry and active saved hosts in parallel with a strict per-host wall-clock
//! deadline so a slow or blackholed peer never delays healthy peers indefinitely. Imported
//! inactive hosts from `hosts.json` are surfaced distinctly and never dialed.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use baro_collectors::NativeCollector;
use baro_core::collector::Collector;
use baro_core::fleet::{
    DEFAULT_FLEET_TIMEOUT_MS, DEFAULT_STALE_THRESHOLD_MS, FleetConnection, FleetConnectionKind,
    FleetHostRow, FleetRowInput, FleetSnapshot, FleetSort, MAX_FLEET_TIMEOUT_MS,
    compute_sample_age_ms, effective_stale_threshold_ms, endpoint_fingerprint_for, epoch_ms_now,
    is_simulated_snapshot,
};
use baro_core::hosts::{Endpoint, HostRegistry, PeerOrigin};
use baro_core::protocol::{
    ClientRequest, DeltaDecoder, PROTOCOL_VERSION, ProtocolError, ServerMessage,
    check_protocol_version, decode_backfill_frames, read_frame_until, write_frame,
};
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{default_hosts_registry_path, load_host_registry};

/// Maximum number of concurrent peer probes allowed across a fleet snapshot.
const MAX_CONCURRENT_PROBES: usize = 16;

/// Maximum concurrent background DNS resolver helpers for fleet probing.
const MAX_FLEET_DNS_HELPERS: usize = MAX_CONCURRENT_PROBES;

/// Maximum concurrent background Unix-socket connect helpers for fleet probing.
#[cfg(unix)]
const MAX_FLEET_UNIX_HELPERS: usize = MAX_CONCURRENT_PROBES;

/// Nonce stamped on pipelined `Ping` + `RequestLatest` fleet probes.
const FLEET_PROBE_NONCE: u64 = 0xF1EE_7001;

/// Minimum remaining deadline budget required to collect a primed second local fallback sample.
const MIN_LOCAL_FALLBACK_BUDGET: Duration = Duration::from_millis(120);

/// Priming interval between discarded first and measured second direct local samples.
const LOCAL_FALLBACK_PRIME_INTERVAL: Duration = Duration::from_millis(80);

/// Maximum socket read-timeout slice so cancelled workers wake promptly.
const MAX_READ_SLICE: Duration = Duration::from_millis(50);

/// Floor for per-wave deadline slices when >16 peers share a short overall timeout (e.g. 50ms).
const MIN_WAVE_FLOOR: Duration = Duration::from_millis(10);

/// Target remaining deadline reserved for primed direct local fallback when the local
/// daemon is unreachable (e.g. closed loopback TCP port on Windows).
const LOCAL_FALLBACK_RESERVE: Duration = Duration::from_millis(400);

/// Maximum budget spent probing the local daemon when direct local fallback is enabled.
const MAX_LOCAL_DAEMON_PROBE_WITH_FALLBACK: Duration = Duration::from_millis(300);

/// Minimum probe slice given to a local daemon check when remaining budget exceeds
/// `MIN_LOCAL_FALLBACK_BUDGET`.
const MIN_LOCAL_DAEMON_PROBE_BUDGET: Duration = Duration::from_millis(25);

/// Maximum connect wait on a non-final loopback address when multiple addresses exist
/// (e.g. dual-stack `localhost` resolving `[::1, 127.0.0.1]` on Windows where a closed
/// loopback port waits ~2s for SYN retries).
const MAX_LOOPBACK_NON_FINAL_CONNECT: Duration = Duration::from_millis(200);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct PermitPool {
    active: Mutex<usize>,
    cv: Condvar,
    limit: usize,
}

impl PermitPool {
    const fn new(limit: usize) -> Self {
        Self {
            active: Mutex::new(0),
            cv: Condvar::new(),
            limit,
        }
    }
}

struct HelperPermit {
    pool: &'static PermitPool,
}

impl HelperPermit {
    fn acquire_until(
        pool: &'static PermitPool,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> io::Result<Self> {
        let mut guard = pool
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if *guard < pool.limit {
                *guard += 1;
                return Ok(Self { pool });
            }
            let rem = remaining_or_timeout(deadline, cancel)?;
            let (next_guard, _) = pool
                .cv
                .wait_timeout(guard, rem.min(MAX_READ_SLICE))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

impl Drop for HelperPermit {
    fn drop(&mut self) {
        let mut guard = self
            .pool
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = guard.saturating_sub(1);
        self.pool.cv.notify_one();
    }
}

fn dns_permit_pool() -> &'static PermitPool {
    static POOL: OnceLock<PermitPool> = OnceLock::new();
    POOL.get_or_init(|| PermitPool::new(MAX_FLEET_DNS_HELPERS))
}

#[cfg(unix)]
fn unix_permit_pool() -> &'static PermitPool {
    static POOL: OnceLock<PermitPool> = OnceLock::new();
    POOL.get_or_init(|| PermitPool::new(MAX_FLEET_UNIX_HELPERS))
}

/// How the local machine is sampled during a fleet probe.
#[derive(Debug, Clone)]
pub enum LocalProbeMode {
    /// Query the local `barod` endpoint (without starting it) and optionally fall back to direct local sampling.
    DaemonOrLocal {
        daemon_endpoints: Vec<Endpoint>,
        allow_direct_fallback: bool,
    },
    /// Use a pre-collected snapshot (for deterministic tests).
    StaticSnapshot {
        label: HostId,
        snapshot: Box<SystemSnapshot>,
        connection: FleetConnection,
    },
    /// Omit the local host from the fleet probe.
    Disabled,
}

impl LocalProbeMode {
    /// Default read-only local probing mode (checks local `barod`, falls back to direct local sampling).
    #[must_use]
    pub fn default_read_only() -> Self {
        Self::DaemonOrLocal {
            daemon_endpoints: default_local_daemon_endpoints(),
            allow_direct_fallback: true,
        }
    }
}

/// Configuration for [`probe_fleet`].
#[derive(Debug, Clone)]
pub struct FleetProbeOptions {
    /// Strict per-host timeout budget.
    pub timeout: Duration,
    /// Local host sampling behavior.
    pub local: LocalProbeMode,
    /// Whether inactive restored hosts from `hosts.json` appear as distinct `Inactive` rows.
    pub include_inactive: bool,
    /// Deterministic sort applied to the resulting [`FleetSnapshot`].
    pub sort: FleetSort,
    /// Text filter applied to the resulting [`FleetSnapshot`].
    pub filter: String,
}

impl Default for FleetProbeOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(DEFAULT_FLEET_TIMEOUT_MS),
            local: LocalProbeMode::default_read_only(),
            include_inactive: true,
            sort: FleetSort::Attention,
            filter: String::new(),
        }
    }
}

/// Default local `barod` endpoint list for read-only probing on the current OS.
#[must_use]
pub fn default_local_daemon_endpoints() -> Vec<Endpoint> {
    #[cfg(unix)]
    {
        vec![Endpoint::Unix(crate::server::default_socket_path())]
    }
    #[cfg(not(unix))]
    {
        vec![Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: crate::server::DEFAULT_TCP_PORT,
        }]
    }
}

/// Probes the default local `barod` endpoint within `timeout` using bounded connection
/// establishment and returns its latest snapshot only when it is live (non-simulated) and
/// satisfies the tick-aware freshness policy (`compute_probe_age_ms <= effective_stale_threshold_ms`).
#[must_use]
pub fn probe_fresh_local_snapshot(timeout: Duration) -> Option<SystemSnapshot> {
    let endpoints = default_local_daemon_endpoints();
    let cancel = AtomicBool::new(false);
    let children = Arc::new(ActiveChildren::default());
    let ctx = PoolContext {
        deadline: Instant::now() + timeout,
        cancel: &cancel,
        children: &children,
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
    };
    let outcome = probe_endpoints_latest(&endpoints, &ctx).ok()?;
    if is_simulated_snapshot(&outcome.snapshot) {
        return None;
    }
    let age_ms = compute_probe_age_ms(&outcome.snapshot, outcome.server_ts_ms);
    let stale_after_ms = effective_stale_threshold_ms(outcome.tick_ms);
    (age_ms <= stale_after_ms).then_some(outcome.snapshot)
}

/// Loads `hosts.json` from the default path and probes local + active saved hosts concurrently.
///
/// # Errors
/// Returns [`io::Error`] if `hosts.json` exists and cannot be read or validated.
pub fn probe_default_fleet(
    timeout: Duration,
    sort: FleetSort,
    filter: String,
) -> io::Result<FleetSnapshot> {
    let reg_path = default_hosts_registry_path();
    let registry = load_host_registry(&reg_path)?;
    Ok(probe_fleet(
        &registry,
        &FleetProbeOptions {
            timeout,
            local: LocalProbeMode::default_read_only(),
            include_inactive: true,
            sort,
            filter,
        },
    ))
}

/// Probes local telemetry and active saved hosts concurrently under ONE overall fleet deadline.
///
/// Inactive restored entries in `registry` are never dialed and remain visible as `Inactive`.
#[must_use]
pub fn probe_fleet(registry: &HostRegistry, options: &FleetProbeOptions) -> FleetSnapshot {
    probe_fleet_inner(registry, options).0
}

fn probe_fleet_inner(
    registry: &HostRegistry,
    options: &FleetProbeOptions,
) -> (FleetSnapshot, usize) {
    let timeout = options.timeout.clamp(
        Duration::from_millis(1),
        Duration::from_millis(MAX_FLEET_TIMEOUT_MS),
    );
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(MAX_FLEET_TIMEOUT_MS);
    let fleet_deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(Instant::now);

    let mut rows: Vec<FleetHostRow> = Vec::with_capacity(registry.list().len() + 1);
    let mut jobs: Vec<ProbeJob> = Vec::with_capacity(registry.list().len() + 1);
    let mut reserved_labels: Vec<HostId> = Vec::with_capacity(registry.list().len() + 2);

    match &options.local {
        LocalProbeMode::DaemonOrLocal {
            daemon_endpoints,
            allow_direct_fallback,
        } => {
            let local_label = HostId::new("local").unwrap_or_else(|_| HostId::localhost());
            reserved_labels.push(local_label.clone());
            jobs.push(ProbeJob {
                origin_key: PeerOrigin::Local.preference_key(),
                label: local_label,
                endpoints: daemon_endpoints.clone(),
                kind: ProbeJobKind::Local {
                    allow_direct_fallback: *allow_direct_fallback,
                },
            });
        }
        LocalProbeMode::StaticSnapshot {
            label,
            snapshot,
            connection,
        } => {
            reserved_labels.push(label.clone());
            let now = epoch_ms_now();
            let sample_age_ms = if is_simulated_snapshot(snapshot) {
                Some(0)
            } else {
                Some(compute_sample_age_ms(snapshot, now, None))
            };
            rows.push(FleetHostRow::from_observation(FleetRowInput {
                origin_key: PeerOrigin::Local.preference_key(),
                label: label.clone(),
                endpoint_fingerprint: None,
                connection: connection.clone(),
                snapshot: Some(snapshot.as_ref()),
                sample_age_ms,
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: None,
                openable: true,
            }));
        }
        LocalProbeMode::Disabled => {}
    }

    for entry in registry.list() {
        if entry.label.as_str() != "local" {
            reserved_labels.push(entry.label.clone());
        }
    }

    for entry in registry.list() {
        let origin = PeerOrigin::Registry {
            key: entry.label.clone(),
        };
        let display_label = if entry.label.as_str() == "local"
            && !matches!(options.local, LocalProbeMode::Disabled)
        {
            let unique = next_unique_saved_label(&reserved_labels, &entry.label);
            reserved_labels.push(unique.clone());
            unique
        } else {
            entry.label.clone()
        };
        if registry.is_inactive(entry.label.as_str()) {
            if options.include_inactive {
                rows.push(FleetHostRow::inactive_with_fingerprint(
                    &origin,
                    display_label,
                    Endpoint::primary_transport(&entry.endpoints),
                    endpoint_fingerprint_for(&entry.endpoints),
                ));
            }
            continue;
        }
        jobs.push(ProbeJob {
            origin_key: origin.preference_key(),
            label: display_label,
            endpoints: entry.endpoints.clone(),
            kind: ProbeJobKind::Remote,
        });
    }

    let (probed_rows, peak_concurrency) = run_probe_pool(&jobs, fleet_deadline, timeout_ms);
    rows.extend(probed_rows);

    let snapshot = FleetSnapshot::from_rows(
        epoch_ms_now(),
        options.sort,
        &options.filter,
        Some(timeout_ms),
        rows,
    );
    (snapshot, peak_concurrency)
}

fn next_unique_saved_label(reserved: &[HostId], base: &HostId) -> HostId {
    if !reserved.iter().any(|existing| existing == base) {
        return base.clone();
    }
    for n in 2_u32..10_000 {
        if let Ok(candidate) = HostId::new(format!("{}-{n}", base.as_str()))
            && !reserved.iter().any(|existing| existing == &candidate)
        {
            return candidate;
        }
    }
    base.clone()
}

#[derive(Debug, Clone)]
enum ProbeJobKind {
    Local { allow_direct_fallback: bool },
    Remote,
}

#[derive(Debug, Clone)]
struct ProbeJob {
    origin_key: String,
    label: HostId,
    endpoints: Vec<Endpoint>,
    kind: ProbeJobKind,
}

struct ManagedChild {
    child: Child,
    #[cfg(unix)]
    pgid: Option<rustix::process::Pid>,
}

impl ManagedChild {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        Self {
            child,
            #[cfg(unix)]
            pgid,
        }
    }

    fn kill_tree(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
    }
}

#[derive(Default)]
struct ActiveChildren {
    inner: Mutex<ActiveChildrenInner>,
}

#[derive(Default)]
struct ActiveChildrenInner {
    cancelled: bool,
    children: Vec<Arc<Mutex<Option<ManagedChild>>>>,
}

impl ActiveChildren {
    fn register(&self, child: Child) -> io::Result<Arc<Mutex<Option<ManagedChild>>>> {
        let slot = Arc::new(Mutex::new(Some(ManagedChild::new(child))));
        if let Ok(mut guard) = self.inner.lock() {
            if guard.cancelled {
                drop(guard);
                kill_and_reap_slot(&slot);
                return Err(io::Error::new(ErrorKind::TimedOut, "probe cancelled"));
            }
            guard.children.push(Arc::clone(&slot));
        }
        Ok(slot)
    }

    fn kill_all(&self) {
        let slots = if let Ok(mut guard) = self.inner.lock() {
            guard.cancelled = true;
            std::mem::take(&mut guard.children)
        } else {
            return;
        };
        for slot in slots {
            if let Ok(mut c) = slot.lock()
                && let Some(managed) = c.as_mut()
            {
                managed.kill_tree();
            }
        }
    }
}

fn kill_and_reap_slot(slot: &Arc<Mutex<Option<ManagedChild>>>) {
    if let Ok(mut guard) = slot.lock()
        && let Some(mut managed) = guard.take()
    {
        // Always kill the spawned Unix process group even when the direct wrapper already exited,
        // so surviving descendants holding stdout open are terminated promptly.
        managed.kill_tree();
        let _ = managed.child.wait();
    }
}

struct PoolContext<'a> {
    deadline: Instant,
    cancel: &'a AtomicBool,
    children: &'a Arc<ActiveChildren>,
    timeout_ms: u64,
}

struct PoolShared {
    cancel: AtomicBool,
    children: Arc<ActiveChildren>,
    queue: Mutex<VecDeque<(usize, ProbeJob)>>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

fn run_probe_pool(
    jobs: &[ProbeJob],
    fleet_deadline: Instant,
    timeout_ms: u64,
) -> (Vec<FleetHostRow>, usize) {
    if jobs.is_empty() {
        return (Vec::new(), 0);
    }

    let shared = Arc::new(PoolShared {
        cancel: AtomicBool::new(false),
        children: Arc::new(ActiveChildren::default()),
        queue: Mutex::new(jobs.iter().cloned().enumerate().collect()),
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let (tx, rx) = mpsc::channel::<(usize, FleetHostRow)>();

    let handles = spawn_pool_workers(
        jobs.len().min(MAX_CONCURRENT_PROBES),
        fleet_deadline,
        timeout_ms,
        &tx,
        &shared,
    );
    drop(tx);

    let mut results: Vec<Option<FleetHostRow>> = vec![None; jobs.len()];
    let mut received = 0_usize;

    while received < jobs.len() {
        let remaining = fleet_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok((idx, row)) => {
                if let Some(slot) = results.get_mut(idx)
                    && slot.is_none()
                {
                    *slot = Some(row);
                    received += 1;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Cancel all straggling probes and kill any in-flight SSH child processes so workers exit cleanly.
    shared.cancel.store(true, Ordering::Release);
    shared.children.kill_all();

    for handle in handles {
        let _ = handle.join();
    }

    while let Ok((idx, row)) = rx.try_recv() {
        if let Some(slot) = results.get_mut(idx)
            && slot.is_none()
        {
            *slot = Some(row);
        }
    }

    let rows = jobs
        .iter()
        .zip(results)
        .map(|(job, maybe_row)| maybe_row.unwrap_or_else(|| timed_out_row(job, timeout_ms)))
        .collect();
    (rows, shared.peak.load(Ordering::Acquire))
}

fn spawn_pool_workers(
    worker_count: usize,
    fleet_deadline: Instant,
    timeout_ms: u64,
    tx: &mpsc::Sender<(usize, FleetHostRow)>,
    shared: &Arc<PoolShared>,
) -> Vec<thread::JoinHandle<()>> {
    let mut handles = Vec::with_capacity(worker_count);
    for worker_idx in 0..worker_count {
        let tx_w = tx.clone();
        let shared_w = Arc::clone(shared);
        if let Ok(handle) = thread::Builder::new()
            .name(format!("baro-fleet-worker-{worker_idx}"))
            .spawn(move || {
                loop {
                    if shared_w.cancel.load(Ordering::Acquire) || Instant::now() >= fleet_deadline {
                        break;
                    }
                    let next = shared_w.queue.lock().ok().and_then(|mut q| {
                        let item = q.pop_front()?;
                        let cur = shared_w.active.fetch_add(1, Ordering::AcqRel) + 1;
                        let _ = shared_w.peak.fetch_max(cur, Ordering::AcqRel);
                        Some((item, q.len(), cur))
                    });
                    let Some(((idx, job), queued_after, active_now)) = next else {
                        break;
                    };
                    let now = Instant::now();
                    let rem = fleet_deadline.saturating_duration_since(now);
                    if rem.is_zero() {
                        shared_w.active.fetch_sub(1, Ordering::AcqRel);
                        break;
                    }
                    let job_budget =
                        compute_job_budget(rem, worker_count, active_now, queued_after);
                    let job_deadline = now
                        .checked_add(job_budget)
                        .map_or(fleet_deadline, |d| d.min(fleet_deadline));
                    let ctx = PoolContext {
                        deadline: job_deadline,
                        cancel: &shared_w.cancel,
                        children: &shared_w.children,
                        timeout_ms,
                    };
                    let row = execute_probe_job(&job, &ctx);
                    shared_w.active.fetch_sub(1, Ordering::AcqRel);
                    let _ = tx_w.send((idx, row));
                }
            })
        {
            handles.push(handle);
        }
    }
    handles
}

fn compute_job_budget(
    rem: Duration,
    worker_count: usize,
    active_now: usize,
    queued_after: usize,
) -> Duration {
    // Only slice across waves when queued jobs exceed available idle workers;
    // fleets with <= MAX_CONCURRENT_PROBES jobs receive the full fleet_deadline.
    let idle_workers = worker_count.saturating_sub(active_now);
    let overflow = queued_after.saturating_sub(idle_workers);
    let remaining_waves = 1_usize.saturating_add(overflow.div_ceil(worker_count.max(1)));
    if remaining_waves <= 1 {
        rem
    } else {
        let waves_u32 = u32::try_from(remaining_waves).unwrap_or(u32::MAX);
        (rem / waves_u32).max(MIN_WAVE_FLOOR).min(rem)
    }
}

fn timed_out_row(job: &ProbeJob, timeout_ms: u64) -> FleetHostRow {
    let fp = matches!(job.kind, ProbeJobKind::Remote)
        .then(|| endpoint_fingerprint_for(&job.endpoints))
        .flatten();
    FleetHostRow::from_observation(FleetRowInput {
        origin_key: job.origin_key.clone(),
        label: job.label.clone(),
        endpoint_fingerprint: fp,
        connection: FleetConnection {
            kind: FleetConnectionKind::TimedOut,
            transport: Endpoint::primary_transport(&job.endpoints).map(str::to_owned),
            rtt_ms: None,
            detail: Some(format!("Timed out after {timeout_ms}ms")),
        },
        snapshot: None,
        sample_age_ms: None,
        stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
        history_frames: None,
        openable: true,
    })
}

fn execute_probe_job(job: &ProbeJob, ctx: &PoolContext<'_>) -> FleetHostRow {
    match job.kind {
        ProbeJobKind::Local {
            allow_direct_fallback,
        } => execute_local_job(job, ctx, allow_direct_fallback),
        ProbeJobKind::Remote => execute_remote_job(job, ctx),
    }
}

fn local_daemon_probe_budget(rem: Duration, allow_direct_fallback: bool) -> Duration {
    let min_split = MIN_LOCAL_FALLBACK_BUDGET.saturating_add(MIN_LOCAL_DAEMON_PROBE_BUDGET);
    if !allow_direct_fallback || rem < min_split {
        return rem;
    }
    let max_spend = rem.saturating_sub(MIN_LOCAL_FALLBACK_BUDGET);
    let reserve = LOCAL_FALLBACK_RESERVE.min(rem.saturating_sub(MIN_LOCAL_DAEMON_PROBE_BUDGET));
    rem.saturating_sub(reserve)
        .min(MAX_LOCAL_DAEMON_PROBE_WITH_FALLBACK)
        .max(MIN_LOCAL_DAEMON_PROBE_BUDGET)
        .min(max_spend)
}

fn per_address_connect_budget(addr: SocketAddr, rem: Duration, remaining_addrs: usize) -> Duration {
    if rem.is_zero() || remaining_addrs <= 1 {
        return rem;
    }
    let count = u32::try_from(remaining_addrs).unwrap_or(u32::MAX);
    let fair_share = (rem / count).max(Duration::from_millis(1)).min(rem);
    if addr.ip().is_loopback() {
        fair_share.min(MAX_LOOPBACK_NON_FINAL_CONNECT)
    } else {
        fair_share
    }
}

fn local_daemon_ctx<'a>(ctx: &'a PoolContext<'a>, allow_direct_fallback: bool) -> PoolContext<'a> {
    let now = Instant::now();
    let rem = ctx.deadline.saturating_duration_since(now);
    let daemon_budget = local_daemon_probe_budget(rem, allow_direct_fallback);
    let daemon_deadline = now
        .checked_add(daemon_budget)
        .map_or(ctx.deadline, |d| d.min(ctx.deadline));
    PoolContext {
        deadline: daemon_deadline,
        cancel: ctx.cancel,
        children: ctx.children,
        timeout_ms: ctx.timeout_ms,
    }
}

fn local_fallback_detail(failure: Option<ProbeFailureKind>) -> &'static str {
    match failure {
        None | Some(ProbeFailureKind::Offline) => "Local daemon offline; direct reading",
        Some(ProbeFailureKind::TimedOut) => "Local daemon timed out; direct reading",
        Some(ProbeFailureKind::Unavailable) => "Local daemon unavailable; direct reading",
    }
}

fn execute_local_job(
    job: &ProbeJob,
    ctx: &PoolContext<'_>,
    allow_direct_fallback: bool,
) -> FleetHostRow {
    let mut daemon_failure = None;
    if !job.endpoints.is_empty() {
        let daemon_ctx = local_daemon_ctx(ctx, allow_direct_fallback);
        match probe_endpoints_latest(&job.endpoints, &daemon_ctx) {
            Ok(outcome) => {
                let sample_age_ms = Some(compute_probe_age_ms(
                    &outcome.snapshot,
                    outcome.server_ts_ms,
                ));
                return FleetHostRow::from_observation(FleetRowInput {
                    origin_key: job.origin_key.clone(),
                    label: job.label.clone(),
                    endpoint_fingerprint: None,
                    connection: FleetConnection {
                        kind: FleetConnectionKind::Local,
                        transport: Some(outcome.transport),
                        rtt_ms: outcome.rtt_ms,
                        detail: None,
                    },
                    snapshot: Some(&outcome.snapshot),
                    sample_age_ms,
                    stale_after_ms: effective_stale_threshold_ms(outcome.tick_ms),
                    history_frames: outcome.history_len,
                    openable: true,
                });
            }
            Err(err) if !allow_direct_fallback => {
                return error_row(job, err, ctx.timeout_ms);
            }
            Err(err) => daemon_failure = Some(err.kind),
        }
    }

    if !allow_direct_fallback {
        return FleetHostRow::from_observation(FleetRowInput {
            origin_key: job.origin_key.clone(),
            label: job.label.clone(),
            endpoint_fingerprint: None,
            connection: FleetConnection {
                kind: FleetConnectionKind::Offline,
                transport: Endpoint::primary_transport(&job.endpoints).map(str::to_owned),
                rtt_ms: None,
                detail: Some(String::from("Local daemon is not running")),
            },
            snapshot: None,
            sample_age_ms: None,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: None,
            openable: true,
        });
    }

    match collect_direct_local_snapshot(ctx.deadline, ctx.cancel) {
        Ok(snapshot) => {
            let now = epoch_ms_now();
            let sample_age_ms = if is_simulated_snapshot(&snapshot) {
                Some(0)
            } else {
                Some(compute_sample_age_ms(&snapshot, now, None))
            };
            FleetHostRow::from_observation(FleetRowInput {
                origin_key: job.origin_key.clone(),
                label: job.label.clone(),
                endpoint_fingerprint: None,
                connection: FleetConnection {
                    kind: FleetConnectionKind::LocalFallback,
                    transport: Some(String::from("local")),
                    rtt_ms: None,
                    detail: Some(String::from(local_fallback_detail(daemon_failure))),
                },
                snapshot: Some(&snapshot),
                sample_age_ms,
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: Some(1),
                openable: true,
            })
        }
        Err(detail) => FleetHostRow::from_observation(FleetRowInput {
            origin_key: job.origin_key.clone(),
            label: job.label.clone(),
            endpoint_fingerprint: None,
            connection: FleetConnection {
                kind: FleetConnectionKind::Unavailable,
                transport: Some(String::from("local")),
                rtt_ms: None,
                detail: Some(detail),
            },
            snapshot: None,
            sample_age_ms: None,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: None,
            openable: true,
        }),
    }
}

fn execute_remote_job(job: &ProbeJob, ctx: &PoolContext<'_>) -> FleetHostRow {
    match probe_endpoints_latest(&job.endpoints, ctx) {
        Ok(outcome) => {
            let sample_age_ms = Some(compute_probe_age_ms(
                &outcome.snapshot,
                outcome.server_ts_ms,
            ));
            FleetHostRow::from_observation(FleetRowInput {
                origin_key: job.origin_key.clone(),
                label: job.label.clone(),
                endpoint_fingerprint: endpoint_fingerprint_for(&job.endpoints),
                connection: FleetConnection {
                    kind: FleetConnectionKind::Connected,
                    transport: Some(outcome.transport),
                    rtt_ms: outcome.rtt_ms,
                    detail: None,
                },
                snapshot: Some(&outcome.snapshot),
                sample_age_ms,
                stale_after_ms: effective_stale_threshold_ms(outcome.tick_ms),
                history_frames: outcome.history_len,
                openable: true,
            })
        }
        Err(err) => error_row(job, err, ctx.timeout_ms),
    }
}

fn error_row(job: &ProbeJob, err: ProbeFailure, timeout_ms: u64) -> FleetHostRow {
    let (kind, detail) = match err.kind {
        ProbeFailureKind::Offline => (FleetConnectionKind::Offline, err.detail),
        ProbeFailureKind::TimedOut => (
            FleetConnectionKind::TimedOut,
            format!("Timed out after {timeout_ms}ms"),
        ),
        ProbeFailureKind::Unavailable => (FleetConnectionKind::Unavailable, err.detail),
    };
    let fp = matches!(job.kind, ProbeJobKind::Remote)
        .then(|| endpoint_fingerprint_for(&job.endpoints))
        .flatten();
    FleetHostRow::from_observation(FleetRowInput {
        origin_key: job.origin_key.clone(),
        label: job.label.clone(),
        endpoint_fingerprint: fp,
        connection: FleetConnection {
            kind,
            transport: err
                .transport
                .or_else(|| Endpoint::primary_transport(&job.endpoints).map(str::to_owned)),
            rtt_ms: None,
            detail: Some(detail),
        },
        snapshot: None,
        sample_age_ms: None,
        stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
        history_frames: None,
        openable: true,
    })
}

fn collect_direct_local_snapshot(
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<SystemSnapshot, String> {
    if cancel.load(Ordering::Acquire) || deadline <= Instant::now() {
        return Err(String::from("Timed out before local sampling"));
    }
    if deadline.saturating_duration_since(Instant::now()) < MIN_LOCAL_FALLBACK_BUDGET {
        return Err(String::from(
            "Timeout budget too short for primed local telemetry sample",
        ));
    }
    let mut collector = NativeCollector::new();
    // Priming read initializes delta counters; never publish its placeholder 0% counters.
    let _prime = collector
        .collect()
        .map_err(|_| String::from("Local system telemetry unavailable"))?;

    let wake_at = Instant::now()
        .checked_add(LOCAL_FALLBACK_PRIME_INTERVAL)
        .map_or(deadline, |t| t.min(deadline));
    while Instant::now() < wake_at {
        if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(String::from("Timed out before local sampling completed"));
        }
        let step = wake_at
            .saturating_duration_since(Instant::now())
            .min(deadline.saturating_duration_since(Instant::now()))
            .min(Duration::from_millis(10));
        if !step.is_zero() {
            thread::sleep(step);
        }
    }
    if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Err(String::from("Timed out before local sampling completed"));
    }
    collector
        .collect()
        .map_err(|_| String::from("Local system telemetry unavailable"))
}

struct ProbeOutcome {
    snapshot: SystemSnapshot,
    transport: String,
    rtt_ms: Option<u32>,
    server_ts_ms: u64,
    tick_ms: Option<u64>,
    history_len: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailureKind {
    Offline,
    TimedOut,
    Unavailable,
}

#[derive(Debug, Clone)]
struct ProbeFailure {
    kind: ProbeFailureKind,
    transport: Option<String>,
    detail: String,
}

impl ProbeFailure {
    fn from_io(transport: &str, err: &io::Error) -> Self {
        let (kind, detail) = match err.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => {
                (ProbeFailureKind::TimedOut, String::from("Timed out"))
            }
            ErrorKind::ConnectionRefused => (
                ProbeFailureKind::Offline,
                String::from("Connection refused"),
            ),
            ErrorKind::NotFound => (ProbeFailureKind::Offline, String::from("Socket not found")),
            ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                (ProbeFailureKind::Offline, String::from("Host unreachable"))
            }
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof => {
                (ProbeFailureKind::Offline, String::from("Connection closed"))
            }
            ErrorKind::PermissionDenied => (
                ProbeFailureKind::Unavailable,
                String::from("Permission denied"),
            ),
            ErrorKind::Unsupported => (
                ProbeFailureKind::Unavailable,
                String::from("Transport unsupported on this platform"),
            ),
            _ => (
                ProbeFailureKind::Unavailable,
                String::from("Unable to connect"),
            ),
        };
        Self {
            kind,
            transport: Some(transport.to_owned()),
            detail,
        }
    }

    fn from_protocol(transport: &str, err: &ProtocolError) -> Self {
        match err {
            ProtocolError::TimedOut => Self {
                kind: ProbeFailureKind::TimedOut,
                transport: Some(transport.to_owned()),
                detail: String::from("Timed out"),
            },
            ProtocolError::UnexpectedEof => Self {
                kind: ProbeFailureKind::Offline,
                transport: Some(transport.to_owned()),
                detail: String::from("Connection closed"),
            },
            ProtocolError::Io(msg) => {
                let lower = msg.to_ascii_lowercase();
                let kind = if lower.contains("timed out")
                    || lower.contains("would block")
                    || lower.contains("did not properly respond")
                    || lower.contains("os error 10060")
                {
                    ProbeFailureKind::TimedOut
                } else if lower.contains("refused")
                    || lower.contains("reset")
                    || lower.contains("forcibly closed")
                    || lower.contains("aborted")
                    || lower.contains("broken pipe")
                    || lower.contains("eof")
                    || lower.contains("os error 10053")
                    || lower.contains("os error 10054")
                    || lower.contains("os error 10061")
                {
                    ProbeFailureKind::Offline
                } else {
                    ProbeFailureKind::Unavailable
                };
                let detail = match kind {
                    ProbeFailureKind::TimedOut => String::from("Timed out"),
                    ProbeFailureKind::Offline => String::from("Connection closed"),
                    ProbeFailureKind::Unavailable => String::from("Transport error"),
                };
                Self {
                    kind,
                    transport: Some(transport.to_owned()),
                    detail,
                }
            }
            ProtocolError::VersionMismatch { .. } => Self {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Protocol version mismatch"),
            },
            ProtocolError::FrameTooLarge(_)
            | ProtocolError::Codec(_)
            | ProtocolError::DeltaWithoutBaseline
            | ProtocolError::UnknownDeltaPid(_) => Self {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Protocol framing error"),
            },
        }
    }
}

fn probe_endpoints_latest(
    endpoints: &[Endpoint],
    ctx: &PoolContext<'_>,
) -> Result<ProbeOutcome, ProbeFailure> {
    if endpoints.is_empty() {
        return Err(ProbeFailure {
            kind: ProbeFailureKind::Unavailable,
            transport: None,
            detail: String::from("No endpoints configured"),
        });
    }
    let mut last_err = ProbeFailure {
        kind: ProbeFailureKind::Offline,
        transport: Endpoint::primary_transport(endpoints).map(str::to_owned),
        detail: String::from("No reachable endpoint"),
    };

    for ep in endpoints {
        if ctx.cancel.load(Ordering::Acquire) || ctx.deadline <= Instant::now() {
            return Err(ProbeFailure {
                kind: ProbeFailureKind::TimedOut,
                transport: Some(ep.transport_name().to_owned()),
                detail: String::from("Timed out"),
            });
        }
        match probe_single_endpoint(ep, ctx) {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                let terminal_auth =
                    err.kind == ProbeFailureKind::Unavailable && err.detail == "Permission denied";
                last_err = err;
                if terminal_auth {
                    break;
                }
            }
        }
    }
    Err(last_err)
}

struct SshFleetStream {
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    child: Arc<Mutex<Option<ManagedChild>>>,
}

impl SshFleetStream {
    #[cfg(unix)]
    fn wait_readable(&self, slice: Duration) -> io::Result<bool> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let ts = Timespec {
            tv_sec: i64::try_from(slice.as_secs()).unwrap_or(0),
            tv_nsec: i64::from(slice.subsec_nanos()),
        };
        let mut fds = [PollFd::new(
            &self.stdout,
            PollFlags::IN | PollFlags::HUP | PollFlags::ERR,
        )];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => Ok(false),
            Ok(_) => Ok(true),
            Err(err) if err == rustix::io::Errno::INTR => Ok(false),
            Err(err) => Err(io::Error::from_raw_os_error(err.raw_os_error())),
        }
    }
}

impl Drop for SshFleetStream {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        kill_and_reap_slot(&self.child);
    }
}

impl Read for SshFleetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stdout.read(buf)
    }
}

impl Write for SshFleetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(ErrorKind::BrokenPipe, "ssh stdin closed"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(ErrorKind::BrokenPipe, "ssh stdin closed"))?
            .flush()
    }
}

enum FleetStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
    Pair(crate::pairing::PairTransportStream),
    Ssh(SshFleetStream),
}

impl FleetStream {
    fn set_timeouts(&self, timeout: Duration) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
            }
            Self::Tcp(s) => {
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
            }
            Self::Pair(s) => {
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
            }
            Self::Ssh(_) => {}
        }
    }

    const fn uses_sliced_timeout(&self) -> bool {
        !matches!(self, Self::Ssh(_))
    }
}

impl Read for FleetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
            Self::Pair(s) => s.read(buf),
            Self::Ssh(s) => s.read(buf),
        }
    }
}

impl Write for FleetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
            Self::Pair(s) => s.write(buf),
            Self::Ssh(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
            Self::Pair(s) => s.flush(),
            Self::Ssh(s) => s.flush(),
        }
    }
}

struct DeadlineReader<'a> {
    stream: &'a mut FleetStream,
    deadline: Instant,
    cancel: &'a AtomicBool,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(ErrorKind::TimedOut, "probe cancelled"));
            }
            let rem = self.deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(ErrorKind::TimedOut, "probe timed out"));
            }
            #[cfg(unix)]
            if let FleetStream::Ssh(ssh) = self.stream {
                if !ssh.wait_readable(rem.min(MAX_READ_SLICE))? {
                    continue;
                }
                return ssh.read(buf);
            }
            let slice = if self.stream.uses_sliced_timeout() {
                rem.min(MAX_READ_SLICE)
            } else {
                rem
            };
            self.stream.set_timeouts(slice);
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        && self.stream.uses_sliced_timeout() =>
                {
                    if self.cancel.load(Ordering::Acquire) || Instant::now() >= self.deadline {
                        return Err(io::Error::new(ErrorKind::TimedOut, "probe timed out"));
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

fn probe_single_endpoint(
    endpoint: &Endpoint,
    ctx: &PoolContext<'_>,
) -> Result<ProbeOutcome, ProbeFailure> {
    let transport = endpoint.transport_name();
    let mut stream =
        connect_stream(endpoint, ctx).map_err(|err| ProbeFailure::from_io(transport, &err))?;

    match query_latest_on_stream(&mut stream, transport, ctx.deadline, ctx.cancel) {
        Ok(outcome) => Ok(outcome),
        Err(StreamQueryError::LegacyFallback) => {
            drop(stream);
            let mut fb_stream = connect_stream(endpoint, ctx)
                .map_err(|err| ProbeFailure::from_io(transport, &err))?;
            query_legacy_backfill_on_stream(&mut fb_stream, transport, ctx.deadline, ctx.cancel)
        }
        Err(StreamQueryError::Failed(failure)) => Err(failure),
    }
}

fn connect_stream(endpoint: &Endpoint, ctx: &PoolContext<'_>) -> io::Result<FleetStream> {
    let rem = remaining_or_timeout(ctx.deadline, ctx.cancel)?;
    match endpoint {
        Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                let sock = connect_unix_bounded(path, ctx.deadline, ctx.cancel)?;
                let _ = sock.set_read_timeout(Some(rem.min(MAX_READ_SLICE)));
                let _ = sock.set_write_timeout(Some(rem));
                Ok(FleetStream::Unix(sock))
            }
            #[cfg(not(unix))]
            {
                let _ = (path, rem);
                Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "unix socket unsupported on this platform",
                ))
            }
        }
        Endpoint::Tcp { host, port } => {
            let addrs = resolve_tcp_addrs_bounded(host, *port, ctx.deadline, ctx.cancel)?;
            let mut last_err = io::Error::new(ErrorKind::HostUnreachable, "no addresses resolved");
            for (idx, addr) in addrs.iter().copied().enumerate() {
                let remaining_addrs = addrs.len().saturating_sub(idx);
                let addr_rem = remaining_or_timeout(ctx.deadline, ctx.cancel)?;
                let connect_budget = per_address_connect_budget(addr, addr_rem, remaining_addrs);
                match TcpStream::connect_timeout(&addr, connect_budget) {
                    Ok(sock) => {
                        let io_rem = remaining_or_timeout(ctx.deadline, ctx.cancel)?;
                        let _ = sock.set_nodelay(true);
                        let _ = sock.set_read_timeout(Some(io_rem.min(MAX_READ_SLICE)));
                        let _ = sock.set_write_timeout(Some(io_rem));
                        return Ok(FleetStream::Tcp(sock));
                    }
                    Err(err) => last_err = err,
                }
            }
            Err(last_err)
        }
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id: _,
            direct_addrs,
        } => {
            let stream = crate::pairing::connect_pair_endpoint(
                endpoint_id,
                relay_url.as_deref(),
                direct_addrs,
                Some(ctx.cancel),
                Some(ctx.deadline),
            )?;
            let _ = stream.set_read_timeout(Some(rem.min(MAX_READ_SLICE)));
            let _ = stream.set_write_timeout(Some(rem));
            Ok(FleetStream::Pair(stream))
        }
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => {
            let bin = remote_bin.as_deref().unwrap_or("barod");
            connect_ssh_stream(target, *port, bin, rem, ctx)
        }
    }
}

#[cfg(unix)]
fn connect_unix_bounded(
    path: &std::path::Path,
    deadline: Instant,
    cancel: &AtomicBool,
) -> io::Result<UnixStream> {
    let permit = HelperPermit::acquire_until(unix_permit_pool(), deadline, cancel)?;
    let owned = path.to_path_buf();
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(String::from("baro-fleet-unix-connect"))
        .spawn(move || {
            let _permit = permit;
            let _ = tx.send(UnixStream::connect(&owned));
        })?;
    recv_until_deadline(&rx, deadline, cancel)
}

// REASON(2026-12-29): fleet prober spawns a deadline-bounded `ssh --stdio` transport in its own process group and kills/reaps it on timeout or cancel.
#[allow(clippy::disallowed_types)]
fn connect_ssh_stream(
    target: &str,
    port: Option<u16>,
    remote_bin: &str,
    rem: Duration,
    ctx: &PoolContext<'_>,
) -> io::Result<FleetStream> {
    let connect_secs = rem.as_secs().clamp(1, 30);
    let mut cmd = std::process::Command::new("ssh");
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg(format!("ConnectTimeout={connect_secs}"))
        .arg("-o")
        .arg("ServerAliveInterval=5")
        .arg("-o")
        .arg("ServerAliveCountMax=2")
        .arg("-T");
    if let Some(p) = port {
        cmd.arg("-p").arg(p.to_string());
    }
    cmd.arg("--").arg(target).arg(remote_bin).arg("--stdio");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("ssh stdin unavailable"));
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("ssh stdout unavailable"));
    };
    let slot = ctx.children.register(child)?;
    if ctx.cancel.load(Ordering::Acquire) || Instant::now() >= ctx.deadline {
        kill_and_reap_slot(&slot);
        return Err(io::Error::new(ErrorKind::TimedOut, "probe timed out"));
    }
    Ok(FleetStream::Ssh(SshFleetStream {
        stdin: Some(stdin),
        stdout,
        child: slot,
    }))
}

fn resolve_tcp_addrs_bounded(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: &AtomicBool,
) -> io::Result<Vec<SocketAddr>> {
    let _ = remaining_or_timeout(deadline, cancel)?;
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let permit = HelperPermit::acquire_until(dns_permit_pool(), deadline, cancel)?;
    let owned_host = bare.to_owned();
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(String::from("baro-fleet-dns"))
        .spawn(move || {
            let _permit = permit;
            let res = (owned_host.as_str(), port)
                .to_socket_addrs()
                .map(Iterator::collect::<Vec<_>>);
            let _ = tx.send(res);
        })?;
    let addrs = recv_until_deadline(&rx, deadline, cancel)?;
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::HostUnreachable,
            "hostname resolved zero addresses",
        ));
    }
    Ok(addrs)
}

fn recv_until_deadline<T>(
    rx: &mpsc::Receiver<io::Result<T>>,
    deadline: Instant,
    cancel: &AtomicBool,
) -> io::Result<T> {
    loop {
        let rem = remaining_or_timeout(deadline, cancel)?;
        match rx.recv_timeout(rem.min(MAX_READ_SLICE)) {
            Ok(res) => return res,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(ErrorKind::TimedOut, "helper exited early"));
            }
        }
    }
}

enum StreamQueryError {
    LegacyFallback,
    Failed(ProbeFailure),
}

fn query_latest_on_stream(
    stream: &mut FleetStream,
    transport: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<ProbeOutcome, StreamQueryError> {
    let rem = remaining_or_timeout(deadline, cancel)
        .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_io(transport, &err)))?;
    stream.set_timeouts(rem);

    let t0 = Instant::now();
    write_frame(
        stream,
        &ClientRequest::Ping {
            nonce: FLEET_PROBE_NONCE,
        },
    )
    .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?;
    write_frame(
        stream,
        &ClientRequest::RequestLatest {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?;

    let server_ts_ms = match read_msg(stream, deadline, cancel)
        .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?
    {
        Some(ServerMessage::Pong {
            nonce,
            server_ts_ms,
        }) if nonce == FLEET_PROBE_NONCE => server_ts_ms,
        Some(ServerMessage::Error { message }) => {
            return Err(StreamQueryError::Failed(classify_server_msg_error(
                transport, &message,
            )));
        }
        None => {
            return Err(StreamQueryError::Failed(ProbeFailure {
                kind: ProbeFailureKind::Offline,
                transport: Some(transport.to_owned()),
                detail: String::from("Connection closed"),
            }));
        }
        Some(_) => {
            return Err(StreamQueryError::Failed(ProbeFailure {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Unexpected daemon response"),
            }));
        }
    };
    let rtt_ms = Some(u32::try_from(t0.elapsed().as_millis()).unwrap_or(u32::MAX));

    match read_msg(stream, deadline, cancel)
        .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?
    {
        Some(ServerMessage::Hello {
            protocol_version,
            history_len,
            tick_ms,
            ..
        }) => {
            check_protocol_version(protocol_version).map_err(|err| {
                StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err))
            })?;
            let snapshot = read_last_backfill_snapshot(stream, transport, deadline, cancel)
                .map_err(StreamQueryError::Failed)?;
            Ok(ProbeOutcome {
                snapshot,
                transport: transport.to_owned(),
                rtt_ms,
                server_ts_ms,
                tick_ms: Some(tick_ms),
                history_len: Some(history_len),
            })
        }
        Some(ServerMessage::Error { message }) => {
            let trimmed = message.trim();
            if trimmed.eq_ignore_ascii_case("unsupported request")
                || trimmed.eq_ignore_ascii_case("unsupported local request")
            {
                Err(StreamQueryError::LegacyFallback)
            } else {
                Err(StreamQueryError::Failed(classify_server_msg_error(
                    transport, &message,
                )))
            }
        }
        None => Err(StreamQueryError::LegacyFallback),
        Some(_) => Err(StreamQueryError::Failed(ProbeFailure {
            kind: ProbeFailureKind::Unavailable,
            transport: Some(transport.to_owned()),
            detail: String::from("Unexpected daemon hello"),
        })),
    }
}

fn query_legacy_backfill_on_stream(
    stream: &mut FleetStream,
    transport: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<ProbeOutcome, ProbeFailure> {
    let rem = remaining_or_timeout(deadline, cancel)
        .map_err(|err| ProbeFailure::from_io(transport, &err))?;
    stream.set_timeouts(rem);

    let t0 = Instant::now();
    write_frame(
        stream,
        &ClientRequest::Ping {
            nonce: FLEET_PROBE_NONCE,
        },
    )
    .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
    let server_ts_ms = match read_msg(stream, deadline, cancel)
        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?
    {
        Some(ServerMessage::Pong {
            nonce,
            server_ts_ms,
        }) if nonce == FLEET_PROBE_NONCE => server_ts_ms,
        None => {
            return Err(ProbeFailure {
                kind: ProbeFailureKind::Offline,
                transport: Some(transport.to_owned()),
                detail: String::from("Connection closed"),
            });
        }
        Some(_) => {
            return Err(ProbeFailure {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Unexpected daemon response"),
            });
        }
    };
    let rtt_ms = Some(u32::try_from(t0.elapsed().as_millis()).unwrap_or(u32::MAX));

    write_frame(
        stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
    )
    .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;

    match read_msg(stream, deadline, cancel)
        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?
    {
        Some(ServerMessage::Hello {
            protocol_version,
            history_len,
            tick_ms,
            ..
        }) => {
            check_protocol_version(protocol_version)
                .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
            let snapshot = read_last_backfill_snapshot(stream, transport, deadline, cancel)?;
            Ok(ProbeOutcome {
                snapshot,
                transport: transport.to_owned(),
                rtt_ms,
                server_ts_ms,
                tick_ms: Some(tick_ms),
                history_len: Some(history_len),
            })
        }
        Some(ServerMessage::Error { message }) => {
            Err(classify_server_msg_error(transport, &message))
        }
        None => Err(ProbeFailure {
            kind: ProbeFailureKind::Offline,
            transport: Some(transport.to_owned()),
            detail: String::from("Connection closed"),
        }),
        Some(_) => Err(ProbeFailure {
            kind: ProbeFailureKind::Unavailable,
            transport: Some(transport.to_owned()),
            detail: String::from("Unexpected daemon hello"),
        }),
    }
}

fn read_last_backfill_snapshot(
    stream: &mut FleetStream,
    transport: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<SystemSnapshot, ProbeFailure> {
    let mut decoder = DeltaDecoder::new();
    let mut latest: Option<SystemSnapshot> = None;
    let mut saw_done = false;
    loop {
        match read_msg(stream, deadline, cancel)
            .map_err(|err| ProbeFailure::from_protocol(transport, &err))?
        {
            Some(ServerMessage::Backfill { frames, done }) => {
                for frame in frames {
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
                    latest = Some(snap);
                }
                if done {
                    saw_done = true;
                    break;
                }
            }
            Some(ServerMessage::CompressedBackfill { payload, done }) => {
                let frames = decode_backfill_frames(&payload)
                    .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
                for frame in frames {
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
                    latest = Some(snap);
                }
                if done {
                    saw_done = true;
                    break;
                }
            }
            Some(ServerMessage::Error { message }) => {
                return Err(classify_server_msg_error(transport, &message));
            }
            Some(ServerMessage::SessionMeta(_)) => {}
            Some(_) => {
                return Err(ProbeFailure {
                    kind: ProbeFailureKind::Unavailable,
                    transport: Some(transport.to_owned()),
                    detail: String::from("Unexpected backfill frame"),
                });
            }
            None => break,
        }
    }
    if !saw_done {
        return Err(ProbeFailure {
            kind: ProbeFailureKind::Offline,
            transport: Some(transport.to_owned()),
            detail: String::from("Incomplete telemetry backfill"),
        });
    }
    latest.ok_or_else(|| ProbeFailure {
        kind: ProbeFailureKind::Unavailable,
        transport: Some(transport.to_owned()),
        detail: String::from("Daemon buffered zero snapshots"),
    })
}

fn read_msg(
    stream: &mut FleetStream,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Option<ServerMessage>, ProtocolError> {
    if cancel.load(Ordering::Acquire) || deadline <= Instant::now() {
        return Err(ProtocolError::TimedOut);
    }
    let mut reader = DeadlineReader {
        stream,
        deadline,
        cancel,
    };
    read_frame_until::<_, ServerMessage>(&mut reader, deadline, None)
}

fn classify_server_msg_error(transport: &str, message: &str) -> ProbeFailure {
    let lower = message.to_ascii_lowercase();
    let detail = if lower.contains("permission")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("policy")
        || lower.contains("revoked")
    {
        String::from("Permission denied")
    } else {
        String::from("Daemon reported error")
    };
    ProbeFailure {
        kind: ProbeFailureKind::Unavailable,
        transport: Some(transport.to_owned()),
        detail,
    }
}

fn remaining_or_timeout(deadline: Instant, cancel: &AtomicBool) -> io::Result<Duration> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(ErrorKind::TimedOut, "probe cancelled"));
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        Err(io::Error::new(ErrorKind::TimedOut, "probe timed out"))
    } else {
        Ok(rem)
    }
}

fn compute_probe_age_ms(snapshot: &SystemSnapshot, server_ts_ms: u64) -> u64 {
    if is_simulated_snapshot(snapshot) {
        0
    } else {
        compute_sample_age_ms(snapshot, server_ts_ms, None)
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::num::NonZeroUsize;
    use std::sync::atomic::AtomicUsize;

    use baro_core::collector::CollectError;
    use baro_core::fleet::{FLEET_SNAPSHOT_SCHEMA, FleetState};
    use baro_core::hosts::HostEntry;
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::Percent;

    use super::*;
    use crate::server::{DaemonConfig, DaemonServer};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct FixedCollector {
        snap: SystemSnapshot,
    }

    impl Collector for FixedCollector {
        fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
            Ok(self.snap.clone())
        }
    }

    fn stamped_snapshot(
        scenario: SimScenario,
        seed: u64,
        tick: usize,
        ts_ms: u64,
    ) -> Result<SystemSnapshot, String> {
        let mut snap = SimCollector::with_scenario(seed, scenario)
            .preseed_history(tick + 1)
            .pop()
            .ok_or_else(|| String::from("empty preseed"))?;
        snap.timestamp_ms = ts_ms;
        snap.host.hardware_summary = String::from("Daemon probe test host");
        Ok(snap)
    }

    fn spawn_fixed_tcp(
        snap: SystemSnapshot,
    ) -> Result<(DaemonServer, u16), Box<dyn std::error::Error>> {
        let cap = NonZeroUsize::new(16).ok_or("nonzero cap")?;
        let srv = DaemonServer::spawn(
            FixedCollector { snap },
            DaemonConfig {
                tick_ms: 1_000,
                history_capacity: cap,
                ..DaemonConfig::default()
            },
        )?;
        let (addr, _handle) = srv.serve_tcp("127.0.0.1:0")?;
        Ok((srv, addr.port()))
    }

    fn add_tcp_host(reg: &mut HostRegistry, name: &str, port: u16) -> TestResult {
        reg.upsert(HostEntry {
            label: HostId::new(name)?,
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port,
            }],
            icon: None,
        });
        Ok(())
    }

    fn assert_mixed_fleet_states(fleet: &FleetSnapshot) {
        assert_eq!(fleet.schema, FLEET_SNAPSHOT_SCHEMA);
        assert_eq!(fleet.hosts.len(), 6);
        assert!(fleet.summary.partial);
        assert_eq!(fleet.recommended_exit_code(), 3);

        let state_of = |name: &str| {
            fleet
                .hosts
                .iter()
                .find(|row| row.label.as_str() == name)
                .map(|row| (row.state, row.connection.kind))
        };
        assert_eq!(
            state_of("pressured-peer"),
            Some((FleetState::Pressured, FleetConnectionKind::Connected))
        );
        assert_eq!(
            state_of("offline-peer"),
            Some((FleetState::Offline, FleetConnectionKind::Offline))
        );
        assert_eq!(
            state_of("blackhole-peer"),
            Some((FleetState::Unavailable, FleetConnectionKind::TimedOut))
        );
        assert_eq!(
            state_of("stale-peer"),
            Some((FleetState::Stale, FleetConnectionKind::Connected))
        );
        assert_eq!(
            state_of("restored-inactive"),
            Some((FleetState::Inactive, FleetConnectionKind::Inactive))
        );
        assert_eq!(
            state_of("local"),
            Some((FleetState::Healthy, FleetConnectionKind::Local))
        );
        let ordered_names: Vec<&str> = fleet.hosts.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            ordered_names,
            vec![
                "pressured-peer",
                "offline-peer",
                "blackhole-peer",
                "stale-peer",
                "restored-inactive",
                "local",
            ]
        );
    }

    fn spawn_fast_offline_tcp(
        stop: &Arc<AtomicBool>,
    ) -> io::Result<(u16, Option<thread::JoinHandle<()>>)> {
        #[cfg(not(windows))]
        {
            let _ = stop;
            let l = TcpListener::bind("127.0.0.1:0")?;
            Ok((l.local_addr()?.port(), None))
        }
        #[cfg(windows)]
        {
            // On Windows, a closed loopback port waits ~2s for TCP SYN retries before returning
            // ConnectionRefused; accept-and-drop exercises immediate peer close/reset inside 350ms
            // while unit tests cover ErrorKind::ConnectionRefused directly.
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            listener.set_nonblocking(true)?;
            let stop_c = Arc::clone(stop);
            let handle = thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    if let Ok((sock, _)) = listener.accept() {
                        drop(sock);
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            });
            Ok((port, Some(handle)))
        }
    }

    #[test]
    fn mixed_fleet_handles_healthy_pressured_offline_blackholed_stale_and_inactive_within_timeout()
    -> TestResult {
        let now_ms = epoch_ms_now();
        let (pressured_srv, pressured_port) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::AgentsMemory, 11, 80, now_ms)?)?;
        let (stale_srv, stale_port) = spawn_fixed_tcp(stamped_snapshot(
            SimScenario::MlDataloader,
            7,
            119,
            now_ms.saturating_sub(60_000),
        )?)?;

        let stop_watch = Arc::new(AtomicBool::new(false));
        let (refused_port, offline_watcher) = spawn_fast_offline_tcp(&stop_watch)?;
        let blackhole = TcpListener::bind("127.0.0.1:0")?;
        let blackhole_port = blackhole.local_addr()?.port();
        let _blackhole_thread = thread::spawn(move || {
            if let Ok((_conn, _)) = blackhole.accept() {
                thread::sleep(Duration::from_secs(5));
            }
        });

        let inactive_listener = TcpListener::bind("127.0.0.1:0")?;
        let inactive_port = inactive_listener.local_addr()?.port();
        let _ = inactive_listener.set_nonblocking(true);
        let inactive_dials = Arc::new(AtomicUsize::new(0));
        let dials_clone = Arc::clone(&inactive_dials);
        let stop_clone = Arc::clone(&stop_watch);
        let inactive_watcher = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                if inactive_listener.accept().is_ok() {
                    dials_clone.fetch_add(1, Ordering::Relaxed);
                }
                thread::sleep(Duration::from_millis(10));
            }
        });

        let mut registry = HostRegistry::default();
        add_tcp_host(&mut registry, "pressured-peer", pressured_port)?;
        add_tcp_host(&mut registry, "stale-peer", stale_port)?;
        add_tcp_host(&mut registry, "offline-peer", refused_port)?;
        add_tcp_host(&mut registry, "blackhole-peer", blackhole_port)?;
        add_tcp_host(&mut registry, "restored-inactive", inactive_port)?;
        registry.mark_inactive("restored-inactive");

        let mut local_healthy = stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?;
        local_healthy.cpu.total_pct = Percent::new(28.0);

        let t0 = Instant::now();
        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(350),
                local: LocalProbeMode::StaticSnapshot {
                    label: HostId::new("local")?,
                    snapshot: Box::new(local_healthy),
                    connection: FleetConnection {
                        kind: FleetConnectionKind::Local,
                        transport: Some(String::from("unix")),
                        rtt_ms: Some(1),
                        detail: None,
                    },
                },
                include_inactive: true,
                sort: FleetSort::Attention,
                filter: String::new(),
            },
        );
        let elapsed = t0.elapsed();

        stop_watch.store(true, Ordering::Relaxed);
        if let Some(handle) = offline_watcher {
            let _ = handle.join();
        }
        let _ = inactive_watcher.join();
        pressured_srv.shutdown();
        stale_srv.shutdown();

        assert!(
            elapsed < Duration::from_millis(1_500),
            "blackholed peer delayed fleet probe too long: {elapsed:?}"
        );
        assert_eq!(inactive_dials.load(Ordering::Relaxed), 0);
        assert_mixed_fleet_states(&fleet);
        Ok(())
    }

    #[test]
    fn more_than_sixteen_peers_share_single_deadline_and_bound_concurrency() -> TestResult {
        let now_ms = epoch_ms_now();
        let (healthy_a, port_a) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?)?;
        let (healthy_b, port_b) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::AgentsMemory, 11, 80, now_ms)?)?;

        // Place all 20 silent peers FIRST and the 2 healthy peers LAST to prove Wave 1 silent
        // peers never starve later healthy peers within a single overall fleet deadline.
        let mut registry = HostRegistry::default();
        let mut silent_listeners = Vec::new();
        for idx in 0..20_usize {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            add_tcp_host(&mut registry, &format!("silent-{idx:02}"), port)?;
            let _ = listener.set_nonblocking(true);
            silent_listeners.push(listener);
        }
        add_tcp_host(&mut registry, "healthy-a", port_a)?;
        add_tcp_host(&mut registry, "healthy-b", port_b)?;

        let stop_accept = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop_accept);
        let accept_t = thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_c.load(Ordering::Relaxed) {
                for l in &silent_listeners {
                    if let Ok((s, _)) = l.accept() {
                        held.push(s);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        let t0 = Instant::now();
        let (fleet, peak_concurrency) = probe_fleet_inner(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(450),
                local: LocalProbeMode::Disabled,
                include_inactive: true,
                sort: FleetSort::Attention,
                filter: String::new(),
            },
        );
        let elapsed = t0.elapsed();

        stop_accept.store(true, Ordering::Relaxed);
        let _ = accept_t.join();
        healthy_a.shutdown();
        healthy_b.shutdown();

        assert!(
            peak_concurrency <= MAX_CONCURRENT_PROBES,
            "concurrency exceeded {MAX_CONCURRENT_PROBES}: {peak_concurrency}"
        );
        assert!(
            elapsed < Duration::from_millis(1_400),
            "22 peers exceeded single overall deadline: {elapsed:?}"
        );
        assert_eq!(fleet.hosts.len(), 22);
        assert_eq!(
            fleet
                .hosts
                .iter()
                .find(|r| r.label.as_str() == "healthy-a")
                .map(|r| r.state),
            Some(FleetState::Healthy)
        );
        assert_eq!(
            fleet
                .hosts
                .iter()
                .find(|r| r.label.as_str() == "healthy-b")
                .map(|r| r.state),
            Some(FleetState::Pressured)
        );
        assert_eq!(fleet.summary.unavailable_hosts, 20);
        Ok(())
    }

    #[test]
    fn short_timeout_local_fallback_returns_unavailable_never_unprimed_idle() -> TestResult {
        let unused_port = {
            let l = TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?.port()
        };
        let registry = HostRegistry::default();
        for ms in [80_u64, 119_u64] {
            let fleet = probe_fleet(
                &registry,
                &FleetProbeOptions {
                    timeout: Duration::from_millis(ms),
                    local: LocalProbeMode::DaemonOrLocal {
                        daemon_endpoints: vec![Endpoint::Tcp {
                            host: String::from("127.0.0.1"),
                            port: unused_port,
                        }],
                        allow_direct_fallback: true,
                    },
                    include_inactive: true,
                    sort: FleetSort::Attention,
                    filter: String::new(),
                },
            );
            let local_row = fleet.hosts.first().ok_or("missing local row")?;
            assert_eq!(local_row.state, FleetState::Unavailable);
            assert_eq!(local_row.cpu_pct, None);
            assert_eq!(local_row.sample_timestamp_ms, None);
            assert_eq!(fleet.recommended_exit_code(), 3);
        }
        Ok(())
    }

    #[test]
    fn incomplete_backfill_without_done_flag_is_rejected_not_healthy() -> TestResult {
        let now_ms = epoch_ms_now();
        let snap = stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let server_t = thread::spawn(move || -> io::Result<()> {
            let (mut sock, _) = listener.accept()?;
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            let deadline = Instant::now() + Duration::from_secs(2);
            let _ping = read_frame_until::<_, ClientRequest>(&mut sock, deadline, None);
            let _req = read_frame_until::<_, ClientRequest>(&mut sock, deadline, None);
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Pong {
                    nonce: FLEET_PROBE_NONCE,
                    server_ts_ms: now_ms,
                },
            );
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: snap.host.id.clone(),
                    history_len: 2,
                    history_capacity: 16,
                    tick_ms: 1_000,
                },
            );
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: vec![baro_core::protocol::StreamFrame::Full(Box::new(snap))],
                    done: false,
                },
            );
            // Close immediately without ever sending `done: true`.
            drop(sock);
            Ok(())
        });

        let mut registry = HostRegistry::default();
        add_tcp_host(&mut registry, "truncated-peer", port)?;
        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(800),
                local: LocalProbeMode::Disabled,
                include_inactive: true,
                sort: FleetSort::Attention,
                filter: String::new(),
            },
        );
        let _ = server_t.join();
        let row = fleet.hosts.first().ok_or("missing truncated-peer")?;
        assert_eq!(row.state, FleetState::Offline);
        assert_eq!(row.sample_timestamp_ms, None);
        assert!(
            row.connection
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("Incomplete telemetry backfill"))
        );
        Ok(())
    }

    #[test]
    fn saved_host_named_local_is_disambiguated_in_cli_fleet() -> TestResult {
        let now_ms = epoch_ms_now();
        let (srv, port) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?)?;
        let mut registry = HostRegistry::default();
        add_tcp_host(&mut registry, "local", port)?;
        let local_snap = stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?;

        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(800),
                local: LocalProbeMode::StaticSnapshot {
                    label: HostId::new("local")?,
                    snapshot: Box::new(local_snap),
                    connection: FleetConnection {
                        kind: FleetConnectionKind::Local,
                        transport: Some(String::from("local")),
                        rtt_ms: None,
                        detail: None,
                    },
                },
                include_inactive: true,
                sort: FleetSort::Name,
                filter: String::new(),
            },
        );
        srv.shutdown();

        let labels: Vec<&str> = fleet.hosts.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["local", "local-2"]);
        let origins: Vec<&str> = fleet.hosts.iter().map(|r| r.origin_key.as_str()).collect();
        assert_eq!(origins, vec!["local", "registry:local"]);
        let text = fleet.format_text();
        assert!(text.contains("local-2"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn active_children_kill_and_reap_cancels_early_exit_wrapper_and_descendant() -> TestResult {
        // REASON(2026-12-29): test spawns an early-exiting wrapper whose detached child keeps stdout open to prove kill_process_group cleans up descendants even after parent exit.
        #[allow(clippy::disallowed_types)]
        let mut child = {
            let mut cmd = std::process::Command::new("sh");
            cmd.process_group(0)
                .arg("-c")
                .arg("sleep 30 & exit 0")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            cmd.spawn()?
        };
        let pgid = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .ok_or("missing pgid")?;
        let stdin = child.stdin.take().ok_or("missing stdin")?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        // Wait briefly so the direct `sh` wrapper exits while `sleep 30` still holds stdout open.
        thread::sleep(Duration::from_millis(60));
        let children = Arc::new(ActiveChildren::default());
        let slot = children.register(child)?;
        let mut stream = FleetStream::Ssh(SshFleetStream {
            stdin: Some(stdin),
            stdout,
            child: slot,
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(120);
        let mut reader = DeadlineReader {
            stream: &mut stream,
            deadline,
            cancel: &cancel,
        };
        let mut buf = [0_u8; 8];
        let _ = reader.read(&mut buf);
        let elapsed = t0.elapsed();
        // Dropping stream invokes kill_and_reap_slot without prior kill_all, verifying it still
        // kills the Unix process group even though `sh` already exited.
        drop(stream);
        assert!(elapsed < Duration::from_secs(1), "elapsed: {elapsed:?}");
        let mut group_gone = false;
        for _ in 0..30 {
            if rustix::process::test_kill_process_group(pgid) == Err(rustix::io::Errno::SRCH) {
                group_gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            group_gone,
            "surviving descendant process group was not killed"
        );
        Ok(())
    }

    #[test]
    fn thirty_two_localhost_probes_succeed_without_spurious_permit_timeouts() -> TestResult {
        let now_ms = epoch_ms_now();
        let (srv, port) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?)?;
        let mut registry = HostRegistry::default();
        for idx in 0..32_usize {
            registry.upsert(HostEntry {
                label: HostId::new(format!("lh-{idx:02}"))?,
                endpoints: vec![Endpoint::Tcp {
                    host: String::from("localhost"),
                    port,
                }],
                icon: None,
            });
        }
        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(2_000),
                local: LocalProbeMode::Disabled,
                include_inactive: true,
                sort: FleetSort::Name,
                filter: String::new(),
            },
        );
        srv.shutdown();
        assert_eq!(fleet.hosts.len(), 32);
        assert_eq!(fleet.summary.healthy_hosts, 32);
        assert_eq!(fleet.summary.unavailable_hosts, 0);
        assert_eq!(fleet.recommended_exit_code(), 0);
        Ok(())
    }

    #[test]
    fn compute_job_budget_preserves_single_wave_and_slices_overflow_waves() {
        let two_host = compute_job_budget(Duration::from_millis(220), 2, 1, 1);
        assert_eq!(two_host, Duration::from_millis(220));
        assert!(two_host >= MIN_LOCAL_FALLBACK_BUDGET);

        let sixteen_host = compute_job_budget(Duration::from_millis(220), 16, 1, 15);
        assert_eq!(sixteen_host, Duration::from_millis(220));

        let eighteen_host = compute_job_budget(Duration::from_millis(50), 16, 1, 17);
        assert_eq!(eighteen_host, Duration::from_millis(25));

        assert_eq!(
            compute_job_budget(Duration::from_millis(15), 16, 1, 17),
            MIN_WAVE_FLOOR
        );
        assert_eq!(
            compute_job_budget(Duration::from_millis(6), 16, 1, 17),
            Duration::from_millis(6)
        );
        assert_eq!(
            compute_job_budget(Duration::from_millis(50), 0, 0, 1),
            Duration::from_millis(25)
        );
    }

    #[test]
    fn two_host_fleet_local_fallback_succeeds_without_wave_slicing() -> TestResult {
        let now_ms = epoch_ms_now();
        let (srv, port) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?)?;
        let unused_port = {
            let l = TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?.port()
        };
        let mut reg_two = HostRegistry::default();
        add_tcp_host(&mut reg_two, "peer-one", port)?;
        let fleet_two = probe_fleet(
            &reg_two,
            &FleetProbeOptions {
                timeout: Duration::from_millis(1_500),
                local: LocalProbeMode::DaemonOrLocal {
                    daemon_endpoints: vec![Endpoint::Tcp {
                        host: String::from("127.0.0.1"),
                        port: unused_port,
                    }],
                    allow_direct_fallback: true,
                },
                include_inactive: true,
                sort: FleetSort::Name,
                filter: String::new(),
            },
        );
        srv.shutdown();
        let local_row = fleet_two
            .hosts
            .iter()
            .find(|r| r.label.as_str() == "local")
            .ok_or("missing local row")?;
        assert_ne!(
            local_row.state,
            FleetState::Unavailable,
            "2-job fleet must not slice budget below local fallback minimum"
        );
        assert!(local_row.sample_timestamp_ms.is_some());
        Ok(())
    }

    #[test]
    fn two_wave_fleet_dials_second_wave() -> TestResult {
        let now_ms = epoch_ms_now();
        let (srv, port) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?)?;
        // 400ms budget with 16 silent peers first + 2 healthy peers last must still dial wave 2.
        let mut reg_two_wave = HostRegistry::default();
        let mut listeners = Vec::new();
        for idx in 0..16_usize {
            let l = TcpListener::bind("127.0.0.1:0")?;
            add_tcp_host(
                &mut reg_two_wave,
                &format!("s50-{idx:02}"),
                l.local_addr()?.port(),
            )?;
            let _ = l.set_nonblocking(true);
            listeners.push(l);
        }
        add_tcp_host(&mut reg_two_wave, "wave2-a", port)?;
        add_tcp_host(&mut reg_two_wave, "wave2-b", port)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let acceptor = thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_c.load(Ordering::Relaxed) {
                for l in &listeners {
                    if let Ok((s, _)) = l.accept() {
                        held.push(s);
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        });
        let fleet_two_wave = probe_fleet(
            &reg_two_wave,
            &FleetProbeOptions {
                timeout: Duration::from_millis(400),
                local: LocalProbeMode::Disabled,
                include_inactive: true,
                sort: FleetSort::Name,
                filter: String::new(),
            },
        );
        stop.store(true, Ordering::Relaxed);
        let _ = acceptor.join();
        srv.shutdown();
        assert_eq!(
            fleet_two_wave
                .hosts
                .iter()
                .find(|r| r.label.as_str() == "wave2-a")
                .map(|r| r.state),
            Some(FleetState::Healthy)
        );
        assert_eq!(
            fleet_two_wave
                .hosts
                .iter()
                .find(|r| r.label.as_str() == "wave2-b")
                .map(|r| r.state),
            Some(FleetState::Healthy)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn saturated_unix_backlog_honors_fleet_deadline() -> TestResult {
        use std::os::unix::net::UnixListener;

        let sock_path = std::env::temp_dir().join(format!(
            "baro-fleet-sat-{}-{}.sock",
            std::process::id(),
            epoch_ms_now()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;

        // Fill the listener's unaccepted backlog until a non-blocking connect blocks/fails.
        let mut fillers = Vec::new();
        let filler_path = sock_path.clone();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let filler_thread = thread::spawn(move || {
            for _ in 0..512 {
                let path_c = filler_path.clone();
                let (ct, cr) = mpsc::channel();
                let _ = thread::spawn(move || {
                    let _ = ct.send(UnixStream::connect(&path_c));
                });
                match cr.recv_timeout(Duration::from_millis(25)) {
                    Ok(Ok(stream)) => fillers.push(stream),
                    _ => break,
                }
            }
            let _ = done_tx.send(());
            thread::sleep(Duration::from_millis(400));
            drop(fillers);
        });
        let _ = done_rx.recv_timeout(Duration::from_secs(2));

        let mut registry = HostRegistry::default();
        registry.upsert(HostEntry {
            label: HostId::new("unix-stalled")?,
            endpoints: vec![Endpoint::Unix(sock_path.clone())],
            icon: None,
        });

        let t0 = Instant::now();
        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(180),
                local: LocalProbeMode::Disabled,
                include_inactive: true,
                sort: FleetSort::Attention,
                filter: String::new(),
            },
        );
        let elapsed = t0.elapsed();
        drop(listener);
        let _ = filler_thread.join();
        let _ = std::fs::remove_file(&sock_path);

        assert!(
            elapsed < Duration::from_millis(1_000),
            "saturated unix backlog escaped fleet deadline: {elapsed:?}"
        );
        let row = fleet.hosts.first().ok_or("missing unix-stalled")?;
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(row.state, FleetState::Unavailable);
            assert_eq!(row.connection.kind, FleetConnectionKind::TimedOut);
        }
        #[cfg(target_os = "macos")]
        {
            // XNU `unp_connect` may return immediate `ECONNREFUSED` on a full Unix accept backlog.
            assert!(
                matches!(
                    (row.state, row.connection.kind),
                    (FleetState::Unavailable, FleetConnectionKind::TimedOut)
                        | (FleetState::Offline, FleetConnectionKind::Offline)
                ),
                "unexpected macOS saturated backlog outcome: {:?} {:?}",
                row.state,
                row.connection.kind
            );
        }
        Ok(())
    }

    #[test]
    fn per_address_connect_budget_caps_loopback_failover_and_preserves_single_and_wan_budgets() {
        let loop_v6 = SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 47621);
        let wan_v6 = SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
            47621,
        );
        assert_eq!(
            per_address_connect_budget(loop_v6, Duration::from_millis(1_000), 1),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            per_address_connect_budget(loop_v6, Duration::from_millis(1_000), 0),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            per_address_connect_budget(loop_v6, Duration::from_millis(1_000), 2),
            Duration::from_millis(200)
        );
        assert_eq!(
            per_address_connect_budget(wan_v6, Duration::from_millis(2_000), 2),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            per_address_connect_budget(wan_v6, Duration::from_millis(40), 2),
            Duration::from_millis(20)
        );
        assert_eq!(
            per_address_connect_budget(wan_v6, Duration::from_millis(40), 4),
            Duration::from_millis(10)
        );
        assert_eq!(
            per_address_connect_budget(wan_v6, Duration::from_millis(10), 2),
            Duration::from_millis(5)
        );
        assert_eq!(
            per_address_connect_budget(wan_v6, Duration::from_millis(1), 2),
            Duration::from_millis(1)
        );
        assert_eq!(
            per_address_connect_budget(wan_v6, Duration::ZERO, 2),
            Duration::ZERO
        );
    }

    #[test]
    fn local_daemon_probe_budget_reserves_direct_fallback_headroom() {
        assert_eq!(
            local_daemon_probe_budget(Duration::from_millis(1_000), false),
            Duration::from_millis(1_000)
        );
        for ms in [80_u64, 119, 120, 130, 144] {
            assert_eq!(
                local_daemon_probe_budget(Duration::from_millis(ms), true),
                Duration::from_millis(ms)
            );
        }
        assert_eq!(
            local_daemon_probe_budget(Duration::from_millis(145), true),
            Duration::from_millis(25)
        );
        assert_eq!(
            local_daemon_probe_budget(Duration::from_millis(220), true),
            Duration::from_millis(25)
        );
        assert_eq!(
            local_daemon_probe_budget(Duration::from_millis(500), true),
            Duration::from_millis(100)
        );
        assert_eq!(
            local_daemon_probe_budget(Duration::from_millis(1_000), true),
            Duration::from_millis(300)
        );
        assert_eq!(
            local_daemon_probe_budget(Duration::from_millis(2_000), true),
            Duration::from_millis(300)
        );
        assert_eq!(
            local_daemon_probe_budget(Duration::MAX, true),
            Duration::from_millis(300)
        );
        for (failure, expected) in [
            (None, "Local daemon offline; direct reading"),
            (
                Some(ProbeFailureKind::Offline),
                "Local daemon offline; direct reading",
            ),
            (
                Some(ProbeFailureKind::TimedOut),
                "Local daemon timed out; direct reading",
            ),
            (
                Some(ProbeFailureKind::Unavailable),
                "Local daemon unavailable; direct reading",
            ),
        ] {
            let detail = local_fallback_detail(failure);
            assert_eq!(detail, expected);
            let row = FleetHostRow::from_observation(FleetRowInput {
                origin_key: String::from("local"),
                label: HostId::localhost(),
                endpoint_fingerprint: None,
                connection: FleetConnection {
                    kind: FleetConnectionKind::LocalFallback,
                    transport: Some(String::from("local")),
                    rtt_ms: None,
                    detail: Some(String::from(detail)),
                },
                snapshot: None,
                sample_age_ms: None,
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: Some(1),
                openable: true,
            });
            assert_eq!(row.connection.detail.as_deref(), Some(expected));
        }
    }

    #[test]
    fn probe_failure_classifies_refused_and_windows_reset_errors_as_offline() {
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
            ErrorKind::UnexpectedEof,
        ] {
            assert_eq!(
                ProbeFailure::from_io("tcp", &io::Error::new(kind, "err")).kind,
                ProbeFailureKind::Offline
            );
        }
        assert_eq!(
            ProbeFailure::from_io("tcp", &io::Error::new(ErrorKind::TimedOut, "err")).kind,
            ProbeFailureKind::TimedOut
        );
        assert_eq!(
            ProbeFailure::from_protocol(
                "tcp",
                &ProtocolError::Io(String::from(
                    "An existing connection was forcibly closed by the remote host. (os error 10054)"
                )),
            )
            .kind,
            ProbeFailureKind::Offline
        );
        assert_eq!(
            ProbeFailure::from_protocol(
                "tcp",
                &ProtocolError::Io(String::from(
                    "An established connection was aborted (os error 10053)"
                )),
            )
            .kind,
            ProbeFailureKind::Offline
        );
        assert_eq!(
            ProbeFailure::from_protocol(
                "tcp",
                &ProtocolError::Io(String::from(
                    "A connection attempt failed because the connected party did not properly respond (os error 10060)"
                )),
            )
            .kind,
            ProbeFailureKind::TimedOut
        );
    }

    #[test]
    fn duration_max_timeout_does_not_overflow_or_panic() {
        let registry = HostRegistry::default();
        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::MAX,
                local: LocalProbeMode::Disabled,
                include_inactive: true,
                sort: FleetSort::Attention,
                filter: String::new(),
            },
        );
        assert_eq!(fleet.hosts.len(), 0);
        assert_eq!(fleet.timeout_ms, Some(MAX_FLEET_TIMEOUT_MS));
    }
}
