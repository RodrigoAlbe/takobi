use crate::audio::{self, Audio};
use crate::client::ClientManager;
use crate::config::local_commit;
use crate::crypto;
use crate::latency::{self, RoundTrip, Silence};
use crate::listen::peer_fingerprint;
use crate::reliable::Outbox;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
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
/// not a multiple of the 2 s after which the listener interrupts an `accept`, or
/// every attempt may be the one that is interrupted
const RECONNECT_INTERVAL: Duration = Duration::from_millis(1700);

/// fingerprints of the devices we trust, with their descriptions
pub(crate) type Authorized = Arc<RwLock<HashMap<String, String>>>;

pub(crate) async fn connect(
    addr: SocketAddr,
    cert: Certificate,
    authorized: Authorized,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    if let Err(e) = latency::prioritize_socket(&conn) {
        log::warn!("could not prioritize packets to {addr}: {e}");
    }
    // Whoever answers at this address receives every keystroke, so it has to be
    // a device we authorized.
    let verify = move |certs: &[Vec<u8>], _: &[CertificateDer<'static>]| {
        let fingerprint = certs
            .first()
            .map(|c| crypto::generate_fingerprint(c))
            .ok_or(webrtc_dtls::Error::ErrInvalidCertificate)?;
        if authorized.read().expect("lock").contains_key(&fingerprint) {
            Ok(())
        } else {
            log::warn!("{addr} is not an authorized device, its fingerprint is {fingerprint}");
            Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
        }
    };
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        // certificates are self-signed, `verify` checks them instead
        insecure_skip_verify: true,
        verify_peer_certificate: Some(Arc::new(verify)),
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
    authorized: Authorized,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone(), authorized.clone()));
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

/// Several clients may share an address, e.g. to reach the same device from two
/// sides. Each has its own connection, as replies are attributed to the client
/// that owns the connection they arrive on.
type ConnectionKey = (ClientHandle, SocketAddr);
type Connections = HashMap<ConnectionKey, (Arc<dyn Conn + Send + Sync>, Rc<RefCell<Outbox>>)>;

pub(crate) struct LanMouseConnection {
    connector: Connector,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
}

#[derive(Clone)]
struct Connector {
    cert: Certificate,
    authorized: Authorized,
    client_manager: ClientManager,
    conns: Rc<Mutex<Connections>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    audio: Audio,
}

impl Connector {
    /// Connects in the background, unless that is already happening.
    async fn connect(&self, handle: ClientHandle) {
        if self.connecting.lock().await.insert(handle) {
            spawn_local(connect_to_handle(self.clone(), handle));
        }
    }

    /// Connects to all active clients, without waiting for the cursor to enter one.
    async fn stay_connected(self) {
        loop {
            for handle in self.client_manager.active_clients() {
                if self.client_manager.active_addr(handle).is_none() {
                    self.connect(handle).await;
                }
            }
            tokio::time::sleep(RECONNECT_INTERVAL).await;
        }
    }
}

