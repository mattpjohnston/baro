//! Thin adapter re-exporting shared non-GPU tray primitives from `baro-tray`.

use baro_core::hosts::{PeerOrigin, PeerStatus};
use baro_core::types::{HealthState, Percent};
pub use baro_tray::NativeTrayHandle;
pub use baro_tray::model::{
    TrayAnchorPoint, TrayEvent, TrayEventQueue, TrayEventRecv, TrayHealthBadge, TrayMenuCommand,
    TrayMenuItem, TrayMenuRegistry, TrayPeerItem, TrayPeerState, TrayReadoutMode, TraySnapshot,
    build_tray_menu, build_tray_snapshot_from_peers, command_to_id, encode_rgba_png, id_to_command,
    is_host_menu_id, render_tray_icon_rgba, render_tray_icon_rgba_outlined, rgba_to_argb32_be,
    rgba_to_bgra,
};

use crate::state::{GuiPeerSummary, GuiState};
use crate::theme::SystemAppearance;

impl TrayPeerState for GuiPeerSummary {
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

/// Builds a compact [`TraySnapshot`] from [`GuiState`] and HUD overlay status.
#[must_use]
pub fn build_tray_snapshot(state: &GuiState, hud_active: bool) -> TraySnapshot {
    let summaries = state.peer_summaries();
    build_tray_snapshot_from_peers(
        &summaries,
        state.active_host_index(),
        state.tray_readout,
        hud_active,
        matches!(state.system_appearance, SystemAppearance::Dark),
    )
}
