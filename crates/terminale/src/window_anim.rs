//! Quake-mode show/hide animation, window-geometry helpers, and related
//! pure-math utilities (lerp, offscreen rect, rects_close, etc.).
//!
//! All functions here operate either on plain geometry types
//! (`terminale_config::WindowRect`, `winit::window::Window`) or on the
//! shared `RunningState` alias for `TermWindow` defined in `main.rs`.

use crate::{QuakeAnim, RunningState};
use winit::window::Window;

// ── apply_window_level / toggle_stay_on_top ─────────────────────────────────

/// Set the OS window level from the "stay on top" flag. `true` pins the
/// window above all others; `false` returns it to the normal stacking
/// order. Centralised so the creation path, the settings live-apply path,
/// and the runtime quick-toggle all behave identically.
pub(crate) fn apply_window_level(window: &Window, always_on_top: bool) {
    let level = if always_on_top {
        winit::window::WindowLevel::AlwaysOnTop
    } else {
        winit::window::WindowLevel::Normal
    };
    window.set_window_level(level);
    // A hidden X11 window drops the request above; see the helper.
    #[cfg(all(unix, not(target_os = "macos")))]
    crate::linux_window::set_above_before_map(window, always_on_top);
}

/// Flip the runtime "stay on top" state, apply it to the OS window level,
/// and park the new value for the App to persist + sync into the settings
/// window (mirrors the live-zoom `pending_font_size` mechanism). Shared by
/// the keyboard shortcut, command palette, and right-click menu.
pub(crate) fn toggle_stay_on_top(state: &mut RunningState) {
    let on = !state.always_on_top;
    state.always_on_top = on;
    apply_window_level(&state.window, on);
    state.pending_always_on_top = Some(on);
    state.window.request_redraw();
}

/// Toggle borderless full-screen (F11 convention).
///
/// When currently windowed/maximized, requests borderless full-screen on the
/// current monitor. When already full-screen, restores the windowed state.
/// The prior window geometry is handled automatically by winit — passing
/// `None` to `set_fullscreen` restores whatever geometry was in use before.
pub(crate) fn toggle_fullscreen(state: &mut RunningState) {
    use winit::window::Fullscreen;
    let is_fs = state.window.fullscreen().is_some();
    if is_fs {
        state.window.set_fullscreen(None);
    } else {
        #[cfg(target_os = "macos")]
        macos_leave_overlay(&state.window);
        state
            .window
            .set_fullscreen(Some(Fullscreen::Borderless(None)));
    }
    state.window.request_redraw();
}

/// macOS: an overlay shown over a full-screen app can't go full screen itself;
/// make it an ordinary window of the active app first.
#[cfg(target_os = "macos")]
fn macos_leave_overlay(window: &Window) {
    if crate::macos_overlay::is_overlay(window) {
        crate::macos_overlay::set_overlay(window, false);
        macos_activate();
    }
}

/// macOS: whether `rect` (physical px) is on a screen showing a full-screen app.
#[cfg(target_os = "macos")]
fn macos_full_screen_app_at(window: &Window, rect: terminale_config::WindowRect) -> bool {
    let (x, y, w, h) = rect;
    #[allow(clippy::cast_possible_wrap)]
    let center = (x + (w / 2) as i32, y + (h / 2) as i32);
    let Some(monitor) = monitor_at(window, center) else {
        return false;
    };
    // winit scales each monitor's coordinates by its own factor.
    let scale = monitor.scale_factor();
    crate::macos_overlay::full_screen_app_at((
        f64::from(center.0) / scale,
        f64::from(center.1) / scale,
    ))
}

/// Toggle broadcast-input mode for the focused window.
///
/// When broadcast is **on** every keypress forwarded to the focused pane is
/// simultaneously written (raw bytes) to every other pane whose PTY is still
/// alive, within the scope set by `config.terminal.broadcast_scope`. A tinted
/// border is drawn around the receiving panes so the mode is always visible.
///
/// Toggling off clears the border immediately.
pub(crate) fn toggle_broadcast_input(state: &mut RunningState) {
    state.broadcast_input = !state.broadcast_input;
    state.window.request_redraw();
}

/// Toggle zen (distraction-free) mode.
///
/// When activated the chrome elements named in `config.window.zen_hide` are
/// suppressed without mutating the user's config values:
/// - `tab_bar`     → renderer treats the tab bar as disabled
/// - `status_bar`  → renderer clears the status-bar strip
/// - `pane_headers`→ renderer hides per-pane header strips
/// - `title_bar`   → renderer hides the custom title bar
///
/// When `config.window.zen_fullscreen` is true, the window also enters
/// borderless full-screen. Exiting zen mode restores the prior chrome
/// visibility and, when zen entered full-screen, restores the windowed state.
pub(crate) fn toggle_zen_mode(state: &mut RunningState) {
    if state.zen {
        // ── Exit zen ─────────────────────────────────────────────────────────
        state.zen = false;
        // Restore full-screen only if zen entered it (don't exit FS when the
        // user was already in FS before zen activated).
        if !state.zen_was_fullscreen {
            state.window.set_fullscreen(None);
        }
        // Restore chrome: re-apply the config values that zen had overridden.
        apply_zen_chrome(state);
    } else {
        // ── Enter zen ────────────────────────────────────────────────────────
        // Capture whether full-screen is active NOW so we know to restore it.
        state.zen_was_fullscreen = state.window.fullscreen().is_some();
        state.zen = true;
        // Apply chrome overrides from zen_hide.
        apply_zen_chrome(state);
        if state.config_zen_fullscreen() && !state.zen_was_fullscreen {
            use winit::window::Fullscreen;
            #[cfg(target_os = "macos")]
            macos_leave_overlay(&state.window);
            state
                .window
                .set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
    }
    state.window.request_redraw();
}

/// Internal helper: push the current zen state into the renderer so chrome
/// is either shown (zen off, user config wins) or hidden (zen on, overrides).
///
/// Called both when zen toggles and when the user changes `zen_hide` in
/// Settings while zen is active (so changes take effect immediately).
pub(crate) fn apply_zen_chrome(state: &mut RunningState) {
    use terminale_config::ZenHideElement;
    let hide = state.config_zen_hide();

    // The custom title-bar chrome lives inside the tab-bar strip (the window
    // uses `with_decorations(false)`, so window controls are rendered there).
    // Hiding `TitleBar` therefore also suppresses the tab-bar strip.
    let hide_tab_bar = state.zen
        && hide
            .iter()
            .any(|e| matches!(e, ZenHideElement::TabBar | ZenHideElement::TitleBar));
    let hide_status_bar = state.zen && hide.iter().any(|e| matches!(e, ZenHideElement::StatusBar));
    let hide_pane_headers = state.zen
        && hide
            .iter()
            .any(|e| matches!(e, ZenHideElement::PaneHeaders));

    // Tab bar: pass `false` to the renderer when zen hides it; otherwise
    // restore the configured value.
    let tab_bar_enabled = if hide_tab_bar {
        false
    } else {
        state.config_tab_bar_enabled()
    };
    state.renderer.set_tab_bar_enabled(tab_bar_enabled);

    // Status bar: blank it immediately when zen hides it. The App's normal
    // status-bar tick will repopulate it on exit once zen is off.
    if hide_status_bar {
        state.renderer.set_status_bar(None);
    }
    // (When restoring, the tick loop re-renders it automatically on the next
    // about_to_wait cycle — no action needed here.)

    // Pane headers.
    let show_headers = if hide_pane_headers {
        false
    } else {
        state.config_show_pane_headers()
    };
    state.renderer.set_show_pane_headers(show_headers);
    state.show_pane_headers = show_headers;
}

// ── Window reveal (cloak-around-show) ────────────────────────────────────────

/// Paint the first frame into the (still-hidden) window, then reveal it
/// without the white flash of an unpainted surface: on Windows we DWM-cloak
/// around `set_visible(true)` so the compositor never shows the blank window;
/// elsewhere the prior render already filled the surface before it maps.
///
/// Mirrors the AI/settings sub-windows' hidden-render-cloak-reveal sequence,
/// applied to the main terminal window (first window **and** torn-out ones).
pub(crate) fn reveal_window(state: &mut RunningState) {
    // Build the tab bar / overlays and paint the dark UI into the surface
    // while the window is still hidden.
    crate::render_main(state);
    #[cfg(windows)]
    set_dwm_cloak(&state.window, true);
    state.window.set_visible(true);
    #[cfg(windows)]
    set_dwm_cloak(&state.window, false);
    // Schedule one more redraw so the freshly-mapped surface re-presents the
    // painted frame (belt-and-braces on platforms that drop the first paint).
    state.window.request_redraw();
}

/// Size the surface and every pane's grid to `width × height` physical px,
/// skipping the surface reconfigure when it already has that size (the grid
/// resize has its own same-size guard).
///
/// For geometry terminale changes itself — a Quake show, the end of its
/// animation — where waiting for the window manager's `Resized` is not an
/// option: that event can arrive while an animation consumes it, or never
/// (a show at an unchanged size), and the grid would keep a stale size.
pub(crate) fn settle_window_size(state: &mut RunningState, width: u32, height: u32) {
    if state.renderer.surface_size() != (width.max(1), height.max(1)) {
        state.renderer.resize(width, height);
    }
    crate::resize_all_tabs(state, width, height);
}

/// Toggle the DWM "cloak" on a window. A cloaked window stays mapped (so the
/// GPU surface keeps presenting) but is invisible to the compositor — letting
/// us flip `set_visible(true)` without the OS ever showing an unpainted
/// (white) frame. No-op on non-Windows and when the handle isn't Win32.
#[cfg(windows)]
pub(crate) fn set_dwm_cloak(window: &Window, cloaked: bool) {
    use std::ffi::c_void;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(hwnd: *mut c_void, attr: u32, val: *const c_void, sz: u32) -> i32;
    }
    const DWMWA_CLOAK: u32 = 13;
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return;
    };
    let hwnd = h.hwnd.get() as *mut c_void;
    let value: i32 = i32::from(cloaked);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            std::ptr::from_ref::<i32>(&value) as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

// ── Ghost window click-through (Windows) ─────────────────────────────────────

/// Best-effort transparent click-through for the floating ghost window on
/// Windows: adds `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` so
/// the cursor passes through the ghost down to whichever terminal window
/// it's hovering, and the ghost never steals focus. A failure here is
/// harmless — the OS-level mouse capture on the source window still
/// routes the drag's events correctly; the only visible side-effect would
/// be that the ghost is technically clickable while it lives.
#[cfg(target_os = "windows")]
pub(crate) fn set_click_through_windows(window: &Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "user32")]
    extern "system" {
        fn GetWindowLongPtrW(hwnd: isize, n_index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, n_index: i32, dw_new_long: isize) -> isize;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_LAYERED: isize = 0x0008_0000;
    const WS_EX_TRANSPARENT: isize = 0x0000_0020;
    const WS_EX_NOACTIVATE: isize = 0x0800_0000;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return;
    };
    let hwnd = h.hwnd.get();
    // SAFETY: hwnd is a live Win32 HWND owned by winit; GetWindowLongPtrW
    // and SetWindowLongPtrW are documented as safe to call with any valid
    // HWND from any thread.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let new = cur | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new);
    }
}

// ── Show on all virtual desktops ─────────────────────────────────────────────

/// Make `window` visible on every virtual desktop / workspace, or undo it.
///
/// Used for the Quake drop-down so it stays on screen across a desktop switch —
/// no hide/show round-trip. macOS uses `NSWindow` collection behaviour; Windows
/// pins the window through the virtual-desktop COM API (via `winvd`); Linux/X11
/// writes the EWMH `_NET_WM_DESKTOP` property. A native Wayland surface has no
/// such protocol and stays a best-effort no-op (logged once), where the
/// drop-down appears on whichever workspace the hotkey is pressed.
#[cfg(target_os = "macos")]
pub(crate) fn set_window_on_all_desktops(window: &Window, enable: bool) {
    crate::macos_overlay::set_on_all_spaces(window, enable);
}

#[cfg(target_os = "windows")]
pub(crate) fn set_window_on_all_desktops(window: &Window, enable: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return;
    };
    // winvd's pin/unpin take the `windows` crate's HWND (a pointer newtype).
    let hwnd = windows::Win32::Foundation::HWND(h.hwnd.get() as *mut core::ffi::c_void);
    // "Pinning" a window in the Windows virtual-desktop model makes it show on
    // every desktop — exactly the behaviour we want: switch desktop and the
    // drop-down stays put, no hide/show. winvd handles COM init itself.
    let result = if enable {
        winvd::pin_window(hwnd)
    } else {
        winvd::unpin_window(hwnd)
    };
    if let Err(e) = result {
        // Pinning can fail if the running Windows build exposes virtual-desktop
        // COM IIDs winvd doesn't recognise. Degrade gracefully (the drop-down
        // then lives on the desktop it was shown on) and log once.
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                ?e,
                "could not pin the Quake window across virtual desktops \
                 (unsupported Windows build?); it will appear only on the active desktop"
            );
        }
    }
}

