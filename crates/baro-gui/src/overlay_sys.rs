// REASON(2026-12-14): Isolated macOS AppKit NSPanel and Windows Win32 HWND click-through boundary (no safe GPUI API exists).
#![cfg_attr(any(target_os = "macos", target_os = "windows"), allow(unsafe_code))]

use std::fmt;

use gpui::{Bounds, Pixels, Window};

use crate::hud::{OverlayBackendKind, OverlayClickThrough, OverlayDisplayServer};

#[cfg(target_os = "linux")]
static INHERITED_WAYLAND_SOCKET: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Return free pages retained by glibc after font and graphics pipeline setup.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
// REASON(2026-12-19): glibc exposes heap trimming only through its C allocator API.
#[allow(unsafe_code)]
pub fn release_startup_memory() {
    // SAFETY: This is the glibc signature for malloc_trim(size_t).
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: malloc_trim is thread-safe and takes only a requested padding size.
    unsafe { malloc_trim(0) };
}

/// Explorer launches the desktop app without a console for startup diagnostics.
#[cfg(windows)]
pub fn show_startup_error(message: &str) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::{HSTRING, w};

    if std::io::stderr().as_raw_handle().is_null() {
        // SAFETY: Both strings live through the synchronous call and no parent window exists yet.
        unsafe {
            let _ = MessageBoxW(
                None,
                &HSTRING::from(message),
                w!("Baro could not start"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

/// Records startup display environment variables before GPUI consumes single-use sockets.
pub(crate) fn record_startup_display_env() {
    #[cfg(target_os = "linux")]
    {
        let has_socket = std::env::var_os("WAYLAND_SOCKET").is_some_and(|val| !val.is_empty());
        INHERITED_WAYLAND_SOCKET.store(has_socket, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether GPUI started with a single-use `WAYLAND_SOCKET`, possibly connected to a different compositor.
#[cfg(target_os = "linux")]
#[must_use]
pub fn inherited_wayland_socket() -> bool {
    INHERITED_WAYLAND_SOCKET.load(std::sync::atomic::Ordering::Relaxed)
}

/// Tri-state overlay support probe distinguishing confirmed incompatibility from inconclusive checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlaySupportProbe {
    Supported,
    ConfirmedUnsupported,
    Unverified,
}

#[cfg(target_os = "linux")]
struct X11OverlayState {
    conn: x11rb::rust_connection::RustConnection,
    win_id: u32,
    cm_atom: u32,
}

/// Opaque native platform handle state retained by an active HUD overlay window.
#[derive(Default, Clone)]
pub(crate) struct OverlayPlatformState {
    #[cfg(target_os = "linux")]
    x11: Option<std::sync::Arc<X11OverlayState>>,
}

impl fmt::Debug for OverlayPlatformState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayPlatformState")
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "linux")]
impl OverlayPlatformState {
    /// Reasserts always-on-top Z-order while the X11 screen remains composited.
    ///
    /// Returns `false` after immediately unmapping the popup if the X11 compositor selection owner disappeared.
    pub(crate) fn keep_above_if_composited(&self) -> bool {
        use x11rb::connection::Connection as _;
        use x11rb::cookie::VoidCookie;
        use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, StackMode};

        let Some(state) = &self.x11 else {
            return false;
        };
        if !x11_compositor_owner_present(&state.conn, state.cm_atom) {
            unmap_x11_window(&state.conn, state.win_id);
            return false;
        }

        if let Ok(cookie) = state.conn.configure_window(
            state.win_id,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        ) {
            VoidCookie::ignore_error(cookie);
        }
        let _ = state.conn.flush();
        while matches!(state.conn.poll_for_event(), Ok(Some(_))) {}
        true
    }
}

/// Checks whether Wayland `zwlr_layer_shell_v1` is available for the current session.
pub(crate) fn wayland_layer_shell_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        matches!(
            probe_wayland_overlay_support(),
            OverlaySupportProbe::Supported
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Resolves the process display server when no parent GPUI window handle is available.
#[must_use]
pub(crate) fn fallback_display_server_for_process() -> OverlayDisplayServer {
    #[cfg(target_os = "macos")]
    {
        OverlayDisplayServer::MacOs
    }
    #[cfg(target_os = "windows")]
    {
        OverlayDisplayServer::Windows
    }
    #[cfg(target_os = "linux")]
    {
        let has_wayland = inherited_wayland_socket()
            || std::env::var_os("WAYLAND_SOCKET").is_some_and(|val| !val.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|val| !val.is_empty());
        if has_wayland {
            OverlayDisplayServer::Wayland
        } else if std::env::var_os("DISPLAY").is_some_and(|val| !val.is_empty()) {
            OverlayDisplayServer::X11
        } else {
            OverlayDisplayServer::Headless
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        OverlayDisplayServer::Headless
    }
}

/// Checks synchronous compositor/rendering prerequisites before creating a detached overlay window.
///
/// Failing closed pre-flight prevents GPUI backends that map windows eagerly (such as Wayland
/// `wl_surface` creation without `zwlr_layer_shell_v1`, X11 popups, or Windows `DirectComposition`)
/// from allocating or exposing unsupported overlay surfaces.
pub(crate) fn probe_overlay_support(
    window: &Window,
    server: OverlayDisplayServer,
) -> OverlaySupportProbe {
    match server {
        OverlayDisplayServer::Wayland => probe_wayland_overlay_support(),
        OverlayDisplayServer::X11 => probe_x11_overlay_support(window),
        OverlayDisplayServer::Windows => probe_windows_overlay_support(window),
        OverlayDisplayServer::MacOs | OverlayDisplayServer::Headless => {
            OverlaySupportProbe::Supported
        }
    }
}

/// Applies OS-native click-through and floating/non-activating attributes to an open overlay window.
pub(crate) fn apply_overlay_click_through(
    window: &Window,
    backend: OverlayBackendKind,
    target_bounds: Bounds<Pixels>,
    target_scale: f32,
) -> (OverlayClickThrough, OverlayPlatformState) {
    match backend {
        OverlayBackendKind::WaylandLayerShell => {
            window.set_input_region(Some(&[]));
            (OverlayClickThrough::Native, OverlayPlatformState::default())
        }
        OverlayBackendKind::X11PopUp => {
            apply_x11_click_through(window, target_bounds, target_scale)
        }
        OverlayBackendKind::MacOsPanel => (
            apply_macos_click_through(window),
            OverlayPlatformState::default(),
        ),
        OverlayBackendKind::WindowsPopUp => (
            apply_windows_click_through(window, target_bounds, target_scale),
            OverlayPlatformState::default(),
        ),
        OverlayBackendKind::HeadlessPopUp => (
            OverlayClickThrough::Unsupported,
            OverlayPlatformState::default(),
        ),
    }
}

/// Immediately hides/neutralizes a stale overlay window before deferred GPUI removal.
pub(crate) fn dismiss_stale_overlay_immediately(window: &Window, backend: OverlayBackendKind) {
    if backend == OverlayBackendKind::WaylandLayerShell {
        window.set_input_region(Some(&[]));
    }
    #[cfg(target_os = "linux")]
    if backend == OverlayBackendKind::X11PopUp
        && let Some(win_id) = x11_window_id(window)
        && let Ok((conn, _)) = x11rb::rust_connection::RustConnection::connect(None)
    {
        unmap_x11_window(&conn, win_id);
    }
    #[cfg(target_os = "windows")]
    if backend == OverlayBackendKind::WindowsPopUp
        && let Some(hwnd) = windows_hwnd(window)
    {
        use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

        // SAFETY: `hwnd` belongs to the GPUI overlay window being torn down on its owning UI thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Resolves the physical monitor bounds containing `window` plus all active `RandR` >= 1.5
/// monitors on X11 in logical pixels.
///
/// GPUI's X11 `Display::visible_bounds()` spans the entire virtual X screen across monitors,
/// so corner placement uses the monitor containing the parent Baro window when available and
/// validates preserved HUD monitor bounds against live `RandR` geometry.
pub(crate) fn resolve_x11_monitor_layout(
    window: &Window,
) -> Option<(Bounds<Pixels>, Vec<Bounds<Pixels>>)> {
    #[cfg(target_os = "linux")]
    {
        use gpui::{point, px, size};
        use x11rb::protocol::randr;
        use x11rb::protocol::xproto::ConnectionExt as _;

        let win_id = x11_window_id(window)?;
        let (conn, _) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
        let version = randr::query_version(&conn, 1, 5).ok()?.reply().ok()?;
        if version.major_version < 1 || (version.major_version == 1 && version.minor_version < 5) {
            return None;
        }
        let geom = conn.get_geometry(win_id).ok()?.reply().ok()?;
        let coords = conn
            .translate_coordinates(win_id, geom.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let window_rect = (
            i32::from(coords.dst_x),
            i32::from(coords.dst_y),
            i32::from(geom.width),
            i32::from(geom.height),
        );
        let monitors_reply = randr::get_monitors(&conn, geom.root, true)
            .ok()?
            .reply()
            .ok()?;
        let monitors: Vec<(i32, i32, i32, i32, bool)> = monitors_reply
            .monitors
            .into_iter()
            .filter(|m| m.width > 0 && m.height > 0)
            .map(|m| {
                (
                    i32::from(m.x),
                    i32::from(m.y),
                    i32::from(m.width),
                    i32::from(m.height),
                    m.primary,
                )
            })
            .collect();
        let scale = window.scale_factor().max(0.1);
        let to_bounds = |(mx, my, mw, mh): (i32, i32, i32, i32)| {
            Bounds::new(
                point(px(mx as f32 / scale), px(my as f32 / scale)),
                size(px(mw as f32 / scale), px(mh as f32 / scale)),
            )
        };
        let containing = to_bounds(crate::hud::pick_containing_monitor(window_rect, &monitors)?);
        let all = monitors
            .iter()
            .map(|&(mx, my, mw, mh, _)| to_bounds((mx, my, mw, mh)))
            .collect();
        Some((containing, all))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        None
    }
}

/// Resolves the physical monitor bounds containing `window` on X11 via `RandR` >= 1.5.
pub(crate) fn resolve_x11_monitor_bounds(window: &Window) -> Option<Bounds<Pixels>> {
    resolve_x11_monitor_layout(window).map(|(containing, _)| containing)
}

#[cfg(target_os = "linux")]
fn probe_wayland_overlay_support() -> OverlaySupportProbe {
    use wayland_client::{Connection, Dispatch, QueueHandle, protocol::wl_registry};

    struct RegistryProbe {
        has_layer_shell: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for RegistryProbe {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                interface, version, ..
            } = event
                && interface == "zwlr_layer_shell_v1"
                && version >= 1
            {
                state.has_layer_shell = true;
            }
        }
    }

    // GPUI consumes single-use `WAYLAND_SOCKET` FDs during startup while `WAYLAND_DISPLAY` may differ;
    // let GPUI run the authoritative layer-shell check on its live connection instead of misprobing.
    if inherited_wayland_socket()
        || std::env::var_os("WAYLAND_SOCKET").is_some_and(|val| !val.is_empty())
    {
        return OverlaySupportProbe::Supported;
    }

    let Ok(conn) = Connection::connect_to_env() else {
        return OverlaySupportProbe::Unverified;
    };
    let display = conn.display();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = display.get_registry(&qh, ());
    let mut probe = RegistryProbe {
        has_layer_shell: false,
    };
    if queue.roundtrip(&mut probe).is_err() {
        return OverlaySupportProbe::Unverified;
    }
    if probe.has_layer_shell {
        OverlaySupportProbe::Supported
    } else {
        OverlaySupportProbe::ConfirmedUnsupported
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_wayland_overlay_support() -> OverlaySupportProbe {
    OverlaySupportProbe::Supported
}

#[cfg(target_os = "linux")]
fn x11_window_id(window: &Window) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok().filter(|&id| id != 0),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn x11_screen_index_for_root(
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
) -> Option<usize> {
    use x11rb::connection::Connection as _;

    conn.setup().roots.iter().position(|s| s.root == root)
}

#[cfg(target_os = "linux")]
fn x11_compositor_owner_present(
    conn: &x11rb::rust_connection::RustConnection,
    cm_atom: u32,
) -> bool {
    use x11rb::protocol::xproto::ConnectionExt as _;

    let Ok(owner_cookie) = conn.get_selection_owner(cm_atom) else {
        return false;
    };
    let Ok(owner_reply) = owner_cookie.reply() else {
        return false;
    };
    owner_reply.owner != x11rb::NONE
}

#[cfg(target_os = "linux")]
fn x11_compositor_atom_if_ready(
    conn: &x11rb::rust_connection::RustConnection,
    screen_idx: usize,
) -> Option<u32> {
    use x11rb::protocol::shape;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let version_cookie = shape::query_version(conn).ok()?;
    let version = version_cookie.reply().ok()?;
    // `SK::INPUT` requires XShape protocol version >= 1.1.
    if version.major_version < 1 || (version.major_version == 1 && version.minor_version < 1) {
        return None;
    }

    let atom_name = format!("_NET_WM_CM_S{screen_idx}");
    let atom_cookie = conn.intern_atom(false, atom_name.as_bytes()).ok()?;
    let atom_reply = atom_cookie.reply().ok()?;
    if atom_reply.atom == x11rb::NONE {
        return None;
    }
    x11_compositor_owner_present(conn, atom_reply.atom).then_some(atom_reply.atom)
}

#[cfg(target_os = "linux")]
fn unmap_x11_window(conn: &x11rb::rust_connection::RustConnection, win_id: u32) {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let _ = conn.unmap_window(win_id);
    let _ = conn.flush();
}

#[cfg(target_os = "linux")]
fn probe_x11_overlay_support(window: &Window) -> OverlaySupportProbe {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, VisualClass};

    let Some(win_id) = x11_window_id(window) else {
        return OverlaySupportProbe::Unverified;
    };
    let Ok((conn, _)) = x11rb::rust_connection::RustConnection::connect(None) else {
        return OverlaySupportProbe::Unverified;
    };
    let Ok(geom_cookie) = conn.get_geometry(win_id) else {
        return OverlaySupportProbe::Unverified;
    };
    let Ok(geom) = geom_cookie.reply() else {
        return OverlaySupportProbe::Unverified;
    };
    let Some(screen_idx) = x11_screen_index_for_root(&conn, geom.root) else {
        return OverlaySupportProbe::Unverified;
    };
    if x11_compositor_atom_if_ready(&conn, screen_idx).is_none() {
        return OverlaySupportProbe::ConfirmedUnsupported;
    }
    let Some(screen) = conn.setup().roots.get(screen_idx) else {
        return OverlaySupportProbe::Unverified;
    };
    // Require a 32-bit TrueColor ARGB visual matching GPUI X11's `find_visuals` selection.
    let has_argb = screen.allowed_depths.iter().any(|depth| {
        depth.depth == 32
            && depth.visuals.iter().any(|visual| {
                visual.class == VisualClass::TRUE_COLOR
                    && (visual.red_mask, visual.green_mask, visual.blue_mask)
                        == (0x00FF_0000, 0xFF00, 0xFF)
            })
    });
    if has_argb {
        OverlaySupportProbe::Supported
    } else {
        OverlaySupportProbe::ConfirmedUnsupported
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_x11_overlay_support(_window: &Window) -> OverlaySupportProbe {
    OverlaySupportProbe::Supported
}

#[cfg(target_os = "linux")]
fn apply_x11_click_through(
    window: &Window,
    target_bounds: Bounds<Pixels>,
    target_scale: f32,
) -> (OverlayClickThrough, OverlayPlatformState) {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::shape::{self, SK, SO};
    use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, StackMode};

    let unsupported = || {
        (
            OverlayClickThrough::Unsupported,
            OverlayPlatformState::default(),
        )
    };
    let Some(win_id) = x11_window_id(window) else {
        return unsupported();
    };
    let Ok((conn, _)) = x11rb::rust_connection::RustConnection::connect(None) else {
        return unsupported();
    };
    let unmap_fail = || {
        unmap_x11_window(&conn, win_id);
        (
            OverlayClickThrough::Unsupported,
            OverlayPlatformState::default(),
        )
    };

    let Ok(geom_cookie) = conn.get_geometry(win_id) else {
        return unmap_fail();
    };
    let Ok(geom) = geom_cookie.reply() else {
        return unmap_fail();
    };
    if geom.depth != 32 {
        return unmap_fail();
    }
    let Some(screen_idx) = x11_screen_index_for_root(&conn, geom.root) else {
        return unmap_fail();
    };
    let Some(cm_atom) = x11_compositor_atom_if_ready(&conn, screen_idx) else {
        return unmap_fail();
    };

    // Arm the empty `SK::INPUT` region while the popup is still staged off-screen.
    let Ok(shape_cookie) = shape::rectangles(
        &conn,
        SO::SET,
        SK::INPUT,
        x11rb::protocol::xproto::ClipOrdering::UNSORTED,
        win_id,
        0,
        0,
        &[],
    ) else {
        return unmap_fail();
    };
    if shape_cookie.check().is_err() {
        return unmap_fail();
    }

    let scale = target_scale.max(0.1);
    let phys_x = (f32::from(target_bounds.origin.x) * scale)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i32;
    let phys_y = (f32::from(target_bounds.origin.y) * scale)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i32;
    let Ok(move_cookie) = conn.configure_window(
        win_id,
        &ConfigureWindowAux::new()
            .x(phys_x)
            .y(phys_y)
            .stack_mode(StackMode::ABOVE),
    ) else {
        return unmap_fail();
    };
    if move_cookie.check().is_err() || conn.flush().is_err() {
        return unmap_fail();
    }
    (
        OverlayClickThrough::Native,
        OverlayPlatformState {
            x11: Some(std::sync::Arc::new(X11OverlayState {
                conn,
                win_id,
                cm_atom,
            })),
        },
    )
}

#[cfg(not(target_os = "linux"))]
fn apply_x11_click_through(
    _window: &Window,
    _target_bounds: Bounds<Pixels>,
    _target_scale: f32,
) -> (OverlayClickThrough, OverlayPlatformState) {
    (
        OverlayClickThrough::Unsupported,
        OverlayPlatformState::default(),
    )
}

/// Caps macOS `CAMetalLayer.maximumDrawableCount` to `2` (double-buffering) so Baro's
/// 1 Hz desktop windows do not allocate a third Retina `IOSurface` drawable (~12-16 MB each).
pub(crate) fn configure_macos_metal_layer_memory(window: &Window) {
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::{AnyObject, Bool};
        use objc2::{msg_send, sel};
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        let ns_view: *mut AnyObject = appkit.ns_view.as_ptr().cast();
        // SAFETY: `ns_view` comes from GPUI's live `MacWindow` on the AppKit main thread.
        let layer: *mut AnyObject = unsafe { msg_send![ns_view, layer] };
        if layer.is_null() {
            return;
        }
        let sel = sel!(setMaximumDrawableCount:);
        // SAFETY: `layer` is a non-null Obj-C `CALayer` owned by `ns_view`; `respondsToSelector:` guards `setMaximumDrawableCount:`.
        let responds: Bool = unsafe { msg_send![layer, respondsToSelector: sel] };
        if responds.as_bool() {
            // SAFETY: `CAMetalLayer` verified above supports `setMaximumDrawableCount:` (`2` or `3` valid).
            unsafe {
                let _: () = msg_send![layer, setMaximumDrawableCount: 2_usize];
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
    }
}

#[cfg(target_os = "macos")]
fn apply_macos_click_through(window: &Window) -> OverlayClickThrough {
    use objc2::msg_send;
    use objc2::runtime::{AnyObject, Bool};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    configure_macos_metal_layer_memory(window);
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return OverlayClickThrough::Unsupported;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return OverlayClickThrough::Unsupported;
    };
    let ns_view: *mut AnyObject = appkit.ns_view.as_ptr().cast();
    // SAFETY: `ns_view` comes from GPUI's live `MacWindow` handle on the AppKit main thread while opening the overlay window.
    let ns_window: *mut AnyObject = unsafe { msg_send![ns_view, window] };
    if ns_window.is_null() {
        return OverlayClickThrough::Unsupported;
    }
    // SAFETY: `ns_window` is a non-null `NSPanel` owned by GPUI on the main thread; disabling `hidesOnDeactivate`
    // prevents AppKit from hiding the panel when focus shifts, and `orderFront:` reveals it only after click-through is armed.
    unsafe {
        let _: () = msg_send![ns_window, setIgnoresMouseEvents: Bool::YES];
        let _: () = msg_send![ns_window, setHidesOnDeactivate: Bool::NO];
        let _: () = msg_send![ns_window, setHasShadow: Bool::NO];
        let _: () = msg_send![ns_window, orderFront: core::ptr::null_mut::<AnyObject>()];
    }
    OverlayClickThrough::Native
}

#[cfg(not(target_os = "macos"))]
fn apply_macos_click_through(_window: &Window) -> OverlayClickThrough {
    OverlayClickThrough::Unsupported
}

#[cfg(target_os = "windows")]
fn windows_hwnd(window: &Window) -> Option<windows::Win32::Foundation::HWND> {
    use core::ffi::c_void;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(HWND(win32.hwnd.get() as *mut c_void))
}

#[cfg(target_os = "windows")]
fn windows_ex_style(hwnd: windows::Win32::Foundation::HWND) -> Option<u32> {
    use windows::Win32::Foundation::{GetLastError, SetLastError, WIN32_ERROR};
    use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongW};

    // SAFETY: Resetting thread-local Win32 `LastError` disambiguates a `0` style bitmask from lookup failure.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    // SAFETY: `hwnd` is a live `HWND` handle belonging to the calling UI thread.
    let raw = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
    // SAFETY: Checking `GetLastError` immediately detects failed `GetWindowLongW` calls.
    if raw == 0 && unsafe { GetLastError() } != WIN32_ERROR(0) {
        None
    } else {
        Some(raw.cast_unsigned())
    }
}

#[cfg(target_os = "windows")]
fn probe_windows_overlay_support(window: &Window) -> OverlaySupportProbe {
    use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOREDIRECTIONBITMAP;

    let Some(hwnd) = windows_hwnd(window) else {
        return OverlaySupportProbe::Unverified;
    };
    let Some(cur) = windows_ex_style(hwnd) else {
        return OverlaySupportProbe::Unverified;
    };
    // GPUI's DirectComposition path sets `WS_EX_NOREDIRECTIONBITMAP`, which is incompatible with
    // `SetLayeredWindowAttributes`; fall back to in-window mode pending live Windows
    // DirectComposition verification in M4.
    if (cur & WS_EX_NOREDIRECTIONBITMAP.0) == 0 {
        OverlaySupportProbe::Supported
    } else {
        OverlaySupportProbe::ConfirmedUnsupported
    }
}

#[cfg(not(target_os = "windows"))]
fn probe_windows_overlay_support(_window: &Window) -> OverlaySupportProbe {
    OverlaySupportProbe::Supported
}

#[cfg(target_os = "windows")]
fn compute_windows_overlay_rect(
    hwnd: windows::Win32::Foundation::HWND,
    target_bounds: Bounds<Pixels>,
    target_scale: f32,
) -> (i32, i32, i32, i32) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};

    let mut wr = RECT::default();
    let mut cr = RECT::default();
    // SAFETY: `hwnd` is the live overlay window handle on its owning UI thread; `&raw mut wr` points to valid stack storage.
    let got_window_rect = unsafe { GetWindowRect(hwnd, &raw mut wr) }.is_ok();
    // SAFETY: `hwnd` is the live overlay window handle on its owning UI thread; `&raw mut cr` points to valid stack storage.
    let got_client_rect = unsafe { GetClientRect(hwnd, &raw mut cr) }.is_ok();
    let (bw, bh) = if got_window_rect && got_client_rect {
        (
            ((wr.right - wr.left) - (cr.right - cr.left)).max(0),
            ((wr.bottom - wr.top) - (cr.bottom - cr.top)).max(0),
        )
    } else {
        (0, 0)
    };
    let scale = target_scale.max(0.1);
    let phys_x = (f32::from(target_bounds.origin.x) * scale).round() as i32 - bw / 2;
    let phys_y = (f32::from(target_bounds.origin.y) * scale).round() as i32 - bh / 2;
    let phys_w = (f32::from(target_bounds.size.width) * scale)
        .round()
        .max(1.0) as i32
        + bw;
    let phys_h = (f32::from(target_bounds.size.height) * scale)
        .round()
        .max(1.0) as i32
        + bh;
    (phys_x, phys_y, phys_w, phys_h)
}

#[cfg(target_os = "windows")]
fn apply_windows_click_through(
    window: &Window,
    target_bounds: Bounds<Pixels>,
    target_scale: f32,
) -> OverlayClickThrough {
    use windows::Win32::Foundation::{COLORREF, GetLastError, SetLastError, WIN32_ERROR};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, HWND_TOPMOST, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowLongW,
        SetWindowPos, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    let Some(hwnd) = windows_hwnd(window) else {
        return OverlayClickThrough::Unsupported;
    };
    let Some(cur) = windows_ex_style(hwnd) else {
        return OverlayClickThrough::Unsupported;
    };
    if (cur & WS_EX_NOREDIRECTIONBITMAP.0) != 0 {
        return OverlayClickThrough::Unsupported;
    }
    let next = cur | WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0;

    // SAFETY: Resetting thread-local Win32 `LastError` so a `0` return from `SetWindowLongW` only errors when `GetLastError() != 0`.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    // SAFETY: Applying extended styles to GPUI's still-hidden `HWND` on its owning thread preserves bit representation via `.cast_signed()`.
    let set_ret = unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, next.cast_signed()) };
    // SAFETY: Reading `GetLastError` immediately after `SetWindowLongW` detects any Win32 failure cleanly.
    if set_ret == 0 && unsafe { GetLastError() } != WIN32_ERROR(0) {
        return OverlayClickThrough::Unsupported;
    }

    let rollback = || {
        // SAFETY: Restores previous `GWL_EXSTYLE` on the still-hidden `hwnd` if layered/topmost setup fails.
        let _ = unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, cur.cast_signed()) };
        // SAFETY: Refreshes the window style cache without moving, resizing, or activating `hwnd`.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        };
    };

    // SAFETY: Layered `hwnd` (without `WS_EX_NOREDIRECTIONBITMAP`) uses `LWA_ALPHA` (`214` ~= 0.84 opacity)
    // paired with `WS_EX_TRANSPARENT` for OS-enforced cross-process mouse passthrough.
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 214, LWA_ALPHA) }.is_err() {
        rollback();
        return OverlayClickThrough::Unsupported;
    }

    // Move the still-hidden `hwnd` to the target monitor first so any synchronous `WM_DPICHANGED`
    // handler settles before querying border offsets and issuing the final reveal `SetWindowPos`.
    let (init_x, init_y, init_w, init_h) =
        compute_windows_overlay_rect(hwnd, target_bounds, target_scale);
    // SAFETY: Moves hidden `hwnd` onto the target monitor without activating, restacking, or showing it.
    let pre_move_res = unsafe {
        SetWindowPos(
            hwnd,
            None,
            init_x,
            init_y,
            init_w,
            init_h,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    };
    if pre_move_res.is_err() {
        rollback();
        return OverlayClickThrough::Unsupported;
    }

    let (phys_x, phys_y, phys_w, phys_h) =
        compute_windows_overlay_rect(hwnd, target_bounds, target_scale);
    // SAFETY: `SetWindowPos` commits updated styles (`SWP_FRAMECHANGED`), applies exact target-monitor corner bounds,
    // asserts `HWND_TOPMOST`, and reveals the popup (`SWP_SHOWWINDOW`) only after click-through and DPI settlement succeed.
    let pos_res = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            phys_x,
            phys_y,
            phys_w,
            phys_h,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
    };
    if pos_res.is_err() {
        rollback();
        return OverlayClickThrough::Unsupported;
    }
    OverlayClickThrough::Native
}

