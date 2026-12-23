use baro_core::types::Lens;

use crate::state::GuiPeerSummary;
use crate::theme::GuiThemeMode;

gpui::actions!(
    baro_gui,
    [
        QuitApp,
        CloseWindow,
        ToggleHudOverlay,
        CycleHudCorner,
        ToggleQuickGlance,
        CycleTrayReadout
    ]
);

/// Typed GUI actions dispatched from keyboard shortcuts, buttons, and the Command Palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiAction {
    SelectHost(usize),
    SetLens(Lens),
    ToggleRail,
    TogglePause,
    JumpToPeakSpike,
    ReturnToLive,
    ToggleTheme,
    SetTheme(GuiThemeMode),
    ToggleDensity,
    CloseInspector,
    TogglePalette,
    ToggleHudOverlay,
    CycleHudCorner,
    ToggleQuickGlance,
    CycleTrayReadout,
    ToggleShowAllIdle,
    OpenReportPreview,
    CloseReportPreview,
    CopyReportJson,
    CopyReportSummary,
    ExportReport,
    ReopenReport,
}

/// Pure key-dispatch outcome separating modifier/repeat guards from live view mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceKeyOutcome {
    Ignore,
    Action(GuiAction),
    StepScrub(isize),
    MoveWorkload(isize),
    ToggleInspector,
    CycleHost,
    Escape,
}

/// Maps a workspace keydown event while ignoring OS shortcut chords and key-repeat toggle strobing.
#[must_use]
pub fn map_workspace_key(
    key: &str,
    has_shortcut_modifier: bool,
    is_held: bool,
) -> WorkspaceKeyOutcome {
    if has_shortcut_modifier {
        return WorkspaceKeyOutcome::Ignore;
    }

    match key {
        "[" | "left" => WorkspaceKeyOutcome::StepScrub(-1),
        "]" | "right" => WorkspaceKeyOutcome::StepScrub(1),
        "j" | "down" => WorkspaceKeyOutcome::MoveWorkload(1),
        "k" | "up" => WorkspaceKeyOutcome::MoveWorkload(-1),
        "1" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::SetLens(Lens::Auto)),
        "2" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::SetLens(Lens::Agents)),
        "3" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::SetLens(Lens::MlCompute)),
        "4" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::SetLens(Lens::Gaming)),
        "space" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::TogglePause),
        "b" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleRail),
        "enter" if !is_held => WorkspaceKeyOutcome::ToggleInspector,
        "d" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleDensity),
        "t" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleTheme),
        "i" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleShowAllIdle),
        "r" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::OpenReportPreview),
        "h" if !is_held => WorkspaceKeyOutcome::CycleHost,
        "escape" if !is_held => WorkspaceKeyOutcome::Escape,
        _ => WorkspaceKeyOutcome::Ignore,
    }
}

/// Single searchable item rendered inside the Command Palette modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandEntry {
    pub group: &'static str,
    pub label: String,
    pub shortcut: &'static str,
    pub action: GuiAction,
}

/// Builds the full list of Command Palette actions matching the connected peers and playback state.
#[must_use]
pub fn build_palette_commands(
    peers: &[GuiPeerSummary],
    active_spike_available: bool,
    is_live: bool,
) -> Vec<CommandEntry> {
    let mut entries = Vec::with_capacity(peers.len() + 20);
    for peer in peers {
        entries.push(CommandEntry {
            group: "Host",
            label: format!("Switch to {}", peer.label.as_str()),
            shortcut: "h",
            action: GuiAction::SelectHost(peer.host_idx),
        });
    }

    for (lens, shortcut) in [
        (Lens::Auto, "1"),
        (Lens::Agents, "2"),
        (Lens::MlCompute, "3"),
        (Lens::Gaming, "4"),
    ] {
        entries.push(CommandEntry {
            group: "Lens",
            label: format!("{} lens", lens.label()),
            shortcut,
            action: GuiAction::SetLens(lens),
        });
    }

    if active_spike_available {
        entries.push(CommandEntry {
            group: "Timeline",
            label: String::from("Jump to peak pressure spike"),
            shortcut: "",
            action: GuiAction::JumpToPeakSpike,
        });
    }
    if is_live {
        entries.push(CommandEntry {
            group: "Timeline",
            label: String::from("Pause stream for scrubbing"),
            shortcut: "Space",
            action: GuiAction::TogglePause,
        });
    } else {
        entries.push(CommandEntry {
            group: "Timeline",
            label: String::from("Return to live stream"),
            shortcut: "Space",
            action: GuiAction::ReturnToLive,
        });
    }

    push_report_palette_commands(&mut entries);
    push_static_palette_commands(&mut entries);
    entries
}

