use crate::{
    capture::{Capture, CaptureType, ICaptureEvent},
    client::ClientManager,
    config::{Config, ConfigClient},
    connect::{ConnectionSender, LanMouseConnection},
    crypto,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent},
    idle_inhibit::ScreenSaverInhibitor,
    listen::{LanMouseListener, ListenerCreationError},
    screen_layout::{self, ScreenLayout, SharedLayout},
};
use futures::StreamExt;
use lan_mouse_ipc::{
    AsyncFrontendListener, ClientHandle, FrontendEvent, FrontendRequest, IpcError,
    IpcListenerCreationError, Position, Status,
};
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{process::Command, signal, sync::Notify, time::Instant};

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

/// how often to test the `idle_exit_secs` condition
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// The `idle_exit_secs` decision, factored out of [`Service::should_idle_exit`]
/// so it can be tested without standing up a whole service.
///
/// `timeout` of `None` means the feature is off — it has to be opt-in, or a
/// machine that is only ever a *sender* (the Mac) would shut itself down while
/// its user was working locally.
fn idle_exit_due(
    timeout: Option<Duration>,
    has_drivers: bool,
    idle_for: Duration,
    capture_status: Status,
) -> bool {
    let Some(timeout) = timeout else {
        return false;
    };
    if has_drivers || idle_for < timeout {
        return false;
    }
    // GNOME's input-capture grant cannot be persisted, so exiting while capture
    // is armed would silently throw away a grant that costs a dialog to get
    // back — the user asked for capture, so they are still using this machine.
    if capture_status == Status::Enabled {
        log::debug!("idle, but input capture is armed => staying up");
        return false;
    }
    true
}

/// The `disconnect_exit_secs` decision, factored out of
/// [`Service::should_idle_exit`] for the same reason as [`idle_exit_due`].
///
/// Distinct from the idle decision above: this one asks whether any peer is
/// *connected* at all, not whether one has recently driven us. A peer sitting
/// idle with its lid open keeps its link up (see `ping_pong` in
/// `src/connect.rs`), so it can cross at any moment and we must stay ready.
fn disconnect_exit_due(
    timeout: Option<Duration>,
    any_peer_connected: bool,
    absent_for: Option<Duration>,
    capture_status: Status,
) -> bool {
    let Some(timeout) = timeout else {
        return false;
    };
    if any_peer_connected {
        return false;
    }
    let Some(absent_for) = absent_for else {
        return false;
    };
    if absent_for < timeout {
        return false;
    }
    // same reasoning as in `idle_exit_due`
    if capture_status == Status::Enabled {
        log::debug!("no peers, but input capture is armed => staying up");
        return false;
    }
    true
}

/// Which peers currently have a live connection to this device, and — once none
/// do — since when.
///
/// Presence, not activity: it gates both the `disconnect_exit_secs` shutdown and
/// the screensaver inhibitor, so the display can blank while nothing is attached
/// but never while a peer could cross at any moment.
///
/// The inbound half is event-driven, the outbound half polled (there is no
/// upward event for `client_manager`'s connection state), so a change on that
/// side is only seen on the next [`IDLE_CHECK_INTERVAL`] tick.
///
/// Caveat on the inbound half: `Disconnected` comes from the 1s peer watchdog in
/// `src/emulation.rs`, which only reaps peers that have sent at least one
/// message. A peer that completes the DTLS handshake and then stays mute would
/// look present forever. In practice the `Hello` sent right after the handshake
/// (`src/connect.rs`) means every real peer is tracked.
#[derive(Debug)]
struct PeerPresence {
    /// peers with a live inbound connection
    connected: HashSet<SocketAddr>,
    /// whether any configured client has a live *outbound* connection
    outbound: bool,
    /// when the last peer went away; `None` while any peer is present
    absent_since: Option<Instant>,
}

impl Default for PeerPresence {
    fn default() -> Self {
        Self {
            connected: Default::default(),
            outbound: false,
            // a daemon that never sees a peer should exit too, so start the
            // clock immediately rather than waiting for a first disconnect
            absent_since: Some(Instant::now()),
        }
    }
}

