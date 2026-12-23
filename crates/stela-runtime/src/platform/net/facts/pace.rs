//! How fast a bridged guest's traffic goes, and whose time it takes: the
//! bytes each way and the best second, how long names and servers take to
//! answer, how long the guest then takes to go on, and the TCP segments that
//! came twice or after a hole. Pages that load slowly are so told to wait for
//! the network, for the guest itself, or for what the radio lost.
//!
//! Headers are read, never changed. The addresses and ports of the latest
//! connections are kept to match an answer to its question; the line holds
//! times and counts, no address.

use super::{packet, ports, segment};
use alloc::{format, string::String, vec::Vec};

/// Connections and lookups remembered, the oldest replaced first.
const FLOWS: usize = 32;
const LOOKUPS: usize = 16;

/// How long something took, each time it was seen.
#[derive(Clone, Copy, Default)]
struct Times {
    count: u32,
    total_ms: u64,
    worst_ms: u64,
}

impl Times {
    fn add(&mut self, ms: u64) {
        self.count = self.count.saturating_add(1);
        self.total_ms = self.total_ms.saturating_add(ms);
        self.worst_ms = self.worst_ms.max(ms);
    }

    fn line(self) -> String {
        match self.count {
            0 => String::from("none"),
            count => format!(
                "{count}x{}ms(worst {})",
                self.total_ms / u64::from(count),
                self.worst_ms
            ),
        }
    }
}

/// One direction of the traffic.
#[derive(Clone, Copy, Default)]
struct Way {
    bytes: u64,
    /// The second being counted, its bytes, and the most one had.
    second: u64,
    in_second: u64,
    best: u64,
    /// TCP segments with data, those that brought nothing new, and those
    /// that left a hole before them.
    segments: u32,
    repeated: u32,
    holes: u32,
}

impl Way {
    fn carry(&mut self, bytes: usize, now_ms: u64) {
        let second = now_ms / 1000;
        if second != self.second {
            self.second = second;
            self.in_second = 0;
        }
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.in_second = self.in_second.saturating_add(bytes as u64);
        self.best = self.best.max(self.in_second);
    }

    /// Segment `sequence..sequence + length` of a flow that reached `next`.
    fn follow(&mut self, next: &mut Option<u32>, sequence: u32, length: usize) {
        if length == 0 {
            return;
        }
        self.segments = self.segments.saturating_add(1);
        let end = sequence.wrapping_add(length as u32);
        match *next {
            Some(expected) if (end.wrapping_sub(expected) as i32) <= 0 => {
                self.repeated = self.repeated.saturating_add(1);
                return;
            }
            Some(expected) if (sequence.wrapping_sub(expected) as i32) > 0 => {
                self.holes = self.holes.saturating_add(1);
            }
            _ => {}
        }
        *next = Some(end);
    }

    fn line(&self) -> String {
        format!(
            "{}kB best_second={}kbit/s segments={} repeated={} holes={}",
            self.bytes / 1000,
            self.best * 8 / 1000,
            self.segments,
            self.repeated,
            self.holes
        )
    }
}

/// A TCP connection the guest opened: its server's address and port, and its
/// own port.
#[derive(Clone, Copy)]
struct Flow {
    server: [u8; 16],
    ports: (u16, u16),
    /// When the guest first asked, until the server answers; then when it
    /// answered, until the guest goes on.
    asked: Option<u64>,
    answered: Option<u64>,
    sent: Option<u32>,
    received: Option<u32>,
}

/// The pace, since the last [`Pace::line`].
#[derive(Default)]
pub struct Pace {
    flows: Vec<Flow>,
    oldest_flow: usize,
    lookups: Vec<(u16, u16, u64)>,
    oldest_lookup: usize,
    up: Way,
    down: Way,
    /// UDP to and from port 443: HTTP/3, whose inside is encrypted.
    quic: (u32, u32),
    names: Times,
    servers: Times,
    /// From a server's answer to the guest's next word.
    guest: Times,
    /// Connections asked for again, unanswered.
    again: u32,
}

fn replace<T>(kept: &mut Vec<T>, oldest: &mut usize, most: usize, new: T) {
    if kept.len() < most {
        kept.push(new);
    } else {
        kept[*oldest] = new;
        *oldest = (*oldest + 1) % most;
    }
}

fn sequence(payload: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(*payload.get(4..)?.first_chunk()?))
}

impl Pace {
    fn flow(&mut self, server: [u8; 16], ports: (u16, u16)) -> Option<&mut Flow> {
        self.flows
            .iter_mut()
            .find(|flow| flow.ports == ports && flow.server == server)
    }

