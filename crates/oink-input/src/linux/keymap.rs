//! Bidirectional keycode and mouse button mapping between HID Usages and Linux evdev codes.

use oink_foundation::input::{KeyCode, MouseButton};

struct KeyEntry {
    hid: u32,
    evdev: u32,
}

const fn k(usage: u16, evdev: u32) -> KeyEntry {
    KeyEntry {
        hid: ((KeyCode::PAGE_KEYBOARD as u32) << 16) | usage as u32,
        evdev,
    }
}

const fn c(usage: u16, evdev: u32) -> KeyEntry {
    KeyEntry {
        hid: ((KeyCode::PAGE_CONSUMER as u32) << 16) | usage as u32,
        evdev,
    }
}

const fn gd(usage: u16, evdev: u32) -> KeyEntry {
    KeyEntry {
        hid: (0x01 << 16) | usage as u32,
        evdev,
    }
}

/// Primary mapping table from `<linux/input-event-codes.h>` & USB HID Usage Tables.
/// First occurrence of an `evdev` code wins for reverse `evdev -> HID` lookup.
#[rustfmt::skip]
const TABLE: &[KeyEntry] = &[
    // Letters A..Z (0x04..=0x1D)
    k(0x04, 30), k(0x05, 48), k(0x06, 46), k(0x07, 32), k(0x08, 18), k(0x09, 33),
    k(0x0A, 34), k(0x0B, 35), k(0x0C, 23), k(0x0D, 36), k(0x0E, 37), k(0x0F, 38),
    k(0x10, 50), k(0x11, 49), k(0x12, 24), k(0x13, 25), k(0x14, 16), k(0x15, 19),
    k(0x16, 31), k(0x17, 20), k(0x18, 22), k(0x19, 47), k(0x1A, 17), k(0x1B, 45),
    k(0x1C, 21), k(0x1D, 44),
    // Digits 1..0 (0x1E..=0x27)
    k(0x1E, 2), k(0x1F, 3), k(0x20, 4), k(0x21, 5), k(0x22, 6),
    k(0x23, 7), k(0x24, 8), k(0x25, 9), k(0x26, 10), k(0x27, 11),
    // Enter, Esc, Backspace, Tab, Space, -, =, [, ], \
    k(0x28, 28), k(0x29, 1), k(0x2A, 14), k(0x2B, 15), k(0x2C, 57), k(0x2D, 12),
    k(0x2E, 13), k(0x2F, 26), k(0x30, 27), k(0x31, 43),
    // ; ' ` , . / CapsLock
    k(0x33, 39), k(0x34, 40), k(0x35, 41), k(0x36, 51), k(0x37, 52), k(0x38, 53),
    k(0x39, 58),
    // F1..F12
    k(0x3A, 59), k(0x3B, 60), k(0x3C, 61), k(0x3D, 62), k(0x3E, 63), k(0x3F, 64),
    k(0x40, 65), k(0x41, 66), k(0x42, 67), k(0x43, 68), k(0x44, 87), k(0x45, 88),
    // PrintScreen, ScrollLock, Pause, Insert, Home, PageUp, Delete, End, PageDown, Arrows
    k(0x46, 99),  k(0x47, 70),  k(0x48, 119), k(0x49, 110), k(0x4A, 102), k(0x4B, 104),
    k(0x4C, 111), k(0x4D, 107), k(0x4E, 109), k(0x4F, 106), k(0x50, 105), k(0x51, 108),
    k(0x52, 103),
    // Keypad
    k(0x53, 69), k(0x54, 98), k(0x55, 55), k(0x56, 74), k(0x57, 78), k(0x58, 96),
    k(0x59, 79), k(0x5A, 80), k(0x5B, 81), k(0x5C, 75), k(0x5D, 76), k(0x5E, 77),
    k(0x5F, 71), k(0x60, 72), k(0x61, 73), k(0x62, 82), k(0x63, 83),
    // IntlBackslash (102nd), Compose/Application, Power, Keypad =
    k(0x64, 86), k(0x65, 127), k(0x66, 116), k(0x67, 117),
    // F13..F24
    k(0x68, 183), k(0x69, 184), k(0x6A, 185), k(0x6B, 186), k(0x6C, 187), k(0x6D, 188),
    k(0x6E, 189), k(0x6F, 190), k(0x70, 191), k(0x71, 192), k(0x72, 193), k(0x73, 194),
    // Help, Undo, Cut, Copy, Paste
    k(0x75, 138), k(0x7A, 131), k(0x7B, 137), k(0x7C, 133), k(0x7D, 135),
    // NumpadComma, IntlRo, KanaMode, IntlYen, Convert, NonConvert, Lang1..Lang5
    k(0x85, 121), k(0x87, 89),  k(0x88, 93),  k(0x89, 124), k(0x8A, 92),  k(0x8B, 94),
    k(0x90, 122), k(0x91, 123), k(0x92, 90),  k(0x93, 91),  k(0x94, 85),
    // Modifiers (0xE0..=0xE7)
    k(0xE0, 29),  k(0xE1, 42),  k(0xE2, 56),  k(0xE3, 125),
    k(0xE4, 97),  k(0xE5, 54),  k(0xE6, 100), k(0xE7, 126),
    // Consumer page: media, browser, brightness, launch
    c(0x6F, 225), // BrightnessUp (KEY_BRIGHTNESSUP)
    c(0x70, 224), // BrightnessDown (KEY_BRIGHTNESSDOWN)
    c(0x79, 230), // KbdIllumUp
    c(0x7A, 229), // KbdIllumDown
    c(0x7C, 228), // KbdIllumToggle
    c(0xB3, 208), // FastForward
    c(0xB4, 168), // Rewind
    c(0xB5, 163), // NextTrack
    c(0xB6, 165), // PrevTrack
    c(0xB7, 166), // StopCD
    c(0xCD, 164), // PlayPause
    c(0xCF, 582), // VoiceCommand (KEY_VOICECOMMAND)
    c(0xE2, 113), // Mute
    c(0xE9, 115), // VolumeUp
    c(0xEA, 114), // VolumeDown
    c(0x183, 226), // Media
    c(0x18A, 155), // Mail
    c(0x192, 140), // Calc
    c(0x194, 157), // Computer
    c(0x221, 217), // Search
    c(0x223, 172), // HomePage
    c(0x224, 158), // Back
    c(0x225, 159), // Forward
    c(0x226, 128), // Stop
    c(0x227, 173), // Refresh
    c(0x22A, 156), // Bookmarks
    // Generic Desktop page
    gd(0x82, 142), // Sleep
    gd(0x83, 143), // WakeUp
    // Secondary HID -> evdev aliases (kept after primary so reverse lookup returns primary)
    k(0x32, 43),   // Non-US #~ -> KEY_BACKSLASH
    k(0x7F, 113),  // Keyboard Mute -> KEY_MUTE
    k(0x80, 115),  // Keyboard VolumeUp -> KEY_VOLUMEUP
    k(0x81, 114),  // Keyboard VolumeDown -> KEY_VOLUMEDOWN
    gd(0x81, 116), // System Power Down -> KEY_POWER
];

