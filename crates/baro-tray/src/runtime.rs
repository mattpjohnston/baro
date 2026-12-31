//! Lightweight scalar-only telemetry state and event dispatch for the `baro-tray` daemon helper.

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use baro_core::collector::Collector as _;
use baro_core::hosts::{HostRegistry, PeerOrigin, PeerStatus};
use baro_core::lens::evaluate;
use baro_core::presentation::power_label;
use baro_core::sim::{DEMO_HOSTS, SimCollector, SimScenario};
use baro_core::types::{HealthState, HostId, Lens, Percent, SystemSnapshot};
use barod::client::{
    LivePeerPlan, LiveSessionConfig, ManagerConfig, MultiHostManager, PeerUpdate,
    default_hosts_registry_path, load_host_registry,
};

use crate::launcher::GuiLauncher;
use crate::model::{
    TrayEvent, TrayMenuCommand, TrayPeerItem, TrayPeerState, TrayReadoutMode, TraySnapshot,
    build_tray_snapshot_from_peers,
};

const HOSTS_RELOAD_INTERVAL: Duration = Duration::from_secs(2);

/// Per-host scalar summary retained by `baro-tray` (no ring buffer or process lists).
#[derive(Debug, Clone, PartialEq)]
pub struct TrayPeerSlot {
    pub host_idx: usize,
    pub label: HostId,
    pub origin: PeerOrigin,
    pub status: PeerStatus,
    pub health: HealthState,
    pub cpu_pct: Option<Percent>,
    pub power_label: String,
}

impl TrayPeerSlot {
    fn from_snapshot_slot(
        host_idx: usize,
        label: HostId,
        origin: PeerOrigin,
        status: PeerStatus,
    ) -> Self {
        Self {
            host_idx,
            label,
            origin,
            status,
            health: HealthState::Healthy,
            cpu_pct: None,
            power_label: String::new(),
        }
    }

    fn apply_snapshot(&mut self, snap: &SystemSnapshot) {
        self.health = evaluate(snap, Lens::General).health;
        self.cpu_pct = Some(snap.cpu.total_pct);
        self.power_label = power_label(snap);
    }
}

impl TrayPeerState for TrayPeerSlot {
    fn tray_host_idx(&self) -> usize {
        self.host_idx
    }

    fn tray_label(&self) -> &str {
        self.label.as_str()
    }

    fn tray_origin(&self) -> &PeerOrigin {
        &self.origin
    }

    fn tray_health(&self) -> HealthState {
        self.health
    }

    fn tray_status(&self) -> &PeerStatus {
        &self.status
    }

    fn tray_cpu_pct(&self) -> Option<Percent> {
        self.cpu_pct
    }

    fn tray_power_label(&self) -> &str {
        &self.power_label
    }
}

/// Scalar tray runtime state deduplicating backend updates when nothing visible changed.
#[derive(Debug)]
pub struct TrayState {
    peers: Vec<TrayPeerSlot>,
    active_origin: PeerOrigin,
    readout_mode: TrayReadoutMode,
    hud_active: bool,
    dark_panel: bool,
    last_snapshot: Option<TraySnapshot>,
}

impl TrayState {
    /// Creates initial [`TrayState`] from peer slots and preferred active index.
    #[must_use]
    pub fn new(
        slots: Vec<(HostId, PeerOrigin, PeerStatus)>,
        active_idx: usize,
        readout_mode: TrayReadoutMode,
        dark_panel: bool,
    ) -> Self {
        let peers: Vec<TrayPeerSlot> = slots
            .into_iter()
            .enumerate()
            .map(|(idx, (label, origin, status))| {
                TrayPeerSlot::from_snapshot_slot(idx, label, origin, status)
            })
            .collect();
        let active_origin = peers
            .get(active_idx)
            .or_else(|| peers.first())
            .map_or(PeerOrigin::Local, |p| p.origin.clone());
        Self {
            peers,
            active_origin,
            readout_mode,
            hud_active: false,
            dark_panel,
            last_snapshot: None,
        }
    }

    /// Active peer index, falling back to `0` if the previously selected peer disappeared.
    #[must_use]
    pub fn active_idx(&self) -> usize {
        self.peers
            .iter()
            .position(|p| p.origin == self.active_origin)
            .unwrap_or(0)
    }