/// Linux / BSD: pin the window to every workspace with the EWMH
/// `_NET_WM_DESKTOP` property (value `0xFFFF_FFFF` = "all desktops"), the
/// standard mechanism GNOME, KDE and the tiling WMs all implement. Previously a
/// documented no-op here.
///
/// Only reachable on an X11 surface: Wayland has no protocol for a client to
/// place itself on another workspace, so under a native Wayland surface the
/// drop-down still appears on whichever desktop the hotkey was pressed.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn set_window_on_all_desktops(window: &Window, enable: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    if !crate::linux_window::supports_positioning(window) {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if enable && !WARNED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "quake.show_on_all_desktops needs X11 (Wayland has no client-side workspace \
                 protocol); the drop-down will appear on whichever workspace the hotkey is \
                 pressed. Set `integration.linux_backend = \"x11\"` to enable it."
            );
        }
        return;
    }
    crate::linux_window::set_on_all_desktops(window, enable);
}

#[cfg(not(any(target_os = "macos", target_os = "windows", unix)))]
pub(crate) fn set_window_on_all_desktops(_window: &Window, enable: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if enable && !WARNED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            "quake.show_on_all_desktops is enabled but not yet implemented on this platform; \
             the Quake window will appear on whichever virtual desktop the hotkey is pressed"
        );
    }
}

// ── ghost_window_position ────────────────────────────────────────────────────

/// Screen-space (physical px) top-left position the floating ghost window
/// should sit at, so the pill centred inside it tracks under the cursor at
/// the originally-grabbed offset. `grab_offset_x` is in LOGICAL px (the
/// same units the App captured it at lift time); we apply the window's
/// `scale_factor` to translate it to physical px.
pub(crate) fn ghost_window_position(
    cursor_screen: (i32, i32),
    scale: f32,
    grab_offset_x: f32,
    inner_w_px: u32,
    inner_h_px: u32,
) -> winit::dpi::PhysicalPosition<i32> {
    let grab_off_px = (grab_offset_x * scale) as i32;
    // The pill is centred inside the surface, so the window-top-left is
    // half a window short of where the pill centre needs to be.
    let x = cursor_screen.0 - (inner_w_px / 2) as i32 - grab_off_px;
    let y = cursor_screen.1 - (inner_h_px / 2) as i32;
    winit::dpi::PhysicalPosition::new(x, y)
}

// ── Window rect geometry ─────────────────────────────────────────────────────

/// Apply a `(x, y, w, h)` rect to the window.
///
/// `resize`: when `true` also calls `request_inner_size`. Every geometric
/// Quake variant needs this now — `Slide` and `Bounce` are edge-pinned
/// reveals whose perpendicular extent changes each frame, not the
/// position-only translations they once were — so the animation pump always
/// passes `true`. Callers that only need to move a window (and want to avoid
/// the surface-resize round-trip) still pass `false`.
///
/// `set_outer_position` is always called so the window moves each frame.
pub(crate) fn apply_window_rect(window: &Window, rect: terminale_config::WindowRect, resize: bool) {
    let (x, y, w, h) = rect;
    if resize {
        let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(w, h));
    }
    // Wayland gives clients no say over their own position, so the call below
    // is silently dropped there. Resizing above still works, so the window ends
    // up the right SIZE in the wrong PLACE — explain that once rather than
    // leaving the user to guess why docking half-works.
    #[cfg(all(unix, not(target_os = "macos")))]
    if !crate::linux_window::supports_positioning(window) {
        crate::linux_window::warn_positioning_unsupported_once();
        return;
    }
    window.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
}

/// macOS: stop AppKit from auto-repositioning the window away from a flush
/// top-dock. AppKit runs every window's frame through
/// `-constrainFrameRect:toScreen:` so it can't overlap the menu bar — but for a
/// window already placed flush at the top of the *visible* frame it
/// double-counts the menu-bar band and drops the window one bar-height lower,
/// leaving an empty strip between the menu bar and the window. Overriding the
/// method with the identity (return the requested rect unchanged) keeps the
/// dock flush. The override is installed once, class-wide, on the window's
/// winit class, and is harmless for non-docked windows (terminale windows are
/// borderless with their own chrome, so the menu-bar avoidance buys nothing).
#[cfg(target_os = "macos")]
pub(crate) fn macos_disable_frame_constraining(window: &Window) {
    use objc2::runtime::{AnyClass, AnyObject, Sel};
    use objc2::{msg_send, sel};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);

    if DONE.load(Ordering::SeqCst) {
        return;
    }
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return;
    };
    // SAFETY: AppKit handle's `ns_view` is a live `NSView*`; `-window` gives its
    // owning `NSWindow*` (or nil).
    let ns_window: *mut AnyObject = unsafe {
        let view: *mut AnyObject = appkit.ns_view.as_ptr().cast();
        msg_send![view, window]
    };
    if ns_window.is_null() {
        return;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgRect {
        origin: CgPoint,
        size: CgSize,
    }

    // Replacement implementation: return the requested rect verbatim.
    extern "C-unwind" fn constrain_identity(
        _this: *mut AnyObject,
        _cmd: Sel,
        frame: CgRect,
        _screen: *mut AnyObject,
    ) -> CgRect {
        frame
    }

    if DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    // SAFETY: `-class` yields the window's (winit) class; we replace its
    // `constrainFrameRect:toScreen:` with `constrain_identity`, whose signature
    // and the supplied Objective-C type encoding both match
    // `(NSRect, NSScreen*) -> NSRect`.
    unsafe {
        let cls: *mut AnyClass = msg_send![ns_window, class];
        let sel = sel!(constrainFrameRect:toScreen:);
        let imp: objc2::runtime::Imp = std::mem::transmute(
            constrain_identity
                as extern "C-unwind" fn(*mut AnyObject, Sel, CgRect, *mut AnyObject) -> CgRect,
        );
        let types = c"{CGRect={CGPoint=dd}{CGSize=dd}}@:{CGRect={CGPoint=dd}{CGSize=dd}}@";
        let _ = objc2::ffi::class_replaceMethod(cls, sel, imp, types.as_ptr());
    }
}

/// macOS: the work-area insets of the window's screen, in **physical pixels**,
/// as `(top, bottom, left, right)`.
///
/// `top` is the menu-bar height; one of the other three is the Dock when it is
/// shown on that edge. Computed from `NSScreen.frame` − `NSScreen.visibleFrame`
/// (Cocoa points) scaled by the backing factor. Quake dock geometry subtracts
/// these from the winit monitor rect so a Top/Left/Right dock lands flush under
/// the menu bar and a Bottom dock clears the Dock — without AppKit's own frame
/// constraining (which we disable, see [`macos_disable_frame_constraining`]).
///
/// Returns `None` when the handle isn't AppKit or no screen can be read.
#[cfg(target_os = "macos")]
pub(crate) fn macos_screen_insets(window: &Window) -> Option<(i32, i32, i32, i32)> {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }
    // SAFETY: layouts match Cocoa's CGPoint/CGSize/CGRect (two/two/nested f64).
    unsafe impl objc2::Encode for NsPoint {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGPoint",
            &[
                <f64 as objc2::Encode>::ENCODING,
                <f64 as objc2::Encode>::ENCODING,
            ],
        );
    }
    unsafe impl objc2::Encode for NsSize {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGSize",
            &[
                <f64 as objc2::Encode>::ENCODING,
                <f64 as objc2::Encode>::ENCODING,
            ],
        );
    }
    unsafe impl objc2::Encode for NsRect {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGRect",
            &[
                <NsPoint as objc2::Encode>::ENCODING,
                <NsSize as objc2::Encode>::ENCODING,
            ],
        );
    }

    let Ok(handle) = window.window_handle() else {
        return None;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: on AppKit the handle's `ns_view` is a valid `NSView*` for the
    // window's lifetime; `-window` returns its owning `NSWindow*` (or nil).
    let ns_window: *mut AnyObject = unsafe {
        let view: *mut AnyObject = appkit.ns_view.as_ptr().cast();
        msg_send![view, window]
    };
    if ns_window.is_null() {
        return None;
    }
    // `-screen` returns nil when the window isn't on-screen yet (e.g. just before
    // `set_visible(true)` is flushed); fall back to the main screen so docking
    // still gets sane insets.
    // SAFETY: `-screen` and `+[NSScreen mainScreen]` return an NSScreen* or nil.
    let mut ns_screen: *mut AnyObject = unsafe { msg_send![ns_window, screen] };
    if ns_screen.is_null() {
        ns_screen = unsafe { msg_send![class!(NSScreen), mainScreen] };
    }
    if ns_screen.is_null() {
        return None;
    }
    // Both in Cocoa points, origin bottom-left. `visibleFrame` already excludes
    // the menu bar (top) and the Dock; `frame` is the whole screen.
    // SAFETY: `-frame`/`-visibleFrame` return an NSRect; `-backingScaleFactor` a CGFloat.
    let full: NsRect = unsafe { msg_send![ns_screen, frame] };
    let vis: NsRect = unsafe { msg_send![ns_screen, visibleFrame] };
    let scale: f64 = unsafe { msg_send![ns_screen, backingScaleFactor] };
    let scale = if scale > 0.0 { scale } else { 1.0 };
    // Insets in Cocoa points (top measured from the top edge).
    let top = (full.origin.y + full.size.height) - (vis.origin.y + vis.size.height);
    let bottom = vis.origin.y - full.origin.y;
    let left = vis.origin.x - full.origin.x;
    let right = (full.origin.x + full.size.width) - (vis.origin.x + vis.size.width);
    #[allow(clippy::cast_possible_truncation)]
    let px = |v: f64| (v * scale).round() as i32;
    Some((px(top), px(bottom), px(left), px(right)))
}

