//! Receiver-side tracking of the *emulated* cursor.
//!
//! When a peer drives this machine, the pointer normally gets handed back by
//! this machine's own input capture: the cursor hits the shared edge, the
//! capture backend reports `Begin`, and the service replies
//! [`ProtoEvent::Leave`](lan_mouse_proto::ProtoEvent::Leave) so the sender takes
//! the pointer back.
//!
//! That requires an active capture session, which on GNOME means an
//! InputCapture portal grant that cannot be persisted (see `desktop-setup.md`
//! §6). A machine running with `capture_on_startup = false`, or one where the
//! user dismissed the dialog, therefore had *no* way to release the sender: the
//! cursor was trapped until lan-mouse was stopped.
//!
//! Emulation alone is enough to avoid that. The entry point is known exactly —
//! `InputEmulation::enter` positions the cursor at the crossing point — so
//! integrating the relative motion the sender streams gives this side a good
//! estimate of where the cursor is, and hence when it has been pushed back out
//! across the edge it came in through.
//!
//! The estimate can drift (local input this side, compositor clamping we don't
//! model), so it is deliberately only used for the one decision where being
//! slightly off is harmless: releasing the sender. Drift resets on every entry.

use lan_mouse_proto::Position;

/// How far past the entry edge the cursor must be pushed before the sender is
/// released, in emulated pixels.
///
/// The compositor pins the real cursor at the edge, so everything past it is
/// intent rather than movement. A threshold keeps ordinary use of the far edge
/// of the screen (a scrollbar, a maximized window's close button) from throwing
/// the pointer back to the sender; it has to be a deliberate shove.
const RELEASE_OVERSHOOT: f32 = 24.0;

/// Cap on the tracked overshoot, so holding the mouse against the edge can't
/// run the estimate off to infinity and leave a huge dead zone on the way back.
const MAX_OVERSHOOT: f32 = RELEASE_OVERSHOOT * 2.0;

/// Estimated position of the emulated cursor for one peer that has entered this
/// device, and the edge it entered through.
pub(crate) struct CursorTracker {
    /// screen size in px, as configured (`screen_width` / `screen_height`)
    width: f32,
    height: f32,
    /// the edge the cursor entered through — the sender lies beyond it
    entry: Position,
    x: f32,
    y: f32,
    /// the sender has already been released for this entry; don't ask twice
    released: bool,
}

impl CursorTracker {
    /// `entry` is the edge the cursor came in through (as carried by
    /// [`ProtoEvent::Enter`](lan_mouse_proto::ProtoEvent::Enter)) and
    /// `x_frac` / `y_frac` are the normalized entry coordinates that were handed
    /// to [`InputEmulation::enter`](input_emulation::InputEmulation::enter).
    pub(crate) fn new(screen: (u32, u32), entry: Position, x_frac: f32, y_frac: f32) -> Self {
        let (width, height) = (screen.0 as f32, screen.1 as f32);
        Self {
            width,
            height,
            entry,
            x: x_frac.clamp(0.0, 1.0) * width,
            y: y_frac.clamp(0.0, 1.0) * height,
            released: false,
        }
    }

    /// Fold in one relative motion event.
    ///
    /// Returns true exactly once per entry: when the cursor has been pushed
    /// [`RELEASE_OVERSHOOT`] px back out through the entry edge, and the sender
    /// should be released.
    pub(crate) fn motion(&mut self, dx: f64, dy: f64) -> bool {
        self.x += dx as f32;
        self.y += dy as f32;

        // Clamp to the screen the way the compositor does, except along the
        // entry edge, where the overshoot *is* the signal we're looking for.
        let (lo_x, hi_x) = self.bounds(Position::Left, Position::Right, self.width);
        let (lo_y, hi_y) = self.bounds(Position::Top, Position::Bottom, self.height);
        self.x = self.x.clamp(lo_x, hi_x);
        self.y = self.y.clamp(lo_y, hi_y);

        if self.released {
            return false;
        }
        let overshoot = match self.entry {
            Position::Left => -self.x,
            Position::Right => self.x - self.width,
            Position::Top => -self.y,
            Position::Bottom => self.y - self.height,
        };
        if overshoot >= RELEASE_OVERSHOOT {
            self.released = true;
            return true;
        }
        false
    }

