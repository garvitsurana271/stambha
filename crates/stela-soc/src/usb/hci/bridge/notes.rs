//! The pairing log of a lent controller: one line for each step of a
//! connection, pairing or encryption that crosses the bridge, so a tester's
//! boot log shows how far a pairing got and what failed it. A line names
//! the step, its status, the connection handle and the peer's address as
//! the capture masks one (`super::super::capture`): its vendor half and
//! last byte, the middle hidden. Keys, PIN codes, passkeys, numeric
//! comparison values and SMP's confirm and random values are never named,
//! only that the step happened; an IO capability exchange shows the
//! capabilities and authentication requirements, which say what pairing
//! the two sides chose and nothing of anyone.
//!
//! An audio or phone link's upkeep has its own lines (`link:`): sniff in
//! and out, role switch, flush timeout, the mode and role changes; a voice
//! link the bridge refused one (`voice:`); the connections' data one
//! (`data:`) at each fourfold of the guest's packets, so a boot log shows
//! whether music reached the controller; and bluetoothd's bring-up after a
//! session that came up and ended with no reset one (`session:`).
//!
//! Evidence: Bluetooth Core v5.4 Vol 4 Part E 7.1 and 7.8 (commands), 7.7
//! (events), Vol 3 Part H 3.3-3.6 (SMP codes, IO capabilities, reasons).
use super::acl;
use alloc::{format, string::String};
use core::fmt;
use stela_contracts::masked::Mac;

/// Lines a boot's bridge logs; then one line says the log ended.
pub const NOTES: usize = 512;

/// One line of the pairing log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note(pub(super) String);

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Note {
    /// The line that ends a boot's pairing log.
    pub(super) fn ended() -> Self {
        Self(format!(
            "pairing log ends after {NOTES} lines for this boot"
        ))
    }
}

/// An address in HCI order (least significant byte first), shown as the
/// capture shows it: `5a:4b:3c:..:..:01`.
pub fn peer(address: &[u8]) -> String {
    let mut shown = [0; 6];
    for (to, from) in shown.iter_mut().zip(address.iter().rev()) {
        *to = *from;
    }
    format!("{}", Mac(&shown))
}

fn u16_at(p: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([p[at], p[at + 1]])
}

/// The commands the log names, with how their parameters begin.
fn command_name(opcode: u16) -> Option<&'static str> {
    Some(match opcode {
        0x0405 => "create connection",
        0x0406 => "disconnect",
        0x0408 => "create connection cancel",
        0x0409 => "accept connection",
        0x040a => "reject connection",
        0x040b => "link key reply",
        0x040c => "link key negative reply",
        0x040d => "pin code reply",
        0x040e => "pin code negative reply",
        0x0411 => "authentication requested",
        0x0413 => "set connection encryption",
        0x042b => "io capability reply",
        0x042c => "user confirmation reply",
        0x042d => "user confirmation negative reply",
        0x042e => "user passkey reply",
        0x042f => "user passkey negative reply",
        0x0434 => "io capability negative reply",
        0x0c1a => "write scan enable",
        0x0803 => "sniff mode",
        0x0804 => "exit sniff mode",
        0x0807 => "qos setup",
        0x080b => "switch role",
        0x0810 => "flow specification",
        0x0811 => "sniff subrating",
        0x0c08 => "flush",
        0x0c28 => "write automatic flush timeout",
        0x200d => "le create connection",
        0x200e => "le create connection cancel",
        0x2011 => "le accept list add",
        0x2012 => "le accept list remove",
        0x2013 => "le connection update",
        0x2019 => "le start encryption",
        0x201a => "le long term key reply",
        0x201b => "le long term key negative reply",
        _ => return None,
    })
}

