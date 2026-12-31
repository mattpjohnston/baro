use std::cmp::Ordering;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Validation failure for domain refinement types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainError {
    /// Numeric value was non-finite or outside its valid range.
    InvalidNumber {
        field: &'static str,
        detail: &'static str,
    },
    /// Identifier was empty or whitespace-only.
    EmptyIdentifier { field: &'static str },
    /// Identifier contained forbidden characters (such as control characters or ANSI escapes).
    InvalidIdentifier {
        field: &'static str,
        detail: &'static str,
    },
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNumber { field, detail } | Self::InvalidIdentifier { field, detail } => {
                write!(f, "invalid {field}: {detail}")
            }
            Self::EmptyIdentifier { field } => write!(f, "{field} cannot be empty"),
        }
    }
}

impl std::error::Error for DomainError {}

/// Finite percentage strictly bounded to `0.0..=100.0`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Percent(f32);

impl Percent {
    /// Zero percent.
    pub const ZERO: Self = Self(0.0);

    /// Saturating constructor: non-finite inputs become `0.0`, otherwise clamped to `0.0..=100.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if raw.is_finite() {
            let clamped = raw.clamp(0.0, 100.0);
            Self(if clamped == 0.0 { 0.0 } else { clamped })
        } else {
            Self::ZERO
        }
    }

    /// Fallible constructor rejecting non-finite or out-of-range values.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidNumber`] when `raw` is non-finite or outside `0.0..=100.0`.
    pub fn try_new(raw: f32) -> Result<Self, DomainError> {
        if !raw.is_finite() || !(0.0..=100.0).contains(&raw) {
            return Err(DomainError::InvalidNumber {
                field: "percent",
                detail: "must be finite within 0.0..=100.0",
            });
        }
        Ok(Self(if raw == 0.0 { 0.0 } else { raw }))
    }

    /// Computes `(numerator / denominator) * 100.0`, returning `0%` if `denominator == 0`.
    #[must_use]
    pub fn from_ratio(numerator: u64, denominator: u64) -> Self {
        if denominator == 0 {
            return Self::ZERO;
        }
        let ratio = (numerator as f64 / denominator as f64) * 100.0;
        Self::new(ratio as f32)
    }

    /// Underlying bounded percentage value.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Percent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Finite non-negative `f32` (for multi-core CPU%, FPS, etc.) with total ordering and no NaNs.
#[derive(Debug, Clone, Copy, Default)]
pub struct NonNegF32(f32);

impl NonNegF32 {
    /// Zero value.
    pub const ZERO: Self = Self(0.0);

    /// Saturating constructor clamping negative/non-finite inputs to `+0.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if !raw.is_finite() || raw <= 0.0 {
            Self::ZERO
        } else {
            Self(raw)
        }
    }

    /// Fallible constructor rejecting non-finite or negative values.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidNumber`] when `raw` is non-finite or negative.
    pub fn try_new(raw: f32) -> Result<Self, DomainError> {
        if !raw.is_finite() || raw < 0.0 {
            return Err(DomainError::InvalidNumber {
                field: "non_neg_f32",
                detail: "must be finite and >= 0.0",
            });
        }
        Ok(Self(if raw == 0.0 { 0.0 } else { raw }))
    }

    /// Underlying finite non-negative float.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }

    /// Adds two finite non-negative numbers safely, saturating overflow to `f32::MAX`.
    #[must_use]
    pub fn saturating_add(self, rhs: Self) -> Self {
        let sum = self.0 + rhs.0;
        if sum.is_finite() {
            Self::new(sum)
        } else {
            Self(f32::MAX)
        }
    }
}

impl PartialEq for NonNegF32 {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for NonNegF32 {}

impl PartialOrd for NonNegF32 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NonNegF32 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl Serialize for NonNegF32 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for NonNegF32 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Byte quantity wrapper with compact formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct Bytes(pub u64);

impl Bytes {
    /// Raw byte count.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Formats bytes using concise binary suffixes (`G`, `M`, `K`, `B`).
    #[must_use]
    pub fn format_compact(self) -> String {
        const KIB: f64 = 1024.0;
        const MIB: f64 = 1024.0 * 1024.0;
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

        let val = self.0 as f64;
        if val >= GIB {
            format!("{:.1}G", val / GIB)
        } else if val >= MIB {
            format!("{:.0}M", val / MIB)
        } else if val >= KIB {
            format!("{:.0}K", val / KIB)
        } else {
            format!("{}B", self.0)
        }
    }
}

/// Finite non-negative electrical power in watts.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Watts(f32);

impl Watts {
    /// Saturating constructor clamping negative/non-finite inputs to `0.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if raw.is_finite() && raw > 0.0 {
            Self(raw)
        } else {
            Self(0.0)
        }
    }

    /// Raw wattage.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Watts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Watts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        if !raw.is_finite() || raw < 0.0 {
            return Err(serde::de::Error::custom("watts must be finite and >= 0.0"));
        }
        Ok(Self(if raw == 0.0 { 0.0 } else { raw }))
    }
}

