//! Terminal UI for `baro` built on `Ratatui` following Tufte/Few hairline discipline.
#![forbid(unsafe_code)]

pub mod app;
pub mod backup_cli;
pub mod backup_ui;
pub mod client_prefs;
pub mod diagnostics_cli;
pub mod diagnostics_ui;
pub mod explain_cli;
pub mod fleet_cli;
pub mod fleet_ui;
pub mod handoff_cli;
pub mod host_manager;
pub mod lens_manager;
pub mod mcp_cli;
pub mod mcp_ui;
pub mod pair_cli;
pub mod prefs_cli;
pub mod report_cli;
pub mod settings;
pub mod sizing_cli;
pub mod sizing_ui;
pub mod theme;
pub mod ui;
mod ui_manage;