    /// Builds the [`TrayPeerItem`] representing the currently selected peer, if any.
    #[must_use]
    pub fn active_peer_item(&self) -> Option<TrayPeerItem> {
        let idx = self.active_idx();
        let peer = self.peers.get(idx)?;
        Some(TrayPeerItem {
            host_idx: idx,
            label: peer.label.as_str().to_owned(),
            origin: peer.origin.clone(),
            health: peer.health,
            status: peer.status.clone(),
            is_active: true,
        })
    }

    /// Updates HUD overlay status reflected in the tray menu.
    pub const fn set_hud_active(&mut self, hud_active: bool) {
        self.hud_active = hud_active;
    }

    /// Switches the menu bar readout mode.
    pub const fn set_readout_mode(&mut self, mode: TrayReadoutMode) {
        self.readout_mode = mode;
    }

    /// Selects a peer by stable [`PeerOrigin`].
    pub fn select_origin(&mut self, origin: &PeerOrigin) {
        if self.peers.iter().any(|p| &p.origin == origin) {
            self.active_origin = origin.clone();
        }
    }

    /// Selects a peer by positional index (used for legacy positional events).
    pub fn select_index(&mut self, idx: usize) {
        if let Some(peer) = self.peers.get(idx) {
            self.active_origin = peer.origin.clone();
        }
    }

    /// Applies one incoming [`PeerUpdate`], discarding history buffers after keeping the latest scalar state.
    pub fn apply_update(&mut self, update: PeerUpdate) {
        match update {
            PeerUpdate::Backfill {
                host_idx,
                frames,
                status,
            } => {
                if let Some(slot) = self.peers.get_mut(host_idx) {
                    slot.status = status;
                    if let Some(latest) = frames.last() {
                        slot.apply_snapshot(latest);
                    }
                }
            }
            PeerUpdate::Tick {
                host_idx,
                snapshot,
                status,
            } => {
                if let Some(slot) = self.peers.get_mut(host_idx) {
                    slot.status = status;
                    slot.apply_snapshot(&snapshot);
                }
            }
            PeerUpdate::Status { host_idx, status } => {
                if let Some(slot) = self.peers.get_mut(host_idx) {
                    slot.status = status;
                }
            }
            PeerUpdate::Provenance { .. } | PeerUpdate::StaleGap { .. } => {}
        }
    }

    /// Reconciles peer slots after reloading `hosts.json`, retaining scalar state for unchanged origins.
    pub fn reconcile_slots(&mut self, next_slots: Vec<(HostId, PeerOrigin, PeerStatus)>) {
        let mut prev = std::mem::take(&mut self.peers);
        let mut rebuilt = Vec::with_capacity(next_slots.len());
        for (idx, (label, origin, status)) in next_slots.into_iter().enumerate() {
            if let Some(pos) = prev.iter().position(|p| p.origin == origin) {
                let mut existing = prev.swap_remove(pos);
                existing.host_idx = idx;
                existing.label = label;
                rebuilt.push(existing);
            } else {
                rebuilt.push(TrayPeerSlot::from_snapshot_slot(idx, label, origin, status));
            }
        }
        self.peers = rebuilt;
        if !self.peers.iter().any(|p| p.origin == self.active_origin)
            && let Some(first) = self.peers.first()
        {
            self.active_origin = first.origin.clone();
        }
    }

    /// Builds a fresh [`TraySnapshot`] unconditionally (for initial registration).
    #[must_use]
    pub fn build_snapshot(&mut self) -> TraySnapshot {
        let snap = build_tray_snapshot_from_peers(
            &self.peers,
            self.active_idx(),
            self.readout_mode,
            self.hud_active,
            self.dark_panel,
        )
        .with_helper_mode(true);
        self.last_snapshot = Some(snap.clone());
        snap
    }