/// The line for the guest's command `packet`, which the controller answered
/// with `status`; `None` for one the log does not name.
pub fn command(packet: &[u8], status: u8) -> Option<Note> {
    let opcode = u16_at(packet, 0);
    let name = command_name(opcode)?;
    let p = &packet[3..];
    // A link's upkeep, for audio and phones, is no pairing step.
    let group = match opcode {
        0x0803 | 0x0804 | 0x0807 | 0x080b | 0x0810 | 0x0811 | 0x0c08 | 0x0c28 => "link",
        _ => "pair",
    };
    let detail = match opcode {
        // An address first, and a plain byte after it for some.
        0x0405 | 0x0408 | 0x040b | 0x040c | 0x040d | 0x040e | 0x042c | 0x042d | 0x042e | 0x042f
            if p.len() >= 6 =>
        {
            format!(" peer={}", peer(&p[..6]))
        }
        0x0409 if p.len() >= 7 => format!(" peer={} role={}", peer(&p[..6]), p[6]),
        0x040a | 0x0434 if p.len() >= 7 => {
            format!(" peer={} reason={:#04x}", peer(&p[..6]), p[6])
        }
        0x042b if p.len() >= 9 => format!(
            " peer={} io={} oob={} auth={:#04x}",
            peer(&p[..6]),
            p[6],
            p[7],
            p[8]
        ),
        0x0406 if p.len() >= 3 => {
            format!(" handle={:#06x} reason={:#04x}", u16_at(p, 0), p[2])
        }
        0x0413 if p.len() >= 3 => format!(" handle={:#06x} on={}", u16_at(p, 0), p[2]),
        0x0411 | 0x2013 | 0x2019 | 0x201a | 0x201b if p.len() >= 2 => {
            format!(" handle={:#06x}", u16_at(p, 0))
        }
        0x0c1a if !p.is_empty() => format!(" value={}", p[0]),
        // Sniff Mode: the interval's range, in slots.
        0x0803 if p.len() >= 6 => format!(
            " handle={:#06x} interval={}-{} slots",
            u16_at(p, 0),
            u16_at(p, 4),
            u16_at(p, 2)
        ),
        0x080b if p.len() >= 7 => format!(" peer={} role={}", peer(&p[..6]), p[6]),
        0x0c28 if p.len() >= 4 => {
            format!(" handle={:#06x} timeout={}", u16_at(p, 0), u16_at(p, 2))
        }
        0x0804 | 0x0807 | 0x0810 | 0x0811 | 0x0c08 if p.len() >= 2 => {
            format!(" handle={:#06x}", u16_at(p, 0))
        }
        0x200d if p.len() >= 13 => format!(
            " filter={} peer_type={} peer={} own_type={}",
            p[4],
            p[5],
            peer(&p[6..12]),
            p[12]
        ),
        0x2011 | 0x2012 if p.len() >= 7 => {
            format!(" peer_type={} peer={}", p[0], peer(&p[1..7]))
        }
        _ => String::new(),
    };
    Some(Note(format!(
        "{group}: {name}{detail}, answered status {status:#04x}"
    )))
}

/// The line for the controller's event, which the guest got; `None` for
/// one the log does not name.
pub fn event(event: &[u8]) -> Option<Note> {
    let (&code, p) = event.split_first()?;
    let p = p.get(1..)?;
    let line = match code {
        0x03 if p.len() >= 11 => format!(
            "connection complete status={:#04x} handle={:#06x} peer={} link={} encryption={}",
            p[0],
            u16_at(p, 1),
            peer(&p[3..9]),
            p[9],
            p[10]
        ),
        0x04 if p.len() >= 10 => format!(
            "connection request peer={} class={:02x}{:02x}{:02x} link={}",
            peer(&p[..6]),
            p[8],
            p[7],
            p[6],
            p[9]
        ),
        0x05 if p.len() >= 4 => format!(
            "disconnection complete status={:#04x} handle={:#06x} reason={:#04x}",
            p[0],
            u16_at(p, 1),
            p[3]
        ),
        0x06 if p.len() >= 3 => format!(
            "authentication complete status={:#04x} handle={:#06x}",
            p[0],
            u16_at(p, 1)
        ),
        0x08 if p.len() >= 4 => format!(
            "encryption change status={:#04x} handle={:#06x} on={}",
            p[0],
            u16_at(p, 1),
            p[3]
        ),
        0x30 if p.len() >= 3 => format!(
            "encryption key refresh complete status={:#04x} handle={:#06x}",
            p[0],
            u16_at(p, 1)
        ),
        0x16 if p.len() >= 6 => format!("pin code request peer={}", peer(&p[..6])),
        0x17 if p.len() >= 6 => format!("link key request peer={}", peer(&p[..6])),
        // The key (16 bytes) stays hidden; its type follows it.
        0x18 if p.len() >= 23 => format!(
            "link key notification peer={} key_type={}",
            peer(&p[..6]),
            p[22]
        ),
        0x31 if p.len() >= 6 => format!("io capability request peer={}", peer(&p[..6])),
        0x32 if p.len() >= 9 => format!(
            "io capability response peer={} io={} oob={} auth={:#04x}",
            peer(&p[..6]),
            p[6],
            p[7],
            p[8]
        ),
        // The value to compare stays hidden.
        0x33 if p.len() >= 6 => format!("user confirmation request peer={}", peer(&p[..6])),
        0x34 if p.len() >= 6 => format!("user passkey request peer={}", peer(&p[..6])),
        // The passkey stays hidden.
        0x3b if p.len() >= 6 => format!("user passkey notification peer={}", peer(&p[..6])),
        0x36 if p.len() >= 7 => format!(
            "simple pairing complete status={:#04x} peer={}",
            p[0],
            peer(&p[1..7])
        ),
        0x3e => le_event(p)?,
        0x12 | 0x14 => return link_event(code, p),
        _ => return None,
    };
    Some(Note(format!("pair: {line}")))
}