#[cfg(not(target_os = "windows"))]
fn apply_windows_click_through(
    _window: &Window,
    _target_bounds: Bounds<Pixels>,
    _target_scale: f32,
) -> OverlayClickThrough {
    OverlayClickThrough::Unsupported
}

/// Whether Windows build `>= 22621` with `DirectComposition` enabled can render `MicaBackdrop`.
pub(crate) fn windows_supports_mica() -> bool {
    #[cfg(target_os = "windows")]
    {
        static MICA_SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *MICA_SUPPORTED.get_or_init(|| {
            use windows::Wdk::System::SystemServices::RtlGetVersion;
            use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

            // Matches GPUI's `GPUI_DISABLE_DIRECT_COMPOSITION` check in `gpui_platform_windows`.
            let disabled = std::env::var("GPUI_DISABLE_DIRECT_COMPOSITION")
                .is_ok_and(|val| val == "true" || val == "1");
            if disabled {
                return false;
            }
            let mut version = OSVERSIONINFOW {
                dwOSVersionInfoSize: u32::try_from(std::mem::size_of::<OSVERSIONINFOW>())
                    .unwrap_or(0),
                ..Default::default()
            };
            // SAFETY: `version` is initialized with `dwOSVersionInfoSize` set to its exact struct size.
            let status = unsafe { RtlGetVersion(&raw mut version) };
            status.is_ok() && version.dwBuildNumber >= 22_621
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Synchronizes the native Win32 caption dark-mode bit and clears stale `DWMWA_SYSTEMBACKDROP_TYPE`
/// when switching from Mica to an opaque background.
///
/// macOS updates native window chrome via `cx.set_window_appearance`; Linux decorations stay compositor-owned.
pub(crate) fn sync_windows_caption_appearance(
    window: &Window,
    forced: Option<gpui::WindowAppearance>,
    system: crate::theme::SystemAppearance,
    background: gpui::WindowBackgroundAppearance,
) {
    #[cfg(target_os = "windows")]
    {
        use core::ffi::c_void;
        use windows::Win32::Graphics::Dwm::{
            DWM_SYSTEMBACKDROP_TYPE, DWMSBT_NONE, DWMWA_SYSTEMBACKDROP_TYPE,
            DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
        };
        use windows::core::BOOL;

        let Some(hwnd) = windows_hwnd(window) else {
            return;
        };
        let dark = match forced {
            Some(gpui::WindowAppearance::Light | gpui::WindowAppearance::VibrantLight) => false,
            Some(gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark) => true,
            None => matches!(system, crate::theme::SystemAppearance::Dark),
        };
        let dark_mode = BOOL::from(dark);
        let attr_size = u32::try_from(std::mem::size_of::<BOOL>()).unwrap_or(0);
        // SAFETY: `hwnd` is a valid top-level window handle on its UI thread and `&raw const dark_mode` points to initialized stack storage of `attr_size` bytes.
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark_mode).cast::<c_void>(),
                attr_size,
            )
        };

        // GPUI's `Opaque` handler resets composition accent without clearing `DWMWA_SYSTEMBACKDROP_TYPE`.
        if windows_supports_mica() && matches!(background, gpui::WindowBackgroundAppearance::Opaque)
        {
            let backdrop = DWMSBT_NONE;
            let backdrop_size =
                u32::try_from(std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>()).unwrap_or(0);
            // SAFETY: `hwnd` is a valid top-level window handle on its UI thread and `&raw const backdrop` points to initialized stack storage of `backdrop_size` bytes.
            let _ = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&raw const backdrop).cast::<c_void>(),
                    backdrop_size,
                )
            };
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (window, forced, system, background);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn prefers_reduced_motion(_previous: bool) -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(target_os = "windows")]
pub(crate) fn prefers_reduced_motion(previous: bool) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut enabled = 1_i32;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one Win32 BOOL to this live output buffer.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS::default(),
        )
    };
    result.map_or(previous, |()| enabled == 0)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DisplayPreferences {
    pub high_contrast: bool,
    pub text_scale: f32,
}

