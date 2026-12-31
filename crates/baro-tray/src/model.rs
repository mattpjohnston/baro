//! Cross-platform tray state model, monotonic menu registry, event queue, and RGBA icon renderer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use baro_core::hosts::{PeerOrigin, PeerStatus};
use baro_core::theme::Rgb;
use baro_core::types::{HealthState, Percent};

const HOST_MENU_ID_BASE: u32 = 100;
const HOST_MENU_ID_MAX: u32 = 0x3FFF_FFFF;
const MAX_HOST_MENU_ITEMS: usize = 128;

/// Returns `true` when `id` lies within the monotonic host menu item ID range.
#[must_use]
pub const fn is_host_menu_id(id: u32) -> bool {
    id >= HOST_MENU_ID_BASE && id <= HOST_MENU_ID_MAX
}

/// Minimal per-peer view required to construct a [`TraySnapshot`] and derive [`TrayHealthBadge`].
pub trait TrayPeerState {
    fn tray_host_idx(&self) -> usize;
    fn tray_label(&self) -> &str;
    fn tray_origin(&self) -> &PeerOrigin;
    fn tray_health(&self) -> HealthState;
    fn tray_status(&self) -> &PeerStatus;
    fn tray_cpu_pct(&self) -> Option<Percent>;
    fn tray_power_label(&self) -> &str;
}

/// Overall health summary surfaced by the native menu bar / system tray indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrayHealthBadge {
    #[default]
    Healthy,
    Pressured,
    Stalled,
}

impl TrayHealthBadge {
    /// Derives the worst peer health state across all monitored hosts.
    #[must_use]
    pub fn from_peers<P: TrayPeerState>(peers: &[P]) -> Self {
        let mut badge = Self::Healthy;
        for peer in peers {
            if peer.tray_health() == HealthState::Stalled {
                return Self::Stalled;
            }
            if peer.tray_health() == HealthState::Pressured
                || matches!(peer.tray_status(), PeerStatus::Reconnecting { .. })
            {
                badge = Self::Pressured;
            }
        }
        badge
    }

    /// Human-readable status string shown in tooltips and accessible labels.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::Pressured => "Pressured",
            Self::Stalled => "Stalled",
        }
    }
}

/// Optional compact metric readout displayed next to the tray icon (chiefly on macOS Menu Bar).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum TrayReadoutMode {
    #[default]
    Off,
    #[value(name = "cpu")]
    CpuPercent,
    #[value(name = "power")]
    PowerWatts,
}

impl TrayReadoutMode {
    /// Cycles through `Off -> CpuPercent -> PowerWatts -> Off`.
    #[must_use]
    pub const fn cycle(self) -> Self {
        match self {
            Self::Off => Self::CpuPercent,
            Self::CpuPercent => Self::PowerWatts,
            Self::PowerWatts => Self::Off,
        }
    }

    /// Sentence-case label describing this menu bar readout mode.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::CpuPercent => "CPU %",
            Self::PowerWatts => "Power W",
        }
    }
}

/// Screen-space logical anchor point reported when clicking the tray icon (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrayAnchorPoint {
    pub x: f32,
    pub y: f32,
    pub display_id: Option<u64>,
}

impl TrayAnchorPoint {
    /// Constructs a logical screen anchor without an explicit OS display ID override.
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self {
            x,
            y,
            display_id: None,
        }
    }
}

/// Command triggered from the native tray context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenuCommand {
    OpenMainWindow,
    ToggleQuickGlance,
    ToggleHudOverlay,
    SelectHost(usize),
    SetReadoutMode(TrayReadoutMode),
    Quit,
}

/// Encodes a [`TrayMenuCommand`] into a bijective positive menu item ID.
#[must_use]
pub const fn command_to_id(cmd: TrayMenuCommand) -> u32 {
    match cmd {
        TrayMenuCommand::OpenMainWindow => 1,
        TrayMenuCommand::ToggleQuickGlance => 2,
        TrayMenuCommand::ToggleHudOverlay => 3,
        TrayMenuCommand::Quit => 4,
        TrayMenuCommand::SetReadoutMode(TrayReadoutMode::Off) => 10,
        TrayMenuCommand::SetReadoutMode(TrayReadoutMode::CpuPercent) => 11,
        TrayMenuCommand::SetReadoutMode(TrayReadoutMode::PowerWatts) => 12,
        TrayMenuCommand::SelectHost(idx) => {
            if idx < MAX_HOST_MENU_ITEMS {
                HOST_MENU_ID_BASE + idx as u32
            } else {
                0
            }
        }
    }
}

