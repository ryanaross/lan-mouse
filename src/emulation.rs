use crate::config::local_commit;
use crate::cursor_track::CursorTracker;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use crate::screen_layout::SharedLayout;
use crate::text_transfer;
use futures::StreamExt;
use input_emulation::{EmulationHandle, InputEmulation, InputEmulationError};
use input_event::{Event, PointerEvent};
use lan_mouse_proto::{Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::Cell,
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
};

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: lan_mouse_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
    },
    /// connection closed
    Disconnected {
        addr: SocketAddr,
    },
    /// a peer handed the cursor back — it is no longer driving this device.
    /// distinct from [`EmulationEvent::Disconnected`]: the connection is still
    /// up, only the input session ended.
    Left {
        addr: SocketAddr,
    },
    /// a peer sent input we emulated. Rate limited to at most one per second,
    /// so it can drive an idle timer without spamming the service with one
    /// event per pointer motion.
    Activity,
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
    /// capture should be released
    ReleaseNotify,
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
    },
}

enum EmulationRequest {
    Reenable,
    Release(SocketAddr),
    ChangePort(u16),
    Terminate,
}

impl Emulation {
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        listener: LanMouseListener,
        screen: SharedLayout,
    ) -> Self {
        let emulation_proxy = EmulationProxy::new(backend, screen.size());
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
            screen,
            cursors: Default::default(),
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn send_leave_event(&self, addr: SocketAddr) {
        self.request_tx
            .send(EmulationRequest::Release(addr))
            .expect("channel closed");
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .expect("channel closed")
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .expect("channel closed");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

struct ListenTask {
    listener: LanMouseListener,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
    /// this device's monitor layout, needed to know where the edges are.
    /// Shared, because monitors come and go under a running daemon.
    screen: SharedLayout,
    /// estimated cursor position per peer currently driving this device, so the
    /// pointer can be handed back without an input-capture session of our own.
    /// See [`crate::cursor_track`].
    cursors: HashMap<SocketAddr, CursorTracker>,
}

impl ListenTask {
    async fn run(mut self) {
        // matches the 1s per-peer timeout enforced below: a longer tick would
        // delay noticing a peer that vanished (lid closed) by up to a tick.
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        let mut last_response = HashMap::new();
        /// rate limit for [`EmulationEvent::Activity`]
        const ACTIVITY_INTERVAL: Duration = Duration::from_secs(1);
        let mut activity_sent: Option<Instant> = None;
        let mut rejected_connections = HashMap::new();
        let mut clipboard = text_transfer::ClipboardReassembler::default();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        last_response.insert(addr, Instant::now());
                        match event {
                            ProtoEvent::Enter(pos, frac) => {
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    log::info!("releasing capture: {addr} entered this device");
                                    self.event_tx.send(EmulationEvent::ReleaseNotify).expect("channel closed");
                                    self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                    // place the cursor at the crossing point
                                    let layout = self.screen.get();
                                    let (x_frac, y_frac) = match layout.as_ref() {
                                        Some(layout) => layout.enter_fractions(pos, frac),
                                        // no layout: the backend places the cursor
                                        // itself if it can (macOS queries the
                                        // display), so still aim at the edge
                                        None => edge_fractions(pos, frac),
                                    };
                                    self.emulation_proxy.warp(addr, x_frac, y_frac);
                                    // ... and start tracking it from there, so this
                                    // peer can be released again even if we have no
                                    // capture session of our own
                                    if let Some(layout) = layout.as_ref() {
                                        self.cursors.insert(
                                            addr,
                                            CursorTracker::new(
                                                layout.size(),
                                                pos,
                                                x_frac,
                                                y_frac,
                                            ),
                                        );
                                    }
                                    self.event_tx.send(EmulationEvent::Entered{addr, pos: to_ipc_pos(pos), fingerprint}).expect("channel closed");
                                }
                            }
                            ProtoEvent::Leave(_) => {
                                self.cursors.remove(&addr);
                                self.emulation_proxy.remove(addr);
                                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                self.event_tx.send(EmulationEvent::Left { addr }).expect("channel closed");
                            }
                            ProtoEvent::Input(event) => {
                                if self.track_cursor(addr, &event) {
                                    log::info!("releasing {addr}: cursor left this device");
                                    self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                                    // we asked the peer to take the cursor back, so
                                    // stop counting it as driving us right away —
                                    // its `Leave` may never arrive (it can be lost,
                                    // see `capture.rs`).
                                    self.event_tx.send(EmulationEvent::Left { addr }).expect("channel closed");
                                }
                                if activity_sent.is_none_or(|i| i.elapsed() >= ACTIVITY_INTERVAL) {
                                    activity_sent = Some(Instant::now());
                                    self.event_tx.send(EmulationEvent::Activity).expect("channel closed");
                                }
                                self.emulation_proxy.consume(event, addr);
                            }
                            ProtoEvent::Ping => self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.emulation_active.get())).await,
                            // Peer's version handshake. Echo our own
                            // commit back so the peer's connect-side
                            // receive_loop populates its `peer_commit`,
                            // AND publish a PeerHello upward so our
                            // service can populate ours from the listen
                            // side too — the connect side is the primary
                            // path, but if the outbound direction is
                            // broken (one-way setup, NAT, peer's TCP
                            // listener down) the version display would
                            // otherwise silently say "unknown" while
                            // the peer is in fact happily talking to us.
                            ProtoEvent::Hello { commit } => {
                                self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() }).await;
                                self.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            // portal-free text transfer: a peer pushed text to
                            // us (via its tray). Write it to the inbox file the
                            // local tray reads — never touch the OS clipboard
                            // here (that portal path crashed input, see §10).
                            ProtoEvent::ClipboardText(text) => text_transfer::write_inbox(&text),
                            // chunked text transfer: reassemble fragments, then
                            // write_inbox once complete (never touch the OS
                            // clipboard here — that portal path crashed input).
                            ProtoEvent::ClipboardChunk { id, index, total, data } => {
                                clipboard.feed(id, index, total, data);
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, fingerprint }) => {
                        self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).expect("channel closed");
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }).expect("channel closed");
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    self.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr) => {
                        // our own capture got there first — don't also ask via
                        // the tracked-cursor path
                        if let Some(cursor) = self.cursors.get_mut(&addr) {
                            cursor.mark_released();
                        }
                        self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                        // as above: our own capture took the cursor back, so the
                        // peer is no longer driving us whether or not its `Leave`
                        // makes it here.
                        self.event_tx.send(EmulationEvent::Left { addr }).expect("channel closed");
                    }
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    last_response.retain(|&addr,instant| {
                        if instant.elapsed() > Duration::from_secs(1) {
                            log::warn!("releasing keys: {addr} not responding!");
                            self.cursors.remove(&addr);
                            self.emulation_proxy.remove(addr);
                            self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                            false
                        } else {
                            true
                        }
                    });
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }

    /// Fold a peer's input event into our estimate of where it has moved this
    /// device's cursor.
    ///
    /// Returns true when the cursor has been pushed back out through the edge it
    /// entered by, meaning the peer should take the pointer back. This is the
    /// return path for a device with no capture session of its own — see
    /// [`crate::cursor_track`].
    fn track_cursor(&mut self, addr: SocketAddr, event: &Event) -> bool {
        let Event::Pointer(PointerEvent::Motion { dx, dy, .. }) = event else {
            return false;
        };
        self.cursors
            .get_mut(&addr)
            .is_some_and(|cursor| cursor.motion(*dx, *dy))
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    emulation_active: Rc<Cell<bool>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Input(Event, SocketAddr),
    Remove(SocketAddr),
    Terminate,
    Reenable,
    /// place the cursor at the crossing point on entry (normalized coords)
    Warp(SocketAddr, f32, f32),
}