impl Default for DisplayPreferences {
    fn default() -> Self {
        Self {
            high_contrast: false,
            text_scale: 1.,
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn display_preferences(previous: DisplayPreferences) -> DisplayPreferences {
    use windows::UI::ViewManagement::{AccessibilitySettings, UISettings};
    DisplayPreferences {
        high_contrast: AccessibilitySettings::new()
            .and_then(|s| s.HighContrast())
            .unwrap_or(previous.high_contrast),
        text_scale: UISettings::new()
            .and_then(|s| s.TextScaleFactor())
            .unwrap_or(f64::from(previous.text_scale)) as f32,
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn display_preferences(previous: DisplayPreferences) -> DisplayPreferences {
    DisplayPreferences {
        #[cfg(target_os = "macos")]
        high_contrast: objc2_app_kit::NSWorkspace::sharedWorkspace()
            .accessibilityDisplayShouldIncreaseContrast(),
        #[cfg(target_os = "linux")]
        high_contrast: portal_setting::<u32>("org.freedesktop.appearance", "contrast")
            .map_or(previous.high_contrast, |value| value == 1),
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        high_contrast: false,
        ..previous
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn prefers_reduced_motion(previous: bool) -> bool {
    portal_setting::<bool>("org.gnome.desktop.interface", "enable-animations")
        .map_or(previous, |enabled| !enabled)
}

#[cfg(target_os = "linux")]
fn portal_setting<T: TryFrom<zbus::OwnedVariant>>(namespace: &str, key: &str) -> Option<T> {
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS")?;
    let value = zbus::block_on(async {
        let bus = zbus::connection::Builder::session()
            .method_timeout(std::time::Duration::from_millis(50))
            .build()
            .await
            .ok()?;
        let msg = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Settings"),
                "ReadOne",
                &(namespace, key),
            )
            .await
            .ok()?;
        msg.body().deserialize::<zbus::OwnedVariant>().ok()
    })?;
    T::try_from(value).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(crate) fn prefers_reduced_motion(_previous: bool) -> bool {
    false
}
