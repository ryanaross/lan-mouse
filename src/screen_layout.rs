//! This device's monitor layout, as the receiver half needs it.
//!
//! The receiver has to know where its screen edges are: [`crate::cursor_track`]
//! decides the cursor was pushed back out through the entry edge, and the libei
//! backend places the cursor at the crossing point by corner-pinning to the
//! virtual origin and moving by an offset. Both need the geometry of the *whole
//! virtual desktop*, not of one monitor.
//!
//! That used to come from the `screen_width` / `screen_height` config pair,
//! which is a single rectangle and so silently wrong the moment a second monitor
//! is plugged in: with the real desktop 3840 wide and the config saying 1920,
//! the cursor entered at the seam between the two monitors and the tracker
//! handed the pointer straight back after 24px of travel — the cursor bounced
//! back to the sender from the middle of the desktop.
//!
//! So the layout is queried from the compositor instead (GNOME's
//! `org.gnome.Mutter.DisplayConfig`, served on both X11 and Wayland sessions),
//! and the config pair stays only as an override. Knowing the individual
//! monitors, not just their bounding box, also lets the cursor enter on the
//! monitor that actually touches the shared edge.

use lan_mouse_proto::Position;
use std::{cell::RefCell, rc::Rc};

/// A monitor's position and size in logical (scaled) pixels, in the
/// compositor's virtual-desktop coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

impl Rect {
    fn right(&self) -> i32 {
        self.x + self.w as i32
    }

    fn bottom(&self) -> i32 {
        self.y + self.h as i32
    }

    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self {
            x,
            y,
            w: (right - x) as u32,
            h: (bottom - y) as u32,
        }
    }
}

/// The monitors making up this device's desktop. Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScreenLayout {
    monitors: Vec<Rect>,
}

impl ScreenLayout {
    /// A single monitor at the origin — the `screen_width` / `screen_height`
    /// override, and what the tests use.
    pub(crate) fn single(w: u32, h: u32) -> Self {
        Self::new(vec![Rect { x: 0, y: 0, w, h }]).expect("one monitor is a layout")
    }

    /// `None` if there are no monitors (nothing sensible to say about the
    /// geometry of a desktop that doesn't exist).
    pub(crate) fn new(monitors: Vec<Rect>) -> Option<Self> {
        (!monitors.is_empty()).then_some(Self { monitors })
    }

    /// Bounding box of the whole virtual desktop.
    pub(crate) fn bounds(&self) -> Rect {
        self.monitors
            .iter()
            .copied()
            .reduce(Rect::union)
            .expect("layout is never empty")
    }

    /// Size of the virtual desktop — what the emulation backends get, since
    /// they only ever position relative to the virtual origin.
    pub(crate) fn size(&self) -> (u32, u32) {
        let bounds = self.bounds();
        (bounds.w, bounds.h)
    }

    /// Where the cursor should appear for a crossing `frac` of the way along
    /// edge `pos`, in absolute virtual-desktop pixels.
    ///
    /// `frac` is measured along the *edge-adjacent* monitors rather than the
    /// full bounding box, so on a desktop whose monitors differ in size or sit
    /// at an offset the cursor lands on the monitor the sender is actually next
    /// to, at the height it left at.
    pub(crate) fn enter_point(&self, pos: Position, frac: f32) -> (f32, f32) {
        let frac = frac.clamp(0.0, 1.0);
        let edge = self.edge_rect(pos);
        // 1px inside the edge: the far pixel column/row is still on-screen,
        // `edge.right()` is not.
        let (x, y) = match pos {
            Position::Left => (edge.x as f32, along(edge.y, edge.h, frac)),
            Position::Right => ((edge.right() - 1) as f32, along(edge.y, edge.h, frac)),
            Position::Top => (along(edge.x, edge.w, frac), edge.y as f32),
            Position::Bottom => (along(edge.x, edge.w, frac), (edge.bottom() - 1) as f32),
        };
        (x, y)
    }

    /// [`Self::enter_point`] as fractions of the virtual desktop — the form the
    /// emulation backends take, since they can only position relative to the
    /// virtual origin and so know nothing of individual monitors.
    pub(crate) fn enter_fractions(&self, pos: Position, frac: f32) -> (f32, f32) {
        let bounds = self.bounds();
        let (x, y) = self.enter_point(pos, frac);
        (
            (x - bounds.x as f32) / bounds.w as f32,
            (y - bounds.y as f32) / bounds.h as f32,
        )
    }

