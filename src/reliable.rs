//! A lost key or button would be missing or stay pressed, so unlike motion they are
//! sent again until the peer has them. Nothing waits for that but later ones.

use crate::audio::MAX_PACKET_SIZE;
use input_event::{Event, PointerEvent};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// first byte of the packets, differs from those of events and sound
const EVENTS: u8 = 0x82;
const ACK: u8 = 0x83;
const MAX_EVENTS: usize = (MAX_PACKET_SIZE - 5) / MAX_EVENT_SIZE;
/// several times the usual round trip
const RESEND: Duration = Duration::from_millis(30);

#[derive(Default)]
pub(crate) struct Outbox {
    /// Whether the peer announced that it understands these packets.
    supported: bool,
    /// number of the first of `events`
    first: u32,
    /// what the peer has not acknowledged
    events: VecDeque<ProtoEvent>,
    sent: Option<Instant>,
}

impl Outbox {
    /// The packet to send instead of `event`, none if `event` may get lost.
    pub(crate) fn push(&mut self, event: ProtoEvent, now: Instant) -> Option<Vec<u8>> {
        // a `Leave` must not overtake a button, or that would stay pressed
        let must_arrive = matches!(
            event,
            ProtoEvent::Leave(_)
                | ProtoEvent::Input(
                    Event::Keyboard(_) | Event::Pointer(PointerEvent::Button { .. })
                )
        );
        (self.supported && must_arrive).then(|| {
            self.events.push_back(event);
            self.packet(now)
        })
    }

    /// Keeps a peer informed that the connection works, by an empty packet if need be.
    pub(crate) fn heartbeat(&mut self, now: Instant) -> Option<Vec<u8>> {
        self.supported.then(|| self.packet(now))
    }

    pub(crate) fn overdue(&mut self, now: Instant) -> Option<Vec<u8>> {
        let overdue = !self.events.is_empty()
            && self
                .sent
                .is_none_or(|sent| now.duration_since(sent) >= RESEND);
        overdue.then(|| self.packet(now))
    }

    fn packet(&mut self, now: Instant) -> Vec<u8> {
        self.sent = Some(now);
        let mut packet = vec![EVENTS];
        packet.extend(self.first.to_be_bytes());
        for &event in self.events.iter().take(MAX_EVENTS) {
            let (event, _): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            packet.extend(event);
        }
        packet
    }

    /// Returns false if `data` is no acknowledgement.
    pub(crate) fn acknowledge(&mut self, data: &[u8]) -> bool {
        let &[ACK, a, b, c, d] = data else {
            return false;
        };
        self.supported = true;
        let next = u32::from_be_bytes([a, b, c, d]);
        let received = next.wrapping_sub(self.first) as usize;
        // otherwise a later one overtook it
        if received <= self.events.len() {
            self.events.drain(..received);
            self.first = next;
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct Inbox {
    /// number of the next event
    next: u32,
}

impl Inbox {
    /// The events that did not arrive before, none if `data` is something else.
    pub(crate) fn receive(&mut self, data: &[u8]) -> Option<Vec<ProtoEvent>> {
        let (first, events) = data.strip_prefix(&[EVENTS])?.split_first_chunk()?;
        // the peer starts with one that was not acknowledged
        let known = self.next.wrapping_sub(u32::from_be_bytes(*first)) as usize;
        let new = events.as_chunks::<MAX_EVENT_SIZE>().0.iter().skip(known);
        self.next = self.next.wrapping_add(new.len() as u32);
        Some(new.filter_map(|&event| event.try_into().ok()).collect())
    }

    /// Also announces to the peer that this device understands these packets.
    pub(crate) fn acknowledgement(&self) -> [u8; 5] {
        let [a, b, c, d] = self.next.to_be_bytes();
        [ACK, a, b, c, d]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::KeyboardEvent;

    fn key(key: u32) -> ProtoEvent {
        ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key,
            state: 1,
        }))
    }

    fn supported() -> Outbox {
        let mut outbox = Outbox::default();
        assert!(outbox.acknowledge(&Inbox::default().acknowledgement()));
        outbox
    }

    #[test]
    fn older_peers_get_plain_events() {
        assert_eq!(Outbox::default().push(key(1), Instant::now()), None);
    }

    #[test]
    fn leave_does_not_overtake_a_lost_button() {
        let (mut outbox, mut inbox, now) = (supported(), Inbox::default(), Instant::now());
        outbox.push(key(1), now).unwrap();
        let packet = outbox.push(ProtoEvent::Leave(0), now).unwrap();
        assert_eq!(
            inbox.receive(&packet),
            Some(vec![key(1), ProtoEvent::Leave(0)])
        );
    }

    #[test]
    fn repeated_and_overtaken_packets_change_nothing() {
        let (mut outbox, mut inbox, now) = (supported(), Inbox::default(), Instant::now());
        let old_ack = inbox.acknowledgement();
        let first = outbox.push(key(1), now).unwrap();
        let both = outbox.push(key(2), now).unwrap();
        assert_eq!(inbox.receive(&both), Some(vec![key(1), key(2)]));
        assert_eq!(inbox.receive(&first), Some(vec![]));
        assert_eq!(inbox.receive(&both), Some(vec![]));
        outbox.acknowledge(&inbox.acknowledgement());
        outbox.acknowledge(&old_ack);
        assert_eq!(outbox.overdue(now + RESEND), None);
        let third = outbox.push(key(3), now).unwrap();
        assert_eq!(inbox.receive(&third), Some(vec![key(3)]));
    }

    #[test]
    fn more_events_than_fit_in_a_packet_arrive() {
        let (mut outbox, mut inbox, now) = (supported(), Inbox::default(), Instant::now());
        for i in 0..100 {
            assert!(outbox.push(key(i), now).unwrap().len() <= MAX_PACKET_SIZE);
        }
        let mut received = vec![];
        while let Some(packet) = outbox.overdue(now + RESEND) {
            received.extend(inbox.receive(&packet).unwrap());
            outbox.acknowledge(&inbox.acknowledgement());
            outbox.sent = Some(now);
        }
        assert_eq!(received, (0..100).map(key).collect::<Vec<_>>());
    }
}
