use crate::config::local_commit;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use futures::StreamExt;
use input_emulation::{EmulationProxyEvent, InputEmulationProxy, WindowIdentifier};
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_proto::{Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;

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
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
        ctrl_as_cmd: bool,
    ) -> Self {
        let emulation_proxy = InputEmulationProxy::new(backend, window_id, notify_startup);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
            ctrl_as_cmd,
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
    emulation_proxy: InputEmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
    ctrl_as_cmd: bool,
}

/// Ctrl on a PC keyboard acts as Cmd, so Ctrl+C and Ctrl+V copy and paste on a Mac;
/// the Windows key acts as Control.
// shortcut: only for key events, which is all a Windows sender emits; needs the
// `Modifiers` event once a Linux device sends
fn swap_ctrl_and_cmd(event: Event) -> Event {
    use scancode::Linux::{KeyLeftCtrl, KeyLeftMeta, KeyRightCtrl, KeyRightMeta};
    let Event::Keyboard(KeyboardEvent::Key { time, key, state }) = event else {
        return event;
    };
    let key = match scancode::Linux::try_from(key) {
        Ok(KeyLeftCtrl) => KeyLeftMeta as u32,
        Ok(KeyRightCtrl) => KeyRightMeta as u32,
        Ok(KeyLeftMeta) => KeyLeftCtrl as u32,
        Ok(KeyRightMeta) => KeyRightCtrl as u32,
        _ => key,
    };
    Event::Keyboard(KeyboardEvent::Key { time, key, state })
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut last_response = HashMap::new();
        let mut rejected_connections = HashMap::new();
        // peers whose cursor finds a way back at the edge of this device
        let mut entered = HashSet::new();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr, handle }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        if last_response.insert(addr, (Instant::now(), handle)).is_none() {
                            // it was given up for a while, but the connection still works
                            if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).expect("channel closed");
                            }
                        }
                        match event {
                            ProtoEvent::Enter(pos) => {
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    log::info!("releasing capture: {addr} entered this device");
                                    self.event_tx.send(EmulationEvent::ReleaseNotify).expect("channel closed");
                                    self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                    self.event_tx.send(EmulationEvent::Entered{addr, pos: to_ipc_pos(pos), fingerprint}).expect("channel closed");
                                    entered.insert(addr);
                                }
                            }
                            ProtoEvent::Leave(_) => {
                                self.emulation_proxy.remove(handle);
                                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                            }
                            ProtoEvent::Input(event) => {
                                // the connection was replaced while the cursor was here
                                if !entered.contains(&addr) {
                                    log::info!("giving the cursor back: {addr} did not enter this device");
                                    self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                                }
                                let event = if self.ctrl_as_cmd { swap_ctrl_and_cmd(event) } else { event };
                                self.emulation_proxy.consume(event, handle);
                            }
                            ProtoEvent::Ping => self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.is_enabled())).await,
                            // Peer's version handshake reply (or proactive Hello
                            // from an older main build). We already sent our own
                            // Hello on Accept, so record the peer's commit without
                            // echoing again.
                            ProtoEvent::Hello { commit } => {
                                self.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, handle, fingerprint }) => {
                        last_response.insert(addr, (Instant::now(), handle));
                        // release what the peer still held when its last connection
                        // dropped, its timeout no longer does once this one is active
                        self.emulation_proxy.remove(handle);
                        // some backends need time to set up a client's devices
                        self.emulation_proxy.create(handle);
                        // Initiate the version handshake from the listen side: v0.11.0
                        // connect-side receive_loop silently skips unknown EventType::Hello,
                        // whereas v0.11.0 listeners would drop the connection (#559).
                        self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() }).await;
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
                    let event = match event {
                        EmulationProxyEvent::Enabled => EmulationEvent::EmulationEnabled,
                        EmulationProxyEvent::Disabled => EmulationEvent::EmulationDisabled,
                    };
                    self.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr) => self.listener.reply(addr, ProtoEvent::Leave(0)).await,
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    let timed_out: Vec<_> = last_response
                        // peers pause for a second after a lost ping
                        .extract_if(|_, (instant, _)| instant.elapsed() > Duration::from_secs(2))
                        .collect();
                    for (addr, (_, handle)) in timed_out {
                        // the peer may already have reconnected from another port
                        if !last_response.values().any(|&(_, h)| h == handle) {
                            log::warn!("releasing keys: {addr} not responding!");
                            self.emulation_proxy.remove(handle);
                        }
                        entered.remove(&addr);
                        self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                    }
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_acts_as_cmd_and_windows_key_as_control() {
        use scancode::Linux::*;
        for (pressed, acts_as) in [
            (KeyLeftCtrl, KeyLeftMeta),
            (KeyRightCtrl, KeyRightMeta),
            (KeyLeftMeta, KeyLeftCtrl),
            (KeyRightMeta, KeyRightCtrl),
            (KeyLeftAlt, KeyLeftAlt),
            (KeyV, KeyV),
        ] {
            for state in [1, 0] {
                let key = |key| {
                    Event::Keyboard(KeyboardEvent::Key {
                        time: 0,
                        key: key as u32,
                        state,
                    })
                };
                assert_eq!(swap_ctrl_and_cmd(key(pressed)), key(acts_as));
            }
        }
    }
}
