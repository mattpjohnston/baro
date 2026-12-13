use baro_core::types::Lens;

use crate::state::GuiPeerSummary;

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
    ToggleDensity,
    CloseInspector,
    TogglePalette,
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
    let mut entries = Vec::with_capacity(peers.len() + 10);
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

    entries.push(CommandEntry {
        group: "Appearance",
        label: String::from("Toggle Dark / Daylight theme"),
        shortcut: "t",
        action: GuiAction::ToggleTheme,
    });
    entries.push(CommandEntry {
        group: "Appearance",
        label: String::from("Toggle Comfortable / Compact density"),
        shortcut: "d",
        action: GuiAction::ToggleDensity,
    });
    entries.push(CommandEntry {
        group: "Appearance",
        label: String::from("Toggle Hosts & Lenses rail"),
        shortcut: "[",
        action: GuiAction::ToggleRail,
    });

    entries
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
