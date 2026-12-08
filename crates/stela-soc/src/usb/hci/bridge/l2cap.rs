//! The profiles a lent connection opens, in the pairing log: each L2CAP
//! signalling command on a classic connection (`l2cap:`), its channel's
//! protocol, its identifiers and its result, and each AVDTP signal on the
//! connection's AVDTP signalling channel (`avdtp:`), the signal and whether
//! it was a command, an accept or a reject. Headphones that pair and then
//! drop the link show here how far macOS got: an SDP search, AVDTP's
//! discovery and configuration, the stream's open and start, or a request
//! no one answered. Only headers are read: channel identifiers, protocol
//! numbers, result and error codes, never a byte of anyone's data.
//!
//! Evidence: Bluetooth Core v5.4 Vol 3 Part A 4 (signalling commands) and
//! the Assigned Numbers' PSMs; AVDTP 1.3 8.4-8.5 (signalling header) and
//! 8.6-8.21 (signal identifiers).
use super::notes::Note;
use alloc::{format, string::String, vec::Vec};

/// The BR/EDR signalling channel (Vol 3 Part A 2.1).
const SIGNALLING: u16 = 0x0001;
/// AVDTP's PSM: its first channel on a connection is the signalling one.
const AVDTP: u16 = 0x0019;
/// AVDTP requests and channels the log follows; older ones are let go.
const FOLLOWED: usize = 16;

fn u16_at(p: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*p.get(at)?, *p.get(at + 1)?]))
}

/// The protocol a PSM names, for the line.
fn protocol(psm: u16) -> &'static str {
    match psm {
        0x0001 => " (SDP)",
        0x0003 => " (RFCOMM)",
        0x000f => " (BNEP)",
        0x0011 => " (HID control)",
        0x0013 => " (HID interrupt)",
        0x0017 => " (AVCTP)",
        0x0019 => " (AVDTP)",
        0x001b => " (AVCTP browsing)",
        0x001f => " (ATT)",
        _ => "",
    }
}

/// An AVDTP signal's name (AVDTP 1.3 8.5).
fn signal(id: u8) -> Option<&'static str> {
    Some(match id {
        0x01 => "discover",
        0x02 => "get capabilities",
        0x03 => "set configuration",
        0x04 => "get configuration",
        0x05 => "reconfigure",
        0x06 => "open",
        0x07 => "start",
        0x08 => "close",
        0x09 => "suspend",
        0x0a => "abort",
        0x0b => "security control",
        0x0c => "get all capabilities",
        0x0d => "delay report",
        _ => return None,
    })
}

/// The AVDTP requests and signalling channels of the connections.
#[derive(Debug, Clone, Default)]
pub struct Signals {
    /// AVDTP connection requests not yet answered: handle, whether the
    /// guest asked, and the asker's channel identifier.
    asked: Vec<(u16, bool, u16)>,
    /// AVDTP signalling channels: handle, the guest's channel identifier
    /// and the peer's.
    channels: Vec<(u16, u16, u16)>,
}