/// Decodes a native menu item ID back into a [`TrayMenuCommand`].
#[must_use]
pub const fn id_to_command(id: u32) -> Option<TrayMenuCommand> {
    match id {
        1 => Some(TrayMenuCommand::OpenMainWindow),
        2 => Some(TrayMenuCommand::ToggleQuickGlance),
        3 => Some(TrayMenuCommand::ToggleHudOverlay),
        4 => Some(TrayMenuCommand::Quit),
        10 => Some(TrayMenuCommand::SetReadoutMode(TrayReadoutMode::Off)),
        11 => Some(TrayMenuCommand::SetReadoutMode(TrayReadoutMode::CpuPercent)),
        12 => Some(TrayMenuCommand::SetReadoutMode(TrayReadoutMode::PowerWatts)),
        _ => {
            if id >= HOST_MENU_ID_BASE {
                let offset = (id - HOST_MENU_ID_BASE) as usize;
                if offset < MAX_HOST_MENU_ITEMS {
                    return Some(TrayMenuCommand::SelectHost(offset));
                }
            }
            None
        }
    }
}

/// Native context menu entry generated from a [`TraySnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuItem {
    Separator,
    Action {
        id: u32,
        label: String,
        checked: bool,
    },
}

/// Peer host entry displayed in the tray context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayPeerItem {
    pub host_idx: usize,
    pub label: String,
    pub origin: PeerOrigin,
    pub health: HealthState,
    pub status: PeerStatus,
    pub is_active: bool,
}

/// Immutable tray indicator state pushed to OS-native tray backends when anything visible changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraySnapshot {
    pub badge: TrayHealthBadge,
    pub readout_mode: TrayReadoutMode,
    pub menu_bar_title: String,
    pub tooltip: String,
    pub hud_active: bool,
    pub dark_panel: bool,
    /// When `true` (standalone `baro-tray` helper), omit GPU-only `Quick-Glance` from the menu.
    pub helper_mode: bool,
    pub peers: Vec<TrayPeerItem>,
}

impl TraySnapshot {
    /// Marks whether this snapshot originates from the standalone non-GPU `baro-tray` helper.
    #[must_use]
    pub const fn with_helper_mode(mut self, helper_mode: bool) -> Self {
        self.helper_mode = helper_mode;
        self
    }
}

/// Builds a compact [`TraySnapshot`] from any slice of [`TrayPeerState`] entries.
#[must_use]
pub fn build_tray_snapshot_from_peers<P: TrayPeerState>(
    peers: &[P],
    active_idx: usize,
    readout_mode: TrayReadoutMode,
    hud_active: bool,
    dark_panel: bool,
) -> TraySnapshot {
    let badge = TrayHealthBadge::from_peers(peers);
    let active_peer = peers.get(active_idx);
    let active_label = active_peer.map_or("localhost", TrayPeerState::tray_label);
    let menu_bar_title = format_menu_bar_title(readout_mode, active_peer);
    let status = active_peer.map_or("Waiting", |peer| {
        peer_menu_status_suffix(peer.tray_status(), peer.tray_health())
    });
    let tooltip = format!("Baro · {active_label} · {status}");

    let items = peers
        .iter()
        .take(MAX_HOST_MENU_ITEMS)
        .map(|peer| TrayPeerItem {
            host_idx: peer.tray_host_idx(),
            label: String::from(peer.tray_label()),
            origin: peer.tray_origin().clone(),
            health: peer.tray_health(),
            status: peer.tray_status().clone(),
            is_active: peer.tray_host_idx() == active_idx,
        })
        .collect();

    TraySnapshot {
        badge,
        readout_mode,
        menu_bar_title,
        tooltip,
        hud_active,
        dark_panel,
        helper_mode: false,
        peers: items,
    }
}

fn format_menu_bar_title<P: TrayPeerState>(mode: TrayReadoutMode, active: Option<&P>) -> String {
    match mode {
        TrayReadoutMode::Off => String::new(),
        TrayReadoutMode::CpuPercent => active
            .and_then(TrayPeerState::tray_cpu_pct)
            .map_or_else(|| String::from("--"), |pct| format!("{:.0}%", pct.value())),
        TrayReadoutMode::PowerWatts => active
            .filter(|peer| !peer.tray_power_label().is_empty())
            .map_or_else(
                || String::from("--"),
                |peer| peer.tray_power_label().to_owned(),
            ),
    }
}

