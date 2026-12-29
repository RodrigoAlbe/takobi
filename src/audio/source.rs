//! Sends sound to the devices that ask for it: what the programs on a Mac play,
//! the microphone of a Windows device.

#[cfg(target_os = "macos")]
use super::capture::{Capture, is_active};
#[cfg(windows)]
use super::microphone::{Capture, is_active};
use super::packet::MAX_PACKET_SIZE;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::spawn_local, time::timeout};
use webrtc_util::Conn;

type ArcConn = Arc<dyn Conn + Send + Sync>;

/// four times as long as requests are apart
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// a connection that hangs must not keep the microphone on
const SEND_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);
/// Capturing keeps the system awake, so it ends when nothing was played for this long.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 100 ms of sound
const MAX_QUEUED: usize = 20;
const NAME: &str = if cfg!(windows) { "microphone" } else { "sound" };

/// a packet and its length
pub(super) type Captured = ([u8; MAX_PACKET_SIZE], usize);

pub(super) fn to_captured(data: &[u8]) -> Captured {
    let mut packet = [0; MAX_PACKET_SIZE];
    packet[..data.len()].copy_from_slice(data);
    (packet, data.len())
}

#[derive(Clone)]
pub(crate) struct Source(mpsc::UnboundedSender<(SocketAddr, ArcConn)>);

impl Source {
    pub(crate) fn spawn() -> Option<Self> {
        let (request_tx, requests) = mpsc::unbounded_channel();
        let (packet_tx, packets) = mpsc::channel(MAX_QUEUED);
        let wanted = Arc::new(AtomicBool::new(false));
        // starting a capture blocks, which must not hold up input events
        let capture = {
            let wanted = wanted.clone();
            thread::Builder::new()
                .name("sound".into())
                .spawn(move || capture_while_wanted(&wanted, &packet_tx))
        };
        match capture {
            Ok(thread) => {
                spawn_local(send(requests, packets, wanted, thread.thread().clone()));
                Some(Self(request_tx))
            }
            Err(e) => {
                log::warn!("{NAME} unavailable: {e}");
                None
            }
        }
    }

    /// Sends sound to `addr` until it does not ask for it any more.
    pub(crate) fn request(&self, addr: SocketAddr, conn: &ArcConn) {
        let _ = self.0.send((addr, conn.clone()));
    }
}

async fn send(
    mut requests: mpsc::UnboundedReceiver<(SocketAddr, ArcConn)>,
    mut packets: mpsc::Receiver<Captured>,
    wanted: Arc<AtomicBool>,
    capture: Thread,
) {
    let mut listeners: HashMap<SocketAddr, (Instant, ArcConn)> = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some((addr, conn)) = request else { break };
                if listeners.insert(addr, (Instant::now(), conn)).is_none() {
                    log::info!("{NAME} is played by {addr}");
                }
            }
            Some((packet, len)) = packets.recv() => {
                for (_, conn) in listeners.values() {
                    let _ = timeout(SEND_TIMEOUT, conn.send(&packet[..len])).await;
                }
            }
            _ = interval.tick() => listeners.retain(|addr, (requested, _)| {
                let keep = requested.elapsed() < REQUEST_TIMEOUT;
                if !keep {
                    log::info!("{NAME} is no longer played by {addr}");
                }
                keep
            }),
        }
        if wanted.swap(!listeners.is_empty(), Ordering::Relaxed) == listeners.is_empty() {
            capture.unpark();
        }
    }
    wanted.store(false, Ordering::Relaxed);
}

fn capture_while_wanted(wanted: &AtomicBool, packets: &mpsc::Sender<Captured>) {
    let mut capture: Option<Capture> = None;
    let mut sequence = 0u32;
    let mut played = Instant::now();
    let mut started = Instant::now();
    let mut retry_delay = Duration::ZERO;
    while !packets.is_closed() {
        if !wanted.load(Ordering::Relaxed) {
            capture = None;
            retry_delay = Duration::ZERO;
            thread::park();
            continue;
        }
        let running = is_active();
        if running {
            played = Instant::now();
        }
        let idle = played.elapsed() > IDLE_TIMEOUT;
        if capture.as_mut().is_some_and(|c| idle || !c.is_healthy()) {
            capture = None;
            // the first retry is immediate, as the user may just have changed devices
            if started.elapsed() > MAX_RETRY_DELAY {
                retry_delay = Duration::ZERO;
            }
        } else if capture.is_none() && running && started.elapsed() >= retry_delay {
            // a jump that the player recognizes as a new sound
            sequence = sequence.wrapping_add(1 << 30);
            started = Instant::now();
            retry_delay = (retry_delay * 2).clamp(Duration::from_secs(1), MAX_RETRY_DELAY);
            match Capture::start(packets.clone(), sequence) {
                Ok(c) => {
                    log::debug!("capturing {NAME} after {:?}", started.elapsed());
                    capture = Some(c);
                }
                Err(e) => log::warn!("unable to capture {NAME}: {e}"),
            }
        }
        thread::park_timeout(Duration::from_millis(100));
    }
}
