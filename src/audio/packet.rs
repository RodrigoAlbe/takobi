//! Wire format: id, sequence number, sample rate and 16 bit stereo samples. A
//! packet without samples marks the end of a sound.

/// asks the peer for its sound
pub(crate) const REQUEST: u8 = 0x80;
/// carries sound
pub(crate) const PACKET: u8 = 0x81;

const HEADER_SIZE: usize = 1 + 2 * size_of::<u32>();
const FRAME_SIZE: usize = 2 * size_of::<i16>();
/// 5 ms at 48 kHz, which fits a single datagram
const MAX_FRAMES: usize = 240;
pub(crate) const MAX_PACKET_SIZE: usize = HEADER_SIZE + MAX_FRAMES * FRAME_SIZE;

#[cfg(any(windows, target_os = "macos", test))]
pub(super) type Frame = [f32; 2];

#[cfg(any(windows, target_os = "macos", test))]
#[derive(Debug, PartialEq)]
pub(super) struct Packet<'a> {
    pub(super) sequence: u32,
    pub(super) rate: u32,
    samples: &'a [u8],
}

#[cfg(any(windows, target_os = "macos", test))]
impl<'a> Packet<'a> {
    pub(super) fn decode(data: &'a [u8]) -> Option<Self> {
        let (&id, data) = data.split_first()?;
        let (sequence, data) = data.split_first_chunk()?;
        let (rate, samples) = data.split_first_chunk()?;
        let rate = u32::from_be_bytes(*rate);
        (id == PACKET && (8_000..=384_000).contains(&rate) && samples.len() % FRAME_SIZE == 0)
            .then_some(Self {
                sequence: u32::from_be_bytes(*sequence),
                rate,
                samples,
            })
    }

    pub(super) fn is_end(&self) -> bool {
        self.samples.is_empty()
    }

    pub(super) fn frames(&self) -> impl ExactSizeIterator<Item = Frame> + 'a {
        let sample = |a, b| f32::from(i16::from_le_bytes([a, b])) / 32768.0;
        self.samples
            .as_chunks::<FRAME_SIZE>()
            .0
            .iter()
            .map(move |f| [sample(f[0], f[1]), sample(f[2], f[3])])
    }
}

/// Passes on parts of at most 5 ms at 48 kHz, with the first two of any number of
/// `channels`. Allocates nothing, as it is called on the real-time thread.
#[cfg(any(windows, test))]
pub(super) fn to_stereo(samples: &[f32], channels: usize, mut pass: impl FnMut(&[f32])) {
    for samples in samples.chunks(MAX_FRAMES * channels) {
        let mut stereo = [0.0; 2 * MAX_FRAMES];
        let frames = samples.chunks_exact(channels);
        let len = 2 * frames.len();
        for (to, from) in stereo.as_chunks_mut::<2>().0.iter_mut().zip(frames) {
            *to = [from[0], *from.get(1).unwrap_or(&from[0])];
        }
        pass(&stereo[..len]);
    }
}

/// Turns captured sound into packets, none while it is silent.
#[cfg(any(windows, target_os = "macos", test))]
pub(super) struct Packetizer {
    rate: u32,
    sequence: u32,
    /// frames since the last sound
    silent: usize,
}

#[cfg(any(windows, target_os = "macos", test))]
impl Packetizer {
    /// how often the end is sent, in case a packet is lost
    const END_REPEAT: usize = 3;

    pub(super) fn new(rate: u32, sequence: u32) -> Self {
        Self {
            rate,
            sequence,
            silent: usize::MAX,
        }
    }

