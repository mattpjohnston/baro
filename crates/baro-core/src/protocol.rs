use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::comparison::BaselinePeriod;
use crate::diagnostics::DaemonDiagnosticsPayload;
use crate::pairing::AccessScope;
use crate::settings::DaemonSettings;
use crate::types::{
    Bytes, CgroupSample, CpuMetrics, FrameMetrics, GpuMetrics, HealthState, HostId, HostInfo,
    MemoryMetrics, NetworkMetrics, NonNegF32, Pid, ProcessSample, StorageMetrics, SystemSnapshot,
};

/// Wire protocol version exchanged between `barod` servers and clients.
pub const PROTOCOL_VERSION: u32 = 4;

/// Upper bound on any framed protocol payload (4 MiB) preventing corrupt length OOMs.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Target serialized size ceiling per chunked `Backfill` batch (512 KiB, well under `MAX_FRAME_BYTES`).
pub const MAX_BACKFILL_BATCH_BYTES: usize = 512 * 1024;

/// Minimum serialized byte length before wire deflate compression is attempted.
pub const COMPRESS_MIN_BYTES: usize = 1_024;

const DEFLATE_LEVEL: u8 = 1;

/// Maximum sample rows emitted per [`HistoryReply::SummaryChunk`] frame (~32 KiB wire payload).
pub const MAX_HISTORY_SUMMARY_CHUNK_SAMPLES: usize = 4_096;

const DEFAULT_MID_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// Failure encoding, decoding, or framing `barod` wire messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    Io(String),
    Codec(String),
    TimedOut,
    FrameTooLarge(usize),
    UnexpectedEof,
    DeltaWithoutBaseline,
    UnknownDeltaPid(u32),
    VersionMismatch { server: u32, client: u32 },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "protocol I/O error: {msg}"),
            Self::Codec(msg) => write!(f, "protocol codec error: {msg}"),
            Self::TimedOut => f.write_str("protocol read timed out at frame boundary"),
            Self::FrameTooLarge(sz) => {
                write!(
                    f,
                    "frame length {sz} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})"
                )
            }
            Self::UnexpectedEof => f.write_str("unexpected EOF mid-frame"),
            Self::DeltaWithoutBaseline => {
                f.write_str("received snapshot delta before initial full frame")
            }
            Self::UnknownDeltaPid(pid) => {
                write!(f, "delta referenced unknown pid {pid}")
            }
            Self::VersionMismatch { server, client } => write!(
                f,
                "protocol version mismatch (server v{server}, client v{client})"
            ),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Process identity and slowly changing attributes sent only when added or mutated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMeta {
    pub pid: Pid,
    pub ppid: u32,
    pub name: Arc<str>,
    pub cmdline: Arc<str>,
    pub cwd: Option<Arc<str>>,
    pub session_tag: Option<Arc<str>>,
}

/// Numeric per-process delta emitted when metrics change from the prior tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessMetricsDelta {
    pub pid: Pid,
    pub cpu_pct: NonNegF32,
    pub rss: Bytes,
    pub vram: Bytes,
    pub io_bytes_per_sec: u64,
}

/// Compact snapshot update transmitting only changed process metadata and counters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotDelta {
    pub timestamp_ms: u64,
    pub uptime_secs: u64,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub gpus: Vec<GpuMetrics>,
    pub storage: StorageMetrics,
    pub network: NetworkMetrics,
    pub frame: Option<FrameMetrics>,
    pub collector_duration_us: u64,
    pub meta_upserts: Vec<ProcessMeta>,
    pub removed_pids: Vec<u32>,
    pub metric_updates: Vec<ProcessMetricsDelta>,
    #[serde(default)]
    pub cgroups: Vec<CgroupSample>,
}

/// Framed snapshot entry inside backfill batches or live ticks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StreamFrame {
    Full(Box<SystemSnapshot>),
    Delta(Box<SnapshotDelta>),
    /// Full snapshot preserving daemon-side omitted process count (appended for v3 compatibility).
    CompactedFull {
        snapshot: Box<SystemSnapshot>,
        compacted_omitted_procs: u32,
    },
    /// Delta snapshot preserving daemon-side omitted process count (appended for v3 compatibility).
    CompactedDelta {
        delta: Box<SnapshotDelta>,
        compacted_omitted_procs: u32,
    },
    /// Raw-deflate-compressed `Full` or `CompactedFull` payload (appended for v3 compatibility).
    CompressedFull(Vec<u8>),
}

/// Bounded/streaming history query issued via [`ClientRequest::RequestHistory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryQuery {
    /// Lightweight daemon session and ring-retention metadata without transferring snapshots.
    SessionInfo,
    /// Lightweight chronological sample listing (`timestamp_ms`, default health, `partial`).
    Summary {
        from_ms: Option<u64>,
        to_ms: Option<u64>,
    },
    /// Server-side peak incident and preceding unconstrained baseline pair (`baro history --peak`).
    PeakPair,
    /// Exact two-sample lookup (`baro history --from <MS> --to <MS>`).
    ExactPair { from_ms: u64, to_ms: u64 },
    /// Time-windowed, optionally capped snapshot backfill (`[from_ms, to_ms]` inclusive),
    /// streamed via `Hello` + `SessionMeta` + chunked `Backfill` batches.
    Window {
        from_ms: Option<u64>,
        to_ms: Option<u64>,
        max_frames: Option<usize>,
    },
    /// Same time-windowed backfill, negotiating deflate-compressed batches (appended for v3 compatibility).
    WindowCompressed {
        from_ms: Option<u64>,
        to_ms: Option<u64>,
        max_frames: Option<usize>,
    },
}