fn peer_menu_status_suffix(status: &PeerStatus, health: HealthState) -> &'static str {
    match status {
        PeerStatus::Connecting => "Connecting",
        PeerStatus::Reconnecting { .. } => "Reconnecting",
        PeerStatus::Local | PeerStatus::LocalFallback { .. } | PeerStatus::Connected { .. } => {
            health.label()
        }
    }
}

fn build_tray_menu_with_ids(
    snapshot: &TraySnapshot,
    mut host_id: impl FnMut(&TrayPeerItem) -> Option<u32>,
) -> Vec<TrayMenuItem> {
    let mut items = Vec::with_capacity(snapshot.peers.len() + 10);
    items.push(TrayMenuItem::Action {
        id: command_to_id(TrayMenuCommand::OpenMainWindow),
        label: String::from("Open Baro"),
        checked: false,
    });
    if !snapshot.helper_mode {
        items.push(TrayMenuItem::Action {
            id: command_to_id(TrayMenuCommand::ToggleQuickGlance),
            label: String::from("Quick-Glance"),
            checked: false,
        });
    }
    items.push(TrayMenuItem::Action {
        id: command_to_id(TrayMenuCommand::ToggleHudOverlay),
        label: if snapshot.hud_active {
            String::from("Hide HUD Overlay")
        } else {
            String::from("Show HUD Overlay")
        },
        checked: snapshot.hud_active,
    });

    if !snapshot.peers.is_empty() {
        items.push(TrayMenuItem::Separator);
        for peer in snapshot.peers.iter().take(MAX_HOST_MENU_ITEMS) {
            let Some(id) = host_id(peer) else {
                continue;
            };
            if id == 0 {
                continue;
            }
            let suffix = peer_menu_status_suffix(&peer.status, peer.health);
            items.push(TrayMenuItem::Action {
                id,
                label: format!("{} ({suffix})", peer.label),
                checked: peer.is_active,
            });
        }
    }

    items.push(TrayMenuItem::Separator);
    for mode in [
        TrayReadoutMode::Off,
        TrayReadoutMode::CpuPercent,
        TrayReadoutMode::PowerWatts,
    ] {
        items.push(TrayMenuItem::Action {
            id: command_to_id(TrayMenuCommand::SetReadoutMode(mode)),
            label: format!("Menu Bar: {}", mode.label()),
            checked: snapshot.readout_mode == mode,
        });
    }

    items.push(TrayMenuItem::Separator);
    items.push(TrayMenuItem::Action {
        id: command_to_id(TrayMenuCommand::Quit),
        label: String::from("Quit Baro"),
        checked: false,
    });
    items
}

/// Builds the cross-platform tray context menu items for `snapshot` using static positional host IDs.
#[must_use]
pub fn build_tray_menu(snapshot: &TraySnapshot) -> Vec<TrayMenuItem> {
    build_tray_menu_with_ids(snapshot, |peer| {
        let id = command_to_id(TrayMenuCommand::SelectHost(peer.host_idx));
        (id != 0).then_some(id)
    })
}

/// Event emitted by an OS tray backend onto the owning UI or helper event loop.
#[derive(Debug, Clone, PartialEq)]
pub enum TrayEvent {
    ToggleQuickGlance(Option<TrayAnchorPoint>),
    MenuAction(TrayMenuCommand),
    /// Host selection resolved directly against a stable [`PeerOrigin`] menu ID.
    SelectHost(PeerOrigin),
}

/// Stateful tray menu ID registry assigning monotonic, never-reused `u32` IDs per [`PeerOrigin`].
///
/// Existing [`PeerOrigin`] entries retain their assigned menu ID across reorders, newly appearing
/// origins receive strictly increasing fresh IDs, and removed origins have their IDs permanently
/// retired so stale menu clicks return `None` instead of retargeting another peer.
#[derive(Debug, Clone)]
pub struct TrayMenuRegistry {
    next_host_id: u32,
    active_by_origin: HashMap<PeerOrigin, u32>,
    active_by_id: HashMap<u32, PeerOrigin>,
}

