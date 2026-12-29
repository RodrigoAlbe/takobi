//! Keeping input on time: network priority and a round trip measurement that
//! shows whether it worked.

use std::{
    io,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

/// a ping without an answer for this long is sent again
const RESEND: Duration = Duration::from_millis(100);
/// Peers send at least every 100 ms, so this is more than one lost packet.
const PAUSE: Duration = Duration::from_millis(250);
/// how long to wait for late answers before measuring again
const SETTLE: Duration = Duration::from_secs(1);
/// how often a summary is logged
const REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Logs when nothing arrived from a peer for a while. If only one of both devices
/// logs that, only the way to it was interrupted. This also reacts to a hang of
/// this device and to older versions, which pause after a lost ping.
pub(crate) struct Silence(Instant);

impl Silence {
    pub(crate) fn new() -> Self {
        Self(Instant::now())
    }

    pub(crate) fn end(&mut self, addr: SocketAddr) {
        let silence = std::mem::replace(&mut self.0, Instant::now()).elapsed();
        if silence > PAUSE {
            log::info!("nothing arrived from {addr} for {} ms", silence.as_millis());
        }
    }
}

/// Round trip times of one connection. The answer comes from the peer's input
/// loop, so this includes the time events spend waiting there.
///
/// Pings carry no id, so a new measurement only starts once the answers to
/// earlier pings are in. Otherwise a slow answer would count for a later ping.
pub(crate) struct RoundTrip {
    /// first ping of the current measurement
    first_sent: Option<Instant>,
    last_sent: Instant,
    /// answers to pings sent again that may still arrive
    late: usize,
    samples: Vec<Duration>,
    resent: usize,
    last_report: Instant,
    answered: bool,
}

impl RoundTrip {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            first_sent: None,
            last_sent: now,
            late: 0,
            samples: Vec::new(),
            resent: 0,
            last_report: now,
            answered: false,
        }
    }

    /// Whether the peer answered since the last call.
    pub(crate) fn take_answered(&mut self) -> bool {
        std::mem::take(&mut self.answered)
    }

    /// Whether to send a ping now; if so, it is recorded as sent.
    pub(crate) fn ping(&mut self, now: Instant) -> bool {
        let elapsed = now.duration_since(self.last_sent);
        if self.first_sent.is_some() {
            if elapsed < RESEND {
                return false;
            }
            self.resent += 1;
            self.late += 1;
        } else {
            if self.late > 0 && elapsed < SETTLE {
                return false;
            }
            self.late = 0;
            self.first_sent = Some(now);
        }
        self.last_sent = now;
        true
    }

    /// Records an answer. Returns a summary every [`REPORT_INTERVAL`].
    pub(crate) fn pong(&mut self, now: Instant) -> Option<String> {
        self.answered = true;
        let Some(sent) = self.first_sent.take() else {
            self.late = self.late.saturating_sub(1);
            return None;
        };
        self.samples.push(now.duration_since(sent));
        if now.duration_since(self.last_report) < REPORT_INTERVAL {
            return None;
        }
        self.last_report = now;
        let mut samples = std::mem::take(&mut self.samples);
        let resent = std::mem::take(&mut self.resent);
        samples.sort_unstable();
        let ms = |i: usize| samples[i].as_secs_f64() * 1000.;
        Some(format!(
            "median {:.1} ms, p99 {:.1} ms, worst {:.1} ms, {} measured, {resent} resent",
            ms(samples.len() / 2),
            ms(samples.len() * 99 / 100),
            ms(samples.len() - 1),
            samples.len(),
        ))
    }
}

/// Marks the packets of a connected socket as interactive voice, so Wi-Fi and
/// the local send queue put them ahead of uploads.
#[cfg(unix)]
pub(crate) fn prioritize_socket(socket: &UdpSocket) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let set = |level, name, value: libc::c_int| {
        // SAFETY: valid socket, and the option takes a c_int
        let r = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                name,
                (&raw const value).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    #[cfg(target_os = "macos")]
    {
        // from sys/socket.h, missing in libc
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_VO: libc::c_int = 4;
        set(libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, NET_SERVICE_TYPE_VO)?;
    }
    // DSCP "expedited forwarding"
    set(libc::IPPROTO_IP, libc::IP_TOS, 0xb8)
}

