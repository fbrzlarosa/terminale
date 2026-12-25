//! Layout-aware registration of the Quake hotkey on macOS.
//!
//! A binding names a *character* (`Cmd+\`), but Carbon's `RegisterEventHotKey`
//! wants the *key* that carries it, and that depends on the keyboard layout.
//! [`global_hotkey`] always assumes the US position, so on an Italian keyboard
//! `Cmd+\` was silently registered on the key that types `ù`: the call
//! succeeds, nothing is logged, and the hotkey never fires. It also has no code
//! at all for the extra key ISO keyboards have left of `1` — which is exactly
//! where the Italian layout puts `\`.
//!
//! So the key is looked up in the active layout and grabbed directly. Presses
//! still arrive through [`global_hotkey`]: its manager installs one handler for
//! the whole application that forwards the id of *every* hotkey press to
//! [`global_hotkey::GlobalHotKeyEvent`], whoever registered it. The manager must
//! therefore outlive the grab (see [`crate::QuakeGrab`]).

use std::ffi::{c_ulong, c_void};

/// Virtual keycode of the extra key on ISO keyboards, left of `1`.
const VK_ISO_SECTION: u16 = 0x0a;
/// Virtual keycode of the key left of `1` on ANSI keyboards, and of the one
/// beside the left Shift on ISO keyboards.
const VK_GRAVE: u16 = 0x32;
/// `kKeyboardISO` (`'ISO '`).
const KEYBOARD_ISO: u32 = 0x4953_4f20;
/// `'trml'` — distinguishes our hotkeys from the ones `global_hotkey` makes.
const SIGNATURE: u32 = 0x7472_6d6c;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;

    fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut c_void;
    fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn KBGetLayoutType(keyboard_type: i16) -> u32;
    #[allow(clippy::too_many_arguments)]
    fn UCKeyTranslate(
        layout: *const c_void,
        virtual_key: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        max_len: c_ulong,
        actual_len: *mut c_ulong,
        out: *mut u16,
    ) -> i32;

    fn GetApplicationEventTarget() -> *mut c_void;
    fn RegisterEventHotKey(
        keycode: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: *mut c_void,
        options: u32,
        out: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hotkey: *mut c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(object: *const c_void);
}

/// A live system-wide key grab. Dropping it releases the key.
pub(crate) struct RawHotkey(*mut c_void);

impl RawHotkey {
    /// Grab `keycode` + `mods`; presses are reported under `id`.
    pub(crate) fn register(
        keycode: u16,
        mods: global_hotkey::hotkey::Modifiers,
        id: u32,
    ) -> color_eyre::Result<Self> {
        let mut hotkey: *mut c_void = std::ptr::null_mut();
        // SAFETY: plain Carbon call on the main thread; `hotkey` outlives it.
        let status = unsafe {
            RegisterEventHotKey(
                u32::from(keycode),
                carbon_modifiers(mods),
                EventHotKeyId {
                    signature: SIGNATURE,
                    id,
                },
                GetApplicationEventTarget(),
                0,
                &mut hotkey,
            )
        };
        if status != 0 || hotkey.is_null() {
            color_eyre::eyre::bail!(
                "RegisterEventHotKey failed for key {keycode:#x} (OSStatus {status})"
            );
        }
        Ok(Self(hotkey))
    }
}

impl Drop for RawHotkey {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from a successful `RegisterEventHotKey` and is
        // unregistered exactly once.
        unsafe {
            UnregisterEventHotKey(self.0);
        }
    }
}

/// Carbon's modifier mask (`cmdKey`, `shiftKey`, `optionKey`, `controlKey`).
fn carbon_modifiers(mods: global_hotkey::hotkey::Modifiers) -> u32 {
    use global_hotkey::hotkey::Modifiers;
    let mut mask = 0;
    if mods.intersects(Modifiers::META | Modifiers::SUPER) {
        mask |= 0x0100;
    }
    if mods.contains(Modifiers::SHIFT) {
        mask |= 0x0200;
    }
    if mods.contains(Modifiers::ALT) {
        mask |= 0x0800;
    }
    if mods.contains(Modifiers::CONTROL) {
        mask |= 0x1000;
    }
    mask
}

