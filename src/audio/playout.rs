//! Turns packets that arrive irregularly into continuous sound.
//!
//! Some sound is kept in reserve to bridge delays of the network. The reserve
//! grows when it runs out and shrinks while it is larger than needed. As the
//! clocks of the two devices differ, the sound is played imperceptibly faster or
//! slower to keep the reserve at its target.

use super::packet::{Frame, Packet};
use std::{collections::VecDeque, fmt};

/// all durations are in seconds
const INITIAL_TARGET: f64 = 0.06;
const MIN_TARGET: f64 = 0.025;
const MAX_TARGET: f64 = 0.2;
/// added to the target when the reserve runs out
const TARGET_STEP: f64 = 0.02;
/// how long the reserve is watched before the target is lowered
const WINDOW: f64 = 30.0;
/// reserve that must have been left at all times to lower the target
const MARGIN: f64 = 0.01;
/// beyond the target, this much is skipped instead of played faster
const MAX_SURPLUS: f64 = 0.15;
/// time constant for averaging the reserve
const AVERAGING: f64 = 1.0;
/// half a percent, less than a tenth of a semitone
const MAX_SPEEDUP: f64 = 0.005;
/// a gap of more packets starts a new sound, this is a second
const MAX_GAP: i32 = 200;
/// a packet that is further behind starts a new sound
const MAX_DELAY: i32 = 20;
/// frames for fading in
const FADE_IN: f32 = 240.0;
/// per frame, for what remains audible of a sound that was cut off
const FADE_OUT: f32 = 0.99;

pub(super) struct Playout {
    queue: VecDeque<Frame>,
    rate: u32,
    /// sequence number of the next packet
    next: Option<u32>,
    /// the sender announced that no more sound follows
    ended: bool,
    playing: bool,
    /// between the second and third frame of the queue
    position: f64,
    target: f64,
    average: f64,
    lowest: f64,
    watched: f64,
    gain: f32,
    last: Frame,
    /// what remains audible of a sound that was cut off
    tail: Frame,
    report: Report,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Report {
    pub(super) target: f64,
    /// times the reserve ran out
    pub(super) interruptions: u32,
    pub(super) lost: u32,
    pub(super) late: u32,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:.0} ms in reserve, {} interruptions, {} packets lost, {} late",
            self.target * 1000.0,
            self.interruptions,
            self.lost,
            self.late
        )
    }
}

