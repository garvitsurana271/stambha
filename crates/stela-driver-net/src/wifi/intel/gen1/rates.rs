// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2005-2014, 2018-2026 Intel Corporation
// Copyright (C) 2013-2015 Intel Mobile Communications GmbH
//! The rates a frame to the AP tries. This firmware leaves their choice to
//! the host: `mvm/rs.c`'s part, kept to one ladder of single-stream rates
//! that the share of retries climbs down and up.
use super::wire::ANTENNA_A;
use crate::wifi::Band;
use alloc::vec::Vec;

/// `RATE_MCS_*_V1`.
const HT: u32 = 1 << 8;
const CCK: u32 = 1 << 9;
const SHORT_GI: u32 = 1 << 13;
const VHT: u32 = 1 << 26;

/// `iwl_rates`' PLCP codes: 1 to 11 Mb/s, then 6 to 54.
const PLCP: [u8; 12] = [10, 20, 55, 110, 13, 15, 5, 7, 9, 11, 1, 3];

/// `IWL_RATE_MAX_WINDOW`: a rate's tries that count, its latest.
const WINDOW: u32 = 62;
/// `IWL_MVM_RS_RATE_MIN_FAILURE_TH` and `..._MIN_SUCCESS_TH`: what a rate
/// must have shown before it is judged. Linux takes three failures; where
/// half of all tries fail, those come in a row often enough to mislead.
const SHOWN: (u32, u32) = (6, 8);
/// `IWL_MVM_RS_SR_FORCE_DECREASE` and `..._SR_NO_DECREASE`, in percent.
const POOR: u32 = 15;
const FINE: u32 = 85;
/// How long the faster rates' records hold, and how long after its last frame
/// a link starts over (`IWL_MVM_RS_IDLE_TIMEOUT`).
const STALE_US: u64 = 2_000_000;
const IDLE_US: u64 = 5_000_000;
/// The answers under another table's color that say this firmware tells none:
/// more than a queue holds.
const COLORLESS: u32 = 256;
/// The rung a link begins on.
const FIRST: usize = 3;

/// `expected_tpt_siso_*MHz` without aggregation, from MCS 0, on 20, 40 and 80
/// MHz: a rate's worth when no try fails.
const WORTH: [[u16; 10]; 3] = [
    [42, 76, 102, 124, 159, 183, 193, 202, 216, 216],
    [77, 127, 160, 184, 220, 242, 250, 257, 269, 275],
    [130, 191, 223, 244, 273, 288, 294, 298, 305, 308],
];
/// `expected_tpt_legacy`, in [`legacy`]'s 2.4 GHz order.
const LEGACY_WORTH: [u16; 12] = [7, 13, 35, 58, 40, 57, 72, 98, 121, 154, 177, 186];

/// Legacy rate `index`, counting from 1 Mb/s on 2.4 GHz and from 6 on 5 GHz.
pub(super) fn legacy(band: Band, index: usize, antenna: u8) -> u32 {
    let at = if band == Band::Ghz2 { index } else { index + 4 };
    let code = PLCP[at.min(PLCP.len() - 1)];
    let kind = if at < 4 { CCK } else { 0 };
    u32::from(code) | kind | (u32::from(antenna) << 14)
}

/// What a peer takes, on the link's width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reach {
    pub band: Band,
    /// Bit per legacy rate, [`legacy`]'s indices.
    pub legacy: u16,
    /// Its MCS of one stream, bit per MCS.
    pub ht: Option<u8>,
    pub vht: Option<u16>,
    /// 20, 40 or 80 MHz, as zero, one or two.
    pub width: u8,
    pub short_gi: bool,
}

/// A rate of the ladder, and what it is worth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rung {
    rate: u32,
    worth: u32,
}

