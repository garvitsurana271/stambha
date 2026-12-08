//! Milestone 3: the ACL data of the controller's connections, both ways.
//!
//! The guest's flow control is its own (Bluetooth Core v5.4 Vol 4 Part E
//! 4.1.1): it sends a connection's data while it holds a buffer credit, from
//! the counts it read, and takes each back from Number Of Completed Packets.
//! Those counts are not all the controller's: the classic ones are (Read
//! Buffer Size is forwarded, its length capped at what the transport
//! carries, `super::policy::Merge::Buffers`), but LE Read Buffer Size stays
//! the model's, 251 bytes eight times, which bluetoothd was traced with,
//! whatever the controller has, and a controller whose LE count is 0 shares
//! its classic buffers with LE (7.8.2). So the bridge keeps the
//! controller's own credits:
//!
//! - A packet of the guest for one of the controller's connections waits
//!   here until the controller has a buffer of that connection's kind, and
//!   one longer than its buffers hold goes as several fragments, the first
//!   with the guest's packet boundary flag, the rest continuing it (5.4.2).
//! - The controller's Number Of Completed Packets returns its buffers, and
//!   becomes the guest's own: a guest packet completes when its last
//!   fragment does. It never reaches the guest as the controller sent it.
//! - A Disconnection Complete frees the connection's buffers on both sides,
//!   as the specification has hosts assume (7.7.5), and drops what waits
//!   for it; an HCI Reset the controller answered frees every buffer.
//! - A packet for a handle the controller does not have is the shadow's,
//!   which returns its buffer; the controller's data for one the guest was
//!   never told of is dropped.
use alloc::{collections::VecDeque, vec, vec::Vec};

/// Number Of Completed Packets (7.7.19).
pub const NUMBER_OF_COMPLETED_PACKETS: u8 = 0x13;
/// An ACL packet's header: handle and flags, then data length (5.4.2).
const HEADER: usize = 4;
/// Fragments that wait for the controller's buffers; a packet that would
/// queue more is dropped and its credit given back to the guest.
pub const QUEUE_FRAGMENTS: usize = 512;
/// Connections the bridge follows; the controller's further ones are not
/// lent, their data dropped and the guest's for them the shadow's.
pub const CONNECTIONS: usize = 16;

/// The kind of a connection, which says whose buffers its data takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Classic,
    Le,
}

/// A kind of the controller's buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pool {
    /// The longest data one buffer holds.
    length: u16,
    total: u16,
    free: u16,
}

impl Pool {
    fn new(length: u16, total: u16) -> Self {
        // A controller that names none still takes one at a time.
        let (length, total) = (length.max(1), total.max(1));
        Self {
            length,
            total,
            free: total,
        }
    }

    fn give_back(&mut self, count: usize) {
        let count = u16::try_from(count).unwrap_or(u16::MAX);
        self.free = self.free.saturating_add(count).min(self.total);
    }
}

/// The classic buffers before Read Buffer Size is answered: the shortest
/// the specification allows (27 bytes, 7.4.5's minimum for LE, below the
/// classic one), one at a time.
const UNKNOWN: Pool = Pool {
    length: 27,
    total: 1,
    free: 1,
};

/// One of the controller's connections the guest was told of.
#[derive(Debug, Clone)]
struct Connection {
    handle: u16,
    transport: Transport,
    /// The controller's buffers it holds, in the order sent: whether each
    /// is the last fragment of the guest's packet.
    in_flight: VecDeque<bool>,
}

/// What became of a guest packet ([`Acl::send`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    /// Its handle is none of the controller's connections.
    NotLent,
    /// Queued; these fragments, its own or ones waiting before it, go to
    /// the controller now.
    Queued(Vec<Vec<u8>>),
    /// The queue is full: it is dropped, and its credit is the guest's
    /// again.
    Dropped,
}