/// Lightweight per-sample summary row returned by [`HistoryQuery::Summary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySampleSummary {
    pub timestamp_ms: u64,
    pub health: HealthState,
    pub partial: bool,
}

/// Wire representation of [`BaselinePeriod`] for [`HistoryReply::Pair`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireBaselinePeriod {
    pub first_ms: u64,
    pub last_ms: u64,
    pub sample_count: usize,
    pub short_history: bool,
}

impl From<BaselinePeriod> for WireBaselinePeriod {
    fn from(value: BaselinePeriod) -> Self {
        Self {
            first_ms: value.first_ms,
            last_ms: value.last_ms,
            sample_count: value.sample_count,
            short_history: value.short_history,
        }
    }
}

impl From<WireBaselinePeriod> for BaselinePeriod {
    fn from(value: WireBaselinePeriod) -> Self {
        Self {
            first_ms: value.first_ms,
            last_ms: value.last_ms,
            sample_count: value.sample_count,
            short_history: value.short_history,
        }
    }
}

/// Full snapshot paired with its daemon-side `compacted_omitted_procs` count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactedSnapshot {
    pub snapshot: Box<SystemSnapshot>,
    pub compacted_omitted_procs: u32,
}

impl CompactedSnapshot {
    /// Captures a snapshot and its `compacted_omitted_procs` count for wire transport.
    #[must_use]
    pub fn from_snapshot(snapshot: SystemSnapshot) -> Self {
        let compacted_omitted_procs = snapshot.compacted_omitted_procs;
        Self {
            snapshot: Box::new(snapshot),
            compacted_omitted_procs,
        }
    }

    /// Restores the [`SystemSnapshot`] with its `compacted_omitted_procs` count intact.
    #[must_use]
    pub fn into_snapshot(self) -> SystemSnapshot {
        let mut snap = *self.snapshot;
        snap.compacted_omitted_procs = self.compacted_omitted_procs;
        snap
    }
}

/// Explicit continuity classification reported by `barod` on reconnect/windowed backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackfillContinuity {
    /// Requested history range is retained continuously with zero missing samples.
    Contiguous,
    /// Requested `since_ts_ms` predates samples already evicted by daemon ring overflow.
    RingOverflow {
        requested_since_ms: u64,
        daemon_oldest_ms: Option<u64>,
        last_evicted_ms: u64,
    },
    /// Responding daemon has a new monotonic `instance_id` after restart (prior history discarded).
    DaemonRestarted {
        previous_instance_id: u64,
        current_instance_id: u64,
    },
    /// Client `since_ts_ms` is ahead of the daemon's latest frame (clock step-back or reset).
    TimestampDiscontinuity {
        requested_since_ms: u64,
        daemon_oldest_ms: Option<u64>,
        daemon_latest_ms: Option<u64>,
    },
}

/// Daemon session identity, persistence mode, and backfill continuity metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSessionMeta {
    pub host_id: HostId,
    pub instance_id: u64,
    pub persistent_daemon: bool,
    pub oldest_ts_ms: Option<u64>,
    pub latest_ts_ms: Option<u64>,
    pub last_evicted_ts_ms: Option<u64>,
    pub backfill_continuity: BackfillContinuity,
}

/// Lightweight daemon probe metadata returned by [`HistoryQuery::SessionInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSessionInfo {
    pub host_id: HostId,
    pub instance_id: u64,
    pub persistent_daemon: bool,
    pub tick_ms: u64,
    pub history_len: usize,
    pub history_capacity: usize,
    pub oldest_ts_ms: Option<u64>,
    pub latest_ts_ms: Option<u64>,
    pub last_evicted_ts_ms: Option<u64>,
}

/// Domain-level rejection returned by [`HistoryReply::Rejected`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryQueryRejection {
    Empty,
    MixedHosts,
    NoPressureSpike,
    NoBaselineBeforePeak,
    SampleNotFound {
        host_id: HostId,
        first_ms: u64,
        last_ms: u64,
        missing_ms: u64,
    },
    InvalidRange {
        from_ms: u64,
        to_ms: u64,
    },
}

/// Structured reply to [`ClientRequest::RequestHistory`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HistoryReply {
    SessionInfo(DaemonSessionInfo),
    SummaryChunk {
        host_id: HostId,
        first_ms: u64,
        last_ms: u64,
        total_count: usize,
        samples: Vec<HistorySampleSummary>,
        done: bool,
    },
    Pair {
        before: CompactedSnapshot,
        after: CompactedSnapshot,
        baseline_period: Option<WireBaselinePeriod>,
    },
    Rejected(HistoryQueryRejection),
}

/// Client-to-server RPC request message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientRequest {
    Subscribe {
        protocol_version: u32,
        since_ts_ms: Option<u64>,
    },
    RequestBackfill {
        protocol_version: u32,
        since_ts_ms: Option<u64>,
    },
    Ping {
        nonce: u64,
    },
    Shutdown,
    /// Pairing or grant mutation request — strictly local Unix socket / pipe only.
    PairingMutation {
        action: String,
    },
    /// Remote daemon configuration mutation — denied under default `MonitoringReadOnly` (`BaroReadOnly`).
    RemoteConfigMutation {
        action: String,
    },
    /// Authenticated remote daemon configuration and confirmed restart (`baro-admin` UDS only).
    RemoteConfig {
        protocol_version: u32,
        command: RemoteConfigCommand,
    },
    /// Fetches only the single latest buffered snapshot (appended to preserve v3 discriminants).
    RequestLatest {
        protocol_version: u32,
    },
    /// Bounded/streaming history query RPC (appended to preserve v3 discriminants).
    RequestHistory {
        protocol_version: u32,
        query: HistoryQuery,
    },
    /// Subscribes to live ticks with explicit daemon session identity and continuity metadata
    /// (appended to preserve v3 discriminants).
    SubscribeSession {
        protocol_version: u32,
        since_ts_ms: Option<u64>,
        expected_instance_id: Option<u64>,
    },
    /// Read-only `baro.diagnostics.v1` daemon health, capability and bounded redacted log query
    /// (appended to preserve v3 discriminants; legacy daemons close the stream, which clients
    /// treat as "diagnostics unsupported").
    RequestDiagnostics {
        protocol_version: u32,
        max_log_entries: u16,
    },
    /// Same read-only diagnostics query, explicitly marked as forwarded by an SSH stdio proxy so
    /// the persistent daemon enforces remote read-only device policy and strips local access logs
    /// regardless of the proxy's environment (appended to preserve v3 discriminants).
    RequestRemoteDiagnostics {
        protocol_version: u32,
        max_log_entries: u16,
    },
    /// Subscribes to live ticks with session metadata and deflate-compressed full/backfill payloads
    /// (appended to preserve v3 discriminants).
    SubscribeSessionCompressed {
        protocol_version: u32,
        since_ts_ms: Option<u64>,
        expected_instance_id: Option<u64>,
    },
}

