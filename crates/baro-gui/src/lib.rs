//! Native GPUI desktop application and view-model state for `baro`.

pub mod actions;
pub mod backup_modal;
mod diagnostics_modal;
pub mod fleet_view;
pub mod handoff;
pub mod hud;
pub mod manage;
pub mod mcp_modal;
mod overlay_sys;
pub mod personalize;
mod prefs_worker;
pub mod quick_glance;
mod report_modal;
pub mod ribbon;
pub mod settings;
pub mod sizing_modal;
pub mod state;
pub mod theme;
pub mod tray;
mod tray_sys;
pub mod view;

/// Records startup display environment variables before GPUI initializes platform sockets.
pub fn init_overlay_platform_env() {
    overlay_sys::record_startup_display_env();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use overlay_sys::release_startup_memory;

#[cfg(target_os = "linux")]
pub use overlay_sys::inherited_wayland_socket;

#[cfg(windows)]
pub use overlay_sys::show_startup_error;
