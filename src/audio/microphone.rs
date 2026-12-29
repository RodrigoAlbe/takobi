//! Captures the default microphone of this device.

use super::{
    packet::{Packetizer, to_stereo},
    source::{Captured, to_captured},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// a bluetooth headset takes a while to turn on its microphone
const STALLED: Duration = Duration::from_secs(5);

/// The microphone is on while this exists.
pub(super) struct Capture {
    _stream: cpal::Stream,
    failed: Arc<AtomicBool>,
    calls: Arc<AtomicU32>,
    seen: (u32, Instant),
}

impl Capture {
    pub(super) fn start(
        packets: mpsc::Sender<Captured>,
        sequence: u32,
    ) -> Result<Self, cpal::Error> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or(cpal::ErrorKind::DeviceNotAvailable)?;
        let config = device.default_input_config()?.config();
        let (channels, rate) = (usize::from(config.channels), config.sample_rate);
        // without the name of the device, as cpal panics if that was just removed
        log::info!("microphone on: {channels} channels, {rate} Hz");
        let failed = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicU32::new(0));
        let mut packetizer = Packetizer::new(rate, sequence);
        let stream = device.build_input_stream(
            config,
            {
                let calls = calls.clone();
                move |samples: &[f32], _| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    to_stereo(samples, channels, |samples| {
                        packetizer.packetize(samples, |data| {
                            // better lose sound than delay it
                            let _ = packets.try_send(to_captured(data));
                        });
                    });
                }
            },
            {
                let failed = failed.clone();
                move |e| match e.kind() {
                    cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied => {}
                    _ => {
                        log::warn!("microphone interrupted: {e}");
                        failed.store(true, Ordering::Relaxed);
                    }
                }
            },
            None,
        )?;
        stream.play()?;
        Ok(Self {
            _stream: stream,
            failed,
            calls,
            seen: (0, Instant::now()),
        })
    }

    pub(super) fn is_healthy(&mut self) -> bool {
        let calls = self.calls.load(Ordering::Relaxed);
        if calls != self.seen.0 {
            self.seen = (calls, Instant::now());
        }
        !self.failed.load(Ordering::Relaxed) && self.seen.1.elapsed() < STALLED
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        log::info!("turning the microphone off");
    }
}

/// The other device only asks while a program there is listening.
pub(super) fn is_active() -> bool {
    true
}