/// Counters for the owner's log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Fragments sent to the controller, and the guest's packets they
    /// carried.
    pub to_chip: u64,
    pub packets_out: u64,
    /// The controller's packets the guest got, and those dropped (for no
    /// connection the guest knows).
    pub to_guest: u64,
    pub dropped_in: u64,
    /// The guest's packets dropped because the queue was full.
    pub dropped_out: u64,
    /// Connections opened and closed.
    pub opened: u64,
    pub closed: u64,
}

/// The controller's connections, buffers and the guest's data waiting.
#[derive(Debug, Clone)]
pub struct Acl {
    classic: Pool,
    /// The LE buffers, `None` while LE shares the classic ones.
    le: Option<Pool>,
    connections: Vec<Connection>,
    queue: VecDeque<(u16, Vec<u8>, bool)>,
    counters: Counters,
}

impl Default for Acl {
    fn default() -> Self {
        Self {
            classic: UNKNOWN,
            le: None,
            connections: Vec::new(),
            queue: VecDeque::new(),
            counters: Counters::default(),
        }
    }
}

fn handle_of(packet: &[u8]) -> u16 {
    u16::from_le_bytes([packet[0], packet[1]]) & 0x0fff
}

/// `packet` in fragments of at most `length` data bytes each.
fn fragments(packet: &[u8], length: u16) -> Vec<Vec<u8>> {
    let data = &packet[HEADER..];
    let length = usize::from(length);
    if data.len() <= length {
        return vec![packet.to_vec()];
    }
    let header = u16::from_le_bytes([packet[0], packet[1]]);
    let (handle, broadcast) = (header & 0x0fff, header & 0xc000);
    data.chunks(length)
        .enumerate()
        .map(|(index, chunk)| {
            // The first keeps the guest's boundary flag; the rest continue
            // it (0b01).
            let boundary = if index == 0 { header & 0x3000 } else { 0x1000 };
            let mut fragment = (handle | boundary | broadcast).to_le_bytes().to_vec();
            fragment.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            fragment.extend_from_slice(chunk);
            fragment
        })
        .collect()
}

impl Acl {
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Read Buffer Size's return parameters from the controller (7.4.5):
    /// ACL length (2), synchronous length (1), ACL count (2), synchronous
    /// count (2).
    pub fn classic_buffers(&mut self, returns: &[u8]) {
        if let &[low, high, _, count_low, count_high, ..] = returns {
            self.classic = Pool::new(
                u16::from_le_bytes([low, high]),
                u16::from_le_bytes([count_low, count_high]),
            );
        }
    }

    /// LE Read Buffer Size's from the controller (7.8.2): length (2) and
    /// count (1); a count or length of 0 shares the classic buffers.
    pub fn le_buffers(&mut self, returns: &[u8]) {
        if let &[low, high, count, ..] = returns {
            let length = u16::from_le_bytes([low, high]);
            self.le = (length != 0 && count != 0).then(|| Pool::new(length, u16::from(count)));
        }
    }

    fn pool(&mut self, transport: Transport) -> &mut Pool {
        match (transport, self.le.as_mut()) {
            (Transport::Le, Some(le)) => le,
            _ => &mut self.classic,
        }
    }

    /// Whether the guest was told of the controller's connection `handle`.
    pub fn knows(&self, handle: u16) -> bool {
        self.connections.iter().any(|c| c.handle == handle)
    }

    /// The connections the guest was told of.
    pub fn handles(&self) -> Vec<u16> {
        self.connections.iter().map(|c| c.handle).collect()
    }

    /// The controller's connection `handle` is open, as the guest is told;
    /// false when the bridge follows [`CONNECTIONS`] already.
    pub fn open(&mut self, handle: u16, transport: Transport) -> bool {
        // A handle the controller gives again is a new connection.
        self.remove(handle);
        if self.connections.len() >= CONNECTIONS {
            return false;
        }
        self.counters.opened += 1;
        self.connections.push(Connection {
            handle,
            transport,
            in_flight: VecDeque::new(),
        });
        true
    }

    /// The connection `handle` closed: its buffers are free again and what
    /// waits for it is dropped. Then what waits for others may go.
    pub fn close(&mut self, handle: u16) -> Vec<Vec<u8>> {
        if !self.remove(handle) {
            return Vec::new();
        }
        self.pump()
    }