/// Command sent over the capability-gated `baro-admin` remote configuration channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteConfigCommand {
    Inspect,
    Save {
        expected: DaemonSettings,
        updated: DaemonSettings,
    },
    Reset {
        expected: DaemonSettings,
    },
    Restart {
        expected: DaemonSettings,
    },
}

/// Verified configuration snapshot returned by a persistent `barod` daemon over `baro-admin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteConfigState {
    pub host_id: HostId,
    pub instance_id: u64,
    pub protocol_version: u32,
    pub access_scope: AccessScope,
    pub persistent_daemon: bool,
    pub saved: DaemonSettings,
    pub active: DaemonSettings,
    pub restart_required: bool,
    pub supported_operations: Vec<String>,
}

/// Structured reply to [`ClientRequest::RemoteConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteConfigReply {
    State(RemoteConfigState),
    Restarting {
        host_id: HostId,
        previous_instance_id: u64,
        expected: DaemonSettings,
        history_discarded: bool,
    },
    Conflict {
        message: String,
        current: RemoteConfigState,
    },
    Denied {
        message: String,
    },
    Rejected {
        message: String,
    },
}

/// Server-to-client RPC response / stream message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    Hello {
        protocol_version: u32,
        host_id: HostId,
        history_len: usize,
        history_capacity: usize,
        tick_ms: u64,
    },
    Backfill {
        frames: Vec<StreamFrame>,
        done: bool,
    },
    Tick(StreamFrame),
    Pong {
        nonce: u64,
        server_ts_ms: u64,
    },
    ShutdownAck {
        pid: u32,
    },
    Error {
        message: String,
    },
    /// Reply to [`ClientRequest::RemoteConfig`] (appended to preserve v3 discriminants).
    RemoteConfig(RemoteConfigReply),
    /// Reply to [`ClientRequest::RequestHistory`] (appended to preserve v3 discriminants).
    History(HistoryReply),
    /// Session identity, persistence mode, and backfill continuity sent after `Hello` for
    /// [`ClientRequest::SubscribeSession`] and windowed [`ClientRequest::RequestHistory`]
    /// (appended to preserve v3 discriminants).
    SessionMeta(DaemonSessionMeta),
    /// Reply to [`ClientRequest::RequestDiagnostics`] (appended to preserve v3 discriminants).
    Diagnostics(Box<DaemonDiagnosticsPayload>),
    /// Deflate-compressed `Vec<StreamFrame>` backfill batch (appended to preserve v3 discriminants).
    CompressedBackfill {
        payload: Vec<u8>,
        done: bool,
    },
}

/// Stateful per-connection encoder emitting compact deltas after the initial baseline frame.
#[derive(Debug, Default)]
pub struct DeltaEncoder {
    last_host_identity: Option<(HostId, String, String, u32)>,
    procs: HashMap<u32, ProcessSample>,
    emit_compacted_metadata: bool,
    compress_full: bool,
}

impl DeltaEncoder {
    /// Creates an encoder restricted to legacy v3 [`StreamFrame::Full`] and [`StreamFrame::Delta`]
    /// tags (0 and 1) so pre-compaction v3 clients can always decode every frame.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an encoder for capability-negotiated streams (`SubscribeSession`,
    /// `HistoryQuery::Window`) that also emits [`StreamFrame::CompactedFull`] and
    /// [`StreamFrame::CompactedDelta`] when aged frames omit compacted processes.
    #[must_use]
    pub fn with_compacted_metadata() -> Self {
        Self {
            emit_compacted_metadata: true,
            ..Self::default()
        }
    }

    /// Enables or disables deflate compression on emitted `Full` / `CompactedFull` frames.
    pub const fn set_compress_full(&mut self, enabled: bool) {
        self.compress_full = enabled;
    }