impl Reach {
    /// Every rate, best first.
    fn ladder(&self) -> Vec<Rung> {
        let base = (u32::from(ANTENNA_A) << 14) | (u32::from(self.width & 3) << 11);
        let worth = &WORTH[usize::from(self.width.min(2))];
        let mut ladder = Vec::new();
        let mut high = |kind: u32, map: u16| {
            for mcs in (0..worth.len()).rev().filter(|mcs| map >> mcs & 1 != 0) {
                // VHT has no MCS 9 on 20 MHz.
                if kind == VHT && mcs == 9 && self.width == 0 {
                    continue;
                }
                let rate = base | kind | mcs as u32;
                let worth = u32::from(worth[mcs]);
                if ladder.is_empty() && self.short_gi {
                    ladder.push(Rung {
                        rate: rate | SHORT_GI,
                        // What the tables' second rows add.
                        worth: worth + worth / 25,
                    });
                }
                ladder.push(Rung { rate, worth });
            }
        };
        match (self.vht, self.ht) {
            (Some(map), _) => high(VHT, map),
            (None, Some(map)) => high(HT, map.into()),
            (None, None) => {}
        }
        if ladder.is_empty() {
            ladder = self.slow().rev().collect();
        }
        ladder
    }

    /// The legacy rates, slowest first, by their speed.
    fn slow(&self) -> impl DoubleEndedIterator<Item = Rung> {
        // 1, 2, 5.5, 6, 9, 11, 12 to 54 Mb/s.
        let order: &[usize] = if self.band == Band::Ghz2 {
            &[0, 1, 2, 4, 5, 3, 6, 7, 8, 9, 10, 11]
        } else {
            &[0, 1, 2, 3, 4, 5, 6, 7]
        };
        let first = if self.band == Band::Ghz2 { 0 } else { 4 };
        order
            .iter()
            .filter(|&&index| self.legacy >> index & 1 != 0)
            .map(move |&index| Rung {
                rate: legacy(self.band, index, ANTENNA_A),
                worth: LEGACY_WORTH[index + first].into(),
            })
    }

    pub(super) fn slowest(&self) -> u32 {
        self.slow()
            .next()
            .map_or_else(|| legacy(self.band, 0, ANTENNA_A), |rung| rung.rate)
    }
}

/// `iwl_rate_scale_data`: how a rate's latest tries went, the last in bit 0.
#[derive(Clone, Copy, Default)]
struct Record {
    tries: u32,
    carried: u64,
}

impl Record {
    fn add(&mut self, carried: bool) {
        self.tries = (self.tries + 1).min(WINDOW);
        self.carried = ((self.carried << 1) | u64::from(carried)) & ((1 << WINDOW) - 1);
    }

    fn successes(&self) -> u32 {
        self.carried.count_ones()
    }

    /// The share of tries that carried their frame, in percent, once enough
    /// of them tell.
    fn share(&self) -> Option<u32> {
        let successes = self.successes();
        (self.tries - successes >= SHOWN.0 || successes >= SHOWN.1)
            .then(|| successes * 100 / self.tries)
    }
}

/// How a frame that went by the table left.
#[derive(Clone, Copy, Debug)]
pub(super) struct Passage {
    pub retries: u8,
    pub acknowledged: bool,
    /// Bluetooth held the air until the card gave the frame up.
    pub blocked: bool,
    /// The table it went by.
    pub color: u8,
}

/// The ladder and where the link stands on it.
pub(super) struct Adaptation {
    reach: Reach,
    ladder: Vec<Rung>,
    records: Vec<Record>,
    rung: usize,
    /// Which table the card has, counting round.
    color: u8,
    strangers: u32,
    /// When the faster rates' records were last emptied, and the last frame's
    /// time.
    emptied: u64,
    last: u64,
}

impl Adaptation {
    /// The link's rates from here on; `before` are those it had.
    pub(super) fn new(reach: Reach, before: Option<&Self>, now: u64) -> Self {
        let ladder = reach.ladder();
        Self {
            reach,
            rung: FIRST.min(ladder.len().saturating_sub(1)),
            records: alloc::vec![Record::default(); ladder.len()],
            ladder,
            color: before.map_or(0, |before| (before.color + 1) & 7),
            strangers: 0,
            emptied: now,
            last: now,
        }
    }

    pub(super) fn reach(&self) -> &Reach {
        &self.reach
    }