    /// Union of the monitors flush with the given edge of the desktop — the
    /// ones the sender's machine is next to. Falls back to the bounding box if
    /// somehow none are (can't happen: the bounding box is made of them).
    fn edge_rect(&self, pos: Position) -> Rect {
        let bounds = self.bounds();
        self.monitors
            .iter()
            .copied()
            .filter(|m| match pos {
                Position::Left => m.x == bounds.x,
                Position::Right => m.right() == bounds.right(),
                Position::Top => m.y == bounds.y,
                Position::Bottom => m.bottom() == bounds.bottom(),
            })
            .reduce(Rect::union)
            .unwrap_or(bounds)
    }
}

impl std::fmt::Display for ScreenLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bounds = self.bounds();
        write!(f, "{}x{} virtual desktop:", bounds.w, bounds.h)?;
        for m in &self.monitors {
            write!(f, " [{}x{}+{}+{}]", m.w, m.h, m.x, m.y)?;
        }
        Ok(())
    }
}

/// The layout as everyone who needs it sees it, kept current as monitors come
/// and go.
///
/// Reading it once at startup is not enough. A monitor that is asleep when the
/// daemon starts is simply absent from the compositor's answer, and the daemon
/// then spends its whole life believing the desktop is a monitor short — which
/// puts the release edge in the middle of the screen and bounces the cursor
/// back to the sender from there. That is not hypothetical: it is how this
/// broke in the field, on a desktop whose second monitor had gone to sleep.
///
/// The emulation backends only ever need the size, so they get a handle on
/// exactly that, and it is updated in place rather than by re-creating
/// emulation — which on GNOME would mean another portal dialog.
#[derive(Clone, Default)]
pub(crate) struct SharedLayout {
    layout: Rc<RefCell<Option<ScreenLayout>>>,
    size: input_emulation::ScreenSize,
}

impl SharedLayout {
    pub(crate) fn new(layout: Option<ScreenLayout>) -> Self {
        let shared = Self::default();
        shared.set(layout);
        shared
    }

    pub(crate) fn get(&self) -> Option<ScreenLayout> {
        self.layout.borrow().clone()
    }

    /// The handle the emulation backends hold.
    pub(crate) fn size(&self) -> input_emulation::ScreenSize {
        self.size.clone()
    }

    fn set(&self, layout: Option<ScreenLayout>) {
        self.size.set(layout.as_ref().map(ScreenLayout::size));
        *self.layout.borrow_mut() = layout;
    }
}

/// Follow the compositor's monitor layout for as long as the daemon runs.
///
/// No-op off the libei receiver build, or if the compositor doesn't offer the
/// signal — the startup value then stands, as it did before.
#[cfg(all(unix, not(target_os = "macos"), feature = "libei_emulation"))]
pub(crate) fn watch(shared: SharedLayout) {
    tokio::task::spawn_local(mutter::watch(shared));
}

#[cfg(not(all(unix, not(target_os = "macos"), feature = "libei_emulation")))]
pub(crate) fn watch(_shared: SharedLayout) {}

/// Position `frac` of the way along an axis spanning `size` px from `origin`,
/// clamped to the last on-screen pixel.
fn along(origin: i32, size: u32, frac: f32) -> f32 {
    let max = (origin + size as i32 - 1) as f32;
    (origin as f32 + frac * size as f32).min(max)
}

/// Turning what a compositor reports into a [`ScreenLayout`].
///
/// Only the GNOME receiver build queries a compositor, but this stays compiled
/// under `test` as well, so the mapping keeps its coverage on the macOS side
/// where most of the development happens.
#[cfg(any(test, all(unix, not(target_os = "macos"), feature = "libei_emulation")))]
mod from_compositor {
    use super::{Rect, ScreenLayout};

    /// One monitor's active mode, in physical pixels.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct MonitorMode {
        pub(crate) connector: String,
        pub(crate) width: i32,
        pub(crate) height: i32,
    }

    /// One logical monitor: a placed, scaled, possibly rotated monitor.
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct LogicalMonitor {
        pub(crate) x: i32,
        pub(crate) y: i32,
        pub(crate) scale: f64,
        /// 0-3 are 0/90/180/270°, 4-7 the same flipped
        pub(crate) transform: u32,
        pub(crate) connector: String,
    }

    /// Resolve each logical monitor's size from its connector's active mode.
    /// Monitors whose connector has no active mode are off, and dropped.
    pub(crate) fn build(modes: &[MonitorMode], logical: &[LogicalMonitor]) -> Option<ScreenLayout> {
        let monitors = logical
            .iter()
            .filter_map(|l| {
                let mode = modes.iter().find(|m| m.connector == l.connector)?;
                let scale = if l.scale > 0.0 { l.scale } else { 1.0 };
                let w = (mode.width as f64 / scale).round().max(1.0) as u32;
                let h = (mode.height as f64 / scale).round().max(1.0) as u32;
                // odd transforms are the quarter turns, which swap the axes
                let (w, h) = if l.transform % 2 == 1 { (h, w) } else { (w, h) };
                Some(Rect {
                    x: l.x,
                    y: l.y,
                    w,
                    h,
                })
            })
            .collect();
        ScreenLayout::new(monitors)
    }
}

