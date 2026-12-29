use lan_mouse_ipc::{FrontendEvent, Status};
use std::{collections::HashSet, net::SocketAddr};

/// after how many checks in a row a daemon that does not work is restarted
const MAX_FAILED_CHECKS: u32 = 5;

/// What a daemon reports about itself and the other devices.
pub struct Link {
    incoming: HashSet<SocketAddr>,
    outgoing: bool,
    capture: Status,
    emulation: Status,
    /// it was asked for the list of clients, or will send it on its own at first
    waiting: bool,
    failed_checks: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    /// ask for the list of clients, changes are not reported
    Ask,
    /// It did not answer yet. Asking again would block once its buffer is full.
    Wait,
    Restart,
}

impl Link {
    pub fn new() -> Self {
        Self {
            incoming: HashSet::new(),
            outgoing: false,
            capture: Status::Disabled,
            emulation: Status::Disabled,
            waiting: true,
            failed_checks: 0,
        }
    }

    pub fn update(&mut self, event: FrontendEvent) {
        match event {
            FrontendEvent::DeviceConnected { addr, .. } => {
                self.incoming.insert(addr);
            }
            FrontendEvent::IncomingDisconnected(addr) => {
                self.incoming.remove(&addr);
            }
            FrontendEvent::Enumerate(clients) => {
                self.waiting = false;
                // `alive` keeps its value after a disconnect
                self.outgoing = clients
                    .iter()
                    .any(|(_, _, state)| state.alive && state.active_addr.is_some());
            }
            FrontendEvent::CaptureStatus(status) => self.capture = status,
            FrontendEvent::EmulationStatus(status) => self.emulation = status,
            _ => {}
        }
    }

    /// Whether the daemon can use the mouse and the keyboard.
    pub fn ready(&self) -> bool {
        self.capture.into() && self.emulation.into()
    }

    pub fn connected(&self) -> bool {
        self.ready() && (self.outgoing || !self.incoming.is_empty())
    }

    /// Has to be called regularly. Counts calls instead of the time, which goes on
    /// while the computer sleeps.
    pub fn check(&mut self) -> Check {
        if self.ready() && !self.waiting {
            self.failed_checks = 0;
        } else {
            self.failed_checks += 1;
        }
        if self.failed_checks >= MAX_FAILED_CHECKS {
            Check::Restart
        } else if self.waiting {
            Check::Wait
        } else {
            self.waiting = true;
            Check::Ask
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_ipc::{ClientConfig, ClientState};

    fn ready() -> Link {
        let mut link = Link::new();
        link.update(FrontendEvent::CaptureStatus(Status::Enabled));
        link.update(FrontendEvent::EmulationStatus(Status::Enabled));
        link
    }

    fn device_connected(addr: SocketAddr) -> FrontendEvent {
        FrontendEvent::DeviceConnected {
            addr,
            fingerprint: String::new(),
        }
    }

    #[test]
    fn incoming_device() {
        let (old, new) = ("1.2.3.4:1".parse().unwrap(), "1.2.3.4:2".parse().unwrap());
        let mut link = ready();
        assert!(!link.connected());
        link.update(device_connected(old));
        // reconnects before the old connection times out
        link.update(device_connected(new));
        link.update(FrontendEvent::IncomingDisconnected(old));
        assert!(link.connected());
        link.update(FrontendEvent::EmulationStatus(Status::Disabled));
        assert!(!link.connected(), "it cannot control this device");
        link.update(FrontendEvent::EmulationStatus(Status::Enabled));
        link.update(FrontendEvent::IncomingDisconnected(new));
        assert!(!link.connected());
    }

    #[test]
    fn outgoing_device() {
        let clients = |alive, addr: Option<&str>| {
            let state = ClientState {
                alive,
                active_addr: addr.map(|a| a.parse().unwrap()),
                ..Default::default()
            };
            FrontendEvent::Enumerate(vec![(0, ClientConfig::default(), state)])
        };
        let mut link = ready();
        for (alive, addr, connected) in [
            (false, None, false),
            (true, Some("1.2.3.4:1"), true),
            // it cannot be controlled, e.g. for a missing permission
            (false, Some("1.2.3.4:1"), false),
            (true, None, false),
        ] {
            link.update(clients(alive, addr));
            assert_eq!(link.connected(), connected, "{alive} {addr:?}");
        }
    }

    #[test]
    fn restarts_a_daemon_that_does_not_work() {
        let restarts_after = |link: &mut Link| {
            (1..=MAX_FAILED_CHECKS + 1).find(|_| {
                let check = link.check();
                if check == Check::Ask {
                    link.update(FrontendEvent::Enumerate(vec![]));
                }
                check == Check::Restart
            })
        };
        let mut link = ready();
        link.update(FrontendEvent::Enumerate(vec![]));
        assert_eq!(restarts_after(&mut link), None);
        link.update(FrontendEvent::CaptureStatus(Status::Disabled));
        assert_eq!(restarts_after(&mut link), Some(MAX_FAILED_CHECKS));

        let mut link = ready();
        link.update(FrontendEvent::Enumerate(vec![]));
        assert_eq!(link.check(), Check::Ask);
        // no answer
        for _ in 1..MAX_FAILED_CHECKS {
            assert_eq!(link.check(), Check::Wait);
        }
        assert_eq!(link.check(), Check::Restart);
    }
}
