use std::cell::RefCell;
use std::io::Write as _;
use std::rc::Rc;
use std::time::Duration;

use gpui::{App, AsyncApp, GraphicalEnvironment, Task, WindowingRequest};

use super::{AppRuntime, TrayEvent, TrayMenuCommand};

#[derive(Default)]
pub(super) enum TrayDisplay {
    #[default]
    Connected,
    GracePeriod {
        _timer: Task<()>,
    },
    Releasing(Task<Option<GraphicalEnvironment>>),
    Retry(GraphicalEnvironment),
}

pub(super) fn schedule_release(runtime: &Rc<RefCell<AppRuntime>>, cx: &App) {
    let Some(env) = cx.graphical_environment() else {
        return;
    };
    if env.wayland_display.is_none() || baro_gui::inherited_wayland_socket() {
        return;
    }

    let weak = Rc::downgrade(runtime);
    let timer = cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_secs(3)).await;
        let Some(runtime) = weak.upgrade() else {
            return;
        };
        cx.update(|cx| {
            let mut rt = runtime.borrow_mut();
            if rt.quitting || rt.open_in_flight || !cx.windows().is_empty() {
                rt.display = TrayDisplay::Connected;
                return;
            }
            let release = cx.request_windowing(WindowingRequest::Headless);
            rt.display =
                TrayDisplay::Releasing(cx.spawn(async move |_| release.await.ok().map(|()| env)));
        });
    });
    runtime.borrow_mut().display = TrayDisplay::GracePeriod { _timer: timer };
}

pub(super) async fn prepare(
    runtime: &Rc<RefCell<AppRuntime>>,
    event: &TrayEvent,
    cx: &mut AsyncApp,
) -> bool {
    if matches!(
        event,
        TrayEvent::SelectHost(_)
            | TrayEvent::MenuAction(
                TrayMenuCommand::Quit
                    | TrayMenuCommand::SelectHost(_)
                    | TrayMenuCommand::SetReadoutMode(_)
            )
    ) {
        return true;
    }

    // A window opened before reconnection would accept input but never draw.
    let display = std::mem::take(&mut runtime.borrow_mut().display);
    let restore = match display {
        TrayDisplay::Connected => return true,
        TrayDisplay::GracePeriod { .. } => None,
        TrayDisplay::Releasing(task) => task.await,
        TrayDisplay::Retry(env) => Some(env),
    };
    if let Some(env) = restore {
        let request = cx.update(|cx| cx.request_windowing(WindowingRequest::Windowed(env.clone())));
        if let Err(error) = request.await {
            let _ = writeln!(
                std::io::stderr().lock(),
                "Could not reopen Baro on Wayland: {error}"
            );
            runtime.borrow_mut().display = TrayDisplay::Retry(env);
            return false;
        }
    }
    // A tray click just after Quick-Glance loses focus can be consumed without opening a window.
    cx.update(|cx| schedule_release(runtime, cx));
    true
}
