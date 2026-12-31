use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use baro_core::diagnostics::MetricId;
use baro_core::fleet::endpoint_fingerprint_for;
use baro_core::hosts::{Endpoint, PeerOrigin, PeerStatus};
use baro_core::types::HostId;
use gpui::{Context, KeyDownEvent, prelude::*};

use super::BaroGuiView;
use crate::diagnostics_modal::{
    DiagnosticsContext, DiagnosticsControl, DiagnosticsJob, DiagnosticsOutcome,
    DiagnosticsReturnTarget, DiagnosticsSubject, plan_diagnostics_job, run_diagnostics_job,
};

impl BaroGuiView {
    /// Opens read-only diagnostics for the peer at `host_idx`, focusing `metric` when opened
    /// from a missing reading. Ignored in the offline report viewer and over settings or Manage.
    pub(crate) fn open_diagnostics(
        &mut self,
        host_idx: usize,
        metric: Option<MetricId>,
        cx: &mut Context<Self>,
    ) {
        if self.is_offline_report_mode() || self.settings.open || self.manager.open {
            return;
        }
        let Some(peer) = self
            .state
            .peer_summaries()
            .into_iter()
            .find(|peer| peer.host_idx == host_idx)
        else {
            return;
        };
        let label = match peer.origin {
            PeerOrigin::CliAdHoc { .. } => {
                barod::diagnostics::redacted_adhoc_target_label(self.state.peer_endpoints(host_idx))
                    .to_owned()
            }
            _ => peer.label.as_str().to_owned(),
        };
        let endpoint_fingerprint = if self.is_demo_source() {
            None
        } else {
            self.peer_endpoint_fingerprint(host_idx, &peer.origin)
        };
        let subject = DiagnosticsSubject {
            label,
            origin: peer.origin,
            endpoint_fingerprint,
        };
        self.open_diagnostics_for_subject(subject, metric, cx);
    }

    /// Opens diagnostics for a saved host selected in `Manage hosts` (including inactive hosts).
    pub(super) fn open_diagnostics_for_saved_host(
        &mut self,
        label: HostId,
        cx: &mut Context<Self>,
    ) {
        if self.is_offline_report_mode() || self.settings.open {
            return;
        }
        let endpoint_fingerprint = self
            .state
            .host_registry()
            .get(label.as_str())
            .and_then(|entry| endpoint_fingerprint_for(&entry.endpoints));
        let subject = DiagnosticsSubject {
            label: label.as_str().to_owned(),
            origin: PeerOrigin::Registry { key: label },
            endpoint_fingerprint,
        };
        self.open_diagnostics_for_subject(subject, None, cx);
    }

    fn open_diagnostics_for_subject(
        &mut self,
        subject: DiagnosticsSubject,
        metric: Option<MetricId>,
        cx: &mut Context<Self>,
    ) {
        self.close_palette_view();
        self.close_report_modal();
        self.backup.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        let (generation, cancel) = self.diagnostics.open(subject, metric);
        self.start_diagnostics(generation, cancel, cx);
    }

    /// Opens `#33` Diagnostics for a host selected in Fleet Overview (including inactive saved
    /// hosts) and restores Fleet Overview with its preserved state on close.
    pub(super) fn open_diagnostics_from_fleet(&mut self, origin_key: &str, cx: &mut Context<Self>) {
        self.fleet.view.close_diagnostics();
        if let Some(peer) = self
            .state
            .peer_summaries()
            .into_iter()
            .find(|p| p.origin.preference_key() == origin_key)
        {
            self.open_diagnostics(peer.host_idx, None, cx);
            if self.diagnostics.open {
                self.diagnostics
                    .set_return_target(DiagnosticsReturnTarget::FleetOverview);
            }
            return;
        }
        if let Some(reg_key) = origin_key.strip_prefix("registry:")
            && let Some(entry_label) = self
                .state
                .host_registry()
                .get(reg_key)
                .map(|entry| entry.label.clone())
        {
            self.open_diagnostics_for_saved_host(entry_label, cx);
            if self.diagnostics.open {
                self.diagnostics
                    .set_return_target(DiagnosticsReturnTarget::FleetOverview);
            }
            return;
        }
        self.fleet.open = true;
        self.fleet.view.notice = Some(String::from(
            "Selected host is no longer available; select another host",
        ));
    }