/// A link's Role Change or Mode Change line, `p` its parameters.
fn link_event(code: u8, p: &[u8]) -> Option<Note> {
    let line = match code {
        0x12 if p.len() >= 8 => format!(
            "role change status={:#04x} peer={} role={}",
            p[0],
            peer(&p[1..7]),
            match p[7] {
                0 => "central",
                _ => "peripheral",
            }
        ),
        0x14 if p.len() >= 6 => format!(
            "mode change status={:#04x} handle={:#06x} mode={} interval={} slots",
            p[0],
            u16_at(p, 1),
            match p[3] {
                0 => "active",
                1 => "hold",
                2 => "sniff",
                _ => "other",
            },
            u16_at(p, 4)
        ),
        _ => return None,
    };
    Some(Note(format!("link: {line}")))
}

/// The line for a voice link of `link` type (0 SCO, 2 eSCO) that `address`
/// asked for, which the bridge refused on the controller.
pub fn voice_refused(address: &[u8], link: u8) -> Note {
    let kind = match link {
        0 => "SCO",
        _ => "eSCO",
    };
    Note(format!(
        "voice: peer={} asked for a voice link ({kind}), for calls or its microphone; \
         refused, as voice is not carried to macOS yet: it plays music (A2DP) and works \
         without its microphone",
        peer(address)
    ))
}

/// The line for the connections' data so far.
pub fn data(acl: &acl::Counters) -> Note {
    Note(format!(
        "data: macOS sent {} packets to its connections through the controller ({} pieces), \
         got {}; dropped {} going out, {} coming in (music to headphones flows this way)",
        acl.packets_out, acl.to_chip, acl.to_guest, acl.dropped_out, acl.dropped_in
    ))
}

/// The line for bluetoothd's `count`th bring-up this boot after a session
/// that came up and that it left with no reset (`Counters::late_restarts`).
pub fn late_restart(count: u64) -> Note {
    Note(format!(
        "session: bluetoothd began the controller's bring-up again after a session that \
         came up (its LE scan or a connection ran) and ended with no reset ({count} this \
         boot): it ended while it ran, which is no rejection of the bring-up, so the \
         controller stays lent"
    ))
}

/// An LE Meta event's line, `p` from its subevent.
fn le_event(p: &[u8]) -> Option<String> {
    let (&subevent, p) = p.split_first()?;
    Some(match subevent {
        // LE (Enhanced) Connection Complete: status, handle, role, peer
        // type, peer.
        0x01 | 0x0a if p.len() >= 11 => format!(
            "le connection complete status={:#04x} handle={:#06x} role={} peer_type={} peer={}",
            p[0],
            u16_at(p, 1),
            p[3],
            p[4],
            peer(&p[5..11])
        ),
        0x03 if p.len() >= 3 => format!(
            "le connection update complete status={:#04x} handle={:#06x}",
            p[0],
            u16_at(p, 1)
        ),
        0x04 if p.len() >= 3 => format!(
            "le remote features complete status={:#04x} handle={:#06x}",
            p[0],
            u16_at(p, 1)
        ),
        // The random number and diversifier stay hidden.
        0x05 if p.len() >= 2 => format!("le long term key request handle={:#06x}", u16_at(p, 0)),
        _ => return None,
    })
}