#[cfg(any(test, all(unix, not(target_os = "macos"), feature = "libei_emulation")))]
use from_compositor::{LogicalMonitor, MonitorMode, build};

/// Ask the compositor for the current layout. `None` off the libei receiver
/// build, or whenever the query fails — the caller falls back to the config.
#[cfg(all(unix, not(target_os = "macos"), feature = "libei_emulation"))]
pub(crate) async fn detect() -> Option<ScreenLayout> {
    mutter::detect().await
}

#[cfg(not(all(unix, not(target_os = "macos"), feature = "libei_emulation")))]
pub(crate) async fn detect() -> Option<ScreenLayout> {
    None
}

/// `org.gnome.Mutter.DisplayConfig`, on the **session bus** — the same
/// gnome-shell-direct approach as [`crate::idle_inhibit`], and for the same
/// reason: no portal, no `xdg-desktop-portal` connection to wedge. Every error
/// is logged and swallowed, so a compositor that doesn't serve this interface
/// simply leaves the config pair in charge.
#[cfg(all(unix, not(target_os = "macos"), feature = "libei_emulation"))]
mod mutter {
    use super::{LogicalMonitor, MonitorMode, ScreenLayout, SharedLayout};
    use ashpd::zbus::{
        Connection, MatchRule, MessageStream, message::Type as MessageType, zvariant::OwnedValue,
    };
    use futures::StreamExt;
    use std::collections::HashMap;

    const DEST: &str = "org.gnome.Mutter.DisplayConfig";
    const PATH: &str = "/org/gnome/Mutter/DisplayConfig";
    const IFACE: &str = "org.gnome.Mutter.DisplayConfig";

    type Props = HashMap<String, OwnedValue>;
    /// `(id, width, height, refresh, preferred_scale, supported_scales, props)`
    type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
    /// `(connector, vendor, product, serial)`
    type MonitorId = (String, String, String, String);
    /// `((connector, …), modes, props)`
    type Monitor = (MonitorId, Vec<Mode>, Props);
    /// `(x, y, scale, transform, primary, monitors, props)`
    type Logical = (i32, i32, f64, u32, bool, Vec<MonitorId>, Props);
    /// `GetCurrentState` reply: `(serial, monitors, logical_monitors, props)`
    type State = (u32, Vec<Monitor>, Vec<Logical>, Props);

    pub(super) async fn detect() -> Option<ScreenLayout> {
        match try_detect().await {
            Ok(layout) => layout,
            Err(e) => {
                log::warn!("could not read the monitor layout from {IFACE}: {e}");
                None
            }
        }
    }

    /// Re-read the layout every time gnome-shell says the monitors changed —
    /// plugged, unplugged, woken, rearranged.
    pub(super) async fn watch(shared: SharedLayout) {
        let mut signals = match monitors_changed().await {
            Ok(signals) => signals,
            Err(e) => {
                log::warn!("not following monitor changes ({IFACE}: {e})");
                return;
            }
        };
        while signals.next().await.is_some() {
            let layout = detect().await;
            if layout == shared.get() {
                continue;
            }
            match &layout {
                Some(layout) => log::info!("monitors changed, screen layout: {layout}"),
                None => log::warn!("monitors changed and the layout is now unknown"),
            }
            shared.set(layout);
        }
    }

    async fn monitors_changed() -> Result<MessageStream, ashpd::zbus::Error> {
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(DEST)?
            .path(PATH)?
            .interface(IFACE)?
            .member("MonitorsChanged")?
            .build();
        let connection = Connection::session().await?;
        MessageStream::for_match_rule(rule, &connection, None).await
    }

    async fn try_detect() -> Result<Option<ScreenLayout>, ashpd::zbus::Error> {
        let connection = Connection::session().await?;
        let reply = connection
            .call_method(Some(DEST), PATH, Some(IFACE), "GetCurrentState", &())
            .await?;
        let (_serial, monitors, logical, _props): State = reply.body().deserialize()?;

        let modes = monitors
            .iter()
            .filter_map(|((connector, ..), modes, _)| {
                let (_, width, height, ..) = modes.iter().find(|(.., props)| is_current(props))?;
                Some(MonitorMode {
                    connector: connector.clone(),
                    width: *width,
                    height: *height,
                })
            })
            .collect::<Vec<_>>();
        let logical = logical
            .iter()
            .filter_map(|(x, y, scale, transform, _, monitors, _)| {
                let (connector, ..) = monitors.first()?;
                Some(LogicalMonitor {
                    x: *x,
                    y: *y,
                    scale: *scale,
                    transform: *transform,
                    connector: connector.clone(),
                })
            })
            .collect::<Vec<_>>();
        Ok(super::build(&modes, &logical))
    }

