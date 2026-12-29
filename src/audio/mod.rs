//! Sound of one device, played on another: what the programs on a Mac play is
//! heard on a Windows device, whose microphone the programs on the Mac can use.
//!
//! The device that plays asks for sound with a [`REQUEST`] twice a second, over
//! the connection its input events use. The other one captures it and sends it as
//! [`PACKET`]s for as long as it is asked to. If the requests stop, the sound of
//! the Mac returns to its own speakers and the microphone is turned off.
//! Neither id is an event type. Versions without sound ignore them, except for
//! v0.11.0, which closes the connection.

mod packet;
#[cfg(any(windows, target_os = "macos", test))]
mod playout;

#[cfg(target_os = "macos")]
mod capture;
#[cfg(windows)]
mod microphone;
#[cfg(any(windows, target_os = "macos"))]
mod player;
#[cfg(any(windows, target_os = "macos"))]
mod source;
#[cfg(target_os = "macos")]
mod virtual_microphone;

pub(crate) use packet::MAX_PACKET_SIZE;
use packet::{PACKET, REQUEST};
#[cfg(any(windows, target_os = "macos"))]
use {player::Player, source::Source};

use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep};
use webrtc_util::Conn;

/// the devices give up after two seconds
const REQUEST_INTERVAL: Duration = Duration::from_millis(500);

/// other systems can neither capture nor play sound so far
#[cfg(not(any(windows, target_os = "macos")))]
mod unsupported {
    use super::{Arc, Conn, SocketAddr};

    #[derive(Clone)]
    pub(super) enum Source {}

    impl Source {
        pub(super) fn spawn() -> Option<Self> {
            None
        }

        pub(super) fn request(&self, _: SocketAddr, _: &Arc<dyn Conn + Send + Sync>) {
            match *self {}
        }
    }

    #[derive(Clone)]
    pub(super) enum Player {}

    impl Player {
        pub(super) fn spawn() -> Option<Self> {
            None
        }

        pub(super) fn is_ready(&self) -> bool {
            match *self {}
        }

        pub(super) fn push(&self, _: &[u8]) {
            match *self {}
        }
    }
}
#[cfg(not(any(windows, target_os = "macos")))]
use unsupported::{Player, Source};

/// What this device sends to and plays of the devices it is connected to.
#[derive(Clone, Default)]
pub(crate) struct Audio {
    source: Option<Source>,
    player: Option<Player>,
}

