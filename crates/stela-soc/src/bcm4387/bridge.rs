//! The guest's frames on the host's own Wi-Fi station, which the boot's
//! network service keeps joined to the network the guest chose
//! (`stela_driver_net::wifi`, [`super::host`]).
//!
//! The guest may give its interface another address (macOS's private Wi-Fi
//! address): frames from that address leave with the host station's, and
//! frames to the host station's arrive with the guest's, ARP's hardware
//! addresses included, and a guest DHCP request asks for a broadcast reply,
//! which is how a network answers a client whose address the access point
//! does not know. The request's client hardware address is the station's
//! too, as switches that check it against the frame's want, and the reply's
//! is the guest's again. IPv6's neighbor discovery carries the station's
//! address in its link-layer address options.
const ETHERTYPE_ARP: u16 = 0x0806;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_IPV6: u16 = 0x86dd;
/// DHCP's client and server ports, and the client hardware address in its
/// message.
const DHCP_CLIENT: u16 = 68;
const DHCP_SERVER: u16 = 67;
const DHCP_CHADDR: usize = 28;

fn ethertype(frame: &[u8]) -> Option<u16> {
    frame
        .get(12..14)
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// A frame the guest sent, as the host station sends it.
pub fn outgoing(frame: &mut [u8], guest: [u8; 6], host: [u8; 6]) {
    if guest == host || frame.len() < 14 || frame[6..12] != guest {
        return;
    }
    frame[6..12].copy_from_slice(&host);
    match ethertype(frame) {
        // ARP's sender hardware address.
        Some(ETHERTYPE_ARP) if frame.len() >= 28 && frame[22..28] == guest => {
            frame[22..28].copy_from_slice(&host);
        }
        Some(ETHERTYPE_IPV4) => {
            if let Some(message) = dhcp(frame, (DHCP_CLIENT, DHCP_SERVER), guest, host) {
                // BOOTP's broadcast flag (RFC 2131 section 4.1).
                frame[message + 10] |= 0x80;
            }
        }
        Some(ETHERTYPE_IPV6) => neighbor_discovery(frame, guest, host),
        _ => {}
    }
}

/// A frame for the host station, as the guest receives it.
pub fn incoming(frame: &mut [u8], guest: [u8; 6], host: [u8; 6]) {
    if guest == host || frame.len() < 14 {
        return;
    }
    if frame[..6] == host {
        frame[..6].copy_from_slice(&guest);
    }
    // ARP's target hardware address.
    if ethertype(frame) == Some(ETHERTYPE_ARP) && frame.len() >= 38 && frame[32..38] == host {
        frame[32..38].copy_from_slice(&guest);
    }
    if ethertype(frame) == Some(ETHERTYPE_IPV4) {
        dhcp(frame, (DHCP_SERVER, DHCP_CLIENT), host, guest);
    }
}

/// Where the DHCP message of a frame between `ports` starts, its client
/// hardware address changed from `from` to `to` and its UDP checksum
/// dropped, which IPv4 allows (RFC 768); none for any other frame.
fn dhcp(frame: &mut [u8], ports: (u16, u16), from: [u8; 6], to: [u8; 6]) -> Option<usize> {
    let version = *frame.get(14)?;
    let udp = 14 + usize::from(version & 0xf) * 4;
    let message = udp + 8;
    // A later fragment has no UDP header.
    let fragment = u16::from_be_bytes([*frame.get(20)?, *frame.get(21)?]) & 0x1fff;
    if version >> 4 != 4
        || fragment != 0
        || frame.get(23) != Some(&17)
        || frame.len() < message + DHCP_CHADDR + 6
    {
        return None;
    }
    let port = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]);
    if (port(udp), port(udp + 2)) != ports {
        return None;
    }
    let address = &mut frame[message + DHCP_CHADDR..][..6];
    if *address == from {
        address.copy_from_slice(&to);
    }
    frame[udp + 6..udp + 8].fill(0);
    Some(message)
}

