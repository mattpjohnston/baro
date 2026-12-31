//! Shared non-GPU system tray model, OS-native backends, session lock, control pipe, and launcher.

pub mod control;
pub mod launcher;
pub mod lock;
pub mod model;
pub mod runtime;
mod tray_sys;

pub use lock::{
    TrayInstanceLock, TrayLockError, default_tray_lock_path, is_tray_helper_running,
    is_tray_helper_running_at,
};
pub use tray_sys::NativeTrayHandle;
#[cfg(target_os = "macos")]
pub use tray_sys::run_macos_tray_app;
