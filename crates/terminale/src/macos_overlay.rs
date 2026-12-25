//! Showing windows on top of another app's native full-screen Space (macOS).
//!
//! A full-screen app lives in a Space of its own. Activating a regular
//! (Dock-icon) app from there slides the user back to a desktop Space, whatever
//! the collection behaviour of the window being shown, so a window can only
//! appear over the full-screen app if it takes the keyboard *without* activating
//! terminale. AppKit has one kind of window that does: an `NSPanel` with the
//! non-activating style. A window about to be shown over a full-screen app is
//! therefore turned into one, in place. The app underneath stays active all
//! along, so it gets the keyboard back by itself once the panel is hidden.
//!
//! winit only creates plain `NSWindow`s, and AppKit accepts that style on panels
//! only. So while there is an overlay, `NSPanel` is slotted in above winit's own
//! window class. Changing the class of just the one window instead would be
//! narrower, but key-value observing depends on that class, and both winit and
//! AppKit observe the window: AppKit then throws and takes the process down.
//! Windows that already exist don't notice; one created meanwhile starts out with
//! a panel's defaults, which [`clear_panel_defaults`] undoes.

use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{class, msg_send};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

/// `NSWindowStyleMaskNonactivatingPanel`.
const STYLE_NONACTIVATING: usize = 1 << 7;
/// `NSWindowCollectionBehaviorCanJoinAllSpaces`.
const CAN_JOIN_ALL_SPACES: usize = 1 << 0;
/// `NSWindowCollectionBehaviorMoveToActiveSpace`.
const MOVE_TO_ACTIVE_SPACE: usize = 1 << 1;
/// `NSWindowCollectionBehaviorFullScreenAuxiliary`.
const FULL_SCREEN_AUXILIARY: usize = 1 << 8;
/// `CGWindowLevelForKey(kCGDesktopIconWindowLevelKey)`: the Finder's desktop
/// window, which spans the whole screen.
const DESKTOP_ICON_LEVEL: i64 = -2_147_483_603;

/// Collection behaviour for a window that `overlay`s full-screen apps or not,
/// and is on every desktop (`all_spaces`) or not. Bits this module doesn't manage
/// are kept.
///
/// `FullScreenAuxiliary` lets the window into a full-screen Space, but a window
/// that has already been on a desktop stays there unless it may also change
/// Space. AppKit throws if both ways of allowing that are set at once. An
/// ordinary window must have neither overlay bit: an auxiliary window can't go
/// full screen itself.
const fn collection_behavior(current: usize, overlay: bool, all_spaces: bool) -> usize {
    let other = current & !(CAN_JOIN_ALL_SPACES | MOVE_TO_ACTIVE_SPACE | FULL_SCREEN_AUXILIARY);
    let spaces = if all_spaces {
        CAN_JOIN_ALL_SPACES
    } else if overlay {
        MOVE_TO_ACTIVE_SPACE
    } else {
        0
    };
    other | spaces | if overlay { FULL_SCREEN_AUXILIARY } else { 0 }
}

/// `mask` with `bit` set or cleared, every other bit untouched.
const fn with_bit(mask: usize, bit: usize, on: bool) -> usize {
    if on {
        mask | bit
    } else {
        mask & !bit
    }
}

/// Whether the screen containing `point` shows a full-screen Space, given the
/// level and frame of every window on screen. macOS has no public call for this,
/// but only a desktop has the Finder's window behind everything; a full-screen
/// Space just has wallpaper. With the Finder's desktop turned off this answers yes
/// everywhere, which only costs terminale its menu bar while dropped down. No
/// windows at all means the list couldn't be read, which proves nothing.
fn shows_full_screen_space(windows: &[(i64, CgRect)], point: (f64, f64)) -> bool {
    !windows.is_empty()
        && !windows
            .iter()
            .any(|(level, frame)| *level == DESKTOP_ICON_LEVEL && frame.contains(point))
}

/// Whether the user is looking at a full-screen app on the screen containing
/// `point`, in points from the top left of the primary screen.
pub(crate) fn full_screen_app_at(point: (f64, f64)) -> bool {
    shows_full_screen_space(&windows_on_screen(), point)
}