impl Signals {
    /// The lines for an ACL `packet` of a connection, sent by the guest
    /// (`from_guest`) or the peer: none but for a start fragment on the
    /// signalling channel or an AVDTP signalling channel.
    pub fn packet(&mut self, from_guest: bool, packet: &[u8]) -> Vec<Note> {
        let Some(header) = u16_at(packet, 0) else {
            return Vec::new();
        };
        // A continuing fragment (boundary 01) has no L2CAP header.
        let (Some(length), Some(channel)) = (u16_at(packet, 4), u16_at(packet, 6)) else {
            return Vec::new();
        };
        if header >> 12 & 0b11 == 0b01 {
            return Vec::new();
        }
        let handle = header & 0x0fff;
        let payload = &packet[8..];
        let payload = &payload[..payload.len().min(usize::from(length))];
        let side = if from_guest { "guest" } else { "peer" };
        if channel == SIGNALLING {
            let mut lines = Vec::new();
            let mut rest = payload;
            while let [code, _, low, high, ref tail @ ..] = *rest {
                let length = usize::from(u16::from_le_bytes([low, high])).min(tail.len());
                let (data, after) = tail.split_at(length);
                rest = after;
                if let Some(line) = self.command(from_guest, handle, code, data) {
                    lines.push(Note(format!(
                        "l2cap: from the {side} handle={handle:#06x} {line}"
                    )));
                }
            }
            return lines;
        }
        // The receiver's channel identifier is the one in the header.
        let avdtp = self.channels.iter().any(|&(h, guest, peer)| {
            h == handle && channel == if from_guest { peer } else { guest }
        });
        if !avdtp {
            return Vec::new();
        }
        avdtp_line(payload)
            .map(|line| {
                Note(format!(
                    "avdtp: from the {side} handle={handle:#06x} {line}"
                ))
            })
            .into_iter()
            .collect()
    }

    /// The connection `handle` closed: its channels are gone.
    pub fn closed(&mut self, handle: u16) {
        self.asked.retain(|a| a.0 != handle);
        self.channels.retain(|c| c.0 != handle);
    }

    /// Every connection is gone.
    pub fn forget(&mut self) {
        self.asked.clear();
        self.channels.clear();
    }

    /// The line for one signalling command, following AVDTP's channels.
    fn command(&mut self, from_guest: bool, handle: u16, code: u8, p: &[u8]) -> Option<String> {
        let at = |n| u16_at(p, n).unwrap_or(0);
        Some(match code {
            0x01 => format!("command reject reason={:#06x}", at(0)),
            0x02 => {
                let (psm, source) = (at(0), at(2));
                let open = self.channels.iter().any(|c| c.0 == handle);
                if psm == AVDTP && !open {
                    if self.asked.len() >= FOLLOWED {
                        self.asked.remove(0);
                    }
                    self.asked.push((handle, from_guest, source));
                }
                format!(
                    "connection request psm={psm:#06x}{} source={source:#06x}",
                    protocol(psm)
                )
            }
            0x03 => {
                let (destination, source, result) = (at(0), at(2), at(4));
                self.answered(from_guest, handle, destination, source, result);
                format!(
                    "connection response destination={destination:#06x} source={source:#06x} \
                     result={result:#06x}{} status={:#06x}",
                    match result {
                        0x0000 => " (success)",
                        0x0001 => " (pending)",
                        0x0002 => " (psm not supported)",
                        0x0003 => " (security block)",
                        0x0004 => " (no resources)",
                        _ => "",
                    },
                    at(6)
                )
            }
            0x04 => format!(
                "configure request destination={:#06x} flags={:#06x} options={} bytes",
                at(0),
                at(2),
                p.len().saturating_sub(4)
            ),
            0x05 => format!(
                "configure response source={:#06x} flags={:#06x} result={:#06x}",
                at(0),
                at(2),
                at(4)
            ),
            0x06 | 0x07 => {
                let (destination, source) = (at(0), at(2));
                // The request names the receiver's channel first.
                let (guest, peer) = match (code, from_guest) {
                    (0x06, true) | (0x07, false) => (source, destination),
                    _ => (destination, source),
                };
                self.channels
                    .retain(|c| !(c.0 == handle && c.1 == guest && c.2 == peer));
                let name = if code == 0x06 { "request" } else { "response" };
                format!("disconnection {name} destination={destination:#06x} source={source:#06x}")
            }
            // Echoes keep a link alive and say nothing of its profiles.
            0x08 | 0x09 => return None,
            0x0a => format!("information request type={:#06x}", at(0)),
            0x0b => format!(
                "information response type={:#06x} result={:#06x}",
                at(0),
                at(2)
            ),
            _ => format!("command {code:#04x}"),
        })
    }