/// Finite temperature in degrees Celsius strictly bounded to `-100.0..=250.0`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Celsius(f32);

impl Celsius {
    /// Clamped constructor; rejects non-finite values with `None`.
    #[must_use]
    pub fn new(raw: f32) -> Option<Self> {
        if raw.is_finite() {
            let clamped = raw.clamp(-100.0, 250.0);
            Some(Self(if clamped == 0.0 { 0.0 } else { clamped }))
        } else {
            None
        }
    }

    /// Fallible constructor rejecting non-finite or out-of-range values.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidNumber`] when `raw` is non-finite or outside `-100.0..=250.0`.
    pub fn try_new(raw: f32) -> Result<Self, DomainError> {
        if !raw.is_finite() || !(-100.0..=250.0).contains(&raw) {
            return Err(DomainError::InvalidNumber {
                field: "celsius",
                detail: "must be finite within -100.0..=250.0",
            });
        }
        Ok(Self(if raw == 0.0 { 0.0 } else { raw }))
    }

    /// Raw degrees Celsius.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Celsius {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Celsius {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Finite non-negative duration in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Millis(f32);

impl Millis {
    /// Zero milliseconds.
    pub const ZERO: Self = Self(0.0);

    /// Saturating constructor clamping negative/non-finite inputs to `0.0`.
    #[must_use]
    pub fn new(raw: f32) -> Self {
        if raw.is_finite() && raw > 0.0 {
            Self(raw)
        } else {
            Self::ZERO
        }
    }

    /// Raw milliseconds.
    #[must_use]
    pub const fn value(self) -> f32 {
        self.0
    }
}

impl Serialize for Millis {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}

impl<'de> Deserialize<'de> for Millis {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = f32::deserialize(deserializer)?;
        if !raw.is_finite() || raw < 0.0 {
            return Err(serde::de::Error::custom("millis must be finite and >= 0.0"));
        }
        Ok(Self(if raw == 0.0 { 0.0 } else { raw }))
    }
}

/// Non-zero OS process ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Pid(NonZeroU32);

impl Pid {
    /// Minimum valid process ID (`1`).
    pub const ONE: Self = Self(NonZeroU32::MIN);

    /// Wraps a raw `u32`, returning `None` for `0`.
    #[must_use]
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Raw numeric PID.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Validated non-empty host identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct HostId(String);

impl HostId {
    /// Default fallback host ID when no validated hostname is supplied.
    #[must_use]
    pub fn localhost() -> Self {
        Self(String::from("localhost"))
    }

    /// Validates and normalizes a host identifier.
    ///
    /// # Errors
    /// Returns [`DomainError::EmptyIdentifier`] when trimmed input is empty, or
    /// [`DomainError::InvalidIdentifier`] when it contains control characters.
    pub fn new(raw: impl Into<String>) -> Result<Self, DomainError> {
        let trimmed = raw.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyIdentifier { field: "host_id" });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(DomainError::InvalidIdentifier {
                field: "host_id",
                detail: "control characters are forbidden",
            });
        }
        Ok(Self(trimmed))
    }

    /// Borrowed host identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for HostId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Active telemetry lens shaping subsystem emphasis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Lens {
    #[default]
    General,
    Auto,
    Agents,
    MlCompute,
    Gaming,
    Server,
}

impl Lens {
    /// Human-readable sentence-case lens label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "Default",
            Self::Server => "Server",
            Self::Auto => "Auto",
            Self::Agents => "Development",
            Self::MlCompute => "Compute",
            Self::Gaming => "Gaming",
        }
    }
}

/// Overall system health state ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HealthState {
    Healthy,
    Notice,
    Pressured,
    Stalled,
}

impl HealthState {
    /// Human-readable status verdict.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::Notice => "Notice",
            Self::Pressured => "Pressured",
            Self::Stalled => "Stalled",
        }
    }
}

/// Semantic attention grouping for workloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AttentionBucket {
    Pressured,
    Active,
    Idle,
}

impl AttentionBucket {
    /// Sentence-case bucket heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pressured => "Pressured",
            Self::Active => "Active",
            Self::Idle => "Background",
        }
    }
}

