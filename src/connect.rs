use crate::client::ClientManager;
use crate::config::local_commit;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_CHUNK_BYTES, MAX_MESSAGE_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn connect(
    addr: SocketAddr,
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, LanMouseConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(e) => Err((addr, e.into())),
        }
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone()));
    }
    loop {
        match joinset.join_next().await {
            None => return Err(LanMouseConnectionError::NotConnected),
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`")
                }
            },
        };
    }
}

/// The send/connect half of a [`LanMouseConnection`]. Holds only clone-able
/// (`Rc`/`Clone`) state, so it can be handed to other tasks (e.g. the service's
/// on-demand text transfer) without moving the whole connection or its
/// receiver. All the outbound logic lives here; [`LanMouseConnection`] just
/// adds the single-consumer receive half on top.
#[derive(Clone)]
pub(crate) struct ConnectionSender {
    cert: Certificate,
    client_manager: ClientManager,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    /// per-transfer id for chunked text sends, so the receiver can group a
    /// transfer's fragments and not mix two concurrent sends
    next_text_id: Rc<Cell<u16>>,
}

impl ConnectionSender {
    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let buf = event.encode();
        if let Some(addr) = self.client_manager.active_addr(handle) {
            let conn = {
                let conns = self.conns.lock().await;
                conns.get(&addr).cloned()
            };
            if let Some(conn) = conn {
                if !self.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match conn.send(&buf).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        disconnect(&self.client_manager, handle, addr, &self.conns).await;
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        // check if we are already trying to connect
        let mut connecting = self.connecting.lock().await;
        if !connecting.contains(&handle) {
            connecting.insert(handle);
            // connect in the background
            spawn_local(connect_to_handle(
                self.client_manager.clone(),
                self.cert.clone(),
                handle,
                self.conns.clone(),
                self.connecting.clone(),
                self.recv_tx.clone(),
                self.ping_response.clone(),
            ));
        }
        Err(LanMouseConnectionError::NotConnected)
    }

    /// Push a blob of plain text to every active client. Used by the tray's
    /// text-transfer button via the frontend IPC. Because the outbound link is
    /// lazy (established on the first edge crossing), the first `send` to an
    /// idle peer returns `NotConnected` while a background connect spins up —
    /// so retry briefly to let it come up. Runs off the capture loop, so a slow
    /// connect never stalls input.
    pub(crate) async fn send_text_to_all(&self, text: String) {
        // Split into chunks small enough to never IP-fragment; the receiver
        // reassembles by transfer id. Empty text still sends one empty chunk so
        // "clear clipboard" propagates. `total` is a u16 (chunk count fits for
        // any realistic clipboard).
        let bytes = text.as_bytes();
        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(MAX_CHUNK_BYTES).collect()
        };
        let total = chunks.len() as u16;
        let id = self.next_text_id.get();
        self.next_text_id.set(id.wrapping_add(1));

        for handle in self.client_manager.active_clients() {
            let mut sent_bytes = 0usize;
            let mut ok = true;
            'chunks: for (index, chunk) in chunks.iter().enumerate() {
                let event = ProtoEvent::ClipboardChunk {
                    id,
                    index: index as u16,
                    total,
                    data: chunk.to_vec(),
                };
                // the first chunk may need to wait for the lazy connect to come
                // up; later chunks should go straight through.
                for attempt in 0..25 {
                    match self.send(event.clone(), handle).await {
                        Ok(()) => {
                            sent_bytes += chunk.len();
                            continue 'chunks;
                        }
                        Err(LanMouseConnectionError::NotConnected)
                        | Err(LanMouseConnectionError::TargetEmulationDisabled) => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        Err(e) => {
                            log::warn!("send-text chunk to client {handle} failed: {e}");
                            ok = false;
                            break 'chunks;
                        }
                    }
                    if attempt == 24 {
                        ok = false;
                        break 'chunks;
                    }
                }
            }
            if ok {
                log::info!("sent {sent_bytes} bytes of text ({total} chunks) to client {handle}");
            } else {
                log::warn!(
                    "send-text to client {handle} incomplete ({sent_bytes} bytes before failure)"
                );
            }
        }
    }
}

pub(crate) struct LanMouseConnection {
    sender: ConnectionSender,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
}

impl LanMouseConnection {
    pub(crate) fn new(cert: Certificate, client_manager: ClientManager) -> Self {
        let (recv_tx, recv_rx) = channel();
        let sender = ConnectionSender {
            cert,
            client_manager,
            conns: Default::default(),
            connecting: Default::default(),
            recv_tx,
            ping_response: Default::default(),
            next_text_id: Default::default(),
        };
        Self { sender, recv_rx }
    }

    /// A clone-able handle to the send/connect half, safe to move into other
    /// tasks (the receive half stays here).
    pub(crate) fn sender(&self) -> ConnectionSender {
        self.sender.clone()
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        self.sender.send(event, handle).await
    }
}

async fn connect_to_handle(
    client_manager: ClientManager,
    cert: Certificate,
    handle: ClientHandle,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
) -> Result<(), LanMouseConnectionError> {
    log::info!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        conns.lock().await.insert(addr, conn.clone());
        connecting.lock().await.remove(&handle);

        // Best-effort version handshake. Send our commit hash once
        // immediately after the DTLS handshake; the listen side
        // mirrors a Hello back so the receive loop can populate
        // `peer_commit`. Old peers will silently skip this event
        // per the forward-compat handler in [`receive_loop`].
        let buf = ProtoEvent::Hello {
            commit: local_commit(),
        }
        .encode();
        if let Err(e) = conn.send(&buf).await {
            log::debug!("hello send to {addr} failed: {e}");
        }

        // poll connection for active
        spawn_local(ping_pong(addr, conn.clone(), ping_response.clone()));

        // receiver
        spawn_local(receive_loop(
            client_manager,
            handle,
            addr,
            conn,
            conns,
            tx,
            ping_response.clone(),
        ));
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

async fn ping_pong(
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
) {
    loop {
        let buf = ProtoEvent::Ping.encode();

        // send 4 pings, at least one must be answered
        for _ in 0..4 {
            if let Err(e) = conn.send(&buf).await {
                log::warn!("{addr}: send error `{e}`, closing connection");
                let _ = conn.close().await;
                break;
            }
            log::trace!("PING >->->->->- {addr}");

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !ping_response.borrow_mut().remove(&addr) {
            log::warn!("{addr} did not respond, closing connection");
            let _ = conn.close().await;
            return;
        }
    }
}

async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
) {
    let mut buf = [0u8; MAX_MESSAGE_SIZE];
    while let Ok(n) = conn.recv(&mut buf).await {
        match ProtoEvent::decode(&buf[..n]) {
            Ok(event) => {
                log::trace!("{addr} <==<==<== {event}");
                match event {
                    ProtoEvent::Pong(b) => {
                        client_manager.set_active_addr(handle, Some(addr));
                        client_manager.set_alive(handle, b);
                        ping_response.borrow_mut().insert(addr);
                    }
                    ProtoEvent::Hello { commit } => {
                        client_manager.set_peer_commit(handle, Some(commit));
                    }
                    event => tx.send((handle, event)).expect("channel closed"),
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    disconnect(&client_manager, handle, addr, &conns).await;
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conns: &Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>,
) {
    log::warn!("client ({handle}) @ {addr} connection closed");
    conns.lock().await.remove(&addr);
    client_manager.set_active_addr(handle, None);
    client_manager.set_peer_commit(handle, None);
    let active: Vec<SocketAddr> = conns.lock().await.keys().copied().collect();
    log::info!("active connections: {active:?}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto;
    use crate::listen::{LanMouseListener, ListenEvent};
    use futures::StreamExt;
    use input_event::{Event, PointerEvent};
    use std::collections::HashMap;
    use std::sync::RwLock;

    // These exercise the real DTLS stack over loopback (no hardware). The
    // listener uses spawn_local, so everything runs inside a LocalSet.
    async fn in_local_set<F: std::future::Future>(fut: F) -> F::Output {
        tokio::task::LocalSet::new().run_until(fut).await
    }

    /// A captured event, sent by an authorized peer, must survive DTLS +
    /// fingerprint auth and arrive decoded at the listener.
    #[tokio::test]
    async fn authorized_event_survives_dtls_and_auth() {
        in_local_set(async {
            let server_cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
            let client_cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
            let client_fp = crypto::certificate_fingerprint(&client_cert);

            let mut authorized = HashMap::new();
            authorized.insert(client_fp.clone(), "test-client".to_owned());
            let authorized = Arc::new(RwLock::new(authorized));

            let port = 48123u16;
            let mut listener = LanMouseListener::new(port, server_cert, authorized)
                .await
                .expect("listener");

            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let (conn, _) = super::connect(addr, client_cert)
                .await
                .map_err(|(_, e)| e)
                .expect("client connect");

            let motion = ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: 42,
                dx: 3.0,
                dy: -4.0,
            }));
            // a multibyte clipboard payload must survive the widened buffers +
            // length-prefixed slice decode over the real DTLS stack
            let clip_text = "hello clipboard 🦀 μ ß";
            let clipboard = ProtoEvent::ClipboardText(clip_text.to_owned());
            for ev in [
                ProtoEvent::Hello {
                    commit: *b"testtest",
                },
                clipboard,
                motion,
            ] {
                let buf = ev.encode();
                conn.send(&buf).await.expect("send");
            }

            let mut got_accept = false;
            let mut got_motion = false;
            let mut got_clipboard = false;
            for _ in 0..16 {
                match tokio::time::timeout(Duration::from_secs(3), listener.next()).await {
                    Ok(Some(ListenEvent::Accept { fingerprint, .. })) => {
                        assert_eq!(fingerprint, client_fp);
                        got_accept = true;
                    }
                    Ok(Some(ListenEvent::Msg {
                        event: ProtoEvent::ClipboardText(s),
                        ..
                    })) => {
                        assert_eq!(s, clip_text);
                        got_clipboard = true;
                    }
                    Ok(Some(ListenEvent::Msg {
                        event: ProtoEvent::Input(e),
                        ..
                    })) => {
                        assert_eq!(
                            e,
                            Event::Pointer(PointerEvent::Motion {
                                time: 42,
                                dx: 3.0,
                                dy: -4.0
                            })
                        );
                        got_motion = true;
                    }
                    Ok(Some(_)) => continue, // Accept already handled / Hello msg
                    Ok(None) => break,
                    Err(_) => break, // timed out
                }
                if got_motion && got_clipboard {
                    break;
                }
            }
            listener.terminate().await;
            assert!(got_accept, "listener should accept the authorized client");
            assert!(
                got_motion,
                "the motion event should survive the wire + auth"
            );
            assert!(
                got_clipboard,
                "the clipboard text should survive the wire + auth"
            );
        })
        .await;
    }

    /// A peer whose fingerprint isn't in the allow-list must be rejected, and
    /// the listener must surface the rejected fingerprint.
    #[tokio::test]
    async fn unauthorized_client_is_rejected() {
        in_local_set(async {
            let server_cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
            let client_cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
            let client_fp = crypto::certificate_fingerprint(&client_cert);

            // empty allow-list => this client is not authorized
            let authorized = Arc::new(RwLock::new(HashMap::new()));

            let port = 48124u16;
            let mut listener = LanMouseListener::new(port, server_cert, authorized)
                .await
                .expect("listener");

            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            // the handshake is expected to fail (server rejects the cert)
            let _ = super::connect(addr, client_cert).await;

            let mut rejected = None;
            for _ in 0..12 {
                match tokio::time::timeout(Duration::from_secs(3), listener.next()).await {
                    Ok(Some(ListenEvent::Rejected { fingerprint })) => {
                        rejected = Some(fingerprint);
                        break;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            listener.terminate().await;
            assert_eq!(
                rejected.as_deref(),
                Some(client_fp.as_str()),
                "an unauthorized fingerprint should be reported as Rejected"
            );
        })
        .await;
    }
}
