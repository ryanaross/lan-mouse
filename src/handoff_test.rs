//! Integration tests for the pointer handoff between two machines.
//!
//! These drive the *real* receiver half — DTLS listener, fingerprint auth, wire
//! protocol, listen task and emulation proxy — over loopback, with only the OS
//! input backend stubbed out (`Backend::Dummy`). The peer is scripted at the
//! protocol level, so a test can play the part of the sending machine without
//! needing an input-capture session, a portal grant, or macOS TCC.
//!
//! What they're here to catch: the receiver being unable to give the pointer
//! back. A crossing is only half a feature — if the sender can't be released
//! the cursor is stranded on the receiver, which is exactly what happened when
//! capture was turned off at startup and the release path (which went through
//! this machine's own capture) silently disappeared with it. Every test below
//! asserts on the *return* trip.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use input_event::{Event, PointerEvent};
use lan_mouse_proto::{Position, ProtoEvent};
use webrtc_dtls::crypto::Certificate;
use webrtc_util::Conn;

use crate::{
    crypto,
    emulation::{Emulation, EmulationEvent},
    listen::LanMouseListener,
    screen_layout::{Rect, ScreenLayout, SharedLayout},
};

/// A single-monitor receiver, as `screen_width` / `screen_height` would supply
/// it.
fn one_screen() -> Option<ScreenLayout> {
    Some(ScreenLayout::single(1920, 1080))
}

/// The desktop this fork runs on: two 1920x1080 monitors side by side, so the
/// edge the sender lies beyond is at x=3840 and the seam at x=1920 is just an
/// ordinary part of the desktop.
fn two_screens() -> Option<ScreenLayout> {
    ScreenLayout::new(vec![
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        },
        Rect {
            x: 1920,
            y: 0,
            w: 1920,
            h: 1080,
        },
    ])
}

/// Loopback ports for these tests. Kept clear of the ones in `connect.rs`.
static NEXT_PORT: AtomicU16 = AtomicU16::new(48200);

fn next_port() -> u16 {
    NEXT_PORT.fetch_add(1, Ordering::Relaxed)
}

/// The listener uses `spawn_local`, so everything has to run inside a LocalSet.
async fn in_local_set<F: std::future::Future>(fut: F) -> F::Output {
    tokio::task::LocalSet::new().run_until(fut).await
}

/// The machine under test: the side being driven by a remote peer.
struct Receiver {
    emulation: Emulation,
    port: u16,
}

impl Receiver {
    /// Bring up a receiver that trusts `peer_fingerprint`.
    ///
    /// `screen` is the monitor layout this receiver resolved at startup; `None`
    /// stands in for a receiver that couldn't work out its geometry.
    async fn new(peer_fingerprint: String, screen: Option<ScreenLayout>) -> Self {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let authorized = Arc::new(RwLock::new(HashMap::from([(
            peer_fingerprint,
            "test-peer".to_owned(),
        )])));
        let port = next_port();
        let listener = LanMouseListener::new(port, cert, authorized)
            .await
            .expect("listener");
        let emulation = Emulation::new(
            Some(input_emulation::Backend::Dummy),
            listener,
            SharedLayout::new(screen),
        );
        Self { emulation, port }
    }

    /// Pump the receiver's upward event stream until `f` matches, so a test can
    /// wait on service-visible state (e.g. "a peer entered") instead of sleeping.
    async fn wait_for_event<T>(&mut self, mut f: impl FnMut(&EmulationEvent) -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = self.emulation.event().await;
                if let Some(t) = f(&event) {
                    return t;
                }
            }
        })
        .await
        .expect("receiver event")
    }

    async fn terminate(mut self) {
        self.emulation.terminate().await;
    }
}

/// The scripted remote machine: speaks the wire protocol directly, in place of
/// a real capture backend.
struct Peer {
    conn: Arc<dyn Conn + Send + Sync>,
}

impl Peer {
    /// Connect to `port` on loopback. Returns the peer and its fingerprint, so
    /// the caller can authorize it first.
    async fn connect(port: u16, cert: Certificate) -> Self {
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("addr");
        let (conn, _) = crate::connect::connect(addr, cert)
            .await
            .map_err(|(_, e)| e)
            .expect("peer connect");
        Self { conn }
    }

    async fn send(&self, event: ProtoEvent) {
        self.conn.send(&event.encode()).await.expect("peer send");
    }

    /// Enter the receiver at `edge` — the edge of the *receiver's* screen the
    /// cursor appears at, which is the side the peer lies on.
    async fn enter(&self, edge: Position, frac: f32) {
        self.send(ProtoEvent::Enter(edge, frac)).await;
    }