    /// Encodes a snapshot as a [`StreamFrame`], emitting compacted metadata variants only when
    /// negotiated via [`Self::with_compacted_metadata`].
    pub fn encode(&mut self, snap: &SystemSnapshot) -> StreamFrame {
        let same_host = self
            .last_host_identity
            .as_ref()
            .is_some_and(|(id, os, hw, cores)| {
                *id == snap.host.id
                    && *os == snap.host.os_name
                    && *hw == snap.host.hardware_summary
                    && *cores == snap.host.logical_cores
            });

        if !same_host {
            self.reset_from_snapshot(snap);
            let inner = if self.emit_compacted_metadata && snap.compacted_omitted_procs > 0 {
                StreamFrame::CompactedFull {
                    snapshot: Box::new(snap.clone()),
                    compacted_omitted_procs: snap.compacted_omitted_procs,
                }
            } else {
                StreamFrame::Full(Box::new(snap.clone()))
            };
            if self.compress_full
                && let Ok(raw) = postcard::to_stdvec(&inner)
                && raw.len() <= MAX_FRAME_BYTES
                && let Some(payload) = compress_wire_bytes(&raw)
            {
                return StreamFrame::CompressedFull(payload);
            }
            return inner;
        }

        let mut seen = HashSet::with_capacity(snap.processes.len());
        let mut meta_upserts = Vec::new();
        let mut metric_updates = Vec::new();

        for proc_sample in &snap.processes {
            let pid_raw = proc_sample.pid.get();
            let _ = seen.insert(pid_raw);
            match self.procs.get(&pid_raw) {
                None => {
                    meta_upserts.push(meta_from_sample(proc_sample));
                    metric_updates.push(metrics_from_sample(proc_sample));
                }
                Some(prev) => {
                    if !same_meta(prev, proc_sample) {
                        meta_upserts.push(meta_from_sample(proc_sample));
                    }
                    if !same_metrics(prev, proc_sample) {
                        metric_updates.push(metrics_from_sample(proc_sample));
                    }
                }
            }
            let _ = self.procs.insert(pid_raw, proc_sample.clone());
        }

        let removed_pids: Vec<u32> = self
            .procs
            .keys()
            .copied()
            .filter(|pid| !seen.contains(pid))
            .collect();
        for pid in &removed_pids {
            let _ = self.procs.remove(pid);
        }

        let delta = Box::new(SnapshotDelta {
            timestamp_ms: snap.timestamp_ms,
            uptime_secs: snap.host.uptime_secs,
            cpu: snap.cpu.clone(),
            memory: snap.memory.clone(),
            gpus: snap.gpus.clone(),
            storage: snap.storage.clone(),
            network: snap.network.clone(),
            frame: snap.frame.clone(),
            collector_duration_us: snap.collector_duration_us,
            meta_upserts,
            removed_pids,
            metric_updates,
            cgroups: snap.cgroups.clone(),
        });
        if self.emit_compacted_metadata && snap.compacted_omitted_procs > 0 {
            StreamFrame::CompactedDelta {
                delta,
                compacted_omitted_procs: snap.compacted_omitted_procs,
            }
        } else {
            StreamFrame::Delta(delta)
        }
    }

    fn reset_from_snapshot(&mut self, snap: &SystemSnapshot) {
        self.last_host_identity = Some((
            snap.host.id.clone(),
            snap.host.os_name.clone(),
            snap.host.hardware_summary.clone(),
            snap.host.logical_cores,
        ));
        self.procs.clear();
        self.procs.reserve(snap.processes.len());
        for proc_sample in &snap.processes {
            let _ = self
                .procs
                .insert(proc_sample.pid.get(), proc_sample.clone());
        }
    }
}

/// Stateful per-connection decoder reconstructing complete snapshots from full and delta frames.
#[derive(Debug, Default)]
pub struct DeltaDecoder {
    host: Option<HostInfo>,
    procs: HashMap<u32, ProcessSample>,
}

impl DeltaDecoder {
    /// Creates an empty decoder awaiting a baseline [`StreamFrame::Full`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one incoming [`StreamFrame`] and reconstructs the normalized [`SystemSnapshot`].
    ///
    /// # Errors
    /// Returns [`ProtocolError::DeltaWithoutBaseline`] or [`ProtocolError::UnknownDeltaPid`] if deltas arrive out of order.
    pub fn decode(&mut self, frame: StreamFrame) -> Result<SystemSnapshot, ProtocolError> {
        match frame {
            StreamFrame::Full(snap) => Ok(self.apply_full(*snap, 0)),
            StreamFrame::CompactedFull {
                snapshot,
                compacted_omitted_procs,
            } => Ok(self.apply_full(*snapshot, compacted_omitted_procs)),
            StreamFrame::CompressedFull(payload) => {
                let raw = decompress_wire_bytes(&payload)?;
                match decode_message::<StreamFrame>(&raw)? {
                    StreamFrame::Full(snap) => Ok(self.apply_full(*snap, 0)),
                    StreamFrame::CompactedFull {
                        snapshot,
                        compacted_omitted_procs,
                    } => Ok(self.apply_full(*snapshot, compacted_omitted_procs)),
                    _ => Err(ProtocolError::Codec(String::from(
                        "CompressedFull must wrap Full or CompactedFull",
                    ))),
                }
            }
            StreamFrame::Delta(delta) => self.apply_delta(*delta, 0),
            StreamFrame::CompactedDelta {
                delta,
                compacted_omitted_procs,
            } => self.apply_delta(*delta, compacted_omitted_procs),
        }
    }

    fn apply_full(
        &mut self,
        mut snap: SystemSnapshot,
        compacted_omitted_procs: u32,
    ) -> SystemSnapshot {
        snap.compacted_omitted_procs = compacted_omitted_procs;
        self.host = Some(snap.host.clone());
        self.procs.clear();
        self.procs.reserve(snap.processes.len());
        for proc_sample in &snap.processes {
            let _ = self
                .procs
                .insert(proc_sample.pid.get(), proc_sample.clone());
        }
        snap
    }

