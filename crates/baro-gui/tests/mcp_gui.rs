//! Native desktop GPUI MCP read-only access dialog tests (`M` and Command Palette).
#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::mcp::{McpGrantStatus, McpTool};
use baro_gui::actions::{GuiAction, WorkspaceKeyOutcome, map_workspace_key};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("baro-gui-mcp-{name}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

fn spawn_demo_view() -> Result<(Entity<BaroGuiView>, VisualTestContext), Box<dyn std::error::Error>>
{
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 30);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 60_000,
        last_tick: std::time::Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1080.0), px(720.0)), |window, cx| {
        BaroGuiView::new(state, source, window, cx)
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

#[test]
fn mcp_modal_opens_from_key_and_palette_toggles_scopes_and_clears_token_on_close()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        map_workspace_key("M", false, false),
        WorkspaceKeyOutcome::Action(GuiAction::ToggleMcpAccess)
    );
    let (view, mut vcx) = spawn_demo_view()?;
    let dir = temp_dir("demo");
    let unused_grants = dir.join("should_not_exist.json");

    view.update(&mut vcx, |v, cx| {
        v.mcp.grants_path_override = Some(unused_grants.clone());
        v.open_mcp_modal(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.mcp.open));
    assert!(vcx.read_entity(&view, |v, _| v.mcp.demo_store.is_some()));

    view.update(&mut vcx, |v, cx| {
        v.mcp.toggle_tool(1);
        v.mcp.cycle_ttl();
        v.mcp.create_grant();
        cx.notify();
    });
    vcx.run_until_parked();
    let (count, has_token, tools) = vcx.read_entity(&view, |v, _| {
        (
            v.mcp.grants.len(),
            v.mcp.revealed.is_some(),
            v.mcp.grants.first().map_or_default(|g| g.tools.clone()),
        )
    });
    assert_eq!(count, 1);
    assert!(has_token);
    assert_eq!(
        tools,
        vec![
            McpTool::Diagnose,
            McpTool::HardwareSizing,
            McpTool::CgroupTop
        ]
    );
    assert!(
        !unused_grants.exists(),
        "demo mode must never write mcp_grants.json to disk"
    );

    view.update(&mut vcx, BaroGuiView::close_mcp_modal);
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.mcp.open));
    assert!(vcx.read_entity(&view, |v, _| v.mcp.revealed.is_none()));

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn mcp_modal_live_store_creates_revokes_and_prunes_safely() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = temp_dir("live");
    let grants_path = dir.join("mcp_grants.json");
    let (view, mut vcx) = spawn_demo_view()?;

    view.update(&mut vcx, |v, cx| {
        v.mcp.grants_path_override = Some(grants_path.clone());
        v.mcp.open_live();
        v.mcp.create_grant();
        cx.notify();
    });
    vcx.run_until_parked();

    let id = vcx
        .read_entity(&view, |v, _| v.mcp.grants.first().map(|g| g.id.clone()))
        .unwrap_or_default();
    assert_ne!(id, "");
    assert!(grants_path.exists());

    view.update(&mut vcx, |v, cx| {
        v.mcp.revoke_grant(&id);
        cx.notify();
    });
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.mcp.grants.first().map(|g| g.status)),
        Some(McpGrantStatus::Revoked)
    );
    assert!(vcx.read_entity(&view, |v, _| v.mcp.revealed.is_none()));

    view.update(&mut vcx, |v, cx| {
        v.mcp.prune_inactive();
        cx.notify();
    });
    assert_eq!(vcx.read_entity(&view, |v, _| v.mcp.grants.len()), 0);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn mcp_modal_supports_selection_and_revoke_all_keyboard_workflow()
-> Result<(), Box<dyn std::error::Error>> {
    let (view, mut vcx) = spawn_demo_view()?;

    view.update(&mut vcx, |v, cx| {
        v.mcp.open_demo();
        v.mcp.create_grant();
        v.mcp.create_grant();
        v.mcp.create_grant();
        cx.notify();
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(&view, |v, _| v.mcp.grants.len()), 3);
    assert_eq!(vcx.read_entity(&view, |v, _| v.mcp.selected), 2);

    view.update(&mut vcx, |v, cx| {
        v.mcp.select_prev();
        v.mcp.revoke_selected();
        cx.notify();
    });
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.mcp.grants.get(1).map(|g| g.status)),
        Some(McpGrantStatus::Revoked)
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.mcp.grants.first().map(|g| g.status)),
        Some(McpGrantStatus::Active)
    );
    view.update(&mut vcx, |v, cx| {
        v.mcp.revoke_all();
        v.mcp.prune_inactive();
        cx.notify();
    });
    assert_eq!(vcx.read_entity(&view, |v, _| v.mcp.grants.len()), 0);
    assert!(vcx.read_entity(&view, |v, _| v.mcp.revealed.is_none()));

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}

#[test]
fn mcp_modal_scrolls_selected_grant_into_view_when_list_overflows()
-> Result<(), Box<dyn std::error::Error>> {
    let (view, mut vcx) = spawn_demo_view()?;
    view.update(&mut vcx, |v, cx| {
        v.mcp.open_demo();
        for _ in 0..20 {
            v.mcp.create_grant();
        }
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();
    let bottom_offset = vcx.read_entity(&view, |v, _| v.mcp.grants_scroll.offset().y);
    assert!(
        bottom_offset < px(0.0),
        "expected overflowing grant list to scroll down to selected grant 20, got {bottom_offset:?}"
    );

    view.update(&mut vcx, |v, cx| {
        for _ in 0..19 {
            v.mcp.select_prev();
        }
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();
    let top_offset = vcx.read_entity(&view, |v, _| v.mcp.grants_scroll.offset().y);
    assert_eq!(
        top_offset,
        px(0.0),
        "expected grant list to scroll back to top for grant 1"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}

#[test]
fn mcp_modal_live_revoke_keeps_scroll_position_stable() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("live-revoke-scroll");
    let grants_path = dir.join("mcp_grants.json");
    let now = baro_core::diagnostics::now_unix_ms();
    for idx in 0..12 {
        let _ = barod::mcp::create_grant(
            &grants_path,
            &format!("agent-{idx:02}"),
            McpTool::ALL.to_vec(),
            None,
            now,
        )?;
    }

    let (view, mut vcx) = spawn_demo_view()?;
    view.update(&mut vcx, |v, cx| {
        v.mcp.grants_path_override = Some(grants_path.clone());
        v.mcp.open_live();
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(&view, |v, _| v.mcp.selected), 0);

    let last_id = vcx
        .read_entity(&view, |v, _| v.mcp.grants.last().map(|g| g.id.clone()))
        .unwrap_or_default();
    assert_ne!(last_id, "");

    view.update(&mut vcx, |v, cx| {
        v.mcp.grants_scroll.scroll_to_item(11);
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();
    let before = vcx.read_entity(&view, |v, _| v.mcp.grants_scroll.offset().y);
    assert!(
        before < px(0.0),
        "expected list to be scrolled down before revoke, got {before:?}"
    );

    view.update(&mut vcx, |v, cx| {
        v.mcp.revoke_grant(&last_id);
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();
    let after = vcx.read_entity(&view, |v, _| v.mcp.grants_scroll.offset().y);
    assert_eq!(
        after, before,
        "live revoke must not snap scrolled grant list back to selected row 0"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.mcp.grants.last().map(|g| g.status)),
        Some(McpGrantStatus::Revoked)
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
