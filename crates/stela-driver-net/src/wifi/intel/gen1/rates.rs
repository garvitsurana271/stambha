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

/// Frames a judgement takes, and how many judgements in a row a faster rate
/// waits for at least and at most.
const SAMPLE: u32 = 32;
const PATIENCE: (u32, u32) = (2, 64);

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

impl Reach {
    /// Every rate, best first.
    fn ladder(&self) -> Vec<u32> {
        let base = (u32::from(ANTENNA_A) << 14) | (u32::from(self.width & 3) << 11);
        let mut ladder = Vec::new();
        let mut high = |kind: u32, map: u16| {
            for mcs in (0..16).rev().filter(|mcs| map >> mcs & 1 != 0) {
                // VHT has no MCS 9 on 20 MHz.
                if kind == VHT && mcs == 9 && self.width == 0 {
                    continue;
                }
                let rate = base | kind | mcs;
                if ladder.is_empty() && self.short_gi {
                    ladder.push(rate | SHORT_GI);
                }
                ladder.push(rate);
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
    fn slow(&self) -> impl DoubleEndedIterator<Item = u32> {
        // 1, 2, 5.5, 6, 9, 11, 12 to 54 Mb/s.
        let order: &[usize] = if self.band == Band::Ghz2 {
            &[0, 1, 2, 4, 5, 3, 6, 7, 8, 9, 10, 11]
        } else {
            &[0, 1, 2, 3, 4, 5, 6, 7]
        };
        order
            .iter()
            .filter(|&&index| self.legacy >> index & 1 != 0)
            .map(|&index| legacy(self.band, index, ANTENNA_A))
    }

    pub(super) fn slowest(&self) -> u32 {
        self.slow()
            .next()
            .unwrap_or_else(|| legacy(self.band, 0, ANTENNA_A))
    }
}

/// The ladder and where the link stands on it.
pub(super) struct Adaptation {
    reach: Reach,
    ladder: Vec<u32>,
    rung: usize,
    frames: u32,
    /// First tries, and those that failed.
    tries: u32,
    failures: u32,
    clean: u32,
    patience: u32,
    climbed: bool,
}

impl Adaptation {
    pub(super) fn new(reach: Reach) -> Self {
        let ladder = reach.ladder();
        Self {
            reach,
            rung: 3.min(ladder.len().saturating_sub(1)),
            ladder,
            frames: 0,
            tries: 0,
            failures: 0,
            clean: 0,
            patience: PATIENCE.0,
            climbed: false,
        }
    }

    pub(super) fn reach(&self) -> &Reach {
        &self.reach
    }

    /// `rs_fill_lq_cmd`: the rate twice, the two under it twice, three more
    /// once each, then the legacy ones down to the slowest.
    pub(super) fn table(&self) -> [u32; 16] {
        let slowest = self.reach.slowest();
        let mut table = [slowest; 16];
        let rest = &self.ladder[self.rung.min(self.ladder.len())..];
        let mut wanted: Vec<u32> = rest
            .iter()
            .take(3)
            .flat_map(|&rate| [rate, rate])
            .chain(rest.iter().skip(3).take(3).copied())
            .collect();
        if self.reach.ht.is_some() || self.reach.vht.is_some() {
            let slow: Vec<u32> = self.reach.slow().take(4).collect();
            wanted.extend(slow.into_iter().rev());
        }
        for (entry, rate) in table.iter_mut().zip(wanted) {
            *entry = rate;
        }
        table
    }

    /// Where the MIMO rates end in the table: it holds none.
    pub(super) fn delimiter(&self) -> u8 {
        0
    }

    /// One frame left after `retries`. Whether the table changed.
    pub(super) fn record(&mut self, retries: u8, acknowledged: bool) -> bool {
        // The rate itself had the first two tries.
        let failures = u32::from(retries).min(2);
        self.frames += 1;
        self.tries += (failures + u32::from(acknowledged && retries < 2)).max(1);
        self.failures += failures;
        // Judge a poor rate early.
        let lost = self.failures * 100 >= self.tries * 35;
        if self.frames < SAMPLE && !(lost && self.failures >= 8) {
            return false;
        }
        let good = self.failures * 100 <= self.tries * 10;
        let climbed = core::mem::take(&mut self.climbed);
        self.frames = 0;
        self.tries = 0;
        self.failures = 0;
        if lost && self.rung + 1 < self.ladder.len() {
            // A climb that failed at once waits longer before the next.
            self.patience = if climbed {
                (self.patience * 2).min(PATIENCE.1)
            } else {
                PATIENCE.0
            };
            self.clean = 0;
            self.rung += 1;
            return true;
        }
        self.clean = if good { self.clean + 1 } else { 0 };
        if self.clean >= self.patience && self.rung > 0 {
            self.clean = 0;
            self.rung -= 1;
            self.climbed = true;
            return true;
        }
        false
    }
}