impl LanMouseConnection {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        authorized: Authorized,
        audio: Audio,
    ) -> Self {
        let (tx, recv_rx) = channel();
        let connector = Connector {
            cert,
            authorized,
            client_manager,
            conns: Default::default(),
            connecting: Default::default(),
            tx,
            audio,
        };
        // sound is played no matter where the cursor is
        if connector.audio.is_enabled() {
            spawn_local(connector.clone().stay_connected());
        }
        Self { connector, recv_rx }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        let Connector {
            client_manager,
            conns,
            ..
        } = &self.connector;
        if let Some(addr) = client_manager.active_addr(handle) {
            let conn = {
                let conns = conns.lock().await;
                conns.get(&(handle, addr)).cloned()
            };
            if let Some((conn, outbox)) = conn {
                if !client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                let packet = outbox.borrow_mut().push(event, Instant::now());
                match conn.send(packet.as_deref().unwrap_or(buf)).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        disconnect(client_manager, (handle, addr), &conn, conns).await;
                        let _ = conn.close().await;
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        self.connector.connect(handle).await;
        Err(LanMouseConnectionError::NotConnected)
    }
}

async fn connect_to_handle(
    connector: Connector,
    handle: ClientHandle,
) -> Result<(), LanMouseConnectionError> {
    let Connector {
        cert,
        authorized,
        client_manager,
        conns,
        connecting,
        tx,
        audio,
    } = connector;
    log::debug!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        log::debug!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert, authorized.clone()).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        let outbox = Rc::<RefCell<Outbox>>::default();
        conns
            .lock()
            .await
            .insert((handle, addr), (conn.clone(), outbox.clone()));
        connecting.lock().await.remove(&handle);

        // Do not initiate Hello from the connect side: v0.11.0 listeners break
        // their read loop on unknown EventType::Hello, tearing down the
        // connection (#559). Instead, modern listeners send Hello on Accept and
        // `receive_loop` replies with our commit hash once it receives one.

        let fingerprint = peer_fingerprint(&conn).await.unwrap_or_default();
        let connection = Connection {
            client_manager,
            authorized,
            fingerprint,
            key: (handle, addr),
            conn,
            outbox,
            round_trip: RefCell::new(RoundTrip::new(Instant::now())),
        };
        spawn_local(async move { connection.run(&conns, tx, audio).await });
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

struct Connection {
    client_manager: ClientManager,
    authorized: Authorized,
    /// identifies the peer in `authorized`
    fingerprint: String,
    key: ConnectionKey,
    conn: Arc<dyn Conn + Send + Sync>,
    outbox: Rc<RefCell<Outbox>>,
    round_trip: RefCell<RoundTrip>,
}

/// Older peers may send shorter events than we expect. What is missing must not
/// be taken from the previous datagram.
pub(crate) fn padded(datagram: &[u8]) -> [u8; MAX_EVENT_SIZE] {
    let mut event = [0; MAX_EVENT_SIZE];
    let len = datagram.len().min(MAX_EVENT_SIZE);
    event[..len].copy_from_slice(&datagram[..len]);
    event
}

impl Connection {
    /// Uses the connection until it fails or is no longer wanted. All that uses it
    /// ends at once, or it would compete with its successor.
    async fn run(
        self,
        conns: &Mutex<Connections>,
        tx: Sender<(ClientHandle, ProtoEvent)>,
        audio: Audio,
    ) {
        tokio::select! {
            _ = self.ping_pong() => {}
            _ = self.receive_loop(tx, &audio) => {}
            _ = self.resend() => {}
            _ = audio.ask(&self.conn) => {}
        }
        disconnect(&self.client_manager, self.key, &self.conn, conns).await;
        let _ = self.conn.close().await;
    }

    /// Sends keys and buttons again that got lost.
    async fn resend(&self) {
        loop {
            tokio::time::sleep(Duration::from_millis(15)).await;
            let packet = self.outbox.borrow_mut().overdue(Instant::now());
            if let Some(packet) = packet {
                // `ping_pong` notices if the connection failed
                let _ = self.conn.send(&packet).await;
            }
        }
    }

    /// Whether the user still wants to be connected to this device.
    fn is_wanted(&self) -> bool {
        self.client_manager.is_active(self.key.0)
            && self
                .authorized
                .read()
                .expect("lock")
                .contains_key(&self.fingerprint)
    }

    async fn ping_pong(&self) {
        let (handle, addr) = self.key;
        loop {
            let (buf, len) = ProtoEvent::Ping.into();

            // ping for two seconds, at least one must be answered
            for _ in 0..20 {
                if !self.is_wanted() {
                    log::info!(
                        "client {handle} was removed, deactivated or is no longer authorized, closing connection to {addr}"
                    );
                    return;
                }
                let now = Instant::now();
                let packet = if self.round_trip.borrow_mut().ping(now) {
                    Some(buf[..len].to_vec())
                } else {
                    self.outbox.borrow_mut().heartbeat(now)
                };
                if let Some(packet) = packet {
                    if let Err(e) = self.conn.send(&packet).await {
                        log::warn!("{addr}: send error `{e}`, closing connection");
                        return;
                    }
                    log::trace!("PING >->->->->- {addr}");
                }

                tokio::time::sleep(Duration::from_millis(100)).await;
            }

            if !self.round_trip.borrow_mut().take_answered() {
                log::warn!("{addr} did not respond, closing connection");
                return;
            }
        }
    }

    async fn receive_loop(&self, tx: Sender<(ClientHandle, ProtoEvent)>, audio: &Audio) {
        let Self {
            client_manager,
            key: (handle, addr),
            conn,
            ..
        } = self;
        let (handle, addr) = (*handle, *addr);
        let mut buf = [0u8; audio::MAX_PACKET_SIZE];
        let mut silence = Silence::new();
        let mut sent_hello = false;
        while let Ok(len) = conn.recv(&mut buf).await {
            silence.end(addr);
            if audio.receive(&buf[..len], addr, conn)
                || self.outbox.borrow_mut().acknowledge(&buf[..len])
            {
                continue;
            }
            let event = padded(&buf[..len]);
            match event.try_into() {
                Ok(event) => {
                    log::trace!("{addr} <==<==<== {event}");
                    match event {
                        ProtoEvent::Pong(b) => {
                            if let Some(report) = self.round_trip.borrow_mut().pong(Instant::now())
                            {
                                log::info!("round trip to {addr}: {report}");
                            }
                            client_manager.set_active_addr(handle, Some(addr));
                            client_manager.set_alive(handle, b);
                        }
                        ProtoEvent::Hello { commit } => {
                            client_manager.set_peer_commit(handle, Some(commit));
                            if !sent_hello {
                                sent_hello = true;
                                let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Hello {
                                    commit: local_commit(),
                                }
                                .into();
                                if let Err(e) = conn.send(&buf[..len]).await {
                                    log::debug!("hello reply to {addr} failed: {e}");
                                }
                            }
                        }
                        event => {
                            if tx.send((handle, event)).is_err() {
                                return; // we are exiting
                            }
                        }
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
    }
}

/// Forgets `conn`, unless it already has a successor.
async fn disconnect(
    client_manager: &ClientManager,
    key: ConnectionKey,
    conn: &Arc<dyn Conn + Send + Sync>,
    conns: &Mutex<Connections>,
) {
    let (handle, addr) = key;
    let mut conns = conns.lock().await;
    if !conns.get(&key).is_some_and(|(c, _)| Arc::ptr_eq(c, conn)) {
        return;
    }
    log::warn!("client ({handle}) @ {addr} connection closed");
    conns.remove(&key);
    client_manager.set_active_addr(handle, None);
    client_manager.set_peer_commit(handle, None);
    log::info!("active connections: {:?}", conns.keys().collect::<Vec<_>>());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto,
        emulation::{Emulation, EmulationEvent},
        listen::{LanMouseListener, ListenEvent},
    };
    use futures::StreamExt;
    use input_event::{Event, KeyboardEvent, PointerEvent};
    use lan_mouse_proto::Position;
    use std::{
        future::Future,
        net::{IpAddr, Ipv4Addr},
    };
    use tokio::{task::LocalSet, time::timeout};

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn certificate() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).unwrap()
    }

    /// Answers like a device with active emulation.
    async fn run_device(mut listener: LanMouseListener) {
        while let Some(event) = listener.next().await {
            if let ListenEvent::Msg { event, addr, .. } = event {
                match event {
                    ProtoEvent::Ping => listener.reply(addr, ProtoEvent::Pong(true)).await,
                    ProtoEvent::Enter(_) => listener.reply(addr, ProtoEvent::Ack(0)).await,
                    _ => {}
                }
            }
        }
    }

    fn authorized(cert: &Certificate) -> Authorized {
        let fingerprint = crypto::certificate_fingerprint(cert);
        Arc::new(RwLock::new(HashMap::from([(
            fingerprint,
            "test".to_owned(),
        )])))
    }

    async fn listen(cert: &Certificate) -> (u16, LanMouseListener) {
        let port = std::net::UdpSocket::bind((LOCALHOST, 0))
            .and_then(|s| s.local_addr())
            .unwrap()
            .port();
        let listener =
            LanMouseListener::new(port, cert.clone(), authorized(cert), Audio::default())
                .await
                .unwrap();
        (port, listener)
    }

    /// Starts a device that uses and accepts `cert`, returns the port it listens on.
    async fn start_device(cert: &Certificate) -> u16 {
        let (port, listener) = listen(cert).await;
        spawn_local(run_device(listener));
        port
    }

    fn add_client(clients: &ClientManager, port: u16) -> ClientHandle {
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![LOCALHOST]);
        clients.set_port(handle, port);
        clients.activate_client(handle);
        handle
    }

    async fn run(test: impl Future<Output = ()>) {
        LocalSet::new()
            .run_until(timeout(Duration::from_secs(20), test))
            .await
            .expect("timed out");
    }

    async fn enter(connection: &LanMouseConnection, handle: ClientHandle) {
        while connection
            .send(ProtoEvent::Enter(Position::Left), handle)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn acknowledged_client(connection: &mut LanMouseConnection) -> ClientHandle {
        loop {
            if let (handle, ProtoEvent::Ack(_)) = connection.recv().await {
                return handle;
            }
        }
    }

    #[tokio::test]
    async fn unauthorized_device_is_not_connected() {
        run(async {
            let cert = certificate();
            let addr = SocketAddr::new(LOCALHOST, start_device(&cert).await);
            assert!(connect(addr, cert.clone(), authorized(&cert)).await.is_ok());
            // same address, but only another device is trusted
            assert!(
                connect(addr, cert, authorized(&certificate()))
                    .await
                    .is_err()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn device_is_connected_and_reconnected_without_input() {
        run(async {
            let cert = certificate();
            let port = start_device(&cert).await;
            let clients = ClientManager::default();
            let handle = add_client(&clients, port);
            let connection = LanMouseConnection::new(
                cert.clone(),
                clients.clone(),
                authorized(&cert),
                Audio::default(),
            );
            spawn_local(connection.connector.clone().stay_connected());
            for _ in 0..2 {
                while clients.active_addr(handle).is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let conns = connection.connector.conns.lock().await;
                let (conn, _) = conns.values().next().unwrap().clone();
                drop(conns);
                conn.close().await.unwrap();
                while clients.active_addr(handle).is_some() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        })
        .await;
    }

    #[test]
    fn short_datagram_is_padded_with_zeros() {
        assert_eq!(padded(&[0xff; MAX_EVENT_SIZE + 1]), [0xff; MAX_EVENT_SIZE]);
        let mut expected = [0; MAX_EVENT_SIZE];
        expected[..2].copy_from_slice(&[1, 2]);
        assert_eq!(padded(&[1, 2]), expected);
    }

    /// The next change of whether a device is connected.
    async fn next_connected(emulation: &mut Emulation) -> bool {
        let change = async {
            loop {
                match emulation.event().await {
                    EmulationEvent::Connected { .. } => return true,
                    EmulationEvent::Disconnected { .. } => return false,
                    _ => {}
                }
            }
        };
        timeout(Duration::from_secs(8), change)
            .await
            .expect("reported")
    }

    #[tokio::test]
    async fn short_outage_is_reported_as_over() {
        run(async {
            let cert = certificate();
            let (port, listener) = listen(&cert).await;
            let dummy = Some(input_emulation::Backend::Dummy);
            let mut emulation = Emulation::new(dummy, listener, Default::default(), None, false);
            let addr = SocketAddr::new(LOCALHOST, port);
            let (conn, _) = connect(addr, cert.clone(), authorized(&cert))
                .await
                .ok()
                .unwrap();
            assert!(next_connected(&mut emulation).await);
            // also if it never says anything
            assert!(!next_connected(&mut emulation).await);
            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
            conn.send(&buf[..len]).await.unwrap();
            assert!(next_connected(&mut emulation).await);
        })
        .await;
    }

    /// The device restarts while the cursor is on it: input goes on over the
    /// new connection without `Enter`, so nothing would lead the cursor back.
    #[tokio::test]
    async fn device_that_was_not_entered_gives_the_cursor_back() {
        run(async {
            let cert = certificate();
            let (port, listener) = listen(&cert).await;
            let dummy = Some(input_emulation::Backend::Dummy);
            let _emulation = Emulation::new(dummy, listener, Default::default(), None, false);
            let clients = ClientManager::default();
            let handle = add_client(&clients, port);
            let trusted = authorized(&cert);
            let mut connection = LanMouseConnection::new(cert, clients, trusted, Audio::default());
            let input = || {
                ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
                    time: 0,
                    dx: 1.,
                    dy: 0.,
                }))
            };
            while connection.send(input(), handle).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            while !matches!(connection.recv().await, (_, ProtoEvent::Leave(_))) {}

            enter(&connection, handle).await;
            acknowledged_client(&mut connection).await;
            connection.send(input(), handle).await.unwrap();
            let left =
                async { while !matches!(connection.recv().await, (_, ProtoEvent::Leave(_))) {} };
            assert!(timeout(Duration::from_millis(500), left).await.is_err());
        })
        .await;
    }

    /// Forwards packets between a client and `port`, loses some of them while `lossy`.
    async fn start_lossy_network(port: u16, lossy: Rc<std::cell::Cell<bool>>) -> u16 {
        let outside = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
        let inside = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
        inside.connect((LOCALHOST, port)).await.unwrap();
        let outside_port = outside.local_addr().unwrap().port();
        spawn_local(async move {
            let (mut a, mut b) = ([0; 2048], [0; 2048]);
            let mut client = None;
            for i in 0u32.. {
                // three of ten, in changing patterns
                let lost = lossy.get() && i.wrapping_mul(2_654_435_761) >> 16 & 1023 < 307;
                tokio::select! {
                    Ok((len, addr)) = outside.recv_from(&mut a) => {
                        client = Some(addr);
                        if !lost {
                            inside.send(&a[..len]).await.unwrap();
                        }
                    }
                    Ok(len) = inside.recv(&mut b) => if !lost {
                        outside.send_to(&b[..len], client.unwrap()).await.unwrap();
                    }
                }
            }
        });
        outside_port
    }

    #[tokio::test]
    async fn keys_are_neither_lost_nor_swapped() {
        run(async {
            let cert = certificate();
            let (port, mut listener) = listen(&cert).await;
            let lossy = Rc::new(std::cell::Cell::new(false));
            let port = start_lossy_network(port, lossy.clone()).await;
            let clients = ClientManager::default();
            let handle = add_client(&clients, port);
            let trusted = authorized(&cert);
            let connection =
                LanMouseConnection::new(cert, clients.clone(), trusted, Audio::default());
            let (key_tx, mut keys) = channel();
            spawn_local(async move {
                while let Some(event) = listener.next().await {
                    let ListenEvent::Msg { event, addr, .. } = event else {
                        continue;
                    };
                    match event {
                        ProtoEvent::Ping => listener.reply(addr, ProtoEvent::Pong(true)).await,
                        ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                            key,
                            state,
                            ..
                        })) => key_tx.send((key, state)).unwrap(),
                        _ => {}
                    }
                }
            });
            enter(&connection, handle).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            lossy.set(true);
            let typed = (0..100).flat_map(|key| [(key, 1), (key, 0)]);
            for (key, state) in typed.clone() {
                let event = Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state,
                });
                connection
                    .send(ProtoEvent::Input(event), handle)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for expected in typed {
                assert_eq!(keys.recv().await, Some(expected));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn unwanted_device_is_disconnected() {
        run(async {
            let cert = certificate();
            let port = start_device(&cert).await;
            let clients = ClientManager::default();
            let handle = add_client(&clients, port);
            let trusted = authorized(&cert);
            let connection =
                LanMouseConnection::new(cert, clients.clone(), trusted.clone(), Audio::default());
            let conns = &connection.connector.conns;
            for revoke in [false, true] {
                clients.activate_client(handle);
                enter(&connection, handle).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(conns.lock().await.len(), 1);
                if revoke {
                    trusted.write().unwrap().clear();
                } else {
                    clients.deactivate_client(handle);
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(conns.lock().await.is_empty());
            }
        })
        .await;
    }

    struct Unreachable;

    #[async_trait::async_trait]
    impl Conn for Unreachable {
        async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
            Ok(())
        }
        async fn recv(&self, _: &mut [u8]) -> webrtc_util::Result<usize> {
            std::future::pending().await
        }
        async fn recv_from(&self, _: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
            std::future::pending().await
        }
        async fn send(&self, _: &[u8]) -> webrtc_util::Result<usize> {
            Err(io::Error::from(io::ErrorKind::NetworkUnreachable).into())
        }
        async fn send_to(&self, _: &[u8], _: SocketAddr) -> webrtc_util::Result<usize> {
            unimplemented!()
        }
        fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
            unimplemented!()
        }
        fn remote_addr(&self) -> Option<SocketAddr> {
            None
        }
        async fn close(&self) -> webrtc_util::Result<()> {
            Ok(())
        }
        fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
            self
        }
    }

    /// Nothing arrives and nothing else fails while the network is down.
    #[tokio::test]
    async fn connection_that_cannot_send_is_given_up() {
        run(async {
            let cert = certificate();
            let clients = ClientManager::default();
            let handle = add_client(&clients, 1);
            let key = (handle, SocketAddr::new(LOCALHOST, 1));
            let conn: Arc<dyn Conn + Send + Sync> = Arc::new(Unreachable);
            let conns = Mutex::new(HashMap::from([(key, (conn.clone(), Default::default()))]));
            let connection = Connection {
                client_manager: clients,
                authorized: authorized(&cert),
                fingerprint: crypto::certificate_fingerprint(&cert),
                key,
                conn,
                outbox: Default::default(),
                round_trip: RefCell::new(RoundTrip::new(Instant::now())),
            };
            connection.run(&conns, channel().0, Audio::default()).await;
            assert!(conns.lock().await.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn clients_with_the_same_address_get_their_own_replies() {
        run(async {
            let cert = certificate();
            let port = start_device(&cert).await;
            let clients = ClientManager::default();
            let left = add_client(&clients, port);
            let right = add_client(&clients, port);
            let trusted = authorized(&cert);
            let mut connection = LanMouseConnection::new(cert, clients, trusted, Audio::default());

            // `left` again once `right` is connected as well
            for handle in [left, right, left] {
                enter(&connection, handle).await;
                assert_eq!(acknowledged_client(&mut connection).await, handle);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn new_client_does_not_use_the_connection_of_a_removed_one() {
        run(async {
            let cert = certificate();
            let old_port = start_device(&cert).await;
            let new_port = start_device(&cert).await;
            let clients = ClientManager::default();
            let removed = add_client(&clients, old_port);
            let trusted = authorized(&cert);
            let connection =
                LanMouseConnection::new(cert, clients.clone(), trusted, Audio::default());
            enter(&connection, removed).await;

            clients.remove_client(removed);
            let new = add_client(&clients, new_port);
            // the removed client's connection is still being pinged
            tokio::time::sleep(Duration::from_millis(1200)).await;
            enter(&connection, new).await;

            let addr = clients.active_addr(new).unwrap();
            assert_eq!(addr.port(), new_port);
            // the connection of the removed client is closed
            let conns = connection.connector.conns.lock().await;
            assert_eq!(conns.keys().collect::<Vec<_>>(), [&(new, addr)]);
        })
        .await;
    }
}