    /// Stream `count` relative motion events of `(dx, dy)`, as a sender does
    /// while the user moves the mouse.
    async fn motion(&self, count: usize, dx: f64, dy: f64) {
        for time in 0..count {
            self.send(ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: time as u32,
                dx,
                dy,
            })))
            .await;
        }
    }

    /// Wait for the receiver to send back an event matching `f`.
    async fn expect_reply<T>(&self, mut f: impl FnMut(&ProtoEvent) -> Option<T>) -> Option<T> {
        let mut buf = [0u8; lan_mouse_proto::MAX_EVENT_SIZE];
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let n = self.conn.recv(&mut buf).await.expect("peer recv");
                if let Ok(event) = ProtoEvent::decode(&buf[..n]) {
                    if let Some(t) = f(&event) {
                        return t;
                    }
                }
            }
        })
        .await
        .ok()
    }

    /// Count how many `Leave`s arrive over `dur` — a release must be a single
    /// event, not a storm.
    async fn count_leaves(&self, dur: Duration) -> usize {
        let mut buf = [0u8; lan_mouse_proto::MAX_EVENT_SIZE];
        let mut leaves = 0;
        let _ = tokio::time::timeout(dur, async {
            loop {
                let n = self.conn.recv(&mut buf).await.expect("peer recv");
                if let Ok(ProtoEvent::Leave(_)) = ProtoEvent::decode(&buf[..n]) {
                    leaves += 1;
                }
            }
        })
        .await;
        leaves
    }
}

/// Bring up a receiver with an authorized, connected peer.
async fn connected_pair(screen: Option<ScreenLayout>) -> (Receiver, Peer) {
    let peer_cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
    let peer_fingerprint = crypto::certificate_fingerprint(&peer_cert);
    let receiver = Receiver::new(peer_fingerprint, screen).await;
    let peer = Peer::connect(receiver.port, peer_cert).await;
    (receiver, peer)
}

fn is_ack(event: &ProtoEvent) -> Option<()> {
    matches!(event, ProtoEvent::Ack(_)).then_some(())
}

fn is_leave(event: &ProtoEvent) -> Option<()> {
    matches!(event, ProtoEvent::Leave(_)).then_some(())
}

/// The crossing itself: an `Enter` from an authorized peer is acknowledged and
/// surfaced to the service as `Entered`.
#[tokio::test]
async fn enter_is_acknowledged() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;

        assert!(
            peer.expect_reply(is_ack).await.is_some(),
            "the peer's Enter should be acknowledged"
        );
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;
        receiver.terminate().await;
    })
    .await;
}

/// The regression test for the trapped cursor.
///
/// With no capture session of its own, the receiver used to have no way to
/// release the sender: the pointer stayed on this machine until lan-mouse was
/// killed. Pushing the cursor back out the edge it entered through must hand it
/// back, on emulation alone.
#[tokio::test]
async fn pointer_is_returned_without_a_capture_session() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;

        // shove back out through the right edge, the way the peer lies
        peer.motion(32, 8.0, 0.0).await;

        assert!(
            peer.expect_reply(is_leave).await.is_some(),
            "the receiver must release the sender when the cursor is pushed back \
             out the entry edge — otherwise the pointer is trapped"
        );
        receiver.terminate().await;
    })
    .await;
}

/// The release has to be deliberate: moving around inside the screen, including
/// right up against the far edge, must not throw the pointer back.
#[tokio::test]
async fn moving_inside_the_screen_does_not_return_the_pointer() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;

        // all the way across to the opposite edge, then hold against it
        peer.motion(64, -100.0, 0.0).await;
        peer.motion(64, -8.0, 0.0).await;

        assert_eq!(
            peer.count_leaves(Duration::from_millis(750)).await,
            0,
            "moving inside the receiver's screen must not release the sender"
        );
        receiver.terminate().await;
    })
    .await;
}

/// Releasing must be one event. The sender re-enters as soon as it is released,
/// so a `Leave` per motion event turns into an Enter/Leave storm between the two
/// machines (which is what wedged the cursor in earlier fork builds).
#[tokio::test]
async fn release_is_sent_once_not_per_event() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;

        // keep pushing long after the release threshold
        peer.motion(200, 20.0, 0.0).await;

        assert_eq!(
            peer.count_leaves(Duration::from_millis(750)).await,
            1,
            "the receiver should ask to be released once per entry"
        );
        receiver.terminate().await;
    })
    .await;
}

/// Re-entering after a release must arm the return path again, or the pointer is
/// trapped on the second crossing.
#[tokio::test]
async fn return_path_is_rearmed_on_re_entry() {
    in_local_set(async {
        let (receiver, peer) = connected_pair(one_screen()).await;

        for round in 0..3 {
            peer.enter(Position::Right, 0.5).await;
            peer.expect_reply(is_ack).await.expect("ack");
            peer.motion(32, 8.0, 0.0).await;
            assert!(
                peer.expect_reply(is_leave).await.is_some(),
                "round {round}: the pointer must be returnable on every crossing"
            );
        }
        receiver.terminate().await;
    })
    .await;
}