impl Audio {
    pub(crate) fn spawn(sound: bool, microphone: bool) -> Self {
        let (source, player) = if cfg!(target_os = "macos") {
            (sound, microphone)
        } else {
            (microphone, sound)
        };
        Self {
            source: source.then(Source::spawn).flatten(),
            player: player.then(Player::spawn).flatten(),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.source.is_some() || self.player.is_some()
    }

    /// Returns false if `data` is something else than sound.
    pub(crate) fn receive(
        &self,
        data: &[u8],
        addr: SocketAddr,
        conn: &Arc<dyn Conn + Send + Sync>,
    ) -> bool {
        match (data.first(), &self.source, &self.player) {
            (Some(&REQUEST), Some(source), _) => source.request(addr, conn),
            (Some(&PACKET), _, Some(player)) => player.push(data),
            (Some(&(REQUEST | PACKET)), ..) => {}
            _ => return false,
        }
        true
    }

    /// Asks for sound whenever there is somebody to hear it. Never returns.
    pub(crate) async fn ask(&self, conn: &Arc<dyn Conn + Send + Sync>) {
        let Some(player) = &self.player else {
            return std::future::pending().await;
        };
        let mut asked: Option<Instant> = None;
        loop {
            if !player.is_ready() {
                asked = None;
            } else if asked.is_none_or(|a| a.elapsed() >= REQUEST_INTERVAL) {
                asked = Some(Instant::now());
                let _ = conn.send(&[REQUEST]).await;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{
        packet::{Packet, Packetizer},
        playout::Playout,
        *,
    };
    use crate::{
        connect::{Authorized, connect},
        crypto,
        listen::LanMouseListener,
    };
    use cpal::traits::{DeviceTrait, StreamTrait};
    use std::{collections::HashMap, f32::consts::TAU, process::Command, sync::Mutex};
    use tokio::task::LocalSet;
    use webrtc_dtls::crypto::Certificate;

    const FREQUENCY: f32 = 440.0;
    const VOLUME: f32 = 0.0125;

    /// a tone of eight seconds
    fn wav() -> Vec<u8> {
        let samples: Vec<u8> = (0..8 * 48_000)
            .flat_map(|i| {
                let t = (i % 4800) as f32 / 48_000.0;
                let s = ((t * FREQUENCY * TAU).sin() * VOLUME * 32768.0) as i16;
                [s, s].into_iter().flat_map(i16::to_le_bytes)
            })
            .collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + samples.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        wav.extend(48_000u32.to_le_bytes());
        wav.extend((48_000u32 * 4).to_le_bytes());
        wav.extend(b"\x04\0\x10\0data");
        wav.extend((samples.len() as u32).to_le_bytes());
        wav.extend(samples);
        wav
    }

    /// Smallest share of the energy that is at `FREQUENCY`, in 25 ms. Over longer
    /// times, the phase shifts as the speed is adapted.
    fn purity(samples: &[f32]) -> f32 {
        let parts = samples.chunks(1200).map(purity_of_part);
        parts.fold(1.0, f32::min)
    }

    fn purity_of_part(samples: &[f32]) -> f32 {
        let (mut re, mut im, mut energy) = (0f64, 0f64, 0f64);
        for (i, &s) in samples.iter().enumerate() {
            let phase = f64::from(FREQUENCY) * std::f64::consts::TAU * i as f64 / 48_000.0;
            re += f64::from(s) * phase.cos();
            im += f64::from(s) * phase.sin();
            energy += f64::from(s) * f64::from(s);
        }
        (2.0 * (re * re + im * im) / (samples.len() as f64 * energy)) as f32
    }

    /// A device sends a tone as its microphone. Through connection, playout and
    /// driver it reaches a program that listens, but does not return as sound.
    #[tokio::test]
    #[ignore = "needs the microphone driver and takes over the sound of this device"]
    async fn microphone_of_another_device_arrives() {
        let test = async {
            let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
            let fingerprint = crypto::certificate_fingerprint(&cert);
            let authorized = Authorized::new(HashMap::from([(fingerprint, "test".into())]).into());
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = socket.local_addr().unwrap();
            drop(socket);
            let audio = Audio::spawn(true, true);
            let _listener =
                LanMouseListener::new(addr.port(), cert.clone(), authorized.clone(), audio)
                    .await
                    .unwrap();
            let (conn, _) = connect(addr, cert, authorized).await.unwrap();

            let microphone =
                virtual_microphone::device(virtual_microphone::MICROPHONE).expect("no driver");
            let config = microphone.default_input_config().unwrap().config();
            assert_eq!((config.channels, config.sample_rate), (2, 48_000));
            let heard = Arc::new(Mutex::new(vec![]));
            let mut program = None;
            let mut packetizer = Packetizer::new(48_000, 0);
            let mut returned: Vec<f32> = vec![];
            let mut buf = [0; MAX_PACKET_SIZE];
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            let started = Instant::now();
            let (mut frame, mut requests, mut spoken) = (0, vec![], None);
            while started.elapsed() < Duration::from_secs(12) {
                tokio::select! {
                    len = conn.recv(&mut buf) => {
                        let len = len.unwrap();
                        if buf[..len] == [REQUEST] {
                            requests.push(started.elapsed());
                        } else if let Some(packet) = Packet::decode(&buf[..len]) {
                            returned.extend(packet.frames().map(|f| f[0]));
                        }
                    }
                    _ = tick.tick() => {
                        let now = started.elapsed();
                        // the speakers of the Mac are asked for as well
                        if frame % 48_000 == 0 {
                            conn.send(&[REQUEST]).await.unwrap();
                        }
                        frame += 240;
                        if program.is_none() && (2..8).contains(&now.as_secs()) {
                            let heard = heard.clone();
                            let stream = microphone.build_input_stream(
                                config,
                                move |s: &[f32], _| heard.lock().unwrap().extend(s.iter().step_by(2)),
                                |e| panic!("{e}"),
                                None,
                            );
                            let stream = stream.unwrap();
                            stream.play().unwrap();
                            program = Some(stream);
                        } else if now.as_secs() >= 8 {
                            program = None;
                        }
                        if requests.last().is_some_and(|r| now - *r < Duration::from_secs(2)) {
                            spoken.get_or_insert(now);
                            let tone: Vec<f32> = (frame..frame + 240)
                                .flat_map(|i| {
                                    let t = (i % 4800) as f32 / 48_000.0;
                                    [(t * FREQUENCY * TAU).sin() * VOLUME; 2]
                                })
                                .collect();
                            let mut packets = vec![];
                            packetizer.packetize(&tone, |p| packets.push(p.to_vec()));
                            for packet in packets {
                                conn.send(&packet).await.unwrap();
                            }
                        }
                    }
                }
            }
            let heard: Vec<f32> = std::mem::take(&mut *heard.lock().unwrap());
            let start = heard.iter().position(|&s| s != 0.0).expect("no sound");
            let sound = &heard[start + 4_800..][..3 * 48_000];
            let step = sound.windows(2).map(|w| (w[1] - w[0]).abs());
            let step = step.fold(0f32, f32::max) / (VOLUME * TAU * FREQUENCY / 48_000.0);
            println!(
                "listening since 2 s, asked from {:?} to {:?}, first sound after {} ms, purity {}, steepest step {step}, {} samples of sound returned, purity {}",
                requests[0],
                requests.last().unwrap(),
                start / 48,
                purity(sound),
                returned.len(),
                purity_of_part(&returned),
            );
            // not before a program listens and not after
            assert!(requests[0] >= Duration::from_secs(2));
            assert!(*requests.last().unwrap() < Duration::from_secs(9));
            assert!(purity(sound) > 0.99);
            assert!(step < 1.3);
            assert!(returned.iter().all(|&s| s == 0.0) || purity_of_part(&returned) < 0.01);
        };
        LocalSet::new().run_until(test).await;
    }

    /// From a program through capture, connection and playout, everything but the
    /// output of the other device.
    #[tokio::test]
    #[ignore = "plays a faint tone and takes over the sound of this device"]
    async fn sound_of_this_device_arrives() {
        let file = std::env::temp_dir().join("lan-mouse-tone.wav");
        std::fs::write(&file, wav()).unwrap();
        let test = async {
            let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
            let fingerprint = crypto::certificate_fingerprint(&cert);
            let authorized = Authorized::new(HashMap::from([(fingerprint, "test".into())]).into());
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = socket.local_addr().unwrap();
            drop(socket);
            let audio = Audio::spawn(true, false);
            let _listener =
                LanMouseListener::new(addr.port(), cert.clone(), authorized.clone(), audio)
                    .await
                    .unwrap();
            let (conn, _) = connect(addr, cert, authorized).await.unwrap();
            let mut tone = Command::new("afplay").arg(&file).spawn().unwrap();

            let mut playout = Playout::new();
            let mut heard = vec![];
            let mut buf = [0; MAX_PACKET_SIZE];
            let mut callback = tokio::time::interval(Duration::from_millis(10));
            let started = Instant::now();
            let (mut request, mut last_packet) = (started, started);
            while started.elapsed() < Duration::from_secs(9) {
                // ask for five seconds
                if request <= Instant::now() && started.elapsed() < Duration::from_secs(5) {
                    conn.send(&[REQUEST]).await.unwrap();
                    request = Instant::now() + Duration::from_millis(500);
                }
                tokio::select! {
                    len = conn.recv(&mut buf) => {
                        playout.push(&Packet::decode(&buf[..len.unwrap()]).unwrap());
                        last_packet = Instant::now();
                    }
                    _ = callback.tick() => {
                        let mut out = [0.0; 960];
                        playout.fill(&mut out, 2, 48_000);
                        heard.extend(out.iter().step_by(2));
                    }
                }
            }
            tone.wait().unwrap();
            let start = heard.iter().position(|&s| s != 0.0).expect("no sound");
            let sound: Vec<f32> = heard[start + 4_800..][..3 * 48_000].to_vec();
            let step = sound.windows(2).map(|w| (w[1] - w[0]).abs());
            let step = step.fold(0f32, f32::max) / (VOLUME * TAU * FREQUENCY / 48_000.0);
            let released = last_packet - started;
            println!(
                "first sound after {} ms, purity {}, steepest step {step}, released after {released:?}, {}",
                start / 48,
                purity(&sound),
                playout.take_report()
            );
            assert!(purity(&sound) > 0.99);
            assert!(step < 1.3);
            // the last request was at 4.5 s
            assert!(released < Duration::from_millis(7_500));
        };
        LocalSet::new().run_until(test).await;
    }
}
