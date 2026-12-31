// REASON(2026-12-15): Isolated macOS NSStatusItem and Windows Shell_NotifyIconW FFI boundary (Linux backend stays 100% safe Rust).
#![cfg_attr(any(target_os = "macos", target_os = "windows"), allow(unsafe_code))]

use std::fmt;

use crate::model::{TrayEventQueue, TraySnapshot};

#[cfg(target_os = "macos")]
pub use macos::run_macos_tray_app;

/// Platform-native system tray / menu bar handle owned by the foreground GPUI runtime.
pub struct NativeTrayHandle {
    #[cfg(target_os = "linux")]
    inner: linux::LinuxTrayHandle,
    #[cfg(target_os = "macos")]
    inner: macos::MacTrayHandle,
    #[cfg(target_os = "windows")]
    inner: windows_tray::WinTrayHandle,
}

impl fmt::Debug for NativeTrayHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeTrayHandle").finish_non_exhaustive()
    }
}

impl NativeTrayHandle {
    /// Initializes the host OS tray / menu bar indicator, or returns `None` when unsupported or headless.
    #[must_use]
    pub fn start(initial: TraySnapshot, queue: TrayEventQueue) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            linux::LinuxTrayHandle::start(initial, queue).map(|inner| Self { inner })
        }
        #[cfg(target_os = "macos")]
        {
            macos::MacTrayHandle::start(initial, queue).map(|inner| Self { inner })
        }
        #[cfg(target_os = "windows")]
        {
            windows_tray::WinTrayHandle::start(initial, queue).map(|inner| Self { inner })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = (initial, queue);
            None
        }
    }

    /// Pushes updated health badge, metric readout, tooltip, and menu state to the OS indicator.
    pub fn update(&self, snapshot: TraySnapshot) {
        #[cfg(target_os = "linux")]
        self.inner.update(snapshot);
        #[cfg(target_os = "macos")]
        self.inner.update(snapshot);
        #[cfg(target_os = "windows")]
        self.inner.update(snapshot);
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        let _ = snapshot;
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use zbus::names::BusName;
    use zbus::{Connection, OwnedObjectPath, OwnedVariant, Str, Structure, Variant, interface};

    use crate::model::{
        TrayAnchorPoint, TrayEvent, TrayEventQueue, TrayHealthBadge, TrayMenuCommand, TrayMenuItem,
        TrayMenuRegistry, TraySnapshot, id_to_command, is_host_menu_id,
        render_tray_icon_rgba_outlined, rgba_to_argb32_be,
    };

    const SNI_PATH: &str = "/StatusNotifierItem";
    const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
    const MENU_PATH: &str = "/MenuBar";
    const MENU_IFACE: &str = "com.canonical.dbusmenu";
    const WATCHER_SERVICE: &str = "org.kde.StatusNotifierWatcher";
    const WATCHER_PATH: &str = "/StatusNotifierWatcher";

    enum LinuxTrayCmd {
        Update(TraySnapshot),
        Shutdown,
    }

    struct LinuxTrayState {
        snapshot: TraySnapshot,
        menu_registry: TrayMenuRegistry,
        menu_items: Vec<(i32, TrayMenuItem)>,
        menu_revision: u32,
    }

    type SharedLinuxState = Arc<Mutex<LinuxTrayState>>;
    type SniPixmap = (i32, i32, Vec<u8>);
    type SniToolTip = (String, Vec<SniPixmap>, String, String);
    type DbusMenuNode = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);

    pub(super) struct LinuxTrayHandle {
        tx: Sender<LinuxTrayCmd>,
        thread: Option<JoinHandle<()>>,
    }

    impl LinuxTrayHandle {
        pub(super) fn start(initial: TraySnapshot, queue: TrayEventQueue) -> Option<Self> {
            let mut menu_registry = TrayMenuRegistry::new();
            let menu_items = indexed_menu_entries(&mut menu_registry, &initial);
            let shared = Arc::new(Mutex::new(LinuxTrayState {
                snapshot: initial,
                menu_registry,
                menu_items,
                menu_revision: 1,
            }));
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let (tx, rx) = mpsc::channel();
            // zbus 6 drives a connection on the thread whose `block_on` built it (and on a zbus
            // helper thread between calls), so the tray thread owns the connection end to end.
            let thread = thread::Builder::new()
                .name(String::from("baro-tray-sni"))
                .spawn(move || {
                    let conn = zbus::block_on(connect_and_register(&shared, queue));
                    let registered = conn.is_some();
                    let _ = ready_tx.send(registered);
                    let Some(conn) = conn else {
                        return;
                    };
                    while let Ok(LinuxTrayCmd::Update(next)) = rx.recv() {
                        zbus::block_on(apply_sni_update(&conn, &shared, next));
                    }
                })
                .ok()?;
            if ready_rx.recv().ok() != Some(true) {
                let _ = thread.join();
                return None;
            }
            Some(Self {
                tx,
                thread: Some(thread),
            })
        }

        pub(super) fn update(&self, snapshot: TraySnapshot) {
            let _ = self.tx.send(LinuxTrayCmd::Update(snapshot));
        }
    }

    impl Drop for LinuxTrayHandle {
        fn drop(&mut self) {
            let _ = self.tx.send(LinuxTrayCmd::Shutdown);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    async fn connect_and_register(
        shared: &SharedLinuxState,
        queue: TrayEventQueue,
    ) -> Option<Connection> {
        let conn = zbus::connection::Builder::session()
            .method_timeout(Duration::from_secs(2))
            .build()
            .await
            .ok()?;
        if !has_status_notifier_watcher(&conn).await {
            return None;
        }
        register_item(&conn, shared, queue).await.ok()?;
        Some(conn)
    }

    async fn has_status_notifier_watcher(conn: &Connection) -> bool {
        let Ok(reply) = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &WATCHER_SERVICE,
            )
            .await
        else {
            return false;
        };
        reply.body().deserialize::<bool>().unwrap_or(false)
    }

    async fn register_item(
        conn: &Connection,
        shared: &SharedLinuxState,
        queue: TrayEventQueue,
    ) -> zbus::Result<()> {
        let sni = BaroSniIface {
            state: Arc::clone(shared),
            queue: queue.clone(),
        };
        let menu = BaroDbusMenuIface {
            state: Arc::clone(shared),
            queue,
        };
        conn.object_server().at(SNI_PATH, sni).await?;
        conn.object_server().at(MENU_PATH, menu).await?;

        let unique_tag: String = conn.unique_name().map_or_else(
            || String::from("baro"),
            |name| {
                name.as_str()
                    .chars()
                    .map(|ch| {
                        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                            ch
                        } else {
                            '_'
                        }
                    })
                    .collect()
            },
        );
        let bus_name = format!("org.kde.StatusNotifierItem-{unique_tag}-1");
        conn.request_name(bus_name.as_str()).await?;
        conn.call_method(
            Some(WATCHER_SERVICE),
            WATCHER_PATH,
            Some(WATCHER_SERVICE),
            "RegisterStatusNotifierItem",
            &bus_name,
        )
        .await?;
        Ok(())
    }

    async fn apply_sni_update(conn: &Connection, shared: &SharedLinuxState, next: TraySnapshot) {
        let (icon_changed, tip_changed, status_changed, menu_rev) = {
            let Ok(mut guard) = shared.lock() else {
                return;
            };
            let prev = &guard.snapshot;
            let icon_changed = prev.badge != next.badge;
            let tip_changed = prev.tooltip != next.tooltip || icon_changed;
            let status_changed = (prev.badge == TrayHealthBadge::Healthy)
                != (next.badge == TrayHealthBadge::Healthy);
            let state = &mut *guard;
            state.snapshot = next;
            state.menu_items = indexed_menu_entries(&mut state.menu_registry, &state.snapshot);
            state.menu_revision = state.menu_revision.saturating_add(1);
            (
                icon_changed,
                tip_changed,
                status_changed,
                guard.menu_revision,
            )
        };

        let no_dest: Option<BusName<'_>> = None;
        if icon_changed {
            let _ = conn
                .emit_signal(no_dest.as_ref(), SNI_PATH, SNI_IFACE, "NewIcon", &())
                .await;
        }
        if tip_changed {
            let _ = conn
                .emit_signal(no_dest.as_ref(), SNI_PATH, SNI_IFACE, "NewToolTip", &())
                .await;
        }
        if status_changed {
            let status_str = shared
                .lock()
                .map_or("Active", |g| sni_status_str(g.snapshot.badge));
            let _ = conn
                .emit_signal(
                    no_dest.as_ref(),
                    SNI_PATH,
                    SNI_IFACE,
                    "NewStatus",
                    &status_str,
                )
                .await;
        }
        let _ = conn
            .emit_signal(
                no_dest,
                MENU_PATH,
                MENU_IFACE,
                "LayoutUpdated",
                &(menu_rev, 0_i32),
            )
            .await;
    }

    const fn sni_status_str(badge: TrayHealthBadge) -> &'static str {
        match badge {
            TrayHealthBadge::Healthy => "Active",
            TrayHealthBadge::Pressured | TrayHealthBadge::Stalled => "NeedsAttention",
        }
    }

    fn build_icon_pixmaps(snapshot: &TraySnapshot) -> Vec<SniPixmap> {
        [22_u32, 32_u32]
            .into_iter()
            .map(|px| {
                let rgba = render_tray_icon_rgba_outlined(snapshot.badge, px);
                let argb = rgba_to_argb32_be(&rgba);
                let dim = i32::try_from(px).unwrap_or(22);
                (dim, dim, argb)
            })
            .collect()
    }

    struct BaroSniIface {
        state: SharedLinuxState,
        queue: TrayEventQueue,
    }

    // REASON(2026-12-15): zbus::interface macro requires &self on constant D-Bus property and method handlers.
    #[allow(clippy::unused_self)]
    #[interface(interface = "org.kde.StatusNotifierItem")]
    impl BaroSniIface {
        #[zbus(property)]
        fn category(&self) -> &'static str {
            "SystemServices"
        }

        #[zbus(property)]
        fn id(&self) -> &'static str {
            "baro"
        }

        #[zbus(property)]
        fn title(&self) -> &'static str {
            "Baro"
        }

        #[zbus(property)]
        fn status(&self) -> &'static str {
            self.state
                .lock()
                .map_or("Active", |g| sni_status_str(g.snapshot.badge))
        }

        #[zbus(property)]
        fn icon_name(&self) -> &'static str {
            ""
        }

        #[zbus(property)]
        fn icon_pixmap(&self) -> Vec<SniPixmap> {
            self.state
                .lock()
                .map_or_default(|g| build_icon_pixmaps(&g.snapshot))
        }

        #[zbus(property)]
        fn overlay_icon_name(&self) -> &'static str {
            ""
        }

        #[zbus(property)]
        fn overlay_icon_pixmap(&self) -> Vec<SniPixmap> {
            Vec::new()
        }

        #[zbus(property)]
        fn attention_icon_name(&self) -> &'static str {
            ""
        }

        #[zbus(property)]
        fn attention_icon_pixmap(&self) -> Vec<SniPixmap> {
            Vec::new()
        }

        #[zbus(property)]
        fn attention_movie_name(&self) -> &'static str {
            ""
        }

        #[zbus(property)]
        fn tool_tip(&self) -> SniToolTip {
            let tip = self
                .state
                .lock()
                .map_or_else(|_| String::from("Baro"), |g| g.snapshot.tooltip.clone());
            (String::new(), Vec::new(), String::from("Baro"), tip)
        }

        #[zbus(property)]
        fn menu(&self) -> zbus::fdo::Result<OwnedObjectPath> {
            OwnedObjectPath::try_from(MENU_PATH)
                .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn window_id(&self) -> u32 {
            0
        }

        fn activate(&self, x: i32, y: i32) {
            let anchor = (x != 0 || y != 0).then(|| TrayAnchorPoint::new(x as f32, y as f32));
            self.queue.push(TrayEvent::ToggleQuickGlance(anchor));
        }

        fn secondary_activate(&self, x: i32, y: i32) {
            let _ = (x, y);
            self.queue
                .push(TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay));
        }

        fn context_menu(&self, x: i32, y: i32) {
            let _ = (x, y);
        }

        fn scroll(&self, delta: i32, orientation: &str) {
            let _ = (delta, orientation);
        }
    }

    const SEPARATOR_ID_BASE: i32 = 0x4000_0000;

    fn indexed_menu_entries(
        registry: &mut TrayMenuRegistry,
        snapshot: &TraySnapshot,
    ) -> Vec<(i32, TrayMenuItem)> {
        let mut sep_id = SEPARATOR_ID_BASE;
        registry
            .build_menu(snapshot)
            .into_iter()
            .map(|item| {
                let id = match &item {
                    TrayMenuItem::Separator => {
                        let id = sep_id;
                        sep_id = sep_id.saturating_add(1);
                        id
                    }
                    TrayMenuItem::Action { id, .. } => i32::try_from(*id).unwrap_or(i32::MAX),
                };
                (id, item)
            })
            .collect()
    }

    fn menu_item_props(item: &TrayMenuItem) -> HashMap<String, OwnedVariant> {
        let mut props = HashMap::new();
        match item {
            TrayMenuItem::Separator => {
                props.insert(
                    String::from("type"),
                    OwnedVariant::from(Str::from("separator")),
                );
                props
            }
            TrayMenuItem::Action { id, label, checked } => {
                props.insert(
                    String::from("label"),
                    OwnedVariant::from(Str::from(label.as_str())),
                );
                props.insert(String::from("enabled"), OwnedVariant::from(true));
                props.insert(String::from("visible"), OwnedVariant::from(true));
                let checkable = is_host_menu_id(*id)
                    || !matches!(
                        id_to_command(*id),
                        Some(
                            TrayMenuCommand::OpenMainWindow
                                | TrayMenuCommand::ToggleQuickGlance
                                | TrayMenuCommand::Quit
                        )
                    );
                if checkable {
                    props.insert(
                        String::from("toggle-type"),
                        OwnedVariant::from(Str::from("checkmark")),
                    );
                    props.insert(
                        String::from("toggle-state"),
                        OwnedVariant::from(i32::from(*checked)),
                    );
                }
                props
            }
        }
    }

    fn build_dbus_menu_children(entries: &[(i32, TrayMenuItem)]) -> Vec<OwnedVariant> {
        let mut out = Vec::new();
        for (id, item) in entries {
            let props = menu_item_props(item);
            let tuple = Structure::from((*id, props, Vec::<OwnedVariant>::new()));
            if let Ok(val) = OwnedVariant::try_from(Variant::from(tuple)) {
                out.push(val);
            }
        }
        out
    }

    fn root_menu_props() -> HashMap<String, OwnedVariant> {
        let mut props = HashMap::new();
        props.insert(
            String::from("children-display"),
            OwnedVariant::from(Str::from("submenu")),
        );
        props
    }

    struct BaroDbusMenuIface {
        state: SharedLinuxState,
        queue: TrayEventQueue,
    }

    // REASON(2026-12-15): zbus::interface macro requires &self on constant D-Bus property and method handlers.
    #[allow(clippy::unused_self)]
    #[interface(interface = "com.canonical.dbusmenu")]
    impl BaroDbusMenuIface {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn text_direction(&self) -> &'static str {
            "ltr"
        }

        #[zbus(property)]
        fn status(&self) -> &'static str {
            "normal"
        }

        #[zbus(property)]
        fn icon_theme_path(&self) -> Vec<String> {
            Vec::new()
        }

        fn get_layout(
            &self,
            parent_id: i32,
            recursion_depth: i32,
            property_names: Vec<String>,
        ) -> zbus::fdo::Result<(u32, DbusMenuNode)> {
            drop(property_names);
            let Ok(guard) = self.state.lock() else {
                return Err(zbus::fdo::Error::Failed(String::from("lock poisoned")));
            };
            let rev = guard.menu_revision;
            if parent_id != 0 {
                let mut props = HashMap::new();
                if let Some((item_id, item)) =
                    guard.menu_items.iter().find(|(id, _)| *id == parent_id)
                {
                    return Ok((rev, (*item_id, menu_item_props(item), Vec::new())));
                }
                props.insert(String::from("visible"), OwnedVariant::from(false));
                return Ok((rev, (parent_id, props, Vec::new())));
            }
            let children = if recursion_depth == 0 {
                Vec::new()
            } else {
                build_dbus_menu_children(&guard.menu_items)
            };
            Ok((rev, (0, root_menu_props(), children)))
        }

        fn get_group_properties(
            &self,
            ids: Vec<i32>,
            property_names: Vec<String>,
        ) -> zbus::fdo::Result<Vec<(i32, HashMap<String, OwnedVariant>)>> {
            drop(property_names);
            let Ok(guard) = self.state.lock() else {
                return Err(zbus::fdo::Error::Failed(String::from("lock poisoned")));
            };
            let mut result = Vec::new();
            for id in ids {
                if id == 0 {
                    result.push((0, root_menu_props()));
                    continue;
                }
                if let Some((_, item)) = guard.menu_items.iter().find(|(item_id, _)| *item_id == id)
                {
                    result.push((id, menu_item_props(item)));
                }
            }
            Ok(result)
        }

        fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedVariant> {
            let Ok(guard) = self.state.lock() else {
                return Err(zbus::fdo::Error::Failed(String::from("lock poisoned")));
            };
            if id == 0 {
                return root_menu_props()
                    .remove(name)
                    .ok_or_else(|| zbus::fdo::Error::Failed(String::from("missing property")));
            }
            for (item_id, item) in &guard.menu_items {
                if *item_id == id {
                    return menu_item_props(item)
                        .remove(name)
                        .ok_or_else(|| zbus::fdo::Error::Failed(String::from("missing property")));
                }
            }
            Err(zbus::fdo::Error::Failed(String::from("unknown menu id")))
        }

        fn event(&self, id: i32, event_id: &str, data: OwnedVariant, timestamp: u32) {
            let _ = (data, timestamp);
            if event_id == "clicked"
                && let Ok(raw_id) = u32::try_from(id)
                && let Some(ev) = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|guard| guard.menu_registry.resolve_event(raw_id))
            {
                self.queue.push(ev);
            }
        }

        fn event_group(&self, events: Vec<(i32, String, OwnedVariant, u32)>) -> Vec<i32> {
            let resolved: Vec<TrayEvent> = {
                let Ok(guard) = self.state.lock() else {
                    return Vec::new();
                };
                events
                    .into_iter()
                    .filter_map(|(id, event_id, _, _)| {
                        (event_id == "clicked")
                            .then(|| u32::try_from(id).ok())
                            .flatten()
                            .and_then(|raw_id| guard.menu_registry.resolve_event(raw_id))
                    })
                    .collect()
            };
            for ev in resolved {
                self.queue.push(ev);
            }
            Vec::new()
        }

        fn about_to_show(&self, id: i32) -> bool {
            let _ = id;
            false
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::rc::Rc;

    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::AnyObject;
    use objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
    };
    use objc2_app_kit::{
        NSAppearanceCustomization as _, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSApplication, NSApplicationActivationPolicy, NSCellImagePosition, NSControlStateValueOff,
        NSControlStateValueOn, NSEventMask, NSEventModifierFlags, NSEventType, NSImage,
        NSImageScaling, NSMenu, NSMenuItem, NSScreen, NSStatusBar, NSStatusBarButton, NSStatusItem,
        NSVariableStatusItemLength, NSView,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{
        NSArray, NSData, NSDate, NSDefaultRunLoopMode, NSInteger, NSNumber, NSObject,
        NSObjectProtocol, NSString,
    };

    use crate::model::{
        TrayAnchorPoint, TrayEvent, TrayEventQueue, TrayHealthBadge, TrayMenuItem,
        TrayMenuRegistry, TraySnapshot, encode_rgba_png, render_tray_icon_rgba,
    };

    struct MacTrayIvars {
        queue: TrayEventQueue,
        snapshot: Rc<RefCell<TraySnapshot>>,
        menu_registry: RefCell<TrayMenuRegistry>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and `BaroTrayTarget` does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = MacTrayIvars]
        struct BaroTrayTarget;

        // SAFETY: `BaroTrayTarget` conforms strictly to `NSObjectProtocol` on the AppKit main thread.
        unsafe impl NSObjectProtocol for BaroTrayTarget {}

        impl BaroTrayTarget {
            // SAFETY: Action signature `(id)sender` matches AppKit target/action dispatch for `NSStatusBarButton`.
            #[unsafe(method(baroTrayClicked:))]
            fn baro_tray_clicked(&self, sender: Option<&AnyObject>) {
                let mtm = MainThreadMarker::from(self);
                let queue = self.ivars().queue.clone();
                let snapshot = self.ivars().snapshot.borrow().clone();
                handle_tray_click(mtm, self, sender, &snapshot, &queue);
            }

            // SAFETY: Action signature `(id)sender` matches AppKit target/action dispatch for `NSMenuItem`.
            #[unsafe(method(baroTrayMenuAction:))]
            fn baro_tray_menu_action(&self, sender: Option<&AnyObject>) {
                let Some(item) = sender.and_then(|obj| obj.downcast_ref::<NSMenuItem>()) else {
                    return;
                };
                if let Ok(id) = u32::try_from(item.tag())
                    && let Some(ev) = self.ivars().menu_registry.borrow().resolve_event(id)
                {
                    self.ivars().queue.push(ev);
                }
            }
        }
    );

    impl BaroTrayTarget {
        fn new(
            mtm: MainThreadMarker,
            queue: TrayEventQueue,
            snapshot: Rc<RefCell<TraySnapshot>>,
        ) -> Retained<Self> {
            let mut menu_registry = TrayMenuRegistry::new();
            menu_registry.sync(&snapshot.borrow());
            let this = Self::alloc(mtm).set_ivars(MacTrayIvars {
                queue,
                snapshot,
                menu_registry: RefCell::new(menu_registry),
            });
            // SAFETY: Calling designated initializer `init` on newly allocated `NSObject` subclass on the main thread.
            unsafe { msg_send![super(this), init] }
        }
    }

    struct MacAppearanceObserverIvars {
        snapshot: Rc<RefCell<TraySnapshot>>,
    }

    define_class!(
        // SAFETY: `NSView` subclassing requires `MainThreadOnly` and has no custom `Drop`.
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[ivars = MacAppearanceObserverIvars]
        struct BaroAppearanceObserver;

        impl BaroAppearanceObserver {
            // SAFETY: Standard AppKit `NSView` callback invoked synchronously on the main thread when effective appearance changes.
            #[unsafe(method(viewDidChangeEffectiveAppearance))]
            fn view_did_change_effective_appearance(&self) {
                // SAFETY: Forwarding appearance notification to superclass `NSView`.
                let _: () = unsafe { msg_send![super(self), viewDidChangeEffectiveAppearance] };
                // SAFETY: Reading live superview on the AppKit main thread inside a view callback.
                if let Some(superview) = unsafe { self.superview() }
                    && let Ok(button) = superview.downcast::<NSStatusBarButton>()
                {
                    let snapshot = self.ivars().snapshot.borrow().clone();
                    if snapshot.badge != TrayHealthBadge::Healthy {
                        apply_button_snapshot(&button, &snapshot);
                    }
                }
            }
        }
    );

    impl BaroAppearanceObserver {
        fn new(mtm: MainThreadMarker, snapshot: Rc<RefCell<TraySnapshot>>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(MacAppearanceObserverIvars { snapshot });
            let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
            // SAFETY: Calling designated initializer `initWithFrame:` on newly allocated `NSView` subclass on the main thread.
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }
    }

    pub(super) struct MacTrayHandle {
        item: Retained<NSStatusItem>,
        target: Retained<BaroTrayTarget>,
        observer: Option<Retained<BaroAppearanceObserver>>,
        mtm: MainThreadMarker,
    }

    impl MacTrayHandle {
        pub(super) fn start(initial: TraySnapshot, queue: TrayEventQueue) -> Option<Self> {
            let mtm = MainThreadMarker::new()?;
            let status_bar = NSStatusBar::systemStatusBar();
            let item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
            if let Some(button) = item.button(mtm) {
                apply_button_snapshot(&button, &initial);
            }
            let shared_snapshot = Rc::new(RefCell::new(initial));
            let target = BaroTrayTarget::new(mtm, queue, Rc::clone(&shared_snapshot));

            let observer = if let Some(button) = item.button(mtm) {
                button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
                let target_obj: &AnyObject = (**target).as_ref();
                // SAFETY: `target` stays retained by `MacTrayHandle` for the lifetime of `item` and is cleared on `Drop`.
                unsafe {
                    button.setTarget(Some(target_obj));
                    button.setAction(Some(sel!(baroTrayClicked:)));
                }
                let obs = BaroAppearanceObserver::new(mtm, shared_snapshot);
                button.addSubview(&obs);
                Some(obs)
            } else {
                None
            };

            Some(Self {
                item,
                target,
                observer,
                mtm,
            })
        }

        pub(super) fn update(&self, snapshot: TraySnapshot) {
            *self.target.ivars().snapshot.borrow_mut() = snapshot;
            let current = self.target.ivars().snapshot.borrow().clone();
            self.target
                .ivars()
                .menu_registry
                .borrow_mut()
                .sync(&current);
            if let Some(button) = self.item.button(self.mtm) {
                apply_button_snapshot(&button, &current);
            }
        }
    }

    impl Drop for MacTrayHandle {
        fn drop(&mut self) {
            if let Some(observer) = &self.observer {
                observer.removeFromSuperview();
            }
            if let Some(button) = self.item.button(self.mtm) {
                // SAFETY: Clear target and action selector before removing `NSStatusItem` from the status bar.
                unsafe {
                    button.setTarget(None);
                    button.setAction(None);
                }
            }
            NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
        }
    }

    fn button_uses_dark_menubar(button: &NSStatusBarButton, fallback: bool) -> bool {
        // SAFETY: `NSAppearanceNameAqua` and `NSAppearanceNameDarkAqua` are static AppKit string constants.
        let (aqua, dark_aqua) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
        let names = NSArray::from_slice(&[aqua, dark_aqua]);
        button
            .effectiveAppearance()
            .bestMatchFromAppearancesWithNames(&names)
            .map_or(fallback, |matched| &*matched == dark_aqua)
    }

    fn apply_button_snapshot(button: &NSStatusBarButton, snapshot: &TraySnapshot) {
        autoreleasepool(|_| {
            // macOS menu bar polarity tracks wallpaper luminance behind the status bar, not app mode.
            let dark_menubar = button_uses_dark_menubar(button, snapshot.dark_panel);
            let rgba = render_tray_icon_rgba(snapshot.badge, 36, dark_menubar);
            let png = encode_rgba_png(&rgba, 36, 36);
            let data = NSData::with_bytes(&png);
            if let Some(img) = NSImage::initWithData(NSImage::alloc(), &data) {
                img.setSize(CGSize::new(18.0, 18.0));
                img.setTemplate(snapshot.badge == TrayHealthBadge::Healthy);
                button.setImage(Some(&img));
                button.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            }
            let title_str = NSString::from_str(&snapshot.menu_bar_title);
            button.setTitle(&title_str);
            if snapshot.menu_bar_title.is_empty() {
                button.setImagePosition(NSCellImagePosition::ImageOnly);
            } else {
                button.setImagePosition(NSCellImagePosition::ImageLeft);
                button.setImageHugsTitle(true);
            }
            let tip_str = NSString::from_str(&snapshot.tooltip);
            button.setToolTip(Some(&tip_str));
        });
    }

    fn handle_tray_click(
        mtm: MainThreadMarker,
        target: &BaroTrayTarget,
        sender: Option<&AnyObject>,
        snapshot: &TraySnapshot,
        queue: &TrayEventQueue,
    ) {
        autoreleasepool(|_| {
            let button = sender.and_then(|obj| obj.downcast_ref::<NSStatusBarButton>());
            let app = NSApplication::sharedApplication(mtm);
            let is_context_click = app.currentEvent().is_some_and(|ev| {
                ev.r#type() == NSEventType::RightMouseUp
                    || ev.modifierFlags().contains(NSEventModifierFlags::Control)
            });

            if is_context_click {
                let entries = target
                    .ivars()
                    .menu_registry
                    .borrow_mut()
                    .build_menu(snapshot);
                let menu = NSMenu::new(mtm);
                let empty = NSString::from_str("");
                for entry in entries {
                    match entry {
                        TrayMenuItem::Separator => {
                            menu.addItem(&NSMenuItem::separatorItem(mtm));
                        }
                        TrayMenuItem::Action { id, label, checked } => {
                            let title = NSString::from_str(&label);
                            // SAFETY: `initWithTitle:action:keyEquivalent:` initializes a menu item on the main thread targeted at `target`.
                            let item = unsafe {
                                NSMenuItem::initWithTitle_action_keyEquivalent(
                                    NSMenuItem::alloc(mtm),
                                    &title,
                                    Some(sel!(baroTrayMenuAction:)),
                                    &empty,
                                )
                            };
                            item.setTag(NSInteger::try_from(id).unwrap_or(0));
                            item.setState(if checked {
                                NSControlStateValueOn
                            } else {
                                NSControlStateValueOff
                            });
                            let target_obj: &AnyObject = target.as_ref();
                            // SAFETY: `target` stays alive while the popup menu runs synchronously on the main thread.
                            unsafe {
                                item.setTarget(Some(target_obj));
                            }
                            menu.addItem(&item);
                        }
                    }
                }
                let loc = button.map_or(CGPoint::new(0.0, 0.0), |btn| {
                    CGPoint::new(0.0, btn.bounds().size.height + 4.0)
                });
                let view_ref: Option<&NSView> = button.map(AsRef::as_ref);
                menu.popUpMenuPositioningItem_atLocation_inView(None, loc, view_ref);
                return;
            }

            let anchor = button.and_then(|btn| btn.window()).map(|win| {
                let frame = win.frame();
                let screen = win
                    .screen()
                    .or_else(|| NSScreen::screens(mtm).firstObject());
                let (screen_frame, display_id) = match screen {
                    Some(scr) => {
                        let sf = scr.frame();
                        let key = NSString::from_str("NSScreenNumber");
                        let did = scr
                            .deviceDescription()
                            .objectForKey(&key)
                            .and_then(|val| val.downcast::<NSNumber>().ok())
                            .map(|num| u64::from(num.unsignedIntValue()));
                        (sf, did)
                    }
                    None => (frame, None),
                };
                TrayAnchorPoint {
                    x: (frame.origin.x - screen_frame.origin.x + frame.size.width * 0.5) as f32,
                    y: ((screen_frame.origin.y + screen_frame.size.height) - frame.origin.y) as f32,
                    display_id,
                }
            });
            queue.push(TrayEvent::ToggleQuickGlance(anchor));
        });
    }

    /// Runs a standalone accessory-mode AppKit event loop hosting the macOS menu bar item.
    pub fn run_macos_tray_app(
        initial: TraySnapshot,
        queue: TrayEventQueue,
        mut step: impl FnMut(&mut dyn FnMut(TraySnapshot)) -> bool,
    ) -> bool {
        let Some(mtm) = MainThreadMarker::new() else {
            return false;
        };
        let app = NSApplication::sharedApplication(mtm);
        let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let Some(handle) = MacTrayHandle::start(initial, queue) else {
            return false;
        };
        app.finishLaunching();

        // SAFETY: `NSDefaultRunLoopMode` is a static immutable Foundation string constant.
        let run_mode = unsafe { NSDefaultRunLoopMode };
        let mut update = |next: TraySnapshot| handle.update(next);
        loop {
            let keep_running = autoreleasepool(|_| {
                let until = NSDate::dateWithTimeIntervalSinceNow(0.15);
                if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&until),
                    run_mode,
                    true,
                ) {
                    app.sendEvent(&event);
                    while let Some(next_event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                        NSEventMask::Any,
                        None,
                        run_mode,
                        true,
                    ) {
                        app.sendEvent(&next_event);
                    }
                }
                step(&mut update)
            });
            if !keep_running {
                break;
            }
        }
        true
    }
}