    fn apply_delta(
        &mut self,
        delta: SnapshotDelta,
        compacted_omitted_procs: u32,
    ) -> Result<SystemSnapshot, ProtocolError> {
        let Some(mut host) = self.host.clone() else {
            return Err(ProtocolError::DeltaWithoutBaseline);
        };
        host.uptime_secs = delta.uptime_secs;
        self.host = Some(host.clone());

        for pid in delta.removed_pids {
            let _ = self.procs.remove(&pid);
        }

        for meta in delta.meta_upserts {
            let entry = self
                .procs
                .entry(meta.pid.get())
                .or_insert_with(|| ProcessSample {
                    pid: meta.pid,
                    ppid: meta.ppid,
                    name: Arc::clone(&meta.name),
                    cmdline: Arc::clone(&meta.cmdline),
                    cwd: meta.cwd.clone(),
                    session_tag: meta.session_tag.clone(),
                    cpu_pct: NonNegF32::ZERO,
                    rss: Bytes(0),
                    vram: Bytes(0),
                    io_bytes_per_sec: 0,
                });
            entry.ppid = meta.ppid;
            entry.name = meta.name;
            entry.cmdline = meta.cmdline;
            entry.cwd = meta.cwd;
            entry.session_tag = meta.session_tag;
        }

        for upd in delta.metric_updates {
            let Some(entry) = self.procs.get_mut(&upd.pid.get()) else {
                return Err(ProtocolError::UnknownDeltaPid(upd.pid.get()));
            };
            entry.cpu_pct = upd.cpu_pct;
            entry.rss = upd.rss;
            entry.vram = upd.vram;
            entry.io_bytes_per_sec = upd.io_bytes_per_sec;
        }

        let mut processes: Vec<ProcessSample> = self.procs.values().cloned().collect();
        processes.sort_by_key(|p| p.pid.get());

        Ok(SystemSnapshot {
            timestamp_ms: delta.timestamp_ms,
            host,
            cpu: delta.cpu,
            memory: delta.memory,
            gpus: delta.gpus,
            storage: delta.storage,
            network: delta.network,
            frame: delta.frame,
            processes,
            collector_duration_us: delta.collector_duration_us,
            compacted_omitted_procs,
            cgroups: delta.cgroups,
        })
    }
}

/// Splits encoded backfill frames into bounded batches below `MAX_FRAME_BYTES`.
///
/// # Errors
/// Returns [`ProtocolError::Codec`] or [`ProtocolError::FrameTooLarge`] if a single frame exceeds the wire limit.
pub fn chunk_backfill_frames(
    frames: Vec<StreamFrame>,
    max_batch_bytes: usize,
) -> Result<Vec<Vec<StreamFrame>>, ProtocolError> {
    if frames.is_empty() {
        return Ok(vec![Vec::new()]);
    }
    let limit = max_batch_bytes.clamp(1024, MAX_FRAME_BYTES.saturating_sub(256));
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 16_usize;

    for frame in frames {
        let encoded =
            postcard::to_stdvec(&frame).map_err(|e| ProtocolError::Codec(e.to_string()))?;
        let frame_bytes = encoded.len();
        if frame_bytes.saturating_add(64) > MAX_FRAME_BYTES {
            return Err(ProtocolError::FrameTooLarge(frame_bytes));
        }
        if !current.is_empty() && current_bytes.saturating_add(frame_bytes) > limit {
            batches.push(mem::take(&mut current));
            current_bytes = 16;
        }
        current_bytes = current_bytes.saturating_add(frame_bytes.saturating_add(8));
        current.push(frame);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Ok(batches)
}

/// Compresses a serialized wire payload with raw deflate when it meets [`COMPRESS_MIN_BYTES`]
/// and shrinks strictly below the raw byte length.
#[must_use]
pub fn compress_wire_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < COMPRESS_MIN_BYTES {
        return None;
    }
    let compressed = miniz_oxide::deflate::compress_to_vec(raw, DEFLATE_LEVEL);
    (compressed.len() < raw.len()).then_some(compressed)
}

/// Decompresses a raw-deflate wire payload bounded strictly by [`MAX_FRAME_BYTES`].
///
/// # Errors
/// Returns [`ProtocolError::FrameTooLarge`] if decompressed output exceeds [`MAX_FRAME_BYTES`],
/// or [`ProtocolError::Codec`] if the compressed bytes are malformed.
pub fn decompress_wire_bytes(compressed: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    miniz_oxide::inflate::decompress_to_vec_with_limit(compressed, MAX_FRAME_BYTES).map_err(|err| {
        if err.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput {
            ProtocolError::FrameTooLarge(MAX_FRAME_BYTES.saturating_add(1))
        } else {
            ProtocolError::Codec(format!("deflate decode failed: {err:?}"))
        }
    })
}

/// Wraps a backfill batch as [`ServerMessage::CompressedBackfill`] when `compress` is enabled
/// and deflate strictly shrinks the encoded bytes, otherwise as [`ServerMessage::Backfill`].
///
/// # Errors
/// Returns [`ProtocolError::Codec`] or [`ProtocolError::FrameTooLarge`] if encoding exceeds wire bounds.
pub fn encode_backfill_message(
    frames: Vec<StreamFrame>,
    done: bool,
    compress: bool,
) -> Result<ServerMessage, ProtocolError> {
    if compress {
        let raw = encode_message(&frames)?;
        if let Some(payload) = compress_wire_bytes(&raw) {
            return Ok(ServerMessage::CompressedBackfill { payload, done });
        }
    }
    Ok(ServerMessage::Backfill { frames, done })
}

/// Decompresses and decodes a [`ServerMessage::CompressedBackfill`] payload into frames.
///
/// # Errors
/// Returns [`ProtocolError::FrameTooLarge`] or [`ProtocolError::Codec`] on oversized or invalid payloads.
pub fn decode_backfill_frames(payload: &[u8]) -> Result<Vec<StreamFrame>, ProtocolError> {
    let raw = decompress_wire_bytes(payload)?;
    decode_message::<Vec<StreamFrame>>(&raw)
}