pub(crate) fn hid_to_evdev(code: KeyCode) -> Option<u32> {
    TABLE.iter().find(|e| e.hid == code.0).map(|e| e.evdev)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn evdev_to_hid(evdev: u32) -> Option<KeyCode> {
    TABLE.iter().find(|e| e.evdev == evdev).map(|e| KeyCode(e.hid))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const fn button_to_evdev(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0x110,    // BTN_LEFT
        MouseButton::Right => 0x111,   // BTN_RIGHT
        MouseButton::Middle => 0x112,  // BTN_MIDDLE
        MouseButton::Back => 0x113,    // BTN_SIDE
        MouseButton::Forward => 0x114, // BTN_EXTRA
        MouseButton::Other(n) => 0x110 + n as u32,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn evdev_to_button(code: u32) -> Option<MouseButton> {
    Some(match code {
        0x110 => MouseButton::Left,
        0x111 => MouseButton::Right,
        0x112 => MouseButton::Middle,
        0x113 | 0x116 => MouseButton::Back,    // BTN_SIDE or BTN_BACK
        0x114 | 0x115 => MouseButton::Forward, // BTN_EXTRA or BTN_FORWARD
        0x117..=0x11F => MouseButton::Other((code - 0x110) as u8),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_evdev_roundtrip_is_consistent() {
        let secondary_hids = [
            KeyCode::keyboard(0x32).0,
            KeyCode::keyboard(0x7F).0,
            KeyCode::keyboard(0x80).0,
            KeyCode::keyboard(0x81).0,
            KeyCode::new(0x01, 0x81).0,
        ];
        for entry in TABLE {
            if secondary_hids.contains(&entry.hid) {
                continue;
            }
            let code = KeyCode(entry.hid);
            let ev = hid_to_evdev(code).expect("hid should resolve");
            assert_eq!(ev, entry.evdev);
            assert_eq!(evdev_to_hid(ev), Some(code), "evdev {ev} failed roundtrip");
        }
    }

    #[test]
    fn common_candidate_keys_are_mapped() {
        for key in [
            KeyCode::ESCAPE,
            KeyCode::CAPS_LOCK,
            KeyCode::LEFT_CTRL,
            KeyCode::RIGHT_CTRL,
            KeyCode::LEFT_SHIFT,
            KeyCode::RIGHT_SHIFT,
            KeyCode::LEFT_ALT,
            KeyCode::RIGHT_ALT,
            KeyCode::LEFT_GUI,
            KeyCode::RIGHT_GUI,
            KeyCode::keyboard(0x04), // A
            KeyCode::keyboard(0x28), // Enter
            KeyCode::keyboard(0x3A), // F1
            KeyCode::keyboard(0x45), // F12
            KeyCode::new(KeyCode::PAGE_CONSUMER, 0xE2),
            KeyCode::new(KeyCode::PAGE_CONSUMER, 0xE9),
            KeyCode::new(KeyCode::PAGE_CONSUMER, 0xEA),
        ] {
            assert!(hid_to_evdev(key).is_some(), "missing Linux mapping for {key:?}");
        }
    }

    #[test]
    fn button_roundtrip_matches_evdev_codes() {
        for btn in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
        ] {
            assert_eq!(evdev_to_button(button_to_evdev(btn)), Some(btn));
        }
        assert_eq!(evdev_to_button(0x115), Some(MouseButton::Forward));
        assert_eq!(evdev_to_button(0x116), Some(MouseButton::Back));
        assert_eq!(evdev_to_button(1), None);
    }
}