    /// A connection response: an AVDTP request it accepts opens the
    /// connection's AVDTP signalling channel.
    fn answered(
        &mut self,
        from_guest: bool,
        handle: u16,
        destination: u16,
        source: u16,
        result: u16,
    ) {
        // The asker's identifier is the response's source; the asker was
        // the other side.
        let Some(index) = self.asked.iter().position(|&(h, guest_asked, asker)| {
            h == handle && guest_asked != from_guest && asker == source
        }) else {
            return;
        };
        match result {
            // Pending: the final response follows.
            0x0001 => {}
            0x0000 => {
                self.asked.remove(index);
                let (guest, peer) = if from_guest {
                    (destination, source)
                } else {
                    (source, destination)
                };
                if self.channels.len() >= FOLLOWED {
                    self.channels.remove(0);
                }
                self.channels.push((handle, guest, peer));
            }
            _ => {
                self.asked.remove(index);
            }
        }
    }
}

/// An AVDTP signalling message's line (AVDTP 1.3 8.4): the signal of a
/// single or start packet, its message type, and a reject's error code.
fn avdtp_line(p: &[u8]) -> Option<String> {
    let first = *p.first()?;
    let id_at = match first >> 2 & 0b11 {
        // Single packet: the signal follows the header byte.
        0b00 => 1,
        // Start packet: after the packet count.
        0b01 => 2,
        // Continue and end packets carry no signal.
        _ => return None,
    };
    let id = *p.get(id_at)? & 0x3f;
    let name = signal(id).unwrap_or("signal");
    let kind = match first & 0b11 {
        0b00 => "command",
        0b01 => "general reject",
        0b10 => "accept",
        _ => "reject",
    };
    let mut line = format!("{name} {kind}");
    if first & 0b11 == 0b11 {
        // Set Configuration and Reconfigure name a category, Start and
        // Suspend a stream endpoint, before the error code.
        let error = match id {
            0x03 | 0x05 | 0x07 | 0x09 => p.get(id_at + 2),
            _ => p.get(id_at + 1),
        };
        if let Some(error) = error {
            line.push_str(&format!(" error={error:#04x}"));
        }
    }
    if signal(id).is_none() {
        line.push_str(&format!(" id={id:#04x}"));
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{string::ToString, vec};

    /// An L2CAP frame on `channel` of connection 0x0033, a start fragment.
    fn frame(channel: u16, payload: &[u8]) -> Vec<u8> {
        let mut packet = (0x0033u16 | 0x2000).to_le_bytes().to_vec();
        packet.extend_from_slice(&((payload.len() + 4) as u16).to_le_bytes());
        packet.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        packet.extend_from_slice(&channel.to_le_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    /// A signalling command.
    fn signalling(code: u8, data: &[u8]) -> Vec<u8> {
        let mut command = vec![code, 1];
        command.extend_from_slice(&(data.len() as u16).to_le_bytes());
        command.extend_from_slice(data);
        frame(SIGNALLING, &command)
    }

    fn lines(signals: &mut Signals, from_guest: bool, packet: &[u8]) -> Vec<String> {
        signals
            .packet(from_guest, packet)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// The guest opens AVDTP's signalling channel; the peer's discovery
    /// and the guest's answer are lines, the media channel's packets and a
    /// continuing fragment none, and the channel's end stops them.
    #[test]
    fn avdtps_signalling_channel_is_followed_and_its_signals_named() {
        let mut signals = Signals::default();
        assert_eq!(
            lines(&mut signals, true, &signalling(0x02, &[0x19, 0, 0x40, 0])),
            [
                "l2cap: from the guest handle=0x0033 connection request psm=0x0019 (AVDTP) \
              source=0x0040"
            ]
        );
        assert_eq!(
            lines(
                &mut signals,
                false,
                &signalling(0x03, &[0x41, 0, 0x40, 0, 0, 0, 0, 0])
            ),
            [
                "l2cap: from the peer handle=0x0033 connection response destination=0x0041 \
              source=0x0040 result=0x0000 (success) status=0x0000"
            ]
        );
        // The peer sends to the guest's 0x0040, the guest to its 0x0041.
        assert_eq!(
            lines(&mut signals, false, &frame(0x0040, &[0x10, 0x01])),
            ["avdtp: from the peer handle=0x0033 discover command"]
        );
        assert_eq!(
            lines(
                &mut signals,
                true,
                &frame(0x0041, &[0x13, 0x03, 0x04, 0x29])
            ),
            ["avdtp: from the guest handle=0x0033 set configuration reject error=0x29"]
        );
        assert!(lines(&mut signals, true, &frame(0x0040, &[0x10, 0x01])).is_empty());
        let mut continuing = frame(0x0041, &[0x10, 0x01]);
        continuing[1] = 0x10;
        assert!(lines(&mut signals, true, &continuing).is_empty());
        // A second AVDTP channel is the media one: its packets are music.
        lines(&mut signals, true, &signalling(0x02, &[0x19, 0, 0x42, 0]));
        lines(
            &mut signals,
            false,
            &signalling(0x03, &[0x43, 0, 0x42, 0, 0, 0, 0, 0]),
        );
        assert!(lines(&mut signals, true, &frame(0x0043, &[0x80, 0x60])).is_empty());
        assert_eq!(
            lines(&mut signals, false, &signalling(0x06, &[0x40, 0, 0x41, 0])),
            [
                "l2cap: from the peer handle=0x0033 disconnection request destination=0x0040 \
              source=0x0041"
            ]
        );
        assert!(lines(&mut signals, false, &frame(0x0040, &[0x10, 0x01])).is_empty());
    }

    /// A request refused, information exchanges and several commands in
    /// one frame; echoes and other channels say nothing.
    #[test]
    fn signalling_commands_show_their_identifiers_and_results() {
        let mut signals = Signals::default();
        let mut two = signalling(0x0a, &[0x02, 0]);
        let second = [0x0b, 2, 8, 0, 0x02, 0, 0, 0, 0xb8, 0x02, 0, 0];
        two.extend_from_slice(&second);
        let length = (two.len() - 4) as u16;
        two[2..4].copy_from_slice(&length.to_le_bytes());
        two[4..6].copy_from_slice(&(length - 4).to_le_bytes());
        assert_eq!(
            lines(&mut signals, true, &two),
            [
                "l2cap: from the guest handle=0x0033 information request type=0x0002",
                "l2cap: from the guest handle=0x0033 information response type=0x0002 \
                 result=0x0000"
            ]
        );
        assert_eq!(
            lines(&mut signals, false, &signalling(0x02, &[0x19, 0, 0x50, 0])).len(),
            1
        );
        assert_eq!(
            lines(
                &mut signals,
                true,
                &signalling(0x03, &[0, 0, 0x50, 0, 3, 0, 0, 0])
            ),
            [
                "l2cap: from the guest handle=0x0033 connection response destination=0x0000 \
              source=0x0050 result=0x0003 (security block) status=0x0000"
            ]
        );
        assert!(signals.asked.is_empty() && signals.channels.is_empty());
        assert!(lines(&mut signals, true, &signalling(0x08, &[1, 2])).is_empty());
        assert!(lines(&mut signals, true, &frame(0x0004, &[0x0a, 1, 0])).is_empty());
        assert_eq!(
            lines(&mut signals, false, &signalling(0x01, &[0x02, 0])),
            ["l2cap: from the peer handle=0x0033 command reject reason=0x0002"]
        );
        // Truncated frames never panic.
        for length in 0..12 {
            let packet = signalling(0x03, &[0x41, 0, 0x40, 0, 0, 0, 0, 0]);
            signals.packet(false, &packet[..length]);
        }
    }
}