/// macOS: animate a docked Quake show/hide using AppKit's **native** frame
/// animation (compositor-driven, smooth) instead of the per-frame winit pump
/// (which resizes the wgpu surface every frame and stutters on macOS).
///
/// The window animates between a *collapsed* rect at the dock edge and the
/// flush dock rect (computed from `NSScreen.visibleFrame`, so it lands under the
/// menu bar / clears the Dock). `Slide`/`Bounce` collapse along the dock axis;
/// `Scale` collapses to a point at the dock centre. `setFrame:display:animate:`
/// blocks for the (short) animation, which is fine for a toggle. Returns `false`
/// when the AppKit handle/screen can't be read so the caller can fall back.
///
/// `at_current_frame` rests the window at the frame it has now instead of the
/// flush dock rect: a geometry the user gave it by hand must come back as it
/// was, not at `size_percent`.
///
/// `Fade`/`None` are NOT handled here (the caller drives those: alpha pump and
/// instant placement respectively).
#[cfg(target_os = "macos")]
fn macos_dock_anim(
    window: &Window,
    edge: terminale_config::QuakeEdge,
    size_percent: f32,
    margin_px: u32,
    kind: terminale_config::QuakeAnimation,
    at_current_frame: bool,
    showing: bool,
) -> bool {
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use terminale_config::{QuakeAnimation, QuakeEdge};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }
    // SAFETY: layouts match Cocoa's CGPoint/CGSize/CGRect.
    unsafe impl objc2::Encode for NsPoint {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGPoint",
            &[
                <f64 as objc2::Encode>::ENCODING,
                <f64 as objc2::Encode>::ENCODING,
            ],
        );
    }
    unsafe impl objc2::Encode for NsSize {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGSize",
            &[
                <f64 as objc2::Encode>::ENCODING,
                <f64 as objc2::Encode>::ENCODING,
            ],
        );
    }
    unsafe impl objc2::Encode for NsRect {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGRect",
            &[
                <NsPoint as objc2::Encode>::ENCODING,
                <NsSize as objc2::Encode>::ENCODING,
            ],
        );
    }

    if matches!(edge, QuakeEdge::Off) {
        return false;
    }
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    // SAFETY: AppKit handle's `ns_view` is a live `NSView*`; `-window` its NSWindow*.
    let ns_window: *mut AnyObject = unsafe {
        let view: *mut AnyObject = appkit.ns_view.as_ptr().cast();
        msg_send![view, window]
    };
    if ns_window.is_null() {
        return false;
    }
    let mut ns_screen: *mut AnyObject = unsafe { msg_send![ns_window, screen] };
    if ns_screen.is_null() {
        ns_screen = unsafe { msg_send![class!(NSScreen), mainScreen] };
    }
    if ns_screen.is_null() {
        return false;
    }
    // SAFETY: `-visibleFrame` returns an NSRect (Cocoa points, bottom-left).
    let vf: NsRect = unsafe { msg_send![ns_screen, visibleFrame] };
    let (vx, vy, vw, vh) = (vf.origin.x, vf.origin.y, vf.size.width, vf.size.height);
    let frac = f64::from(size_percent).clamp(0.1, 1.0);
    let m = f64::from(margin_px);
    // Flush dock rect (Cocoa coords) — mirrors `quake_dock_rect` against the
    // *visible* frame so it sits under the menu bar / clears the Dock.
    let dock = match edge {
        // SAFETY: `-frame` returns the window's NSRect (Cocoa points).
        _ if at_current_frame => unsafe { msg_send![ns_window, frame] },
        QuakeEdge::Top => {
            let h = vh * frac;
            NsRect {
                origin: NsPoint {
                    x: vx,
                    y: vy + vh - h - m,
                },
                size: NsSize {
                    width: vw,
                    height: h,
                },
            }
        }
        QuakeEdge::Bottom => {
            let h = vh * frac;
            NsRect {
                origin: NsPoint { x: vx, y: vy + m },
                size: NsSize {
                    width: vw,
                    height: h,
                },
            }
        }
        QuakeEdge::Left => {
            let w = vw * frac;
            NsRect {
                origin: NsPoint { x: vx + m, y: vy },
                size: NsSize {
                    width: w,
                    height: vh,
                },
            }
        }
        QuakeEdge::Right => {
            let w = vw * frac;
            NsRect {
                origin: NsPoint {
                    x: vx + vw - w - m,
                    y: vy,
                },
                size: NsSize {
                    width: w,
                    height: vh,
                },
            }
        }
        QuakeEdge::Off => return false,
    };
    // Collapsed rect at the dock edge (Slide/Bounce) or a point at the centre
    // (Scale). The window animates between this and `dock`.
    let collapsed = match kind {
        QuakeAnimation::Scale => {
            let cx = dock.origin.x + dock.size.width / 2.0;
            let cy = dock.origin.y + dock.size.height / 2.0;
            NsRect {
                origin: NsPoint {
                    x: cx - 1.0,
                    y: cy - 1.0,
                },
                size: NsSize {
                    width: 2.0,
                    height: 2.0,
                },
            }
        }
        _ => match edge {
            QuakeEdge::Top => NsRect {
                origin: NsPoint {
                    x: dock.origin.x,
                    y: dock.origin.y + dock.size.height - 1.0,
                },
                size: NsSize {
                    width: dock.size.width,
                    height: 1.0,
                },
            },
            QuakeEdge::Bottom => NsRect {
                origin: NsPoint {
                    x: dock.origin.x,
                    y: dock.origin.y,
                },
                size: NsSize {
                    width: dock.size.width,
                    height: 1.0,
                },
            },
            QuakeEdge::Left => NsRect {
                origin: NsPoint {
                    x: dock.origin.x,
                    y: dock.origin.y,
                },
                size: NsSize {
                    width: 1.0,
                    height: dock.size.height,
                },
            },
            QuakeEdge::Right => NsRect {
                origin: NsPoint {
                    x: dock.origin.x + dock.size.width - 1.0,
                    y: dock.origin.y,
                },
                size: NsSize {
                    width: 1.0,
                    height: dock.size.height,
                },
            },
            QuakeEdge::Off => return false,
        },
    };

    // SAFETY: standard NSWindow frame setters; `Bool` matches the ObjC BOOL.
    unsafe {
        if showing {
            // Place collapsed (no animation) while hidden, reveal, then animate
            // to the flush dock rect.
            let _: () =
                msg_send![ns_window, setFrame: collapsed, display: Bool::NO, animate: Bool::NO];
            window.set_visible(true);
            let _: () =
                msg_send![ns_window, setFrame: dock, display: Bool::YES, animate: Bool::YES];
        } else {
            // Animate down to collapsed, then hide.
            let _: () =
                msg_send![ns_window, setFrame: collapsed, display: Bool::YES, animate: Bool::YES];
            hide_quake_window(window);
        }
    }
    true
}

/// macOS: bring the app to the foreground so a Quake show triggered from
/// another app (or Space) actually takes keyboard focus. winit's
/// `focus_window` alone does not activate a background app.
#[cfg(target_os = "macos")]
pub(crate) fn macos_activate() {
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};
    // SAFETY: standard NSApplication activation call on the shared app.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if !app.is_null() {
            let _: () = msg_send![app, activateIgnoringOtherApps: Bool::YES];
        }
    }
}

/// Hide a Quake window, handing keyboard focus back to the app the user came
/// from.
///
/// On macOS focus belongs to the *application*: ordering its last window out
/// leaves terminale active with nothing on screen, and typing goes nowhere until
/// the user clicks something. Hiding the application makes the system activate
/// the previous one. Skipped while another terminale window (Settings, a second
/// terminal) is still up, and when the user has already moved to another app.
fn hide_quake_window(window: &Window) {
    window.set_visible(false);
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};
        // SAFETY: standard NSApplication / NSWindow calls on the main thread;
        // the array and its windows are owned by the shared application.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if app.is_null() {
                return;
            }
            let active: Bool = msg_send![app, isActive];
            if !active.as_bool() {
                return;
            }
            let windows: *mut AnyObject = msg_send![app, windows];
            let count: usize = msg_send![windows, count];
            for i in 0..count {
                let w: *mut AnyObject = msg_send![windows, objectAtIndex: i];
                let visible: Bool = msg_send![w, isVisible];
                if visible.as_bool() {
                    return;
                }
            }
            let _: () = msg_send![app, hide: std::ptr::null_mut::<AnyObject>()];
        }
    }
}

/// macOS: undo the application-level hide of [`hide_quake_window`], without
/// which a window ordered in stays invisible. No-op when not hidden.
#[cfg(target_os = "macos")]
fn macos_unhide() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    // SAFETY: standard NSApplication call on the shared app, main thread.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if !app.is_null() {
            let _: () = msg_send![app, unhideWithoutActivation];
        }
    }
}

/// Snap the focused window to an edge / centre / full of its **current**
/// monitor, using the pure [`terminale_config::snap_window_rect`] math. No-op
/// when no monitor can be queried. Cancels Quake animation state so the snap
/// position sticks.
pub(crate) fn snap_window(state: &mut RunningState, edge: terminale_config::SnapEdge) {
    let Some(mon) = state
        .window
        .current_monitor()
        .or_else(|| state.window.primary_monitor())
        .or_else(|| state.window.available_monitors().next())
    else {
        return;
    };
    let mpos = mon.position();
    // Panic-safe: a monitor handle can be momentarily invalid right after the
    // OS resumes from standby (winit's inherent `size()` would unwrap-panic).
    let Some(msize) = crate::monitor_names::monitor_size(&mon) else {
        return;
    };
    let size = state.window.inner_size();
    let pos = state.window.outer_position().unwrap_or_default();
    // Snap against the monitor's usable area so a half/quarter tile doesn't
    // slide under the desktop's panels (the macOS menu bar / Dock, a GNOME or
    // KDE bar). Identical to the full monitor rect where nothing is reserved.
    let area = dock_work_area(&state.window, (mpos.x, mpos.y, msize.width, msize.height));
    // Wayland refuses every geometry request, so a geometric "fill the monitor"
    // maximize is a no-op there — but the compositor-side maximize state is
    // available and does exactly the right thing. Use it as the fallback so at
    // least this one snap works on a native Wayland surface.
    #[cfg(all(unix, not(target_os = "macos")))]
    if edge == terminale_config::SnapEdge::Maximize
        && !crate::linux_window::supports_positioning(&state.window)
    {
        state.window.set_maximized(true);
        state.quake_anim = None;
        state.quake_user_rect = None;
        state.quake_last_dock_rect = Some(area);
        state.window.request_redraw();
        return;
    }
    // A maximized window ignores geometry requests on most window managers, so
    // drop the state before repositioning or the snap silently does nothing.
    if state.window.is_maximized() {
        state.window.set_maximized(false);
    }
    let rect =
        terminale_config::snap_window_rect(area, edge, (pos.x, pos.y, size.width, size.height));
    // A snap supersedes any in-flight Quake slide. If a Fade was mid-flight,
    // restore full opacity — the cancelled animation would otherwise leave
    // the window semi-transparent.
    if state.quake_anim.is_some() {
        set_window_alpha(&state.window, 255);
    }
    state.quake_anim = None;
    // An explicit user re-position also supersedes any remembered floating
    // geometry: the next Quake show must re-dock from the current monitor,
    // not replay a stale quake_user_rect captured by a title-bar un-dock.
    state.quake_user_rect = None;
    // The snapped rect is the new docked baseline so a later title-bar drag
    // still detects the un-dock against it (maybe_undock_quake_on_drag
    // compares the live geometry to quake_last_dock_rect). quake_pre_dock_rect
    // is left untouched on purpose — it holds the genuine pre-dock floating
    // size a future drag should restore.
    state.quake_last_dock_rect = Some(rect);
    apply_window_rect(&state.window, rect, true);
    state.window.request_redraw();
}

// ── Snap-layout chooser ───────────────────────────────────────────────────────

/// Open the snap-layout chooser overlay. Sets the renderer state and the
/// `snap_chooser_open` flag so mouse/keyboard handlers can route to it.
pub(crate) fn open_snap_chooser(state: &mut RunningState) {
    state.snap_chooser_open = true;
    state
        .renderer
        .set_snap_chooser(Some(terminale_render::SnapChooserOverlay { hovered: None }));
    state.window.request_redraw();
}

/// Close the snap-layout chooser overlay without applying any snap.
pub(crate) fn close_snap_chooser(state: &mut RunningState) {
    state.snap_chooser_open = false;
    state.renderer.set_snap_chooser(None);
    state.window.request_redraw();
}

/// Apply the snap layout at `cell_idx` (into [`terminale_render::SNAP_CHOOSER_CELLS`])
/// and close the chooser.
pub(crate) fn snap_chooser_apply(state: &mut RunningState, cell_idx: usize) {
    use terminale_render::{SnapChooserCell, SNAP_CHOOSER_CELLS};
    let Some(&cell) = SNAP_CHOOSER_CELLS.get(cell_idx) else {
        return;
    };
    let edge = match cell {
        SnapChooserCell::Left => terminale_config::SnapEdge::Left,
        SnapChooserCell::Right => terminale_config::SnapEdge::Right,
        SnapChooserCell::Top => terminale_config::SnapEdge::Top,
        SnapChooserCell::Bottom => terminale_config::SnapEdge::Bottom,
        SnapChooserCell::TopLeft => terminale_config::SnapEdge::TopLeft,
        SnapChooserCell::TopRight => terminale_config::SnapEdge::TopRight,
        SnapChooserCell::BottomLeft => terminale_config::SnapEdge::BottomLeft,
        SnapChooserCell::BottomRight => terminale_config::SnapEdge::BottomRight,
        SnapChooserCell::Center => terminale_config::SnapEdge::Center,
        SnapChooserCell::Maximize => terminale_config::SnapEdge::Maximize,
    };
    close_snap_chooser(state);
    snap_window(state, edge);
}

// ── rects_close / lerp ───────────────────────────────────────────────────────

/// Whether two window rects are within `tol` pixels on every component.
/// Used to tell whether the user nudged/resized a docked Quake window away
/// from the dock rect we applied (vs. it sitting exactly where we put it).
pub(crate) fn rects_close(
    a: terminale_config::WindowRect,
    b: terminale_config::WindowRect,
    tol: i32,
) -> bool {
    (a.0 - b.0).abs() <= tol
        && (a.1 - b.1).abs() <= tol
        && (i64::from(a.2) - i64::from(b.2)).abs() <= i64::from(tol)
        && (i64::from(a.3) - i64::from(b.3)).abs() <= i64::from(tol)
}

/// The user-adjusted geometry to remember when a docked Quake window hides at
/// `now`: `now` itself once it differs from the dock rect we applied, nothing
/// when the window sits at the dock (including when the user put it back
/// there). Without a dock rect to compare to, only an existing one is updated.
#[must_use]
pub(crate) fn user_rect_on_hide(
    dock: Option<terminale_config::WindowRect>,
    user: Option<terminale_config::WindowRect>,
    now: terminale_config::WindowRect,
) -> Option<terminale_config::WindowRect> {
    match dock {
        Some(dock) => (!rects_close(dock, now, 6)).then_some(now),
        None => user.map(|_| now),
    }
}