    /// Allocates nothing, as it is called on the real-time thread.
    pub(super) fn packetize(&mut self, samples: &[f32], mut send: impl FnMut(&[u8])) {
        for samples in samples.chunks(2 * MAX_FRAMES) {
            let frames = samples.len() / 2;
            if samples.iter().any(|&s| s != 0.0) {
                self.silent = 0;
            } else {
                self.silent = self.silent.saturating_add(frames);
            }
            // a second of silence belongs to the sound
            let second = self.rate as usize;
            let samples = match self.silent {
                s if s < second => samples,
                s if s < second + Self::END_REPEAT * MAX_FRAMES => &[],
                _ => continue,
            };
            let mut packet = [0; MAX_PACKET_SIZE];
            packet[0] = PACKET;
            packet[1..5].copy_from_slice(&self.sequence.to_be_bytes());
            packet[5..HEADER_SIZE].copy_from_slice(&self.rate.to_be_bytes());
            let (body, _) = packet[HEADER_SIZE..].as_chunks_mut::<2>();
            for (bytes, sample) in body.iter_mut().zip(samples) {
                // the cast saturates
                *bytes = ((sample * 32768.0) as i16).to_le_bytes();
            }
            send(&packet[..HEADER_SIZE + samples.len() * size_of::<i16>()]);
            self.sequence = self.sequence.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(packetizer: &mut Packetizer, samples: &[f32]) -> Vec<Vec<u8>> {
        let mut packets = vec![];
        packetizer.packetize(samples, |p| packets.push(p.to_vec()));
        packets
    }

    #[test]
    fn sound_survives_the_wire() {
        let samples: Vec<f32> = (0..600).map(|i| i as f32 / 600.0 - 0.5).collect();
        let packets = packets(&mut Packetizer::new(48_000, u32::MAX), &samples);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), MAX_PACKET_SIZE);
        let decoded: Vec<_> = packets.iter().map(|p| Packet::decode(p).unwrap()).collect();
        assert_eq!((decoded[0].sequence, decoded[1].sequence), (u32::MAX, 0));
        let received: Vec<f32> = decoded.iter().flat_map(|p| p.frames().flatten()).collect();
        assert_eq!(received.len(), samples.len());
        assert!(
            received
                .iter()
                .zip(&samples)
                .all(|(a, b)| (a - b).abs() < 1e-4)
        );
    }

    #[test]
    fn loud_samples_do_not_wrap() {
        let packets = packets(&mut Packetizer::new(48_000, 0), &[1.5, -1.5]);
        let frame = Packet::decode(&packets[0])
            .unwrap()
            .frames()
            .next()
            .unwrap();
        assert!(frame[0] > 0.99 && frame[1] < -0.99);
    }

    #[test]
    fn silence_ends_the_stream() {
        let mut packetizer = Packetizer::new(48_000, 0);
        let second = vec![0.0; 2 * 48_000];
        assert!(packets(&mut packetizer, &second).is_empty());
        assert_eq!(packets(&mut packetizer, &[0.5; 2 * 240]).len(), 1);
        let sent = packets(&mut packetizer, &second);
        let ends = sent.iter().filter(|p| Packet::decode(p).unwrap().is_end());
        assert!(ends.count() >= 1);
        assert!(packets(&mut packetizer, &second).len() <= Packetizer::END_REPEAT);
        assert!(packets(&mut packetizer, &second).is_empty());
    }

    #[test]
    fn any_number_of_channels_becomes_stereo() {
        for (channels, samples, expected) in [
            (1, vec![0.1, 0.2], vec![0.1, 0.1, 0.2, 0.2]),
            (2, vec![0.1, 0.2, 0.3, 0.4], vec![0.1, 0.2, 0.3, 0.4]),
            (4, vec![0.1, 0.2, 0.3, 0.4], vec![0.1, 0.2]),
        ] {
            let mut stereo = vec![];
            to_stereo(&samples, channels, |s| stereo.extend_from_slice(s));
            assert_eq!(stereo, expected, "{channels}");
        }
        let mut parts = vec![];
        to_stereo(&[0.5; 1000], 1, |s| parts.push(s.len()));
        assert_eq!(parts, [480, 480, 480, 480, 80]);
    }

    #[test]
    fn malformed_packets_are_rejected() {
        let packet = packets(&mut Packetizer::new(48_000, 0), &[0.5; 480]).remove(0);
        assert!(Packet::decode(&packet).is_some());
        for len in [0, 1, 5, 8, 10, 12] {
            assert_eq!(Packet::decode(&packet[..len]), None, "{len}");
        }
        assert_eq!(Packet::decode(&[REQUEST; 13]), None);
        let mut no_rate = packet;
        no_rate[5..9].fill(0);
        assert_eq!(Packet::decode(&no_rate), None);
    }
}