impl PeerPresence {
    /// register an inbound connection; returns whether overall presence changed
    fn connect(&mut self, addr: SocketAddr) -> bool {
        self.connected.insert(addr);
        self.sync()
    }

    /// drop an inbound connection; returns whether overall presence changed
    fn disconnect(&mut self, addr: SocketAddr) -> bool {
        self.connected.remove(&addr);
        self.sync()
    }

    /// update the polled outbound half; returns whether overall presence changed
    fn set_outbound(&mut self, outbound: bool) -> bool {
        self.outbound = outbound;
        self.sync()
    }

    fn any(&self) -> bool {
        self.outbound || !self.connected.is_empty()
    }

    /// how long we have been without any peer, or `None` if one is connected
    fn absent_for(&self) -> Option<Duration> {
        self.absent_since.map(|since| since.elapsed())
    }

    /// start or cancel the absence clock to match presence.
    /// Returns true only on a real edge, so callers don't churn the inhibitor
    /// when one of several peers comes or goes.
    fn sync(&mut self) -> bool {
        match (self.any(), self.absent_since.is_some()) {
            (true, true) => {
                self.absent_since = None;
                true
            }
            (false, false) => {
                self.absent_since = Some(Instant::now());
                true
            }
            _ => false,
        }
    }
}

pub struct Service {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// clone-able send half of the peer connection, for on-demand text transfer
    conn_sender: ConnectionSender,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    /// screensaver/idle inhibitor, held while emulation is up *and* a peer is
    /// connected, so the desktop doesn't idle → lock → tear down the libei
    /// stream under a peer that could cross at any moment. No-op off the libei
    /// receiver build. See [`Service::update_inhibitor`].
    idle_inhibitor: Option<ScreenSaverInhibitor>,
    /// which peers are connected, and since when they are not. Gates the
    /// `disconnect_exit_secs` shutdown and the inhibitor above.
    peers: PeerPresence,
    /// peers currently driving this device, i.e. between `Entered` and
    /// `Left`/`Disconnected`. Gates the idle exit below.
    driving_peers: HashSet<SocketAddr>,
    /// last time a peer drove this device (input, or an enter/leave handoff),
    /// for [`Service::should_idle_exit`].
    last_activity: Instant,
}

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
}