/// Chrome-style un-dock on title-bar drag. Called right before a title-bar
/// `drag_window()`: when the Quake window is currently sitting AT its dock
/// geometry, shrink it back to the floating size it had before the first
/// dock (`quake_pre_dock_rect`), repositioning so the grabbed title-bar
/// point stays under the cursor proportionally — exactly like dragging a
/// maximized browser window. The restored geometry is recorded as the
/// user-adjusted rect so subsequent hide/show cycles keep it instead of
/// re-docking.
pub(crate) fn maybe_undock_quake_on_drag(state: &mut RunningState, cursor_px: (f32, f32)) {
    // Only while the Quake window is shown in dock mode at the dock
    // geometry. A present user rect means it is already un-docked; no
    // animation may be in flight (a mid-slide rect is not "docked").
    if !state.quake_visible || state.quake_user_rect.is_some() || state.quake_anim.is_some() {
        return;
    }
    let Some(dock) = state.quake_last_dock_rect else {
        return;
    };
    let Some(pre) = state.quake_pre_dock_rect else {
        return;
    };
    let pos = state.window.outer_position().unwrap_or_default();
    let size = state.window.inner_size();
    let cur = (pos.x, pos.y, size.width, size.height);
    // Bail unless the window actually sits at the dock rect (tolerance for
    // DWM nudging it by a few px).
    if !rects_close(cur, dock, 12) {
        return;
    }
    // Nothing to restore if the pre-dock geometry is degenerate or already
    // matches the dock size.
    if pre.2 == 0 || pre.3 == 0 || rects_close(pre, cur, 12) {
        return;
    }
    // Keep the grabbed point under the cursor proportionally on the x axis;
    // keep the title bar (window top) at its current screen height so the
    // cursor stays on it when the OS drag takes over.
    #[allow(clippy::cast_possible_truncation)]
    let new_x = (f64::from(pos.x) + f64::from(cursor_px.0)
        - f64::from(cursor_px.0) * f64::from(pre.2) / f64::from(size.width.max(1)))
    .round() as i32;
    let target = (new_x, pos.y, pre.2, pre.3);
    apply_window_rect(&state.window, target, true);
    state.quake_user_rect = Some(target);
    tracing::debug!(?dock, ?pre, ?target, "quake: un-docked on title-bar drag");
}

/// Linear-interpolate **both position and size** between two rects.
/// Used by every geometric Quake animation (Slide/Bounce/Scale): the reveal
/// grows the window from a collapsed rect at the dock edge to the full
/// target, so size always interpolates alongside position.
pub(crate) fn lerp_rect_full(
    a: terminale_config::WindowRect,
    b: terminale_config::WindowRect,
    t: f32,
) -> terminale_config::WindowRect {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lerp_i = |s: i32, e: i32| s + ((e - s) as f32 * t) as i32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lerp_u = |s: u32, e: u32| (s as f32 + (e as f32 - s as f32) * t).round() as u32;
    (
        lerp_i(a.0, b.0),
        lerp_i(a.1, b.1),
        lerp_u(a.2, b.2),
        lerp_u(a.3, b.3),
    )
}

// ── collapsed_edge_rect / scale_origin_rect ──────────────────────────────────

/// Compute the collapsed start rect for a Quake show animation (and the
/// collapsed end rect for a hide animation) for the Slide/Bounce reveal.
///
/// The window is collapsed to a 1-px strip **at the dock edge, inside the
/// monitor** — the docked edge stays pinned and only the perpendicular extent
/// animates. Unlike the old fully-past-the-edge translation, no interpolated
/// frame ever leaves the monitor, so a display stacked above/beside never
/// shows the window mid-slide. For `QuakeEdge::Off` or when `mon_rect` is
/// unavailable, the window collapses in place at the target's own top edge.
///
/// Unit-testable: no RunningState dependencies.
pub(crate) fn collapsed_edge_rect(
    edge: terminale_config::QuakeEdge,
    mon_rect: Option<terminale_config::MonitorRect>,
    target: terminale_config::WindowRect,
) -> terminale_config::WindowRect {
    use terminale_config::QuakeEdge;
    let (tx, ty, tw, th) = target;

    match (edge, mon_rect) {
        // Top-docked: top edge pinned at the monitor top, height collapsed.
        (QuakeEdge::Top, Some((_, my, _, _))) => (tx, my, tw, 1),
        // Bottom-docked: bottom edge pinned at the monitor bottom.
        (QuakeEdge::Bottom, Some((_, my, _, mh))) => {
            #[allow(clippy::cast_possible_wrap)]
            let y = my + mh as i32 - 1;
            (tx, y, tw, 1)
        }
        // Left-docked: left edge pinned, width collapsed.
        (QuakeEdge::Left, Some((mx, _, _, _))) => (mx, ty, 1, th),
        // Right-docked: right edge pinned.
        (QuakeEdge::Right, Some((mx, _, mw, _))) => {
            #[allow(clippy::cast_possible_wrap)]
            let x = mx + mw as i32 - 1;
            (x, ty, 1, th)
        }
        // Free-floating or no monitor info: collapse in place (top edge of
        // the target rect) — never translate off the visible area.
        _ => (tx, ty, tw, 1),
    }
}

/// Collapsed start/end rect for the `Scale` animation: a 1×1 point at the
/// **centre of the dock edge**, so the window zooms in/out from that point
/// (both axes), staying inside the monitor the whole time. Distinguishes
/// Scale visually from the axis-only Slide reveal.
pub(crate) fn scale_origin_rect(
    edge: terminale_config::QuakeEdge,
    mon_rect: Option<terminale_config::MonitorRect>,
    target: terminale_config::WindowRect,
) -> terminale_config::WindowRect {
    use terminale_config::QuakeEdge;
    let (tx, ty, tw, th) = target;
    #[allow(clippy::cast_possible_wrap)]
    let (cx, cy) = (tx + (tw / 2) as i32, ty + (th / 2) as i32);

    match (edge, mon_rect) {
        (QuakeEdge::Top, Some((_, my, _, _))) => (cx, my, 1, 1),
        (QuakeEdge::Bottom, Some((_, my, _, mh))) => {
            #[allow(clippy::cast_possible_wrap)]
            let y = my + mh as i32 - 1;
            (cx, y, 1, 1)
        }
        (QuakeEdge::Left, Some((mx, _, _, _))) => (mx, cy, 1, 1),
        (QuakeEdge::Right, Some((mx, _, mw, _))) => {
            #[allow(clippy::cast_possible_wrap)]
            let x = mx + mw as i32 - 1;
            (x, cy, 1, 1)
        }
        // Free-floating: zoom from the target's top-centre.
        _ => (cx, ty, 1, 1),
    }
}

/// Pick the animation's collapsed rest rect for the given style. `Fade`
/// keeps the full target geometry (only opacity animates); `None` is
/// handled by the callers (instant).
pub(crate) fn anim_rest_rect(
    kind: terminale_config::QuakeAnimation,
    edge: terminale_config::QuakeEdge,
    mon_rect: Option<terminale_config::MonitorRect>,
    target: terminale_config::WindowRect,
) -> terminale_config::WindowRect {
    use terminale_config::QuakeAnimation;
    match kind {
        QuakeAnimation::Scale => scale_origin_rect(edge, mon_rect, target),
        QuakeAnimation::Fade => target,
        _ => collapsed_edge_rect(edge, mon_rect, target),
    }
}

/// Minimum wall-clock gap between two Quake animation frames, from the
/// configured frame rate.
///
/// The pump runs from the event loop's idle callback, which fires once per
/// event batch — not on a timer — so the `WaitUntil` deadline it returns is
/// only an upper bound on the gap between frames. The resize events the
/// animation itself generates wake the loop straight back up, so without a
/// floor the pump renders as fast as the machine allows: a 350 ms close was
/// measured at 114 frames (327 fps) on X11, half of them re-applying a rect
/// identical to the previous frame. That flood is what makes the animation
/// look slow — the compositor cannot keep up with it.
pub(crate) fn anim_frame_budget(fps: u32) -> std::time::Duration {
    std::time::Duration::from_micros(1_000_000 / u64::from(fps.clamp(15, 240)))
}

// ── set_window_alpha ─────────────────────────────────────────────────────────

/// Set the whole-window opacity (0 = fully transparent, 255 = opaque) for
/// the `Fade` Quake animation. Windows-only: flips `WS_EX_LAYERED` on and
/// drives `SetLayeredWindowAttributes`; at `alpha == 255` the layered bit is
/// removed again so the window returns to the normal (non-layered)
/// presentation path. No-op on other platforms (Fade degrades to instant).
#[cfg(target_os = "windows")]
pub(crate) fn set_window_alpha(window: &Window, alpha: u8) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "user32")]
    extern "system" {
        fn GetWindowLongPtrW(hwnd: isize, n_index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, n_index: i32, dw_new_long: isize) -> isize;
        fn SetLayeredWindowAttributes(hwnd: isize, color: u32, alpha: u8, flags: u32) -> i32;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_LAYERED: isize = 0x0008_0000;
    const LWA_ALPHA: u32 = 0x0000_0002;

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return;
    };
    let hwnd = h.hwnd.get();
    // SAFETY: hwnd is a live Win32 HWND owned by winit; these user32 calls
    // are documented as safe with any valid HWND.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if alpha == 255 {
            // Fully opaque: restore the normal presentation path.
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur & !WS_EX_LAYERED);
        } else {
            if cur & WS_EX_LAYERED == 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur | WS_EX_LAYERED);
            }
            SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
        }
    }
}

/// macOS: set the whole-window opacity via `-[NSWindow setAlphaValue:]`, so the
/// Quake `Fade` animation works on the dock the same way `SetLayeredWindowAttributes`
/// drives it on Windows.
#[cfg(target_os = "macos")]
pub(crate) fn set_window_alpha(window: &Window, alpha: u8) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return;
    };
    let a = f64::from(alpha) / 255.0;
    // SAFETY: the AppKit handle's `ns_view` is a live `NSView*`; `-window` gives
    // its `NSWindow*`, and `-setAlphaValue:` is a standard NSWindow setter.
    unsafe {
        let view: *mut AnyObject = appkit.ns_view.as_ptr().cast();
        let ns_window: *mut AnyObject = msg_send![view, window];
        if !ns_window.is_null() {
            let _: () = msg_send![ns_window, setAlphaValue: a];
        }
    }
}

/// Linux / BSD: set the whole-window opacity via the EWMH
/// `_NET_WM_WINDOW_OPACITY` property, which every compositing window manager
/// (mutter, kwin, picom, …) honours. This is what makes the Quake `Fade`
/// animation work here; it used to be an unconditional no-op. Silently does
/// nothing on a native Wayland surface, which has no equivalent protocol.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn set_window_alpha(window: &Window, alpha: u8) {
    crate::linux_window::set_window_opacity(window, alpha);
}

#[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
pub(crate) fn set_window_alpha(_window: &Window, _alpha: u8) {}

// ── refresh_quake_last_monitor ────────────────────────────────────────────────

