//! Native GPUI desktop application and view-model state for `baro`.

pub mod actions;
pub mod hud;
mod overlay_sys;
pub mod quick_glance;
mod report_modal;
pub mod ribbon;
pub mod state;
pub mod theme;
pub mod tray;
mod tray_sys;
pub mod view;

/// Records startup display environment variables before GPUI initializes platform sockets.
pub fn init_overlay_platform_env() {
    overlay_sys::record_startup_display_env();
}