impl Default for TrayMenuRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayMenuRegistry {
    /// Creates an empty [`TrayMenuRegistry`] starting host IDs at [`HOST_MENU_ID_BASE`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_host_id: HOST_MENU_ID_BASE,
            active_by_origin: HashMap::new(),
            active_by_id: HashMap::new(),
        }
    }

    /// Synchronizes active host menu IDs with `snapshot`:
    /// - Existing origins keep their previously assigned ID (even when reordered).
    /// - Newly appearing origins receive the next monotonic ID.
    /// - Removed origins are retired permanently and never reassigned.
    pub fn sync(&mut self, snapshot: &TraySnapshot) {
        let current_origins: HashSet<&PeerOrigin> = snapshot
            .peers
            .iter()
            .take(MAX_HOST_MENU_ITEMS)
            .map(|peer| &peer.origin)
            .collect();

        let retired_ids: Vec<u32> = self
            .active_by_origin
            .iter()
            .filter_map(|(origin, &id)| (!current_origins.contains(origin)).then_some(id))
            .collect();
        for id in retired_ids {
            if let Some(origin) = self.active_by_id.remove(&id) {
                self.active_by_origin.remove(&origin);
            }
        }

        for peer in snapshot.peers.iter().take(MAX_HOST_MENU_ITEMS) {
            if self.active_by_origin.contains_key(&peer.origin) {
                continue;
            }
            if self.next_host_id > HOST_MENU_ID_MAX {
                break;
            }
            let id = self.next_host_id;
            self.next_host_id = self.next_host_id.saturating_add(1);
            self.active_by_origin.insert(peer.origin.clone(), id);
            self.active_by_id.insert(id, peer.origin.clone());
        }
    }

    /// Synchronizes with `snapshot` and builds menu items carrying stable monotonic host IDs.
    #[must_use]
    pub fn build_menu(&mut self, snapshot: &TraySnapshot) -> Vec<TrayMenuItem> {
        self.sync(snapshot);
        let mut emitted = HashSet::with_capacity(snapshot.peers.len());
        build_tray_menu_with_ids(snapshot, |peer| {
            let id = self.active_by_origin.get(&peer.origin).copied()?;
            emitted.insert(id).then_some(id)
        })
    }

    /// Returns the currently active menu ID assigned to `origin`, if present.
    #[must_use]
    pub fn host_id_for(&self, origin: &PeerOrigin) -> Option<u32> {
        self.active_by_origin.get(origin).copied()
    }

    /// Resolves a clicked native menu item `id` into a [`TrayEvent`].
    ///
    /// Returns `None` for any retired or unknown host menu ID so stale clicks never retarget
    /// newly added or reordered peers.
    #[must_use]
    pub fn resolve_event(&self, id: u32) -> Option<TrayEvent> {
        if id >= HOST_MENU_ID_BASE {
            return self
                .active_by_id
                .get(&id)
                .cloned()
                .map(TrayEvent::SelectHost);
        }
        match id_to_command(id)? {
            TrayMenuCommand::SelectHost(_) => None,
            other => Some(TrayEvent::MenuAction(other)),
        }
    }
}

#[derive(Debug, Default)]
struct TrayEventQueueInner {
    events: VecDeque<TrayEvent>,
    closed: bool,
    waker: Option<Waker>,
}

#[derive(Debug, Default)]
struct TrayEventQueueState {
    inner: Mutex<TrayEventQueueInner>,
    ready: Condvar,
}

/// Waker- and condvar-driven thread-safe FIFO queue bridging OS tray threads and event loops.
#[derive(Debug, Clone, Default)]
pub struct TrayEventQueue {
    state: Arc<TrayEventQueueState>,
}