/// Refresh the cached `quake_last_monitor` while the window is visible.
///
/// This must be called on every event that can indicate the window has
/// changed monitors (`WindowEvent::Moved`, `Focused(true)`, `Resized`,
/// `ScaleFactorChanged`, `MouseInput::Pressed`). Not on pointer motion: the
/// pointer travelling cannot move the window, and on X11 each probe is two
/// blocking round trips to the server.
///
/// # Why skip hidden windows
///
/// Once a Quake window is hidden its position rect is still in memory at
/// wherever it last was.  `Window::current_monitor()` uses that rect to
/// determine the monitor — usually correct, but not guaranteed.  We already
/// snapshot the monitor at hide-time in `toggle_quake`, so there's nothing
/// useful to update while hidden.
///
/// # Cost
///
/// A geometry probe (`outer_position` + `inner_size`, each a server round
/// trip on X11) plus one `Option<String>` comparison. Skips immediately when
/// the window is not visible.
pub(crate) fn refresh_quake_last_monitor(state: &mut RunningState) {
    // Skip when the window is hidden — the OS-parked rect may be stale.
    if !state.quake_visible {
        return;
    }
    // Skip while a slide is in flight: every animation frame repositions the
    // window, which fires `Moved`, which lands here — and the monitor probe
    // is a non-trivial OS round-trip on macOS. Doing it 60×/s mid-slide just
    // adds stutter; the monitor can't change during the animation anyway, and
    // it's refreshed again on the next real `Moved`/`Focused`/`Resized`.
    if state.quake_anim.is_some() {
        return;
    }
    // Resolve the monitor by the window's own geometry rather than trusting
    // `Window::current_monitor()`: on Windows the latter is unreliable for a
    // window that has just crossed a monitor boundary or straddles two
    // displays, which is exactly the moment we care about. If we can't resolve
    // a monitor at all, KEEP the previous snapshot — never clobber a good
    // value with `None` (doing so made `QuakeDisplay::Current` fall back to
    // `current_monitor()` on the next show and reappear on the wrong screen).
    let Some(new_mon) = monitor_for_window(&state.window) else {
        return;
    };
    // Only write when the handle has actually changed (name-based comparison
    // because `MonitorHandle` does not implement `PartialEq`).
    // Panic-safe name reads: `quake_last_monitor` is a handle we snapshotted
    // earlier, so after a standby/resume cycle it may be invalid — winit's
    // inherent `name()` unwrap-panics on it (OS error 1461). See
    // [`crate::monitor_names::monitor_name`].
    let new_name = crate::monitor_names::monitor_name(&new_mon);
    let old_name = state
        .quake_last_monitor
        .as_ref()
        .and_then(crate::monitor_names::monitor_name);
    if new_name != old_name {
        state.quake_last_monitor = Some(new_mon);
    }
}

/// The monitor the mouse pointer is on, when the system will say.
///
/// Returns `None` where the global pointer position is not available to a
/// client — a native Wayland surface — leaving the caller to fall back to
/// whatever it knows about the window itself.
fn monitor_under_pointer(
    monitors: &[winit::monitor::MonitorHandle],
) -> Option<winit::monitor::MonitorHandle> {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let point = crate::linux_window::pointer_position()?;
        // Same geometry list `monitor_index_for_point` expects, built with the
        // panic-safe size read: a handle can go stale across a resume.
        let rects: Vec<(i32, i32, u32, u32)> = monitors
            .iter()
            .filter_map(|m| {
                let size = crate::monitor_names::monitor_size(m)?;
                let pos = m.position();
                Some((pos.x, pos.y, size.width, size.height))
            })
            .collect();
        // `filter_map` may have dropped entries, so the index is into `rects`,
        // not `monitors` — rebuild the correspondence rather than assuming it.
        if rects.len() != monitors.len() {
            return None;
        }
        let idx = monitor_index_for_point(&rects, point)?;
        monitors.get(idx).cloned()
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = monitors;
        None
    }
}

// ── monitor_for_window / monitor_index_for_point ──────────────────────────────

/// Resolve the monitor the window currently sits on **by geometry** — the
/// monitor whose physical-pixel rect contains the window's centre point.
///
/// This is more reliable than [`winit::window::Window::current_monitor`] on
/// Windows, where that call can report the wrong display (or `None`) for a
/// window that has just moved across a monitor boundary or straddles two
/// displays. Falls back to `current_monitor()` when the window rect can't be
/// read or there are no enumerable monitors.
pub(crate) fn monitor_for_window(window: &Window) -> Option<winit::monitor::MonitorHandle> {
    let Ok(pos) = window.outer_position() else {
        return window.current_monitor();
    };
    let size = window.inner_size();
    #[allow(clippy::cast_possible_wrap)]
    let center = (
        pos.x + (size.width / 2) as i32,
        pos.y + (size.height / 2) as i32,
    );
    monitor_at(window, center)
}

/// The monitor containing (or nearest to) a point in physical px, falling back
/// to the one the OS reports for `window`.
fn monitor_at(window: &Window, point: (i32, i32)) -> Option<winit::monitor::MonitorHandle> {
    let monitors: Vec<_> = window.available_monitors().collect();
    let rects: Vec<(i32, i32, u32, u32)> = monitors
        .iter()
        .map(|m| {
            let p = m.position();
            // Panic-safe: skip a momentarily-invalid handle gracefully (0×0
            // never contains the window centre, so it drops out of the search).
            let s = crate::monitor_names::monitor_size(m).unwrap_or_default();
            (p.x, p.y, s.width, s.height)
        })
        .collect();
    monitor_index_for_point(&rects, point)
        .map(|i| monitors[i].clone())
        .or_else(|| window.current_monitor())
}

/// Index of the monitor whose physical-pixel rect `(x, y, w, h)` contains
/// `point`. When no rect strictly contains the point (the window centre sits
/// in a gap or just outside any display), returns the monitor whose centre is
/// nearest, so the result is always a real display. `None` only for an empty
/// slice.
///
/// Pure function: no `RunningState`/winit dependency, unit-testable.
#[must_use]
pub(crate) fn monitor_index_for_point(
    monitors: &[(i32, i32, u32, u32)],
    point: (i32, i32),
) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    let (px, py) = point;
    // Prefer a strict containment hit (half-open rect: [x, x+w) × [y, y+h)).
    for (i, &(mx, my, mw, mh)) in monitors.iter().enumerate() {
        #[allow(clippy::cast_possible_wrap)]
        if px >= mx && px < mx + mw as i32 && py >= my && py < my + mh as i32 {
            return Some(i);
        }
    }
    // No containment — pick the monitor whose centre is nearest the point.
    let mut best = 0usize;
    let mut best_d = i64::MAX;
    for (i, &(mx, my, mw, mh)) in monitors.iter().enumerate() {
        #[allow(clippy::cast_possible_wrap)]
        let cx = mx + (mw / 2) as i32;
        #[allow(clippy::cast_possible_wrap)]
        let cy = my + (mh / 2) as i32;
        let dx = i64::from(px - cx);
        let dy = i64::from(py - cy);
        let d = dx * dx + dy * dy;
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    Some(best)
}

// ── toggle_quake ─────────────────────────────────────────────────────────────