/// Serializes any serde message to compact binary bytes via `postcard`.
///
/// # Errors
/// Returns [`ProtocolError::Codec`] or [`ProtocolError::FrameTooLarge`] on encoding failure or size overflow.
pub fn encode_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtocolError> {
    let bytes = postcard::to_stdvec(msg).map_err(|e| ProtocolError::Codec(e.to_string()))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    Ok(bytes)
}

/// Deserializes a compact `postcard` payload into a protocol message.
///
/// # Errors
/// Returns [`ProtocolError::FrameTooLarge`] or [`ProtocolError::Codec`] on oversized or invalid bytes.
pub fn decode_message<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ProtocolError> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    postcard::from_bytes(bytes).map_err(|e| ProtocolError::Codec(e.to_string()))
}

/// Writes one length-prefixed (`u32` big-endian) `postcard` frame and flushes `writer`.
///
/// # Errors
/// Returns [`ProtocolError`] if serialization, sizing, or writing fails.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), ProtocolError> {
    let payload = encode_message(msg)?;
    let len =
        u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge(payload.len()))?;
    write_all_retry(writer, &len.to_be_bytes())?;
    write_all_retry(writer, &payload)?;
    writer
        .flush()
        .map_err(|err| ProtocolError::Io(err.to_string()))
}

/// Reads one length-prefixed `postcard` frame with the default 10-second mid-frame deadline.
///
/// # Errors
/// Returns [`ProtocolError`] on partial headers/bodies, oversized lengths, I/O failures, or decode errors.
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<Option<T>, ProtocolError> {
    read_frame_bounded(reader, DEFAULT_MID_FRAME_TIMEOUT, None)
}

/// Reads one length-prefixed frame with bounded mid-frame retry on `WouldBlock`/`TimedOut` and optional shutdown wakeups.
///
/// # Errors
/// Returns [`ProtocolError`] on frame boundary timeout, mid-frame stall past `mid_frame_timeout`, EOF, size overflow, or decode failure.
pub fn read_frame_bounded<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    mid_frame_timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<T>, ProtocolError> {
    read_frame_with_deadline_state(reader, None, mid_frame_timeout, shutdown)
}

/// Reads one length-prefixed frame bounded by an absolute wall-clock `deadline`.
///
/// Unlike [`read_frame_bounded`], which starts its mid-frame budget upon the first received
/// byte (suitable for idle streaming subscriptions), this enforces `deadline` across both the
/// initial wait and any partial or trickled header/payload reads.
///
/// # Errors
/// Returns [`ProtocolError`] on timeout past `deadline`, EOF, size overflow, or decode failure.
pub fn read_frame_until<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<T>, ProtocolError> {
    read_frame_with_deadline_state(reader, Some(deadline), Duration::ZERO, shutdown)
}

fn read_frame_with_deadline_state<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    mut deadline: Option<Instant>,
    mid_frame_timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<T>, ProtocolError> {
    let Some(header) = read_header_bounded(reader, &mut deadline, mid_frame_timeout, shutdown)?
    else {
        return Ok(None);
    };
    let len = usize::try_from(u32::from_be_bytes(header))
        .map_err(|_| ProtocolError::FrameTooLarge(usize::MAX))?;
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut buf = vec![0_u8; len];
    read_exact_bounded(reader, &mut buf, &mut deadline, mid_frame_timeout, shutdown)?;
    let msg = postcard::from_bytes(&buf).map_err(|e| ProtocolError::Codec(e.to_string()))?;
    Ok(Some(msg))
}

fn read_header_bounded<R: Read>(
    reader: &mut R,
    deadline: &mut Option<Instant>,
    mid_frame_timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<Option<[u8; 4]>, ProtocolError> {
    let mut header = [0_u8; 4];
    let mut filled = 0_usize;
    while filled < header.len() {
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(if filled == 0 {
                ProtocolError::TimedOut
            } else {
                ProtocolError::Io(String::from("mid-frame header read timed out"))
            });
        }
        let Some(slice) = header.get_mut(filled..) else {
            break;
        };
        match reader.read(slice) {
            Ok(0) => {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(if filled == 0 {
                        ProtocolError::TimedOut
                    } else {
                        ProtocolError::Io(String::from("mid-frame header read timed out"))
                    });
                }
                if filled == 0 {
                    return Ok(None);
                }
                return Err(ProtocolError::UnexpectedEof);
            }
            Ok(n) => {
                if deadline.is_none() {
                    *deadline = Some(Instant::now() + mid_frame_timeout);
                }
                filled += n;
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(ProtocolError::Io(String::from(
                        "mid-frame header read timed out",
                    )));
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {
                if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(ProtocolError::TimedOut);
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(if filled == 0 {
                        ProtocolError::TimedOut
                    } else {
                        ProtocolError::Io(String::from("mid-frame header read timed out"))
                    });
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if filled == 0 || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(ProtocolError::TimedOut);
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(ProtocolError::Io(String::from(
                        "mid-frame header read timed out",
                    )));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(ProtocolError::Io(err.to_string())),
        }
    }
    Ok(Some(header))
}

fn read_exact_bounded<R: Read>(
    reader: &mut R,
    mut buf: &mut [u8],
    deadline: &mut Option<Instant>,
    mid_frame_timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<(), ProtocolError> {
    while !buf.is_empty() {
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(ProtocolError::Io(String::from(
                "mid-frame body read timed out",
            )));
        }
        match reader.read(buf) {
            Ok(0) => {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(ProtocolError::Io(String::from(
                        "mid-frame body read timed out",
                    )));
                }
                return Err(ProtocolError::UnexpectedEof);
            }
            Ok(n) => {
                if deadline.is_none() {
                    *deadline = Some(Instant::now() + mid_frame_timeout);
                }
                let Some(rest) = buf.get_mut(n..) else {
                    return Err(ProtocolError::UnexpectedEof);
                };
                buf = rest;
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(ProtocolError::Io(String::from(
                        "mid-frame body read timed out",
                    )));
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {
                if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(ProtocolError::TimedOut);
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(ProtocolError::Io(String::from(
                        "mid-frame body read timed out",
                    )));
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(ProtocolError::TimedOut);
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(ProtocolError::Io(String::from(
                        "mid-frame body read timed out",
                    )));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(ProtocolError::Io(err.to_string())),
        }
    }
    Ok(())
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> Result<(), ProtocolError> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => return Err(ProtocolError::Io(String::from("write returned 0 bytes"))),
            Ok(n) => {
                let Some(rest) = buf.get(n..) else {
                    return Err(ProtocolError::Io(String::from("write slice overflow")));
                };
                buf = rest;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(ProtocolError::Io(err.to_string())),
        }
    }
    Ok(())
}

fn same_arc_opt(a: Option<&Arc<str>>, b: Option<&Arc<str>>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => Arc::ptr_eq(x, y) || x == y,
        (None, None) => true,
        _ => false,
    }
}