/// Marks the packets of a connected socket as interactive voice, so Wi-Fi and
/// the local send queue put them ahead of uploads.
#[cfg(windows)]
pub(crate) fn prioritize_socket(socket: &UdpSocket) -> io::Result<()> {
    use std::{os::windows::io::AsRawSocket, sync::OnceLock};
    use windows::Win32::{
        Foundation::HANDLE,
        NetworkManagement::QoS::{
            QOS_NON_ADAPTIVE_FLOW, QOS_VERSION, QOSAddSocketToFlow, QOSCreateHandle,
            QOSTrafficTypeVoice,
        },
        Networking::WinSock::SOCKET,
    };
    // one for the whole process: closing it would end the flows
    static QOS: OnceLock<usize> = OnceLock::new();
    let qos = match QOS.get() {
        Some(&qos) => qos,
        None => {
            let version = QOS_VERSION {
                MajorVersion: 1,
                MinorVersion: 0,
            };
            let mut qos = HANDLE::default();
            // SAFETY: valid pointers
            unsafe { QOSCreateHandle(&version, &mut qos) }.ok()?;
            *QOS.get_or_init(|| qos.0 as usize)
        }
    };
    let mut flow = 0;
    // SAFETY: valid handle, socket and pointer. Windows removes the flow
    // together with the socket.
    unsafe {
        QOSAddSocketToFlow(
            HANDLE(qos as *mut _),
            SOCKET(socket.as_raw_socket() as usize),
            None,
            QOSTrafficTypeVoice,
            Some(QOS_NON_ADAPTIVE_FLOW),
            &mut flow,
        )
    }
    .ok()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn round_trips_are_summarized() {
        let start = Instant::now();
        let mut rtt = RoundTrip::new(start);
        let mut report = None;
        for i in 0..=600 {
            let now = start + i * 100 * MS;
            assert!(rtt.ping(now));
            // one slow answer among fast ones
            let delay = if i == 300 { 90 } else { 3 };
            assert!(report.is_none());
            report = rtt.pong(now + delay * MS);
        }
        assert_eq!(
            report.as_deref(),
            Some("median 3.0 ms, p99 3.0 ms, worst 90.0 ms, 601 measured, 0 resent")
        );
    }

    /// answers every ping after `delay`, except those `lost` picks
    fn simulate(delay: Duration, lost: impl Fn(usize) -> bool) -> RoundTrip {
        let start = Instant::now();
        let mut rtt = RoundTrip::new(start);
        let mut answers = std::collections::VecDeque::new();
        let mut pings = 0;
        for i in 0..30_000 {
            let now = start + i * MS;
            if answers.front() == Some(&now) {
                answers.pop_front();
                rtt.pong(now);
            }
            if i % 100 == 0 && rtt.ping(now) {
                if !lost(pings) {
                    answers.push_back(now + delay);
                }
                pings += 1;
            }
        }
        rtt
    }

    #[test]
    fn answers_are_not_attributed_to_a_later_ping() {
        for ms in [3, 150, 600, 900] {
            let rtt = simulate(ms * MS, |_| false);
            assert!(rtt.samples.len() > 10);
            assert!(rtt.samples.iter().all(|s| *s == ms * MS), "{ms} ms");
        }
    }

    #[test]
    fn lost_ping_counts_as_one_delay() {
        let rtt = simulate(3 * MS, |i| i == 5);
        assert_eq!(rtt.resent, 1);
        assert_eq!(rtt.samples.iter().filter(|s| **s != 3 * MS).count(), 1);
        assert!(rtt.samples.contains(&(103 * MS)));
    }

    #[tokio::test]
    async fn socket_accepts_the_priority() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect("127.0.0.1:9").await.unwrap();
        prioritize_socket(&socket).unwrap();
    }
}