/// Toggle Quake mode. Two behaviours depending on `quake_cfg.edge`:
///
/// * `Off` (default): a pure show/hide — the window's exact geometry
///   (outer position + inner size) is snapshotted on hide and restored
///   on show, so Quake reappears wherever the user last left it.
/// * `Top` / `Bottom` / `Left` / `Right` (edge docking): the window
///   snaps to that edge of the chosen monitor on every show, sized as
///   `size_percent` of the perpendicular extent and inset by `margin_px`
///   along the dock axis. The chosen monitor follows `quake_cfg.display`
///   — current / primary / specific index.
///
/// The transition runs through the configured `animation`:
/// `Slide`/`Bounce`/`Scale` interpolate the OS **window geometry**
/// (sliding the window in/out from the dock edge); `None` is instant.
/// All in-content shader overlays have been removed.
///
/// `focus_on_show` controls whether a SHOW also grabs OS keyboard focus for
/// this window. It is `true` for a normal single-window toggle. It is `false`
/// when several windows are revealed together (multi-window Quake): the caller
/// then focuses exactly ONE window afterwards, because issuing `focus_window()`
/// for every window in a row is a burst of foreground-steal requests the OS
/// resolves unpredictably (focus lands on whichever window was shown last, not
/// the one the user left off in). Hiding ignores this flag.
pub(crate) fn toggle_quake(
    state: &mut RunningState,
    quake_cfg: &terminale_config::QuakeConfig,
    focus_on_show: bool,
) {
    use terminale_config::QuakeAnimation;
    let animated = !matches!(quake_cfg.animation, QuakeAnimation::None);
    let dur = std::time::Duration::from_millis(u64::from(quake_cfg.animation_ms.clamp(0, 2000)));

    // The Quake hotkey combo is consumed by the OS (WM_HOTKEY), so winit never
    // delivers the modifier release while the window is hidden. Clear any stale
    // modifier state here too (belt-and-braces with the Focused handler) so the
    // first keypress after a toggle is typed verbatim instead of being read as a
    // Ctrl/Alt+<key> shortcut.
    state.modifiers = winit::keyboard::ModifiersState::empty();

    if state.quake_visible {
        // Hiding — snapshot the exact geometry so the next show is a 1:1
        // restore. `outer_position` fails on Wayland (and can fail transiently
        // elsewhere); falling back to the origin there would silently rewrite
        // the remembered position to (0, 0), so keep the previous snapshot's
        // coordinates instead and only refresh the size.
        let size = state.window.inner_size();
        let (px, py) = match state.window.outer_position() {
            Ok(p) => (p.x, p.y),
            Err(_) => state.quake_saved_rect.map_or((0, 0), |r| (r.0, r.1)),
        };
        let mut rect = (px, py, size.width, size.height);
        // A toggle can land while the SHOW animation is still in flight; the
        // live window geometry is then an interpolated mid-slide frame, not
        // where the window rests. Saving it would corrupt the position
        // memory (and be misread as a user adjustment just below, since it
        // differs from the dock rect). Use the animation's resting target.
        if let Some(anim) = &state.quake_anim {
            if anim.showing {
                rect = anim.to;
            }
        }
        state.quake_saved_rect = Some(rect);
        // Dock mode: if the user moved/resized the window away from the dock
        // rect we last applied, remember that geometry so the next show
        // restores it verbatim instead of snapping back to the dock size.
        // (`quake_last_dock_rect` is `None` on the very first hide — before
        // the window has ever been docked — so the first show still docks.)
        if quake_cfg.edge != terminale_config::QuakeEdge::Off {
            state.quake_user_rect =
                user_rect_on_hide(state.quake_last_dock_rect, state.quake_user_rect, rect);
        }
        // Snapshot the current monitor NOW while the window is still visible.
        // `Window::current_monitor()` is reliable only when the window is
        // on-screen; after hiding the rect may sit on the wrong monitor and
        // the call would return a stale result.  We use this snapshot in
        // `compute_quake_target` to resolve `QuakeDisplay::Current` correctly
        // across hide/show cycles. Skip the refresh while an animation is in
        // flight — the window may be mid-slide (even partially off-screen)
        // and would report the wrong monitor; the previous snapshot is the
        // accurate one in that case.
        if state.quake_anim.is_none() {
            // Geometry-based resolution (robust on Windows); never clobber a
            // good snapshot with `None`.
            if let Some(m) = monitor_for_window(&state.window) {
                state.quake_last_monitor = Some(m);
            }
        }
        state.quake_visible = false;

        // macOS geometric animations: collapse via AppKit's native frame
        // animation (smooth), then hide. `Fade`/`None` fall through.
        #[cfg(target_os = "macos")]
        if quake_cfg.edge != terminale_config::QuakeEdge::Off
            && animated
            && dur.as_millis() > 0
            && !matches!(quake_cfg.animation, QuakeAnimation::Fade)
            && macos_dock_anim(
                &state.window,
                quake_cfg.edge,
                quake_cfg.size_percent,
                quake_cfg.margin_px,
                quake_cfg.animation,
                state.quake_user_rect.is_some(),
                false,
            )
        {
            state.quake_anim = None;
            return;
        }

        if animated && dur.as_millis() > 0 {
            // Slide/Bounce: collapse the window onto the dock edge (reveal in
            // reverse); Scale: shrink to a point at the edge centre; Fade:
            // geometry stays put and only the opacity animates. Every variant
            // stays inside the monitor — no frame ever crosses onto a
            // neighbouring display.
            let mon_rect = compute_quake_target(state, quake_cfg).and_then(|(_, m)| m);
            let off = anim_rest_rect(quake_cfg.animation, quake_cfg.edge, mon_rect, rect);
            // Rapid-toggle: if a SHOW animation is still in flight, collapse
            // from the live (mid-reveal) geometry instead of jumping back to
            // the resting rect first. The SAVED rect above stays `anim.to`
            // (the resting geometry) — only the animation start differs.
            let from = if state.quake_anim.is_some() {
                let p = state.window.outer_position().unwrap_or_default();
                let s = state.window.inner_size();
                (p.x, p.y, s.width, s.height)
            } else {
                rect
            };
            state.quake_anim = Some(QuakeAnim {
                start: std::time::Instant::now(),
                duration: dur,
                showing: false,
                from,
                to: off,
                anim_kind: quake_cfg.animation,
                easing: quake_cfg.easing,
                frame_budget: anim_frame_budget(quake_cfg.animation_fps),
                last_frame: None,
                last_rect: None,
            });
            state.window.request_redraw();
        } else {
            state.quake_anim = None;
            // A Fade interrupted mid-flight (rapid toggle, animation switched
            // to None, config reload) may have left the window layered and
            // semi-transparent. A window must NEVER be hidden in that state:
            // the next show would come back invisible, and a layered wgpu
            // surface can wedge presentation. Pump completion and snaps
            // already restore; this instant path must too.
            set_window_alpha(&state.window, 255);
            hide_quake_window(&state.window);
        }
        return;
    }

    // Showing — compute the target rect:
    //   edge == Off  → restore exact saved geometry (legacy behaviour);
    //   edge != Off  → compute from the selected monitor + size + margin.
    state.quake_visible = true;
    #[cfg(target_os = "macos")]
    macos_unhide();
    // The window is about to be presentable again. A previous hide very likely
    // ended with the compositor refusing frames to the collapsing window, which
    // latches `presentation_throttled`; leaving it latched here would make the
    // reveal skip every paint and animate stale content. Clear it and let the
    // first successful frame confirm the window is back.
    state.presentation_throttled = false;
    // Keep the drop-down on every virtual desktop when configured, so the
    // hotkey still finds it after switching desktop. Re-asserted on each show
    // so a live config change takes effect on the next toggle.
    set_window_on_all_desktops(&state.window, quake_cfg.show_on_all_desktops);
    // Swallow keypresses for a short window after the show: when shown via the
    // global hotkey, the still-held trigger key (e.g. the "1" in Ctrl+Shift+1)
    // would otherwise leak into the shell once the window gains focus.
    let now = std::time::Instant::now();
    state.quake_input_suppress_until = Some(now + std::time::Duration::from_millis(200));
    // Auto-repeat of that same still-held key outlives the window above: the OS
    // repeat delay is ~500 ms, so a chord held a moment too long starts firing
    // long after the reveal is done. Keep dropping repeats until the key is
    // actually released (see `quake_repeat_suppress_until`), bounded so a lost
    // release event can't wedge the keyboard.
    state.quake_repeat_suppress_until = Some(now + std::time::Duration::from_secs(3));
    tracing::debug!(trigger = ?state.quake_trigger_key, "quake: armed trigger-key suppression");
    // Free-floating mode never docks, so any persisted dock geometry is
    // irrelevant — drop it so a later switch back to dock mode starts clean.
    if quake_cfg.edge == terminale_config::QuakeEdge::Off {
        state.quake_user_rect = None;
        state.quake_last_dock_rect = None;
        state.quake_pre_dock_rect = None;
    }
    let target_and_mon = compute_quake_target(state, quake_cfg);
    tracing::debug!(
        edge = ?quake_cfg.edge,
        target = ?target_and_mon.map(|(r, _)| r),
        dock_area = ?target_and_mon.and_then(|(_, m)| m),
        "quake: showing"
    );
    // Record the dock rect we're about to apply as the baseline for
    // detecting later user adjustments — but only when we actually docked
    // (no user-adjusted geometry is overriding it).
    if quake_cfg.edge != terminale_config::QuakeEdge::Off && state.quake_user_rect.is_none() {
        state.quake_last_dock_rect = target_and_mon.map(|(r, _)| r);
        // Capture the pre-dock floating geometry once, so a title-bar drag can
        // pop the window back out to that size (Chrome un-maximize style).
        if state.quake_pre_dock_rect.is_none() {
            state.quake_pre_dock_rect = state.quake_saved_rect;
        }
    }

    // Over a full-screen app, drop down on top of it: activating terminale would
    // slide the user to a desktop Space instead. Decided on every show, while
    // the window is hidden.
    #[cfg(target_os = "macos")]
    let over_full_screen = {
        let over = state.window.fullscreen().is_none()
            && target_and_mon.is_some_and(|(r, _)| macos_full_screen_app_at(&state.window, r));
        let overlay = crate::macos_overlay::set_overlay(&state.window, over);
        tracing::debug!(over, overlay, "quake: full-screen app in front");
        overlay
    };

    // Apply the window-wide always-on-top flag — Quake no longer overrides
    // it. `window.always_on_top` is the single source of truth for all
    // window modes including docked Quake.
    apply_window_level(&state.window, state.always_on_top);

    // macOS dock modes: the dock geometry is computed against the screen work
    // area (see `compute_quake_target`/`dock_work_area`), so the shared winit
    // animation path below positions the window flush (AppKit's menu-bar frame
    // constraining is off since the window was created). Activate so a Quake
    // show triggered from another app takes keyboard focus.
    #[cfg(target_os = "macos")]
    if quake_cfg.edge != terminale_config::QuakeEdge::Off && !over_full_screen {
        macos_activate();
    }

    // macOS geometric animations (Slide/Bounce/Scale) run through AppKit's
    // native, compositor-driven frame animation — smooth, unlike the per-frame
    // winit pump which resizes the wgpu surface every frame and stutters here.
    // AppKit doesn't redraw the wgpu surface during its (synchronous) animation,
    // so we first render one full-size frame into the (still hidden) surface;
    // the animation then expands that live content instead of revealing blank.
    // `Fade` (cheap alpha ramp) and `None` (instant) fall through to the shared
    // path below.
    #[cfg(target_os = "macos")]
    if quake_cfg.edge != terminale_config::QuakeEdge::Off
        && animated
        && dur.as_millis() > 0
        && !matches!(quake_cfg.animation, QuakeAnimation::Fade)
    {
        if let Some((rect, _)) = target_and_mon {
            let (_, _, rw, rh) = rect;
            // Pre-render the docked content while hidden (no flash): place at the
            // flush dock rect, size the surface + grid, draw one frame.
            apply_window_rect(&state.window, rect, true);
            state.renderer.resize(rw, rh);
            crate::resize_all_tabs(state, rw, rh);
            crate::render_main(state);
            if macos_dock_anim(
                &state.window,
                quake_cfg.edge,
                quake_cfg.size_percent,
                quake_cfg.margin_px,
                quake_cfg.animation,
                // `rect` (just applied) is then the user's own geometry.
                state.quake_user_rect.is_some(),
                true,
            ) {
                state.quake_anim = None;
                if focus_on_show {
                    take_quake_focus(&state.window);
                    assert_quake_focus(state);
                }
                return;
            }
        }
    }

    if let Some((rect, mon_rect)) = target_and_mon {
        if animated && dur.as_millis() > 0 {
            let is_fade = matches!(quake_cfg.animation, terminale_config::QuakeAnimation::Fade);
            // Begin collapsed at the dock edge (Slide/Bounce/Scale) or at the
            // final rect with alpha 0 (Fade), then animate in. Place the
            // window at the start geometry BEFORE making it visible so the
            // first frame is never at the final rect.
            //
            // Rapid-toggle case: if the HIDE animation is still in flight the
            // window is visible at an intermediate position — animate back in
            // from THERE instead of teleporting first (the jump made fast
            // toggles flicker).
            let from = if state.quake_anim.is_some() {
                let p = state.window.outer_position().unwrap_or_default();
                let s = state.window.inner_size();
                (p.x, p.y, s.width, s.height)
            } else {
                let off = anim_rest_rect(quake_cfg.animation, quake_cfg.edge, mon_rect, rect);
                apply_window_rect(&state.window, off, true);
                off
            };
            // The grid rests at the target size for the whole reveal (the
            // animated surface only clips it), so size it to the target NOW.
            // The target is often not the size the window hid at — the first
            // show of a torn-off window docks it, `display = current` can land
            // it on a monitor of another size — and nothing else would resize
            // the grid: the Resized events of this show all arrive while the
            // animation runs, which only reconfigures the surface. That left
            // the shell laid out for the old size inside the new window.
            crate::resize_all_tabs(state, rect.2, rect.3);
            if is_fade {
                // Start fully transparent; pump ramps the alpha up.
                set_window_alpha(&state.window, 0);
            }
            state.window.set_visible(true);
            if focus_on_show {
                take_quake_focus(&state.window);
                assert_quake_focus(state);
            }
            state.quake_anim = Some(QuakeAnim {
                start: std::time::Instant::now(),
                duration: dur,
                showing: true,
                from,
                to: rect,
                anim_kind: quake_cfg.animation,
                easing: quake_cfg.easing,
                frame_budget: anim_frame_budget(quake_cfg.animation_fps),
                last_frame: None,
                last_rect: None,
            });
            state.window.request_redraw();
            return;
        }
        // Instant: position exactly, then reveal. Size the surface and grid
        // with it: a resize that landed while the window was hidden only
        // reconfigured the surface, and a show at an unchanged size brings no
        // Resized event that would catch the grid up.
        apply_window_rect(&state.window, rect, true);
        settle_window_size(state, rect.2, rect.3);
    }
    state.quake_anim = None;
    // Defensive mirror of the instant-hide path: if an earlier Fade was
    // interrupted with alpha < 255, an instant show must come back opaque.
    set_window_alpha(&state.window, 255);
    state.window.set_visible(true);
    if focus_on_show {
        take_quake_focus(&state.window);
        assert_quake_focus(state);
    }
}

/// Take keyboard focus for a Quake reveal, preferring a properly timestamped
/// window-manager activation over winit's own request.
///
/// winit sends `_NET_ACTIVE_WINDOW` with `CurrentTime`, and Mutter refuses to
/// compare a zero timestamp against the user's last input — so instead of
/// focusing, GNOME shows its `<app> is ready` notification and the reveal lands
/// without the keyboard. [`crate::linux_window::activate_window`] sends the same
/// request with a real server timestamp; when that is unavailable (no X11
/// connection, a native Wayland surface, a lost round-trip) this falls straight
/// back to winit, which is no worse than before.
pub(crate) fn take_quake_focus(window: &Window) {
    take_focus(window);
}

/// Ask the OS for keyboard focus on `window`, the way that actually works.
///
/// Not `Window::focus_window()`: on X11 that sends `_NET_ACTIVE_WINDOW` with
/// `CurrentTime`, and Mutter's focus-stealing prevention cannot compare a zero
/// timestamp against the user's last input, so it declines and posts an
/// `<app> is ready` notification instead. Prefers the same request carrying a
/// real server timestamp, and falls back to winit's when there is no X
/// connection.
///
/// Every window that pops up in front of the user wants this, not just the
/// Quake reveal it was first written for: a menu or dialog that never receives
/// focus never sees the Esc or the click that should dismiss it, and — because
/// closing on focus loss is how a menu is meant to behave — hides itself a
/// moment after opening instead.
pub(crate) fn take_focus(window: &Window) {
    #[cfg(all(unix, not(target_os = "macos")))]
    if crate::linux_window::activate_window(window) {
        return;
    }
    #[cfg(target_os = "macos")]
    if crate::macos_overlay::focus_overlay(window) {
        return;
    }
    window.focus_window();
}

/// Show a new menu, dialog or tool window on top of the terminal. Use instead of
/// `set_visible(true)`.
pub(crate) fn show_over_terminal(window: &Window) {
    #[cfg(target_os = "macos")]
    crate::macos_overlay::follow_terminal(window);
    window.set_visible(true);
    #[cfg(target_os = "macos")]
    crate::macos_overlay::bring_to_front(window);
}

/// Force the app's own idea of "this window is focused" to match immediately
/// after a Quake SHOW, instead of waiting for the OS to round-trip a
/// `WindowEvent::Focused(true)` back to us.
///
/// `focus_window()` above already asked the OS for real keyboard focus, but
/// that notification can lag — or, since the global hotkey reaches us via a
/// cross-thread channel (`UserEvent::GlobalHotkey`) rather than synchronously
/// inside the OS's own hotkey callback, it can arrive late enough that the
/// very first keystrokes land while the app still *thinks* it's unfocused.
/// The terminal keeps routing keystrokes to the active tab's focused pane
/// regardless (`TabState::focused` is untouched by hide/show — it lives in
/// memory the whole time the window is hidden), but the cursor renders
/// hollow/unfocused and the active tab's attention dot doesn't clear until
/// the real `Focused(true)` event shows up, which reads as "the window isn't
/// really focused yet" and trains the user to click before typing.
///
/// Setting the internal state here — mirroring exactly what the
/// `WindowEvent::Focused(true)` handler does — makes the last-used pane look
/// and behave focused the instant the window reappears, whether or not (or
/// however late) the OS event eventually arrives. Idempotent: harmless if the
/// real event follows right after.
pub(crate) fn assert_quake_focus(state: &mut RunningState) {
    state.window_focused = true;
    state.renderer.set_focused(true);
    crate::tabs::refresh_tab_bar(state);
}

// ── compute_quake_target ──────────────────────────────────────────────────────

