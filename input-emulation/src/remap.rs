//! Pure, platform-agnostic key/scroll remaps applied by the libei emulation
//! backend on the Linux receiver.
//!
//! Kept out of the `#[cfg(libei)]` module so the logic stays unit-testable on
//! any host (including the macOS sender dev box). Behaviour is toggled by
//! compile-time consts rather than config, mirroring the old Deskflow setup.

/// Swap Ctrl <-> Super/Meta on emulated key events, matching the old Deskflow
/// `ctrl = super` per-screen remap so that ⌘ pressed on the (macOS) sender acts
/// as Ctrl on this Linux desktop, and Ctrl acts as Super.
pub const SWAP_CTRL_SUPER: bool = true;

/// Invert emulated scroll direction. macOS "natural" scrolling sends the
/// opposite sign of what libei/Linux expects, so the wheel feels reversed on
/// the receiving desktop without this.
pub const INVERT_SCROLL: bool = true;

const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

/// Remap Ctrl <-> Super/Meta evdev keycodes when [`SWAP_CTRL_SUPER`] is set;
/// otherwise return `key` unchanged.
#[allow(dead_code)] // unused on the macOS build (no libei backend), used in tests
pub fn swap_ctrl_super(key: u32) -> u32 {
    if !SWAP_CTRL_SUPER {
        return key;
    }
    match key {
        KEY_LEFTCTRL => KEY_LEFTMETA,
        KEY_LEFTMETA => KEY_LEFTCTRL,
        KEY_RIGHTCTRL => KEY_RIGHTMETA,
        KEY_RIGHTMETA => KEY_RIGHTCTRL,
        other => other,
    }
}

/// Negate a scroll delta when [`INVERT_SCROLL`] is set; otherwise return it
/// unchanged. Generic so it applies to both continuous (`f64`) and
/// discrete-120 (`i32`) axis values.
#[allow(dead_code)] // unused on the macOS build (no libei backend), used in tests
pub fn invert_scroll<T: std::ops::Neg<Output = T>>(value: T) -> T {
    if INVERT_SCROLL { -value } else { value }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_left_and_right_ctrl_meta() {
        // These assume the fork default SWAP_CTRL_SUPER = true.
        assert_eq!(swap_ctrl_super(KEY_LEFTCTRL), KEY_LEFTMETA);
        assert_eq!(swap_ctrl_super(KEY_LEFTMETA), KEY_LEFTCTRL);
        assert_eq!(swap_ctrl_super(KEY_RIGHTCTRL), KEY_RIGHTMETA);
        assert_eq!(swap_ctrl_super(KEY_RIGHTMETA), KEY_RIGHTCTRL);
    }

    #[test]
    fn passes_other_keys_through() {
        // KEY_A (30), KEY_LEFTSHIFT (42), KEY_SPACE (57), etc. are untouched.
        for k in [30u32, 42, 57, 0, 1, u32::MAX] {
            assert_eq!(swap_ctrl_super(k), k);
        }
    }

    #[test]
    fn swap_is_an_involution() {
        // applying the swap twice returns the original key regardless of the
        // SWAP_CTRL_SUPER setting (identity when disabled; a 4-key swap when
        // enabled — both are their own inverse).
        for k in [
            KEY_LEFTCTRL,
            KEY_LEFTMETA,
            KEY_RIGHTCTRL,
            KEY_RIGHTMETA,
            30,
            42,
        ] {
            assert_eq!(swap_ctrl_super(swap_ctrl_super(k)), k);
        }
    }

    #[test]
    fn inverts_scroll_for_both_axis_types() {
        // These assume the fork default INVERT_SCROLL = true.
        assert_eq!(invert_scroll(1.0_f64), -1.0);
        assert_eq!(invert_scroll(-2.5_f64), 2.5);
        assert_eq!(invert_scroll(120_i32), -120);
        assert_eq!(invert_scroll(-120_i32), 120);
    }
}