/// SMP's command names (Vol 3 Part H 3.3).
fn smp_name(code: u8) -> Option<&'static str> {
    Some(match code {
        0x01 => "pairing request",
        0x02 => "pairing response",
        0x03 => "pairing confirm",
        0x04 => "pairing random",
        0x05 => "pairing failed",
        0x06 => "encryption information",
        0x07 => "central identification",
        0x08 => "identity information",
        0x09 => "identity address information",
        0x0a => "signing information",
        0x0b => "security request",
        0x0c => "pairing public key",
        0x0d => "pairing dhkey check",
        0x0e => "keypress notification",
        _ => return None,
    })
}

/// The L2CAP channels of the Security Manager: LE's, and BR/EDR's (Vol 3
/// Part A 2.1).
const SMP_LE: u16 = 0x0006;
const SMP_BREDR: u16 = 0x0007;

/// The line for an SMP command in ACL `packet`, sent by the guest
/// (`from_guest`) or the peer; `None` for any other data. Only a start
/// fragment's L2CAP header and SMP code are read: a request's or response's
/// capabilities, a failure's reason, never a value.
pub fn smp(from_guest: bool, packet: &[u8]) -> Option<Note> {
    let header = u16_at(packet, 0);
    // A start fragment (boundary 00 or 10) begins with the L2CAP header.
    if header >> 12 & 0b11 == 0b01 || packet.len() < 9 {
        return None;
    }
    let channel = u16_at(packet, 6);
    if channel != SMP_LE && channel != SMP_BREDR {
        return None;
    }
    let code = packet[8];
    let name = smp_name(code)?;
    let p = &packet[9..];
    let detail = match code {
        0x01 | 0x02 if p.len() >= 6 => format!(
            " io={} oob={} auth={:#04x} key_size={} initiator_keys={:#04x} responder_keys={:#04x}",
            p[0], p[1], p[2], p[3], p[4], p[5]
        ),
        0x05 if !p.is_empty() => format!(" reason={:#04x}", p[0]),
        0x0b if !p.is_empty() => format!(" auth={:#04x}", p[0]),
        _ => String::new(),
    };
    Some(Note(format!(
        "pair: smp {} handle={:#06x} {name}{detail}",
        if from_guest {
            "from the guest"
        } else {
            "from the peer"
        },
        header & 0x0fff
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{string::ToString, vec, vec::Vec};

    /// A neighbour's address 32:31:30:b8:a7:10, in HCI order.
    const PEER: [u8; 6] = [0x10, 0xa7, 0xb8, 0x30, 0x31, 0x32];

    fn packet(opcode: u16, parameters: &[u8]) -> Vec<u8> {
        let mut packet = opcode.to_le_bytes().to_vec();
        packet.push(parameters.len() as u8);
        packet.extend_from_slice(parameters);
        packet
    }

    /// A pairing's lines name each step, the handle and the masked peer,
    /// and no key, PIN, passkey or value to compare.
    #[test]
    fn the_pairing_log_names_each_step_and_hides_every_secret() {
        let key = [0xaa; 16];
        let mut reply = PEER.to_vec();
        reply.extend_from_slice(&key);
        let line = command(&packet(0x040b, &reply), 0).unwrap().to_string();
        assert_eq!(
            line,
            "pair: link key reply peer=32:31:30:..:..:10, answered status 0x00"
        );
        let mut notification = vec![0x18, 23];
        notification.extend_from_slice(&PEER);
        notification.extend_from_slice(&key);
        notification.push(4);
        let line = event(&notification).unwrap().to_string();
        assert_eq!(
            line,
            "pair: link key notification peer=32:31:30:..:..:10 key_type=4"
        );
        // A passkey of 0x0001e240 (123456), and a value to compare.
        let mut passkey = PEER.to_vec();
        passkey.extend_from_slice(&123_456u32.to_le_bytes());
        let mut lines = vec![
            command(&packet(0x042e, &passkey), 0).unwrap().to_string(),
            event(&[[0x33, 10].as_slice(), &PEER, &123_456u32.to_le_bytes()].concat())
                .unwrap()
                .to_string(),
            event(&[[0x3b, 10].as_slice(), &PEER, &123_456u32.to_le_bytes()].concat())
                .unwrap()
                .to_string(),
        ];
        // LE Start Encryption and the LTK reply: their keys.
        let mut start = vec![0x40, 0x00];
        start.extend_from_slice(&[0xbb; 26]);
        lines.push(command(&packet(0x2019, &start), 0).unwrap().to_string());
        let mut ltk = vec![0x40, 0x00];
        ltk.extend_from_slice(&[0xcc; 16]);
        lines.push(command(&packet(0x201a, &ltk), 0).unwrap().to_string());
        for line in &lines {
            for secret in ["aa", "bb", "cc", "e240", "123456", "40:e2", "b8", "a7"] {
                assert!(!line.contains(secret), "{line} shows {secret}");
            }
        }
        assert_eq!(
            lines[3],
            "pair: le start encryption handle=0x0040, answered status 0x00"
        );
    }

    #[test]
    fn connections_and_io_capabilities_show_what_was_chosen() {
        let mut complete = vec![0x03, 11, 0, 0x0b, 0x00];
        complete.extend_from_slice(&PEER);
        complete.extend_from_slice(&[1, 0]);
        assert_eq!(
            event(&complete).unwrap().to_string(),
            "pair: connection complete status=0x00 handle=0x000b peer=32:31:30:..:..:10 link=1 \
             encryption=0"
        );
        let mut response = vec![0x32, 9];
        response.extend_from_slice(&PEER);
        response.extend_from_slice(&[3, 0, 0x03]);
        assert_eq!(
            event(&response).unwrap().to_string(),
            "pair: io capability response peer=32:31:30:..:..:10 io=3 oob=0 auth=0x03"
        );
        let mut le = vec![0x3e, 19, 0x01, 0, 0x40, 0x00, 0, 1];
        le.extend_from_slice(&PEER);
        le.extend_from_slice(&[0; 7]);
        assert_eq!(
            event(&le).unwrap().to_string(),
            "pair: le connection complete status=0x00 handle=0x0040 role=0 peer_type=1 \
             peer=32:31:30:..:..:10"
        );
        assert_eq!(event(&[0x13, 5, 1, 0x40, 0, 1, 0]), None);
        assert_eq!(command(&packet(0x0c03, &[]), 0), None);
    }

    /// SMP on channel 6: the code, a request's capabilities, a failure's
    /// reason; never a confirm or random value; continuations and other
    /// channels say nothing.
    #[test]
    fn smp_shows_its_codes_and_capabilities_and_no_value() {
        let request = [
            0x40, 0x20, 11, 0, 7, 0, 6, 0, 0x01, 3, 0, 0x2d, 16, 0x0b, 0x0b,
        ];
        assert_eq!(
            smp(true, &request).unwrap().to_string(),
            "pair: smp from the guest handle=0x0040 pairing request io=3 oob=0 auth=0x2d \
             key_size=16 initiator_keys=0x0b responder_keys=0x0b"
        );
        let mut confirm = vec![0x40, 0x20, 21, 0, 17, 0, 6, 0, 0x03];
        confirm.extend_from_slice(&[0xdd; 16]);
        let line = smp(false, &confirm).unwrap().to_string();
        assert_eq!(
            line,
            "pair: smp from the peer handle=0x0040 pairing confirm"
        );
        let failed = [0x40, 0x20, 6, 0, 2, 0, 6, 0, 0x05, 0x05];
        assert!(
            smp(false, &failed)
                .unwrap()
                .to_string()
                .ends_with("pairing failed reason=0x05")
        );
        // ATT on channel 4, and a continuation, say nothing.
        assert_eq!(smp(true, &[0x40, 0x20, 5, 0, 1, 0, 4, 0, 0x0a]), None);
        assert_eq!(smp(true, &[0x40, 0x10, 5, 0, 1, 0, 6, 0, 0x01]), None);
    }

    /// The voice, data and session lines read as one sentence each, one
    /// space between words, as klangfan's boot log of 2026-12-06 did not:
    /// "(64 pieces),          got 64".
    #[test]
    fn the_voice_data_and_session_lines_have_one_space_between_words() {
        let acl = acl::Counters {
            packets_out: 64,
            to_chip: 64,
            to_guest: 64,
            ..acl::Counters::default()
        };
        let lines = [
            voice_refused(&PEER, 2).to_string(),
            data(&acl).to_string(),
            late_restart(1).to_string(),
        ];
        for line in &lines {
            assert!(!line.contains("  "), "{line}");
        }
        assert_eq!(
            lines[1],
            "data: macOS sent 64 packets to its connections through the controller (64 \
             pieces), got 64; dropped 0 going out, 0 coming in (music to headphones flows \
             this way)"
        );
    }
}