/// Change `from` to `to` in the link-layer address options (RFC 4861
/// section 4.6.1) of a router solicitation, a neighbor solicitation or a
/// neighbor advertisement, and its checksum with them.
fn neighbor_discovery(frame: &mut [u8], from: [u8; 6], to: [u8; 6]) {
    const ICMPV6: usize = 14 + 40;
    if frame.get(20) != Some(&58) {
        return;
    }
    let mut option = match frame.get(ICMPV6) {
        Some(133) => ICMPV6 + 8,
        Some(135 | 136) => ICMPV6 + 24,
        _ => return,
    };
    while let Some(&[kind, units]) = frame.get(option..option + 2) {
        if units == 0 {
            return;
        }
        if matches!(kind, 1 | 2) && frame.get(option + 2..option + 8) == Some(&from[..]) {
            // RFC 1624: HC' = ~(~HC + ~m + m').
            let word = |bytes: &[u8]| u32::from(u16::from_be_bytes([bytes[0], bytes[1]]));
            let mut sum = 0xffff ^ word(&frame[ICMPV6 + 2..]);
            for (old, new) in from.chunks(2).zip(to.chunks(2)) {
                sum += (0xffff ^ word(old)) + word(new);
            }
            while sum >> 16 != 0 {
                sum = (sum & 0xffff) + (sum >> 16);
            }
            frame[ICMPV6 + 2..ICMPV6 + 4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
            frame[option + 2..option + 8].copy_from_slice(&to);
        }
        option += usize::from(units) * 8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const GUEST: [u8; 6] = [0x5a, 1, 2, 3, 4, 5];
    const HOST: [u8; 6] = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];

    #[test]
    fn the_guests_private_address_leaves_and_arrives_as_the_hosts() {
        let mut arp = vec![0xff; 6];
        arp.extend_from_slice(&GUEST);
        arp.extend_from_slice(&[0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 1]);
        arp.extend_from_slice(&GUEST);
        arp.extend_from_slice(&[0; 14]);
        outgoing(&mut arp, GUEST, HOST);
        assert_eq!(&arp[6..12], &HOST);
        assert_eq!(&arp[22..28], &HOST);
        let mut reply = HOST.to_vec();
        reply.extend_from_slice(&[0xa0; 6]);
        reply.extend_from_slice(&[0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 2]);
        reply.extend_from_slice(&[0xa0; 10]);
        reply.extend_from_slice(&HOST);
        reply.extend_from_slice(&[0; 4]);
        incoming(&mut reply, GUEST, HOST);
        assert_eq!(&reply[..6], &GUEST);
        assert_eq!(&reply[32..38], &GUEST);
    }

    #[test]
    fn a_dhcp_request_asks_for_a_broadcast_reply() {
        let mut frame = vec![0xff; 6];
        frame.extend_from_slice(&GUEST);
        frame.extend_from_slice(&[0x08, 0x00]);
        let mut ip = vec![
            0x45, 0, 0, 0, 0, 0, 0, 0, 64, 17, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255,
        ];
        ip.extend_from_slice(&[0, 68, 0, 67, 0, 0, 0x12, 0x34]);
        ip.extend_from_slice(&[1, 1, 6, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
        ip.extend_from_slice(&[0; 16]);
        ip.extend_from_slice(&GUEST);
        frame.extend_from_slice(&ip);
        outgoing(&mut frame, GUEST, HOST);
        let udp = 14 + 20;
        assert_eq!(frame[udp + 8 + 10], 0x80);
        assert_eq!(&frame[udp + 6..udp + 8], &[0, 0]);
        assert_eq!(&frame[udp + 8 + 28..], &HOST);
        // The reply, from the server's port, has the guest's again.
        frame[udp..udp + 4].copy_from_slice(&[0, 67, 0, 68]);
        incoming(&mut frame, GUEST, HOST);
        assert_eq!(&frame[udp + 8 + 28..], &GUEST);
    }

    /// A neighbor solicitation leaves with the station's address in its
    /// option and a checksum that still holds.
    #[test]
    fn neighbor_discovery_carries_the_hosts_address() {
        let sum = |frame: &[u8]| {
            let mut sum = (frame.len() - 54 + 58) as u32;
            for pair in frame[22..].chunks(2) {
                sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
            }
            while sum >> 16 != 0 {
                sum = (sum & 0xffff) + (sum >> 16);
            }
            !(sum as u16)
        };
        let mut frame = vec![0x33, 0x33, 0xff, 0, 0, 1];
        frame.extend_from_slice(&GUEST);
        frame.extend_from_slice(&[0x86, 0xdd, 0x60, 0, 0, 0, 0, 32, 58, 255]);
        frame.extend_from_slice(&[0xfe; 32]);
        frame.extend_from_slice(&[135, 0, 0, 0, 0, 0, 0, 0]);
        frame.extend_from_slice(&[0xfe; 16]);
        frame.extend_from_slice(&[1, 1]);
        frame.extend_from_slice(&GUEST);
        let checksum = sum(&frame).to_be_bytes();
        frame[56..58].copy_from_slice(&checksum);
        assert_eq!(sum(&frame), 0);
        outgoing(&mut frame, GUEST, HOST);
        assert_eq!(&frame[80..], &HOST);
        assert_eq!(sum(&frame), 0);
    }
}