fn same_meta(a: &ProcessSample, b: &ProcessSample) -> bool {
    a.ppid == b.ppid
        && (Arc::ptr_eq(&a.name, &b.name) || a.name == b.name)
        && (Arc::ptr_eq(&a.cmdline, &b.cmdline) || a.cmdline == b.cmdline)
        && same_arc_opt(a.cwd.as_ref(), b.cwd.as_ref())
        && same_arc_opt(a.session_tag.as_ref(), b.session_tag.as_ref())
}

fn same_metrics(a: &ProcessSample, b: &ProcessSample) -> bool {
    a.cpu_pct.value().to_bits() == b.cpu_pct.value().to_bits()
        && a.rss == b.rss
        && a.vram == b.vram
        && a.io_bytes_per_sec == b.io_bytes_per_sec
}

fn meta_from_sample(sample: &ProcessSample) -> ProcessMeta {
    ProcessMeta {
        pid: sample.pid,
        ppid: sample.ppid,
        name: Arc::clone(&sample.name),
        cmdline: Arc::clone(&sample.cmdline),
        cwd: sample.cwd.clone(),
        session_tag: sample.session_tag.clone(),
    }
}

fn metrics_from_sample(sample: &ProcessSample) -> ProcessMetricsDelta {
    ProcessMetricsDelta {
        pid: sample.pid,
        cpu_pct: sample.cpu_pct,
        rss: sample.rss,
        vram: sample.vram,
        io_bytes_per_sec: sample.io_bytes_per_sec,
    }
}

/// Validates that `server_ver == PROTOCOL_VERSION`, returning a typed mismatch error otherwise.
///
/// # Errors
/// Returns [`ProtocolError::VersionMismatch`] when versions differ.
pub const fn check_protocol_version(peer_version: u32) -> Result<(), ProtocolError> {
    if peer_version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(ProtocolError::VersionMismatch {
            server: PROTOCOL_VERSION,
            client: peer_version,
        })
    }
}

