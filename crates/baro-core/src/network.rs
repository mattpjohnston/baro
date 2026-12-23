use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::{HealthState, Percent};

const MIN_PACKETS_PER_SEC: u64 = 100;
const MIN_AFFECTED_PER_SEC: u64 = 5;
const WARNING_PCT: f32 = 2.0;
const RECOVERY_PCT: f32 = 0.5;
const ASSESSMENT_MS: u64 = 1_000;
const CONFIRM_MS: u64 = 3_000;
const CONFIRM_INTERVALS: u32 = 3;
const INTERVAL_JITTER_MS: u64 = 250;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum InterfaceKind {
    Ethernet,
    Wireless,
    Physical,
    #[default]
    Unknown,
}

impl InterfaceKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ethernet => "Ethernet",
            Self::Wireless => "Wi-Fi",
            Self::Physical => "Physical",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Direction {
    Receive,
    Transmit,
}

impl Direction {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Receive => "Rx",
            Self::Transmit => "Tx",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceInterval {
    pub interface: String,
    pub kind: InterfaceKind,
    pub direction: Direction,
    pub packets: u64,
    pub drops: u64,
    pub errors: u64,
}

impl InterfaceInterval {
    #[must_use]
    pub fn affected(&self) -> u64 {
        // The counters can overlap, so avoid counting either event twice.
        self.drops.max(self.errors)
    }