/// Resolve the target rect for a Quake show. For dock-mode (`edge != Off`)
/// the rect is computed from the chosen monitor + size/margin via
/// [`terminale_config::quake_dock_rect`]. For free-floating mode (`edge ==
/// Off`) it's the last saved exact geometry. Returns `None` only if there
/// is no monitor and no saved rect (extremely unusual).
/// Returns `(target_rect, monitor_rect)`. `monitor_rect` is `None` for
/// free-floating mode (`edge == Off`) or when a user-adjusted geometry is
/// being used (the monitor is not relevant in that case).
pub(crate) fn compute_quake_target(
    state: &RunningState,
    cfg: &terminale_config::QuakeConfig,
) -> Option<(
    terminale_config::WindowRect,
    Option<terminale_config::MonitorRect>,
)> {
    use terminale_config::QuakeDisplay;

    if cfg.edge == terminale_config::QuakeEdge::Off {
        return state.quake_saved_rect.map(|r| (r, None));
    }

    // Dock mode: a user-adjusted geometry wins so the window reappears
    // exactly as it disappeared (e.g. a manually resized height persists
    // across hide/show).
    if let Some(u) = state.quake_user_rect {
        return Some((u, None));
    }

    // Pick the target monitor following `cfg.display`.
    let monitors: Vec<_> = state.window.available_monitors().collect();
    let mon = match cfg.display {
        // `Current` means "the monitor this Quake window lives on" — the one
        // it was on when it was last visible (snapshotted at hide-time and on
        // every visible-window Move/Focus/Resize). The toggle therefore always
        // shows the window back on the SAME monitor it disappeared from; to
        // re-anchor Quake to a different monitor, show it and drag it there.
        //
        // This used to chase the OS cursor instead ("monitor under the mouse
        // at hotkey time"), which was unreliable in practice and made the
        // window land on whatever monitor the pointer happened to cross —
        // surprising, and unusable with several windows parked on several
        // monitors.
        //
        // Fallback chain (in priority order):
        //  1. quake_last_monitor snapshot  (authoritative: where it last was)
        //  2. Window::current_monitor()    (window's last-known rect)
        //  3. Window::primary_monitor()    (last resort)
        //  4. First available monitor      (degenerate: no other info)
        QuakeDisplay::Current => {
            tracing::debug!(
                snapshot = ?state.quake_last_monitor.as_ref().and_then(crate::monitor_names::monitor_name),
                "compute_quake_target: Current = window's own monitor"
            );
            state
                .quake_last_monitor
                .clone()
                .or_else(|| monitor_for_window(&state.window))
                .or_else(|| state.window.current_monitor())
                // Nothing knows where this window belongs yet, which is the
                // normal state of a window that has never been on screen —
                // `--start-hidden` produces exactly that. Falling straight to
                // the primary monitor put the first reveal of the session on
                // whichever screen the OS calls first, typically not the one
                // the user was looking at. The pointer is the best available
                // guess at that, and it is only consulted when there is no
                // history to honour, so this does not reintroduce the
                // pointer-chasing that `Current` deliberately moved away from.
                .or_else(|| monitor_under_pointer(&monitors))
                .or_else(|| state.window.primary_monitor())
                .or_else(|| monitors.first().cloned())
        }
        // Follow the pointer, every time. See `QuakeDisplay::Pointer`.
        QuakeDisplay::Pointer => monitor_under_pointer(&monitors)
            .or_else(|| {
                tracing::debug!(
                    "QuakeDisplay::Pointer: the pointer position is unavailable \
                     (Wayland?); using the window's own monitor"
                );
                state.quake_last_monitor.clone()
            })
            .or_else(|| monitor_for_window(&state.window))
            .or_else(|| state.window.primary_monitor())
            .or_else(|| monitors.first().cloned()),
        // `Primary` uses the OS-authoritative primary on Windows (via
        // EnumDisplayMonitors + MONITORINFOF_PRIMARY) so that we pick the
        // correct display regardless of which monitor the application window
        // currently lives on. On macOS/Linux winit's `primary_monitor()` is
        // already authoritative, so `os_primary_monitor` returns None and
        // we fall through to the winit call.
        QuakeDisplay::Primary => {
            let winit_primary = state.window.primary_monitor();
            let os_primary = crate::monitor_names::os_primary_monitor(&monitors);
            // Log a warning when the two sources disagree so we can file a
            // winit issue with concrete data from user reports.
            if let (Some(ref wp), Some(ref op)) = (&winit_primary, &os_primary) {
                let (wp_name, op_name) = (
                    crate::monitor_names::monitor_name(wp),
                    crate::monitor_names::monitor_name(op),
                );
                if wp_name != op_name {
                    tracing::warn!(
                        winit_primary = ?wp_name,
                        os_primary = ?op_name,
                        "QuakeDisplay::Primary: winit and OS disagree on primary monitor; \
                         using OS value"
                    );
                }
            }
            os_primary
                .or(winit_primary)
                .or_else(|| state.window.current_monitor())
                .or_else(|| monitors.first().cloned())
        }
        QuakeDisplay::Index(i) => {
            let handle = monitors.get(i as usize).cloned();
            if handle.is_none() {
                tracing::warn!(
                    "QuakeDisplay::Index({i}) is out of range \
                     ({} monitor(s) connected); falling back to current/primary",
                    monitors.len()
                );
            }
            handle
                .or_else(|| state.window.current_monitor())
                .or_else(|| state.window.primary_monitor())
        }
    }?;
    tracing::debug!(
        display = ?cfg.display,
        monitor = ?crate::monitor_names::monitor_name(&mon),
        "compute_quake_target: resolved monitor"
    );
    let pos = mon.position();
    // Panic-safe: a handle that just came back from a fallback chain can be
    // momentarily invalid after resume; bail out of this frame's reposition
    // rather than unwrap-panicking inside winit's inherent `size()`.
    let size = crate::monitor_names::monitor_size(&mon)?;
    let full_rect: terminale_config::MonitorRect = (pos.x, pos.y, size.width, size.height);
    // Dock against the screen's WORK AREA so the window sits flush under the
    // macOS menu bar (Top/Left/Right) and clears the Dock (Bottom). On other
    // platforms the work area is the full monitor rect.
    let dock_area = dock_work_area(&state.window, full_rect);
    terminale_config::quake_dock_rect(dock_area, cfg.edge, cfg.size_percent, cfg.margin_px)
        .map(|r| (r, Some(dock_area)))
}

/// The monitor rect to dock against. On macOS this is the screen's work area
/// (menu bar + Dock excluded), so geometry-based docking lands flush; elsewhere
/// it's the full monitor rect unchanged.
#[cfg(target_os = "macos")]
fn dock_work_area(
    window: &Window,
    full: terminale_config::MonitorRect,
) -> terminale_config::MonitorRect {
    let (mx, my, mw, mh) = full;
    if let Some((t, b, l, r)) = macos_screen_insets(window) {
        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
        let nw = (mw as i32 - l - r).max(1) as u32;
        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
        let nh = (mh as i32 - t - b).max(1) as u32;
        (mx + l, my + t, nw, nh)
    } else {
        full
    }
}

/// Linux / BSD: dock against the monitor's usable area, i.e. the monitor rect
/// minus whatever the desktop's panels have reserved (`_NET_WORKAREA`).
///
/// Without this a `top`-docked Quake window on GNOME lands at y = 0 and its
/// first ~29 px disappear behind the always-on-top shell bar — the docked
/// window looks clipped for no visible reason. EWMH only publishes one work
/// area for the whole virtual screen, so we intersect it with the target
/// monitor; on a multi-monitor layout that can cost a panel-height strip on a
/// monitor that has no panel of its own, which is the closest EWMH lets us get
/// and still far better than docking underneath the bar.
///
/// Falls back to the untrimmed monitor rect whenever the work area is
/// unavailable (Wayland surface, no X connection, WM that doesn't publish it)
/// or doesn't overlap the monitor (stale after a hot-plug).
#[cfg(all(unix, not(target_os = "macos")))]
fn dock_work_area(
    window: &Window,
    full: terminale_config::MonitorRect,
) -> terminale_config::MonitorRect {
    if !crate::linux_window::supports_positioning(window) {
        return full;
    }
    crate::linux_window::work_area()
        .and_then(|wa| crate::linux_window::intersect_rect(full, wa))
        .unwrap_or(full)
}

#[cfg(not(any(target_os = "macos", unix)))]
fn dock_work_area(
    _window: &Window,
    full: terminale_config::MonitorRect,
) -> terminale_config::MonitorRect {
    full
}

// ── pump_quake_anim ───────────────────────────────────────────────────────────