/// Level and frame of every window in the Spaces currently showing. Needs no
/// permission: only window titles and contents are behind one.
fn windows_on_screen() -> Vec<(i64, CgRect)> {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        static kCGWindowLayer: *mut AnyObject;
        static kCGWindowBounds: *mut AnyObject;
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *mut AnyObject;
        fn CGRectMakeWithDictionaryRepresentation(dict: *mut AnyObject, rect: *mut CgRect) -> bool;
    }
    /// `kCGWindowListOptionOnScreenOnly`.
    const ON_SCREEN_ONLY: u32 = 1;

    // SAFETY: the call returns a CFArray of CFDictionary that we own (or null);
    // both are toll-free bridged to the Foundation classes messaged here, and the
    // values read out of them are copied before the array is released.
    unsafe {
        let list = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0);
        if list.is_null() {
            return Vec::new();
        }
        let count: usize = msg_send![list, count];
        let windows = (0..count)
            .filter_map(|i| {
                let info: *mut AnyObject = msg_send![list, objectAtIndex: i];
                let level: *mut AnyObject = msg_send![info, objectForKey: kCGWindowLayer];
                let bounds: *mut AnyObject = msg_send![info, objectForKey: kCGWindowBounds];
                if level.is_null() || bounds.is_null() {
                    return None;
                }
                let level: i64 = msg_send![level, longLongValue];
                let mut frame = CgRect::default();
                CGRectMakeWithDictionaryRepresentation(bounds, &mut frame).then_some((level, frame))
            })
            .collect();
        let _: () = msg_send![list, release];
        windows
    }
}

/// Turn `window` into an overlay that can be shown over a full-screen app, or
/// back into an ordinary window. Returns whether it is an overlay afterwards;
/// `false` when asked for one means AppKit isn't laid out the way this needs, and
/// the window is left as it was.
pub(crate) fn set_overlay(window: &Window, overlay: bool) -> bool {
    let Some((ns_window, ns_view)) = ns_window(window) else {
        return false;
    };
    if is_overlay_window(ns_window) == overlay {
        return overlay;
    }
    if overlay && !set_panel_class(ns_window, true) {
        tracing::warn!("can't show the window over full-screen apps: unexpected window class");
        return false;
    }
    // SAFETY: standard NSWindow accessors on a live window, main thread. The
    // non-activating style is only ever set while the window is an NSPanel.
    unsafe {
        let style: usize = msg_send![ns_window, styleMask];
        let style = with_bit(style, STYLE_NONACTIVATING, overlay);
        let _: () = msg_send![ns_window, setStyleMask: style];
        let current: usize = msg_send![ns_window, collectionBehavior];
        let all_spaces = current & CAN_JOIN_ALL_SPACES != 0;
        let behavior = collection_behavior(current, overlay, all_spaces);
        let _: () = msg_send![ns_window, setCollectionBehavior: behavior];
        // Changing the style drops the first responder, and typing with it.
        let _: Bool = msg_send![ns_window, makeFirstResponder: ns_view];
    }
    if !overlay && !app_windows().any(is_overlay_window) {
        set_panel_class(ns_window, false);
    }
    overlay
}

/// Whether `window` currently is an overlay.
pub(crate) fn is_overlay(window: &Window) -> bool {
    ns_window(window).is_some_and(|(w, _)| is_overlay_window(w))
}

/// Give a new window the defaults of an ordinary one, whether or not there was an
/// overlay when it was created. Left as they are, a panel's would make it vanish
/// whenever terminale isn't the active app, for as long as it exists.
pub(crate) fn clear_panel_defaults(window: &Window) {
    let Some((ns_window, _)) = ns_window(window) else {
        return;
    };
    // SAFETY: standard NSWindow setters on a live window, main thread.
    unsafe {
        let _: () = msg_send![ns_window, setHidesOnDeactivate: Bool::NO];
        let _: () = msg_send![ns_window, setCanHide: Bool::YES];
    }
}

/// Make a window that opens on top of the terminal (menu, dialog, Settings) an
/// overlay too while the terminal is one. As an ordinary window it would take
/// the keyboard without being visible. Call before showing it.
pub(crate) fn follow_terminal(window: &Window) {
    clear_panel_defaults(window);
    let over_full_screen = app_windows().any(|w| {
        // SAFETY: standard NSWindow getter on a live window, main thread.
        let visible: Bool = unsafe { msg_send![w, isVisible] };
        visible.as_bool() && is_overlay_window(w)
    });
    if over_full_screen {
        set_overlay(window, true);
    }
}

