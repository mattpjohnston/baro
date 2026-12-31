use crate::state::GuiPeerSummary;
use crate::theme::GuiThemeMode;

gpui::actions!(
    baro_gui,
    [
        AboutBaro,
        GettingStarted,
        DaemonSettings,
        ManagePreferences,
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
    SelectLens(usize),
    ToggleRail,
    TogglePause,
    JumpToPeakSpike,
    PinSample,
    CompareSample,
    ComparePeak,
    PreviewLenses,
    UndoLens,
    About,
    Guide,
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
    OpenSettings,
    OpenPreferences,
    OpenManageLenses,
    OpenManageHosts,
    OpenSettingsBackup,
    ToggleMcpAccess,
    DiagnoseHost,
    ToggleFleetOverview,
    ToggleSizing,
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
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" if !is_held => key
            .parse::<usize>()
            .ok()
            .map_or(WorkspaceKeyOutcome::Ignore, |digit| {
                WorkspaceKeyOutcome::Action(GuiAction::SelectLens(digit.saturating_sub(1)))
            }),
        "space" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::TogglePause),
        "p" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::PinSample),
        "c" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::CompareSample),
        "x" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ComparePeak),
        "v" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::PreviewLenses),
        "u" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::UndoLens),
        "?" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::Guide),
        "b" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleRail),
        "enter" if !is_held => WorkspaceKeyOutcome::ToggleInspector,
        "d" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleDensity),
        "t" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleTheme),
        "i" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleShowAllIdle),
        "r" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::OpenReportPreview),
        "f" | "F" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleFleetOverview),
        "s" | "S" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleSizing),
        "M" if !is_held => WorkspaceKeyOutcome::Action(GuiAction::ToggleMcpAccess),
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
    lens_labels: &[&str],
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

    for (index, label) in lens_labels.iter().enumerate() {
        entries.push(CommandEntry {
            group: "Lens",
            label: format!("{label} lens"),
            shortcut: lens_shortcut(index),
            action: GuiAction::SelectLens(index),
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

    for (group, label, shortcut, action) in [
        (
            "Timeline",
            "Pin or unpin baseline",
            "P",
            GuiAction::PinSample,
        ),
        (
            "Timeline",
            "Compare selected sample",
            "C",
            GuiAction::CompareSample,
        ),
        (
            "Timeline",
            "Compare peak with prior unconstrained sample",
            "X",
            GuiAction::ComparePeak,
        ),
        ("Lens", "Preview lenses", "V", GuiAction::PreviewLenses),
        ("Lens", "Undo lens selection", "U", GuiAction::UndoLens),
        (
            "Lens",
            "Manage lenses",
            if cfg!(target_os = "macos") {
                "Cmd+Shift+M"
            } else {
                "Ctrl+Shift+M"
            },
            GuiAction::OpenManageLenses,
        ),
        (
            "Host",
            "Open fleet overview",
            "F",
            GuiAction::ToggleFleetOverview,
        ),
        ("Host", "Manage hosts", "", GuiAction::OpenManageHosts),
        ("Host", "Diagnose host", "", GuiAction::DiagnoseHost),
        (
            "Host",
            "Hardware sizing report",
            "S",
            GuiAction::ToggleSizing,
        ),
        ("Help", "Getting started", "?", GuiAction::Guide),
        ("Help", "About Baro", "", GuiAction::About),
    ] {
        entries.push(CommandEntry {
            group,
            label: label.into(),
            shortcut,
            action,
        });
    }
    push_report_palette_commands(&mut entries);
    push_static_palette_commands(&mut entries);
    entries
}

/// Keyboard shortcut for a visible lens slot, when one is available.
#[must_use]
pub fn lens_shortcut(index: usize) -> &'static str {
    ["1", "2", "3", "4", "5", "6", "7", "8", "9"]
        .get(index)
        .copied()
        .unwrap_or("")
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
    let settings_shortcut = if cfg!(target_os = "macos") {
        "Cmd+,"
    } else {
        "Ctrl+,"
    };
    for (group, label, shortcut, action) in [
        (
            "Settings",
            "Local daemon settings (sampling interval, history)",
            settings_shortcut,
            GuiAction::OpenSettings,
        ),
        (
            "Settings",
            "Client preferences (appearance, motion, density)",
            "",
            GuiAction::OpenPreferences,
        ),
        (
            "Settings",
            "Back up or restore settings",
            "",
            GuiAction::OpenSettingsBackup,
        ),
        (
            "Settings",
            "MCP read-only access",
            "M",
            GuiAction::ToggleMcpAccess,
        ),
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
            "Toggle expanded background workloads",
            "i",
            GuiAction::ToggleShowAllIdle,
        ),
    ] {
        entries.push(CommandEntry {
            group,
            label: String::from(label),
            shortcut,
            action,
        });
    }
    push_appearance_palette_commands(entries);
}

fn push_appearance_palette_commands(entries: &mut Vec<CommandEntry>) {
    for (group, label, shortcut, action) in [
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