    /// Forgets the connection `handle`, freeing its buffers; whether there
    /// was one.
    fn remove(&mut self, handle: u16) -> bool {
        let Some(index) = self.connections.iter().position(|c| c.handle == handle) else {
            return false;
        };
        let connection = self.connections.remove(index);
        self.counters.closed += 1;
        self.pool(connection.transport)
            .give_back(connection.in_flight.len());
        self.queue.retain(|(queued, _, _)| *queued != handle);
        true
    }

    /// The controller answered an HCI Reset: it has no connection, and
    /// every buffer is free.
    pub fn reset(&mut self) {
        self.forget();
        self.classic.free = self.classic.total;
        if let Some(le) = self.le.as_mut() {
            le.free = le.total;
        }
    }

    /// The guest reset or configured the function again, or the bridge fell
    /// back: the connections it knew are gone for it, and what waited is
    /// dropped. The controller's buffers come back with its next reset.
    pub fn forget(&mut self) {
        self.connections.clear();
        self.queue.clear();
    }

    /// One ACL packet of the guest, whose length its header matches.
    pub fn send(&mut self, packet: &[u8]) -> Taken {
        let handle = handle_of(packet);
        let Some(transport) = self
            .connections
            .iter()
            .find(|c| c.handle == handle)
            .map(|c| c.transport)
        else {
            return Taken::NotLent;
        };
        let length = self.pool(transport).length;
        let pieces = fragments(packet, length);
        if self.queue.len() + pieces.len() > QUEUE_FRAGMENTS {
            self.counters.dropped_out += 1;
            return Taken::Dropped;
        }
        let last = pieces.len() - 1;
        self.queue.extend(
            pieces
                .into_iter()
                .enumerate()
                .map(|(index, fragment)| (handle, fragment, index == last)),
        );
        Taken::Queued(self.pump())
    }

    /// The fragments that go now, in order, each taking one of the
    /// controller's buffers of its connection's kind.
    fn pump(&mut self) -> Vec<Vec<u8>> {
        let mut sent = Vec::new();
        let mut waiting = VecDeque::new();
        while let Some((handle, fragment, last)) = self.queue.pop_front() {
            let Some(index) = self.connections.iter().position(|c| c.handle == handle) else {
                continue;
            };
            let transport = self.connections[index].transport;
            // A connection's fragments keep their order.
            let behind = waiting.iter().any(|(h, _, _)| *h == handle);
            let pool = self.pool(transport);
            if behind || pool.free == 0 {
                waiting.push_back((handle, fragment, last));
                continue;
            }
            pool.free -= 1;
            self.connections[index].in_flight.push_back(last);
            self.counters.to_chip += 1;
            self.counters.packets_out += u64::from(last);
            sent.push(fragment);
        }
        self.queue = waiting;
        sent
    }

    /// The controller's Number Of Completed Packets `event`: its buffers
    /// come back, the guest's Number Of Completed Packets for the packets
    /// that completed (`None` when none did), and the fragments that go now.
    pub fn completed(&mut self, event: &[u8]) -> (Option<Vec<u8>>, Vec<Vec<u8>>) {
        let [NUMBER_OF_COMPLETED_PACKETS, length, count, ref pairs @ ..] = *event else {
            return (None, Vec::new());
        };
        if usize::from(length) != 1 + 4 * usize::from(count)
            || pairs.len() != 4 * usize::from(count)
        {
            return (None, Vec::new());
        }
        let mut guest: Vec<(u16, u16)> = Vec::new();
        for pair in pairs.chunks(4) {
            let handle = u16::from_le_bytes([pair[0], pair[1]]) & 0x0fff;
            let done = usize::from(u16::from_le_bytes([pair[2], pair[3]]));
            let Some(index) = self.connections.iter().position(|c| c.handle == handle) else {
                continue;
            };
            let connection = &mut self.connections[index];
            let done = done.min(connection.in_flight.len());
            let packets = connection
                .in_flight
                .drain(..done)
                .filter(|&last| last)
                .count() as u16;
            let transport = connection.transport;
            self.pool(transport).give_back(done);
            if packets == 0 {
                continue;
            }
            match guest.iter_mut().find(|(h, _)| *h == handle) {
                Some((_, n)) => *n = n.saturating_add(packets),
                None => guest.push((handle, packets)),
            }
        }
        let event = (!guest.is_empty()).then(|| completed_event(&guest));
        (event, self.pump())
    }