/// A clean handoff back has to be visible to the service, or it can't tell an
/// unused machine from one that is being driven — which is what kept the desktop
/// awake indefinitely (the screensaver inhibitor was held for the lifetime of
/// the daemon).
#[tokio::test]
async fn leave_is_reported_upward() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;

        peer.send(ProtoEvent::Leave(0)).await;

        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Left { .. }).then_some(()))
            .await;
        receiver.terminate().await;
    })
    .await;
}

/// Same, for the release the *receiver* initiates: the peer's own `Leave` may
/// never arrive (it can be lost on the wire), so asking for the cursor back has
/// to count as the session ending on its own.
#[tokio::test]
async fn returning_the_pointer_reports_left() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");

        // push back out the entry edge; the receiver asks to be released
        peer.motion(32, 8.0, 0.0).await;

        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Left { .. }).then_some(()))
            .await;
        receiver.terminate().await;
    })
    .await;
}

/// Remote input has to surface as activity, so "idle" can mean *nobody is using
/// this machine* rather than merely *nobody is connected*. Without it a sender
/// left awake with the cursor parked here would keep the receiver alive forever.
#[tokio::test]
async fn input_is_reported_as_activity() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");

        // well inside the screen, so this is input and not a release
        peer.motion(4, -4.0, 0.0).await;

        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Activity).then_some(()))
            .await;
        receiver.terminate().await;
    })
    .await;
}

/// The lid-close path: a peer that simply stops talking has to be reported gone,
/// without a `Leave` and without the connection being closed. This is the only
/// signal the receiver gets when the sending laptop is shut mid-session.
#[tokio::test]
async fn silent_peer_is_reported_disconnected() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;

        // the peer goes quiet — no Leave, no close, just gone
        drop(peer);

        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Disconnected { .. }).then_some(()))
            .await;
        receiver.terminate().await;
    })
    .await;
}

/// The arrival edge the `disconnect_exit_secs` shutdown timer is built on: a
/// peer has to be reported present from the handshake alone, before it ever
/// crosses. The timer is cancelled and the screensaver inhibitor taken on this
/// event, so waiting for the first `Enter` would mean the desktop could still be
/// idling its way towards a lock at the moment the cursor arrives.
#[tokio::test]
async fn peer_presence_is_reported_on_connect() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(one_screen()).await;

        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Connected { .. }).then_some(()))
            .await;

        drop(peer);
        receiver.terminate().await;
    })
    .await;
}

/// The multi-monitor regression: the receiver's screen is the whole virtual
/// desktop, not one monitor. When it was one monitor, the cursor entered at the
/// seam between the two and the tracker handed the pointer back after 24px —
/// the pointer bounced to the sender from the middle of the desktop.
#[tokio::test]
async fn second_monitor_is_not_the_edge() {
    in_local_set(async {
        let (mut receiver, peer) = connected_pair(two_screens()).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");
        receiver
            .wait_for_event(|e| matches!(e, EmulationEvent::Entered { .. }).then_some(()))
            .await;

        // across the seam onto the far monitor and back towards the entry edge,
        // stopping short of it — all of this is ordinary use of the desktop
        peer.motion(30, -100.0, 0.0).await;
        peer.motion(20, 100.0, 0.0).await;

        assert_eq!(
            peer.count_leaves(Duration::from_millis(750)).await,
            0,
            "crossing between the receiver's own monitors must not release the sender"
        );

        // the real edge, 3840 out, still does
        peer.motion(40, 100.0, 0.0).await;
        assert!(
            peer.expect_reply(is_leave).await.is_some(),
            "the outer edge of the virtual desktop must still hand the pointer back"
        );
        receiver.terminate().await;
    })
    .await;
}

/// A receiver that never configured its resolution can't place the cursor and
/// so can't track it either. It must not release on stray motion — the capture
/// path is the only return route there, and guessing would fling the pointer
/// away mid-use.
#[tokio::test]
async fn unknown_screen_size_does_not_release() {
    in_local_set(async {
        let (receiver, peer) = connected_pair(None).await;
        peer.enter(Position::Right, 0.5).await;
        peer.expect_reply(is_ack).await.expect("ack");

        peer.motion(200, 20.0, 0.0).await;

        assert_eq!(
            peer.count_leaves(Duration::from_millis(750)).await,
            0,
            "without a known screen size the receiver must not guess"
        );
        receiver.terminate().await;
    })
    .await;
}