    #[must_use]
    pub fn affected_pct(&self) -> Option<Percent> {
        let total = self.packets.saturating_add(self.affected());
        (total > 0).then(|| Percent::new(100.0 * self.affected() as f32 / total as f32))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkEvidence {
    pub interval: InterfaceInterval,
    pub interval_ms: u64,
    #[serde(default)]
    pub age_ms: u64,
    pub sustained_ms: u64,
    pub health: HealthState,
    pub recovering: bool,
}

impl NetworkEvidence {
    #[must_use]
    pub fn detail(&self) -> String {
        self.format_detail(&self.interval.interface)
    }

    /// Privacy-safe network diagnostic text omitting the raw OS interface name (which can embed a MAC address).
    #[must_use]
    pub fn redacted_detail(&self) -> String {
        self.format_detail("Network")
    }

    fn format_detail(&self, subject: &str) -> String {
        let interval = &self.interval;
        let pct = interval.affected_pct().map_or_else(
            || String::from("ratio unavailable"),
            |p| format!("{:.1}% counter fraction", p.value()),
        );
        format!(
            "{} {} {} {}{}, {} link, {} drops, {} errors / {} packets in {:.1}s",
            subject,
            interval.direction.label(),
            pct,
            if self.recovering {
                String::from("warning held")
            } else if self.sustained_ms == 0 {
                String::from("observed")
            } else {
                format!("{:.1}s sustained", self.sustained_ms as f64 / 1_000.0)
            },
            if self.age_ms > 0 {
                format!(" ({}ms ago)", self.age_ms)
            } else {
                String::new()
            },
            interval.kind.label(),
            interval.drops,
            interval.errors,
            interval.packets,
            self.interval_ms as f64 / 1_000.0,
        )
    }
}

#[derive(Debug, Default)]
struct Streak {
    duration_ms: u64,
    intervals: u32,
}

impl Streak {
    fn advance(&mut self, dt_ms: u64) {
        self.duration_ms = self.duration_ms.saturating_add(dt_ms);
        self.intervals = self.intervals.saturating_add(1);
    }

    const fn confirmed(&self) -> bool {
        self.duration_ms >= CONFIRM_MS && self.intervals >= CONFIRM_INTERVALS
    }
}

#[derive(Debug)]
struct Observation {
    interval: InterfaceInterval,
    duration_ms: u64,
}

impl Observation {
    fn append(&mut self, next: &Self) {
        self.duration_ms = self.duration_ms.saturating_add(next.duration_ms);
        self.interval.packets = self.interval.packets.saturating_add(next.interval.packets);
        self.interval.drops = self.interval.drops.saturating_add(next.interval.drops);
        self.interval.errors = self.interval.errors.saturating_add(next.interval.errors);
    }

    fn evidence(&self, pressure: bool, sustained_ms: u64) -> NetworkEvidence {
        let health = if pressure {
            HealthState::Pressured
        } else if self.interval.affected() > 0 {
            HealthState::Notice
        } else {
            HealthState::Healthy
        };
        NetworkEvidence {
            interval: self.interval.clone(),
            interval_ms: self.duration_ms,
            age_ms: 0,
            sustained_ms,
            health,
            recovering: pressure && sustained_ms == 0,
        }
    }
}

#[derive(Debug, Default)]
struct LinkState {
    pressure: bool,
    warning: Streak,
    recovery: Streak,
    pending: Option<Observation>,
    last_warning: Option<NetworkEvidence>,
}

impl LinkState {
    fn observe(
        &mut self,
        interval: InterfaceInterval,
        dt_ms: u64,
        continuous: bool,
    ) -> NetworkEvidence {
        let current = Observation {
            interval,
            duration_ms: dt_ms,
        };
        if current.interval.kind == InterfaceKind::Unknown || !continuous {
            *self = Self::default();
            return current.evidence(false, 0);
        }
        let observation = if let Some(mut pending) = self.pending.take() {
            pending.append(&current);
            pending
        } else {
            current
        };
        if observation.duration_ms < ASSESSMENT_MS {
            let evidence = self.last_warning.as_ref().map_or_else(
                || observation.evidence(false, 0),
                |previous| {
                    let mut previous = previous.clone();
                    previous.age_ms = observation.duration_ms;
                    previous
                },
            );
            self.pending = Some(observation);
            return evidence;
        }
        self.assess(&observation);
        let evidence = observation.evidence(self.pressure, self.warning.duration_ms);
        self.last_warning = (evidence.health != HealthState::Healthy).then(|| evidence.clone());
        evidence
    }

    fn assess(&mut self, observation: &Observation) {
        let interval = &observation.interval;
        let dt_ms = observation.duration_ms;
        let pct = interval.affected_pct().map_or(0.0, Percent::value);
        let enough_packets = meets_rate(
            interval.packets.saturating_add(interval.affected()),
            MIN_PACKETS_PER_SEC,
            dt_ms,
        );
        let enough_affected = meets_rate(interval.affected(), MIN_AFFECTED_PER_SEC, dt_ms);
        let high = enough_packets && enough_affected && pct >= WARNING_PCT;
        if high {
            self.warning.advance(dt_ms);
            self.recovery = Streak::default();
            self.pressure |= self.warning.confirmed();
        } else {
            self.warning = Streak::default();
            if self.pressure && (pct <= RECOVERY_PCT || !enough_packets || !enough_affected) {
                self.recovery.advance(dt_ms);
                if self.recovery.confirmed() {
                    self.pressure = false;
                    self.recovery = Streak::default();
                }
            } else {
                self.recovery = Streak::default();
            }
        }
    }
}

fn meets_rate(count: u64, per_sec: u64, dt_ms: u64) -> bool {
    u128::from(count) * 1_000 >= u128::from(per_sec) * u128::from(dt_ms)
}

#[derive(Debug, Default)]
pub struct NetworkTracker {
    links: BTreeMap<(String, Direction, InterfaceKind), LinkState>,
    previous_interval_ms: Option<u64>,
}

impl NetworkTracker {
    #[must_use]
    pub fn observe(
        &mut self,
        intervals: impl IntoIterator<Item = InterfaceInterval>,
        dt_ms: u64,
    ) -> Option<NetworkEvidence> {
        let continuous = dt_ms > 0
            && self.previous_interval_ms.is_none_or(|previous| {
                dt_ms
                    <= previous
                        .saturating_mul(2)
                        .saturating_add(INTERVAL_JITTER_MS)
            });
        let mut strongest: Option<NetworkEvidence> = None;
        let mut next = BTreeMap::new();
        for interval in intervals {
            let key = (
                interval.interface.clone(),
                interval.direction,
                interval.kind,
            );
            let mut state = self.links.remove(&key).unwrap_or_default();
            let candidate = state.observe(interval, dt_ms, continuous);
            if strongest
                .as_ref()
                .is_none_or(|prev| evidence_key(&candidate) > evidence_key(prev))
            {
                strongest = Some(candidate);
            }
            next.insert(key, state);
        }
        self.previous_interval_ms = (dt_ms > 0 && !next.is_empty()).then_some(dt_ms);
        self.links = next;
        strongest
    }
}

fn evidence_key(
    evidence: &NetworkEvidence,
) -> (HealthState, bool, bool, u32, u64, &str, Direction) {
    (
        evidence.health,
        !evidence.recovering,
        evidence.age_ms == 0,
        evidence
            .interval
            .affected_pct()
            .map_or(0, |p| (p.value() * 100.0) as u32),
        evidence.interval.affected(),
        &evidence.interval.interface,
        evidence.interval.direction,
    )
}