/// Put `window` on every desktop, or only on the one it is shown on.
pub(crate) fn set_on_all_spaces(window: &Window, all_spaces: bool) {
    let Some((ns_window, _)) = ns_window(window) else {
        return;
    };
    // SAFETY: standard NSWindow accessors on a live window, main thread.
    unsafe {
        let current: usize = msg_send![ns_window, collectionBehavior];
        let behavior = collection_behavior(current, is_overlay_window(ns_window), all_spaces);
        let _: () = msg_send![ns_window, setCollectionBehavior: behavior];
    }
}

/// Give an overlay the keyboard without activating terminale. Returns `false`,
/// having done nothing, for an ordinary window.
pub(crate) fn focus_overlay(window: &Window) -> bool {
    let Some((ns_window, _)) = ns_window(window) else {
        return false;
    };
    if !is_overlay_window(ns_window) {
        return false;
    }
    // SAFETY: standard NSWindow call on a live window, main thread.
    unsafe {
        let _: () = msg_send![ns_window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }
    bring_to_front(window);
    true
}

/// Put an overlay that is already visible in front of terminale's other windows.
/// While terminale isn't the active app, the usual ordering calls leave a window
/// behind the one that had the keyboard. Does nothing for an ordinary window.
pub(crate) fn bring_to_front(window: &Window) {
    if let Some((ns_window, _)) = ns_window(window).filter(|(w, _)| is_overlay_window(*w)) {
        // SAFETY: standard NSWindow call on a live window, main thread.
        let () = unsafe { msg_send![ns_window, orderFrontRegardless] };
    }
}

/// The `NSWindow` behind a winit window, and winit's view inside it.
fn ns_window(window: &Window) -> Option<(*mut AnyObject, *mut AnyObject)> {
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    let ns_view = handle.ns_view.as_ptr().cast::<AnyObject>();
    // SAFETY: `ns_view` is a live NSView owned by winit.
    let ns_window: *mut AnyObject = unsafe { msg_send![ns_view, window] };
    (!ns_window.is_null()).then_some((ns_window, ns_view))
}

/// Every window of this app, shown or not.
fn app_windows() -> impl Iterator<Item = *mut AnyObject> {
    // SAFETY: standard NSApplication / NSArray getters, main thread. The array is
    // autoreleased and its windows owned by the application, so both outlive the
    // caller's use of them within one event.
    let (windows, count) = unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![app, windows];
        let count: usize = msg_send![windows, count];
        (windows, count)
    };
    // SAFETY: as above; `i` is in bounds.
    (0..count).map(move |i| unsafe { msg_send![windows, objectAtIndex: i] })
}

fn is_overlay_window(ns_window: *mut AnyObject) -> bool {
    // SAFETY: standard NSWindow getter; callers pass a live window.
    let style: usize = unsafe { msg_send![ns_window, styleMask] };
    style & STYLE_NONACTIVATING != 0
}

/// Whether `NSPanel` can stand in for `NSWindow` above a class of its own: it must
/// not store anything more, since existing windows don't grow.
fn panel_is_a_drop_in() -> bool {
    class!(NSPanel).instance_size() == class!(NSWindow).instance_size()
}