    /// Returns a new [`TraySnapshot`] only when visible tray fields changed since the last push.
    #[must_use]
    pub fn take_changed_snapshot(&mut self) -> Option<TraySnapshot> {
        let next = build_tray_snapshot_from_peers(
            &self.peers,
            self.active_idx(),
            self.readout_mode,
            self.hud_active,
            self.dark_panel,
        )
        .with_helper_mode(true);
        if self.last_snapshot.as_ref() == Some(&next) {
            return None;
        }
        self.last_snapshot = Some(next.clone());
        Some(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HostsFileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl HostsFileStamp {
    fn read(path: &PathBuf) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// Slot tuple describing a monitored peer before its telemetry worker starts.
pub type TraySlotSpec = (HostId, PeerOrigin, PeerStatus);

/// Result of preparing a telemetry source along with its initial peer slots and active index.
pub type TrayPreparedInit = (PreparedTelemetry, Vec<TraySlotSpec>, usize);

/// Validated telemetry source whose background threads and daemon autostart have not started yet.
#[derive(Debug)]
pub struct PreparedTelemetry(PreparedTelemetryInner);

#[derive(Debug)]
enum PreparedTelemetryInner {
    Live {
        plan: LivePeerPlan,
        session: LiveSessionConfig,
        hosts_path: PathBuf,
        last_hosts_stamp: Option<HostsFileStamp>,
    },
    DemoSingle {
        sim: SimCollector,
        tick_ms: u64,
    },
    DemoMulti {
        hosts: Vec<SimCollector>,
        tick_ms: u64,
    },
}

impl PreparedTelemetry {
    /// Validates `hosts.json` and builds a live peer plan without spawning workers or autostarting `barod`.
    ///
    /// # Errors
    /// Returns an error string if the hosts registry or live peer plan is invalid.
    pub fn prepare_live(
        host: Option<&str>,
        peers: &[String],
        autostart: bool,
        tick_ms: u64,
    ) -> Result<TrayPreparedInit, String> {
        let hosts_path = default_hosts_registry_path();
        let registry = load_host_registry(&hosts_path).map_err(|err| err.to_string())?;
        let stamp = HostsFileStamp::read(&hosts_path);
        let session =
            LiveSessionConfig::new(host.map(str::to_owned), peers.to_vec(), autostart, tick_ms);
        let launch = registry.launch_registry(host, peers);
        let plan = session.build_initial_plan(&launch)?;
        let slots: Vec<TraySlotSpec> = plan
            .initial_slots
            .iter()
            .zip(plan.origins.iter())
            .map(|((label, status), origin)| (label.clone(), origin.clone(), status.clone()))
            .collect();
        let active_idx = plan.active_idx;
        Ok((
            Self(PreparedTelemetryInner::Live {
                plan,
                session,
                hosts_path,
                last_hosts_stamp: stamp,
            }),
            slots,
            active_idx,
        ))
    }

    /// Prepares a deterministic single-host demo simulator.
    #[must_use]
    pub fn prepare_demo_single(scenario: SimScenario, tick_ms: u64) -> TrayPreparedInit {
        let mut sim = SimCollector::with_scenario(7, scenario);
        let _ = sim.preseed_history(1);
        let label = HostId::new(scenario.host_name()).unwrap_or_else(|_| HostId::localhost());
        (
            Self(PreparedTelemetryInner::DemoSingle {
                sim,
                tick_ms: tick_ms.max(100),
            }),
            vec![(label, PeerOrigin::Local, PeerStatus::Local)],
            0,
        )
    }

    /// Prepares deterministic multi-host demo simulators (`mbp-m4`, `linux-ml`, `win-gaming`).
    ///
    /// # Errors
    /// Returns an error string if `host` is not a known demo alias.
    pub fn prepare_demo_multi(
        host: Option<&str>,
        tick_ms: u64,
    ) -> Result<TrayPreparedInit, String> {
        let active_idx = baro_core::sim::demo_host_index(host)?;
        let mut hosts = Vec::with_capacity(DEMO_HOSTS.len());
        let mut slots = Vec::with_capacity(DEMO_HOSTS.len());
        for (idx, (scenario, seed)) in DEMO_HOSTS.iter().copied().enumerate() {
            let mut sim = SimCollector::with_scenario(seed, scenario);
            let _ = sim.preseed_history(1);
            let label = if idx == active_idx
                && let Some(target) = host
            {
                HostId::new(target.to_owned()).map_err(|err| err.to_string())?
            } else {
                HostId::new(scenario.host_name()).map_err(|err| err.to_string())?
            };
            let origin = if idx == 0 {
                PeerOrigin::Local
            } else {
                PeerOrigin::Registry {
                    key: HostId::new(scenario.host_name()).map_err(|err| err.to_string())?,
                }
            };
            hosts.push(sim);
            slots.push((label, origin, PeerStatus::Local));
        }
        Ok((
            Self(PreparedTelemetryInner::DemoMulti {
                hosts,
                tick_ms: tick_ms.max(100),
            }),
            slots,
            active_idx,
        ))
    }

    /// Starts background telemetry workers (or arms demo simulators) after tray registration succeeds.
    #[must_use]
    pub fn start(self) -> TrayTelemetrySource {
        let inner = match self.0 {
            PreparedTelemetryInner::Live {
                plan,
                session,
                hosts_path,
                last_hosts_stamp,
            } => {
                let manager = Box::new(MultiHostManager::start_plan_with_config(
                    &plan,
                    ManagerConfig {
                        latest_only: true,
                        ..ManagerConfig::from_env()
                    },
                ));
                TrayTelemetrySourceInner::Live {
                    manager,
                    session,
                    hosts_path,
                    last_hosts_stamp,
                    last_hosts_check: Instant::now(),
                }
            }
            PreparedTelemetryInner::DemoSingle { sim, tick_ms } => {
                TrayTelemetrySourceInner::DemoSingle {
                    sim,
                    tick_ms,
                    last_tick: Instant::now()
                        .checked_sub(Duration::from_millis(tick_ms))
                        .unwrap_or_else(Instant::now),
                }
            }
            PreparedTelemetryInner::DemoMulti { hosts, tick_ms } => {
                TrayTelemetrySourceInner::DemoMulti {
                    hosts,
                    tick_ms,
                    last_tick: Instant::now()
                        .checked_sub(Duration::from_millis(tick_ms))
                        .unwrap_or_else(Instant::now),
                }
            }
        };
        TrayTelemetrySource(inner)
    }
}

/// Telemetry feed backing `baro-tray` (O(1) live daemon streams or offline demo simulators).
#[derive(Debug)]
pub struct TrayTelemetrySource(TrayTelemetrySourceInner);

#[derive(Debug)]
enum TrayTelemetrySourceInner {
    Live {
        manager: Box<MultiHostManager>,
        session: LiveSessionConfig,
        hosts_path: PathBuf,
        last_hosts_stamp: Option<HostsFileStamp>,
        last_hosts_check: Instant,
    },
    DemoSingle {
        sim: SimCollector,
        tick_ms: u64,
        last_tick: Instant,
    },
    DemoMulti {
        hosts: Vec<SimCollector>,
        tick_ms: u64,
        last_tick: Instant,
    },
}

impl TrayTelemetrySource {
    /// Polls incoming telemetry updates and reconciles `hosts.json` changes without blocking.
    pub fn poll(&mut self, state: &mut TrayState) {
        match &mut self.0 {
            TrayTelemetrySourceInner::Live {
                manager,
                session,
                hosts_path,
                last_hosts_stamp,
                last_hosts_check,
            } => {
                let _ = manager.retry_dead_workers();
                for upd in manager.drain_updates() {
                    state.apply_update(upd);
                }
                if last_hosts_check.elapsed() >= HOSTS_RELOAD_INTERVAL {
                    *last_hosts_check = Instant::now();
                    let next_stamp = HostsFileStamp::read(hosts_path);
                    if next_stamp != *last_hosts_stamp {
                        *last_hosts_stamp = next_stamp;
                        let registry = match load_host_registry(hosts_path) {
                            Ok(reg) => reg,
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                HostRegistry::default()
                            }
                            Err(_) => return,
                        };
                        if let Ok(plan) = session.rebuild_plan_for_reload(&registry) {
                            let slots: Vec<(HostId, PeerOrigin, PeerStatus)> = plan
                                .initial_slots
                                .iter()
                                .zip(plan.origins.iter())
                                .map(|((label, status), origin)| {
                                    (label.clone(), origin.clone(), status.clone())
                                })
                                .collect();
                            manager.reconcile_peers_with_origins(plan.specs, plan.origins);
                            state.reconcile_slots(slots);
                        }
                    }
                }
            }
            TrayTelemetrySourceInner::DemoSingle {
                sim,
                tick_ms,
                last_tick,
            } => {
                if last_tick.elapsed() >= Duration::from_millis(*tick_ms) {
                    *last_tick = Instant::now();
                    if let Ok(snap) = sim.collect() {
                        state.apply_update(PeerUpdate::Tick {
                            host_idx: 0,
                            snapshot: Box::new(snap),
                            status: PeerStatus::Local,
                        });
                    }
                }
            }
            TrayTelemetrySourceInner::DemoMulti {
                hosts,
                tick_ms,
                last_tick,
            } => {
                if last_tick.elapsed() >= Duration::from_millis(*tick_ms) {
                    *last_tick = Instant::now();
                    for (host_idx, sim) in hosts.iter_mut().enumerate() {
                        if let Ok(snap) = sim.collect() {
                            state.apply_update(PeerUpdate::Tick {
                                host_idx,
                                snapshot: Box::new(snap),
                                status: PeerStatus::Local,
                            });
                        }
                    }
                }
            }
        }
    }

    /// Signals background peer workers to stop immediately before process exit.
    pub fn signal_shutdown(&self) {
        if let TrayTelemetrySourceInner::Live { manager, .. } = &self.0 {
            manager.signal_shutdown();
        }
    }
}

/// Processes one [`TrayEvent`], returning `false` when the user selected Quit.
pub fn handle_tray_event(
    state: &mut TrayState,
    launcher: &mut GuiLauncher,
    event: TrayEvent,
) -> bool {
    let active_peer = state.active_peer_item();
    match event {
        TrayEvent::ToggleQuickGlance(_)
        | TrayEvent::MenuAction(
            TrayMenuCommand::OpenMainWindow | TrayMenuCommand::ToggleQuickGlance,
        ) => {
            if let Err(err) = launcher.launch_main(active_peer.as_ref()) {
                let _ = writeln!(std::io::stderr().lock(), "baro-tray: {err}");
            }
        }
        TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay) => {
            if let Err(err) = launcher.toggle_hud(active_peer.as_ref()) {
                let _ = writeln!(std::io::stderr().lock(), "baro-tray: {err}");
            }
        }
        TrayEvent::SelectHost(origin) => {
            state.select_origin(&origin);
            launcher.select_host(&origin);
        }
        TrayEvent::MenuAction(TrayMenuCommand::SelectHost(idx)) => {
            state.select_index(idx);
            if let Some(peer) = state.active_peer_item() {
                launcher.select_host(&peer.origin);
            }
        }
        TrayEvent::MenuAction(TrayMenuCommand::SetReadoutMode(mode)) => {
            state.set_readout_mode(mode);
        }
        TrayEvent::MenuAction(TrayMenuCommand::Quit) => {
            launcher.stop_child_gracefully();
            state.set_hud_active(false);
            return false;
        }
    }
    state.set_hud_active(launcher.hud_active());
    true
}

#[cfg(test)]
mod tests {
    use baro_core::collector::Collector as _;
    use baro_core::hosts::{PeerOrigin, PeerStatus};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::HostId;
    use barod::client::PeerUpdate;

    use super::{PreparedTelemetry, TrayState};
    use crate::model::TrayReadoutMode;

    #[test]
    fn tray_state_deduplicates_unchanged_snapshots_and_reconciles_origins() {
        let alpha = PeerOrigin::Registry {
            key: HostId::new("alpha").expect("alpha"),
        };
        let mut state = TrayState::new(
            vec![
                (
                    HostId::new("local").expect("local"),
                    PeerOrigin::Local,
                    PeerStatus::Local,
                ),
                (
                    HostId::new("alpha").expect("alpha"),
                    alpha.clone(),
                    PeerStatus::Connecting,
                ),
            ],
            0,
            TrayReadoutMode::Off,
            true,
        );
        let _ = state.build_snapshot();
        assert!(state.take_changed_snapshot().is_none());

        state.select_origin(&alpha);
        assert_eq!(state.active_idx(), 1);
        assert!(state.take_changed_snapshot().is_some());
        assert!(state.take_changed_snapshot().is_none());

        let mut sim = SimCollector::with_scenario(1, SimScenario::MlDataloader);
        let snap = sim.collect().expect("sim sample");
        state.apply_update(PeerUpdate::Tick {
            host_idx: 1,
            snapshot: Box::new(snap),
            status: PeerStatus::Connected {
                rtt_ms: Some(2),
                transport: String::from("tcp"),
            },
        });
        assert!(state.take_changed_snapshot().is_some());

        // Removing the selected origin falls back safely to index 0.
        state.reconcile_slots(vec![(
            HostId::new("local").expect("local"),
            PeerOrigin::Local,
            PeerStatus::Local,
        )]);
        assert_eq!(state.active_idx(), 0);
        assert!(state.take_changed_snapshot().is_some());
    }

    #[test]
    fn demo_single_source_populates_scalar_cpu_readout() {
        let (prepared, slots, active_idx) =
            PreparedTelemetry::prepare_demo_single(SimScenario::MlDataloader, 100);
        let mut source = prepared.start();
        let mut state = TrayState::new(slots, active_idx, TrayReadoutMode::CpuPercent, true);
        source.poll(&mut state);
        let snap = state.build_snapshot();
        assert_ne!(snap.menu_bar_title, "--");
        assert!(snap.menu_bar_title.ends_with('%'));
    }
}