/// This device's monitor layout, for the receiver half.
///
/// `screen_width` / `screen_height` win if set — a hand-written override for a
/// compositor we can't ask — otherwise the compositor is asked. `None` means
/// this device doesn't know where its edges are, and so neither warps the
/// cursor on entry nor tracks it (see [`crate::cursor_track`]).
async fn screen_layout(config: &Config) -> Option<ScreenLayout> {
    let layout = match config.screen() {
        Some((w, h)) => Some(ScreenLayout::single(w, h)),
        None => screen_layout::detect().await,
    };
    match &layout {
        Some(layout) => log::info!("screen layout: {layout}"),
        None => log::info!("screen layout unknown: entry warp and cursor tracking are off"),
    }
    layout
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // listener + connection
        let listener =
            LanMouseListener::new(config.port(), cert.clone(), authorized_keys.clone()).await?;
        let conn = LanMouseConnection::new(cert.clone(), client_manager.clone());
        // clone the send half before `conn` moves into the capture task, so the
        // service can push text to peers on demand (tray "send text").
        let conn_sender = conn.sender();

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture = Capture::new(
            capture_backend,
            conn,
            config.release_bind(),
            config.capture_on_startup(),
        );
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        // the layout is shared and kept current: a monitor asleep at startup
        // is missing from the compositor's answer, and a stale layout puts the
        // release edge in the middle of the desktop
        let screen = SharedLayout::new(screen_layout(&config).await);
        screen_layout::watch(screen.clone());
        let emulation = Emulation::new(emulation_backend, listener, screen);

        // create dns resolver
        let resolver = DnsResolver::new()?;

        let port = config.port();
        let service = Self {
            config,
            capture,
            emulation,
            conn_sender,
            frontend_listener,
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            idle_inhibitor: None,
            peers: Default::default(),
            driving_peers: Default::default(),
            last_activity: Instant::now(),
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        let mut idle_check = tokio::time::interval(IDLE_CHECK_INTERVAL);

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event).await,
                event = self.capture.event() => self.handle_capture_event(event),
                event = self.resolver.event() => self.handle_resolver_event(event),
                _ = self.config.changed() => self.handle_config_change(),
                _ = idle_check.tick() => if self.idle_check().await { break },
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
            }
        }

        log::info!("terminating service ...");
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        if let Some(inhibitor) = self.idle_inhibitor.take() {
            inhibitor.release().await;
        }
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.update_pos(handle, pos);
                self.save_config();
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook)
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::SendText(text) => {
                // Portal-free text transfer: push to peers off the main loop
                // (the connect is lazy and may need to spin up), so a slow /
                // absent peer never stalls the service.
                let sender = self.conn_sender.clone();
                tokio::task::spawn_local(async move { sender.send_text_to_all(text).await });
            }
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: s.active,
                enter_hook: c.cmd,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        let authorized_keys = self.config.authorized_fingerprints();
        self.authorized_keys
            .write()
            .unwrap()
            .clone_from(&authorized_keys);
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    async fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                self.driving_peers.insert(addr);
                self.last_activity = Instant::now();
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint);
                }
            }
            EmulationEvent::Disconnected { addr } => {
                if self.peers.disconnect(addr) {
                    log::info!("last peer disconnected");
                    self.update_inhibitor().await;
                }
                self.peer_stopped_driving(addr);
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            // the peer handed the cursor back but stays connected: only the idle
            // bookkeeping changes. Deliberately *not* `remove_incoming` — the
            // enter-only capture barrier belongs to the connection, not to a
            // single crossing.
            EmulationEvent::Left { addr } => self.peer_stopped_driving(addr),
            EmulationEvent::Activity => self.last_activity = Instant::now(),
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    self.port = port;
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
                self.update_inhibitor().await;
            }
            EmulationEvent::ReleaseNotify => self.capture.release(),
            EmulationEvent::Connected { addr, fingerprint } => {
                if self.peers.connect(addr) {
                    log::info!("a peer is connected again => cancelling the shutdown timer");
                    self.update_inhibitor().await;
                }
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit. Skip if we don't have an
                // outgoing client configured for this peer (incoming-
                // only setup) — there's nowhere to display the version
                // in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.broadcast_client(handle);
                }
            }
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.spawn_hook_command(handle);
            }
        }
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                if let Err(e) = &ips {
                    log::warn!("could not resolve {hostname}: {e}");
                }
                let ips = ips.unwrap_or_default();
                self.client_manager.set_dns_ips(handle, ips);
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
            },
        );
    }

    fn update_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let incoming = self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
            .expect("no such client");
        let mut changed = false;
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    /// a peer stopped driving this device (handed the cursor back, or vanished)
    fn peer_stopped_driving(&mut self, addr: SocketAddr) {
        self.driving_peers.remove(&addr);
        self.last_activity = Instant::now();
    }

    /// The periodic housekeeping tick: reconcile the polled half of
    /// [`PeerPresence`], then decide whether to shut down.
    async fn idle_check(&mut self) -> bool {
        // The outbound side has no upward event, so poll it here. Only reached
        // once per tick, so this is the coarse half of presence tracking.
        let outbound = self
            .client_manager
            .active_clients()
            .into_iter()
            .any(|handle| self.client_manager.active_addr(handle).is_some());
        if self.peers.set_outbound(outbound) {
            self.update_inhibitor().await;
        }
        self.should_idle_exit()
    }

    /// whether to shut the daemon down for lack of use.
    ///
    /// Running at all is not free on the receiver: we keep a libei stream
    /// attached and — while a peer is connected — hold a screensaver inhibitor,
    /// so the desktop can never idle → lock. Exiting hands all of that back to
    /// the compositor.
    ///
    /// Two independent reasons, either of which is enough: nothing has driven
    /// this device for `idle_exit_secs`, or nothing has even been *connected*
    /// for `disconnect_exit_secs`.
    fn should_idle_exit(&self) -> bool {
        let idle_timeout = self.config.idle_exit_timeout();
        if idle_exit_due(
            idle_timeout,
            !self.driving_peers.is_empty(),
            self.last_activity.elapsed(),
            self.capture_status,
        ) {
            log::info!("no remote input for {idle_timeout:?} => exiting");
            return true;
        }
        let disconnect_timeout = self.config.disconnect_exit_timeout();
        if disconnect_exit_due(
            disconnect_timeout,
            self.peers.any(),
            self.peers.absent_for(),
            self.capture_status,
        ) {
            log::info!("no peer connected for {disconnect_timeout:?} => exiting");
            return true;
        }
        false
    }

    /// Hold a screensaver/idle inhibitor while emulation is up and a peer is
    /// connected, so the desktop can't idle → lock → tear down the libei stream
    /// under a peer that may cross at any moment (the "black hole").
    ///
    /// Scoped to peer *presence*, not to the daemon's lifetime: a daemon with
    /// nothing attached — including the `disconnect_exit_secs` grace period
    /// before it shuts itself down — must not keep the display awake.
    ///
    /// Deliberately not released on `EmulationDisabled`: emulation flaps
    /// enabled/disabled through the self-heal loop, and releasing on every
    /// disable would reopen the idle gap this exists to close. Released again on
    /// daemon shutdown. No-op off the libei build.
    async fn update_inhibitor(&mut self) {
        if self.peers.any() {
            if self.idle_inhibitor.is_none() && self.emulation_status == Status::Enabled {
                self.idle_inhibitor = ScreenSaverInhibitor::acquire().await;
            }
        } else if let Some(inhibitor) = self.idle_inhibitor.take() {
            log::info!("no peers connected => releasing the screensaver inhibitor");
            inhibitor.release().await;
        }
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn remove_authorized_key(&mut self, fp: String) {
        self.authorized_keys.write().expect("lock").remove(&fp);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");
        }
    }

    fn change_port(&mut self, port: u16) {
        if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    fn spawn_hook_command(&self, handle: ClientHandle) {
        let Some(cmd) = self.client_manager.get_enter_cmd(handle) else {
            return;
        };
        tokio::task::spawn_local(async move {
            log::info!("spawning command!");
            let mut child = match Command::new("sh").arg("-c").arg(cmd.as_str()).spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute cmd: {e}");
                    return;
                }
            };
            match child.wait().await {
                Ok(s) => {
                    if s.success() {
                        log::info!("{cmd} exited successfully");
                    } else {
                        log::warn!("{cmd} exited with {s}");
                    }
                }
                Err(e) => log::warn!("{cmd}: {e}"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(600);

    /// Absent `idle_exit_secs` must keep the daemon up forever, however idle —
    /// the sending machine (a laptop in front of its user) runs the same binary.
    #[test]
    fn without_a_timeout_the_daemon_never_exits() {
        assert!(!idle_exit_due(
            None,
            false,
            Duration::from_secs(86400),
            Status::Disabled
        ));
    }

    /// The point of the feature: nothing has driven this machine for long enough,
    /// so hand the session back to the compositor.
    #[test]
    fn exits_once_idle_past_the_timeout() {
        assert!(idle_exit_due(
            Some(TIMEOUT),
            false,
            TIMEOUT,
            Status::Disabled
        ));
    }

    /// A peer mid-crossing must never be cut off, even if it has sat still long
    /// enough to look idle — the cursor is on this machine.
    #[test]
    fn a_peer_driving_us_keeps_the_daemon_up() {
        assert!(!idle_exit_due(
            Some(TIMEOUT),
            true,
            TIMEOUT * 2,
            Status::Disabled
        ));
    }

    #[test]
    fn does_not_exit_before_the_timeout() {
        assert!(!idle_exit_due(
            Some(TIMEOUT),
            false,
            TIMEOUT - Duration::from_secs(1),
            Status::Disabled
        ));
    }

    /// Armed capture means the user asked for a portal grant that cannot be
    /// persisted; exiting would silently throw it away.
    #[test]
    fn armed_capture_keeps_the_daemon_up() {
        assert!(!idle_exit_due(
            Some(TIMEOUT),
            false,
            TIMEOUT * 2,
            Status::Enabled
        ));
    }

    /// As for `idle_exit_secs`: without the key the daemon never exits, so the
    /// Mac side (which is nobody's receiver) is unaffected by default.
    #[test]
    fn without_a_disconnect_timeout_the_daemon_never_exits() {
        assert!(!disconnect_exit_due(
            None,
            false,
            Some(Duration::from_secs(86400)),
            Status::Disabled
        ));
    }

    /// The point of the feature: the peer went away and stayed away, so hand the
    /// screensaver and the libei session back to the compositor.
    #[test]
    fn exits_once_no_peer_has_been_connected_past_the_timeout() {
        assert!(disconnect_exit_due(
            Some(TIMEOUT),
            false,
            Some(TIMEOUT),
            Status::Disabled
        ));
    }

    /// A connected peer can cross at any moment, however long it has sat idle —
    /// this is the whole difference from the activity-based decision.
    #[test]
    fn a_connected_peer_keeps_the_daemon_up() {
        assert!(!disconnect_exit_due(
            Some(TIMEOUT),
            true,
            None,
            Status::Disabled
        ));
    }

    #[test]
    fn does_not_exit_before_the_disconnect_timeout() {
        assert!(!disconnect_exit_due(
            Some(TIMEOUT),
            false,
            Some(TIMEOUT - Duration::from_secs(1)),
            Status::Disabled
        ));
    }

    #[test]
    fn armed_capture_keeps_the_daemon_up_without_peers_too() {
        assert!(!disconnect_exit_due(
            Some(TIMEOUT),
            false,
            Some(TIMEOUT * 2),
            Status::Enabled
        ));
    }

    fn addr(n: u16) -> SocketAddr {
        format!("127.0.0.1:{n}").parse().unwrap()
    }

    /// A fresh daemon has never seen a peer, so the clock is already running —
    /// otherwise a receiver nobody ever connects to would stay up forever,
    /// holding the session open for nothing.
    #[test]
    fn the_clock_runs_before_the_first_peer() {
        let presence = PeerPresence::default();
        assert!(!presence.any());
        assert!(presence.absent_for().is_some());
    }

    /// Disconnect starts the timer, reconnect cancels it — and both are reported
    /// as edges, so the caller knows to move the inhibitor.
    #[test]
    fn the_last_disconnect_starts_the_clock_and_a_reconnect_cancels_it() {
        let mut presence = PeerPresence::default();

        assert!(presence.connect(addr(1)), "arrival is an edge");
        assert!(presence.any());
        assert!(
            presence.absent_for().is_none(),
            "the clock must not run while a peer is connected"
        );

        assert!(presence.disconnect(addr(1)), "departure is an edge");
        assert!(!presence.any());
        assert!(presence.absent_for().is_some(), "the clock must be running");

        assert!(presence.connect(addr(1)), "the return is an edge");
        assert!(
            presence.absent_for().is_none(),
            "reconnecting must cancel the shutdown timer"
        );
    }

    /// One of several peers leaving is not the last one leaving: the clock stays
    /// stopped and the inhibitor must not be churned.
    #[test]
    fn one_of_two_peers_leaving_does_not_start_the_clock() {
        let mut presence = PeerPresence::default();
        assert!(presence.connect(addr(1)));
        assert!(
            !presence.connect(addr(2)),
            "a second peer arriving is not an edge"
        );

        assert!(
            !presence.disconnect(addr(1)),
            "one of two leaving is not an edge"
        );
        assert!(presence.any());
        assert!(presence.absent_for().is_none());

        assert!(presence.disconnect(addr(2)), "the last one leaving is");
        assert!(presence.absent_for().is_some());
    }

    /// The polled outbound half counts as presence too — a machine that only
    /// ever *sends* is still talking to a peer.
    #[test]
    fn an_outbound_connection_counts_as_presence() {
        let mut presence = PeerPresence::default();
        assert!(presence.set_outbound(true));
        assert!(presence.any());
        assert!(presence.absent_for().is_none());

        // an inbound peer on top of it is not a new edge, and its departure
        // doesn't end presence while the outbound link is up
        assert!(!presence.connect(addr(1)));
        assert!(!presence.disconnect(addr(1)));
        assert!(presence.absent_for().is_none());

        assert!(presence.set_outbound(false));
        assert!(presence.absent_for().is_some());
    }
}