/// Linux Pressure Stall Information (`some` optional for `full`-only files like `/proc/pressure/irq`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PsiMetric {
    pub some_avg10: Option<Percent>,
    pub some_avg60: Option<Percent>,
    pub some_avg300: Option<Percent>,
    pub full_avg10: Percent,
    pub full_avg60: Percent,
    pub full_avg300: Percent,
}

impl PsiMetric {
    /// Convenience constructor for tests and simulators.
    #[must_use]
    pub const fn new(some_avg10: Percent, full_avg10: Percent) -> Self {
        Self {
            some_avg10: Some(some_avg10),
            some_avg60: None,
            some_avg300: None,
            full_avg10,
            full_avg60: Percent::ZERO,
            full_avg300: Percent::ZERO,
        }
    }

    /// Returns `some_avg10` when present, or `full_avg10` for full-only PSI streams.
    #[must_use]
    pub fn primary_some(self) -> Percent {
        self.some_avg10.unwrap_or(self.full_avg10)
    }
}

/// Static and slow-changing host metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub id: HostId,
    pub os_name: String,
    pub hardware_summary: String,
    pub uptime_secs: u64,
    #[serde(default)]
    pub logical_cores: u32,
}

/// Aggregate and per-core CPU telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CpuMetrics {
    pub total_pct: Percent,
    pub per_core_pct: Vec<Percent>,
    pub temp_c: Option<Celsius>,
    pub power_w: Option<Watts>,
    pub psi: Option<PsiMetric>,
    pub irq_psi: Option<PsiMetric>,
    pub run_queue_len: u32,
}

/// Memory breakdown keeping capacity utilization separate from OS pressure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryMetrics {
    pub total: Bytes,
    pub available: Bytes,
    pub used_pct: Percent,
    pub active_anon: Bytes,
    pub cache: Bytes,
    pub swap_total: Bytes,
    pub swap_used: Bytes,
    pub compressed: Option<Bytes>,
    pub pageouts_per_sec: Option<u64>,
    pub pressure_pct: Percent,
    pub psi: Option<PsiMetric>,
    #[serde(default)]
    pub swap_in_pages_per_sec: Option<u64>,
    #[serde(default)]
    pub swap_out_pages_per_sec: Option<u64>,
    #[serde(default)]
    pub major_faults_per_sec: Option<u64>,
    #[serde(default)]
    pub oom_kills_delta: Option<u64>,
}

/// GPU / accelerator telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuMetrics {
    pub index: u32,
    pub name: String,
    pub busy_pct: Percent,
    pub vram_used: Bytes,
    pub vram_total: Bytes,
    pub power_w: Option<Watts>,
    pub temp_c: Option<Celsius>,
    pub junction_temp_c: Option<Celsius>,
    pub fan_rpm: Option<u32>,
    pub throttled: bool,
}

/// Block storage utilization, throughput, latency, queue depth, and PSI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageMetrics {
    pub read_bytes_per_sec: u64,
    pub write_bytes_per_sec: u64,
    pub busy_pct: Percent,
    pub await_ms: Millis,
    pub psi: Option<PsiMetric>,
    #[serde(default)]
    pub queue_depth: Option<NonNegF32>,
}

/// Cumulative/rate cgroup v2 workload telemetry capturing short-lived child processes accurately.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CgroupSample {
    pub path: Arc<str>,
    pub cpu_pct: NonNegF32,
    pub cpu_throttled_pct: Option<NonNegF32>,
    pub memory_current: Bytes,
    pub memory_peak: Option<Bytes>,
    pub memory_psi: Option<PsiMetric>,
    pub io_read_bytes_per_sec: u64,
    pub io_write_bytes_per_sec: u64,
    pub oom_kills_delta: u64,
    pub memory_high_events_delta: u64,
    pub memory_max_events_delta: u64,
    pub is_leaf: bool,
}

impl CgroupSample {
    /// Returns the last non-empty `/`-delimited cgroup name segment for compact display.
    #[must_use]
    pub fn short_name(&self) -> &str {
        self.path
            .rsplit('/')
            .find(|seg| !seg.is_empty())
            .unwrap_or(self.path.as_ref())
    }
}

/// Interval-delta network throughput, drops, and errors across physical NICs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMetrics {
    pub recv_bytes_per_sec: u64,
    pub send_bytes_per_sec: u64,
    pub drops_per_sec: u64,
    pub errs_per_sec: u64,
    #[serde(default)]
    pub evidence: Option<crate::network::NetworkEvidence>,
}

impl NetworkMetrics {
    #[must_use]
    pub fn peak_counter_rate(&self) -> u64 {
        self.drops_per_sec.max(self.errs_per_sec)
    }
}