    /// Whether the controller's ACL `packet` reaches the guest: only for a
    /// connection it was told of.
    pub fn from_chip(&mut self, packet: &[u8]) -> bool {
        let known = packet.len() >= HEADER && self.knows(handle_of(packet));
        if known {
            self.counters.to_guest += 1;
        } else {
            self.counters.dropped_in += 1;
        }
        known
    }

    /// Fragments waiting for the controller's buffers.
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }
}

/// A Number Of Completed Packets event for `completed` (handle, packets).
pub fn completed_event(completed: &[(u16, u16)]) -> Vec<u8> {
    let mut event = vec![
        NUMBER_OF_COMPLETED_PACKETS,
        (1 + 4 * completed.len()) as u8,
        completed.len() as u8,
    ];
    for &(handle, packets) in completed {
        event.extend_from_slice(&handle.to_le_bytes());
        event.extend_from_slice(&packets.to_le_bytes());
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ACL packet on `handle`, a start fragment, of `length` data bytes.
    fn packet(handle: u16, length: usize) -> Vec<u8> {
        let mut packet = (handle | 0x2000).to_le_bytes().to_vec();
        packet.extend_from_slice(&(length as u16).to_le_bytes());
        packet.extend((0..length).map(|n| n as u8));
        packet
    }

    fn queued(taken: Taken) -> Vec<Vec<u8>> {
        match taken {
            Taken::Queued(sent) => sent,
            other => panic!("{other:?}"),
        }
    }

    /// The controller's credits govern what goes: two buffers, five packets,
    /// two go; each completion lets one more go and becomes the guest's.
    #[test]
    fn the_guests_packets_wait_for_the_controllers_buffers() {
        let mut acl = Acl::default();
        acl.classic_buffers(&[0xfd, 0x03, 0xff, 2, 0, 0, 0]);
        assert!(acl.open(0x0b, Transport::Classic));
        let packets: Vec<_> = (0..5).map(|n| packet(0x0b, 10 + n)).collect();
        assert_eq!(queued(acl.send(&packets[0])), [packets[0].clone()]);
        assert_eq!(queued(acl.send(&packets[1])), [packets[1].clone()]);
        for p in &packets[2..] {
            assert!(queued(acl.send(p)).is_empty());
        }
        assert_eq!(acl.waiting(), 3);
        let (event, sent) = acl.completed(&completed_event(&[(0x0b, 1)]));
        assert_eq!(event, Some(completed_event(&[(0x0b, 1)])));
        assert_eq!(sent, [packets[2].clone()]);
        let (event, sent) = acl.completed(&completed_event(&[(0x0b, 2)]));
        assert_eq!(event, Some(completed_event(&[(0x0b, 2)])));
        assert_eq!(sent, packets[3..].to_vec());
        assert_eq!(acl.counters().to_chip, 5);
    }

    /// An LE packet longer than the controller's LE buffers goes in
    /// fragments, the first keeping the guest's boundary flag; the guest's
    /// packet completes once its last fragment does.
    #[test]
    fn a_long_packet_goes_in_fragments_and_completes_with_its_last() {
        let mut acl = Acl::default();
        acl.classic_buffers(&[0xfd, 0x03, 0xff, 4, 0, 0, 0]);
        acl.le_buffers(&[27, 0, 3]);
        acl.open(0x40, Transport::Le);
        let long = packet(0x40, 60);
        let sent = queued(acl.send(&long));
        assert_eq!(sent.len(), 3, "60 bytes in 27, 27 and 6");
        assert_eq!(sent[0][..4], [0x40, 0x20, 27, 0]);
        assert_eq!(sent[1][..4], [0x40, 0x10, 27, 0]);
        assert_eq!(sent[2][..4], [0x40, 0x10, 6, 0]);
        let data: Vec<u8> = sent.iter().flat_map(|f| f[4..].to_vec()).collect();
        assert_eq!(data, long[4..]);
        assert_eq!(acl.completed(&completed_event(&[(0x40, 2)])).0, None);
        assert_eq!(
            acl.completed(&completed_event(&[(0x40, 1)])).0,
            Some(completed_event(&[(0x40, 1)]))
        );
    }

    /// LE with no buffers of its own shares the classic ones.
    #[test]
    fn le_without_buffers_of_its_own_shares_the_classic_ones() {
        let mut acl = Acl::default();
        acl.classic_buffers(&[0xfd, 0x03, 0xff, 1, 0, 0, 0]);
        acl.le_buffers(&[0, 0, 0]);
        acl.open(0x0b, Transport::Classic);
        acl.open(0x40, Transport::Le);
        assert_eq!(queued(acl.send(&packet(0x0b, 4))).len(), 1);
        assert!(queued(acl.send(&packet(0x40, 4))).is_empty());
        let (_, sent) = acl.completed(&completed_event(&[(0x0b, 1)]));
        assert_eq!(sent, [packet(0x40, 4)]);
    }

    /// A disconnection frees the connection's buffers and drops what waits
    /// for it; a handle not lent is the shadow's; a reset frees everything.
    #[test]
    fn a_disconnection_frees_its_buffers_and_drops_what_waits() {
        let mut acl = Acl::default();
        acl.classic_buffers(&[0xfd, 0x03, 0xff, 1, 0, 0, 0]);
        acl.open(0x0b, Transport::Classic);
        acl.open(0x0c, Transport::Classic);
        queued(acl.send(&packet(0x0b, 4)));
        queued(acl.send(&packet(0x0b, 5)));
        queued(acl.send(&packet(0x0c, 6)));
        assert_eq!(acl.close(0x0b), [packet(0x0c, 6)]);
        assert_eq!(acl.waiting(), 0);
        assert_eq!(acl.send(&packet(0x0b, 4)), Taken::NotLent);
        // Completions for a closed handle return nothing twice.
        assert_eq!(acl.completed(&completed_event(&[(0x0b, 1)])).0, None);
        acl.reset();
        assert!(!acl.knows(0x0c));
        acl.open(0x0d, Transport::Classic);
        assert_eq!(queued(acl.send(&packet(0x0d, 1))).len(), 1);
    }

    /// The controller's data reach the guest only for a connection it was
    /// told of; a malformed completion changes nothing.
    #[test]
    fn the_controllers_data_reach_the_guest_only_for_its_connections() {
        let mut acl = Acl::default();
        acl.open(0x0b, Transport::Classic);
        assert!(acl.from_chip(&packet(0x0b, 3)));
        assert!(!acl.from_chip(&packet(0x0c, 3)));
        assert_eq!(acl.counters().dropped_in, 1);
        assert_eq!(acl.completed(&[0x13, 5, 2, 0x0b, 0, 1, 0]), (None, vec![]));
    }

    /// A queue that would overflow drops the packet whole.
    #[test]
    fn a_full_queue_drops_the_packet() {
        let mut acl = Acl::default();
        acl.classic_buffers(&[1, 0, 0xff, 1, 0, 0, 0]);
        acl.open(0x0b, Transport::Classic);
        queued(acl.send(&packet(0x0b, QUEUE_FRAGMENTS)));
        assert_eq!(acl.send(&packet(0x0b, 2)), Taken::Dropped);
        assert_eq!(acl.counters().dropped_out, 1);
    }

    /// Connections past [`CONNECTIONS`] are not followed.
    #[test]
    fn connections_past_the_bound_are_not_followed() {
        let mut acl = Acl::default();
        for handle in 0..CONNECTIONS as u16 {
            assert!(acl.open(handle, Transport::Le));
        }
        assert!(!acl.open(0x100, Transport::Le));
        assert_eq!(acl.handles().len(), CONNECTIONS);
    }
}