    pub(super) fn color(&self) -> u8 {
        self.color
    }

    /// `rs_fill_lq_cmd`: the rate twice, the two under it twice, three more
    /// once each, then the legacy ones down to the slowest.
    pub(super) fn table(&self) -> [u32; 16] {
        let slowest = self.reach.slowest();
        let mut table = [slowest; 16];
        let mut wanted: Vec<u32> = self.tried().map(|rung| self.ladder[rung].rate).collect();
        if self.reach.ht.is_some() || self.reach.vht.is_some() {
            let slow: Vec<Rung> = self.reach.slow().take(4).collect();
            wanted.extend(slow.into_iter().rev().map(|rung| rung.rate));
        }
        for (entry, rate) in table.iter_mut().zip(wanted) {
            *entry = rate;
        }
        table
    }

    /// The rungs the table's first tries go at, in their order.
    fn tried(&self) -> impl Iterator<Item = usize> + use<> {
        let (rung, length) = (self.rung, self.ladder.len());
        [0, 0, 1, 1, 2, 2, 3, 4, 5]
            .into_iter()
            .map(move |down| rung + down)
            .filter(move |&rung| rung < length)
    }

    /// Where the MIMO rates end in the table: it holds none.
    pub(super) fn delimiter(&self) -> u8 {
        0
    }

    /// One frame left, `__iwl_mvm_rs_tx_status`. Whether the table changed.
    pub(super) fn record(&mut self, passage: Passage, now: u64) -> bool {
        if now.saturating_sub(self.last) > IDLE_US {
            // What held then need not hold now.
            self.records.fill(Record::default());
            self.emptied = now;
            self.last = now;
            let first = FIRST.min(self.ladder.len().saturating_sub(1));
            if self.rung > first {
                return self.stand(first);
            }
        }
        self.last = now;
        // A frame of the table before says nothing of this one.
        if passage.color == self.color {
            self.strangers = 0;
        } else if self.strangers < COLORLESS {
            self.strangers += 1;
            return false;
        }
        // Nor does one that the slowest rate failed to bring as well: the AP
        // was away, or Bluetooth had the air. Going slower would only make
        // the next frames longer, and so easier to cut.
        if passage.blocked || !passage.acknowledged {
            return false;
        }
        let retries = usize::from(passage.retries);
        for (at, rung) in self.tried().enumerate().take(retries + 1) {
            self.records[rung].add(at == retries);
        }
        self.judge(now)
    }

    /// `rs_rate_scale_perform`, over the one column this card has.
    fn judge(&mut self, now: u64) -> bool {
        if now.saturating_sub(self.emptied) > STALE_US {
            // The faster rates get another chance. The slower ones, which
            // the table falls back on, tell of themselves all along.
            self.emptied = now;
            self.records[..self.rung].fill(Record::default());
        }
        let Some(share) = self.records[self.rung].share() else {
            return false;
        };
        let worth = |rung: usize| {
            let share = self.records.get(rung)?.share()?;
            Some(self.ladder[rung].worth * share)
        };
        let current = self.ladder[self.rung].worth * share;
        let up = self.rung.checked_sub(1);
        let down = Some(self.rung + 1).filter(|&rung| rung < self.ladder.len());
        let (above, below) = (up.and_then(worth), down.and_then(worth));
        // `rs_get_rate_action`, with two differences. A slower rate is never
        // tried only to learn of it: the table falls back on it, so what
        // fails here tells. And it must bring an eighth more, as chance has
        // two rates that lose the same take turns at the lead.
        let slower = below.is_some_and(|below| below * 8 > current * 9);
        let next = match (up, above) {
            _ if share <= POOR => down,
            (Some(_), Some(above)) if above > current => up,
            (Some(_), None) if !slower => up,
            _ if slower && share < FINE => down,
            _ => None,
        };
        next.is_some_and(|rung| self.stand(rung))
    }

    fn stand(&mut self, rung: usize) -> bool {
        self.rung = rung;
        self.color = (self.color + 1) & 7;
        true
    }
}