/// Make winit's window class derive from `NSPanel`, or from `NSWindow` as winit
/// declares it. Affects all winit windows, existing and future. Returns `false`,
/// having done nothing, if the class isn't a direct child of either.
fn set_panel_class(ns_window: *mut AnyObject, panel: bool) -> bool {
    extern "C" {
        // Not in `objc2::ffi`, which leaves deprecated functions out.
        fn class_setSuperclass(cls: *const AnyClass, new: *const AnyClass) -> *const AnyClass;
    }
    let (from, to) = if panel {
        (class!(NSWindow), class!(NSPanel))
    } else {
        (class!(NSPanel), class!(NSWindow))
    };
    // SAFETY: `-class` names winit's class even while key-value observing has
    // the window on a subclass of it.
    let winit_class: &AnyClass = unsafe { msg_send![ns_window, class] };
    if winit_class.superclass() == Some(to) {
        return true;
    }
    if winit_class.superclass() != Some(from) || !panel_is_a_drop_in() {
        return false;
    }
    // SAFETY: both classes are registered; instances keep a valid layout because
    // the old and new superclass have the same size; AppKit classes are only
    // used on the main thread, where this runs.
    unsafe { class_setSuperclass(winit_class, to) };
    true
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgRect {
    origin: [f64; 2],
    size: [f64; 2],
}

impl CgRect {
    fn contains(&self, (x, y): (f64, f64)) -> bool {
        let ([left, top], [width, height]) = (self.origin, self.size);
        (left..left + width).contains(&x) && (top..top + height).contains(&y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_space_without_a_desktop_is_full_screen() {
        const WALLPAPER: i64 = DESKTOP_ICON_LEVEL - 21;
        const WIDGETS: i64 = DESKTOP_ICON_LEVEL + 2;
        let screen = |x| CgRect {
            origin: [x, 0.0],
            size: [1000.0, 800.0],
        };
        let (left, right) = ((500.0, 400.0), (1500.0, 400.0));
        // Levels as listed by macOS 26 in the two kinds of Space.
        let desktop = [
            (0, screen(0.0)),
            (WIDGETS, screen(0.0)),
            (DESKTOP_ICON_LEVEL, screen(0.0)),
            (WALLPAPER, screen(0.0)),
        ];
        let full_screen = [
            (0, screen(0.0)),
            (WALLPAPER + 2, screen(0.0)),
            (WALLPAPER, screen(0.0)),
        ];
        assert!(!shows_full_screen_space(&desktop, left));
        assert!(shows_full_screen_space(&full_screen, left));
        // Each display has its own Space: only the one asked about counts.
        let mut both = full_screen.to_vec();
        both.push((DESKTOP_ICON_LEVEL, screen(1000.0)));
        assert!(shows_full_screen_space(&both, left));
        assert!(!shows_full_screen_space(&both, right));
        assert!(!shows_full_screen_space(&[], left));
    }

    #[test]
    fn the_style_bit_leaves_winits_alone() {
        // Resizable | miniaturizable, as winit makes a borderless window.
        let winit = 1 << 3 | 1 << 2;
        let on = with_bit(winit, STYLE_NONACTIVATING, true);
        assert_eq!(on, winit | STYLE_NONACTIVATING);
        assert_eq!(with_bit(on, STYLE_NONACTIVATING, false), winit);
    }

    #[test]
    fn an_overlay_can_always_reach_a_full_screen_space() {
        const SPACES: usize = CAN_JOIN_ALL_SPACES | MOVE_TO_ACTIVE_SPACE;
        // Whatever the window was before, including the other kind of overlay.
        for current in [
            0,
            CAN_JOIN_ALL_SPACES,
            MOVE_TO_ACTIVE_SPACE | FULL_SCREEN_AUXILIARY,
            CAN_JOIN_ALL_SPACES | FULL_SCREEN_AUXILIARY,
        ] {
            for all_spaces in [false, true] {
                let b = collection_behavior(current, true, all_spaces);
                assert_ne!(b & FULL_SCREEN_AUXILIARY, 0);
                // Exactly one: none leaves it on its desktop, both throws.
                assert_eq!((b & SPACES).count_ones(), 1, "{current:#x}");
                assert_eq!(b & CAN_JOIN_ALL_SPACES != 0, all_spaces);
            }
        }
    }

    #[test]
    fn an_ordinary_window_keeps_nothing_of_the_overlay() {
        let unmanaged = 1 << 7;
        let overlay = collection_behavior(unmanaged, true, false);
        assert_eq!(collection_behavior(overlay, false, false), unmanaged);
        assert_eq!(
            collection_behavior(overlay, false, true),
            unmanaged | CAN_JOIN_ALL_SPACES
        );
    }

    #[test]
    fn a_panel_stores_nothing_more_than_a_window() {
        // What makes changing the superclass sound. If a macOS release breaks
        // this, the drop-down falls back to switching Space.
        assert!(panel_is_a_drop_in());
    }
}