fn push_report_palette_commands(entries: &mut Vec<CommandEntry>) {
    for (label, shortcut, action) in [
        (
            "Preview redacted incident report",
            "r",
            GuiAction::OpenReportPreview,
        ),
        (
            "Copy redacted incident report JSON",
            "",
            GuiAction::CopyReportJson,
        ),
        (
            "Copy redacted incident report summary",
            "",
            GuiAction::CopyReportSummary,
        ),
        (
            "Export redacted incident report",
            "",
            GuiAction::ExportReport,
        ),
        ("Reopen saved incident report", "", GuiAction::ReopenReport),
    ] {
        entries.push(CommandEntry {
            group: "Report",
            label: String::from(label),
            shortcut,
            action,
        });
    }
}

fn push_static_palette_commands(entries: &mut Vec<CommandEntry>) {
    let hud_shortcut = if cfg!(target_os = "macos") {
        "Cmd+Shift+O"
    } else {
        "Ctrl+Shift+O"
    };
    let qg_shortcut = if cfg!(target_os = "macos") {
        "Cmd+Shift+G"
    } else {
        "Ctrl+Shift+G"
    };
    for (group, label, shortcut, action) in [
        (
            "Overlay",
            "Toggle Gaming HUD overlay",
            hud_shortcut,
            GuiAction::ToggleHudOverlay,
        ),
        (
            "Overlay",
            "Toggle Quick-Glance popover",
            qg_shortcut,
            GuiAction::ToggleQuickGlance,
        ),
        (
            "Overlay",
            "Move Gaming HUD corner",
            "",
            GuiAction::CycleHudCorner,
        ),
        (
            "Workloads",
            "Toggle expanded idle workloads",
            "i",
            GuiAction::ToggleShowAllIdle,
        ),
        (
            "Appearance",
            "Cycle theme (Native / Dark / Daylight)",
            "t",
            GuiAction::ToggleTheme,
        ),
        (
            "Appearance",
            "Theme: OS Native (auto light/dark)",
            "",
            GuiAction::SetTheme(GuiThemeMode::Native),
        ),
        (
            "Appearance",
            "Theme: Baro Dark Instrument",
            "",
            GuiAction::SetTheme(GuiThemeMode::Dark),
        ),
        (
            "Appearance",
            "Theme: Baro Daylight",
            "",
            GuiAction::SetTheme(GuiThemeMode::Daylight),
        ),
        (
            "Appearance",
            "Cycle menu bar readout (Off / CPU % / Power W)",
            "",
            GuiAction::CycleTrayReadout,
        ),
        (
            "Appearance",
            "Toggle Comfortable / Compact density",
            "d",
            GuiAction::ToggleDensity,
        ),
        (
            "Appearance",
            "Toggle Hosts & Lenses rail",
            "b",
            GuiAction::ToggleRail,
        ),
    ] {
        entries.push(CommandEntry {
            group,
            label: String::from(label),
            shortcut,
            action,
        });
    }
}

/// Filters palette commands by whitespace-separated case-insensitive query tokens.
#[must_use]
pub fn filter_palette_commands<'a>(
    entries: &'a [CommandEntry],
    query: &str,
) -> Vec<&'a CommandEntry> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return entries.iter().collect();
    }
    let terms: Vec<String> = trimmed
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    entries
        .iter()
        .filter(|entry| {
            let haystack = format!("{} {}", entry.group, entry.label).to_ascii_lowercase();
            terms.iter().all(|term| haystack.contains(term))
        })
        .collect()
}