/// Advance any in-flight Quake slide animation by one frame. Returns the
/// duration until the next frame is needed (`Some`) while animating, or
/// `None` when idle/finished. Called from `about_to_wait`.
pub(crate) fn pump_quake_anim(state: &mut RunningState) -> Option<std::time::Duration> {
    use terminale_config::QuakeAnimation;
    let anim = state.quake_anim.as_ref()?;
    let elapsed = anim.start.elapsed();
    // Frame-rate gate. `about_to_wait` fires on every event batch, so this
    // function is re-entered far more often than once per frame — the resize
    // events the animation itself emits wake the loop immediately. Repainting
    // on each of those costs a full render for no new pixels and floods the
    // compositor. Bail out early (before any geometry or paint work) until the
    // frame budget has elapsed, and re-arm the deadline for what is left of it.
    //
    // The final frame is exempt: an animation must always be allowed to land
    // on its exact resting rect, however little time is left in the budget.
    if elapsed < anim.duration {
        if let Some(last) = anim.last_frame {
            let since = last.elapsed();
            if since < anim.frame_budget {
                return Some(anim.frame_budget - since);
            }
        }
    }
    let total = anim.duration;
    let is_fade = matches!(anim.anim_kind, QuakeAnimation::Fade);
    if elapsed >= total {
        // Finished.
        let showing = anim.showing;
        let to = anim.to;
        state.quake_anim = None;
        if showing {
            // Snap to exact final rect on the last frame. Every geometric
            // variant is now a reveal (size interpolates), so the final
            // frame must also resize.
            apply_window_rect(&state.window, to, true);
            // Paint the final frame immediately — on a window that doesn't
            // hold foreground focus (with several Quake windows only ONE
            // ends up focused) the Resized→request_redraw round-trip can be
            // suppressed, leaving stale content. Size the surface AND the
            // grid directly instead of waiting for the event.
            //
            // A geometric reveal has just requested `to`, and the window
            // manager has not answered yet, so `to` is the best size there
            // is; should it grant another, that Resized lands after the
            // animation and goes through the normal path. A fade never moved
            // the window: its geometry was applied before the reveal and
            // settled long ago, so ask the server what it actually granted —
            // `to` is only what was asked for, and the window manager may
            // have trimmed it (a panel, a smaller monitor).
            state.pending_resize = None;
            let (w, h) = if is_fade {
                let s = state.window.inner_size();
                (s.width, s.height)
            } else {
                (to.2, to.3)
            };
            settle_window_size(state, w, h);
            crate::render_main(state);
        } else {
            hide_quake_window(&state.window);
        }
        // Fade: always return to full opacity once the animation is over —
        // a hidden transparent window would otherwise reappear invisible on
        // a later instant/slide show.
        if is_fade {
            set_window_alpha(&state.window, 255);
        }
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let t = elapsed.as_secs_f32() / total.as_secs_f32();
    // Copied out of `anim` so the immutable borrow can end before the frame's
    // own bookkeeping takes `state` mutably below.
    let frame_budget = anim.frame_budget;
    let showing = anim.showing;
    let mut applied_rect: Option<terminale_config::WindowRect> = None;

    // Showing: t goes 0→1 (collapsed/transparent → resting rect).
    // Hiding:  t goes 0→1 but from resting → collapsed/transparent.
    // Either way the same easing applies.

    // Choose the easing curve per animation variant. The curve is
    // direction-aware (see `QuakeEasing::apply`): under the default `Mirror`
    // curve a close is the open played backwards, instead of both directions
    // easing out. Easing a close *out* is what left the window collapsing
    // almost instantly and then creeping the last handful of pixels for the
    // rest of the duration — measured at half the configured time spent below
    // 14 % of the window's height, which reads as "the close is slow" even
    // though the window was visually gone long before it ended.
    let eased = match anim.anim_kind {
        QuakeAnimation::Bounce => {
            // Springy growth: the configured curve with a sin-damped dip
            // mid-flight. Clamped to 1.0 — the reveal interpolates SIZE, and
            // overshooting past the target rect could poke beyond the monitor
            // edge.
            use std::f32::consts::PI;
            let base = anim.easing.apply(t, anim.showing);
            let wobble = (1.0 - (t * PI).sin().abs() * 0.18).clamp(0.9, 1.06);
            (base * wobble).clamp(0.0, 1.0)
        }
        _ => anim.easing.apply(t, anim.showing),
    };

    if is_fade {
        // Fade: geometry is constant (from == to == resting rect); only the
        // whole-window opacity animates. No-op on non-Windows (degrades to
        // an instant show/hide at animation end).
        let a = if anim.showing { eased } else { 1.0 - eased };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        set_window_alpha(&state.window, (a * 255.0).round().clamp(0.0, 255.0) as u8);
    } else {
        // Slide/Bounce (axis reveal) and Scale (point zoom) interpolate both
        // position and size — the docked edge stays pinned and the window
        // never leaves the monitor. The PTY grid is NOT resized during the
        // animation (see the pending_resize guard in main.rs): the surface
        // clips the full-size frame, which is what makes it read as a reveal.
        let cur = lerp_rect_full(anim.from, anim.to, eased);
        // The rect is integer pixels, so consecutive frames routinely round to
        // the SAME geometry — most of them near the collapsed end, where the
        // curve is flattest. Re-applying an identical rect asks the window
        // manager to resize a window to the size it already has and then
        // repaints the whole surface to produce a pixel-identical frame. Skip
        // both; the deadline below still paces the next attempt.
        if anim.last_rect == Some(cur) {
            let last = std::time::Instant::now();
            if let Some(a) = state.quake_anim.as_mut() {
                a.last_frame = Some(last);
            }
            return Some(frame_budget);
        }
        apply_window_rect(&state.window, cur, true);
        applied_rect = Some(cur);
    }
    // A pure reposition/alpha change doesn't always generate a paint on
    // Windows, so the animation can look like it "jumps". Paint the frame
    // immediately rather than via `request_redraw()`: the latter is a no-op
    // on Windows for windows that don't hold foreground focus, and a
    // multi-window Quake show focuses only ONE of them — the others would
    // skip every intermediate frame and pop in at the final rect.
    //
    // Mirror the RedrawRequested handler first: apply any coalesced surface
    // resize from this animation's earlier Resized events, so the surface
    // keeps tracking the animated window (that clip is the reveal). The PTY
    // grid intentionally keeps its resting size mid-animation — see the
    // pending_resize guard in main.rs.
    if let Some(new_size) = state.pending_resize.take() {
        state.renderer.resize(new_size.width, new_size.height);
        // A fade is the exception: its geometry never animates, so a Resized
        // mid-reveal is the window manager settling the window where it will
        // stay (constraining it to the work area, say) — the grid follows it,
        // or the reveal paints a layout cut for a size the window isn't.
        if is_fade && showing {
            crate::resize_all_tabs(state, new_size.width, new_size.height);
        }
    }
    // Only paint if the compositor is actually taking frames from this window.
    // `render_main` acquires a surface texture synchronously, and a compositor
    // that has stopped scheduling the window — which is exactly what happens to
    // one collapsing to a few pixels on its way out — makes that acquire block
    // until it times out: a single close was measured spending 951 ms inside
    // one such call, which swallowed the whole animation and left it snapping
    // shut after two frames. Every other animation in `about_to_wait` already
    // gates itself on these two flags; this pump was the one that did not.
    //
    // Skipping the paint does not stall the animation: progress is driven by
    // wall-clock elapsed time, the geometry above was still applied, and the
    // compositor keeps showing the last painted frame clipped to the window —
    // which is precisely the reveal.
    let presentable = !state.occluded && !state.presentation_throttled;
    if presentable {
        crate::render_main(state);
    }
    // Record what this frame actually did, so the gate above can pace the next
    // one and the redundant-rect check has something to compare against.
    if let Some(a) = state.quake_anim.as_mut() {
        a.last_frame = Some(std::time::Instant::now());
        if let Some(r) = applied_rect {
            a.last_rect = Some(r);
        }
    }
    Some(frame_budget)
}

// ── apply_theme / cursor_params_from_config / gpu_options_from_config ────────

/// Push the active theme down to every emulator + the renderer. The
/// emulator uses its palette to resolve ANSI named/indexed colours into
/// pixels; the renderer uses the theme's background for the window clear.
pub(crate) fn apply_theme(state: &mut RunningState, cfg: &terminale_config::Config) {
    let theme = cfg.appearance.resolved();
    tracing::debug!(name = %theme.name, "applying theme");
    let palette = terminale_term::AnsiPalette {
        foreground: theme.foreground,
        background: theme.background,
        normal: theme.normal,
        bright: theme.bright,
    };
    for tab in &state.tabs {
        tab.emulator.lock().set_palette(palette);
    }
    state.palette = palette;
    state.theme_name = cfg.appearance.theme.clone();
    state.theme_names = cfg
        .appearance
        .all_themes()
        .into_iter()
        .map(|t| t.name)
        .collect();
    state.renderer.set_background_color(theme.background);
    state.renderer.set_background_alpha(cfg.window.opacity);
    state.renderer.set_selection_color(theme.selection);
    // The theme's cursor colour is the fallback tint when the user hasn't
    // pinned an explicit `cursor.color`, so switching themes recolours the
    // cursor too (e.g. Matrix → green).
    state.renderer.set_cursor_theme_color(Some(theme.cursor));
    state.window.request_redraw();
}

/// Map the user-facing [`terminale_config::CursorConfig`] onto the
/// renderer's `CursorParams`. Kept in `main` so the renderer crate stays
/// free of config-layer types.
pub(crate) fn cursor_params_from_config(
    cfg: &terminale_config::Config,
) -> terminale_render::CursorParams {
    use terminale_config::CursorStyle as CfgCursorStyle;
    use terminale_render::CursorStyle as RenderCursorStyle;
    let style = match cfg.cursor.style {
        CfgCursorStyle::Block => RenderCursorStyle::Block,
        CfgCursorStyle::OutlineBlock => RenderCursorStyle::OutlineBlock,
        CfgCursorStyle::Underline => RenderCursorStyle::Underline,
        CfgCursorStyle::Beam => RenderCursorStyle::Beam,
    };
    terminale_render::CursorParams {
        style,
        blink: cfg.cursor.blink,
        blink_rate_ms: cfg.cursor.blink_rate_ms,
        color: cfg.cursor.color,
        thickness_px: cfg.cursor.thickness_px,
        opacity: cfg.cursor.opacity,
        cell_tint_opacity: cfg.cursor.cell_tint_opacity,
        blink_ease: cfg.cursor.blink_ease,
        animation_fps: cfg.cursor.animation_fps,
    }
}

/// Map the user-facing `[appearance] tab_bar_position` config value onto the
/// renderer's [`terminale_render::TabBarPlacement`]. Keeps the renderer crate
/// config-agnostic: this is the single translation point used by both the
/// initial setup path and the live-apply paths.
pub(crate) fn tab_bar_placement_from_config(
    cfg: &terminale_config::Config,
) -> terminale_render::TabBarPlacement {
    match cfg.appearance.tab_bar_position {
        terminale_config::TabBarPosition::Top => terminale_render::TabBarPlacement::Top,
        terminale_config::TabBarPosition::Bottom => terminale_render::TabBarPlacement::Bottom,
        terminale_config::TabBarPosition::Left => terminale_render::TabBarPlacement::Left,
        terminale_config::TabBarPosition::Right => terminale_render::TabBarPlacement::Right,
    }
}

/// Map the user-facing [`terminale_config::GpuConfig`] onto the renderer's
/// `GpuOptions`. Keeps the renderer crate config-agnostic: here is the one
/// place that translates `[gpu] backend`/`power_preference` enum strings into
/// raw wgpu bitflags and the software (CPU fallback) request.
pub(crate) fn gpu_options_from_config(
    cfg: &terminale_config::Config,
) -> terminale_render::GpuOptions {
    use terminale_config::{GpuBackend, GpuPowerPreference};
    // `Auto` lets wgpu pick the best API; an explicit variant restricts the
    // instance to that single backend; `Software` keeps the default backend
    // set but flips `force_fallback_adapter`, which selects a CPU adapter and
    // so disables hardware GPU acceleration.
    //
    // Windows: `Auto` prefers DX12 instead of wgpu's own enumeration order
    // (which lands on Vulkan). NVIDIA's Vulkan swapchain is known to BLOCK
    // inside acquire when a monitor powers off (display sleep overnight →
    // permanently frozen window); DXGI surfaces the same events as
    // recoverable errors that `acquire_frame` already heals from. Users who
    // want Vulkan can still force `gpu.backend = "vulkan"`, and hosts with
    // no DX12 adapter fall back to every backend inside `Renderer::new`.
    let backends = match cfg.gpu.backend {
        GpuBackend::Auto | GpuBackend::Software => {
            if cfg!(windows) {
                wgpu::Backends::DX12
            } else {
                wgpu::Backends::all()
            }
        }
        GpuBackend::Vulkan => wgpu::Backends::VULKAN,
        GpuBackend::Dx12 => wgpu::Backends::DX12,
        GpuBackend::Metal => wgpu::Backends::METAL,
        GpuBackend::Gl => wgpu::Backends::GL,
    };
    let power_preference = match cfg.gpu.power_preference {
        GpuPowerPreference::Auto => wgpu::PowerPreference::None,
        GpuPowerPreference::Low => wgpu::PowerPreference::LowPower,
        GpuPowerPreference::High => wgpu::PowerPreference::HighPerformance,
    };
    terminale_render::GpuOptions {
        backends,
        power_preference,
        force_fallback_adapter: matches!(cfg.gpu.backend, GpuBackend::Software),
    }
}

// ── translate_bg_fx_params ────────────────────────────────────────────────────

/// Convert a user `BackgroundFxConfig` into the render-crate `BgFxParams`,
/// resolving `None` tints to per-style defaults and converting sRGB → linear
/// (matching the bg pipeline's `powf(2.2)` convention).
pub(crate) fn translate_bg_fx_params(
    cfg: &terminale_config::BackgroundFxConfig,
) -> terminale_render::BgFxParams {
    use terminale_config::BackgroundFxStyle;
    let to_linear = |c: [u8; 3]| {
        [
            (f32::from(c[0]) / 255.0).powf(2.2),
            (f32::from(c[1]) / 255.0).powf(2.2),
            (f32::from(c[2]) / 255.0).powf(2.2),
        ]
    };
    // Per-style default tints (already linear-ish, hand-picked).
    let (def1, def2) = match cfg.style {
        BackgroundFxStyle::None | BackgroundFxStyle::AuroraPlasma => {
            ([0.32, 0.08, 0.62], [0.04, 0.55, 0.62])
        }
        BackgroundFxStyle::Starfield => ([0.85, 0.88, 1.0], [0.15, 0.25, 0.7]),
        BackgroundFxStyle::Matrix => ([0.0, 0.45, 0.10], [0.45, 1.0, 0.55]),
        BackgroundFxStyle::PixelCrt => ([0.75, 0.10, 0.60], [0.10, 0.70, 0.90]),
    };
    terminale_render::BgFxParams {
        enabled: cfg.enabled,
        mode: cfg.style.shader_mode(),
        intensity: cfg.intensity.clamp(0.0, 1.0),
        speed: cfg.speed.clamp(0.1, 5.0),
        color1: cfg.color1.map_or(def1, to_linear),
        color2: cfg.color2.map_or(def2, to_linear),
        band_lifetime_secs: cfg.band_lifetime_secs.clamp(0.5, 8.0),
        matrix_band_width: cfg.matrix_band_width.clamp(1, 8),
        matrix_fall_speed: cfg.matrix_fall_speed.clamp(4.0, 60.0),
        max_emitters: cfg
            .max_emitters
            .clamp(1, terminale_render::MAX_EMITTERS as u32),
    }
}

/// Convert a user `BackgroundImageConfig` into the render-crate `BgImageParams`.
pub(crate) fn translate_bg_image_params(
    cfg: &terminale_config::BackgroundImageConfig,
) -> terminale_render::BgImageParams {
    use terminale_config::BgImageFit as CfgFit;
    use terminale_render::BgImageFit as RndFit;
    terminale_render::BgImageParams {
        path: cfg.path.clone(),
        opacity: cfg.opacity.clamp(0.0, 1.0),
        fit: match cfg.fit {
            CfgFit::Fill => RndFit::Fill,
            CfgFit::Fit => RndFit::Fit,
            CfgFit::Stretch => RndFit::Stretch,
            CfgFit::Center => RndFit::Center,
            CfgFit::Tile => RndFit::Tile,
        },
        brightness: cfg.brightness.clamp(0.0, 2.0),
        saturation: cfg.saturation.clamp(0.0, 2.0),
        hue: cfg.hue.clamp(0.0, 360.0),
    }
}