/// Cross-platform frame pacing metrics for Gaming Lens (`PresentMon` on Windows, Vulkan/OpenGL layer on Linux, Metal/IOAccelerator on macOS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameMetrics {
    pub frametime_ms: Millis,
    pub gpu_busy_ms: Millis,
    pub one_pct_low_fps: NonNegF32,
    pub target_name: String,
}

/// Single OS process reading before tree rollup (uses `Arc<str>` for cheap ring-buffer sharing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSample {
    pub pid: Pid,
    pub ppid: u32,
    pub name: Arc<str>,
    pub cmdline: Arc<str>,
    pub cwd: Option<Arc<str>>,
    pub session_tag: Option<Arc<str>>,
    pub cpu_pct: NonNegF32,
    pub rss: Bytes,
    pub vram: Bytes,
    pub io_bytes_per_sec: u64,
}

/// Complete point-in-time system snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemSnapshot {
    pub timestamp_ms: u64,
    pub host: HostInfo,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub gpus: Vec<GpuMetrics>,
    pub storage: StorageMetrics,
    pub network: NetworkMetrics,
    pub frame: Option<FrameMetrics>,
    pub processes: Vec<ProcessSample>,
    pub collector_duration_us: u64,
    /// Number of low-priority processes omitted after client-side aged history compaction (not serialized on wire).
    #[serde(skip)]
    pub compacted_omitted_procs: u32,
    /// Active cgroup v2 workload counters (empty when unavailable or on non-Linux hosts).
    #[serde(default)]
    pub cgroups: Vec<CgroupSample>,
}

impl SystemSnapshot {
    /// Hosts can supply an aggregate CPU reading without individual processor counters.
    #[must_use]
    pub fn logical_core_count(&self) -> u32 {
        if self.host.logical_cores > 0 {
            self.host.logical_cores
        } else {
            u32::try_from(self.cpu.per_core_pct.len()).unwrap_or(0)
        }
    }
}

/// Formats bytes/sec throughput cleanly into at most 7 ASCII columns (`120M/s`, `99.9G/s`, `100G/s`, `1.0T/s`).
#[must_use]
pub fn format_rate(bytes_per_sec: u64) -> String {
    const BINARY_UNITS: &[(u64, &str, bool)] = &[
        (1_u64 << 10, "K", false),
        (1_u64 << 20, "M", false),
        (1_u64 << 30, "G", true),
        (1_u64 << 40, "T", true),
        (1_u64 << 50, "P", true),
        (1_u64 << 60, "E", true),
    ];
    if bytes_per_sec < 1_024 {
        return format!("{bytes_per_sec}B/s");
    }
    let val = u128::from(bytes_per_sec);
    for &(unit, suffix, allow_tenths) in BINARY_UNITS {
        let u = u128::from(unit);
        if allow_tenths {
            let tenths = (val * 10 + u / 2) / u;
            if tenths < 1_000 {
                return format!("{}.{}{suffix}/s", tenths / 10, tenths % 10);
            }
        }
        let whole = (val + u / 2) / u;
        if whole < 1_024 {
            return format!("{whole}{suffix}/s");
        }
    }
    String::from("16.0E/s")
}

/// Formats a per-second event count into at most 4 ASCII columns (`0`..`9999`, `10k`, `1.2M`).
#[must_use]
pub fn format_event_count(count: u64) -> String {
    const UNITS: &[(u64, &str)] = &[
        (1_000, "k"),
        (1_000_000, "M"),
        (1_000_000_000, "G"),
        (1_000_000_000_000, "T"),
        (1_000_000_000_000_000, "P"),
        (1_000_000_000_000_000_000, "E"),
    ];
    if count <= 9_999 {
        return count.to_string();
    }
    for &(scale, suffix) in UNITS {
        let tenth_unit = scale / 10;
        let tenths = count / tenth_unit + u64::from((count % tenth_unit) >= tenth_unit / 2);
        if tenths < 100 {
            return format!("{}.{}{suffix}", tenths / 10, tenths % 10);
        }
        let whole = count / scale + u64::from((count % scale) >= scale / 2);
        if whole < 1_000 {
            return format!("{whole}{suffix}");
        }
    }
    String::from("18E")
}

/// Formats seconds into concise uptime (`up 14d 03h`, `up 4h 22m`, `up 12m`).
#[must_use]
pub fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("up {days}d {hours:02}h")
    } else if hours > 0 {
        format!("up {hours}h {mins:02}m")
    } else {
        format!("up {mins}m")
    }
}
