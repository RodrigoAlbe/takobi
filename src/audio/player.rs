//! Plays the sound of a Mac on the default output of this device. On a Mac, plays
//! the microphone of another device for the programs that listen to it.

#[cfg(target_os = "macos")]
use super::virtual_microphone;
use super::{packet::Packet, playout::Playout};
#[cfg(windows)]
use cpal::traits::HostTrait;
use cpal::traits::{DeviceTrait, StreamTrait};
use std::{
    io,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

/// an open output keeps the system awake
const IDLE_TIMEOUT: Duration = Duration::from_secs(if cfg!(windows) { 60 } else { 2 });
/// the output asks for more sound about 100 times per second
const STALLED: Duration = Duration::from_secs(2);
/// longer than it takes to open an output
const STUCK: Duration = Duration::from_secs(3);
const REPORT_INTERVAL: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const NAME: &str = if cfg!(windows) { "sound" } else { "microphone" };

/// shortcut: plays a single source, mix one playout per connection if there is
/// ever more than one device with sound
#[derive(Clone)]
pub(crate) struct Player {
    shared: Arc<Mutex<Shared>>,
    wake: SyncSender<()>,
    wanted: Arc<AtomicBool>,
}

struct Shared {
    playout: Playout,
    /// when sound last arrived
    received: Instant,
    /// since when sound has arrived without the output asking for any
    waiting: Option<Instant>,
    failed: bool,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().expect("sound lock")
}

impl Player {
    pub(crate) fn spawn() -> Option<Self> {
        match Self::try_spawn() {
            Ok(player) => Some(player),
            Err(e) => {
                log::warn!("{NAME} unavailable: {e}");
                None
            }
        }
    }

    fn try_spawn() -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let wanted = virtual_microphone::watch()?;
        #[cfg(windows)]
        let wanted = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(Mutex::new(Shared {
            playout: Playout::new(),
            received: Instant::now(),
            waiting: None,
            failed: false,
        }));
        let (wake, woken) = sync_channel(1);
        let player = Self {
            shared: shared.clone(),
            wake,
            wanted,
        };
        thread::Builder::new()
            .name(NAME.into())
            .spawn(move || play_when_woken(&shared, &woken))?;
        Ok(player)
    }

    /// False while there is no working output or nobody to listen. The other device
    /// must not be asked for its sound then, as that mutes it or turns its
    /// microphone on.
    pub(crate) fn is_ready(&self) -> bool {
        // the thread that notices failures may itself be stuck in a system call
        let shared = lock(&self.shared);
        self.wanted.load(Ordering::Relaxed)
            && !shared.failed
            && shared.waiting.is_none_or(|w| w.elapsed() < STUCK)
    }

    pub(crate) fn push(&self, data: &[u8]) {
        let Some(packet) = Packet::decode(data) else {
            return;
        };
        let mut shared = lock(&self.shared);
        shared.playout.push(&packet);
        shared.received = Instant::now();
        shared.waiting.get_or_insert_with(Instant::now);
        drop(shared);
        let _ = self.wake.try_send(());
    }
}

fn play_when_woken(shared: &Arc<Mutex<Shared>>, woken: &Receiver<()>) {
    let mut retry_delay = Duration::from_secs(1);
    while woken.recv().is_ok() {
        let started = Instant::now();
        let Err(e) = play(shared) else {
            // it may have ended before the output asked for sound
            lock(shared).waiting = None;
            continue;
        };
        log::warn!("{NAME} interrupted: {e}");
        lock(shared).failed = true;
        if started.elapsed() > Duration::from_secs(10) {
            retry_delay = Duration::from_secs(1);
        }
        thread::sleep(retry_delay);
        retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
        while device().is_none() {
            thread::sleep(Duration::from_secs(1));
        }
        let mut shared = lock(shared);
        shared.failed = false;
        shared.waiting = None;
    }
}

fn device() -> Option<cpal::Device> {
    #[cfg(target_os = "macos")]
    return virtual_microphone::output();
    #[cfg(windows)]
    cpal::default_host().default_output_device()
}

/// Returns when no more sound arrives.
fn play(shared: &Arc<Mutex<Shared>>) -> Result<(), String> {
    if lock(shared).received.elapsed() > IDLE_TIMEOUT {
        return Ok(());
    }
    let (error_tx, errors) = sync_channel(1);
    let _stream = open(shared, error_tx).map_err(|e| e.to_string())?;
    lock(shared).waiting = Some(Instant::now());
    let mut reported = Instant::now();
    loop {
        if let Ok(e) = errors.recv_timeout(Duration::from_millis(250)) {
            return Err(e);
        }
        let mut shared = lock(shared);
        let ended = shared.received.elapsed() > IDLE_TIMEOUT;
        if shared.waiting.is_some_and(|w| w.elapsed() > STALLED) {
            return Err("the output stopped".into());
        }
        if ended || reported.elapsed() >= REPORT_INTERVAL {
            reported = Instant::now();
            let report = shared.playout.take_report();
            drop(shared);
            log::info!("{NAME}: {report}");
        }
        if ended {
            return Ok(());
        }
    }
}

fn open(
    shared: &Arc<Mutex<Shared>>,
    errors: SyncSender<String>,
) -> Result<cpal::Stream, cpal::Error> {
    let device = device().ok_or(cpal::ErrorKind::DeviceNotAvailable)?;
    let config = device.default_output_config()?.config();
    let (channels, rate) = (usize::from(config.channels), config.sample_rate);
    // without the name of the device, as cpal panics if that was just removed
    log::info!("playing {NAME}: {channels} channels, {rate} Hz");
    let shared = shared.clone();
    let stream = device.build_output_stream(
        config,
        move |out: &mut [f32], _| {
            let mut shared = lock(&shared);
            shared.playout.fill(out, channels, rate);
            shared.waiting = None;
        },
        move |e| match e.kind() {
            cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied => {}
            _ => {
                let _ = errors.try_send(e.to_string());
            }
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
}