    /// Note that the sender has already been released for this entry — used when
    /// something else (this device's own input capture) got there first, so the
    /// peer isn't asked twice.
    pub(crate) fn mark_released(&mut self) {
        self.released = true;
    }

    /// Clamp range for one axis: the screen, widened by [`MAX_OVERSHOOT`] on the
    /// entry edge if the entry edge is on this axis.
    fn bounds(&self, low_edge: Position, high_edge: Position, size: f32) -> (f32, f32) {
        let lo = if self.entry == low_edge {
            -MAX_OVERSHOOT
        } else {
            0.0
        };
        let hi = if self.entry == high_edge {
            size + MAX_OVERSHOOT
        } else {
            size
        };
        (lo, hi)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const SCREEN: (u32, u32) = (1920, 1080);

    /// entering at the right edge and pushing further right hands the pointer
    /// back — the trapped-cursor case, with no capture session involved
    #[test]
    fn releases_back_through_entry_edge() {
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        // a nudge past the edge is not enough
        assert!(!t.motion(RELEASE_OVERSHOOT as f64 / 2.0, 0.0));
        // but pushing on is
        assert!(t.motion(RELEASE_OVERSHOOT as f64, 0.0));
    }

    /// the release fires once, not on every motion event while held at the edge
    #[test]
    fn releases_only_once_per_entry() {
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        assert!(t.motion(100.0, 0.0));
        for _ in 0..10 {
            assert!(!t.motion(100.0, 0.0));
        }
    }

    /// moving *into* the screen never releases, however far it goes
    #[test]
    fn moving_inward_never_releases() {
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        for _ in 0..100 {
            assert!(!t.motion(-100.0, 0.0));
        }
        // ... and the far edge is not the entry edge, so it can't release either
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        for _ in 0..100 {
            assert!(!t.motion(-100.0, 0.0));
        }
        for _ in 0..100 {
            assert!(!t.motion(1.0, 0.0));
        }
    }

    /// crossing the *opposite* edge is somebody else's business (that edge may
    /// have its own client) — only the entry edge releases the sender
    #[test]
    fn opposite_edge_does_not_release() {
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        for _ in 0..1000 {
            assert!(!t.motion(-10.0, 0.0));
        }
    }

    /// all four entry edges work, in the direction they came from
    #[test]
    fn all_edges() {
        for (entry, (x_frac, y_frac), (dx, dy)) in [
            (Position::Left, (0.0, 0.5), (-1.0, 0.0)),
            (Position::Right, (1.0, 0.5), (1.0, 0.0)),
            (Position::Top, (0.5, 0.0), (0.0, -1.0)),
            (Position::Bottom, (0.5, 1.0), (0.0, 1.0)),
        ] {
            let mut t = CursorTracker::new(SCREEN, entry, x_frac, y_frac);
            let mut released = false;
            for _ in 0..RELEASE_OVERSHOOT as usize {
                released |= t.motion(dx, dy);
            }
            assert!(released, "{entry} entry never released");
        }
    }

    /// holding against the edge can't build up an unbounded return trip: after
    /// pushing out a long way, moving back in must reach the middle of the
    /// screen in roughly the distance you'd expect
    #[test]
    fn overshoot_is_bounded() {
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        for _ in 0..1000 {
            t.motion(100.0, 0.0);
        }
        assert!(t.x <= SCREEN.0 as f32 + MAX_OVERSHOOT);
        // walk back to the middle of the screen
        t.motion(-(MAX_OVERSHOOT as f64) - SCREEN.0 as f64 / 2.0, 0.0);
        assert!((t.x - SCREEN.0 as f32 / 2.0).abs() <= 1.0, "x = {}", t.x);
    }

    /// the cross-axis is clamped to the screen, so a diagonal shove out the
    /// entry edge still releases
    #[test]
    fn cross_axis_is_clamped() {
        let mut t = CursorTracker::new(SCREEN, Position::Right, 1.0, 0.5);
        let mut released = false;
        for _ in 0..100 {
            released |= t.motion(10.0, 10_000.0);
        }
        assert!(released);
        assert_eq!(t.y, SCREEN.1 as f32);
    }
}
