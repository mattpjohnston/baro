#![forbid(unsafe_code)]

use std::time::Instant;

use baro_core::sim::{SimCollector, SimScenario};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{BaroGuiView, TelemetrySource};
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

type TestResult<T = ()> = Result<T, String>;

fn mount_ml_demo() -> TestResult<(Entity<BaroGuiView>, VisualTestContext)> {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    for frame in SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(30) {
        state.push_local_snapshot(frame);
    }
    let source = TelemetrySource::DemoSingle {
        sim: SimCollector::with_scenario(7, SimScenario::MlDataloader),
        tick_ms: 60_000,
        last_tick: Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1120.0), px(700.0)), |window, cx| {
        BaroGuiView::new(state, source, window, cx)
    });
    let view = window.root(&mut cx).map_err(|err| format!("{err:?}"))?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

fn close_gui(mut vcx: VisualTestContext) {
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
}

fn a11y_tree(vcx: &mut VisualTestContext) -> TestResult<serde_json::Value> {
    vcx.simulate_accessibility_activation();
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    let raw = vcx
        .update(|window, _| window.debug_a11y_tree_json())
        .ok_or_else(|| String::from("missing debug accessibility tree"))?;
    serde_json::from_str(&raw).map_err(|err| format!("parse a11y tree: {err}"))
}

fn label_nodes(tree: &serde_json::Value) -> Vec<(String, Option<String>)> {
    tree.get("nodes")
        .and_then(serde_json::Value::as_object)
        .map_or_default(|map| {
            map.values()
                .filter(|node| {
                    node.pointer("/aria/role")
                        .and_then(serde_json::Value::as_str)
                        == Some("Label")
                })
                .filter_map(|node| {
                    let label = node
                        .pointer("/aria/label")
                        .and_then(serde_json::Value::as_str)?
                        .to_owned();
                    let value = node
                        .pointer("/aria/value")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    Some((label, value))
                })
                .collect()
        })
}

/// Selects the workload containing `member`, renders the open inspector, and returns all
/// rendered `Label` accessibility nodes `(aria_label, aria_value)`.
fn inspect_member_labels(
    view: &Entity<BaroGuiView>,
    vcx: &mut VisualTestContext,
    member: &str,
) -> TestResult<Vec<(String, Option<String>)>> {
    let id = vcx
        .read_entity(view, |v, _| {
            v.state
                .active_view()
                .workloads
                .iter()
                .find(|wl| wl.group.members.iter().any(|m| m.name.as_ref() == member))
                .map(|wl| wl.group.id.clone())
        })
        .ok_or_else(|| format!("workload with member {member}"))?;
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.select_workload(id, true);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    if vcx.debug_bounds("baro-inspector").is_none() {
        return Err(String::from("inspector not rendered"));
    }
    if vcx.debug_bounds("baro-inspector-unavailable").is_some() {
        return Err(String::from("inspector shows unavailable message"));
    }
    let tree = a11y_tree(vcx)?;
    Ok(label_nodes(&tree))
}

#[test]
fn standalone_workload_inspector_reads_honest_attribution_instead_of_process_tree() -> TestResult {
    let (view, mut vcx) = mount_ml_demo()?;
    let labels = inspect_member_labels(&view, &mut vcx, "train_eval.py")?;
    let expected = "Session · No session tag · env unverified";
    assert!(
        labels
            .iter()
            .any(|(label, value)| label == expected && value.as_deref() == Some(expected)),
        "expected inspector-session label {expected:?} in {labels:?}"
    );
    assert!(
        !labels.iter().any(|(label, _)| label == "Process tree"),
        "standalone workload must not fall back to Process tree label: {labels:?}"
    );
    close_gui(vcx);
    Ok(())
}

#[test]
fn tagged_workload_inspector_reads_declared_attribution() -> TestResult {
    let (view, mut vcx) = mount_ml_demo()?;
    let labels = inspect_member_labels(&view, &mut vcx, "claude")?;
    let expected = "Session · Declared · agents/core · unprefixed tag";
    assert!(
        labels
            .iter()
            .any(|(label, value)| label == expected && value.as_deref() == Some(expected)),
        "expected inspector-session label {expected:?} in {labels:?}"
    );
    close_gui(vcx);
    Ok(())
}