    /// A frame the guest sent toward the network at `now_ms`.
    pub fn outbound(&mut self, frame: &[u8], now_ms: u64) {
        self.up.carry(frame.len(), now_ms);
        let Some(packet) = packet(frame) else {
            return;
        };
        match packet.protocol {
            17 => match ports(packet.payload, 8) {
                Some((source, 53, data)) if data.len() >= 12 && data[2] & 0x80 == 0 => {
                    let id = u16::from_be_bytes([data[0], data[1]]);
                    let known = |&(own, asked, _): &(u16, u16, u64)| (own, asked) == (source, id);
                    if !self.lookups.iter().any(known) {
                        replace(
                            &mut self.lookups,
                            &mut self.oldest_lookup,
                            LOOKUPS,
                            (source, id, now_ms),
                        );
                    }
                }
                Some((_, 443, _)) => self.quic.0 = self.quic.0.saturating_add(1),
                _ => {}
            },
            6 => {
                let Some((source, destination, data, flags)) = segment(packet.payload) else {
                    return;
                };
                let Some(sequence) = sequence(packet.payload) else {
                    return;
                };
                let ports = (destination, source);
                let opens = flags & 0x12 == 0x02;
                let mut up = self.up;
                let mut answered = None;
                match self.flow(packet.destination, ports) {
                    // The same question once more.
                    Some(flow) if opens && flow.asked.is_some() => {
                        self.again = self.again.saturating_add(1);
                    }
                    Some(flow) if !opens => {
                        answered = flow.answered.take();
                        up.follow(&mut flow.sent, sequence, data.len());
                    }
                    known => {
                        let new = Flow {
                            server: packet.destination,
                            ports,
                            asked: opens.then_some(now_ms),
                            answered: None,
                            sent: (!opens).then(|| sequence.wrapping_add(data.len() as u32)),
                            received: None,
                        };
                        match known {
                            Some(flow) => *flow = new,
                            None => replace(&mut self.flows, &mut self.oldest_flow, FLOWS, new),
                        }
                    }
                }
                self.up = up;
                if let Some(at) = answered {
                    self.guest.add(now_ms.saturating_sub(at));
                }
            }
            _ => {}
        }
    }

    /// A frame from the network for the guest at `now_ms`.
    pub fn inbound(&mut self, frame: &[u8], now_ms: u64) {
        self.down.carry(frame.len(), now_ms);
        let Some(packet) = packet(frame) else {
            return;
        };
        match packet.protocol {
            17 => match ports(packet.payload, 8) {
                Some((53, destination, data)) if data.len() >= 12 && data[2] & 0x80 != 0 => {
                    let id = u16::from_be_bytes([data[0], data[1]]);
                    let known =
                        |&(own, asked, _): &(u16, u16, u64)| (own, asked) == (destination, id);
                    if let Some(at) = self.lookups.iter().position(known) {
                        let (_, _, asked) = self.lookups.swap_remove(at);
                        self.oldest_lookup = 0;
                        self.names.add(now_ms.saturating_sub(asked));
                    }
                }
                Some((443, _, _)) => self.quic.1 = self.quic.1.saturating_add(1),
                _ => {}
            },
            6 => {
                let Some((source, destination, data, flags)) = segment(packet.payload) else {
                    return;
                };
                let Some(sequence) = sequence(packet.payload) else {
                    return;
                };
                let mut down = self.down;
                let mut asked = None;
                if let Some(flow) = self.flow(packet.source, (source, destination)) {
                    if flags & 0x12 == 0x12 {
                        asked = flow.asked.take();
                        flow.answered = asked.map(|_| now_ms);
                        flow.received = Some(sequence.wrapping_add(1));
                    } else {
                        down.follow(&mut flow.received, sequence, data.len());
                    }
                }
                self.down = down;
                if let Some(at) = asked {
                    self.servers.add(now_ms.saturating_sub(at));
                }
            }
            _ => {}
        }
    }

    /// The line since the last one, none when nothing moved.
    pub fn line(&mut self) -> Option<String> {
        if self.up.bytes == 0 && self.down.bytes == 0 {
            return None;
        }
        let line = format!(
            "down {}, up {}; quic sent={} received={}; names answered in {}, servers in {}, \
             asked_again={}, the guest goes on in {}",
            self.down.line(),
            self.up.line(),
            self.quic.0,
            self.quic.1,
            self.names.line(),
            self.servers.line(),
            self.again,
            self.guest.line(),
        );
        *self = Self {
            flows: core::mem::take(&mut self.flows),
            oldest_flow: self.oldest_flow,
            lookups: core::mem::take(&mut self.lookups),
            oldest_lookup: self.oldest_lookup,
            ..Self::default()
        };
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ipv4, query, reply, tcp, udp};
    use super::Pace;
    use alloc::{vec, vec::Vec};