    fn is_current(props: &Props) -> bool {
        props
            .get("is-current")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn mode(connector: &str, width: i32, height: i32) -> MonitorMode {
        MonitorMode {
            connector: connector.to_owned(),
            width,
            height,
        }
    }

    fn logical(connector: &str, x: i32, y: i32) -> LogicalMonitor {
        LogicalMonitor {
            x,
            y,
            scale: 1.0,
            transform: 0,
            connector: connector.to_owned(),
        }
    }

    /// The desktop this fork actually runs on: a Dell at the origin and a
    /// Samsung to its right, both 1920x1080, one 3840x1080 desktop.
    fn dual_head() -> ScreenLayout {
        build(
            &[mode("HDMI-0", 1920, 1080), mode("DP-0", 1920, 1080)],
            &[logical("HDMI-0", 0, 0), logical("DP-0", 1920, 0)],
        )
        .expect("layout")
    }

    /// The bug this module exists for: the desktop is 3840 wide, so the edge
    /// the sender lies beyond is at 3840 and not at the seam at 1920.
    #[test]
    fn two_monitors_span_the_whole_desktop() {
        assert_eq!(dual_head().size(), (3840, 1080));
    }

    /// ... and the cursor enters on the far monitor, not at the seam.
    #[test]
    fn entry_lands_on_the_edge_monitor() {
        let (x, y) = dual_head().enter_point(Position::Right, 0.5);
        assert_eq!((x, y), (3839.0, 540.0));
        let (x, y) = dual_head().enter_point(Position::Left, 0.5);
        assert_eq!((x, y), (0.0, 540.0));
    }

    /// Every edge enters inside the desktop, at both extremes of the fraction —
    /// an entry point off-screen is a cursor the compositor puts somewhere else.
    #[test]
    fn entry_is_always_on_screen() {
        let layout = dual_head();
        let bounds = layout.bounds();
        for pos in [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ] {
            for frac in [0.0, 0.5, 1.0, -1.0, 2.0] {
                let (x, y) = layout.enter_point(pos, frac);
                assert!(
                    x >= bounds.x as f32
                        && x <= (bounds.right() - 1) as f32
                        && y >= bounds.y as f32
                        && y <= (bounds.bottom() - 1) as f32,
                    "{pos} at {frac} entered off-screen at ({x}, {y})"
                );
            }
        }
    }

    /// A stacked, mismatched layout: only the monitor flush with the edge is
    /// used for the entry point, so `frac` is measured against the 1080 of the
    /// top monitor rather than the 2160 of the whole desktop.
    #[test]
    fn edge_monitor_is_picked_per_edge() {
        let layout = build(
            &[mode("DP-1", 3840, 2160), mode("DP-2", 1920, 1080)],
            &[logical("DP-1", 0, 1080), logical("DP-2", 0, 0)],
        )
        .expect("layout");
        assert_eq!(layout.size(), (3840, 3240));
        // the top edge belongs to the small monitor
        assert_eq!(layout.enter_point(Position::Top, 0.5), (960.0, 0.0));
        // the bottom edge to the big one
        assert_eq!(layout.enter_point(Position::Bottom, 0.5), (1920.0, 3239.0));
    }

    /// Scaling and rotation are the two ways a mode's pixel size stops being the
    /// logical size the compositor lays out with.
    #[test]
    fn scale_and_rotation_give_logical_sizes() {
        let scaled = build(
            &[mode("eDP-1", 3840, 2160)],
            &[LogicalMonitor {
                scale: 2.0,
                ..logical("eDP-1", 0, 0)
            }],
        )
        .expect("layout");
        assert_eq!(scaled.size(), (1920, 1080));

        let rotated = build(
            &[mode("DP-1", 1920, 1080)],
            &[LogicalMonitor {
                transform: 1,
                ..logical("DP-1", 0, 0)
            }],
        )
        .expect("layout");
        assert_eq!(rotated.size(), (1080, 1920));
    }

    /// A logical monitor whose connector has no active mode can't be placed;
    /// with nothing left to place, there is no layout rather than a 0x0 one.
    #[test]
    fn no_usable_monitors_is_no_layout() {
        assert!(build(&[], &[logical("DP-1", 0, 0)]).is_none());
        assert!(build(&[mode("DP-1", 1920, 1080)], &[]).is_none());
    }

    /// The config override behaves like the single monitor it describes.
    #[test]
    fn single_monitor_override() {
        let layout = ScreenLayout::single(1920, 1080);
        assert_eq!(layout.size(), (1920, 1080));
        assert_eq!(layout.enter_point(Position::Right, 0.5), (1919.0, 540.0));
    }
}