impl Playout {
    pub(super) fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            rate: 48_000,
            next: None,
            ended: false,
            playing: false,
            position: 0.0,
            target: INITIAL_TARGET,
            average: 0.0,
            lowest: f64::INFINITY,
            watched: 0.0,
            gain: 0.0,
            last: [0.0; 2],
            tail: [0.0; 2],
            report: Report::default(),
        }
    }

    /// what happened since the last report
    pub(super) fn take_report(&mut self) -> Report {
        Report {
            target: self.target,
            ..std::mem::take(&mut self.report)
        }
    }

    pub(super) fn push(&mut self, packet: &Packet) {
        let ahead = match self.next {
            Some(next) => packet.sequence.wrapping_sub(next) as i32,
            None => 0,
        };
        if (-MAX_DELAY..0).contains(&ahead) {
            self.report.late += 1;
            return;
        }
        if packet.rate != self.rate || !(0..=MAX_GAP).contains(&ahead) {
            self.stop();
            self.queue.clear();
            self.rate = packet.rate;
        } else if let (1.., Some(&from), Some(to)) =
            (ahead, self.queue.back(), packet.frames().next())
        {
            self.report.lost += ahead as u32;
            let missing = ahead as usize * packet.frames().len();
            self.queue.extend((1..=missing).map(|i| {
                let t = i as f32 / (missing + 1) as f32;
                [0, 1].map(|c| from[c] + (to[c] - from[c]) * t)
            }));
        }
        self.next = Some(packet.sequence.wrapping_add(1));
        self.ended = packet.is_end();
        self.queue.extend(packet.frames());
        // nobody is listening, e.g. because there is no output device
        let surplus = self.queue.len().saturating_sub(self.rate as usize);
        self.queue.drain(..surplus);
    }

    /// Fills `out` with interleaved samples, called on the real-time thread.
    pub(super) fn fill(&mut self, out: &mut [f32], channels: usize, rate: u32) {
        let duration = (out.len() / channels) as f64 / f64::from(rate);
        self.adjust(duration);
        let speedup = (self.average - self.target) * 0.2;
        let step = f64::from(self.rate) / f64::from(rate)
            * (1.0 + speedup.clamp(-MAX_SPEEDUP, MAX_SPEEDUP));
        for out in out.chunks_exact_mut(channels) {
            let mut frame = self.tail;
            self.tail = self.tail.map(|s| s * FADE_OUT);
            if let Some(sound) = self.playing.then(|| self.advance(step)).flatten() {
                self.last = sound;
                self.gain = (self.gain + 1.0 / FADE_IN).min(1.0);
                frame = [0, 1].map(|c| frame[c] + sound[c] * self.gain);
            } else if self.playing {
                self.stop();
                if !self.ended {
                    self.report.interruptions += 1;
                    self.target = (self.target + TARGET_STEP).min(MAX_TARGET);
                    self.lowest = f64::INFINITY;
                    self.watched = 0.0;
                }
                frame = self.tail;
            }
            out.fill(0.0);
            if let [mono] = out {
                *mono = (frame[0] + frame[1]) / 2.0;
            } else {
                out[..2].copy_from_slice(&frame);
            }
        }
    }

    /// Starts and stops the sound and adapts the target, before each `fill`.
    fn adjust(&mut self, duration: f64) {
        let rate = f64::from(self.rate);
        let reserve = self.queue.len() as f64 / rate;
        if self.playing && reserve > self.target + MAX_SURPLUS {
            self.stop();
        }
        if !self.playing {
            // the end of a sound may be shorter than the target
            if reserve < self.target && !(self.ended && self.queue.len() >= 4) {
                return;
            }
            let surplus = ((reserve - self.target).max(0.0) * rate) as usize;
            self.queue.drain(..surplus);
            self.playing = true;
            self.position = 0.0;
            self.gain = 0.0;
            self.average = self.target;
            return;
        }
        self.average += (reserve - self.average) * (duration / AVERAGING).min(1.0);
        if self.ended {
            return;
        }
        self.lowest = self.lowest.min(reserve - duration);
        self.watched += duration;
        if self.watched >= WINDOW {
            if self.lowest > MARGIN {
                self.target = (self.target - (self.lowest - MARGIN) / 2.0).max(MIN_TARGET);
            }
            self.lowest = f64::INFINITY;
            self.watched = 0.0;
        }
    }

    /// Lets the last frame fade out instead of cutting it off.
    fn stop(&mut self) {
        if std::mem::take(&mut self.playing) {
            self.tail = [0, 1].map(|c| self.tail[c] + self.last[c] * self.gain);
        }
    }

    /// the sound at the current position, `None` if the reserve ran out
    fn advance(&mut self, step: f64) -> Option<Frame> {
        let (a, b) = (*self.queue.front()?, *self.queue.get(1)?);
        let (c, d) = (*self.queue.get(2)?, *self.queue.get(3)?);
        let t = self.position as f32;
        // Catmull-Rom
        let frame = [0, 1].map(|i| {
            let (a, b, c, d) = (a[i], b[i], c[i], d[i]);
            b + 0.5
                * t
                * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
        });
        self.position += step;
        while self.position >= 1.0 {
            self.position -= 1.0;
            self.queue.pop_front();
        }
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::packet::Packetizer;

    const RATE: u32 = 48_000;
    const PACKET: f64 = 0.005;
    const VOLUME: f32 = 0.25;

    struct Outcome {
        report: Report,
        /// largest step between two samples
        step: f32,
        samples: Vec<f32>,
    }

    /// Plays a tone for `seconds`. The sender's clock is off by `drift`, packet n
    /// arrives `delay(n)` after it was sent or never.
    fn simulate(
        seconds: f64,
        drift: f64,
        out_rate: u32,
        delay: impl Fn(u32) -> Option<f64>,
    ) -> Outcome {
        let mut playout = Playout::new();
        let mut packetizer = Packetizer::new(RATE, 0);
        let mut arrivals = VecDeque::new();
        let mut latest = 0f64;
        let mut samples: Vec<f32> = vec![];
        let mut sent = 0;
        let frames = out_rate as usize / 100;
        for callback in 0..(seconds * 100.0) as u32 {
            let now = f64::from(callback) * 0.01;
            while f64::from(sent) * PACKET * (1.0 + drift) <= now {
                let tone: Vec<f32> = (0..240)
                    .flat_map(|i| {
                        let t = (sent * 240 + i) as f32 % 4800.0 / RATE as f32;
                        [(t * 440.0 * std::f32::consts::TAU).sin() * VOLUME; 2]
                    })
                    .collect();
                packetizer.packetize(&tone, |p| {
                    if let Some(delay) = delay(sent) {
                        // datagrams stay in order
                        latest = latest.max(f64::from(sent) * PACKET * (1.0 + drift) + delay);
                        arrivals.push_back((latest, p.to_vec()));
                    }
                });
                sent += 1;
            }
            while arrivals.front().is_some_and(|(at, _)| *at <= now) {
                let (_, packet) = arrivals.pop_front().unwrap();
                playout.push(&Packet::decode(&packet).unwrap());
            }
            let mut out = vec![0.0; frames * 2];
            playout.fill(&mut out, 2, out_rate);
            samples.extend(out.iter().step_by(2));
            // the first seconds are for finding the right reserve
            if callback == 1000 {
                playout.take_report();
            }
        }
        let report = playout.take_report();
        let step = samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        Outcome {
            report,
            step,
            samples,
        }
    }

    /// largest step of the tone itself, with some tolerance
    fn smooth(rate: u32) -> f32 {
        VOLUME * std::f32::consts::TAU * 440.0 / rate as f32 * 1.2
    }

    #[test]
    fn different_clocks_do_not_interrupt() {
        for drift in [-1e-3, 1e-3] {
            for rate in [44_100, 48_000] {
                let outcome = simulate(100.0, drift, rate, |_| Some(0.003));
                assert_eq!(outcome.report.interruptions, 0, "{}", outcome.report);
                assert!(outcome.step < smooth(rate), "{}", outcome.step);
                assert!(outcome.report.target < 0.045, "{}", outcome.report);
                let loudest = outcome.samples.iter().fold(0f32, |a, &b| a.max(b.abs()));
                assert!((loudest - VOLUME).abs() < 0.01, "{loudest}");
            }
        }
    }

    /// Delays like those measured on the Wi-Fi this was made for: 3 ms, but about
    /// once a second nothing arrives for a while, sometimes for 100 ms.
    fn wifi(n: u32) -> Option<f64> {
        let stall = 0.02 + f64::from(n / 200 % 5) * 0.02;
        (!n.is_multiple_of(997)).then_some(0.003 + (stall - f64::from(n % 200) * PACKET).max(0.0))
    }

    #[test]
    fn stalls_are_bridged() {
        let outcome = simulate(120.0, 1e-4, RATE, wifi);
        assert!(outcome.report.interruptions <= 3, "{}", outcome.report);
        assert!(outcome.report.lost > 20, "{}", outcome.report);
        assert!(outcome.report.target < 0.15, "{}", outcome.report);
        assert!(outcome.step < smooth(RATE), "{}", outcome.step);
    }

    #[test]
    fn outages_do_not_click_or_add_delay() {
        // half a second without network, every 20 seconds
        let outcome = simulate(120.0, 0.0, RATE, |n| {
            Some(0.003 + (0.5 - f64::from(n % 4000) * PACKET).max(0.0))
        });
        assert!(outcome.report.interruptions >= 5, "{}", outcome.report);
        assert!(outcome.step < smooth(RATE), "{}", outcome.step);
        assert!(outcome.report.target <= MAX_TARGET);
    }

    #[test]
    fn lost_bursts_do_not_click() {
        for lost in [1, 20, 21, 60, 250] {
            // a stall in the beginning, so that there is some reserve
            let outcome = simulate(30.0, 0.0, RATE, |n| match n % 1000 {
                n if n < lost => None,
                _ => Some(if n < 200 { 0.15 } else { 0.003 }),
            });
            assert!(outcome.step < smooth(RATE), "{lost}: {}", outcome.step);
        }
    }

    #[test]
    fn delay_shrinks_with_short_sounds_too() {
        let mut playout = Playout::new();
        playout.target = MAX_TARGET;
        let mut packetizer = Packetizer::new(RATE, 0);
        // ten seconds of sound and five of silence, for ten minutes
        for second in 0..600 {
            let volume = if second % 15 < 10 { 0.5 } else { 0.0 };
            for _ in 0..100 {
                packetizer.packetize(&[volume; 960], |p| {
                    playout.push(&Packet::decode(p).unwrap());
                });
                playout.fill(&mut [0.0; 960], 2, RATE);
            }
        }
        let report = playout.take_report();
        assert_eq!(report.interruptions, 0);
        assert!(report.target < 0.05, "{report}");
    }

    #[test]
    fn end_of_sound_is_played_and_not_an_interruption() {
        let mut playout = Playout::new();
        let mut packetizer = Packetizer::new(RATE, 7);
        // shorter than the reserve
        let mut sound = vec![0.5; 2 * 480];
        sound.extend(vec![0.0; 2 * RATE as usize * 2]);
        let mut packets = vec![];
        packetizer.packetize(&sound, |p| packets.push(p.to_vec()));
        for packet in &packets {
            playout.push(&Packet::decode(packet).unwrap());
        }
        let mut out = vec![0.0; 2 * RATE as usize * 2];
        for out in out.chunks_mut(960) {
            playout.fill(out, 2, RATE);
        }
        assert_eq!(playout.take_report().interruptions, 0);
        assert!(!playout.playing);
    }

    #[test]
    fn restarted_sender_is_heard() {
        let mut playout = Playout::new();
        for start in [5_000, 0] {
            let mut packetizer = Packetizer::new(RATE, start);
            packetizer.packetize(&[0.5; 2 * 4800], |p| {
                playout.push(&Packet::decode(p).unwrap())
            });
            let mut out = [0.0; 960];
            playout.fill(&mut out, 2, RATE);
            assert!(out[959] > 0.4, "{start}");
        }
    }

    #[test]
    fn any_number_of_channels_is_filled() {
        for channels in [1, 2, 6, 8] {
            let mut playout = Playout::new();
            Packetizer::new(RATE, 0).packetize(&[0.5; 2 * 4800], |p| {
                playout.push(&Packet::decode(p).unwrap())
            });
            let mut out = vec![9.0; 480 * channels];
            playout.fill(&mut out, channels, RATE);
            let last = &out[479 * channels..];
            assert!(last.iter().take(2).all(|&s| s > 0.4), "{last:?}");
            assert!(last.iter().skip(2).all(|&s| s == 0.0), "{last:?}");
        }
    }
}