    const GUEST: [u8; 4] = [192, 0, 2, 2];
    const SERVER: [u8; 4] = [198, 51, 100, 7];

    fn at(sequence: u32, mut segment: Vec<u8>) -> Vec<u8> {
        segment[4..8].copy_from_slice(&sequence.to_be_bytes());
        segment
    }

    fn sent(sequence: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        ipv4(
            6,
            GUEST,
            SERVER,
            &at(sequence, tcp(50_000, 443, flags, data)),
        )
    }

    fn received(sequence: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        ipv4(
            6,
            SERVER,
            GUEST,
            &at(sequence, tcp(443, 50_000, flags, data)),
        )
    }

    #[test]
    fn times_are_told_apart_by_who_took_them() {
        let mut pace = Pace::default();
        assert_eq!(pace.line(), None);
        let host = "www.example.com";
        pace.outbound(&ipv4(17, GUEST, SERVER, &udp(5000, 53, &query(host))), 0);
        let answer = reply(host, 0, &[SERVER]);
        pace.inbound(&ipv4(17, SERVER, GUEST, &udp(53, 5000, &answer)), 40);
        // The first question goes unanswered for a second.
        pace.outbound(&sent(100, 0x02, &[]), 50);
        pace.outbound(&sent(100, 0x02, &[]), 1_050);
        pace.inbound(&received(700, 0x12, &[]), 1_100);
        pace.outbound(&sent(101, 0x10, &[]), 1_107);
        let line = pace.line().unwrap();
        for part in [
            "names answered in 1x40ms(worst 40)",
            "servers in 1x1050ms(worst 1050)",
            "asked_again=1",
            "the guest goes on in 1x7ms(worst 7)",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert_eq!(pace.line(), None);
    }

    #[test]
    fn what_the_radio_lost_shows_as_holes_and_repeats() {
        let mut pace = Pace::default();
        // Sequence numbers that go past their end.
        let start = u32::MAX - 150;
        pace.outbound(&sent(100, 0x02, &[]), 0);
        pace.inbound(&received(start, 0x12, &[]), 10);
        let part = |number: u32| received(start.wrapping_add(1 + number * 100), 0x10, &[0; 100]);
        for number in [0, 1, 3, 2, 4, 4] {
            pace.inbound(&part(number), 20);
        }
        pace.outbound(&sent(101, 0x10, &[0; 10]), 30);
        pace.outbound(&sent(101, 0x10, &[0; 10]), 300);
        let line = pace.line().unwrap();
        assert!(line.contains("segments=6 repeated=2 holes=1, up"), "{line}");
        assert!(
            line.contains("segments=2 repeated=1 holes=0; quic"),
            "{line}"
        );
    }

    #[test]
    fn the_best_second_is_told_and_starts_over_with_each_line() {
        let mut pace = Pace::default();
        let frame = vec![0u8; 1250];
        for (second, frames) in [(1, 10), (2, 100), (3, 1)] {
            for _ in 0..frames {
                pace.inbound(&frame, second * 1000);
            }
        }
        let line = pace.line().unwrap();
        assert!(
            line.starts_with("down 138kB best_second=1000kbit/s"),
            "{line}"
        );
        pace.inbound(&frame, 4_000);
        let line = pace.line().unwrap();
        assert!(line.starts_with("down 1kB best_second=10kbit/s"), "{line}");
    }

    #[test]
    fn more_connections_than_are_kept_replace_the_oldest() {
        let mut pace = Pace::default();
        for port in 1..=100u16 {
            pace.outbound(&ipv4(6, GUEST, SERVER, &tcp(port, 443, 0x02, &[])), 0);
            pace.outbound(&ipv4(17, GUEST, SERVER, &udp(port, 53, &query("a.b"))), 0);
        }
        assert!(pace.flows.len() <= super::FLOWS && pace.lookups.len() <= super::LOOKUPS);
        let answer = |port| ipv4(6, SERVER, GUEST, &tcp(443, port, 0x12, &[]));
        pace.inbound(&answer(1), 5);
        pace.inbound(&answer(100), 5);
        assert!(pace.line().unwrap().contains("servers in 1x5ms"));
    }
}