/// Converts a generic `io::Error` cleanly without losing context.
#[must_use]
pub fn io_err(err: &io::Error) -> ProtocolError {
    ProtocolError::Io(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TrickleReader {
        bytes: Vec<u8>,
        pos: usize,
        delay_per_byte: Duration,
    }

    impl Read for TrickleReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() || self.pos >= self.bytes.len() {
                return Ok(0);
            }
            std::thread::sleep(self.delay_per_byte);
            let Some(&b) = self.bytes.get(self.pos) else {
                return Ok(0);
            };
            if let Some(dst) = buf.first_mut() {
                *dst = b;
            }
            self.pos += 1;
            Ok(1)
        }
    }

    #[test]
    fn read_frame_until_aborts_trickling_header_and_body_at_absolute_deadline() {
        // 1. Trickling header bytes abort as soon as the absolute deadline passes.
        let mut hdr_reader = TrickleReader {
            bytes: vec![0, 0, 0, 16, 1, 2, 3, 4],
            pos: 0,
            delay_per_byte: Duration::from_millis(40),
        };
        let t0 = Instant::now();
        let hdr_err = read_frame_until::<_, ServerMessage>(
            &mut hdr_reader,
            Instant::now() + Duration::from_millis(60),
            None,
        )
        .expect_err("trickling header must fail at deadline");
        assert!(hdr_err.to_string().contains("timed out"), "{hdr_err}");
        assert!(
            hdr_reader.pos < 4,
            "header reader consumed {} bytes past deadline",
            hdr_reader.pos
        );
        assert!(t0.elapsed() < Duration::from_millis(600));

        // 2. Trickling payload bytes abort at the same absolute deadline without resetting it.
        let mut payload = 32_u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&[0_u8; 32]);
        let payload_len = payload.len();
        let mut body_reader = TrickleReader {
            bytes: payload,
            pos: 0,
            delay_per_byte: Duration::from_millis(20),
        };
        let t1 = Instant::now();
        let body_err = read_frame_until::<_, ServerMessage>(
            &mut body_reader,
            Instant::now() + Duration::from_millis(100),
            None,
        )
        .expect_err("trickling body must fail at deadline");
        assert!(body_err.to_string().contains("timed out"), "{body_err}");
        assert!(
            body_reader.pos < payload_len,
            "body reader consumed {} of {payload_len} bytes past deadline",
            body_reader.pos
        );
        assert!(t1.elapsed() < Duration::from_millis(600));
    }

    struct FinalByteLateReader {
        bytes: Vec<u8>,
        pos: usize,
        delay_on_last_byte: Duration,
    }

    impl Read for FinalByteLateReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() || self.pos >= self.bytes.len() {
                return Ok(0);
            }
            let remaining = self.bytes.len() - self.pos;
            if remaining == 1 {
                std::thread::sleep(self.delay_on_last_byte);
                if let (Some(&b), Some(dst)) = (self.bytes.get(self.pos), buf.first_mut()) {
                    *dst = b;
                }
                self.pos += 1;
                return Ok(1);
            }
            let take = buf.len().min(remaining - 1);
            if let (Some(src), Some(dst)) = (
                self.bytes.get(self.pos..self.pos + take),
                buf.get_mut(..take),
            ) {
                dst.copy_from_slice(src);
            }
            self.pos += take;
            Ok(take)
        }
    }

    struct InterruptedReader {
        delay: Duration,
    }

    impl Read for InterruptedReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(self.delay);
            Err(io::Error::new(ErrorKind::Interrupted, "simulated EINTR"))
        }
    }

    #[test]
    fn read_frame_until_rejects_final_byte_past_deadline_and_interrupted_loops() {
        let mut wire = Vec::new();
        write_frame(
            &mut wire,
            &ServerMessage::Pong {
                nonce: 42,
                server_ts_ms: 99,
            },
        )
        .expect("encode pong");

        // Final body byte arrives past deadline -> must return timeout error, not Ok(Some(Pong)).
        let mut late_body = FinalByteLateReader {
            bytes: wire,
            pos: 0,
            delay_on_last_byte: Duration::from_millis(60),
        };
        let err = read_frame_until::<_, ServerMessage>(
            &mut late_body,
            Instant::now() + Duration::from_millis(25),
            None,
        )
        .expect_err("final byte arriving past deadline must fail");
        assert!(err.to_string().contains("timed out"), "{err}");

        // Repeated EINTR must abort at deadline rather than looping forever.
        let mut eintr = InterruptedReader {
            delay: Duration::from_millis(10),
        };
        let t0 = Instant::now();
        let eintr_err = read_frame_until::<_, ServerMessage>(
            &mut eintr,
            Instant::now() + Duration::from_millis(35),
            None,
        )
        .expect_err("EINTR past deadline must fail");
        assert!(eintr_err.to_string().contains("timed out"), "{eintr_err}");
        assert!(t0.elapsed() < Duration::from_millis(180));
    }

    struct LateEofReader {
        prefix: Vec<u8>,
        pos: usize,
        eof_delay: Duration,
    }

    impl Read for LateEofReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos < self.prefix.len() {
                let take = buf.len().min(self.prefix.len() - self.pos);
                if let (Some(src), Some(dst)) = (
                    self.prefix.get(self.pos..self.pos + take),
                    buf.get_mut(..take),
                ) {
                    dst.copy_from_slice(src);
                }
                self.pos += take;
                return Ok(take);
            }
            std::thread::sleep(self.eof_delay);
            Ok(0)
        }
    }

    #[test]
    fn diagnostics_variants_append_without_shifting_v3_discriminants() {
        let ping = encode_message(&ClientRequest::Ping { nonce: 1 }).expect("ping");
        assert_eq!(ping.first(), Some(&2));
        let history = encode_message(&ClientRequest::RequestHistory {
            protocol_version: PROTOCOL_VERSION,
            query: HistoryQuery::SessionInfo,
        })
        .expect("history");
        assert_eq!(history.first(), Some(&8));
        let diag = encode_message(&ClientRequest::RequestDiagnostics {
            protocol_version: PROTOCOL_VERSION,
            max_log_entries: 8,
        })
        .expect("diagnostics");
        assert_eq!(diag.first(), Some(&10));
        let err = encode_message(&ServerMessage::Error {
            message: String::from("x"),
        })
        .expect("error");
        assert_eq!(err.first(), Some(&5));
        let decoded: ClientRequest = postcard::from_bytes(&diag).expect("decode");
        assert_eq!(
            decoded,
            ClientRequest::RequestDiagnostics {
                protocol_version: PROTOCOL_VERSION,
                max_log_entries: 8,
            }
        );
        let remote_diag = encode_message(&ClientRequest::RequestRemoteDiagnostics {
            protocol_version: PROTOCOL_VERSION,
            max_log_entries: 8,
        })
        .expect("remote diagnostics");
        assert_eq!(remote_diag.first(), Some(&11));
        assert_eq!(
            decode_message::<ClientRequest>(&remote_diag).expect("decode remote"),
            ClientRequest::RequestRemoteDiagnostics {
                protocol_version: PROTOCOL_VERSION,
                max_log_entries: 8,
            }
        );
    }

    #[test]
    fn read_frame_until_treats_late_eof_past_deadline_as_timeout() {
        // 1. Late EOF at frame boundary (filled == 0) returns TimedOut, not Ok(None).
        let mut boundary_eof = LateEofReader {
            prefix: Vec::new(),
            pos: 0,
            eof_delay: Duration::from_millis(60),
        };
        let err = read_frame_until::<_, ServerMessage>(
            &mut boundary_eof,
            Instant::now() + Duration::from_millis(20),
            None,
        )
        .expect_err("late boundary EOF past deadline must time out");
        assert!(matches!(err, ProtocolError::TimedOut), "got {err:?}");

        // 2. Late EOF mid-body returns timeout error, not UnexpectedEof.
        let mut body_eof = LateEofReader {
            prefix: 16_u32.to_be_bytes().to_vec(),
            pos: 0,
            eof_delay: Duration::from_millis(60),
        };
        let body_err = read_frame_until::<_, ServerMessage>(
            &mut body_eof,
            Instant::now() + Duration::from_millis(20),
            None,
        )
        .expect_err("late body EOF past deadline must time out");
        assert!(
            body_err.to_string().contains("timed out"),
            "expected timeout, got {body_err:?}"
        );
    }
}