impl EmulationProxy {
    fn new(backend: Option<input_emulation::Backend>, screen: input_emulation::ScreenSize) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_active = Rc::new(Cell::new(false));
        let exit_requested = Rc::new(Cell::new(false));
        let emulation_task = EmulationTask {
            backend,
            screen,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            next_id: 0,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            emulation_active,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    async fn event(&mut self) -> EmulationEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        if let EmulationEvent::EmulationEnabled = event {
            self.emulation_active.replace(true);
        }
        if let EmulationEvent::EmulationDisabled = event {
            self.emulation_active.replace(false);
        }
        event
    }

    fn consume(&self, event: Event, addr: SocketAddr) {
        // ignore events if emulation is currently disabled
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Input(event, addr))
                .expect("channel closed");
        }
    }

    fn remove(&self, addr: SocketAddr) {
        self.request_tx
            .send(ProxyRequest::Remove(addr))
            .expect("channel closed");
    }

    fn warp(&self, addr: SocketAddr, x_frac: f32, y_frac: f32) {
        // only warp while emulation is live (mirrors `consume`)
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Warp(addr, x_frac, y_frac))
                .expect("channel closed");
        }
    }

    fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .expect("channel closed");
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .expect("channel closed");
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<input_emulation::Backend>,
    /// this receiver's virtual-desktop size, for enter-point warping (libei)
    screen: input_emulation::ScreenSize,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashMap<SocketAddr, EmulationHandle>,
    next_id: EmulationHandle,
}