    /// Opens diagnostics for the active host.
    pub(crate) fn open_active_diagnostics(
        &mut self,
        metric: Option<MetricId>,
        cx: &mut Context<Self>,
    ) {
        self.open_diagnostics(self.state.active_host_index(), metric, cx);
    }

    fn peer_endpoint_fingerprint(&self, host_idx: usize, origin: &PeerOrigin) -> Option<String> {
        let peer_endpoints = self.state.peer_endpoints(host_idx);
        if peer_endpoints.is_empty() {
            match origin {
                PeerOrigin::Registry { key } => self
                    .state
                    .host_registry()
                    .get(key.as_str())
                    .and_then(|entry| endpoint_fingerprint_for(&entry.endpoints)),
                _ => None,
            }
        } else {
            endpoint_fingerprint_for(peer_endpoints)
        }
    }

    fn refresh_diagnostics(&mut self, cx: &mut Context<Self>) {
        if self.diagnostics.subject().is_none() {
            return;
        }
        let Some((generation, cancel)) = self.diagnostics.begin_refresh() else {
            return;
        };
        self.start_diagnostics(generation, cancel, cx);
    }

    fn start_diagnostics(
        &mut self,
        generation: u64,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let Some(subject) = self.diagnostics.subject().cloned() else {
            return;
        };
        let live_peer = self
            .state
            .peer_summaries()
            .into_iter()
            .find(|peer| peer.origin == subject.origin);
        let live_idx = live_peer.as_ref().map(|peer| peer.host_idx);
        let is_local = subject.origin == PeerOrigin::Local
            || live_peer
                .as_ref()
                .is_some_and(|peer| peer.status == PeerStatus::Local);
        let fallback_endpoints: Vec<Endpoint> = if live_idx.is_none() {
            match &subject.origin {
                PeerOrigin::Registry { key } => self
                    .state
                    .host_registry()
                    .get(key.as_str())
                    .map_or_default(|entry| entry.endpoints.clone()),
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if live_idx.is_none() && fallback_endpoints.is_empty() {
            let _ = self.diagnostics.finish(
                generation,
                Err(String::from(
                    "This host was removed. Close and choose another host.",
                )),
            );
            cx.notify();
            return;
        }
        let endpoints = live_idx.map_or(fallback_endpoints.as_slice(), |idx| {
            self.state.peer_endpoints(idx)
        });
        if let Some(expected_fp) = subject.endpoint_fingerprint.as_deref() {
            let current_fp = live_idx.map_or_else(
                || endpoint_fingerprint_for(&fallback_endpoints),
                |idx| self.peer_endpoint_fingerprint(idx, &subject.origin),
            );
            let registry_mismatch = !self.is_demo_source()
                && match &subject.origin {
                    PeerOrigin::Registry { key } => self
                        .state
                        .host_registry()
                        .get(key.as_str())
                        .is_some_and(|entry| {
                            endpoint_fingerprint_for(&entry.endpoints).as_deref()
                                != Some(expected_fp)
                        }),
                    _ => false,
                };
            if current_fp.as_deref() != Some(expected_fp) || registry_mismatch {
                let _ = self.diagnostics.finish(
                    generation,
                    Err(String::from(
                        "This host was replaced or removed. Close and choose another host.",
                    )),
                );
                cx.notify();
                return;
            }
        }
        let snapshot = live_idx.and_then(|idx| self.state.latest_snapshot_for_host(idx));
        let job = plan_diagnostics_job(&DiagnosticsContext {
            label: &subject.label,
            origin: &subject.origin,
            is_local,
            endpoints,
            snapshot,
            demo: self.is_demo_source(),
            registry: self.state.host_registry(),
        });
        match job {
            DiagnosticsJob::Ready(result) => {
                let _ = self.diagnostics.finish(generation, result.map(|r| *r));
            }
            DiagnosticsJob::Live(request, registry) => {
                let task = cx.background_spawn(async move {
                    run_diagnostics_job(&request, &registry, &cancel)
                });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    let _ = this.update(cx, |view, cx| {
                        if view.diagnostics.finish(generation, result) {
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// Host label currently shown in the diagnostics drawer, when open.
    #[must_use]
    pub fn diagnostics_subject_label(&self) -> Option<&str> {
        self.diagnostics.open.then(|| {
            self.diagnostics
                .subject()
                .map(|subject| subject.label.as_str())
        })?
    }

    pub(crate) fn close_diagnostics(&mut self, cx: &mut Context<Self>) {
        if self.diagnostics.close_returning() == DiagnosticsReturnTarget::FleetOverview {
            let snapshot = self.current_fleet_snapshot();
            self.fleet.open = true;
            self.fleet.reconcile(&snapshot);
        }
        cx.notify();
    }

    pub(crate) fn activate_diagnostics_control(
        &mut self,
        control: DiagnosticsControl,
        cx: &mut Context<Self>,
    ) {
        let outcome = self.diagnostics.activate(control);
        self.finish_diagnostics_input(outcome, cx);
    }

    pub(super) fn diagnostics_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        if ev.is_held && matches!(key, "enter" | "escape" | "space") {
            return;
        }
        let command = ks.modifiers.control || ks.modifiers.platform;
        if command && key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.diagnostics.paste(&text);
                cx.notify();
            }
            return;
        }
        let typed = ks
            .key_char
            .as_deref()
            .or_else(|| (key.chars().count() == 1).then_some(key));
        let non_typing_mod = command || (ks.modifiers.alt && !ev.prefer_character_input);
        let outcome = self
            .diagnostics
            .handle_key(key, ks.modifiers.shift, non_typing_mod, typed);
        self.finish_diagnostics_input(outcome, cx);
    }

    fn finish_diagnostics_input(&mut self, outcome: DiagnosticsOutcome, cx: &mut Context<Self>) {
        match outcome {
            DiagnosticsOutcome::Ignored => return,
            DiagnosticsOutcome::Changed => {}
            DiagnosticsOutcome::Close => {
                if self.diagnostics.close_returning() == DiagnosticsReturnTarget::FleetOverview {
                    let snapshot = self.current_fleet_snapshot();
                    self.fleet.open = true;
                    self.fleet.reconcile(&snapshot);
                }
            }
            DiagnosticsOutcome::Refresh => self.refresh_diagnostics(cx),
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use baro_core::diagnostics::{DiagnosticsVerdict, MetricId};
    use baro_core::hosts::PeerStatus;
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::HostId;
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

    use super::*;
    use crate::state::GuiState;
    use crate::theme::{Density, GuiThemeMode};
    use crate::view::TelemetrySource;

    fn mount_demo_multi(
        active_host: usize,
        strip_gpu: bool,
    ) -> (Entity<BaroGuiView>, VisualTestContext) {
        let mut sims = vec![
            SimCollector::with_scenario(11, SimScenario::AgentsMemory),
            SimCollector::with_scenario(7, SimScenario::MlDataloader),
        ];
        let slots = vec![
            (HostId::new("mbp-m4").expect("host"), PeerStatus::Local),
            (
                HostId::new("linux-ml").expect("host"),
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(2),
                },
            ),
        ];
        let mut state = GuiState::with_peers(
            slots,
            active_host,
            GuiThemeMode::Dark,
            Density::Comfortable,
            None,
        );
        for (idx, sim) in sims.iter_mut().enumerate() {
            for mut snap in sim.preseed_history(5) {
                if strip_gpu && idx == active_host {
                    snap.gpus.clear();
                }
                state.push_peer_snapshot(idx, snap);
            }
        }
        let source = TelemetrySource::DemoMulti {
            hosts: sims,
            tick_ms: 60_000,
            last_tick: Instant::now(),
        };
        let mut cx = TestAppContext::single();
        let window = cx.open_window(size(px(1200.0), px(800.0)), |window, cx| {
            BaroGuiView::new(state, source, window, cx)
        });
        let view = window.root(&mut cx).expect("root");
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        vcx.refresh().expect("refresh");
        vcx.run_until_parked();
        (view, vcx)
    }

    fn close(mut vcx: VisualTestContext) {
        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
    }

    #[test]
    fn diagnostics_opens_from_palette_host_header_host_switcher_and_unavailable_metric() {
        let (view, mut vcx) = mount_demo_multi(0, true);

        // 1. Command palette -> "Diagnose host" opens Diagnostics for mbp-m4 (Degraded).
        vcx.simulate_keystrokes("ctrl-k");
        vcx.simulate_keystrokes("d i a g n o s e enter");
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.active_modal_name()),
            Some("diagnostics")
        );
        assert!(vcx.debug_bounds("baro-diagnostics-dialog").is_some());
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.report().map(|r| r.verdict)),
            Some(DiagnosticsVerdict::Degraded)
        );
        // Typing filters logs; Escape closes.
        vcx.simulate_keystrokes("p o w e r");
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.visible_logs().len()),
            1
        );
        vcx.simulate_keystrokes("escape");
        assert_eq!(vcx.read_entity(&view, |v, _| v.active_modal_name()), None);

        // 2. Host header Diagnose action opens Diagnostics cleanly.
        let hdr_btn = vcx
            .debug_bounds("baro-host-diagnose-btn")
            .expect("host diagnose button");
        vcx.simulate_click(hdr_btn.center(), Modifiers::none());
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.active_modal_name()),
            Some("diagnostics")
        );
        vcx.simulate_keystrokes("escape");

        // 3. Unavailable GPU metric row opens Diagnostics focused on MetricId::Gpu.
        let gpu_btn = vcx
            .debug_bounds("baro-subsys-diagnose-2")
            .expect("unavailable GPU diagnose button");
        vcx.simulate_click(gpu_btn.center(), Modifiers::none());
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .diagnostics
                .metric_rows()
                .first()
                .map(|m| m.metric)),
            Some(MetricId::Gpu)
        );
        vcx.simulate_keystrokes("escape");

        // 4. Host switcher (`Panel::Hosts`) diagnoses the highlighted host (`linux-ml`, Healthy).
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.open_host_picker();
                cx.notify();
            });
        });
        vcx.refresh().expect("refresh");
        vcx.simulate_keystrokes("down d");
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.active_modal_name()),
            Some("diagnostics")
        );
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.report().map(|r| r.verdict)),
            Some(DiagnosticsVerdict::Healthy)
        );
        close(vcx);
    }

    #[test]
    fn diagnostics_rejects_refresh_after_saved_host_endpoint_replacement() {
        use baro_core::hosts::{HostEntry, HostRegistry};

        let make_registry = |port: u16| {
            let mut registry = HostRegistry::default();
            registry.upsert(HostEntry {
                label: HostId::new("lab").expect("host"),
                endpoints: vec![
                    Endpoint::parse(&format!("tcp://127.0.0.1:{port}")).expect("endpoint"),
                ],
                icon: None,
            });
            registry
        };

        let (view, mut vcx) = mount_demo_multi(0, false);
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.set_host_registry(make_registry(47621));
                gui.open_diagnostics_from_fleet("registry:lab", cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.active_modal_name()),
            Some("diagnostics")
        );
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.error().map(str::to_owned))
                .as_deref(),
            Some("No sample yet. Wait for the first reading, then refresh.")
        );

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.set_host_registry(make_registry(49999));
                gui.activate_diagnostics_control(DiagnosticsControl::Refresh, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.error().map(str::to_owned))
                .as_deref(),
            Some("This host was replaced or removed. Close and choose another host.")
        );
        close(vcx);
    }

    #[test]
    fn demo_diagnostics_ignores_saved_host_with_matching_label() {
        use baro_core::hosts::{HostEntry, HostRegistry};

        let make_registry = |port: u16| {
            let mut registry = HostRegistry::default();
            registry.upsert(HostEntry {
                label: HostId::new("linux-ml").expect("host"),
                endpoints: vec![
                    Endpoint::parse(&format!("tcp://127.0.0.1:{port}")).expect("endpoint"),
                ],
                icon: None,
            });
            registry
        };

        let (view, mut vcx) = mount_demo_multi(1, false);
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.set_host_registry(make_registry(47621));
                gui.open_diagnostics_from_fleet("registry:linux-ml", cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.error().map(str::to_owned)),
            None
        );
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.report().map(|r| r.verdict)),
            Some(DiagnosticsVerdict::Healthy)
        );

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.set_host_registry(make_registry(49999));
                gui.activate_diagnostics_control(DiagnosticsControl::Refresh, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.error().map(str::to_owned)),
            None
        );
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.diagnostics.report().map(|r| r.verdict)),
            Some(DiagnosticsVerdict::Healthy)
        );
        close(vcx);
    }
}