/// The key that types `c` on the keyboard and layout in use, or `None` when no
/// key does so without modifiers. Main thread only (a Text Input Sources rule).
pub(crate) fn keycode_for_char(c: char) -> Option<u16> {
    // SAFETY: the input source is a +1 reference released below; the layout
    // data it owns is only read before that. `UCKeyTranslate` gets a buffer and
    // length that match.
    unsafe {
        let keyboard_type = LMGetKbdType();
        let iso = KBGetLayoutType(i16::from(keyboard_type)) == KEYBOARD_ISO;
        let source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            return None;
        }
        let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        let found = if data.is_null() {
            None
        } else {
            let layout = CFDataGetBytePtr(data).cast::<c_void>();
            find_keycode(c, iso, |vk| {
                let mut dead = 0u32;
                let mut len: c_ulong = 0;
                let mut buf = [0u16; 4];
                // Action 0 = key down, option 1 = no dead-key state.
                let status = UCKeyTranslate(
                    layout,
                    vk,
                    0,
                    0,
                    u32::from(keyboard_type),
                    1,
                    &mut dead,
                    buf.len() as c_ulong,
                    &mut len,
                    buf.as_mut_ptr(),
                );
                (status == 0 && len == 1)
                    .then(|| char::from_u32(u32::from(buf[0])))
                    .flatten()
            })
        };
        CFRelease(source);
        found
    }
}

/// The lookup behind [`keycode_for_char`], over any layout. `typed` returns the
/// character a virtual key produces with no modifiers held.
fn find_keycode(c: char, iso: bool, typed: impl Fn(u16) -> Option<char>) -> Option<u16> {
    let want = c.to_ascii_lowercase();
    // The printable block; the numpad lives above it. Layouts describe the ISO
    // key even when the keyboard has none, so skip it there.
    (0..=VK_GRAVE)
        .filter(|vk| iso || *vk != VK_ISO_SECTION)
        .find(|vk| typed(*vk).is_some_and(|t| t.to_ascii_lowercase() == want))
        // "`" is the default Quake key because it sits left of `1`. Many
        // layouts have no plain "`" key: keep the position for them.
        .or_else(|| (c == '`').then_some(if iso { VK_ISO_SECTION } else { VK_GRAVE }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The punctuation keys of Apple's Italian layout.
    fn italian(vk: u16) -> Option<char> {
        Some(match vk {
            0x00 => 'a',
            0x09 => 'v',
            VK_ISO_SECTION => '\\',
            0x18 => 'ì',
            0x1b => '\'',
            0x2a => 'ù',
            0x2c => '-',
            VK_GRAVE => '<',
            _ => return None,
        })
    }

    /// The bug: `\` was registered on 0x2a, the key that types `ù`.
    #[test]
    fn backslash_is_found_left_of_one_on_an_italian_keyboard() {
        assert_eq!(find_keycode('\\', true, italian), Some(VK_ISO_SECTION));
    }

    #[test]
    fn letters_match_whatever_their_case() {
        assert_eq!(find_keycode('V', true, italian), Some(0x09));
    }

    #[test]
    fn default_grave_binding_keeps_its_position() {
        assert_eq!(find_keycode('`', true, italian), Some(VK_ISO_SECTION));
        assert_eq!(find_keycode('`', false, italian), Some(VK_GRAVE));
        // A layout that does have the key wins over the fallback.
        let us = |vk| (vk == VK_GRAVE).then_some('`');
        assert_eq!(find_keycode('`', true, us), Some(VK_GRAVE));
    }

    #[test]
    fn iso_key_is_ignored_on_keyboards_without_it() {
        assert_eq!(find_keycode('\\', false, italian), None);
    }

    #[test]
    fn characters_no_key_types_are_not_invented() {
        assert_eq!(find_keycode('[', true, italian), None);
    }

    #[test]
    fn modifiers_map_to_carbon_masks() {
        use global_hotkey::hotkey::Modifiers;
        assert_eq!(carbon_modifiers(Modifiers::META), 0x0100);
        assert_eq!(
            carbon_modifiers(Modifiers::CONTROL | Modifiers::SHIFT | Modifiers::ALT),
            0x1a00
        );
    }
}