impl EmulationTask {
    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
            }
            if self.exit_requested.get() {
                break;
            }
            // Auto-retry after a short delay so emulation self-heals when the
            // compositor tears down an idle libei/EIS stream (GNOME does this
            // after a session sits idle), instead of staying disabled until a
            // manual `enable-emulation`. An explicit Reenable retries
            // immediately; Terminate still exits.
            loop {
                match tokio::time::timeout(Duration::from_secs(2), self.request_rx.recv()).await {
                    Err(_) => break, // idle timeout => recreate emulation
                    Ok(msg) => match msg.expect("channel closed") {
                        ProxyRequest::Reenable => break,
                        ProxyRequest::Terminate => return,
                        ProxyRequest::Input(..) => { /* emulation inactive => ignore */ }
                        ProxyRequest::Remove(..) => { /* emulation inactive => ignore */ }
                        ProxyRequest::Warp(..) => { /* emulation inactive => ignore */ }
                    },
                }
            }
        }
    }

    /// look up the emulation handle for a peer, creating it on first use
    async fn handle_for(
        &mut self,
        emulation: &mut InputEmulation,
        addr: SocketAddr,
    ) -> EmulationHandle {
        match self.handles.get(&addr) {
            Some(&handle) => handle,
            None => {
                let handle = self.next_id;
                self.next_id += 1;
                emulation.create(handle).await;
                self.handles.insert(addr, handle);
                handle
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend, self.screen.clone()) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled,
            EmulationEvent::EmulationDisabled,
        );

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        let res = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in self.handles.values() {
            tokio::select! {
                _ = emulation.create(*handle) => {},
                _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    ProxyRequest::Input(event, addr) => {
                        let handle = self.handle_for(emulation, addr).await;
                        emulation.consume(event, handle).await?;
                    },
                    ProxyRequest::Warp(addr, x_frac, y_frac) => {
                        let handle = self.handle_for(emulation, addr).await;
                        emulation.enter(handle, x_frac, y_frac).await;
                    }
                    ProxyRequest::Remove(addr) => {
                        if let Some(handle) = self.handles.remove(&addr) {
                            emulation.destroy(handle).await;
                        }
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable => continue,
                },
            }
        }
    }
}

fn to_ipc_pos(pos: Position) -> lan_mouse_ipc::Position {
    match pos {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

/// Map an edge (the `Enter` position, i.e. which edge of THIS device the cursor
/// enters from) plus the along-edge fraction to normalized screen coordinates
/// (0.0–1.0) for the enter-point warp.
///
/// Used when this device has no known monitor layout, and so nothing better to
/// say than "somewhere along that edge". With a layout,
/// [`ScreenLayout::enter_fractions`] places the cursor on the monitor that
/// actually touches the edge.
fn edge_fractions(pos: Position, frac: f32) -> (f32, f32) {
    let frac = frac.clamp(0.0, 1.0);
    match pos {
        Position::Left => (0.0, frac),
        Position::Right => (1.0, frac),
        Position::Top => (frac, 0.0),
        Position::Bottom => (frac, 1.0),
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await.expect("channel closed") {
            ProxyRequest::Terminate => return,
            ProxyRequest::Input(_, _) => continue,
            ProxyRequest::Remove(_) => continue,
            ProxyRequest::Reenable => continue,
            ProxyRequest::Warp(..) => continue,
        }
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}
