// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2026 Stela contributors
//! 802.11's duplicate detection: an AP that missed the station's
//! acknowledgement sends the same frame again, with its Retry bit set. Under a
//! key the packet number tells, but nothing else marks a Block Ack request or
//! a handshake message already answered.
use super::{Mac, Mpdu};

/// The Retry bit of a frame control field.
const RETRY: u16 = 1 << 11;
/// The sequence control field of a three-address header.
const SEQUENCE_CONTROL: usize = 22;

/// The last sequence control of each of the AP's counters.
#[derive(Default)]
pub(super) struct Repeats {
    ap: Option<Mac>,
    /// One for each TID of QoS data, and one for the rest.
    last: [Option<[u8; 2]>; 17],
}

impl Repeats {
    pub(super) fn of(ap: Mac) -> Self {
        Self {
            ap: Some(ap),
            ..Self::default()
        }
    }

    /// Whether `frame` is one the station has had, else its counter's last.
    pub(super) fn has(&mut self, frame: &Mpdu) -> bool {
        let header = frame.header();
        let counted = match header.control & 0x0c {
            0x00 => true,
            // A null function's number is any.
            0x08 => header.data_present(),
            _ => false,
        };
        // A frame that failed its check is no frame the station has had.
        if !counted
            || header.receiver.is_multicast()
            || self.ap.is_none()
            || header.transmitter != self.ap
            || frame.security.icv_error
        {
            return false;
        }
        let Some(&control) = frame
            .bytes()
            .get(SEQUENCE_CONTROL..)
            .and_then(|rest| rest.first_chunk())
        else {
            return false;
        };
        let counter = header.tid.map_or(16, |tid| usize::from(tid & 15));
        let last = self.last[counter].replace(control);
        header.control & RETRY != 0 && last == Some(control)
    }
}
