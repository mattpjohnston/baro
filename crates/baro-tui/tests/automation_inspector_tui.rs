mod common;

use baro_core::sim::{SimCollector, SimScenario};
use baro_tui::app::AppState;
use baro_tui::theme::{ThemeKind, ThemePalette};
use common::{assert_no_box_corners, render_to_string};

type TestResult<T = ()> = Result<T, String>;

/// `--demo` ml scenario with the inspector open on the workload containing `member`.
fn ml_demo_inspecting(member: &str) -> TestResult<AppState> {
    let frames = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(30);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    let id = state
        .display_workloads()
        .into_iter()
        .find(|wl| wl.group.members.iter().any(|m| m.name.as_ref() == member))
        .map(|wl| wl.group.id.clone())
        .ok_or_else(|| format!("demo workload with member {member}"))?;
    state.selected_workload_id = Some(id);
    state.inspector_open = true;
    Ok(state)
}

fn row_index(rendered: &str, needle: &str) -> TestResult<usize> {
    rendered
        .lines()
        .position(|line| line.contains(needle))
        .ok_or_else(|| format!("no row containing {needle:?} in:\n{rendered}"))
}

#[test]
fn standalone_workload_reads_honest_attribution_at_wide_and_narrow_widths() -> TestResult {
    let state = ml_demo_inspecting("train_eval.py")?;
    for (width, height) in [(120, 34), (66, 34)] {
        let rendered = render_to_string(&state, width, height);
        row_index(&rendered, "Session: No session tag · env unverified")?;
        assert_no_box_corners(&rendered);
    }
    Ok(())
}

#[test]
fn tagged_workload_reads_declared_attribution() -> TestResult {
    let state = ml_demo_inspecting("claude")?;
    let rendered = render_to_string(&state, 120, 34);
    row_index(&rendered, "Session: Declared · agents/core")?;
    Ok(())
}

#[test]
fn session_row_does_not_shift_process_tree_between_tagged_and_standalone() -> TestResult {
    let tree_row = |member: &str| -> TestResult<usize> {
        let rendered = render_to_string(&ml_demo_inspecting(member)?, 120, 34);
        row_index(&rendered, "Process tree")
    };
    assert_eq!(tree_row("train_eval.py")?, tree_row("claude")?);
    Ok(())
}

#[test]
fn top_host_cgroup_appears_in_host_readings_not_inspector() -> TestResult {
    let state = ml_demo_inspecting("claude")?;
    let rendered = render_to_string(&state, 120, 34);
    let cg_row = row_index(&rendered, "Top host cgroup")?;
    let insp_row = row_index(&rendered, "Inspector:")?;
    assert!(
        cg_row < insp_row,
        "expected Top host cgroup (row {cg_row}) in host readings above Inspector (row {insp_row}):\n{rendered}"
    );
    let inspector_section: String = rendered
        .lines()
        .skip(insp_row)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !inspector_section.contains("Cgroup:") && !inspector_section.contains("Top host cgroup"),
        "Inspector must not attribute unrelated host-top cgroup to selected workload:\n{inspector_section}"
    );
    Ok(())
}