impl TrayEventQueue {
    /// Creates an empty open [`TrayEventQueue`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes an OS tray event and wakes any awaiting async or blocking listener.
    pub fn push(&self, event: TrayEvent) {
        if let Ok(mut guard) = self.state.inner.lock() {
            if guard.closed {
                return;
            }
            guard.events.push_back(event);
            let waker = guard.waker.take();
            drop(guard);
            self.state.ready.notify_all();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    /// Marks the queue closed and wakes any pending receiver so background tasks exit cleanly.
    pub fn close(&self) {
        if let Ok(mut guard) = self.state.inner.lock() {
            guard.closed = true;
            let waker = guard.waker.take();
            drop(guard);
            self.state.ready.notify_all();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    /// Synchronously pops the next queued event, if present.
    #[must_use]
    pub fn try_pop(&self) -> Option<TrayEvent> {
        let mut guard = self.state.inner.lock().ok()?;
        guard.events.pop_front()
    }

    /// Blocks up to `timeout` waiting for the next queued event without spinning.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<TrayEvent> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.inner.lock().ok()?;
        loop {
            if let Some(event) = guard.events.pop_front() {
                return Some(event);
            }
            if guard.closed {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let Ok((next_guard, _)) = self.state.ready.wait_timeout(guard, remaining) else {
                return None;
            };
            guard = next_guard;
        }
    }

    /// Returns a `Future` resolving to the next [`TrayEvent`], or `None` once closed and drained.
    pub fn recv(&self) -> TrayEventRecv {
        TrayEventRecv {
            queue: self.clone(),
        }
    }
}

/// Future returned by [`TrayEventQueue::recv`].
#[derive(Debug)]
#[must_use = "futures do nothing unless awaited"]
pub struct TrayEventRecv {
    queue: TrayEventQueue,
}

impl Future for TrayEventRecv {
    type Output = Option<TrayEvent>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut guard) = self.queue.state.inner.lock() else {
            return Poll::Ready(None);
        };
        if let Some(event) = guard.events.pop_front() {
            return Poll::Ready(Some(event));
        }
        if guard.closed {
            return Poll::Ready(None);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

fn rounded_rect_sdf(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = f32::midpoint(x0, x1);
    let cy = f32::midpoint(y0, y1);
    let hx = (x1 - x0) * 0.5 - r;
    let hy = (y1 - y0) * 0.5 - r;
    let dx = (px - cx).abs() - hx.max(0.0);
    let dy = (py - cy).abs() - hy.max(0.0);
    let out = (dx.max(0.0) * dx.max(0.0) + dy.max(0.0) * dy.max(0.0)).sqrt();
    let inside = dx.max(dy).min(0.0);
    out + inside - r
}

fn coverage_from_sdf(dist_px: f32) -> f32 {
    (0.5 - dist_px).clamp(0.0, 1.0)
}

const HALO_RGB: Rgb = Rgb::new(0x11, 0x13, 0x17);
const HALO_MAX_ALPHA: f32 = 0.78;

fn glyph_sdf(px: f32, py: f32, s: f32) -> f32 {
    let r = (0.045 * s).max(0.9);
    let bars = [
        (0.14 * s, 0.44 * s, 0.30 * s, 0.84 * s),
        (0.41 * s, 0.16 * s, 0.57 * s, 0.84 * s),
        (0.68 * s, 0.30 * s, 0.84 * s, 0.84 * s),
    ];
    let mut best = f32::INFINITY;
    for (x0, y0, x1, y1) in bars {
        let dist = rounded_rect_sdf(px, py, x0, y0, x1, y1, r);
        if dist < best {
            best = dist;
        }
    }
    best
}

fn composite_over(
    src: Rgb,
    src_alpha: f32,
    dst_premul: (f32, f32, f32),
    dst_alpha: f32,
) -> ((f32, f32, f32), f32) {
    let inv = 1.0 - src_alpha;
    let (dst_r, dst_g, dst_b) = dst_premul;
    (
        (
            f32::from(src.r) * src_alpha + dst_r * inv,
            f32::from(src.g) * src_alpha + dst_g * inv,
            f32::from(src.b) * src_alpha + dst_b * inv,
        ),
        (src_alpha + dst_alpha * inv).clamp(0.0, 1.0),
    )
}

fn badge_dot_color(badge: TrayHealthBadge) -> Option<Rgb> {
    match badge {
        TrayHealthBadge::Healthy => None,
        TrayHealthBadge::Pressured => Some(Rgb::new(0xE5, 0xA2, 0x3C)),
        TrayHealthBadge::Stalled => Some(Rgb::new(0xE8, 0x5B, 0x56)),
    }
}

fn render_tray_icon_rgba_inner(
    badge: TrayHealthBadge,
    size: u32,
    dark_panel: bool,
    outlined: bool,
) -> Vec<u8> {
    let clamped = size.clamp(16, 64);
    let dim_f = clamped as f32;
    let len = (clamped as usize) * (clamped as usize) * 4;
    let mut out = Vec::with_capacity(len);
    let glyph_rgb = if dark_panel {
        Rgb::new(0xF5, 0xF7, 0xFA)
    } else {
        Rgb::new(0x1C, 0x1E, 0x22)
    };
    let dot_rgb = badge_dot_color(badge);
    let center_x = 0.78 * dim_f;
    let center_y = 0.76 * dim_f;
    let dot_radius = (0.18 * dim_f).max(2.4);
    let cutout_radius = dot_radius + (0.065 * dim_f).max(1.1);
    let halo_width = (0.05 * dim_f).max(1.0);

    for row in 0..clamped {
        let py = row as f32 + 0.5;
        for col in 0..clamped {
            let px = col as f32 + 0.5;
            let g_sdf = glyph_sdf(px, py, dim_f);
            let mut glyph_cov = coverage_from_sdf(g_sdf);
            let (dot_cov, halo_cov) = if let Some(dot) = dot_rgb {
                let dist =
                    ((px - center_x) * (px - center_x) + (py - center_y) * (py - center_y)).sqrt();
                let d_cov = coverage_from_sdf(dist - dot_radius);
                let cutout_cov = coverage_from_sdf(dist - cutout_radius);
                glyph_cov *= 1.0 - cutout_cov;
                let h_cov = if outlined {
                    coverage_from_sdf(g_sdf - halo_width)
                        .max(coverage_from_sdf(dist - (dot_radius + halo_width)))
                } else {
                    0.0
                };
                (Some((dot, d_cov)), h_cov)
            } else {
                let h_cov = if outlined {
                    coverage_from_sdf(g_sdf - halo_width)
                } else {
                    0.0
                };
                (None, h_cov)
            };

            let halo_a = halo_cov * HALO_MAX_ALPHA;
            let (mut premul, mut total_alpha) = composite_over(
                glyph_rgb,
                glyph_cov,
                (
                    f32::from(HALO_RGB.r) * halo_a,
                    f32::from(HALO_RGB.g) * halo_a,
                    f32::from(HALO_RGB.b) * halo_a,
                ),
                halo_a,
            );
            if let Some((dot, d_cov)) = dot_cov {
                (premul, total_alpha) = composite_over(dot, d_cov, premul, total_alpha);
            }

            let alpha = (total_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            if alpha == 0 || total_alpha <= 0.001 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let (fg_r, fg_g, fg_b) = premul;
                let red = (fg_r / total_alpha).round().clamp(0.0, 255.0) as u8;
                let green = (fg_g / total_alpha).round().clamp(0.0, 255.0) as u8;
                let blue = (fg_b / total_alpha).round().clamp(0.0, 255.0) as u8;
                out.extend_from_slice(&[red, green, blue, alpha]);
            }
        }
    }
    out
}

/// Renders an anti-aliased `size x size` RGBA tray icon with a 3-bar gauge and optional status dot.
///
/// Healthy monochrome icons use crisp foreground bars adapted to `dark_panel` (or template alpha
/// masking on macOS when `NSImage::setTemplate(true)` is enabled).
#[must_use]
pub fn render_tray_icon_rgba(badge: TrayHealthBadge, size: u32, dark_panel: bool) -> Vec<u8> {
    render_tray_icon_rgba_inner(badge, size, dark_panel, false)
}

/// Renders a panel-agnostic light 3-bar tray icon framed by a subtle dark contrasting halo.
///
/// Used on Linux `StatusNotifierItem` hosts that do not expose panel background polarity, keeping
/// icons native on dark top bars (such as GNOME) and legible on light panels (such as KDE Breeze).
#[must_use]
pub fn render_tray_icon_rgba_outlined(badge: TrayHealthBadge, size: u32) -> Vec<u8> {
    render_tray_icon_rgba_inner(badge, size, true, true)
}

/// Converts straight RGBA pixel bytes into big-endian ARGB32 bytes for D-Bus `StatusNotifierItem`.
#[must_use]
pub fn rgba_to_argb32_be(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for [r, g, b, a] in rgba.as_chunks::<4>().0.iter().copied() {
        out.extend_from_slice(&[a, r, g, b]);
    }
    out
}

/// Converts straight RGBA pixel bytes into Win32 32bpp BGRA pixel bytes.
#[must_use]
pub fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for [r, g, b, a] in rgba.as_chunks::<4>().0.iter().copied() {
        out.extend_from_slice(&[b, g, r, a]);
    }
    out
}

fn crc32_ieee(chunk_type: [u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in chunk_type.iter().chain(data.iter()).copied() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32_ieee(chunk_type, data).to_be_bytes());
}

fn adler32_bytes(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut s1 = 1_u32;
    let mut s2 = 0_u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

/// Encodes straight RGBA8 pixels (`width * height * 4` bytes) into a valid uncompressed PNG file.
#[must_use]
pub fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let row_bytes = (width as usize).saturating_mul(4);
    let expected = row_bytes.saturating_mul(height as usize);
    let mut raw = Vec::with_capacity(expected.saturating_add(height as usize));
    for row_idx in 0..(height as usize) {
        raw.push(0);
        let start = row_idx.saturating_mul(row_bytes);
        let end = start.saturating_add(row_bytes);
        if let Some(slice) = rgba.get(start..end) {
            raw.extend_from_slice(slice);
        } else {
            raw.resize(raw.len() + row_bytes, 0);
        }
    }

    let mut zlib = Vec::with_capacity(raw.len() + 16);
    zlib.extend_from_slice(&[0x78, 0x01]);
    if raw.is_empty() {
        zlib.push(0x01);
        zlib.extend_from_slice(&0_u16.to_le_bytes());
        zlib.extend_from_slice(&(!0_u16).to_le_bytes());
    } else {
        let mut offset = 0_usize;
        while offset < raw.len() {
            let remaining = raw.len() - offset;
            let block_len = remaining.min(65_535);
            let is_last = offset + block_len >= raw.len();
            zlib.push(u8::from(is_last));
            let len16 = u16::try_from(block_len).unwrap_or(u16::MAX);
            zlib.extend_from_slice(&len16.to_le_bytes());
            zlib.extend_from_slice(&(!len16).to_le_bytes());
            if let Some(chunk) = raw.get(offset..offset + block_len) {
                zlib.extend_from_slice(chunk);
            }
            offset += block_len;
        }
    }
    zlib.extend_from_slice(&adler32_bytes(&raw).to_be_bytes());

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    write_png_chunk(&mut png, *b"IHDR", &ihdr);
    write_png_chunk(&mut png, *b"IDAT", &zlib);
    write_png_chunk(&mut png, *b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use baro_core::hosts::{PeerOrigin, PeerStatus};
    use baro_core::types::{HealthState, HostId, Percent};

    use super::{
        TrayEvent, TrayEventQueue, TrayHealthBadge, TrayMenuCommand, TrayMenuItem,
        TrayMenuRegistry, TrayPeerItem, TrayPeerState, TrayReadoutMode, TraySnapshot,
        build_tray_snapshot_from_peers, command_to_id, is_host_menu_id,
    };

    struct TestPeer {
        idx: usize,
        label: String,
        origin: PeerOrigin,
        health: HealthState,
        status: PeerStatus,
        cpu: Option<Percent>,
        power: String,
    }

    impl TrayPeerState for TestPeer {
        fn tray_host_idx(&self) -> usize {
            self.idx
        }
        fn tray_label(&self) -> &str {
            &self.label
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
            self.cpu
        }
        fn tray_power_label(&self) -> &str {
            &self.power
        }
    }

    fn peer_item(host_idx: usize, label: &str, origin: PeerOrigin, active: bool) -> TrayPeerItem {
        TrayPeerItem {
            host_idx,
            label: label.to_owned(),
            origin,
            health: HealthState::Healthy,
            status: PeerStatus::Local,
            is_active: active,
        }
    }

    fn snap_with(peers: Vec<TrayPeerItem>) -> TraySnapshot {
        TraySnapshot {
            badge: TrayHealthBadge::Healthy,
            readout_mode: TrayReadoutMode::Off,
            menu_bar_title: String::new(),
            tooltip: String::from("Baro"),
            hud_active: false,
            dark_panel: true,
            helper_mode: false,
            peers,
        }
    }

    #[test]
    fn tray_menu_registry_preserves_ids_across_reorder_and_retires_removed_ids() {
        let local = PeerOrigin::Local;
        let alpha = PeerOrigin::Registry {
            key: HostId::new("alpha").expect("alpha"),
        };
        let beta = PeerOrigin::Registry {
            key: HostId::new("beta").expect("beta"),
        };
        let gamma = PeerOrigin::Registry {
            key: HostId::new("gamma").expect("gamma"),
        };

        let mut registry = TrayMenuRegistry::new();

        let s1 = snap_with(vec![
            peer_item(0, "local", local.clone(), true),
            peer_item(1, "alpha", alpha.clone(), false),
            peer_item(2, "beta", beta.clone(), false),
        ]);
        let menu1 = registry.build_menu(&s1);
        let local_id = registry.host_id_for(&local).expect("local id");
        let alpha_id = registry.host_id_for(&alpha).expect("alpha id");
        let beta_id = registry.host_id_for(&beta).expect("beta id");
        assert!(is_host_menu_id(local_id));
        assert!(local_id < alpha_id && alpha_id < beta_id);
        assert!(menu1.iter().any(|item| matches!(
            item,
            TrayMenuItem::Action { id, label, .. } if *id == alpha_id && label.starts_with("alpha")
        )));

        let s2 = snap_with(vec![
            peer_item(0, "local", local.clone(), false),
            peer_item(1, "beta", beta.clone(), false),
            peer_item(2, "alpha", alpha.clone(), true),
        ]);
        let _ = registry.build_menu(&s2);
        assert_eq!(registry.host_id_for(&local), Some(local_id));
        assert_eq!(registry.host_id_for(&alpha), Some(alpha_id));
        assert_eq!(registry.host_id_for(&beta), Some(beta_id));
        assert_eq!(
            registry.resolve_event(alpha_id),
            Some(TrayEvent::SelectHost(alpha.clone()))
        );
        assert_eq!(
            registry.resolve_event(beta_id),
            Some(TrayEvent::SelectHost(beta.clone()))
        );

        let s3 = snap_with(vec![
            peer_item(0, "local", local.clone(), true),
            peer_item(1, "gamma", gamma.clone(), false),
            peer_item(2, "beta", beta.clone(), false),
        ]);
        let _ = registry.build_menu(&s3);
        let gamma_id = registry.host_id_for(&gamma).expect("gamma id");
        assert!(gamma_id > beta_id);
        assert_eq!(registry.host_id_for(&alpha), None);
        assert_eq!(registry.resolve_event(alpha_id), None);
        assert_eq!(
            registry.resolve_event(gamma_id),
            Some(TrayEvent::SelectHost(gamma))
        );

        let s4 = snap_with(vec![
            peer_item(0, "local", local, true),
            peer_item(1, "alpha", alpha.clone(), false),
            peer_item(2, "beta", beta, false),
        ]);
        let _ = registry.build_menu(&s4);
        let alpha_readded_id = registry.host_id_for(&alpha).expect("readded alpha id");
        assert!(alpha_readded_id > gamma_id);
        assert_eq!(registry.resolve_event(alpha_id), None);
        assert_eq!(
            registry.resolve_event(alpha_readded_id),
            Some(TrayEvent::SelectHost(alpha))
        );

        assert_eq!(
            registry.resolve_event(command_to_id(TrayMenuCommand::Quit)),
            Some(TrayEvent::MenuAction(TrayMenuCommand::Quit))
        );
        assert_eq!(registry.resolve_event(0), None);
    }

    #[test]
    fn build_tray_snapshot_from_peers_formats_readouts_and_worst_health() {
        let peers = vec![
            TestPeer {
                idx: 0,
                label: String::from("local"),
                origin: PeerOrigin::Local,
                health: HealthState::Healthy,
                status: PeerStatus::Local,
                cpu: Some(Percent::new(37.4)),
                power: String::from("42W"),
            },
            TestPeer {
                idx: 1,
                label: String::from("gpu-box"),
                origin: PeerOrigin::Registry {
                    key: HostId::new("gpu-box").expect("id"),
                },
                health: HealthState::Stalled,
                status: PeerStatus::Connected {
                    rtt_ms: Some(3),
                    transport: String::from("tcp"),
                },
                cpu: Some(Percent::new(98.0)),
                power: String::from("240W"),
            },
        ];
        let snap =
            build_tray_snapshot_from_peers(&peers, 0, TrayReadoutMode::CpuPercent, true, true);
        assert_eq!(snap.badge, TrayHealthBadge::Stalled);
        assert_eq!(snap.menu_bar_title, "37%");
        assert_eq!(snap.tooltip, "Baro · local · Healthy");
        assert!(snap.hud_active);
        assert_eq!(snap.peers.len(), 2);
        assert!(snap.peers.first().is_some_and(|p| p.is_active));
    }

    #[test]
    fn event_queue_recv_timeout_wakes_on_push_and_close() {
        let queue = TrayEventQueue::new();
        assert_eq!(queue.recv_timeout(Duration::from_millis(20)), None);

        let tx = queue.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            tx.push(TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow));
        });
        assert_eq!(
            queue.recv_timeout(Duration::from_secs(1)),
            Some(TrayEvent::MenuAction(TrayMenuCommand::OpenMainWindow))
        );
        let _ = handle.join();

        let closer = queue.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            closer.close();
        });
        assert_eq!(queue.recv_timeout(Duration::from_secs(1)), None);
        let _ = handle.join();
    }

    #[test]
    fn helper_mode_omits_quick_glance_from_tray_menu() {
        let mut registry = TrayMenuRegistry::new();
        let full = snap_with(Vec::new());
        let full_menu = registry.build_menu(&full);
        assert!(full_menu.iter().any(|item| matches!(
            item,
            TrayMenuItem::Action { label, .. } if label == "Quick-Glance"
        )));

        let helper = full.with_helper_mode(true);
        let helper_menu = registry.build_menu(&helper);
        assert!(!helper_menu.iter().any(|item| matches!(
            item,
            TrayMenuItem::Action { label, .. } if label == "Quick-Glance"
        )));
        assert!(helper_menu.iter().any(|item| matches!(
            item,
            TrayMenuItem::Action { label, .. } if label == "Open Baro"
        )));
        assert!(helper_menu.iter().any(|item| matches!(
            item,
            TrayMenuItem::Action { label, .. } if label == "Show HUD Overlay"
        )));
    }
}