#[cfg(target_os = "windows")]
mod windows_tray {
    use core::cell::{Cell, RefCell};
    use core::ffi::c_void;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, TRUE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, GetDC, GetDeviceCaps, LOGPIXELSX, MONITOR_DEFAULTTONEAREST, MonitorFromPoint,
        ReleaseDC,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFY_ICON_DATA_FLAGS,
        NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
        GetMessageW, GetWindowLongPtrW, HICON, ICONINFO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG,
        PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
        SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenuEx, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
        WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE,
        WNDCLASSEXW,
    };
    use windows::core::{PCWSTR, w};

    use crate::model::{
        TrayAnchorPoint, TrayEvent, TrayEventQueue, TrayHealthBadge, TrayMenuItem,
        TrayMenuRegistry, TrayReadoutMode, TraySnapshot, render_tray_icon_rgba, rgba_to_bgra,
    };

    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_UPDATE: u32 = WM_APP + 2;
    const TRAY_ICON_UID: u32 = 1;
    const TRAY_ICON_SIZE: u32 = 32;
    const TRAY_MASK_BYTES: usize =
        (TRAY_ICON_SIZE as usize).div_ceil(16) * 2 * (TRAY_ICON_SIZE as usize);

    fn clone_snapshot(shared: &Arc<Mutex<TraySnapshot>>) -> TraySnapshot {
        shared.lock().map_or_else(
            |_| TraySnapshot {
                badge: TrayHealthBadge::Healthy,
                readout_mode: TrayReadoutMode::Off,
                menu_bar_title: String::new(),
                tooltip: String::from("Baro"),
                hud_active: false,
                dark_panel: true,
                peers: Vec::new(),
            },
            |g| g.clone(),
        )
    }

    fn win32_monitor_metrics_at(pt: POINT) -> (f32, Option<u64>) {
        // SAFETY: Queries monitor handle for `pt` (`MONITOR_DEFAULTTONEAREST` returns a valid handle or invalid zero handle).
        let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
        let display_id = (!monitor.is_invalid())
            .then(|| u64::try_from(monitor.0.addr()).ok())
            .flatten();
        if !monitor.is_invalid() {
            let mut dpi_x = 0_u32;
            let mut dpi_y = 0_u32;
            // SAFETY: `monitor` is valid and `dpi_x`/`dpi_y` point to writable stack `u32` storage.
            if unsafe {
                GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y)
            }
            .is_ok()
                && dpi_x > 0
            {
                return ((dpi_x as f32 / 96.0).max(1.0), display_id);
            }
        }
        // SAFETY: Acquires and releases the screen DC to query system DPI scaling as fallback.
        let dpi = unsafe {
            let hdc = GetDC(None);
            let dpi = GetDeviceCaps(Some(hdc), LOGPIXELSX);
            let _ = ReleaseDC(None, hdc);
            dpi
        };
        let scale = if dpi > 0 {
            (dpi as f32 / 96.0).max(1.0)
        } else {
            1.0
        };
        (scale, display_id)
    }

    fn win32_taskbar_uses_dark_theme(fallback: bool) -> bool {
        let mut value = 0_u32;
        let mut size = u32::try_from(size_of::<u32>()).unwrap_or(4);
        // SAFETY: Reads a single stack `u32` DWORD from `HKCU\...\Personalize\SystemUsesLightTheme` using static UTF-16 literals and exact buffer size.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                w!("SystemUsesLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast::<c_void>()),
                Some(&raw mut size),
            )
        };
        if status == ERROR_SUCCESS {
            value == 0
        } else {
            fallback
        }
    }

    fn is_immersive_color_set(lparam: LPARAM) -> bool {
        let ptr = lparam.0 as *const u16;
        if ptr.is_null() || !ptr.is_aligned() {
            return false;
        }
        let section = PCWSTR::from_raw(ptr);
        // SAFETY: For `WM_SETTINGCHANGE` with `wParam == 0`, a non-null aligned `lparam` points to a NUL-terminated UTF-16 section name.
        let wide = unsafe { section.as_wide() };
        wide.iter().copied().eq("ImmersiveColorSet".encode_utf16())
    }

    struct WinTrayProcState {
        shared: Arc<Mutex<TraySnapshot>>,
        queue: TrayEventQueue,
        menu_registry: RefCell<TrayMenuRegistry>,
        hicon: Cell<Option<HICON>>,
        taskbar_dark: Cell<bool>,
        taskbar_created_msg: u32,
    }

    pub(super) struct WinTrayHandle {
        hwnd_raw: usize,
        shared: Arc<Mutex<TraySnapshot>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WinTrayHandle {
        pub(super) fn start(initial: TraySnapshot, queue: TrayEventQueue) -> Option<Self> {
            let shared = Arc::new(Mutex::new(initial));
            let shared_thread = Arc::clone(&shared);
            let (ready_tx, ready_rx) = mpsc::channel();

            let thread = thread::Builder::new()
                .name(String::from("baro-tray-win32"))
                .spawn(move || run_win32_tray_loop(shared_thread, queue, &ready_tx))
                .ok()?;

            if let Ok(Some(hwnd_raw)) = ready_rx.recv() {
                Some(Self {
                    hwnd_raw,
                    shared,
                    thread: Some(thread),
                })
            } else {
                let _ = thread.join();
                None
            }
        }

        pub(super) fn update(&self, snapshot: TraySnapshot) {
            if let Ok(mut guard) = self.shared.lock() {
                *guard = snapshot;
            }
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            // SAFETY: Posting `WM_TRAY_UPDATE` asynchronously to our own living message window wakes the Win32 loop cleanly.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_TRAY_UPDATE, WPARAM(0), LPARAM(0)) };
        }
    }

    impl Drop for WinTrayHandle {
        fn drop(&mut self) {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            // SAFETY: Posting `WM_CLOSE` causes the Win32 tray thread to delete the icon, destroy `hwnd`, and exit its loop.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn run_win32_tray_loop(
        shared: Arc<Mutex<TraySnapshot>>,
        queue: TrayEventQueue,
        ready_tx: &mpsc::Sender<Option<usize>>,
    ) {
        // SAFETY: Passing `None` returns the current executable's `HMODULE`.
        let Ok(hmod) = (unsafe { GetModuleHandleW(None) }) else {
            let _ = ready_tx.send(None);
            return;
        };
        let hinst = hmod.into();
        let class_name = w!("BaroTrayMessageWindow");
        let wnd_class = WNDCLASSEXW {
            cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst,
            lpszClassName: class_name,
            ..Default::default()
        };
        // SAFETY: `wnd_class` uses a valid `'static` class name and window procedure pointer.
        let _atom = unsafe { RegisterClassExW(&raw const wnd_class) };

        // SAFETY: Creates a dedicated hidden top-level helper window (never shown) so `TaskbarCreated` broadcasts arrive.
        let Ok(hwnd) = (unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                w!("BaroTray"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst),
                None,
            )
        }) else {
            let _ = ready_tx.send(None);
            return;
        };

        let snapshot = clone_snapshot(&shared);
        let mut menu_registry = TrayMenuRegistry::new();
        menu_registry.sync(&snapshot);
        let taskbar_dark = win32_taskbar_uses_dark_theme(snapshot.dark_panel);
        let initial_icon = create_tray_hicon(&snapshot, taskbar_dark);
        // SAFETY: `RegisterWindowMessageW` takes a NUL-terminated static UTF-16 string.
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let mut state = WinTrayProcState {
            shared,
            queue,
            menu_registry: RefCell::new(menu_registry),
            hicon: Cell::new(initial_icon),
            taskbar_dark: Cell::new(taskbar_dark),
            taskbar_created_msg,
        };

        // SAFETY: `state` remains pinned on this thread's stack until after `GetMessageW` exits and `GWLP_USERDATA` is reset to 0.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw mut state) as isize);
        }

        if !shell_notify_icon(hwnd, NIM_ADD, state.hicon.get(), &snapshot.tooltip) {
            // SAFETY: Cleanup after failed initial `NIM_ADD`.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if let Some(icon) = state.hicon.take() {
                    let _ = DestroyIcon(icon);
                }
                let _ = DestroyWindow(hwnd);
            }
            let _ = ready_tx.send(None);
            return;
        }

        let _ = ready_tx.send(Some(hwnd.0 as usize));

        let mut msg = MSG::default();
        // SAFETY: Standard Win32 message pump for this thread's helper `hwnd`; stops on `0` (`WM_QUIT`) or `-1` error.
        while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
            // SAFETY: Translating and dispatching valid retrieved Win32 message.
            unsafe {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }

        // SAFETY: Loop exited; clear `GWLP_USERDATA` pointer and ensure tray icon and `HICON` are destroyed.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = shell_notify_icon(hwnd, NIM_DELETE, None, "");
            if let Some(icon) = state.hicon.take() {
                let _ = DestroyIcon(icon);
            }
        }
    }

    // SAFETY: Standard Win32 window procedure invoked synchronously on `baro-tray-win32` during `DispatchMessageW`.
    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: Reads `GWLP_USERDATA` installed for this thread-local `hwnd`.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WinTrayProcState;
        if ptr.is_null() {
            // SAFETY: Forwarding messages without user data to `DefWindowProcW`.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        // SAFETY: `ptr` points to live stack `WinTrayProcState` owned by this thread while the message loop runs; shared `&` avoids re-entrant aliasing UB during modal menu loops.
        let state = unsafe { &*ptr };

        if msg == WM_TRAY_CALLBACK {
            let event_msg = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
            if event_msg == WM_LBUTTONUP {
                let mut pt = POINT::default();
                // SAFETY: Reading cursor coordinates on left-click into stack `POINT`.
                let ok = unsafe { GetCursorPos(&raw mut pt) }.is_ok();
                let anchor = ok.then(|| {
                    let (scale, display_id) = win32_monitor_metrics_at(pt);
                    TrayAnchorPoint {
                        x: pt.x as f32 / scale,
                        y: pt.y as f32 / scale,
                        display_id,
                    }
                });
                state.queue.push(TrayEvent::ToggleQuickGlance(anchor));
            } else if event_msg == WM_RBUTTONUP || event_msg == WM_CONTEXTMENU {
                show_win32_context_menu(hwnd, state);
            }
            return LRESULT(0);
        }

        if msg == WM_TRAY_UPDATE {
            let snapshot = clone_snapshot(&state.shared);
            state.menu_registry.borrow_mut().sync(&snapshot);
            refresh_win32_tray_icon(hwnd, state, &snapshot, NIM_MODIFY);
            return LRESULT(0);
        }

        if msg == WM_SETTINGCHANGE && wparam.0 == 0 && is_immersive_color_set(lparam) {
            let snapshot = clone_snapshot(&state.shared);
            let next_dark = win32_taskbar_uses_dark_theme(snapshot.dark_panel);
            if next_dark != state.taskbar_dark.replace(next_dark) {
                refresh_win32_tray_icon(hwnd, state, &snapshot, NIM_MODIFY);
            }
            return LRESULT(0);
        }

        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            let snapshot = clone_snapshot(&state.shared);
            state
                .taskbar_dark
                .set(win32_taskbar_uses_dark_theme(snapshot.dark_panel));
            refresh_win32_tray_icon(hwnd, state, &snapshot, NIM_ADD);
            return LRESULT(0);
        }

        if msg == WM_CLOSE {
            let _ = shell_notify_icon(hwnd, NIM_DELETE, None, "");
            // SAFETY: Destroying message window stops the loop cleanly via `WM_DESTROY` -> `PostQuitMessage`.
            let _ = unsafe { DestroyWindow(hwnd) };
            return LRESULT(0);
        }

        if msg == WM_DESTROY {
            // SAFETY: Signals `GetMessageW` loop termination on this worker thread.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }

        // SAFETY: Forward unhandled messages to `DefWindowProcW`.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn show_win32_context_menu(hwnd: HWND, state: &WinTrayProcState) {
        let snapshot = clone_snapshot(&state.shared);
        let items = state.menu_registry.borrow_mut().build_menu(&snapshot);
        let queue = state.queue.clone();
        // SAFETY: Creates a native Win32 popup menu handle for synchronous tracking.
        let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        for item in items {
            match item {
                TrayMenuItem::Separator => {
                    // SAFETY: Appends menu separator to valid `hmenu`.
                    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) };
                }
                TrayMenuItem::Action { id, label, checked } => {
                    let flags = if checked {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let mut wide: Vec<u16> = label.encode_utf16().collect();
                    wide.push(0);
                    // SAFETY: `wide` is NUL-terminated UTF-16 valid across `AppendMenuW`.
                    let _ = unsafe {
                        AppendMenuW(
                            hmenu,
                            flags,
                            usize::try_from(id).unwrap_or(0),
                            PCWSTR(wide.as_ptr()),
                        )
                    };
                }
            }
        }
        let mut pt = POINT::default();
        // SAFETY: `GetCursorPos` writes cursor screen coordinates into `pt`.
        let _ = unsafe { GetCursorPos(&raw mut pt) };
        // SAFETY: Win32 tray menu requirement so clicking away dismisses the menu cleanly.
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
        // SAFETY: Tracks popup menu synchronously and returns selected item ID (`TPM_RETURNCMD`).
        let selected = unsafe {
            TrackPopupMenuEx(
                hmenu,
                TPM_RETURNCMD.0 | TPM_RIGHTBUTTON.0 | TPM_NONOTIFY.0,
                pt.x,
                pt.y,
                hwnd,
                None,
            )
        };
        // SAFETY: Required post-menu `WM_NULL` nudge and menu handle cleanup.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(hmenu);
        }
        if let Ok(raw_id) = u32::try_from(selected.0)
            && raw_id > 0
        {
            let latest = clone_snapshot(&state.shared);
            let mut registry = state.menu_registry.borrow_mut();
            registry.sync(&latest);
            if let Some(ev) = registry.resolve_event(raw_id) {
                drop(registry);
                queue.push(ev);
            }
        }
    }

    fn refresh_win32_tray_icon(
        hwnd: HWND,
        state: &WinTrayProcState,
        snapshot: &TraySnapshot,
        message: NOTIFY_ICON_MESSAGE,
    ) {
        let next_icon = create_tray_hicon(snapshot, state.taskbar_dark.get());
        let _ = shell_notify_icon(
            hwnd,
            message,
            next_icon.or_else(|| state.hicon.get()),
            &snapshot.tooltip,
        );
        if let Some(icon) = next_icon
            && let Some(old) = state.hicon.replace(Some(icon))
        {
            // SAFETY: Destroys prior `HICON` after replacing it in the notification area.
            let _ = unsafe { DestroyIcon(old) };
        }
    }

    fn shell_notify_icon(
        hwnd: HWND,
        message: NOTIFY_ICON_MESSAGE,
        hicon: Option<HICON>,
        tooltip: &str,
    ) -> bool {
        let mut nid = NOTIFYICONDATAW {
            cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
            hWnd: hwnd,
            uID: TRAY_ICON_UID,
            uFlags: NIF_MESSAGE
                | NIF_TIP
                | if hicon.is_some() {
                    NIF_ICON
                } else {
                    NOTIFY_ICON_DATA_FLAGS(0)
                },
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: hicon.unwrap_or_default(),
            ..Default::default()
        };
        for (dst, ch) in nid.szTip.iter_mut().take(127).zip(tooltip.encode_utf16()) {
            *dst = ch;
        }
        // SAFETY: `nid` is zero-initialized with exact `cbSize` and NUL-terminated `szTip`.
        unsafe { Shell_NotifyIconW(message, &raw const nid) }.as_bool()
    }

    fn create_tray_hicon(snapshot: &TraySnapshot, dark_taskbar: bool) -> Option<HICON> {
        let rgba = render_tray_icon_rgba(snapshot.badge, TRAY_ICON_SIZE, dark_taskbar);
        let bgra = rgba_to_bgra(&rgba);
        let dim = i32::try_from(TRAY_ICON_SIZE).unwrap_or(32);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
                biWidth: dim,
                biHeight: -dim,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut c_void = core::ptr::null_mut();
        // SAFETY: Screen DC is released immediately after creating the DIB section.
        let hdc = unsafe { GetDC(None) };
        // SAFETY: Creating a top-down 32bpp DIB section matching `bmi`; `bits_ptr` points to pixel storage.
        let hbm_color = unsafe {
            CreateDIBSection(
                Some(hdc),
                &raw const bmi,
                DIB_RGB_COLORS,
                &raw mut bits_ptr,
                None,
                0,
            )
        };
        // SAFETY: Releases acquired screen DC unconditionally.
        unsafe {
            let _ = ReleaseDC(None, hdc);
        }
        let Ok(hbm_color) = hbm_color else {
            return None;
        };
        if !bits_ptr.is_null() {
            // SAFETY: `bits_ptr` points to `dim * dim * 4` bytes allocated for the DIB section (`bgra.len()`).
            unsafe {
                core::ptr::copy_nonoverlapping(bgra.as_ptr(), bits_ptr.cast::<u8>(), bgra.len());
            }
        }
        let mask_bits = [0_u8; TRAY_MASK_BYTES];
        // SAFETY: `mask_bits` holds a zero-initialized `dim x dim` 1bpp monochrome mask matching Win32 WORD stride.
        let hbm_mask = unsafe { CreateBitmap(dim, dim, 1, 1, Some(mask_bits.as_ptr().cast())) };
        if hbm_mask.is_invalid() {
            // SAFETY: Free `hbm_color` before bailing out on mask creation failure.
            unsafe {
                let _ = DeleteObject(hbm_color.into());
            }
            return None;
        }
        let info = ICONINFO {
            fIcon: TRUE,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        // SAFETY: Both `hbmMask` and `hbmColor` are valid GDI bitmaps and are deleted right after icon creation.
        let hicon = unsafe { CreateIconIndirect(&raw const info) }.ok();
        // SAFETY: `CreateIconIndirect` copies bitmap data, so both temporary GDI bitmaps must be freed here.
        unsafe {
            let _ = DeleteObject(hbm_color.into());
            let _ = DeleteObject(hbm_mask.into());
        }
        hicon
    }
}
